//! `services` 表读写，包含 Manifest 的端口与健康检查缓存。
//!
//! 所属层：core 持久化层的表级实现，通过 `impl Database` 扩展连接封装。
//! 关键约束：期望态/观测态以文本存储、进程相关字段允许为空；
//! Manifest 端口与健康检查在写入时序列化缓存，避免运行期重复解析 Manifest。

// 第三方导入：OptionalExtension 支持“可能无行”的查询，params 构造绑定参数。
use rusqlite::{OptionalExtension, params};
// 第三方导入：UUID 类型用于主键。
use uuid::Uuid;

// crate 内部导入：服务实体、状态枚举与时间类型。
use crate::domain::{DesiredState, Service, ServiceStatus, TimestampMs};
// crate 内部导入：统一错误码。
use crate::error::ErrorCode;
// crate 内部导入：健康检查配置随服务一起缓存。
use crate::manifest::HealthCheck;

// 复用父模块的连接、错误与解码工具。
use super::{Database, DatabaseError, decode_enum, parse_uuid, query_error, to_u16, write_error};

/// 服务记录：领域实体 + 供 supervisor 使用的端口/健康检查配置。
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceRecord {
    /// 服务领域实体。
    pub service: Service,
    /// Manifest 中声明的端口，供健康检查回退。
    pub manifest_port: Option<u16>,
    /// 缓存的健康检查配置。
    pub health: Option<HealthCheck>,
}

/// 服务详情：连接 `packages`/`package_versions` 后的展示与运行信息。
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceDetails {
    /// 服务记录本体。
    pub record: ServiceRecord,
    /// 包标识。
    pub package_id: String,
    /// 包展示名称。
    pub display_name: String,
    /// 版本号。
    pub version: String,
    /// 平台名。
    pub platform: String,
    /// 架构名。
    pub architecture: String,
}

/// 服务表查询的公共列清单（带表别名 s）。
const SERVICE_COLUMNS: &str = "s.id, s.package_version_id, s.desired_state, s.observed_state, \
     s.pid, s.process_started_at, s.process_identity, s.last_exit_code, \
     s.manifest_port, s.health_json, s.updated_at";

// 服务表读写方法。
impl Database {
    /// 新增或更新服务记录（按 id upsert）。
    pub fn upsert_service(&mut self, record: &ServiceRecord) -> Result<(), DatabaseError> {
        // 健康检查配置以 JSON 文本缓存，先完成序列化。
        let health_json = record
            .health
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| {
                DatabaseError::new(
                    ErrorCode::StorageCorrupted,
                    format!("健康检查配置序列化失败：{error}"),
                )
            })?;

        // 执行 upsert，冲突时覆盖全部可变更列。
        self.connection
            .execute(
                "INSERT INTO services (
                    id, package_version_id, desired_state, observed_state, pid,
                    process_started_at, process_identity, last_exit_code,
                    manifest_port, health_json, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(id) DO UPDATE SET
                    package_version_id = excluded.package_version_id,
                    desired_state = excluded.desired_state,
                    observed_state = excluded.observed_state,
                    pid = excluded.pid,
                    process_started_at = excluded.process_started_at,
                    process_identity = excluded.process_identity,
                    last_exit_code = excluded.last_exit_code,
                    manifest_port = excluded.manifest_port,
                    health_json = excluded.health_json,
                    updated_at = excluded.updated_at",
                // 绑定参数：UUID 转文本，可空数值与状态枚举转为列值。
                params![
                    record.service.id.to_string(),
                    record.service.package_version_id.to_string(),
                    record.service.desired_state.as_str(),
                    record.service.observed_state.as_str(),
                    record.service.pid.map(i64::from),
                    record.service.process_started_at,
                    record.service.process_identity,
                    record.service.last_exit_code.map(i64::from),
                    record.manifest_port.map(i64::from),
                    health_json,
                    record.service.updated_at,
                ],
            )
            .map_err(write_error)?;
        // 写入成功。
        Ok(())
    }

    // 按主键查询单个服务记录。
    pub fn get_service(&self, service_id: Uuid) -> Result<Option<ServiceRecord>, DatabaseError> {
        // 预编译查询语句，列清单由常量拼接。
        let mut statement = self
            .connection
            .prepare(&format!(
                "SELECT {SERVICE_COLUMNS} FROM services s WHERE s.id = ?1"
            ))
            .map_err(query_error)?;
        // 查询单行并映射为原始结构，无行时返回 None。
        let raw = statement
            .query_row(params![service_id.to_string()], map_raw_service)
            .optional()
            .map_err(query_error)?;
        // 有结果时转换为服务记录。
        raw.map(RawService::into_record).transpose()
    }

    // 查询全部服务记录，按更新时间倒序。
    pub fn list_services(&self) -> Result<Vec<ServiceRecord>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(&format!(
                "SELECT {SERVICE_COLUMNS} FROM services s ORDER BY s.updated_at DESC"
            ))
            .map_err(query_error)?;
        // 逐行映射为原始结构并收集。
        let rows = statement
            .query_map([], map_raw_service)
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;
        // 转换为服务记录。
        rows.into_iter().map(RawService::into_record).collect()
    }

    /// 服务详情（含包名、版本），供 IPC `service.list` / `service.status` 使用。
    pub fn list_service_details(&self) -> Result<Vec<ServiceDetails>, DatabaseError> {
        // 预编译联表查询，额外取包与版本信息；
        // 关联同时匹配 source_id，避免多仓库同名包错配（P2：JOIN 补 source 归属）。
        let mut statement = self
            .connection
            .prepare(&format!(
                "SELECT {SERVICE_COLUMNS}, p.package_id, p.display_name, v.version, v.platform, v.architecture
                 FROM services s
                 JOIN package_versions v ON v.id = s.package_version_id
                 JOIN packages p ON p.package_id = v.package_id
                   AND (p.source_id = v.source_id
                        OR (p.source_id IS NULL AND v.source_id IS NULL))
                 ORDER BY p.display_name, v.version"
            ))
            .map_err(query_error)?;

        // 逐行映射：服务列之后追加包与版本列。
        let rows = statement
            .query_map([], |row| {
                // 组装服务原始结构与四列附加信息。
                Ok((
                    map_raw_service(row)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, String>(14)?,
                    row.get::<_, String>(15)?,
                ))
            })
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;

        // 把元组转换为服务详情结构。
        rows.into_iter()
            .map(
                |(raw, package_id, display_name, version, platform, architecture)| {
                    // 组装详情，服务主体需再做一次完整性校验。
                    Ok(ServiceDetails {
                        record: raw.into_record()?,
                        package_id,
                        display_name,
                        version,
                        platform,
                        architecture,
                    })
                },
            )
            .collect()
    }

    /// 更新观测态与进程信息。
    #[allow(clippy::too_many_arguments)]
    pub fn update_service_runtime(
        &mut self,
        service_id: Uuid,
        observed_state: ServiceStatus,
        pid: Option<u32>,
        process_started_at: Option<TimestampMs>,
        process_identity: Option<String>,
        last_exit_code: Option<i32>,
        updated_at: TimestampMs,
    ) -> Result<(), DatabaseError> {
        // 执行更新并取得受影响行数。
        let changed = self
            .connection
            .execute(
                "UPDATE services SET observed_state = ?2, pid = ?3, process_started_at = ?4,
                    process_identity = ?5, last_exit_code = ?6, updated_at = ?7
                 WHERE id = ?1",
                // 绑定主键与新的运行期字段。
                params![
                    service_id.to_string(),
                    observed_state.as_str(),
                    pid.map(i64::from),
                    process_started_at,
                    process_identity,
                    last_exit_code.map(i64::from),
                    updated_at,
                ],
            )
            .map_err(write_error)?;
        // 未命中任何行说明服务不存在。
        if changed == 0 {
            return Err(DatabaseError::new(
                ErrorCode::StorageNotFound,
                format!("服务不存在：{service_id}"),
            ));
        }
        // 更新成功。
        Ok(())
    }

    /// 更新期望态。
    pub fn set_service_desired_state(
        &mut self,
        service_id: Uuid,
        desired_state: DesiredState,
        updated_at: TimestampMs,
    ) -> Result<(), DatabaseError> {
        // 执行更新并取得受影响行数。
        let changed = self
            .connection
            .execute(
                "UPDATE services SET desired_state = ?2, updated_at = ?3 WHERE id = ?1",
                // 绑定主键、期望态与更新时间。
                params![service_id.to_string(), desired_state.as_str(), updated_at],
            )
            .map_err(write_error)?;
        // 未命中任何行说明服务不存在。
        if changed == 0 {
            return Err(DatabaseError::new(
                ErrorCode::StorageNotFound,
                format!("服务不存在：{service_id}"),
            ));
        }
        // 更新成功。
        Ok(())
    }

    /// 切换服务使用的包版本（仅更新关联与更新时间）。
    pub fn switch_service_version(
        &mut self,
        service_id: Uuid,
        package_version_id: Uuid,
        updated_at: TimestampMs,
    ) -> Result<(), DatabaseError> {
        // 执行更新并取得受影响行数。
        let changed = self
            .connection
            .execute(
                "UPDATE services SET package_version_id = ?2, updated_at = ?3 WHERE id = ?1",
                // 绑定主键、新包版本与更新时间。
                params![
                    service_id.to_string(),
                    package_version_id.to_string(),
                    updated_at
                ],
            )
            .map_err(write_error)?;
        // 未命中任何行说明服务不存在。
        if changed == 0 {
            return Err(DatabaseError::new(
                ErrorCode::StorageNotFound,
                format!("服务不存在：{service_id}"),
            ));
        }
        // 更新成功。
        Ok(())
    }
}

// services 表的原始行结构。
struct RawService {
    // 主键文本。
    id: String,
    // 关联的包版本主键。
    package_version_id: String,
    // 期望态原始文本。
    desired_state: String,
    // 观测态原始文本。
    observed_state: String,
    // 进程号，可空。
    pid: Option<i64>,
    // 进程启动时间，可空。
    process_started_at: Option<i64>,
    // 进程身份标识，可空。
    process_identity: Option<String>,
    // 最近退出码，可空。
    last_exit_code: Option<i64>,
    // 缓存的服务端口，可空。
    manifest_port: Option<i64>,
    // 缓存的健康检查 JSON，可空。
    health_json: Option<String>,
    // 更新时间（毫秒）。
    updated_at: i64,
}

// 从查询行提取服务原始结构，供多处复用。
fn map_raw_service(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawService> {
    // 按列序提取字段。
    Ok(RawService {
        id: row.get(0)?,
        package_version_id: row.get(1)?,
        desired_state: row.get(2)?,
        observed_state: row.get(3)?,
        pid: row.get(4)?,
        process_started_at: row.get(5)?,
        process_identity: row.get(6)?,
        last_exit_code: row.get(7)?,
        manifest_port: row.get(8)?,
        health_json: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

// 原始行到服务记录的转换。
impl RawService {
    // 转换为 `ServiceRecord`，并恢复端口上限与健康检查配置。
    fn into_record(self) -> Result<ServiceRecord, DatabaseError> {
        // 进程号需落在 u32 范围内。
        let pid = match self.pid {
            // 无进程时保持 None。
            None => None,
            // 有值时转换，越界视为数据损坏。
            Some(pid) => Some(u32::try_from(pid).map_err(|_| {
                DatabaseError::new(ErrorCode::StorageCorrupted, "services.pid 超出 u32 范围")
            })?),
        };
        // 退出码需落在 i32 范围内。
        let last_exit_code = match self.last_exit_code {
            // 无退出码时保持 None。
            None => None,
            // 有值时转换，越界视为数据损坏。
            Some(code) => Some(i32::try_from(code).map_err(|_| {
                DatabaseError::new(
                    ErrorCode::StorageCorrupted,
                    "services.last_exit_code 超出 i32 范围",
                )
            })?),
        };
        // 有缓存 JSON 时解析回健康检查配置。
        let health = self
            .health_json
            .map(|raw| {
                serde_json::from_str::<HealthCheck>(&raw).map_err(|error| {
                    DatabaseError::new(
                        ErrorCode::StorageCorrupted,
                        format!("services.health_json 无法解析：{error}"),
                    )
                })
            })
            .transpose()?;

        // 组装服务记录。
        Ok(ServiceRecord {
            service: Service {
                id: parse_uuid(&self.id, "services.id")?,
                package_version_id: parse_uuid(
                    &self.package_version_id,
                    "services.package_version_id",
                )?,
                desired_state: decode_enum(&self.desired_state, "services.desired_state")?,
                observed_state: decode_enum(&self.observed_state, "services.observed_state")?,
                pid,
                process_started_at: self.process_started_at,
                process_identity: self.process_identity,
                last_exit_code,
                updated_at: self.updated_at,
            },
            manifest_port: to_u16(self.manifest_port, "services.manifest_port")?,
            health,
        })
    }
}
