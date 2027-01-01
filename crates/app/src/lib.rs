//! Vane 桌面外壳：Tauri 2 + Vue 3 + WebView2。
mod app_cleanup;
mod autostart;
mod build_stamp;
mod commands;
mod connect_timing;
mod connections;
mod diagnostics;
mod doctor;
mod error;
mod health;
mod kernel_path;
mod legacy_layout;
mod local_time;
mod logctl;
mod native_integrity;
mod net_detect;
mod net_watch;
mod node_health;
mod policy;
mod policy_runner;
mod ports;
mod preset_import;
mod probe_gate;
mod probe_metrics;
mod proxy_settings;
mod proxy_watch;
mod routing;
mod runtime_config_summary;
mod runtime_files;
mod selection;
mod service;
mod smart;
mod startup_cleanup;
mod state;
mod switch;
mod sysproxy_watch;
mod ttl_cache;
mod tun_host;
mod update_script;
mod window_state;

use state::AppState;

/// 托盘菜单项引用：用于在状态变化时更新"连接 / 断开"文案。
struct TrayState {
    toggle: MenuItem<tauri::Wry>,
}

/// 本次实际使用的 WebView2 缓存目录（降级时指向临时目录，自检据此提示）。
static ACTIVE_WEBVIEW_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// 页面缓存目录：主目录不可写时是降级目录，供自检与日志展示。
pub fn webview_dir() -> std::path::PathBuf {
    ACTIVE_WEBVIEW_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| state::data_root().join("WebView2"))
}
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, RunEvent, WindowEvent,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

pub fn run() {
    // 监视子进程必须最先分流：不能初始化 GUI、单实例锁、日志或启动残留清理。
    if proxy_watch::run_if_requested() {
        return;
    }
    // 提权助手（--tun-host）只托管内核进程，不初始化界面、数据库和单实例锁：
    // 它是主程序的第二个进程，但不算"第二个实例"。
    if tun_host::run_helper_if_requested() {
        return;
    }
    let data = state::data_root();
    retain_logs(&data);
    retain_artifacts(&data);
    let _ = std::fs::create_dir_all(&data);
    let crash = data.join("crash.log");
    let main_thread = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let text = format!("{info}\n{}\n", std::backtrace::Backtrace::force_capture());
        // 每次 panic 前先轮转：单次会话里反复 panic 会把 crash.log 撑到几十 MB
        // （回溯文本很大），而轮转逻辑原先只在启动时跑一次。
        rotate_crash_log(&crash);
        let save = |path: &std::path::Path| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            file.write_all(text.as_bytes())
        };
        if save(&crash).is_err() {
            let _ = save(&std::env::temp_dir().join("Vane-crash.log"));
        }
        eprintln!("{text}");
        // 后台线程（tracing、tokio、调度器）panic 不应弹模态框阻塞线程；
        // 只记录日志，主线程 panic 才提示用户。
        if std::thread::current().id() == main_thread {
            show_startup_error(&text);
        }
    }));
    let open_log = |dir: &std::path::Path| {
        tracing_appender::rolling::RollingFileAppender::builder()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("vane.log")
            .build(dir)
    };
    let output: Box<dyn std::io::Write + Send> = match open_log(&data.join("logs")) {
        Ok(file) => Box::new(file),
        Err(error) => {
            eprintln!("日志目录不可写: {error}，尝试临时日志目录");
            let fallback = std::env::temp_dir().join("Vane-logs");
            let _ = std::fs::create_dir_all(&fallback);
            match open_log(&fallback) {
                Ok(file) => Box::new(file),
                Err(_) => Box::new(std::io::stderr()),
            }
        }
    };
    let (writer, _log_guard) = tracing_appender::non_blocking(output);
    let diagnostics = diagnostics::DiagnosticLog::default();
    // 过滤层做成可替换的：设置页调级后 1 秒内生效，不必重启应用。
    let (filter_layer, filter_handle) = tracing_subscriber::reload::Layer::new(
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    );
    logctl::install(filter_handle);
    // 时间戳用本地时区（tracing 默认 UTC，和系统时间对不上）。
    tracing_subscriber::registry()
        .with(filter_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_timer(local_time::LocalTimer),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer)
                .with_timer(local_time::LocalTimer),
        )
        .with(diagnostics.clone())
        .init();

    // 低完整性级别（Low IL）下什么都写不进去：连临时目录都会被拒绝。
    // 与其让用户在多层降级后的报错里猜原因，不如在这里直接给出原因并提供一键修复。
    if native_integrity::level() == Some(native_integrity::IntegrityLevel::Low)
        && offer_integrity_fix(&data)
    {
        return;
    }

    let app_state = match state::init(diagnostics) {
        Ok(state) => {
            // 仅真实启动路径需要清理上次残留；测试构造保持默认已完成。
            state.startup_cleanup.mark_pending();
            state
        }
        Err(error) => {
            tracing::error!("应用状态初始化失败: {error}");
            let mut text = format!(
                "应用状态初始化失败：{error}\n数据目录：{}\n\n请检查该目录对当前 Windows 用户的写入权限。",
                data.display()
            );
            if native_integrity::level() == Some(native_integrity::IntegrityLevel::Low) {
                text.push_str(
                    "\n\n检测到程序以低完整性级别运行（从带 Low 标签的目录启动），\n\
                     写不进用户数据目录。用管理员执行以下命令后重新启动：\n\
                     icacls \"程序所在目录\" /setintegritylevel M /T",
                );
            }
            show_startup_error(&text);
            return;
        }
    };
    // 旧版本的解压目录在后台清理：单次可能删掉 100MB 以上，不阻塞启动。
    std::thread::spawn(app_cleanup::cleanup_current_install);
    // 内核注册（每个 `-v` 探测约 50 ms）移到窗口创建之后的后台任务，见 setup。
    // 定时刷新订阅需要知道当前本地代理端口（「经代理下载」用），
    // 后台任务拿不到 AppState，用原子量快照注入。
    let local_port = app_state.local_proxy_port.clone();
    let proxy_port: vane_core_manager::scheduler::ProxyPortFn = std::sync::Arc::new(move || {
        let port = local_port.load(std::sync::atomic::Ordering::SeqCst);
        (port != 0).then_some(port)
    });
    let scheduler = tauri::async_runtime::spawn(vane_core_manager::scheduler::run_loop(
        app_state.db.clone(),
        app_state.secrets.clone(),
        app_state.http.clone(),
        proxy_port,
    ));
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        // 原生文件选择/保存对话框：导出诊断不再要求用户手输路径。
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            commands::get_autostart,
            commands::set_autostart,
            commands::bootstrap,
            commands::checkup,
            commands::get_runtime_config,
            commands::repair_issues,
            commands::list_subscriptions,
            commands::add_subscription,
            commands::add_subscriptions_from_text,
            commands::update_subscription,
            commands::delete_subscription,
            commands::set_subscription_enabled,
            commands::set_subscription_via_proxy,
            commands::set_subscription_clash_mode,
            commands::refresh_subscription,
            commands::import_links,
            commands::import_node_file,
            commands::list_nodes,
            commands::delete_node,
            commands::test_latencies,
            commands::cancel_latency_test,
            commands::list_kernels,
            commands::check_kernel_updates,
            commands::install_kernel_update,
            commands::check_app_update,
            commands::install_app_update,
            commands::start_proxy,
            commands::stop_proxy,
            commands::proxy_status,
            commands::runtime_snapshot,
            commands::list_rules,
            commands::add_rule,
            commands::delete_rule,
            commands::set_rule_enabled,
            commands::url_ping,
            commands::explain_route,
            commands::get_exit_ip,
            commands::run_speed_test,
            commands::set_system_proxy,
            commands::get_system_proxy,
            commands::get_proxy_port,
            commands::set_proxy_port,
            commands::get_node_selection,
            commands::set_node_selection,
            commands::get_routing_mode,
            commands::set_routing_mode,
            commands::get_diagnostic_logs,
            commands::list_log_targets,
            commands::set_log_level,
            commands::open_log_dir,
            commands::list_site_log,
            commands::traffic,
            commands::traffic_totals,
            commands::probe_entry,
            commands::get_app_preferences,
            commands::set_app_preference,
            commands::set_tun_enabled,
            commands::set_tun_strict_route,
            commands::get_doh_status,
            commands::get_candidate_pool,
            commands::error_code_summary,
            commands::export_diagnostics,
            commands::open_data_dir,
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let state = window.app_handle().state::<AppState>();
                // 关闭（含收进托盘）是唯一稳定的写入点：用户改完窗口就退出也不会丢。
                capture_window_state(window, &state.db);
                if service::close_to_tray(&state.db) {
                    let _ = window.hide();
                } else {
                    window.app_handle().exit(0);
                }
            }
        })
        .setup(|app| {
            // 清理上次残留的系统代理：放到后台任务，别把窗口创建卡住
            //（stop_locked 可能要等内核停止，最长数秒）。与首次连接共用
            // lifecycle + 一次性门卫，避免清理倒过来停掉刚建立的连接。
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<AppState>();
                service::run_startup_cleanup(&state).await;
            });
            // 主窗口必须在 setup 中手动创建：若改用 tauri.conf.json 的 windows[].dataDirectory，
            // Tauri 会用 from_config 把相对路径解析到 %LOCALAPPDATA%\<label>\ 下，Windows 上
            // WebView2 会以 0x800700AA（请求的资源在使用中）失败并直接 panic。
            let webview_data = state::data_root().join("WebView2");
            let start_hidden = autostart::launched_hidden() && service::silent_start(&app.state::<AppState>().db);
            if let Err(error) = create_main_window(app, &webview_data, !start_hidden) {
                let level = match native_integrity::level() {
                    Some(level) => format!("{level:?}"),
                    None => "未知".to_string(),
                };
                let mut text = format!(
                    "创建主窗口失败：{error}\n\n运行完整性级别：{level}\nWebView2 数据目录：{}\n\n常见原因与处理：\n",
                    webview_data.display()
                );
                if native_integrity::level() == Some(native_integrity::IntegrityLevel::Low) {
                    text.push_str(
                        "0. 程序以低完整性级别运行（从带 Low 标签的目录启动，例如开发目录 target/release），\n   \
                         无法写入 %APPDATA% 下的数据与缓存 —— 用管理员执行：\n   \
                         icacls \"程序所在目录\" /setintegritylevel M /T\n",
                    );
                }
                text.push_str(
                    "1. 上一次运行的 WebView2 进程仍占用该目录 —— 结束残留的 msedgewebview2.exe 后重试；\n\
                     2. 程序已在运行 —— 从任务栏托盘恢复窗口，不要重复启动；\n\
                     3. 目录被安全软件或同步工具锁定 —— 清理该目录后重试。",
                );
                tracing::error!("{text}");
                show_startup_error(&text);
                std::process::exit(1);
            }
            // 内核注册放到窗口显示之后：不阻塞首屏，完成后通知前端刷新内核列表
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<crate::state::AppState>();
                let registered = service::register_bundled_kernels(&state).await;
                let _ = tauri::Emitter::emit(&handle, "kernels-ready", registered);
            });
            // 升级前的数据库里可能残留被标记 `alive = 0` 的失效行：现在刷新直接删行，
            // 这些行再也不会被任何流程清掉，启动时连同凭据一并收尾。
            let handle = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                let state = handle.state::<crate::state::AppState>();
                let repo =
                    vane_storage::nodes::NodeRepository::new(&state.db, &*state.secrets);
                match repo.purge_dead_nodes() {
                    Ok(0) => {}
                    Ok(count) => tracing::info!("已清理 {count} 条遗留失效节点及凭据"),
                    Err(error) => tracing::warn!("清理遗留失效节点失败: {error:#}"),
                }
            });
            // 托盘极简：显示窗口 / 连接·断开（随状态变化）/ 退出
            let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let toggle = MenuItem::with_id(app, "toggle", "连接", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出 Vane", true, None::<&str>)?;
            let sep_top = tauri::menu::PredefinedMenuItem::separator(app)?;
            let sep_bottom = tauri::menu::PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&show, &sep_top, &toggle, &sep_bottom, &quit])?;
            TrayIconBuilder::with_id("main-tray")
                .icon(app.default_window_icon().expect("缺少应用图标").clone())
                .tooltip("Vane · 未连接")
                .menu(&menu)
                // 左键单击不弹菜单：直接唤出主窗口（窗口在托盘里/最小化时恢复）。
                // 右键仍走系统默认的上下文菜单，内容与 on_menu_event 保持不变。
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event: TrayIconEvent| {
                    // 只认「左键抬起」：按下时窗口就被抢焦点会导致点击抖动。
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .on_menu_event(|app, event: tauri::menu::MenuEvent| {
                    match event.id().as_ref() {
                        "show" => show_main_window(app),
                        "toggle" => {
                            let app = app.clone();
                            tauri::async_runtime::spawn(async move {
                                let st = app.state::<AppState>();
                                let running = st.active_plan.lock().await.is_some();
                                let result = if running {
                                    service::stop_proxy_inner(&st)
                                        .await
                                        .map(|_| "已断开".to_string())
                                } else {
                                    service::start_proxy_inner(&st, "mihomo", false).await
                                };
                                // 窗口开着时给一条反馈；失败时把窗口拉到前台，避免"点了没反应"
                                match result {
                                    Ok(message) => {
                                        tracing::info!("托盘操作完成: {message}");
                                        let _ = tauri::Emitter::emit(
                                            &app,
                                            "tray-notice",
                                            serde_json::json!({"message": message, "level": "success"}),
                                        );
                                    }
                                    Err(e) => {
                                        tracing::warn!("托盘操作失败: {e}");
                                        let _ = tauri::Emitter::emit(
                                            &app,
                                            "tray-notice",
                                            serde_json::json!({
                                                "message": format!("托盘操作失败：{e}"),
                                                "level": "error"
                                            }),
                                        );
                                        show_main_window(&app);
                                    }
                                }
                                refresh_tray(&app);
                            });
                        }
                        "quit" => app.exit(0),
                        _ => {}
                    }
                })
                .build(app)?;
            app.manage(TrayState { toggle });
            // 从界面启停时也同步托盘文案：5 秒轮询一次状态
            let tray_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    refresh_tray(&tray_handle);
                }
            });
            tracing::info!("托盘已创建");
            let policy_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                policy_runner::run(policy_app).await;
            });
            // 崩溃循环可见（S-02）：达到上限后主动通知界面，而不是让用户对着"连接异常"猜。
            let crash_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                watch_kernel_crashes(crash_app).await;
            });
            // 控制器状态缓存（§4.1）：每 5s 刷新 active_node，proxy_status 读缓存。
            let state_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                watch_proxy_state(state_app).await;
            });
            // DoH 优选（SM-4）：连接后探测国内/境外 DoH，主备变化时热加载。
            let doh_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                watch_doh(doh_app).await;
            });
            // 网络切换/系统唤醒感知：立即复检线路并唤醒策略巡检与 DoH 优选。
            let net_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                net_watch::run(net_app).await;
            });
            // 启动时自动连接（设置项，默认关闭）：延迟 1s 让界面先起来，失败只提示不重试。
            let auto_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let state = auto_app.state::<AppState>();
                if !service::auto_connect(&state.db) {
                    return;
                }
                tracing::info!("启动时自动连接已启用，开始连接");
                match service::start_proxy_inner(&state, "mihomo", service::tun_enabled(&state.db))
                    .await
                {
                    Ok(message) => {
                        emit_notice(&auto_app, &message, "success");
                    }
                    Err(error) => {
                        tracing::warn!("启动时自动连接失败: {}", error.message);
                        emit_notice(&auto_app, &format!("自动连接失败：{}", error.message), "error");
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(move |app, event| {
            if matches!(event, RunEvent::Exit) {
                scheduler.abort();
                if let Some(state) = app.try_state::<AppState>() {
                    // 退出清理必须有时间上限：若此时正有连接在等 UAC 授权，
                    // lifecycle 锁会被占住，无限等待会让「退出」看起来没反应。
                    tauri::async_runtime::block_on(async {
                        let cleanup = async {
                            if let Err(e) = service::stop_proxy_inner(&state).await {
                                tracing::warn!("退出清理失败: {e}");
                            }
                            // 提权助手随界面进程一起退出：这里显式道别，管道断开是兜底。
                            state.tun_host.shutdown().await;
                        };
                        if tokio::time::timeout(std::time::Duration::from_secs(5), cleanup)
                            .await
                            .is_err()
                        {
                            tracing::warn!("退出清理超时（5 秒），剩余清理交给进程退出");
                        }
                    });
                }
            }
        });
}

/// 订阅下载路线：只有订阅勾了「经代理下载」且本地代理正在运行时才走代理；
/// 代理不可用时由 core-manager 回退直连并在结果里给出 `note`。
pub(crate) fn subscription_route(
    state: &AppState,
    sub: &vane_storage::SubscriptionRecord,
) -> vane_core_manager::FetchRoute {
    let port = state
        .local_proxy_port
        .load(std::sync::atomic::Ordering::SeqCst);
    vane_core_manager::FetchRoute::new(sub.via_proxy, (port != 0).then_some(port))
}

pub(crate) fn emit_notice(app: &tauri::AppHandle, message: &str, level: &str) {
    let _ = tauri::Emitter::emit(
        app,
        "tray-notice",
        serde_json::json!({ "message": message, "level": level }),
    );
}

/// 监视内核崩溃循环：`gave_up` 从 false 变 true 时发一次 `kernel-gave-up`。
///
/// 界面侧还有 `proxy_status.crash` 兜底（刷新后仍能看到），事件只是让正在看的用户
/// 立刻收到通知——两者都不是唯一信息源。
/// 后台刷新控制器状态缓存（§4.1）：每 5s 读一次 `GET /proxies/PROXY.now`。
/// 只在代理运行时查询；失败静默（控制器可能未启动）。
async fn watch_proxy_state(app: tauri::AppHandle) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let state = app.state::<AppState>();
        watch_sysproxy_ownership(&state).await;
        let port = state
            .local_proxy_port
            .load(std::sync::atomic::Ordering::SeqCst);
        if port == 0 {
            continue;
        }
        // 只取控制器快照：查询在锁外做。
        // 原来这里持着 lifecycle 锁去发 HTTP（connect/write/read 各 3s 超时），
        // 会把连接/断开/切路由全部堵住最长 9 秒。
        // 用 active_plan 里存的 api_port/api_secret，不重算——controller_port() 内核运行时
        // 返回错误值，controller_secret() 每次生成新随机值。
        let (api_port, secret) = {
            let active = state.active_plan.lock().await;
            match active.as_ref() {
                Some(p) => (p.api_port, p.api_secret.clone()),
                None => continue,
            }
        };
        let Ok(name) = crate::connections::proxy_now(api_port, &secret).await else {
            continue;
        };
        // 回写前二次确认：期间若发生过连接代次变化，本次结果作废。
        // lifecycle 只在极短的临界区内持有，不再跨越网络 I/O。
        let Ok(_lifecycle) = state.lifecycle.try_lock() else {
            continue;
        };
        if state
            .local_proxy_port
            .load(std::sync::atomic::Ordering::SeqCst)
            != port
        {
            continue;
        }
        let mut active = state.active_plan.lock().await;
        if let Some(plan) = active.as_mut() {
            plan.node_id = plan.pool.iter().find(|m| m.name == name).map(|m| m.id);
            plan.node_name = Some(name.clone());
            state.proxy_state.set_active_node(Some(name));
        }
    }
}

async fn watch_sysproxy_ownership(state: &AppState) {
    // 启停进行中时跳过本轮，避免和接管写入抢注册表；检查本身不跨锁做 I/O。
    if state.lifecycle.try_lock().is_err() {
        return;
    }
    let input = crate::doctor::runtime_watch_input(state).await;
    let previous = if state
        .sysproxy_hijacked
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        crate::sysproxy_watch::WatchAlert::Hijacked
    } else {
        crate::sysproxy_watch::WatchAlert::Clear
    };
    let next = crate::sysproxy_watch::transition(previous, input);
    state.sysproxy_hijacked.store(
        next == crate::sysproxy_watch::WatchAlert::Hijacked,
        std::sync::atomic::Ordering::SeqCst,
    );
    if next == crate::sysproxy_watch::WatchAlert::Hijacked
        && previous == crate::sysproxy_watch::WatchAlert::Clear
    {
        tracing::warn!("系统代理已不再指向本应用，等待用户决定是否重新接管");
    }
}

/// DoH 优选后台循环（SM-4）：连接后尽快首探，之后每 6h 刷新；断开后重置，重连立即再探。
/// 国内 DoH 直连、境外 DoH 经代理探测；主备变化才热加载（只改 DNS，不改出口 IP）。
async fn watch_doh(app: tauri::AppHandle) {
    use vane_core_manager::doh::{self, DohGroup};
    // 境外 / 国内两组独立调度：一组成功不应阻塞另一组失败后的重试。
    let mut next_probe_at = [0i64; 2];
    // 选择状态已更新但热加载失败时，下一轮即使探测结果不变也必须重试热加载。
    let mut pending_reload = false;
    // 网络切换/唤醒后 DNS 环境可能整体变了：提前结束本轮等待，立即重探。
    // 每个后台消费者独立订阅 watch，保证策略巡检收到的事件不会被这里吞掉。
    let mut wake = app.state::<AppState>().net_wake.subscribe();
    loop {
        let reset = tokio::select! {
            _ = wake.changed() => true,
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => false,
        };
        if reset {
            next_probe_at = [0; 2];
        }
        let state = app.state::<AppState>();
        let port = state
            .local_proxy_port
            .load(std::sync::atomic::Ordering::SeqCst);
        if port == 0 {
            // 断开重置：清掉主备与延迟，重连先按内置默认生成配置再重新探测。
            if next_probe_at.iter().any(|at| *at != 0) || pending_reload {
                *state.doh.lock().await =
                    vane_core_manager::DohSelector::new(vane_core_manager::scheduler::unix_now());
                next_probe_at = [0; 2];
                pending_reload = false;
            }
            continue;
        }
        let now = vane_core_manager::scheduler::unix_now();
        let due_foreign = now >= next_probe_at[0];
        let due_cn = now >= next_probe_at[1];
        if !due_foreign && !due_cn {
            continue;
        }
        let direct = state.http.client().clone();
        let proxied = if due_foreign {
            match state.http.proxied_client(port) {
                Ok(client) => Some(client),
                Err(e) => {
                    tracing::warn!(target: "doh", "构造 DoH 探测客户端失败: {e:#}");
                    next_probe_at[0] = doh::next_probe_at(now, false);
                    None
                }
            }
        } else {
            None
        };
        // 先做网络探测，再短暂持锁更新状态机——持锁期间不 await 外部 I/O。
        // 只探测到期的组：一组全失败时安排 5 分钟重试，另一组仍按 6 小时刷新。
        let mut tasks = tokio::task::JoinSet::new();
        if let Some(client) = proxied {
            for url in doh::FOREIGN_CANDIDATES {
                let client = client.clone();
                tasks.spawn(async move {
                    let latency = doh::probe(&client, url).await;
                    (DohGroup::Foreign, url, latency)
                });
            }
        }
        if due_cn {
            for url in doh::CN_CANDIDATES {
                let client = direct.clone();
                tasks.spawn(async move {
                    let latency = doh::probe(&client, url).await;
                    (DohGroup::Cn, url, latency)
                });
            }
        }
        let mut foreign_ok = false;
        let mut cn_ok = false;
        let mut results = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok((group, url, latency)) = joined {
                if latency.is_some() {
                    match group {
                        DohGroup::Foreign => foreign_ok = true,
                        DohGroup::Cn => cn_ok = true,
                    }
                }
                results.push((group, url, latency));
            }
        }
        if due_foreign {
            next_probe_at[0] = doh::next_probe_at(now, foreign_ok);
        }
        if due_cn {
            next_probe_at[1] = doh::next_probe_at(now, cn_ok);
        }
        let changed = if results.is_empty() {
            // 例如本地代理客户端构造失败：本轮没有任何观测，不能把 selector
            // 当成“首次探测完成”，更不能因此热加载一份未验证的默认主备。
            false
        } else {
            let mut selector = state.doh.lock().await;
            for (group, url, latency) in results {
                selector.observe(group, url, latency);
            }
            selector.refresh(now)
        };
        if !changed && !pending_reload {
            continue;
        }
        let _lifecycle = state.lifecycle.lock().await;
        if state
            .local_proxy_port
            .load(std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            continue;
        }
        match crate::service::reload_config(&state).await {
            Ok(()) => {
                pending_reload = false;
                tracing::info!(target: "doh", "DoH 优选已更新并热加载");
            }
            Err(e) => {
                pending_reload = true;
                if due_foreign {
                    next_probe_at[0] = doh::next_probe_at(now, false);
                }
                if due_cn {
                    next_probe_at[1] = doh::next_probe_at(now, false);
                }
                tracing::warn!(target: "doh", "DoH 优选热加载失败（5 分钟后重试）: {e}");
            }
        }
    }
}

async fn watch_kernel_crashes(app: tauri::AppHandle) {
    let state = app.state::<AppState>();
    let mut announced = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let report = state.km.crash_report("mihomo").await;
        if report.gave_up && !announced {
            announced = true;
            tracing::error!(
                "内核连续 {} 次异常退出，已停止自动重启（最近退出码 {:?}）",
                report.count,
                report.last_exit_code
            );
            // 内核已死但 active_plan / WinINET 仍指向本地端口：先恢复系统代理，
            // 再通知界面。清理失败只记日志，事件仍要发出去。
            service::recover_kernel_gave_up(&state).await;
            let _ = tauri::Emitter::emit(
                &app,
                "kernel-gave-up",
                serde_json::json!({
                    "count": report.count,
                    "last_exit_code": report.last_exit_code,
                    "last_exit_at": report.last_exit_at,
                }),
            );
        } else if !report.gave_up {
            announced = false;
        }
    }
}

/// 目录是否真的可写。
///
/// `create_dir_all` 对已存在的目录是空操作，不做权限检查；低完整性级别（Low IL）
/// 或 ACL 受限时只有真正写一个探针文件才会暴露「拒绝访问」。
fn probe_writable(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("创建失败：{e}"))?;
    let probe = dir.join(".write-probe");
    std::fs::write(&probe, b"ok").map_err(|e| format!("写入失败：{e}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// WebView2 缓存目录候选：优先持久目录，其次可写的降级目录。
///
/// Low IL 进程无法在 `%APPDATA%` 下创建新目录（WebView2 会以 0x800700AA 失败），
/// 因此退到 `%LOCALAPPDATA%` 和临时目录，保证程序还能启动并把问题显式报出来。
fn webview_cache_candidates(primary: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![primary.to_path_buf()];
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let dir = std::path::PathBuf::from(local)
            .join("Vane")
            .join("WebView2");
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    let temp = std::env::temp_dir().join("Vane-WebView2");
    if !out.contains(&temp) {
        out.push(temp);
    }
    out
}

/// 读取当前窗口几何并落库。
///
/// 最大化时只更新标志，尺寸/位置沿用上一次「还原态」：否则取消最大化后
/// 会得到一个几乎占满屏幕、且再也缩不回去的窗口。
///
/// 放在 lib.rs 而不是 `window_state` 里：后者要保持「无 tauri 依赖」，
/// 才能作为测试镜像在本机跑（app 测试二进制加载 WebView2 会 STATUS_ENTRYPOINT_NOT_FOUND）。
fn capture_window_state(window: &tauri::Window, db: &vane_storage::Database) {
    let maximized = window.is_maximized().unwrap_or(false);
    let state = if maximized {
        let mut state = window_state::previous(db).unwrap_or(window_state::WindowState {
            width: 1080,
            height: 720,
            x: 0,
            y: 0,
            maximized: true,
        });
        state.maximized = true;
        state
    } else {
        let (Ok(size), Ok(position)) = (window.inner_size(), window.outer_position()) else {
            return;
        };
        window_state::WindowState {
            width: size.width,
            height: size.height,
            x: position.x,
            y: position.y,
            maximized: false,
        }
    };
    window_state::save(db, &state);
}

/// 读取上次关闭时保存的窗口几何，并做屏幕边界校验。
///
/// 拿不到显示器列表时直接放弃还原：宁可回到默认窗口，也不要把窗口还原到看不见的地方。
fn saved_window_state(app: &tauri::App) -> Option<window_state::WindowState> {
    let screens: Vec<window_state::ScreenRect> = app
        .available_monitors()
        .map(|monitors| {
            monitors
                .iter()
                .map(|monitor| window_state::ScreenRect {
                    x: monitor.position().x,
                    y: monitor.position().y,
                    width: monitor.size().width as i32,
                    height: monitor.size().height as i32,
                })
                .collect()
        })
        .unwrap_or_default();
    if screens.is_empty() {
        return None;
    }
    let state = app.state::<AppState>();
    window_state::restore_from(&state.db, &screens)
}

/// 把保存的几何套用到新窗口上。
///
/// 用物理像素接口而不是 builder 的尺寸参数：builder 收的是逻辑像素，
/// 跨 DPI 屏幕时会把保存的坐标算歪。
fn apply_window_state(window: &tauri::WebviewWindow, saved: Option<&window_state::WindowState>) {
    use tauri::{PhysicalPosition, PhysicalSize};
    let Some(saved) = saved else {
        return;
    };
    if let Err(error) = window.set_size(PhysicalSize::new(saved.width, saved.height)) {
        tracing::warn!("还原窗口尺寸失败: {error}");
    }
    if let Err(error) = window.set_position(PhysicalPosition::new(saved.x, saved.y)) {
        tracing::warn!("还原窗口位置失败: {error}");
    }
    if saved.maximized {
        if let Err(error) = window.maximize() {
            tracing::warn!("还原最大化状态失败: {error}");
        }
    }
}

/// 手动创建主窗口。
///
/// 数据目录必须是绝对路径：Tauri 配置里的 `dataDirectory` 只接受相对路径并由内部
/// 解析，在 Windows 上会触发 WebView2 0x800700AA（请求的资源在使用中）。
///
/// 主目录先写探针验证可写，失败直接降级到 `%LOCALAPPDATA%` / 临时目录；可写但
/// WebView2 初始化失败（多为残留进程占用）时重试一次。所有失败原因都会保留，
/// 避免"最后一条降级失败"把真实原因（0x800700AA）盖掉。
fn create_main_window(
    app: &tauri::App,
    data_dir: &std::path::Path,
    visible: bool,
) -> Result<(), String> {
    let candidates = webview_cache_candidates(data_dir);
    let mut failures: Vec<String> = Vec::new();
    for (index, dir) in candidates.iter().enumerate() {
        if let Err(error) = probe_writable(dir) {
            let message = format!("{} 不可写（{error}）", dir.display());
            tracing::warn!("{message}");
            failures.push(message);
            continue;
        }
        // 主目录多试一次：上一个实例刚退出时 WebView2 子进程可能还在释放锁。
        let attempts = if index == 0 { 2 } else { 1 };
        for attempt in 1..=attempts {
            if attempt > 1 {
                std::thread::sleep(std::time::Duration::from_millis(800));
            }
            let saved = saved_window_state(app);
            let built = tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::default())
                .title("Vane")
                .inner_size(1080.0, 720.0)
                .min_inner_size(860.0, 560.0)
                .data_directory(dir.clone())
                // 先建不可见窗口，套用保存的几何后再显示：
                // 否则会先按默认尺寸画一帧再跳到目标尺寸，看起来像闪了一下。
                .visible(false)
                .build();
            match built {
                Ok(window) => {
                    apply_window_state(&window, saved.as_ref());
                    if visible {
                        let _ = window.show();
                    }
                    let _ = ACTIVE_WEBVIEW_DIR.set(dir.clone());
                    if index > 0 {
                        tracing::warn!(
                            "主窗口改用降级的 WebView2 缓存目录（界面缓存不持久）: {}",
                            dir.display()
                        );
                    } else {
                        tracing::info!("主窗口已创建（WebView2 数据目录：{}）", dir.display());
                    }
                    return Ok(());
                }
                Err(error) => {
                    let message = format!("{} 创建窗口失败：{error}", dir.display());
                    tracing::warn!("{message}");
                    failures.push(message);
                }
            }
        }
    }
    Err(failures.join("\n"))
}

/// 显示并聚焦主窗口（托盘菜单与单实例唤醒共用）。
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// 同步托盘菜单文案与提示，使其反映真实的连接状态。
fn refresh_tray(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    // 拿不到锁时保持原样，避免阻塞主线程
    let running = state
        .active_plan
        .try_lock()
        .map(|guard| guard.is_some())
        .unwrap_or(false);
    let Some(tray) = app.tray_by_id("main-tray") else {
        return;
    };
    let _ = tray.set_tooltip(Some(if running {
        "Vane · 已连接"
    } else {
        "Vane · 未连接"
    }));
    if let Some(tray_state) = app.try_state::<TrayState>() {
        let _ = tray_state
            .toggle
            .set_text(if running { "断开" } else { "连接" });
    }
}

fn retain_logs(data: &std::path::Path) {
    let mut files = Vec::new();
    for dir in [data.join("logs"), std::env::temp_dir().join("Vane-logs")] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("vane.log"))
                {
                    if let Ok(meta) = path.metadata() {
                        files.push((meta.modified().ok(), path));
                    }
                }
            }
        }
    }
    files.sort_by_key(|(modified, _)| *modified);
    for (_, path) in files.into_iter().rev().skip(7) {
        let _ = std::fs::remove_file(path);
    }
    for name in ["crash.log", "Vane-crash.log"] {
        for path in [data.join(name), std::env::temp_dir().join(name)] {
            if let Ok(meta) = path.metadata() {
                if meta.len() > 4 * 1024 * 1024 {
                    // 轮转而不是清空：崩溃现场（尤其是头部）要留给用户/开发者排查。
                    // 只保留一份上一轮日志，避免无限堆积。
                    let mut backup = path.clone().into_os_string();
                    backup.push(".1");
                    let backup = std::path::PathBuf::from(backup);
                    let _ = std::fs::remove_file(&backup);
                    let rotated = std::fs::rename(&path, &backup).is_ok();
                    if rotated {
                        // 重新创建空文件，保证后续日志可写
                        let _ = std::fs::write(&path, b"");
                    }
                }
            }
        }
    }
}

/// 崩溃日志轮转：超过阈值就把当前文件挪成 `.1`，只保留一份上一轮。
///
/// panic hook 每次 panic 都会调用它：单次会话里反复 panic 时，
/// crash.log 不会无限膨胀，而崩溃现场（尤其头部）仍然保留。
fn rotate_crash_log(path: &std::path::Path) {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let Ok(meta) = path.metadata() else {
        return;
    };
    if meta.len() <= MAX_BYTES {
        return;
    }
    let mut backup = path.to_path_buf().into_os_string();
    backup.push(".1");
    let backup = std::path::PathBuf::from(backup);
    let _ = std::fs::remove_file(&backup);
    if std::fs::rename(path, &backup).is_ok() {
        // 重新创建空文件，保证后续日志可写
        let _ = std::fs::write(path, b"");
    }
}

/// 历史版本留下的备份包与诊断导出会随使用不断累积；按数量保留最近 N 份。
///
/// 备份/恢复功能已移除，这里只做清理，避免老用户数据目录里的旧产物无限堆积。
fn retain_artifacts(data: &std::path::Path) {
    retain_newest(&data.join("backups"), "vane-", ".zip", 20);
    retain_newest(&data.join("diagnostics"), "session-", ".txt", 20);
}

fn retain_newest(dir: &std::path::Path, prefix: &str, suffix: &str, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(Option<std::time::SystemTime>, std::path::PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !path.is_file() || !name.starts_with(prefix) || !name.ends_with(suffix) {
                return None;
            }
            Some((path.metadata().ok()?.modified().ok(), path))
        })
        .collect();
    files.sort_by_key(|(modified, _)| *modified);
    for (_, path) in files.into_iter().rev().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

/// 低完整性级别的启动引导：说明原因，并允许一次 UAC 修复。
///
/// 返回 true 表示已提交修复（调用方应直接退出，让用户重新启动）。
fn offer_integrity_fix(data: &std::path::Path) -> bool {
    tracing::warn!(
        "程序以低完整性级别（Low IL）运行，无法写入数据目录 {}",
        data.display()
    );
    let text = format!(
        "Vane 以「低完整性级别」运行，无法写入用户数据目录和界面缓存，\n\
         继续启动会失败。\n\n\
         原因：程序从带 Low 标签的目录启动（例如开发目录的 target/release）。\n\
         数据目录：{}\n\n\
         是否现在以管理员身份修复程序与所在目录的权限？\n\
         （会弹出 UAC；确认后请重新启动 Vane）",
        data.display()
    );
    if !confirm_startup(&text) {
        return false;
    }
    match doctor::fix_integrity() {
        Ok(message) => {
            tracing::info!("{message}");
            show_startup_error(&format!("{message}。\n\n请重新启动 Vane。"));
            true
        }
        Err(error) => {
            tracing::error!("修复完整性级别失败: {error}");
            let dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.display().to_string()))
                .unwrap_or_else(|| "程序所在目录".into());
            show_startup_error(&format!(
                "修复失败：{error}\n\n可手动以管理员身份执行：\nicacls \"{dir}\" /setintegritylevel M /T"
            ));
            false
        }
    }
}

/// 是/否确认框（启动早期使用，此时还没有窗口）。
fn confirm_startup(text: &str) -> bool {
    eprintln!("Vane: {text}");
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, flags: u32) -> i32;
        }
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        // MB_YESNO | MB_ICONWARNING | MB_SETFOREGROUND | MB_DEFBUTTON2
        let result = unsafe {
            MessageBoxW(
                0,
                wide(text).as_ptr(),
                wide("Vane 启动检查").as_ptr(),
                0x0001_0134,
            )
        };
        result == 6 // IDYES
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        false
    }
}

fn show_startup_error(text: &str) {
    eprintln!("Vane: {text}");
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, flags: u32) -> i32;
        }
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        unsafe {
            MessageBoxW(
                0,
                wide(text).as_ptr(),
                wide("Vane 启动失败").as_ptr(),
                0x40010,
            );
        }
    }
}
