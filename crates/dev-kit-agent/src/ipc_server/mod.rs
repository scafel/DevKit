//! Agent IPC server：NDJSON 连接循环、端点绑定与请求分发。
//!
//! 限额按 B13：单条消息 10 MiB、并发连接 8、请求超时 30 秒。
//! 端点按 B14：Windows 使用默认命名管道目录，Linux 使用系统运行时目录。
//! `protocol_version` 不匹配时返回 `PROTOCOL.VERSION_UNSUPPORTED` 并断开连接。
//! 超限或无法解析的行会结束当前连接；对应错误响应待后续确认。
//!
//! 所属层：Agent 传输层，负责把字节流转换为协议信封并交给业务处理器。
//! 关键约束：每行即一条 NDJSON 消息；超限、格式非法或版本不符都会先回错误再断开；
//! 未知方法返回 `PROTOCOL.METHOD_UNKNOWN` 但**不断连**（P1-1），`params` 缺失视为空对象；
//! 订阅连接转为单向推送，此后不再接受普通请求，客户端发来任何数据即视为断开。

// 异步任务与 Future 抽象，处理器返回类型需要。
use std::future::Future;
// 标准 IO 错误类型，贯穿连接读写。
use std::io;
// 多连接共享服务端与并发信号量需要。
use std::sync::Arc;
// 各类超时与轮询间隔的时间值。
use std::time::Duration;

// 时间戳、UUID 与当前毫秒时间。
use dev_kit_core::domain::{TimestampMs, Uuid, now_millis};
// 统一错误码与错误对象，用于构造协议级失败响应。
use dev_kit_core::error::{ErrorCode, ErrorContext, ErrorObject, ErrorSeverity, LogSlice};
// 协议版本、事件信封、请求/响应信封与行编解码函数。
use dev_kit_core::ipc::{
    EventEnvelope, PROTOCOL_VERSION, RequestEnvelope, RequestParseError, ResponseEnvelope,
    encode_line, parse_request_line,
};
// 行解码仅测试使用（读取响应/事件断言）。
#[cfg(test)]
use dev_kit_core::ipc::decode_line;
// 异步缓冲读取、读写 trait 与带缓冲读取器。
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

/// 单条消息上限（B13）。
pub const MAX_MESSAGE_BYTES: usize = 10 * 1024 * 1024;
/// 并发连接上限（B13）。
pub const MAX_CONNECTIONS: usize = 8;
/// 请求处理超时（B13）。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 订阅单次写超时（P2）：慢消费者长时间不读取时断开连接，释放并发槽位。
pub const SUBSCRIBE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// 服务端配置。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    // 单行消息允许的最大字节数。
    pub max_message_bytes: usize,
    // 单个请求允许的最长处理时间。
    pub request_timeout: Duration,
    /// 完整日志文件路径，用于错误对象的 `log.file`。
    pub log_file: String,
}

impl ServerConfig {
    /// 使用 B13 已定限额，仅需提供日志路径。
    pub fn new(log_file: impl Into<String>) -> Self {
        // 直接套用编译期限额常量并保存日志路径。
        Self {
            max_message_bytes: MAX_MESSAGE_BYTES,
            request_timeout: REQUEST_TIMEOUT,
            log_file: log_file.into(),
        }
    }
}

/// 长连接订阅：先写 ack，再持续输出事件。
pub struct Subscription {
    // 订阅请求的确认响应，由处理器生成。
    pub ack: ResponseEnvelope,
    // 事件推送的起始游标（已推送到的序号）。
    pub after_sequence: u64,
    // 每次轮询最多取回的事件条数。
    pub limit: usize,
}

/// 请求处理器。
///
/// 各方法的参数与结果契约见 `doc/02_Architecture/IPC_Method_Contract_Draft.md`。
pub trait Handler: Send + Sync {
    // 处理一条普通请求并返回响应信封。
    fn handle(&self, request: RequestEnvelope) -> impl Future<Output = ResponseEnvelope> + Send;

    /// 若该请求要求长连接订阅，返回 ack 与订阅游标；默认不订阅。
    fn subscription(&self, _request: &RequestEnvelope) -> Option<Subscription> {
        // 默认实现表示所有请求都按普通请求处理。
        None
    }

    /// 拉取 `sequence > after_sequence` 的事件；默认无事件。
    fn poll_events(&self, _after_sequence: u64, _limit: usize) -> Vec<EventEnvelope> {
        // 默认没有可推送的事件。
        Vec::new()
    }
}

/// 单连接 IPC server。
pub struct IpcServer<H> {
    // 注入的请求处理器。
    handler: H,
    // 服务端限额与日志路径配置。
    config: ServerConfig,
}

impl<H: Handler> IpcServer<H> {
    // 用处理器与配置构造服务端实例。
    pub fn new(handler: H, config: ServerConfig) -> Self {
        // 原样保存两个依赖。
        Self { handler, config }
    }

    /// 在已建立的连接上逐行读取请求并写回响应。
    pub async fn serve_connection<S>(&self, stream: S) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        // 把全双工流拆成独立读半部与写半部，避免借用冲突。
        let (reader, mut writer) = tokio::io::split(stream);
        // 在读半部外再包一层缓冲，便于按行读取。
        let mut reader = BufReader::new(reader);
        // 复用同一行缓冲区，减少每轮分配。
        let mut line = Vec::new();

        // 主循环：一次迭代处理一行请求。
        loop {
            // 读取一行，同时检查是否超过消息上限。
            match read_line_bounded(&mut reader, self.config.max_message_bytes, &mut line).await {
                // 读到 EOF，对端已关闭连接。
                Ok(false) => return Ok(()),
                // 读到完整一行，继续解析。
                Ok(true) => {}
                // 超限错误需要先回错误响应再断开。
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    // 构造消息超限错误，此时尚不知请求号。
                    let response = self.error_response(
                        Uuid::nil(),
                        ErrorCode::ProtocolMessageTooLarge,
                        "单条消息超过上限",
                        false,
                    );
                    // 写回错误响应。
                    write_response(&mut writer, &response).await?;
                    // 结束当前连接。
                    return Ok(());
                }
                // 其他 IO 错误直接向上传播。
                Err(error) => return Err(error),
            }

            // 两阶段解析请求行（P1-1）：未知方法与格式非法分流。
            let parsed = std::str::from_utf8(&line).ok().map(parse_request_line);
            // 按解析结果分流处理。
            let request = match parsed {
                // 解析成功，进入正常请求处理。
                Some(Ok(request)) => request,
                // 未知方法：返回 METHOD_UNKNOWN 且保持连接（P1-1）。
                Some(Err(RequestParseError::UnknownMethod { request_id, method })) => {
                    // 构造未知方法错误，带回请求号与原始方法名。
                    let response = self.error_response(
                        request_id,
                        ErrorCode::ProtocolMethodUnknown,
                        &format!("未知方法：{method}"),
                        false,
                    );
                    // 写回错误响应。
                    write_response(&mut writer, &response).await?;
                    // 不断连，继续读取后续请求。
                    continue;
                }
                // 请求号违反 UUID v4 规范小写：回参数错误且保持连接（P1-4）。
                Some(Err(RequestParseError::InvalidRequestId { request_id })) => {
                    // 构造 UUID 非法错误，带回尽力解析的请求号。
                    let response = self.error_response(
                        request_id,
                        ErrorCode::ValidationUuidInvalid,
                        "请求号必须是 UUID v4 规范小写形式",
                        false,
                    );
                    // 写回错误响应。
                    write_response(&mut writer, &response).await?;
                    // 不断连，继续读取后续请求。
                    continue;
                }
                // 格式非法（含非 UTF-8）：尽力带回请求号后断开。
                Some(Err(RequestParseError::Malformed)) | None => {
                    // 尽力解析原始 JSON 中的 request_id。
                    let request_id = best_effort_request_id(&line).unwrap_or_else(Uuid::nil);
                    // 构造消息格式非法错误。
                    let response = self.error_response(
                        request_id,
                        ErrorCode::ProtocolMessageMalformed,
                        "消息格式非法",
                        false,
                    );
                    // 写回错误响应。
                    write_response(&mut writer, &response).await?;
                    // 格式非法无法继续同连接，直接结束。
                    return Ok(());
                }
            };

            // 协议版本必须与当前服务端一致。
            if request.protocol_version != PROTOCOL_VERSION {
                // 构造版本不支持错误。
                let response = self.error_response(
                    request.request_id,
                    ErrorCode::ProtocolVersionUnsupported,
                    "协议版本不受支持",
                    false,
                );
                // 写回错误响应。
                write_response(&mut writer, &response).await?;
                // 版本不符无法继续通信，结束连接。
                return Ok(());
            }

            // 提取请求号，后续响应需要原样带回。
            let request_id = request.request_id;
            // 订阅请求需要切换为单向推送模式。
            if let Some(subscription) = self.handler.subscription(&request) {
                // 交给订阅循环，连接生命周期也随之转移。
                return self
                    .serve_subscription(&mut reader, &mut writer, request_id, subscription)
                    .await;
            }

            // 在超时约束下等待处理器返回响应。
            let mut response = match tokio::time::timeout(
                self.config.request_timeout,
                self.handler.handle(request),
            )
            .await
            {
                // 处理按时完成，直接采用其响应。
                Ok(response) => response,
                // 超时则返回可重试的超时错误。
                Err(_) => self.error_response(
                    request_id,
                    ErrorCode::ProtocolRequestTimeout,
                    "请求处理超时",
                    true,
                ),
            };

            // 强制把响应的协议版本改写为服务端当前版本。
            response.protocol_version = PROTOCOL_VERSION;
            // 强制回填请求号，确保客户端能对应上。
            response.request_id = request_id;
            // 以一行 NDJSON 写回响应。
            write_response(&mut writer, &response).await?;
        }
    }

    /// 长连接订阅：先写 ack，再按游标持续推送事件；客户端断开即结束。
    async fn serve_subscription<R, W>(
        &self,
        reader: &mut R,
        writer: &mut W,
        request_id: Uuid,
        subscription: Subscription,
    ) -> io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        // 取出处理器给出的 ack 准备补全元信息。
        let mut ack = subscription.ack;
        // 统一写入当前协议版本。
        ack.protocol_version = PROTOCOL_VERSION;
        // 回填请求号，便于客户端匹配订阅请求。
        ack.request_id = request_id;
        // 先写订阅确认响应；同样受写超时保护，避免慢消费者拖住连接。
        tokio::time::timeout(SUBSCRIBE_WRITE_TIMEOUT, write_response(writer, &ack))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "订阅确认写超时"))??;
        // 订阅被拒绝时不再进入推送循环。
        if !ack.ok {
            // 直接结束连接。
            return Ok(());
        }

        // 推送游标从处理器给出的起始位置开始。
        let mut cursor = subscription.after_sequence;
        // 以固定间隔轮询新事件。
        let mut ticker = tokio::time::interval(Duration::from_millis(200));
        // 落后时跳过积压的 tick，避免突发补发。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // 推送循环：定时取事件，同时监听客户端是否断开。
        loop {
            // 同时等待定时器与读事件，任一先就绪即处理。
            tokio::select! {
                // 到点后拉取并推送一批事件。
                _ = ticker.tick() => {
                    // 按当前游标与页大小查询新事件。
                    let events = self.handler.poll_events(cursor, subscription.limit);
                    // 有事件时把游标推进到最后一条的序号。
                    if let Some(last) = events.last() {
                        cursor = last.sequence;
                    }
                    // 逐条写出事件。
                    for event in &events {
                        // 克隆以便补全协议版本。
                        let mut event = event.clone();
                        // 统一写入当前协议版本。
                        event.protocol_version = PROTOCOL_VERSION;
                        // 单条写超时（P2）：慢消费者读不动时断开，释放连接槽位。
                        let result = tokio::time::timeout(
                            SUBSCRIBE_WRITE_TIMEOUT,
                            write_event(writer, &event),
                        )
                        .await;
                        // 写超时按连接不可用处理，直接结束订阅。
                        match result {
                            Ok(inner) => inner?,
                            Err(_) => return Ok(()),
                        }
                    }
                }
                // 客户端发来任何数据或 EOF 都视为断开。
                _ = reader.fill_buf() => {
                    // 订阅连接不再接受普通请求；收到数据或 EOF 均视为断开。
                    return Ok(());
                }
            }
        }
    }

    // 构造带追踪信息的协议级错误响应。
    fn error_response(
        &self,
        request_id: Uuid,
        code: ErrorCode,
        message: &str,
        retryable: bool,
    ) -> ResponseEnvelope {
        // 为本次错误生成新的追踪号。
        let trace_id = Uuid::new_v4();
        // 记录错误发生时刻。
        let occurred_at: TimestampMs = now_millis();
        // 组装标准错误对象并附着日志切片。
        let error = ErrorObject::new(
            code,
            message,
            ErrorSeverity::Error,
            retryable,
            ErrorContext {
                trace_id,
                request_id,
                occurred_at,
            },
            LogSlice::empty(trace_id, self.config.log_file.clone()),
        );
        // 用错误对象生成失败响应。
        ResponseEnvelope::failure(request_id, error)
    }
}

// 把响应编码为一行 NDJSON 并立即刷新到底层流。
// 出站消息同样受 10 MiB 限额约束（P0-2）：超限不发送原响应，改发
// `PROTOCOL.RESPONSE_TOO_LARGE` 错误响应，避免超大响应撑爆客户端读取。
async fn write_response<W>(writer: &mut W, response: &ResponseEnvelope) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    // 行编码失败统一转为 IO 错误。
    let mut encoded = encode_line(response).map_err(io::Error::other)?;
    // 出站超限时改发错误响应，保住请求号关联。
    if encoded.len() > MAX_MESSAGE_BYTES {
        // 用原请求号构造超限错误。
        let error = ErrorObject::new(
            ErrorCode::ProtocolResponseTooLarge,
            "响应超过单条消息上限",
            ErrorSeverity::Error,
            false,
            ErrorContext {
                trace_id: Uuid::nil(),
                request_id: response.request_id,
                occurred_at: now_millis(),
            },
            LogSlice::empty(Uuid::nil(), ""),
        );
        // 失败响应体积固定且很小，可安全发送。
        encoded = encode_line(&ResponseEnvelope::failure(response.request_id, error))
            .map_err(io::Error::other)?;
    }
    // 写出整行字节。
    writer.write_all(encoded.as_bytes()).await?;
    // 刷新缓冲，确保对端立即可见。
    writer.flush().await
}

// 把推送事件编码为一行 NDJSON 并立即刷新。
// 单条事件超限（P0-2）时丢弃该事件不推送，防止撑爆订阅端读取上限；
// 事件是尽力而为的增量通知，客户端可经 `system.get_events_since` 补拉。
async fn write_event<W>(writer: &mut W, event: &EventEnvelope) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    // 行编码失败统一转为 IO 错误。
    let encoded = encode_line(event).map_err(io::Error::other)?;
    // 超限事件直接跳过，不写入连接。
    if encoded.len() > MAX_MESSAGE_BYTES {
        // 返回成功但不推送，调用方游标照常前进。
        return Ok(());
    }
    // 写出整行字节。
    writer.write_all(encoded.as_bytes()).await?;
    // 刷新缓冲，确保事件及时送达。
    writer.flush().await
}

/// 无法完整解析信封时，尽量从原始 JSON 取回 `request_id` 关联错误响应。
fn best_effort_request_id(line: &[u8]) -> Option<Uuid> {
    // 直接把整行当作 JSON 解析，失败则放弃。
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    // 取出字符串形式的请求号并解析为 UUID。
    value
        .get("request_id")?
        .as_str()
        .and_then(|raw| Uuid::parse_str(raw).ok())
}

/// 读取一行，但累计长度不得超过 `max` 字节；超限立即报错。
async fn read_line_bounded<R>(reader: &mut R, max: usize, line: &mut Vec<u8>) -> io::Result<bool>
where
    R: AsyncBufRead + Unpin,
{
    // 复用缓冲区前先清空上一行内容。
    line.clear();
    // 循环累积，直到遇到换行或 EOF。
    loop {
        // 从底层读取可用的字节块。
        let buffer = reader.fill_buf().await?;
        // 空缓冲表示对端已关闭。
        if buffer.is_empty() {
            // 返回 false 表示没有更多数据。
            return Ok(false);
        }
        // 判断本块内是否含换行，并切片到换行为止。
        let (chunk, has_newline) = match buffer.iter().position(|byte| *byte == b'\n') {
            // 找到换行时只取到换行符为止。
            Some(index) => (&buffer[..=index], true),
            // 没有换行时整块都是本行内容。
            None => (buffer, false),
        };
        // 累计长度超过上限时立即失败。
        if line.len() + chunk.len() > max {
            // 用 InvalidData 表达消息超限，交由调用方回错误。
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "单条消息超过上限",
            ));
        }
        // 把本块内容追加到行缓冲。
        line.extend_from_slice(chunk);
        // 记录需要从底层消费的字节数。
        let consumed = chunk.len();
        // 通知缓冲读取器这些字节已处理。
        reader.consume(consumed);
        // 遇到换行说明一行读取完成。
        if has_newline {
            // 返回 true 表示得到完整一行。
            return Ok(true);
        }
    }
}

/// 绑定平台默认端点并接受连接。
#[cfg(windows)]
pub async fn serve_default<H>(handler: H, log_file: impl Into<String>) -> io::Result<()>
where
    H: Handler + 'static,
{
    // 命名管道专用类型，仅在 Windows 下引入。
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    // 服务端被多个连接任务共享。
    let server = Arc::new(IpcServer::new(handler, ServerConfig::new(log_file)));
    // 用信号量限制同时处理的连接数。
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    // 构造仅当前用户可访问的管道安全属性。
    let mut security = crate::platform::windows::PipeSecurity::current_user()?;

    // 按当前安全属性创建一个命名管道实例。
    fn create_pipe(
        security: &mut crate::platform::windows::PipeSecurity,
    ) -> io::Result<NamedPipeServer> {
        // 命名管道仅当前用户可连接（安全描述符随创建生效）。
        unsafe {
            // 使用原始安全属性指针创建管道，端点名取自平台常量。
            ServerOptions::new().create_with_security_attributes_raw(
                crate::platform::windows::IPC_ENDPOINT_NAME,
                security.as_raw(),
            )
        }
    }

    // 始终保留一个监听实例：即使已接入连接占满并发名额，新客户端也不会看到
    // `ERROR_PIPE_BUSY`（231）。并发名额在任务内获取，接受循环本身不阻塞。
    let mut listener = create_pipe(&mut security)?;
    // 接受循环：每次接入一个客户端后立刻补建下一个监听实例。
    loop {
        // 阻塞等待客户端连接到当前监听实例。
        listener.connect().await?;
        // 把已连接的实例交给后续任务处理。
        let connected = listener;
        // 马上创建新的监听实例，保证端点始终可连。
        listener = create_pipe(&mut security)?;

        // 克隆共享服务端供新任务使用。
        let server = Arc::clone(&server);
        // 克隆信号量供新任务占用名额。
        let semaphore = Arc::clone(&semaphore);
        // 为每个连接启动独立异步任务。
        tokio::spawn(async move {
            // 超过并发上限时放弃该连接。
            let Ok(_permit) = semaphore.acquire_owned().await else {
                // 信号量关闭即直接退出任务。
                return;
            };
            // 连接处理结果不向上传播，错误仅结束本次连接。
            let _ = server.serve_connection(connected).await;
        });
    }
}

/// 绑定平台默认端点并接受连接。
#[cfg(target_os = "linux")]
pub async fn serve_default<H>(handler: H, log_file: impl Into<String>) -> io::Result<()>
where
    H: Handler + 'static,
{
    // 文件权限相关扩展 trait，仅 Unix 可用。
    use std::os::unix::fs::PermissionsExt;

    // 计算系统运行时目录下的套接字路径。
    let path = crate::platform::linux::ipc_endpoint_path();
    // 绑定 Unix 域套接字监听器。
    let listener = tokio::net::UnixListener::bind(&path)?;
    // 端点仅对当前用户开放（§9.4）。
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

    // 服务端被多个连接任务共享。
    let server = Arc::new(IpcServer::new(handler, ServerConfig::new(log_file)));
    // 用信号量限制同时处理的连接数。
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));

    // 接受循环。
    loop {
        // 先取得一个并发名额，再接受连接以实现背压。
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        // 等待客户端接入。
        let (stream, _) = listener.accept().await?;

        // 克隆共享服务端供新任务使用。
        let server = Arc::clone(&server);
        // 为每个连接启动独立异步任务。
        tokio::spawn(async move {
            // 名额随任务存活，任务结束自动归还。
            let _permit = permit;
            // 连接处理错误不向上传播。
            let _ = server.serve_connection(stream).await;
        });
    }
}

/// macOS 仅预留，首发不实现。
#[cfg(target_os = "macos")]
pub async fn serve_default<H>(_handler: H, _log_file: impl Into<String>) -> io::Result<()>
where
    H: Handler + 'static,
{
    // 明确返回不支持错误，避免静默失败。
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "macOS 平台尚未实现",
    ))
}

#[cfg(test)]
mod tests {
    // 引入被测模块内的类型与辅助函数。
    use super::*;

    // 测试用方法枚举、JSON Map 与按行读取扩展。
    use dev_kit_core::ipc::Method;
    use serde_json::Map;
    use tokio::io::AsyncBufReadExt;

    // 恒定返回 pong 的处理器。
    struct Echo;

    impl Handler for Echo {
        // 无论请求内容如何，都返回成功与 pong 标记。
        async fn handle(&self, request: RequestEnvelope) -> ResponseEnvelope {
            // 用原请求号构造成功响应。
            ResponseEnvelope::success(request.request_id, serde_json::json!({ "pong": true }))
        }
    }

    // 故意延迟响应的处理器，用于触发超时。
    struct Slow;

    impl Handler for Slow {
        // 先睡 50 毫秒再返回，模拟处理缓慢。
        async fn handle(&self, request: RequestEnvelope) -> ResponseEnvelope {
            // 延迟超过测试配置的超时阈值。
            tokio::time::sleep(Duration::from_millis(50)).await;
            // 返回空结果的成功响应。
            ResponseEnvelope::success(request.request_id, serde_json::json!({}))
        }
    }

    // 支持订阅并推送少量事件的处理器。
    struct Pushy;

    impl Handler for Pushy {
        // 普通请求一律返回空结果的成功响应。
        async fn handle(&self, request: RequestEnvelope) -> ResponseEnvelope {
            // 用原请求号构造成功响应。
            ResponseEnvelope::success(request.request_id, serde_json::json!({}))
        }

        // 仅对 system.subscribe 建立订阅。
        fn subscription(&self, request: &RequestEnvelope) -> Option<Subscription> {
            // 方法匹配时返回订阅描述，否则为空。
            (request.method == Method::SystemSubscribe).then(|| Subscription {
                ack: ResponseEnvelope::success(
                    request.request_id,
                    serde_json::json!({ "subscribed": true, "after_sequence": 0 }),
                ),
                after_sequence: 0,
                limit: 10,
            })
        }

        // 游标小于 2 时每次生成一条递增序号的事件。
        fn poll_events(&self, after_sequence: u64, _limit: usize) -> Vec<EventEnvelope> {
            // 前两条之后不再产生事件，便于测试自然停止。
            if after_sequence < 2 {
                // 返回序号为游标加一的事件。
                vec![EventEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    sequence: after_sequence + 1,
                    event: "state_changed".to_owned(),
                    timestamp: 1,
                    payload: serde_json::Map::new(),
                }]
            } else {
                // 游标已到末尾，返回空列表。
                Vec::new()
            }
        }
    }

    // 测试用配置：较小消息上限与真实超时。
    fn test_config() -> ServerConfig {
        // 组装便于触发超限场景的配置。
        ServerConfig {
            max_message_bytes: 4096,
            request_timeout: Duration::from_secs(30),
            log_file: "logs/application/test.log".to_owned(),
        }
    }

    // 构造指定方法与协议版本的请求信封。
    fn request(method: Method, protocol_version: u16) -> RequestEnvelope {
        // 使用空参数与随机请求号。
        RequestEnvelope {
            protocol_version,
            request_id: Uuid::new_v4(),
            method,
            params: Map::new(),
        }
    }

    // 从缓冲读取器中读取一行并解码为响应信封。
    async fn read_response<R: AsyncRead + Unpin>(
        reader: &mut BufReader<R>,
    ) -> Option<ResponseEnvelope> {
        // 准备一行文本缓冲。
        let mut line = String::new();
        // 读取一行，测试中直接展开错误。
        let read = reader.read_line(&mut line).await.unwrap();
        // 读到 0 字节说明对端已关闭。
        if read == 0 {
            // 无响应可返回。
            return None;
        }
        // 解码该行，格式错误在测试中直接 panic。
        Some(decode_line(&line).unwrap())
    }

    // 校验一次请求对应一行 NDJSON 响应。
    #[tokio::test]
    async fn replies_one_ndjson_line_per_request() {
        // 创建一对内存双工流模拟客户端与服务端。
        let (client, server) = tokio::io::duplex(4096);
        // 启动服务端任务处理该连接。
        let server_task = tokio::spawn(async move {
            // 用 Echo 处理器跑单连接循环。
            IpcServer::new(Echo, test_config())
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 客户端也拆成读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 构造 ping 请求。
        let request = request(Method::SystemPing, PROTOCOL_VERSION);
        // 编码为一行 NDJSON。
        let line = encode_line(&request).unwrap();
        // 写出请求行。
        write_half.write_all(line.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 读取并解码响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当成功。
        assert!(response.ok);
        // 请求号应被原样带回。
        assert_eq!(response.request_id, request.request_id);

        // 关闭读端，触发服务端 EOF 退出。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务正常结束。
        server_task.await.unwrap();
    }

    // 校验协议版本不符时回错误并断开连接。
    #[tokio::test]
    async fn rejects_unsupported_protocol_version_then_disconnects() {
        // 创建内存双工流。
        let (client, server) = tokio::io::duplex(4096);
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用 Echo 处理器跑单连接循环。
            IpcServer::new(Echo, test_config())
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 故意使用高一档的协议版本。
        let request = request(Method::SystemPing, PROTOCOL_VERSION + 1);
        // 编码为一行 NDJSON。
        let line = encode_line(&request).unwrap();
        // 写出请求行。
        write_half.write_all(line.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 读取并解码响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为协议版本不支持。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ProtocolVersionUnsupported
        );
        // 连接应随后关闭，读不到更多响应。
        assert!(read_response(&mut reader).await.is_none());
        // 关闭读端。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务结束。
        server_task.await.unwrap();
    }

    // 校验处理器超时后返回超时错误。
    #[tokio::test]
    async fn returns_timeout_error_when_handler_is_slow() {
        // 创建内存双工流。
        let (client, server) = tokio::io::duplex(4096);
        // 用极短超时覆盖默认配置。
        let config = ServerConfig {
            request_timeout: Duration::from_millis(5),
            ..test_config()
        };
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用慢处理器跑单连接循环。
            IpcServer::new(Slow, config)
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 构造并编码 ping 请求。
        let line = encode_line(&request(Method::SystemPing, PROTOCOL_VERSION)).unwrap();
        // 写出请求行。
        write_half.write_all(line.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 读取并解码响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为请求超时。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ProtocolRequestTimeout
        );

        // 关闭读端。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务，结果不作断言。
        let _ = server_task.await;
    }

    // 校验非法 JSON 会回错误并断开，且尽量带回请求号。
    #[tokio::test]
    async fn malformed_json_returns_error_then_disconnects() {
        // 创建内存双工流。
        let (client, server) = tokio::io::duplex(4096);
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用 Echo 处理器跑单连接循环。
            IpcServer::new(Echo, test_config())
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 预先生成请求号用于断言回带。
        let request_id = Uuid::new_v4();
        // 构造只有 request_id 的残缺 JSON 行。
        let payload = format!("{{\"request_id\":\"{request_id}\"}}\n");
        // 写出畸形请求。
        write_half.write_all(payload.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 读取并解码响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当失败。
        assert!(!response.ok);
        // 应尽力带回原始请求号。
        assert_eq!(response.request_id, request_id);
        // 错误码应为消息格式非法。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ProtocolMessageMalformed
        );
        // 随后连接关闭，无更多响应。
        assert!(read_response(&mut reader).await.is_none());

        // 关闭读端。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务结束。
        server_task.await.unwrap();
    }

    // 校验未知方法返回 METHOD_UNKNOWN 且连接保持可用（P1-1）。
    #[tokio::test]
    async fn unknown_method_returns_error_without_disconnect() {
        // 创建内存双工流。
        let (client, server) = tokio::io::duplex(4096);
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用 Echo 处理器跑单连接循环。
            IpcServer::new(Echo, test_config())
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 预先生成请求号用于断言回带。
        let request_id = Uuid::new_v4();
        // 构造未知方法名的合法请求行。
        let payload = format!(
            "{{\"protocol_version\":1,\"request_id\":\"{request_id}\",\"method\":\"service.explode\",\"params\":{{}}}}\n"
        );
        // 写出未知方法请求。
        write_half.write_all(payload.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 读取并解码响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当失败。
        assert!(!response.ok);
        // 请求号应被原样带回。
        assert_eq!(response.request_id, request_id);
        // 错误码应为未知方法。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ProtocolMethodUnknown
        );

        // 连接应保持可用：随后发一条正常 ping 请求。
        let ping = request(Method::SystemPing, PROTOCOL_VERSION);
        // 编码并写出 ping。
        let line = encode_line(&ping).unwrap();
        write_half.write_all(line.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();
        // 读取 ping 的响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当成功，证明连接未断开。
        assert!(response.ok);
        assert_eq!(response.request_id, ping.request_id);

        // 关闭读端。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务结束。
        server_task.await.unwrap();
    }

    // 校验 params 缺失的请求按空对象处理，不断连（P1-1）。
    #[tokio::test]
    async fn missing_params_is_treated_as_empty_object() {
        // 创建内存双工流。
        let (client, server) = tokio::io::duplex(4096);
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用 Echo 处理器跑单连接循环。
            IpcServer::new(Echo, test_config())
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 预先生成请求号用于断言回带。
        let request_id = Uuid::new_v4();
        // 构造缺 params 的合法请求行。
        let payload = format!(
            "{{\"protocol_version\":1,\"request_id\":\"{request_id}\",\"method\":\"system.ping\"}}\n"
        );
        // 写出请求。
        write_half.write_all(payload.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 读取并解码响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当成功（params 缺失视为空对象，不判畸形）。
        assert!(response.ok);
        assert_eq!(response.request_id, request_id);

        // 关闭读端。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务结束。
        server_task.await.unwrap();
    }

    // 校验订阅先回 ack 再推事件，客户端断开后结束。
    #[tokio::test]
    async fn subscribe_streams_ack_then_events_and_ends_on_disconnect() {
        // 创建内存双工流。
        let (client, server) = tokio::io::duplex(4096);
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用可推送事件的处理器跑单连接循环。
            IpcServer::new(Pushy, test_config())
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 构造并编码订阅请求。
        let line = encode_line(&request(Method::SystemSubscribe, PROTOCOL_VERSION)).unwrap();
        // 写出订阅请求。
        write_half.write_all(line.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 第一行应是订阅确认。
        let ack = read_response(&mut reader).await.unwrap();
        // ack 应当成功。
        assert!(ack.ok);
        // ack 中应带已订阅标记。
        assert_eq!(ack.result.unwrap()["subscribed"], true);

        // 依次校验推送的两条事件。
        for expected in 1..=2u64 {
            // 准备一行文本缓冲。
            let mut line = String::new();
            // 读取一行事件。
            let read = reader.read_line(&mut line).await.unwrap();
            // 必须读到内容。
            assert!(read > 0);
            // 解码为事件信封。
            let event: EventEnvelope = decode_line(&line).unwrap();
            // 序号应按顺序递增。
            assert_eq!(event.sequence, expected);
            // 事件应带上当前协议版本。
            assert_eq!(event.protocol_version, PROTOCOL_VERSION);
        }

        // 关闭读端，服务端随即感知断开。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 在限定时间内等待服务端任务退出。
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .unwrap()
            .unwrap();
    }

    // 校验超限消息会回错误并断开连接。
    #[tokio::test]
    async fn oversized_message_returns_error_then_disconnects() {
        // 创建内存双工流。
        let (client, server) = tokio::io::duplex(4096);
        // 用很小的消息上限覆盖默认配置。
        let config = ServerConfig {
            max_message_bytes: 32,
            ..test_config()
        };
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用 Echo 处理器跑单连接循环。
            IpcServer::new(Echo, config)
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 构造远超上限的无换行数据。
        let payload = "x".repeat(128);
        // 写出超限数据。
        write_half.write_all(payload.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 读取并解码错误响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为消息超限。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ProtocolMessageTooLarge
        );
        // 随后连接关闭，无更多响应。
        assert!(read_response(&mut reader).await.is_none());

        // 关闭读端。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务结束。
        server_task.await.unwrap();
    }

    // 返回超大响应的处理器，用于触发出站限额（P0-2）。
    struct Big;

    impl Handler for Big {
        // 无论请求内容如何，都返回超过单条消息上限的成功响应。
        async fn handle(&self, request: RequestEnvelope) -> ResponseEnvelope {
            // 构造超大结果体，编码后必然超过 10 MiB。
            ResponseEnvelope::success(
                request.request_id,
                serde_json::json!({ "blob": "x".repeat(MAX_MESSAGE_BYTES + 1024) }),
            )
        }
    }

    // 校验超大出站响应被替换为 PROTOCOL.RESPONSE_TOO_LARGE 错误（P0-2）。
    #[tokio::test]
    async fn oversized_response_is_replaced_with_error() {
        // 创建内存双工流；替换后的错误响应很小，缓冲无需太大。
        let (client, server) = tokio::io::duplex(4096);
        // 启动服务端任务。
        let server_task = tokio::spawn(async move {
            // 用 Big 处理器跑单连接循环。
            IpcServer::new(Big, test_config())
                .serve_connection(server)
                .await
                .unwrap();
        });

        // 拆分客户端读写两半。
        let (read_half, mut write_half) = tokio::io::split(client);
        // 构造 ping 请求。
        let request = request(Method::SystemPing, PROTOCOL_VERSION);
        // 编码为一行 NDJSON。
        let line = encode_line(&request).unwrap();
        // 写出请求行。
        write_half.write_all(line.as_bytes()).await.unwrap();
        // 刷新确保服务端读到。
        write_half.flush().await.unwrap();

        // 读取响应需要缓冲层。
        let mut reader = BufReader::new(read_half);
        // 应收到被替换后的错误响应。
        let response = read_response(&mut reader).await.unwrap();
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为响应超限。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ProtocolResponseTooLarge
        );
        // 请求号应原样保留。
        assert_eq!(response.request_id, request.request_id);

        // 关闭读端。
        drop(reader);
        // 关闭写端。
        drop(write_half);
        // 等待服务端任务结束。
        server_task.await.unwrap();
    }
}
