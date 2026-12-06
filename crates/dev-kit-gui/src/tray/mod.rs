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
