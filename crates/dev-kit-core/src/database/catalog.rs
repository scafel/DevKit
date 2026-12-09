//! `packages`、`package_versions`、`repositories` 表读写。
//!
//! 所属层：core 持久化层的表级实现，通过 `impl Database` 扩展连接封装。
//! 关键约束：主键均为 UUID 文本、时间字段为毫秒；写入走 upsert 语义，
//! 读取时把原始行结构转换为领域实体并顺带完成枚举解码与数据完整性校验。

// 第三方导入：OptionalExtension 支持“可能无行”的查询，params 构造绑定参数。
use rusqlite::{OptionalExtension, params};
// 第三方导入：UUID 类型用于主键。
use uuid::Uuid;

// crate 内部导入：领域实体与枚举。
use crate::domain::{
    Package, PackageSourceType, PackageVersion, PackageVersionStatus, Repository,
    RepositoryScanState,
};
// crate 内部导入：统一错误码。
use crate::error::ErrorCode;

// 复用父模块的连接、错误与解码工具。
use super::{Database, DatabaseError, decode_enum, parse_uuid, query_error, write_error};

// 包、版本与仓库表的读写方法。
impl Database {
    // 插入或更新一个包记录（按主键 id 覆盖）。
    pub fn upsert_package(&mut self, package: &Package) -> Result<(), DatabaseError> {
        // 执行 upsert，冲突时更新可变更字段并刷新 updated_at。
        self.connection
            .execute(
                "INSERT INTO packages (
                    id, source_id, package_id, display_name, category, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                    source_id = excluded.source_id,
                    package_id = excluded.package_id,
                    display_name = excluded.display_name,
                    category = excluded.category,
                    updated_at = excluded.updated_at",
                // 绑定参数：UUID 统一转文本，枚举取字符串值。
                params![
                    package.id.to_string(),
                    package.source_id.map(|id| id.to_string()),
                    package.package_id,
                    package.display_name,
                    package.category.as_str(),
                    package.created_at,
                    package.updated_at,
                ],
            )
            .map_err(write_error)?;
        // 写入成功。
        Ok(())
    }

    // 插入或更新一个包版本记录（按主键 id 覆盖）。
    pub fn upsert_package_version(
        &mut self,
        version: &PackageVersion,
    ) -> Result<(), DatabaseError> {
        // 执行 upsert，冲突时更新全部可变更列。
        self.connection
            .execute(
                "INSERT INTO package_versions (
                    id, package_id, version, platform, architecture, install_path,
                    source_type, source_id, manifest_path, status
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                    package_id = excluded.package_id,
                    version = excluded.version,
                    platform = excluded.platform,
                    architecture = excluded.architecture,
                    install_path = excluded.install_path,
                    source_type = excluded.source_type,
                    source_id = excluded.source_id,
                    manifest_path = excluded.manifest_path,
                    status = excluded.status",
                // 绑定参数：实体字段按列顺序传入。
                params![
                    version.id.to_string(),
                    version.package_id,
                    version.version,
                    version.platform,
                    version.architecture,
                    version.install_path,
                    version.source_type.as_str(),
                    version.source_id,
                    version.manifest_path,
                    version.status.as_str(),
                ],
            )
            .map_err(write_error)?;
        // 写入成功。
        Ok(())
    }

    // 按主键删除一个包版本记录。
    pub fn delete_package_version(&mut self, version_id: Uuid) -> Result<(), DatabaseError> {
        // 执行删除；不存在时静默成功。
        self.connection
            .execute(
                "DELETE FROM package_versions WHERE id = ?1",
                // 主键以文本形式绑定。
                params![version_id.to_string()],
            )
            .map_err(write_error)?;
        // 删除完成。
        Ok(())
    }

    // 按主键查询单个包版本。
    pub fn get_package_version(
        &self,
        version_id: Uuid,
    ) -> Result<Option<PackageVersion>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, package_id, version, platform, architecture, install_path,
                        source_type, source_id, manifest_path, status
                 FROM package_versions WHERE id = ?1",
            )
            .map_err(query_error)?;
        // 查询单行并映射为原始结构，无行时返回 None。
        let raw = statement
            .query_row(params![version_id.to_string()], |row| {
                // 按列序提取原始字段。
                Ok(RawVersion {
                    id: row.get(0)?,
                    package_id: row.get(1)?,
                    version: row.get(2)?,
                    platform: row.get(3)?,
                    architecture: row.get(4)?,
                    install_path: row.get(5)?,
                    source_type: row.get(6)?,
                    source_id: row.get(7)?,
                    manifest_path: row.get(8)?,
                    status: row.get(9)?,
                })
            })
            .optional()
            .map_err(query_error)?;
        // 有结果时转换为领域实体。
        raw.map(RawVersion::into_version).transpose()
    }

    // 插入或更新一个仓库记录（按主键 id 覆盖）。
    pub fn upsert_repository(&mut self, repository: &Repository) -> Result<(), DatabaseError> {
        // 扫描结果以 JSON 文本存储，先完成序列化。
        let last_scan_result = repository
            .last_scan_result
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| {
                DatabaseError::new(
                    ErrorCode::StorageCorrupted,
                    format!("repositories.last_scan_result 序列化失败：{error}"),
                )
            })?;

        // 执行 upsert，冲突时更新可变更列（created_at 保持不变）。
        self.connection
            .execute(
                "INSERT INTO repositories (
                    id, name, location, enabled, scan_state, last_scan_at,
                    last_scan_result, package_count, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    location = excluded.location,
                    enabled = excluded.enabled,
                    scan_state = excluded.scan_state,
                    last_scan_at = excluded.last_scan_at,
                    last_scan_result = excluded.last_scan_result,
                    package_count = excluded.package_count",
                // 绑定参数：布尔转整数、计数转 i64 以匹配 SQLite 类型。
                params![
                    repository.id.to_string(),
                    repository.name,
                    repository.location,
                    i64::from(repository.enabled),
                    repository.scan_state.as_str(),
                    repository.last_scan_at,
                    last_scan_result,
                    repository.package_count as i64,
                    repository.created_at,
                ],
            )
            .map_err(write_error)?;
        // 写入成功。
        Ok(())
    }

    // 查询全部仓库，按名称排序。
    pub fn list_repositories(&self) -> Result<Vec<Repository>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, name, location, enabled, scan_state, last_scan_at,
                        last_scan_result, package_count, created_at
                 FROM repositories ORDER BY name",
            )
            .map_err(query_error)?;
        // 逐行映射为原始结构并收集。
        let rows = statement
            .query_map([], |row| {
                // 按列序提取原始字段。
                Ok(RawRepository {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    location: row.get(2)?,
                    enabled: row.get(3)?,
                    scan_state: row.get(4)?,
                    last_scan_at: row.get(5)?,
                    last_scan_result: row.get(6)?,
                    package_count: row.get(7)?,
                    created_at: row.get(8)?,
                })
            })
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;
        // 转换为领域实体。
        rows.into_iter()
            .map(RawRepository::into_repository)
            .collect()
    }

    // 查询全部包，按展示名与包标识排序。
    pub fn list_packages(&self) -> Result<Vec<Package>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, source_id, package_id, display_name, category, created_at, updated_at
                 FROM packages ORDER BY display_name, package_id",
            )
            .map_err(query_error)?;
        // 逐行映射为原始结构并收集。
        let rows = statement
            .query_map([], |row| {
                // 按列序提取原始字段。
                Ok(RawPackage {
                    id: row.get(0)?,
                    source_id: row.get(1)?,
                    package_id: row.get(2)?,
                    display_name: row.get(3)?,
                    category: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            })
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;
        // 转换为领域实体。
        rows.into_iter().map(RawPackage::into_package).collect()
    }

    // 查询全部包版本，按包标识与版本排序。
    pub fn list_package_versions(&self) -> Result<Vec<PackageVersion>, DatabaseError> {
        // 预编译查询语句（版本自然排序在内存中完成，SQL 只做稳定分组）。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, package_id, version, platform, architecture, install_path,
                        source_type, source_id, manifest_path, status
                 FROM package_versions ORDER BY package_id, version",
            )
            .map_err(query_error)?;
        // 逐行映射为原始结构并收集。
        let rows = statement
            .query_map([], |row| {
                // 按列序提取原始字段。
                Ok(RawVersion {
                    id: row.get(0)?,
                    package_id: row.get(1)?,
                    version: row.get(2)?,
                    platform: row.get(3)?,
                    architecture: row.get(4)?,
                    install_path: row.get(5)?,
                    source_type: row.get(6)?,
                    source_id: row.get(7)?,
                    manifest_path: row.get(8)?,
                    status: row.get(9)?,
                })
            })
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;
        // 转换为领域实体。
        let mut versions: Vec<PackageVersion> = rows
            .into_iter()
            .map(RawVersion::into_version)
            .collect::<Result<_, _>>()?;
        // 版本号按自然顺序比较（1.10.0 > 1.9.0），SQL 字典序仅作稳定分组。
        versions.sort_by(|left, right| {
            left.package_id
                .cmp(&right.package_id)
                .then_with(|| crate::version::compare(&left.version, &right.version))
        });
        Ok(versions)
    }

    // 按来源与包标识查询单个包。
    pub fn get_package_by_source_and_id(
        &self,
        source_id: Uuid,
        package_id: &str,
    ) -> Result<Option<Package>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, source_id, package_id, display_name, category, created_at, updated_at
                 FROM packages WHERE source_id = ?1 AND package_id = ?2",
            )
            .map_err(query_error)?;
        // 查询单行并映射为原始结构，无行时返回 None。
        let raw = statement
            .query_row(params![source_id.to_string(), package_id], |row| {
                // 按列序提取原始字段。
                Ok(RawPackage {
                    id: row.get(0)?,
                    source_id: row.get(1)?,
                    package_id: row.get(2)?,
                    display_name: row.get(3)?,
                    category: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            })
            .optional()
            .map_err(query_error)?;
        // 有结果时转换为领域实体。
        raw.map(RawPackage::into_package).transpose()
    }

    // 按包标识、版本、平台与架构四元组查询包版本。
    pub fn get_package_version_by_key(
        &self,
        package_id: &str,
        version: &str,
        platform: &str,
        architecture: &str,
    ) -> Result<Option<PackageVersion>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, package_id, version, platform, architecture, install_path,
                        source_type, source_id, manifest_path, status
                 FROM package_versions
                 WHERE package_id = ?1 AND version = ?2 AND platform = ?3 AND architecture = ?4",
            )
            .map_err(query_error)?;
        // 查询单行并映射为原始结构，无行时返回 None。
        let raw = statement
            .query_row(
                params![package_id, version, platform, architecture],
                |row| {
                    // 按列序提取原始字段。
                    Ok(RawVersion {
                        id: row.get(0)?,
                        package_id: row.get(1)?,
                        version: row.get(2)?,
                        platform: row.get(3)?,
                        architecture: row.get(4)?,
                        install_path: row.get(5)?,
                        source_type: row.get(6)?,
                        source_id: row.get(7)?,
                        manifest_path: row.get(8)?,
                        status: row.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(query_error)?;
        // 有结果时转换为领域实体。
        raw.map(RawVersion::into_version).transpose()
    }

    // 更新包版本状态，并校验目标行确实存在。
    pub fn set_package_version_status(
        &mut self,
        version_id: Uuid,
        status: PackageVersionStatus,
    ) -> Result<(), DatabaseError> {
        // 执行更新并取得受影响行数。
        let changed = self
            .connection
            .execute(
                "UPDATE package_versions SET status = ?2 WHERE id = ?1",
                // 绑定主键与新的状态文本。
                params![version_id.to_string(), status.as_str()],
            )
            .map_err(write_error)?;
        // 未命中任何行说明版本不存在。
        if changed == 0 {
            return Err(DatabaseError::new(
                ErrorCode::StorageNotFound,
                format!("包版本不存在：{version_id}"),
            ));
        }
        // 更新成功。
        Ok(())
    }
}

// packages 表的原始行结构，字段保持数据库类型。
struct RawPackage {
    // 主键文本。
    id: String,
    // 来源仓库标识，可空。
    source_id: Option<String>,
    // 包标识。
    package_id: String,
    // 展示名称。
    display_name: String,
    // 分类原始文本。
    category: String,
    // 创建时间（毫秒）。
    created_at: i64,
    // 更新时间（毫秒）。
    updated_at: i64,
}

// 原始行到领域实体的转换。
impl RawPackage {
    // 转换为 `Package`，同时完成 UUID 与枚举解码。
    fn into_package(self) -> Result<Package, DatabaseError> {
        // 组装领域实体，任一字段非法都会返回数据损坏错误。
        Ok(Package {
            id: parse_uuid(&self.id, "packages.id")?,
            source_id: match self.source_id {
                // 无来源时保持 None。
                None => None,
                // 有来源时解析为 UUID。
                Some(raw) => Some(parse_uuid(&raw, "packages.source_id")?),
            },
            package_id: self.package_id,
            display_name: self.display_name,
            category: decode_enum::<crate::domain::PackageCategory>(
                &self.category,
                "packages.category",
            )?,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

// package_versions 表的原始行结构。
struct RawVersion {
    // 主键文本。
    id: String,
    // 所属包标识。
    package_id: String,
    // 版本号。
    version: String,
    // 平台名。
    platform: String,
    // 架构名。
    architecture: String,
    // 安装目录。
    install_path: String,
    // 来源类型原始文本。
    source_type: String,
    // 来源标识，可空。
    source_id: Option<String>,
    // Manifest 路径，可空。
    manifest_path: Option<String>,
    // 状态原始文本。
    status: String,
}

// 原始行到领域实体的转换。
impl RawVersion {
    // 转换为 `PackageVersion`，同时解码来源类型与状态。
    fn into_version(self) -> Result<PackageVersion, DatabaseError> {
        // 组装领域实体。
        Ok(PackageVersion {
            id: parse_uuid(&self.id, "package_versions.id")?,
            package_id: self.package_id,
            version: self.version,
            platform: self.platform,
            architecture: self.architecture,
            install_path: self.install_path,
            source_type: decode_enum::<PackageSourceType>(
                &self.source_type,
                "package_versions.source_type",
            )?,
            source_id: self.source_id,
            manifest_path: self.manifest_path,
            status: decode_enum::<PackageVersionStatus>(&self.status, "package_versions.status")?,
        })
    }
}

// repositories 表的原始行结构。
struct RawRepository {
    // 主键文本。
    id: String,
    // 仓库名称。
    name: String,
    // 仓库位置。
    location: String,
    // 是否启用，以整数存储。
    enabled: i64,
    // 扫描状态原始文本。
    scan_state: String,
    // 最近扫描时间，可空。
    last_scan_at: Option<i64>,
    // 最近扫描结果 JSON，可空。
    last_scan_result: Option<String>,
    // 包数量。
    package_count: i64,
    // 创建时间（毫秒）。
    created_at: i64,
}

// 原始行到领域实体的转换。
impl RawRepository {
    // 转换为 `Repository`，并解析扫描结果 JSON。
    fn into_repository(self) -> Result<Repository, DatabaseError> {
        // 有扫描结果时反序列化为结构化值。
        let last_scan_result = self
            .last_scan_result
            .map(|raw| {
                serde_json::from_str(&raw).map_err(|error| {
                    DatabaseError::new(
                        ErrorCode::StorageCorrupted,
                        format!("repositories.last_scan_result 无法解析：{error}"),
                    )
                })
            })
            .transpose()?;

        // 组装领域实体。
        Ok(Repository {
            id: parse_uuid(&self.id, "repositories.id")?,
            name: self.name,
            location: self.location,
            enabled: self.enabled != 0,
            scan_state: decode_enum::<RepositoryScanState>(
                &self.scan_state,
                "repositories.scan_state",
            )?,
            last_scan_at: self.last_scan_at,
            last_scan_result,
            package_count: u64::try_from(self.package_count).map_err(|_| {
                DatabaseError::new(
                    ErrorCode::StorageCorrupted,
                    "repositories.package_count 为负数",
                )
            })?,
            created_at: self.created_at,
        })
    }
}
