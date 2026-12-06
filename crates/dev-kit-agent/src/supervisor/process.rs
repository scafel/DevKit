//! 进程启动、优雅停止与强制退出。
//!
//! 所属层：dev-kit-agent 的服务监督子模块，负责操作系统层面的进程控制。
//!
//! 不自动强杀：停止请求只发送一次优雅信号；30 秒后仍由 UI 决定是否点“强制退出”。
//! 输出统一追加到 `logs/service/<service_id>/<date>.log`；同一服务同一时刻只允许一个受管进程。

use std::collections::HashMap;
use std::fmt;
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;

use dev_kit_core::domain::Uuid;
use dev_kit_core::error::ErrorCode;

/// 启动参数。
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    // 待启动的可执行文件路径。
    pub executable: PathBuf,
    // 传给可执行文件的命令行参数。
    pub args: Vec<String>,
    // 子进程的工作目录。
    pub working_directory: PathBuf,
    // 追加到子进程环境的键值对。
    pub environment: Vec<(String, String)>,
    // 标准输出重定向文件路径。
    pub stdout_path: PathBuf,
    // 标准错误重定向文件路径。
    pub stderr_path: PathBuf,
}

/// 进程监督错误，携带稳定错误码与可读信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorError {
    // 对外暴露的稳定错误码。
    pub code: ErrorCode,
    // 便于日志与界面展示的描述。
    pub message: String,
}

impl SupervisorError {
    /// 以错误码与消息构造错误。
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for SupervisorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 输出“错误码: 描述”的统一格式。
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for SupervisorError {}

/// 进程表；同一服务同一时刻最多一个受管进程。
#[derive(Default)]
pub struct ProcessSupervisor {
    // 受管子进程句柄，按服务标识索引。
    children: Mutex<HashMap<Uuid, ManagedProcess>>,
    // 已退出但尚未被上层取走的退出状态。
    exited: Mutex<HashMap<Uuid, ExitStatus>>,
}

/// 单个受管进程的句柄及其平台附加资源。
struct ManagedProcess {
    // 子进程句柄，用于探测存活与终止。
    child: Child,
    // 启动时捕获的进程身份（创建时间/映像路径等），供终止前核验。
    identity: Option<String>,
    // Windows 下关联的 Job Object 句柄，用于整棵进程树回收。
    #[cfg(windows)]
    job: usize,
}

/// 启动成功后的进程标识：pid 与启动时捕获的进程身份。
pub struct StartedProcess {
    // 子进程 pid。
    pub pid: u32,
    // 启动时捕获的进程身份；无法捕获时为 None。
    pub identity: Option<String>,
}

impl ProcessSupervisor {
    /// 创建空进程表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 启动进程并登记 pid 与进程身份（P0-1：身份在启动时捕获并持久化）。
    pub fn start(&self, service_id: Uuid, spec: &LaunchSpec) -> Result<StartedProcess, SupervisorError> {
        // 确保日志输出目录存在，供子进程重定向写入。
        if let Some(parent) = spec.stdout_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                SupervisorError::new(
                    ErrorCode::ServiceStartFailed,
                    format!("创建服务日志目录失败：{error}"),
                )
            })?;
        }
        // 以追加方式打开 stdout 文件，避免覆盖历史输出。
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&spec.stdout_path)
            .map_err(|error| {
                SupervisorError::new(
                    ErrorCode::ServiceStartFailed,
                    format!("打开 stdout 文件失败：{error}"),
                )
            })?;
        // 以追加方式打开 stderr 文件。
        let stderr = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&spec.stderr_path)
            .map_err(|error| {
                SupervisorError::new(
                    ErrorCode::ServiceStartFailed,
                    format!("打开 stderr 文件失败：{error}"),
                )
            })?;

        // 构建子进程命令，先设置参数、工作目录与标准流。
        let mut command = Command::new(&spec.executable);
        command
            .args(&spec.args)
            .current_dir(&spec.working_directory)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        // 逐项追加清单声明的环境变量。
        for (key, value) in &spec.environment {
            command.env(key, value);
        }

        // Windows 下以新进程组启动，便于后续发送控制台事件。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NEW_PROCESS_GROUP 常量值。
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        // Linux 下新建会话并成为进程组首领（P1-8），使 force_exit 可
        // 通过 kill(-pgid) 整组回收整棵进程树。
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // pre_exec 在 fork 之后 exec 之前运行，setsid 为异步信号安全调用。
            unsafe {
                command.pre_exec(|| {
                    // 新建会话；成功后子进程 pgid == 自身 pid。
                    libc::setsid();
                    Ok(())
                });
            }
        }

        // 真正创建子进程，失败时统一映射为启动失败。
        let child = command.spawn().map_err(|error| {
            SupervisorError::new(
                ErrorCode::ServiceStartFailed,
                format!("启动进程失败：{error}"),
            )
        })?;
        // 记录子进程 pid，供调用方持久化与服务停止使用。
        let pid = child.id();
        // 启动后立即捕获进程身份（P0-1：创建时间/映像路径等，供后续核验）。
        let identity = capture_identity(pid);

        // 加锁访问进程表，互斥体中毒时取回内部数据。
        let mut children = self
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 已存在受管进程说明违反“单服务单进程”约束，需拒绝本次启动。
        if children.contains_key(&service_id) {
            // 本次已创建的进程不能留下，先结束并回收再返回错误。
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(SupervisorError::new(
                ErrorCode::ServiceStartFailed,
                "该服务已有受管进程",
            ));
        }
        // 登记子进程；Windows 下同时挂入 Job Object 以便树形回收。
        children.insert(
            service_id,
            ManagedProcess {
                child,
                identity: identity.clone(),
                #[cfg(windows)]
                job: job::attach(pid).unwrap_or(0),
            },
        );
        // 返回 pid 与捕获到的进程身份，供调用方持久化。
        Ok(StartedProcess { pid, identity })
    }

    /// 非阻塞回收：进程已退出时移除并返回退出状态。
    pub fn try_wait(&self, service_id: Uuid) -> Option<ExitStatus> {
        // 优先取走此前已缓存但未被消费的退出状态。
        if let Some(status) = self
            .exited
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&service_id)
        {
            return Some(status);
        }
        // 加锁访问进程表以探测子进程状态。
        let mut children = self
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 非阻塞探测一次，未退出时返回 None。
        let status = children
            .get_mut(&service_id)
            .and_then(|managed| managed.child.try_wait().ok().flatten());
        // 已退出则移除记录并释放平台句柄。
        if status.is_some()
            && let Some(managed) = children.remove(&service_id)
        {
            #[cfg(windows)]
            job::close(managed.job);
            drop(managed);
        }
        status
    }

    /// 判断服务进程当前是否仍在运行。
    pub fn is_running(&self, service_id: Uuid) -> bool {
        // 已被标记为退出的服务直接判为未运行。
        if self
            .exited
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&service_id)
        {
            return false;
        }
        // 在独立作用域内探测子进程，避免长时间持锁。
        let status = {
            let mut children = self
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match children.get_mut(&service_id) {
                // 无受管进程即未运行。
                None => return false,
                // 有句柄时非阻塞探测一次。
                Some(managed) => match managed.child.try_wait() {
                    // 仍存活直接返回运行中。
                    Ok(None) => return true,
                    // 已退出则移除句柄并记录退出状态。
                    Ok(Some(status)) => {
                        if let Some(managed) = children.remove(&service_id) {
                            #[cfg(windows)]
                            job::close(managed.job);
                            drop(managed);
                        }
                        Some(status)
                    }
                    // 探测失败按未运行处理，交由恢复流程复核。
                    Err(_) => return false,
                },
            }
        };
        // 把探测到的退出状态缓存起来供 try_wait 消费。
        if let Some(status) = status {
            self.exited
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(service_id, status);
        }
        false
    }

    /// 发送一次优雅停止信号；不做强杀（P0-1：发信号前必须核验进程身份）。
    ///
    /// `expected_identity` 为启动时持久化的进程身份；缺失或核验失败时
    /// 拒绝发信号并返回 `SERVICE.IDENTITY_UNVERIFIED`，绝不误杀 PID 复用后的无关进程。
    pub fn signal_graceful(
        pid: u32,
        expected_identity: Option<&str>,
    ) -> Result<(), SupervisorError> {
        // 发信号前核验身份，失败即拒绝（PRD §8：不得仅凭 PID 终止进程）。
        verify_identity(pid, expected_identity)?;
        // 身份核验通过后发送优雅停止信号。
        send_graceful_signal(pid)
    }

    /// 按 Manifest `signal` 枚举发送对应信号（P1-8，契约 §3.13）。
    ///
    /// `signal` 取 `terminate`/`kill`/`interrupt`，与 [`Self::signal_graceful`]
    /// 一样先核验进程身份，核验失败不发任何信号。
    pub fn signal_with(
        pid: u32,
        expected_identity: Option<&str>,
        signal: dev_kit_core::manifest::Signal,
    ) -> Result<(), SupervisorError> {
        // 发信号前核验身份，失败即拒绝（P0-1）。
        verify_identity(pid, expected_identity)?;
        // 按枚举分发到具体信号实现。
        match signal {
            // terminate：优雅停止（控制台事件/窗口消息/taskkill 或 SIGTERM）。
            dev_kit_core::manifest::Signal::Terminate => send_graceful_signal(pid),
            // kill：强制终止（SIGKILL / taskkill /F）。
            dev_kit_core::manifest::Signal::Kill => send_kill_signal(pid),
            // interrupt：中断（SIGINT / CTRL_BREAK）。
            dev_kit_core::manifest::Signal::Interrupt => send_interrupt_signal(pid),
        }
    }

    /// 强制退出（仅由用户在 60 秒后显式触发）。
    ///
    /// 终止走子进程/Job Object 句柄（非裸 PID，天然免疫 PID 复用）；
    /// 启动时已记录身份的，终止前仍做一次核验（P0-1 防御），不一致即拒绝。
    pub fn force_stop(&self, service_id: Uuid) -> Result<(), SupervisorError> {
        // 加锁取出该服务的受管进程。
        let mut children = self
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 没有受管进程说明无需处理。
        let Some(mut managed) = children.remove(&service_id) else {
            return Ok(());
        };
        // 有身份记录时终止前核验一次，不一致则拒绝终止并保留跟踪。
        if let Some(expected) = managed.identity.as_deref() {
            // 以当前 pid 捕获身份与启动记录比对。
            if capture_identity(managed.child.id()).as_deref() != Some(expected) {
                // 放回进程表，保持跟踪，交由上层置 Unknown。
                children.insert(service_id, managed);
                return Err(SupervisorError::new(
                    ErrorCode::ServiceIdentityUnverified,
                    "进程身份与记录不一致，拒绝强制终止",
                ));
            }
        }
        // 清除可能残留的退出状态缓存。
        self.exited
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&service_id);
        // Windows 下先终止整个 Job Object 子树。
        #[cfg(windows)]
        job::terminate(managed.job);
        // Linux 下先杀整棵进程组树（子进程以 setsid 启动，pgid == pid，P1-8）。
        #[cfg(unix)]
        {
            let pid = managed.child.id() as libc::pid_t;
            // 负号表示向整个进程组发送 SIGKILL。
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        // 终止主进程并等待其回收，忽略终止失败。
        let _ = managed.child.kill();
        let _ = managed.child.wait();
        Ok(())
    }

    /// 真退出时终止全部受管进程。
    pub fn force_stop_all(&self) {
        // 加锁并一次性排空进程表。
        let mut children = self
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 逐个终止受管进程及其平台资源。
        for (_, mut managed) in children.drain() {
            #[cfg(windows)]
            job::terminate(managed.job);
            // Linux 下先杀整棵进程组树（P1-8）。
            #[cfg(unix)]
            {
                let pid = managed.child.id() as libc::pid_t;
                // 负号表示向整个进程组发送 SIGKILL。
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            let _ = managed.child.kill();
            let _ = managed.child.wait();
        }
        // 清空退出状态缓存，避免遗留脏数据。
        self.exited
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// 返回当前仍受管的进程数量。
    pub fn tracked_count(&self) -> usize {
        self.children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// 发送优雅停止信号（不做身份核验，由调用方负责）。
///
/// Unix 发 SIGTERM；Windows 依次尝试控制台事件、窗口消息与 taskkill。
fn send_graceful_signal(pid: u32) -> Result<(), SupervisorError> {
    // Unix 下发送 SIGTERM 请求进程自行退出。
    #[cfg(unix)]
    {
        let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        // 返回非零表示信号发送失败。
        if result != 0 {
            return Err(SupervisorError::new(
                ErrorCode::ServiceStopFailed,
                format!("发送 SIGTERM 失败：{}", std::io::Error::last_os_error()),
            ));
        }
        Ok(())
    }
    // Windows 下依次尝试控制台事件、窗口消息与 taskkill。
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
        // 子进程以 CREATE_NEW_PROCESS_GROUP 启动，优先发送 CTRL_BREAK。
        if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) } != 0 {
            return Ok(());
        }
        // 无控制台窗口的 GUI 进程：向顶层窗口发送 WM_CLOSE（等价停止请求）。
        if post_close_to_process_windows(pid) > 0 {
            return Ok(());
        }
        // 兜底 taskkill（不带 /F），不强制终止。
        let status = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| {
                SupervisorError::new(
                    ErrorCode::ServiceStopFailed,
                    format!("调用 taskkill 失败：{error}"),
                )
            })?;
        // taskkill 返回失败说明未能发出停止请求。
        if !status.success() {
            return Err(SupervisorError::new(
                ErrorCode::ServiceStopFailed,
                format!("taskkill 返回失败：{status}"),
            ));
        }
        Ok(())
    }
}

/// 发送强制终止信号（不做身份核验，由调用方负责）。
///
/// Unix 发 SIGKILL；Windows 用 taskkill /F 整树强杀。
fn send_kill_signal(pid: u32) -> Result<(), SupervisorError> {
    // Unix 下发送 SIGKILL 强制终止。
    #[cfg(unix)]
    {
        let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        // 返回非零表示信号发送失败。
        if result != 0 {
            return Err(SupervisorError::new(
                ErrorCode::ServiceStopFailed,
                format!("发送 SIGKILL 失败：{}", std::io::Error::last_os_error()),
            ));
        }
        Ok(())
    }
    // Windows 下用 taskkill /F /T 强制终止整棵进程树。
    #[cfg(windows)]
    {
        let status = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| {
                SupervisorError::new(
                    ErrorCode::ServiceStopFailed,
                    format!("调用 taskkill 失败：{error}"),
                )
            })?;
        // taskkill 返回失败说明未能终止。
        if !status.success() {
            return Err(SupervisorError::new(
                ErrorCode::ServiceStopFailed,
                format!("taskkill 返回失败：{status}"),
            ));
        }
        Ok(())
    }
}

/// 发送中断信号（不做身份核验，由调用方负责）。
///
/// Unix 发 SIGINT；Windows 无对等信号，以 CTRL_BREAK 代替。
fn send_interrupt_signal(pid: u32) -> Result<(), SupervisorError> {
    // Unix 下发送 SIGINT 中断进程。
    #[cfg(unix)]
    {
        let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
        // 返回非零表示信号发送失败。
        if result != 0 {
            return Err(SupervisorError::new(
                ErrorCode::ServiceStopFailed,
                format!("发送 SIGINT 失败：{}", std::io::Error::last_os_error()),
            ));
        }
        Ok(())
    }
    // Windows 无对等 SIGINT，向进程组发送 CTRL_BREAK。
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
        // 以 CTRL_BREAK 模拟中断。
        if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) } != 0 {
            return Ok(());
        }
        Err(SupervisorError::new(
            ErrorCode::ServiceStopFailed,
            "发送 CTRL_BREAK 失败",
        ))
    }
}

/// 捕获指定 pid 的进程身份（P0-1）：Windows 为创建时间+映像路径，
/// Linux 为 /proc starttime+exe+pgid；无法捕获或平台不支持时返回 None。
pub fn capture_identity(pid: u32) -> Option<String> {
    // Windows：进程创建时间 + 映像路径（大小写不敏感，统一小写）。
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, FALSE};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            // 以查询权限打开目标进程；失败即无法核验。
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if process.is_null() {
                return None;
            }
            // 读取进程创建时间，作为防 PID 复用的核心标识。
            let mut creation: FILETIME = std::mem::zeroed();
            let mut exit: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
                CloseHandle(process);
                return None;
            }
            // 读取映像路径，作为身份的第二重佐证。
            let mut buffer = vec![0u16; 32_768];
            let mut size = buffer.len() as u32;
            if QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size) == 0 {
                CloseHandle(process);
                return None;
            }
            CloseHandle(process);
            // 路径统一小写后参与比较，规避 Windows 大小写差异。
            let path = String::from_utf16_lossy(&buffer[..size as usize]).to_lowercase();
            // FILETIME 合成为 64 位原始值，以十六进制紧凑存储。
            let created =
                ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
            Some(format!("win:1:{created:x}:{path}"))
        }
    }
    // Linux：/proc starttime + exe + pgid。
    #[cfg(target_os = "linux")]
    {
        // 读取 /proc/<pid>/stat，解析 pgrp 与 starttime 字段。
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // comm 字段可含空格/括号，从最后一个 ')' 之后按空格切分。
        let rest = stat.rsplit_once(')')?.1;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // 去掉 pid/comm 后 fields[0]=state(3)；pgrp 为第 5 字段 → [2]。
        let pgrp: u64 = fields.get(2)?.parse().ok()?;
        // starttime 为第 22 字段 → [19]。
        let starttime: u64 = fields.get(19)?.parse().ok()?;
        // 读取 exe 符号链接作为身份的第二重佐证。
        let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()?
            .to_string_lossy()
            .into_owned();
        Some(format!("lin:1:{starttime:x}:{pgrp:x}:{exe}"))
    }
    // 其它平台不支持身份捕获。
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// 核验 pid 当前身份是否与记录一致（P0-1）。
///
/// 记录缺失或无法核验、以及身份不一致（疑似 PID 复用）时，
/// 一律返回 `SERVICE.IDENTITY_UNVERIFIED`（契约 §6.3），调用方应置 Unknown 并拒绝操作。
pub fn verify_identity(pid: u32, expected_identity: Option<&str>) -> Result<(), SupervisorError> {
    // 没有身份记录时不得仅凭 PID 操作。
    let Some(expected) = expected_identity else {
        return Err(SupervisorError::new(
            ErrorCode::ServiceIdentityUnverified,
            "进程身份未记录，拒绝仅凭 PID 操作",
        ));
    };
    // 捕获当前身份并与记录比对。
    match capture_identity(pid) {
        // 身份一致，放行。
        Some(current) if current == expected => Ok(()),
        // 身份不一致，疑似 PID 复用。
        Some(_) => Err(SupervisorError::new(
            ErrorCode::ServiceIdentityUnverified,
            "进程身份与记录不一致，疑似 PID 已复用",
        )),
        // 无法捕获身份，同样拒绝。
        None => Err(SupervisorError::new(
            ErrorCode::ServiceIdentityUnverified,
            "无法核验进程身份",
        )),
    }
}

/// 向指定进程的所有顶层窗口发送 WM_CLOSE，返回命中窗口数。
#[cfg(windows)]
fn post_close_to_process_windows(pid: u32) -> u32 {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    // 枚举窗口的回调：命中目标进程即投递关闭消息。
    unsafe extern "system" fn callback(window: HWND, parameter: LPARAM) -> i32 {
        // 将参数还原为 (目标 pid, 命中计数) 的可变状态。
        let state = unsafe { &mut *(parameter as *mut (u32, u32)) };
        let mut owner = 0u32;
        unsafe {
            // 查询该窗口所属进程。
            GetWindowThreadProcessId(window, &mut owner);
            // 属于目标进程时发送关闭消息并累加计数。
            if owner == state.0 {
                PostMessageW(window, WM_CLOSE, 0, 0);
                state.1 += 1;
            }
        }
        // 返回 1 继续枚举后续窗口。
        1
    }

    // 以目标 pid 和零计数初始化状态。
    let mut state = (pid, 0u32);
    unsafe {
        // 枚举所有顶层窗口，逐个调用回调。
        EnumWindows(Some(callback), &mut state as *mut (u32, u32) as LPARAM);
    }
    // 返回实际发送到消息的窗口数量。
    state.1
}

// Windows Job Object 封装：把子进程挂入作业对象实现树形回收。
#[cfg(windows)]
mod job {
    //! Windows Job Object：子进程退出/Agent 退出时回收整棵进程树。
    use std::mem::size_of;

    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// 创建作业对象并把目标进程加入，返回句柄值；失败返回 None。
    pub fn attach(pid: u32) -> Option<usize> {
        unsafe {
            // 创建匿名作业对象。
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            // 创建失败直接放弃，退化为普通子进程管理。
            if job.is_null() {
                return None;
            }
            // 初始化扩展限制结构并置零。
            let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            // 设置“最后一个句柄关闭时终止作业内进程”。
            information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // 将限制配置写入作业对象。
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &information as *const _ as *const core::ffi::c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            // 配置失败则关闭句柄并返回空。
            if configured == 0 {
                CloseHandle(job);
                return None;
            }

            // 以所需权限打开目标进程句柄。
            let process = OpenProcess(
                PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_INFORMATION,
                FALSE,
                pid,
            );
            // 打开进程失败时清理作业对象句柄。
            if process.is_null() {
                CloseHandle(job);
                return None;
            }
            // 把进程加入作业对象，随后释放进程句柄。
            let assigned = AssignProcessToJobObject(job, process);
            CloseHandle(process);
            // 加入失败时清理作业对象句柄。
            if assigned == 0 {
                CloseHandle(job);
                return None;
            }
            // 返回作业句柄数值供后续终止/关闭使用。
            Some(job as usize)
        }
    }

    /// 终止作业内全部进程并关闭句柄。
    pub fn terminate(job: usize) {
        // 句柄为 0 表示未成功附加，无需处理。
        if job != 0 {
            unsafe {
                // 强制终止作业内所有进程。
                TerminateJobObject(job as HANDLE, 1);
                // 关闭作业对象句柄。
                CloseHandle(job as HANDLE);
            }
        }
    }

    /// 仅关闭作业对象句柄，交给 KILL_ON_JOB_CLOSE 回收进程。
    pub fn close(job: usize) {
        // 有效句柄才执行关闭。
        if job != 0 {
            unsafe {
                CloseHandle(job as HANDLE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // 复用监督器与启动参数类型。
    use super::*;

    /// 构造一个长期运行的睡眠/等待进程，用于测试启动与停止。
    fn sleeper_spec(output: PathBuf) -> LaunchSpec {
        // Windows 用 ping 轮询模拟长时间运行。
        #[cfg(windows)]
        let (executable, args) = (
            PathBuf::from("cmd.exe"),
            vec!["/C".to_owned(), "ping -n 30 127.0.0.1 > NUL".to_owned()],
        );
        // Unix 用 sleep 模拟长时间运行。
        #[cfg(unix)]
        let (executable, args) = (
            PathBuf::from("/bin/sh"),
            vec!["-c".to_owned(), "sleep 30".to_owned()],
        );

        // 输出重定向到临时目录下的独立文件。
        LaunchSpec {
            executable,
            args,
            working_directory: std::env::temp_dir(),
            environment: Vec::new(),
            stdout_path: output.clone().with_extension("stdout.log"),
            stderr_path: output.with_extension("stderr.log"),
        }
    }

    #[test]
    fn starts_and_force_stops_process() {
        // 建立空监督器并生成服务标识。
        let supervisor = ProcessSupervisor::new();
        let service_id = Uuid::new_v4();
        // 用服务标识生成唯一的输出日志前缀。
        let output = std::env::temp_dir().join(format!("devkit-{service_id}.log"));

        // 启动睡眠进程并校验返回的有效 pid。
        let started = supervisor.start(service_id, &sleeper_spec(output)).unwrap();
        assert!(started.pid > 0);
        // 启动后应被判定为运行中。
        assert!(supervisor.is_running(service_id));

        // 强制退出后应不再运行。
        supervisor.force_stop(service_id).unwrap();
        assert!(!supervisor.is_running(service_id));
        // 进程表应被清空。
        assert_eq!(supervisor.tracked_count(), 0);
    }

    #[test]
    fn signal_with_kill_terminates_process() {
        // 建立空监督器并生成服务标识。
        let supervisor = ProcessSupervisor::new();
        let service_id = Uuid::new_v4();
        let output = std::env::temp_dir().join(format!("devkit-{service_id}.log"));

        // 启动睡眠进程并取得身份。
        let started = supervisor.start(service_id, &sleeper_spec(output)).unwrap();
        let identity = started.identity.clone().unwrap();

        // 无身份记录时 signal_with 应拒绝（P0-1 贯穿所有信号口）。
        let rejected = ProcessSupervisor::signal_with(
            started.pid,
            None,
            dev_kit_core::manifest::Signal::Kill,
        );
        assert_eq!(
            rejected.unwrap_err().code,
            ErrorCode::ServiceIdentityUnverified
        );

        // 按 kill 枚举发送强制终止信号（P1-8），进程应退出。
        ProcessSupervisor::signal_with(
            started.pid,
            Some(&identity),
            dev_kit_core::manifest::Signal::Kill,
        )
        .unwrap();
        // 轮询等待进程退出（信号送达后短暂延迟）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // 在截止时间前反复探测。
        while supervisor.is_running(service_id) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // 进程应已退出。
        assert!(!supervisor.is_running(service_id));

        // 清理跟踪状态。
        let _ = supervisor.force_stop(service_id);
    }

    #[test]
    fn captures_and_verifies_process_identity() {
        // 建立空监督器并生成服务标识。
        let supervisor = ProcessSupervisor::new();
        let service_id = Uuid::new_v4();
        let output = std::env::temp_dir().join(format!("devkit-{service_id}.log"));

        // 启动后应返回捕获的进程身份。
        let started = supervisor.start(service_id, &sleeper_spec(output)).unwrap();
        // Windows/Linux 下应能捕获到身份。
        let identity = started.identity.clone().unwrap();
        // 身份应与独立捕获结果一致（稳定标识）。
        assert_eq!(capture_identity(started.pid).as_deref(), Some(identity.as_str()));
        // 以正确身份核验应通过。
        assert!(verify_identity(started.pid, Some(&identity)).is_ok());

        // 以错误身份核验应被拒绝（疑似 PID 复用场景不误杀）。
        let mismatch = verify_identity(started.pid, Some("bogus-identity"));
        assert_eq!(mismatch.unwrap_err().code, ErrorCode::ServiceIdentityUnverified);
        // 无身份记录时应拒绝仅凭 PID 操作。
        let missing = verify_identity(started.pid, None);
        assert_eq!(missing.unwrap_err().code, ErrorCode::ServiceIdentityUnverified);

        // 强制退出（带防御性核验）应正常终止。
        supervisor.force_stop(service_id).unwrap();
        assert_eq!(supervisor.tracked_count(), 0);
    }

    #[test]
    fn signal_graceful_rejects_without_identity() {
        // 建立空监督器并生成服务标识。
        let supervisor = ProcessSupervisor::new();
        let service_id = Uuid::new_v4();
        let output = std::env::temp_dir().join(format!("devkit-{service_id}.log"));

        // 启动睡眠进程。
        let started = supervisor.start(service_id, &sleeper_spec(output)).unwrap();
        // 无身份记录时发送信号应被拒绝。
        let rejected = ProcessSupervisor::signal_graceful(started.pid, None);
        assert_eq!(rejected.unwrap_err().code, ErrorCode::ServiceIdentityUnverified);
        // 被拒绝后进程应仍在运行（未被误杀）。
        assert!(supervisor.is_running(service_id));
        // 身份不一致时同样拒绝。
        let rejected = ProcessSupervisor::signal_graceful(started.pid, Some("bogus-identity"));
        assert_eq!(rejected.unwrap_err().code, ErrorCode::ServiceIdentityUnverified);
        assert!(supervisor.is_running(service_id));

        // 清理测试进程。
        supervisor.force_stop(service_id).unwrap();
    }

    #[test]
    fn try_wait_reports_exited_process() {
        // 建立空监督器并生成服务标识。
        let supervisor = ProcessSupervisor::new();
        let service_id = Uuid::new_v4();
        // 生成唯一的输出日志前缀。
        let output = std::env::temp_dir().join(format!("devkit-{service_id}.log"));

        // Windows 下用一个立即以非零码退出的命令。
        #[cfg(windows)]
        let spec = LaunchSpec {
            executable: PathBuf::from("cmd.exe"),
            args: vec!["/C".to_owned(), "exit 3".to_owned()],
            working_directory: std::env::temp_dir(),
            environment: Vec::new(),
            stdout_path: output.clone().with_extension("stdout.log"),
            stderr_path: output.with_extension("stderr.log"),
        };
        // Unix 下用同样的方式立即退出。
        #[cfg(unix)]
        let spec = LaunchSpec {
            executable: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), "exit 3".to_owned()],
            working_directory: std::env::temp_dir(),
            environment: Vec::new(),
            stdout_path: output.clone().with_extension("stdout.log"),
            stderr_path: output.with_extension("stderr.log"),
        };

        // 启动会立即退出的进程。
        supervisor.start(service_id, &spec).unwrap();
        let mut status = None;
        // 轮询等待退出状态出现，最多约 2.5 秒。
        for _ in 0..50 {
            status = supervisor.try_wait(service_id);
            // 拿到退出状态即可提前结束轮询。
            if status.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // 最终应能观察到退出。
        assert!(status.is_some());
        // 回收后进程表应为空。
        assert_eq!(supervisor.tracked_count(), 0);
    }
}
