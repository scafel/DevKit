//! IPC 端点定义：Agent 服务端与 GUI 客户端的单一事实来源（NFR-008）。
//!
//! 两端都从这里取端点，避免命名管道名与套接字路径各自硬编码而漂移。

// 路径类型用于 Unix 域套接字端点。
use std::path::PathBuf;

/// Windows 命名管道端点名（`\\.\pipe\dev-kit-agent`）。
#[cfg(windows)]
pub const PIPE_NAME: &str = r"\\.\pipe\dev-kit-agent";

/// IPC 端点：Windows 命名管道名或 Unix 域套接字路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// Windows 命名管道。
    WindowsPipe(&'static str),
    /// Unix 域套接字文件路径。
    UnixSocket(PathBuf),
}

/// 当前平台的 Agent IPC 端点。
pub fn ipc_endpoint() -> Endpoint {
    // Windows 走命名管道。
    #[cfg(windows)]
    {
        Endpoint::WindowsPipe(PIPE_NAME)
    }
    // Unix（Linux/macOS）走域套接字。
    #[cfg(unix)]
    {
        Endpoint::UnixSocket(unix_socket_path())
    }
    // 其余平台不参与首发构建。
    #[cfg(not(any(windows, unix)))]
    {
        compile_error!("DevKit 不支持当前目标平台");
    }
}

// Unix 域套接字路径：优先 XDG_RUNTIME_DIR，缺失时退回系统临时目录（B14）。
#[cfg(unix)]
fn unix_socket_path() -> PathBuf {
    // 优先读取 XDG_RUNTIME_DIR，保证 socket 落在当前用户私有目录。
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        // 固定文件名便于客户端按约定路径连接。
        .join("dev-kit-agent.sock")
}

#[cfg(test)]
mod tests {
    use super::{Endpoint, ipc_endpoint};

    // 端点定义在各平台都能取得且形状正确。
    #[test]
    fn endpoint_has_expected_shape() {
        match ipc_endpoint() {
            // Windows 端点必须是命名管道名。
            Endpoint::WindowsPipe(name) => assert!(name.starts_with("\\\\.\\pipe\\")),
            // Unix 端点必须落在某个基础目录下且文件名固定。
            Endpoint::UnixSocket(path) => {
                assert!(path.ends_with("dev-kit-agent.sock"));
            }
        }
    }
}
