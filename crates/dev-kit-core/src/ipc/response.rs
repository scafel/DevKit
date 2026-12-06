//! IPC 响应信封。
//!
//! 成功只带 `result`，失败只带 `error`；`warnings` 可与两者同时出现。

// 响应结构依赖序列化、JSON 值与 ID。
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::PROTOCOL_VERSION;
use crate::error::{ErrorObject, WarningObject};

/// 响应信封（§9.3，错误模型确认版）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    /// 协议版本。
    pub protocol_version: u16,
    /// 对应请求的 ID。
    pub request_id: Uuid,
    /// 是否成功。
    pub ok: bool,
    /// 成功结果，失败时省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// 错误对象，成功时省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
    /// 非致命的警告列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<WarningObject>,
}

impl ResponseEnvelope {
    /// 成功响应。
    pub fn success(request_id: Uuid, result: Value) -> Self {
        // 成功时只填充结果，错误置空。
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id,
            ok: true,
            result: Some(result),
            error: None,
            warnings: Vec::new(),
        }
    }

    /// 失败响应。
    pub fn failure(request_id: Uuid, error: ErrorObject) -> Self {
        // 失败时只填充错误，结果置空。
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id,
            ok: false,
            result: None,
            error: Some(error),
            warnings: Vec::new(),
        }
    }

    /// 追加警告；警告与成败互不影响。
    pub fn with_warnings(mut self, warnings: Vec<WarningObject>) -> Self {
        // 覆盖警告列表并返回自身。
        self.warnings = warnings;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{ErrorCode, ErrorContext, ErrorSeverity, LogSlice, WarningObject};

    #[test]
    fn success_has_result_and_no_error() {
        // 构造成功响应。
        let response =
            ResponseEnvelope::success(Uuid::nil(), serde_json::json!({ "accepted": true }));
        // 序列化检查字段。
        let json = serde_json::to_value(&response).unwrap();
        // ok 应为 true。
        assert_eq!(json["ok"], true);
        // 不应包含 error。
        assert!(json.get("error").is_none());
        // 结果内容应保留。
        assert_eq!(json["result"]["accepted"], true);
        // 空警告列表应被省略。
        assert!(json.get("warnings").is_none());
    }

    #[test]
    fn failure_has_error_and_warnings() {
        // 构造错误对象。
        let error = ErrorObject::new(
            ErrorCode::ServiceStopTimeout,
            "服务停止超时",
            ErrorSeverity::Error,
            false,
            ErrorContext {
                trace_id: Uuid::nil(),
                request_id: Uuid::nil(),
                occurred_at: 1_764_547_200_123,
            },
            LogSlice::empty(Uuid::nil(), "logs/application/2026-12-01.log"),
        );
        // 构造一条警告。
        let warning = WarningObject::new(
            ErrorCode::SecurityUntrustedSource,
            "来源不可信",
            1_764_547_200_123,
        );

        // 失败响应附带警告。
        let response = ResponseEnvelope::failure(Uuid::nil(), error).with_warnings(vec![warning]);
        // 序列化检查字段。
        let json = serde_json::to_value(&response).unwrap();
        // ok 应为 false。
        assert_eq!(json["ok"], false);
        // 不应包含 result。
        assert!(json.get("result").is_none());
        // 错误码应正确输出。
        assert_eq!(json["error"]["code"], "SERVICE.STOP_TIMEOUT");
        // 警告码应正确输出。
        assert_eq!(json["warnings"][0]["code"], "SECURITY.UNTRUSTED_SOURCE");
        // 协议版本应为当前版本。
        assert_eq!(json["protocol_version"], 1);
    }
}
