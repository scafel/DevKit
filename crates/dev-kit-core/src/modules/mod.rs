//! 业务能力模块。
//!
//! 以模块形式留在 core 内，不按功能拆 crate（I-06）。
//! 各子模块当前均为骨架占位，后续承载发现、环境、导入、包管理与仓库能力。

// 声明各业务能力子模块，统一挂在 modules 之下。
// 目录扫描与候选发现。
pub mod discovery;
// 环境变量变更与回滚。
pub mod environment;
// 包导入与 staging。
pub mod import;
// 安装目录与版本管理。
pub mod package;
// 本地目录仓库扫描。
pub mod repository;
