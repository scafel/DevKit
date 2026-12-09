//! 自动拉起 Agent：GUI 启动与“刷新/加载”时确保 Agent 在运行。
//!
//! 所属层：GUI 侧的进程协同工具，只负责找到并启动 Agent 可执行文件。
//! 约束：Agent 自身有单实例锁；重复拉起会立即退出，不会产生多个实例。

// 引入路径与子进程相关类型。
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
// 引入互斥量与原子标志，用于限流与退出控制。
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// 引入 IPC 方法定义，用于查询与停止已有 Agent。
use dev_kit_core::ipc::Method;

// 引入本 crate 的 IPC 客户端。
use crate::ipc;

// 两次自动拉起尝试之间的最小间隔。
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Agent 拉起器：节流启动尝试并记录退出状态。
#[derive(Default)]
pub struct AgentLauncher {
    // 上次尝试启动的时间，用于节流重复拉起。
    last_attempt: Mutex<Option<Instant>>,
    // 是否已进入退出流程。
    shutting_down: AtomicBool,
    // GUI 拉起的 Agent 子进程句柄；退出时显式结束并回收，避免进程与句柄残留。
    child: Mutex<Option<Child>>,
}

impl AgentLauncher {
    /// 退出流程开始后禁止再自动拉起 Agent，避免关闭过程中被订阅线程重新启动。
    pub fn begin_shutdown(&self) {
        // 置位退出标志，后续 ensure_running 会直接失败。
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    /// 分离子进程句柄但不结束 Agent（退出并保留服务，FR-009）。
    /// Drop 句柄不会终止子进程，Agent 可继续托管服务。
    pub fn detach(&self) {
        // 取走句柄并丢弃，进程继续运行。
        let _ = self.child_slot().take();
    }

    // 取子进程句柄锁；锁中毒时仍继续使用内部值。
    fn child_slot(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        // 忽略中毒标记，避免退出路径因锁状态被阻断。
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 清理已退出的子进程句柄；仍在运行或无法探测时保留。
    fn clear_exited_child(&self) {
        // 取出句柄槽位进行检查。
        let mut slot = self.child_slot();
        // 仅当进程已退出或探测失败时才释放句柄。
        let finished = slot
            .as_mut()
            .is_some_and(|child| !matches!(child.try_wait(), Ok(None)));
        if finished {
            // 取走句柄，Drop 时关闭进程句柄。
            let _ = slot.take();
        }
    }

    /// 在超时内等待 Agent 子进程退出，超时后强制结束并回收。
    pub fn reap(&self, timeout: Duration) {
        // 计算等待截止时间。
        let deadline = Instant::now() + timeout;
        loop {
            // 在独立作用域内探测子进程，跳出作用域后句柄借用即结束。
            let status = {
                // 取出句柄槽位。
                let mut slot = self.child_slot();
                match slot.as_mut() {
                    // 没有子进程说明已回收完毕。
                    None => return,
                    // 非阻塞探测一次。
                    Some(child) => child.try_wait(),
                }
            };
            // 已退出或探测失败：取走句柄，Drop 时关闭进程句柄。
            if !matches!(status, Ok(None)) {
                let _ = self.child_slot().take();
                return;
            }
            // 超过截止时间仍存活时强制结束并回收。
            if Instant::now() >= deadline {
                // 取出句柄后结束进程。
                if let Some(mut child) = self.child_slot().take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return;
            }
            // 短暂休眠后再次探测。
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // 确保 Agent 正在运行；必要时结束旧实例并启动本地实例。
    pub fn ensure_running(&self) -> Result<(), String> {
        // 已进入退出流程时不再拉起，避免关闭被打断。
        if self.shutting_down.load(Ordering::SeqCst) {
            // 返回退出中的提示。
            return Err("正在退出".to_owned());
        }
        // 先回收已退出的旧子进程句柄，避免句柄长期占用。
        self.clear_exited_child();
        // 端点可达时进一步确认是否为本地同目录的 Agent。
        if ipc::is_reachable() {
            // 查询已运行 Agent 的数据根与进程号。
            let probe = running_agent_probe();
            // 判断已运行实例是否就是本地目录对应的实例。
            let matched = match (&probe, local_agent_root()) {
                // 根目录非空且与本地目录一致才算匹配。
                (Some((root, _)), Some(expected)) if !root.is_empty() => same_path(root, &expected),
                // 其他情况一律视为不匹配。
                _ => false,
            };
            // 匹配时无需再启动。
            if matched {
                // 直接返回成功。
                return Ok(());
            }
            // 存在其他目录或旧版本实例时先将其替换掉。
            if let Some((root, pid)) = probe {
                // 记录正在切换实例，便于排查多实例问题。
                log(
                    "WARN",
                    &format!("检测到其他目录或旧版本的 Agent（{root}），正在切换为本地实例"),
                );
                // 请求旧实例强制退出。
                let _ = ipc::call(
                    Method::SystemShutdown,
                    serde_json::json!({ "force": true })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                // 最多等待 5 秒让旧实例自行退出。
                for _ in 0..50 {
                    // 端点消失即表示旧实例已退出。
                    if !ipc::is_reachable() {
                        // 提前结束等待。
                        break;
                    }
                    // 每轮等待 100 毫秒。
                    std::thread::sleep(Duration::from_millis(100));
                }
                // 旧实例仍在且拿得到进程号时强制结束进程。
                if ipc::is_reachable() && pid > 0 {
                    // 记录强杀决定。
                    log("WARN", &format!("Agent 未响应停止请求，结束进程 {pid}"));
                    // 按进程号结束旧实例。
                    terminate_agent_process(pid);
                    // 再等待最多 3 秒确认进程已消失。
                    for _ in 0..30 {
                        // 端点消失即结束等待。
                        if !ipc::is_reachable() {
                            // 提前退出循环。
                            break;
                        }
                        // 每轮等待 100 毫秒。
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }

        // 记录当前时间用于节流判断。
        let now = Instant::now();
        {
            // 取出上次尝试时间，锁中毒时仍继续使用。
            let mut last = self
                .last_attempt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // 距上次尝试不足间隔时不再重复启动。
            if last.is_some_and(|attempt| now.duration_since(attempt) < RETRY_INTERVAL) {
                // 返回等待提示。
                return Err("Agent 未运行，正在等待上次启动结果".to_owned());
            }
            // 记录本次尝试时间。
            *last = Some(now);
        }

        // 定位与 GUI 同目录的 Agent 可执行文件。
        let executable = agent_executable()?;
        // 创建启动命令。
        let mut command = Command::new(&executable);
        // 用空标准流启动，避免 Agent 继承 GUI 的标准句柄（管道/控制台）。
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            // 引入进程创建标志扩展。
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW：避免启动 Agent 时闪出控制台窗口。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            // 以无控制台方式启动。
            command.creation_flags(CREATE_NO_WINDOW);
        }
        // 启动子进程并保留句柄，退出时显式回收；失败时记录并返回可展示的错误。
        let child = command.spawn().map_err(|error| {
            // 拼装启动失败信息。
            let message = format!("启动 {} 失败：{error}", executable.display());
            // 记录错误日志。
            log("ERROR", &message);
            // 把错误信息交给调用方。
            message
        })?;
        // 保存子进程句柄，供退出路径等待或结束进程。
        *self.child_slot() = Some(child);

        // 最多等待 5 秒直到端点可达。
        for _ in 0..50 {
            // 端点可达说明 Agent 已就绪。
            if ipc::is_reachable() {
                // 记录启动成功。
                log("INFO", "Agent 已启动");
                // 返回成功。
                return Ok(());
            }
            // 每轮等待 100 毫秒。
            std::thread::sleep(Duration::from_millis(100));
        }
        // 超时仍未就绪，记录错误。
        log("ERROR", "Agent 启动超时");
        // 返回超时错误。
        Err("Agent 启动超时".to_owned())
    }
}

/// 已运行 Agent 的数据根与进程号；无法连接时返回 `None`。
fn running_agent_probe() -> Option<(String, u32)> {
    // 查询 Agent 状态；失败时整体返回 None。
    let status = ipc::call(Method::SystemGetStatus, serde_json::Map::new()).ok()?;
    // 取出状态中的 agent 段。
    let agent = status.get("agent")?;
    // 读取 Agent 的数据根目录。
    let root = agent
        .get("root")
        .and_then(|root| root.as_str())
        .unwrap_or_default()
        .to_owned();
    // 读取进程号，缺失或越界时记为 0（P2：u64→u32 截断改 try_from）。
    let pid = agent
        .get("pid")
        .and_then(|pid| pid.as_u64())
        .and_then(|pid| u32::try_from(pid).ok())
        .unwrap_or(0);
    // 返回数据根与进程号。
    Some((root, pid))
}

// 取 GUI 可执行文件所在目录，作为本地 Agent 的判定基准。
fn local_agent_root() -> Option<PathBuf> {
    // 从当前可执行文件推导父目录。
    std::env::current_exe()
        .ok()
        .and_then(|executable| executable.parent().map(Path::to_path_buf))
}

// 比较字符串路径与路径值是否指向同一位置。
fn same_path(left: &str, right: &Path) -> bool {
    // 左侧路径无法规范化时视为不同。
    let Ok(left) = std::fs::canonicalize(left) else {
        // 规范化失败直接判为不匹配。
        return false;
    };
    // 右侧路径无法规范化时同样判为不同。
    let Ok(right) = std::fs::canonicalize(right) else {
        // 规范化失败直接判为不匹配。
        return false;
    };
    // 忽略大小写比较，兼容 Windows 路径。
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

// 按进程号强制结束 Agent 进程。
fn terminate_agent_process(pid: u32) {
    // Windows 使用 taskkill 结束进程。
    #[cfg(windows)]
    {
        // 先核验映像路径，防止 PID 复用误杀无关进程（P2，契约 §3.5 身份语义）。
        if !is_dev_kit_agent(pid) {
            // 映像不符时放弃强杀并记录。
            log("WARN", &format!("进程 {pid} 映像不符，跳过强制结束"));
            return;
        }
        // 引入空标准流设置，避免弹窗与多余输出。
        use std::process::Stdio;
        // 调用 taskkill 强制结束指定进程。
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        // 类 Unix 系统用 kill -9 结束进程。
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
    }
}

// Windows 下核验进程映像文件名是否为 dev-kit-agent.exe；
// 打开进程失败或映像无法读取时一律返回 false，宁可不杀。
// 实现下沉 core（NFR-008）：`dev_kit_core::platform::process::image_name`。
#[cfg(windows)]
fn is_dev_kit_agent(pid: u32) -> bool {
    // 取映像文件名并与本应用分发的 Agent 精确比对。
    dev_kit_core::platform::process::image_name(pid)
        .is_some_and(|name| name.eq_ignore_ascii_case("dev-kit-agent.exe"))
}

/// 写入解压目录下的应用日志；GUI 无控制台，错误不能只靠 stderr。
fn log(level: &str, message: &str) {
    // 仅在定位到可执行文件目录时写日志。
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        // 忽略写入失败，避免影响拉起流程。
        let _ = dev_kit_core::logging::append_application_log(
            directory.join("logs/application"),
            level,
            message,
        );
    }
}

// 定位与 GUI 同目录的 Agent 可执行文件。
fn agent_executable() -> Result<PathBuf, String> {
    // 取当前 GUI 可执行文件路径。
    let current =
        std::env::current_exe().map_err(|error| format!("定位 GUI 可执行文件失败：{error}"))?;
    // 取安装目录，缺失时报错。
    let directory = current
        .parent()
        .ok_or_else(|| "无法确定安装目录".to_owned())?;
    // 按平台选择可执行文件名。
    let name = if cfg!(windows) {
        // Windows 需要 .exe 后缀。
        "dev-kit-agent.exe"
    } else {
        // 类 Unix 系统无需后缀。
        "dev-kit-agent"
    };
    // 返回同目录下的 Agent 路径。
    Ok(directory.join(name))
}
