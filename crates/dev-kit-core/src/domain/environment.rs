//! 环境变量条目与作用域。

// 环境变量条目需要序列化与 UUID 主键。
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::TimestampMs;

/// 环境变量作用域（DC-06）：Process / Application / User / 项目级，不含 System。
///
/// 参数值可能包含敏感信息，日志与诊断包不得原样输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentScope {
    /// 仅对受管进程生效。
    Process,
    /// 对 DevKit 应用自身生效。
    Application,
    /// 写入当前用户级环境。
    User,
    /// 绑定当前激活的项目。
    Project,
}

impl EnvironmentScope {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 分支与 serde 的小写重命名保持一致。
        match self {
            Self::Process => "process",
            Self::Application => "application",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// 环境变量条目，对应 `environment_entries`（§8.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentEntry {
    /// 条目主键。
    pub id: Uuid,
    /// 来源包版本。
    pub package_version_id: Uuid,
    /// 变量作用域。
    pub scope: EnvironmentScope,
    /// 变量名。
    pub variable_name: String,
    /// 变量值，可能含敏感信息。
    pub value: String,
    /// 是否由 DevKit 托管，决定能否自动回滚。
    pub managed_by_app: bool,
    /// 创建时间，Unix 毫秒。
    pub created_at: TimestampMs,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_uses_lowercase() {
        // 逐一验证作用域的序列化形式与 as_str 结果。
        for (scope, expected) in [
            (EnvironmentScope::Process, "process"),
            (EnvironmentScope::Application, "application"),
            (EnvironmentScope::User, "user"),
            (EnvironmentScope::Project, "project"),
        ] {
            // JSON 值应为带引号的小写字符串。
            assert_eq!(
                serde_json::to_string(&scope).unwrap(),
                format!("\"{expected}\"")
            );
            // as_str 应与预期字符串一致。
            assert_eq!(scope.as_str(), expected);
        }
    }
}
