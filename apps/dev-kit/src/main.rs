//! DevKit GUI 可执行入口。
//!
//! 发布版为 Windows 子系统程序：双击启动不弹出控制台窗口；
//! Slint 窗口、ViewModel 与托盘由 `dev-kit-gui` 提供。
//!
//! 启动流程：进程入口 -> `dev_kit_gui::bootstrap()` 初始化日志、数据库、
//! Agent 连接与 Slint 界面，随后进入界面事件循环。
// Windows 专用：链接为 GUI 子系统，避免额外弹出控制台窗口
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

// 程序主入口，无参数，返回值由运行时约定
fn main() {
    // 委托 dev-kit-gui 完成全部初始化并运行界面事件循环
    dev_kit_gui::bootstrap();
}
