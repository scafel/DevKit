//! 仓库与扫描状态。

// 仓库结构需要序列化、JSON 扫描结果与 UUID 主键。
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::TimestampMs;

/// 仓库扫描状态（`repositories.scan_state`），见 §8.2、§8.3。
///
/// `Partial` 表示扫描结果不完整，UI 与统计不得把它当作空仓库。
/// `Stale` 表示连续失败或长期未成功扫描，结果可能过期（契约 §3.6-9）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepositoryScanState {
    /// 正在扫描。
    Scanning,
    /// 扫描完整结束。
    Complete,
    /// 扫描部分成功，结果不完整。
    Partial,
    /// 扫描失败。
    Failed,
    /// 结果过期：连续 3 次失败，或超过 7 天未成功扫描。
    Stale,
}

impl RepositoryScanState {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 状态统一使用小写字符串。
        match self {
            Self::Scanning => "scanning",
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Stale => "stale",
        }
    }
}

/// 本地目录仓库，对应 `repositories`（§8.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Repository {
    /// 仓库主键。
    pub id: Uuid,
    /// 仓库名称。
    pub name: String,
    /// 仓库根目录路径。
    pub location: String,
    /// 是否启用扫描。
    pub enabled: bool,
    /// 最近一次扫描状态。
    pub scan_state: RepositoryScanState,
    /// 最近扫描时间，Unix 毫秒。
    pub last_scan_at: Option<TimestampMs>,
    /// 对应 `last_scan_result`：完整 JSON。
    pub last_scan_result: Option<Value>,
    /// 扫描得到的包数量。
    pub package_count: u64,
    /// 创建时间，Unix 毫秒。
    pub created_at: TimestampMs,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_state_uses_lowercase() {
        // 部分完成状态应序列化为小写。
        assert_eq!(
            serde_json::to_string(&RepositoryScanState::Partial).unwrap(),
            "\"partial\""
        );
        // 反序列化应还原失败状态。
        assert_eq!(
            serde_json::from_str::<RepositoryScanState>("\"failed\"").unwrap(),
            RepositoryScanState::Failed
        );
    }
}
