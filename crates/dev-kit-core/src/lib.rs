//! DevKit 通用核心层。
//!
//! 运行时由 `dev-kit-agent` 进程承载；GUI 不直接依赖本层的存储实现，
//! 全部数据访问经 IPC 完成（DC-03①）。本 crate 内部自带宽平台适配（I-06），
//! 不单独拆 platform crate；业务能力以模块形式留在 `modules` 中。
//!
//! 骨架阶段只固定模块边界与依赖方向，不包含任何业务逻辑。

// 统一导出核心层的全部一级模块，供 Agent 与其它 crate 按需引用。
// 应用用例编排层。
pub mod application;
// 归档解压与 staging 处理。
pub mod archive;
// 数据库访问层。
pub mod database;
// 纯数据类型领域模型。
pub mod domain;
// 错误对象与错误码。
pub mod error;
// IPC 协议与编解码。
pub mod ipc;
// 日志写入与脱敏。
pub mod logging;
// Manifest 清单解析。
pub mod manifest;
// 业务能力模块集合。
pub mod modules;
// 跨平台适配。
pub mod platform;
// 版本号自然比较。
pub mod version;
