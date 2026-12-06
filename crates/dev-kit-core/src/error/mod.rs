//! 错误对象、错误链、日志片段与警告。
//!
//! 与 `doc/02_Architecture/IPC_Error_Model_Draft.md` 的确认项一致：
//! `message` 固定中文、`severity` 两级、日志片段上限 100 条、错误链上限 8 层、
//! `location` 仅在 debug 构建序列化、警告与错误分离。

// 错误码目录单独成文件，仅在此重导出。
mod code;

// 对外暴露稳定错误码类型。
pub use code::ErrorCode;

// 序列化与反序列化所需依赖，以及 ID、时间戳类型。
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::TimestampMs;

/// 响应内嵌日志片段上限。
pub const MAX_LOG_ENTRIES: usize = 100;

/// 错误链深度上限。
pub const MAX_CAUSE_DEPTH: usize = 8;

/// 错误级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorSeverity {
    /// 普通可恢复错误。
    Error,
    /// 致命错误，通常需要终止当前操作。
    Fatal,
}

/// 关联实体类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityType {
    /// 包级实体。
    Package,
    /// 包版本实体。
    PackageVersion,
    /// 服务实体。
    Service,
    /// 仓库实体。
    Repository,
    /// 环境变量条目。
    EnvironmentEntry,
    /// 异步操作记录。
    Operation,
}

/// 关联实体引用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntityRef {
    /// 实体类型，JSON 字段名为 `type`。
    #[serde(rename = "type")]
    pub entity_type: EntityType,
    /// 实体主键。
    pub id: Uuid,
}

/// 代码位置；release 构建不序列化。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// 所属模块名。
    pub module: String,
    /// 源文件名，可选。
    pub file: Option<String>,
    /// 行号，可选。
    pub line: Option<u32>,
}

/// 错误链中的一层。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cause {
    /// 该层对应的稳定错误码，可能缺失。
    pub code: Option<ErrorCode>,
    /// 该层的中文描述。
    pub message: String,
    /// 该层发生位置，仅 debug 构建序列化。
    #[cfg_attr(not(debug_assertions), serde(skip_serializing))]
    pub location: Option<Location>,
}

/// 日志级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LogLevel {
    /// 最细粒度追踪。
    Trace,
    /// 调试信息。
    Debug,
    /// 常规信息。
    Info,
    /// 警告。
    Warn,
    /// 错误。
    Error,
}

/// 日志片段中的一条记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    /// 记录时间，Unix 毫秒。
    pub timestamp: TimestampMs,
    /// 日志级别。
    pub level: LogLevel,
    /// 日志目标（模块或组件名）。
    pub target: String,
    /// 已脱敏的消息正文。
    pub message: String,
}

/// 响应内嵌日志片段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogSlice {
    /// 关联的追踪 ID。
    pub trace_id: Uuid,
    /// 最近的日志条目。
    pub entries: Vec<LogEntry>,
    /// 是否因超过上限而截断。
    pub truncated: bool,
    /// 完整日志文件路径。
    pub file: String,
}

impl LogSlice {
    /// 仅保留最近 [`MAX_LOG_ENTRIES`] 条；超出时 `truncated=true`。
    ///
    /// 条目消息按 `crate::logging::redact_text` 过滤凭据，保留路径、文件名与用户名。
    pub fn new(trace_id: Uuid, file: impl Into<String>, mut entries: Vec<LogEntry>) -> Self {
        // 逐条对日志消息做脱敏，避免凭据进入响应。
        for entry in &mut entries {
            // 用脱敏后的文本覆盖原始消息。
            entry.message = crate::logging::redact_text(&entry.message);
        }
        // 判断条目数是否超过上限。
        let truncated = entries.len() > MAX_LOG_ENTRIES;
        // 超限时从头部丢弃多余条目，只留最近部分。
        if truncated {
            // 计算需要移除的条数并执行移除。
            entries.drain(..entries.len() - MAX_LOG_ENTRIES);
        }
        // 组装日志片段。
        Self {
            trace_id,
            entries,
            truncated,
            file: file.into(),
        }
    }

    /// 无日志片段。
    pub fn empty(trace_id: Uuid, file: impl Into<String>) -> Self {
        // 构造不含条目的空片段。
        Self {
            trace_id,
            entries: Vec::new(),
            truncated: false,
            file: file.into(),
        }
    }
}

/// 按确认规则修正错误链：超过 [`MAX_CAUSE_DEPTH`] 时只保留根因与最后一层。
pub fn normalized_cause_chain(mut chain: Vec<Cause>) -> Vec<Cause> {
    // 仅在超过深度上限时才做裁剪。
    if chain.len() > MAX_CAUSE_DEPTH {
        // 取出最后一层，随后会被重新追加。
        let last = chain.pop().expect("chain is not empty");
        // 只保留根因。
        chain.truncate(1);
        // 把最后一层接回，形成根因 + 末层的结构。
        chain.push(last);
    }
    // 返回处理后的错误链。
    chain
}

/// 错误对象（`response.error`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorObject {
    /// 稳定错误码。
    pub code: ErrorCode,
    /// 中文兜底文案；UI 按 `code` 查 i18n 资源，查不到时回退此字段。
    pub message: String,
    /// 错误级别。
    pub severity: ErrorSeverity,
    /// 是否可重试。
    pub retryable: bool,
    /// 建议的重试等待毫秒数。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// 请求追踪 ID。
    pub trace_id: Uuid,
    /// 请求 ID，用于关联客户端请求。
    pub request_id: Uuid,
    /// 关联的异步操作 ID。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<Uuid>,
    /// 关联实体列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<EntityRef>,
    /// 错误发生位置，仅 debug 构建序列化。
    #[cfg_attr(not(debug_assertions), serde(skip_serializing))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// 错误发生时间，Unix 毫秒。
    pub occurred_at: TimestampMs,
    /// 结构化附加细节。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// 错误链，按规则裁剪。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cause_chain: Vec<Cause>,
    /// 随错误返回的日志片段。
    pub log: LogSlice,
}

/// 构造错误对象所需的请求上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorContext {
    /// 请求追踪 ID。
    pub trace_id: Uuid,
    /// 请求 ID。
    pub request_id: Uuid,
    /// 错误发生时间。
    pub occurred_at: TimestampMs,
}

impl ErrorObject {
    /// 以最小必填信息构造错误对象，其余字段留空。
    pub fn new(
        code: ErrorCode,
        message: impl Into<String>,
        severity: ErrorSeverity,
        retryable: bool,
        context: ErrorContext,
        log: LogSlice,
    ) -> Self {
        // 按字段逐一初始化，可选字段统一置空。
        Self {
            code,
            message: message.into(),
            severity,
            retryable,
            retry_after_ms: None,
            trace_id: context.trace_id,
            request_id: context.request_id,
            operation_id: None,
            entities: Vec::new(),
            location: None,
            occurred_at: context.occurred_at,
            details: None,
            cause_chain: Vec::new(),
            log,
        }
    }

    /// 附加关联的异步操作 ID。
    pub fn with_operation_id(mut self, operation_id: Uuid) -> Self {
        // 写入操作 ID 后返回自身，支持链式调用。
        self.operation_id = Some(operation_id);
        self
    }

    /// 附加关联实体列表。
    pub fn with_entities(mut self, entities: Vec<EntityRef>) -> Self {
        // 记录实体引用。
        self.entities = entities;
        self
    }

    /// 附加错误发生位置。
    pub fn with_location(mut self, location: Location) -> Self {
        // 记录位置信息。
        self.location = Some(location);
        self
    }

    /// 附加结构化细节。
    pub fn with_details(mut self, details: Value) -> Self {
        // 记录细节 JSON。
        self.details = Some(details);
        self
    }

    /// 附加建议重试等待时间。
    pub fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        // 记录等待毫秒数。
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    /// 写入错误链，并按 [`MAX_CAUSE_DEPTH`] 截断。
    pub fn with_cause_chain(mut self, cause_chain: Vec<Cause>) -> Self {
        // 写入前先按上限规范化。
        self.cause_chain = normalized_cause_chain(cause_chain);
        self
    }
}

/// 警告对象（`response.warnings`），与错误分开。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarningObject {
    /// 稳定错误码，警告同样复用错误码目录。
    pub code: ErrorCode,
    /// 中文兜底文案；UI 按 `code` 查 i18n 资源。
    pub message: String,
    /// 警告发生时间，Unix 毫秒。
    pub occurred_at: TimestampMs,
    /// 关联实体列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<EntityRef>,
    /// 结构化附加细节。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl WarningObject {
    /// 以错误码、文案与时间构造警告对象。
    pub fn new(code: ErrorCode, message: impl Into<String>, occurred_at: TimestampMs) -> Self {
        // 可选字段先置为 None，等待后续补充。
        Self {
            code,
            message: message.into(),
            occurred_at,
            entities: Vec::new(),
            details: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 构造第 index 层错误链，便于验证裁剪规则。
    fn cause(index: usize) -> Cause {
        Cause {
            code: None,
            message: format!("cause {index}"),
            location: None,
        }
    }

    #[test]
    fn log_slice_keeps_latest_hundred() {
        // 生成 150 条日志条目，验证只保留最近 100 条。
        let entries: Vec<LogEntry> = (0..150)
            .map(|index| LogEntry {
                timestamp: index,
                level: LogLevel::Info,
                target: "test".to_owned(),
                message: format!("line {index}"),
            })
            .collect();

        // 按上限构造日志片段。
        let slice = LogSlice::new(Uuid::nil(), "logs/app.log", entries);
        // 应标记为已截断。
        assert!(slice.truncated);
        // 条目数应等于上限。
        assert_eq!(slice.entries.len(), MAX_LOG_ENTRIES);
        // 第一条应是从第 50 条开始的最新 100 条。
        assert_eq!(slice.entries.first().unwrap().message, "line 50");
    }

    #[test]
    fn cause_chain_is_truncated_to_root_and_last() {
        // 构造 12 层错误链。
        let chain: Vec<Cause> = (0..12).map(cause).collect();
        // 执行规范化裁剪。
        let normalized = normalized_cause_chain(chain);
        // 结果只保留根因与最后一层。
        assert_eq!(normalized.len(), 2);
        // 第一层是根因。
        assert_eq!(normalized[0].message, "cause 0");
        // 第二层是最后一层。
        assert_eq!(normalized[1].message, "cause 11");
    }

    #[test]
    fn error_object_serializes_confirmed_fields() {
        // 构造一个带细节的错误对象。
        let error = ErrorObject::new(
            ErrorCode::ServiceStartEarlyExit,
            "服务启动后立即退出",
            ErrorSeverity::Error,
            false,
            ErrorContext {
                trace_id: Uuid::nil(),
                request_id: Uuid::nil(),
                occurred_at: 1_764_547_200_123,
            },
            LogSlice::empty(Uuid::nil(), "logs/application/2026-12-01.log"),
        )
        .with_details(serde_json::json!({ "exit_code": 1 }));

        // 序列化为 JSON 以检查输出字段。
        let json = serde_json::to_value(&error).unwrap();
        // 错误码应输出稳定字符串。
        assert_eq!(json["code"], "SERVICE.START_EARLY_EXIT");
        // 级别应输出小写。
        assert_eq!(json["severity"], "error");
        // 可重试标记应为 false。
        assert_eq!(json["retryable"], false);
        // 时间戳应为毫秒整数。
        assert_eq!(json["occurred_at"], 1_764_547_200_123_i64);
        // release 或未设置时应省略 location。
        assert!(json.get("location").is_none());
        // 未设置重试等待时应省略该字段。
        assert!(json.get("retry_after_ms").is_none());
    }
}
