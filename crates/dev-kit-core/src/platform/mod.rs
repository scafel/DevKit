//! 本层内置的跨平台适配（I-06）。
//!
//! 首发：Windows 与通用 Linux；macOS 目录仅预留，不参与首发构建。
//! 每个 crate 层自带自身所需的平台适配，不单独拆 platform crate。
//!
//! 骨架阶段只按目标 OS 选择子模块，具体能力待各平台实现补齐。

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
