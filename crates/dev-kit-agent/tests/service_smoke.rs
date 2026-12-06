//! 真实服务进程的端到端冒烟：启动 → 运行 → 停止/强制退出 → 事件落库。
//!
//! 所属层：dev-kit-agent 的集成测试，驱动真实 Runtime 与操作系统进程。
//!
//! 覆盖范围：进程真实启动与优雅/强制停止、服务事件写入与协议版本、以及清单相对路径
//! 以仓库根为基准解析的启动路径。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dev_kit_agent::router::ServiceRuntime;
use dev_kit_agent::runtime::Runtime;
use dev_kit_core::database::{Database, ServiceRecord};
use dev_kit_core::domain::{
    DesiredState, Package, PackageCategory, PackageSourceType, PackageVersion,
    PackageVersionStatus, Service, ServiceStatus, Uuid,
};

/// 把系统自带的长时进程复制到指定目录，返回可执行文件路径、OS 标识与启动参数。
fn copy_sleeper_into(directory: &Path) -> (PathBuf, &'static str, String) {
    // 确保目标目录存在。
    std::fs::create_dir_all(directory).unwrap();

    // Windows 下复制 cmd.exe 并用 ping 维持长时间运行。
    #[cfg(windows)]
    {
        // 优先取 COMSPEC，缺失时退回系统默认路径。
        let source = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        // 以固定名 demo.exe 落盘，保证清单路径可预测。
        let target = directory.join("demo.exe");
        std::fs::copy(&source, &target).unwrap();
        // 返回目标路径、平台标识与 TOML 形式的启动参数。
        (
            target,
            "windows",
            r#"args = ["/C", "ping -n 60 127.0.0.1 > NUL"]"#.to_owned(),
        )
    }
    // Unix 下复制 sleep 可执行文件。
    #[cfg(unix)]
    {
        // 在两个常见位置中找出实际存在的 sleep。
        let source = ["/bin/sleep", "/usr/bin/sleep"]
            .iter()
            .map(PathBuf::from)
            .find(|path| path.exists())
            .expect("找不到 sleep 可执行文件");
        // 以固定名 demo 落盘。
        let target = directory.join("demo");
        std::fs::copy(&source, &target).unwrap();
        // 返回目标路径、平台标识与 TOML 形式的启动参数。
        (target, "linux", r#"args = ["60"]"#.to_owned())
    }
}

/// 在数据根下的 services/demo/1.0.0 目录布置长时进程。
fn copy_sleeper(root: &Path) -> (PathBuf, &'static str, String) {
    copy_sleeper_into(&root.join("services/demo/1.0.0"))
}

#[test]
fn real_process_starts_and_stops() {
    // 创建本次用例独占的临时数据根。
    let root = std::env::temp_dir().join(format!("devkit-smoke-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    // 布置可执行文件并取得启动参数。
    let (_executable, os, start_args) = copy_sleeper(&root);

    // 生成各类实体标识，用于填充数据库记录。
    let service_id = Uuid::new_v4();
    let package_id = Uuid::new_v4();
    let version_id = Uuid::new_v4();
    // 按平台选择可执行文件名。
    let executable_name = if cfg!(windows) { "demo.exe" } else { "demo" };
    // 清单相对路径固定为版本目录下。
    let manifest_path = "services/demo/1.0.0/DevKit.toml";
    // 构造含资源声明与进程启动命令的清单文本。
    let manifest = format!(
        r#"
[package]
id = "demo"
name = "Demo"
category = "service"
schema_version = 1

[[versions]]
version = "1.0.0"

[[versions.assets]]
os = "{os}"
url = "services/demo/1.0.0/{executable_name}"
archive_type = "zip"

[versions.service]
executable = "services/demo/1.0.0/{executable_name}"

[versions.service.commands.start]
type = "process"
{start_args}
"#
    );
    std::fs::write(root.join(manifest_path), manifest).unwrap();

    // 打开数据库并写入包、版本与服务三条记录。
    let mut database = Database::open(root.join("database/devkit.db")).unwrap();
    database
        .upsert_package(&Package {
            id: package_id,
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
            platform: os.to_owned(),
            architecture: std::env::consts::ARCH.to_owned(),
            install_path: "services/demo/1.0.0".to_owned(),
            source_type: PackageSourceType::Archive,
            source_id: None,
            manifest_path: Some(manifest_path.to_owned()),
            status: PackageVersionStatus::Installed,
        })
        .unwrap();
    database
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

    // 构建运行时并启动服务。
    let runtime = Runtime::new(database, &root);

    let accepted = runtime.start(service_id).unwrap();
    // 首次启动不应被判为空操作。
    assert!(!accepted.noop);

    // 在 5 秒内轮询等待服务进入运行态并拿到 pid。
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(view) = runtime.service(service_id)
            && view.observed_state == ServiceStatus::Running
            && view.pid.is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // 最终应观察到运行态与 pid。
    let running = runtime.service(service_id).expect("服务应存在");
    assert_eq!(running.observed_state, ServiceStatus::Running);
    assert!(running.pid.is_some());

    // 发起停止请求并在 10 秒内等待收敛到已停止。
    runtime.stop(service_id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stopped = false;
    while Instant::now() < deadline {
        if let Some(view) = runtime.service(service_id)
            && view.observed_state == ServiceStatus::Stopped
        {
            stopped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !stopped {
        // Windows 无控制台进程可能无法响应优雅停止，冒烟允许显式强制退出收尾。
        runtime.force_exit(service_id).unwrap();
        // 强制退出后同样应回到已停止。
        let view = runtime.service(service_id).expect("服务应存在");
        assert_eq!(view.observed_state, ServiceStatus::Stopped);
    }

    // 读取服务事件，确认已落库且带序号与协议版本。
    let events = runtime.service_events(service_id, 50, None).unwrap();
    assert!(!events.events.is_empty());
    assert!(events.events[0].sequence > 0);
    assert_eq!(
        events.events[0].protocol_version,
        dev_kit_core::ipc::PROTOCOL_VERSION
    );

    // 收尾：终止全部受管进程并清理临时目录。
    runtime.terminate_all();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn repository_service_resolves_manifest_paths_against_repository_root() {
    // 创建临时数据根并在仓库路径下布置可执行文件。
    let root = std::env::temp_dir().join(format!("devkit-smoke-repo-{}", Uuid::new_v4()));
    let repository_dir = root.join("repositories/services/demo/1.0.0");
    let (_executable, os, start_args) = copy_sleeper_into(&repository_dir);

    // 按平台选择可执行文件名。
    let executable_name = if cfg!(windows) { "demo.exe" } else { "demo" };
    // 清单中的路径以仓库根为基准，而非数据根。
    let manifest = format!(
        r#"
[package]
id = "demo"
name = "Demo"
category = "service"
schema_version = 1

[[versions]]
version = "1.0.0"

[[versions.assets]]
os = "{os}"
url = "services/demo/1.0.0/{executable_name}"
archive_type = "zip"

[versions.service]
executable = "services/demo/1.0.0/{executable_name}"

[versions.service.commands.start]
type = "process"
{start_args}
"#
    );
    // 清单写在仓库根下的包目录，版本目录自动发现。
    std::fs::write(
        root.join("repositories/services/demo/DevKit.toml"),
        manifest,
    )
    .unwrap();

    // 打开数据库并构建运行时，先通过扫描登记包与版本。
    let database = Database::open(root.join("database/devkit.db")).unwrap();
    let runtime = Runtime::new(database, &root);
    runtime.repositories().unwrap();

    // 从包视图中取出 demo 的 1.0.0 版本标识。
    let version_id = runtime
        .packages(Some(PackageCategory::Service))
        .unwrap()
        .into_iter()
        .find(|package| package.package_id == "demo")
        .expect("扫描后应存在 demo 服务包")
        .versions
        .into_iter()
        .find(|version| version.version == "1.0.0")
        .expect("应存在 1.0.0 版本")
        .id;

    // 另开连接写入一条已停止的服务记录。
    let service_id = Uuid::new_v4();
    let mut database = Database::open(root.join("database/devkit.db")).unwrap();
    database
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
    // 关闭写连接，避免与运行时争用数据库锁。
    drop(database);

    // 启动服务，验证相对路径按仓库根解析成功。
    runtime.start(service_id).unwrap();

    // 在 5 秒内轮询等待运行态与 pid。
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(view) = runtime.service(service_id)
            && view.observed_state == ServiceStatus::Running
            && view.pid.is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // 最终应处于运行态。
    let running = runtime.service(service_id).expect("服务应存在");
    assert_eq!(running.observed_state, ServiceStatus::Running);
    assert!(running.pid.is_some());

    // 收尾：终止全部受管进程并清理临时目录。
    runtime.terminate_all();
    let _ = std::fs::remove_dir_all(&root);
}
