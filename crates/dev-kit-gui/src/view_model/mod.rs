//! ViewModel：把 IPC 快照转换为界面可绑定的纯数据。
//!
//! 所属层：GUI 展示层的数据整理环节，位于 IPC 与 Slint 之间。
//! 关键约束：GUI 不持有权威状态；刷新失败时只展示断开与错误信息，不修改 Agent 数据。

// 引入哈希表用于按包汇聚版本。
use std::collections::HashMap;
use std::rc::Rc;

// 引入 IPC 方法定义与 JSON 容器。
use dev_kit_core::ipc::Method;
use serde_json::{Map, Value};
use slint::{ModelRc, VecModel};

// 引入界面行类型与 IPC 客户端及其错误类型。
use crate::ServiceRow;
use crate::ipc::{self, IpcError};

/// 单个服务的展示快照。
#[derive(Debug, Clone, Default)]
pub struct ServiceSnapshot {
    /// 服务标识。
    pub id: String,
    /// 服务展示名。
    pub name: String,
    /// 当前版本。
    pub version: String,
    /// 观测到的运行状态。
    pub state: String,
    /// 健康检查状态。
    pub health: String,
    /// 进程号文本，未运行时为占位符。
    pub pid: String,
}

/// 单条事件日志的展示快照。
#[derive(Debug, Clone, Default)]
pub struct EventSnapshot {
    /// 事件序号。
    pub sequence: i32,
    /// 事件时间文本。
    pub time: String,
    /// 事件类型。
    pub event: String,
    /// 事件说明。
    pub message: String,
}

/// 一次完整刷新的整体快照。
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// 是否成功连上 Agent。
    pub connected: bool,
    /// 顶部状态摘要。
    pub summary: String,
    /// Agent 版本。
    pub agent_version: String,
    /// Agent 数据根目录。
    pub agent_root: String,
    /// 服务总数。
    pub total: i32,
    /// 运行中数量。
    pub running: i32,
    /// 失败数量。
    pub failed: i32,
    /// 服务列表。
    pub services: Vec<ServiceSnapshot>,
    /// 最近事件列表。
    pub events: Vec<EventSnapshot>,
}

/// SDK 包快照：每 package_id 一行（P1-13）。
#[derive(Debug, Clone, Default)]
pub struct SdkVersionSnapshot {
    /// 所属包标识。
    pub package_id: String,
    /// 包展示名。
    pub name: String,
    /// 当前激活版本号文本。
    pub current_version: String,
    /// 版本列表：(版本 id, 版本号, 是否当前)。
    pub versions: Vec<(String, String, bool)>,
}

/// 服务版本条目快照。
#[derive(Debug, Clone, Default)]
pub struct ServiceVersionSnapshot {
    /// 所属服务标识。
    pub service_id: String,
    /// 服务展示名。
    pub service_name: String,
    /// 版本标识。
    pub version_id: String,
    /// 版本号文本。
    pub version: String,
    /// 是否为当前使用版本。
    pub current: bool,
}

/// 项目条目快照。
#[derive(Debug, Clone, Default)]
pub struct ProjectSnapshot {
    /// 项目标识。
    pub id: String,
    /// 项目名称。
    pub name: String,
    /// 项目说明。
    pub description: String,
    /// 环境变量条数。
    pub variable_count: u64,
    /// PATH 条目数。
    pub path_count: u64,
    /// 是否为当前激活项目。
    pub active: bool,
}

/// 目录扫描得到的整体清单快照。
#[derive(Debug, Clone, Default)]
pub struct CatalogSnapshot {
    /// SDK 版本列表。
    pub sdk_versions: Vec<SdkVersionSnapshot>,
    /// 服务版本列表。
    pub service_versions: Vec<ServiceVersionSnapshot>,
    /// 项目列表。
    pub projects: Vec<ProjectSnapshot>,
    /// 项目配置文件路径。
    pub project_config_path: String,
    /// 加载失败时的错误信息。
    pub error: Option<String>,
}

/// 环境变量视图快照。
#[derive(Debug, Clone, Default)]
pub struct EnvironmentSnapshot {
    /// 环境变量条目：名称、值、是否已写入系统。
    pub entries: Vec<(String, String, bool)>,
    /// 读取或写入失败时的错误信息。
    pub error: Option<String>,
}

// 读取当前用户环境变量的生成结果。
pub fn load_environment() -> EnvironmentSnapshot {
    // 调用 Agent 获取环境变量条目。
    match ipc::call(Method::EnvironmentList, Map::new()) {
        // 成功时解析条目并清空错误。
        Ok(value) => EnvironmentSnapshot {
            entries: parse_environment(&value),
            error: None,
        },
        // 失败时保留错误信息，条目不展示。
        Err(error) => EnvironmentSnapshot {
            entries: Vec::new(),
            error: Some(error.to_string()),
        },
    }
}

// 把环境变量写入系统，并返回写入后的结果。
pub fn apply_environment() -> EnvironmentSnapshot {
    // 请求 Agent 执行环境变量写入。
    match ipc::call(Method::EnvironmentApply, Map::new()) {
        // 成功时解析最新条目并清空错误。
        Ok(value) => EnvironmentSnapshot {
            entries: parse_environment(&value),
            error: None,
        },
        // 失败时返回错误，避免界面展示过期数据。
        Err(error) => EnvironmentSnapshot {
            entries: Vec::new(),
            error: Some(error.to_string()),
        },
    }
}

// 把单条环境变量加入当前用户环境，并返回写入后的结果。
pub fn apply_environment_entry(name: &str, value: &str) -> EnvironmentSnapshot {
    // 请求 Agent 写入指定条目。
    match ipc::call(
        Method::EnvironmentApplyEntry,
        Map::from_iter([
            ("name".to_owned(), Value::from(name)),
            ("value".to_owned(), Value::from(value)),
        ]),
    ) {
        // 成功时解析最新条目并清空错误。
        Ok(value) => EnvironmentSnapshot {
            entries: parse_environment(&value),
            error: None,
        },
        // 失败时返回错误，避免界面展示过期数据。
        Err(error) => EnvironmentSnapshot {
            entries: Vec::new(),
            error: Some(error.to_string()),
        },
    }
}

// 从当前用户环境移除单条环境变量，并返回移除后的结果。
pub fn remove_environment_entry(name: &str, value: &str, force: bool) -> EnvironmentSnapshot {
    // 请求 Agent 移除指定条目；非托管条目需 force（决策 B10）。
    match ipc::call(
        Method::EnvironmentRemoveEntry,
        Map::from_iter([
            ("name".to_owned(), Value::from(name)),
            ("value".to_owned(), Value::from(value)),
            ("force".to_owned(), Value::from(force)),
        ]),
    ) {
        // 成功时解析最新条目并清空错误。
        Ok(value) => EnvironmentSnapshot {
            entries: parse_environment(&value),
            error: None,
        },
        // 失败时返回错误，避免界面展示过期数据。
        Err(error) => EnvironmentSnapshot {
            entries: Vec::new(),
            error: Some(error.to_string()),
        },
    }
}

// 从 JSON 中解析环境变量条目列表。
fn parse_environment(value: &Value) -> Vec<(String, String, bool)> {
    // 取 entries 数组并逐项转换，缺失时返回空列表。
    value["entries"]
        .as_array()
        .map(|items| {
            // 把每个条目映射成名称、值与写入标记的元组。
            items
                .iter()
                .map(|item| {
                    // 缺失字段分别回退为空串与未写入。
                    (
                        item["name"].as_str().unwrap_or_default().to_owned(),
                        item["value"].as_str().unwrap_or_default().to_owned(),
                        item["applied"].as_bool().unwrap_or(false),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

// 读取指定分类的帮助文档内容。
pub fn load_help(category: &str) -> Result<String, IpcError> {
    // 按分类向 Agent 请求帮助文本。
    let value = ipc::call(
        Method::PackageGetHelp,
        Map::from_iter([("category".to_owned(), Value::from(category))]),
    )?;
    // 取出 content 字段，缺失时返回空串。
    Ok(value["content"].as_str().unwrap_or_default().to_owned())
}

// 切换到指定项目环境。
pub fn apply_project(project_id: &str) -> Result<(), IpcError> {
    // 请求 Agent 应用项目，成功后丢弃返回值。
    ipc::call(
        Method::ProjectApply,
        Map::from_iter([("id".to_owned(), Value::from(project_id))]),
    )
    .map(|_| ())
}

// 加载服务与事件的整体快照，失败时返回带错误的断开快照。
pub fn load() -> Snapshot {
    // 正常路径直接返回快照。
    match load_inner() {
        // 加载成功。
        Ok(snapshot) => snapshot,
        // 加载失败时构造断开状态，只展示错误摘要。
        Err(error) => Snapshot {
            connected: false,
            summary: error.to_string(),
            ..Snapshot::default()
        },
    }
}

// 实际执行快照加载：查询状态、服务列表与最近事件。
fn load_inner() -> Result<Snapshot, IpcError> {
    // 查询 Agent 运行状态。
    let status = ipc::call(Method::SystemGetStatus, Map::new())?;
    // 查询服务列表。
    let services = ipc::call(Method::ServiceList, Map::new())?;

    // 取出状态中的 Agent 段落。
    let agent = &status["agent"];
    // 取出状态中的服务计数段落。
    let counts = &status["services"];
    // 读取最新事件序号。
    let latest_sequence = status["latest_event_sequence"].as_u64().unwrap_or(0);
    // 从最近 20 条之前开始取，避免一次拉取过多。
    let after = latest_sequence.saturating_sub(20);
    // 查询最近事件；失败时用空列表兜底，不影响主体快照。
    let events = ipc::call(
        Method::SystemGetEventsSince,
        Map::from_iter([
            ("after_sequence".to_owned(), Value::from(after)),
            ("limit".to_owned(), Value::from(20)),
        ]),
    )
    .unwrap_or_else(|_| serde_json::json!({ "events": [] }));

    // 组装基础快照字段。
    let mut snapshot = Snapshot {
        connected: true,
        // 摘要包含进程号与版本，便于确认连的是哪个实例。
        summary: format!(
            "Agent 已连接 · PID {} · v{}",
            agent["pid"].as_u64().unwrap_or(0),
            agent["version"].as_str().unwrap_or("?")
        ),
        agent_version: agent["version"].as_str().unwrap_or("?").to_owned(),
        agent_root: agent["root"].as_str().unwrap_or_default().to_owned(),
        total: counts["total"].as_i64().unwrap_or(0) as i32,
        running: counts["running"].as_i64().unwrap_or(0) as i32,
        failed: counts["failed"].as_i64().unwrap_or(0) as i32,
        ..Snapshot::default()
    };

    // 逐个转换服务条目。
    if let Some(items) = services["services"].as_array() {
        // 遍历服务数组并追加到快照。
        for item in items {
            // 组装单个服务的展示字段。
            snapshot.services.push(ServiceSnapshot {
                id: item["id"].as_str().unwrap_or_default().to_owned(),
                // 优先使用展示名，缺失时退回包标识。
                name: item["display_name"]
                    .as_str()
                    .or_else(|| item["package_id"].as_str())
                    .unwrap_or("unknown")
                    .to_owned(),
                version: item["version"].as_str().unwrap_or_default().to_owned(),
                // 状态缺失时标记为未知。
                state: item["observed_state"]
                    .as_str()
                    .unwrap_or("Unknown")
                    .to_owned(),
                // 健康状态同样按未知兜底。
                health: item["health"]["state"]
                    .as_str()
                    .unwrap_or("Unknown")
                    .to_owned(),
                // 未运行的进程号显示为短横线。
                pid: item["pid"]
                    .as_u64()
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "-".to_owned()),
            });
        }
    }

    // 逐个转换事件条目。
    if let Some(items) = events["events"].as_array() {
        // 遍历事件数组并追加到快照。
        for item in items {
            // 读取事件时间戳用于格式化。
            let timestamp = item["timestamp"].as_i64().unwrap_or(0);
            // 组装单个事件的展示字段。
            snapshot.events.push(EventSnapshot {
                sequence: item["sequence"].as_u64().unwrap_or(0) as i32,
                // 时间戳转换为时分秒展示。
                time: format_time(timestamp),
                event: item["event"].as_str().unwrap_or_default().to_owned(),
                // 优先使用事件说明，缺失时退回事件类型。
                message: item["payload"]["message"]
                    .as_str()
                    .or_else(|| item["payload"]["event_type"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
    }

    // 返回组装完成的快照。
    Ok(snapshot)
}

// 加载目录清单，失败时返回带错误的空清单。
pub fn load_catalog() -> CatalogSnapshot {
    // 正常路径直接返回清单。
    match load_catalog_inner() {
        // 加载成功。
        Ok(catalog) => catalog,
        // 失败时只保留错误信息。
        Err(error) => CatalogSnapshot {
            error: Some(error.to_string()),
            ..CatalogSnapshot::default()
        },
    }
}

// 实际执行目录清单加载：扫描仓库并汇总包、服务与项目。
fn load_catalog_inner() -> Result<CatalogSnapshot, IpcError> {
    // RepositoryList 负责触发仓库目录扫描并登记服务；界面虽不再展示仓库页，
    // 仍需要它把新增/变更的 SDK 与服务写入 Agent 数据库。
    ipc::call(Method::RepositoryList, Map::new())?;
    // 查询已登记的包与版本。
    let packages = ipc::call(Method::PackageList, Map::new())?;
    // 查询服务列表。
    let services = ipc::call(Method::ServiceList, Map::new())?;

    // 初始化空清单，逐段填充。
    let mut catalog = CatalogSnapshot::default();

    // 查询项目列表；失败时用空对象兜底，不影响其他段落。
    let projects =
        ipc::call(Method::ProjectList, Map::new()).unwrap_or_else(|_| serde_json::json!({}));
    // 记录项目配置文件路径。
    catalog.project_config_path = projects["config_path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    // 逐个转换项目条目。
    if let Some(items) = projects["projects"].as_array() {
        // 遍历项目数组并追加。
        for item in items {
            // 组装单个项目的展示字段。
            catalog.projects.push(ProjectSnapshot {
                id: item["id"].as_str().unwrap_or_default().to_owned(),
                name: item["name"].as_str().unwrap_or_default().to_owned(),
                description: item["description"].as_str().unwrap_or_default().to_owned(),
                variable_count: item["variable_count"].as_u64().unwrap_or(0),
                path_count: item["path_count"].as_u64().unwrap_or(0),
                active: item["active"].as_bool().unwrap_or(false),
            });
        }
    }

    // 汇总每个包下可用的版本，供服务版本展开使用。
    let mut package_versions: HashMap<String, Vec<(String, String, bool)>> = HashMap::new();
    // 逐个处理包条目。
    if let Some(items) = packages["packages"].as_array() {
        // 遍历包数组。
        for item in items {
            // 读取包标识。
            let package_id = item["package_id"].as_str().unwrap_or_default().to_owned();
            // 读取展示名，缺失时退回包标识。
            let name = item["display_name"]
                .as_str()
                .unwrap_or(&package_id)
                .to_owned();
            // 读取包分类，用于区分 SDK 与服务。
            let category = item["category"].as_str().unwrap_or_default();
            // 读取当前激活的版本标识。
            let current_id = item["current_version_id"].as_str().unwrap_or_default();
            // 收集该包的全部版本。
            let mut versions = Vec::new();
            // 当前激活版本号文本。
            let mut current_version = String::new();
            // 遍历版本条目。
            if let Some(entries) = item["versions"].as_array() {
                // 逐个转换版本信息。
                for entry in entries {
                    // 读取版本标识。
                    let id = entry["id"].as_str().unwrap_or_default().to_owned();
                    // 读取版本号文本。
                    let version = entry["version"].as_str().unwrap_or_default().to_owned();
                    // 读取版本状态。
                    let status = entry["status"].as_str().unwrap_or_default().to_owned();
                    // 是否为当前激活版本。
                    let current = id == current_id;
                    // 记录当前版本号文本。
                    if current {
                        current_version = version.clone();
                    }
                    // 记入版本列表（P1-13 行内选择器）。
                    versions.push((id, version, current));
                    // 保留 status 供调试/兼容（未使用）。
                    let _ = status;
                }
            }
            // 仅 SDK 分类进入 SDK 包列表（每 package_id 一行）。
            if category == "sdk" {
                // 当前版本文本为空时回退到首个版本。
                if current_version.is_empty() {
                    current_version = versions
                        .iter()
                        .find(|(_, _, current)| *current)
                        .map(|(_, version, _)| version.clone())
                        .or_else(|| versions.first().map(|(_, version, _)| version.clone()))
                        .unwrap_or_default();
                }
                // 追加一条 SDK 包快照。
                catalog.sdk_versions.push(SdkVersionSnapshot {
                    package_id: package_id.clone(),
                    name: name.clone(),
                    current_version,
                    versions: versions.clone(),
                });
            }
            // 保存该包的版本列表，供服务版本选择器复用。
            package_versions.insert(package_id, versions);
        }
    }

    // 逐个处理服务条目，展开其可切换版本。
    if let Some(items) = services["services"].as_array() {
        // 遍历服务数组。
        for item in items {
            // 读取服务标识。
            let service_id = item["id"].as_str().unwrap_or_default().to_owned();
            // 读取服务展示名，缺失时退回包标识。
            let service_name = item["display_name"]
                .as_str()
                .or_else(|| item["package_id"].as_str())
                .unwrap_or("unknown")
                .to_owned();
            // 读取服务对应的包标识。
            let package_id = item["package_id"].as_str().unwrap_or_default();
            // 读取服务当前使用的包版本。
            let current_version = item["package_version_id"].as_str().unwrap_or_default();
            // 只处理能在包索引中找到的服务。
            if let Some(versions) = package_versions.get(package_id) {
                // 把该包每个版本展开为服务可切换项。
                for (id, version, _current) in versions {
                    // 追加一条服务版本快照。
                    catalog.service_versions.push(ServiceVersionSnapshot {
                        service_id: service_id.clone(),
                        service_name: service_name.clone(),
                        version_id: id.clone(),
                        version: version.clone(),
                        current: id == current_version,
                    });
                }
            }
        }
    }

    // 返回汇总完成的清单。
    Ok(catalog)
}

// 把项目快照转换为界面行。
pub fn project_rows(catalog: &CatalogSnapshot) -> Vec<crate::ProjectRow> {
    // 逐个项目映射为界面行。
    catalog
        .projects
        .iter()
        .map(|project| crate::ProjectRow {
            id: project.id.clone().into(),
            name: project.name.clone().into(),
            // 说明为空时展示占位文案。
            description: if project.description.trim().is_empty() {
                "未填写说明".into()
            } else {
                project.description.clone().into()
            },
            // 详情展示变量条数与 PATH 条目数。
            detail: format!(
                "{} 个变量 · {} 条 PATH",
                project.variable_count, project.path_count
            )
            .into(),
            // 标记当前环境或可切换状态。
            status: if project.active {
                "当前环境".into()
            } else {
                "可切换".into()
            },
            active: project.active,
        })
        .collect()
}

// 把 SDK 包快照转换为界面行（每 package_id 一行，P1-13）。
pub fn sdk_version_rows(catalog: &CatalogSnapshot) -> Vec<crate::SdkVersionRow> {
    // 逐个 SDK 包映射为界面行。
    catalog
        .sdk_versions
        .iter()
        .map(|package| {
            // 组装行内版本选择器条目。
            let versions = package
                .versions
                .iter()
                .map(|(id, version, current)| crate::VersionItem {
                    id: id.clone().into(),
                    version: version.clone().into(),
                    current: *current,
                })
                .collect::<Vec<_>>();
            crate::SdkVersionRow {
                package_id: package.package_id.clone().into(),
                name: package.name.clone().into(),
                current_version: package.current_version.clone().into(),
                version_count: format!("{} 个版本", package.versions.len()).into(),
                versions: ModelRc::from(Rc::new(VecModel::from(versions))),
            }
        })
        .collect()
}

// 把服务版本快照转换为界面行。
pub fn service_version_rows(catalog: &CatalogSnapshot) -> Vec<crate::ServiceVersionRow> {
    // 逐个服务版本映射为界面行。
    catalog
        .service_versions
        .iter()
        .map(|version| crate::ServiceVersionRow {
            service_id: version.service_id.clone().into(),
            service_name: version.service_name.clone().into(),
            version_id: version.version_id.clone().into(),
            version: version.version.clone().into(),
            current: version.current,
        })
        .collect()
}

// 把服务快照转换为界面行。
pub fn service_rows(snapshot: &Snapshot) -> Vec<ServiceRow> {
    // 逐个服务映射为界面行。
    snapshot
        .services
        .iter()
        .map(|service| ServiceRow {
            id: service.id.clone().into(),
            name: service.name.clone().into(),
            version: service.version.clone().into(),
            state: service.state.clone().into(),
            health: service.health.clone().into(),
            pid: service.pid.clone().into(),
            // 行内版本选择器由 apply_catalog 补充，此处先给空列表。
            versions: ModelRc::from(Rc::new(VecModel::from(Vec::new()))),
        })
        .collect()
}

// 为服务行补上行内版本选择器条目（P1-13）。
pub fn service_rows_with_versions(
    snapshot: &Snapshot,
    catalog: &CatalogSnapshot,
) -> Vec<ServiceRow> {
    // 先按服务快照生成基础行。
    let mut rows = service_rows(snapshot);
    // 按服务标识索引可切换版本。
    let mut by_service: HashMap<String, Vec<crate::VersionItem>> = HashMap::new();
    for version in &catalog.service_versions {
        by_service
            .entry(version.service_id.clone())
            .or_default()
            .push(crate::VersionItem {
                id: version.version_id.clone().into(),
                version: version.version.clone().into(),
                current: version.current,
            });
    }
    // 回填每个服务行的版本选择器。
    for row in &mut rows {
        // 从索引取版本列表。
        if let Some(items) = by_service.get(row.id.as_str()) {
            row.versions = ModelRc::from(Rc::new(VecModel::from(items.clone())));
        }
    }
    rows
}

// 把毫秒时间戳格式化为当天的 UTC 时分秒。
fn format_time(timestamp_ms: i64) -> String {
    // 取一天内的秒数，避免跨天影响展示。
    let seconds = timestamp_ms.div_euclid(1000).rem_euclid(86_400);
    // 按小时、分钟、秒拼接文本。
    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

/// 诊断快照：平台信息、目录路径与应用日志文件列表（FR-012 Settings 页）。
pub struct DiagnosticsSnapshot {
    /// 平台信息文本（OS / 架构 / 端点 / Agent 版本）。
    pub platform: String,
    /// 数据库路径与大小文本。
    pub database: String,
    /// 应用日志目录文本。
    pub logs_dir: String,
    /// 配置目录文本。
    pub config: String,
    /// 应用日志文件列表（按修改时间倒序）。
    pub log_files: Vec<crate::DiagnosticLogRow>,
}

/// 拉取平台诊断信息与日志文件列表；失败时返回全空快照。
pub fn load_diagnostics() -> DiagnosticsSnapshot {
    // 查询诊断信息。
    let Ok(info) = ipc::call(Method::DiagnosticsInfo, Map::new()) else {
        // 失败时返回空快照，界面显示占位文本。
        return DiagnosticsSnapshot {
            platform: "—".to_owned(),
            database: "—".to_owned(),
            logs_dir: "—".to_owned(),
            config: "—".to_owned(),
            log_files: Vec::new(),
        };
    };
    // 平台段落：OS / 架构 / 端点 / Agent 版本。
    let platform = info["platform"]
        .as_object()
        .map(|platform| {
            format!(
                "{} · {} · Agent v{} · {}",
                platform["os"].as_str().unwrap_or("?"),
                platform["arch"].as_str().unwrap_or("?"),
                platform["agent_version"].as_str().unwrap_or("?"),
                platform["endpoint"].as_str().unwrap_or("?")
            )
        })
        .unwrap_or_else(|| "—".to_owned());
    // 数据库段落：路径 + 大小。
    let database = format!(
        "DATABASE · {} · {}",
        info["database"]["path"].as_str().unwrap_or("—"),
        format_bytes(info["database"]["size_bytes"].as_u64().unwrap_or(0))
    );
    // 日志与配置目录段落。
    let logs_dir = format!(
        "LOGS · {}",
        info["logs"]["directory"].as_str().unwrap_or("—")
    );
    let config = format!(
        "CONFIG · {}",
        info["config"]["path"].as_str().unwrap_or("—")
    );
    // 日志文件列表：名称、大小、修改时间（Agent 已按修改时间倒序）。
    let log_files: Vec<crate::DiagnosticLogRow> = info["logs"]["files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .map(|file| crate::DiagnosticLogRow {
                    name: file["name"].as_str().unwrap_or("?").to_owned().into(),
                    size: format_bytes(file["size_bytes"].as_u64().unwrap_or(0)).into(),
                    modified: format_time(file["modified_at"].as_i64().unwrap_or(0)).into(),
                })
                .collect()
        })
        .unwrap_or_default();
    DiagnosticsSnapshot {
        platform,
        database,
        logs_dir,
        config,
        log_files,
    }
}

/// 读取应用日志文件尾部（最近 200 行）并拼接为文本。
pub fn read_application_log(file: &str) -> Result<String, IpcError> {
    // 组装读取参数：文件名 + 尾部行数。
    let params = Map::from_iter([
        ("file".to_owned(), Value::from(file)),
        ("tail_lines".to_owned(), Value::from(200)),
    ]);
    // 调用诊断读取接口。
    let result = ipc::call(Method::DiagnosticsReadLog, params)?;
    // 把行数组拼回文本。
    Ok(result["lines"]
        .as_array()
        .map(|lines| {
            lines
                .iter()
                .map(|line| line.as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default())
}

// 把字节数格式化为可读大小（B / KB / MB / GB）。
fn format_bytes(bytes: u64) -> String {
    // 按量级选择单位，保留一位小数。
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
