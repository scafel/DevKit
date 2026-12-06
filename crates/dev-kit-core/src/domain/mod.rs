//! 领域模型：包、版本、服务状态、事件、环境变量与操作记录。
//!
//! 只承载纯数据类型与规则，不发起 OS 调用，也不依赖 UI。
//! 实体主键、外键统一使用 UUID v4 字符串表示；所有时间字段为 Unix 毫秒整数。
//!
//! 字段取值已按 1.0.6 基线确认；未定义的协议层结构（IPC）不在此层出现。

// 各领域对象按主题拆分到子模块。
// 环境变量条目与作用域。
mod environment;
// 服务生命周期事件。
mod event;
// 异步操作记录。
mod operation;
// 包与包版本。
mod package;
// 仓库与扫描状态。
mod repository;
// 服务实体与状态。
mod service;

// 统一从本层重导出 UUID，调用方无需直接依赖 uuid crate。
pub use uuid::Uuid;

/// Unix 毫秒时间戳（UTC）。
pub type TimestampMs = i64;

/// 当前 Unix 毫秒时间戳。
pub fn now_millis() -> TimestampMs {
    // 仅本函数需要系统时间，局部导入避免顶层污染。
    use std::time::{SystemTime, UNIX_EPOCH};

    // 取当前时刻相对纪元的差值。
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as TimestampMs)
        .unwrap_or_default()
}

/// 严格解析 UUID v4 规范小写形式（契约卷首约定，P1-4）。
///
/// 实体 id 统一要求 **UUID v4 规范小写**字符串：大写、无连字符、
/// 非 v4 版本或非规范写法一律拒绝，调用方据此返回
/// `VALIDATION.UUID_INVALID`。
pub fn parse_uuid_v4_canonical(raw: &str) -> Option<Uuid> {
    // 先按通用规则解析，失败即拒绝。
    let parsed = Uuid::parse_str(raw).ok()?;
    // 必须与规范小写形式逐字一致（同时排除大写与无连字符写法）。
    if parsed.to_string() != raw {
        return None;
    }
    // 版本必须是 v4（uuid crate 中 v4 的变体名为 Random）。
    if parsed.get_version() != Some(uuid::Version::Random) {
        return None;
    }
    Some(parsed)
}

// 对外重导出各领域对象，形成扁平的使用入口。
pub use environment::{EnvironmentEntry, EnvironmentScope};
pub use event::{EventSeverity, ServiceEvent, ServiceEventType};
pub use operation::{OperationRecord, OperationStatus, OperationType};
pub use package::{
    Package, PackageCategory, PackageSourceType, PackageVersion, PackageVersionStatus,
};
pub use repository::{Repository, RepositoryScanState};
pub use service::{DesiredState, Service, ServiceStatus};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_uuid_v4_canonical_accepts_only_canonical_v4() {
        // 规范小写 v4 应解析成功。
        let raw = "3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f";
        assert!(parse_uuid_v4_canonical(raw).is_some());
        // 大写形式应被拒绝。
        assert!(parse_uuid_v4_canonical(
            "3F6F2F8E-6F1B-4F0F-9F8E-1A2B3C4D5E6F"
        )
        .is_none());
        // 无连字符形式应被拒绝。
        assert!(parse_uuid_v4_canonical("3f6f2f8e6f1b4f0f9f8e1a2b3c4d5e6f").is_none());
        // nil（非 v4）应被拒绝。
        assert!(parse_uuid_v4_canonical("00000000-0000-0000-0000-000000000000").is_none());
        // 非法字符串应被拒绝。
        assert!(parse_uuid_v4_canonical("not-a-uuid").is_none());
    }
}
