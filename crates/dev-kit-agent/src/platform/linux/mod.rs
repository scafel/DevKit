//! 通用 Linux 平台适配（首发）。
//!
//! 所属层：platform 平台适配层的 Linux 实现，供单实例与 IPC 服务调用。
//!
//! 关键约束：IPC 端点优先落在系统运行时目录，避免使用可被其他用户抢占的公共临时目录；
//! 发行版差异下沉到 `distro` 子模块。

// 国产发行版差异适配（当前仅占位）。
pub mod distro;

use std::path::PathBuf;

/// Agent IPC 端点路径（B14：优先使用系统运行时目录；定义下沉 core，NFR-008）。
pub fn ipc_endpoint_path() -> PathBuf {
    // 直接复用 core 的端点定义，保持服务端与客户端一致。
    match dev_kit_core::platform::endpoint::ipc_endpoint() {
        dev_kit_core::platform::endpoint::Endpoint::UnixSocket(path) => path,
        // Linux 构建下不可能出现命名管道端点。
        dev_kit_core::platform::endpoint::Endpoint::WindowsPipe(_) => unreachable!(),
    }
}
