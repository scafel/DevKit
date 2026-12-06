//! `operation_records` 表读写：异步操作状态查询与更新。
//!
//! 所属层：core 持久化层的表级实现，通过 `impl Database` 扩展连接封装。
//! 关键约束：操作记录只插入一次，后续仅更新状态/结束时间/错误信息；
//! 服务关联可空（全局操作没有服务归属）；状态与类型以文本存储。

// 第三方导入：OptionalExtension 支持“可能无行”的查询，params 构造绑定参数。
use rusqlite::{OptionalExtension, params};
// 第三方导入：UUID 类型用于主键。
use uuid::Uuid;

// crate 内部导入：操作记录实体与枚举、时间类型。
use crate::domain::{OperationRecord, OperationStatus, OperationType, TimestampMs};

// 复用父模块的连接、错误与解码工具。
use super::{Database, DatabaseError, decode_enum, parse_uuid, query_error, write_error};

// 操作记录表读写方法。
impl Database {
    // 插入一条操作记录（仅在操作开始时调用一次）。
    pub fn insert_operation(&mut self, record: &OperationRecord) -> Result<(), DatabaseError> {
        // 执行插入，主键冲突按写入错误处理。
        self.connection
            .execute(
                "INSERT INTO operation_records (
                    id, operation_type, status, service_id,
                    started_at, finished_at, error_code, error_message
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                // 绑定参数：UUID 转文本，可空字段保持可空。
                params![
                    record.id.to_string(),
                    record.operation_type.as_str(),
                    record.status.as_str(),
                    record.service_id.map(|id| id.to_string()),
                    record.started_at,
                    record.finished_at,
                    record.error_code,
                    record.error_message,
                ],
            )
            .map_err(write_error)?;
        // 插入成功。
        Ok(())
    }

    // 更新操作状态及结束信息，并校验目标行确实存在。
    pub fn update_operation_status(
        &mut self,
        operation_id: Uuid,
        status: OperationStatus,
        finished_at: Option<TimestampMs>,
        error_code: Option<String>,
        error_message: Option<String>,
    ) -> Result<(), DatabaseError> {
        // 执行更新并取得受影响行数。
        let changed = self
            .connection
            .execute(
                "UPDATE operation_records
                 SET status = ?2, finished_at = ?3, error_code = ?4, error_message = ?5
                 WHERE id = ?1",
                // 绑定主键与新的状态、结束时间与错误信息。
                params![
                    operation_id.to_string(),
                    status.as_str(),
                    finished_at,
                    error_code,
                    error_message,
                ],
            )
            .map_err(write_error)?;
        // 未命中任何行说明操作记录不存在。
        if changed == 0 {
            return Err(DatabaseError::new(
                crate::error::ErrorCode::StorageNotFound,
                format!("操作记录不存在：{operation_id}"),
            ));
        }
        // 更新成功。
        Ok(())
    }

    // 按主键查询单个操作记录。
    pub fn get_operation(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<OperationRecord>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, operation_type, status, service_id,
                        started_at, finished_at, error_code, error_message
                 FROM operation_records WHERE id = ?1",
            )
            .map_err(query_error)?;
        // 查询单行并映射为原始结构，无行时返回 None。
        let raw = statement
            .query_row(params![operation_id.to_string()], map_raw_operation)
            .optional()
            .map_err(query_error)?;
        // 有结果时转换为操作记录。
        raw.map(RawOperation::into_record).transpose()
    }
}

// operation_records 表的原始行结构。
struct RawOperation {
    // 主键文本。
    id: String,
    // 操作类型原始文本。
    operation_type: String,
    // 状态原始文本。
    status: String,
    // 关联服务主键，可空。
    service_id: Option<String>,
    // 开始时间（毫秒）。
    started_at: TimestampMs,
    // 结束时间，可空。
    finished_at: Option<TimestampMs>,
    // 错误码，可空。
    error_code: Option<String>,
    // 错误信息，可空。
    error_message: Option<String>,
}

// 从查询行提取操作原始结构。
fn map_raw_operation(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawOperation> {
    // 按列序提取字段。
    Ok(RawOperation {
        id: row.get(0)?,
        operation_type: row.get(1)?,
        status: row.get(2)?,
        service_id: row.get(3)?,
        started_at: row.get(4)?,
        finished_at: row.get(5)?,
        error_code: row.get(6)?,
        error_message: row.get(7)?,
    })
}

// 原始行到领域实体的转换。
impl RawOperation {
    // 转换为 `OperationRecord`，并解码类型与状态枚举。
    fn into_record(self) -> Result<OperationRecord, DatabaseError> {
        // 有服务关联时解析为 UUID。
        let service_id = self
            .service_id
            .as_deref()
            .map(|raw| parse_uuid(raw, "operation_records.service_id"))
            .transpose()?;

        // 组装领域实体。
        Ok(OperationRecord {
            id: parse_uuid(&self.id, "operation_records.id")?,
            operation_type: decode_enum::<OperationType>(
                &self.operation_type,
                "operation_records.operation_type",
            )?,
            status: decode_enum::<OperationStatus>(&self.status, "operation_records.status")?,
            service_id,
            started_at: self.started_at,
            finished_at: self.finished_at,
            error_code: self.error_code,
            error_message: self.error_message,
        })
    }
}
