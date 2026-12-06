//! 仓库实时扫描、包视图与版本切换的端到端测试。
//!
//! 所属层：dev-kit-agent 的集成测试，直接驱动 Runtime 与真实数据库。
//!
//! 覆盖范围：仓库扫描与包版本登记、首次扫描的默认激活规则、仅在停止时允许切换服务版本、
//! 无清单目录的 SDK/服务自动发现、重扫保留激活状态、清单缺失时的 partial 与目录缺失时的 failed。

use std::path::{Path, PathBuf};

use dev_kit_agent::router::{OutputStream, ServiceRuntime};
use dev_kit_agent::runtime::Runtime;
use dev_kit_core::database::{Database, ServiceRecord};
use dev_kit_core::domain::{
    DesiredState, EventSeverity, PackageCategory, PackageVersionStatus, Repository,
    RepositoryScanState, Service, ServiceEvent, ServiceEventType, ServiceStatus, Uuid,
};
use dev_kit_core::error::ErrorCode;

/// 创建本次测试独占的临时数据根目录。
fn temp_root() -> PathBuf {
    // 用随机标识拼出唯一目录名，避免用例间互相污染。
    let root = std::env::temp_dir().join(format!("devkit-catalog-{}", Uuid::new_v4()));
    // 确保目录存在。
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// 在指定路径写入包含两个版本的最小服务/SDK 清单。
fn write_manifest(path: &Path, category: &str, id: &str, name: &str) {
    // 必要时先创建父目录。
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    // 构造带 1.0.0 与 2.0.0 两个版本的清单文本。
    let manifest = format!(
        r#"
[package]
id = "{id}"
name = "{name}"
category = "{category}"
schema_version = 1

[[versions]]
version = "1.0.0"

[[versions]]
version = "2.0.0"
"#
    );
    // 写入清单文件。
    std::fs::write(path, manifest).unwrap();
}

/// 在数据根下布置一个服务包与一个 SDK 包，均含两个版本目录。
fn seed_repository(root: &Path) {
    // 写入 demo 服务清单。
    write_manifest(
        &root.join("repositories/services/demo/DevKit.toml"),
        "service",
        "demo",
        "Demo",
    );
    // 创建两个服务版本目录。
    std::fs::create_dir_all(root.join("repositories/services/demo/1.0.0")).unwrap();
    std::fs::create_dir_all(root.join("repositories/services/demo/2.0.0")).unwrap();

    // 写入 tool SDK 清单。
    write_manifest(
        &root.join("repositories/sdk/tool/DevKit.toml"),
        "sdk",
        "tool",
        "Tool",
    );
    // 创建两个 SDK 版本目录。
    std::fs::create_dir_all(root.join("repositories/sdk/tool/1.0.0")).unwrap();
    std::fs::create_dir_all(root.join("repositories/sdk/tool/2.0.0")).unwrap();
}

#[test]
fn scans_repository_and_returns_package_versions() {
    // 准备工作目录与仓库内容。
    let root = temp_root();
    seed_repository(&root);

    // 打开数据库并构建运行时。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);

    // 触发扫描并读取仓库列表。
    let repositories = runtime.repositories().unwrap();
    // 应发现默认仓库且扫描完整成功。
    assert_eq!(repositories.len(), 1);
    assert_eq!(repositories[0].scan_state, RepositoryScanState::Complete);
    // 服务与 SDK 各计一个包。
    assert_eq!(repositories[0].package_count, 2);

    // 只查询服务类包。
    let services = runtime.packages(Some(PackageCategory::Service)).unwrap();
    // 应恰好发现 demo 服务及两个版本。
    assert_eq!(services.len(), 1);
    assert_eq!(services[0].package_id, "demo");
    assert_eq!(services[0].versions.len(), 2);
    // 首次扫描只把最高版本设为激活，其余保持未激活，避免每次扫描重置切换结果。
    let installed: Vec<_> = services[0]
        .versions
        .iter()
        .filter(|version| version.status == PackageVersionStatus::Installed)
        .collect();
    // 只允许一个激活版本，且为最高版本 2.0.0。
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].version, "2.0.0");
    assert_eq!(services[0].current_version.as_deref(), Some("2.0.0"));

    // 读取 SDK 包视图。
    let sdk = runtime.packages(Some(PackageCategory::Sdk)).unwrap();
    assert_eq!(sdk.len(), 1);
    // 取出 1.0.0 版本的标识用于后续切换。
    let first = sdk[0]
        .versions
        .iter()
        .find(|version| version.version == "1.0.0")
        .unwrap()
        .id;

    // 切换到 1.0.0 并校验当前版本变更。
    let activated = runtime.activate_package_version("tool", first).unwrap();
    assert_eq!(activated.current_version.as_deref(), Some("1.0.0"));
    // 原默认激活的 2.0.0 应回落为可用未激活。
    let second = activated
        .versions
        .iter()
        .find(|version| version.version == "2.0.0")
        .unwrap();
    assert_eq!(second.status, PackageVersionStatus::Available);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn switches_service_version_only_when_stopped() {
    // 准备工作目录与仓库内容。
    let root = temp_root();
    seed_repository(&root);

    // 打开数据库并构建运行时，先完成一次扫描。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 取出 demo 服务包视图。
    let package = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "demo")
        .unwrap();
    // 记录两个版本的标识，供后续切换使用。
    let first = package
        .versions
        .iter()
        .find(|version| version.version == "1.0.0")
        .unwrap()
        .id;
    let second = package
        .versions
        .iter()
        .find(|version| version.version == "2.0.0")
        .unwrap()
        .id;

    // 生成服务标识，并另开数据库连接写入运行态服务记录。
    let service_id = Uuid::new_v4();
    let mut writer = Database::open(root.join("database/devkit.db")).unwrap();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: service_id,
                package_version_id: first,
                desired_state: DesiredState::Running,
                observed_state: ServiceStatus::Running,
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

    // 运行中的服务不允许切换版本，应返回非法状态迁移错误。
    let error = runtime
        .switch_service_version(service_id, second)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ServiceInvalidStateTransition);

    // 把服务观测态更新为已停止。
    writer
        .update_service_runtime(
            service_id,
            ServiceStatus::Stopped,
            None,
            None,
            None,
            None,
            2,
        )
        .unwrap();

    // 停止后再切换应成功并指向 2.0.0。
    let switched = runtime.switch_service_version(service_id, second).unwrap();
    assert_eq!(switched.version, "2.0.0");
    assert_eq!(switched.package_version_id, second);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

/// 写入带环境变量声明的清单（SDK 或 Service 各一个版本）。
fn write_env_manifest(path: &Path, category: &str, id: &str, name: &str, env_name: &str) {
    // 必要时先创建父目录。
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    // 版本目录前缀：sdk/<id>/<version> 或 services/<id>/<version>。
    let prefix = if category == "sdk" {
        format!("sdk/{id}/1.0.0")
    } else {
        format!("services/{id}/1.0.0")
    };
    // 构造带 environment 段的单版本清单；path 项须带版本前缀（validate_inside）。
    let manifest = format!(
        r#"
[package]
id = "{id}"
name = "{name}"
category = "{category}"
schema_version = 1

[[versions]]
version = "1.0.0"
bin_path = "bin"

[versions.environment]
{env_name} = "{prefix}"

[[versions.environment.path]]
value = "{prefix}/bin"
"#
    );
    // 写入清单文件。
    std::fs::write(path, manifest).unwrap();
}

// P1-7/B4：environment 报告中 SDK 条目 batch=true，服务条目 batch=false。
#[test]
fn environment_report_marks_sdk_batch_and_service_non_batch() {
    // 准备数据根：SDK 与 Service 各一个带环境声明的包。
    let root = temp_root();
    write_env_manifest(
        &root.join("repositories/sdk/tool/DevKit.toml"),
        "sdk",
        "tool",
        "Tool",
        "TOOL_HOME",
    );
    std::fs::create_dir_all(root.join("repositories/sdk/tool/1.0.0/bin")).unwrap();
    write_env_manifest(
        &root.join("repositories/services/demo/DevKit.toml"),
        "service",
        "demo",
        "Demo",
        "DEMO_HOME",
    );
    std::fs::create_dir_all(root.join("repositories/services/demo/1.0.0/bin")).unwrap();

    // 打开数据库并构建运行时，完成扫描。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 取出 demo 服务包的 1.0.0 版本标识，插入服务记录使其进入环境清单。
    let package = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "demo")
        .unwrap();
    let version_id = package.versions[0].id;
    let service_id = Uuid::new_v4();
    let mut writer = Database::open(root.join("database/devkit.db")).unwrap();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: service_id,
                package_version_id: version_id,
                desired_state: DesiredState::Stopped,
                observed_state: ServiceStatus::Stopped,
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

    // 读取环境报告。
    let report = runtime.environment().unwrap();
    // DevKit_ROOT 应可批量写入。
    let devkit_root = report
        .entries
        .iter()
        .find(|entry| entry.name == "DevKit_ROOT")
        .expect("应包含 DevKit_ROOT");
    assert!(devkit_root.batch);
    // SDK 变量 TOOL_HOME 应可批量写入（B4）。
    let tool_home = report
        .entries
        .iter()
        .find(|entry| entry.name == "TOOL_HOME")
        .expect("应包含 TOOL_HOME");
    assert!(tool_home.batch, "SDK 条目必须可批量写入");
    // 服务变量 DEMO_HOME 不可批量写入（B4）。
    let demo_home = report
        .entries
        .iter()
        .find(|entry| entry.name == "DEMO_HOME")
        .expect("应包含 DEMO_HOME");
    assert!(!demo_home.batch, "服务条目不得进入批量写入");
    // 服务的 PATH 条目同样不可批量。
    let service_path = report
        .entries
        .iter()
        .filter(|entry| entry.name == "PATH" && !entry.batch)
        .count();
    assert!(service_path > 0, "服务 PATH 条目应标记为不可批量");

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn discovers_flat_jdk_without_manifest() {
    // 准备数据根并在 sdk/java 下放置扁平 JDK 布局。
    let root = temp_root();
    let java = root.join("repositories/sdk/java");
    std::fs::create_dir_all(java.join("bin")).unwrap();
    // 伪造 java 可执行文件与 release 版本声明。
    std::fs::write(java.join("bin/java.exe"), b"").unwrap();
    std::fs::write(java.join("release"), "JAVA_VERSION=\"17.0.2\"\n").unwrap();

    // 打开数据库并构建运行时。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    // 触发扫描，应自动生成清单。
    runtime.repositories().unwrap();

    // 自动生成的清单文件应存在且带扁平布局标记。
    let manifest = java.join("DevKit.toml");
    assert!(manifest.is_file());
    assert!(
        std::fs::read_to_string(&manifest)
            .unwrap()
            .starts_with("# devkit:flat-layout")
    );

    // 查询 SDK 包视图应发现 java。
    let sdk = runtime.packages(Some(PackageCategory::Sdk)).unwrap();
    let package = sdk
        .into_iter()
        .find(|package| package.package_id == "java")
        .expect("应发现 java SDK");
    // 展示名、版本与激活状态均应符合预期。
    assert_eq!(package.display_name, "Java");
    assert_eq!(package.versions.len(), 1);
    assert_eq!(package.versions[0].version, "17.0.2");
    assert_eq!(package.versions[0].status, PackageVersionStatus::Installed);
    // 安装路径指向扁平布局的包目录本身。
    assert_eq!(package.versions[0].install_path, "repositories/sdk/java");

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn discovers_nested_jdk_and_service_versions() {
    // 布置嵌套 JDK 目录（包目录下再分版本目录）。
    let root = temp_root();
    let java = root.join("repositories/sdk/java/jdk-17.0.0.1");
    std::fs::create_dir_all(java.join("bin")).unwrap();
    std::fs::write(java.join("bin/java.exe"), b"").unwrap();
    std::fs::write(java.join("release"), "JAVA_VERSION=\"17.0.0.1\"\n").unwrap();

    // 布置仅有版本号命名的 mysql 服务目录。
    let mysql = root.join("repositories/services/mysql/9.7.0");
    std::fs::create_dir_all(&mysql).unwrap();
    std::fs::write(mysql.join("mysqld.exe"), b"").unwrap();

    // 打开数据库并构建运行时，执行扫描。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 自动生成的 java 清单应登记发现标记与版本根声明。
    let java_manifest = root.join("repositories/sdk/java/DevKit.toml");
    let manifest_text = std::fs::read_to_string(&java_manifest).unwrap();
    assert!(manifest_text.starts_with("# devkit:discovered"));
    assert!(manifest_text.contains("# devkit:version-root=17.0.0.1=jdk-17.0.0.1"));
    // 包视图中的版本与安装路径应指向嵌套目录。
    let sdk = runtime.packages(Some(PackageCategory::Sdk)).unwrap();
    let java_package = sdk
        .into_iter()
        .find(|package| package.package_id == "java")
        .expect("应发现嵌套 JDK");
    assert_eq!(java_package.versions[0].version, "17.0.0.1");
    assert_eq!(
        java_package.versions[0].install_path,
        "repositories/sdk/java/jdk-17.0.0.1"
    );

    // 自动生成的 mysql 清单应落在包目录下。
    assert!(
        root.join("repositories/services/mysql/DevKit.toml")
            .is_file()
    );
    // 服务列表应登记 mysql，版本取目录名且默认未运行。
    let services = runtime.list_services();
    let mysql_service = services
        .iter()
        .find(|service| service.package_id == "mysql")
        .expect("应登记 mysql 服务");
    assert_eq!(mysql_service.version, "9.7.0");
    assert_eq!(mysql_service.observed_state, ServiceStatus::Stopped);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rescan_preserves_activation_and_refreshes_discovered_versions() {
    // 准备工作目录并完成首次扫描。
    let root = temp_root();
    seed_repository(&root);
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 找到 tool SDK 并手动激活 1.0.0。
    let tool = runtime
        .packages(Some(PackageCategory::Sdk))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "tool")
        .unwrap();
    let first = tool
        .versions
        .iter()
        .find(|version| version.version == "1.0.0")
        .unwrap()
        .id;
    runtime.activate_package_version("tool", first).unwrap();

    // 重新扫描不得把激活状态重置回最高版本。
    runtime.repositories().unwrap();
    // 重扫后当前版本仍应保持 1.0.0。
    let tool = runtime
        .packages(Some(PackageCategory::Sdk))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "tool")
        .unwrap();
    assert_eq!(tool.current_version.as_deref(), Some("1.0.0"));

    // 自动生成的清单在新增版本目录后应随扫描更新，无需手改 toml。
    std::fs::create_dir_all(root.join("repositories/services/auto/1.0.0")).unwrap();
    runtime.repositories().unwrap();
    // 新增目录应触发 auto 服务清单自动生成。
    assert!(
        root.join("repositories/services/auto/DevKit.toml")
            .is_file()
    );
    // 再补一个更高版本目录并重扫。
    std::fs::create_dir_all(root.join("repositories/services/auto/2.0.0")).unwrap();
    runtime.repositories().unwrap();
    // auto 服务应登记两个版本。
    let auto = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "auto")
        .expect("应发现 auto 服务");
    assert_eq!(auto.versions.len(), 2);
    // 新版本被自动发现，但不应悄悄替换已激活版本。
    assert_eq!(auto.current_version.as_deref(), Some("1.0.0"));
    // 新版本应保持未激活的可用状态。
    assert_eq!(
        auto.versions
            .iter()
            .find(|version| version.version == "2.0.0")
            .unwrap()
            .status,
        PackageVersionStatus::Available
    );

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn scan_marks_partial_when_package_manifest_is_missing() {
    // 准备仓库后额外放一个无清单的包目录。
    let root = temp_root();
    seed_repository(&root);
    std::fs::create_dir_all(root.join("repositories/services/broken")).unwrap();

    // 打开数据库并构建运行时，执行扫描。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);

    // 扫描应降级为 partial，其余正常包仍被登记。
    let repositories = runtime.repositories().unwrap();
    assert_eq!(repositories[0].scan_state, RepositoryScanState::Partial);
    assert_eq!(repositories[0].package_count, 2);
    // 摘要中应至少包含一条错误。
    let result = repositories[0].last_scan_result.as_ref().unwrap();
    assert!(!result["errors"].as_array().unwrap().is_empty());

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn scan_marks_failed_when_location_is_missing() {
    // 准备数据根并手动插入一个指向不存在目录的仓库。
    let root = temp_root();
    let mut database = Database::open(root.join("database/devkit.db")).unwrap();
    database
        .upsert_repository(&Repository {
            id: Uuid::new_v4(),
            name: "missing".to_owned(),
            location: "missing-repository".to_owned(),
            enabled: true,
            scan_state: RepositoryScanState::Complete,
            last_scan_at: None,
            last_scan_result: None,
            package_count: 0,
            created_at: 1,
        })
        .unwrap();

    // 扫描后整体状态应为 failed，包数量归零。
    let runtime = Runtime::new(database, &root);
    let repositories = runtime.repositories().unwrap();
    assert_eq!(repositories[0].scan_state, RepositoryScanState::Failed);
    assert_eq!(repositories[0].package_count, 0);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bootstrap_verifies_residual_pids_and_marks_unknown() {
    // 准备工作目录与仓库内容。
    let root = temp_root();
    seed_repository(&root);

    // 第一阶段：构建运行时并扫描，登记包与版本。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();
    // 取服务类包任一版本标识，供服务记录外键使用。
    let version_id = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()[0]
        .versions[0]
        .id;
    // 释放运行时，关闭数据库连接。
    drop(runtime);

    // 第二阶段：直接写入三条残留服务记录。
    let mut writer = Database::open(root.join("database/devkit.db")).unwrap();
    // 身份不一致的残留 pid（用测试进程自身 pid 保证进程存在，P0-1 拒绝误杀）。
    let mismatch_id = Uuid::new_v4();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: mismatch_id,
                package_version_id: version_id,
                desired_state: DesiredState::Running,
                observed_state: ServiceStatus::Running,
                pid: Some(std::process::id()),
                process_started_at: Some(1),
                process_identity: Some("bogus-identity".to_owned()),
                last_exit_code: None,
                updated_at: 1,
            },
            manifest_port: None,
            health: None,
        })
        .unwrap();
    // 无身份记录的残留 pid，无法核验。
    let missing_id = Uuid::new_v4();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: missing_id,
                package_version_id: version_id,
                desired_state: DesiredState::Running,
                observed_state: ServiceStatus::Running,
                pid: Some(std::process::id()),
                process_started_at: Some(1),
                process_identity: None,
                last_exit_code: None,
                updated_at: 1,
            },
            manifest_port: None,
            health: None,
        })
        .unwrap();
    // 无 pid 的运行中服务：不属残留，保持不变。
    let clean_id = Uuid::new_v4();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: clean_id,
                package_version_id: version_id,
                desired_state: DesiredState::Running,
                observed_state: ServiceStatus::Running,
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
    // 释放写入连接。
    drop(writer);

    // 第三阶段：重建运行时（模拟 Agent 重启），触发残留 pid 逐条核验。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);

    // 身份不一致的服务应被置 Unknown（不发信号、不误杀）。
    assert_eq!(
        runtime.service(mismatch_id).unwrap().observed_state,
        ServiceStatus::Unknown
    );
    // 无身份记录的服务同样置 Unknown。
    assert_eq!(
        runtime.service(missing_id).unwrap().observed_state,
        ServiceStatus::Unknown
    );
    // 无 pid 的服务不受核验影响。
    assert_eq!(
        runtime.service(clean_id).unwrap().observed_state,
        ServiceStatus::Running
    );

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn switch_version_promotes_target_with_single_active_swap() {
    // 准备工作目录与仓库内容。
    let root = temp_root();
    seed_repository(&root);

    // 打开数据库并构建运行时，先完成一次扫描。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 取出 demo 服务包的两个版本标识。
    let package = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "demo")
        .unwrap();
    // 1.0.0 为 available，2.0.0 为 installed（首次扫描默认激活最高版本）。
    let first = package
        .versions
        .iter()
        .find(|version| version.version == "1.0.0")
        .unwrap()
        .id;
    let second = package
        .versions
        .iter()
        .find(|version| version.version == "2.0.0")
        .unwrap()
        .id;

    // 写入停止状态的服务记录，绑定 2.0.0。
    let service_id = Uuid::new_v4();
    let mut writer = Database::open(root.join("database/devkit.db")).unwrap();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: service_id,
                package_version_id: second,
                desired_state: DesiredState::Stopped,
                observed_state: ServiceStatus::Stopped,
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
    drop(writer);

    // 切换到 available 的 1.0.0 应成功（E4：接受 installed|available 并互换激活）。
    let switched = runtime.switch_service_version(service_id, first).unwrap();
    assert_eq!(switched.version, "1.0.0");
    assert_eq!(switched.package_version_id, first);

    // 单激活互换：1.0.0 置 installed，2.0.0 回 available。
    let package = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "demo")
        .unwrap();
    let first_status = package
        .versions
        .iter()
        .find(|version| version.id == first)
        .unwrap()
        .status;
    let second_status = package
        .versions
        .iter()
        .find(|version| version.id == second)
        .unwrap()
        .status;
    assert_eq!(first_status, PackageVersionStatus::Installed);
    assert_eq!(second_status, PackageVersionStatus::Available);

    // 再切回 2.0.0（此时为 available）应同样成功，验证双向可切换。
    let switched = runtime
        .switch_service_version(service_id, second)
        .unwrap();
    assert_eq!(switched.version, "2.0.0");

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn switch_version_rejects_missing_version_directory() {
    // 准备工作目录与仓库内容。
    let root = temp_root();
    seed_repository(&root);

    // 打开数据库并构建运行时，先完成一次扫描。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 取出 demo 服务包的 1.0.0 版本标识。
    let package = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "demo")
        .unwrap();
    let first = package
        .versions
        .iter()
        .find(|version| version.version == "1.0.0")
        .unwrap()
        .id;
    let second = package
        .versions
        .iter()
        .find(|version| version.version == "2.0.0")
        .unwrap()
        .id;

    // 写入停止状态的服务记录，绑定 2.0.0。
    let service_id = Uuid::new_v4();
    let mut writer = Database::open(root.join("database/devkit.db")).unwrap();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: service_id,
                package_version_id: second,
                desired_state: DesiredState::Stopped,
                observed_state: ServiceStatus::Stopped,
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
    drop(writer);

    // 删除 1.0.0 版本目录（不触发重扫，保留版本记录）。
    std::fs::remove_dir_all(root.join("repositories/services/demo/1.0.0")).unwrap();

    // 切换到目录缺失的 1.0.0 应被拒绝。
    let error = runtime.switch_service_version(service_id, first).unwrap_err();
    assert_eq!(error.code, ErrorCode::ServiceNotInstalled);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn get_output_requires_existing_service() {
    // 准备工作目录与仓库内容。
    let root = temp_root();
    seed_repository(&root);

    // 打开数据库并构建运行时。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);

    // 未知服务读取输出应返回 NOT_FOUND（P1-3，契约 §3.15）。
    let error = runtime
        .output(Uuid::new_v4(), OutputStream::Both, 10)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ServiceNotFound);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn service_events_reports_precise_has_more() {
    // 准备工作目录与仓库内容。
    let root = temp_root();
    seed_repository(&root);

    // 打开数据库并构建运行时，先完成一次扫描。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 取出 demo 服务包的 2.0.0 版本标识。
    let package = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "demo")
        .unwrap();
    let second = package
        .versions
        .iter()
        .find(|version| version.version == "2.0.0")
        .unwrap()
        .id;

    // 写入服务记录与 3 条事件。
    let service_id = Uuid::new_v4();
    let mut writer = Database::open(root.join("database/devkit.db")).unwrap();
    writer
        .upsert_service(&ServiceRecord {
            service: Service {
                id: service_id,
                package_version_id: second,
                desired_state: DesiredState::Stopped,
                observed_state: ServiceStatus::Stopped,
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
    // 追加 3 条测试事件。
    for index in 0..3 {
        writer
            .append_event(&ServiceEvent {
                id: Uuid::new_v4(),
                service_id,
                package_version_id: second,
                event_type: ServiceEventType::StateChanged,
                severity: EventSeverity::Info,
                timestamp: 1_700_000_000_000 + index,
                message: format!("event-{index}"),
                exit_code: None,
                details: None,
            })
            .unwrap();
    }
    drop(writer);

    // limit=3 时恰好取完全部事件，has_more 应为 false（P1-3 精确判断）。
    let page = runtime.service_events(service_id, 3, None).unwrap();
    assert_eq!(page.events.len(), 3);
    assert!(!page.has_more);

    // limit=2 时还有更早的历史，has_more 应为 true。
    let page = runtime.service_events(service_id, 2, None).unwrap();
    assert_eq!(page.events.len(), 2);
    assert!(page.has_more);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

// P1-6/B1：用户手工编辑自动生成清单后，重扫不得覆盖（契约 §3.6-2）。
#[test]
fn rescan_does_not_overwrite_user_edited_discovered_manifest() {
    // 布置可被自动发现的服务版本目录。
    let root = temp_root();
    std::fs::create_dir_all(root.join("repositories/services/auto/1.0.0")).unwrap();
    // 首次扫描生成清单。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();
    // 清单应存在且为自动生成。
    let manifest_path = root.join("repositories/services/auto/DevKit.toml");
    assert!(manifest_path.is_file());
    // 用户手工编辑：追加一行注释（保留首行标记与哈希行，正文被改动）。
    let original = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::write(&manifest_path, format!("{original}\n# user-edited\n")).unwrap();
    // 新增版本目录后重扫。
    std::fs::create_dir_all(root.join("repositories/services/auto/2.0.0")).unwrap();
    runtime.repositories().unwrap();
    // 用户编辑应保留，不被重建覆盖。
    let after = std::fs::read_to_string(&manifest_path).unwrap();
    assert!(
        after.contains("# user-edited"),
        "用户手工编辑的清单不得被扫描覆盖"
    );

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}

// P1-6：连续失败 3 次后仓库标记 stale（契约 §3.6-9）。
#[test]
fn scan_marks_stale_after_three_consecutive_failures() {
    // 插入一个位置持续缺失的仓库。
    let root = temp_root();
    let mut database = Database::open(root.join("database/devkit.db")).unwrap();
    let repo_id = Uuid::new_v4();
    database
        .upsert_repository(&Repository {
            id: repo_id,
            name: "missing".to_owned(),
            location: "missing-repository".to_owned(),
            enabled: true,
            scan_state: RepositoryScanState::Complete,
            last_scan_at: None,
            last_scan_result: None,
            package_count: 0,
            created_at: 1,
        })
        .unwrap();
    let runtime = Runtime::new(database, &root);

    // 前两次失败仍为 failed，未达阈值。
    let repositories = runtime.repositories().unwrap();
    assert_eq!(repositories[0].scan_state, RepositoryScanState::Failed);
    let repositories = runtime.repositories().unwrap();
    assert_eq!(repositories[0].scan_state, RepositoryScanState::Failed);
    // 第三次连续失败达到阈值，标记 stale。
    let repositories = runtime.repositories().unwrap();
    assert_eq!(repositories[0].scan_state, RepositoryScanState::Stale);

    // 清理临时目录。
    let _ = std::fs::remove_dir_all(&root);
}
