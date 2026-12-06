//! 服务观测态、期望态与服务实体。

// 服务结构需要序列化与 UUID 主键。
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::TimestampMs;

/// 服务观测状态（`services.observed_state`），见 §10.1、§16.5。
///
/// `Running` 仅表示进程身份确认存活，健康态独立展示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum ServiceStatus {
    /// 确认停止。
    Stopped,
    /// 已发起启动，尚未确认。
    Starting,
    /// 进程身份确认存活。
    Running,
    /// 已发起 reload，尚未确认结果。
    Reloading,
    /// 已发起停止，尚未确认退出。
    Stopping,
    /// 启动、运行或停止失败。
    Failed,
    /// 无法可靠确认进程状态。
    Unknown,
}

impl ServiceStatus {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 观测状态使用 PascalCase 字符串。
        match self {
            Self::Stopped => "Stopped",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::Reloading => "Reloading",
            Self::Stopping => "Stopping",
            Self::Failed => "Failed",
            Self::Unknown => "Unknown",
        }
    }
}

/// 用户期望状态（`services.desired_state`），与观测态分开保存。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesiredState {
    /// 期望运行。
    Running,
    /// 期望停止。
    Stopped,
    /// 处于错误期望态。
    Error,
    /// 期望态未知。
    Unknown,
}

impl DesiredState {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 期望状态统一使用小写字符串。
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Error => "error",
            Self::Unknown => "unknown",
        }
    }
}

/// 受管服务，对应 `services`（§8.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    /// 服务主键。
    pub id: Uuid,
    /// 当前绑定的包版本。
    pub package_version_id: Uuid,
    /// 用户期望状态。
    pub desired_state: DesiredState,
    /// 实际观测状态。
    pub observed_state: ServiceStatus,
    /// 进程 PID，未运行时为空。
    pub pid: Option<u32>,
    /// 进程启动时间，Unix 毫秒。
    pub process_started_at: Option<TimestampMs>,
    /// 进程身份信息（创建时间、可执行文件路径、启动标识等），内容由平台层解析。
    pub process_identity: Option<String>,
    /// 最近一次退出码。
    pub last_exit_code: Option<i32>,
    /// 最后更新时间，Unix 毫秒。
    pub updated_at: TimestampMs,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_uses_pascal_case() {
        // 运行状态应序列化为 PascalCase。
        assert_eq!(
            serde_json::to_string(&ServiceStatus::Running).unwrap(),
            "\"Running\""
        );
        // 反序列化应还原未知状态。
        assert_eq!(
            serde_json::from_str::<ServiceStatus>("\"Unknown\"").unwrap(),
            ServiceStatus::Unknown
        );
        // as_str 应与存储值一致。
        assert_eq!(ServiceStatus::Reloading.as_str(), "Reloading");
    }

    #[test]
    fn desired_state_uses_lowercase() {
        // 逐一验证期望状态的存储字符串。
        for (state, expected) in [
            (DesiredState::Running, "running"),
            (DesiredState::Stopped, "stopped"),
            (DesiredState::Error, "error"),
            (DesiredState::Unknown, "unknown"),
        ] {
            // JSON 值应为带引号的小写字符串。
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{expected}\"")
            );
            // as_str 应与预期字符串一致。
            assert_eq!(state.as_str(), expected);
        }
    }
}
