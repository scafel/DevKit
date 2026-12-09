//! IPC 路由：严格参数校验、方法分发与响应封装。
//!
//! 业务读写通过 [`ServiceRuntime`] 抽象；Manifest 解析、存储与监督器接入后替换
//! [`EmptyRuntime`]。契约见 `doc/02_Architecture/IPC_Method_Contract_Draft.md` v1.0。
//!
//! 所属层：Agent 应用层的适配层，位于 IPC 服务端与业务运行时之间。
//! 关键约束：参数按白名单逐个消费，未知字段直接拒绝；订阅请求不经过普通分发；
//! 请求超时（30 秒）与单条消息上限（10 MiB）由 IPC 服务端统一约束。
//! 本层只做校验、分发与视图组装，不直接持有连接，也不做业务状态变更的底层实现。

// 领域模型类型：状态枚举、时间戳、UUID 与当前毫秒时间。
use dev_kit_core::domain::{
    DesiredState, PackageCategory, PackageVersionStatus, RepositoryScanState, ServiceStatus,
    TimestampMs, Uuid, now_millis, parse_uuid_v4_canonical,
};
// 统一错误码与错误对象，用于构造失败响应。
use dev_kit_core::error::{ErrorCode, ErrorContext, ErrorObject, ErrorSeverity, LogSlice};
// IPC 信封与方法枚举，定义线上请求与响应的结构。
use dev_kit_core::ipc::{EventEnvelope, Method, RequestEnvelope, ResponseEnvelope};
// 反序列化约束，供参数读取枚举值时复用。
use serde::de::DeserializeOwned;
// 视图结构的序列化与派生宏。
use serde::{Deserialize, Serialize};
// 动态 JSON 值、有序 Map 与 json! 宏，用于组装响应体。
use serde_json::{Map, Value, json};

// 与本层衔接的服务端抽象：处理器 trait 与订阅描述。
use crate::ipc_server::{Handler, Subscription};

/// 后端返回的业务错误。
#[derive(Debug, Clone)]
pub struct BackendError {
    // 稳定错误码，客户端据此区分失败原因。
    pub code: ErrorCode,
    // 可直接展示给用户的中文说明。
    pub message: String,
    // 标记本次失败是否值得原地重试。
    pub retryable: bool,
}

impl BackendError {
    // 统一构造入口，避免各处手工拼装错误字段。
    pub fn new(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        // 把调用方传入的消息转换为自有字符串后组装错误。
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }
}

/// 服务视图，同时返回 id 与展示所需的名称、版本。
#[derive(Debug, Clone, Serialize)]
pub struct ServiceView {
    // 服务实例的唯一标识。
    pub id: Uuid,
    // 服务当前绑定的包版本标识。
    pub package_version_id: Uuid,
    // 所属包的业务标识，例如 redis。
    pub package_id: String,
    // 界面展示用的名称。
    pub display_name: String,
    // 当前版本号字符串。
    pub version: String,
    // 目标操作系统平台。
    pub platform: String,
    // CPU 架构标识。
    pub architecture: String,
    // 用户期望的运行状态。
    pub desired_state: DesiredState,
    // 监督器观测到的实际状态。
    pub observed_state: ServiceStatus,
    // 运行中的进程号，未运行时为空。
    pub pid: Option<u32>,
    // 进程启动时间戳，未运行时为空。
    pub process_started_at: Option<TimestampMs>,
    // 最近一次健康检查结果。
    pub health: Option<HealthView>,
    // 该视图最后一次更新的时间。
    pub updated_at: TimestampMs,
}

// 健康检查视图：状态与检查时间。
#[derive(Debug, Clone, Serialize)]
pub struct HealthView {
    // 健康检查结论。
    pub state: HealthState,
    // 本次检查发生的时刻，未检查为空。
    pub checked_at: Option<TimestampMs>,
}

// 健康检查结论，序列化为小写字符串供客户端比较。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthState {
    // 尚未执行过健康检查。
    Unknown,
    // 最近一次检查通过。
    Healthy,
    // 最近一次检查失败。
    Unhealthy,
}

/// 仓库视图：`repository.list` 的返回项，字段与扫描缓存一致。
#[derive(Debug, Clone, Serialize)]
pub struct RepositoryView {
    // 仓库唯一标识。
    pub id: Uuid,
    // 仓库展示名称。
    pub name: String,
    // 仓库所在路径或位置。
    pub location: String,
    // 是否启用该仓库参与扫描。
    pub enabled: bool,
    // 仓库当前扫描进度状态。
    pub scan_state: RepositoryScanState,
    // 上次扫描完成时间，从未扫描为空。
    pub last_scan_at: Option<TimestampMs>,
    // 已发现的包数量。
    pub package_count: u64,
    // 上次扫描的原始结果摘要，便于界面展示细节。
    pub last_scan_result: Option<Value>,
}

/// 包视图：`package.list` 的返回项。
#[derive(Debug, Clone, Serialize)]
pub struct PackageView {
    // 包的业务标识。
    pub package_id: String,
    // 包展示名称。
    pub display_name: String,
    // 包所属分类（SDK 或 Service）。
    pub category: PackageCategory,
    // 当前激活版本标识，无激活版本为空。
    pub current_version_id: Option<Uuid>,
    // 当前激活版本号文本。
    pub current_version: Option<String>,
    // 该包下已发现的全部版本。
    pub versions: Vec<PackageVersionView>,
}

// 包版本视图：单个可安装版本的元数据。
#[derive(Debug, Clone, Serialize)]
pub struct PackageVersionView {
    // 版本唯一标识。
    pub id: Uuid,
    // 版本号文本。
    pub version: String,
    // 该版本适用的操作系统平台。
    pub platform: String,
    // 该版本适用的 CPU 架构。
    pub architecture: String,
    // 版本当前状态（可用、已安装等）。
    pub status: PackageVersionStatus,
    // 版本在磁盘上的安装路径。
    pub install_path: String,
}

// 运行时状态总览：Agent、数据库、服务计数与事件序号。
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeStatus {
    // Agent 自身的基础信息。
    pub agent: AgentInfo,
    // 数据库连接与迁移状态。
    pub database: DatabaseInfo,
    // 各类服务的数量统计。
    pub services: ServiceCounts,
    // 已产生的最大事件序号。
    pub latest_event_sequence: u64,
}

// Agent 进程信息，供 GUI 识别当前实例。
#[derive(Debug, Clone, Serialize)]
pub struct AgentInfo {
    // 当前 Agent 进程号。
    pub pid: u32,
    // Agent 程序版本，取自编译期包版本。
    pub version: String,
    // Agent 进程启动时间。
    pub started_at: TimestampMs,
    /// Agent 数据根目录（可执行文件所在目录）；GUI 据此识别并替换其他解压目录的旧实例。
    pub root: String,
}

// 数据库状态，用字符串承载状态名。
#[derive(Debug, Clone, Serialize)]
pub struct DatabaseInfo {
    // 当前数据库状态，例如 ready 或 failed。
    pub state: String,
}

/// 一条待写入用户环境变量的条目；`PATH` 条目按追加项处理。
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentEntry {
    // 环境变量名。
    pub name: String,
    // 环境变量值。
    pub value: String,
    // 该条目是否已成功写入系统环境。
    pub applied: bool,
    // 是否可被 `environment.apply` 批量写入（SDK 条目为真，服务条目为假，决策 B4）。
    pub batch: bool,
    // 是否为 DevKit 托管条目（托管条目可直接移除，非托管需 force，决策 B10）。
    pub managed: bool,
}

// 环境变量处理报告，含平台支持情况与逐条结果。
#[derive(Debug, Clone, Serialize, Default)]
pub struct EnvironmentReport {
    // 当前平台是否支持自动写入环境变量。
    pub supported: bool,
    // 每个环境变量条目的处理结果。
    pub entries: Vec<EnvironmentEntry>,
}

// 服务状态计数，用于概览面板。
#[derive(Debug, Clone, Serialize)]
pub struct ServiceCounts {
    // 服务总数。
    pub total: u32,
    // 正在运行的服务数。
    pub running: u32,
    // 已停止的服务数。
    pub stopped: u32,
    // 启动失败的服务数。
    pub failed: u32,
    // 状态未知的服务数。
    pub unknown: u32,
}

// 异步操作受理结果：是否受理、操作号与是否空操作。
#[derive(Debug, Clone, Serialize)]
pub struct OperationAccepted {
    // 操作是否已被受理。
    pub accepted: bool,
    // 异步操作标识，空操作时省略该字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<Uuid>,
    // 是否因为目标状态已满足而未真正执行。
    pub noop: bool,
}

impl OperationAccepted {
    // 构造真正开始执行的受理结果。
    pub fn accepted(operation_id: Uuid) -> Self {
        // 标记受理并携带操作号。
        Self {
            accepted: true,
            operation_id: Some(operation_id),
            noop: false,
        }
    }

    // 构造空操作结果：受理但没有产生新的操作。
    pub fn noop() -> Self {
        // 受理但不返回操作号，并标记为空操作。
        Self {
            accepted: true,
            operation_id: None,
            noop: true,
        }
    }
}

// 批量操作结果：成功、失败与跳过的服务列表。
#[derive(Debug, Clone, Serialize)]
pub struct BatchResult {
    // 操作成功的服务标识。
    pub succeeded: Vec<Uuid>,
    // 操作失败的服务及其错误信息。
    pub failed: Vec<BatchFailure>,
    // 因前置条件被跳过的服务。
    pub skipped: Vec<BatchSkip>,
}

// 批量操作中的单项失败记录。
#[derive(Debug, Clone, Serialize)]
pub struct BatchFailure {
    // 失败的服务标识。
    pub service_id: Uuid,
    // 失败错误码。
    pub code: ErrorCode,
    // 失败原因描述。
    pub message: String,
}

// 批量操作中的单项跳过记录。
#[derive(Debug, Clone, Serialize)]
pub struct BatchSkip {
    // 被跳过的服务标识。
    pub service_id: Uuid,
    // 跳过原因。
    pub reason: SkipReason,
}

// 批量操作的跳过原因，序列化为蛇形字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    // 服务已在运行，无需再启动。
    AlreadyRunning,
    // 服务已停止，无需再停止。
    AlreadyStopped,
    // 服务尚未安装。
    NotInstalled,
    // 依赖服务失败导致跳过。
    DependencyFailed,
    // 未通过筛选条件。
    FilteredOut,
    // 服务正忙，稍后再试。
    Busy,
}

// 全局事件分页结果。
#[derive(Debug, Clone, Serialize)]
pub struct EventsPage {
    // 当前页的事件列表。
    pub events: Vec<dev_kit_core::ipc::EventEnvelope>,
    // 服务端已产生的最新事件序号。
    pub latest_sequence: u64,
    // 是否还有更早或更多事件可继续拉取。
    pub has_more: bool,
}

/// 单服务事件页：与推送事件一致，返回带 sequence 的事件信封。
#[derive(Debug, Clone, Serialize)]
pub struct ServiceEventsPage {
    // 该服务的事件列表。
    pub events: Vec<dev_kit_core::ipc::EventEnvelope>,
    // 是否还有更多历史事件。
    pub has_more: bool,
}

/// 关闭结果：成功停止的服务数量。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ShutdownOutcome {
    // 关闭过程中成功停止的服务数量。
    pub stopped: u32,
}

// 输出流选择，决定读取标准输出、标准错误或两者。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputStream {
    // 仅读取标准输出。
    Stdout,
    // 仅读取标准错误。
    Stderr,
    // 同时读取两者。
    Both,
}

// 一段输出内容及其来源信息。
#[derive(Debug, Clone, Serialize)]
pub struct OutputChunk {
    // 输出所属的流名称。
    pub stream: String,
    // 输出文件在磁盘上的路径。
    pub path: String,
    // 读取到的文本内容。
    pub content: String,
    // 内容是否因长度限制被截断。
    pub truncated: bool,
}

// 操作记录视图，描述一次生命周期操作的状态。
#[derive(Debug, Clone, Serialize)]
pub struct OperationView {
    // 操作唯一标识。
    pub id: Uuid,
    /// 生命周期操作类型（start/stop/restart/reload），枚举映射待补充。
    pub operation_type: String,
    // 操作当前的执行状态。
    pub status: dev_kit_core::domain::OperationStatus,
    // 关联的服务标识，系统级操作时为空。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_id: Option<Uuid>,
    // 操作开始时间。
    pub started_at: TimestampMs,
    // 操作结束时间，未结束时为空。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<TimestampMs>,
    // 失败时的错误码文本。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    // 失败时的错误描述。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// 业务运行时抽象；真实实现由 Manifest、存储与监督器提供。
pub trait ServiceRuntime: Send + Sync {
    // 汇总 Agent、数据库与服务计数的运行状态。
    fn status(&self) -> RuntimeStatus;
    // 列出全部服务视图。
    fn list_services(&self) -> Vec<ServiceView>;
    // 按标识查询单个服务视图。
    fn service(&self, service_id: Uuid) -> Option<ServiceView>;
    // 启动指定服务并返回受理结果。
    fn start(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError>;
    // 停止指定服务并返回受理结果。
    fn stop(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError>;
    // 重启指定服务并返回受理结果。
    fn restart(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError>;
    // 重载指定服务的配置并返回受理结果。
    fn reload(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError>;
    // 批量启动全部服务。
    fn start_all(&self) -> BatchResult;
    // 批量停止全部服务。
    fn stop_all(&self) -> BatchResult;
    // 批量重启全部服务。
    fn restart_all(&self) -> BatchResult;
    /// 强制退出单个服务；返回是否实际终止了受管进程。
    fn force_exit(&self, service_id: Uuid) -> Result<bool, BackendError>;
    /// 停止全部服务后关闭 Agent；仍有未停服务且未指定 force 时返回错误。
    fn shutdown(&self, force: bool) -> Result<ShutdownOutcome, BackendError>;
    // 拉取指定序号之后的事件分页。
    fn events_since(&self, after_sequence: u64, limit: usize) -> EventsPage;
    // 按服务拉取事件，可指定向前翻页的序号游标。
    fn service_events(
        &self,
        service_id: Uuid,
        limit: usize,
        before_sequence: Option<u64>,
    ) -> Result<ServiceEventsPage, BackendError>;
    // 读取服务输出日志片段。
    fn output(
        &self,
        service_id: Uuid,
        stream: OutputStream,
        tail_lines: usize,
    ) -> Result<Vec<OutputChunk>, BackendError>;
    // 按标识查询操作记录视图。
    fn operation(&self, operation_id: Uuid) -> Option<OperationView>;

    /// 实时扫描并返回仓库列表；默认实现表示运行时不支持仓库。
    fn repositories(&self) -> Result<Vec<RepositoryView>, BackendError> {
        // 默认视为没有仓库可返回。
        Ok(Vec::new())
    }

    /// 读取包缓存；默认实现返回空列表。
    fn packages(
        &self,
        _category: Option<PackageCategory>,
    ) -> Result<Vec<PackageView>, BackendError> {
        // 默认视为没有任何包缓存。
        Ok(Vec::new())
    }

    /// 切换服务使用的包版本。
    fn switch_service_version(
        &self,
        service_id: Uuid,
        _version_id: Uuid,
    ) -> Result<ServiceView, BackendError> {
        // 默认不支持切换，按服务不存在返回。
        Err(service_not_found(service_id))
    }

    /// 激活 SDK 包版本。
    fn activate_package_version(
        &self,
        package_id: &str,
        _version_id: Uuid,
    ) -> Result<PackageView, BackendError> {
        // 默认实现直接报告包不存在。
        Err(BackendError::new(
            ErrorCode::InstallPackageNotFound,
            format!("包不存在：{package_id}"),
            false,
        ))
    }

    /// 当前激活 SDK 对应的用户环境变量清单。
    fn environment(&self) -> Result<EnvironmentReport, BackendError> {
        // 默认返回空报告，表示未接入环境管理。
        Ok(EnvironmentReport::default())
    }

    /// 项目环境配置列表。
    fn project_catalog(&self) -> Result<Value, BackendError> {
        // 默认返回空目录结构，保持字段形状与真实实现一致。
        Ok(json!({ "active_id": "", "config_path": "", "projects": [] }))
    }

    /// 切换项目环境并写入用户环境变量。
    fn apply_project(&self, project_id: &str) -> Result<Value, BackendError> {
        // 默认实现报告项目环境不存在。
        Err(BackendError::new(
            ErrorCode::EnvironmentProjectNotActive,
            format!("项目环境配置不存在：{project_id}"),
            false,
        ))
    }

    /// 在系统文件管理器中打开项目配置目录。
    fn open_project_config(&self) -> Result<(), BackendError> {
        // 默认实现报告配置目录不可用。
        Err(BackendError::new(
            ErrorCode::EnvironmentProjectSwitchFailed,
            "项目配置目录不可用",
            false,
        ))
    }

    /// 在系统文件管理器中打开包目录。
    fn open_package_directory(&self, package_id: &str) -> Result<(), BackendError> {
        // 默认实现报告包不存在。
        Err(BackendError::new(
            ErrorCode::InstallPackageNotFound,
            format!("包不存在：{package_id}"),
            false,
        ))
    }

    /// 在系统文件管理器中打开 SDK/Service 分类目录。
    fn open_category_directory(&self, category: PackageCategory) -> Result<(), BackendError> {
        // 默认实现报告分类目录不存在。
        Err(BackendError::new(
            ErrorCode::RepositoryLocationNotFound,
            format!("分类目录不存在：{}", category.as_str()),
            false,
        ))
    }

    /// 读取 SDK/Service 的 DevKit.toml 帮助文档内容。
    fn help_document(&self, category: PackageCategory) -> Result<String, BackendError> {
        // 默认实现报告帮助文档缺失。
        Err(BackendError::new(
            ErrorCode::ManifestNotFound,
            format!("帮助文档不存在：{}", category.as_str()),
            false,
        ))
    }

    /// 将环境变量写入当前用户环境。
    fn apply_environment(&self) -> Result<EnvironmentReport, BackendError> {
        // 默认退化为只读查询，不产生写入副作用。
        self.environment()
    }

    /// 将单条环境变量加入当前用户环境。
    fn apply_environment_entry(
        &self,
        _name: &str,
        _value: &str,
    ) -> Result<EnvironmentReport, BackendError> {
        // 默认退化为只读查询，不产生写入副作用。
        self.environment()
    }

    /// 从当前用户环境移除单条环境变量；非托管条目需显式 `force`（决策 B10）。
    fn remove_environment_entry(
        &self,
        _name: &str,
        _value: &str,
        _force: bool,
    ) -> Result<EnvironmentReport, BackendError> {
        // 默认退化为只读查询，不产生写入副作用。
        self.environment()
    }

    /// 从托管备份恢复用户环境变量；`backup` 缺省为最近一次备份。
    fn rollback_environment(&self, _backup: Option<&str>) -> Result<Value, BackendError> {
        // 默认实现报告当前平台不支持回滚。
        Err(BackendError::new(
            ErrorCode::EnvironmentScopeUnsupported,
            "当前平台不支持环境变量回滚",
            false,
        ))
    }

    /// 汇总平台诊断与数据目录信息。
    fn diagnostics_info(&self) -> Result<Value, BackendError> {
        // 默认返回空结构的诊断信息。
        Ok(json!({
            "root": "",
            "platform": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "endpoint": "", "agent_version": "" },
            "database": { "path": "", "size_bytes": 0 },
            "logs": { "directory": "", "files": [] },
            "config": { "path": "" },
        }))
    }

    /// 读取应用日志文件尾部；`tail_lines` 为 1..=1000。
    fn diagnostics_read_log(&self, _file: &str, _tail_lines: u32) -> Result<Value, BackendError> {
        // 默认实现报告日志文件不存在。
        Err(BackendError::new(
            ErrorCode::StorageNotFound,
            "日志文件不存在",
            false,
        ))
    }

    /// 在文件管理器中打开数据目录。
    fn diagnostics_open_data_directory(&self) -> Result<(), BackendError> {
        // 默认实现报告数据目录不可用。
        Err(BackendError::new(
            ErrorCode::RepositoryAccessDenied,
            "数据目录不可用",
            false,
        ))
    }
}

/// 尚未接入 Manifest/存储/监督器时的空运行时。
#[derive(Clone)]
pub struct EmptyRuntime;

impl ServiceRuntime for EmptyRuntime {
    // 返回可展示的运行状态，数据库标记为失败以提示尚未接入。
    fn status(&self) -> RuntimeStatus {
        // 组装空运行时的状态快照。
        RuntimeStatus {
            agent: AgentInfo {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                started_at: now_millis(),
                root: String::new(),
            },
            database: DatabaseInfo {
                state: "failed".to_owned(),
            },
            services: ServiceCounts {
                total: 0,
                running: 0,
                stopped: 0,
                failed: 0,
                unknown: 0,
            },
            latest_event_sequence: 0,
        }
    }

    // 空运行时没有任何服务。
    fn list_services(&self) -> Vec<ServiceView> {
        // 返回空列表。
        Vec::new()
    }

    // 空运行时查不到任何服务。
    fn service(&self, _service_id: Uuid) -> Option<ServiceView> {
        // 始终返回空。
        None
    }

    // 空运行时无法启动服务，统一按服务不存在报错。
    fn start(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 返回服务不存在错误。
        Err(service_not_found(service_id))
    }

    // 空运行时无法停止服务，统一按服务不存在报错。
    fn stop(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 返回服务不存在错误。
        Err(service_not_found(service_id))
    }

    // 空运行时无法重启服务，统一按服务不存在报错。
    fn restart(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 返回服务不存在错误。
        Err(service_not_found(service_id))
    }

    // 空运行时无法重载服务，统一按服务不存在报错。
    fn reload(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 返回服务不存在错误。
        Err(service_not_found(service_id))
    }

    // 空运行时的批量启动没有任何目标。
    fn start_all(&self) -> BatchResult {
        // 返回空的批量结果。
        empty_batch()
    }

    // 空运行时的批量停止没有任何目标。
    fn stop_all(&self) -> BatchResult {
        // 返回空的批量结果。
        empty_batch()
    }

    // 空运行时的批量重启没有任何目标。
    fn restart_all(&self) -> BatchResult {
        // 返回空的批量结果。
        empty_batch()
    }

    // 空运行时没有可强制退出的服务。
    fn force_exit(&self, service_id: Uuid) -> Result<bool, BackendError> {
        // 返回服务不存在错误。
        Err(service_not_found(service_id))
    }

    // 空运行时直接视为关闭成功且未停止任何服务。
    fn shutdown(&self, _force: bool) -> Result<ShutdownOutcome, BackendError> {
        // 返回停止数为零的关闭结果。
        Ok(ShutdownOutcome { stopped: 0 })
    }

    // 空运行时没有任何事件。
    fn events_since(&self, _after_sequence: u64, _limit: usize) -> EventsPage {
        // 返回空事件页且序号为零。
        EventsPage {
            events: Vec::new(),
            latest_sequence: 0,
            has_more: false,
        }
    }

    // 空运行时没有服务级事件。
    fn service_events(
        &self,
        service_id: Uuid,
        _limit: usize,
        _before_sequence: Option<u64>,
    ) -> Result<ServiceEventsPage, BackendError> {
        // 返回服务不存在错误。
        Err(service_not_found(service_id))
    }

    // 空运行时无法读取服务输出。
    fn output(
        &self,
        service_id: Uuid,
        _stream: OutputStream,
        _tail_lines: usize,
    ) -> Result<Vec<OutputChunk>, BackendError> {
        // 返回服务不存在错误。
        Err(service_not_found(service_id))
    }

    // 空运行时没有任何操作记录。
    fn operation(&self, _operation_id: Uuid) -> Option<OperationView> {
        // 始终返回空。
        None
    }
}

// 构造“服务不存在”的标准业务错误。
fn service_not_found(service_id: Uuid) -> BackendError {
    // 以服务标识生成用户可读的错误描述。
    BackendError::new(
        ErrorCode::ServiceNotFound,
        format!("服务不存在：{service_id}"),
        false,
    )
}

// 构造空的批量操作结果。
fn empty_batch() -> BatchResult {
    // 三个分组均为空列表。
    BatchResult {
        succeeded: Vec::new(),
        failed: Vec::new(),
        skipped: Vec::new(),
    }
}

/// 方法路由器。
#[derive(Clone)]
pub struct Router<R> {
    // 业务运行时实现，注入以屏蔽具体后端。
    runtime: R,
    // 日志文件路径，用于填充错误对象的日志切片。
    log_file: String,
}

impl<R: ServiceRuntime> Router<R> {
    // 创建路由器并接管运行时与日志路径。
    pub fn new(runtime: R, log_file: impl Into<String>) -> Self {
        // 保存运行时并把日志路径转为自有字符串。
        Self {
            runtime,
            log_file: log_file.into(),
        }
    }

    // 按方法名把请求分发到对应处理函数，并统一包装成功或失败响应。
    fn dispatch(&self, request: RequestEnvelope) -> ResponseEnvelope {
        // 先取出请求号，后续响应必须原样带回。
        let request_id = request.request_id;
        // 依据方法枚举执行具体处理，得到可能失败的 JSON 结果。
        let result = match request.method {
            // 连通性探测，不读取业务状态。
            Method::SystemPing => ping(&request.params),
            // 返回 Agent 运行状态总览。
            Method::SystemGetStatus => self.get_status(),
            // 按序号增量拉取事件。
            Method::SystemGetEventsSince => self.get_events_since(&request.params),
            // 订阅需要长连接处理，普通分发直接拒绝。
            Method::SystemSubscribe => Err(BackendError::new(
                ErrorCode::ProtocolMethodNotImplemented,
                "system.subscribe 需要长连接处理",
                false,
            )),
            // 关闭 Agent 并停止全部服务。
            Method::SystemShutdown => self.system_shutdown(&request.params),
            // 列出服务视图，支持按包与状态过滤。
            Method::ServiceList => self.list_services(&request.params),
            // 查询单个服务的详情。
            Method::ServiceStatus => self.service_status(&request.params),
            // 启动单个服务。
            Method::ServiceStart => self.service_start(&request.params),
            // 停止单个服务。
            Method::ServiceStop => self.service_stop(&request.params),
            // 重启单个服务。
            Method::ServiceRestart => self.service_restart(&request.params),
            // 重载单个服务配置。
            Method::ServiceReload => self.service_reload(&request.params),
            // 拉取单个服务的历史事件。
            Method::ServiceGetEvents => self.service_events(&request.params),
            // 读取单个服务的输出日志。
            Method::ServiceGetOutput => self.service_output(&request.params),
            // 批量启动全部服务。
            Method::ServiceStartAll => self.start_all(&request.params),
            // 批量停止全部服务。
            Method::ServiceStopAll => self.stop_all(&request.params),
            // 批量重启全部服务。
            Method::ServiceRestartAll => self.restart_all(&request.params),
            // 强制退出单个服务进程。
            Method::ServiceForceExit => self.service_force_exit(&request.params),
            // 按标识查询操作记录。
            Method::OperationGet => self.operation_get(&request.params),
            // 扫描并返回仓库列表。
            Method::RepositoryList => self.repository_list(&request.params),
            // 列出包缓存，可按分类过滤。
            Method::PackageList => self.package_list(&request.params),
            // 切换服务绑定的包版本。
            Method::ServiceSwitchVersion => self.service_switch_version(&request.params),
            // 激活某个包的版本。
            Method::PackageActivateVersion => self.package_activate_version(&request.params),
            // 打开包对应的磁盘目录。
            Method::PackageOpenDirectory => self.package_open_directory(&request.params),
            // 打开分类根目录（SDK/Service）。
            Method::PackageOpenCategoryDirectory => {
                self.package_open_category_directory(&request.params)
            }
            // 读取分类的帮助文档。
            Method::PackageGetHelp => self.package_get_help(&request.params),
            // 查询当前用户环境变量清单。
            Method::EnvironmentList => self.environment_list(&request.params),
            // 把环境变量写入当前用户环境。
            Method::EnvironmentApply => self.environment_apply(&request.params),
            // 将单条环境变量加入当前用户环境。
            Method::EnvironmentApplyEntry => self.environment_apply_entry(&request.params),
            // 从当前用户环境移除单条环境变量。
            Method::EnvironmentRemoveEntry => self.environment_remove_entry(&request.params),
            Method::EnvironmentRollback => self.environment_rollback(&request.params),
            Method::DiagnosticsInfo => self.diagnostics_info(&request.params),
            Method::DiagnosticsReadLog => self.diagnostics_read_log(&request.params),
            Method::DiagnosticsOpenDataDirectory => {
                self.diagnostics_open_data_directory(&request.params)
            }
            // 列出项目环境配置。
            Method::ProjectList => self.project_list(&request.params),
            // 切换项目环境。
            Method::ProjectApply => self.project_apply(&request.params),
            // 打开项目配置目录。
            Method::ProjectOpenConfig => self.project_open_config(&request.params),
        };

        // 把结果包装成统一响应信封。
        match result {
            // 成功时直接封装结果体。
            Ok(value) => ResponseEnvelope::success(request_id, value),
            // 失败时补齐错误上下文后封装。
            Err(error) => self.failure(request_id, error),
        }
    }

    // 把业务错误转换为带追踪信息的失败响应。
    fn failure(&self, request_id: Uuid, error: BackendError) -> ResponseEnvelope {
        // 为本次失败生成新的追踪号。
        let trace_id = Uuid::new_v4();
        // 记录错误发生时刻。
        let occurred_at = now_millis();
        // 组装标准错误对象，附带请求号与日志切片。
        let object = ErrorObject::new(
            error.code,
            error.message,
            ErrorSeverity::Error,
            error.retryable,
            ErrorContext {
                trace_id,
                request_id,
                occurred_at,
            },
            LogSlice::empty(trace_id, self.log_file.clone()),
        );
        // 用错误对象生成失败响应。
        ResponseEnvelope::failure(request_id, object)
    }

    // 处理 system.getStatus：序列化运行时状态。
    fn get_status(&self) -> Result<Value, BackendError> {
        // 状态结构本身可序列化，这里只做失败映射。
        serialize(self.runtime.status())
    }

    // 处理 system.getEventsSince：校验增量拉取参数。
    fn get_events_since(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器以记录已消费字段。
        let mut params = Params::new(params);
        // 读取必填的起始序号。
        let after_sequence = params.take_u64("after_sequence")?;
        // 读取可选页大小，缺省为 100 条。
        let limit = params.take_optional_u32("limit")?.unwrap_or(100);
        // 校验没有多余字段。
        params.finish()?;
        // 页大小必须落在 1..=1000 之间（P0-2，防超大 limit 拖垮事件查询）。
        if limit == 0 || limit > 1000 {
            // 越界时返回参数越界错误。
            return Err(out_of_range("limit"));
        }

        // 向运行时请求该序号之后的事件分页。
        let page = self.runtime.events_since(after_sequence, limit as usize);
        // 序列化事件页。
        serialize(page)
    }

    // 处理 service.list：支持按包和状态过滤。
    fn list_services(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取可选的包标识过滤条件。
        let package_id = params.take_optional_string("package_id")?;
        // 读取可选的观测状态过滤条件。
        let observed = params.take_optional_enum::<ServiceStatus>("observed_state")?;
        // 读取可选的期望状态过滤条件。
        let desired = params.take_optional_enum::<DesiredState>("desired_state")?;
        // 确认无未知参数。
        params.finish()?;

        // 依次应用可选过滤条件后收集结果。
        let services: Vec<ServiceView> = self
            .runtime
            .list_services()
            .into_iter()
            .filter(|service| {
                // 未指定包标识时全部保留。
                package_id
                    .as_ref()
                    .is_none_or(|expected| &service.package_id == expected)
            })
            .filter(|service| observed.is_none_or(|expected| service.observed_state == expected))
            .filter(|service| desired.is_none_or(|expected| service.desired_state == expected))
            .collect();

        // 以约定字段名返回服务数组。
        Ok(json!({ "services": services }))
    }

    // 处理 service.status：按标识返回单个服务。
    fn service_status(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 确认无未知参数。
        params.finish()?;

        // 查询服务，缺失时转为标准错误。
        let service = self
            .runtime
            .service(service_id)
            .ok_or_else(|| service_not_found(service_id))?;
        // 序列化服务视图。
        serialize(service)
    }

    // 处理 service.start。
    fn service_start(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 确认无未知参数。
        params.finish()?;
        // 委托运行时启动并序列化受理结果。
        serialize(self.runtime.start(service_id)?)
    }

    // 处理 service.stop。
    fn service_stop(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 确认无未知参数。
        params.finish()?;
        // 委托运行时停止并序列化受理结果。
        serialize(self.runtime.stop(service_id)?)
    }

    // 处理 service.restart。
    fn service_restart(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 确认无未知参数。
        params.finish()?;
        // 委托运行时重启并序列化受理结果。
        serialize(self.runtime.restart(service_id)?)
    }

    // 处理 service.reload。
    fn service_reload(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 确认无未知参数。
        params.finish()?;
        // 委托运行时重载并序列化受理结果。
        serialize(self.runtime.reload(service_id)?)
    }

    // 处理 service.getEvents：按服务读取历史事件。
    fn service_events(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 读取可选页大小，缺省 100 条。
        let limit = params.take_optional_u32("limit")?.unwrap_or(100);
        // 读取可选的向前翻页游标。
        let before_sequence = params.take_optional_u64("before_sequence")?;
        // 确认无未知参数。
        params.finish()?;
        // 页大小必须落在 1..=1000 之间（P0-2）。
        if limit == 0 || limit > 1000 {
            // 越界时返回参数越界错误。
            return Err(out_of_range("limit"));
        }

        // 委托运行时查询该服务的事件页。
        let page = self
            .runtime
            .service_events(service_id, limit as usize, before_sequence)?;
        // 序列化事件页。
        serialize(page)
    }

    // 处理 service.getOutput：读取标准输出/错误日志尾部。
    fn service_output(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 读取可选输出流，缺省同时读取两者。
        let stream = params
            .take_optional_enum::<OutputStream>("stream")?
            .unwrap_or(OutputStream::Both);
        // 读取可选尾部行数，缺省 200 行。
        let tail_lines = params.take_optional_u32("tail_lines")?.unwrap_or(200);
        // 确认无未知参数。
        params.finish()?;

        // 限制尾部行数，避免一次读取过多日志。
        if tail_lines > 1000 {
            // 超限时返回参数越界。
            return Err(out_of_range("tail_lines"));
        }
        // 委托运行时读取指定流的日志片段。
        let chunks = self
            .runtime
            .output(service_id, stream, tail_lines as usize)?;
        // 以约定字段名返回输出片段。
        Ok(json!({ "streams": chunks }))
    }

    // 处理 service.startAll：批量启动。
    fn start_all(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 执行批量启动并按契约使用 started 键名。
        Ok(batch_value(self.runtime.start_all(), "started"))
    }

    // 处理 service.stopAll：批量停止。
    fn stop_all(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 执行批量停止并按契约使用 stopped 键名。
        Ok(batch_value(self.runtime.stop_all(), "stopped"))
    }

    // 处理 service.restartAll：批量重启。
    fn restart_all(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 执行批量重启并按契约使用 restarted 键名。
        Ok(batch_value(self.runtime.restart_all(), "restarted"))
    }

    // 处理 service.forceExit：强制终止受管进程。
    fn service_force_exit(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 确认无未知参数。
        params.finish()?;

        // 执行强制退出并返回是否真的终止了进程。
        let exited = self.runtime.force_exit(service_id)?;
        // 返回退出结果标记。
        Ok(json!({ "exited": exited }))
    }

    // 处理 system.shutdown：停止全部服务并退出进程。
    fn system_shutdown(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取是否强制执行，缺省为否。
        let force = params.take_optional_bool("force")?.unwrap_or(false);
        // 确认无未知参数。
        params.finish()?;

        // 先让运行时完成停止流程并获得结果。
        let outcome = self.runtime.shutdown(force)?;
        // 留出时间把响应写回连接，再退出 Agent 进程。
        std::thread::spawn(|| {
            // 短暂等待，确保响应已落盘到连接。
            std::thread::sleep(std::time::Duration::from_millis(500));
            // 立即以成功码结束进程。
            std::process::exit(0);
        });
        // 返回已受理与停止数量。
        Ok(json!({ "accepted": true, "stopped": outcome.stopped }))
    }

    // 处理 operation.get：按标识查询操作记录。
    fn operation_get(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的操作标识。
        let operation_id = params.take_uuid("operation_id")?;
        // 确认无未知参数。
        params.finish()?;

        // 查询操作记录，缺失时按存储未找到报错。
        let operation = self.runtime.operation(operation_id).ok_or_else(|| {
            // 构造存储层未找到错误。
            BackendError::new(
                ErrorCode::StorageNotFound,
                format!("操作记录不存在：{operation_id}"),
                false,
            )
        })?;
        // 序列化操作视图。
        serialize(operation)
    }

    // 处理 repository.list：实时扫描仓库。
    fn repository_list(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 扫描后以 repositories 字段返回列表。
        Ok(json!({ "repositories": self.runtime.repositories()? }))
    }

    // 处理 package.list：列出包缓存。
    fn package_list(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取可选的分类过滤条件。
        let category = params.take_optional_enum::<PackageCategory>("category")?;
        // 确认无未知参数。
        params.finish()?;
        // 以 packages 字段返回包列表。
        Ok(json!({ "packages": self.runtime.packages(category)? }))
    }

    // 处理 service.switchVersion：更换服务绑定的包版本。
    fn service_switch_version(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的服务标识。
        let service_id = params.take_uuid("service_id")?;
        // 读取必填的目标版本标识。
        let version_id = params.take_uuid("version_id")?;
        // 确认无未知参数。
        params.finish()?;
        // 切换后返回更新后的服务视图。
        serialize(
            self.runtime
                .switch_service_version(service_id, version_id)?,
        )
    }

    // 处理 package.activateVersion：激活包版本。
    fn package_activate_version(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的包标识。
        let package_id = params.take_string("package_id")?;
        // 读取必填的目标版本标识。
        let version_id = params.take_uuid("version_id")?;
        // 确认无未知参数。
        params.finish()?;
        // 激活后返回更新后的包视图。
        serialize(
            self.runtime
                .activate_package_version(&package_id, version_id)?,
        )
    }

    // 处理 package.openDirectory：打开包所在目录。
    fn package_open_directory(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的包标识。
        let package_id = params.take_string("package_id")?;
        // 确认无未知参数。
        params.finish()?;
        // 请求运行时调用系统文件管理器打开目录。
        self.runtime.open_package_directory(&package_id)?;
        // 返回已打开标记。
        Ok(json!({ "opened": true }))
    }

    // 处理 package.openCategoryDirectory：打开分类根目录。
    fn package_open_category_directory(
        &self,
        params: &Map<String, Value>,
    ) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取分类且要求必填。
        let category = params
            .take_optional_enum::<PackageCategory>("category")?
            .ok_or_else(|| {
                // 缺参时返回参数缺失错误。
                BackendError::new(
                    ErrorCode::ValidationParamMissing,
                    "缺少参数：category",
                    false,
                )
            })?;
        // 确认无未知参数。
        params.finish()?;
        // 请求运行时打开对应分类目录。
        self.runtime.open_category_directory(category)?;
        // 返回已打开标记。
        Ok(json!({ "opened": true }))
    }

    // 处理 package.getHelp：读取分类帮助文档。
    fn package_get_help(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取分类且要求必填。
        let category = params
            .take_optional_enum::<PackageCategory>("category")?
            .ok_or_else(|| {
                // 缺参时返回参数缺失错误。
                BackendError::new(
                    ErrorCode::ValidationParamMissing,
                    "缺少参数：category",
                    false,
                )
            })?;
        // 确认无未知参数。
        params.finish()?;
        // 读取该分类的帮助文档正文。
        let content = self.runtime.help_document(category)?;
        // 返回分类标识与文档内容。
        Ok(json!({ "category": category.as_str(), "content": content }))
    }

    // 处理 environment.list：查询环境变量清单。
    fn environment_list(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 序列化环境变量报告。
        serialize(self.runtime.environment()?)
    }

    // 处理 environment.apply：写入用户环境变量。
    fn environment_apply(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 执行写入并序列化处理报告。
        serialize(self.runtime.apply_environment()?)
    }

    // 处理 environment.applyEntry：把单条环境变量加入用户环境。
    fn environment_apply_entry(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取变量名与变量值。
        let name = params.take_string("name")?;
        let value = params.take_string("value")?;
        // 确认无未知参数。
        params.finish()?;
        // 委托运行时写入单条变量并返回最新报告。
        serialize(self.runtime.apply_environment_entry(&name, &value)?)
    }

    // 处理 environment.removeEntry：从用户环境移除单条环境变量。
    fn environment_remove_entry(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取变量名与变量值（PATH 用值定位具体条目）。
        let name = params.take_string("name")?;
        let value = params.take_string("value")?;
        // 读取可选的 force 标记（默认 false，决策 B10）。
        let force = params.take_optional_bool("force")?.unwrap_or(false);
        // 确认无未知参数。
        params.finish()?;
        // 委托运行时移除单条变量并返回最新报告。
        serialize(
            self.runtime
                .remove_environment_entry(&name, &value, force)?,
        )
    }

    // 处理 environment.rollback：从托管备份恢复用户环境变量。
    fn environment_rollback(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取可选的备份标识；缺省恢复最近一次备份。
        let backup = params.take_optional_string("backup")?;
        // 确认无未知参数。
        params.finish()?;
        // 备份标识只能是毫秒时间戳或 latest，其余取值拒绝（防路径注入）。
        if let Some(backup) = backup.as_deref()
            && !backup.eq_ignore_ascii_case("latest")
            && !backup.chars().all(|character| character.is_ascii_digit())
        {
            return Err(BackendError::new(
                ErrorCode::ValidationParamOutOfRange,
                "backup 必须是 latest 或毫秒时间戳",
                false,
            ));
        }
        // 委托运行时执行回滚。
        self.runtime.rollback_environment(backup.as_deref())
    }

    // 处理 diagnostics.info：返回平台诊断与数据目录信息。
    fn diagnostics_info(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 委托运行时汇总诊断信息。
        self.runtime.diagnostics_info()
    }

    // 处理 diagnostics.readLog：读取应用日志文件尾部。
    fn diagnostics_read_log(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取日志文件名（纯文件名，不含路径）。
        let file = params.take_string("file")?;
        // 读取可选行数（默认 200）。
        let tail_lines = params.take_optional_u32("tail_lines")?.unwrap_or(200);
        // 确认无未知参数。
        params.finish()?;
        // 行数必须落在 1..=1000 之间。
        if tail_lines == 0 || tail_lines > 1000 {
            // 越界时返回参数越界错误。
            return Err(out_of_range("tail_lines"));
        }
        // 委托运行时读取日志尾部。
        self.runtime.diagnostics_read_log(&file, tail_lines)
    }

    // 处理 diagnostics.openDataDirectory：打开数据目录。
    fn diagnostics_open_data_directory(
        &self,
        params: &Map<String, Value>,
    ) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 请求运行时打开数据目录。
        self.runtime.diagnostics_open_data_directory()?;
        // 返回已打开标记。
        Ok(json!({ "opened": true }))
    }

    // 处理 project.list：返回项目环境目录。
    fn project_list(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 目录结构由运行时决定，直接透传。
        self.runtime.project_catalog()
    }

    // 处理 project.apply：切换项目环境。
    fn project_apply(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取必填的项目标识（字段名为 id）。
        let project_id = params.take_string("id")?;
        // 确认无未知参数。
        params.finish()?;
        // 委托运行时应用项目环境。
        self.runtime.apply_project(&project_id)
    }

    // 处理 project.openConfig：打开项目配置目录。
    fn project_open_config(&self, params: &Map<String, Value>) -> Result<Value, BackendError> {
        // 该方法不接受任何参数。
        Params::new(params).finish()?;
        // 请求运行时打开配置目录。
        self.runtime.open_project_config()?;
        // 返回已打开标记。
        Ok(json!({ "opened": true }))
    }

    // 解析订阅参数并生成起始游标、页大小与当前最新序号。
    fn subscribe_ack(
        &self,
        params: &Map<String, Value>,
    ) -> Result<(u64, usize, u64), BackendError> {
        // 包装参数读取器。
        let mut params = Params::new(params);
        // 读取可选的起始序号，缺省用最新序号。
        let after_sequence = params.take_optional_u64("after_sequence")?;
        // 读取可选页大小，缺省 100 条。
        let limit = params.take_optional_u32("limit")?.unwrap_or(100);
        // 确认无未知参数。
        params.finish()?;
        // 页大小必须落在 1..=1000 之间。
        if limit == 0 || limit > 1000 {
            // 越界时返回参数越界错误。
            return Err(out_of_range("limit"));
        }

        // 以最小查询换取当前事件的最新序号。
        let latest_sequence = self.runtime.events_since(0, 1).latest_sequence;
        // 返回起始游标、页大小与最新序号。
        Ok((
            after_sequence.unwrap_or(latest_sequence),
            limit as usize,
            latest_sequence,
        ))
    }
}

impl<R: ServiceRuntime + Clone + 'static> Handler for Router<R> {
    // 普通请求在阻塞线程池中执行同步分发（P0-3）：
    // 异步执行器不被阻塞，tokio 请求超时才能真正触发 PROTOCOL.REQUEST_TIMEOUT。
    async fn handle(&self, request: RequestEnvelope) -> ResponseEnvelope {
        // 先取出请求号，任务异常时仍能回填响应。
        let request_id = request.request_id;
        // 克隆路由器供阻塞任务持有（spawn_blocking 闭包要求 'static）。
        let router = self.clone();
        // 把同步分发放入阻塞线程池并等待结果。
        match tokio::task::spawn_blocking(move || router.dispatch(request)).await {
            // 分发正常完成，直接采用其响应。
            Ok(response) => response,
            // 阻塞任务异常退出时返回内部错误，保持连接可继续使用。
            Err(error) => self.failure(
                request_id,
                BackendError::new(
                    ErrorCode::InternalUnexpected,
                    format!("请求处理任务异常退出：{error}"),
                    true,
                ),
            ),
        }
    }

    // 判断请求是否为订阅，并生成对应的 ack 与游标。
    fn subscription(&self, request: &RequestEnvelope) -> Option<Subscription> {
        // 非订阅方法不建立长连接。
        if request.method != Method::SystemSubscribe {
            // 返回空表示按普通请求处理。
            return None;
        }
        // 解析订阅参数并根据结果构造订阅描述。
        Some(match self.subscribe_ack(&request.params) {
            // 参数合法时返回成功 ack 与推送游标。
            Ok((after_sequence, limit, latest_sequence)) => Subscription {
                ack: ResponseEnvelope::success(
                    request.request_id,
                    json!({
                        "subscribed": true,
                        "latest_sequence": latest_sequence,
                        "after_sequence": after_sequence,
                    }),
                ),
                after_sequence,
                limit,
            },
            // 参数非法时仍返回订阅描述，但 ack 为失败响应。
            Err(error) => Subscription {
                ack: self.failure(request.request_id, error),
                after_sequence: 0,
                limit: 100,
            },
        })
    }

    // 拉取游标之后的事件，供长连接轮询推送。
    fn poll_events(&self, after_sequence: u64, limit: usize) -> Vec<EventEnvelope> {
        // 只取事件数组，序号进度由调用方自行维护。
        self.runtime.events_since(after_sequence, limit).events
    }
}

// 处理 system.ping：不读任何参数并回显服务器时间。
fn ping(params: &Map<String, Value>) -> Result<Value, BackendError> {
    // ping 不接受参数，出现未知字段即报错。
    Params::new(params).finish()?;
    // 返回固定 pong 标记与当前服务器时间。
    Ok(json!({ "pong": true, "server_time": now_millis() }))
}

// 序列化统一入口，把序列化失败映射为内部错误。
fn serialize<T: Serialize>(value: T) -> Result<Value, BackendError> {
    // 转换失败时统一报告响应序列化失败。
    serde_json::to_value(value)
        .map_err(|_| BackendError::new(ErrorCode::InternalUnexpected, "响应序列化失败", false))
}

// 把批量结果拼成契约约定的三键对象。
fn batch_value(result: BatchResult, succeeded_key: &str) -> Value {
    // 用有序 Map 保证字段追加顺序可控。
    let mut object = Map::new();
    // 成功列表的键名随操作类型变化。
    object.insert(succeeded_key.to_owned(), json!(result.succeeded));
    // 固定插入失败列表。
    object.insert("failed".to_owned(), json!(result.failed));
    // 固定插入跳过列表。
    object.insert("skipped".to_owned(), json!(result.skipped));
    // 转为通用 JSON 对象返回。
    Value::Object(object)
}

// 构造“缺少参数”的标准错误。
fn missing(key: &str) -> BackendError {
    // 以参数名生成用户可读描述。
    BackendError::new(
        ErrorCode::ValidationParamMissing,
        format!("缺少参数：{key}"),
        false,
    )
}

// 构造“参数类型错误”的标准错误。
fn invalid(key: &str) -> BackendError {
    // 以参数名生成用户可读描述。
    BackendError::new(
        ErrorCode::ValidationParamTypeMismatch,
        format!("参数类型错误：{key}"),
        false,
    )
}

// 构造“参数超出范围”的标准错误。
fn out_of_range(key: &str) -> BackendError {
    // 以参数名生成用户可读描述。
    BackendError::new(
        ErrorCode::ValidationParamOutOfRange,
        format!("参数超出范围：{key}"),
        false,
    )
}

/// 严格参数读取器：未消费的字段一律拒绝。
struct Params<'a> {
    // 借用的原始参数表，不复制字段内容。
    map: &'a Map<String, Value>,
    // 已读取过的字段名，用于最终校验。
    used: Vec<&'static str>,
}

impl<'a> Params<'a> {
    // 以参数表创建读取器，初始无已消费字段。
    fn new(map: &'a Map<String, Value>) -> Self {
        // 保存借用并初始化空的使用记录。
        Self {
            map,
            used: Vec::new(),
        }
    }

    // 读取字段值并登记该字段已被消费。
    fn take(&mut self, key: &'static str) -> Option<Value> {
        // 先登记字段名，无论是否存在。
        self.used.push(key);
        // 返回字段值的克隆，缺失时为空。
        self.map.get(key).cloned()
    }

    // 结束时检查是否存在未消费字段。
    fn finish(self) -> Result<(), BackendError> {
        // 找到第一个未登记过的字段名。
        if let Some(key) = self
            .map
            .keys()
            .find(|key| !self.used.contains(&key.as_str()))
        {
            // 存在未知字段即拒绝整个请求。
            return Err(BackendError::new(
                ErrorCode::ValidationParamUnknown,
                format!("未知参数：{key}"),
                false,
            ));
        }
        // 全部字段均已消费，校验通过。
        Ok(())
    }

    // 读取必填的 UUID 字段。
    fn take_uuid(&mut self, key: &'static str) -> Result<Uuid, BackendError> {
        // 缺失时返回参数缺失错误。
        let value = self.take(key).ok_or_else(|| missing(key))?;
        // 非字符串时返回类型错误。
        let raw = value.as_str().ok_or_else(|| invalid(key))?;
        // 严格解析 UUID v4 规范小写（P1-4），非法时转为格式错误。
        parse_uuid_v4_canonical(raw).ok_or_else(|| {
            // 以参数名生成格式错误描述。
            BackendError::new(
                ErrorCode::ValidationUuidInvalid,
                format!("参数格式错误：{key}"),
                false,
            )
        })
    }

    // 读取必填的 u64 字段。
    fn take_u64(&mut self, key: &'static str) -> Result<u64, BackendError> {
        // 缺失时返回参数缺失错误。
        let value = self.take(key).ok_or_else(|| missing(key))?;
        // 非无符号整数时返回类型错误。
        value.as_u64().ok_or_else(|| invalid(key))
    }

    // 读取可选的 u64 字段。
    fn take_optional_u64(&mut self, key: &'static str) -> Result<Option<u64>, BackendError> {
        // 依据字段是否存在分别处理。
        match self.take(key) {
            // 字段缺失时返回空。
            None => Ok(None),
            // 字段存在则校验类型。
            Some(value) => value.as_u64().map(Some).ok_or_else(|| invalid(key)),
        }
    }

    // 读取可选的 u32 字段。
    fn take_optional_u32(&mut self, key: &'static str) -> Result<Option<u32>, BackendError> {
        // 依据字段是否存在分别处理。
        match self.take(key) {
            // 字段缺失时返回空。
            None => Ok(None),
            // 字段存在则校验类型与取值范围。
            Some(value) => {
                // 先按 u64 读取，再收紧到 u32。
                let raw = value.as_u64().ok_or_else(|| invalid(key))?;
                // 超出 u32 范围时报告越界。
                u32::try_from(raw).map(Some).map_err(|_| out_of_range(key))
            }
        }
    }

    // 读取可选的布尔字段。
    fn take_optional_bool(&mut self, key: &'static str) -> Result<Option<bool>, BackendError> {
        // 依据字段是否存在分别处理。
        match self.take(key) {
            // 字段缺失时返回空。
            None => Ok(None),
            // 字段存在则校验类型。
            Some(value) => value.as_bool().map(Some).ok_or_else(|| invalid(key)),
        }
    }

    // 读取可选的字符串字段。
    fn take_optional_string(&mut self, key: &'static str) -> Result<Option<String>, BackendError> {
        // 依据字段是否存在分别处理。
        match self.take(key) {
            // 字段缺失时返回空。
            None => Ok(None),
            // 字段存在则校验类型并转成自有字符串。
            Some(value) => value
                .as_str()
                .map(|raw| Some(raw.to_owned()))
                .ok_or_else(|| invalid(key)),
        }
    }

    // 读取必填的字符串字段。
    fn take_string(&mut self, key: &'static str) -> Result<String, BackendError> {
        // 复用可选读取，缺失时转为缺失错误。
        self.take_optional_string(key)?.ok_or_else(|| missing(key))
    }

    // 读取可选的枚举字段，按目标类型反序列化。
    fn take_optional_enum<T: DeserializeOwned>(
        &mut self,
        key: &'static str,
    ) -> Result<Option<T>, BackendError> {
        // 依据字段是否存在分别处理。
        match self.take(key) {
            // 字段缺失时返回空。
            None => Ok(None),
            // 字段存在则按枚举反序列化。
            Some(value) => serde_json::from_value(value).map(Some).map_err(|_| {
                // 反序列化失败说明取值不在枚举范围内。
                BackendError::new(
                    ErrorCode::ValidationEnumUnknown,
                    format!("参数取值不支持：{key}"),
                    false,
                )
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    // 引入被测模块内的全部类型与辅助函数。
    use super::*;

    // 测试用到的状态枚举与协议版本常量。
    use dev_kit_core::domain::OperationStatus;
    use dev_kit_core::ipc::PROTOCOL_VERSION;

    // 仅返回单个固定服务的假运行时。
    #[derive(Clone)]
    struct FakeRuntime {
        // 测试中复用的服务视图。
        service: ServiceView,
    }

    impl FakeRuntime {
        // 按给定观测状态构造假运行时。
        fn new(observed_state: ServiceStatus) -> Self {
            // 组装固定的服务视图，仅状态由参数决定。
            Self {
                service: ServiceView {
                    id: Uuid::new_v4(),
                    package_version_id: Uuid::new_v4(),
                    package_id: "redis".to_owned(),
                    display_name: "Redis".to_owned(),
                    version: "7.4.0".to_owned(),
                    platform: "windows".to_owned(),
                    architecture: "x86_64".to_owned(),
                    desired_state: DesiredState::Running,
                    observed_state,
                    pid: None,
                    process_started_at: None,
                    health: None,
                    updated_at: now_millis(),
                },
            }
        }
    }

    impl ServiceRuntime for FakeRuntime {
        // 返回基于固定服务构造的状态总览。
        fn status(&self) -> RuntimeStatus {
            // 运行数按服务是否处于运行态换算。
            RuntimeStatus {
                agent: AgentInfo {
                    pid: 1,
                    version: "test".to_owned(),
                    started_at: 0,
                    root: String::new(),
                },
                database: DatabaseInfo {
                    state: "ready".to_owned(),
                },
                services: ServiceCounts {
                    total: 1,
                    running: u32::from(self.service.observed_state == ServiceStatus::Running),
                    stopped: 0,
                    failed: 0,
                    unknown: 0,
                },
                latest_event_sequence: 0,
            }
        }

        // 始终返回包含一个服务的列表。
        fn list_services(&self) -> Vec<ServiceView> {
            // 克隆固定服务放入数组。
            vec![self.service.clone()]
        }

        // 标识匹配时返回服务，否则返回空。
        fn service(&self, service_id: Uuid) -> Option<ServiceView> {
            // 用 then 避免不必要的克隆。
            (self.service.id == service_id).then(|| self.service.clone())
        }

        // 模拟回滚成功，返回恢复条目数与备份标识。
        fn rollback_environment(&self, backup: Option<&str>) -> Result<Value, BackendError> {
            // 备份标识缺省为 latest。
            Ok(json!({ "restored": 1, "backup": backup.unwrap_or("latest") }))
        }

        // 模拟日志读取成功。
        fn diagnostics_read_log(
            &self,
            file: &str,
            _tail_lines: u32,
        ) -> Result<Value, BackendError> {
            Ok(json!({ "file": file, "lines": ["line"] }))
        }

        // 模拟启动：运行中返回空操作，否则返回新的操作号。
        fn start(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
            // 先确认服务存在再决定受理方式。
            self.service(service_id)
                .map(|service| {
                    // 已在运行时不重复执行。
                    if service.observed_state == ServiceStatus::Running {
                        // 返回空操作结果。
                        OperationAccepted::noop()
                    } else {
                        // 生成新操作号表示真正执行。
                        OperationAccepted::accepted(Uuid::new_v4())
                    }
                })
                .ok_or_else(|| service_not_found(service_id))
        }

        // 模拟停止：总是受理并生成新操作号。
        fn stop(&self, _service_id: Uuid) -> Result<OperationAccepted, BackendError> {
            // 直接返回受理结果。
            Ok(OperationAccepted::accepted(Uuid::new_v4()))
        }

        // 模拟重启：总是受理并生成新操作号。
        fn restart(&self, _service_id: Uuid) -> Result<OperationAccepted, BackendError> {
            // 直接返回受理结果。
            Ok(OperationAccepted::accepted(Uuid::new_v4()))
        }

        // 模拟重载：总是受理并生成新操作号。
        fn reload(&self, _service_id: Uuid) -> Result<OperationAccepted, BackendError> {
            // 直接返回受理结果。
            Ok(OperationAccepted::accepted(Uuid::new_v4()))
        }

        // 批量启动：固定服务视为成功。
        fn start_all(&self) -> BatchResult {
            // 成功列表包含唯一的服务。
            BatchResult {
                succeeded: vec![self.service.id],
                failed: Vec::new(),
                skipped: Vec::new(),
            }
        }

        // 批量停止：固定服务视为已停止而跳过。
        fn stop_all(&self) -> BatchResult {
            // 仅填充跳过列表，说明原因。
            BatchResult {
                succeeded: Vec::new(),
                failed: Vec::new(),
                skipped: vec![BatchSkip {
                    service_id: self.service.id,
                    reason: SkipReason::AlreadyStopped,
                }],
            }
        }

        // 批量重启：测试中不产生任何结果。
        fn restart_all(&self) -> BatchResult {
            // 返回空批量结果。
            empty_batch()
        }

        // 强制退出：服务存在即返回成功标记。
        fn force_exit(&self, service_id: Uuid) -> Result<bool, BackendError> {
            // 存在性校验后固定返回 true。
            self.service(service_id)
                .map(|_| true)
                .ok_or_else(|| service_not_found(service_id))
        }

        // 关闭：固定报告停止了一个服务。
        fn shutdown(&self, _force: bool) -> Result<ShutdownOutcome, BackendError> {
            // 返回非零停止数便于断言。
            Ok(ShutdownOutcome { stopped: 1 })
        }

        // 测试中不产生任何事件。
        fn events_since(&self, _after_sequence: u64, _limit: usize) -> EventsPage {
            // 返回空事件页。
            EventsPage {
                events: Vec::new(),
                latest_sequence: 0,
                has_more: false,
            }
        }

        // 服务级事件：服务存在时返回空页。
        fn service_events(
            &self,
            service_id: Uuid,
            _limit: usize,
            _before_sequence: Option<u64>,
        ) -> Result<ServiceEventsPage, BackendError> {
            // 存在性校验后返回空事件页。
            self.service(service_id)
                .map(|_| ServiceEventsPage {
                    events: Vec::new(),
                    has_more: false,
                })
                .ok_or_else(|| service_not_found(service_id))
        }

        // 服务输出：服务存在时返回空片段。
        fn output(
            &self,
            service_id: Uuid,
            _stream: OutputStream,
            _tail_lines: usize,
        ) -> Result<Vec<OutputChunk>, BackendError> {
            // 存在性校验后返回空输出列表。
            self.service(service_id)
                .map(|_| Vec::new())
                .ok_or_else(|| service_not_found(service_id))
        }

        // 操作查询：始终返回一条已成功的启动操作。
        fn operation(&self, operation_id: Uuid) -> Option<OperationView> {
            // 用请求中的标识构造固定操作记录。
            Some(OperationView {
                id: operation_id,
                operation_type: "start".to_owned(),
                status: OperationStatus::Succeeded,
                service_id: Some(self.service.id),
                started_at: 0,
                finished_at: Some(1),
                error_code: None,
                error_message: None,
            })
        }
    }

    // 构造请求并同步调用处理器，返回响应信封。
    async fn call(router: &Router<FakeRuntime>, method: Method, params: Value) -> ResponseEnvelope {
        // 填充协议版本、请求号与方法后调用处理器。
        router
            .handle(RequestEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: Uuid::new_v4(),
                method,
                params: params.as_object().cloned().unwrap_or_default(),
            })
            .await
    }

    // 校验 ping 不需要任何参数即可成功。
    #[tokio::test]
    async fn ping_requires_no_params() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");
        // 以空参数调用 ping。
        let response = call(&router, Method::SystemPing, json!({})).await;
        // 响应应当成功。
        assert!(response.ok);
        // 结果中应带 pong 标记。
        assert_eq!(response.result.unwrap()["pong"], true);
    }

    // 校验未知参数会以 197 错误码被拒绝。
    #[tokio::test]
    async fn unknown_param_is_rejected_with_197_code() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");
        // 传入一个契约外的字段。
        let response = call(&router, Method::SystemPing, json!({ "extra": 1 })).await;
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为未知参数。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationParamUnknown
        );
    }

    // 校验 UUID 参数必须是 v4 规范小写（P1-4，契约卷首约定）。
    #[tokio::test]
    async fn uuid_params_reject_non_canonical_v4() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");
        // 大写形式应被拒绝。
        let response = call(
            &router,
            Method::ServiceStatus,
            json!({ "service_id": "3F6F2F8E-6F1B-4F0F-9F8E-1A2B3C4D5E6F" }),
        )
        .await;
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为 UUID 非法。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationUuidInvalid
        );

        // nil（非 v4）应被拒绝。
        let response = call(
            &router,
            Method::ServiceStatus,
            json!({ "service_id": "00000000-0000-0000-0000-000000000000" }),
        )
        .await;
        assert!(!response.ok);
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationUuidInvalid
        );

        // 规范小写 v4 应通过校验（进入后续处理，此处假运行时返回未找到亦可）。
        let response = call(
            &router,
            Method::ServiceStatus,
            json!({ "service_id": "3f6f2f8e-6f1b-4f0f-9f8e-1a2b3c4d5e6f" }),
        )
        .await;
        // 只要不是 UUID_INVALID 即证明通过了格式校验。
        if let Some(error) = response.error {
            assert_ne!(error.code, ErrorCode::ValidationUuidInvalid);
        }
    }

    // 校验事件分页 limit 必须落在 1..=1000（P0-2：越界被拒绝）。
    #[tokio::test]
    async fn event_limit_out_of_range_is_rejected() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // system.get_events_since 传 u32 上限应被拒绝。
        let response = call(
            &router,
            Method::SystemGetEventsSince,
            json!({ "after_sequence": 0, "limit": 4294967295u64 }),
        )
        .await;
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为参数越界。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationParamOutOfRange
        );

        // limit 为 0 同样被拒绝。
        let response = call(
            &router,
            Method::SystemGetEventsSince,
            json!({ "after_sequence": 0, "limit": 0 }),
        )
        .await;
        assert!(!response.ok);
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationParamOutOfRange
        );

        // service.get_events 传 u32 上限也应被拒绝。
        let service_id = Uuid::new_v4();
        let response = call(
            &router,
            Method::ServiceGetEvents,
            json!({ "service_id": service_id, "limit": 4294967295u64 }),
        )
        .await;
        assert!(!response.ok);
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationParamOutOfRange
        );

        // 合法 limit 应正常返回。
        let response = call(
            &router,
            Method::SystemGetEventsSince,
            json!({ "after_sequence": 0, "limit": 100 }),
        )
        .await;
        assert!(response.ok);
    }

    // 校验对运行中服务再次启动返回空操作且不带操作号。
    #[tokio::test]
    async fn start_on_running_service_returns_noop_without_operation_id() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 记录服务标识供请求使用。
        let service_id = runtime.service.id;
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 调用启动方法。
        let response = call(
            &router,
            Method::ServiceStart,
            json!({ "service_id": service_id }),
        )
        .await;
        // 响应应当成功。
        assert!(response.ok);
        // 取出结果体。
        let result = response.result.unwrap();
        // 应当标记为已受理。
        assert_eq!(result["accepted"], true);
        // 应当标记为空操作。
        assert_eq!(result["noop"], true);
        // 空操作不应携带操作号。
        assert!(result.get("operation_id").is_none());
    }

    // 校验批量结果的键名符合契约。
    #[tokio::test]
    async fn batch_keys_follow_contract() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 调用批量启动并检查 started 键。
        let started = call(&router, Method::ServiceStartAll, json!({})).await;
        // 结果中应存在 started 字段。
        assert!(started.result.unwrap().get("started").is_some());

        // 调用批量停止并检查 stopped 键。
        let stopped = call(&router, Method::ServiceStopAll, json!({})).await;
        // 结果中应存在 stopped 字段。
        assert!(stopped.result.unwrap().get("stopped").is_some());
    }

    // 校验操作查询会返回对应记录。
    #[tokio::test]
    async fn operation_get_returns_operation() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");
        // 生成用于查询的操作号。
        let operation_id = Uuid::new_v4();

        // 调用操作查询方法。
        let response = call(
            &router,
            Method::OperationGet,
            json!({ "operation_id": operation_id }),
        )
        .await;
        // 响应应当成功。
        assert!(response.ok);
        // 返回记录的标识应与请求一致。
        assert_eq!(response.result.unwrap()["id"], operation_id.to_string());
    }

    // 校验包列表会拒绝未知分类取值。
    #[tokio::test]
    async fn package_list_rejects_unknown_category() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 传入不在枚举内的分类。
        let response = call(
            &router,
            Method::PackageList,
            json!({ "category": "library" }),
        )
        .await;
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为枚举取值不支持。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationEnumUnknown
        );
    }

    // 校验仓库列表返回运行时提供的仓库数组。
    #[tokio::test]
    async fn repository_list_returns_runtime_repositories() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 调用仓库列表方法。
        let response = call(&router, Method::RepositoryList, json!({})).await;
        // 响应应当成功。
        assert!(response.ok);
        // repositories 字段应为数组。
        assert!(response.result.unwrap()["repositories"].is_array());
    }

    // 校验激活版本时必须提供包标识。
    #[tokio::test]
    async fn package_activate_requires_package_id() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 只提供版本号，故意缺少包标识。
        let response = call(
            &router,
            Method::PackageActivateVersion,
            json!({ "version_id": Uuid::new_v4() }),
        )
        .await;
        // 响应应当失败。
        assert!(!response.ok);
        // 错误码应为参数缺失。
        assert_eq!(
            response.error.unwrap().code,
            ErrorCode::ValidationParamMissing
        );
    }

    // P1-7：environment.remove_entry 接受可选 force 参数（决策 B10）。
    #[tokio::test]
    async fn environment_remove_entry_accepts_optional_force() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 不带 force（默认 false）应成功。
        let response = call(
            &router,
            Method::EnvironmentRemoveEntry,
            json!({ "name": "JAVA_HOME", "value": "x" }),
        )
        .await;
        assert!(response.ok);

        // 显式 force=true 应成功。
        let response = call(
            &router,
            Method::EnvironmentRemoveEntry,
            json!({ "name": "JAVA_HOME", "value": "x", "force": true }),
        )
        .await;
        assert!(response.ok);

        // 未知参数仍应被拒绝。
        let response = call(
            &router,
            Method::EnvironmentRemoveEntry,
            json!({ "name": "JAVA_HOME", "value": "x", "extra": 1 }),
        )
        .await;
        assert!(!response.ok);
    }

    #[tokio::test]
    async fn environment_rollback_validates_backup_identifier() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 缺省参数（最近一次备份）应通过参数校验。
        let response = call(&router, Method::EnvironmentRollback, json!({})).await;
        assert!(response.ok);

        // latest 与纯数字时间戳都应通过。
        let response = call(
            &router,
            Method::EnvironmentRollback,
            json!({ "backup": "latest" }),
        )
        .await;
        assert!(response.ok);
        let response = call(
            &router,
            Method::EnvironmentRollback,
            json!({ "backup": "1733634000000" }),
        )
        .await;
        assert!(response.ok);

        // 非数字非 latest 的取值应被拒绝（防路径注入）。
        let response = call(
            &router,
            Method::EnvironmentRollback,
            json!({ "backup": "../../etc" }),
        )
        .await;
        assert!(!response.ok);

        // 未知参数仍应被拒绝。
        let response = call(
            &router,
            Method::EnvironmentRollback,
            json!({ "backup": "latest", "extra": 1 }),
        )
        .await;
        assert!(!response.ok);
    }

    #[tokio::test]
    async fn diagnostics_read_log_validates_tail_lines() {
        // 构造运行态的假运行时。
        let runtime = FakeRuntime::new(ServiceStatus::Running);
        // 用假运行时创建路由器。
        let router = Router::new(runtime, "logs/test.log");

        // 缺省行数（200）应通过参数校验。
        let response = call(
            &router,
            Method::DiagnosticsReadLog,
            json!({ "file": "2026-12-08.log" }),
        )
        .await;
        assert!(response.ok);

        // 合法行数范围 1..=1000 应通过。
        let response = call(
            &router,
            Method::DiagnosticsReadLog,
            json!({ "file": "2026-12-08.log", "tail_lines": 1000 }),
        )
        .await;
        assert!(response.ok);

        // 行数 0 与超上限应被拒绝。
        let response = call(
            &router,
            Method::DiagnosticsReadLog,
            json!({ "file": "2026-12-08.log", "tail_lines": 0 }),
        )
        .await;
        assert!(!response.ok);
        let response = call(
            &router,
            Method::DiagnosticsReadLog,
            json!({ "file": "2026-12-08.log", "tail_lines": 1001 }),
        )
        .await;
        assert!(!response.ok);

        // 未知参数仍应被拒绝。
        let response = call(
            &router,
            Method::DiagnosticsReadLog,
            json!({ "file": "2026-12-08.log", "extra": 1 }),
        )
        .await;
        assert!(!response.ok);
    }
}
