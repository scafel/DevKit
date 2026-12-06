//! 平台适配层：按编译目标分发到各操作系统的平台实现。
//!
//! 所属层：dev-kit-agent 底层适配模块，向上为单实例、IPC 服务与进程监督提供平台原语。
//!
//! 关键约束：只编译当前目标平台的子模块；未被实现的平台（macOS）仅保留目录占位，
//! 跨平台公共代码不得直接引用被 cfg 屏蔽的符号。

// Linux 首发实现：IPC 端点基于 Unix 域套接字。
#[cfg(target_os = "linux")]
pub mod linux;
// macOS 预留占位，当前不参与构建。
#[cfg(target_os = "macos")]
pub mod macos;
// Windows 首发实现：IPC 端点基于命名管道。
#[cfg(target_os = "windows")]
pub mod windows;
