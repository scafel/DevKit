//! GUI 层内置的跨平台适配（I-06）。
//!
//! 所属层：GUI 展示层下的平台分支，只承载界面相关的平台差异。
//! 约束：数据仍经 IPC 从 Agent 获取，本模块不持有业务状态。
//! 首发：Windows 与通用 Linux；macOS 目录仅预留。

// Linux 平台适配入口。
#[cfg(target_os = "linux")]
pub mod linux;
// macOS 平台适配入口，首发不构建。
#[cfg(target_os = "macos")]
pub mod macos;
// Windows 平台适配入口。
#[cfg(target_os = "windows")]
pub mod windows;
