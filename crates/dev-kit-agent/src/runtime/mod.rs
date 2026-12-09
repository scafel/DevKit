//! 真实服务运行时：连接 SQLite、Manifest 与进程监督器，替换 `EmptyRuntime`。
//!
//! 生命周期操作返回 accepted 后，由后台线程完成停止/退出检测与状态、事件写入；
//! 停止请求只发送一次优雅信号，30 秒后不自动强杀（I-01）。
//!
//! 职责：运行时持有数据库、仓库扫描、包目录、服务生命周期、版本切换、
//! 环境变量与事件游标等能力，是 Agent 各 IPC 路由的后端实现。
//!
//! 所属层：Agent 内部的运行时层，向上实现 `ServiceRuntime`，向下依赖
//! `dev-kit-core` 的数据库与领域模型，以及 `supervisor` 的进程管理。
//! 约束：Agent 是数据库的唯一写入方，其他进程只能经 IPC 读取或提交变更。

// 标准库：集合、路径、同步原语与时长类型。
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

// 序列化支持：项目配置文件读写。
use serde::{Deserialize, Serialize};

// 核心层：数据库访问、领域模型、错误码、IPC 信封、日志与 Manifest。
use dev_kit_core::database::{Database, DatabaseError, ServiceDetails, ServiceRecord};
use dev_kit_core::domain::{
    DesiredState, EventSeverity, OperationRecord, OperationStatus, OperationType, PackageCategory,
    PackageSourceType, PackageVersion, PackageVersionStatus, Repository, RepositoryScanState,
    Service, ServiceEvent, ServiceEventType, ServiceStatus, TimestampMs, Uuid, now_millis,
};
use dev_kit_core::error::ErrorCode;
use dev_kit_core::ipc::EventEnvelope;
use dev_kit_core::logging::utc_date;
use dev_kit_core::manifest::{self, CommandType, HealthCheck, ServiceDefinition};

// Router 层：视图模型与后端错误，供 IPC 响应复用。
use crate::router::{
    AgentInfo, BackendError, BatchFailure, BatchResult, BatchSkip, DatabaseInfo, EnvironmentEntry,
    EnvironmentReport, EventsPage, HealthState, HealthView, OperationAccepted, OperationView,
    OutputChunk, OutputStream, PackageVersionView, PackageView, RepositoryView, RuntimeStatus,
    ServiceCounts, ServiceEventsPage, ServiceRuntime, ServiceView, ShutdownOutcome, SkipReason,
};
// 监督器：服务生命周期互斥、健康探测与进程监督。
use crate::supervisor::ServiceOperationLocks;
use crate::supervisor::health::{HealthTracker, probe};
use crate::supervisor::process::{LaunchSpec, ProcessSupervisor, verify_identity};

// 仓库扫描子模块，负责目录遍历与版本发现。
mod scan;

// 优雅停止的最长等待时间（秒）。
const GRACE_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// `system.shutdown` 在 IPC 30 秒请求超时内必须返回，因此等待上限略短。
const SHUTDOWN_WAIT: Duration = Duration::from_secs(25);
/// reload 子进程执行超时上限（P0-3）；留出余量确保 30 秒请求超时前能返回明确结果。
const RELOAD_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
// 后台线程轮询进程状态的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 项目环境配置：`config/projects.json`，由用户维护，DevKit 只读取与记录当前激活项。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProjectsFile {
    /// 当前激活的项目 id，空串表示未激活任何项目。
    #[serde(default)]
    active: String,
    /// 用户定义的项目列表。
    #[serde(default)]
    projects: Vec<ProjectDefinition>,
}

/// 单个项目环境定义：变量与 PATH 追加项。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProjectDefinition {
    /// 项目唯一标识。
    id: String,
    /// 展示名称，缺省时回退为 id。
    #[serde(default)]
    name: String,
    /// 项目描述。
    #[serde(default)]
    description: String,
    /// 环境变量：值可为绝对路径，或相对 `repositories` 目录的路径（自动转为 %DevKit_ROOT%）。
    #[serde(default)]
    variables: BTreeMap<String, String>,
    /// 追加到 PATH 的目录，相对 `repositories` 目录。
    #[serde(default)]
    path: Vec<String>,
}

/// 环境候选条目：名称、值与是否可批量写入（决策 B4）。
#[derive(Debug, Clone)]
struct EnvCandidate {
    /// 环境变量名；`PATH` 表示追加项。
    name: String,
    /// 环境变量值。
    value: String,
    /// 是否可被 `environment.apply` 批量写入；SDK 条目为真，服务条目为假。
    batch: bool,
}

/// 托管条目登记：记录 DevKit 写入用户环境的每一条（名称, 值）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ManagedEnvFile {
    /// 已写入的托管条目列表。
    #[serde(default)]
    entries: Vec<ManagedEnvRecord>,
}

/// 单条托管记录：上次写入的名称与值，供移除判定与删除前值比对。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManagedEnvRecord {
    /// 环境变量名。
    name: String,
    /// DevKit 上次写入的值。
    value: String,
    /// 写入时间（Unix 毫秒）。
    written_at: TimestampMs,
}

/// 运行时门面：通过 Arc 共享内部状态，可安全克隆到后台线程。
#[derive(Clone)]
pub struct Runtime {
    /// 共享的内部可变状态。
    inner: Arc<RuntimeInner>,
}

/// 健康缓存快照：判定结论 + 最近一次检查完成时间（P1-4）。
#[derive(Debug, Clone, Copy)]
struct HealthSnapshot {
    /// 健康判定结论。
    state: HealthState,
    /// 最近一次健康检查完成时间（Unix 毫秒）。
    checked_at: TimestampMs,
}

/// 运行时内部状态：数据库、进程监督器与健康状态缓存。
struct RuntimeInner {
    /// SQLite 连接，Agent 作为唯一写入方在此串行化访问。
    database: Mutex<Database>,
    /// 受管进程监督器。
    supervisor: ProcessSupervisor,
    /// 每个服务的生命周期操作锁，避免并发启停。
    locks: ServiceOperationLocks,
    /// 环境写入全局互斥（M11）：apply/apply_entry/remove_entry/project.apply 串行。
    env_lock: Mutex<()>,
    /// DevKit 安装根目录。
    root: PathBuf,
    /// 运行时启动时间戳（毫秒）。
    started_at: TimestampMs,
    /// 各服务最近一次健康状态与检查时间。
    health: Mutex<HashMap<Uuid, HealthSnapshot>>,
}

// 运行时构造与基础设施方法。
impl Runtime {
    /// 创建运行时：登记默认仓库并初始化内部状态。
    pub fn new(mut database: Database, root: impl Into<PathBuf>) -> Self {
        // 统一把入参转换为路径。
        let root = root.into();
        // 首次启动时补建默认仓库；失败只记录日志，不阻断启动。
        if let Err(error) = ensure_default_repository(&mut database, &root) {
            // 把失败原因写入应用日志，便于排查。
            let _ = dev_kit_core::logging::append_application_log(
                root.join("logs/application"),
                "ERROR",
                &format!("登记默认仓库失败：{}", error.message),
            );
        }
        // Agent 重启后对 DB 残留 pid 逐条核验（P0-1/NFR-004）：失败置 Unknown，不发信号。
        verify_residual_processes(&mut database, &root);
        // 组装并返回可克隆的运行时门面。
        Self {
            inner: Arc::new(RuntimeInner {
                // 数据库由互斥锁保护。
                database: Mutex::new(database),
                // 初始化空监督器。
                supervisor: ProcessSupervisor::new(),
                // 初始化生命周期锁集合。
                locks: ServiceOperationLocks::new(),
                // 初始化环境写入全局互斥。
                env_lock: Mutex::new(()),
                // 记录安装根。
                root,
                // 记录启动时刻。
                started_at: now_millis(),
                // 健康状态缓存初始为空。
                health: Mutex::new(HashMap::new()),
            }),
        }
    }

    // 项目配置文件的固定位置：安装目录下的 config/projects.json。
    fn project_file_path(&self) -> PathBuf {
        self.inner.root.join("config/projects.json")
    }

    /// 读取 `config/projects.json`；不存在时创建空配置。
    fn load_projects(&self) -> Result<ProjectsFile, BackendError> {
        // 解析配置文件路径。
        let path = self.project_file_path();
        // 配置缺失时先落盘一份默认空配置。
        if !path.exists() {
            // 父目录可能不存在，先确保目录可用。
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    // 建目录失败统一转成项目环境错误。
                    BackendError::new(
                        ErrorCode::EnvironmentProjectSwitchFailed,
                        format!("无法创建项目配置目录：{error}"),
                        false,
                    )
                })?;
            }
            // 以默认值作为初始配置内容。
            let default = ProjectsFile::default();
            // 序列化失败时退化为空 JSON 对象。
            let bytes = serde_json::to_vec_pretty(&default).unwrap_or_else(|_| b"{}".to_vec());
            // 写入空配置文件。
            std::fs::write(&path, bytes).map_err(|error| {
                // 写入失败转为项目环境错误。
                BackendError::new(
                    ErrorCode::EnvironmentProjectSwitchFailed,
                    format!("无法创建项目配置文件：{error}"),
                    false,
                )
            })?;
            // 首次创建时直接返回默认配置。
            return Ok(default);
        }
        // 读取已存在的配置文件字节。
        let bytes = std::fs::read(&path).map_err(|error| {
            // 读取失败转为项目环境错误。
            BackendError::new(
                ErrorCode::EnvironmentProjectSwitchFailed,
                format!("无法读取项目配置：{error}"),
                false,
            )
        })?;
        // 解析 JSON；格式错误时返回明确错误信息。
        serde_json::from_slice(&bytes).map_err(|error| {
            BackendError::new(
                ErrorCode::EnvironmentProjectSwitchFailed,
                format!("项目配置解析失败：{error}"),
                false,
            )
        })
    }

    // 托管条目登记文件的固定位置：安装目录下的 config/managed-env.json。
    fn managed_env_path(&self) -> PathBuf {
        self.inner.root.join("config/managed-env.json")
    }

    /// 读取托管条目登记；缺失或损坏时返回空登记（不阻断写入）。
    fn load_managed_env(&self) -> ManagedEnvFile {
        // 登记文件缺失时视为无托管条目。
        let Ok(bytes) = std::fs::read(self.managed_env_path()) else {
            return ManagedEnvFile::default();
        };
        // 解析失败同样退化为空登记。
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    /// 落盘托管条目登记；失败只记录日志，不阻断主流程。
    fn save_managed_env(&self, file: &ManagedEnvFile) {
        // 确保 config 目录存在。
        if let Some(parent) = self.managed_env_path().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 序列化并写入登记文件。
        if let Ok(bytes) = serde_json::to_vec_pretty(file) {
            let _ = std::fs::write(self.managed_env_path(), bytes);
        }
    }

    /// 把本次写入的（名称, 值）登记为托管条目，供移除判定与删除前值比对。
    fn record_managed_entries(&self, written: &[(String, String)]) {
        // 读取现有登记。
        let mut file = self.load_managed_env();
        // 当前时间戳，统一记为本次写入时间。
        let now = now_millis();
        // 逐条 upsert：同名同值只刷新时间，同名不同值替换为新值。
        for (name, value) in written {
            // 查找同名旧记录。
            if let Some(existing) = file
                .entries
                .iter_mut()
                .find(|record| record.name.eq_ignore_ascii_case(name))
            {
                // 刷新为最新值与时间。
                existing.value = value.clone();
                existing.written_at = now;
            } else {
                // 新增一条托管记录。
                file.entries.push(ManagedEnvRecord {
                    name: name.clone(),
                    value: value.clone(),
                    written_at: now,
                });
            }
        }
        // 落盘更新后的登记。
        self.save_managed_env(&file);
    }

    /// 从托管登记中移除指定条目；PATH 按值匹配，其余按名匹配。
    fn drop_managed_entry(&self, name: &str, value: &str) {
        // 读取现有登记。
        let mut file = self.load_managed_env();
        // PATH 需要按值精确匹配后移除；其他变量按名移除。
        if name.eq_ignore_ascii_case("PATH") {
            file.entries.retain(|record| {
                !(record.name.eq_ignore_ascii_case("PATH") && record.value == value)
            });
        } else {
            file.entries
                .retain(|record| !record.name.eq_ignore_ascii_case(name));
        }
        // 落盘更新后的登记。
        self.save_managed_env(&file);
    }

    /// 真退出前终止全部受管进程。
    pub fn terminate_all(&self) {
        // 无条件强杀所有受管进程，作为退出兜底。
        self.inner.supervisor.force_stop_all();
    }

    // 获取数据库互斥锁；锁中毒时仍取出内部值继续使用。
    fn database(&self) -> MutexGuard<'_, Database> {
        self.inner
            .database
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // 把服务详情转换为对外视图，并附带最近一次健康状态。
    fn view(&self, details: &ServiceDetails) -> ServiceView {
        // 查询健康缓存，缺失时视为未知且未检查。
        let snapshot = self
            .inner
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&details.record.service.id)
            .copied();

        // 组装路由层使用的服务视图。
        ServiceView {
            id: details.record.service.id,
            package_version_id: details.record.service.package_version_id,
            package_id: details.package_id.clone(),
            display_name: details.display_name.clone(),
            version: details.version.clone(),
            platform: details.platform.clone(),
            architecture: details.architecture.clone(),
            desired_state: details.record.service.desired_state,
            observed_state: details.record.service.observed_state,
            pid: details.record.service.pid,
            process_started_at: details.record.service.process_started_at,
            // checked_at 随每次健康检查回填（P1-4，契约 §4.1）。
            health: Some(HealthView {
                state: snapshot
                    .map(|snapshot| snapshot.state)
                    .unwrap_or(HealthState::Unknown),
                checked_at: snapshot.map(|snapshot| snapshot.checked_at),
            }),
            updated_at: details.record.service.updated_at,
        }
    }

    /// Manifest 内的相对路径以仓库根为基准；仓库来源的版本据此定位，
    /// 归档/发现等非仓库来源仍以 Agent 根为基准。
    fn package_root(&self, database: &Database, version: &PackageVersion) -> PathBuf {
        // 非本地仓库来源没有仓库根，直接回退安装根。
        if version.source_type != PackageSourceType::Local {
            return self.inner.root.clone();
        }
        // 未记录来源 id 时同样回退安装根。
        let Some(source_id) = version.source_id.as_deref() else {
            return self.inner.root.clone();
        };
        // 来源 id 必须可解析为 UUID，否则无法匹配仓库。
        let Ok(repository_id) = Uuid::parse_str(source_id) else {
            return self.inner.root.clone();
        };
        // 读取仓库列表失败时回退，避免阻断上层调用。
        let Ok(repositories) = database.list_repositories() else {
            return self.inner.root.clone();
        };
        // 在仓库列表中定位版本所属仓库。
        let Some(repository) = repositories
            .into_iter()
            .find(|repository| repository.id == repository_id)
        else {
            return self.inner.root.clone();
        };
        // 仓库登记位置可能是绝对路径或相对路径。
        let location = PathBuf::from(&repository.location);
        // 绝对路径直接采用，相对路径拼接安装根。
        if location.is_absolute() {
            location
        } else {
            self.inner.root.join(location)
        }
    }

    /// `DevKit_ROOT` 指向安装目录下的 `repositories` 层，环境变量以它为相对基准。
    fn devkit_root(&self) -> PathBuf {
        // 仓库根固定为安装目录下的 repositories 子目录。
        self.inner.root.join("repositories")
    }

    /// 把 `repositories` 目录内的绝对路径转成 `%DevKit_ROOT%\...`；目录外保留绝对路径。
    fn devkit_path(&self, path: &Path) -> String {
        // 取当前平台路径分隔符，用于统一拼接。
        let separator = std::path::MAIN_SEPARATOR;
        // 仅 DevKit_ROOT（repositories 层）之下的路径才转换成变量前缀形式。
        match path.strip_prefix(self.devkit_root()) {
            Ok(relative) if !relative.as_os_str().is_empty() => {
                // 清单中的相对路径使用 `/`，统一换算为当前平台分隔符。
                let relative = relative
                    .to_string_lossy()
                    .replace('/', &separator.to_string())
                    .replace('\\', &separator.to_string());
                // 生成 `%DevKit_ROOT%` 前缀的路径。
                format!("%DevKit_ROOT%{separator}{relative}")
            }
            // 安装根之外或空路径保持原样。
            _ => path.to_string_lossy().into_owned(),
        }
    }

    /// 清单声明的变量值：相对路径解析到仓库根后转成 `%DevKit_ROOT%`，其余保持原值。
    fn environment_value(&self, package_root: &Path, value: &str) -> String {
        // 已含变量引用或是绝对路径时原样返回，避免二次解释。
        if value.contains('%') || Path::new(value).is_absolute() {
            return value.to_owned();
        }
        // 尝试把值当作相对仓库根的路径解析。
        let candidate = package_root.join(value);
        // 路径存在则转为变量前缀形式。
        if candidate.exists() {
            self.devkit_path(&candidate)
        } else {
            // 不是路径则按普通字符串值使用。
            value.to_owned()
        }
    }

    /// 当前已激活 SDK 版本对应的用户环境变量候选（含服务条目）；`batch` 标记可批量写入（B4）。
    fn environment_entries(&self, database: &Database) -> Result<Vec<EnvCandidate>, BackendError> {
        // 读取全部包，供后续按类别筛选。
        let packages = database.list_packages().map_err(db_error)?;
        // 读取全部版本，供按包匹配已安装版本。
        let versions = database.list_package_versions().map_err(db_error)?;
        // 首项固定暴露 DevKit 仓库根（安装目录下的 repositories），供清单变量引用。
        let mut entries = vec![EnvCandidate {
            name: "DevKit_ROOT".to_owned(),
            value: self.devkit_root().to_string_lossy().into_owned(),
            batch: true,
        }];
        // 只为 SDK 类包注入环境变量（批量可写，B4）。
        for package in packages
            .iter()
            .filter(|package| package.category == PackageCategory::Sdk)
        {
            // 选取该包中已安装版本里版本号最高者。
            let Some(version) = versions
                .iter()
                .filter(|version| {
                    version.package_id == package.package_id
                        && version.status == PackageVersionStatus::Installed
                })
                .max_by(|left, right| compare_versions(&left.version, &right.version))
            else {
                continue;
            };
            // 解析包根，用于清单中的相对路径。
            let package_root = self.package_root(database, version);
            // 计算版本安装根。
            let version_root = self.inner.root.join(&version.install_path);
            // 读取版本对应 Manifest 条目，只有条目存在才注入变量。
            if let Some(manifest_path) = &version.manifest_path
                && let Ok(manifest) = manifest::load(&self.inner.root.join(manifest_path))
                && let Some(entry) = manifest
                    .versions
                    .iter()
                    .find(|entry| entry.version == version.version)
            {
                // 注入清单声明的普通变量（批量可写）。
                for (name, value) in &entry.environment.variables {
                    entries.push(EnvCandidate {
                        name: name.clone(),
                        value: self.environment_value(&package_root, value),
                        batch: true,
                    });
                }
                // 注入清单追加的 PATH 目录（批量可写）。
                for path in &entry.environment.path {
                    entries.push(EnvCandidate {
                        name: "PATH".to_owned(),
                        value: self.devkit_path(&package_root.join(path)),
                        batch: true,
                    });
                }
                // 若声明了 bin 目录，则同样加入 PATH（批量可写）。
                if let Some(bin_path) = &entry.bin_path {
                    // `.` 表示版本根自身。
                    let directory = if bin_path == "." {
                        version_root.clone()
                    } else {
                        version_root.join(bin_path)
                    };
                    entries.push(EnvCandidate {
                        name: "PATH".to_owned(),
                        value: self.devkit_path(&directory),
                        batch: true,
                    });
                }
            }
        }

        // 服务目录同样列出，便于用户直接从 Settings 复制/加入 PATH；不参与批量（B4）。
        let services = database.list_services().map_err(db_error)?;
        // 逐个服务解析其包版本与清单环境。
        for service in services {
            // 找不到版本的服务跳过。
            let Some(version) = versions
                .iter()
                .find(|version| version.id == service.service.package_version_id)
            else {
                continue;
            };
            // 计算版本安装根。
            let version_root = self.inner.root.join(&version.install_path);
            // 解析包根，用于清单中的相对路径。
            let package_root = self.package_root(database, version);
            // 标记清单是否已提供 bin_path，决定是否走兜底。
            let mut has_bin_path = false;
            // 读取清单条目，存在时注入环境变量与 PATH（均不批量）。
            if let Some(manifest_path) = &version.manifest_path
                && let Ok(manifest) = manifest::load(&self.inner.root.join(manifest_path))
                && let Some(entry) = manifest
                    .versions
                    .iter()
                    .find(|entry| entry.version == version.version)
            {
                // 注入服务清单声明的普通变量（不批量）。
                for (name, value) in &entry.environment.variables {
                    entries.push(EnvCandidate {
                        name: name.clone(),
                        value: self.environment_value(&package_root, value),
                        batch: false,
                    });
                }
                // 注入服务清单追加的 PATH 目录（不批量）。
                for path in &entry.environment.path {
                    entries.push(EnvCandidate {
                        name: "PATH".to_owned(),
                        value: self.devkit_path(&package_root.join(path)),
                        batch: false,
                    });
                }
                // 声明 bin_path 时加入 PATH 并标记已处理（不批量）。
                if let Some(bin_path) = &entry.bin_path {
                    // `.` 表示版本根自身。
                    let directory = if bin_path == "." {
                        version_root.clone()
                    } else {
                        version_root.join(bin_path)
                    };
                    entries.push(EnvCandidate {
                        name: "PATH".to_owned(),
                        value: self.devkit_path(&directory),
                        batch: false,
                    });
                    has_bin_path = true;
                }
            }
            // 清单未给出 bin_path 时，退回 bin 目录或版本根（不批量）。
            if !has_bin_path {
                // 优先使用存在的 bin 子目录。
                let bin = version_root.join("bin");
                // bin 不存在时直接使用版本根。
                let directory = if bin.is_dir() { bin } else { version_root };
                // 把选定的目录加入 PATH。
                entries.push(EnvCandidate {
                    name: "PATH".to_owned(),
                    value: self.devkit_path(&directory),
                    batch: false,
                });
            }
        }
        // 按（名称, 值）去重，避免重复写入同一变量；保留首次出现（SDK 优先于服务）。
        let mut seen = std::collections::HashSet::new();
        // 保留首次出现的条目。
        entries.retain(|entry| seen.insert((entry.name.clone(), entry.value.clone())));
        // 返回去重后的环境变量候选列表。
        Ok(entries)
    }

    // 从 Manifest 解析启动参数与健康检查配置。
    fn load_launch(
        &self,
        database: &Database,
        details: &ServiceDetails,
    ) -> Result<(LaunchSpec, Option<HealthCheck>), BackendError> {
        // 复制服务记录，避免与后续数据库借用冲突。
        let service = details.record.service.clone();
        // 查出服务绑定的包版本，缺失视为未安装。
        let version = database
            .get_package_version(service.package_version_id)
            .map_err(db_error)?
            .ok_or_else(|| {
                // 版本缺失时返回未安装错误。
                BackendError::new(
                    ErrorCode::ServiceNotInstalled,
                    "服务对应的包版本不存在",
                    false,
                )
            })?;

        // 未记录清单路径时按约定推导默认位置。
        let manifest_path = version
            .manifest_path
            .clone()
            .unwrap_or_else(|| format!("{}/DevKit.toml", version.install_path));
        // 加载并解析 Manifest 文件。
        let manifest =
            manifest::load(&self.inner.root.join(manifest_path)).map_err(manifest_error)?;
        // 在 Manifest 中定位当前安装版本条目。
        let entry = manifest
            .versions
            .iter()
            .find(|entry| entry.version == version.version)
            .ok_or_else(|| {
                // 条目缺失说明清单与安装记录不一致。
                BackendError::new(
                    ErrorCode::ManifestVersionInvalid,
                    "Manifest 中找不到当前安装版本",
                    false,
                )
            })?;
        // 读取服务定义，缺失则无法启动。
        let definition = entry.service.as_ref().ok_or_else(|| {
            BackendError::new(
                ErrorCode::ServiceCommandInvalid,
                "Manifest 未声明 versions.service",
                false,
            )
        })?;

        // 计算本次启动的 stdout/stderr 日志路径。
        let (stdout_path, stderr_path) = self.output_paths(&service.id);
        // 解析包根用于定位可执行文件。
        let package_root = self.package_root(database, &version);
        // 汇总为进程监督器所需的启动参数。
        let spec = build_launch_spec(
            &self.inner.root,
            &package_root,
            &version.install_path,
            &entry.environment,
            definition,
            &stdout_path,
            &stderr_path,
        )?;
        // 清单健康检查优先，其次使用数据库中的记录。
        let health = definition.health.clone().or(details.record.health.clone());
        // 返回启动参数与健康检查配置。
        Ok((spec, health))
    }

    // 计算服务日志目录与按 UTC 日期命名的输出文件路径。
    fn output_paths(&self, service_id: &Uuid) -> (PathBuf, PathBuf) {
        // 每个服务拥有独立日志子目录。
        let directory = self
            .inner
            .root
            .join("logs/service")
            .join(service_id.to_string());
        // 以当前 UTC 日期作为日志文件名前缀。
        let date = utc_date(now_millis());
        (
            directory.join(format!("{date}-stdout.log")),
            directory.join(format!("{date}-stderr.log")),
        )
    }

    #[allow(clippy::too_many_arguments)]
    // 追加一条服务事件，并从 details 中尽力解析退出码。
    fn append_event(
        &self,
        database: &mut Database,
        service_id: Uuid,
        package_version_id: Uuid,
        event_type: ServiceEventType,
        severity: EventSeverity,
        message: impl Into<String>,
        details: Option<serde_json::Value>,
    ) {
        // 构造事件记录，时间戳取当前毫秒。
        let event = ServiceEvent {
            // 事件主键。
            id: Uuid::new_v4(),
            service_id,
            package_version_id,
            event_type,
            severity,
            timestamp: now_millis(),
            message: message.into(),
            // 仅当 details 含可转 i32 的 exit_code 时记录。
            exit_code: details
                .as_ref()
                .and_then(|value| value.get("exit_code"))
                .and_then(|value| value.as_i64())
                .and_then(|value| i32::try_from(value).ok()),
            details,
        };
        // 事件写入失败不影响主流程，忽略错误。
        let _ = database.append_event(&event);
    }

    #[allow(clippy::too_many_arguments)]
    // 同一事务内更新服务运行状态并追加事件（NFR-009）。
    fn update_runtime_with_event(
        &self,
        database: &mut Database,
        service_id: Uuid,
        package_version_id: Uuid,
        observed_state: ServiceStatus,
        pid: Option<u32>,
        process_started_at: Option<TimestampMs>,
        process_identity: Option<String>,
        last_exit_code: Option<i32>,
        updated_at: TimestampMs,
        event_type: ServiceEventType,
        severity: EventSeverity,
        message: impl Into<String>,
        details: Option<serde_json::Value>,
    ) -> Result<(), DatabaseError> {
        // 构造事件记录，时间戳取统一的更新时间。
        let event = ServiceEvent {
            // 事件主键。
            id: Uuid::new_v4(),
            service_id,
            package_version_id,
            event_type,
            severity,
            timestamp: updated_at,
            message: message.into(),
            // 仅当 details 含可转 i32 的 exit_code 时记录。
            exit_code: details
                .as_ref()
                .and_then(|value| value.get("exit_code"))
                .and_then(|value| value.as_i64())
                .and_then(|value| i32::try_from(value).ok()),
            details,
        };
        // 状态更新与事件写入在同一事务内提交。
        database
            .update_service_runtime_with_event(
                service_id,
                observed_state,
                pid,
                process_started_at,
                process_identity,
                last_exit_code,
                updated_at,
                Some(&event),
            )
            .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    // 用户操作驱动的状态写入：先经状态机校验（P1-2），非法迁移拒绝。
    //
    // 与 [`Self::update_runtime_with_event`] 的区别：本方法在写入前调用
    // `can_transition`，非法迁移返回 `SERVICE.INVALID_STATE_TRANSITION`；
    // 守护检测/强制退出/身份拒绝/关闭兜底等纠正性写入不走此路径（契约 §6：
    // 意外退出置 Failed、身份不明置 Unknown 不受迁移表约束）。
    fn transition_runtime_with_event(
        &self,
        database: &mut Database,
        service_id: Uuid,
        package_version_id: Uuid,
        observed_state: ServiceStatus,
        pid: Option<u32>,
        process_started_at: Option<TimestampMs>,
        process_identity: Option<String>,
        last_exit_code: Option<i32>,
        updated_at: TimestampMs,
        event_type: ServiceEventType,
        severity: EventSeverity,
        message: impl Into<String>,
        details: Option<serde_json::Value>,
    ) -> Result<(), BackendError> {
        // 先校验迁移合法性，非法直接拒绝。
        ensure_transition(database, service_id, observed_state)?;
        // 合法迁移走同事务写入。
        self.update_runtime_with_event(
            database,
            service_id,
            package_version_id,
            observed_state,
            pid,
            process_started_at,
            process_identity,
            last_exit_code,
            updated_at,
            event_type,
            severity,
            message,
            details,
        )
        .map_err(db_error)
    }

    // 把服务标记为失败，并同步操作状态与事件。
    fn fail(
        &self,
        database: &mut Database,
        service_id: Uuid,
        package_version_id: Uuid,
        operation_id: Uuid,
        code: ErrorCode,
        message: &str,
    ) {
        // 统一使用同一时间戳记录失败。
        let now = now_millis();
        // 构造错误事件。
        let event = ServiceEvent {
            id: Uuid::new_v4(),
            service_id,
            package_version_id,
            event_type: ServiceEventType::Error,
            severity: EventSeverity::Error,
            timestamp: now,
            message: message.to_owned(),
            exit_code: None,
            details: None,
        };
        // 更新运行状态为失败并同事务写入错误事件（NFR-009）。
        let _ = database.update_service_runtime_with_event(
            service_id,
            ServiceStatus::Failed,
            None,
            None,
            None,
            None,
            now,
            Some(&event),
        );
        // 期望状态置为错误，避免被自动拉起。
        let _ = database.set_service_desired_state(service_id, DesiredState::Error, now);
        // 记录操作失败的错误码与信息。
        let _ = database.update_operation_status(
            operation_id,
            OperationStatus::Failed,
            Some(now),
            Some(code.as_str().to_owned()),
            Some(message.to_owned()),
        );
    }

    // 身份核验失败：置 Unknown 并拒绝操作（P0-1；契约 §6.3）。
    //
    // 已停止的服务不改状态，仅追加错误事件留痕；其余置 Unknown（无法确认进程身份），
    // 状态与事件同事务写入（NFR-009）。
    fn reject_identity(
        &self,
        database: &mut Database,
        service_id: Uuid,
        package_version_id: Uuid,
        operation_id: Option<Uuid>,
        message: &str,
    ) {
        // 统一使用同一时间戳记录失败。
        let now = now_millis();
        // 读取当前观测状态，已停止的服务不再改状态。
        let record = database.get_service(service_id).ok().flatten();
        // 取出观测状态用于分支。
        let observed = record.as_ref().map(|record| record.service.observed_state);
        if observed == Some(ServiceStatus::Stopped) {
            // 仅追加错误事件，不动状态。
            self.append_event(
                database,
                service_id,
                package_version_id,
                ServiceEventType::Error,
                EventSeverity::Error,
                message,
                None,
            );
        } else {
            // 观测状态置 Unknown，保留既有进程字段供事后审计，同事务写错误事件。
            let event = ServiceEvent {
                id: Uuid::new_v4(),
                service_id,
                package_version_id,
                event_type: ServiceEventType::Error,
                severity: EventSeverity::Error,
                timestamp: now,
                message: message.to_owned(),
                exit_code: None,
                details: None,
            };
            let _ = database.update_service_runtime_with_event(
                service_id,
                ServiceStatus::Unknown,
                record.as_ref().and_then(|record| record.service.pid),
                record
                    .as_ref()
                    .and_then(|record| record.service.process_started_at),
                record
                    .as_ref()
                    .and_then(|record| record.service.process_identity.clone()),
                record
                    .as_ref()
                    .and_then(|record| record.service.last_exit_code),
                now,
                Some(&event),
            );
        }
        // 记录操作失败（如有）。
        if let Some(operation_id) = operation_id {
            let _ = database.update_operation_status(
                operation_id,
                OperationStatus::Failed,
                Some(now),
                Some(ErrorCode::ServiceIdentityUnverified.as_str().to_owned()),
                Some(message.to_owned()),
            );
        }
    }

    // 启动两个后台守护线程：进程退出检测与周期健康检查。
    fn spawn_guardians(
        &self,
        service_id: Uuid,
        package_version_id: Uuid,
        health: Option<HealthCheck>,
    ) {
        // 克隆运行时供退出检测线程持有。
        let runtime = self.clone();
        // 退出检测线程：轮询进程状态并落库。
        std::thread::spawn(move || {
            // 持续轮询直到进程退出。
            loop {
                // 控制轮询频率，避免忙等。
                std::thread::sleep(POLL_INTERVAL);
                // 尝试回收已退出的子进程。
                if let Some(status) = runtime.inner.supervisor.try_wait(service_id) {
                    // 加锁数据库以更新状态。
                    let mut database = runtime.database();
                    // 仅当服务记录仍存在时才更新。
                    if let Ok(Some(record)) = database.get_service(service_id) {
                        // 读取期望状态，用于区分正常停止与异常退出。
                        let desired = record.service.desired_state;
                        // 期望停止记为已停止，否则记为失败。
                        let observed = if desired == DesiredState::Stopped {
                            ServiceStatus::Stopped
                        } else {
                            ServiceStatus::Failed
                        };
                        // 记录退出时间。
                        let now = now_millis();
                        // 取子进程退出码。
                        let exit_code = status.code();
                        // 同一事务内更新状态并追加退出事件（NFR-009）。
                        let _ = runtime.update_runtime_with_event(
                            &mut database,
                            service_id,
                            package_version_id,
                            observed,
                            None,
                            None,
                            None,
                            exit_code,
                            now,
                            ServiceEventType::StateChanged,
                            if observed == ServiceStatus::Failed {
                                EventSeverity::Error
                            } else {
                                EventSeverity::Info
                            },
                            "服务进程已退出",
                            Some(serde_json::json!({ "exit_code": exit_code })),
                        );
                    }
                    // 清理该服务的健康缓存。
                    runtime
                        .inner
                        .health
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&service_id);
                    // 进程已退出，结束守护线程。
                    break;
                }
                // 监督器已不再跟踪该进程时同样结束。
                if !runtime.inner.supervisor.is_running(service_id) {
                    break;
                }
            }
        });

        // 未配置健康检查则无需第二个线程。
        let Some(check) = health else {
            return;
        };
        // 克隆运行时供健康检查线程持有。
        let runtime = self.clone();
        // 健康检查线程：宽限期后周期探测。
        std::thread::spawn(move || {
            // 先等待启动宽限期，避免服务未就绪即判失败。
            std::thread::sleep(Duration::from_millis(check.startup_grace_ms));
            // 连续失败计数器，按阈值判定状态变化。
            let mut tracker = HealthTracker::new(check.failure_threshold);
            // 循环探测直到进程不再运行。
            loop {
                // 进程已停止则结束探测。
                if !runtime.inner.supervisor.is_running(service_id) {
                    break;
                }
                // 对本地回环地址执行一次健康探测。
                let outcome = probe(&check, "127.0.0.1");
                // 记录本次检查完成时间，随快照回填（P1-4）。
                let checked_at = now_millis();
                // 仅在跨越阈值时写事件；状态与 checked_at 每轮都刷新。
                let changed = tracker.observe(&outcome);
                // 按跟踪器结论映射健康状态（阈值内保持原判定）。
                let state = if tracker.is_healthy() {
                    HealthState::Healthy
                } else {
                    HealthState::Unhealthy
                };
                // 刷新健康缓存快照。
                runtime
                    .inner
                    .health
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(service_id, HealthSnapshot { state, checked_at });
                // 降级时追加一条警告事件。
                if changed && !tracker.is_healthy() {
                    // 加锁数据库用于写事件。
                    let mut database = runtime.database();
                    // 写入健康检查失败事件。
                    runtime.append_event(
                        &mut database,
                        service_id,
                        package_version_id,
                        ServiceEventType::HealthFailed,
                        EventSeverity::Warn,
                        "健康检查连续失败，服务降级",
                        Some(serde_json::json!({ "probe": format!("{outcome:?}") })),
                    );
                }
                // 按配置间隔（至少 1 秒）进入下一轮。
                std::thread::sleep(Duration::from_secs(check.interval_secs.max(1)));
            }
        });
    }
}

/// 执行 reload 子进程并在超时后杀除（P0-3：进程 IO 不持全局数据库锁）。
///
/// 子进程无论退出码如何均视为成功（与既往 `Command::status` 语义一致）；
/// 超过 [`RELOAD_COMMAND_TIMEOUT`] 未结束则杀除并返回 `SERVICE.RELOAD_FAILED`。
fn run_reload_command(
    executable: &Path,
    args: &[String],
    working_directory: &Path,
) -> Result<(), BackendError> {
    // 套用固定超时上限执行。
    run_reload_command_with_timeout(executable, args, working_directory, RELOAD_COMMAND_TIMEOUT)
}

/// 按给定超时上限执行 reload 子进程；超时杀除并返回 `SERVICE.RELOAD_FAILED`。
fn run_reload_command_with_timeout(
    executable: &Path,
    args: &[String],
    working_directory: &Path,
    timeout: Duration,
) -> Result<(), BackendError> {
    // 拉起 reload 子进程。
    let mut child = std::process::Command::new(executable)
        .args(args)
        .current_dir(working_directory)
        .spawn()
        .map_err(|error| {
            // 启动失败转为命令错误返回。
            BackendError::new(
                ErrorCode::ServiceCommandInvalid,
                format!("执行 reload 命令失败：{error}"),
                false,
            )
        })?;
    // 记录等待起点用于超时判断。
    let started = std::time::Instant::now();
    // 轮询等待子进程结束或超时。
    loop {
        // 尝试回收已结束的子进程。
        match child.try_wait() {
            // 命令已结束：不区分退出码，视作成功。
            Ok(Some(_status)) => return Ok(()),
            // 尚未结束，继续等待。
            Ok(None) => {}
            // 等待本身失败时先杀除回收，再按命令错误返回。
            Err(error) => {
                // 尽力杀除并回收，避免残留进程。
                let _ = child.kill();
                let _ = child.wait();
                return Err(BackendError::new(
                    ErrorCode::ServiceCommandInvalid,
                    format!("等待 reload 命令失败：{error}"),
                    false,
                ));
            }
        }
        // 超时后杀除子进程并返回失败。
        if started.elapsed() >= timeout {
            // 尽力杀除，杀除失败忽略。
            let _ = child.kill();
            // 回收进程，避免残留。
            let _ = child.wait();
            return Err(BackendError::new(
                ErrorCode::ServiceReloadFailed,
                format!("reload 命令执行超过 {} 秒，已终止", timeout.as_secs()),
                true,
            ));
        }
        // 控制轮询频率，避免忙等。
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 根据 Manifest 服务定义组装进程启动参数（可执行文件、工作目录、环境与日志）。
fn build_launch_spec(
    root: &Path,
    package_root: &Path,
    install_path: &str,
    environment: &dev_kit_core::manifest::EnvironmentSpec,
    definition: &ServiceDefinition,
    stdout_path: &Path,
    stderr_path: &Path,
) -> Result<LaunchSpec, BackendError> {
    // 取 start 命令定义，缺省时回退到服务默认可执行文件。
    let start = definition.commands.get("start");
    // 解析可执行文件与参数列表。
    let (executable, args) = match start {
        // process 类型直接使用命令声明的可执行文件。
        Some(command) if command.kind == CommandType::Process => {
            // 未单独声明可执行文件时沿用服务级配置。
            let executable = command
                .executable
                .clone()
                .unwrap_or_else(|| definition.executable.clone());
            (executable, command.args.clone())
        }
        // 其他命令类型无法用于启动，直接报错。
        Some(_) => {
            return Err(BackendError::new(
                ErrorCode::ServiceCommandInvalid,
                "start 命令必须是 process 类型",
                false,
            ));
        }
        // 未声明 start 时使用服务默认可执行文件且无参数。
        None => (definition.executable.clone(), Vec::new()),
    };

    // 工作目录优先使用清单声明，否则取版本安装目录。
    let working_directory = definition
        .working_directory
        .clone()
        .map(|path| package_root.join(path))
        .unwrap_or_else(|| root.join(install_path));

    // 逐项收集清单声明的环境变量。
    let mut env = Vec::new();
    // 把变量名与值原样加入环境列表。
    for (key, value) in &environment.variables {
        env.push((key.clone(), value.clone()));
    }
    // 清单声明了额外 PATH 时，拼接到现有 PATH 之前。
    if !environment.path.is_empty() {
        // 按平台选择 PATH 分隔符。
        let separator = if cfg!(windows) { ";" } else { ":" };
        // 把清单相对目录解析为绝对路径后拼接。
        let mut value = environment
            .path
            .iter()
            .map(|path| package_root.join(path).to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(separator);
        // 若进程已有 PATH，则保留并追加在后。
        if let Some(existing) = std::env::var_os("PATH") {
            // 先补分隔符再拼接原有 PATH。
            value.push_str(separator);
            // 追加原有 PATH 内容。
            value.push_str(&existing.to_string_lossy());
        }
        // 以 PATH 覆盖项写入环境变量集合。
        env.push(("PATH".to_owned(), value));
    }

    // 返回监督器可直接使用的启动参数。
    Ok(LaunchSpec {
        executable: package_root.join(executable),
        args,
        working_directory,
        environment: env,
        stdout_path: stdout_path.to_path_buf(),
        stderr_path: stderr_path.to_path_buf(),
    })
}

// 实现 Router 暴露的服务运行时接口。
impl ServiceRuntime for Runtime {
    /// 汇总运行时状态：Agent 信息、数据库状态、服务计数与最新事件序号。
    fn status(&self) -> RuntimeStatus {
        // 加锁读取全部服务记录。
        let database = self.database();
        // 取出服务列表，读取失败时按空列表处理。
        let services = database.list_services().unwrap_or_default();
        // 初始化各观测状态的计数。
        let mut counts = ServiceCounts {
            total: services.len() as u32,
            running: 0,
            stopped: 0,
            failed: 0,
            unknown: 0,
        };
        // 按服务观测状态累加计数。
        for record in &services {
            match record.service.observed_state {
                ServiceStatus::Running => counts.running += 1,
                ServiceStatus::Stopped => counts.stopped += 1,
                ServiceStatus::Failed => counts.failed += 1,
                _ => counts.unknown += 1,
            }
        }
        // 组装运行时状态响应。
        RuntimeStatus {
            agent: AgentInfo {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                started_at: self.inner.started_at,
                root: self.inner.root.to_string_lossy().into_owned(),
            },
            database: DatabaseInfo {
                state: "ready".to_owned(),
            },
            services: counts,
            latest_event_sequence: database.latest_sequence().unwrap_or(0),
        }
    }

    /// 列出全部服务视图。
    fn list_services(&self) -> Vec<ServiceView> {
        // 读取服务详情并逐个转换为视图，失败时返回空列表。
        self.database()
            .list_service_details()
            .unwrap_or_default()
            .iter()
            .map(|details| self.view(details))
            .collect()
    }

    /// 按 id 查询单个服务视图。
    fn service(&self, service_id: Uuid) -> Option<ServiceView> {
        // 读取全部详情后按 id 匹配。
        self.database()
            .list_service_details()
            .ok()?
            .iter()
            .find(|details| details.record.service.id == service_id)
            .map(|details| self.view(details))
    }

    /// 扫描并返回全部仓库；启用的仓库会同步刷新扫描结果。
    fn repositories(&self) -> Result<Vec<RepositoryView>, BackendError> {
        // 短锁读取全部仓库记录（P0-3：不在持锁期间做文件 IO）。
        let repositories = self.database().list_repositories().map_err(db_error)?;
        // 预分配视图列表容量。
        let mut views = Vec::with_capacity(repositories.len());
        // 逐个仓库按需扫描。
        for repository in repositories {
            let repository = if repository.enabled {
                // 阶段一：纯文件系统扫描，不持全局数据库锁（P0-3）。
                let draft = scan::scan_repository_files(&repository, &self.inner.root);
                // 阶段二：短锁写库，仅执行数据库操作。
                let updated = {
                    let mut database = self.database();
                    scan::commit_scan(&mut database, &repository, &self.inner.root, &draft)?
                };
                // 锁外写应用日志（文件 IO 不持数据库锁）。
                scan::log_scan_summary(&self.inner.root, &repository, &updated);
                updated
            } else {
                // 禁用仓库保持原记录，不触发扫描。
                repository
            };
            views.push(repository_view(repository));
        }
        // 扫描后补登记服务（短锁，纯数据库操作），供服务页展示。
        let mut database = self.database();
        register_scanned_services(&mut database)?;
        // 返回所有仓库视图。
        Ok(views)
    }

    /// 按类别列出包及其版本视图。
    fn packages(
        &self,
        category: Option<PackageCategory>,
    ) -> Result<Vec<PackageView>, BackendError> {
        // 借用数据库读取并组装包视图。
        let database = self.database();
        // 返回按类别筛选后的包视图。
        package_views(&database, category)
    }

    /// 把服务切换到指定包版本；仅在服务已停止且目标版本可用时允许。
    fn switch_service_version(
        &self,
        service_id: Uuid,
        version_id: Uuid,
    ) -> Result<ServiceView, BackendError> {
        // 加锁数据库以执行版本切换。
        let mut database = self.database();
        // 读取服务详情。
        let details = find_details(&database, service_id)?;
        // 已是目标版本时直接返回当前视图。
        if details.record.service.package_version_id == version_id {
            return Ok(self.view(&details));
        }
        // 校验目标版本存在。
        let target = database
            .get_package_version(version_id)
            .map_err(db_error)?
            .ok_or_else(|| {
                // 版本缺失返回未找到错误。
                BackendError::new(
                    ErrorCode::ServiceVersionNotFound,
                    format!("包版本不存在：{version_id}"),
                    false,
                )
            })?;
        // 目标版本必须属于该服务所属的包。
        if target.package_id != details.package_id {
            return Err(BackendError::new(
                ErrorCode::ServiceInvalidStateTransition,
                "目标版本不属于该服务的包",
                false,
            ));
        }
        // 目标版本必须处于可激活状态（installed|available，2026-12-03 修订 B3）。
        if !matches!(
            target.status,
            PackageVersionStatus::Installed | PackageVersionStatus::Available
        ) {
            return Err(BackendError::new(
                ErrorCode::ServiceNotInstalled,
                "目标版本尚未安装，无法切换",
                false,
            ));
        }
        // 目标版本目录必须真实存在（B2：目录存在是可激活的依据）。
        if !self.inner.root.join(&target.install_path).is_dir() {
            return Err(BackendError::new(
                ErrorCode::ServiceNotInstalled,
                "目标版本目录不存在，无法切换",
                false,
            ));
        }
        // 服务必须处于停止状态才能切换版本。
        if details.record.service.observed_state != ServiceStatus::Stopped {
            return Err(BackendError::new(
                ErrorCode::ServiceInvalidStateTransition,
                "请先停止服务再切换版本",
                false,
            ));
        }
        // 抢占用生命周期锁，避免并发启停。
        let Some(_guard) = self.inner.locks.try_acquire(service_id) else {
            return Err(BackendError::new(
                ErrorCode::ServiceBusy,
                "该服务已有生命周期操作在执行",
                false,
            ));
        };

        // 执行数据库层面的版本切换。
        let now = now_millis();
        database
            .switch_service_version(service_id, version_id, now)
            .map_err(db_error)?;
        // 单激活互换：目标置 installed，同包其它 installed 回 available（与
        // package.activate_version 对称，2026-12-03 修订 B3）。
        let versions = database.list_package_versions().map_err(db_error)?;
        // 逐个检查并调整版本状态。
        for version in versions
            .into_iter()
            .filter(|version| version.package_id == details.package_id)
        {
            // 目标版本需保证为已安装。
            if version.id == version_id {
                if version.status != PackageVersionStatus::Installed {
                    database
                        .set_package_version_status(version.id, PackageVersionStatus::Installed)
                        .map_err(db_error)?;
                }
            } else if version.status == PackageVersionStatus::Installed {
                // 其他已安装版本降为可用，保证同一时刻只有一个激活版本。
                database
                    .set_package_version_status(version.id, PackageVersionStatus::Available)
                    .map_err(db_error)?;
            }
        }
        // 记录切换事件并附带前后版本。
        let message = format!("服务版本已切换：{} → {}", details.version, target.version);
        // 写入状态变更事件。
        self.append_event(
            &mut database,
            service_id,
            version_id,
            ServiceEventType::StateChanged,
            EventSeverity::Info,
            message,
            Some(serde_json::json!({
                "from_version": details.version,
                "to_version": target.version,
            })),
        );
        // 释放旧锁后重新读取最新详情。
        drop(database);

        // 重新加锁读取切换后的服务记录。
        let database = self.database();
        // 查询最新详情。
        let details = find_details(&database, service_id)?;
        // 返回更新后的服务视图。
        Ok(self.view(&details))
    }

    /// 激活 SDK 包的指定版本：目标置为已安装，同包其他已安装版本降为可用。
    fn activate_package_version(
        &self,
        package_id: &str,
        version_id: Uuid,
    ) -> Result<PackageView, BackendError> {
        // 加锁数据库以更新版本状态。
        let mut database = self.database();
        // 查找目标包。
        let package = database
            .list_packages()
            .map_err(db_error)?
            .into_iter()
            .find(|package| package.package_id == package_id)
            .ok_or_else(|| {
                // 包不存在时返回未找到。
                BackendError::new(
                    ErrorCode::InstallPackageNotFound,
                    format!("包不存在：{package_id}"),
                    false,
                )
            })?;
        // 只有 SDK 包支持版本激活。
        if package.category != PackageCategory::Sdk {
            return Err(BackendError::new(
                ErrorCode::ManifestCategoryInvalid,
                "只有 SDK 包支持 package.activate_version",
                false,
            ));
        }
        // 校验目标版本存在。
        let target = database
            .get_package_version(version_id)
            .map_err(db_error)?
            .ok_or_else(|| {
                BackendError::new(
                    ErrorCode::ServiceVersionNotFound,
                    format!("包版本不存在：{version_id}"),
                    false,
                )
            })?;
        // 目标版本必须属于该包。
        if target.package_id != package.package_id {
            return Err(BackendError::new(
                ErrorCode::ValidationCombinationConflict,
                "目标版本不属于该包",
                false,
            ));
        }
        // 目标版本必须处于可激活状态。
        if !matches!(
            target.status,
            PackageVersionStatus::Installed | PackageVersionStatus::Available
        ) {
            return Err(BackendError::new(
                ErrorCode::ValidationCombinationConflict,
                "目标版本当前不可激活",
                false,
            ));
        }

        // 遍历同包版本，切换已安装标记。
        let versions = database.list_package_versions().map_err(db_error)?;
        // 逐个检查并调整版本状态。
        for version in versions
            .into_iter()
            .filter(|version| version.package_id == package.package_id)
        {
            // 目标版本需保证为已安装。
            if version.id == version_id {
                if version.status != PackageVersionStatus::Installed {
                    database
                        .set_package_version_status(version.id, PackageVersionStatus::Installed)
                        .map_err(db_error)?;
                }
            } else if version.status == PackageVersionStatus::Installed {
                // 其他已安装版本降为可用，保证同一时刻只有一个激活版本。
                database
                    .set_package_version_status(version.id, PackageVersionStatus::Available)
                    .map_err(db_error)?;
            }
        }
        // 释放数据库锁后重新组装视图。
        drop(database);

        // 返回更新后的包视图。
        self.packages(Some(PackageCategory::Sdk))?
            .into_iter()
            .find(|view| view.package_id == package_id)
            .ok_or_else(|| {
                BackendError::new(
                    ErrorCode::InstallPackageNotFound,
                    format!("包不存在：{package_id}"),
                    false,
                )
            })
    }

    /// 打开包在仓库中的目录（<类别>/<package_id>）。
    fn open_package_directory(&self, package_id: &str) -> Result<(), BackendError> {
        // 加锁数据库以读取包与仓库信息。
        let database = self.database();
        // 查找目标包。
        let package = database
            .list_packages()
            .map_err(db_error)?
            .into_iter()
            .find(|package| package.package_id == package_id)
            .ok_or_else(|| {
                // 包不存在时返回未找到。
                BackendError::new(
                    ErrorCode::InstallPackageNotFound,
                    format!("包不存在：{package_id}"),
                    false,
                )
            })?;
        // 包必须关联仓库才能定位目录。
        let source_id = package.source_id.ok_or_else(|| {
            BackendError::new(
                ErrorCode::RepositoryLocationNotFound,
                format!("包 {package_id} 未关联仓库"),
                false,
            )
        })?;
        // 读取包所属的仓库记录。
        let repository = database
            .list_repositories()
            .map_err(db_error)?
            .into_iter()
            .find(|repository| repository.id == source_id)
            .ok_or_else(|| {
                BackendError::new(
                    ErrorCode::RepositoryLocationNotFound,
                    format!("仓库不存在：{source_id}"),
                    false,
                )
            })?;
        // 按包类别选择仓库下的子目录名。
        let category_directory = match package.category {
            PackageCategory::Sdk => "sdk",
            PackageCategory::Service => "services",
        };
        // 拼接出包的最终目录。
        let directory = scan::resolve_location(&self.inner.root, &repository.location)
            .join(category_directory)
            .join(&package.package_id);
        // 目录不存在说明仓库内容与记录不一致。
        if !directory.is_dir() {
            return Err(BackendError::new(
                ErrorCode::RepositoryLocationNotFound,
                format!("包目录不存在：{}", directory.display()),
                false,
            ));
        }
        // 交给系统文件管理器打开。
        open_path(&directory)?;
        // 打开成功。
        Ok(())
    }

    /// 打开某类别在仓库中的根目录。
    fn open_category_directory(&self, category: PackageCategory) -> Result<(), BackendError> {
        // 读取仓库列表。
        let database = self.database();
        // 查询全部仓库记录。
        let repositories = database.list_repositories().map_err(db_error)?;
        // 优先选择已启用仓库，否则退回第一条记录。
        let repository = repositories
            .iter()
            .find(|repository| repository.enabled)
            .or_else(|| repositories.first())
            .ok_or_else(|| {
                BackendError::new(ErrorCode::RepositoryNotFound, "尚未登记仓库", false)
            })?;
        // 按类别计算目录并校验存在性。
        let directory =
            scan::resolve_location(&self.inner.root, &repository.location).join(match category {
                PackageCategory::Sdk => "sdk",
                PackageCategory::Service => "services",
            });
        // 目录缺失时返回定位错误。
        if !directory.is_dir() {
            return Err(BackendError::new(
                ErrorCode::RepositoryLocationNotFound,
                format!("目录不存在：{}", directory.display()),
                false,
            ));
        }
        // 打开该目录。
        open_path(&directory)
    }

    /// 读取并返回指定类别的 Manifest 帮助文档。
    fn help_document(&self, category: PackageCategory) -> Result<String, BackendError> {
        // 按类别选择打包文档与源码文档文件名。
        let (packaged, source) = match category {
            PackageCategory::Sdk => ("DevKit-Manifest-SDK.md", "Manifest_Help_SDK.md"),
            PackageCategory::Service => ("DevKit-Manifest-Service.md", "Manifest_Help_Service.md"),
        };
        // 依次尝试打包目录与源码文档目录。
        for path in [
            self.inner.root.join("docs").join(packaged),
            self.inner.root.join("doc/02_Architecture").join(source),
        ] {
            // 任一位置可读即返回内容。
            if let Ok(text) = std::fs::read_to_string(&path) {
                return Ok(text);
            }
        }
        // 两处都不存在时返回未找到错误。
        Err(BackendError::new(
            ErrorCode::ManifestNotFound,
            format!("帮助文档不存在：docs/{packaged}"),
            false,
        ))
    }

    /// 生成环境变量报告，标记每项是否已写入、可否批量、是否托管。
    fn environment(&self) -> Result<EnvironmentReport, BackendError> {
        // 计算期望的环境条目。
        let database = self.database();
        // 汇总 SDK 与服务声明的环境变量（含批量标记）。
        let entries = self.environment_entries(&database)?;
        // 读取当前用户环境用于比对。
        let user = user_environment();
        // 读取托管条目登记，用于 managed 标记。
        let managed = self.load_managed_env();
        // 逐项判断是否已生效并组装报告。
        Ok(EnvironmentReport {
            supported: cfg!(windows),
            entries: entries
                .into_iter()
                .map(|entry| EnvironmentEntry {
                    applied: is_applied(&user, &entry.name, &entry.value),
                    managed: is_managed_entry(&entry.name, &entry.value, &managed),
                    batch: entry.batch,
                    name: entry.name,
                    value: entry.value,
                })
                .collect(),
        })
    }

    /// 把期望的环境变量写入当前用户环境；批量仅覆盖 SDK 条目（决策 B4）。
    fn apply_environment(&self) -> Result<EnvironmentReport, BackendError> {
        // 非 Windows 平台不支持写用户环境变量。
        if !cfg!(windows) {
            return Err(BackendError::new(
                ErrorCode::EnvironmentScopeUnsupported,
                "当前平台不支持写入用户环境变量",
                false,
            ));
        }
        // 环境写入全局互斥（M11），与 project.apply 等串行。
        let _env_guard = self
            .inner
            .env_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // 汇总当前应生效的环境变量；数据库锁必须在此作用域内释放，
        // 否则后面 `environment()` 再次加锁会造成同一线程自锁。
        let entries = {
            let database = self.database();
            self.environment_entries(&database)?
        };
        // 批量写入仅覆盖 SDK 条目（B4）：过滤掉服务来源的候选。
        let batch: Vec<(String, String)> = entries
            .into_iter()
            .filter(|entry| entry.batch)
            .map(|entry| (entry.name, entry.value))
            .collect();
        // 没有批量条目时直接返回当前报告。
        if batch.is_empty() {
            return self.environment();
        }
        // 执行写入并记录操作日志。
        write_user_environment(&batch, &self.inner.root)?;
        // 把写入条目登记为托管（供 remove/值比对使用）。
        self.record_managed_entries(&batch);
        // 把写入条数写入应用日志。
        let _ = dev_kit_core::logging::append_application_log(
            self.inner.root.join("logs/application"),
            "INFO",
            &format!("已写入 {} 条用户环境变量（SDK 批量）", batch.len()),
        );
        // 返回写入后的最新报告。
        self.environment()
    }

    /// 把单条环境变量写入当前用户环境；名称须匹配 `[A-Za-z_][A-Za-z0-9_]*`。
    fn apply_environment_entry(
        &self,
        name: &str,
        value: &str,
    ) -> Result<EnvironmentReport, BackendError> {
        // 非 Windows 平台不支持写用户环境变量。
        if !cfg!(windows) {
            return Err(BackendError::new(
                ErrorCode::EnvironmentScopeUnsupported,
                "当前平台不支持写入用户环境变量",
                false,
            ));
        }
        // 去除名称两端空白并校验白名单（§3.28）。
        let name = name.trim();
        validate_env_name(name)?;
        // 环境写入全局互斥（M11）。
        let _env_guard = self
            .inner
            .env_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // 只写入这一条条目（PATH 会按下标追加并去重）。
        write_user_environment(&[(name.to_owned(), value.to_owned())], &self.inner.root)?;
        // 写入成功后登记为托管条目。
        self.record_managed_entries(&[(name.to_owned(), value.to_owned())]);
        // 返回最新报告，让界面即时更新状态。
        self.environment()
    }

    /// 从当前用户环境移除单条环境变量；仅托管条目可直接移除（决策 B10）。
    fn remove_environment_entry(
        &self,
        name: &str,
        value: &str,
        force: bool,
    ) -> Result<EnvironmentReport, BackendError> {
        // 非 Windows 平台不支持写用户环境变量。
        if !cfg!(windows) {
            return Err(BackendError::new(
                ErrorCode::EnvironmentScopeUnsupported,
                "当前平台不支持写入用户环境变量",
                false,
            ));
        }
        // 去除名称两端空白并校验白名单（§3.28）。
        let name = name.trim();
        validate_env_name(name)?;
        // 环境写入全局互斥（M11）。
        let _env_guard = self
            .inner
            .env_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // 读取托管登记并判定该条目是否托管。
        let managed = self.load_managed_env();
        // 非托管条目必须显式 force=true（B10）。
        if !force && !is_managed_entry(name, value, &managed) {
            return Err(BackendError::new(
                ErrorCode::EnvironmentConflictDetected,
                "仅可移除 DevKit 托管条目；移除其他条目需 force=true",
                false,
            ));
        }
        // 执行单条移除并返回最新报告。
        remove_user_environment_entry(name, value, &self.inner.root)?;
        // 从托管登记中移除该条目。
        self.drop_managed_entry(name, value);
        self.environment()
    }

    /// 从托管备份恢复用户环境变量；`backup` 缺省为最近一次备份（P1-3）。
    fn rollback_environment(
        &self,
        backup: Option<&str>,
    ) -> Result<serde_json::Value, BackendError> {
        // 非 Windows 平台不支持用户环境回滚。
        if !cfg!(windows) {
            return Err(BackendError::new(
                ErrorCode::EnvironmentScopeUnsupported,
                "当前平台不支持环境变量回滚",
                false,
            ));
        }
        // 环境写入全局互斥（M11），与 apply/remove 串行。
        let _env_guard = self
            .inner
            .env_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // 解析备份文件：latest 用最新备份，时间戳用带戳副本。
        let directory = self.inner.root.join("logs/application");
        let (path, label) = match backup {
            // 时间戳副本（router 已校验为纯数字）。
            Some(stamp) if !stamp.eq_ignore_ascii_case("latest") => (
                directory.join(format!("user-env-backup-{stamp}.json")),
                stamp.to_owned(),
            ),
            // 缺省与 latest 均指向最近一次备份。
            _ => (directory.join("user-env-backup.json"), "latest".to_owned()),
        };
        // 备份不存在时直接报错，不产生任何写入副作用。
        if !path.is_file() {
            return Err(BackendError::new(
                ErrorCode::EnvironmentRollbackFailed,
                format!("备份不存在：{}", path.display()),
                false,
            ));
        }
        // 读取并解析备份记录。
        let mut bytes = std::fs::read(&path).map_err(|error| {
            BackendError::new(
                ErrorCode::EnvironmentRollbackFailed,
                format!("无法读取环境变量备份：{error}"),
                false,
            )
        })?;
        // 兼容 PowerShell 5.1 `-Encoding UTF8` 写入的 BOM 头（serde_json 不接受 BOM）。
        if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            bytes.drain(..3);
        }
        let records: Vec<ManagedEnvRecord> = serde_json::from_slice(&bytes).map_err(|error| {
            BackendError::new(
                ErrorCode::EnvironmentRollbackFailed,
                format!("环境变量备份解析失败：{error}"),
                false,
            )
        })?;
        // 执行恢复（恢复前会再写一份备份，使回滚本身可撤销）。
        restore_user_environment(&records, &self.inner.root)?;
        // 同步托管登记，保证回滚后的条目仍可被 remove/值比对识别。
        let restored: Vec<(String, String)> = records
            .iter()
            .filter(|record| !record.name.eq_ignore_ascii_case("PATH"))
            .map(|record| (record.name.clone(), record.value.clone()))
            .collect();
        self.record_managed_entries(&restored);
        // 把回滚动作写入应用日志。
        let _ = dev_kit_core::logging::append_application_log(
            self.inner.root.join("logs/application"),
            "INFO",
            &format!("已从备份 {label} 恢复 {} 条用户环境变量", records.len()),
        );
        // 返回恢复条目数与备份标识。
        Ok(serde_json::json!({
            "restored": records.len(),
            "backup": label,
        }))
    }

    /// 汇总平台诊断与数据目录信息（FR-012 Diagnostics 页数据源）。
    fn diagnostics_info(&self) -> Result<serde_json::Value, BackendError> {
        // 数据根目录。
        let root = self.inner.root.clone();
        // 数据库文件路径与大小（缺失时大小记为 0）。
        let database_path = root.join("database/devkit.db");
        let database_size = std::fs::metadata(&database_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        // 应用日志目录与日志文件列表（按修改时间倒序）。
        let logs_directory = root.join("logs/application");
        let mut files: Vec<serde_json::Value> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&logs_directory) {
            // 逐个统计日志文件的名称、大小与修改时间。
            for entry in entries.flatten() {
                // 只统计常规文件。
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                // 只列应用日志（*.log），排除同目录下的备份 JSON 等辅助文件。
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.to_ascii_lowercase().ends_with(".log") {
                    continue;
                }
                // 修改时间转 Unix 毫秒（不可用记 0）。
                let modified_at = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_millis() as i64)
                    .unwrap_or(0);
                files.push(serde_json::json!({
                    "name": name,
                    "size_bytes": metadata.len(),
                    "modified_at": modified_at,
                }));
            }
        }
        // 按修改时间倒序，最新的日志排在最前。
        files.sort_by(|left, right| {
            right["modified_at"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&left["modified_at"].as_i64().unwrap_or(0))
        });
        // IPC 端点描述文本。
        let endpoint = match dev_kit_core::platform::endpoint::ipc_endpoint() {
            dev_kit_core::platform::endpoint::Endpoint::WindowsPipe(name) => name.to_owned(),
            dev_kit_core::platform::endpoint::Endpoint::UnixSocket(path) => {
                path.display().to_string()
            }
        };
        // 组装诊断信息。
        Ok(serde_json::json!({
            "root": root.display().to_string(),
            "platform": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "endpoint": endpoint,
                "agent_version": env!("CARGO_PKG_VERSION"),
            },
            "database": {
                "path": database_path.display().to_string(),
                "size_bytes": database_size,
            },
            "logs": {
                "directory": logs_directory.display().to_string(),
                "files": files,
            },
            "config": {
                "path": root.join("config").display().to_string(),
            },
        }))
    }

    /// 读取应用日志文件尾部；文件名必须是纯文件名（防路径穿越）。
    fn diagnostics_read_log(
        &self,
        file: &str,
        tail_lines: u32,
    ) -> Result<serde_json::Value, BackendError> {
        // 文件名校验：拒绝空名、路径分隔符、上跳与 NUL。
        let name = file.trim();
        if name.is_empty()
            || name.contains(['/', '\\'])
            || name.contains("..")
            || name.contains('\0')
        {
            return Err(BackendError::new(
                ErrorCode::ValidationPathInvalid,
                "日志文件名非法",
                false,
            ));
        }
        // 日志必须位于 logs/application 目录内。
        let directory = self.inner.root.join("logs/application");
        let path = directory.join(name);
        // 读取文件内容；不存在时按存储未找到返回。
        let bytes = std::fs::read(&path).map_err(|error| {
            BackendError::new(
                ErrorCode::StorageNotFound,
                format!("日志文件不存在或不可读：{error}"),
                false,
            )
        })?;
        // 宽容解码后按行拆分。
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        // 只保留末尾 tail_lines 行。
        let start = lines.len().saturating_sub(tail_lines as usize);
        // 返回文件名与尾部内容。
        Ok(serde_json::json!({
            "file": name,
            "lines": lines[start..].to_vec(),
        }))
    }

    /// 在文件管理器中打开数据根目录（database/repositories/config/logs 所在目录）。
    fn diagnostics_open_data_directory(&self) -> Result<(), BackendError> {
        // 复用统一的目录打开逻辑。
        open_path(&self.inner.root)
    }

    /// 返回项目环境目录：配置路径、当前激活项与项目摘要列表。
    fn project_catalog(&self) -> Result<serde_json::Value, BackendError> {
        // 读取项目配置文件。
        let file = self.load_projects()?;
        // 过滤无 id 的无效项目并生成摘要。
        let projects: Vec<serde_json::Value> = file
            .projects
            .iter()
            .filter(|project| !project.id.trim().is_empty())
            .map(|project| {
                // 展示名称为空时回退到 id。
                let name = if project.name.trim().is_empty() {
                    project.id.clone()
                } else {
                    project.name.clone()
                };
                // 输出单个项目的摘要 JSON。
                serde_json::json!({
                    "id": project.id,
                    "name": name,
                    "description": project.description,
                    "active": file.active == project.id,
                    "variable_count": project.variables.len(),
                    "path_count": project.path.len(),
                })
            })
            .collect();
        // 汇总为项目目录响应。
        Ok(serde_json::json!({
            "config_path": self.project_file_path().to_string_lossy(),
            "active_id": file.active,
            "projects": projects,
        }))
    }

    /// 应用指定项目环境：清理旧变量并写入目标项目的变量与 PATH。
    fn apply_project(&self, project_id: &str) -> Result<serde_json::Value, BackendError> {
        // 非 Windows 平台无法写入用户环境变量。
        if !cfg!(windows) {
            return Err(BackendError::new(
                ErrorCode::EnvironmentScopeUnsupported,
                "当前平台不支持写入用户环境变量",
                false,
            ));
        }
        // 环境写入全局互斥（M11）：与 apply/remove_entry 串行，避免并发竞态。
        let _env_guard = self
            .inner
            .env_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // 读取配置并定位目标项目。
        let mut file = self.load_projects()?;
        // 在项目列表中查找并克隆目标项目。
        let project = file
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .cloned()
            .ok_or_else(|| {
                BackendError::new(
                    ErrorCode::EnvironmentProjectNotActive,
                    format!("项目环境配置不存在：{project_id}"),
                    false,
                )
            })?;

        // 切换时清除 DevKit 之前管理的变量与 PATH 条目，再写入目标项目。
        let database = self.database();
        // 计算当前自动注入的条目，用于确定需清理的变量名。
        let automatic = self.environment_entries(&database)?;
        // 待移除项：自动注入的变量名，排除 PATH 与 DevKit_ROOT。
        let mut removals: HashSet<String> = automatic
            .iter()
            .map(|entry| entry.name.clone())
            .filter(|name| {
                !name.eq_ignore_ascii_case("PATH") && !name.eq_ignore_ascii_case("DevKit_ROOT")
            })
            .collect();
        // 同时移除上一个激活项目声明的变量。
        if let Some(previous) = file
            .projects
            .iter()
            .find(|project| project.id == file.active)
        {
            removals.extend(previous.variables.keys().cloned());
        }

        // 项目配置中的路径与清单一致，相对于 repositories 目录。
        let repository_root = self.devkit_root();
        // 新条目从 DevKit_ROOT 开始，它指向 repositories 层。
        let mut entries = vec![(
            "DevKit_ROOT".to_owned(),
            repository_root.to_string_lossy().into_owned(),
        )];
        // 写入项目变量，跳过保留名与空名。
        for (name, value) in &project.variables {
            // 去除名称两端空白。
            let name = name.trim();
            // 空名或保留名不写入。
            if name.is_empty()
                || name.eq_ignore_ascii_case("PATH")
                || name.eq_ignore_ascii_case("DevKit_ROOT")
            {
                continue;
            }
            // P1-14：相对路径值须以 sdk/ 或 services/ 开头，且不得含 `..`。
            validate_project_path(value)?;
            entries.push((
                name.to_owned(),
                self.environment_value(&repository_root, value),
            ));
        }
        // 追加项目声明的 PATH 目录。
        for path in &project.path {
            if path.trim().is_empty() {
                continue;
            }
            // P1-14：PATH 项同样校验 sdk//services/ 前缀与越界。
            validate_project_path(path)?;
            entries.push((
                "PATH".to_owned(),
                self.devkit_path(&repository_root.join(path)),
            ));
        }
        // 收集新条目名称，用于过滤移除列表。
        let new_names: HashSet<String> = entries
            .iter()
            .map(|(name, _)| name.to_ascii_uppercase())
            .collect();
        // 只移除不会被新配置覆盖的旧变量。
        let removals: Vec<String> = removals
            .into_iter()
            .filter(|name| !new_names.contains(&name.to_ascii_uppercase()))
            .collect();
        // 删除前值比对（M11）：当前值必须等于 DevKit 上次写入值才删除，避免误删用户自有变量。
        let managed = self.load_managed_env();
        let user = user_environment();
        let safe_removals: Vec<String> = removals
            .into_iter()
            .filter(|name| {
                // 查找该名称的托管记录（上次写入值）。
                let Some(record) = managed
                    .entries
                    .iter()
                    .find(|record| record.name.eq_ignore_ascii_case(name))
                else {
                    // 无托管记录说明是用户自有变量，跳过删除。
                    return false;
                };
                // 读取当前用户环境值并比对；不一致说明用户改过，跳过删除。
                user.get(&name.to_ascii_lowercase())
                    .is_some_and(|current| current == &record.value)
            })
            .collect();
        // 写入新变量并清理通过值比对的旧变量。
        write_user_environment_project(&entries, &safe_removals, &self.inner.root)?;
        // 把新写入条目登记为托管（含项目变量与 PATH）。
        self.record_managed_entries(&entries);
        // 已删除的条目从托管登记中移除。
        for name in &safe_removals {
            self.drop_managed_entry(name, "");
        }

        // 更新激活项并保存配置。
        file.active = project.id.clone();
        // 序列化配置为格式化 JSON。
        let bytes = serde_json::to_vec_pretty(&file).map_err(|error| {
            BackendError::new(
                ErrorCode::EnvironmentProjectSwitchFailed,
                format!("无法序列化项目配置：{error}"),
                false,
            )
        })?;
        std::fs::write(self.project_file_path(), bytes).map_err(|error| {
            BackendError::new(
                ErrorCode::EnvironmentProjectSwitchFailed,
                format!("无法保存项目配置：{error}"),
                false,
            )
        })?;
        // 记录切换日志，包含变量与 PATH 数量。
        let _ = dev_kit_core::logging::append_application_log(
            self.inner.root.join("logs/application"),
            "INFO",
            &format!(
                "已切换项目环境：{}（{} 条变量，{} 条 PATH）",
                project.id,
                project.variables.len(),
                project.path.len()
            ),
        );
        // 返回最新的项目目录。
        self.project_catalog()
    }

    /// 确保项目配置文件存在，并打开配置目录。
    fn open_project_config(&self) -> Result<(), BackendError> {
        // 先加载（必要时创建）配置文件。
        self.load_projects()?;
        // 打开配置所在目录。
        open_path(&self.inner.root.join("config"))
    }

    /// 启动服务：登记操作、更新期望状态并交给监督器拉起进程。
    fn start(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 加锁数据库并读取服务详情。
        let mut database = self.database();
        // 读取目标服务详情。
        let details = find_details(&database, service_id)?;
        // 服务已在运行时无需重复启动。
        if details.record.service.observed_state == ServiceStatus::Running {
            return Ok(OperationAccepted::noop());
        }

        // 抢占用生命周期锁，避免并发启停。
        let Some(_guard) = self.inner.locks.try_acquire(service_id) else {
            return Err(BackendError::new(
                ErrorCode::ServiceBusy,
                "该服务已有生命周期操作在执行",
                false,
            ));
        };

        // 解析启动参数与健康检查配置。
        let (spec, health) = self.load_launch(&database, &details)?;
        // 记录操作开始时间。
        let now = now_millis();
        // 生成本次启动操作的唯一 id。
        let operation_id = Uuid::new_v4();
        database
            .insert_operation(&OperationRecord {
                id: operation_id,
                operation_type: OperationType::ServiceStart,
                status: OperationStatus::Running,
                service_id: Some(service_id),
                started_at: now,
                finished_at: None,
                error_code: None,
                error_message: None,
            })
            .map_err(db_error)?;
        // 期望状态置为运行。
        database
            .set_service_desired_state(service_id, DesiredState::Running, now)
            .map_err(db_error)?;
        // 观测状态置为启动中，并同事务追加启动请求事件（NFR-009）；
        // 状态机校验（P1-2）：非法迁移返回 INVALID_STATE_TRANSITION。
        self.transition_runtime_with_event(
            &mut database,
            service_id,
            details.record.service.package_version_id,
            ServiceStatus::Starting,
            None,
            None,
            None,
            None,
            now,
            ServiceEventType::StartRequested,
            EventSeverity::Info,
            "已提交启动请求",
            None,
        )?;

        // 交给监督器真正拉起进程。
        match self.inner.supervisor.start(service_id, &spec) {
            Ok(started) => {
                // 取出 pid 与启动时捕获的进程身份。
                let pid = started.pid;
                // 记录进程号与启动时间，状态转为运行。
                let now = now_millis();
                // 同事务更新运行状态并追加启动成功事件（NFR-009）；
                // 进程身份随启动持久化（P0-1），供后续信号/终止前核验；
                // 状态机校验（P1-2）拒绝非法迁移。
                let _ = self.transition_runtime_with_event(
                    &mut database,
                    service_id,
                    details.record.service.package_version_id,
                    ServiceStatus::Running,
                    Some(pid),
                    Some(now),
                    started.identity.clone(),
                    None,
                    now,
                    ServiceEventType::StateChanged,
                    EventSeverity::Info,
                    "服务已启动",
                    Some(serde_json::json!({ "pid": pid })),
                );
                // 操作标记为成功。
                let _ = database.update_operation_status(
                    operation_id,
                    OperationStatus::Succeeded,
                    Some(now),
                    None,
                    None,
                );
                // 释放数据库锁后启动守护线程。
                drop(database);
                // 启动进程退出检测与健康检查线程。
                self.spawn_guardians(
                    service_id,
                    details.record.service.package_version_id,
                    health,
                );
                // 返回已受理的启动操作。
                Ok(OperationAccepted::accepted(operation_id))
            }
            Err(error) => {
                // 启动失败时标记失败并返回错误。
                self.fail(
                    &mut database,
                    service_id,
                    details.record.service.package_version_id,
                    operation_id,
                    error.code,
                    &error.message,
                );
                // 把监督器错误透传给调用方。
                Err(BackendError::new(error.code, error.message, false))
            }
        }
    }

    /// 停止服务：发送一次优雅信号，并在后台等待退出或超时。
    fn stop(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 加锁数据库并读取服务详情。
        let mut database = self.database();
        // 读取目标服务详情。
        let details = find_details(&database, service_id)?;
        // 记录当前观测状态。
        let observed = details.record.service.observed_state;
        // 已经停止时无需重复操作。
        if observed == ServiceStatus::Stopped {
            return Ok(OperationAccepted::noop());
        }

        // 抢占用生命周期锁，避免并发启停。
        let Some(_guard) = self.inner.locks.try_acquire(service_id) else {
            return Err(BackendError::new(
                ErrorCode::ServiceBusy,
                "该服务已有生命周期操作在执行",
                false,
            ));
        };

        // 登记停止操作。
        let now = now_millis();
        // 生成本次停止操作的唯一 id。
        let operation_id = Uuid::new_v4();
        database
            .insert_operation(&OperationRecord {
                id: operation_id,
                operation_type: OperationType::ServiceStop,
                status: OperationStatus::Running,
                service_id: Some(service_id),
                started_at: now,
                finished_at: None,
                error_code: None,
                error_message: None,
            })
            .map_err(db_error)?;
        // 期望状态置为停止。
        database
            .set_service_desired_state(service_id, DesiredState::Stopped, now)
            .map_err(db_error)?;
        // 观测状态置为停止中（保留原有进程信息），并同事务追加停止请求事件（NFR-009）；
        // 状态机校验（P1-2）：非法迁移返回 INVALID_STATE_TRANSITION。
        self.transition_runtime_with_event(
            &mut database,
            service_id,
            details.record.service.package_version_id,
            ServiceStatus::Stopping,
            details.record.service.pid,
            details.record.service.process_started_at,
            details.record.service.process_identity.clone(),
            details.record.service.last_exit_code,
            now,
            ServiceEventType::StopRequested,
            EventSeverity::Info,
            "已提交停止请求",
            None,
        )?;

        // 没有进程号说明进程已不在，直接标记停止完成。
        let Some(pid) = details.record.service.pid else {
            // 以当前时间作为完成时间。
            let now = now_millis();
            // 直接把运行状态置为已停止。
            let _ = database.update_service_runtime(
                service_id,
                ServiceStatus::Stopped,
                None,
                None,
                None,
                None,
                now,
            );
            // 操作标记成功。
            let _ = database.update_operation_status(
                operation_id,
                OperationStatus::Succeeded,
                Some(now),
                None,
                None,
            );
            // 返回已受理的停止操作。
            return Ok(OperationAccepted::accepted(operation_id));
        };

        // 发送一次优雅停止信号（发送前核验进程身份，P0-1），失败则标记操作失败。
        if let Err(error) = ProcessSupervisor::signal_graceful(
            pid,
            details.record.service.process_identity.as_deref(),
        ) {
            // 身份核验失败置 Unknown 并拒绝操作；其它失败按常规失败处理。
            if error.code == ErrorCode::ServiceIdentityUnverified {
                self.reject_identity(
                    &mut database,
                    service_id,
                    details.record.service.package_version_id,
                    Some(operation_id),
                    &error.message,
                );
            } else {
                self.fail(
                    &mut database,
                    service_id,
                    details.record.service.package_version_id,
                    operation_id,
                    error.code,
                    &error.message,
                );
            }
            // 信号发送失败，向上返回错误。
            return Err(BackendError::new(error.code, error.message, false));
        }

        // 释放数据库锁后交给后台线程等待退出。
        drop(database);
        // 克隆运行时供后台线程持有。
        let runtime = self.clone();
        // 记录服务版本，用于后续事件写入。
        let package_version_id = details.record.service.package_version_id;
        std::thread::spawn(move || {
            // 记录等待起点用于超时判断。
            let started = std::time::Instant::now();
            // 反复轮询直到退出或超时。
            loop {
                // 进程已退出或不再受管时落库为已停止。
                if runtime.inner.supervisor.try_wait(service_id).is_some()
                    || !runtime.inner.supervisor.is_running(service_id)
                {
                    // 加锁数据库以更新停止结果。
                    let mut database = runtime.database();
                    // 使用当前时间作为停止完成时间。
                    let now = now_millis();
                    // 同事务更新运行状态并追加停止完成事件（NFR-009）；
                    // 状态机校验（P1-2）：期间被重新启动等导致迁移非法时跳过写入。
                    let _ = runtime.transition_runtime_with_event(
                        &mut database,
                        service_id,
                        package_version_id,
                        ServiceStatus::Stopped,
                        None,
                        None,
                        None,
                        None,
                        now,
                        ServiceEventType::StateChanged,
                        EventSeverity::Info,
                        "服务已停止",
                        None,
                    );
                    // 停止操作标记成功。
                    let _ = database.update_operation_status(
                        operation_id,
                        OperationStatus::Succeeded,
                        Some(now),
                        None,
                        None,
                    );
                    // 停止成功，结束线程。
                    return;
                }
                // 超时后只提示可强制退出，不自动强杀。
                if started.elapsed() >= GRACE_STOP_TIMEOUT {
                    // 加锁数据库以写入超时事件。
                    let mut database = runtime.database();
                    // 记录优雅停止超时的警告事件。
                    runtime.append_event(
                        &mut database,
                        service_id,
                        package_version_id,
                        ServiceEventType::StateChanged,
                        EventSeverity::Warn,
                        "优雅停止已等待 30 秒，可呈现强制退出按钮",
                        Some(serde_json::json!({ "grace_expired": true })),
                    );
                    // 超时后结束等待线程，由用户决定是否强制退出。
                    return;
                }
                // 控制轮询间隔，避免忙等。
                std::thread::sleep(POLL_INTERVAL);
            }
        });

        Ok(OperationAccepted::accepted(operation_id))
    }

    /// 重启服务：先优雅停止旧进程，再拉起新进程并更新操作状态。
    fn restart(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 在数据库锁作用域内取详情，避免与后续写锁冲突。
        let details = {
            // 短暂加锁读取服务列表。
            let database = self.database();
            // 返回匹配的服务详情。
            find_details(&database, service_id)?
        };
        // 已停止时直接走启动流程。
        if details.record.service.observed_state == ServiceStatus::Stopped {
            return self.start(service_id);
        }

        // 抢占用生命周期锁，避免并发启停。
        let Some(_guard) = self.inner.locks.try_acquire(service_id) else {
            return Err(BackendError::new(
                ErrorCode::ServiceBusy,
                "该服务已有生命周期操作在执行",
                false,
            ));
        };

        // 登记重启操作并记录开始时间。
        let mut database = self.database();
        // 取当前时间作为操作开始时间。
        let now = now_millis();
        // 记录服务版本，供后续失败事件使用。
        let package_version_id = details.record.service.package_version_id;
        // 生成本次重启操作的唯一 id。
        let operation_id = Uuid::new_v4();
        database
            .insert_operation(&OperationRecord {
                id: operation_id,
                operation_type: OperationType::ServiceRestart,
                status: OperationStatus::Running,
                service_id: Some(service_id),
                started_at: now,
                finished_at: None,
                error_code: None,
                error_message: None,
            })
            .map_err(db_error)?;
        // 期望状态保持为运行。
        database
            .set_service_desired_state(service_id, DesiredState::Running, now)
            .map_err(db_error)?;
        // 观测状态置为停止中，准备重启；状态机校验（P1-2）拒绝非法迁移。
        ensure_transition(&database, service_id, ServiceStatus::Stopping)?;
        database
            .update_service_runtime(
                service_id,
                ServiceStatus::Stopping,
                details.record.service.pid,
                details.record.service.process_started_at,
                details.record.service.process_identity.clone(),
                details.record.service.last_exit_code,
                now,
            )
            .map_err(db_error)?;

        // 有进程号时发送优雅停止信号（发送前核验进程身份，P0-1），失败则标记失败。
        if let Some(pid) = details.record.service.pid
            && let Err(error) = ProcessSupervisor::signal_graceful(
                pid,
                details.record.service.process_identity.as_deref(),
            )
        {
            // 身份核验失败置 Unknown 并拒绝操作；其它失败按常规失败处理。
            if error.code == ErrorCode::ServiceIdentityUnverified {
                self.reject_identity(
                    &mut database,
                    service_id,
                    package_version_id,
                    Some(operation_id),
                    &error.message,
                );
            } else {
                self.fail(
                    &mut database,
                    service_id,
                    package_version_id,
                    operation_id,
                    error.code,
                    &error.message,
                );
            }
            // 信号发送失败，向上返回错误。
            return Err(BackendError::new(error.code, error.message, false));
        }
        // 释放数据库锁与生命周期锁，避免阻塞后台启动。
        drop(database);
        // 后台启动前先释放生命周期锁。
        drop(_guard);

        let runtime = self.clone();
        std::thread::spawn(move || {
            // 在宽限期内等待旧进程退出。
            let started = std::time::Instant::now();
            // 轮询直到旧进程退出或超时。
            while started.elapsed() < GRACE_STOP_TIMEOUT {
                if runtime.inner.supervisor.try_wait(service_id).is_some()
                    || !runtime.inner.supervisor.is_running(service_id)
                {
                    break;
                }
                std::thread::sleep(POLL_INTERVAL);
            }

            // 旧进程退出后重新启动服务。
            let started = runtime.start(service_id);
            // 加锁数据库以更新重启操作结果。
            let mut database = runtime.database();
            // 使用当前时间作为操作完成时间。
            let now = now_millis();
            // 根据启动结果更新操作状态。
            match started {
                Ok(_) => {
                    // 重启成功则把原操作标记成功。
                    let _ = database.update_operation_status(
                        operation_id,
                        OperationStatus::Succeeded,
                        Some(now),
                        None,
                        None,
                    );
                }
                Err(error) => {
                    // 重启失败则记录失败原因与错误事件。
                    let _ = database.update_operation_status(
                        operation_id,
                        OperationStatus::Failed,
                        Some(now),
                        Some(error.code.as_str().to_owned()),
                        Some(error.message.clone()),
                    );
                    // 追加重启失败的错误事件。
                    runtime.append_event(
                        &mut database,
                        service_id,
                        package_version_id,
                        ServiceEventType::Error,
                        EventSeverity::Error,
                        error.message,
                        None,
                    );
                }
            }
        });

        Ok(OperationAccepted::accepted(operation_id))
    }

    /// 重新加载服务配置：执行 Manifest 声明的 reload 命令并记录操作结果。
    fn reload(&self, service_id: Uuid) -> Result<OperationAccepted, BackendError> {
        // 抢占用生命周期锁，避免并发操作。
        let Some(_guard) = self.inner.locks.try_acquire(service_id) else {
            return Err(BackendError::new(
                ErrorCode::ServiceBusy,
                "该服务已有生命周期操作在执行",
                false,
            ));
        };

        // 短锁读取服务详情、包版本与包根（P0-3：文件/进程 IO 均在锁外执行）。
        let (details, version, package_root) = {
            let database = self.database();
            // 读取目标服务详情。
            let details = find_details(&database, service_id)?;
            // 读取服务绑定的包版本。
            let package_version_id = details.record.service.package_version_id;
            // 查出包版本记录，缺失视为未安装。
            let version = database
                .get_package_version(package_version_id)
                .map_err(db_error)?
                .ok_or_else(|| {
                    BackendError::new(
                        ErrorCode::ServiceNotInstalled,
                        "服务对应的包版本不存在",
                        false,
                    )
                })?;
            // 计算包根用于拼接可执行文件路径。
            let package_root = self.package_root(&database, &version);
            (details, version, package_root)
        };

        // 锁外加载并解析 Manifest 文件（文件 IO，不持全局数据库锁）。
        let manifest_path = version
            .manifest_path
            .clone()
            .unwrap_or_else(|| format!("{}/DevKit.toml", version.install_path));
        let manifest =
            manifest::load(&self.inner.root.join(manifest_path)).map_err(manifest_error)?;
        // 定位当前版本条目与服务定义。
        let entry = manifest
            .versions
            .iter()
            .find(|entry| entry.version == version.version)
            .ok_or_else(|| {
                BackendError::new(
                    ErrorCode::ManifestVersionInvalid,
                    "Manifest 中找不到当前安装版本",
                    false,
                )
            })?;
        // 读取服务定义，缺失则无法重载。
        let definition = entry.service.as_ref().ok_or_else(|| {
            BackendError::new(
                ErrorCode::ServiceCommandInvalid,
                "Manifest 未声明 versions.service",
                false,
            )
        })?;
        // reload 命令必须由清单显式声明。
        let Some(command) = definition.commands.get("reload") else {
            return Err(BackendError::new(
                ErrorCode::ServiceReloadUnsupported,
                "该服务未声明 reload 命令",
                false,
            ));
        };

        // 短锁登记重载操作（纯数据库写入）。
        let operation_id = {
            let mut database = self.database();
            // 记录操作开始时间。
            let now = now_millis();
            // 生成本次重载操作的唯一 id。
            let operation_id = Uuid::new_v4();
            database
                .insert_operation(&OperationRecord {
                    id: operation_id,
                    operation_type: OperationType::ServiceReload,
                    status: OperationStatus::Running,
                    service_id: Some(service_id),
                    started_at: now,
                    finished_at: None,
                    error_code: None,
                    error_message: None,
                })
                .map_err(db_error)?;
            operation_id
        };

        // 锁外执行 reload 命令（进程 IO，带超时与杀除；P0-3）。
        let result = match command.kind {
            CommandType::Process => {
                // 以子进程方式执行 reload 命令，超时后杀除。
                let executable = command
                    .executable
                    .clone()
                    .unwrap_or_else(|| definition.executable.clone());
                // 工作目录使用 Manifest working_directory，缺省取版本安装目录
                //（P1-8，契约 §3.13：不再固定 Agent 根）。
                let working_directory = definition
                    .working_directory
                    .clone()
                    .map(|path| package_root.join(path))
                    .unwrap_or_else(|| self.inner.root.join(&version.install_path));
                run_reload_command(
                    &package_root.join(executable),
                    &command.args,
                    &working_directory,
                )
            }
            CommandType::Signal => {
                // 信号方式依赖已有进程号；缺失时记为操作失败而非直接中断。
                match details.record.service.pid {
                    // 发送前核验进程身份（P0-1）；按 Manifest signal 枚举发送
                    // 对应信号（P1-8，契约 §3.13），缺省 terminate。
                    Some(pid) => ProcessSupervisor::signal_with(
                        pid,
                        details.record.service.process_identity.as_deref(),
                        command.signal.unwrap_or(manifest::Signal::Terminate),
                    )
                    .map_err(|error| BackendError::new(error.code, error.message, false)),
                    None => Err(BackendError::new(
                        ErrorCode::ServiceIdentityUnverified,
                        "服务没有可用的进程号",
                        false,
                    )),
                }
            }
            // 协议与空命令不支持 reload。
            CommandType::Protocol | CommandType::None => Err(BackendError::new(
                ErrorCode::ServiceReloadUnsupported,
                "reload 命令类型不受支持",
                false,
            )),
        };

        // 短锁更新操作状态（纯数据库写入）。
        let now = now_millis();
        let mut database = self.database();
        // 成功与失败分别落库不同状态。
        match result {
            Ok(()) => {
                // 成功则把操作标记为成功。
                let _ = database.update_operation_status(
                    operation_id,
                    OperationStatus::Succeeded,
                    Some(now),
                    None,
                    None,
                );
                // 返回已受理的重载操作。
                Ok(OperationAccepted::accepted(operation_id))
            }
            Err(error) => {
                // 身份核验失败置 Unknown 并拒绝操作（P0-1），由 reject_identity 记录操作失败。
                if error.code == ErrorCode::ServiceIdentityUnverified {
                    self.reject_identity(
                        &mut database,
                        service_id,
                        details.record.service.package_version_id,
                        Some(operation_id),
                        &error.message,
                    );
                    return Err(error);
                }
                // 其它失败记录错误码与信息并向上返回。
                let _ = database.update_operation_status(
                    operation_id,
                    OperationStatus::Failed,
                    Some(now),
                    Some(error.code.as_str().to_owned()),
                    Some(error.message.clone()),
                );
                // 把错误透传给调用方。
                Err(error)
            }
        }
    }

    /// 批量启动所有服务，按结果分类记录成功、失败与跳过。
    fn start_all(&self) -> BatchResult {
        // 初始化批量结果容器。
        let mut result = BatchResult {
            succeeded: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        };
        // 读取全部服务记录。
        let services = self.database().list_services().unwrap_or_default();
        // 逐个启动并归类结果。
        for record in services {
            match self.start(record.service.id) {
                // 已在运行的视为跳过。
                Ok(accepted) if accepted.noop => result.skipped.push(BatchSkip {
                    service_id: record.service.id,
                    reason: SkipReason::AlreadyRunning,
                }),
                // 正常受理计入成功。
                Ok(_) => result.succeeded.push(record.service.id),
                // 生命周期锁被占用时跳过。
                Err(error) if error.code == ErrorCode::ServiceBusy => {
                    result.skipped.push(BatchSkip {
                        service_id: record.service.id,
                        reason: SkipReason::Busy,
                    })
                }
                // 其他错误计入失败并保留错误信息。
                Err(error) => result.failed.push(BatchFailure {
                    service_id: record.service.id,
                    code: error.code,
                    message: error.message,
                }),
            }
        }
        result
    }

    /// 批量停止所有服务，按结果分类记录。
    fn stop_all(&self) -> BatchResult {
        // 初始化批量结果容器。
        let mut result = BatchResult {
            succeeded: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        };
        // 读取全部服务记录。
        let services = self.database().list_services().unwrap_or_default();
        // 逐个停止并归类结果。
        for record in services {
            match self.stop(record.service.id) {
                // 已停止的视为跳过。
                Ok(accepted) if accepted.noop => result.skipped.push(BatchSkip {
                    service_id: record.service.id,
                    reason: SkipReason::AlreadyStopped,
                }),
                // 正常受理计入成功。
                Ok(_) => result.succeeded.push(record.service.id),
                // 生命周期锁被占用时跳过。
                Err(error) if error.code == ErrorCode::ServiceBusy => {
                    result.skipped.push(BatchSkip {
                        service_id: record.service.id,
                        reason: SkipReason::Busy,
                    })
                }
                // 其他错误计入失败。
                Err(error) => result.failed.push(BatchFailure {
                    service_id: record.service.id,
                    code: error.code,
                    message: error.message,
                }),
            }
        }
        result
    }

    /// 批量重启所有服务，按结果分类记录。
    fn restart_all(&self) -> BatchResult {
        // 初始化批量结果容器。
        let mut result = BatchResult {
            succeeded: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        };
        // 读取全部服务记录。
        let services = self.database().list_services().unwrap_or_default();
        // 逐个重启并归类结果。
        for record in services {
            match self.restart(record.service.id) {
                // 正常受理计入成功。
                Ok(_) => result.succeeded.push(record.service.id),
                // 生命周期锁被占用时跳过。
                Err(error) if error.code == ErrorCode::ServiceBusy => {
                    result.skipped.push(BatchSkip {
                        service_id: record.service.id,
                        reason: SkipReason::Busy,
                    })
                }
                // 其他错误计入失败。
                Err(error) => result.failed.push(BatchFailure {
                    service_id: record.service.id,
                    code: error.code,
                    message: error.message,
                }),
            }
        }
        result
    }

    /// 强制退出服务：直接终止进程并落库为用户操作。
    fn force_exit(&self, service_id: Uuid) -> Result<bool, BackendError> {
        // 读取服务详情。
        let mut database = self.database();
        // 查询目标服务详情。
        let details = find_details(&database, service_id)?;
        // 抢占用生命周期锁。
        let Some(_guard) = self.inner.locks.try_acquire(service_id) else {
            return Err(BackendError::new(
                ErrorCode::ServiceBusy,
                "该服务已有生命周期操作在执行",
                false,
            ));
        };

        // 记录强制退出前进程是否在运行。
        let was_running = self.inner.supervisor.is_running(service_id);
        // 直接强杀进程（句柄终止；启动时已记录身份的会先做核验防御，P0-1）。
        if let Err(error) = self.inner.supervisor.force_stop(service_id) {
            // 身份核验失败置 Unknown 并拒绝操作（P0-1）。
            if error.code == ErrorCode::ServiceIdentityUnverified {
                self.reject_identity(
                    &mut database,
                    service_id,
                    details.record.service.package_version_id,
                    None,
                    &error.message,
                );
            }
            // 终止失败向上返回错误。
            return Err(BackendError::new(error.code, error.message, false));
        }

        // 更新运行状态为已停止，并同事务追加用户强制退出事件（NFR-009）。
        let now = now_millis();
        // 状态与进程信息一并清空。
        let _ = self.update_runtime_with_event(
            &mut database,
            service_id,
            details.record.service.package_version_id,
            ServiceStatus::Stopped,
            None,
            None,
            None,
            None,
            now,
            ServiceEventType::UserAction,
            EventSeverity::Warn,
            "用户强制退出服务",
            None,
        );
        // 期望状态同步为停止。
        let _ = database.set_service_desired_state(service_id, DesiredState::Stopped, now);
        // 清理该服务的健康缓存。
        self.inner
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&service_id);
        // 返回强制退出前进程是否在运行。
        Ok(was_running)
    }

    /// 关闭 Agent 前停止所有未停止服务；force 为真时允许强制终止。
    fn shutdown(&self, force: bool) -> Result<ShutdownOutcome, BackendError> {
        // 读取全部服务详情。
        let services = self.database().list_service_details().unwrap_or_default();
        // 收集仍需停止的服务及其包版本。
        let pending: Vec<(Uuid, Uuid)> = services
            .iter()
            .filter(|details| details.record.service.observed_state != ServiceStatus::Stopped)
            .map(|details| {
                (
                    details.record.service.id,
                    details.record.service.package_version_id,
                )
            })
            .collect();

        // 身份核验失败的服务集合：核验失败不发信号，最终置 Unknown（P0-1）。
        let mut identity_failed = HashSet::new();
        // 先对所有待停止服务各发送一次优雅信号（发送前核验进程身份）。
        for (service_id, _) in &pending {
            if let Ok(Some(record)) = self.database().get_service(*service_id)
                && let Some(pid) = record.service.pid
            {
                // 发送信号；身份核验失败记录下来，后续置 Unknown 而非 Stopped。
                if let Err(error) = ProcessSupervisor::signal_graceful(
                    pid,
                    record.service.process_identity.as_deref(),
                ) && error.code == ErrorCode::ServiceIdentityUnverified
                {
                    identity_failed.insert(*service_id);
                }
            }
        }

        // 在截止时间前等待进程退出。
        let deadline = std::time::Instant::now() + SHUTDOWN_WAIT;
        // 轮询直到超时或所有服务退出。
        while std::time::Instant::now() < deadline
            && pending
                .iter()
                .any(|(service_id, _)| self.inner.supervisor.is_running(*service_id))
        {
            std::thread::sleep(POLL_INTERVAL);
        }

        // 统计等待结束后仍未退出的服务数。
        let remaining = pending
            .iter()
            .filter(|(service_id, _)| self.inner.supervisor.is_running(*service_id))
            .count();
        if remaining > 0 {
            // 未允许强制退出时返回可重试错误。
            if !force {
                return Err(BackendError::new(
                    ErrorCode::ServiceStopFailed,
                    format!("仍有 {remaining} 个服务未停止，已保留运行状态"),
                    true,
                ));
            }
            // 允许强制时终止全部受管进程。
            self.inner.supervisor.force_stop_all();
        }

        // 把所有待停止服务统一落库为已停止并记录事件。
        let mut database = self.database();
        // 使用同一时间戳批量落库。
        let now = now_millis();
        // 逐项同事务更新状态并追加事件（NFR-009）。
        for (service_id, package_version_id) in &pending {
            // 身份核验失败的服务置 Unknown 且不视为已停止（P0-1）。
            if identity_failed.contains(service_id) {
                let _ = self.update_runtime_with_event(
                    &mut database,
                    *service_id,
                    *package_version_id,
                    ServiceStatus::Unknown,
                    None,
                    None,
                    None,
                    None,
                    now,
                    ServiceEventType::Error,
                    EventSeverity::Error,
                    "进程身份核验失败，已跳过停止信号，状态置 Unknown",
                    None,
                );
                continue;
            }
            // 运行状态置为已停止，并记录“关闭前已停止”事件。
            let _ = self.update_runtime_with_event(
                &mut database,
                *service_id,
                *package_version_id,
                ServiceStatus::Stopped,
                None,
                None,
                None,
                None,
                now,
                ServiceEventType::StateChanged,
                EventSeverity::Info,
                "Agent 关闭前已停止服务",
                None,
            );
        }
        drop(database);

        // 兜底回收任何残留句柄，确保退出前没有受管进程。
        self.inner.supervisor.force_stop_all();
        // 清空健康状态缓存。
        self.inner
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();

        // 返回本次关闭停止的服务数量。
        Ok(ShutdownOutcome {
            stopped: pending.len() as u32,
        })
    }

    /// 从指定事件游标之后分页读取事件。
    fn events_since(&self, after_sequence: u64, limit: usize) -> EventsPage {
        // 加锁数据库并读取最新事件序号。
        let database = self.database();
        // 读取当前最大序号，作为分页游标上界。
        let latest_sequence = database.latest_sequence().unwrap_or(0);
        // 查询游标之后的事件并转换为 IPC 信封。
        let events = database
            .events_since(after_sequence, limit.max(1))
            .unwrap_or_default()
            .into_iter()
            .map(|(sequence, event)| EventEnvelope {
                protocol_version: dev_kit_core::ipc::PROTOCOL_VERSION,
                sequence,
                event: event.event_type.as_str().to_owned(),
                timestamp: event.timestamp,
                payload: event_payload(&event),
            })
            .collect::<Vec<_>>();
        // 最新序号超过当前进度说明还有更多事件。
        let has_more = latest_sequence > after_sequence + events.len() as u64;
        EventsPage {
            events,
            latest_sequence,
            has_more,
        }
    }

    /// 读取单个服务的事件历史，支持按游标向前翻页。
    fn service_events(
        &self,
        service_id: Uuid,
        limit: usize,
        before_sequence: Option<u64>,
    ) -> Result<ServiceEventsPage, BackendError> {
        // 加锁数据库以校验服务并查询事件。
        let database = self.database();
        // 服务必须存在才可查询其事件。
        if database
            .get_service(service_id)
            .map_err(db_error)?
            .is_none()
        {
            return Err(BackendError::new(
                ErrorCode::ServiceNotFound,
                "服务不存在",
                false,
            ));
        }
        // 查询事件行并转换为 IPC 信封；多取一条用于精确判断 has_more（P1-3）。
        let mut rows = database
            .service_events(service_id, limit.max(1) + 1, before_sequence)
            .map_err(db_error)?;
        // 超出页容量说明还有更早的历史。
        let has_more = rows.len() > limit.max(1);
        // 截回页容量，只返回本页数据。
        rows.truncate(limit.max(1));
        // 组装服务事件分页结果。
        Ok(ServiceEventsPage {
            events: rows
                .into_iter()
                .map(|(sequence, event)| EventEnvelope {
                    protocol_version: dev_kit_core::ipc::PROTOCOL_VERSION,
                    sequence,
                    event: event.event_type.as_str().to_owned(),
                    timestamp: event.timestamp,
                    payload: event_payload(&event),
                })
                .collect(),
            has_more,
        })
    }

    /// 读取服务输出日志的尾部内容。
    fn output(
        &self,
        service_id: Uuid,
        stream: OutputStream,
        tail_lines: usize,
    ) -> Result<Vec<OutputChunk>, BackendError> {
        // 服务必须存在，未知服务返回 NOT_FOUND（P1-3，契约 §3.15）。
        let database = self.database();
        if database
            .get_service(service_id)
            .map_err(db_error)?
            .is_none()
        {
            return Err(BackendError::new(
                ErrorCode::ServiceNotFound,
                "服务不存在",
                false,
            ));
        }
        // 释放锁后再读文件，避免文件 IO 持有数据库锁。
        drop(database);
        // 计算 stdout/stderr 日志路径。
        let (stdout_path, stderr_path) = self.output_paths(&service_id);
        // 按请求的流类型收集输出块。
        let mut chunks = Vec::new();
        // 需要标准输出时读取其尾部。
        if matches!(stream, OutputStream::Stdout | OutputStream::Both) {
            chunks.push(read_tail("stdout", &stdout_path, tail_lines)?);
        }
        // 需要标准错误时读取其尾部。
        if matches!(stream, OutputStream::Stderr | OutputStream::Both) {
            chunks.push(read_tail("stderr", &stderr_path, tail_lines)?);
        }
        Ok(chunks)
    }

    /// 按 id 查询操作记录视图。
    fn operation(&self, operation_id: Uuid) -> Option<OperationView> {
        // 读取操作记录，缺失时返回 None。
        let database = self.database();
        // 查询指定 id 的操作记录。
        let record = database.get_operation(operation_id).ok().flatten()?;
        // 组装操作视图。
        Some(OperationView {
            id: record.id,
            operation_type: record.operation_type.as_str().to_owned(),
            status: record.status,
            service_id: record.service_id,
            started_at: record.started_at,
            finished_at: record.finished_at,
            error_code: record.error_code,
            error_message: record.error_message,
        })
    }
}

/// 校验一次观测态迁移是否合法（P1-2，契约 §6）。
///
/// 从库中读取当前观测态并调用状态机；非法迁移返回
/// `SERVICE.INVALID_STATE_TRANSITION`。记录缺失时不拦截（由后续写入报错）。
fn ensure_transition(
    database: &Database,
    service_id: Uuid,
    to: ServiceStatus,
) -> Result<(), BackendError> {
    // 读取当前观测态。
    let current = database
        .get_service(service_id)
        .ok()
        .flatten()
        .map(|record| record.service.observed_state);
    // 有当前状态时按状态机校验，非法迁移拒绝。
    if let Some(from) = current
        && !crate::state_machine::can_transition(from, to)
    {
        return Err(BackendError::new(
            ErrorCode::ServiceInvalidStateTransition,
            format!("非法状态迁移：{from:?} → {to:?}"),
            false,
        ));
    }
    Ok(())
}

/// 按 id 查找服务详情，不存在时返回未找到错误。
fn find_details(database: &Database, service_id: Uuid) -> Result<ServiceDetails, BackendError> {
    // 遍历全部详情并按 id 匹配。
    database
        .list_service_details()
        .map_err(db_error)?
        .into_iter()
        .find(|details| details.record.service.id == service_id)
        .ok_or_else(|| BackendError::new(ErrorCode::ServiceNotFound, "服务不存在", false))
}

/// Agent 重启后对 DB 残留 pid 逐条核验（P0-1/NFR-004）。
///
/// 核验失败（含无身份记录）置 Unknown 并写错误事件，不发任何信号；
/// 核验通过的保持原状态，后续信号操作仍会在发送前再次核验。
fn verify_residual_processes(database: &mut Database, root: &Path) {
    // 读取全部服务详情；失败时跳过核验，不阻断启动。
    let Ok(services) = database.list_service_details() else {
        return;
    };
    // 统计核验失败条数，用于事后日志。
    let mut rejected = 0u64;
    for details in services {
        let service = &details.record.service;
        // 仅核验仍带 pid 且并非已停止的残留记录。
        let Some(pid) = service.pid else {
            continue;
        };
        // 已停止的记录不属残留进程，跳过。
        if service.observed_state == ServiceStatus::Stopped {
            continue;
        }
        // 身份核验通过则保持原状态。
        if verify_identity(pid, service.process_identity.as_deref()).is_ok() {
            continue;
        }
        // 核验失败：置 Unknown 并写错误事件（NFR-009），不发信号。
        let now = now_millis();
        let event = ServiceEvent {
            id: Uuid::new_v4(),
            service_id: service.id,
            package_version_id: service.package_version_id,
            event_type: ServiceEventType::Error,
            severity: EventSeverity::Error,
            timestamp: now,
            message: format!("残留进程（pid {pid}）身份核验失败，已置 Unknown，不发送信号"),
            exit_code: None,
            details: Some(serde_json::json!({ "pid": pid })),
        };
        let _ = database.update_service_runtime_with_event(
            service.id,
            ServiceStatus::Unknown,
            service.pid,
            service.process_started_at,
            service.process_identity.clone(),
            service.last_exit_code,
            now,
            Some(&event),
        );
        rejected += 1;
    }
    // 有失败时写应用日志，便于事后追溯。
    if rejected > 0 {
        let _ = dev_kit_core::logging::append_application_log(
            root.join("logs/application"),
            "WARN",
            &format!("启动核验：{rejected} 个残留进程身份核验失败，已置 Unknown"),
        );
    }
}

/// 首次启动时登记默认本地仓库。
fn ensure_default_repository(database: &mut Database, root: &Path) -> Result<(), DatabaseError> {
    // 已有仓库时无需重复登记。
    if !database.list_repositories()?.is_empty() {
        return Ok(());
    }
    // 创建默认仓库目录。
    std::fs::create_dir_all(root.join("repositories")).map_err(|error| {
        DatabaseError::new(
            ErrorCode::StorageOpenFailed,
            format!("创建默认仓库目录失败：{error}"),
        )
    })?;
    // 写入默认仓库记录并返回结果。
    database.upsert_repository(&Repository {
        id: Uuid::new_v4(),
        name: "本地仓库".to_owned(),
        location: "repositories".to_owned(),
        enabled: true,
        scan_state: RepositoryScanState::Complete,
        last_scan_at: None,
        last_scan_result: None,
        package_count: 0,
        created_at: now_millis(),
    })
}

/// 把仓库记录转换为对外视图。
fn repository_view(repository: Repository) -> RepositoryView {
    RepositoryView {
        id: repository.id,
        name: repository.name,
        location: repository.location,
        enabled: repository.enabled,
        scan_state: repository.scan_state,
        last_scan_at: repository.last_scan_at,
        package_count: repository.package_count,
        last_scan_result: repository.last_scan_result,
    }
}

/// 扫描后为缺少服务记录的服务包补登记，使 Services 页能展示仓库中的服务。
///
/// 每个服务包登记一条记录，指向当前最高版本的已安装版本；已存在的包不重复登记。
fn register_scanned_services(database: &mut Database) -> Result<(), BackendError> {
    // 读取包、版本与已有服务记录，用于去重判断。
    let packages = database.list_packages().map_err(db_error)?;
    // 读取全部包版本。
    let versions = database.list_package_versions().map_err(db_error)?;
    // 读取已有服务详情，避免重复登记。
    let existing = database.list_service_details().map_err(db_error)?;
    // 统一使用同一登记时间。
    let now = now_millis();

    // 只处理服务类包。
    for package in packages
        .iter()
        .filter(|package| package.category == PackageCategory::Service)
    {
        // 已存在服务记录的包跳过。
        if existing
            .iter()
            .any(|details| details.package_id == package.package_id)
        {
            continue;
        }
        // 选取该包已安装版本中版本号最高者。
        let Some(version) = versions
            .iter()
            .filter(|version| {
                version.package_id == package.package_id
                    && version.status == PackageVersionStatus::Installed
            })
            .max_by(|left, right| compare_versions(&left.version, &right.version))
        else {
            continue;
        };
        // 补登记一条默认停止状态的服务记录。
        database
            .upsert_service(&ServiceRecord {
                service: Service {
                    id: Uuid::new_v4(),
                    package_version_id: version.id,
                    desired_state: DesiredState::Stopped,
                    observed_state: ServiceStatus::Stopped,
                    pid: None,
                    process_started_at: None,
                    process_identity: None,
                    last_exit_code: None,
                    updated_at: now,
                },
                manifest_port: None,
                health: None,
            })
            .map_err(db_error)?;
    }
    Ok(())
}

/// 按类别组装包视图，并按展示名排序。
fn package_views(
    database: &Database,
    category: Option<PackageCategory>,
) -> Result<Vec<PackageView>, BackendError> {
    // 读取全部包与版本记录。
    let packages = database.list_packages().map_err(db_error)?;
    // 读取全部版本，供按包分组。
    let versions = database.list_package_versions().map_err(db_error)?;
    // 结果视图容器。
    let mut views = Vec::new();

    // 逐个包组装视图。
    for package in packages {
        // 指定类别时跳过不匹配的包。
        if category.is_some_and(|expected| expected != package.category) {
            continue;
        }
        // 收集该包的全部版本视图。
        let mut items: Vec<PackageVersionView> = versions
            .iter()
            .filter(|version| version.package_id == package.package_id)
            .map(|version| PackageVersionView {
                id: version.id,
                version: version.version.clone(),
                platform: version.platform.clone(),
                architecture: version.architecture.clone(),
                status: version.status,
                install_path: version.install_path.clone(),
            })
            .collect();
        // 按版本号升序排序。
        items.sort_by(|left, right| compare_versions(&left.version, &right.version));

        // 取已安装版本中的最高者作为当前版本。
        let current = items
            .iter()
            .filter(|version| version.status == PackageVersionStatus::Installed)
            .max_by(|left, right| compare_versions(&left.version, &right.version));

        // 推入包视图。
        views.push(PackageView {
            package_id: package.package_id,
            display_name: package.display_name,
            category: package.category,
            current_version_id: current.map(|version| version.id),
            current_version: current.map(|version| version.version.clone()),
            versions: items,
        });
    }

    // 结果按展示名与包 id 稳定排序。
    views.sort_by(|left, right| {
        left.display_name
            .cmp(&right.display_name)
            .then_with(|| left.package_id.cmp(&right.package_id))
    });
    // 返回排序后的包视图列表。
    Ok(views)
}

/// 比较版本号：逐段数值比较，段数多者更大。
fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    // 拆分为可比较的版本段。
    let left_parts = version_parts(left);
    // 拆分右侧版本号。
    let right_parts = version_parts(right);
    // 逐段比较，遇到差异立即返回。
    for (left, right) in left_parts.iter().zip(right_parts.iter()) {
        let ordering = match (left.parse::<u64>(), right.parse::<u64>()) {
            // 双方均为数字时按数值比较。
            (Ok(left), Ok(right)) => left.cmp(&right),
            // 否则按字符串比较。
            _ => left.cmp(right),
        };
        // 段内存在差异时即得出结果。
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    // 前缀相同，段数多者更大。
    left_parts.len().cmp(&right_parts.len())
}

/// 按非字母数字字符切分版本号，过滤空段。
fn version_parts(value: &str) -> Vec<&str> {
    value
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect()
}

// 把数据库错误转换为后端错误。
fn db_error(error: DatabaseError) -> BackendError {
    BackendError::new(error.code, error.message, false)
}

/// 在系统文件管理器/默认程序中打开路径（不阻塞、不等待返回）。
fn open_path(target: &Path) -> Result<(), BackendError> {
    // Windows 使用 explorer 打开，并隐藏控制台窗口。
    #[cfg(windows)]
    // 构建 Windows 资源管理器命令。
    let mut command = {
        use std::os::windows::process::CommandExt;
        // 创建 explorer 命令对象。
        let mut command = std::process::Command::new("explorer.exe");
        // 0x0800_0000 对应 CREATE_NO_WINDOW，避免弹出黑框。
        command.creation_flags(0x0800_0000);
        command
    };
    // macOS 使用 open 命令打开。
    #[cfg(target_os = "macos")]
    // 构建 macOS open 命令。
    let mut command = {
        // 创建 open 命令对象。
        let mut command = std::process::Command::new("open");
        command
    };
    // 其他 Unix 桌面使用 xdg-open。
    #[cfg(all(unix, not(target_os = "macos")))]
    // 构建 Unix 桌面打开命令。
    let mut command = {
        // 创建 xdg-open 命令对象。
        let mut command = std::process::Command::new("xdg-open");
        command
    };

    // 以子进程方式打开目标，不等待其退出。
    command
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            // 启动失败时转为仓库访问错误。
            BackendError::new(
                ErrorCode::RepositoryAccessDenied,
                format!("无法打开 {}：{error}", target.display()),
                false,
            )
        })
}

/// 读取当前用户环境变量（键统一小写，Windows 注册表键名大小写不固定）。
#[cfg(windows)]
fn user_environment() -> HashMap<String, String> {
    // 通过 PowerShell 读取用户环境变量并输出 JSON。
    let Ok(output) = run_powershell(
        "[Environment]::GetEnvironmentVariables('User') | ConvertTo-Json -Compress -Depth 3",
    ) else {
        return HashMap::new();
    };
    // 解析 JSON 对象，失败时退化为空表。
    let parsed: HashMap<String, serde_json::Value> =
        serde_json::from_str(output.trim()).unwrap_or_default();
    // 只保留字符串值，并把键统一转为小写。
    parsed
        .into_iter()
        .filter_map(|(name, value)| {
            value
                .as_str()
                .map(|value| (name.to_ascii_lowercase(), value.to_owned()))
        })
        .collect()
}

// 非 Windows 平台不提供用户环境变量读取，返回空表。
#[cfg(not(windows))]
fn user_environment() -> HashMap<String, String> {
    HashMap::new()
}

// 判断某项环境变量是否已按期望值写入用户环境。
fn is_applied(user: &HashMap<String, String>, name: &str, value: &str) -> bool {
    // PATH 需要按分号拆分后逐项匹配。
    if name.eq_ignore_ascii_case("PATH") {
        return user.get("path").is_some_and(|current| {
            current
                .split(';')
                .any(|part| part.trim().eq_ignore_ascii_case(value))
        });
    }
    // 其他变量按键名小写查找并忽略大小写比较值。
    user.get(&name.to_ascii_lowercase())
        .is_some_and(|current| current.eq_ignore_ascii_case(value))
}

/// 校验环境变量名称白名单：`[A-Za-z_][A-Za-z0-9_]*`（契约 §3.28）。
fn validate_env_name(name: &str) -> Result<(), BackendError> {
    // 空名直接拒绝。
    if name.is_empty() {
        return Err(BackendError::new(
            ErrorCode::EnvironmentVariableNameInvalid,
            "环境变量名称为空",
            false,
        ));
    }
    // 取首字符与其余字符分别校验。
    let mut chars = name.chars();
    // 首字符必须是字母或下划线。
    let first = chars.next().expect("name is non-empty");
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(BackendError::new(
            ErrorCode::EnvironmentVariableNameInvalid,
            format!("环境变量名称非法：{name}（须匹配 [A-Za-z_][A-Za-z0-9_]*）"),
            false,
        ));
    }
    // 其余字符必须是字母、数字或下划线。
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        return Err(BackendError::new(
            ErrorCode::EnvironmentVariableNameInvalid,
            format!("环境变量名称非法：{name}（须匹配 [A-Za-z_][A-Za-z0-9_]*）"),
            false,
        ));
    }
    Ok(())
}

/// 校验项目环境路径（P1-14）：相对路径须 `sdk/` 或 `services/` 前缀且不含 `..`；绝对路径放行。
fn validate_project_path(value: &str) -> Result<(), BackendError> {
    // 去除两端空白。
    let value = value.trim();
    // 空值跳过（调用方已过滤）。
    if value.is_empty() {
        return Ok(());
    }
    // 含 `..` 一律拒绝，防越界。
    if value.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(BackendError::new(
            ErrorCode::EnvironmentPathOwnershipConflict,
            format!("项目路径不允许包含 .. ：{value}"),
            false,
        ));
    }
    // 绝对路径（含盘符或以 / 开头）放行，由用户自行负责。
    if value.starts_with('/') || value.contains(':') {
        return Ok(());
    }
    // 相对路径必须落在 sdk/ 或 services/ 下（契约 §3.30）。
    let normalized = value.replace('\\', "/");
    if normalized.starts_with("sdk/") || normalized.starts_with("services/") {
        return Ok(());
    }
    // 其他相对前缀拒绝。
    Err(BackendError::new(
        ErrorCode::EnvironmentPathOwnershipConflict,
        format!("项目相对路径必须以 sdk/ 或 services/ 开头：{value}"),
        false,
    ))
}

/// 判断条目是否为 DevKit 托管：登记命中，或 DevKit_ROOT / %DevKit_ROOT% 前缀 PATH。
fn is_managed_entry(name: &str, value: &str, managed: &ManagedEnvFile) -> bool {
    // DevKit_ROOT 恒为托管。
    if name.eq_ignore_ascii_case("DevKit_ROOT") {
        return true;
    }
    // PATH 条目：按值判定——%DevKit_ROOT% 前缀段，或登记中的精确 (名, 值)。
    if name.eq_ignore_ascii_case("PATH") {
        // %DevKit_ROOT% 前缀视为托管。
        if value
            .trim_start_matches('%')
            .to_ascii_uppercase()
            .starts_with("DEVKIT_ROOT%")
        {
            return true;
        }
        // 登记中精确匹配 PATH 的 (名, 值)。
        return managed
            .entries
            .iter()
            .any(|record| record.name.eq_ignore_ascii_case("PATH") && record.value == value);
    }
    // 普通变量：登记中有同名记录即视为托管（按名判定）。
    managed
        .entries
        .iter()
        .any(|record| record.name.eq_ignore_ascii_case(name))
}

/// 写入用户环境变量：PATH 追加并去重，其余直接覆盖；写入前备份当前用户环境。
#[cfg(windows)]
fn write_user_environment(entries: &[(String, String)], root: &Path) -> Result<(), BackendError> {
    // 普通写入不删除旧变量，也不重建 PATH。
    write_user_environment_impl(entries, &[], false, root)
}

/// 项目切换写入：先删除旧项目变量，并重建 DevKit 管理的 PATH 条目。
#[cfg(windows)]
fn write_user_environment_project(
    entries: &[(String, String)],
    removals: &[String],
    root: &Path,
) -> Result<(), BackendError> {
    // 项目切换需要删除旧变量并重建 PATH。
    write_user_environment_impl(entries, removals, true, root)
}

// 用户环境变量写入的公共实现。
#[cfg(windows)]
fn write_user_environment_impl(
    entries: &[(String, String)],
    removals: &[String],
    rebuild_path: bool,
    root: &Path,
) -> Result<(), BackendError> {
    // 备份目录位于应用日志目录下。
    let directory = root.join("logs/application");
    std::fs::create_dir_all(&directory).map_err(|error| {
        BackendError::new(
            ErrorCode::EnvironmentBackupFailed,
            format!("无法创建环境变量备份目录：{error}"),
            false,
        )
    })?;
    // 仅备份本次触碰的托管条目（C4）：写入与删除涉及的名称 + PATH 的 %DevKit_ROOT% 段。
    let backup_entries = collect_managed_backup(entries, removals, rebuild_path);
    // 序列化备份内容；失败视为备份失败。
    let backup_json = serde_json::to_string(&backup_entries).map_err(|error| {
        BackendError::new(
            ErrorCode::EnvironmentBackupFailed,
            format!("无法序列化环境变量备份：{error}"),
            false,
        )
    })?;
    // 最新备份路径与时间戳副本路径（份数不限，C4）。
    let backup_path = directory.join("user-env-backup.json");
    let stamp = now_millis();
    let stamped_path = directory.join(format!("user-env-backup-{stamp}.json"));

    // 构造 PowerShell 脚本：写两份备份（收紧 ACL）后，再打开用户环境注册表键。
    let mut script = String::from("$ErrorActionPreference='Stop'\n");
    // 写入最新备份与时间戳副本，并对两份都收紧 ACL（仅当前用户 FullControl）。
    // ACL 收紧用 icacls：Set-Acl 写入受保护描述符在部分策略下需要 SeSecurityPrivilege，
    // 且对已保护文件不可重复执行；icacls /inheritance:r /grant:r 可重复且无需特权（2026-12-03 验收缺陷修复）。
    for path in [&backup_path, &stamped_path] {
        script.push_str(&format!(
            "[IO.File]::WriteAllText('{}','{}',[System.Text.UTF8Encoding]::new($false))\n\
             $u=[System.Security.Principal.WindowsIdentity]::GetCurrent().Name\n\
             & icacls.exe '{}' /inheritance:r /grant:r \"${{u}}:(F)\" | Out-Null\n\
             if($LASTEXITCODE -ne 0){{throw \"icacls exit $LASTEXITCODE\"}}\n",
            powershell_escape(&path.to_string_lossy()),
            powershell_escape(&backup_json),
            powershell_escape(&path.to_string_lossy()),
        ));
    }
    // 打开用户环境注册表键。
    script.push_str(
        "$key=[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment',$true)\n\
         if($null -eq $key){{$key=[Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')}}\n",
    );
    // 逐个删除需要清理的旧变量。
    for name in removals {
        script.push_str(&format!(
            "if($null -ne $key.GetValue('{}',$null)){{$key.DeleteValue('{}',$false)}}\n",
            powershell_escape(name),
            powershell_escape(name)
        ));
    }
    // 写入除 PATH 外的普通变量。
    for (name, value) in entries
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("PATH"))
    {
        // 含 %VAR% 的值必须以可展开类型写入，否则新终端不会展开。
        let kind = if value.contains('%') {
            "ExpandString"
        } else {
            "String"
        };
        script.push_str(&format!(
            "$key.SetValue('{}','{}','{}')\n",
            powershell_escape(name),
            powershell_escape(value),
            kind
        ));
    }
    // 收集需要追加的 PATH 条目。
    let paths: Vec<&String> = entries
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value)
        .collect();
    // 有 PATH 条目或需要重建时才改写 PATH。
    if !paths.is_empty() || rebuild_path {
        // 读取现有 PATH 并按分号拆分为数组。
        script.push_str(
            "$p=[string]$key.GetValue('PATH','',[Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)\n\
             $parts=$p.Split(';',[StringSplitOptions]::RemoveEmptyEntries)\n",
        );
        // 项目切换时先剔除 DevKit 管理的旧 PATH 项。
        if rebuild_path {
            script.push_str("$parts=$parts | Where-Object { $_ -notlike '%DevKit_ROOT%*' }\n");
        }
        // 追加去重后的 PATH 条目。
        for path in paths {
            script.push_str(&format!(
                "if(-not ($parts | Where-Object {{ $_ -ieq '{}' }})) {{ $parts += '{}' }}\n",
                powershell_escape(path),
                powershell_escape(path)
            ));
        }
        // 以可展开类型写回 PATH。
        script.push_str("$key.SetValue('PATH',($parts -join ';'),'ExpandString')\n");
    }
    // 关闭注册表键并执行脚本。
    script.push_str("$key.Close()\n");
    // 执行脚本，失败时转为环境写入错误。
    run_powershell(&script)
        .map(|_| ())
        .map_err(|message| BackendError::new(ErrorCode::EnvironmentApplyFailed, message, false))
}

/// 收集本次触碰的托管条目备份（C4）：仅保留将被覆盖/删除的托管项。
#[cfg(windows)]
fn collect_managed_backup(
    entries: &[(String, String)],
    removals: &[String],
    rebuild_path: bool,
) -> Vec<ManagedEnvRecord> {
    // 读取当前用户环境，用于记录覆盖前的旧值。
    let user = user_environment();
    // 备份条目列表。
    let mut backup: Vec<ManagedEnvRecord> = Vec::new();
    // 写入条目：记录同名旧值（若有）。
    for (name, value) in entries {
        // PATH 的备份记录 %DevKit_ROOT% 段；其他记录同名旧值。
        if name.eq_ignore_ascii_case("PATH") {
            // 仅记录本次写入的 %DevKit_ROOT% 段。
            if value.contains("DevKit_ROOT") {
                backup.push(ManagedEnvRecord {
                    name: name.clone(),
                    value: value.clone(),
                    written_at: now_millis(),
                });
            }
            continue;
        }
        // 普通变量：把覆盖前的旧值写入备份（若存在）。
        if let Some(previous) = user.get(&name.to_ascii_lowercase()) {
            backup.push(ManagedEnvRecord {
                name: name.clone(),
                value: previous.clone(),
                written_at: now_millis(),
            });
        }
    }
    // 删除条目：记录当前值。
    for name in removals {
        // PATH 不按名删除，跳过。
        if name.eq_ignore_ascii_case("PATH") {
            continue;
        }
        // 记录被删除变量的当前值。
        if let Some(previous) = user.get(&name.to_ascii_lowercase()) {
            backup.push(ManagedEnvRecord {
                name: name.clone(),
                value: previous.clone(),
                written_at: now_millis(),
            });
        }
    }
    // 重建 PATH 时，备份现有的 %DevKit_ROOT% 段。
    if rebuild_path && let Some(path) = user.get("path") {
        // 按分号拆分并筛选 %DevKit_ROOT% 段。
        for part in path.split(';') {
            let part = part.trim();
            if part.to_ascii_uppercase().starts_with("%DEVKIT_ROOT%") {
                backup.push(ManagedEnvRecord {
                    name: "PATH".to_owned(),
                    value: part.to_owned(),
                    written_at: now_millis(),
                });
            }
        }
    }
    backup
}

/// 移除单条用户环境变量：普通变量直接删除，PATH 只删除完全匹配的目录项。
#[cfg(windows)]
fn remove_user_environment_entry(name: &str, value: &str, root: &Path) -> Result<(), BackendError> {
    // 备份目录位于应用日志目录下。
    let directory = root.join("logs/application");
    std::fs::create_dir_all(&directory).map_err(|error| {
        BackendError::new(
            ErrorCode::EnvironmentBackupFailed,
            format!("无法创建环境变量备份目录：{error}"),
            false,
        )
    })?;
    // 仅备份本次触碰的托管条目（C4）。
    let user = user_environment();
    let mut backup: Vec<ManagedEnvRecord> = Vec::new();
    // 记录被删除项的当前值。
    if name.eq_ignore_ascii_case("PATH") {
        // PATH 按值记录。
        backup.push(ManagedEnvRecord {
            name: name.to_owned(),
            value: value.to_owned(),
            written_at: now_millis(),
        });
    } else if let Some(previous) = user.get(&name.to_ascii_lowercase()) {
        // 普通变量记录当前值。
        backup.push(ManagedEnvRecord {
            name: name.to_owned(),
            value: previous.clone(),
            written_at: now_millis(),
        });
    }
    // 序列化备份内容。
    let backup_json = serde_json::to_string(&backup).map_err(|error| {
        BackendError::new(
            ErrorCode::EnvironmentBackupFailed,
            format!("无法序列化环境变量备份：{error}"),
            false,
        )
    })?;
    // 最新备份与时间戳副本（份数不限，C4）。
    let backup_path = directory.join("user-env-backup.json");
    let stamp = now_millis();
    let stamped_path = directory.join(format!("user-env-backup-{stamp}.json"));
    // 脚本先写备份并收紧 ACL，再打开注册表键；键不存在说明无需移除。
    // ACL 收紧用 icacls（可重复、无需 SeSecurityPrivilege，2026-12-03 验收缺陷修复）。
    let mut script = String::from("$ErrorActionPreference='Stop'\n");
    for path in [&backup_path, &stamped_path] {
        script.push_str(&format!(
            "[IO.File]::WriteAllText('{}','{}',[System.Text.UTF8Encoding]::new($false))\n\
             $u=[System.Security.Principal.WindowsIdentity]::GetCurrent().Name\n\
             & icacls.exe '{}' /inheritance:r /grant:r \"${{u}}:(F)\" | Out-Null\n\
             if($LASTEXITCODE -ne 0){{throw \"icacls exit $LASTEXITCODE\"}}\n",
            powershell_escape(&path.to_string_lossy()),
            powershell_escape(&backup_json),
            powershell_escape(&path.to_string_lossy()),
        ));
    }
    script.push_str(
        "$key=[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment',$true)\n\
         if($null -eq $key){{exit 0}}\n",
    );
    // PATH 需要按分号拆分后删除完全匹配的条目。
    if name.eq_ignore_ascii_case("PATH") {
        script.push_str(&format!(
            "$p=[string]$key.GetValue('PATH','',[Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)\n\
             $parts=$p.Split(';',[StringSplitOptions]::RemoveEmptyEntries) | Where-Object {{ $_.Trim() -ne '{}' }}\n\
             $key.SetValue('PATH',($parts -join ';'),'ExpandString')\n",
            powershell_escape(value)
        ));
    } else {
        // 普通变量按键名删除，避免误删同前缀的其他变量。
        script.push_str(&format!(
            "if($null -ne $key.GetValue('{}',$null)){{$key.DeleteValue('{}',$false)}}\n",
            powershell_escape(name),
            powershell_escape(name)
        ));
    }
    // 关闭注册表键并执行脚本。
    script.push_str("$key.Close()\n");
    // 执行脚本，失败时转为环境写入错误。
    run_powershell(&script)
        .map(|_| ())
        .map_err(|message| BackendError::new(ErrorCode::EnvironmentApplyFailed, message, false))
}

// 非 Windows 平台不支持写入用户环境变量。
#[cfg(not(windows))]
fn write_user_environment(_entries: &[(String, String)], _root: &Path) -> Result<(), BackendError> {
    // 直接返回不支持的错误。
    Err(BackendError::new(
        ErrorCode::EnvironmentScopeUnsupported,
        "当前平台不支持写入用户环境变量",
        false,
    ))
}

// 非 Windows 平台不支持项目环境写入。
#[cfg(not(windows))]
fn write_user_environment_project(
    _entries: &[(String, String)],
    _removals: &[String],
    _root: &Path,
) -> Result<(), BackendError> {
    // 直接返回不支持的错误。
    Err(BackendError::new(
        ErrorCode::EnvironmentScopeUnsupported,
        "当前平台不支持写入用户环境变量",
        false,
    ))
}

// 非 Windows 平台不支持移除用户环境变量。
#[cfg(not(windows))]
fn remove_user_environment_entry(
    _name: &str,
    _value: &str,
    _root: &Path,
) -> Result<(), BackendError> {
    // 直接返回不支持的错误。
    Err(BackendError::new(
        ErrorCode::EnvironmentScopeUnsupported,
        "当前平台不支持写入用户环境变量",
        false,
    ))
}

// 非 Windows 平台不支持环境变量回滚。
#[cfg(not(windows))]
fn restore_user_environment(
    _records: &[ManagedEnvRecord],
    _root: &Path,
) -> Result<(), BackendError> {
    // 直接返回不支持的错误。
    Err(BackendError::new(
        ErrorCode::EnvironmentScopeUnsupported,
        "当前平台不支持环境变量回滚",
        false,
    ))
}

/// 从备份记录恢复用户环境：PATH 记录按段追加去重，其余按名恢复旧值；
/// 恢复前把当前值写入新的最新/时间戳备份，使回滚本身可撤销（P1-3）。
#[cfg(windows)]
fn restore_user_environment(records: &[ManagedEnvRecord], root: &Path) -> Result<(), BackendError> {
    // 备份目录位于应用日志目录下。
    let directory = root.join("logs/application");
    std::fs::create_dir_all(&directory).map_err(|error| {
        BackendError::new(
            ErrorCode::EnvironmentBackupFailed,
            format!("无法创建环境变量备份目录：{error}"),
            false,
        )
    })?;
    // 恢复前备份当前值：仅涉及本次触碰的名称（C4）。
    let user = user_environment();
    let mut current: Vec<ManagedEnvRecord> = Vec::new();
    for record in records {
        // PATH 记录备份当前的 %DevKit_ROOT% 段。
        if record.name.eq_ignore_ascii_case("PATH") {
            if let Some(path) = user.get("path") {
                for part in path.split(';') {
                    let part = part.trim();
                    if part.to_ascii_uppercase().starts_with("%DEVKIT_ROOT%") {
                        current.push(ManagedEnvRecord {
                            name: "PATH".to_owned(),
                            value: part.to_owned(),
                            written_at: now_millis(),
                        });
                    }
                }
            }
            continue;
        }
        // 普通变量记录覆盖前的旧值（若存在）。
        if let Some(previous) = user.get(&record.name.to_ascii_lowercase()) {
            current.push(ManagedEnvRecord {
                name: record.name.clone(),
                value: previous.clone(),
                written_at: now_millis(),
            });
        }
    }
    // 序列化备份内容；失败视为备份失败。
    let backup_json = serde_json::to_string(&current).map_err(|error| {
        BackendError::new(
            ErrorCode::EnvironmentBackupFailed,
            format!("无法序列化环境变量备份：{error}"),
            false,
        )
    })?;
    // 最新备份路径与时间戳副本路径（份数不限，C4）。
    let backup_path = directory.join("user-env-backup.json");
    let stamp = now_millis();
    let stamped_path = directory.join(format!("user-env-backup-{stamp}.json"));
    // 构造 PowerShell 脚本：先写两份备份（收紧 ACL），再恢复条目。
    let mut script = String::from("$ErrorActionPreference='Stop'\n");
    for path in [&backup_path, &stamped_path] {
        script.push_str(&format!(
            "[IO.File]::WriteAllText('{}','{}',[System.Text.UTF8Encoding]::new($false))\n\
             $u=[System.Security.Principal.WindowsIdentity]::GetCurrent().Name\n\
             & icacls.exe '{}' /inheritance:r /grant:r \"${{u}}:(F)\" | Out-Null\n\
             if($LASTEXITCODE -ne 0){{throw \"icacls exit $LASTEXITCODE\"}}\n",
            powershell_escape(&path.to_string_lossy()),
            powershell_escape(&backup_json),
            powershell_escape(&path.to_string_lossy()),
        ));
    }
    // 打开用户环境注册表键。
    script.push_str(
        "$key=[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment',$true)\n\
         if($null -eq $key){{$key=[Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')}}\n",
    );
    // PATH 记录按段追加并去重。
    let path_parts: Vec<&str> = records
        .iter()
        .filter(|record| record.name.eq_ignore_ascii_case("PATH"))
        .map(|record| record.value.as_str())
        .collect();
    if !path_parts.is_empty() {
        // 读取现有 PATH 并按分号拆分。
        script.push_str(
            "$p=[string]$key.GetValue('PATH','',[Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)\n\
             $parts=$p.Split(';',[StringSplitOptions]::RemoveEmptyEntries)\n",
        );
        // 逐段追加，已存在的段跳过。
        for part in path_parts {
            script.push_str(&format!(
                "if(-not ($parts | Where-Object {{ $_ -ieq '{}' }})) {{ $parts += '{}' }}\n",
                powershell_escape(part),
                powershell_escape(part)
            ));
        }
        // 以可展开类型写回 PATH。
        script.push_str("$key.SetValue('PATH',($parts -join ';'),'ExpandString')\n");
    }
    // 普通变量按名恢复旧值。
    for record in records
        .iter()
        .filter(|record| !record.name.eq_ignore_ascii_case("PATH"))
    {
        // 含 %VAR% 的值必须以可展开类型写入。
        let kind = if record.value.contains('%') {
            "ExpandString"
        } else {
            "String"
        };
        script.push_str(&format!(
            "$key.SetValue('{}','{}','{}')\n",
            powershell_escape(&record.name),
            powershell_escape(&record.value),
            kind
        ));
    }
    // 关闭注册表键并执行脚本。
    script.push_str("$key.Close()\n");
    // 执行脚本，失败时转为回滚错误。
    run_powershell(&script)
        .map(|_| ())
        .map_err(|message| BackendError::new(ErrorCode::EnvironmentRollbackFailed, message, false))
}

// 转义 PowerShell 单引号字符串中的单引号。
#[cfg(windows)]
fn powershell_escape(value: &str) -> String {
    // 单引号需翻倍才能安全嵌入脚本。
    value.replace('\'', "''")
}

// 以无窗口方式执行 PowerShell 脚本，并带超时保护。
#[cfg(windows)]
fn run_powershell(script: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    use std::time::Instant;

    // 启动 PowerShell，脚本以 UTF-16 Base64 编码传入。
    let mut child = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encode_utf16_base64(script),
        ])
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("无法启动 PowerShell：{error}"))?;

    // 在等待进程结束的同时由独立线程持续读取管道，避免输出填满缓冲区导致死锁。
    let mut stdout_pipe = child.stdout.take();
    let stdout_reader = std::thread::spawn(move || {
        use std::io::Read;
        // 读空标准输出，失败时按空内容处理。
        let mut buffer = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read;
        // 读空标准错误，失败时按空内容处理。
        let mut buffer = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });

    // 防止 PowerShell 冷启动或杀毒扫描拖慢写入，余量放宽到 60 秒。
    let deadline = Instant::now() + Duration::from_secs(60);
    // 轮询子进程直到结束或超时。
    loop {
        match child.try_wait() {
            // 进程已结束，跳出等待。
            Ok(Some(_)) => break,
            // 超时则强杀进程并返回错误。
            Ok(None) if Instant::now() >= deadline => {
                // 强制终止挂起的 PowerShell。
                let _ = child.kill();
                // 回收子进程，避免僵尸进程。
                let _ = child.wait();
                // 管道关闭后读取线程会自然结束。
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                // 返回超时错误。
                return Err("PowerShell 执行超时".to_owned());
            }
            // 仍在运行则短暂休眠后重试。
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            // 等待本身失败时直接返回错误。
            Err(error) => {
                // 清理仍在运行的子进程，避免泄漏。
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!("等待 PowerShell 失败：{error}"));
            }
        }
    }

    // 取回退出状态与已读取的完整输出。
    let status = child
        .wait()
        .map_err(|error| format!("等待 PowerShell 失败：{error}"))?;
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    // 按退出状态决定返回标准输出还是错误信息。
    if status.success() {
        // 成功时返回标准输出。
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    } else {
        // 失败时优先返回标准错误，空时退回标准输出。
        let message = String::from_utf8_lossy(&stderr).trim().to_owned();
        if message.is_empty() {
            Err("PowerShell 执行失败且未返回错误信息".to_owned())
        } else {
            Err(message)
        }
    }
}

/// PowerShell `-EncodedCommand` 需要 UTF-16LE + Base64。
#[cfg(windows)]
fn encode_utf16_base64(script: &str) -> String {
    // Base64 标准字符表。
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    // 把脚本编码为 UTF-16LE 字节序列。
    let bytes: Vec<u8> = script
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    // 输出编码结果。
    let mut encoded = String::new();
    // 每 3 字节一组编码为 4 个 Base64 字符。
    for chunk in bytes.chunks(3) {
        // 取三个字节并组合为 24 位整数。
        let first = chunk[0] as u32;
        // 第二个字节缺失时补 0。
        let second = chunk.get(1).copied().unwrap_or(0) as u32;
        // 第三个字节缺失时补 0。
        let third = chunk.get(2).copied().unwrap_or(0) as u32;
        // 合并为 24 位以按 6 位分组。
        let combined = (first << 16) | (second << 8) | third;
        // 前两个字符始终由高 12 位决定。
        encoded.push(TABLE[((combined >> 18) & 0x3f) as usize] as char);
        // 输出第二组 6 位。
        encoded.push(TABLE[((combined >> 12) & 0x3f) as usize] as char);
        // 不足 3 字节时以 `=` 补齐。
        encoded.push(if chunk.len() > 1 {
            TABLE[((combined >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            // 输出最后 6 位；不足时补 `=`。
            TABLE[(combined & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    encoded
}

// 把服务事件序列化为 JSON payload 对象。
fn event_payload(event: &ServiceEvent) -> serde_json::Map<String, serde_json::Value> {
    // 序列化失败或结果非对象时返回空对象。
    serde_json::to_value(event)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

// 读取日志文件末尾若干行并封装为输出块。
fn read_tail(stream: &str, path: &Path, tail_lines: usize) -> Result<OutputChunk, BackendError> {
    // 读取整个日志文件内容。
    let content = std::fs::read_to_string(path).map_err(|error| {
        BackendError::new(
            ErrorCode::ServiceOutputUnavailable,
            format!("读取 {stream} 输出失败：{error}"),
            false,
        )
    })?;
    // 按行切分并计算尾部起始下标。
    let lines: Vec<&str> = content.lines().collect();
    // 只保留最后 tail_lines 行，至少保留一行。
    let start = lines.len().saturating_sub(tail_lines.max(1));
    // 组装输出块并标记是否被截断。
    Ok(OutputChunk {
        stream: stream.to_owned(),
        path: path.to_string_lossy().into_owned(),
        content: lines[start..].join("\n"),
        truncated: start > 0,
    })
}

// 把 Manifest 错误转换为后端错误。
fn manifest_error(error: manifest::ManifestError) -> BackendError {
    BackendError::new(error.code, error.message, false)
}

#[cfg(test)]
mod tests {
    // 引入被测模块内的辅助函数与常量。
    use super::*;

    // 挂起的 reload 命令应在超时后被杀除并返回 SERVICE.RELOAD_FAILED（P0-3）。
    #[test]
    fn reload_command_times_out_and_kills_child() {
        // 跨平台的长驻命令：Windows 用 ping 空转，其它平台用 sleep。
        #[cfg(windows)]
        let (program, args) = (
            "cmd",
            vec!["/C".to_owned(), "ping -n 30 127.0.0.1 > NUL".to_owned()],
        );
        #[cfg(not(windows))]
        let (program, args) = ("sleep", vec!["30".to_owned()]);

        // 记录执行起点，验证超时杀除在合理时间内返回。
        let started = std::time::Instant::now();
        // 以 1 秒超时执行长驻命令。
        let result = run_reload_command_with_timeout(
            Path::new(program),
            &args,
            Path::new("."),
            Duration::from_secs(1),
        );

        // 应返回超时失败。
        let error = result.unwrap_err();
        // 错误码应为 SERVICE.RELOAD_FAILED。
        assert_eq!(error.code, ErrorCode::ServiceReloadFailed);
        // 超时后应迅速返回（远小于子进程自身的 30 秒）。
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    // 正常结束的 reload 命令应视为成功，不区分退出码（保持既有语义）。
    #[test]
    fn reload_command_success_ignores_exit_code() {
        // 跨平台立即退出的命令：Windows 用 cmd /C exit 3，其它平台用 sh -c false。
        #[cfg(windows)]
        let (program, args) = ("cmd", vec!["/C".to_owned(), "exit 3".to_owned()]);
        #[cfg(not(windows))]
        let (program, args) = ("sh", vec!["-c".to_owned(), "false".to_owned()]);

        // 退出码非 0 也应按既有语义视作成功。
        let result = run_reload_command_with_timeout(
            Path::new(program),
            &args,
            Path::new("."),
            Duration::from_secs(5),
        );
        // 应返回成功。
        assert!(result.is_ok());
    }

    // P1-2：非法迁移被拒绝，合法迁移放行（契约 §6）。
    #[test]
    fn ensure_transition_rejects_illegal_jumps() {
        // 测试用领域对象完整引入。
        use dev_kit_core::domain::{
            Package, PackageCategory, PackageSourceType, PackageVersion, PackageVersionStatus,
        };

        // 打开内存数据库，避免临时文件。
        let mut database = Database::open_in_memory().unwrap();
        // 种入包与版本记录，满足服务表外键约束。
        let version_id = Uuid::new_v4();
        database
            .upsert_package(&Package {
                id: Uuid::new_v4(),
                source_id: None,
                package_id: "demo".to_owned(),
                display_name: "Demo".to_owned(),
                category: PackageCategory::Service,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        database
            .upsert_package_version(&PackageVersion {
                id: version_id,
                package_id: "demo".to_owned(),
                version: "1.0.0".to_owned(),
                platform: std::env::consts::OS.to_owned(),
                architecture: std::env::consts::ARCH.to_owned(),
                install_path: "repositories/services/demo/1.0.0".to_owned(),
                source_type: PackageSourceType::Local,
                source_id: None,
                manifest_path: None,
                status: PackageVersionStatus::Installed,
            })
            .unwrap();
        // 写入一条停止中的服务记录。
        let service_id = Uuid::new_v4();
        database
            .upsert_service(&ServiceRecord {
                service: Service {
                    id: service_id,
                    package_version_id: version_id,
                    desired_state: DesiredState::Stopped,
                    observed_state: ServiceStatus::Stopping,
                    pid: None,
                    process_started_at: None,
                    process_identity: None,
                    last_exit_code: None,
                    updated_at: 1,
                },
                manifest_port: None,
                health: None,
            })
            .unwrap();

        // Stopping → Running 属非法迁移（P1-2 验收），应返回 INVALID_STATE_TRANSITION。
        let error = ensure_transition(&database, service_id, ServiceStatus::Running).unwrap_err();
        assert_eq!(error.code, ErrorCode::ServiceInvalidStateTransition);
        // Stopping → Stopped 合法，应放行。
        assert!(ensure_transition(&database, service_id, ServiceStatus::Stopped).is_ok());
        // Stopping → Starting 合法（B7 宽松启动），应放行。
        assert!(ensure_transition(&database, service_id, ServiceStatus::Starting).is_ok());
    }

    // P1-7：变量名白名单 `[A-Za-z_][A-Za-z0-9_]*`（契约 §3.28）。
    #[test]
    fn validate_env_name_enforces_whitelist() {
        // 合法名应通过。
        assert!(validate_env_name("JAVA_HOME").is_ok());
        assert!(validate_env_name("_private").is_ok());
        assert!(validate_env_name("PATH").is_ok());
        assert!(validate_env_name("DevKit_ROOT").is_ok());
        assert!(validate_env_name("a1_b2").is_ok());
        // 非法名应拒绝，错误码 VARIABLE_NAME_INVALID。
        for bad in ["", "1ABC", "A-B", "A B", "A=B", "A.B", "A$B", "中文"] {
            let error = validate_env_name(bad).unwrap_err();
            assert_eq!(
                error.code,
                ErrorCode::EnvironmentVariableNameInvalid,
                "name={bad}"
            );
        }
    }

    // P1-7：托管判定——DevKit_ROOT、%DevKit_ROOT% PATH 与登记命中（B10）。
    #[test]
    fn managed_entry_detection_covers_registry_and_devkit_paths() {
        // 空登记。
        let empty = ManagedEnvFile::default();
        // DevKit_ROOT 恒托管。
        assert!(is_managed_entry("DevKit_ROOT", "x", &empty));
        // %DevKit_ROOT% 前缀 PATH 段托管。
        assert!(is_managed_entry("PATH", "%DevKit_ROOT%\\sdk\\bin", &empty));
        assert!(is_managed_entry("path", "%devkit_root%\\bin", &empty));
        // 普通变量在空登记中不托管。
        assert!(!is_managed_entry("JAVA_HOME", "x", &empty));
        // 非 %DevKit_ROOT% 的 PATH 段不托管。
        assert!(!is_managed_entry("PATH", "C:\\Windows", &empty));

        // 登记命中：普通变量按名判定。
        let mut file = ManagedEnvFile::default();
        file.entries.push(ManagedEnvRecord {
            name: "JAVA_HOME".to_owned(),
            value: "%DevKit_ROOT%\\sdk\\java".to_owned(),
            written_at: 1,
        });
        assert!(is_managed_entry(
            "JAVA_HOME",
            "%DevKit_ROOT%\\sdk\\java",
            &file
        ));
        // 值不同仍按名托管（普通变量）。
        assert!(is_managed_entry("java_home", "other-value", &file));
        // PATH 需值精确匹配登记。
        file.entries.push(ManagedEnvRecord {
            name: "PATH".to_owned(),
            value: "%DevKit_ROOT%\\custom\\bin".to_owned(),
            written_at: 1,
        });
        assert!(is_managed_entry(
            "PATH",
            "%DevKit_ROOT%\\custom\\bin",
            &file
        ));
        assert!(!is_managed_entry("PATH", "C:\\other", &file));
        // 其他变量未登记则不托管。
        assert!(!is_managed_entry("NODE_HOME", "x", &file));
    }

    // P1-14：项目路径须 sdk//services/ 前缀且拒绝 `..`。
    #[test]
    fn project_path_validation_enforces_prefix_and_rejects_traversal() {
        // 合法相对路径。
        assert!(validate_project_path("sdk/openjdk/17").is_ok());
        assert!(validate_project_path("services/nginx/1.28.0/bin").is_ok());
        // 绝对路径放行。
        assert!(validate_project_path("C:\\tools\\bin").is_ok());
        // 非法前缀拒绝。
        let error = validate_project_path("other/path").unwrap_err();
        assert_eq!(error.code, ErrorCode::EnvironmentPathOwnershipConflict);
        // `..` 越界拒绝。
        let error = validate_project_path("sdk/../etc").unwrap_err();
        assert_eq!(error.code, ErrorCode::EnvironmentPathOwnershipConflict);
    }
}
