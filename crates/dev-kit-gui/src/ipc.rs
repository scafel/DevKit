//! GUI 侧 IPC 客户端：每次请求建立一条连接，读取一行 NDJSON 响应。
//!
//! 所属层：GUI 与 Agent 之间的唯一数据通道。
//! 关键约束：全部数据来自 Agent（DC-03①），GUI 不打开 SQLite。

// 引入标准库的读写缓冲与流抽象。
use std::io::{BufRead, BufReader, Read, Write};
// 超时时长类型与通道（Windows 管道读超时兜底）。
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
// 单行响应的读取超时：略长于 Agent 的 30 秒请求超时，留出处理余量。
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

// 同时支持读写的流抽象，屏蔽命名管道与 Unix 套接字的差异；
// 需可跨线程移动（Windows 读超时在工作线程中完成）。
trait ReadWrite: Read + Write + Send {}
// 为所有可读写类型自动实现该 trait。
impl<T: Read + Write + Send> ReadWrite for T {}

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

    // 带超时与长度上限读取一行响应；读取完成后流即可丢弃。
    let reader = BufReader::new(stream);
    let (_, read) = read_line_timeout(reader, READ_TIMEOUT)?;
    let line = read?;

    // 解析响应封套。
    let response: ResponseEnvelope = serde_json::from_str(&line)
        .map_err(|error| IpcError::Protocol(format!("响应解析失败：{error}")))?;
    // 响应请求号必须与请求一致，防止错配（P2，契约 §1.4）。
    if response.request_id != request.request_id {
        // 返回请求号不匹配的协议错误。
        return Err(IpcError::Protocol(format!(
            "响应请求号不匹配：期望 {}，实际 {}",
            request.request_id, response.request_id
        )));
    }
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
    // 订阅连接的缓冲读取器；读取期间暂存为 None，超时即放弃连接。
    reader: Option<BufReader<Box<dyn ReadWrite>>>,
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

        // 订阅连接保持长开，读取按行限长但不整体截断。
        let reader = BufReader::new(stream);
        // 带超时读取订阅确认（同样受单行长度上限约束）。
        let (reader, read) = read_line_timeout(reader, READ_TIMEOUT)?;
        let line = read?;
        // 解析订阅确认封套。
        let response: ResponseEnvelope = serde_json::from_str(&line)
            .map_err(|error| IpcError::Protocol(format!("订阅确认解析失败：{error}")))?;
        // 响应请求号必须与订阅请求一致（P2，契约 §1.4）。
        if response.request_id != request.request_id {
            // 返回请求号不匹配的协议错误。
            return Err(IpcError::Protocol(format!(
                "订阅确认请求号不匹配：期望 {}，实际 {}",
                request.request_id, response.request_id
            )));
        }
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
            reader: Some(reader),
            after_sequence: cursor,
        })
    }

    /// 阻塞读取下一条推送事件；连接断开或读超时时返回错误，由上层触发重连。
    pub fn next_event(&mut self) -> Result<EventEnvelope, IpcError> {
        // 取走读者交给读取线程；连接已被放弃时直接报错。
        let reader = self
            .reader
            .take()
            .ok_or_else(|| IpcError::Io("Agent 已关闭订阅连接".to_owned()))?;
        // 带超时与长度上限读取一行；超时/失败时连接随读者一并放弃。
        let (reader, read) = read_line_timeout(reader, READ_TIMEOUT)?;
        // 读成功后把读者放回，供下一次读取继续使用。
        self.reader = Some(reader);
        let line = read?;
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

// 带超时读取一行：把读者交给工作线程，主线程以通道超时兜底；
// 读取完成后归还读者；超时则放弃连接（阻塞线程随 Agent 关闭管道自然结束）。
// Windows 命名管道无法设置读超时，因此统一走本路径；Unix 套接字已在 connect 时
// 设置读写超时，此处直接读取即可。
#[cfg(windows)]
fn read_line_timeout<R>(
    reader: R,
    timeout: Duration,
) -> Result<(R, Result<String, IpcError>), IpcError>
where
    R: BufRead + Send + 'static,
{
    use std::sync::mpsc;
    // 建立结果通道，工作线程读完后归还读者与结果。
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        // 读者移入线程，读取结果随读者一并送回。
        let mut reader = reader;
        let result = read_line_bounded(&mut reader);
        let _ = sender.send((reader, result));
    });
    // 按超时接收；读线程迟到即放弃连接。
    receiver.recv_timeout(timeout).map_err(|_| {
        // 超时或线程异常统一报超时。
        IpcError::Io("读取响应超时".to_owned())
    })
}

// Unix 分支：套接字已带读写超时，直接读取。
#[cfg(unix)]
fn read_line_timeout<R: BufRead>(
    mut reader: R,
    _timeout: Duration,
) -> Result<(R, Result<String, IpcError>), IpcError> {
    let result = read_line_bounded(&mut reader);
    Ok((reader, result))
}

// 读取一行并施加长度上限：超长或缺少换行结尾视为协议错误。
fn read_line_bounded<R: BufRead>(reader: &mut R) -> Result<String, IpcError> {
    // 累计本行字节，直到换行或 EOF。
    let mut buffer = Vec::new();
    let mut total = 0usize;
    loop {
        // 从底层读取可用字节块。
        let chunk = reader
            .fill_buf()
            .map_err(|error| IpcError::Io(format!("读取响应失败：{error}")))?;
        // 空块表示对端已关闭。
        if chunk.is_empty() {
            if total == 0 {
                // 一个字节都没读到即连接关闭。
                return Err(IpcError::Io("Agent 已关闭连接".to_owned()));
            }
            // 未以换行结尾的行视为截断。
            return Err(IpcError::Protocol("响应不完整".to_owned()));
        }
        // 取到本块内换行为止，并拷贝成自有缓冲解除借用。
        let (piece, has_newline) = match chunk.iter().position(|byte| *byte == b'\n') {
            Some(index) => (&chunk[..=index], true),
            None => (chunk, false),
        };
        let piece = piece.to_vec();
        // 累计长度超过上限立即失败。
        if total + piece.len() > MAX_RESPONSE_BYTES as usize {
            return Err(IpcError::Protocol("单条消息超过上限".to_owned()));
        }
        total += piece.len();
        // 追加本块并消费对应字节数。
        buffer.extend_from_slice(&piece);
        reader.consume(piece.len());
        // 遇到换行即完成一行。
        if has_newline {
            break;
        }
    }
    // 去掉行尾换行符后转为文本。
    buffer.pop();
    String::from_utf8(buffer).map_err(|error| IpcError::Protocol(format!("响应编码无效：{error}")))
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

        // 端点名取自 core 单一事实来源（NFR-008）。
        let dev_kit_core::platform::endpoint::Endpoint::WindowsPipe(pipe_name) =
            dev_kit_core::platform::endpoint::ipc_endpoint()
        else {
            // Windows 构建下端点必然是命名管道。
            unreachable!("Windows 平台端点必须是命名管道");
        };
        // 设定重试截止时间，避免无限等待。
        let deadline = Instant::now() + Duration::from_secs(2);
        // 在截止时间内反复尝试打开管道。
        loop {
            // 尝试以读写方式打开 Agent 管道。
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe_name)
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
        // 端点路径取自 core 单一事实来源（NFR-008）。
        let dev_kit_core::platform::endpoint::Endpoint::UnixSocket(path) =
            dev_kit_core::platform::endpoint::ipc_endpoint()
        else {
            // Unix 构建下端点必然是域套接字。
            unreachable!("Unix 平台端点必须是域套接字");
        };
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
