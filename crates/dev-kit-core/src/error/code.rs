//! 错误码目录。
//!
//! 采用 `<DOMAIN>.<REASON>` 两段式、全大写；已发布错误码只增不改。
//! 本目录为 1.0.7 基线自查后的 v0.1 清单，新增缺漏项待用户确认后再加入。

// 用宏批量生成错误码枚举，避免手写重复的序列化与字符串映射。
macro_rules! define_error_codes {
    ($($variant:ident => $code:literal),* $(,)?) => {
        /// 稳定错误码，JSON 中为点分大写字符串。
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub enum ErrorCode {
            // 按调用处列出的顺序展开每个错误码分支。
            $(#[serde(rename = $code)] $variant,)*
        }

        impl ErrorCode {
            /// 当前全部错误码。
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// 协议中的字符串形式，同时作为 i18n 文案 key。
            pub const fn as_str(self) -> &'static str {
                // 把每个分支映射回其稳定性字符串。
                match self {
                    $(Self::$variant => $code,)*
                }
            }
        }
    };
}

// 错误码清单按域分组；每行声明一个枚举分支及其稳定字符串。
define_error_codes! {
    // PROTOCOL：协议帧与请求层面的错误。
    // 协议版本不受支持。
    ProtocolVersionUnsupported => "PROTOCOL.VERSION_UNSUPPORTED",
    // 消息格式非法。
    ProtocolMessageMalformed => "PROTOCOL.MESSAGE_MALFORMED",
    // 消息超过大小上限。
    ProtocolMessageTooLarge => "PROTOCOL.MESSAGE_TOO_LARGE",
    // 缺少必填字段。
    ProtocolFieldMissing => "PROTOCOL.FIELD_MISSING",
    // 字段取值非法。
    ProtocolFieldInvalid => "PROTOCOL.FIELD_INVALID",
    // 方法名未定义。
    ProtocolMethodUnknown => "PROTOCOL.METHOD_UNKNOWN",
    // 方法尚未实现。
    ProtocolMethodNotImplemented => "PROTOCOL.METHOD_NOT_IMPLEMENTED",
    // 请求重复。
    ProtocolRequestDuplicate => "PROTOCOL.REQUEST_DUPLICATE",
    // 请求超时。
    ProtocolRequestTimeout => "PROTOCOL.REQUEST_TIMEOUT",
    // 响应超过大小上限。
    ProtocolResponseTooLarge => "PROTOCOL.RESPONSE_TOO_LARGE",
    // 事件游标非法。
    ProtocolEventCursorInvalid => "PROTOCOL.EVENT_CURSOR_INVALID",
    // 事件游标已过期。
    ProtocolEventCursorExpired => "PROTOCOL.EVENT_CURSOR_EXPIRED",

    // VALIDATION：入参校验失败。
    // 缺少参数。
    ValidationParamMissing => "VALIDATION.PARAM_MISSING",
    // 参数类型不匹配。
    ValidationParamTypeMismatch => "VALIDATION.PARAM_TYPE_MISMATCH",
    // 参数超出范围。
    ValidationParamOutOfRange => "VALIDATION.PARAM_OUT_OF_RANGE",
    // 参数过长。
    ValidationParamTooLong => "VALIDATION.PARAM_TOO_LONG",
    // 枚举值未知。
    ValidationEnumUnknown => "VALIDATION.ENUM_UNKNOWN",
    // UUID 格式非法。
    ValidationUuidInvalid => "VALIDATION.UUID_INVALID",
    // 路径非法。
    ValidationPathInvalid => "VALIDATION.PATH_INVALID",
    // 名称非法。
    ValidationNameInvalid => "VALIDATION.NAME_INVALID",
    // 版本号非法。
    ValidationVersionInvalid => "VALIDATION.VERSION_INVALID",
    // 参数组合冲突。
    ValidationCombinationConflict => "VALIDATION.COMBINATION_CONFLICT",
    // 未知参数。
    ValidationParamUnknown => "VALIDATION.PARAM_UNKNOWN",

    // REPOSITORY：仓库定位、扫描与配置错误。
    // 仓库不存在。
    RepositoryNotFound => "REPOSITORY.NOT_FOUND",
    // 仓库已禁用。
    RepositoryDisabled => "REPOSITORY.DISABLED",
    // 仓库路径不存在。
    RepositoryLocationNotFound => "REPOSITORY.LOCATION_NOT_FOUND",
    // 仓库路径不是目录。
    RepositoryLocationNotDirectory => "REPOSITORY.LOCATION_NOT_DIRECTORY",
    // 无权访问仓库。
    RepositoryAccessDenied => "REPOSITORY.ACCESS_DENIED",
    // 扫描进行中。
    RepositoryScanInProgress => "REPOSITORY.SCAN_IN_PROGRESS",
    // 扫描失败。
    RepositoryScanFailed => "REPOSITORY.SCAN_FAILED",
    // 扫描结果不完整。
    RepositoryScanPartial => "REPOSITORY.SCAN_PARTIAL",
    // 扫描超时。
    RepositoryScanTimeout => "REPOSITORY.SCAN_TIMEOUT",
    // 扫描已取消。
    RepositoryScanCancelled => "REPOSITORY.SCAN_CANCELLED",
    // 包 ID 与目录名不一致。
    RepositoryPackageIdMismatch => "REPOSITORY.PACKAGE_ID_MISMATCH",
    // 包重复。
    RepositoryPackageDuplicate => "REPOSITORY.PACKAGE_DUPLICATE",
    // 缺少清单文件。
    RepositoryManifestMissing => "REPOSITORY.MANIFEST_MISSING",
    // 不支持远程仓库。
    RepositoryRemoteUnsupported => "REPOSITORY.REMOTE_UNSUPPORTED",
    // 仓库配置非法。
    RepositoryConfigInvalid => "REPOSITORY.CONFIG_INVALID",

    // MANIFEST：清单文件解析与资产匹配错误。
    // 清单不存在。
    ManifestNotFound => "MANIFEST.NOT_FOUND",
    // 清单读取失败。
    ManifestReadFailed => "MANIFEST.READ_FAILED",
    // 清单解析失败。
    ManifestParseFailed => "MANIFEST.PARSE_FAILED",
    // 清单 schema 版本不支持。
    ManifestSchemaVersionUnsupported => "MANIFEST.SCHEMA_VERSION_UNSUPPORTED",
    // 清单缺少字段。
    ManifestFieldMissing => "MANIFEST.FIELD_MISSING",
    // 清单字段非法。
    ManifestFieldInvalid => "MANIFEST.FIELD_INVALID",
    // 包分类非法。
    ManifestCategoryInvalid => "MANIFEST.CATEGORY_INVALID",
    // 清单版本非法。
    ManifestVersionInvalid => "MANIFEST.VERSION_INVALID",
    // 版本重复。
    ManifestVersionDuplicate => "MANIFEST.VERSION_DUPLICATE",
    // 没有匹配的资产。
    ManifestAssetNoneMatch => "MANIFEST.ASSET_NONE_MATCH",
    // 资产使用平台回退。
    ManifestAssetPlatformFallback => "MANIFEST.ASSET_PLATFORM_FALLBACK",
    // 资产匹配存在歧义。
    ManifestAssetAmbiguous => "MANIFEST.ASSET_AMBIGUOUS",
    // 资产类型不支持。
    ManifestAssetTypeUnsupported => "MANIFEST.ASSET_TYPE_UNSUPPORTED",
    // 缺少校验和。
    ManifestAssetSha256Missing => "MANIFEST.ASSET_SHA256_MISSING",
    // 校验和格式非法。
    ManifestAssetSha256Invalid => "MANIFEST.ASSET_SHA256_INVALID",
    // 不允许绝对路径。
    ManifestPathAbsolute => "MANIFEST.PATH_ABSOLUTE",
    // 路径包含上跳。
    ManifestPathTraversal => "MANIFEST.PATH_TRAVERSAL",
    // 路径逃逸包目录。
    ManifestPathEscapesPackage => "MANIFEST.PATH_ESCAPES_PACKAGE",
    // 命令类型不支持。
    ManifestCommandTypeUnsupported => "MANIFEST.COMMAND_TYPE_UNSUPPORTED",
    // 缺少可执行文件。
    ManifestCommandExecutableMissing => "MANIFEST.COMMAND_EXECUTABLE_MISSING",
    // 命令参数非法。
    ManifestCommandArgumentInvalid => "MANIFEST.COMMAND_ARGUMENT_INVALID",
    // 缺少服务定义。
    ManifestServiceDefinitionMissing => "MANIFEST.SERVICE_DEFINITION_MISSING",
    // 健康检查配置非法。
    ManifestHealthCheckInvalid => "MANIFEST.HEALTH_CHECK_INVALID",
    // 信号不支持。
    ManifestSignalUnsupported => "MANIFEST.SIGNAL_UNSUPPORTED",
    // 配置路径非法。
    ManifestConfigPathInvalid => "MANIFEST.CONFIG_PATH_INVALID",
    // 环境变量定义非法。
    ManifestEnvironmentInvalid => "MANIFEST.ENVIRONMENT_INVALID",
    // 占位符不支持。
    ManifestPlaceholderUnsupported => "MANIFEST.PLACEHOLDER_UNSUPPORTED",
    // 编码非法。
    ManifestEncodingInvalid => "MANIFEST.ENCODING_INVALID",

    // ARCHIVE：压缩包打开、解压与校验错误。
    // 压缩格式不支持。
    ArchiveFormatUnsupported => "ARCHIVE.FORMAT_UNSUPPORTED",
    // 打开压缩包失败。
    ArchiveOpenFailed => "ARCHIVE.OPEN_FAILED",
    // 压缩条目非法。
    ArchiveEntryInvalid => "ARCHIVE.ENTRY_INVALID",
    // 条目路径不安全。
    ArchiveEntryPathUnsafe => "ARCHIVE.ENTRY_PATH_UNSAFE",
    // 压缩算法不支持。
    ArchiveUnsupportedCompression => "ARCHIVE.UNSUPPORTED_COMPRESSION",
    // 拒绝符号链接。
    ArchiveSymlinkRejected => "ARCHIVE.SYMLINK_REJECTED",
    // 拒绝硬链接。
    ArchiveHardlinkRejected => "ARCHIVE.HARDLINK_REJECTED",
    // 压缩包已损坏。
    ArchiveCorrupted => "ARCHIVE.CORRUPTED",
    // 解压失败。
    ArchiveExtractFailed => "ARCHIVE.EXTRACT_FAILED",
    // 写入失败。
    ArchiveWriteFailed => "ARCHIVE.WRITE_FAILED",
    // 校验和不匹配。
    ArchiveSha256Mismatch => "ARCHIVE.SHA256_MISMATCH",
    // 创建暂存目录失败。
    ArchiveStagingCreateFailed => "ARCHIVE.STAGING_CREATE_FAILED",
    // 清理暂存目录失败。
    ArchiveStagingCleanupFailed => "ARCHIVE.STAGING_CLEANUP_FAILED",
    // 磁盘空间不足。
    ArchiveDiskFull => "ARCHIVE.DISK_FULL",
    // 解压已取消。
    ArchiveCancelled => "ARCHIVE.CANCELLED",
    // 资产不存在。
    ArchiveAssetNotFound => "ARCHIVE.ASSET_NOT_FOUND",

    // INSTALL：安装、登记、回滚与移除错误。
    // 待安装包不存在。
    InstallPackageNotFound => "INSTALL.PACKAGE_NOT_FOUND",
    // 版本已安装。
    InstallVersionAlreadyInstalled => "INSTALL.VERSION_ALREADY_INSTALLED",
    // 版本冲突。
    InstallVersionConflict => "INSTALL.VERSION_CONFLICT",
    // 暂存失败。
    InstallStagingFailed => "INSTALL.STAGING_FAILED",
    // 校验失败。
    InstallVerifyFailed => "INSTALL.VERIFY_FAILED",
    // 提交失败。
    InstallCommitFailed => "INSTALL.COMMIT_FAILED",
    // 回滚失败。
    InstallRollbackFailed => "INSTALL.ROLLBACK_FAILED",
    // 登记失败。
    InstallRegisterFailed => "INSTALL.REGISTER_FAILED",
    // 来源不可用。
    InstallSourceUnavailable => "INSTALL.SOURCE_UNAVAILABLE",
    // 路径越出根目录。
    InstallPathOutsideRoot => "INSTALL.PATH_OUTSIDE_ROOT",
    // 权限不足。
    InstallPermissionDenied => "INSTALL.PERMISSION_DENIED",
    // 磁盘空间不足。
    InstallDiskFull => "INSTALL.DISK_FULL",
    // 安装已取消。
    InstallCancelled => "INSTALL.CANCELLED",
    // 安装进行中。
    InstallInProgress => "INSTALL.IN_PROGRESS",
    // 移除失败。
    InstallRemoveFailed => "INSTALL.REMOVE_FAILED",
    // 服务运行中，无法安装。
    InstallServiceRunning => "INSTALL.SERVICE_RUNNING",

    // SERVICE：服务生命周期与健康检查错误。
    // 服务不存在。
    ServiceNotFound => "SERVICE.NOT_FOUND",
    // 服务版本不存在。
    ServiceVersionNotFound => "SERVICE.VERSION_NOT_FOUND",
    // 服务未安装。
    ServiceNotInstalled => "SERVICE.NOT_INSTALLED",
    // 状态迁移非法。
    ServiceInvalidStateTransition => "SERVICE.INVALID_STATE_TRANSITION",
    // 服务忙。
    ServiceBusy => "SERVICE.BUSY",
    // 服务已在运行。
    ServiceAlreadyRunning => "SERVICE.ALREADY_RUNNING",
    // 服务已停止。
    ServiceAlreadyStopped => "SERVICE.ALREADY_STOPPED",
    // 启动失败。
    ServiceStartFailed => "SERVICE.START_FAILED",
    // 启动超时。
    ServiceStartTimeout => "SERVICE.START_TIMEOUT",
    // 启动后立即退出。
    ServiceStartEarlyExit => "SERVICE.START_EARLY_EXIT",
    // 启动健康检查失败。
    ServiceStartHealthFailed => "SERVICE.START_HEALTH_FAILED",
    // 健康状态降级。
    ServiceHealthDegraded => "SERVICE.HEALTH_DEGRADED",
    // 停止失败。
    ServiceStopFailed => "SERVICE.STOP_FAILED",
    // 停止超时。
    ServiceStopTimeout => "SERVICE.STOP_TIMEOUT",
    // 不支持重载。
    ServiceReloadUnsupported => "SERVICE.RELOAD_UNSUPPORTED",
    // 重载失败。
    ServiceReloadFailed => "SERVICE.RELOAD_FAILED",
    // 重启失败。
    ServiceRestartFailed => "SERVICE.RESTART_FAILED",
    // 意外退出。
    ServiceUnexpectedExit => "SERVICE.UNEXPECTED_EXIT",
    // 进程身份无法确认。
    ServiceIdentityUnverified => "SERVICE.IDENTITY_UNVERIFIED",
    // 进程身份不匹配。
    ServiceIdentityMismatch => "SERVICE.IDENTITY_MISMATCH",
    // 进程创建失败。
    ServiceProcessSpawnFailed => "SERVICE.PROCESS_SPAWN_FAILED",
    // 发送信号失败。
    ServiceSignalFailed => "SERVICE.SIGNAL_FAILED",
    // 启动命令非法。
    ServiceCommandInvalid => "SERVICE.COMMAND_INVALID",
    // 禁止强制结束。
    ServiceForceKillForbidden => "SERVICE.FORCE_KILL_FORBIDDEN",
    // 强制结束失败。
    ServiceForceKillFailed => "SERVICE.FORCE_KILL_FAILED",
    // 批量操作部分失败。
    ServiceBulkPartialFailure => "SERVICE.BULK_PARTIAL_FAILURE",
    // 批量操作无目标。
    ServiceBulkNoTargets => "SERVICE.BULK_NO_TARGETS",
    // 输出不可用。
    ServiceOutputUnavailable => "SERVICE.OUTPUT_UNAVAILABLE",
    // 关闭被阻塞。
    ServiceShutdownBlocked => "SERVICE.SHUTDOWN_BLOCKED",
    // 关闭未完成。
    ServiceShutdownIncomplete => "SERVICE.SHUTDOWN_INCOMPLETE",

    // ENVIRONMENT：环境变量作用域、写入与回滚错误。
    // 作用域不支持。
    EnvironmentScopeUnsupported => "ENVIRONMENT.SCOPE_UNSUPPORTED",
    // 变量名非法。
    EnvironmentVariableNameInvalid => "ENVIRONMENT.VARIABLE_NAME_INVALID",
    // 变量值非法。
    EnvironmentValueInvalid => "ENVIRONMENT.VALUE_INVALID",
    // 环境变量冲突。
    EnvironmentConflictDetected => "ENVIRONMENT.CONFLICT_DETECTED",
    // 备份失败。
    EnvironmentBackupFailed => "ENVIRONMENT.BACKUP_FAILED",
    // 应用失败。
    EnvironmentApplyFailed => "ENVIRONMENT.APPLY_FAILED",
    // 回滚失败。
    EnvironmentRollbackFailed => "ENVIRONMENT.ROLLBACK_FAILED",
    // 持久化失败。
    EnvironmentPersistFailed => "ENVIRONMENT.PERSIST_FAILED",
    // 项目未激活。
    EnvironmentProjectNotActive => "ENVIRONMENT.PROJECT_NOT_ACTIVE",
    // 项目切换失败。
    EnvironmentProjectSwitchFailed => "ENVIRONMENT.PROJECT_SWITCH_FAILED",
    // PATH 所有权冲突。
    EnvironmentPathOwnershipConflict => "ENVIRONMENT.PATH_OWNERSHIP_CONFLICT",
    // 权限不足。
    EnvironmentAccessDenied => "ENVIRONMENT.ACCESS_DENIED",
    // 快照失败。
    EnvironmentSnapshotFailed => "ENVIRONMENT.SNAPSHOT_FAILED",

    // STORAGE：数据库打开、迁移与事务错误。
    // 数据库打开失败。
    StorageOpenFailed => "STORAGE.OPEN_FAILED",
    // 迁移失败。
    StorageMigrationFailed => "STORAGE.MIGRATION_FAILED",
    // 数据库模式不完整。
    StorageSchemaIncomplete => "STORAGE.SCHEMA_INCOMPLETE",
    // 违反唯一或外键约束。
    StorageConstraintViolation => "STORAGE.CONSTRAINT_VIOLATION",
    // 数据库忙。
    StorageBusy => "STORAGE.BUSY",
    // 事务失败。
    StorageTransactionFailed => "STORAGE.TRANSACTION_FAILED",
    // 数据已损坏。
    StorageCorrupted => "STORAGE.CORRUPTED",
    // 磁盘空间不足。
    StorageDiskFull => "STORAGE.DISK_FULL",
    // 记录不存在。
    StorageNotFound => "STORAGE.NOT_FOUND",
    // 禁止写入。
    StorageWriteForbidden => "STORAGE.WRITE_FORBIDDEN",
    // 查询失败。
    StorageQueryFailed => "STORAGE.QUERY_FAILED",
    // 备份失败。
    StorageBackupFailed => "STORAGE.BACKUP_FAILED",
    // 完整性校验失败。
    StorageIntegrityFailed => "STORAGE.INTEGRITY_FAILED",

    // IPC：端点、连接、认证与编解码错误。
    // 端点创建失败。
    IpcEndpointCreateFailed => "IPC.ENDPOINT_CREATE_FAILED",
    // 端点权限不足。
    IpcEndpointPermissionDenied => "IPC.ENDPOINT_PERMISSION_DENIED",
    // 端点不存在。
    IpcEndpointNotFound => "IPC.ENDPOINT_NOT_FOUND",
    // 端点被占用。
    IpcEndpointInUse => "IPC.ENDPOINT_IN_USE",
    // 连接失败。
    IpcConnectFailed => "IPC.CONNECT_FAILED",
    // 连接已断开。
    IpcDisconnected => "IPC.DISCONNECTED",
    // 认证被拒绝。
    IpcAuthRejected => "IPC.AUTH_REJECTED",
    // 并发超限。
    IpcConcurrencyLimit => "IPC.CONCURRENCY_LIMIT",
    // 客户端版本不匹配。
    IpcClientVersionMismatch => "IPC.CLIENT_VERSION_MISMATCH",
    // 响应超时。
    IpcResponseTimeout => "IPC.RESPONSE_TIMEOUT",
    // 流已关闭。
    IpcStreamClosed => "IPC.STREAM_CLOSED",
    // 解码失败。
    IpcDecodeFailed => "IPC.DECODE_FAILED",
    // 编码失败。
    IpcEncodeFailed => "IPC.ENCODE_FAILED",
    // 订阅失败。
    IpcSubscribeFailed => "IPC.SUBSCRIBE_FAILED",
    // Agent 未运行。
    IpcAgentNotRunning => "IPC.AGENT_NOT_RUNNING",
    // Agent 启动失败。
    IpcAgentStartFailed => "IPC.AGENT_START_FAILED",

    // SECURITY：路径逃逸、权限提升与不可信来源。
    // 路径包含上跳。
    SecurityPathTraversal => "SECURITY.PATH_TRAVERSAL",
    // 路径逃逸受控目录。
    SecurityPathEscape => "SECURITY.PATH_ESCAPE",
    // 符号链接逃逸。
    SecuritySymlinkEscape => "SECURITY.SYMLINK_ESCAPE",
    // 禁止执行 Shell 命令。
    SecurityShellCommandForbidden => "SECURITY.SHELL_COMMAND_FORBIDDEN",
    // 参数数量超限。
    SecurityArgumentLimitExceeded => "SECURITY.ARGUMENT_LIMIT_EXCEEDED",
    // 可执行文件位于包外。
    SecurityExecutableOutsidePackage => "SECURITY.EXECUTABLE_OUTSIDE_PACKAGE",
    // 禁止权限提升。
    SecurityPrivilegeEscalationForbidden => "SECURITY.PRIVILEGE_ESCALATION_FORBIDDEN",
    // 路径解析失败。
    SecurityPathResolutionFailed => "SECURITY.PATH_RESOLUTION_FAILED",
    // 来源不可信。
    SecurityUntrustedSource => "SECURITY.UNTRUSTED_SOURCE",

    // PLATFORM：OS 能力、发行版与单实例错误。
    // 目标操作系统不支持。
    PlatformOsUnsupported => "PLATFORM.OS_UNSUPPORTED",
    // 发行版不支持。
    PlatformDistroUnsupported => "PLATFORM.DISTRO_UNSUPPORTED",
    // 平台能力不可用。
    PlatformCapabilityUnavailable => "PLATFORM.CAPABILITY_UNAVAILABLE",
    // 不支持进程身份校验。
    PlatformProcessIdentityUnsupported => "PLATFORM.PROCESS_IDENTITY_UNSUPPORTED",
    // 信号不支持。
    PlatformSignalUnsupported => "PLATFORM.SIGNAL_UNSUPPORTED",
    // 路径解析失败。
    PlatformPathResolveFailed => "PLATFORM.PATH_RESOLVE_FAILED",
    // 权限不足。
    PlatformPermissionDenied => "PLATFORM.PERMISSION_DENIED",
    // 环境变量读取失败。
    PlatformEnvReadFailed => "PLATFORM.ENV_READ_FAILED",
    // 环境变量写入失败。
    PlatformEnvWriteFailed => "PLATFORM.ENV_WRITE_FAILED",
    // 单实例检查失败。
    PlatformSingleInstanceFailed => "PLATFORM.SINGLE_INSTANCE_FAILED",
    // 已有实例在运行。
    PlatformSingleInstanceConflict => "PLATFORM.SINGLE_INSTANCE_CONFLICT",
    // 不支持 IPC 端点。
    PlatformIpcEndpointUnsupported => "PLATFORM.IPC_ENDPOINT_UNSUPPORTED",
    // 数据根目录不可用。
    PlatformDataRootUnavailable => "PLATFORM.DATA_ROOT_UNAVAILABLE",
    // 系统托盘不可用。
    PlatformTrayUnavailable => "PLATFORM.TRAY_UNAVAILABLE",

    // INTERNAL：未分类的内部错误。
    // 未预期的内部错误。
    InternalUnexpected => "INTERNAL.UNEXPECTED",
    // 功能尚未实现。
    InternalNotImplemented => "INTERNAL.NOT_IMPLEMENTED",
    // 资源耗尽。
    InternalResourceExhausted => "INTERNAL.RESOURCE_EXHAUSTED",
    // 正在关闭。
    InternalShuttingDown => "INTERNAL.SHUTTING_DOWN",
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_serializes_as_stable_string() {
        // 序列化结果应为带引号的稳定字符串。
        assert_eq!(
            serde_json::to_string(&ErrorCode::ServiceStartEarlyExit).unwrap(),
            "\"SERVICE.START_EARLY_EXIT\""
        );
        // 反序列化应还原为同一枚举分支。
        assert_eq!(
            serde_json::from_str::<ErrorCode>("\"STORAGE.BUSY\"").unwrap(),
            ErrorCode::StorageBusy
        );
        // as_str 应与协议字符串一致。
        assert_eq!(ErrorCode::IpcDecodeFailed.as_str(), "IPC.DECODE_FAILED");
    }

    #[test]
    fn catalog_has_no_duplicates_and_matches_prefix() {
        // 用集合检测重复并统计总数。
        use std::collections::HashSet;

        // 记录已出现过的错误码字符串。
        let mut seen = HashSet::new();
        // 遍历全部错误码做一致性检查。
        for code in ErrorCode::ALL {
            // 插入失败说明存在重复。
            assert!(
                seen.insert(code.as_str()),
                "duplicate code: {}",
                code.as_str()
            );
            // 取点号前的域前缀。
            let domain = code.as_str().split('.').next().unwrap();
            // 域前缀必须是大写。
            assert_eq!(domain, domain.to_ascii_uppercase());
            // 每个错误码只能包含一个点号。
            assert_eq!(code.as_str().matches('.').count(), 1);
        }
        // 清单总数应与基线一致。
        assert_eq!(seen.len(), 197);
    }
}
