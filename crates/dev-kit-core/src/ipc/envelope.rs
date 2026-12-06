//! IPC 请求与事件信封。
//!
//! 帧格式为 NDJSON：每条消息是一行 JSON（B9），此处只定义消息结构。

// 序列化依赖与方法名、时间戳类型。
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::Method;
use crate::domain::TimestampMs;

/// 请求信封（§9.3）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    /// 协议版本；不受支持时由 Agent 返回版本错误。
    pub protocol_version: u16,
    /// 请求标识，UUID v4；响应用同一值关联。
    pub request_id: Uuid,
    /// 请求方法名。
    pub method: Method,
    /// 方法参数，必须是有界对象；由各方法重新校验，不信任客户端。
    /// 字段缺失时按契约 §1.5 视为空对象（P1-1）。
    #[serde(default)]
    pub params: Map<String, Value>,
}

/// 请求行两阶段解析失败原因（P1-1）。
///
/// 服务端据此分流：`UnknownMethod` 返回 `PROTOCOL.METHOD_UNKNOWN`
/// 且**不断连**；`Malformed` 才按 `PROTOCOL.MESSAGE_MALFORMED` 断开；
/// `InvalidRequestId` 返回 `VALIDATION.UUID_INVALID` 且不断连（P1-4）。
#[derive(Debug, Clone, PartialEq)]
pub enum RequestParseError {
    /// JSON 非法或字段类型不符（含 request_id 缺失/无法解析）。
    Malformed,
    /// 方法名未注册；携带尽力解析出的请求号与原始方法名。
    UnknownMethod {
        /// 尽力解析出的请求号，用于错误响应关联。
        request_id: Uuid,
        /// 原始方法名字符串。
        method: String,
    },
    /// `request_id` 违反 UUID v4 规范小写约定（卷首约定）。
    InvalidRequestId {
        /// 尽力解析出的请求号，用于错误响应关联。
        request_id: Uuid,
    },
}

/// 两阶段解析一行请求（P1-1）。
///
/// 先按宽松结构取字段（`params` 缺省为空对象），再把方法名解析为
/// [`Method`]；未知方法名单独分流，不与格式非法混淆。`request_id`
/// 按卷首约定校验 UUID v4 规范小写（P1-4），违规单独分流。
pub fn parse_request_line(text: &str) -> Result<RequestEnvelope, RequestParseError> {
    // 宽松中间结构：method/request_id 保留原始字符串以便分流校验。
    #[derive(Deserialize)]
    struct RawRequest {
        // 协议版本。
        protocol_version: u16,
        // 请求标识原始字符串。
        request_id: String,
        // 原始方法名字符串。
        method: String,
        // 参数缺失视为空对象。
        #[serde(default)]
        params: Map<String, Value>,
    }

    // 结构/类型非法一律归为格式非法。
    let raw: RawRequest = serde_json::from_str(text).map_err(|_| RequestParseError::Malformed)?;
    // 请求号必须是 UUID v4 规范小写；违规分流并尽力带回可解析的请求号。
    let request_id = match crate::domain::parse_uuid_v4_canonical(&raw.request_id) {
        Some(request_id) => request_id,
        None => {
            // 尽力按宽松规则解析以关联错误响应。
            let best_effort = Uuid::parse_str(&raw.request_id).unwrap_or_else(|_| Uuid::nil());
            return Err(RequestParseError::InvalidRequestId {
                request_id: best_effort,
            });
        }
    };
    // 方法名未注册时分流为未知方法。
    let method = Method::from_str_name(&raw.method).ok_or(RequestParseError::UnknownMethod {
        request_id,
        method: raw.method,
    })?;
    // 组装类型化请求信封。
    Ok(RequestEnvelope {
        protocol_version: raw.protocol_version,
        request_id,
        method,
        params: raw.params,
    })
}

/// 事件信封（§9.3，B11 增加 `sequence`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// 协议版本。
    pub protocol_version: u16,
    /// 单调递增事件序号；用于断线重连后按 `system.get_events_since` 补拉。
    pub sequence: u64,
    /// 事件名，已定义的有 `service.status_changed`。
    pub event: String,
    /// 事件时间，Unix 毫秒（A7）。
    pub timestamp: TimestampMs,
    /// 事件负载，为有界 JSON 对象。
    pub payload: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_matches_documented_example() {
        // 文档中的请求示例原文。
        let raw = r#"{
            "protocol_version": 1,
            "request_id": "3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f",
            "method": "service.start",
            "params": { "service_id": "redis", "version": "7.4.0" }
        }"#;

        // 反序列化应得到请求信封。
        let request: RequestEnvelope = serde_json::from_str(raw).unwrap();
        // 方法名应解析为启动服务。
        assert_eq!(request.method, Method::ServiceStart);
        // 参数中的服务 ID 应保留。
        assert_eq!(request.params["service_id"], "redis");
    }

    #[test]
    fn request_params_missing_defaults_to_empty_object() {
        // 契约 §1.5：params 缺失视为空对象，不判畸形。
        let raw = r#"{
            "protocol_version": 1,
            "request_id": "3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f",
            "method": "system.ping"
        }"#;
        // 解析应成功且参数为空。
        let request: RequestEnvelope = serde_json::from_str(raw).unwrap();
        // params 应为空对象。
        assert!(request.params.is_empty());
    }

    #[test]
    fn parse_request_line_splits_unknown_method_from_malformed() {
        // 已知方法名应正常解析。
        let ok = parse_request_line(
            r#"{"protocol_version":1,"request_id":"3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f","method":"service.start"}"#,
        )
        .unwrap();
        // 方法应为启动服务，params 缺省为空。
        assert_eq!(ok.method, Method::ServiceStart);
        assert!(ok.params.is_empty());

        // 未知方法名应分流为 UnknownMethod 并带回请求号。
        let error = parse_request_line(
            r#"{"protocol_version":1,"request_id":"3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f","method":"service.explode"}"#,
        )
        .unwrap_err();
        // 校验分流结果。
        assert_eq!(
            error,
            RequestParseError::UnknownMethod {
                request_id: Uuid::parse_str("3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f").unwrap(),
                method: "service.explode".to_owned(),
            }
        );

        // 结构非法（缺 request_id）应归为 Malformed。
        let error = parse_request_line(r#"{"protocol_version":1,"method":"service.start"}"#)
            .unwrap_err();
        assert_eq!(error, RequestParseError::Malformed);

        // 非 JSON 同样归为 Malformed。
        let error = parse_request_line("not json").unwrap_err();
        assert_eq!(error, RequestParseError::Malformed);

        // request_id 非 v4 规范小写应分流为 InvalidRequestId（P1-4）。
        let error = parse_request_line(
            r#"{"protocol_version":1,"request_id":"3F6F2F8E-6F1B-4F0F-9F8E-1A2B3C4D5E6F","method":"service.start"}"#,
        )
        .unwrap_err();
        // 尽力带回可解析的请求号（大小写不影响解析）。
        assert_eq!(
            error,
            RequestParseError::InvalidRequestId {
                request_id: Uuid::parse_str("3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f").unwrap(),
            }
        );
    }

    #[test]
    fn event_carries_sequence_and_millis() {
        // 构造一个带序号与毫秒时间的事件。
        let event = EventEnvelope {
            protocol_version: 1,
            sequence: 42,
            event: "service.status_changed".to_owned(),
            timestamp: 1_764_547_200_123,
            payload: Map::from_iter([("status".to_owned(), Value::from("Running"))]),
        };

        // 序列化后检查关键字段。
        let json = serde_json::to_value(&event).unwrap();
        // 序号应原样保留。
        assert_eq!(json["sequence"], 42);
        // 时间戳应以毫秒整数输出。
        assert_eq!(json["timestamp"], 1_764_547_200_123_i64);
        // 事件名应原样保留。
        assert_eq!(json["event"], "service.status_changed");
    }
}
