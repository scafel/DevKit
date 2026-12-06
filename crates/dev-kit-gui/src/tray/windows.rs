//! Windows 托盘实现（tray-icon crate）：菜单按服务动态生成。
//!
//! 所属层：GUI 展示层的 Windows 托盘细节实现。
//! 约束：菜单只在服务状态变化时重建；动作通过回调交给主线程处理。

// 引入单元可变容器与哈希表，用于缓存菜单动作映射。
use std::cell::RefCell;
use std::collections::HashMap;

// 引入托盘图标与菜单相关的第三方类型。
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

// 引入父模块定义的托盘动作与服务状态类型。
use super::{ServiceAction, ServiceStatus, TrayAction};

/// 托盘图标（32×32 RGBA），来自界面 logo 裁剪，构建时直接嵌入。
const TRAY_ICON_RGBA: &[u8] = include_bytes!("../../ui/assets/tray_icon.rgba");
// 托盘图标的边长像素。
const TRAY_ICON_SIZE: u32 = 32;

// “打开主窗口”菜单项的标识。
const OPEN_ID: &str = "devkit.open";
// “退出”菜单项的标识。
const EXIT_ID: &str = "devkit.exit";
// 无服务时占位菜单项的标识。
const EMPTY_ID: &str = "devkit.empty";

/// 托盘句柄：持有图标实例与菜单动作映射。
pub struct Tray {
    // 托盘图标本体，负责菜单与悬浮提示。
    icon: TrayIcon,
    // 菜单项标识到动作的映射，用于把点击转成 TrayAction。
    actions: RefCell<HashMap<MenuId, TrayAction>>,
    // 上次构建菜单时的状态签名，用于跳过无意义的重建。
    signature: RefCell<String>,
}

impl Tray {
    // 创建托盘；图标或托盘初始化失败时返回 None。
    pub fn new() -> Option<Self> {
        // 从内嵌 RGBA 数据生成托盘图标，失败则记录并放弃创建。
        let icon = match Icon::from_rgba(TRAY_ICON_RGBA.to_vec(), TRAY_ICON_SIZE, TRAY_ICON_SIZE) {
            // 图标生成成功，直接使用。
            Ok(icon) => icon,
            // 图标数据异常时记录日志并返回空。
            Err(error) => {
                // 记录图标生成失败原因。
                log_tray_error(&format!("托盘图标生成失败：{error}"));
                // 没有图标就不再创建托盘。
                return None;
            }
        };
        // 先构建初始空菜单及其动作映射。
        let (menu, actions) = build_menu(&[]);
        // 组装并创建系统托盘，失败时同样放弃。
        let tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("DevKit")
            .with_icon(icon)
            .build()
        {
            // 托盘创建成功。
            Ok(tray) => tray,
            // 系统不允许创建托盘时记录并返回空。
            Err(error) => {
                // 记录托盘创建失败原因。
                log_tray_error(&format!("系统托盘创建失败：{error}"));
                // 告知调用方当前无托盘能力。
                return None;
            }
        };
        // 记录托盘创建成功。
        log_tray("INFO", "系统托盘已创建");

        // 保存托盘句柄与初始菜单映射。
        Some(Self {
            icon: tray,
            actions: RefCell::new(actions),
            signature: RefCell::new(String::new()),
        })
    }

    /// 按最新服务状态重建菜单；状态未变化时不重建，避免菜单闪烁。
    pub fn update_services(&self, services: Vec<ServiceStatus>) {
        // 用服务字段拼出签名，作为是否重建菜单的判断依据。
        let signature = services
            .iter()
            .map(|service| {
                format!(
                    "{}|{}|{}|{}",
                    service.id, service.name, service.version, service.state
                )
            })
            .collect::<Vec<_>>()
            .join(";");
        // 签名与上次一致说明界面无变化，直接返回。
        if *self.signature.borrow() == signature {
            // 跳过重建以避免菜单闪烁。
            return;
        }
        // 状态有变化：按新服务列表重建菜单与动作映射。
        let (menu, actions) = build_menu(&services);
        // 把新菜单设置到托盘图标上。
        self.icon.set_menu(Some(Box::new(menu)));
        // 统计运行中的服务数量，用于悬浮提示。
        let running = services
            .iter()
            .filter(|service| is_running(&service.state))
            .count();
        // 更新悬浮提示，展示运行数与服务总数。
        self.icon
            .set_tooltip(Some(format!(
                "DevKit · {running} 运行 / {} 服务",
                services.len()
            )))
            .ok();
        // 替换动作映射，使后续点击能对应到新菜单。
        *self.actions.borrow_mut() = actions;
        // 记录本次签名，供下次比较。
        *self.signature.borrow_mut() = signature;
        // 记录菜单刷新结果。
        log_tray(
            "INFO",
            &format!("托盘菜单已更新：{} 个服务", services.len()),
        );
    }

    // 非阻塞取出一个托盘动作；没有事件时返回 None。
    pub fn poll(&self) -> Option<TrayAction> {
        // 尝试从全局菜单事件队列取一条事件。
        let event = MenuEvent::receiver().try_recv().ok()?;
        // 把菜单标识映射回业务动作。
        self.actions.borrow().get(&event.id).cloned()
    }
}

// 托盘销毁时记录日志，便于排查退出流程。
impl Drop for Tray {
    // 对象释放前输出销毁日志。
    fn drop(&mut self) {
        // 记录托盘已销毁。
        log_tray("INFO", "系统托盘已销毁");
    }
}

// 根据服务列表构建菜单，并返回菜单标识到动作的映射。
fn build_menu(services: &[ServiceStatus]) -> (Menu, HashMap<MenuId, TrayAction>) {
    // 创建空菜单。
    let menu = Menu::new();
    // 初始化动作映射。
    let mut actions = HashMap::new();

    // 添加“打开 DevKit”入口。
    append(
        &menu,
        &MenuItem::with_id(OPEN_ID, "打开 DevKit", true, None),
    );
    // 用分隔线隔开服务区。
    append(&menu, &PredefinedMenuItem::separator());

    // 没有受管服务时放一个禁用占位项。
    if services.is_empty() {
        // 插入不可点击的提示项。
        append(
            &menu,
            &MenuItem::with_id(EMPTY_ID, "暂无受管服务", false, None),
        );
    }

    // 为每个服务生成一个子菜单。
    for service in services {
        // 先判断服务是否处于运行态，决定各项是否可点。
        let running = is_running(&service.state);
        // 子菜单标题包含名称、版本与状态图标。
        let label = format!(
            "{} {} · {} {}",
            service.name,
            service.version,
            state_icon(&service.state),
            state_label(&service.state)
        );
        // 创建可用的服务子菜单。
        let submenu = Submenu::new(label, true);
        // 生成启动项的唯一标识。
        let start_id = format!("devkit.service.{}.start", service.id);
        // 生成停止项的唯一标识。
        let stop_id = format!("devkit.service.{}.stop", service.id);
        // 生成重启项的唯一标识。
        let restart_id = format!("devkit.service.{}.restart", service.id);

        // 未运行时才允许启动。
        append_submenu(
            &submenu,
            &MenuItem::with_id(start_id.clone(), "启动", !running, None),
        );
        // 运行中才允许停止。
        append_submenu(
            &submenu,
            &MenuItem::with_id(stop_id.clone(), "停止", running, None),
        );
        // 运行中才允许重启。
        append_submenu(
            &submenu,
            &MenuItem::with_id(restart_id.clone(), "重启", running, None),
        );
        // 把子菜单挂到主菜单。
        append(&menu, &submenu);

        // 登记三项菜单到动作的对应关系。
        for (menu_id, action) in [
            (start_id, ServiceAction::Start),
            (stop_id, ServiceAction::Stop),
            (restart_id, ServiceAction::Restart),
        ] {
            // 记录该菜单项点击后应执行的服务动作。
            actions.insert(
                MenuId::new(menu_id),
                TrayAction::Service {
                    id: service.id.clone(),
                    action,
                },
            );
        }
    }

    // 服务区之后再加一条分隔线。
    append(&menu, &PredefinedMenuItem::separator());
    // 创建退出菜单项。
    let exit = MenuItem::with_id(EXIT_ID, "退出 DevKit", true, None);
    // 把退出项挂到主菜单。
    append(&menu, &exit);
    // 登记退出项动作。
    actions.insert(MenuId::new(EXIT_ID), TrayAction::Exit);
    // 登记打开主窗口动作。
    actions.insert(MenuId::new(OPEN_ID), TrayAction::Open);

    // 返回菜单与动作映射。
    (menu, actions)
}

// 追加菜单项，失败时只记录日志而不中断构建。
fn append(menu: &Menu, item: &dyn tray_icon::menu::IsMenuItem) {
    // 追加失败说明菜单项有问题，记录后继续构建其余项。
    if let Err(error) = menu.append(item) {
        // 记录托盘主菜单项创建失败原因。
        log_tray_error(&format!("托盘菜单项创建失败：{error}"));
    }
}

// 追加子菜单项，失败时记录日志。
fn append_submenu(submenu: &Submenu, item: &dyn tray_icon::menu::IsMenuItem) {
    // 子菜单追加失败同样只记录，不影响其他项。
    if let Err(error) = submenu.append(item) {
        // 记录托盘子菜单项创建失败原因。
        log_tray_error(&format!("托盘子菜单项创建失败：{error}"));
    }
}

// 判断状态字符串是否代表服务正在运行。
fn is_running(state: &str) -> bool {
    // 统一转小写后匹配运行相关的状态集合。
    matches!(
        state.to_ascii_lowercase().as_str(),
        "running" | "starting" | "reloading" | "restarting"
    )
}

// 把服务状态映射为菜单中展示的图标字符。
fn state_icon(state: &str) -> &'static str {
    // 按小写状态选择对应符号。
    match state.to_ascii_lowercase().as_str() {
        // 运行中。
        "running" => "▲",
        // 启动、重载或重启过程中。
        "starting" | "reloading" | "restarting" => "◔",
        // 停止过程中。
        "stopping" => "◑",
        // 启动失败。
        "failed" => "✕",
        // 其余未知状态。
        _ => "■",
    }
}

// 把服务状态映射为菜单中展示的中文标签。
fn state_label(state: &str) -> &'static str {
    // 按小写状态选择对应文案。
    match state.to_ascii_lowercase().as_str() {
        // 运行中。
        "running" => "运行中",
        // 启动中。
        "starting" => "启动中",
        // 重载中。
        "reloading" => "重载中",
        // 停止中。
        "stopping" => "停止中",
        // 已停止。
        "stopped" => "已停止",
        // 启动失败。
        "failed" => "失败",
        // 其余未知状态。
        _ => "未知",
    }
}

// 记录托盘相关日志；GUI 无控制台，统一写入应用日志文件。
fn log_tray(level: &str, message: &str) {
    // 只有定位到可执行文件目录时才写日志。
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        // 忽略写入失败，避免影响托盘功能。
        let _ = dev_kit_core::logging::append_application_log(
            directory.join("logs/application"),
            level,
            message,
        );
    }
}

// 记录错误级别的托盘日志。
fn log_tray_error(message: &str) {
    // 统一以 ERROR 级别写入。
    log_tray("ERROR", message);
}
