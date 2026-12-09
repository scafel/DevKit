//! IPC 方法名。

// 方法名的 JSON 表示依赖 serde 重命名。
use serde::{Deserialize, Serialize};

/// 协议方法名（§9.2，含 B11 新增的补拉方法）。
///
/// JSON 中为点分小写字符串，例如 `"service.start"`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Method {
    /// 连通性探测。
    #[serde(rename = "system.ping")]
    SystemPing,
    /// 查询 Agent 运行状态。
    #[serde(rename = "system.get_status")]
    SystemGetStatus,
    /// 按事件游标补拉，B11 新增。
    #[serde(rename = "system.get_events_since")]
    SystemGetEventsSince,
    /// 长连接流式推送事件（v1.2 新增）。
    #[serde(rename = "system.subscribe")]
    SystemSubscribe,
    /// 先停止全部服务再退出 Agent（v1.1 新增）。
    #[serde(rename = "system.shutdown")]
    SystemShutdown,
    /// 实时扫描并列出仓库（v1.2 新增）。
    #[serde(rename = "repository.list")]
    RepositoryList,
    /// 列出包与版本（v1.2 新增）。
    #[serde(rename = "package.list")]
    PackageList,
    /// 切换服务使用的包版本（v1.2 新增）。
    #[serde(rename = "service.switch_version")]
    ServiceSwitchVersion,
    /// 激活 SDK 包版本（v1.2 新增）。
    #[serde(rename = "package.activate_version")]
    PackageActivateVersion,
    /// 在系统文件管理器中打开包目录。
    #[serde(rename = "package.open_directory")]
    PackageOpenDirectory,
    /// 在系统文件管理器中打开 SDK/Service 分类目录。
    #[serde(rename = "package.open_category_directory")]
    PackageOpenCategoryDirectory,
    /// 读取 SDK/Service 的 DevKit.toml 帮助文档。
    #[serde(rename = "package.get_help")]
    PackageGetHelp,
    /// 列出当前激活 SDK 需要写入的用户环境变量。
    #[serde(rename = "environment.list")]
    EnvironmentList,
    /// 将当前环境变量写入当前用户环境（仅 Windows）。
    #[serde(rename = "environment.apply")]
    EnvironmentApply,
    /// 将单条环境变量加入当前用户环境（仅 Windows）。
    #[serde(rename = "environment.apply_entry")]
    EnvironmentApplyEntry,
    /// 从当前用户环境移除单条环境变量（仅 Windows）。
    #[serde(rename = "environment.remove_entry")]
    EnvironmentRemoveEntry,
    /// 从托管备份恢复用户环境变量（仅 Windows，v1.2 新增）。
    #[serde(rename = "environment.rollback")]
    EnvironmentRollback,
    /// 读取平台诊断与数据目录信息（v1.3 新增）。
    #[serde(rename = "diagnostics.info")]
    DiagnosticsInfo,
    /// 读取应用日志文件尾部（v1.3 新增）。
    #[serde(rename = "diagnostics.read_log")]
    DiagnosticsReadLog,
    /// 在文件管理器中打开数据目录（v1.3 新增）。
    #[serde(rename = "diagnostics.open_data_directory")]
    DiagnosticsOpenDataDirectory,
    /// 列出项目环境配置（v0.2 新增）。
    #[serde(rename = "project.list")]
    ProjectList,
    /// 切换项目环境并写入用户环境变量（v0.2 新增）。
    #[serde(rename = "project.apply")]
    ProjectApply,
    /// 打开项目环境配置目录（v0.2 新增）。
    #[serde(rename = "project.open_config")]
    ProjectOpenConfig,
    /// 列出受管服务。
    #[serde(rename = "service.list")]
    ServiceList,
    /// 查询单个服务状态。
    #[serde(rename = "service.status")]
    ServiceStatus,
    /// 启动服务。
    #[serde(rename = "service.start")]
    ServiceStart,
    /// 停止服务。
    #[serde(rename = "service.stop")]
    ServiceStop,
    /// 重启服务。
    #[serde(rename = "service.restart")]
    ServiceRestart,
    /// 重载服务配置。
    #[serde(rename = "service.reload")]
    ServiceReload,
    /// 查询服务事件。
    #[serde(rename = "service.get_events")]
    ServiceGetEvents,
    /// 查询服务输出。
    #[serde(rename = "service.get_output")]
    ServiceGetOutput,
    /// 启动全部服务。
    #[serde(rename = "service.start_all")]
    ServiceStartAll,
    /// 停止全部服务。
    #[serde(rename = "service.stop_all")]
    ServiceStopAll,
    /// 重启全部服务。
    #[serde(rename = "service.restart_all")]
    ServiceRestartAll,
    /// 强制退出单个服务进程（v1.1 新增）。
    #[serde(rename = "service.force_exit")]
    ServiceForceExit,
    /// 查询异步操作状态（v1.0 新增）。
    #[serde(rename = "operation.get")]
    OperationGet,
}

impl Method {
    /// 协议中的字符串形式。
    pub const fn as_str(self) -> &'static str {
        // 每个分支返回与 serde 重命名一致的协议字符串。
        match self {
            Self::SystemPing => "system.ping",
            Self::SystemGetStatus => "system.get_status",
            Self::SystemGetEventsSince => "system.get_events_since",
            Self::SystemSubscribe => "system.subscribe",
            Self::SystemShutdown => "system.shutdown",
            Self::RepositoryList => "repository.list",
            Self::PackageList => "package.list",
            Self::ServiceSwitchVersion => "service.switch_version",
            Self::PackageActivateVersion => "package.activate_version",
            Self::PackageOpenDirectory => "package.open_directory",
            Self::PackageOpenCategoryDirectory => "package.open_category_directory",
            Self::PackageGetHelp => "package.get_help",
            Self::EnvironmentList => "environment.list",
            Self::EnvironmentApply => "environment.apply",
            Self::EnvironmentApplyEntry => "environment.apply_entry",
            Self::EnvironmentRemoveEntry => "environment.remove_entry",
            Self::EnvironmentRollback => "environment.rollback",
            Self::DiagnosticsInfo => "diagnostics.info",
            Self::DiagnosticsReadLog => "diagnostics.read_log",
            Self::DiagnosticsOpenDataDirectory => "diagnostics.open_data_directory",
            Self::ProjectList => "project.list",
            Self::ProjectApply => "project.apply",
            Self::ProjectOpenConfig => "project.open_config",
            Self::ServiceList => "service.list",
            Self::ServiceStatus => "service.status",
            Self::ServiceStart => "service.start",
            Self::ServiceStop => "service.stop",
            Self::ServiceRestart => "service.restart",
            Self::ServiceReload => "service.reload",
            Self::ServiceGetEvents => "service.get_events",
            Self::ServiceGetOutput => "service.get_output",
            Self::ServiceStartAll => "service.start_all",
            Self::ServiceStopAll => "service.stop_all",
            Self::ServiceRestartAll => "service.restart_all",
            Self::ServiceForceExit => "service.force_exit",
            Self::OperationGet => "operation.get",
        }
    }

    /// 按协议字符串解析方法名；未注册的名字返回 `None`（P1-1）。
    ///
    /// 服务端据此把“未知方法”与“格式非法”分流：前者返回
    /// `PROTOCOL.METHOD_UNKNOWN` 且保持连接，后者才按畸形消息断开。
    pub fn from_str_name(name: &str) -> Option<Self> {
        // 逐一比对协议字符串，命中即返回对应分支。
        Some(match name {
            "system.ping" => Self::SystemPing,
            "system.get_status" => Self::SystemGetStatus,
            "system.get_events_since" => Self::SystemGetEventsSince,
            "system.subscribe" => Self::SystemSubscribe,
            "system.shutdown" => Self::SystemShutdown,
            "repository.list" => Self::RepositoryList,
            "package.list" => Self::PackageList,
            "service.switch_version" => Self::ServiceSwitchVersion,
            "package.activate_version" => Self::PackageActivateVersion,
            "package.open_directory" => Self::PackageOpenDirectory,
            "package.open_category_directory" => Self::PackageOpenCategoryDirectory,
            "package.get_help" => Self::PackageGetHelp,
            "environment.list" => Self::EnvironmentList,
            "environment.apply" => Self::EnvironmentApply,
            "environment.apply_entry" => Self::EnvironmentApplyEntry,
            "environment.remove_entry" => Self::EnvironmentRemoveEntry,
            "environment.rollback" => Self::EnvironmentRollback,
            "diagnostics.info" => Self::DiagnosticsInfo,
            "diagnostics.read_log" => Self::DiagnosticsReadLog,
            "diagnostics.open_data_directory" => Self::DiagnosticsOpenDataDirectory,
            "project.list" => Self::ProjectList,
            "project.apply" => Self::ProjectApply,
            "project.open_config" => Self::ProjectOpenConfig,
            "service.list" => Self::ServiceList,
            "service.status" => Self::ServiceStatus,
            "service.start" => Self::ServiceStart,
            "service.stop" => Self::ServiceStop,
            "service.restart" => Self::ServiceRestart,
            "service.reload" => Self::ServiceReload,
            "service.get_events" => Self::ServiceGetEvents,
            "service.get_output" => Self::ServiceGetOutput,
            "service.start_all" => Self::ServiceStartAll,
            "service.stop_all" => Self::ServiceStopAll,
            "service.restart_all" => Self::ServiceRestartAll,
            "service.force_exit" => Self::ServiceForceExit,
            "operation.get" => Self::OperationGet,
            // 未注册方法名。
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_round_trips_as_dotted_name() {
        // 序列化应得到点分小写字符串。
        let json = serde_json::to_string(&Method::ServiceStart).unwrap();
        // 校验序列化结果。
        assert_eq!(json, "\"service.start\"");
        // 反序列化应还原对应分支。
        assert_eq!(
            serde_json::from_str::<Method>("\"system.get_events_since\"").unwrap(),
            Method::SystemGetEventsSince
        );
        // as_str 应与协议一致。
        assert_eq!(Method::ServiceStopAll.as_str(), "service.stop_all");
    }

    #[test]
    fn from_str_name_parses_known_and_rejects_unknown() {
        // 已注册方法名应解析回对应分支。
        assert_eq!(
            Method::from_str_name("service.start"),
            Some(Method::ServiceStart)
        );
        // 未注册方法名应返回 None，供服务端分流 METHOD_UNKNOWN。
        assert_eq!(Method::from_str_name("service.explode"), None);
        // 大小写敏感：协议名必须全小写。
        assert_eq!(Method::from_str_name("Service.Start"), None);
    }

    #[test]
    fn from_str_name_round_trips_every_variant() {
        // 全部分支的字符串形式都应能解析回来。
        for method in [
            Method::SystemPing,
            Method::SystemGetStatus,
            Method::SystemGetEventsSince,
            Method::SystemSubscribe,
            Method::SystemShutdown,
            Method::RepositoryList,
            Method::PackageList,
            Method::ServiceSwitchVersion,
            Method::PackageActivateVersion,
            Method::PackageOpenDirectory,
            Method::PackageOpenCategoryDirectory,
            Method::PackageGetHelp,
            Method::EnvironmentList,
            Method::EnvironmentApply,
            Method::EnvironmentApplyEntry,
            Method::EnvironmentRemoveEntry,
            Method::EnvironmentRollback,
            Method::DiagnosticsInfo,
            Method::DiagnosticsReadLog,
            Method::DiagnosticsOpenDataDirectory,
            Method::ProjectList,
            Method::ProjectApply,
            Method::ProjectOpenConfig,
            Method::ServiceList,
            Method::ServiceStatus,
            Method::ServiceStart,
            Method::ServiceStop,
            Method::ServiceRestart,
            Method::ServiceReload,
            Method::ServiceGetEvents,
            Method::ServiceGetOutput,
            Method::ServiceStartAll,
            Method::ServiceStopAll,
            Method::ServiceRestartAll,
            Method::ServiceForceExit,
            Method::OperationGet,
        ] {
            // round-trip 校验。
            assert_eq!(Method::from_str_name(method.as_str()), Some(method));
        }
    }
}
