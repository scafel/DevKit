//! `service_events` 表读写：单调 sequence、按游标补拉与服务历史。
//!
//! 所属层：core 持久化层的表级实现，通过 `impl Database` 扩展连接封装。
//! 关键约束：sequence 在写入事务内自增，保证全局单调；客户端按游标补拉，
//! 单服务历史按 sequence 倒序分页；扩展字段以 JSON 文本存储。

// 第三方导入：params 构造绑定参数。
use rusqlite::params;
// 第三方导入：UUID 类型用于主键。
use uuid::Uuid;

// crate 内部导入：事件实体与相关枚举、时间类型。
use crate::domain::{EventSeverity, ServiceEvent, ServiceEventType, TimestampMs};
// crate 内部导入：统一错误码。
use crate::error::ErrorCode;

// 复用父模块的连接、错误与解码工具。
use super::{Database, DatabaseError, decode_enum, parse_uuid, query_error, write_error};

// 事件表读写方法。
impl Database {
    /// 追加一条事件，返回分配的单调 `sequence`。
    pub fn append_event(&mut self, event: &ServiceEvent) -> Result<u64, DatabaseError> {
        // 开启事务，保证取号与插入的原子性。
        let transaction = self.connection.transaction().map_err(write_error)?;
        // 在事务内插入事件并取号。
        let sequence = insert_event_on(&transaction, event)?;
        // 提交事务使新事件对外可见。
        transaction.commit().map_err(write_error)?;

        // 返回分配的序号。
        Ok(sequence)
    }
    /// 全局补拉：`sequence > after_sequence`，按 sequence 升序。
    pub fn events_since(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<(u64, ServiceEvent)>, DatabaseError> {
        // 游标与上限需落在 i64 范围内，越界视为调用参数异常。
        let after_sequence = i64::try_from(after_sequence).map_err(|_| {
            DatabaseError::new(ErrorCode::StorageCorrupted, "after_sequence 超出 i64 范围")
        })?;
        // 页大小同理做范围收敛。
        let limit = i64::try_from(limit)
            .map_err(|_| DatabaseError::new(ErrorCode::StorageCorrupted, "limit 超出 i64 范围"))?;
        // 预编译带游标与上限的查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT sequence, id, service_id, package_version_id, event_type,
                        severity, timestamp, message, exit_code, details_json
                 FROM service_events
                 WHERE sequence > ?1
                 ORDER BY sequence ASC
                 LIMIT ?2",
            )
            .map_err(query_error)?;

        // 逐行映射为原始结构并收集。
        let rows = statement
            .query_map(params![after_sequence, limit], map_event_row)
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;
        // 把原始结构转换为事件，并保留序号。
        rows.into_iter()
            .map(|raw| {
                // 提取序号；负值说明数据损坏（P2：i64→u64 硬转改 try_from）。
                let sequence = u64::try_from(raw.sequence).map_err(|_| {
                    DatabaseError::new(
                        ErrorCode::StorageCorrupted,
                        "service_events.sequence 为负，数据损坏",
                    )
                })?;
                // 转换事件本体，与序号一起返回。
                raw.into_event().map(|event| (sequence, event))
            })
            .collect()
    }

    /// 单服务历史：按 sequence 倒序；`before_sequence` 为不含上界。
    pub fn service_events(
        &self,
        service_id: Uuid,
        limit: usize,
        before_sequence: Option<u64>,
    ) -> Result<Vec<(u64, ServiceEvent)>, DatabaseError> {
        // 游标与页大小统一收敛到 i64 范围，越界视为数据损坏（P2）。
        let before_sequence = before_sequence
            .map(i64::try_from)
            .transpose()
            .map_err(|_| {
                DatabaseError::new(ErrorCode::StorageCorrupted, "before_sequence 超出 i64 范围")
            })?;
        // 页大小同理。
        let limit = i64::try_from(limit)
            .map_err(|_| DatabaseError::new(ErrorCode::StorageCorrupted, "limit 超出 i64 范围"))?;
        // 预编译查询语句，游标为空时不过滤上界。
        let mut statement = self
            .connection
            .prepare(
                "SELECT sequence, id, service_id, package_version_id, event_type,
                        severity, timestamp, message, exit_code, details_json
                 FROM service_events
                 WHERE service_id = ?1
                   AND (?2 IS NULL OR sequence < ?2)
                 ORDER BY sequence DESC
                 LIMIT ?3",
            )
            .map_err(query_error)?;

        // 逐行映射为原始结构并收集，游标转为可空整数绑定。
        let rows = statement
            .query_map(
                params![service_id.to_string(), before_sequence, limit],
                map_event_row,
            )
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;
        // 把原始结构转换为事件，并保留序号。
        rows.into_iter()
            .map(|raw| {
                // 提取序号；负值说明数据损坏（P2）。
                let sequence = u64::try_from(raw.sequence).map_err(|_| {
                    DatabaseError::new(
                        ErrorCode::StorageCorrupted,
                        "service_events.sequence 为负，数据损坏",
                    )
                })?;
                // 转换事件本体，与序号一起返回。
                raw.into_event().map(|event| (sequence, event))
            })
            .collect()
    }

    /// 当前最大 sequence；无事件时为 0。
    pub fn latest_sequence(&self) -> Result<u64, DatabaseError> {
        // 查询最大序号，空表时以 0 兜底。
        let value: i64 = self
            .connection
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM service_events",
                [],
                |row| row.get(0),
            )
            .map_err(query_error)?;
        // 转为无符号返回；负值说明数据损坏（P2）。
        u64::try_from(value).map_err(|_| {
            DatabaseError::new(
                ErrorCode::StorageCorrupted,
                "service_events.sequence 为负，数据损坏",
            )
        })
    }

    /// 在同一事务内更新服务运行状态并追加一条事件（NFR-009：状态与事件同事务）。
    ///
    /// `event` 为 None 时只更新状态；两者都写入同一事务，崩溃时要么都落库要么都不落。
    #[allow(clippy::too_many_arguments)]
    pub fn update_service_runtime_with_event(
        &mut self,
        service_id: Uuid,
        observed_state: crate::domain::ServiceStatus,
        pid: Option<u32>,
        process_started_at: Option<TimestampMs>,
        process_identity: Option<String>,
        last_exit_code: Option<i32>,
        updated_at: TimestampMs,
        event: Option<&ServiceEvent>,
    ) -> Result<Option<u64>, DatabaseError> {
        // 开启事务，容纳状态更新与事件写入。
        let transaction = self.connection.transaction().map_err(write_error)?;
        // 执行状态更新并取得受影响行数。
        let changed = transaction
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
        // 有事件时在同一事务内写入事件。
        let sequence = match event {
            // 插入事件并取号。
            Some(event) => Some(insert_event_on(&transaction, event)?),
            // 无事件则不写。
            None => None,
        };
        // 一起提交，状态与事件原子生效。
        transaction.commit().map_err(write_error)?;
        // 返回事件序号（如有）。
        Ok(sequence)
    }
}

// 在给定连接/事务内插入事件并分配单调 sequence；调用方负责事务边界。
fn insert_event_on(
    connection: &rusqlite::Connection,
    event: &ServiceEvent,
) -> Result<u64, DatabaseError> {
    // 扩展字段以 JSON 文本存储，先完成序列化。
    let details_json = event
        .details
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| {
            DatabaseError::new(
                ErrorCode::StorageCorrupted,
                format!("事件 details 序列化失败：{error}"),
            )
        })?;

    // 在事务内取当前最大 sequence 并加一作为新序号。
    let sequence: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM service_events",
            [],
            |row| row.get(0),
        )
        .map_err(query_error)?;

    // 插入事件行，包含刚分配的 sequence。
    connection
        .execute(
            "INSERT INTO service_events (
                id, sequence, service_id, package_version_id, event_type,
                severity, timestamp, message, exit_code, details_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            // 绑定参数：UUID 转文本，可空退出码转整数。
            params![
                event.id.to_string(),
                sequence,
                event.service_id.to_string(),
                event.package_version_id.to_string(),
                event.event_type.as_str(),
                event.severity.as_str(),
                event.timestamp,
                event.message,
                event.exit_code.map(i64::from),
                details_json,
            ],
        )
        .map_err(write_error)?;
    // 返回分配的序号；负值说明数据损坏（P2）。
    u64::try_from(sequence).map_err(|_| {
        DatabaseError::new(
            ErrorCode::StorageCorrupted,
            "service_events.sequence 为负，数据损坏",
        )
    })
}

// service_events 表的原始行结构。
struct RawEvent {
    // 全局单调序号。
    sequence: i64,
    // 主键文本。
    id: String,
    // 所属服务主键。
    service_id: String,
    // 关联的包版本主键。
    package_version_id: String,
    // 事件类型原始文本。
    event_type: String,
    // 严重级别原始文本。
    severity: String,
    // 事件发生时间（毫秒）。
    timestamp: TimestampMs,
    // 事件消息。
    message: String,
    // 退出码，可空。
    exit_code: Option<i64>,
    // 扩展字段 JSON，可空。
    details_json: Option<String>,
}

// 从查询行提取事件原始结构，供多处复用。
fn map_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawEvent> {
    // 按列序提取字段。
    Ok(RawEvent {
        sequence: row.get(0)?,
        id: row.get(1)?,
        service_id: row.get(2)?,
        package_version_id: row.get(3)?,
        event_type: row.get(4)?,
        severity: row.get(5)?,
        timestamp: row.get(6)?,
        message: row.get(7)?,
        exit_code: row.get(8)?,
        details_json: row.get(9)?,
    })
}

// 原始行到事件实体的转换。
impl RawEvent {
    // 转换为 `ServiceEvent`，并恢复退出码与扩展字段。
    fn into_event(self) -> Result<ServiceEvent, DatabaseError> {
        // 退出码需落在 i32 范围内。
        let exit_code = match self.exit_code {
            // 无退出码时保持 None。
            None => None,
            // 有值时转换，越界视为数据损坏。
            Some(code) => Some(i32::try_from(code).map_err(|_| {
                DatabaseError::new(
                    ErrorCode::StorageCorrupted,
                    "service_events.exit_code 超出 i32 范围",
                )
            })?),
        };
        // 有扩展 JSON 时解析为通用 JSON 值。
        let details = self
            .details_json
            .map(|raw| {
                serde_json::from_str::<serde_json::Value>(&raw).map_err(|error| {
                    DatabaseError::new(
                        ErrorCode::StorageCorrupted,
                        format!("service_events.details_json 无法解析：{error}"),
                    )
                })
            })
            .transpose()?;

        // 组装事件实体，完成 UUID 与枚举解码。
        Ok(ServiceEvent {
            id: parse_uuid(&self.id, "service_events.id")?,
            service_id: parse_uuid(&self.service_id, "service_events.service_id")?,
            package_version_id: parse_uuid(
                &self.package_version_id,
                "service_events.package_version_id",
            )?,
            event_type: decode_enum::<ServiceEventType>(
                &self.event_type,
                "service_events.event_type",
            )?,
            severity: decode_enum::<EventSeverity>(&self.severity, "service_events.severity")?,
            timestamp: self.timestamp,
            message: self.message,
            exit_code,
            details,
        })
    }
}
