//! GUI 侧 IPC 客户端：每次请求建立一条连接，读取一行 NDJSON 响应。
//!
//! 所属层：GUI 与 Agent 之间的唯一数据通道。
//! 关键约束：全部数据来自 Agent（DC-03①），GUI 不打开 SQLite。

// 引入标准库的读写缓冲与流抽象。
use std::io::{BufRead, BufReader, Read, Write};
// Unix 下额外需要超时时长类型。
#[cfg(unix)]
use std::time::Duration;

// 引入核心协议的消息封套、方法与版本号。
use dev_kit_core::ipc::{
    EventEnvelope, Method, PROTOCOL_VERSION, RequestEnvelope, ResponseEnvelope,
};
// 引入 JSON 容器与请求标识生成。
use serde_json::{Map, Value};
use uuid::Uuid;

// 单次响应允许的最大字节数，防止异常数据撑爆内存。
const MAX_RESPONSE_BYTES: u64 = 10 * 1024 * 1024;
// Unix 套接字的连接超时。
#[cfg(unix)]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
// Unix 套接字的读取超时。
#[cfg(unix)]
const READ_TIMEOUT: Duration = Duration::from_secs(35);

/// IPC 调用可能出现的错误，区分连接、远端与协议三类。
#[derive(Debug, Clone)]
pub enum IpcError {
    /// 本地连接或读写失败。
    Io(String),
    /// Agent 返回的业务错误。
    Remote(String),
    /// 协议版本或报文格式不匹配。
    Protocol(String),
}

// 把错误转换成可直接展示的中文文案。
impl std::fmt::Display for IpcError {
    // 按错误类别给出不同的前缀。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 分类输出错误信息。
        match self {
            // 连接类错误统一提示无法连上 Agent。
            Self::Io(message) => write!(formatter, "连接 Agent 失败：{message}"),
            // 远端错误已是可读文本，直接输出。
            Self::Remote(message) => write!(formatter, "{message}"),
            // 协议类错误加上统一前缀。
            Self::Protocol(message) => write!(formatter, "协议错误：{message}"),
        }
    }
}

// 同时支持读写的流抽象，屏蔽命名管道与 Unix 套接字的差异。
trait ReadWrite: Read + Write {}
// 为所有可读写类型自动实现该 trait。
impl<T: Read + Write> ReadWrite for T {}

/// 调用一个 IPC 方法；失败时返回可展示的中文错误。
pub fn call(method: Method, params: Map<String, Value>) -> Result<Value, IpcError> {
    // 组装带协议版本与唯一请求号的请求封套。
    let request = RequestEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request_id: Uuid::new_v4(),
        method,
        params,
    };

    // 建立一次性连接。
    let mut stream = connect()?;
    // 把请求序列化为 JSON 字节。
    let payload = serde_json::to_vec(&request)
        .map_err(|error| IpcError::Protocol(format!("请求序列化失败：{error}")))?;
    // 发送请求体，并以换行作为 NDJSON 帧结束标记。
    stream
        .write_all(&payload)
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|error| IpcError::Io(format!("发送请求失败：{error}")))?;

    // 以带长度上限的缓冲读取器接收响应。
    let mut reader = BufReader::new(stream).take(MAX_RESPONSE_BYTES);
    // 存放读到的一行响应。
    let mut line = String::new();
    // 读取一行响应文本。
    let read = reader
        .read_line(&mut line)
        .map_err(|error| IpcError::Io(format!("读取响应失败：{error}")))?;
    // 读到 0 字节说明连接已被对端关闭。
    if read == 0 {
        // 返回连接中断错误。
        return Err(IpcError::Io("Agent 已关闭连接".to_owned()));
    }

    // 解析响应封套。
    let response: ResponseEnvelope = serde_json::from_str(&line)
        .map_err(|error| IpcError::Protocol(format!("响应解析失败：{error}")))?;
    // 协议版本不一致时拒绝处理，避免字段语义错位。
    if response.protocol_version != PROTOCOL_VERSION {
        // 返回带双方版本号的协议错误。
        return Err(IpcError::Protocol(format!(
            "协议版本不匹配：Agent={}，GUI={PROTOCOL_VERSION}",
            response.protocol_version
        )));
    }
    // Agent 明确返回失败时转成远端错误。
    if !response.ok {
        // 优先使用 Agent 给出的错误说明。
        let message = response
            .error
            .map(|error| error.message)
            .unwrap_or_else(|| "Agent 返回未知错误".to_owned());
        // 返回可展示的远端错误。
        return Err(IpcError::Remote(message));
    }
    // 成功时返回结果体，缺失结果按空值处理。
    Ok(response.result.unwrap_or(Value::Null))
}

/// 长连接事件订阅：先读 ack，再持续读取 `EventEnvelope`。
pub struct EventSubscription {
    // 订阅连接的缓冲读取器。
    reader: BufReader<Box<dyn ReadWrite>>,
    /// 已收到事件的最后 `sequence`，用于断线重连。
    pub after_sequence: u64,
}

impl EventSubscription {
    /// 建立订阅；`after_sequence` 为空时由 Agent 从当前最新游标开始。
    pub fn open(after_sequence: Option<u64>) -> Result<Self, IpcError> {
        // 构造订阅参数。
        let mut params = Map::new();
        // 有续传游标时带上，要求 Agent 从该位置之后推送。
        if let Some(cursor) = after_sequence {
            // 写入游标参数。
            params.insert("after_sequence".to_owned(), Value::from(cursor));
        }
        // 组装订阅请求封套。
        let request = RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::new_v4(),
            method: Method::SystemSubscribe,
            params,
        };

        // 建立订阅连接。
        let mut stream = connect()?;
        // 序列化订阅请求。
        let payload = serde_json::to_vec(&request)
            .map_err(|error| IpcError::Protocol(format!("订阅请求序列化失败：{error}")))?;
        // 发送请求并追加换行帧尾。
        stream
            .write_all(&payload)
            .and_then(|_| stream.write_all(b"\n"))
            .and_then(|_| stream.flush())
            .map_err(|error| IpcError::Io(format!("发送订阅请求失败：{error}")))?;

        // 订阅连接保持长开，不做长度截断。
        let mut reader = BufReader::new(stream);
        // 存放确认响应的一行文本。
        let mut line = String::new();
        // 读取订阅确认。
        let read = reader
            .read_line(&mut line)
            .map_err(|error| IpcError::Io(format!("读取订阅确认失败：{error}")))?;
        // 读到 0 字节说明连接被关闭。
        if read == 0 {
            // 返回连接中断错误。
            return Err(IpcError::Io("Agent 已关闭连接".to_owned()));
        }
        // 解析订阅确认封套。
        let response: ResponseEnvelope = serde_json::from_str(&line)
            .map_err(|error| IpcError::Protocol(format!("订阅确认解析失败：{error}")))?;
        // 协议版本必须与 Agent 一致。
        if response.protocol_version != PROTOCOL_VERSION {
            // 版本不一致时返回协议错误。
            return Err(IpcError::Protocol(format!(
                "协议版本不匹配：Agent={}，GUI={PROTOCOL_VERSION}",
                response.protocol_version
            )));
        }
        // Agent 拒绝订阅时转成远端错误。
        if !response.ok {
            // 优先使用 Agent 给出的拒绝原因。
            let message = response
                .error
                .map(|error| error.message)
                .unwrap_or_else(|| "Agent 拒绝订阅".to_owned());
            // 返回远端错误。
            return Err(IpcError::Remote(message));
        }

        // 优先采用 Agent 回报的起始游标，缺失时回退到请求游标或 0。
        let cursor = response
            .result
            .as_ref()
            .and_then(|result| result["after_sequence"].as_u64())
            .unwrap_or_else(|| after_sequence.unwrap_or(0));
        // 返回可继续读取推送事件的订阅对象。
        Ok(Self {
            reader,
            after_sequence: cursor,
        })
    }

    /// 阻塞读取下一条推送事件；连接断开时返回错误。
    pub fn next_event(&mut self) -> Result<EventEnvelope, IpcError> {
        // 存放读到的一行事件文本。
        let mut line = String::new();
        // 阻塞读取一行事件。
        let read = self
            .reader
            .read_line(&mut line)
            .map_err(|error| IpcError::Io(format!("读取推送事件失败：{error}")))?;
        // 读到 0 字节表示订阅连接已断开。
        if read == 0 {
            // 返回连接中断错误，由上层触发重连。
            return Err(IpcError::Io("Agent 已关闭订阅连接".to_owned()));
        }
        // 解析事件封套。
        let event: EventEnvelope = serde_json::from_str(&line)
            .map_err(|error| IpcError::Protocol(format!("推送事件解析失败：{error}")))?;
        // 推进本地游标，供断线续传使用。
        self.after_sequence = event.sequence;
        // 返回解析后的事件。
        Ok(event)
    }
}

/// 仅探测 Agent 端点是否可达，不发送请求。
pub fn is_reachable() -> bool {
    // 能建立连接即认为端点在运行。
    connect().is_ok()
}

// 按平台建立到 Agent 的连接。
fn connect() -> Result<Box<dyn ReadWrite>, IpcError> {
    // Windows 使用命名管道，并处理管道忙与权限拒绝。
    #[cfg(windows)]
    {
        // 引入时间类型用于重试超时控制。
        use std::time::{Duration, Instant};

        // ERROR_PIPE_BUSY：Agent 暂时没有空闲管道实例；短暂重试而不是直接失败。
        const ERROR_PIPE_BUSY: i32 = 231;
        // ERROR_ACCESS_DENIED：权限不匹配，通常因 Agent 以管理员身份运行。
        const ERROR_ACCESS_DENIED: i32 = 5;

        // 设定重试截止时间，避免无限等待。
        let deadline = Instant::now() + Duration::from_secs(2);
        // 在截止时间内反复尝试打开管道。
        loop {
            // 尝试以读写方式打开 Agent 管道。
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(r"\\.\pipe\dev-kit-agent")
            {
                // 打开成功即可用于收发请求。
                Ok(pipe) => return Ok(Box::new(pipe)),
                // 管道忙且未超时：短暂等待后重试。
                Err(error)
                    if error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && Instant::now() < deadline =>
                {
                    // 稍作等待，给 Agent 释放管道实例的时间。
                    std::thread::sleep(Duration::from_millis(50));
                }
                // 权限不足：提示用相同权限重启并结束重试。
                Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                    // 返回带权限提示的连接错误。
                    return Err(IpcError::Io(format!(
                        "{error}（Agent 可能以管理员身份运行，请以相同权限重新启动 DevKit）"
                    )));
                }
                // 其他错误直接上报。
                Err(error) => return Err(IpcError::Io(error.to_string())),
            }
        }
    }
    #[cfg(unix)]
    {
        // 优先使用 XDG 运行时目录，缺失时退回临时目录。
        let path = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .map(|base| base.join("dev-kit-agent.sock"))
            .unwrap_or_else(|| std::env::temp_dir().join("dev-kit-agent.sock"));
        // 连接 Agent 的 Unix 套接字。
        let stream = std::os::unix::net::UnixStream::connect(&path)
            .map_err(|error| IpcError::Io(format!("{}: {error}", path.display())))?;
        // 设置读取超时，避免长连接卡死界面线程。
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        // 设置写入超时，避免发送阶段无限阻塞。
        let _ = stream.set_write_timeout(Some(CONNECT_TIMEOUT));
        // 返回可直接读写的套接字。
        Ok(Box::new(stream))
    }
}
