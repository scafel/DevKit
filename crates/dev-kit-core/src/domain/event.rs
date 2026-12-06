//! 服务生命周期事件。

// 事件结构需要序列化、JSON 细节与 UUID 主键。
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::TimestampMs;

/// 事件类型（`service_events.event_type`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceEventType {
    /// 观测状态发生变化。
    StateChanged,
    /// 收到启动请求。
    StartRequested,
    /// 收到停止请求。
    StopRequested,
    /// 健康检查失败。
    HealthFailed,
    /// 运行期错误。
    Error,
    /// 用户主动操作。
    UserAction,
}

impl ServiceEventType {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 分支与 serde 的 snake_case 重命名保持一致。
        match self {
            Self::StateChanged => "state_changed",
            Self::StartRequested => "start_requested",
            Self::StopRequested => "stop_requested",
            Self::HealthFailed => "health_failed",
            Self::Error => "error",
            Self::UserAction => "user_action",
        }
    }
}

/// 事件级别（`service_events.severity`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventSeverity {
    /// 普通信息。
    Info,
    /// 警告。
    Warn,
    /// 错误。
    Error,
}

impl EventSeverity {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 级别统一使用小写字符串。
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// 服务生命周期事件，对应 `service_events`（§8.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceEvent {
    /// 事件主键。
    pub id: Uuid,
    /// 关联服务。
    pub service_id: Uuid,
    /// 关联包版本。
    pub package_version_id: Uuid,
    /// 事件类型。
    pub event_type: ServiceEventType,
    /// 事件级别。
    pub severity: EventSeverity,
    /// 事件时间，Unix 毫秒。
    pub timestamp: TimestampMs,
    /// 事件描述。
    pub message: String,
    /// 进程退出码，仅退出类事件有值。
    pub exit_code: Option<i32>,
    /// 对应 `details_json`：完整 JSON 文本。
    pub details: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_enums_match_storage_values() {
        // 状态变化事件应序列化为 snake_case。
        assert_eq!(
            serde_json::to_string(&ServiceEventType::StateChanged).unwrap(),
            "\"state_changed\""
        );
        // 用户操作事件应序列化为 snake_case。
        assert_eq!(
            serde_json::to_string(&ServiceEventType::UserAction).unwrap(),
            "\"user_action\""
        );
        // as_str 应与存储值一致。
        assert_eq!(ServiceEventType::HealthFailed.as_str(), "health_failed");
        // 警告级别应序列化为小写。
        assert_eq!(
            serde_json::to_string(&EventSeverity::Warn).unwrap(),
            "\"warn\""
        );
        // 错误级别的 as_str 应为 error。
        assert_eq!(EventSeverity::Error.as_str(), "error");
    }

    #[test]
    fn event_uses_uuid_and_millis() {
        // 构造一个最小事件对象。
        let event = ServiceEvent {
            id: Uuid::nil(),
            service_id: Uuid::nil(),
            package_version_id: Uuid::nil(),
            event_type: ServiceEventType::Error,
            severity: EventSeverity::Error,
            timestamp: 1_700_000_000_000,
            message: "boom".to_owned(),
            exit_code: Some(1),
            details: None,
        };

        // 序列化后检查关键字段。
        let json = serde_json::to_value(&event).unwrap();
        // UUID 应输出标准连字符字符串。
        assert_eq!(json["id"], "00000000-0000-0000-0000-000000000000");
        // 时间戳应保持毫秒整数。
        assert_eq!(json["timestamp"], 1_700_000_000_000_i64);
    }
}
