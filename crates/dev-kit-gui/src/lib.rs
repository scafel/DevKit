//! DevKit 界面层。
//!
//! Slint GUI 负责展示、ViewModel、操作确认与系统托盘；状态为非权威，
//! 不连接 SQLite，全部数据访问经 IPC（DC-03①、DC-09）。
//!
//! 所属层：最外层展示层，只负责展示与交互。
//! 关键约束：GUI 不保存权威状态，所有数据一律经 IPC 从 Agent 获取。

// 引入标准库基础类型：引用计数、原子类型、互斥量与时间。
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// 引入核心协议方法枚举、JSON 处理与 Slint 运行时。
use dev_kit_core::ipc::Method;
use serde_json::{Map, Value, json};
use slint::{Model, ModelRc, Timer, TimerMode, VecModel};

// 引入本 crate 内的 Agent 拉起器与系统通知投递结果。
use crate::agent::AgentLauncher;
use crate::notify::Delivery;

// 由构建脚本编译生成的界面类型与回调声明。
slint::include_modules!();

// 导出 GUI 各子模块，供 crate 内部互相引用。
pub mod agent;
pub mod ipc;
pub mod markdown;
pub mod notify;
pub mod platform;
pub mod tray;
pub mod view_model;

// 是否已发出启动通知，保证只提示一次。
static STARTUP_NOTIFIED: AtomicBool = AtomicBool::new(false);
// 应用内提示的代数计数，用于丢弃过期的自动隐藏任务。
static TOAST_GENERATION: AtomicU64 = AtomicU64::new(0);

// 关于页展示的项目目标文案。
const PROJECT_GOALS: &str = "为 Windows 提供免安装的本地开发环境管理器：以目录为清单来源，统一管理 SDK 与服务，按 DevKit.toml 生成环境变量；GUI 与 Agent 分离，状态保存在本地并可审计。";

// 关于页展示的开源组件与授权清单。
const OPEN_SOURCE_COMPONENTS: &str = "Slint 1.19 — 界面框架（GPLv3 或商业授权）
tray-icon 0.19.3 — 系统托盘（MIT OR Apache-2.0）
notify-rust 4 — 系统通知（MIT OR Apache-2.0）
rusqlite 0.32 — 本地 SQLite（MIT）
tokio 1 — 异步运行时（MIT）
serde 1 / serde_json 1 — 序列化（MIT OR Apache-2.0）
toml 0.8 — DevKit.toml 解析（MIT OR Apache-2.0）
uuid 1 — 标识符（Apache-2.0 OR MIT）
windows-sys 0.61 — Win32 API（MIT OR Apache-2.0）
完整依赖版本见包内 Cargo.lock。";

// 关于页展示的版本更新日志。
const CHANGELOG: &str = "v0.1.0（当前）
· SDK 自动发现支持 JDK、Node、PHP 与 bin/ 布局
· 环境变量由 DevKit.toml 驱动，统一使用 %DevKit_ROOT%
· 托盘菜单按服务展示状态，可单独启动/停止/重启
· 帮助文档改为 Markdown 预览
· 移除 Repositories 页；关于页加入项目目标、开源组件与更新日志";

/// 退出流程的并发控制：避免重复触发，并支持超时或出错后强制退出。
#[derive(Clone)]
struct ExitController {
    // 是否已进入退出流程。
    busy: Arc<AtomicBool>,
    // 退出流程开始时间，用于判断是否超时。
    started: Arc<Mutex<Option<Instant>>>,
    // 退出流程是否已出错；出错时立即允许强制退出。
    failed: Arc<AtomicBool>,
}

impl ExitController {
    // 创建初始状态：未退出、无开始时间、未出错。
    fn new() -> Self {
        // 构造共享的原子标志与时间槽。
        Self {
            busy: Arc::new(AtomicBool::new(false)),
            started: Arc::new(Mutex::new(None)),
            failed: Arc::new(AtomicBool::new(false)),
        }
    }

    // 标记退出流程开始。
    fn begin(&self) {
        // 置位忙标志，阻止重复发起退出。
        self.busy.store(true, Ordering::SeqCst);
        // 新一轮正常退出开始，清除上一轮的错误状态。
        self.failed.store(false, Ordering::SeqCst);
        // 记录开始时间；锁中毒时仍取回内部值继续使用。
        *self
            .started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
    }

    // 清除退出状态，允许重新发起退出。
    fn reset(&self) {
        // 复位忙标志。
        self.busy.store(false, Ordering::SeqCst);
        // 清除错误状态。
        self.failed.store(false, Ordering::SeqCst);
        // 清空开始时间。
        *self
            .started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    // 标记退出流程出错，出错后立即允许强制退出。
    fn mark_failed(&self) {
        // 置位错误标志，供界面立即展示强制退出入口。
        self.failed.store(true, Ordering::SeqCst);
    }

    // 正常退出耗时超过 60 秒，或退出已出错时，允许显示强制退出入口。
    fn force_ready(&self) -> bool {
        // 出错时无需等待超时。
        if self.failed.load(Ordering::SeqCst) {
            return true;
        }
        // 读取开始时间并判断是否已超时。
        self.started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some_and(|started| started.elapsed() >= Duration::from_secs(60))
    }
}

// 把界面日志写入可执行文件目录下的日志文件；GUI 无控制台，出错不向外抛出。
fn log_ui(level: &str, message: &str) {
    // 只有定位到可执行文件所在目录时才写日志。
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        // 忽略写日志失败，避免影响界面主流程。
        let _ = dev_kit_core::logging::append_application_log(
            directory.join("logs/application"),
            level,
            message,
        );
    }
}

/// 当前系统版本描述；Windows 下从 `ver` 输出中提取版本号。
fn system_os() -> String {
    // 取当前 CPU 架构，用于拼接到版本描述后。
    let arch = std::env::consts::ARCH;
    // Windows 特化：执行 ver 命令解析系统版本。
    #[cfg(windows)]
    {
        // 执行命令并逐级解析输出，任一环节失败就回退到通用描述。
        if let Ok(output) = std::process::Command::new("cmd")
            .args(["/C", "ver"])
            .output()
            && let text = String::from_utf8_lossy(&output.stdout)
            && let Some((_, rest)) = text.split_once('[')
            && let Some((version, _)) = rest.split_once(']')
        {
            // 取方括号内的最后一段作为版本号。
            let version = version.split_whitespace().last().unwrap_or(version);
            // 返回带版本号的 Windows 描述。
            return format!("Windows {version} · {arch}");
        }
    }
    // 非 Windows 或解析失败时使用系统名加架构。
    format!("{} · {arch}", std::env::consts::OS)
}

/// 当前编译信息（版本、构建配置与目标平台）。
fn build_info() -> String {
    // 拼接包版本、构建配置、系统与架构。
    format!(
        "v{} · {} 构建 · {}-{}",
        env!("CARGO_PKG_VERSION"),
        // 区分调试与发布构建。
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// 界面层启动：自动拉起 Agent、创建窗口、订阅事件与托盘。
pub fn bootstrap() {
    // 计算日志目录：可执行文件同级目录下的 logs/application。
    let log_base = std::env::current_exe().ok().and_then(|executable| {
        executable
            .parent()
            .map(|directory| directory.join("logs/application"))
    });
    // 封装日志写入闭包；未定位到目录时静默跳过。
    let log = |level: &str, message: &str| {
        // 仅在拿到日志目录时写入。
        if let Some(base) = &log_base {
            // 忽略写入失败，避免影响启动流程。
            let _ = dev_kit_core::logging::append_application_log(base, level, message);
        }
    };
    // 记录启动版本，便于排查现场。
    log(
        "INFO",
        &format!("DevKit GUI 启动：v{}", env!("CARGO_PKG_VERSION")),
    );

    // 创建主窗口；失败则记录日志后直接返回。
    let ui = match AppWindow::new() {
        // 创建成功，拿到窗口句柄。
        Ok(ui) => ui,
        // 创建失败，记录原因并结束启动。
        Err(error) => {
            // 记录窗口创建失败原因。
            log("ERROR", &format!("启动 DevKit GUI 失败：{error}"));
            // 没有窗口就无法继续。
            return;
        }
    };

    // 尝试创建系统托盘；无托盘环境继续以窗口模式运行。
    let tray = tray::Tray::new();
    // 记录托盘是否可用，供关窗行为判断。
    let tray_available = tray.is_some();
    // 记录托盘可用性检测结果（P1-5：降级环境排查依据）。
    let availability = tray::availability();
    if availability.supported {
        log_ui("INFO", &format!("系统托盘可用：{}", availability.desktop));
    } else {
        log_ui("WARN", &availability.reason);
    }
    // 展示系统版本描述。
    ui.set_system_os(system_os().into());
    // 展示编译信息。
    ui.set_system_app(build_info().into());
    // 展示关于页的项目目标。
    ui.set_about_goals(PROJECT_GOALS.into());
    // 展示关于页的开源组件清单。
    ui.set_about_components(OPEN_SOURCE_COMPONENTS.into());
    // 展示关于页的更新日志。
    ui.set_about_changelog(CHANGELOG.into());
    // 创建退出控制器与 Agent 拉起器，在多个回调间共享。
    let controller = ExitController::new();
    let launcher = Arc::new(AgentLauncher::default());
    // 绑定界面回调。
    wire_callbacks(&ui, tray_available, controller.clone(), launcher.clone());

    // 启动事件订阅线程，持续把 Agent 推送同步到界面。
    spawn_subscription(ui.as_weak(), launcher.clone());

    // Slint 的 Timer 在 drop 时停止；必须存活到事件循环结束，否则托盘图标会随
    // 轮询定时器一起销毁。因此在函数作用域声明，直到 run_event_loop_until_quit 返回。
    let force_timer = Timer::default();
    let tray_timer = Timer::default();
    {
        // 为定时器闭包准备窗口弱引用与退出控制器。
        let weak = ui.as_weak();
        let controller = controller.clone();
        // 每秒刷新一次“强制退出”入口的可用状态。
        force_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            // 只有窗口仍存在时才更新界面。
            if let Some(ui) = weak.upgrade() {
                // 退出对话框可见且已超时才允许强制退出。
                ui.set_force_visible(ui.get_exit_dialog_visible() && controller.force_ready());
            }
        });
    }

    // 有托盘时启动轮询定时器，把托盘操作转发给界面。
    if let Some(tray) = tray {
        // 托盘需在多个闭包间共享，因此包一层引用计数。
        let tray = Rc::new(tray);
        // 为轮询闭包准备窗口弱引用、拉起器与托盘克隆。
        let weak = ui.as_weak();
        let launcher = launcher.clone();
        let polling = tray.clone();
        let menu = tray.clone();
        // 每 150 毫秒处理一次托盘事件并同步服务状态。
        tray_timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
            // 排空当前已排队的托盘动作。
            while let Some(action) = polling.poll() {
                // 逐个把托盘动作转成界面或 Agent 操作。
                handle_tray(action, &weak, &launcher);
            }
            // 用界面当前服务列表重建托盘菜单。
            if let Some(ui) = weak.upgrade() {
                // 把界面行数据转成托盘所需的最小信息。
                let services = ui
                    .get_services()
                    .iter()
                    .map(|row| tray::ServiceStatus {
                        id: row.id.to_string(),
                        name: row.name.to_string(),
                        version: row.version.to_string(),
                        state: row.state.to_string(),
                    })
                    .collect();
                // 状态变化时刷新菜单与悬浮提示。
                menu.update_services(services);
            }
        });
    }

    // 显示主窗口。
    let _ = ui.show();
    // 记录事件循环开始。
    log_ui("INFO", "事件循环启动");
    // 托盘与“关窗收进托盘”依赖窗口隐藏后事件循环继续运行；
    // `ComponentHandle::run()` 会在最后一个窗口隐藏时退出。
    let _ = slint::run_event_loop_until_quit();
    // 记录事件循环结束。
    log_ui("INFO", "事件循环退出");
    // 兜底：无论事件循环因何结束，都结束 Agent 子进程并回收句柄，
    // 避免 GUI 退出后仍残留受管子进程或未关闭的 Process/Job 句柄。
    launcher.begin_shutdown();
    launcher.reap(Duration::from_secs(2));
    force_terminate_agents();
}

// 把界面回调绑定到各自的后台任务。
fn wire_callbacks(
    ui: &AppWindow,
    tray_available: bool,
    controller: ExitController,
    launcher: Arc<AgentLauncher>,
) {
    // 刷新按钮：后台重新扫描目录并拉取快照。
    let weak = ui.as_weak();
    let refresh_launcher = launcher.clone();
    ui.on_refresh(move || {
        // 在后台线程执行刷新，避免阻塞界面。
        spawn_refresh(weak.clone(), refresh_launcher.clone());
    });

    // 页面导航：切换当前展示页；进入 Settings 时加载诊断信息。
    let weak = ui.as_weak();
    let diagnostics_launcher = launcher.clone();
    ui.on_navigate(move |page| {
        // 窗口仍存在时才写入页码。
        if let Some(ui) = weak.upgrade() {
            ui.set_current_page(page);
        }
        // Settings 页（第 4 页）触发诊断信息加载。
        if page == 4 {
            spawn_diagnostics_load(weak.clone(), diagnostics_launcher.clone());
        }
    });

    // 启动服务：把服务标识与动作交给后台线程。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_start_service(move |id| {
        // 发起启动服务请求。
        spawn_service_action(
            weak.clone(),
            Method::ServiceStart,
            id.to_string(),
            action_launcher.clone(),
        );
    });
    // 停止服务。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_stop_service(move |id| {
        // 发起停止服务请求。
        spawn_service_action(
            weak.clone(),
            Method::ServiceStop,
            id.to_string(),
            action_launcher.clone(),
        );
    });
    // 重启服务。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_restart_service(move |id| {
        // 发起重启服务请求。
        spawn_service_action(
            weak.clone(),
            Method::ServiceRestart,
            id.to_string(),
            action_launcher.clone(),
        );
    });
    // 强制结束服务进程。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_force_service(move |id| {
        // 发起强制退出服务请求。
        spawn_service_action(
            weak.clone(),
            Method::ServiceForceExit,
            id.to_string(),
            action_launcher.clone(),
        );
    });
    // 重载服务配置。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_reload_service(move |id| {
        // 发起重载服务请求。
        spawn_service_action(
            weak.clone(),
            Method::ServiceReload,
            id.to_string(),
            action_launcher.clone(),
        );
    });
    // 批量启动全部服务。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_start_all_services(move || {
        // 发起批量启动请求。
        spawn_batch_action(
            weak.clone(),
            Method::ServiceStartAll,
            action_launcher.clone(),
        );
    });
    // 批量停止全部服务。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_stop_all_services(move || {
        // 发起批量停止请求。
        spawn_batch_action(
            weak.clone(),
            Method::ServiceStopAll,
            action_launcher.clone(),
        );
    });
    // 批量重启全部服务。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_restart_all_services(move || {
        // 发起批量重启请求。
        spawn_batch_action(
            weak.clone(),
            Method::ServiceRestartAll,
            action_launcher.clone(),
        );
    });
    // 查看服务输出与事件。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_show_service_output(move |id| {
        // 在后台拉取输出与事件，避免阻塞界面。
        spawn_service_output(weak.clone(), id.to_string(), action_launcher.clone());
    });
    // 关闭服务输出对话框。
    let weak = ui.as_weak();
    ui.on_close_output(move || {
        // 隐藏输出对话框。
        if let Some(ui) = weak.upgrade() {
            ui.set_output_dialog_visible(false);
        }
    });
    // 按包标识打开包目录。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_open_package_directory(move |package_id| {
        // 为后台线程准备窗口弱引用与拉起器。
        let weak = weak.clone();
        let launcher = action_launcher.clone();
        let package_id = package_id.to_string();
        // 目录操作可能阻塞，放到独立线程执行。
        std::thread::spawn(move || {
            // 先确保 Agent 在运行。
            let _ = launcher.ensure_running();
            // 请求 Agent 打开包目录。
            let result = ipc::call(
                Method::PackageOpenDirectory,
                as_params(json!({ "package_id": package_id })),
            );
            // 回到界面线程提示结果。
            let message = match result {
                Ok(_) => format!("已打开包目录：{package_id}"),
                Err(error) => format!("打开包目录失败：{error}"),
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    notify_user(&ui, "DevKit · 包目录", &message);
                }
            });
        });
    });

    // 激活指定 SDK 版本。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_activate_sdk_version(move |package_id, version_id| {
        // 携带包与版本标识发起切换。
        spawn_version_action(
            weak.clone(),
            Method::PackageActivateVersion,
            json!({
                "package_id": package_id.to_string(),
                "version_id": version_id.to_string(),
            }),
            action_launcher.clone(),
        );
    });
    // 打开某类 SDK 的安装目录。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_open_directory(move |category| {
        // 为后台线程准备窗口弱引用与拉起器。
        let weak = weak.clone();
        let launcher = action_launcher.clone();
        let category = category.to_string();
        // 目录操作可能阻塞，放到独立线程执行。
        std::thread::spawn(move || {
            // 先确保 Agent 在运行。
            let _ = launcher.ensure_running();
            // 请求 Agent 打开对应分类目录。
            let result = ipc::call(
                Method::PackageOpenCategoryDirectory,
                as_params(json!({ "category": category })),
            );
            // 仅在失败时回到界面提示用户。
            if let Err(error) = result {
                // 回到界面线程展示错误。
                let _ = slint::invoke_from_event_loop(move || {
                    // 窗口仍存在时才提示。
                    if let Some(ui) = weak.upgrade() {
                        notify_user(&ui, "DevKit · 打开目录", &error.to_string());
                    }
                });
            }
        });
    });

    // 打开指定分类的帮助文档。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_open_help(move |category| {
        // 为后台线程准备窗口弱引用与拉起器。
        let weak = weak.clone();
        let launcher = action_launcher.clone();
        let category = category.to_string();
        // 文档读取与渲染放到独立线程执行。
        std::thread::spawn(move || {
            // 先确保 Agent 在运行。
            let _ = launcher.ensure_running();
            // 按分类加载帮助内容。
            match view_model::load_help(&category) {
                // 加载成功：渲染为界面块并切换页面。
                Ok(content) => {
                    // 把 Markdown 转换为可展示的块。
                    let blocks = markdown::render(&content);
                    // 按分类决定帮助页标题与返回页。
                    let (title, back_page) = if category == "sdk" {
                        ("SDK 帮助 · DevKit.toml", 1)
                    } else {
                        ("服务帮助 · DevKit.toml", 2)
                    };
                    // 回到界面线程填充帮助页内容。
                    let _ = slint::invoke_from_event_loop(move || {
                        // 窗口仍存在时才更新。
                        if let Some(ui) = weak.upgrade() {
                            // 设置帮助页标题。
                            ui.set_help_title(title.into());
                            // 设置渲染后的内容块。
                            ui.set_help_blocks(ModelRc::from(Rc::new(VecModel::from(blocks))));
                            // 记录返回按钮应回到的页面。
                            ui.set_help_back_page(back_page);
                            // 切换到帮助页。
                            ui.set_current_page(7);
                        }
                    });
                }
                // 加载失败：提示错误而不跳转。
                Err(error) => {
                    // 回到界面线程展示错误。
                    let _ = slint::invoke_from_event_loop(move || {
                        // 窗口仍存在时才提示。
                        if let Some(ui) = weak.upgrade() {
                            notify_user(&ui, "DevKit · 帮助文档", &error.to_string());
                        }
                    });
                }
            }
        });
    });

    // 切换服务使用的版本。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_switch_service_version(move |service_id, version_id| {
        // 携带服务与版本标识发起切换。
        spawn_version_action(
            weak.clone(),
            Method::ServiceSwitchVersion,
            json!({
                "service_id": service_id.to_string(),
                "version_id": version_id.to_string(),
            }),
            action_launcher.clone(),
        );
    });

    // 应用环境变量到当前用户。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_apply_environment(move || {
        // 在后台执行写入并回报结果。
        spawn_environment_apply(weak.clone(), action_launcher.clone());
    });

    // 单条环境变量加入当前用户环境。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_apply_env_entry(move |name, value| {
        // 在后台写入单条变量并刷新列表。
        spawn_environment_entry_change(
            weak.clone(),
            action_launcher.clone(),
            name.to_string(),
            value.to_string(),
            true,
        );
    });

    // 单条环境变量从当前用户环境移除。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_remove_env_entry(move |name, value| {
        // 在后台移除单条变量并刷新列表。
        spawn_environment_entry_change(
            weak.clone(),
            action_launcher.clone(),
            name.to_string(),
            value.to_string(),
            false,
        );
    });

    // 切换当前项目环境。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_switch_project(move |project_id| {
        // 在后台应用项目环境。
        spawn_project_apply(
            weak.clone(),
            project_id.to_string(),
            action_launcher.clone(),
        );
    });

    // 打开项目配置目录。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_open_project_config(move || {
        // 在后台请求 Agent 打开配置目录。
        spawn_project_config_dir(weak.clone(), action_launcher.clone());
    });

    // 打开数据根目录（诊断页）。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_open_data_directory(move || {
        // 在后台请求 Agent 打开数据目录。
        spawn_data_directory(weak.clone(), action_launcher.clone());
    });

    // 查看指定应用日志文件（诊断页）。
    let weak = ui.as_weak();
    let action_launcher = launcher.clone();
    ui.on_view_diagnostic_log(move |file| {
        // 在后台读取日志并弹出查看对话框。
        spawn_diagnostic_log_view(weak.clone(), file.to_string(), action_launcher.clone());
    });

    // 请求退出：弹出二次确认对话框。
    let weak = ui.as_weak();
    let controller_request = controller.clone();
    ui.on_request_exit(move || show_exit_dialog(&weak, &controller_request));
    // 确认退出：按模式执行（0=托盘 1=保留服务 2=停止全部）。
    let weak = ui.as_weak();
    let controller_confirm = controller.clone();
    let shutdown_launcher = launcher.clone();
    ui.on_confirm_exit(move |mode| {
        // 窗口仍存在时才继续。
        if let Some(ui) = weak.upgrade() {
            // 已在退出流程中则忽略重复点击。
            if controller_confirm.busy.load(Ordering::SeqCst) {
                // 直接返回，避免并发退出。
                return;
            }
            // 模式 0：最小化托盘，不退出。
            if mode == 0 {
                // 有托盘时隐藏窗口。
                if tray_available && ui.hide().is_ok() {
                    log_ui("INFO", "退出对话框：收进系统托盘");
                    ui.set_exit_dialog_visible(false);
                    return;
                }
                // 无托盘时提示无法最小化。
                ui.set_exit_message("当前环境没有系统托盘，请选择其他退出方式。".into());
                return;
            }
            // 进入退出中状态。
            ui.set_exit_busy(true);
            // 清空上次的错误提示。
            ui.set_exit_message("".into());
            // 记录退出开始时间。
            controller_confirm.begin();
            // 模式 1：退出界面但保留服务（FR-009），不调用 shutdown。
            if mode == 1 {
                spawn_exit_keep_services(
                    weak.clone(),
                    controller_confirm.clone(),
                    shutdown_launcher.clone(),
                );
                return;
            }
            // 模式 2：停止全部服务并退出。
            spawn_shutdown(
                weak.clone(),
                false,
                controller_confirm.clone(),
                shutdown_launcher.clone(),
            );
        }
    });
    // 强制停止全部并退出。
    let weak = ui.as_weak();
    let controller_force = controller.clone();
    let shutdown_launcher = launcher.clone();
    ui.on_confirm_force_exit(move || {
        // 窗口仍存在时才继续。
        if let Some(ui) = weak.upgrade() {
            // 已在退出流程中则忽略重复点击。
            if controller_force.busy.load(Ordering::SeqCst) {
                return;
            }
            // 进入退出中状态。
            ui.set_exit_busy(true);
            ui.set_exit_message("".into());
            controller_force.begin();
            // 强制停止全部并退出。
            spawn_shutdown(
                weak.clone(),
                true,
                controller_force.clone(),
                shutdown_launcher.clone(),
            );
        }
    });
    // 取消退出：恢复界面状态。
    let weak = ui.as_weak();
    let controller_cancel = controller.clone();
    ui.on_cancel_exit(move || {
        // 退出进行中不允许取消。
        if controller_cancel.busy.load(Ordering::SeqCst) {
            // 直接返回，保持退出流程。
            return;
        }
        // 窗口仍存在时收起对话框。
        if let Some(ui) = weak.upgrade() {
            // 隐藏退出确认框。
            ui.set_exit_dialog_visible(false);
            // 隐藏强制退出入口。
            ui.set_force_visible(false);
            // 清空错误提示。
            ui.set_exit_message("".into());
        }
        // 复位退出状态，允许再次发起。
        controller_cancel.reset();
    });

    // 关窗请求：有托盘时收进托盘，否则提示退出。
    let weak = ui.as_weak();
    ui.on_close_requested(move || {
        // 窗口仍存在时才处理关窗。
        if let Some(ui) = weak.upgrade() {
            // 有托盘且隐藏成功时保持后台运行。
            if tray_available && ui.hide().is_ok() {
                // 收进托盘：允许隐藏窗口，事件循环继续运行。
                log_ui("INFO", "窗口关闭请求：已收进系统托盘");
                // 告知界面无需真正关闭。
                return true;
            }
            // 无托盘时检测平台/桌面环境并记录（P1-5）。
            let availability = tray::availability();
            log_ui(
                "WARN",
                &format!(
                    "窗口关闭请求：托盘不可用（{}），显示退出确认",
                    availability.desktop
                ),
            );
            // 确保窗口重新可见。
            ui.show().ok();
            // 弹出退出确认框。
            ui.set_exit_dialog_visible(true);
            // 说明无托盘时关闭即退出，并附带检测到的桌面环境。
            ui.set_exit_message(
                format!(
                    "当前环境没有系统托盘（{}）。关闭窗口不会退出；请确认是否停止服务并退出。",
                    availability.desktop
                )
                .into(),
            );
        }
        // 无托盘时必须保持窗口可见，否则用户无法再唤回界面。
        false
    });
}

// 显示退出确认框并复位上一次的退出状态。
fn show_exit_dialog(weak: &slint::Weak<AppWindow>, controller: &ExitController) {
    // 退出进行中不重复弹出确认框。
    if controller.busy.load(Ordering::SeqCst) {
        // 直接返回。
        return;
    }
    // 窗口仍存在时才更新确认框。
    if let Some(ui) = weak.upgrade() {
        // 确保窗口可见。
        let _ = ui.show();
        // 显示退出确认框。
        ui.set_exit_dialog_visible(true);
        // 复位退出中状态。
        ui.set_exit_busy(false);
        // 隐藏强制退出入口。
        ui.set_force_visible(false);
        // 清空错误提示。
        ui.set_exit_message("".into());
    }
    // 复位控制器，允许重新发起退出。
    controller.reset();
}

// 把托盘动作分派为界面操作或服务请求。
fn handle_tray(
    action: tray::TrayAction,
    weak: &slint::Weak<AppWindow>,
    launcher: &Arc<AgentLauncher>,
) {
    // 按动作类型分派。
    match action {
        // 打开主窗口。
        tray::TrayAction::Open => {
            // 窗口仍存在时显示。
            if let Some(ui) = weak.upgrade() {
                // 显示窗口。
                let _ = ui.show();
            }
        }
        // 托盘退出：与窗口退出走同一套确认。
        tray::TrayAction::Exit => {
            // 窗口仍存在时弹出确认框。
            if let Some(ui) = weak.upgrade() {
                // 先显示窗口。
                let _ = ui.show();
                // 弹出退出确认框。
                ui.set_exit_dialog_visible(true);
                // 复位退出中状态。
                ui.set_exit_busy(false);
                // 清空错误提示。
                ui.set_exit_message("".into());
            }
        }
        // 服务操作：映射为对应的 IPC 方法。
        tray::TrayAction::Service { id, action } => {
            // 把托盘动作转换成协议方法。
            let method = match action {
                // 启动服务。
                tray::ServiceAction::Start => Method::ServiceStart,
                // 停止服务。
                tray::ServiceAction::Stop => Method::ServiceStop,
                // 重启服务。
                tray::ServiceAction::Restart => Method::ServiceRestart,
            };
            // 交给后台线程执行。
            spawn_service_action(weak.clone(), method, id, launcher.clone());
        }
    }
}

/// 事件订阅：建立 `system.subscribe` 长连接，服务端按游标持续推送。
///
/// 首次连接与断线重连时加载一次完整快照与目录数据；收到事件后只刷新快照并弹通知。
fn spawn_subscription(weak: slint::Weak<AppWindow>, launcher: Arc<AgentLauncher>) {
    // 订阅循环放在独立线程，避免阻塞界面事件循环。
    std::thread::spawn(move || {
        // 记录已收到事件的游标，重连时从该位置续传。
        let mut cursor: Option<u64> = None;

        // 断线后自动重连，直到线程被要求退出。
        loop {
            // Agent 不可用时间隔重试。
            if launcher.ensure_running().is_err() {
                // 等待一秒后重新尝试拉起。
                std::thread::sleep(Duration::from_secs(1));
                // 本轮不建立订阅。
                continue;
            }

            // 目录数据只在首次连接/重连后的首次加载，避免订阅重连触发高频重扫。
            // 先扫描目录，再读取服务快照，避免首次刷新时服务列表滞后一次。
            let catalog = if cursor.is_none() {
                // 首次连接时扫描一次目录。
                Some(view_model::load_catalog())
            } else {
                // 已建立过订阅则跳过重复扫描。
                None
            };
            // 拉取服务与运行状态快照。
            let snapshot = view_model::load();
            // 拉取环境变量视图。
            let environment = view_model::load_environment();
            // 为界面回调再取一份窗口弱引用。
            let weak_for_ui = weak.clone();
            // 回到界面线程应用快照。
            let _ = slint::invoke_from_event_loop(move || {
                // 窗口仍存在时才更新界面。
                if let Some(ui) = weak_for_ui.upgrade() {
                    // 应用服务与统计信息。
                    apply_snapshot(&ui, snapshot);
                    // 首次连接时同步目录数据。
                    if let Some(catalog) = catalog {
                        apply_catalog(&ui, catalog);
                    }
                    // 同步环境变量列表。
                    apply_environment_view(&ui, environment);
                }
            });

            // 建立订阅连接。
            let mut subscription = match ipc::EventSubscription::open(cursor) {
                // 成功则进入事件读取循环。
                Ok(subscription) => subscription,
                // 失败则等待后重试。
                Err(_) => {
                    // 间隔一秒避免频繁重连。
                    std::thread::sleep(Duration::from_secs(1));
                    // 重新走拉起与加载流程。
                    continue;
                }
            };
            // 记录服务端给出的起始游标。
            cursor = Some(subscription.after_sequence);

            // 持续读取推送事件，直到连接断开。
            while let Ok(event) = subscription.next_event() {
                // 推进游标，便于断线续传。
                cursor = Some(event.sequence);
                // 取出事件类型用于通知标题。
                let event_type = event.event.clone();
                // 取出事件附带的说明文本。
                let message = event
                    .payload
                    .get("message")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned();
                // 事件到达后刷新一次快照。
                let snapshot = view_model::load();
                // 为界面回调取窗口弱引用。
                let weak_for_ui = weak.clone();
                // 回到界面线程更新并提示。
                let _ = slint::invoke_from_event_loop(move || {
                    // 窗口仍存在时才处理。
                    if let Some(ui) = weak_for_ui.upgrade() {
                        // 应用最新快照。
                        apply_snapshot(&ui, snapshot);
                        // 以事件类型与说明弹出通知。
                        notify_user(
                            &ui,
                            &format!("DevKit · {event_type}"),
                            if message.is_empty() {
                                &event_type
                            } else {
                                &message
                            },
                        );
                    }
                });
            }

            // 连接结束后稍作等待再重连。
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

// 手动刷新：重扫目录并重新拉取全部视图数据。
fn spawn_refresh(weak: slint::Weak<AppWindow>, launcher: Arc<AgentLauncher>) {
    // 刷新流程放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 先扫描目录（repository.list 触发重扫），再读取服务快照，
        // 保证新增服务在一次刷新后同时出现在上下两个列表。
        let catalog = view_model::load_catalog();
        // 拉取服务与运行状态快照。
        let snapshot = view_model::load();
        // 拉取环境变量视图。
        let environment = view_model::load_environment();
        // 回到界面线程统一更新。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才更新界面。
            if let Some(ui) = weak.upgrade() {
                // 应用服务与统计信息。
                apply_snapshot(&ui, snapshot);
                // 应用目录清单。
                apply_catalog(&ui, catalog);
                // 应用环境变量视图。
                apply_environment_view(&ui, environment);
            }
        });
    });
}

// 应用环境变量：写入系统并回报结果。
fn spawn_environment_apply(weak: slint::Weak<AppWindow>, launcher: Arc<AgentLauncher>) {
    // 写入操作放到独立线程，避免阻塞界面。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 请求 Agent 写入环境变量并取回最新视图。
        let environment = view_model::apply_environment();
        // 按是否出错生成提示文案。
        let message = match &environment.error {
            // 出错时展示具体原因。
            Some(error) => format!("写入环境变量失败：{error}"),
            // 成功时提示新终端生效。
            None => "已写入当前用户环境变量（新开的终端生效）".to_owned(),
        };
        // 回到界面线程提示并刷新列表。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才处理。
            if let Some(ui) = weak.upgrade() {
                // 弹出结果通知。
                notify_user(&ui, "DevKit · 环境变量", &message);
                // 刷新环境变量列表。
                apply_environment_view(&ui, environment);
            }
        });
    });
}

// 加入或移除单条环境变量，并刷新列表。
fn spawn_environment_entry_change(
    weak: slint::Weak<AppWindow>,
    launcher: Arc<AgentLauncher>,
    name: String,
    value: String,
    add: bool,
) {
    // 写入操作放到独立线程，避免阻塞界面。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 按操作类型请求 Agent；移除默认不强制（B10：非托管条目需显式 force）。
        let environment = if add {
            view_model::apply_environment_entry(&name, &value)
        } else {
            view_model::remove_environment_entry(&name, &value, false)
        };
        // 按是否出错生成提示文案。
        let message = match &environment.error {
            // 出错时展示具体原因。
            Some(error) => format!("{}环境变量失败：{error}", if add { "加入" } else { "移除" }),
            // 成功时带上变量名提示。
            None => format!(
                "{}环境变量：{name}（新开的终端生效）",
                if add { "已加入" } else { "已移除" }
            ),
        };
        // 回到界面线程提示并刷新列表。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才处理。
            if let Some(ui) = weak.upgrade() {
                // 弹出结果通知。
                notify_user(&ui, "DevKit · 环境变量", &message);
                // 刷新环境变量列表。
                apply_environment_view(&ui, environment);
            }
        });
    });
}

// 把环境变量快照写入界面表格。
fn apply_environment_view(ui: &AppWindow, environment: view_model::EnvironmentSnapshot) {
    // 逐条映射为界面行。
    let rows: Vec<EnvironmentRow> = environment
        .entries
        .iter()
        .map(|(name, value, applied)| EnvironmentRow {
            name: name.clone().into(),
            value: value.clone().into(),
            // 用中文标记是否已写入系统。
            applied: if *applied { "已加入" } else { "未加入" }.into(),
        })
        .collect();
    // 更新环境变量列表模型。
    ui.set_environment_vars(slint::ModelRc::new(slint::VecModel::from(rows)));
    // 更新状态栏错误信息，无错误时为空串。
    ui.set_environment_status(environment.error.unwrap_or_default().into());
}

// 切换项目环境并刷新全部视图。
fn spawn_project_apply(
    weak: slint::Weak<AppWindow>,
    project_id: String,
    launcher: Arc<AgentLauncher>,
) {
    // 切换操作放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 请求 Agent 应用该项目。
        let result = view_model::apply_project(&project_id);
        // 按结果生成提示文案。
        let message = match &result {
            // 成功时提示新终端生效。
            Ok(()) => format!("已切换到项目环境：{project_id}（新开的终端生效）"),
            // 失败时展示具体原因。
            Err(error) => format!("切换项目环境失败：{error}"),
        };
        // 切换后重新扫描目录以更新服务列表。
        let catalog = view_model::load_catalog();
        // 拉取服务与运行状态快照。
        let snapshot = view_model::load();
        // 拉取环境变量视图。
        let environment = view_model::load_environment();
        // 回到界面线程提示并刷新。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才处理。
            if let Some(ui) = weak.upgrade() {
                // 弹出切换结果通知。
                notify_user(&ui, "DevKit · 项目环境", &message);
                // 应用服务快照。
                apply_snapshot(&ui, snapshot);
                // 应用目录清单。
                apply_catalog(&ui, catalog);
                // 应用环境变量视图。
                apply_environment_view(&ui, environment);
            }
        });
    });
}

// 打开项目配置目录；失败时提示用户。
fn spawn_project_config_dir(weak: slint::Weak<AppWindow>, launcher: Arc<AgentLauncher>) {
    // 目录操作放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 请求 Agent 打开项目配置目录。
        if let Err(error) = ipc::call(Method::ProjectOpenConfig, Map::new()) {
            // 拼装失败提示。
            let message = format!("打开项目配置目录失败：{error}");
            // 回到界面线程展示错误。
            let _ = slint::invoke_from_event_loop(move || {
                // 窗口仍存在时才提示。
                if let Some(ui) = weak.upgrade() {
                    notify_user(&ui, "DevKit · 项目环境", &message);
                }
            });
        }
    });
}

// 打开数据根目录（诊断页）。
fn spawn_data_directory(weak: slint::Weak<AppWindow>, launcher: Arc<AgentLauncher>) {
    // 目录操作放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 请求 Agent 打开数据目录。
        if let Err(error) = ipc::call(Method::DiagnosticsOpenDataDirectory, Map::new()) {
            // 拼装失败提示。
            let message = format!("打开数据目录失败：{error}");
            // 回到界面线程展示错误。
            let _ = slint::invoke_from_event_loop(move || {
                // 窗口仍存在时才提示。
                if let Some(ui) = weak.upgrade() {
                    notify_user(&ui, "DevKit · 诊断", &message);
                }
            });
        }
    });
}

// 加载诊断信息并写入 Settings 页。
fn spawn_diagnostics_load(weak: slint::Weak<AppWindow>, launcher: Arc<AgentLauncher>) {
    // 诊断信息拉取放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 拉取诊断快照。
        let snapshot = view_model::load_diagnostics();
        // 回到界面线程应用快照。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才更新。
            if let Some(ui) = weak.upgrade() {
                apply_diagnostics(&ui, &snapshot);
            }
        });
    });
}

// 把诊断快照写入界面属性。
fn apply_diagnostics(ui: &AppWindow, snapshot: &view_model::DiagnosticsSnapshot) {
    // 平台信息文本。
    ui.set_diagnostic_platform(snapshot.platform.clone().into());
    // 数据库路径与大小文本。
    ui.set_diagnostic_database(snapshot.database.clone().into());
    // 应用日志目录文本。
    ui.set_diagnostic_logs_dir(snapshot.logs_dir.clone().into());
    // 配置目录文本。
    ui.set_diagnostic_config(snapshot.config.clone().into());
    // 日志文件列表写入共享模型。
    ui.set_diagnostic_logs(ModelRc::from(Rc::new(VecModel::from(
        snapshot.log_files.clone(),
    ))));
}

// 读取应用日志文件并弹出查看对话框。
fn spawn_diagnostic_log_view(
    weak: slint::Weak<AppWindow>,
    file: String,
    launcher: Arc<AgentLauncher>,
) {
    // 日志读取放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 读取日志尾部并拼接文本。
        let body =
            view_model::read_application_log(&file).unwrap_or_else(|error| error.to_string());
        // 回到界面线程弹出查看对话框。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才更新。
            if let Some(ui) = weak.upgrade() {
                // 对话框标题为文件名。
                ui.set_output_title(format!("应用日志 · {file}").into());
                // 正文为日志尾部文本。
                ui.set_output_body(body.into());
                // 显示输出查看对话框（复用服务输出对话框）。
                ui.set_output_dialog_visible(true);
            }
        });
    });
}

// 对指定服务执行一次操作，并刷新界面。
fn spawn_service_action(
    weak: slint::Weak<AppWindow>,
    method: Method,
    service_id: String,
    launcher: Arc<AgentLauncher>,
) {
    // 服务操作放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 用方法名拼出通知标题。
        let title = format!("DevKit · {}", method.as_str());
        // 组装带服务标识的请求参数。
        let params = json!({ "service_id": service_id });
        // 发起 IPC 调用。
        let result = ipc::call(method, as_params(params));
        // 按结果生成通知正文。
        let body = match &result {
            // 成功时只提示已提交。
            Ok(_) => "操作已提交".to_owned(),
            // 失败时展示具体错误。
            Err(error) => error.to_string(),
        };
        // 操作后重新拉取快照以反映最新状态。
        let snapshot = view_model::load();
        // 回到界面线程更新并提示。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才处理。
            if let Some(ui) = weak.upgrade() {
                // 失败时把错误摘要显示在顶部。
                if let Err(error) = &result {
                    ui.set_agent_summary(error.to_string().into());
                }
                // 弹出操作结果通知。
                notify_user(&ui, &title, &body);
                // 应用最新快照。
                apply_snapshot(&ui, snapshot);
            }
        });
    });
}

// 切换版本（SDK 或服务），并刷新全部视图。
fn spawn_version_action(
    weak: slint::Weak<AppWindow>,
    method: Method,
    params: Value,
    launcher: Arc<AgentLauncher>,
) {
    // 版本切换放到独立线程执行。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 按方法类型决定通知标题。
        let title = match method {
            // SDK 版本切换。
            Method::PackageActivateVersion => "DevKit · SDK 版本切换",
            // 服务版本切换。
            Method::ServiceSwitchVersion => "DevKit · 服务版本切换",
            // 其他版本相关方法使用通用标题。
            _ => "DevKit · 版本切换",
        }
        .to_owned();
        // 发起 IPC 调用。
        let result = ipc::call(method, as_params(params));
        // 按结果生成通知正文。
        let body = match &result {
            // 成功时整理出“谁切到了什么版本”。
            Ok(value) => version_switch_message(value),
            // 失败时展示具体错误。
            Err(error) => error.to_string(),
        };
        // 版本切换后先扫描再取快照，避免服务列表滞后。
        let catalog = view_model::load_catalog();
        // 拉取服务与运行状态快照。
        let snapshot = view_model::load();
        // 拉取环境变量视图。
        let environment = view_model::load_environment();
        // 回到界面线程更新并提示。
        let _ = slint::invoke_from_event_loop(move || {
            // 窗口仍存在时才处理。
            if let Some(ui) = weak.upgrade() {
                // 失败时把错误摘要显示在顶部。
                if let Err(error) = &result {
                    ui.set_agent_summary(error.to_string().into());
                }
                // 弹出切换结果通知。
                notify_user(&ui, &title, &body);
                // 应用服务快照。
                apply_snapshot(&ui, snapshot);
                // 应用目录清单。
                apply_catalog(&ui, catalog);
                // 应用环境变量视图。
                apply_environment_view(&ui, environment);
            }
        });
    });
}

// 从切换结果中整理出可读的成功提示。
fn version_switch_message(value: &Value) -> String {
    // 取展示名，缺失时用“版本”兜底。
    let name = value["display_name"].as_str().unwrap_or("版本");
    // 兼容两种字段名以取得切换后的版本号。
    let version = value["version"]
        .as_str()
        .or_else(|| value["current_version"].as_str())
        .unwrap_or_default();
    // 没有版本号时只提示已切换。
    if version.is_empty() {
        // 返回不含版本号的文案。
        format!("{name} 版本已切换")
    } else {
        // 返回带版本号的文案。
        format!("{name} 已切换到 {version}")
    }
}

// 退出界面但保留服务运行（FR-009）：不调用 shutdown，Agent 继续托管服务。
fn spawn_exit_keep_services(
    weak: slint::Weak<AppWindow>,
    controller: ExitController,
    launcher: Arc<AgentLauncher>,
) {
    // 分离子进程句柄，Agent 及服务继续运行。
    launcher.detach();
    // 回到界面线程结束 GUI。
    let _ = slint::invoke_from_event_loop(move || {
        // 窗口仍存在时先隐藏。
        if let Some(ui) = weak.upgrade() {
            let _ = ui.hide();
        }
        // 复位退出状态。
        controller.reset();
        // 记录日志。
        log_ui("INFO", "退出界面并保留服务运行（Agent 继续托管）");
        // 退出事件循环，GUI 进程结束，Agent 不受影响。
        let _ = slint::quit_event_loop();
    });
}

// 批量服务操作：start_all / stop_all / restart_all。
fn spawn_batch_action(weak: slint::Weak<AppWindow>, method: Method, launcher: Arc<AgentLauncher>) {
    // 批量操作放后台线程，避免阻塞界面；克隆拉起器供刷新使用。
    let refresh_launcher = launcher.clone();
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 发起批量请求。
        let result = ipc::call(method, Map::new());
        // 汇总结果文案。
        let message = match result {
            Ok(value) => {
                // 读取 succeeded/failed/skipped 计数。
                let succeeded = value["succeeded"].as_u64().unwrap_or(0);
                let failed = value["failed"].as_array().map(Vec::len).unwrap_or(0);
                let skipped = value["skipped"].as_array().map(Vec::len).unwrap_or(0);
                format!("批量操作完成：成功 {succeeded}，失败 {failed}，跳过 {skipped}")
            }
            Err(error) => format!("批量操作失败：{error}"),
        };
        // 回到界面线程提示并刷新。
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                notify_user(&ui, "DevKit · 批量操作", &message);
                spawn_refresh(ui.as_weak(), refresh_launcher);
            }
        });
    });
}

// 拉取服务输出与事件并弹出查看对话框。
fn spawn_service_output(
    weak: slint::Weak<AppWindow>,
    service_id: String,
    launcher: Arc<AgentLauncher>,
) {
    // 后台线程拉取数据。
    std::thread::spawn(move || {
        // 先确保 Agent 在运行。
        let _ = launcher.ensure_running();
        // 拉取 stdout 尾部输出。
        let stdout = ipc::call(
            Method::ServiceGetOutput,
            as_params(json!({ "service_id": service_id, "stream": "stdout", "tail_lines": 200 })),
        );
        // 拉取 stderr 尾部输出。
        let stderr = ipc::call(
            Method::ServiceGetOutput,
            as_params(json!({ "service_id": service_id, "stream": "stderr", "tail_lines": 200 })),
        );
        // 拉取最近服务事件。
        let events = ipc::call(
            Method::ServiceGetEvents,
            as_params(json!({ "service_id": service_id, "limit": 50 })),
        );
        // 拼接输出正文。
        let mut body = String::new();
        // 从流块中提取文本（兼容 content/text 两种字段名）。
        let push_streams = |value: &serde_json::Value, body: &mut String| {
            if let Some(chunks) = value["streams"].as_array().or_else(|| value.as_array()) {
                for chunk in chunks {
                    let text = chunk["content"]
                        .as_str()
                        .or_else(|| chunk["text"].as_str())
                        .unwrap_or("");
                    body.push_str(text);
                }
            }
        };
        // 标题区段：stdout。
        body.push_str("===== STDOUT =====\n");
        if let Ok(value) = &stdout {
            push_streams(value, &mut body);
        } else if let Err(error) = &stdout {
            body.push_str(&format!("（拉取失败：{error}）"));
        }
        // 标题区段：stderr。
        body.push_str("\n===== STDERR =====\n");
        if let Ok(value) = &stderr {
            push_streams(value, &mut body);
        } else if let Err(error) = &stderr {
            body.push_str(&format!("（拉取失败：{error}）"));
        }
        // 标题区段：事件。
        body.push_str("\n===== EVENTS =====\n");
        match &events {
            Ok(value) => {
                if let Some(items) = value["events"].as_array() {
                    for item in items {
                        // 事件类型/消息位于 payload 内，顶层 event 字段为备选。
                        let event = item["payload"]["event_type"]
                            .as_str()
                            .or_else(|| item["event"].as_str())
                            .unwrap_or("?");
                        let message = item["payload"]["message"]
                            .as_str()
                            .or_else(|| item["message"].as_str())
                            .unwrap_or("");
                        body.push_str(&format!("[{event}] {message}\n"));
                    }
                }
            }
            Err(error) => body.push_str(&format!("（拉取失败：{error}）")),
        }
        // 回到界面线程展示。
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_output_title("服务输出与事件".into());
                ui.set_output_body(body.into());
                ui.set_output_dialog_visible(true);
            }
        });
    });
}

// 停止服务并退出整个应用。
fn spawn_shutdown(
    weak: slint::Weak<AppWindow>,
    force: bool,
    controller: ExitController,
    launcher: Arc<AgentLauncher>,
) {
    // 先禁止订阅线程重新拉起 Agent。
    launcher.begin_shutdown();
    // 退出流程放到独立线程，避免界面卡死。
    std::thread::spawn(move || {
        // 组装退出参数，决定是否强制停止。
        let params = json!({ "force": force });
        // 请求 Agent 停止全部服务并退出。
        let mut result = ipc::call(Method::SystemShutdown, as_params(params));
        // 强制模式下 IPC 失败则直接结束 Agent 进程。
        if result.is_err() && force {
            // 强制退出时 IPC 不可达（典型为管道耗尽/Agent 卡死），直接结束 Agent 进程，
            // 保证 GUI 一定能退出。
            let message = result
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default();
            // 记录强杀原因。
            log_ui(
                "WARN",
                &format!("强制退出：IPC 停止失败（{message}），结束 Agent 进程"),
            );
            // 按进程名结束所有 Agent 实例。
            force_terminate_agents();
            // 视为退出成功，继续走 GUI 退出流程。
            result = Ok(Value::Null);
        }

        // 退出顺序：等待 Agent 端点消失后再退出 GUI。
        if result.is_ok() {
            // 最多等待 4 秒让 Agent 释放端点。
            for _ in 0..40 {
                // 端点不可达即表示 Agent 已退出。
                if !ipc::is_reachable() {
                    // 提前结束等待。
                    break;
                }
                // 每轮等待 100 毫秒。
                std::thread::sleep(Duration::from_millis(100));
            }
            // 防止订阅线程在退出瞬间重新拉起 Agent，确保 GUI 与 Agent 一起退出。
            force_terminate_agents();
            // 再按句柄回收 GUI 拉起的 Agent，避免退出后残留进程对象或句柄。
            launcher.reap(Duration::from_secs(2));
        }

        // 回到界面线程完成最终退出或展示错误。
        let _ = slint::invoke_from_event_loop(move || match result {
            // 成功：隐藏窗口并结束事件循环。
            Ok(_) => {
                // 窗口仍存在时先隐藏。
                if let Some(ui) = weak.upgrade() {
                    let _ = ui.hide();
                }
                // 复位退出状态。
                controller.reset();
                // 退出事件循环，进程随之结束。
                let _ = slint::quit_event_loop();
            }
            // 失败：取消退出中状态并展示错误。
            Err(error) => {
                // 标记退出出错，立即允许使用强制退出。
                controller.mark_failed();
                // 窗口仍存在时更新提示。
                if let Some(ui) = weak.upgrade() {
                    // 取消退出中状态。
                    ui.set_exit_busy(false);
                    // 展示具体错误。
                    ui.set_exit_message(error.to_string().into());
                    // 出错时立刻显示强制退出按钮，不再等待 60 秒。
                    ui.set_force_visible(true);
                }
                // 清除忙标志，允许再次尝试。
                controller.busy.store(false, Ordering::SeqCst);
            }
        });
    });
}

// 按进程名强制结束所有 Agent 实例，保证 GUI 不会因 Agent 残留而无法退出。
fn force_terminate_agents() {
    // Windows 使用 taskkill 按镜像名结束进程。
    #[cfg(windows)]
    {
        // 引入空标准流设置，避免弹窗与多余输出。
        use std::process::Stdio;
        // 结束所有 Agent 进程。
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", "dev-kit-agent.exe"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        // 类 Unix 系统用 pkill 按进程名精确匹配结束进程（P2：去掉 -f 子串匹配）。
        let _ = std::process::Command::new("pkill")
            .args(["-9", "-x", "dev-kit-agent"])
            .status();
    }
}

// 把整体快照写入界面。
fn apply_snapshot(ui: &AppWindow, snapshot: view_model::Snapshot) {
    // 更新顶部状态摘要。
    ui.set_agent_summary(snapshot.summary.clone().into());
    // 更新 Agent 版本，未知时显示短横线。
    ui.set_system_agent(
        if snapshot.agent_version.is_empty() {
            "—".to_owned()
        } else {
            format!("v{}", snapshot.agent_version)
        }
        .into(),
    );
    // 更新 Agent 数据根目录，未知时显示短横线。
    ui.set_system_root(
        if snapshot.agent_root.is_empty() {
            "—".to_owned()
        } else {
            snapshot.agent_root.clone()
        }
        .into(),
    );
    // 更新服务总数。
    ui.set_total_text(snapshot.total.to_string().into());
    // 更新运行中数量。
    ui.set_running_text(snapshot.running.to_string().into());
    // 更新失败数量。
    ui.set_failed_text(snapshot.failed.to_string().into());

    // 把服务快照转换为界面行。
    let services = view_model::service_rows(&snapshot);
    // 更新服务列表模型。
    ui.set_services(ModelRc::from(Rc::new(VecModel::from(services))));

    // 把事件快照转换为界面行。
    let events = snapshot
        .events
        .iter()
        .map(|event| EventRow {
            sequence: event.sequence,
            time: event.time.clone().into(),
            event: event.event.clone().into(),
            message: event.message.clone().into(),
        })
        .collect::<Vec<_>>();
    // 更新事件列表模型。
    ui.set_events(ModelRc::from(Rc::new(VecModel::from(events))));

    // 首次成功连接时弹出一次启动通知。
    if snapshot.connected && !STARTUP_NOTIFIED.swap(true, Ordering::SeqCst) {
        // 使用状态摘要作为通知正文。
        notify_user(ui, "DevKit 已启动", &snapshot.summary);
    }
}

// 把目录清单写入界面。
fn apply_catalog(ui: &AppWindow, catalog: view_model::CatalogSnapshot) {
    // 清单加载出错时把错误显示在顶部。
    if let Some(error) = &catalog.error {
        ui.set_agent_summary(error.clone().into());
    }
    // 更新 SDK 包列表（每 package_id 一行 + 行内版本选择器，P1-13）。
    ui.set_sdk_versions(ModelRc::from(Rc::new(VecModel::from(
        view_model::sdk_version_rows(&catalog),
    ))));
    // 更新服务版本列表（底部版本切换卡片）。
    ui.set_service_versions(ModelRc::from(Rc::new(VecModel::from(
        view_model::service_version_rows(&catalog),
    ))));
    // 刷新服务行的行内版本选择器（P1-13）。
    let snapshot = view_model::load();
    if snapshot.connected {
        let services = view_model::service_rows_with_versions(&snapshot, &catalog);
        ui.set_services(ModelRc::from(Rc::new(VecModel::from(services))));
    }
    // 更新项目列表。
    ui.set_projects(ModelRc::from(Rc::new(VecModel::from(
        view_model::project_rows(&catalog),
    ))));
    // 更新项目配置文件路径。
    ui.set_project_config_path(catalog.project_config_path.clone().into());
    // 更新 SDK 版本计数。
    ui.set_sdk_count_text(catalog.sdk_versions.len().to_string().into());
    // 取当前激活项目名，未选择时显示占位文案。
    let active = catalog
        .projects
        .iter()
        .find(|project| project.active)
        .map(|project| project.name.clone())
        .unwrap_or_else(|| "未选择".to_owned());
    // 更新当前项目展示文本。
    ui.set_active_project_text(active.into());
}

// 统一的通知入口：系统通知不可用时降级为应用内浮层。
fn notify_user(ui: &AppWindow, title: &str, body: &str) {
    // 优先走系统通知，失败时降级。
    match notify::show(title, body) {
        // 系统通知已送达，无需额外处理。
        Delivery::Native => {}
        // 系统通知不可用：显示数秒后自动隐藏的应用内提示。
        Delivery::Fallback => {
            // 递增代数并记住本次提示的编号。
            let generation = TOAST_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
            // 写入提示文案。
            ui.set_toast_text(format!("{title}：{body}").into());
            // 显示提示浮层。
            ui.set_toast_visible(true);

            // 取窗口弱引用用于延迟隐藏。
            let weak = ui.as_weak();
            // 在后台线程等待后自动收起提示。
            std::thread::spawn(move || {
                // 停留 4 秒再隐藏。
                std::thread::sleep(Duration::from_secs(4));
                // 回到界面线程执行隐藏。
                let _ = slint::invoke_from_event_loop(move || {
                    // 期间没有新提示且窗口仍在时才隐藏。
                    if TOAST_GENERATION.load(Ordering::SeqCst) == generation
                        && let Some(ui) = weak.upgrade()
                    {
                        // 收起提示浮层。
                        ui.set_toast_visible(false);
                    }
                });
            });
        }
    }
}

// 把 JSON 值转成请求参数表，非对象时返回空表。
fn as_params(value: Value) -> Map<String, Value> {
    // 只接受对象形态，其他类型按空参数处理。
    value.as_object().cloned().unwrap_or_default()
}
