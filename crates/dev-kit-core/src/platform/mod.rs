//! 本层内置的跨平台适配（I-06 / NFR-008）。
//!
//! 首发：Windows 与通用 Linux；macOS 目录仅预留，不参与首发构建。
//! 跨端共用的平台原语（IPC 端点、进程身份）统一收拢在本层，
//! Agent 与 GUI 均从这里引用，避免两端各自硬编码。

// IPC 端点定义（命名管道 / 域套接字路径的单一事实来源）。
pub mod endpoint;
// 进程身份捕获与核验（Windows/Linux 指纹的单一事实来源）。
pub mod process;

// 仅在对应目标系统上编译该平台的适配模块。
// Linux 平台适配入口。
#[cfg(target_os = "linux")]
pub mod linux;
// macOS 平台适配入口（预留）。
#[cfg(target_os = "macos")]
pub mod macos;
// Windows 平台适配入口。
#[cfg(target_os = "windows")]
pub mod windows;
