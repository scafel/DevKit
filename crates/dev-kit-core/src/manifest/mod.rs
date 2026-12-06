//! Manifest 解析：schema 版本校验、字段校验与路径语义。
//!
//! Manifest 统一存放在包版本根目录，运行期不设 `manifests/` 目录；
//! 仅读取所需字段并逐字段校验，未知字段按宽松模式忽略（DC-04）。
//!
//! 所属层：core 数据层，只负责把 TOML 文本转换为强类型实体，不做落库、进程等副作用
//! （唯一例外是 `load` 读取文件）。
//! 关键约束：schema_version 只能为 1；所有路径必须位于版本目录内且禁止 `..`；
//! 端口需按目标平台校验特权端口；失败统一以 `ManifestError` 表达。

// 标准库导入：集合用于有序映射与版本去重，格式化与路径类型用于展示和文件读取。
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;

// 第三方导入：serde 提供反序列化（读取 TOML）与序列化能力。
use serde::{Deserialize, Serialize};

// crate 内部导入：包分类枚举与统一错误码。
use crate::domain::PackageCategory;
use crate::error::ErrorCode;

/// Manifest 校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    /// 稳定错误码，供上层转换为对外错误。
    pub code: ErrorCode,
    /// 面向开发者的中文错误描述，便于定位问题字段。
    pub message: String,
}

// 错误构造逻辑。
impl ManifestError {
    /// 构造错误：消息入参放宽为任何可转换为字符串的值。
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        // 保存错误码并转存消息文本。
        Self {
            code,
            message: message.into(),
        }
    }
}

// 错误展示实现：统一输出 `错误码: 消息`。
impl fmt::Display for ManifestError {
    /// 按固定格式写出错误码与消息。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 拼接错误码与消息写入格式化器。
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

// 接入标准库错误体系，便于向上传播。
impl std::error::Error for ManifestError {}

/// 校验后的 Manifest。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// 包级元信息。
    pub package: PackageInfo,
    /// 该包声明的全部版本。
    pub versions: Vec<VersionEntry>,
}

// 包级元信息，对应 TOML 的 `[package]` 段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackageInfo {
    /// 包标识，同仓库内唯一。
    pub id: String,
    /// 展示名称。
    pub name: String,
    /// 包分类（SDK 或服务）。
    pub category: PackageCategory,
    /// Manifest schema 版本，当前仅支持 1。
    pub schema_version: u32,
}

// 单个版本条目，对应一个 `[[versions]]` 段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionEntry {
    /// 版本号字符串。
    pub version: String,
    /// 该版本可用的平台资产列表。
    pub assets: Vec<Asset>,
    /// 服务型包的服务定义，SDK 型包为 None。
    pub service: Option<ServiceDefinition>,
    /// 该版本注入的环境变量与 PATH 片段。
    pub environment: EnvironmentSpec,
    /// 该版本提供的配置文件清单。
    pub config_files: Vec<ConfigFile>,
    /// 版本目录内可直接加入 PATH 的相对目录（如 `bin`、`.`）。
    pub bin_path: Option<String>,
}

// 平台资产条目，描述下载来源与校验信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    /// 具体系统名（如 `ubuntu`、`windows`），必填，精确匹配。
    pub os: String,
    /// 目标架构；为空时作为回退候选参与匹配。
    pub arch: Option<String>,
    /// 相对版本目录的资产路径。
    pub url: String,
    /// 归档格式，决定解压方式。
    pub archive_type: ArchiveType,
    /// 资产完整性校验的 sha256 值，可选。
    pub sha256: Option<String>,
}

// 归档类型，序列化值由 serde(rename) 固定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveType {
    /// ZIP 归档。
    #[serde(rename = "zip")]
    Zip,
    /// 未压缩 tar 归档。
    #[serde(rename = "tar")]
    Tar,
    /// gzip 压缩的 tar 归档。
    #[serde(rename = "tar.gz")]
    TarGz,
}

// 服务定义：可执行文件、命令集与健康检查。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceDefinition {
    /// 服务主可执行文件的相对路径。
    pub executable: String,
    /// 可选的工作目录相对路径。
    pub working_directory: Option<String>,
    /// 服务监听端口（`versions.service.port`），health 未声明端口时回退使用。
    pub port: Option<u16>,
    /// 按名称索引的生命周期命令（如 start/stop）。
    pub commands: BTreeMap<String, Command>,
    /// 可选的健康检查配置。
    pub health: Option<HealthCheck>,
}

// 单条生命周期命令定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    /// 命令类型，决定 executable/signal 的使用方式。
    pub kind: CommandType,
    /// 命令可执行文件路径；进程型缺省时取服务可执行文件。
    pub executable: Option<String>,
    /// 命令参数列表。
    pub args: Vec<String>,
    /// 信号型命令需要发送的信号。
    pub signal: Option<Signal>,
}

// 命令类型枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandType {
    /// 直接拉起子进程。
    Process,
    /// 向已有进程发送信号。
    Signal,
    /// 走协议交互（预留）。
    Protocol,
    /// 无操作。
    None,
}

// 进程信号枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signal {
    /// 请求优雅退出。
    Terminate,
    /// 强制终止。
    Kill,
    /// 中断信号。
    Interrupt,
}

// 健康检查配置：类型、端口路径与重试参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
    /// 检查方式（TCP 或 HTTP）。
    pub kind: HealthCheckType,
    /// 探测端口；未声明时回退到服务端口。
    pub port: Option<u16>,
    /// HTTP 检查路径，仅 HTTP 类型使用。
    pub path: Option<String>,
    /// 探测间隔（秒）。
    pub interval_secs: u64,
    /// 单次探测超时（秒）。
    pub timeout_secs: u64,
    /// 判定失败前允许的连续失败次数。
    pub failure_threshold: u32,
    /// 启动宽限期（毫秒），期间不计失败。
    pub startup_grace_ms: u64,
}

// 健康检查类型枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthCheckType {
    /// TCP 端口连通性探测。
    Tcp,
    /// HTTP 请求探测。
    Http,
}

// 环境变量与 PATH 片段定义。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentSpec {
    /// 环境变量名到值的映射，按名称有序。
    pub variables: BTreeMap<String, String>,
    /// 追加到 PATH 的目录列表。
    pub path: Vec<String>,
}

// 配置文件条目，描述随版本提供的可编辑文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFile {
    /// 配置项标识。
    pub id: String,
    /// 配置展示名称。
    pub name: String,
    /// 配置文件相对路径。
    pub path: String,
}

/// 目标平台，用于资产逐级回退匹配。
#[derive(Debug, Clone, Copy)]
pub struct Platform<'a> {
    /// 目标系统名。
    pub os: &'a str,
    /// 目标架构名。
    pub arch: &'a str,
}

/// 解析并校验 Manifest 文本（端口规则按当前目标平台校验）。
pub fn parse(text: &str) -> Result<Manifest, ManifestError> {
    // 使用编译目标平台作为默认平台，避免受运行主机影响。
    parse_for_os(text, std::env::consts::OS)
}

/// 按指定平台校验 Manifest；用于跨平台测试与仓库校验。
pub fn parse_for_os(text: &str, os: &str) -> Result<Manifest, ManifestError> {
    // 占位符检测（P1-9，I-05：不做 `${...}` 扩展）：跳过注释行后，
    // 任意字段值出现 `${` 即拒绝，避免按字面路径落库导致运行期误导。
    for (index, line) in text.lines().enumerate() {
        // 整行注释（允许前置空白）跳过。
        if line.trim_start().starts_with('#') {
            continue;
        }
        // 出现 `${` 视为占位符用法。
        if line.contains("${") {
            return Err(ManifestError::new(
                ErrorCode::ManifestPlaceholderUnsupported,
                format!("Manifest 不支持占位符 `${{...}}`（第 {} 行）", index + 1),
            ));
        }
    }
    // 先按宽松结构反序列化，未声明字段由 serde 默认值补齐。
    let raw: RawManifest = toml::from_str(text).map_err(|error| {
        ManifestError::new(
            ErrorCode::ManifestParseFailed,
            format!("Manifest 解析失败：{error}"),
        )
    })?;

    // schema 版本必须为 1，避免按错误语义解读后续字段。
    if raw.package.schema_version != 1 {
        return Err(ManifestError::new(
            ErrorCode::ManifestSchemaVersionUnsupported,
            format!("不支持的 schema_version：{}", raw.package.schema_version),
        ));
    }

    // 校验包 id，禁止路径分隔符等危险字符。
    let id = validate_segment(&raw.package.id, "package.id")?;
    // 展示名去除首尾空白后必须非空。
    let name = raw.package.name.trim();
    if name.is_empty() {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldMissing,
            "缺少 package.name",
        ));
    }

    // 将文本分类映射为枚举，未知取值直接拒绝。
    let category = match raw.package.category.as_str() {
        // SDK 类包，目录前缀为 sdk。
        "sdk" => PackageCategory::Sdk,
        // 服务类包，目录前缀为 services。
        "service" => PackageCategory::Service,
        // 其他取值视为非法分类。
        other => {
            return Err(ManifestError::new(
                ErrorCode::ManifestCategoryInvalid,
                format!("不支持的 package.category：{other}"),
            ));
        }
    };

    // 至少需要声明一个版本，否则无法安装。
    if raw.versions.is_empty() {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldMissing,
            "Manifest 至少需要一个 [[versions]]",
        ));
    }

    // 按分类决定版本目录的顶级前缀。
    let base = match category {
        // SDK 使用 sdk 前缀。
        PackageCategory::Sdk => "sdk",
        // 服务使用 services 前缀。
        PackageCategory::Service => "services",
    };
    // 记录已出现的版本号，用于检测重复。
    let mut seen = HashSet::new();
    // 预分配版本结果容器。
    let mut versions = Vec::with_capacity(raw.versions.len());

    // 逐个版本校验并构建实体。
    for raw_version in raw.versions {
        // 版本号本身也是一个安全路径片段。
        let version = validate_segment(&raw_version.version, "versions.version")?;
        // 重复版本号视为 Manifest 错误。
        if !seen.insert(version.clone()) {
            return Err(ManifestError::new(
                ErrorCode::ManifestVersionDuplicate,
                format!("版本重复：{version}"),
            ));
        }
        // 拼出该版本的目录前缀，供内部路径校验使用。
        let prefix = format!("{base}/{id}/{version}");
        // 构建版本条目并收集。
        versions.push(build_version(raw_version, version, &prefix, os)?);
    }

    // 组装最终结果。
    Ok(Manifest {
        package: PackageInfo {
            id,
            name: name.to_owned(),
            category,
            schema_version: raw.package.schema_version,
        },
        versions,
    })
}

/// 从文件读取并解析 Manifest。
pub fn load(path: &Path) -> Result<Manifest, ManifestError> {
    // 读取原始字节；文件不存在分流为 MANIFEST.NOT_FOUND（P1-9，契约 §7.3）。
    let bytes = std::fs::read(path).map_err(|error| {
        // NotFound 单独分流，便于排障定位缺文件问题。
        let code = if error.kind() == std::io::ErrorKind::NotFound {
            ErrorCode::ManifestNotFound
        } else {
            ErrorCode::ManifestReadFailed
        };
        ManifestError::new(code, format!("读取 Manifest 失败：{error}"))
    })?;
    // 要求文件为合法 UTF-8，否则拒绝解析。
    let text = String::from_utf8(bytes).map_err(|_| {
        ManifestError::new(
            ErrorCode::ManifestEncodingInvalid,
            "Manifest 不是合法 UTF-8",
        )
    })?;
    // 委托文本解析入口完成校验。
    parse(&text)
}

/// 平台资产选择：`os` 按具体系统名精确匹配，不做族匹配；`arch` 精确优先，
/// 资产未声明 `arch` 时视为回退候选。
///
/// 优先级相同且存在多个候选时报 `MANIFEST.ASSET_AMBIGUOUS`。
pub fn select_asset<'a>(
    version: &'a VersionEntry,
    platform: Platform<'_>,
) -> Result<&'a Asset, ManifestError> {
    // 记录当前最优资产及其架构优先级。
    let mut best: Option<(u8, &Asset)> = None;
    // 记录与最优优先级并列的候选数量。
    let mut ties = 0usize;

    // 遍历全部资产，挑选最匹配当前平台的一项。
    for asset in &version.assets {
        // 系统名不精确相等则跳过，不做族级回退。
        if asset.os != platform.os {
            continue;
        }
        // 计算架构优先级：未声明为回退，精确匹配最高，其他直接排除。
        let arch_rank = match asset.arch.as_deref() {
            // 未声明架构：作为回退候选。
            None => 0,
            // 架构精确匹配：最高优先级。
            Some(arch) if arch == platform.arch => 1,
            // 架构不匹配：跳过该资产。
            Some(_) => continue,
        };

        // 依据优先级更新最优资产与并列计数。
        match best {
            // 首个候选直接占据最优位。
            None => {
                best = Some((arch_rank, asset));
                ties = 1;
            }
            // 出现更高优先级候选时替换。
            Some((current, _)) if arch_rank > current => {
                best = Some((arch_rank, asset));
                ties = 1;
            }
            // 与当前最优同优先级，累计并列数。
            Some((current, _)) if arch_rank == current => ties += 1,
            // 优先级更低，忽略。
            Some(_) => {}
        }
    }

    // 依据并列情况给出唯一结果或错误。
    match best {
        // 唯一最优候选，返回该资产。
        Some((_, asset)) if ties == 1 => Ok(asset),
        // 多个同优先级候选，无法确定。
        Some(_) => Err(ManifestError::new(
            ErrorCode::ManifestAssetAmbiguous,
            "多个同优先级资产匹配当前平台",
        )),
        // 没有任何资产匹配。
        None => Err(ManifestError::new(
            ErrorCode::ManifestAssetNoneMatch,
            "没有匹配当前平台/架构的资产",
        )),
    }
}

// 把原始版本结构校验并转换为强类型版本条目。
fn build_version(
    raw: RawVersion,
    version: String,
    prefix: &str,
    os: &str,
) -> Result<VersionEntry, ManifestError> {
    // 预分配资产结果容器。
    let mut assets = Vec::with_capacity(raw.assets.len());
    // 逐个校验资产条目。
    for raw_asset in raw.assets {
        // 资产路径必须是版本目录内的相对路径。
        let url = validate_relative(&raw_asset.url)?;
        // 归档类型仅支持三种固定取值。
        let archive_type = match raw_asset.archive_type.as_str() {
            // ZIP 归档。
            "zip" => ArchiveType::Zip,
            // 未压缩 tar。
            "tar" => ArchiveType::Tar,
            // gzip tar。
            "tar.gz" => ArchiveType::TarGz,
            // 其他取值非法。
            other => {
                return Err(ManifestError::new(
                    ErrorCode::ManifestAssetTypeUnsupported,
                    format!("不支持的 archive_type：{other}"),
                ));
            }
        };
        // 若声明了 sha256，则必须是 64 位十六进制。
        if let Some(sha256) = &raw_asset.sha256
            && !is_sha256(sha256)
        {
            return Err(ManifestError::new(
                ErrorCode::ManifestAssetSha256Invalid,
                "sha256 必须是 64 位十六进制",
            ));
        }
        // 资产必须声明具体系统名，缺失时立即报错。
        let os = raw_asset.os.ok_or_else(|| {
            ManifestError::new(
                ErrorCode::ManifestFieldMissing,
                "资产缺少 os，必须填写具体系统名",
            )
        })?;
        // 收集校验后的资产。
        assets.push(Asset {
            os,
            arch: raw_asset.arch,
            url,
            archive_type,
            sha256: raw_asset.sha256,
        });
    }

    // 存在服务段时构建服务定义，否则为 None。
    let service = raw
        .service
        .map(|service| build_service(service, prefix, os))
        .transpose()?;

    // 预分配配置文件结果容器。
    let mut config_files = Vec::with_capacity(raw.config_files.len());
    // 逐个校验配置文件条目。
    for raw_config in raw.config_files {
        // id 与 name 去除空白后都不能为空。
        if raw_config.id.trim().is_empty() || raw_config.name.trim().is_empty() {
            return Err(ManifestError::new(
                ErrorCode::ManifestConfigPathInvalid,
                "config_files 的 id/name 不能为空",
            ));
        }
        // 配置文件路径必须落在版本目录内。
        config_files.push(ConfigFile {
            id: raw_config.id,
            name: raw_config.name,
            path: validate_inside(&raw_config.path, prefix)?,
        });
    }

    // 解析环境变量与 PATH 片段。
    let environment = parse_environment(raw.environment, prefix)?;
    // 处理 bin_path：`.` 表示版本根目录，需特殊放行。
    let bin_path = match raw.bin_path.as_deref() {
        // `.` 表示版本根目录本身，validate_relative 会把它当作空路径拒绝。
        Some(".") | Some("./") => Some(".".to_owned()),
        // 其他情况按普通相对路径校验。
        Some(path) => Some(validate_relative(path)?),
        // 未声明则不注入 PATH。
        None => None,
    };

    // 组装版本条目。
    Ok(VersionEntry {
        version,
        assets,
        service,
        environment,
        config_files,
        bin_path,
    })
}

// 校验并构建服务定义。
fn build_service(
    raw: RawService,
    prefix: &str,
    os: &str,
) -> Result<ServiceDefinition, ManifestError> {
    // 服务可执行文件必须位于版本目录内。
    let executable = validate_inside(&raw.executable, prefix)?;
    // 工作目录若声明，也必须位于版本目录内。
    let working_directory = raw
        .working_directory
        .as_deref()
        .map(|path| validate_inside(path, prefix))
        .transpose()?;

    // 声明了端口则按平台规则校验。
    if let Some(port) = raw.port {
        validate_port(port, os)?;
    }

    // 逐条构建生命周期命令。
    let mut commands = BTreeMap::new();
    for (name, raw_command) in raw.commands {
        // 以服务可执行文件作为进程型命令的默认目标。
        let command = build_command(&raw_command, &executable, prefix)?;
        // 以命令名作为索引键。
        commands.insert(name, command);
    }

    // 健康检查可选，构建时沿用服务端口作为回退。
    let health = raw
        .health
        .map(|health| build_health(health, raw.port, os))
        .transpose()?;

    // 组装服务定义。
    Ok(ServiceDefinition {
        executable,
        working_directory,
        port: raw.port,
        commands,
        health,
    })
}

// 校验并构建单条生命周期命令。
fn build_command(
    raw: &RawCommand,
    service_executable: &str,
    prefix: &str,
) -> Result<Command, ManifestError> {
    // 命令类型仅支持四种固定取值。
    let kind = match raw.kind.as_str() {
        // 直接拉起子进程。
        "process" => CommandType::Process,
        // 发送信号。
        "signal" => CommandType::Signal,
        // 协议交互（预留）。
        "protocol" => CommandType::Protocol,
        // 无操作。
        "none" => CommandType::None,
        // 其他取值非法。
        other => {
            return Err(ManifestError::new(
                ErrorCode::ManifestCommandTypeUnsupported,
                format!("不支持的命令类型：{other}"),
            ));
        }
    };

    // 参数中不允许出现 NUL 字符，避免非法的进程调用。
    if raw.args.iter().any(|arg| arg.contains('\0')) {
        return Err(ManifestError::new(
            ErrorCode::ManifestCommandArgumentInvalid,
            "命令参数包含非法字符",
        ));
    }

    // 解析命令可执行文件：进程型缺省继承服务可执行文件。
    let executable = match kind {
        // 进程型命令：未显式声明时回退到服务可执行文件。
        CommandType::Process => {
            let candidate = raw.executable.as_deref().unwrap_or(service_executable);
            Some(validate_inside(candidate, prefix)?)
        }
        // 其他类型：仅在显式声明时校验路径。
        _ => raw
            .executable
            .as_deref()
            .map(|path| validate_inside(path, prefix))
            .transpose()?,
    };

    // 进程型命令必须有可执行文件，否则拒绝。
    if kind == CommandType::Process && executable.is_none() {
        return Err(ManifestError::new(
            ErrorCode::ManifestCommandExecutableMissing,
            "process 命令缺少可执行文件",
        ));
    }

    // 信号型命令必须携带合法信号，其他类型忽略该字段。
    let signal = match kind {
        // 信号型：解析并映射信号名。
        CommandType::Signal => {
            // 缺少 signal 字段时报错。
            let signal = raw.signal.as_deref().ok_or_else(|| {
                ManifestError::new(
                    ErrorCode::ManifestFieldMissing,
                    "signal 命令缺少 signal 字段",
                )
            })?;
            // 将文本信号名映射为枚举。
            Some(match signal {
                // 优雅退出。
                "terminate" => Signal::Terminate,
                // 强制终止。
                "kill" => Signal::Kill,
                // 中断。
                "interrupt" => Signal::Interrupt,
                // 其他信号不支持。
                other => {
                    return Err(ManifestError::new(
                        ErrorCode::ManifestSignalUnsupported,
                        format!("不支持的信号：{other}"),
                    ));
                }
            })
        }
        // 非信号型命令不需要信号。
        _ => None,
    };

    // 组装命令定义。
    Ok(Command {
        kind,
        executable,
        args: raw.args.clone(),
        signal,
    })
}

// 校验并构建健康检查配置。
fn build_health(
    raw: RawHealth,
    service_port: Option<u16>,
    os: &str,
) -> Result<HealthCheck, ManifestError> {
    // 健康检查类型仅支持 tcp 与 http。
    let kind = match raw.kind.as_str() {
        // TCP 探测。
        "tcp" => HealthCheckType::Tcp,
        // HTTP 探测。
        "http" => HealthCheckType::Http,
        // 其他取值非法。
        other => {
            return Err(ManifestError::new(
                ErrorCode::ManifestHealthCheckInvalid,
                format!("不支持的健康检查类型：{other}"),
            ));
        }
    };
    // 间隔、超时与失败阈值都必须大于 0。
    if raw.interval_secs == 0 || raw.timeout_secs == 0 || raw.failure_threshold == 0 {
        return Err(ManifestError::new(
            ErrorCode::ManifestHealthCheckInvalid,
            "健康检查的 interval/timeout/failure_threshold 必须大于 0",
        ));
    }

    // health 未声明端口时回退到 `versions.service.port`。
    let port = raw.port.or(service_port);
    // 端口必须存在且符合平台规则。
    let port = match port {
        // 存在端口：校验后保留。
        Some(port) => {
            validate_port(port, os)?;
            Some(port)
        }
        // 完全缺失端口则无法探测。
        None => {
            return Err(ManifestError::new(
                ErrorCode::ManifestHealthCheckInvalid,
                "tcp/http 健康检查缺少端口，且 versions.service.port 未声明",
            ));
        }
    };

    // HTTP 检查需要以 / 开头的路径，TCP 无路径。
    let path = match kind {
        // HTTP：缺省路径为根路径，且必须以 / 开头。
        HealthCheckType::Http => {
            let path = raw.path.unwrap_or_else(|| "/".to_owned());
            if !path.starts_with('/') {
                return Err(ManifestError::new(
                    ErrorCode::ManifestHealthCheckInvalid,
                    "http 健康检查 path 必须以 / 开头",
                ));
            }
            Some(path)
        }
        // TCP：不需要路径。
        HealthCheckType::Tcp => None,
    };

    // 组装健康检查配置。
    Ok(HealthCheck {
        kind,
        port,
        path,
        interval_secs: raw.interval_secs,
        timeout_secs: raw.timeout_secs,
        failure_threshold: raw.failure_threshold,
        startup_grace_ms: raw.startup_grace_ms,
    })
}

/// 平台端口校验。
///
/// - Windows：1–65535 均可用。
/// - Linux / macOS：Agent 不提权（DC-07），低于 1024 的特权端口拒绝。
fn validate_port(port: u16, os: &str) -> Result<(), ManifestError> {
    // 端口 0 无法监听，直接拒绝。
    if port == 0 {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldInvalid,
            "端口不能为 0",
        ));
    }
    // Linux/macOS 无提权能力，拒绝 1024 以下的特权端口。
    if matches!(os, "linux" | "macos") && port < 1024 {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldInvalid,
            format!("端口 {port} 属于特权端口，Agent 不提权，无法监听"),
        ));
    }
    // 校验通过。
    Ok(())
}

// 解析版本环境段：支持 PATH 数组与其余键作为环境变量。
fn parse_environment(
    raw: Option<toml::Value>,
    prefix: &str,
) -> Result<EnvironmentSpec, ManifestError> {
    // 未声明环境段时返回空配置。
    let Some(value) = raw else {
        return Ok(EnvironmentSpec::default());
    };
    // 环境段必须是表结构。
    let toml::Value::Table(mut table) = value else {
        return Err(ManifestError::new(
            ErrorCode::ManifestEnvironmentInvalid,
            "versions.environment 必须是表",
        ));
    };

    // 先单独抽取 PATH 片段列表。
    let mut path = Vec::new();
    if let Some(path_value) = table.remove("path") {
        // path 必须是数组。
        let toml::Value::Array(entries) = path_value else {
            return Err(ManifestError::new(
                ErrorCode::ManifestEnvironmentInvalid,
                "environment.path 必须是数组",
            ));
        };
        // 逐项解析 PATH 元素。
        for entry in entries {
            // 每个元素必须是表结构。
            let toml::Value::Table(mut entry) = entry else {
                return Err(ManifestError::new(
                    ErrorCode::ManifestEnvironmentInvalid,
                    "environment.path 项必须是表",
                ));
            };
            // 元素必须提供字符串类型的 value。
            let Some(toml::Value::String(value)) = entry.remove("value") else {
                return Err(ManifestError::new(
                    ErrorCode::ManifestEnvironmentInvalid,
                    "environment.path 项缺少 value",
                ));
            };
            // 路径必须位于版本目录内。
            path.push(validate_inside(&value, prefix)?);
        }
    }

    // 剩余键均视为环境变量。
    let mut variables = BTreeMap::new();
    for (name, value) in table {
        // 变量名必须符合标识符规则。
        if !valid_variable_name(&name) {
            return Err(ManifestError::new(
                ErrorCode::ManifestEnvironmentInvalid,
                format!("非法环境变量名：{name}"),
            ));
        }
        // 变量值必须是字符串。
        let toml::Value::String(value) = value else {
            return Err(ManifestError::new(
                ErrorCode::ManifestEnvironmentInvalid,
                format!("环境变量 {name} 的值必须是字符串"),
            ));
        };
        // 收集环境变量。
        variables.insert(name, value);
    }

    // 返回解析结果。
    Ok(EnvironmentSpec { variables, path })
}

// 校验单个路径片段（包 id、版本号），禁止分隔符与相对跳转。
fn validate_segment(raw: &str, field: &str) -> Result<String, ManifestError> {
    // 去除首尾空白后再校验。
    let value = raw.trim();
    // 空片段视为字段缺失。
    if value.is_empty() {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldMissing,
            format!("缺少 {field}"),
        ));
    }
    // 含分隔符、NUL、盘符冒号或 `.`/`..` 的片段一律拒绝（P1-9）。
    if value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
        || value.contains(':')
        || value == ".."
        || value == "."
    {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldInvalid,
            format!("{field} 含非法字符：{value}"),
        ));
    }
    // 返回规范化的片段。
    Ok(value.to_owned())
}

// 校验相对路径：统一分隔符、拒绝绝对路径、NUL 与 `..`（P1-9）。
fn validate_relative(raw: &str) -> Result<String, ManifestError> {
    // NUL 字符会截断 C 字符串接口，直接拒绝。
    if raw.contains('\0') {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldInvalid,
            "路径不能包含 NUL 字符",
        ));
    }
    // 反斜杠统一转为正斜杠，屏蔽平台差异。
    let path = raw.replace('\\', "/");
    // 以 / 开头或含盘符/协议冒号的路径视为绝对路径。
    if path.starts_with('/') || path.contains(':') {
        return Err(ManifestError::new(
            ErrorCode::ManifestPathAbsolute,
            format!("不允许绝对路径：{raw}"),
        ));
    }

    // 收集规范化后的各段路径。
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            // 空段与当前目录段直接忽略。
            "" | "." => continue,
            // 父目录跳转禁止出现。
            ".." => {
                return Err(ManifestError::new(
                    ErrorCode::ManifestPathTraversal,
                    format!("路径包含 ..：{raw}"),
                ));
            }
            // 普通段保留。
            _ => parts.push(part),
        }
    }
    // 规范化后为空说明路径无有效内容。
    if parts.is_empty() {
        return Err(ManifestError::new(
            ErrorCode::ManifestFieldInvalid,
            format!("路径为空：{raw}"),
        ));
    }
    // 用 / 重新拼出规范化路径。
    Ok(parts.join("/"))
}

// 校验路径必须位于给定版本目录前缀之内。
fn validate_inside(raw: &str, prefix: &str) -> Result<String, ManifestError> {
    // 先做通用相对路径校验。
    let relative = validate_relative(raw)?;
    // 允许等于前缀本身或位于其子目录下。
    if relative == prefix || relative.starts_with(&format!("{prefix}/")) {
        Ok(relative)
    } else {
        // 越出版本目录则拒绝。
        Err(ManifestError::new(
            ErrorCode::ManifestPathEscapesPackage,
            format!("路径不在版本目录内：{raw}"),
        ))
    }
}

// 校验环境变量名：字母或下划线开头，后续仅字母数字下划线。
fn valid_variable_name(name: &str) -> bool {
    // 逐字符遍历。
    let mut chars = name.chars();
    // 首字符不能为空且必须是字母或下划线。
    match chars.next() {
        // 合法首字符，继续校验后续。
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        // 空名或非法首字符直接失败。
        _ => return false,
    }
    // 其余字符只允许 ASCII 字母数字与下划线。
    chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

// 校验字符串是否为 64 位十六进制 sha256。
fn is_sha256(value: &str) -> bool {
    // 长度必须为 64 且所有字节为十六进制字符。
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

// 原始 Manifest 结构，仅用于宽松反序列化。
#[derive(Deserialize)]
struct RawManifest {
    // 包级元信息。
    package: RawPackage,
    // 版本列表，缺省为空。
    #[serde(default)]
    versions: Vec<RawVersion>,
}

// 原始包级元信息。
#[derive(Deserialize)]
struct RawPackage {
    // 包 id 原始文本。
    id: String,
    // 展示名称原始文本。
    name: String,
    // 分类原始文本，稍后映射为枚举。
    category: String,
    // schema 版本号。
    schema_version: u32,
}

// 原始版本条目。
#[derive(Deserialize)]
struct RawVersion {
    // 版本号原始文本。
    version: String,
    // 资产列表，缺省为空。
    #[serde(default)]
    assets: Vec<RawAsset>,
    // 可选服务段。
    service: Option<RawService>,
    // 环境段保留原始 TOML 值，稍后按需解析。
    environment: Option<toml::Value>,
    // 配置文件列表，缺省为空。
    #[serde(default)]
    config_files: Vec<RawConfigFile>,
    // 可选 PATH 目录。
    bin_path: Option<String>,
}

// 原始资产条目。
#[derive(Deserialize)]
struct RawAsset {
    // 系统名，必填但先按可选接收以便给出统一错误。
    os: Option<String>,
    // 架构名，可选。
    arch: Option<String>,
    // 资产相对路径。
    url: String,
    // 归档类型原始文本。
    archive_type: String,
    // 可选 sha256。
    sha256: Option<String>,
}

// 原始服务定义。
#[derive(Deserialize)]
struct RawService {
    // 服务可执行文件路径。
    executable: String,
    // 可选工作目录。
    working_directory: Option<String>,
    // 可选服务端口。
    port: Option<u16>,
    // 生命周期命令表，缺省为空。
    #[serde(default)]
    commands: BTreeMap<String, RawCommand>,
    // 可选健康检查。
    health: Option<RawHealth>,
}

// 原始命令定义。
#[derive(Deserialize)]
struct RawCommand {
    // 命令类型文本，字段名映射为 type。
    #[serde(rename = "type")]
    kind: String,
    // 可选可执行文件路径。
    executable: Option<String>,
    // 参数列表，缺省为空。
    #[serde(default)]
    args: Vec<String>,
    // 可选信号名。
    signal: Option<String>,
}

// 原始健康检查定义，带默认值。
#[derive(Deserialize)]
struct RawHealth {
    // 检查类型文本，字段名映射为 type。
    #[serde(rename = "type")]
    kind: String,
    // 可选端口。
    port: Option<u16>,
    // 可选 HTTP 路径。
    path: Option<String>,
    // 探测间隔，缺省取默认值。
    #[serde(default = "default_interval", rename = "interval")]
    interval_secs: u64,
    // 探测超时，缺省取默认值。
    #[serde(default = "default_timeout", rename = "timeout")]
    timeout_secs: u64,
    // 失败阈值，缺省取默认值。
    #[serde(default = "default_failure_threshold")]
    failure_threshold: u32,
    // 启动宽限期，缺省取默认值。
    #[serde(default = "default_startup_grace")]
    startup_grace_ms: u64,
}

// 原始配置文件条目。
#[derive(Deserialize)]
struct RawConfigFile {
    // 配置项标识。
    id: String,
    // 配置展示名称。
    name: String,
    // 配置相对路径。
    path: String,
}

// 健康检查默认间隔：5 秒。
fn default_interval() -> u64 {
    // 返回默认间隔秒数。
    5
}

// 健康检查默认超时：2 秒。
fn default_timeout() -> u64 {
    // 返回默认超时秒数。
    2
}

// 健康检查默认失败阈值：3 次。
fn default_failure_threshold() -> u32 {
    // 返回默认失败阈值。
    3
}

// 健康检查默认启动宽限：60 秒。
fn default_startup_grace() -> u64 {
    // 返回默认宽限毫秒数。
    60_000
}

// 单元测试模块：覆盖解析、路径校验、端口规则与资产选择。
#[cfg(test)]
mod tests {
    // 引入被测模块全部符号。
    use super::*;

    // 服务类 Manifest 样例文本，供多个用例复用。
    const SERVICE_MANIFEST: &str = r#"
[package]
id = "nginx"
name = "Nginx"
category = "service"
schema_version = 1
unknown_field = "ignored"

[[versions]]
version = "1.28.0"

[[versions.assets]]
os = "linux"
arch = "x86_64"
url = "services/nginx/1.28.0/nginx-1.28.0-linux-x86_64.tar.gz"
archive_type = "tar.gz"

[versions.service]
executable = "services/nginx/1.28.0/sbin/nginx"
working_directory = "services/nginx/1.28.0"

[versions.service.commands.start]
type = "process"
args = ["-g", "daemon off;"]

[versions.service.commands.stop]
type = "signal"
signal = "terminate"

[versions.service.health]
type = "http"
port = 8080

[[versions.config_files]]
id = "nginx_conf"
name = "Nginx Configuration"
path = "services/nginx/1.28.0/conf/nginx.conf"
"#;

    // 验证健康检查缺省字段会套用默认值，且进程命令继承服务可执行文件。
    #[test]
    fn parses_and_defaults_health_check() {
        // 解析样例并断言分类为服务。
        let manifest = parse(SERVICE_MANIFEST).unwrap();
        assert_eq!(manifest.package.category, PackageCategory::Service);
        // 取出首个版本与服务定义。
        let version = &manifest.versions[0];
        let service = version.service.as_ref().unwrap();

        // 断言 start 命令为进程型且可执行文件回退到服务主程序。
        let start = &service.commands["start"];
        assert_eq!(start.kind, CommandType::Process);
        assert_eq!(
            start.executable.as_deref(),
            Some("services/nginx/1.28.0/sbin/nginx")
        );

        // 断言健康检查被解析为 HTTP 且各项默认值符合预期。
        let health = service.health.as_ref().unwrap();
        assert_eq!(health.kind, HealthCheckType::Http);
        assert_eq!(health.path.as_deref(), Some("/"));
        assert_eq!(health.interval_secs, 5);
        assert_eq!(health.timeout_secs, 2);
        assert_eq!(health.failure_threshold, 3);
        assert_eq!(health.startup_grace_ms, 60_000);
    }

    // 验证包含 `..` 的可执行文件路径会被拒绝。
    #[test]
    fn rejects_path_traversal() {
        // 构造含父目录跳转的样例。
        let manifest = SERVICE_MANIFEST.replace(
            "services/nginx/1.28.0/sbin/nginx",
            "services/nginx/1.28.0/../../evil",
        );
        // 解析应失败并返回路径穿越错误码。
        let error = parse(&manifest).unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestPathTraversal);
    }

    // 验证路径含 NUL 会被拒绝（P1-9）。
    #[test]
    fn rejects_nul_in_path() {
        // 构造含 NUL 转义的路径样例。
        let manifest = SERVICE_MANIFEST.replace(
            "services/nginx/1.28.0/sbin/nginx",
            "services/nginx/1.28.0/sbin/\\u0000evil",
        );
        // 解析应失败并返回字段非法错误码。
        let error = parse(&manifest).unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestFieldInvalid);
    }

    // 验证片段含盘符冒号会被拒绝（P1-9）。
    #[test]
    fn rejects_colon_in_segment() {
        // 构造含冒号的包 id 样例。
        let manifest = SERVICE_MANIFEST.replace("id = \"nginx\"", "id = \"ng:inx\"");
        // 解析应失败并返回字段非法错误码。
        let error = parse(&manifest).unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestFieldInvalid);
    }

    // 验证 `${...}` 占位符会被拒绝（P1-9，I-05 不做占位符扩展）。
    #[test]
    fn rejects_placeholder_expansion() {
        // 构造含占位符的路径样例。
        let manifest = SERVICE_MANIFEST.replace(
            "services/nginx/1.28.0/sbin/nginx",
            "${PACKAGE_ROOT}/sbin/nginx",
        );
        // 解析应失败并返回占位符不支持错误码。
        let error = parse(&manifest).unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestPlaceholderUnsupported);

        // 注释行中的 `${...}` 不应触发检测。
        let text = format!(
            "{}\n# ${{PACKAGE_ROOT}} 只是注释\n",
            SERVICE_MANIFEST.trim_end()
        );
        // 注释行被跳过，解析应成功。
        assert!(parse(&text).is_ok());
    }

    // 验证文件不存在分流为 MANIFEST.NOT_FOUND（P1-9）。
    #[test]
    fn load_missing_file_reports_not_found() {
        // 指向一个必然不存在的路径。
        let path = std::path::Path::new("definitely-not-a-manifest/DevKit.toml");
        // 加载应失败。
        let error = load(path).unwrap_err();
        // 错误码应为 NOT_FOUND 分流。
        assert_eq!(error.code, ErrorCode::ManifestNotFound);
    }

    // 验证重复版本号会被拒绝。
    #[test]
    fn rejects_duplicate_versions() {
        // 构造两个相同版本的样例。
        let manifest = SERVICE_MANIFEST.replace(
            "version = \"1.28.0\"",
            "version = \"1.28.0\"\n\n[[versions]]\nversion = \"1.28.0\"",
        );
        // 解析应失败并返回版本重复错误码。
        let error = parse(&manifest).unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestVersionDuplicate);
    }

    // 仅声明服务端口的样例，用于验证端口回退与特权端口规则。
    const PORT_MANIFEST: &str = r#"
[package]
id = "web"
name = "Web"
category = "service"
schema_version = 1

[[versions]]
version = "1.0.0"

[versions.service]
executable = "services/web/1.0.0/web"
port = 9090

[versions.service.health]
type = "http"
"#;

    // 验证健康检查未声明端口时会回退到服务端口。
    #[test]
    fn health_port_falls_back_to_service_port() {
        // 以 windows 平台解析，规避特权端口限制。
        let manifest = parse_for_os(PORT_MANIFEST, "windows").unwrap();
        let service = manifest.versions[0].service.as_ref().unwrap();
        // 服务端口与健康检查端口都应等于声明值。
        assert_eq!(service.port, Some(9090));
        assert_eq!(service.health.as_ref().unwrap().port, Some(9090));
    }

    // 验证特权端口在 Linux/macOS 被拒绝、Windows 允许。
    #[test]
    fn privileged_ports_are_platform_specific() {
        // 把端口改为 80 以触发特权端口校验。
        let manifest = PORT_MANIFEST.replace("port = 9090", "port = 80");
        // Windows 下应允许。
        assert!(parse_for_os(&manifest, "windows").is_ok());
        // Linux 下应拒绝。
        let error = parse_for_os(&manifest, "linux").unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestFieldInvalid);
        // macOS 下同样拒绝。
        let error = parse_for_os(&manifest, "macos").unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestFieldInvalid);
    }

    // 验证健康检查完全缺少端口时会被拒绝。
    #[test]
    fn health_without_any_port_is_rejected() {
        // 删除服务端口声明。
        let manifest = PORT_MANIFEST.replace("port = 9090\n", "");
        // 解析应失败并返回健康检查错误码。
        let error = parse_for_os(&manifest, "windows").unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestHealthCheckInvalid);
    }

    // 验证系统名采用精确匹配，不做族级回退。
    #[test]
    fn os_matching_is_exact_without_family_fallback() {
        // 解析样例 Manifest。
        let manifest = parse(SERVICE_MANIFEST).unwrap();
        // 以 ubuntu 匹配 linux 资产应失败。
        let error = select_asset(
            &manifest.versions[0],
            Platform {
                os: "ubuntu",
                arch: "x86_64",
            },
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestAssetNoneMatch);
    }

    // 验证资产缺少 os 字段时会被拒绝。
    #[test]
    fn asset_requires_os() {
        // 移除资产中的 os 声明。
        let manifest = SERVICE_MANIFEST.replace("os = \"linux\"\n", "");
        // 解析应失败并返回字段缺失错误码。
        let error = parse(&manifest).unwrap_err();
        assert_eq!(error.code, ErrorCode::ManifestFieldMissing);
    }

    // 验证架构不匹配时回退到未声明架构的资产。
    #[test]
    fn asset_fallback_prefers_os_match_without_arch() {
        // 构造同时包含带架构与无架构资产的样例。
        let manifest = parse(
            r#"
[package]
id = "tool"
name = "Tool"
category = "sdk"
schema_version = 1

[[versions]]
version = "1.0.0"

[[versions.assets]]
os = "linux"
arch = "x86_64"
url = "sdk/tool/1.0.0/tool-linux-x86_64.tar.gz"
archive_type = "tar.gz"

[[versions.assets]]
os = "linux"
url = "sdk/tool/1.0.0/tool-linux.tar.gz"
archive_type = "tar.gz"
"#,
        )
        .unwrap();

        // 以 aarch64 匹配，应回退到未声明架构的资产。
        let asset = select_asset(
            &manifest.versions[0],
            Platform {
                os: "linux",
                arch: "aarch64",
            },
        )
        .unwrap();
        assert_eq!(asset.arch, None);
        assert_eq!(asset.url, "sdk/tool/1.0.0/tool-linux.tar.gz");
    }
}
