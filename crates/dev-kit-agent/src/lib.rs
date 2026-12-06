//! DevKit Agent 层。
//!
//! 所属层：位于 dev-kit-core 之上、GUI 之下，是单实例本机后台进程。
//!
//! 单实例本机后台进程：持有受管服务进程句柄与身份、服务状态机、输出与事件写入职责，
//! 是数据库的唯一写入方，并对外提供 IPC（DC-03①）。本层不绘制任何 UI（含托盘）。
//! 关键约束：生命周期绑定 GUI，GUI 真退出时先停止全部受管服务再退出（DC-02、DC-09）。

use std::fmt;
use std::io;

use dev_kit_core::domain::now_millis;
use dev_kit_core::error::ErrorCode;

// IPC 服务端：监听端点并分发请求。
pub mod ipc_server;
// 平台适配层：端点路径与系统级原语。
pub mod platform;
// 请求路由层：把 IPC 请求映射到运行时能力。
pub mod router;
// 运行时：仓库扫描、包与服务的业务编排。
pub mod runtime;
// 单实例控制：进程级互斥。
pub mod single_instance;
// 服务状态机：约束观测态迁移。
pub mod state_machine;
// 服务监督：进程与健康检查。
pub mod supervisor;

// 对外暴露单实例守卫，供宿主进程持有到退出。
pub use single_instance::SingleInstanceGuard;

/// 启动失败原因。
#[derive(Debug)]
pub enum BootstrapError {
    /// 已有 Agent 实例持有单实例锁；已尝试唤醒对方。
    SingleInstanceConflict,
    /// 锁或运行时初始化失败。
    Io(io::Error),
}

impl BootstrapError {
    /// 对应的稳定错误码。
    pub const fn code(&self) -> ErrorCode {
        // 冲突与初始化失败分别映射到各自的稳定错误码。
        match self {
            Self::SingleInstanceConflict => ErrorCode::PlatformSingleInstanceConflict,
            Self::Io(_) => ErrorCode::PlatformSingleInstanceFailed,
        }
    }
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 冲突给出明确退出原因，I/O 错误携带底层描述。
        match self {
            Self::SingleInstanceConflict => {
                formatter.write_str("已有 Agent 实例持有单实例锁，本实例退出")
            }
            Self::Io(error) => write!(formatter, "Agent 启动失败：{error}"),
        }
    }
}

impl std::error::Error for BootstrapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // 只有 I/O 变体存在可追溯的底层错误源。
        match self {
            Self::SingleInstanceConflict => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// Agent 启动：获取单实例锁（B16），打开 SQLite，绑定默认端点并运行 IPC server。
///
/// 拿锁失败时先通过 IPC 唤醒已有实例，再返回冲突错误让本实例退出。
/// server 退出或真退出前终止全部受管服务（DC-02、DC-09）。
pub fn bootstrap() -> Result<(), BootstrapError> {
    // 通过当前可执行文件定位安装目录。
    let executable = std::env::current_exe().map_err(BootstrapError::Io)?;
    // 取可执行文件父目录作为数据根，缺失时视为启动失败。
    let root = executable
        .parent()
        .ok_or_else(|| BootstrapError::Io(io::Error::other("无法确定软件安装目录")))?
        .to_path_buf();
    // 日志固定写在解压目录内，不依赖启动时的工作目录。
    let log_base = root.join("logs/application");
    // 封装一次性日志写入，忽略写入失败以免影响启动。
    let log = |level: &str, message: &str| {
        let _ = dev_kit_core::logging::append_application_log(&log_base, level, message);
    };
    // 记录启动版本与安装目录，便于定位现场。
    log(
        "INFO",
        &format!(
            "Agent 启动：v{}，目录 {}",
            env!("CARGO_PKG_VERSION"),
            root.display()
        ),
    );

    // 构建多线程 Tokio 运行时承载异步 IPC 服务。
    // 环境变量写入等处理器会同步调用 PowerShell，单线程运行时会阻塞接受循环，
    // 导致其他客户端看到 `ERROR_PIPE_BUSY`（231）；保留多个工作线程避免饿死。
    let tokio_runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            // 运行时创建失败直接终止启动。
            log("ERROR", &format!("创建异步运行时失败：{error}"));
            return Err(BootstrapError::Io(error));
        }
    };

    // 获取单实例锁；守卫需存活到进程结束。
    let guard = match single_instance::acquire() {
        Ok(guard) => guard,
        Err(single_instance::SingleInstanceError::Conflict) => {
            // 已有实例时记录告警并尝试唤醒对方。
            log("WARN", "已有 Agent 实例持有单实例锁，本实例退出");
            // 唤醒失败不阻塞本实例退出；冲突本身已足够决定退出。
            let _ = tokio_runtime.block_on(single_instance::wake_existing());
            return Err(BootstrapError::SingleInstanceConflict);
        }
        Err(single_instance::SingleInstanceError::Io(error)) => {
            // 锁操作本身失败同样导致启动失败。
            log("ERROR", &format!("获取单实例锁失败：{error}"));
            return Err(BootstrapError::Io(error));
        }
    };

    // 持有守卫直到函数结束，保证运行期间单实例约束成立。
    let _guard = guard;
    // 数据根为 Agent 可执行文件所在目录；Manifest 内的相对路径以所在仓库根为基准，
    // 默认即 `<数据根>/repositories`（与单实例锁位置一致）。
    let database = match dev_kit_core::database::Database::open(root.join("database/devkit.db")) {
        Ok(database) => database,
        Err(error) => {
            // 数据库无法打开时记录并终止启动。
            log("ERROR", &format!("打开数据库失败：{error}"));
            return Err(BootstrapError::Io(io::Error::other(error.to_string())));
        }
    };
    // 计算当日日志文件路径并转为字符串，供 IPC 层写入事件日志。
    let log_file = dev_kit_core::logging::daily_log_path(&log_base, now_millis())
        .to_string_lossy()
        .into_owned();
    // 构建服务运行时，接管数据库与数据根。
    let service_runtime = runtime::Runtime::new(database, &root);
    // 构建请求路由器，共享运行时并指定日志文件。
    let router = router::Router::new(service_runtime.clone(), &log_file);

    // 阻塞运行默认 IPC 服务，直到退出或出错。
    let result = tokio_runtime.block_on(ipc_server::serve_default(router, log_file));
    // 按结果记录服务退出日志。
    match &result {
        Ok(()) => log("INFO", "Agent IPC 服务已退出"),
        Err(error) => log("ERROR", &format!("Agent IPC 服务退出：{error}")),
    }
    // 无论正常退出还是出错，都先终止全部受管服务。
    service_runtime.terminate_all();
    // 把 IPC 错误转换为启动错误返回给宿主。
    result.map_err(BootstrapError::Io)
}

#[cfg(test)]
mod tests {
    // 复用启动错误类型。
    use super::*;

    #[test]
    fn bootstrap_errors_map_to_stable_codes() {
        // 单实例冲突应映射到专属错误码。
        assert_eq!(
            BootstrapError::SingleInstanceConflict.code(),
            ErrorCode::PlatformSingleInstanceConflict
        );
        // 初始化失败应映射到通用平台启动失败错误码。
        assert_eq!(
            BootstrapError::Io(io::Error::other("boom")).code(),
            ErrorCode::PlatformSingleInstanceFailed
        );
    }
}
