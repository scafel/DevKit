//! 仓库实时扫描：目录枚举、Manifest 校验与缓存写回。
//!
//! 所属层：dev-kit-agent 运行时层的仓库扫描模块，由 `repository.list` 等入口调用。
//!
//! 扫描是权威来源，数据库只保存最近一次扫描结果。每次 `repository.list`
//! 都会对启用的仓库重新扫描；单个包失败只影响该包，整体状态降级为 `partial`。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use dev_kit_core::database::Database;
use dev_kit_core::domain::{
    Package, PackageCategory, PackageSourceType, PackageVersion, PackageVersionStatus, Repository,
    RepositoryScanState, Uuid, now_millis,
};
use dev_kit_core::error::ErrorCode;
use dev_kit_core::manifest;
use serde_json::{Value, json};

use crate::router::BackendError;

/// 单仓库扫描超时（契约 §3.6-9）：超过后停止继续发现并置 partial。
const SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// 并发扫描上限（契约 §3.6-9）：8 包 / 2 线程；当前按 2 工作线程实现。
const SCAN_THREADS: usize = 2;
/// 连续失败达到该次数即标记 stale（契约 §3.6-9）。
const STALE_FAILURE_THRESHOLD: u32 = 3;
/// 距上次成功扫描超过该毫秒数即标记 stale（契约 §3.6-9：7 天）。
const STALE_SUCCESS_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// 阶段一产物：纯文件系统扫描结果，尚未接触数据库（P0-3：扫描不持全局数据库锁）。
pub(crate) struct ScanDraft {
    // 本次扫描时间，写库时回填最近扫描时间。
    now: i64,
    // 目录缺失/非目录时的整体失败状态；None 表示已进入逐包发现。
    hard_state: Option<RepositoryScanState>,
    // 扫描期间收集的逐项错误，供摘要与界面展示。
    errors: Vec<Value>,
    // 已解析、待登记的包列表。
    packages: Vec<PendingPackage>,
}

/// 阶段一解析出的待登记包：Manifest 与逐版本磁盘事实。
struct PendingPackage {
    // 解析后的 Manifest 声明。
    manifest: manifest::Manifest,
    // 首次登记的默认激活版本（目录真实存在的最高版本）。
    default_version: Option<String>,
    // 逐版本的磁盘事实。
    versions: Vec<PendingVersion>,
}

/// 阶段一解析出的单个版本事实。
struct PendingVersion {
    // 清单声明的版本号。
    version: String,
    // 该版本的物理目录。
    version_dir: PathBuf,
    // 版本目录是否真实存在，决定默认激活资格。
    version_exists: bool,
    // 该版本实际采用的清单文件（版本目录内有独立清单时优先）。
    manifest_file: PathBuf,
}

/// 阶段一：纯文件系统扫描（目录枚举、Manifest 发现与解析），不接触数据库。
///
/// 调用方保证本阶段不持有全局数据库锁，避免大目录遍历阻塞其它 IPC 请求（P0-3）。
pub(crate) fn scan_repository_files(repository: &Repository, root: &Path) -> ScanDraft {
    // 把仓库位置解析为绝对路径，相对路径以数据根为基准。
    let location = resolve_location(root, &repository.location);
    // 记录本次扫描时间，用于回写最近扫描时间。
    let now = now_millis();
    // 收集逐包/逐目录的扫描错误，供调用方与界面展示。
    let mut errors: Vec<Value> = Vec::new();
    // 扫描起始时刻，用于 60 秒超时判定（契约 §3.6-9）。
    let started = std::time::Instant::now();

    // 依据目录状态判定是否整体失败。
    let hard_state = if !location.exists() {
        // 目录不存在属于整体失败，记录错误后直接判定 Failed。
        push_error(
            &mut errors,
            &location,
            ErrorCode::RepositoryLocationNotFound,
            "仓库目录不存在",
        );
        Some(RepositoryScanState::Failed)
    } else if !location.is_dir() {
        // 位置存在但不是目录同样无法扫描，判定 Failed。
        push_error(
            &mut errors,
            &location,
            ErrorCode::RepositoryLocationNotDirectory,
            "仓库位置不是目录",
        );
        Some(RepositoryScanState::Failed)
    } else {
        // 目录可用，进入逐包发现。
        None
    };

    // 仅在目录可用时执行两类子目录的发现。
    let mut packages = Vec::new();
    if hard_state.is_none() {
        // 依次发现 SDK 与服务两类子目录；共享 60 秒超时预算。
        for (directory, category) in [
            ("sdk", PackageCategory::Sdk),
            ("services", PackageCategory::Service),
        ] {
            // 超时后停止继续发现，保留已收集结果。
            if started.elapsed() >= SCAN_TIMEOUT {
                push_error(
                    &mut errors,
                    &location,
                    ErrorCode::RepositoryScanPartial,
                    "仓库扫描超过 60 秒超时，结果标记为部分成功",
                );
                break;
            }
            // 单类目录发现出错只记录错误，不影响另一类。
            packages.extend(scan_category_files(
                &location,
                directory,
                category,
                &mut errors,
                started,
            ));
        }
    }

    // 汇总为阶段一产物。
    ScanDraft {
        now,
        hard_state,
        errors,
        packages,
    }
}

/// 阶段二：把扫描结果写入数据库；仅执行数据库操作，不含任何文件/进程 IO（P0-3）。
///
/// 调用方保证持锁期间只做数据库读写，锁区间短到 30 秒请求超时可兑现。
pub(crate) fn commit_scan(
    database: &mut Database,
    repository: &Repository,
    root: &Path,
    draft: &ScanDraft,
) -> Result<Repository, BackendError> {
    // 基于原记录生成待更新的副本，避免直接修改入参。
    let mut updated = repository.clone();
    // 回写本次扫描时间。
    updated.last_scan_at = Some(draft.now);
    // 统计成功登记的包数量。
    let mut package_count = 0u64;
    // 统计成功登记的版本数量。
    let mut version_count = 0u64;

    // 依据目录状态与错误情况推导整体扫描状态。
    let scan_state = match draft.hard_state {
        // 整体失败（目录缺失/非目录）直接沿用阶段一判定。
        Some(state) => state,
        None => {
            // 逐包登记；任一数据库错误按既有语义中止整个扫描。
            for pending in &draft.packages {
                // 写入该包的包记录、版本记录并清理过期版本。
                commit_package(database, repository, root, draft.now, pending, &mut version_count)?;
                // 累计本次扫描的包数量。
                package_count += 1;
            }
            // 无任何错误视为完整扫描，否则降级为部分成功。
            if draft.errors.is_empty() {
                RepositoryScanState::Complete
            } else {
                RepositoryScanState::Partial
            }
        }
    };

    // stale 判定（契约 §3.6-9）：连续 3 次失败，或超过 7 天未成功扫描。
    let (consecutive_failures, last_success_at) =
        read_scan_health(repository, scan_state, draft.now);
    // 满足任一 stale 条件时覆盖状态为 Stale。
    let scan_state = if consecutive_failures >= STALE_FAILURE_THRESHOLD
        || last_success_at.is_some_and(|at| draft.now - at > STALE_SUCCESS_AGE_MS)
    {
        RepositoryScanState::Stale
    } else {
        scan_state
    };

    // 回写整体扫描状态。
    updated.scan_state = scan_state;
    // 回写成功登记的包数量。
    updated.package_count = package_count;
    // 保存本次扫描的统计摘要、错误列表与 stale 计数。
    updated.last_scan_result = Some(json!({
        "packages": package_count,
        "versions": version_count,
        "errors": draft.errors,
        "consecutive_failures": consecutive_failures,
        "last_success_at": last_success_at,
    }));
    // 把最新仓库记录写回数据库，失败时转换为后端错误。
    database
        .upsert_repository(&updated)
        .map_err(|error| BackendError::new(error.code, error.message, false))?;
    Ok(updated)
}

/// 读取并推进扫描健康计数：连续失败次数与最近成功时间（写入 last_scan_result）。
fn read_scan_health(
    repository: &Repository,
    scan_state: RepositoryScanState,
    now: i64,
) -> (u32, Option<i64>) {
    // 从上次扫描结果中读取既有计数。
    let previous_failures = repository
        .last_scan_result
        .as_ref()
        .and_then(|result| result.get("consecutive_failures"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let previous_success = repository
        .last_scan_result
        .as_ref()
        .and_then(|result| result.get("last_success_at"))
        .and_then(Value::as_i64);
    // 本次是否算成功：Complete 或 Partial（有进展即视为成功）。
    let succeeded = matches!(
        scan_state,
        RepositoryScanState::Complete | RepositoryScanState::Partial
    );
    if succeeded {
        // 成功则清零失败计数并刷新最近成功时间。
        (0, Some(now))
    } else {
        // 失败则累加计数，保留上次成功时间。
        (previous_failures.saturating_add(1), previous_success)
    }
}

/// 把扫描摘要追加到应用日志（文件 IO）；调用方保证在数据库锁外调用（P0-3）。
pub(crate) fn log_scan_summary(root: &Path, repository: &Repository, updated: &Repository) {
    // 重新解析仓库位置用于日志展示。
    let location = resolve_location(root, &repository.location);
    // 从扫描结果摘要中读取统计与错误数。
    let (packages, versions, error_count) = updated
        .last_scan_result
        .as_ref()
        .map(|result| {
            // 包数量。
            let packages = result.get("packages").and_then(Value::as_u64).unwrap_or(0);
            // 版本数量。
            let versions = result.get("versions").and_then(Value::as_u64).unwrap_or(0);
            // 错误条数。
            let error_count = result
                .get("errors")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            (packages, versions, error_count)
        })
        .unwrap_or((0, 0, 0));
    // 追加一条应用日志，便于事后追溯扫描结果；失败不影响扫描。
    let _ = dev_kit_core::logging::append_application_log(
        root.join("logs/application"),
        "INFO",
        &format!(
            "仓库扫描 {}：{}，状态 {:?}，包 {}，版本 {}，错误 {}",
            repository.name,
            location.display(),
            updated.scan_state,
            packages,
            versions,
            error_count
        ),
    );
}

/// 阶段一：发现某一分类目录（sdk 或 services）下的全部包目录，产出待登记包。
///
/// 仅做目录枚举与 Manifest 解析，不接触数据库；单包失败只影响该包。
fn scan_category_files(
    location: &Path,
    directory: &str,
    category: PackageCategory,
    errors: &mut Vec<Value>,
    started: std::time::Instant,
) -> Vec<PendingPackage> {
    // 拼出该分类的物理子目录。
    let category_dir = location.join(directory);
    // 分类目录不存在时视为该仓库没有此类包，正常跳过。
    if !category_dir.exists() {
        return Vec::new();
    }

    // 读取分类目录下的全部条目；失败视为仓库不可访问。
    let entries = match std::fs::read_dir(&category_dir) {
        Ok(entries) => entries,
        Err(error) => {
            push_error(
                errors,
                &category_dir,
                ErrorCode::RepositoryAccessDenied,
                format!("无法读取仓库分类目录：{error}"),
            );
            return Vec::new();
        }
    };

    // 收集各条目路径，稍后排序保证扫描顺序稳定。
    let mut package_dirs = Vec::new();
    for entry in entries {
        // 单个条目读取失败只记录错误，不中断其余扫描。
        match entry {
            Ok(entry) => package_dirs.push(entry.path()),
            Err(error) => push_error(
                errors,
                &category_dir,
                ErrorCode::RepositoryScanPartial,
                format!("枚举仓库条目失败：{error}"),
            ),
        }
    }
    // 按路径排序，使发现与数据库写入顺序确定。
    package_dirs.sort();

    // 并发扫描（契约 §3.6-9：上限 2 线程）：共享游标分配包目录。
    let cursor = std::sync::atomic::AtomicUsize::new(0);
    // 各线程局部结果与错误，结束后合并。
    let results: std::sync::Mutex<(Vec<PendingPackage>, Vec<Value>)> =
        std::sync::Mutex::new((Vec::new(), Vec::new()));
    // 用作用域线程保证生命周期安全。
    std::thread::scope(|scope| {
        // 最多 SCAN_THREADS 个工作线程。
        for _ in 0..SCAN_THREADS {
            scope.spawn(|| loop {
                // 超时后各线程停止领取新任务。
                if started.elapsed() >= SCAN_TIMEOUT {
                    break;
                }
                // 原子领取下一个包目录下标。
                let index = cursor.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // 下标耗尽即退出。
                let Some(package_dir) = package_dirs.get(index) else {
                    break;
                };
                // 逐包解析（发现清单、读 Manifest），结果写入共享容器。
                match scan_single_package(package_dir, category) {
                    // 成功则收集待登记包。
                    Ok(Some(pending)) => {
                        if let Ok(mut guard) = results.lock() {
                            guard.0.push(pending);
                        }
                    }
                    // 解析失败收集错误。
                    Ok(None) => {}
                    Err((path, code, message)) => {
                        if let Ok(mut guard) = results.lock() {
                            push_error(&mut guard.1, &path, code, message);
                        }
                    }
                }
            });
        }
    });

    // 合并各线程结果；保持原有排序后的收集顺序不稳定，按包 id 排序稳定输出。
    let (mut pending_packages, local_errors) = results.into_inner().unwrap_or_default();
    // 错误并入调用方容器。
    errors.extend(local_errors);
    // 按包清单 id 排序，保证登记顺序稳定。
    pending_packages.sort_by(|left, right| {
        left.manifest
            .package
            .id
            .cmp(&right.manifest.package.id)
    });
    pending_packages
}

/// 解析单个包目录：符号链接检查、Manifest 发现/加载与版本收集。
fn scan_single_package(
    package_dir: &Path,
    category: PackageCategory,
) -> Result<Option<PendingPackage>, (PathBuf, ErrorCode, String)> {
    // 使用 symlink_metadata 读取以识别符号链接，避免跟随到仓外。
    let metadata = std::fs::symlink_metadata(package_dir).map_err(|error| {
        (
            package_dir.to_path_buf(),
            ErrorCode::RepositoryAccessDenied,
            format!("读取包目录失败：{error}"),
        )
    })?;
    // 符号链接目录存在越界风险，跳过并记录。
    if metadata.file_type().is_symlink() {
        return Err((
            package_dir.to_path_buf(),
            ErrorCode::RepositoryScanPartial,
            "跳过符号链接目录".to_owned(),
        ));
    }
    // 非目录条目（如散落文件）直接忽略。
    if !metadata.is_dir() {
        return Ok(None);
    }

    // 取目录名作为期望的包标识来源。
    let Some(dir_name) = package_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return Ok(None);
    };

    // 优先使用已有 Manifest，缺失时按目录特征尝试自动发现。
    let Some(manifest_path) = find_manifest(package_dir)
        .or_else(|| discover_manifest_quiet(package_dir, &dir_name, category))
    else {
        return Err((
            package_dir.to_path_buf(),
            ErrorCode::RepositoryManifestMissing,
            "包目录缺少 DevKit.toml".to_owned(),
        ));
    };

    // 自动生成的清单仅在未被手工编辑时按目录重建（B1：不覆盖用户编辑）。
    if is_discovered_manifest(&manifest_path) && is_safe_to_refresh(&manifest_path) {
        refresh_discovered_manifest(package_dir, &dir_name, category, &manifest_path);
    }

    // 解析 Manifest；解析失败只影响当前包。
    let manifest = manifest::load(&manifest_path).map_err(|error| {
        (
            manifest_path.clone(),
            error.code,
            error.message,
        )
    })?;

    // 清单声明的分类必须与所在目录一致，防止放错位置。
    if manifest.package.category != category {
        return Err((
            manifest_path.clone(),
            ErrorCode::ManifestCategoryInvalid,
            format!(
                "Manifest 分类 {} 与目录不一致",
                manifest.package.category.as_str()
            ),
        ));
    }
    // 目录名应与 package.id 对应，保证路径可预测。
    if !same_package_id(&dir_name, &manifest.package.id) {
        return Err((
            manifest_path.clone(),
            ErrorCode::RepositoryPackageIdMismatch,
            format!(
                "包目录名 {dir_name} 与 package.id {} 不一致",
                manifest.package.id
            ),
        ));
    }

    // 解析自动生成清单中声明的逐版本根目录。
    let discovered_roots = discovered_version_roots(&manifest_path);
    // 首次登记的默认激活版本取最高版本，而不是清单中的最后一个；
    // 只在目录真实存在的版本中挑选。
    let default_version = manifest
        .versions
        .iter()
        .filter(|entry| {
            version_dir_for(package_dir, &discovered_roots, &entry.version).is_dir()
        })
        .map(|entry| entry.version.clone())
        .max_by(|left, right| compare_version_text(left, right));
    // 逐版本收集磁盘事实，供阶段二登记。
    let versions = manifest
        .versions
        .iter()
        .map(|entry| {
            // 解析该版本对应的物理目录。
            let version_dir = version_dir_for(package_dir, &discovered_roots, &entry.version);
            // 判断目录是否真实存在，决定默认激活资格。
            let version_exists = version_dir.is_dir();
            // 版本目录内若有独立清单则以其为准确认资源声明。
            let manifest_file = find_manifest(&version_dir).unwrap_or_else(|| manifest_path.clone());
            PendingVersion {
                version: entry.version.clone(),
                version_dir,
                version_exists,
                manifest_file,
            }
        })
        .collect();

    // 返回待登记包。
    Ok(Some(PendingPackage {
        manifest,
        default_version,
        versions,
    }))
}

/// 发现并生成 Manifest；并发路径下错误由调用方按包收集。
fn discover_manifest_quiet(
    package_dir: &Path,
    dir_name: &str,
    category: PackageCategory,
) -> Option<PathBuf> {
    // 目标文件已存在时绝不覆盖（B1）。
    let path = package_dir.join("DevKit.toml");
    if path.exists() {
        return Some(path);
    }
    // 按分类执行对应的版本发现逻辑。
    let versions = match category {
        PackageCategory::Sdk => discover_sdk_versions(package_dir),
        PackageCategory::Service => discover_service_versions(package_dir),
    };
    // 无法识别任何版本时不生成清单。
    let content = render_discovered_manifest(package_dir, dir_name, category, &versions)?;
    // 写入成功返回路径，失败视为无清单。
    std::fs::write(&path, content).ok().map(|_| path)
}

/// 阶段二：把单个待登记包写入数据库（包记录、逐版本记录与过期版本清理）。
#[allow(clippy::too_many_arguments)]
fn commit_package(
    database: &mut Database,
    repository: &Repository,
    root: &Path,
    now: i64,
    pending: &PendingPackage,
    version_count: &mut u64,
) -> Result<(), BackendError> {
    // 取清单声明的包标识与展示名。
    let manifest = &pending.manifest;
    // 查询该仓库下是否已存在同 id 的包记录，用于复用主键与创建时间。
    let existing = database
        .get_package_by_source_and_id(repository.id, &manifest.package.id)
        .map_err(|error| BackendError::new(error.code, error.message, false))?;
    // 已存在则沿用原主键，否则生成新主键。
    let package_id = existing
        .as_ref()
        .map(|package| package.id)
        .unwrap_or_else(Uuid::new_v4);
    // 已存在则保留原创建时间，否则以本次扫描时间为准。
    let created_at = existing
        .as_ref()
        .map(|package| package.created_at)
        .unwrap_or(now);
    // 写入/更新包记录，名称与分类以清单为准。
    database
        .upsert_package(&Package {
            id: package_id,
            source_id: Some(repository.id),
            package_id: manifest.package.id.clone(),
            display_name: manifest.package.name.clone(),
            category: manifest.package.category,
            created_at,
            updated_at: now,
        })
        .map_err(|error| BackendError::new(error.code, error.message, false))?;

    // 当前包在库中尚无任何版本记录时视为首次扫描。
    let known_versions = database
        .list_package_versions()
        .map_err(|error| BackendError::new(error.code, error.message, false))?;
    // 以包标识过滤，判断是否首次登记。
    let first_scan = !known_versions
        .iter()
        .any(|version| version.package_id == manifest.package.id);
    // 逐版本登记并维护激活状态。
    for version_entry in &pending.versions {
        // 查询同平台同架构下的既有版本记录，用于延续状态与主键。
        let previous = database
            .get_package_version_by_key(
                &manifest.package.id,
                &version_entry.version,
                std::env::consts::OS,
                std::env::consts::ARCH,
            )
            .map_err(|error| BackendError::new(error.code, error.message, false))?;
        // 保留已有激活状态，避免每次扫描把全部版本重置为已安装。
        let status = match previous.as_ref().map(|version| version.status) {
            Some(status) => status,
            None if first_scan
                && version_entry.version_exists
                && pending.default_version.as_deref() == Some(version_entry.version.as_str()) =>
            {
                PackageVersionStatus::Installed
            }
            _ => PackageVersionStatus::Available,
        };
        // 已存在版本沿用原主键，否则生成新主键。
        let version_id = previous
            .as_ref()
            .map(|version| version.id)
            .unwrap_or_else(Uuid::new_v4);
        // 写入/更新版本记录，平台与架构取当前运行环境。
        database
            .upsert_package_version(&PackageVersion {
                id: version_id,
                package_id: manifest.package.id.clone(),
                version: version_entry.version.clone(),
                platform: std::env::consts::OS.to_owned(),
                architecture: std::env::consts::ARCH.to_owned(),
                install_path: relative_path(root, &version_entry.version_dir),
                source_type: PackageSourceType::Local,
                source_id: Some(repository.id.to_string()),
                manifest_path: Some(relative_path(root, &version_entry.manifest_file)),
                status,
            })
            .map_err(|error| BackendError::new(error.code, error.message, false))?;
        // 累计本次扫描的版本数量。
        *version_count += 1;
    }
    // 清理已从目录中消失的旧版本记录。
    prune_stale_versions(database, &manifest.package.id, &manifest.versions);
    Ok(())
}

/// 在目录内查找标准命名的 Manifest 文件。
fn find_manifest(directory: &Path) -> Option<PathBuf> {
    ["DevKit.toml", "dev-kit.toml"]
        .into_iter()
        .map(|name| directory.join(name))
        .find(|path| path.is_file())
}

/// 自动生成的最小 Manifest 首行标记：包目录本身即版本目录（扁平布局）。
const FLAT_LAYOUT_MARKER: &str = "# devkit:flat-layout";
/// 自动生成的最小 Manifest 首行标记：版本根位于包目录下的指定子目录。
const DISCOVERED_ROOT_PREFIX: &str = "# devkit:discovered-root=";
/// 自动生成的最小 Manifest 首行标记：按包目录下的版本子目录登记。
const DISCOVERED_MARKER: &str = "# devkit:discovered";
/// 自动生成 Manifest 的内容哈希行前缀：哈希匹配才允许重建（B1 不覆盖用户编辑）。
const CONTENT_HASH_PREFIX: &str = "# devkit:gen-hash=";

/// 判断清单是否由目录发现流程自动生成（以便识别可重建范围）。
fn is_discovered_manifest(manifest_path: &Path) -> bool {
    // 读取首行标记；读不到时按用户清单处理。
    let Some(first) = first_manifest_line(manifest_path) else {
        return false;
    };
    // 三种自动生成标记任一命中即视为自动生成。
    first == FLAT_LAYOUT_MARKER
        || first == DISCOVERED_MARKER
        || first.starts_with(DISCOVERED_ROOT_PREFIX)
}

/// 计算生成清单正文的 FNV-1a 哈希（十进制），供 B1 编辑检测。
fn content_hash(body: &str) -> u64 {
    // FNV-1a 64 位：简单、无依赖、足够检测人为编辑。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in body.as_bytes() {
        // 逐字节异或后乘以 FNV 质数。
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 判断自动生成清单是否可安全重建：含哈希行且哈希匹配正文（用户未手工编辑）。
fn is_safe_to_refresh(manifest_path: &Path) -> bool {
    // 读取全文；失败视为不可重建。
    let Ok(text) = std::fs::read_to_string(manifest_path) else {
        return false;
    };
    // 查找哈希行；缺失说明是旧版生成文件或用户删掉了哈希，按 B1 不覆盖。
    let mut recorded: Option<u64> = None;
    // 正文不含首行标记与哈希行（与 with_content_hash 的入参一致）。
    let mut body = String::new();
    // 跳过首行标记后再收集正文。
    let mut lines = text.lines();
    // 首行是布局/发现标记，单独消费。
    let _marker = lines.next();
    for line in lines {
        // 哈希行单独提取，不进入正文。
        if let Some(value) = line.trim().strip_prefix(CONTENT_HASH_PREFIX) {
            recorded = value.trim().parse().ok();
            continue;
        }
        // 其余行构成正文（保留原样含换行）。
        body.push_str(line);
        body.push('\n');
    }
    // 无有效哈希记录时拒绝重建。
    let Some(recorded) = recorded else {
        return false;
    };
    // 哈希匹配说明正文未被手工编辑，允许重建。
    content_hash(body.trim_end_matches('\n')) == recorded
}

/// 为生成清单正文附加哈希行（首行标记之后）。
fn with_content_hash(marker_line: &str, body: &str) -> String {
    // 组装：首行标记 + 哈希行 + 正文。
    format!(
        "{marker_line}\n{CONTENT_HASH_PREFIX}{}\n{body}",
        content_hash(body.trim_end_matches('\n'))
    )
}

/// 读取清单首行并去除首尾空白。
fn first_manifest_line(manifest_path: &Path) -> Option<String> {
    std::fs::read_to_string(manifest_path)
        .ok()
        .and_then(|text| text.lines().next().map(str::trim).map(str::to_owned))
}

/// 自动生成 Manifest 中的逐版本根目录声明：`# devkit:version-root=<版本>=<相对目录>`。
const VERSION_ROOT_PREFIX: &str = "# devkit:version-root=";

/// 解析自动生成 Manifest 声明的版本根；空键 `""` 表示所有版本共用同一根目录。
fn discovered_version_roots(manifest_path: &Path) -> HashMap<String, PathBuf> {
    // 结果表：版本号 → 相对根目录。
    let mut roots = HashMap::new();
    // 读取整个清单文本；读取失败返回空表。
    let Ok(text) = std::fs::read_to_string(manifest_path) else {
        return roots;
    };
    // 取行迭代器，先单独处理首行布局标记。
    let mut lines = text.lines();
    // 依据首行标记确定默认版本根。
    match lines.next().map(str::trim) {
        Some(FLAT_LAYOUT_MARKER) => {
            // 扁平布局下包目录本身即版本根。
            roots.insert(String::new(), PathBuf::from("."));
        }
        Some(first) => {
            // 显式声明根目录时记录为默认根，供所有版本共享。
            if let Some(root) = first.strip_prefix(DISCOVERED_ROOT_PREFIX) {
                roots.insert(String::new(), PathBuf::from(root));
            }
        }
        None => return roots,
    }
    // 逐行解析逐版本根目录声明。
    for line in text.lines() {
        // 非版本根声明的行直接跳过。
        let Some(rest) = line.trim().strip_prefix(VERSION_ROOT_PREFIX) else {
            continue;
        };
        // 按等号切分为版本号与相对目录。
        if let Some((version, root)) = rest.split_once('=') {
            roots.insert(version.trim().to_owned(), PathBuf::from(root.trim()));
        }
    }
    roots
}

/// 按发现标记解析某版本的目录。
fn version_dir_for(package_dir: &Path, roots: &HashMap<String, PathBuf>, version: &str) -> PathBuf {
    // 优先取该版本专属根，缺失时回退到默认根。
    let root = roots.get(version).or_else(|| roots.get(""));
    match root {
        // “.” 表示包目录本身即版本目录。
        Some(root) if root == Path::new(".") => package_dir.to_path_buf(),
        // 其他相对根拼接在包目录下。
        Some(root) => package_dir.join(root),
        // 未声明时按版本号同名子目录推断。
        None => package_dir.join(version),
    }
}

/// 版本号自然比较：数字段按数值比较，其余按字典序。
fn compare_version_text(left: &str, right: &str) -> std::cmp::Ordering {
    // 把版本串按非字母数字字符切分为可比片段。
    let segments = |text: &str| {
        text.split(|character: char| !character.is_ascii_alphanumeric())
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // 分别切分两侧版本串。
    let left = segments(left);
    let right = segments(right);
    // 逐段比较，遇到差异立即返回结果。
    for (left_segment, right_segment) in left.iter().zip(right.iter()) {
        // 两侧都能解析为数字时按数值比较，否则按字典序。
        let ordering = match (left_segment.parse::<u64>(), right_segment.parse::<u64>()) {
            (Ok(left_number), Ok(right_number)) => left_number.cmp(&right_number),
            _ => left_segment.cmp(right_segment),
        };
        // 该段存在差异即确定整体顺序。
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    // 前缀相同时段数更多者视为更大。
    left.len().cmp(&right.len())
}

/// 已存在的自动生成清单按目录重建；保留用户手工创建的清单不动。
fn refresh_discovered_manifest(
    package_dir: &Path,
    dir_name: &str,
    category: PackageCategory,
    manifest_path: &Path,
) {
    // 按分类执行对应的版本发现逻辑。
    let versions = match category {
        PackageCategory::Sdk => discover_sdk_versions(package_dir),
        PackageCategory::Service => discover_service_versions(package_dir),
    };
    // 生成新的清单内容；调用方已确认可安全重建（B1）。
    if let Some(content) = render_discovered_manifest(package_dir, dir_name, category, &versions) {
        let _ = std::fs::write(manifest_path, content);
    }
}

/// SDK 目录发现：识别 JDK（直接展开或嵌套）与 Node，版本号优先取目录内版本信息。
fn discover_sdk_versions(package_dir: &Path) -> Vec<(String, Option<String>)> {
    // 包目录本身即 SDK 根时按扁平布局登记。
    if is_sdk_root(package_dir) {
        // 优先读取目录内版本信息，其次从目录名推断，最后退回 unknown。
        let version = sdk_version(package_dir).unwrap_or_else(|| {
            package_dir
                .file_name()
                .and_then(|name| version_from_text(&name.to_string_lossy()))
                .unwrap_or_else(|| "unknown".to_owned())
        });
        return vec![(version, Some(".".to_owned()))];
    }

    // 扫描一层子目录，识别其中可作为 SDK 根的目录。
    let nested: Vec<(String, String)> = subdirectories(package_dir)
        .into_iter()
        .filter(|(_, path)| is_sdk_root(path))
        .map(|(name, path)| {
            // 版本号取目录内声明，其次从子目录名推断，最后用目录名兜底。
            let version = sdk_version(&path)
                .or_else(|| version_from_text(&name))
                .unwrap_or_else(|| name.clone());
            (version, name)
        })
        .collect();
    // 存在可识别的嵌套 SDK 时逐项返回，子目录名作为版本根。
    if !nested.is_empty() {
        return nested
            .into_iter()
            .map(|(version, root)| (version, Some(root)))
            .collect();
    }
    // 兜底：仅按版本号命名的子目录视为版本（根目录留空表示由渲染阶段推断）。
    version_subdirectories(package_dir)
        .into_iter()
        .map(|version| (version, None))
        .collect()
}

/// SDK 目录特征：JDK/Node、`bin/` 布局，或根目录直接放置可执行文件（如 PHP）。
fn is_sdk_root(directory: &Path) -> bool {
    is_jdk(directory)
        || is_node(directory)
        || has_bin_directory(directory)
        || has_root_executable(directory)
}

/// `bin/` 下存在文件，覆盖 mvn/gradle 等以脚本作为入口的 SDK。
fn has_bin_directory(directory: &Path) -> bool {
    std::fs::read_dir(directory.join("bin"))
        .map(|entries| {
            // 只要 bin 下存在任意普通文件即认为符合 SDK 布局。
            entries
                .filter_map(Result::ok)
                .any(|entry| entry.path().is_file())
        })
        .unwrap_or(false)
}

/// 根目录直接存在可执行文件，覆盖 php.exe、python.exe、dotnet.exe 等布局。
fn has_root_executable(directory: &Path) -> bool {
    // 允许的无后缀可执行文件名（Windows 下另有 .exe 判定）。
    const NAMES: &[&str] = &[
        "php", "python", "python3", "perl", "ruby", "go", "cargo", "rustc", "dotnet", "javac",
    ];
    // 目录不可读时视为不符合特征。
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    // 任一普通文件满足 .exe 或已知名字即命中。
    entries.filter_map(Result::ok).any(|entry| {
        // 跳过子目录等非普通文件。
        if !entry.path().is_file() {
            return false;
        }
        // 统一转小写以便大小写不敏感匹配。
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        name.ends_with(".exe") || NAMES.contains(&name.as_str())
    })
}

/// Node 目录特征：根目录或 `bin/` 下存在 node 可执行文件。
fn is_node(directory: &Path) -> bool {
    ["node.exe", "bin/node.exe", "bin/node"]
        .iter()
        .any(|relative| directory.join(relative).is_file())
}

/// 能从目录内读取到明确版本号的 SDK（当前为 JDK 的 release 声明）。
fn sdk_version(directory: &Path) -> Option<String> {
    jdk_version(directory)
}

/// Service 目录发现：版本子目录、直接展开或嵌套一层的服务目录均可识别，不猜测启动命令。
fn discover_service_versions(package_dir: &Path) -> Vec<(String, Option<String>)> {
    // 先取一层子目录，用于识别嵌套服务版本。
    let subdirs = subdirectories(package_dir);
    // 子目录中形如服务的目录各自登记为版本。
    let nested: Vec<(String, String)> = subdirs
        .iter()
        .filter(|(_, path)| looks_like_service(path))
        .map(|(name, _)| {
            // 版本号优先从目录名提取，提取不到则沿用目录名。
            let version = version_from_text(name).unwrap_or_else(|| name.clone());
            (version, name.clone())
        })
        .collect();
    // 命中嵌套服务时逐项返回，子目录名作为版本根。
    if !nested.is_empty() {
        return nested
            .into_iter()
            .map(|(version, root)| (version, Some(root)))
            .collect();
    }
    // 包目录自身即服务根时按扁平布局登记。
    if looks_like_service(package_dir) {
        // 用目录名推断版本，缺失时记为 unknown。
        let name = package_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let version = version_from_text(&name).unwrap_or_else(|| "unknown".to_owned());
        return vec![(version, Some(".".to_owned()))];
    }
    // 仅存在版本号命名的空目录（尚未解压内容）时也登记为可用版本。
    version_subdirectories(package_dir)
        .into_iter()
        .map(|version| (version.clone(), Some(version)))
        .collect()
}

/// 服务目录特征：存在 `bin` 且其中有可执行文件。
fn looks_like_service(directory: &Path) -> bool {
    // 定位 bin 子目录。
    let bin = directory.join("bin");
    // 目录不可读时视为不符合特征。
    let Ok(entries) = std::fs::read_dir(bin) else {
        return false;
    };
    // bin 下存在任意普通文件即认为像服务目录。
    entries
        .filter_map(Result::ok)
        .any(|entry| entry.path().is_file())
}

/// 从目录/压缩包名中提取第一个版本号（如 `mysql-9.7.0-winx64` → `9.7.0`）。
fn version_from_text(text: &str) -> Option<String> {
    // 累积当前连续的数字与点号片段。
    let mut current = String::new();
    // 末尾补一个空格，确保最后一段也能被结算。
    for character in text.chars().chain(std::iter::once(' ')) {
        // 数字与点号属于版本候选字符，继续累积。
        if character.is_ascii_digit() || character == '.' {
            current.push(character);
            continue;
        }
        // 去掉首尾多余的点号后校验候选。
        let candidate = current.trim_matches('.');
        // 候选需同时含点号与数字，才认定为合法版本号。
        if candidate.contains('.') && candidate.chars().any(|c| c.is_ascii_digit()) {
            return Some(candidate.to_owned());
        }
        // 未命中则清空缓冲，开始下一段。
        current.clear();
    }
    None
}

/// JDK 目录特征：存在 java 可执行文件，或 release 文件能解析出版本。
fn is_jdk(directory: &Path) -> bool {
    ["bin/java.exe", "bin/java"]
        .iter()
        .any(|relative| directory.join(relative).is_file())
        || std::fs::read_to_string(directory.join("release"))
            .ok()
            .and_then(|text| parse_java_release_version(&text))
            .is_some()
}

/// 读取 JDK release 文件解析版本号。
fn jdk_version(directory: &Path) -> Option<String> {
    std::fs::read_to_string(directory.join("release"))
        .ok()
        .and_then(|text| parse_java_release_version(&text))
}

/// 从 release 文件内容中提取 `JAVA_VERSION` 并清理为纯版本号。
fn parse_java_release_version(release: &str) -> Option<String> {
    // 逐行查找版本声明行。
    release.lines().find_map(|line| {
        // 只处理 JAVA_VERSION= 开头的内容。
        let value = line.trim().strip_prefix("JAVA_VERSION=")?;
        // 去掉引号与空白，仅保留版本允许的字符。
        let value: String = value
            .trim()
            .trim_matches('"')
            .chars()
            .filter(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '+')
            })
            .collect();
        // 清理后非空才作为有效版本返回。
        (!value.is_empty()).then_some(value)
    })
}

/// 删除已从目录中消失的旧版本记录，避免重扫后界面出现重复/过期的版本行；
/// 若删完后没有任何激活版本，则重新激活剩余的最高版本。
fn prune_stale_versions(
    database: &mut Database,
    package_id: &str,
    manifest_versions: &[dev_kit_core::manifest::VersionEntry],
) {
    // 本次清单中仍存在的版本集合，用于判定过期记录。
    let keep: HashSet<&str> = manifest_versions
        .iter()
        .map(|entry| entry.version.as_str())
        .collect();
    // 读取全部版本快照；失败时直接放弃清理。
    let Ok(versions) = database.list_package_versions() else {
        return;
    };
    // 仅处理当前平台与架构下的记录。
    let platform = std::env::consts::OS;
    let architecture = std::env::consts::ARCH;
    // 标记是否仍有激活版本。
    let mut has_installed = false;
    // 收集清理后保留的版本，供后续重新激活。
    let mut remaining = Vec::new();
    // 遍历属于该包的版本记录。
    for version in versions
        .into_iter()
        .filter(|version| version.package_id == package_id)
    {
        // 清单中仍有的版本保留，并同步激活标记。
        if keep.contains(version.version.as_str()) {
            if version.status == PackageVersionStatus::Installed {
                has_installed = true;
            }
            remaining.push(version);
            continue;
        }
        // 激活版本可能被服务记录引用，保留不删，交由用户重新激活后再清理。
        if version.status == PackageVersionStatus::Installed {
            has_installed = true;
            continue;
        }
        // 过期且未激活的记录直接删除，忽略删除失败。
        let _ = database.delete_package_version(version.id);
    }
    // 仍有激活版本时无需补选。
    if has_installed {
        return;
    }
    // 否则在当前平台架构下挑选最高版本重新激活。
    if let Some(best) = remaining
        .into_iter()
        .filter(|version| version.platform == platform && version.architecture == architecture)
        .max_by(|left, right| compare_version_text(&left.version, &right.version))
    {
        let _ = database.set_package_version_status(best.id, PackageVersionStatus::Installed);
    }
}

/// 列出目录下的一层子目录，按名称排序。
fn subdirectories(directory: &Path) -> Vec<(String, PathBuf)> {
    // 目录不可读时返回空列表。
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    // 仅保留子目录，并记录名称与完整路径。
    let mut items: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, entry.path())
        })
        .collect();
    // 排序保证结果顺序稳定。
    items.sort();
    items
}

/// 只接受形如版本号的子目录名（以数字开头），避免把普通子目录当成版本。
fn version_subdirectories(directory: &Path) -> Vec<String> {
    subdirectories(directory)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| {
            // 要求数字开头、不含 ..，且只含版本允许的字符。
            name.starts_with(|character: char| character.is_ascii_digit())
                && !name.contains("..")
                && name.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '+')
                })
        })
        .collect()
}

/// 依据发现的版本列表渲染最小 Manifest 文本；无版本时返回 None。
fn render_discovered_manifest(
    package_dir: &Path,
    id: &str,
    category: PackageCategory,
    versions: &[(String, Option<String>)],
) -> Option<String> {
    // 没有任何版本可登记时不生成清单。
    if versions.is_empty() {
        return None;
    }
    // 逐段拼接清单正文（不含首行标记与哈希行）。
    let mut body = String::new();
    // 单版本且根为“.”时采用扁平布局标记。
    let flat = versions.len() == 1 && versions[0].1.as_deref() == Some(".");
    // 写入说明注释，表明该文件由发现流程生成。
    body.push_str("# 由 DevKit 目录发现自动生成；不搬移任何文件。\n");
    // 为每个非扁平版本写入版本根声明。
    for (version, root) in versions {
        if let Some(root) = root
            && root != "."
        {
            body.push_str(&format!(
                "{VERSION_ROOT_PREFIX}{}={}\n",
                version.trim(),
                root.trim()
            ));
        }
    }
    // 写入 package 段落，id 与展示名做 TOML 转义。
    body.push_str(&format!(
        "[package]\nid = \"{}\"\nname = \"{}\"\ncategory = \"{}\"\nschema_version = 1\n",
        toml_escape(id),
        toml_escape(&display_name(id)),
        category.as_str()
    ));
    // 预先构建版本号到根目录的映射，供推导 bin_path 使用。
    let roots: HashMap<String, PathBuf> = versions
        .iter()
        .filter_map(|(version, root)| {
            root.as_ref()
                .map(|root| (version.clone(), PathBuf::from(root)))
        })
        .collect();
    // 逐个版本写出 versions 段落。
    for (version, _) in versions {
        body.push_str(&format!(
            "\n[[versions]]\nversion = \"{}\"\n",
            toml_escape(version)
        ));
        // SDK 额外登记可直接加入 PATH 的目录。
        if category == PackageCategory::Sdk {
            let root = version_dir_for(package_dir, &roots, version);
            if let Some(bin_path) = sdk_bin_path(&root) {
                body.push_str(&format!("bin_path = \"{}\"\n", toml_escape(&bin_path)));
            }
        }
    }
    // 首行标记 + 内容哈希 + 正文（B1：哈希用于识别用户是否手工编辑）。
    let marker = if flat {
        FLAT_LAYOUT_MARKER
    } else {
        DISCOVERED_MARKER
    };
    Some(with_content_hash(marker, &body))
}

/// 自动生成的 SDK 清单中登记可直接加入 PATH 的目录（相对版本根）。
fn sdk_bin_path(root: &Path) -> Option<String> {
    // 存在 bin 目录时以 bin 作为入口目录。
    if has_bin_directory(root) {
        return Some("bin".to_owned());
    }
    // 可执行文件直接位于根目录时以“.”作为入口目录。
    if has_root_executable(root) {
        return Some(".".to_owned());
    }
    None
}

/// 把常见包 id 转为更友好的展示名。
fn display_name(id: &str) -> String {
    // 按小写 id 匹配已知展示名，未知时原样返回。
    match id.to_ascii_lowercase().as_str() {
        "java" => "Java".to_owned(),
        "mysql" => "MySQL".to_owned(),
        _ => id.to_owned(),
    }
}

/// 转义 TOML 基本字符串中的反斜杠与双引号。
fn toml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 比较目录名与包 id 是否一致；Windows 下大小写不敏感。
fn same_package_id(directory: &str, package_id: &str) -> bool {
    if cfg!(windows) {
        // Windows 文件系统大小写不敏感，忽略大小写比较。
        directory.eq_ignore_ascii_case(package_id)
    } else {
        // 其他平台要求完全一致。
        directory == package_id
    }
}

/// 把仓库位置解析为绝对路径；相对路径以数据根为基准。
pub(crate) fn resolve_location(root: &Path, location: &str) -> PathBuf {
    // 先按原样构造路径。
    let path = PathBuf::from(location);
    // 绝对路径直接使用，相对路径拼接到数据根下。
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

/// 计算相对数据根且使用正斜杠的路径字符串，用于跨平台持久化。
fn relative_path(root: &Path, path: &Path) -> String {
    // 能在数据根下剥离前缀则转为相对路径，否则沿用原路径。
    let relative = path.strip_prefix(root).unwrap_or(path);
    // 统一分隔符为“/”，避免平台差异。
    let text = relative.to_string_lossy().replace('\\', "/");
    if text.is_empty() {
        ".".to_owned()
    } else {
        text
    }
}

/// 追加一条结构化扫描错误，供摘要与界面展示。
fn push_error(errors: &mut Vec<Value>, path: &Path, code: ErrorCode, message: impl Into<String>) {
    // 以路径、稳定错误码与描述三元组记录错误。
    errors.push(json!({
        "path": path.to_string_lossy(),
        "code": code.as_str(),
        "message": message.into(),
    }));
}
