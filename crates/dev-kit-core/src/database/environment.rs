//! `environment_entries` 表读写：按包版本与作用域管理环境变量。
//!
//! 所属层：core 持久化层的表级实现，通过 `impl Database` 扩展连接封装。
//! 关键约束：记录以包版本为归属、按作用域分组；同名变量在同一包版本与作用域下
//! 唯一，由数据库约束保证；`managed_by_app` 以整数布尔存储。

// 第三方导入：params 构造绑定参数。
use rusqlite::params;
// 第三方导入：UUID 类型用于主键。
use uuid::Uuid;

// crate 内部导入：环境变量实体、作用域枚举与时间类型。
use crate::domain::{EnvironmentEntry, EnvironmentScope, TimestampMs};

// 复用父模块的连接、错误与解码工具。
use super::{Database, DatabaseError, decode_enum, parse_uuid, query_error, write_error};

// 环境变量表读写方法。
impl Database {
    // 插入一条环境变量记录。
    pub fn insert_environment_entry(
        &mut self,
        entry: &EnvironmentEntry,
    ) -> Result<(), DatabaseError> {
        // 执行插入；唯一约束冲突会由 write_error 映射为约束错误。
        self.connection
            .execute(
                "INSERT INTO environment_entries (
                    id, package_version_id, scope, variable_name, value,
                    managed_by_app, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                // 绑定参数：UUID 转文本、布尔转整数。
                params![
                    entry.id.to_string(),
                    entry.package_version_id.to_string(),
                    entry.scope.as_str(),
                    entry.variable_name,
                    entry.value,
                    i64::from(entry.managed_by_app),
                    entry.created_at,
                ],
            )
            .map_err(write_error)?;
        // 插入成功。
        Ok(())
    }

    // 查询某个包版本下的全部环境变量，按变量名排序。
    pub fn list_environment_entries(
        &self,
        package_version_id: Uuid,
    ) -> Result<Vec<EnvironmentEntry>, DatabaseError> {
        // 预编译查询语句。
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, package_version_id, scope, variable_name, value,
                        managed_by_app, created_at
                 FROM environment_entries
                 WHERE package_version_id = ?1
                 ORDER BY variable_name",
            )
            .map_err(query_error)?;
        // 逐行映射为原始结构并收集。
        let rows = statement
            .query_map(params![package_version_id.to_string()], |row| {
                // 按列序提取原始字段。
                Ok(RawEnvironment {
                    id: row.get(0)?,
                    package_version_id: row.get(1)?,
                    scope: row.get(2)?,
                    variable_name: row.get(3)?,
                    value: row.get(4)?,
                    managed_by_app: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })
            .map_err(query_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(query_error)?;
        // 转换为环境变量实体。
        rows.into_iter().map(RawEnvironment::into_entry).collect()
    }

    // 删除某个包版本在指定作用域下的全部环境变量，返回删除行数。
    pub fn delete_environment_entries(
        &mut self,
        package_version_id: Uuid,
        scope: EnvironmentScope,
    ) -> Result<usize, DatabaseError> {
        // 按包版本与作用域执行删除，返回受影响行数。
        self.connection
            .execute(
                "DELETE FROM environment_entries WHERE package_version_id = ?1 AND scope = ?2",
                // 绑定包版本主键与作用域文本。
                params![package_version_id.to_string(), scope.as_str()],
            )
            .map_err(write_error)
    }
}

// environment_entries 表的原始行结构。
struct RawEnvironment {
    // 主键文本。
    id: String,
    // 所属包版本主键。
    package_version_id: String,
    // 作用域原始文本。
    scope: String,
    // 变量名。
    variable_name: String,
    // 变量值。
    value: String,
    // 是否由应用托管，以整数存储。
    managed_by_app: i64,
    // 创建时间（毫秒）。
    created_at: TimestampMs,
}

// 原始行到领域实体的转换。
impl RawEnvironment {
    // 转换为 `EnvironmentEntry`，并解码作用域枚举。
    fn into_entry(self) -> Result<EnvironmentEntry, DatabaseError> {
        // 组装领域实体。
        Ok(EnvironmentEntry {
            id: parse_uuid(&self.id, "environment_entries.id")?,
            package_version_id: parse_uuid(
                &self.package_version_id,
                "environment_entries.package_version_id",
            )?,
            scope: decode_enum::<EnvironmentScope>(&self.scope, "environment_entries.scope")?,
            variable_name: self.variable_name,
            value: self.value,
            managed_by_app: self.managed_by_app != 0,
            created_at: self.created_at,
        })
    }
}
