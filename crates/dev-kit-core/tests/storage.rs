//! 存储层集成测试。
//!
//! 通过内存数据库覆盖服务、事件、操作记录、环境变量、包版本与仓库的读写，
//! 用于验证 `database` 模块与领域模型之间的契约；不依赖真实磁盘或 UI。

// 被测数据库接口与领域/清单类型。
use dev_kit_core::database::{Database, ServiceRecord};
use dev_kit_core::domain::{
    DesiredState, EnvironmentEntry, EnvironmentScope, EventSeverity, OperationRecord,
    OperationStatus, OperationType, Package, PackageCategory, PackageSourceType, PackageVersion,
    PackageVersionStatus, Repository, RepositoryScanState, Service, ServiceEvent, ServiceEventType,
    ServiceStatus, Uuid,
};
use dev_kit_core::manifest::{HealthCheck, HealthCheckType};

// 向数据库写入一个包及其已安装版本，返回两者的 UUID 供测试复用。
fn seed_package(database: &mut Database) -> (Uuid, Uuid) {
    // 生成包主键。
    let package_id = Uuid::new_v4();
    // 生成版本主键。
    let version_id = Uuid::new_v4();
    // 写入包级缓存记录。
    database
        .upsert_package(&Package {
            id: package_id,
            source_id: None,
            package_id: "nginx".to_owned(),
            display_name: "Nginx".to_owned(),
            category: PackageCategory::Service,
            created_at: 1,
            updated_at: 1,
        })
        .unwrap();
    // 写入已安装的包版本记录。
    database
        .upsert_package_version(&PackageVersion {
            id: version_id,
            package_id: "nginx".to_owned(),
            version: "1.28.0".to_owned(),
            platform: "windows".to_owned(),
            architecture: "x86_64".to_owned(),
            install_path: "services/nginx/1.28.0".to_owned(),
            source_type: PackageSourceType::Archive,
            source_id: None,
            manifest_path: Some("services/nginx/1.28.0/DevKit.toml".to_owned()),
            status: PackageVersionStatus::Installed,
        })
        .unwrap();
    // 返回包与版本主键。
    (package_id, version_id)
}

#[test]
fn stores_services_with_manifest_port_and_health() {
    // 打开全新的内存数据库。
    let mut database = Database::open_in_memory().unwrap();
    // 准备一个已安装的包版本。
    let (_, version_id) = seed_package(&mut database);

    // 生成服务主键。
    let service_id = Uuid::new_v4();
    // 构造带清单端口与健康检查的服务记录。
    let record = ServiceRecord {
        service: Service {
            id: service_id,
            package_version_id: version_id,
            desired_state: DesiredState::Running,
            observed_state: ServiceStatus::Running,
            pid: Some(4321),
            process_started_at: Some(10),
            process_identity: Some("identity".to_owned()),
            last_exit_code: None,
            updated_at: 20,
        },
        manifest_port: Some(9090),
        health: Some(HealthCheck {
            kind: HealthCheckType::Http,
            port: Some(9090),
            path: Some("/health".to_owned()),
            interval_secs: 5,
            timeout_secs: 2,
            failure_threshold: 3,
            startup_grace_ms: 60_000,
        }),
    };
    // 写入服务记录。
    database.upsert_service(&record).unwrap();

    // 按主键读回服务，应完整一致。
    let loaded = database.get_service(service_id).unwrap().unwrap();
    // 校验读回结果与写入值完全相同。
    assert_eq!(loaded, record);

    // 读取带包信息的服务列表。
    let details = database.list_service_details().unwrap();
    // 列表中应只有一条记录。
    assert_eq!(details.len(), 1);
    // 展示名应来自包缓存。
    assert_eq!(details[0].display_name, "Nginx");
    // 版本号应来自包版本。
    assert_eq!(details[0].version, "1.28.0");
    // 清单端口应被保留。
    assert_eq!(details[0].record.manifest_port, Some(9090));

    // 更新服务的运行期状态。
    database
        .update_service_runtime(
            service_id,
            ServiceStatus::Stopped,
            None,
            None,
            None,
            Some(0),
            30,
        )
        .unwrap();
    // 重新读取以确认更新生效。
    let updated = database.get_service(service_id).unwrap().unwrap();
    // 观测状态应变为已停止。
    assert_eq!(updated.service.observed_state, ServiceStatus::Stopped);
    // 退出码应记录为 0。
    assert_eq!(updated.service.last_exit_code, Some(0));
}

#[test]
fn appends_events_with_monotonic_sequence() {
    // 打开全新的内存数据库。
    let mut database = Database::open_in_memory().unwrap();
    // 准备一个已安装的包版本。
    let (_, version_id) = seed_package(&mut database);

    // 生成服务主键。
    let service_id = Uuid::new_v4();
    // 写入一个处于启动中的服务。
    database
        .upsert_service(&ServiceRecord {
            service: Service {
                id: service_id,
                package_version_id: version_id,
                desired_state: DesiredState::Running,
                observed_state: ServiceStatus::Starting,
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

    // 连续追加两条事件，验证序号单调递增。
    for message in ["first", "second"] {
        // 写入一条状态变化事件。
        database
            .append_event(&ServiceEvent {
                id: Uuid::new_v4(),
                service_id,
                package_version_id: version_id,
                event_type: ServiceEventType::StateChanged,
                severity: EventSeverity::Info,
                timestamp: 1,
                message: message.to_owned(),
                exit_code: None,
                details: None,
            })
            .unwrap();
    }

    // 读取全部事件。
    let all = database.events_since(0, 10).unwrap();
    // 应得到两条事件。
    assert_eq!(all.len(), 2);
    // 第一条序号应为 1。
    assert_eq!(all[0].0, 1);
    // 第二条序号应为 2。
    assert_eq!(all[1].0, 2);
    // 最新序号应为 2。
    assert_eq!(database.latest_sequence().unwrap(), 2);

    // 从序号 1 之后补拉，应只剩第二条。
    let after_first = database.events_since(1, 10).unwrap();
    // 结果条数应为 1。
    assert_eq!(after_first.len(), 1);
    // 内容应为 second。
    assert_eq!(after_first[0].1.message, "second");

    // 按服务查询历史事件，应按时间倒序返回。
    let history = database.service_events(service_id, 10, None).unwrap();
    // 最新一条应为 second。
    assert_eq!(history[0].1.message, "second");
}

#[test]
fn updates_service_runtime_and_event_in_one_transaction() {
    // 打开全新的内存数据库。
    let mut database = Database::open_in_memory().unwrap();
    // 准备一个已安装的包版本。
    let (_, version_id) = seed_package(&mut database);

    // 生成服务主键。
    let service_id = Uuid::new_v4();
    // 写入一个处于运行中的服务。
    database
        .upsert_service(&ServiceRecord {
            service: Service {
                id: service_id,
                package_version_id: version_id,
                desired_state: DesiredState::Running,
                observed_state: ServiceStatus::Running,
                pid: Some(100),
                process_started_at: Some(5),
                process_identity: Some("identity".to_owned()),
                last_exit_code: None,
                updated_at: 1,
            },
            manifest_port: None,
            health: None,
        })
        .unwrap();

    // 同事务更新状态并写入退出事件。
    let sequence = database
        .update_service_runtime_with_event(
            service_id,
            ServiceStatus::Failed,
            None,
            None,
            None,
            Some(1),
            20,
            Some(&ServiceEvent {
                id: Uuid::new_v4(),
                service_id,
                package_version_id: version_id,
                event_type: ServiceEventType::StateChanged,
                severity: EventSeverity::Error,
                timestamp: 20,
                message: "服务进程已退出".to_owned(),
                exit_code: Some(1),
                details: None,
            }),
        )
        .unwrap();
    // 应返回首个事件序号。
    assert_eq!(sequence, Some(1));

    // 状态与进程信息应同时生效。
    let loaded = database.get_service(service_id).unwrap().unwrap();
    // 观测状态应变为失败。
    assert_eq!(loaded.service.observed_state, ServiceStatus::Failed);
    // 进程信息应被清空。
    assert_eq!(loaded.service.pid, None);
    // 退出码应记录为 1。
    assert_eq!(loaded.service.last_exit_code, Some(1));
    // 事件应与状态同批落库。
    let events = database.events_since(0, 10).unwrap();
    // 事件条数应为 1。
    assert_eq!(events.len(), 1);
    // 事件内容应与写入一致。
    assert_eq!(events[0].1.message, "服务进程已退出");

    // 目标服务不存在时应报 StorageNotFound 且不写事件。
    let missing = Uuid::new_v4();
    // 调用应返回错误。
    let error = database
        .update_service_runtime_with_event(
            missing,
            ServiceStatus::Stopped,
            None,
            None,
            None,
            None,
            30,
            Some(&ServiceEvent {
                id: Uuid::new_v4(),
                service_id: missing,
                package_version_id: version_id,
                event_type: ServiceEventType::StateChanged,
                severity: EventSeverity::Info,
                timestamp: 30,
                message: "不应落库".to_owned(),
                exit_code: None,
                details: None,
            }),
        )
        .unwrap_err();
    // 错误码应为 StorageNotFound。
    assert_eq!(
        error.code,
        dev_kit_core::error::ErrorCode::StorageNotFound
    );
    // 事务应回滚，事件总数仍为 1。
    assert_eq!(database.events_since(0, 10).unwrap().len(), 1);
}

#[test]
fn stores_operations_and_environment_entries() {
    // 打开全新的内存数据库。
    let mut database = Database::open_in_memory().unwrap();
    // 准备一个已安装的包版本。
    let (_, version_id) = seed_package(&mut database);

    // 生成操作主键。
    let operation_id = Uuid::new_v4();
    // 写入一条运行中的服务启动操作。
    database
        .insert_operation(&OperationRecord {
            id: operation_id,
            operation_type: OperationType::ServiceStart,
            status: OperationStatus::Running,
            service_id: None,
            started_at: 1,
            finished_at: None,
            error_code: None,
            error_message: None,
        })
        .unwrap();

    // 按主键读回操作记录。
    let operation = database.get_operation(operation_id).unwrap().unwrap();
    // 操作类型应为服务启动。
    assert_eq!(operation.operation_type, OperationType::ServiceStart);
    // 状态应为运行中。
    assert_eq!(operation.status, OperationStatus::Running);

    // 把操作更新为成功并写入结束时间。
    database
        .update_operation_status(
            operation_id,
            OperationStatus::Succeeded,
            Some(2),
            None,
            None,
        )
        .unwrap();
    // 重新读取以确认更新。
    let operation = database.get_operation(operation_id).unwrap().unwrap();
    // 状态应变为成功。
    assert_eq!(operation.status, OperationStatus::Succeeded);
    // 结束时间应记录为 2。
    assert_eq!(operation.finished_at, Some(2));

    // 写入一条项目级环境变量。
    database
        .insert_environment_entry(&EnvironmentEntry {
            id: Uuid::new_v4(),
            package_version_id: version_id,
            scope: EnvironmentScope::Project,
            variable_name: "NGINX_HOME".to_owned(),
            value: "services/nginx/1.28.0".to_owned(),
            managed_by_app: true,
            created_at: 1,
        })
        .unwrap();
    // 读取该版本的环境变量列表。
    let entries = database.list_environment_entries(version_id).unwrap();
    // 应只有一条记录。
    assert_eq!(entries.len(), 1);
    // 变量名应正确。
    assert_eq!(entries[0].variable_name, "NGINX_HOME");

    // 删除项目级环境变量并确认删除条数。
    let removed = database
        .delete_environment_entries(version_id, EnvironmentScope::Project)
        .unwrap();
    // 应恰好删除一条。
    assert_eq!(removed, 1);
}

#[test]
fn lists_packages_and_versions_and_switches_service_version() {
    // 打开全新的内存数据库。
    let mut database = Database::open_in_memory().unwrap();
    // 准备首个包版本。
    let (package_uuid, version_id) = seed_package(&mut database);

    // 生成第二个版本主键。
    let second_version = Uuid::new_v4();
    // 写入第二个可用版本。
    database
        .upsert_package_version(&PackageVersion {
            id: second_version,
            package_id: "nginx".to_owned(),
            version: "1.29.0".to_owned(),
            platform: "windows".to_owned(),
            architecture: "x86_64".to_owned(),
            install_path: "services/nginx/1.29.0".to_owned(),
            source_type: PackageSourceType::Local,
            source_id: None,
            manifest_path: Some("services/nginx/1.29.0/DevKit.toml".to_owned()),
            status: PackageVersionStatus::Available,
        })
        .unwrap();

    // 列出包，应只有一个包。
    let packages = database.list_packages().unwrap();
    // 包数量应为 1。
    assert_eq!(packages.len(), 1);
    // 包主键应与写入时一致。
    assert_eq!(packages[0].id, package_uuid);

    // 列出版本，应包含两个版本。
    let versions = database.list_package_versions().unwrap();
    // 版本数量应为 2。
    assert_eq!(versions.len(), 2);

    // 按四元组键查询版本，应命中首个版本。
    let by_key = database
        .get_package_version_by_key("nginx", "1.28.0", "windows", "x86_64")
        .unwrap()
        .unwrap();
    // 版本主键应与首个版本一致。
    assert_eq!(by_key.id, version_id);

    // 把第二个版本标记为已安装。
    database
        .set_package_version_status(second_version, PackageVersionStatus::Installed)
        .unwrap();
    // 重新读取以确认状态变更。
    let updated = database
        .get_package_version(second_version)
        .unwrap()
        .unwrap();
    // 状态应为已安装。
    assert_eq!(updated.status, PackageVersionStatus::Installed);

    // 生成服务主键。
    let service_id = Uuid::new_v4();
    // 写入一个绑定首个版本的服务。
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

    // 把服务切换到第二个版本并更新更新时间。
    database
        .switch_service_version(service_id, second_version, 99)
        .unwrap();
    // 重新读取以确认切换结果。
    let switched = database.get_service(service_id).unwrap().unwrap();
    // 绑定的版本应变为第二个版本。
    assert_eq!(switched.service.package_version_id, second_version);
    // 更新时间应记录为 99。
    assert_eq!(switched.service.updated_at, 99);
}

#[test]
fn stores_repositories_with_scan_result() {
    // 打开全新的内存数据库。
    let mut database = Database::open_in_memory().unwrap();
    // 构造一个扫描完成的仓库记录。
    let repository = Repository {
        id: Uuid::new_v4(),
        name: "local".to_owned(),
        location: "D:/repo".to_owned(),
        enabled: true,
        scan_state: RepositoryScanState::Complete,
        last_scan_at: Some(1),
        last_scan_result: Some(serde_json::json!({ "packages": 3 })),
        package_count: 3,
        created_at: 1,
    };
    // 写入仓库记录。
    database.upsert_repository(&repository).unwrap();

    // 列出仓库，应只有一条记录。
    let loaded = database.list_repositories().unwrap();
    // 仓库数量应为 1。
    assert_eq!(loaded.len(), 1);
    // 读回内容应与写入值一致。
    assert_eq!(loaded[0], repository);
}
