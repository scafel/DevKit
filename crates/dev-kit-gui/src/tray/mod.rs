//! 系统托盘：由 GUI 进程绘制，按服务展示状态并触发操作（DC-09）。
//!
//! 所属层：GUI 展示层的托盘入口，托盘动作最终转成 IPC 请求。
//! 约束：关窗只收进托盘，不停止服务；托盘 Exit 与窗口退出走同一套二次确认。

/// 托盘菜单触发的动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    /// 打开主窗口。
    Open,
    /// 请求退出应用。
    Exit,
    /// 对指定服务执行操作。
    Service { id: String, action: ServiceAction },
}

/// 服务级托盘操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    /// 启动服务。
    Start,
    /// 停止服务。
    Stop,
    /// 重启服务。
    Restart,
}

/// 托盘菜单展示所需的最小服务信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    /// 服务标识。
    pub id: String,
    /// 服务展示名。
    pub name: String,
    /// 服务版本。
    pub version: String,
    /// 服务运行状态。
    pub state: String,
}

// Windows 下使用真实托盘实现。
#[cfg(windows)]
mod windows;
// 对外只暴露托盘类型，隐藏具体实现模块。
#[cfg(windows)]
pub use windows::Tray;

// 非 Windows 平台使用空实现，保证调用方无需分支。
#[cfg(not(windows))]
pub struct Tray;

// 非 Windows 平台的占位实现：不创建托盘，也不产生动作。
#[cfg(not(windows))]
impl Tray {
    // 直接返回空，表示当前平台没有托盘。
    pub fn new() -> Option<Self> {
        None
    }

    // 无托盘时忽略服务状态更新。
    pub fn update_services(&self, _services: Vec<ServiceStatus>) {}

    // 无托盘时永远没有待处理动作。
    pub fn poll(&self) -> Option<TrayAction> {
        None
    }
}

/// 托盘可用性判定结果（P1-5：Linux 桌面环境检测与降级文案）。
#[derive(Debug, Clone)]
pub struct TrayAvailability {
    /// 托盘是否可用。
    pub supported: bool,
    /// 平台/桌面环境描述文本（用于降级提示）。
    pub desktop: String,
    /// 不可用时的原因说明（用于日志）。
    pub reason: String,
}

/// 检测当前平台的托盘可用性。
pub fn availability() -> TrayAvailability {
    // Windows 具备完整托盘实现。
    #[cfg(windows)]
    {
        TrayAvailability {
            supported: true,
            desktop: "Windows".to_owned(),
            reason: String::new(),
        }
    }
    // Linux：当前无托盘实现，检测桌面环境用于降级提示（P1-5）。
    #[cfg(target_os = "linux")]
    {
        let desktop = linux_desktop();
        TrayAvailability {
            supported: false,
            desktop: desktop.clone(),
            reason: format!("Linux 桌面环境（{desktop}）暂无托盘实现，已降级为窗口模式"),
        }
    }
    // 其余平台同样降级为窗口模式。
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        TrayAvailability {
            supported: false,
            desktop: "未知平台".to_owned(),
            reason: "当前平台暂无托盘实现，已降级为窗口模式".to_owned(),
        }
    }
}

// Linux 桌面环境检测：按环境变量识别，供降级文案使用。
#[cfg(target_os = "linux")]
fn linux_desktop() -> String {
    // 优先 XDG_CURRENT_DESKTOP（冒号分隔可含多个桌面名）。
    if let Some(value) = std::env::var_os("XDG_CURRENT_DESKTOP") {
        let value = value.to_string_lossy().trim().to_owned();
        if !value.is_empty() {
            return value;
        }
    }
    // 其次 DESKTOP_SESSION。
    if let Some(value) = std::env::var_os("DESKTOP_SESSION") {
        let value = value.to_string_lossy().trim().to_owned();
        if !value.is_empty() {
            return value;
        }
    }
    // 图形会话存在但无法识别时提示未知会话。
    let has_graphics =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if has_graphics {
        "未知图形会话".to_owned()
    } else {
        "无图形会话".to_owned()
    }
}
