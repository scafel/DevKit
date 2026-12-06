//! 通用 Linux 平台适配（首发）。
//!
//! 所属层：platform 平台适配层的 Linux 实现，供单实例与 IPC 服务调用。
//!
//! 关键约束：IPC 端点优先落在系统运行时目录，避免使用可被其他用户抢占的公共临时目录；
//! 发行版差异下沉到 `distro` 子模块。

// 国产发行版差异适配（当前仅占位）。
pub mod distro;

use std::path::PathBuf;

/// Agent IPC 端点路径（B14：优先使用系统运行时目录）。
pub fn ipc_endpoint_path() -> PathBuf {
    // 优先读取 XDG_RUNTIME_DIR，保证 socket 落在当前用户私有目录。
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    // 固定文件名便于客户端按约定路径连接。
    base.join("dev-kit-agent.sock")
}
