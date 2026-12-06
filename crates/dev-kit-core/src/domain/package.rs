//! 包、包版本及其分类与状态。

// 领域对象需要序列化与 UUID 主键。
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::TimestampMs;

/// 包分类，取值来自 Manifest 的 `package.category`。
///
/// TOML 与数据库均使用小写字符串（`sdk` / `service`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageCategory {
    /// SDK 类包。
    Sdk,
    /// 服务类包。
    Service,
}

impl PackageCategory {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 分类统一使用小写字符串。
        match self {
            Self::Sdk => "sdk",
            Self::Service => "service",
        }
    }
}

/// 包版本的来源类型，对应 `package_versions.source_type`（§8.2）。
///
/// 本期仅本地目录仓库（C 方案），不包含远程来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageSourceType {
    /// 本地目录来源。
    Local,
    /// 压缩包来源。
    Archive,
    /// 自动发现来源。
    Discovery,
}

impl PackageSourceType {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 来源类型统一使用小写字符串。
        match self {
            Self::Local => "local",
            Self::Archive => "archive",
            Self::Discovery => "discovery",
        }
    }
}

/// 包版本状态，对应 `package_versions.status`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageVersionStatus {
    /// 已在仓库/来源中可见，但尚未下载或解压。
    Available,
    /// 已下载（归档场景），尚未登记安装。
    Downloaded,
    /// 已安装并登记。
    Installed,
    /// 下载、解压或登记失败。
    Failed,
    /// 已移除，仅保留记录。
    Removed,
}

impl PackageVersionStatus {
    /// 数据库中保存的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 状态统一使用小写字符串。
        match self {
            Self::Available => "available",
            Self::Downloaded => "downloaded",
            Self::Installed => "installed",
            Self::Failed => "failed",
            Self::Removed => "removed",
        }
    }
}

/// 派生缓存：包级信息，对应 `packages`（§8.2）。
///
/// 以 Manifest 为唯一事实源，字段冲突时以 Manifest 为准并重建缓存。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Package {
    /// 缓存记录主键。
    pub id: Uuid,
    /// 来源仓库标识；非仓库来源为空。
    pub source_id: Option<Uuid>,
    /// Manifest 中的 `package.id`，同一来源下唯一。
    pub package_id: String,
    /// 展示名称。
    pub display_name: String,
    /// 包分类。
    pub category: PackageCategory,
    /// 创建时间，Unix 毫秒。
    pub created_at: TimestampMs,
    /// 最后更新时间，Unix 毫秒。
    pub updated_at: TimestampMs,
}

/// 包版本，对应 `package_versions`（§8.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackageVersion {
    /// 版本记录主键。
    pub id: Uuid,
    /// Manifest 中的 `package.id`（非 UUID）。
    pub package_id: String,
    /// 版本号字符串。
    pub version: String,
    /// 平台标识；NOT NULL，`any` 表示不限（I-04）。
    pub platform: String,
    /// 架构标识；NOT NULL，`any` 表示不限（I-04）。
    pub architecture: String,
    /// 安装目录的相对路径。
    pub install_path: String,
    /// 版本来源类型。
    pub source_type: PackageSourceType,
    /// 来源标识；TEXT，具体取值随 `source_type` 而定。
    pub source_id: Option<String>,
    /// Manifest 文件路径。
    pub manifest_path: Option<String>,
    /// 版本状态。
    pub status: PackageVersionStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_uses_lowercase() {
        // SDK 分类应序列化为小写。
        assert_eq!(
            serde_json::to_string(&PackageCategory::Sdk).unwrap(),
            "\"sdk\""
        );
        // 服务分类应序列化为小写。
        assert_eq!(
            serde_json::to_string(&PackageCategory::Service).unwrap(),
            "\"service\""
        );
        // 反序列化应还原服务分类。
        assert_eq!(
            serde_json::from_str::<PackageCategory>("\"service\"").unwrap(),
            PackageCategory::Service
        );
    }

    #[test]
    fn source_type_uses_lowercase() {
        // 发现来源应序列化为小写。
        assert_eq!(
            serde_json::to_string(&PackageSourceType::Discovery).unwrap(),
            "\"discovery\""
        );
        // 反序列化应还原压缩包来源。
        assert_eq!(
            serde_json::from_str::<PackageSourceType>("\"archive\"").unwrap(),
            PackageSourceType::Archive
        );
    }

    #[test]
    fn version_status_uses_lowercase() {
        // 逐一验证各状态的存储字符串。
        for (status, expected) in [
            (PackageVersionStatus::Available, "available"),
            (PackageVersionStatus::Downloaded, "downloaded"),
            (PackageVersionStatus::Installed, "installed"),
            (PackageVersionStatus::Failed, "failed"),
            (PackageVersionStatus::Removed, "removed"),
        ] {
            // JSON 值应为带引号的小写字符串。
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{expected}\"")
            );
            // as_str 应与预期字符串一致。
            assert_eq!(status.as_str(), expected);
        }
    }
}
