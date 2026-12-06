//! SQLite 存储：连接、迁移与各表读写。
//!
//! SQLite 仅由 Agent 打开与写入（DC-03①），GUI 全部经 IPC 查询。
//! 时间字段统一 Unix 毫秒；实体主键统一 UUID v4 文本（A6）。
//!
//! 所属层：core 持久化层，向下封装 rusqlite，向上提供 `Database` 作为唯一入口，
//! 各表的具体读写拆分到同目录的子模块中。
//! 关键约束：连接创建后立即开启外键约束与忙等待；schema 版本只增不减，
//! 迁移在事务内完成并写入 `user_version`；所有错误统一转换为 `DatabaseError`。

// 标准库导入：格式化与路径类型。
use std::fmt;
use std::path::Path;

// 第三方导入：rusqlite 连接类型。
use rusqlite::Connection;

// crate 内部导入：统一错误码。
use crate::error::ErrorCode;

// 子模块按表拆分，分别负责各自实体的读写。
mod catalog;
mod environment;
mod events;
mod operations;
mod services;

// 对外仅暴露服务相关类型，其余细节留在模块内部。
pub use services::{ServiceDetails, ServiceRecord};

/// 程序当前支持的 schema 版本号。
const SCHEMA_VERSION: i64 = 1;
/// 初始建表脚本，编译期直接内联 SQL 文本。
const MIGRATION_1: &str = include_str!("../../../../migrations/0001_initial.sql");

/// 存储层错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseError {
    /// 稳定错误码，供上层映射为对外错误。
    pub code: ErrorCode,
    /// 面向开发者的中文错误描述。
    pub message: String,
}

// 错误构造逻辑。
impl DatabaseError {
    /// 构造错误：消息入参放宽为任何可转换为字符串的值。
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        // 保存错误码并转存消息文本。
        Self {
            code,
            message: message.into(),
        }
    }
}

// 错误展示实现：统一输出 `错误码: 消息`。
impl fmt::Display for DatabaseError {
    /// 按固定格式写出错误码与消息。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 拼接错误码与消息写入格式化器。
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

// 接入标准库错误体系，便于向上传播。
impl std::error::Error for DatabaseError {}

/// SQLite 连接封装。
pub struct Database {
    /// 底层连接，仅 crate 内可见，避免外部绕过封装直接操作。
    pub(crate) connection: Connection,
}

// 连接生命周期与迁移。
impl Database {
    /// 打开（或创建）数据库并执行迁移。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DatabaseError> {
        // 统一转为路径引用，便于多次使用。
        let path = path.as_ref();
        // 存在父目录且非空时先确保目录存在。
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            // 递归创建数据库所在目录，失败时返回打开错误。
            std::fs::create_dir_all(parent).map_err(|error| {
                DatabaseError::new(
                    ErrorCode::StorageOpenFailed,
                    format!("创建数据库目录失败：{error}"),
                )
            })?;
        }
        // 打开磁盘上的数据库文件（不存在则新建）。
        let connection = Connection::open(path).map_err(|error| {
            DatabaseError::new(
                ErrorCode::StorageOpenFailed,
                format!("打开数据库失败：{error}"),
            )
        })?;
        // 交给统一的初始化流程完成 PRAGMA 设置与迁移。
        Self::prepare(connection)
    }

    /// 内存数据库，用于测试。
    pub fn open_in_memory() -> Result<Self, DatabaseError> {
        // 创建进程内内存数据库连接。
        let connection = Connection::open_in_memory().map_err(|error| {
            DatabaseError::new(
                ErrorCode::StorageOpenFailed,
                format!("打开内存数据库失败：{error}"),
            )
        })?;
        // 复用同样的初始化流程。
        Self::prepare(connection)
    }

    // 统一初始化：设置 PRAGMA 并执行迁移。
    fn prepare(connection: Connection) -> Result<Self, DatabaseError> {
        // 开启外键约束并设置 5 秒忙等待，避免并发写直接失败。
        connection
            .execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .map_err(migration_error)?;
        // 尽量切换到 WAL 模式；失败不致命，故忽略结果。
        let _ = connection.pragma_update(None, "journal_mode", "WAL");

        // 用连接构造封装对象。
        let mut database = Self { connection };
        // 打开后立即执行迁移，确保表结构就绪。
        database.migrate()?;
        // 返回可用的数据库句柄。
        Ok(database)
    }

    // 按当前 `user_version` 决定是否执行初始迁移。
    fn migrate(&mut self) -> Result<(), DatabaseError> {
        // 读取数据库记录的 schema 版本。
        let current: i64 = self
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(migration_error)?;

        // 数据库版本高于程序支持版本时拒绝启动，避免误写。
        if current > SCHEMA_VERSION {
            return Err(DatabaseError::new(
                ErrorCode::StorageSchemaIncomplete,
                format!("数据库 schema 版本 {current} 高于程序支持的 {SCHEMA_VERSION}"),
            ));
        }
        // 全新数据库（版本 0）需要执行初始建表脚本。
        if current == 0 {
            // 迁移在事务中进行，保证要么全部成功要么全部回滚。
            let transaction = self.connection.transaction().map_err(migration_error)?;
            // 执行建表 SQL。
            transaction
                .execute_batch(MIGRATION_1)
                .map_err(migration_error)?;
            // 记录迁移后的 schema 版本。
            transaction
                .pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(migration_error)?;
            // 提交事务使迁移生效。
            transaction.commit().map_err(migration_error)?;
        }
        // 迁移后校验 7 表与索引完整性（P1-11，架构 §3.2/§6.4）。
        self.verify_schema()?;
        // 已是目标版本则无需操作。
        Ok(())
    }

    // 校验 7 张业务表与关键索引齐全，缺失返回 SCHEMA_INCOMPLETE。
    fn verify_schema(&self) -> Result<(), DatabaseError> {
        // 需要存在的表清单（schema v1）。
        const TABLES: [&str; 7] = [
            "packages",
            "package_versions",
            "repositories",
            "services",
            "service_events",
            "environment_entries",
            "operation_records",
        ];
        // 需要存在的索引清单（schema v1）。
        const INDEXES: [&str; 4] = [
            "idx_service_events_service_time",
            "idx_service_events_sequence",
            "idx_environment_package",
            "idx_operation_status",
        ];
        // 逐个核对表是否存在。
        for name in TABLES {
            // 查询 sqlite_master 中的表定义。
            let found: i64 = self
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [name],
                    |row| row.get(0),
                )
                .map_err(migration_error)?;
            // 缺表即判不完整。
            if found == 0 {
                return Err(DatabaseError::new(
                    ErrorCode::StorageSchemaIncomplete,
                    format!("数据库缺少表：{name}"),
                ));
            }
        }
        // 逐个核对索引是否存在。
        for name in INDEXES {
            // 查询 sqlite_master 中的索引定义。
            let found: i64 = self
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [name],
                    |row| row.get(0),
                )
                .map_err(migration_error)?;
            // 缺索引即判不完整。
            if found == 0 {
                return Err(DatabaseError::new(
                    ErrorCode::StorageSchemaIncomplete,
                    format!("数据库缺少索引：{name}"),
                ));
            }
        }
        Ok(())
    }

    /// 当前 schema 版本。
    pub fn schema_version(&self) -> Result<i64, DatabaseError> {
        // 直接读取 `user_version` 并映射为查询错误。
        self.connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(query_error)
    }
}

// 把迁移阶段的 rusqlite 错误转换为存储错误。
fn migration_error(error: rusqlite::Error) -> DatabaseError {
    // 统一归类为迁移失败。
    DatabaseError::new(
        ErrorCode::StorageMigrationFailed,
        format!("数据库迁移失败：{error}"),
    )
}

// 把查询阶段的 rusqlite 错误转换为存储错误。
pub(crate) fn query_error(error: rusqlite::Error) -> DatabaseError {
    // 统一归类为查询失败。
    DatabaseError::new(
        ErrorCode::StorageQueryFailed,
        format!("数据库查询失败：{error}"),
    )
}

// 把写入阶段的 rusqlite 错误转换为存储错误。
pub(crate) fn write_error(error: rusqlite::Error) -> DatabaseError {
    // 约束冲突与其他写入错误需要区分错误码。
    let code = match &error {
        // 唯一/外键等约束冲突归类为约束违反。
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            ErrorCode::StorageConstraintViolation
        }
        // 其余情况按普通查询失败处理。
        _ => ErrorCode::StorageQueryFailed,
    };
    // 组装带错误码的写入错误。
    DatabaseError::new(code, format!("数据库写入失败：{error}"))
}

// 把数据库中的字符串枚举值反序列化为领域枚举。
pub(crate) fn decode_enum<T>(raw: &str, field: &str) -> Result<T, DatabaseError>
where
    T: serde::de::DeserializeOwned,
{
    // 把原始文本包成 JSON 字符串后交给 serde 解码。
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).map_err(|error| {
        DatabaseError::new(
            ErrorCode::StorageCorrupted,
            format!("字段 {field} 的取值无法解析：{error}"),
        )
    })
}

// 把数据库中的文本解析为 UUID。
pub(crate) fn parse_uuid(raw: &str, field: &str) -> Result<uuid::Uuid, DatabaseError> {
    // 解析失败说明数据损坏，返回明确字段名便于排查。
    uuid::Uuid::parse_str(raw).map_err(|error| {
        DatabaseError::new(
            ErrorCode::StorageCorrupted,
            format!("字段 {field} 不是合法 UUID：{error}"),
        )
    })
}

// 把可空的整数列安全转换为 u16。
pub(crate) fn to_u16(value: Option<i64>, field: &str) -> Result<Option<u16>, DatabaseError> {
    // 区分空值与越界两种情况。
    match value {
        // 列为空时保持 None。
        None => Ok(None),
        // 有值时尝试转换，越界视为数据损坏。
        Some(value) => u16::try_from(value).map(Some).map_err(|_| {
            DatabaseError::new(
                ErrorCode::StorageCorrupted,
                format!("字段 {field} 超出 u16 范围"),
            )
        }),
    }
}

// 单元测试模块：验证迁移的幂等性。
#[cfg(test)]
mod tests {
    // 引入被测模块全部符号。
    use super::*;

    // 内存库重复迁移后版本应保持不变。
    #[test]
    fn migrates_in_memory_database_once() {
        // 打开内存数据库，初始化即完成首次迁移。
        let database = Database::open_in_memory().unwrap();
        // 首次迁移后版本应为 1。
        assert_eq!(database.schema_version().unwrap(), 1);

        // 再次手动迁移以验证幂等。
        let mut database = database;
        database.migrate().unwrap();
        // 版本仍应保持为 1。
        assert_eq!(database.schema_version().unwrap(), 1);
    }

    // 迁移后缺表/缺索引应返回 SCHEMA_INCOMPLETE（P1-11，架构 §6.4）。
    #[test]
    fn verify_schema_rejects_missing_table() {
        // 打开内存数据库，初始化即完成首次迁移。
        let mut database = Database::open_in_memory().unwrap();
        // 删掉一张业务表模拟损坏库。
        database
            .connection
            .execute_batch("DROP TABLE services")
            .unwrap();
        // 再次迁移校验应失败。
        let error = database.migrate().unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageSchemaIncomplete);

        // 删掉一个索引同样应判不完整。
        let mut database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch("DROP INDEX idx_operation_status")
            .unwrap();
        let error = database.migrate().unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageSchemaIncomplete);
    }
}
