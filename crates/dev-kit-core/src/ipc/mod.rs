//! IPC 协议：请求/响应/事件编解码、授权、限额与请求关联。
//!
//! 传输为 JSON over Named Pipe / Unix Domain Socket，帧格式为 NDJSON
//! （每行一条完整 JSON，B9）。事件流带单调递增 `sequence`，断线重连按
//! `system.get_events_since` 补拉（B11）。
//!
//! 错误对象结构见 `dev_kit_core::error`。

// 协议子模块：编解码、信封、方法名与响应。
// NDJSON 帧编解码。
mod codec;
// 请求与事件信封。
mod envelope;
// 方法名枚举。
mod method;
// 响应信封。
mod response;

// 仅对外暴露协议使用者需要的类型与函数。
pub use codec::{decode_line, encode_line};
pub use envelope::{EventEnvelope, RequestEnvelope, RequestParseError, parse_request_line};
pub use method::Method;
pub use response::ResponseEnvelope;

/// 当前 IPC 协议版本。
pub const PROTOCOL_VERSION: u16 = 1;
