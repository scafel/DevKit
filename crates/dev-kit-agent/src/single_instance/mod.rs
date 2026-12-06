//! 单实例控制：保证同一安装目录下只有一个 Agent 实例（B16）。
//!
//! 所属层：dev-kit-agent 的进程入口控制层，在 bootstrap 阶段最先获取。
//!
//! - Windows：命名互斥体，名称按安装目录（可执行文件路径）散列隔离。
//! - Unix：软件所在目录下的 `dev-kit-agent.lock` 文件锁（`flock` 非阻塞独占）。
//!
//! 关键约束：拿锁失败时先通过 IPC 唤醒已有实例，再让本实例退出；守卫必须存活到进程结束。

use std::fmt;
use std::io;

use dev_kit_core::domain::{TimestampMs, Uuid, now_millis};
use dev_kit_core::error::{ErrorCode, ErrorContext, ErrorObject, ErrorSeverity, LogSlice};
use dev_kit_core::ipc::{PROTOCOL_VERSION, RequestEnvelope, encode_line};
use serde_json::Map;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::ipc_server::REQUEST_TIMEOUT;

// Unix 平台子模块：flock 文件锁实现。
#[cfg(unix)]
mod unix;
// Windows 平台子模块：命名互斥体实现。
#[cfg(windows)]
mod windows;

// Unix 平台对外导出统一的守卫与获取入口。
#[cfg(unix)]
pub use unix::{SingleInstanceGuard, acquire};
// Windows 平台对外导出统一的守卫与获取入口。
#[cfg(windows)]
pub use windows::{SingleInstanceGuard, acquire};

/// 锁文件名（Unix）。
#[cfg(unix)]
pub const LOCK_FILE_NAME: &str = "dev-kit-agent.lock";

/// 单实例获取失败原因。
#[derive(Debug)]
pub enum SingleInstanceError {
    /// 已有实例持有锁。
    Conflict,
    /// 文件/互斥体操作失败。
    Io(io::Error),
}

impl fmt::Display for SingleInstanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 冲突给固定提示，I/O 错误携带底层原因。
        match self {
            Self::Conflict => formatter.write_str("已有 Agent 实例持有单实例锁"),
            Self::Io(error) => write!(formatter, "单实例锁操作失败：{error}"),
        }
    }
}

impl std::error::Error for SingleInstanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // 只有 I/O 错误存在可追溯的底层错误源。
        match self {
            Self::Conflict => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// 构造单实例冲突错误对象，供日志与诊断使用。
pub fn conflict_error(request_id: Uuid) -> ErrorObject {
    // 为本次冲突生成独立追踪标识。
    let trace_id = Uuid::new_v4();
    // 记录冲突发生的时刻。
    let occurred_at: TimestampMs = now_millis();
    // 组装不可重试的冲突错误，并附带空日志切片占位。
    ErrorObject::new(
        ErrorCode::PlatformSingleInstanceConflict,
        "已有 Agent 实例持有单实例锁",
        ErrorSeverity::Error,
        false,
        ErrorContext {
            trace_id,
            request_id,
            occurred_at,
        },
        LogSlice::empty(trace_id, ""),
    )
}

/// 唤醒已有实例：连接默认端点并发送 `system.ping`。
#[cfg(windows)]
pub async fn wake_existing() -> io::Result<()> {
    // 以客户端身份连接命名管道端点。
    let stream = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(crate::platform::windows::IPC_ENDPOINT_NAME)?;
    // 复用统一握手逻辑发送 ping。
    send_ping(stream).await
}

/// 唤醒已有实例：连接默认端点并发送 `system.ping`。
#[cfg(target_os = "linux")]
pub async fn wake_existing() -> io::Result<()> {
    // 连接 Linux 下约定路径的 Unix 域套接字。
    let stream =
        tokio::net::UnixStream::connect(crate::platform::linux::ipc_endpoint_path()).await?;
    // 复用统一握手逻辑发送 ping。
    send_ping(stream).await
}

/// macOS 仅预留。
#[cfg(target_os = "macos")]
pub async fn wake_existing() -> io::Result<()> {
    // 平台尚未实现，直接返回不支持错误。
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "macOS 平台尚未实现",
    ))
}

/// 向已有实例发送一次 `system.ping` 并等待响应，确认其存活。
async fn send_ping<S>(stream: S) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 组装最小请求信封：系统 ping，无参数。
    let request = RequestEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request_id: Uuid::new_v4(),
        method: dev_kit_core::ipc::Method::SystemPing,
        params: Map::new(),
    };
    // 序列化为单行报文，便于按行协议传输。
    let line = encode_line(&request).map_err(io::Error::other)?;

    // 拆分读写半端，分别用于发送与接收。
    let (read_half, mut write_half) = tokio::io::split(stream);
    // 写出请求行。
    write_half.write_all(line.as_bytes()).await?;
    // 刷新缓冲确保数据真正送达对端。
    write_half.flush().await?;

    // 用缓冲读取器读取对端响应行。
    let mut reader = BufReader::new(read_half);
    let mut response = String::new();
    // 在超时范围内读取一行响应，超时即视为唤醒失败。
    tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut response))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "唤醒已有实例超时"))??;
    // 收到响应即认为已有实例存活。
    Ok(())
}

/// 安装目录（可执行文件所在目录）。
#[cfg(unix)]
pub(crate) fn install_dir() -> io::Result<std::path::PathBuf> {
    // 通过当前可执行文件路径定位安装目录。
    let executable = std::env::current_exe()?;
    // 取父目录作为安装目录，缺失时报错。
    executable
        .parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "无法定位 Agent 安装目录"))
}

/// 按安装目录生成 Windows 互斥体名，避免多份安装互相干扰。
#[cfg(windows)]
pub(crate) fn install_scoped_name() -> String {
    // 获取可执行文件路径；失败时用空路径兜底，仅影响隔离粒度。
    let executable = std::env::current_exe().unwrap_or_default();
    // FNV-1a 64 位初始偏移量。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    // 逐字节累积哈希，得到稳定的目录指纹。
    for byte in executable.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // 拼出带哈希后缀的本地互斥体名。
    format!("Local\\DevKitAgent_{hash:016x}")
}

#[cfg(test)]
mod tests {
    // 复用错误构造与错误码类型。
    use super::*;

    #[test]
    fn conflict_error_uses_single_instance_code() {
        // 用空请求标识构造冲突错误。
        let error = conflict_error(Uuid::nil());
        // 校验错误码固定为单实例冲突。
        assert_eq!(error.code, ErrorCode::PlatformSingleInstanceConflict);
        // 校验严重级别为 Error。
        assert_eq!(error.severity, ErrorSeverity::Error);
        // 冲突不可重试。
        assert!(!error.retryable);
    }
}
