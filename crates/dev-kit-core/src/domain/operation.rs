//! 异步操作记录。

// 操作记录需要序列化与 UUID 主键。
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::TimestampMs;

/// 操作类型（`operation_records.operation_type`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationType {
    /// 安装包版本。
    Install,
    /// 卸载包版本。
    Uninstall,
    /// 更新包版本。
    Update,
    /// 导入包。
    Import,
    /// 扫描仓库。
    Scan,
    /// 编辑配置。
    ConfigEdit,
    /// 启动服务。
    ServiceStart,
    /// 停止服务。
    ServiceStop,
    /// 重启服务。
    ServiceRestart,
    /// 重载服务。
    ServiceReload,
}

impl OperationType {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 分支与 serde 的 snake_case 重命名保持一致。
        match self {
            Self::Install => "install",
            Self::Uninstall => "uninstall",
            Self::Update => "update",
            Self::Import => "import",
            Self::Scan => "scan",
            Self::ConfigEdit => "config_edit",
            Self::ServiceStart => "service_start",
            Self::ServiceStop => "service_stop",
            Self::ServiceRestart => "service_restart",
            Self::ServiceReload => "service_reload",
        }
    }
}

/// 操作状态（`operation_records.status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperationStatus {
    /// 已创建但尚未开始。
    Pending,
    /// 正在执行。
    Running,
    /// 已成功完成。
    Succeeded,
    /// 执行失败。
    Failed,
    /// 被取消。
    Cancelled,
}

impl OperationStatus {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 状态统一使用小写字符串。
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 异步操作记录，对应 `operation_records`（§8.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationRecord {
    /// 操作主键。
    pub id: Uuid,
    /// 操作类型。
    pub operation_type: OperationType,
    /// 操作状态。
    pub status: OperationStatus,
    /// 关联服务（生命周期操作用）。
    pub service_id: Option<Uuid>,
    /// 开始时间，Unix 毫秒。
    pub started_at: TimestampMs,
    /// 结束时间，未结束时为空。
    pub finished_at: Option<TimestampMs>,
    /// 失败时的稳定错误码。
    pub error_code: Option<String>,
    /// 失败时的中文错误描述。
    pub error_message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_enums_match_storage_values() {
        // 配置编辑应序列化为 snake_case。
        assert_eq!(
            serde_json::to_string(&OperationType::ConfigEdit).unwrap(),
            "\"config_edit\""
        );
        // as_str 应与存储值一致。
        assert_eq!(OperationType::Uninstall.as_str(), "uninstall");
        // 服务启动应序列化为 snake_case。
        assert_eq!(
            serde_json::to_string(&OperationType::ServiceStart).unwrap(),
            "\"service_start\""
        );
        // 服务重载的 as_str 应为 service_reload。
        assert_eq!(OperationType::ServiceReload.as_str(), "service_reload");
        // 取消状态应序列化为小写。
        assert_eq!(
            serde_json::to_string(&OperationStatus::Cancelled).unwrap(),
            "\"cancelled\""
        );
        // 成功状态的 as_str 应为 succeeded。
        assert_eq!(OperationStatus::Succeeded.as_str(), "succeeded");
    }
}
