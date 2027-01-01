use crate::config::{
    ClipboardConfig, DiscoveryConfig, GuiState, LndDiscoveryConfig, RelaySettings, RuntimeConfig, SynlyConfig,
    TransferConfig, UiConfig,
};
use crate::core::{AppCommand, AppSettings, AppSnapshot, AppSupervisor};
use crate::input::{CursorMode, InputMode, InputPlatform, ScreenEdge};
use crate::runtime_control::{InteractionRequest, InteractionResponse};
use crate::runtime_options::normalize_pin;
use crate::settings::{AudioMode, ClipboardMode, ConnectionPreference, LogLevel};
use crate::update::{self, UpdateHandle, UpdatePhase, UpdateSnapshot};
use anyhow::{Context, Result};
use slint::{CloseRequestResponse, ComponentHandle, LogicalSize, ModelRc, VecModel};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use synly_core::relay::RelayConfig;
use synly_core::size::{format_human_bytes, parse_human_bytes};
use uuid::Uuid;

mod macos_dock;
mod single_instance;
mod tray;

slint::include_modules!();

const DEFAULT_WINDOW_WIDTH: f32 = 980.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 640.0;
const MIN_WINDOW_WIDTH: f32 = 820.0;
const MIN_WINDOW_HEIGHT: f32 = 560.0;
const MAX_WINDOW_WIDTH: f32 = 1180.0;
const MAX_WINDOW_HEIGHT: f32 = 760.0;

pub fn run(config: SynlyConfig, force_start: bool) -> Result<()> {
    let data_dir = crate::paths::data_dir()?;
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("无法创建数据目录 {}", data_dir.display()))?;
    let single_instance = single_instance::SingleInstance::acquire(&data_dir)?;
    let listener = match single_instance {
        single_instance::SingleInstance::Primary(listener) => listener,
        single_instance::SingleInstance::ActivatedExisting => return Ok(()),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .thread_name("synly-runtime")
        .build()
        .context("failed to create Tokio runtime")?;
    let (supervisor, handle) = AppSupervisor::new(config.clone(), force_start);
    runtime.spawn(supervisor.run());

    let window = AppWindow::new().context("failed to create Slint main window")?;
    window.set_monospace_font_family(system_monospace_font_family().into());
    window.set_about_version(crate::BUILD_VERSION.into());
    window.set_current_version(crate::BUILD_VERSION.into());
    window.set_macos_dock_setting_visible(cfg!(target_os = "macos"));
    window
        .window()
        .set_size(restored_window_size(&config.gui_state));
    let _single_instance_guard =
        single_instance::SingleInstanceGuard::start(listener, window.as_weak())?;
    macos_dock::set_follow_window(config.ui.hide_dock_when_hidden);
    let persist_commands = handle.commands();
    let update = update::start(
        &runtime,
        crate::BUILD_VERSION.to_string(),
        config.update.clone(),
        Arc::new(move |update_config| {
            send_command(
                &persist_commands,
                AppCommand::SaveUpdateConfig(update_config),
            );
        }),
    )?;
    let tray = tray::TrayController::new(&window, &handle, update.clone(), crate::BUILD_VERSION);
    apply_settings_to_window(&window, &config.runtime, &AppSettings::from_config(&config));
    apply_snapshot(&window, &handle.snapshots().borrow(), None);
    apply_update_snapshot(&window, &update.snapshot());
    #[cfg(target_os = "macos")]
    {
        window.set_input_elevation_hint("鼠标键盘控制需要辅助功能权限".into());
        window.set_input_elevation_button("授予权限".into());
    }

    let current_interaction = Arc::new(Mutex::new(None::<Uuid>));
    wire_window_callbacks(&window, &handle, Arc::clone(&current_interaction));
    wire_update_callbacks(&window, &update, &handle);
    wire_close_to_tray(&window, &handle);
    {
        let window = window.as_weak();
        macos_dock::install_reopen_handler(move || {
            let window = window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                guard_callback("dock_reopen", || {
                    if let Some(window) = window.upgrade() {
                        tracing::info!("macOS Dock 或再次打开请求显示主窗口");
                        if let Err(error) = show_main_window(&window) {
                            tracing::warn!(error = %error, "无法从 Dock 重新打开主窗口");
                        }
                    }
                })
            });
        });
    }
    spawn_snapshot_presenter(
        &runtime,
        &window,
        handle.snapshots(),
        Arc::clone(&current_interaction),
        tray.state_sink(),
    );
    spawn_listen_address_presenter(&runtime, &window, handle.snapshots());
    spawn_log_presenter(&runtime, &window);
    spawn_update_presenter(
        &runtime,
        &window,
        update.subscribe(),
        tray.state_sink(),
        handle.commands(),
    );
    spawn_ctrl_c_handler(&runtime, handle.commands());
    #[cfg(target_os = "macos")]
    {
        let commands = handle.commands();
        crate::input::watch_accessibility_change(move |trusted| {
            tracing::info!(trusted, "macOS 辅助功能权限状态变化");
            send_command(&commands, AppCommand::RefreshInputPermission);
        });
    }

    tray.start();
    let _hide_dock_on_start = if !config.gui_state.first_run_completed || !config.ui.start_hidden {
        show_main_window(&window).context("failed to show Slint window")?;
        None
    } else {
        macos_dock::note_hidden();
        let window = window.as_weak();
        let follow_dock = config.ui.hide_dock_when_hidden;
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::SingleShot, Duration::ZERO, move || {
            guard_callback("start_hidden_dock", || {
                if window.upgrade().is_some() {
                    tracing::info!("启动时隐藏主窗口, 按设置更新 Dock 可见性");
                    macos_dock::set_follow_window(follow_dock);
                    macos_dock::set_dock_visible(false);
                }
            })
        });
        Some(timer)
    };

    #[cfg(windows)]
    if config.runtime.input.elevate_on_start {
        tracing::info!("配置要求启动 Windows 输入管理员代理, 将在后台申请授权");
        send_command(&handle.commands(), AppCommand::RequestInputElevation);
    }

    slint::run_event_loop_until_quit().context("Slint event loop failed")?;
    save_window_state(&window, &handle.commands());
    let _ = handle.commands().try_send(AppCommand::Shutdown);
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    Ok(())
}

fn system_monospace_font_family() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Menlo"
    }
    #[cfg(target_os = "windows")]
    {
        "Consolas"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "DejaVu Sans Mono"
    }
}

fn spawn_ctrl_c_handler(
    runtime: &tokio::runtime::Runtime,
    commands: tokio::sync::mpsc::Sender<AppCommand>,
) {
    runtime.spawn(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => {
                tracing::info!("收到 Ctrl-C, 正在退出 GUI 应用");
                let _ = commands.send(AppCommand::Shutdown).await;
                if let Err(error) = slint::invoke_from_event_loop(|| {
                    guard_callback("ctrl_c_quit", || {
                        let _ = slint::quit_event_loop();
                    })
                }) {
                    tracing::warn!(error = %error, "无法从 Ctrl-C 处理器退出 Slint 事件循环");
                }
            }
            Err(error) => tracing::warn!(error = %error, "无法监听 Ctrl-C"),
        }
    });
}

pub(super) fn show_main_window(
    window: &AppWindow,
) -> std::result::Result<(), slint::PlatformError> {
    macos_dock::set_dock_visible(true);
    window.show()?;
    window.invoke_bring_to_front();
    Ok(())
}

/// 拦截 Slint 回调里的 panic.
///
/// Slint 在 winit 的 objc 回调 (例如 `mouseUp:`) 内部同步执行回调, 一旦 panic 逃出
/// FFI 边界就会触发 `panic_cannot_unwind` 并直接 abort 整个进程. 这里统一兜住,
/// 只记录日志并继续, 让界面保持可用.
fn guard_callback(name: &'static str, run: impl FnOnce()) {
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        let message = panic_message(panic.as_ref());
        tracing::error!(callback = name, panic = %message, "GUI 回调 panic, 已忽略");
    }
}

/// 与 [`guard_callback`] 相同, 但回调需要返回值.
fn guard_callback_with<T>(name: &'static str, fallback: T, run: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(value) => value,
        Err(panic) => {
            let message = panic_message(panic.as_ref());
            tracing::error!(callback = name, panic = %message, "GUI 回调 panic, 已忽略");
            fallback
        }
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "非字符串 panic".to_string()
    }
}

fn wire_window_callbacks(
    window: &AppWindow,
    handle: &crate::core::AppSupervisorHandle,
    current_interaction: Arc<Mutex<Option<Uuid>>>,
) {
    let commands = handle.commands();
    window.on_start_hosting(move |via_relay| {
        guard_callback("start_hosting", || {
            send_command(&commands, AppCommand::StartHosting { via_relay })
        })
    });

    let commands = handle.commands();
    window.on_refresh_discovery(move || {
        guard_callback("refresh_discovery", || {
            send_command(&commands, AppCommand::RefreshDiscovery)
        })
    });

    let commands = handle.commands();
    window.on_connect_peer(move |peer| {
        guard_callback("connect_peer", || {
            send_command(&commands, AppCommand::ConnectPeer(peer.to_string()))
        })
    });

    let commands = handle.commands();
    let weak = window.as_weak();
    window.on_connect_query(move || {
        guard_callback("connect_query", || {
            if let Some(window) = weak.upgrade() {
                send_command(
                    &commands,
                    AppCommand::ConnectPeer(window.get_peer_query().to_string()),
                );
            }
        })
    });

    let commands = handle.commands();
    window.on_disconnect(move || {
        guard_callback("disconnect", || {
            send_command(&commands, AppCommand::Disconnect)
        })
    });

    let commands = handle.commands();
    window.on_disconnect_session(move |device_id| {
        guard_callback("disconnect_session", || {
            match Uuid::parse_str(device_id.as_str()) {
                Ok(device_id) => send_command(&commands, AppCommand::DisconnectPeer(device_id)),
                Err(error) => tracing::warn!(error = %error, "忽略无效的会话设备 ID"),
            }
        })
    });

    let commands = handle.commands();
    window.on_switch_active_session(move |device_id| {
        guard_callback("switch_active_session", || {
            match Uuid::parse_str(device_id.as_str()) {
                Ok(device_id) => {
                    send_command(&commands, AppCommand::SwitchActiveSession(device_id))
                }
                Err(error) => tracing::warn!(error = %error, "忽略无效的活跃会话设备 ID"),
            }
        })
    });

    let commands = handle.commands();
    let weak = window.as_weak();
    window.on_quit_application(move || {
        guard_callback("quit_application", || {
            if let Some(window) = weak.upgrade() {
                save_window_state(&window, &commands);
            }
            send_command(&commands, AppCommand::Shutdown);
            let _ = slint::quit_event_loop();
        })
    });

    let commands = handle.commands();
    let snapshots = handle.snapshots();
    let weak = window.as_weak();
    window.on_apply_settings(move || {
        guard_callback("apply_settings", || {
            if let Some(window) = weak.upgrade() {
                let current_input = snapshots.borrow().desired.input.clone();
                match settings_from_window(&window, &current_input) {
                    Ok((runtime, settings, session_pin)) => {
                        window.set_settings_error_text("".into());
                        macos_dock::set_follow_window(window.get_hide_dock_when_hidden());
                        send_command(
                            &commands,
                            AppCommand::ApplySettings {
                                runtime,
                                settings: Box::new(settings),
                                session_pin,
                            },
                        );
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        window.set_settings_error_text(message.into());
                        tracing::error!(error = %error, "GUI 设置校验失败");
                    }
                }
            }
        })
    });

    let weak = window.as_weak();
    window.on_clear_log_view(move || {
        guard_callback("clear_log_view", || {
            crate::tracing_utils::clear_logs();
            if let Some(window) = weak.upgrade() {
                window.set_log_text(String::new().into());
                window.set_log_action_text("已清空日志显示".into());
            }
        })
    });

    let weak = window.as_weak();
    window.on_scroll_log_to_bottom(move || {
        guard_callback("scroll_log_to_bottom", || {
            if let Some(window) = weak.upgrade() {
                window.set_log_auto_scroll(true);
                let visible_height = window.get_log_visible_height();
                let viewport_height = window.get_log_viewport_height();
                window.set_log_viewport_y(-(viewport_height - visible_height).max(0.0));
            }
        })
    });

    let commands = handle.commands();
    window.on_set_clipboard_mode(move |index| {
        guard_callback("set_clipboard_mode", || {
            send_command(
                &commands,
                AppCommand::SetClipboardMode(clipboard_mode_from_index(index)),
            )
        })
    });

    let commands = handle.commands();
    window.on_set_audio_layout(move |index| {
        guard_callback("set_audio_layout", || {
            send_command(
                &commands,
                AppCommand::SetAudioLayout(audio_layout_from_index(index)),
            )
        })
    });

    let commands = handle.commands();
    window.on_set_audio_mode(move |index| {
        guard_callback("set_audio_mode", || {
            send_command(
                &commands,
                AppCommand::SetAudioMode(audio_mode_from_index(index)),
            )
        })
    });

    let commands = handle.commands();
    window.on_set_input_mode(move |index| {
        guard_callback("set_input_mode", || {
            send_command(
                &commands,
                AppCommand::SetInputMode(input_mode_from_index(index)),
            )
        })
    });

    let commands = handle.commands();
    window.on_request_input_elevation(move || {
        guard_callback("request_input_elevation", || {
            send_command(&commands, AppCommand::RequestInputElevation)
        })
    });

    let commands = handle.commands();
    window.on_uninstall_input_service(move || {
        guard_callback("uninstall_input_service", || {
            send_command(&commands, AppCommand::UninstallInputService)
        })
    });

    let commands = handle.commands();
    window.on_revoke_trust(move |device_id| {
        guard_callback("revoke_trust", || {
            match Uuid::parse_str(device_id.as_str()) {
                Ok(device_id) => send_command(&commands, AppCommand::RevokeTrust(device_id)),
                Err(error) => tracing::warn!(error = %error, "忽略无效的可信设备 ID"),
            }
        })
    });

    let commands = handle.commands();
    let weak = window.as_weak();
    let interaction = Arc::clone(&current_interaction);
    window.on_interaction_submit_pin(move || {
        guard_callback("interaction_submit_pin", || {
            let Some(window) = weak.upgrade() else { return };
            if let Some(request_id) = interaction.lock().ok().and_then(|guard| *guard) {
                send_command(
                    &commands,
                    AppCommand::RespondInteraction {
                        request_id,
                        response: InteractionResponse::Pin(window.get_entered_pin().to_string()),
                    },
                );
            }
        })
    });

    let commands = handle.commands();
    let weak = window.as_weak();
    let interaction = Arc::clone(&current_interaction);
    window.on_interaction_accept(move || {
        guard_callback("interaction_accept", || {
            let Some(window) = weak.upgrade() else { return };
            if let Some(request_id) = interaction.lock().ok().and_then(|guard| *guard) {
                let response = if window.get_interaction_kind() == 3 {
                    InteractionResponse::Confirm(true)
                } else {
                    InteractionResponse::Decision {
                        accepted: true,
                        trust: window.get_interaction_trust(),
                    }
                };
                send_command(
                    &commands,
                    AppCommand::RespondInteraction {
                        request_id,
                        response,
                    },
                );
            }
        })
    });

    let commands = handle.commands();
    let weak = window.as_weak();
    window.on_interaction_reject(move || {
        guard_callback("interaction_reject", || {
            if let Some(window) = weak.upgrade()
                && let Some(request_id) = current_interaction.lock().ok().and_then(|guard| *guard)
            {
                let response = match window.get_interaction_kind() {
                    // host PIN 与客户端输入 PIN 的取消都只中止当前配对.
                    0 | 1 => InteractionResponse::Cancel,
                    3 => InteractionResponse::Confirm(false),
                    _ => InteractionResponse::Decision {
                        accepted: false,
                        trust: false,
                    },
                };
                send_command(
                    &commands,
                    AppCommand::RespondInteraction {
                        request_id,
                        response,
                    },
                );
            }
        })
    });
}

fn wire_update_callbacks(
    window: &AppWindow,
    update: &UpdateHandle,
    handle: &crate::core::AppSupervisorHandle,
) {
    let update_handle = update.clone();
    let weak = window.as_weak();
    window.on_open_update_window(move || {
        guard_callback("open_update_window", || {
            update_handle.check(true);
            if let Some(window) = weak.upgrade() {
                window.set_update_window_visible(true);
                apply_update_snapshot(&window, &update_handle.snapshot());
            }
        })
    });

    let update_handle = update.clone();
    window.on_check_update(move || guard_callback("check_update", || update_handle.check(true)));

    let update_handle = update.clone();
    window.on_start_update(move || guard_callback("start_update", || update_handle.download()));

    let update_handle = update.clone();
    window.on_cancel_update(move || {
        guard_callback("cancel_update", || update_handle.cancel_download())
    });

    let update_handle = update.clone();
    window.on_skip_update(move || guard_callback("skip_update", || update_handle.skip_current()));

    let update_handle = update.clone();
    let commands = handle.commands();
    let weak = window.as_weak();
    window.on_restart_for_update(move || {
        guard_callback("restart_for_update", || {
            if let Some(window) = weak.upgrade() {
                save_window_state(&window, &commands);
            }
            // 交接成功后由更新状态监听统一走退出路径.
            update_handle.install();
        })
    });

    let update_handle = update.clone();
    window.on_open_release_page(move || {
        guard_callback("open_release_page", || update_handle.open_release_page())
    });

    let weak = window.as_weak();
    window.on_close_update_window(move || {
        guard_callback("close_update_window", || {
            if let Some(window) = weak.upgrade() {
                window.set_update_window_visible(false);
            }
        })
    });

    let update_handle = update.clone();
    window.on_auto_check_changed(move |enabled| {
        guard_callback("auto_check_changed", || {
            update_handle.set_auto_check(enabled)
        })
    });
}

fn spawn_update_presenter(
    runtime: &tokio::runtime::Runtime,
    window: &AppWindow,
    mut snapshots: tokio::sync::watch::Receiver<UpdateSnapshot>,
    tray_state: tray::TrayStateSink,
    commands: tokio::sync::mpsc::Sender<AppCommand>,
) {
    let window = window.as_weak();
    runtime.spawn(async move {
        loop {
            if snapshots.changed().await.is_err() {
                break;
            }
            let snapshot = snapshots.borrow().clone();
            tray_state.apply_auto_check(snapshot.auto_check);
            let handed_off = snapshot.phase == UpdatePhase::HandedOff;
            let window_weak = window.clone();
            let commands = commands.clone();
            let _ = slint::invoke_from_event_loop(move || {
                guard_callback("update_handoff", || {
                    let Some(window) = window_weak.upgrade() else {
                        return;
                    };
                    apply_update_snapshot(&window, &snapshot);
                    if handed_off {
                        QUITTING_FOR_UPDATE.store(true, std::sync::atomic::Ordering::Release);
                        save_window_state(&window, &commands);
                        send_command(&commands, AppCommand::Shutdown);
                        let _ = slint::quit_event_loop();
                    }
                })
            });
        }
    });
}

fn apply_update_snapshot(window: &AppWindow, snapshot: &UpdateSnapshot) {
    let link = snapshot.status_bar_is_link();
    window.set_status_version_is_link(link);
    window.set_about_version(snapshot.status_bar_text().into());
    window.set_current_version(snapshot.current_version.clone().into());
    window.set_auto_check_update(snapshot.auto_check);
    window.set_update_status_text(update_status_text(snapshot).into());
    window.set_update_notes(snapshot.release_notes.clone().into());
    window.set_update_progress(snapshot.progress());
    window.set_update_progress_text(update_progress_text(snapshot).into());
    window.set_update_error_text(snapshot.error_text.clone().into());
    let handed_off = snapshot.phase == UpdatePhase::HandedOff;
    window.set_update_busy(matches!(
        snapshot.phase,
        UpdatePhase::Checking
            | UpdatePhase::Downloading
            | UpdatePhase::Applying
            | UpdatePhase::HandedOff
    ));
    window.set_update_show_download(snapshot.phase == UpdatePhase::Available && !handed_off);
    window
        .set_update_show_cancel(snapshot.phase == UpdatePhase::Downloading && snapshot.cancellable);
    window.set_update_show_skip(snapshot.phase == UpdatePhase::Available);
    window.set_update_show_restart(snapshot.phase == UpdatePhase::ReadyToRestart);
    window.set_update_show_retry(matches!(
        snapshot.phase,
        UpdatePhase::Failed | UpdatePhase::UpToDate | UpdatePhase::Idle
    ));
    window.set_update_show_release_link(snapshot.release_url.is_some() && !handed_off);
    window.set_update_show_notes(
        !snapshot.release_notes.is_empty()
            && matches!(
                snapshot.phase,
                UpdatePhase::Available
                    | UpdatePhase::Downloading
                    | UpdatePhase::ReadyToRestart
                    | UpdatePhase::DmgOpened
            ),
    );
    if handed_off {
        window.set_update_window_visible(true);
    }
}

fn update_status_text(snapshot: &UpdateSnapshot) -> String {
    if !snapshot.apply_message.is_empty() {
        return snapshot.apply_message.clone();
    }
    match snapshot.phase {
        UpdatePhase::Idle => "尚未检查更新".to_string(),
        UpdatePhase::Checking => "正在检查更新...".to_string(),
        UpdatePhase::UpToDate => "当前已是最新版本".to_string(),
        UpdatePhase::Available => snapshot
            .latest_display
            .as_ref()
            .map(|version| format!("发现新版本 {version}"))
            .unwrap_or_else(|| "发现新版本".to_string()),
        UpdatePhase::Downloading => {
            if snapshot.cancellable {
                "正在下载更新...".to_string()
            } else {
                "正在安装更新...".to_string()
            }
        }
        UpdatePhase::ReadyToRestart => "更新已就绪, 点击后会运行安装程序并退出当前进程".to_string(),
        UpdatePhase::Applying => "正在运行安装程序...".to_string(),
        UpdatePhase::HandedOff => "正在退出并运行安装程序, 请勿手动关闭进程".to_string(),
        UpdatePhase::DmgOpened => "已打开安装镜像, 请拖拽安装后重启".to_string(),
        UpdatePhase::Failed => "检查或安装更新失败".to_string(),
    }
}

fn update_progress_text(snapshot: &UpdateSnapshot) -> String {
    if snapshot.phase != UpdatePhase::Downloading {
        return String::new();
    }
    match snapshot.total_bytes {
        Some(total) => format!(
            "已下载 {} / {}",
            synly_core::size::format_human_bytes(snapshot.received_bytes),
            synly_core::size::format_human_bytes(total)
        ),
        None => format!(
            "已下载 {}",
            synly_core::size::format_human_bytes(snapshot.received_bytes)
        ),
    }
}

/// 是否已经把落地工作交给安装器, 正在退出.
///
/// 这个阶段里窗口关闭必须按真退出处理: 安装器会通过 Restart Manager 请求关闭占用程序
/// 文件的进程, 若把它当成隐藏到托盘, 替换就无法完成.
static QUITTING_FOR_UPDATE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn wire_close_to_tray(window: &AppWindow, handle: &crate::core::AppSupervisorHandle) {
    let weak = window.as_weak();
    let commands = handle.commands();
    window.window().on_close_requested(move || {
        guard_callback_with("close_requested", CloseRequestResponse::HideWindow, || {
            let Some(window) = weak.upgrade() else {
                return CloseRequestResponse::HideWindow;
            };
            save_window_state(&window, &commands);
            if !QUITTING_FOR_UPDATE.load(std::sync::atomic::Ordering::Acquire)
                && window.get_close_to_tray()
            {
                macos_dock::set_follow_window(window.get_hide_dock_when_hidden());
                macos_dock::note_hidden();
                let _ = window.hide();
                macos_dock::set_dock_visible(false);
                CloseRequestResponse::KeepWindowShown
            } else {
                send_command(&commands, AppCommand::Shutdown);
                let _ = slint::quit_event_loop();
                CloseRequestResponse::HideWindow
            }
        })
    });
}

fn spawn_listen_address_presenter(
    runtime: &tokio::runtime::Runtime,
    window: &AppWindow,
    mut snapshots: tokio::sync::watch::Receiver<AppSnapshot>,
) {
    let window = window.as_weak();
    runtime.spawn(async move {
        let mut address = None;
        let mut displayed = Vec::new();
        loop {
            // 切换网络时通配监听器不会重建, 仅在监听期间刷新网卡地址.
            tokio::select! {
                next = snapshots.wait_for(|snapshot| snapshot.listen_addr != address) => {
                    let Ok(snapshot) = next else { break };
                    address = snapshot.listen_addr;
                }
                _ = tokio::time::sleep(Duration::from_secs(5)), if address.is_some() => {}
            }
            let addresses = address.map(listen_addresses).unwrap_or_default();
            if addresses == displayed {
                continue;
            }
            displayed.clone_from(&addresses);
            if window
                .upgrade_in_event_loop(move |window| {
                    let rows = addresses
                        .iter()
                        .map(|address| address.to_string().into())
                        .collect::<Vec<_>>();
                    window.set_listen_addresses(ModelRc::new(VecModel::from(rows)));
                })
                .is_err()
            {
                break;
            }
        }
    });
}

fn listen_addresses(address: SocketAddr) -> Vec<SocketAddr> {
    if address.is_ipv4() && address.ip().is_unspecified() {
        match crate::discovery::local_ipv4_addresses() {
            Ok(ips) if !ips.is_empty() => {
                return ips
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip.into(), address.port()))
                    .collect();
            }
            Err(error) => tracing::debug!(%error, "无法获取本机 IPv4 地址, 显示监听器绑定地址"),
            _ => {}
        }
    }
    vec![address]
}

fn spawn_snapshot_presenter(
    runtime: &tokio::runtime::Runtime,
    window: &AppWindow,
    mut snapshots: tokio::sync::watch::Receiver<AppSnapshot>,
    current_interaction: Arc<Mutex<Option<Uuid>>>,
    tray_state: tray::TrayStateSink,
) {
    let window = window.as_weak();
    runtime.spawn(async move {
        let mut previous_runtime = snapshots.borrow().desired.clone();
        let mut previous_settings = snapshots.borrow().settings.clone();
        let mut previous_interaction = snapshots
            .borrow()
            .interaction
            .as_ref()
            .map(|interaction| interaction.request.request_id());
        loop {
            if snapshots.changed().await.is_err() {
                break;
            }
            let snapshot = snapshots.borrow().clone();
            tray_state.apply_snapshot(&snapshot);
            let settings_changed =
                runtime_form_fields_changed(&previous_runtime, &snapshot.desired)
                    || snapshot.settings != previous_settings;
            previous_runtime = snapshot.desired.clone();
            previous_settings = snapshot.settings.clone();
            let interaction_id = snapshot
                .interaction
                .as_ref()
                .map(|interaction| interaction.request.request_id());
            let new_interaction =
                interaction_id.is_some() && interaction_id != previous_interaction;
            previous_interaction = interaction_id;
            let interaction = Arc::clone(&current_interaction);
            let window_weak = window.clone();
            if slint::invoke_from_event_loop(move || {
                guard_callback("apply_snapshot", || {
                    let Some(window) = window_weak.upgrade() else {
                        return;
                    };
                    apply_snapshot(&window, &snapshot, Some(&interaction));
                    if new_interaction
                        && !window.window().is_visible()
                        && let Some(interaction) = snapshot.interaction.as_ref()
                    {
                        let (title, body) = interaction_notification_text(&interaction.request);
                        let window = window.as_weak();
                        crate::system_notification::notify_interaction(
                            snapshot.settings.notifications_enabled,
                            title,
                            body,
                            move || {
                                let window = window.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    guard_callback("notification_show", || {
                                        if let Some(window) = window.upgrade()
                                            && let Err(error) = show_main_window(&window)
                                        {
                                            tracing::warn!(error = %error, "无法从通知打开主窗口");
                                        }
                                    })
                                });
                            },
                        );
                    }
                    if settings_changed {
                        apply_settings_to_window(&window, &snapshot.desired, &snapshot.settings);
                    }
                })
            })
            .is_err()
            {
                break;
            }
        }
    });
}

fn interaction_notification_text(request: &InteractionRequest) -> (String, String) {
    match request {
        InteractionRequest::ShowHostPin {
            remote_label,
            bootstrap_short,
            ..
        } => (
            "Synly 等待配对".to_string(),
            format!("{remote_label} 正在配对, bootstrap {bootstrap_short}"),
        ),
        InteractionRequest::EnterPin {
            bootstrap_short, ..
        } => (
            "Synly 需要输入 PIN".to_string(),
            format!("请核对 bootstrap {bootstrap_short} 并输入 PIN"),
        ),
        InteractionRequest::AcceptPeer {
            display_name,
            device_id,
            ..
        } => (
            "Synly 需要确认同步请求".to_string(),
            format!("{display_name} ({device_id}) 请求建立同步"),
        ),
        InteractionRequest::ConfirmTrust {
            display_name,
            device_id,
            ..
        } => (
            "Synly 需要确认信任".to_string(),
            format!("确认是否信任 {display_name} ({device_id})"),
        ),
        InteractionRequest::Clear { .. } => (String::new(), String::new()),
    }
}

fn apply_snapshot(
    window: &AppWindow,
    snapshot: &AppSnapshot,
    current_interaction: Option<&Arc<Mutex<Option<Uuid>>>>,
) {
    let active = snapshot.applied.is_some();
    let peer_label = snapshot
        .sessions
        .iter()
        .find(|session| session.active)
        .or_else(|| snapshot.sessions.first())
        .map(|peer| peer.display_name.as_str())
        .unwrap_or("未连接");
    window.set_lifecycle_text(snapshot.lifecycle.label().into());
    window.set_session_active(active);
    window.set_current_peer(peer_label.into());
    window.set_input_elevation_ready(snapshot.input_elevation_ready);
    window.set_input_service_installed(snapshot.input_service_installed);
    window.set_clipboard_mode_index(clipboard_mode_index(snapshot.desired.clipboard_mode));
    window.set_audio_mode_index(audio_mode_index(snapshot.desired.audio_mode));
    window.set_audio_layout_index(audio_layout_index(snapshot.desired.audio_layout));
    window.set_input_mode_index(input_mode_index(snapshot.desired.input.mode));
    let relay = snapshot.settings.relay.as_ref().filter(|relay| relay.enabled);
    window.set_relay_configured(relay.is_some());
    window.set_relay_active(active && relay.is_some_and(|r| r.active_for(snapshot.desired.connection)));
    window.set_relay_discovery_error(snapshot.relay_discovery_error.as_deref().unwrap_or_default().into());
    let summary = |runtime: &RuntimeConfig| match relay.filter(|r| r.active_for(runtime.connection)) {
        Some(_) => {
            let role = if runtime.connection == Some(ConnectionPreference::Join) { "客户端" } else { "主机" };
            format!("中转{role}, 剪贴板 {}", runtime.clipboard_mode.label())
        }
        None => runtime_capability_summary(runtime),
    };
    window.set_desired_summary(summary(&snapshot.desired).into());
    window.set_applied_summary(
        snapshot
            .applied
            .as_ref()
            .map(summary)
            .unwrap_or_else(|| "未建立会话".to_string())
            .into(),
    );
    window.set_pending_summary(
        snapshot
            .pending
            .as_ref()
            .map(summary)
            .unwrap_or_else(|| "无".to_string())
            .into(),
    );
    window.set_remote_summary(
        snapshot
            .remote_capabilities
            .map(capability_summary)
            .unwrap_or_else(|| "未协商".to_string())
            .into(),
    );
    window.set_epoch_summary(
        snapshot
            .capability_epoch
            .map(|epoch| {
                format!(
                    "host {}, client {}",
                    epoch.host_generation, epoch.client_generation
                )
            })
            .unwrap_or_else(|| "未建立".to_string())
            .into(),
    );
    window.set_status_detail(
        snapshot
            .last_error
            .as_deref()
            .unwrap_or(if !snapshot.capabilities_acknowledged {
                "能力变更等待对侧确认"
            } else if snapshot.pending.is_some() {
                "设置等待应用"
            } else {
                "运行配置已同步"
            })
            .into(),
    );
    let mut peers = snapshot
        .discovered_peers
        .iter()
        .map(|peer| PeerRow {
            device_id: peer.device_id.clone().into(),
            title: peer.display_name.clone().into(),
            subtitle: format!(
                "{} | 协议 {} | 剪贴板 {} | 音频 {} | 输入 {} | {}",
                peer.source,
                peer.protocol_version,
                peer.clipboard_mode,
                peer.audio_mode,
                peer.input_mode,
                peer.addresses.join(", ")
            )
            .into(),
            compatible: peer.compatible,
            trusted: peer.trusted,
        })
        .collect::<Vec<_>>();
    peers.extend(snapshot.relay_hosts.iter().map(|host| PeerRow {
        device_id: format!("relay:{}", host.device_id).into(),
        title: host.device_name.clone().into(),
        subtitle: format!("中转 | 协议 {} | {}", host.protocol_version, host.device_id).into(),
        compatible: host.protocol_version == crate::protocol::PROTOCOL_VERSION,
        trusted: snapshot.trusted_devices.iter().any(|peer| peer.device_id == host.device_id),
    }));
    window.set_peers(ModelRc::new(VecModel::from(peers)));
    let sessions = snapshot
        .sessions
        .iter()
        .map(|session| SessionRow {
            device_id: session.device_id.to_string().into(),
            title: session.display_name.clone().into(),
            active: session.active,
            subtitle: format!(
                "{} | {} | {}",
                if session.active {
                    "活跃会话"
                } else {
                    "仅剪贴板"
                },
                session
                    .remote_capabilities
                    .map(capability_summary)
                    .unwrap_or_else(|| "未协商".to_string()),
                session.transport.as_ref().map(transport_summary).unwrap_or_else(|| "路径状态未建立".to_string())
            )
            .into(),
        })
        .collect::<Vec<_>>();
    window.set_sessions(ModelRc::new(VecModel::from(sessions)));
    let trusted = snapshot
        .trusted_devices
        .iter()
        .map(|device| TrustedRow {
            device_id: device.device_id.to_string().into(),
            title: device.device_name.clone().into(),
            subtitle: format!(
                "{} | 成功会话 {}",
                device.device_id, device.successful_sessions
            )
            .into(),
        })
        .collect::<Vec<_>>();
    window.set_trusted_devices(ModelRc::new(VecModel::from(trusted)));
    apply_interaction(window, snapshot, current_interaction);
}

fn spawn_log_presenter(runtime: &tokio::runtime::Runtime, window: &AppWindow) {
    let window = window.as_weak();
    let previous_viewport_y = Arc::new(Mutex::new(None::<f32>));
    runtime.spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(500));
        loop {
            ticker.tick().await;
            let logs = crate::tracing_utils::recent_logs();
            let window = window.clone();
            let previous_viewport_y = Arc::clone(&previous_viewport_y);
            if slint::invoke_from_event_loop(move || {
                guard_callback("log_presenter", || {
                    let Some(window) = window.upgrade() else {
                        return;
                    };
                    let mut auto_scroll = window.get_log_auto_scroll();
                    let visible_height = window.get_log_visible_height();
                    let viewport_height = window.get_log_viewport_height();
                    let viewport_y = window.get_log_viewport_y();
                    let max_scroll = (viewport_height - visible_height).max(0.0);
                    let at_bottom = visible_height > 0.0
                        && (max_scroll <= 0.0 || -viewport_y >= max_scroll - 1.0);
                    if let Ok(mut previous) = previous_viewport_y.lock() {
                        if visible_height > 0.0 {
                            let user_scrolled_up = match *previous {
                                Some(previous_y) => viewport_y > previous_y + 1.0,
                                None => false,
                            };
                            auto_scroll =
                                next_log_auto_scroll(auto_scroll, at_bottom, user_scrolled_up);
                        }
                        *previous = Some(viewport_y);
                    }
                    window.set_log_auto_scroll(auto_scroll);
                    window.set_log_text(logs.into());
                    if auto_scroll && visible_height > 0.0 {
                        window.set_log_viewport_y(-max_scroll);
                    }
                })
            })
            .is_err()
            {
                break;
            }
        }
    });
}

fn next_log_auto_scroll(auto_scroll: bool, at_bottom: bool, user_scrolled_up: bool) -> bool {
    if user_scrolled_up {
        false
    } else if at_bottom {
        true
    } else {
        auto_scroll
    }
}

fn apply_interaction(
    window: &AppWindow,
    snapshot: &AppSnapshot,
    current_interaction: Option<&Arc<Mutex<Option<Uuid>>>>,
) {
    let Some(interaction) = snapshot.interaction.as_ref() else {
        window.set_interaction_visible(false);
        if let Some(current) = current_interaction
            && let Ok(mut current) = current.lock()
        {
            *current = None;
        }
        return;
    };
    let request = &interaction.request;
    if let Some(current) = current_interaction
        && let Ok(mut current) = current.lock()
    {
        *current = Some(request.request_id());
    }
    window.set_interaction_visible(true);
    window.set_entered_pin("".into());
    match request {
        InteractionRequest::ShowHostPin {
            remote_label,
            bootstrap_short,
            bootstrap_randomart,
            session_short,
            session_randomart,
            pin,
            ..
        } => {
            window.set_interaction_kind(0);
            window.set_interaction_title("等待对侧输入 PIN".into());
            window.set_interaction_detail(
                format!(
                    "对侧: {remote_label}\nBootstrap: {bootstrap_short}\n会话: {session_short}"
                )
                .into(),
            );
            window.set_interaction_art(
                format!("{bootstrap_randomart}\n\n{session_randomart}").into(),
            );
            window.set_interaction_pin(pin.clone().into());
        }
        InteractionRequest::EnterPin {
            bootstrap_short,
            bootstrap_randomart,
            session_short,
            session_randomart,
            ..
        } => {
            window.set_interaction_kind(1);
            window.set_interaction_title("核对指纹并输入 PIN".into());
            window.set_interaction_detail(
                format!("Bootstrap: {bootstrap_short}\n会话: {session_short}").into(),
            );
            window.set_interaction_art(
                format!("{bootstrap_randomart}\n\n{session_randomart}").into(),
            );
            window.set_interaction_pin("".into());
        }
        InteractionRequest::AcceptPeer {
            display_name,
            device_id,
            summary,
            default_trust,
            ..
        } => {
            window.set_interaction_kind(2);
            window.set_interaction_title("接受同步请求".into());
            window.set_interaction_detail(
                format!("{display_name} ({device_id})\n{}", summary.join("\n")).into(),
            );
            window.set_interaction_art("".into());
            window.set_interaction_pin("".into());
            window.set_interaction_trust(*default_trust);
        }
        InteractionRequest::ConfirmTrust {
            display_name,
            device_id,
            ..
        } => {
            window.set_interaction_kind(3);
            window.set_interaction_title("确认长期信任".into());
            window.set_interaction_detail(format!("信任 {display_name} ({device_id})").into());
            window.set_interaction_art("".into());
            window.set_interaction_pin("".into());
        }
        InteractionRequest::Clear { .. } => window.set_interaction_visible(false),
    }
}

fn apply_settings_to_window(window: &AppWindow, runtime: &RuntimeConfig, settings: &AppSettings) {
    window.set_settings_error_text("".into());
    window.set_connection_index(match runtime.connection {
        Some(ConnectionPreference::Join) => 1,
        _ => 0,
    });
    window.set_instance_name(runtime.instance_name.clone().into());
    let target = runtime.peer_query.trim();
    window.set_peer_query(if target == "relay:" { "" } else { target }.into());
    window.set_port_text(
        runtime
            .port
            .map(|port| port.to_string())
            .unwrap_or_default()
            .into(),
    );
    window.set_clipboard_mode_index(clipboard_mode_index(runtime.clipboard_mode));
    window.set_audio_mode_index(audio_mode_index(runtime.audio_mode));
    window.set_audio_layout_index(audio_layout_index(runtime.audio_layout));
    window.set_input_mode_index(input_mode_index(runtime.input.mode));
    window.set_input_edge_index(input_edge_index(runtime.input.edge));
    window.set_input_hotkey(runtime.input.hotkey.clone().into());
    window.set_block_switch_on_press(runtime.input.block_switch_on_press);
    window.set_filter_app_events(runtime.input.filter_app_events);
    window.set_keep_awake(runtime.input.keep_awake);
    window.set_reverse_mouse_wheel(runtime.input.reverse_mouse_wheel);
    window.set_reverse_trackpad(runtime.input.reverse_trackpad);
    let local_platform = InputPlatform::current();
    window.set_native_scroll_macos_to_windows(runtime.input.native_scroll_macos_to_windows);
    window.set_native_scroll_macos_to_windows_enabled(local_platform == InputPlatform::Macos);
    window.set_native_scroll_windows_to_macos(runtime.input.native_scroll_windows_to_macos);
    window.set_native_scroll_windows_to_macos_enabled(local_platform == InputPlatform::Windows);
    window.set_cursor_mode_index(cursor_mode_index(runtime.input.cursor_mode));
    window.set_accept_untrusted(runtime.accept);
    window.set_trust_device(runtime.trust_device);
    window.set_trusted_only(runtime.trusted_only);
    window.set_device_name(settings.device_name.clone().into());
    window
        .set_clipboard_max_file_text(format_human_bytes(settings.clipboard.max_file_bytes).into());
    window.set_clipboard_max_cache_text(
        settings
            .clipboard
            .max_cache_bytes
            .map(format_human_bytes)
            .unwrap_or_default()
            .into(),
    );
    window.set_clipboard_cache_dir(
        settings
            .clipboard
            .cache_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
            .into(),
    );
    window.set_transfer_meta_text(format_human_bytes(settings.transfer.max_meta_bytes).into());
    window
        .set_transfer_frame_text(format_human_bytes(settings.transfer.max_frame_data_bytes).into());
    window.set_transfer_clipboard_text(
        format_human_bytes(settings.transfer.max_clipboard_bytes).into(),
    );
    window.set_mdns_enabled(settings.discovery.mdns_enabled);
    let relay = settings.relay.as_ref();
    window.set_relay_enabled(relay.is_some_and(|relay| relay.enabled));
    window.set_relay_server_url(relay.map_or("", |relay| relay.endpoint.server_url.as_str()).into());
    window.set_relay_bearer_token(relay.map_or("", |relay| relay.endpoint.bearer_token.as_str()).into());
    window.set_lnd_enabled(settings.discovery.lnd.is_some());
    window.set_lnd_server_url(
        settings
            .discovery
            .lnd
            .as_ref()
            .map(|config| config.server_url.clone())
            .unwrap_or_default()
            .into(),
    );
    window.set_lnd_bearer_token(
        settings
            .discovery
            .lnd
            .as_ref()
            .map(|config| config.bearer_token.clone())
            .unwrap_or_default()
            .into(),
    );
    window.set_lnd_discovery_domain(
        settings
            .discovery
            .lnd
            .as_ref()
            .and_then(|config| config.discovery_domain.clone())
            .unwrap_or_default()
            .into(),
    );
    window.set_notifications_enabled(settings.notifications_enabled);
    window.set_start_hidden(settings.ui.start_hidden);
    window.set_close_to_tray(settings.ui.close_to_tray);
    window.set_hide_dock_when_hidden(settings.ui.hide_dock_when_hidden);
    window.set_launch_at_login(settings.ui.launch_at_login);
    window.set_resume_last_session(settings.ui.resume_last_session);
    window.set_log_level_index(log_level_index(settings.ui.log_level));
}

fn settings_from_window(
    window: &AppWindow,
    current_input: &crate::config::InputConfig,
) -> Result<(RuntimeConfig, AppSettings, Option<String>)> {
    let port_text = window.get_port_text().trim().to_string();
    let port = if port_text.is_empty() {
        None
    } else {
        Some(port_text.parse().context("监听端口不是有效数字")?)
    };
    let runtime = RuntimeConfig {
        connection: Some(if window.get_connection_index() == 1 {
            ConnectionPreference::Join
        } else {
            ConnectionPreference::Host
        }),
        instance_name: window.get_instance_name().trim().to_string(),
        peer_query: window.get_peer_query().trim().to_string(),
        port,
        clipboard_mode: clipboard_mode_from_index(window.get_clipboard_mode_index()),
        audio_mode: audio_mode_from_index(window.get_audio_mode_index()),
        audio_layout: audio_layout_from_index(window.get_audio_layout_index()),
        input: crate::config::InputConfig {
            mode: input_mode_from_index(window.get_input_mode_index()),
            edge: input_edge_from_index(window.get_input_edge_index()),
            hotkey: window.get_input_hotkey().trim().to_string(),
            elevate_on_start: current_input.elevate_on_start,
            reverse_mouse_wheel: window.get_reverse_mouse_wheel(),
            reverse_trackpad: window.get_reverse_trackpad(),
            native_scroll_macos_to_windows: window.get_native_scroll_macos_to_windows(),
            native_scroll_windows_to_macos: window.get_native_scroll_windows_to_macos(),
            block_switch_on_press: window.get_block_switch_on_press(),
            filter_app_events: window.get_filter_app_events(),
            keep_awake: window.get_keep_awake(),
            key_mapping: current_input.key_mapping.clone(),
            cursor_mode: cursor_mode_from_index(window.get_cursor_mode_index()),
        },
        accept: window.get_accept_untrusted(),
        trust_device: window.get_trust_device(),
        trusted_only: window.get_trusted_only(),
    };
    let device_name = window.get_device_name().trim().to_string();
    if device_name.is_empty() {
        anyhow::bail!("设备名不能为空");
    }
    let clipboard = ClipboardConfig {
        max_file_bytes: parse_required_u64(
            window.get_clipboard_max_file_text().as_str(),
            "剪贴板单文件限制",
        )?,
        max_cache_bytes: parse_optional_u64(
            window.get_clipboard_max_cache_text().as_str(),
            "剪贴板缓存限制",
        )?,
        cache_dir: optional_path(window.get_clipboard_cache_dir().as_str()),
    };
    let transfer = TransferConfig {
        max_meta_bytes: parse_required_u64(
            window.get_transfer_meta_text().as_str(),
            "元数据帧限制",
        )?,
        max_frame_data_bytes: parse_required_u64(
            window.get_transfer_frame_text().as_str(),
            "传输帧限制",
        )?,
        max_clipboard_bytes: parse_required_u64(
            window.get_transfer_clipboard_text().as_str(),
            "剪贴板帧限制",
        )?,
    };
    let enabled = window.get_relay_enabled();
    let endpoint = RelayConfig {
        server_url: window.get_relay_server_url().trim().to_string(),
        bearer_token: window.get_relay_bearer_token().trim().to_string(),
    };
    if enabled {
        if endpoint.server_url.is_empty() { anyhow::bail!("请填写中转服务器地址"); }
        if endpoint.bearer_token.is_empty() { anyhow::bail!("请填写中转服务器的 Bearer Token"); }
        endpoint.validate()?;
    }
    let relay = (enabled || !endpoint.server_url.is_empty() || !endpoint.bearer_token.is_empty())
        .then_some(RelaySettings { enabled, host_via_relay: false, selected_host: None, endpoint });
    let lnd = if window.get_lnd_enabled() {
        let server_url = window.get_lnd_server_url().trim().to_string();
        if server_url.is_empty() {
            anyhow::bail!("启用 LND 时必须填写服务 URL");
        }
        Some(LndDiscoveryConfig {
            server_url,
            bearer_token: window.get_lnd_bearer_token().trim().to_string(),
            discovery_domain: optional_text(window.get_lnd_discovery_domain().as_str()),
        })
    } else {
        None
    };
    let discovery = DiscoveryConfig {
        mdns_enabled: window.get_mdns_enabled(),
        lnd,
    };
    let ui = UiConfig {
        start_hidden: window.get_start_hidden(),
        close_to_tray: window.get_close_to_tray(),
        launch_at_login: window.get_launch_at_login(),
        hide_dock_when_hidden: window.get_hide_dock_when_hidden(),
        resume_last_session: window.get_resume_last_session(),
        log_level: log_level_from_index(window.get_log_level_index()),
    };
    let settings = AppSettings {
        device_name,
        relay,
        clipboard,
        transfer,
        discovery,
        ui,
        notifications_enabled: window.get_notifications_enabled(),
    };
    let session_pin = optional_text(window.get_fixed_pin().as_str())
        .map(|pin| normalize_pin(&pin))
        .transpose()?;
    Ok((runtime, settings, session_pin))
}

fn save_window_state(window: &AppWindow, commands: &tokio::sync::mpsc::Sender<AppCommand>) {
    let (width, height) = logical_window_size(window);
    send_command(commands, AppCommand::SaveWindowState { width, height });
}

fn restored_window_size(gui_state: &GuiState) -> LogicalSize {
    if !gui_state.first_run_completed {
        return LogicalSize::new(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT);
    }

    normalized_restored_window_size(
        gui_state.window_width as f32,
        gui_state.window_height as f32,
    )
}

fn normalized_restored_window_size(width: f32, height: f32) -> LogicalSize {
    clamped_window_size(width, height)
}

fn logical_window_size(window: &AppWindow) -> (u32, u32) {
    let logical = window
        .window()
        .size()
        .to_logical(window.window().scale_factor());
    let size = clamped_window_size(logical.width, logical.height);
    (size.width.round() as u32, size.height.round() as u32)
}

fn clamped_window_size(width: f32, height: f32) -> LogicalSize {
    LogicalSize::new(
        width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH),
        height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT),
    )
}

fn parse_required_u64(value: &str, label: &str) -> Result<u64> {
    let value = value.trim();
    let parsed = parse_human_bytes(value).with_context(|| format!("{label}格式无效"))?;
    if parsed == 0 {
        anyhow::bail!("{label}必须大于 0");
    }
    Ok(parsed)
}

fn parse_optional_u64(value: &str, label: &str) -> Result<Option<u64>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    parse_required_u64(value, label).map(Some)
}

fn optional_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn optional_path(value: &str) -> Option<PathBuf> {
    optional_text(value).map(PathBuf::from)
}

fn runtime_form_fields_changed(previous: &RuntimeConfig, next: &RuntimeConfig) -> bool {
    let mut previous = previous.clone();
    previous.clipboard_mode = next.clipboard_mode;
    previous.audio_mode = next.audio_mode;
    previous.input.mode = next.input.mode;
    previous.input.cursor_mode = next.input.cursor_mode;
    &previous != next
}

fn runtime_capability_summary(runtime: &RuntimeConfig) -> String {
    let connection = match runtime.connection {
        Some(ConnectionPreference::Host) => "监听",
        Some(ConnectionPreference::Join) => "连接",
        None => "未选择角色",
    };
    format!(
        "{}, 剪贴板 {}, 音频 {}, 输入 {}",
        connection,
        runtime.clipboard_mode.label(),
        runtime.audio_mode.label(),
        runtime.input.mode.label()
    )
}

fn capability_summary(capabilities: crate::protocol::RuntimeCapabilities) -> String {
    format!(
        "剪贴板 {}, 音频 {}, 输入 {}",
        capabilities.clipboard_mode.label(),
        capabilities.audio_mode.label(),
        capabilities.input_mode.label()
    )
}

fn send_command(commands: &tokio::sync::mpsc::Sender<AppCommand>, command: AppCommand) {
    if let Err(error) = commands.try_send(command) {
        tracing::warn!(error = %error, "GUI 命令队列已满或关闭");
    }
}

fn clipboard_mode_index(mode: ClipboardMode) -> i32 {
    match mode {
        ClipboardMode::Off => 0,
        ClipboardMode::Send => 1,
        ClipboardMode::Receive => 2,
        ClipboardMode::Both => 3,
    }
}

fn clipboard_mode_from_index(index: i32) -> ClipboardMode {
    match index {
        1 => ClipboardMode::Send,
        2 => ClipboardMode::Receive,
        3 => ClipboardMode::Both,
        _ => ClipboardMode::Off,
    }
}

fn audio_layout_index(layout: crate::audio::AudioLayout) -> i32 {
    match layout {
        crate::audio::AudioLayout::Stereo => 0,
        crate::audio::AudioLayout::Surround51 => 1,
        crate::audio::AudioLayout::Surround71 => 2,
    }
}

fn audio_layout_from_index(index: i32) -> crate::audio::AudioLayout {
    match index {
        1 => crate::audio::AudioLayout::Surround51,
        2 => crate::audio::AudioLayout::Surround71,
        _ => crate::audio::AudioLayout::Stereo,
    }
}

fn audio_mode_index(mode: AudioMode) -> i32 {
    match mode {
        AudioMode::Off => 0,
        AudioMode::Send => 1,
        AudioMode::Receive => 2,
    }
}

fn audio_mode_from_index(index: i32) -> AudioMode {
    match index {
        1 => AudioMode::Send,
        2 => AudioMode::Receive,
        _ => AudioMode::Off,
    }
}

fn transport_summary(status: &crate::runtime_control::TransportStatus) -> String {
    let input = if status.failed { "失败暂停" } else if status.switching { "协商中" } else if status.input_running { "已连接" } else { "关闭或等待协商" };
    let clipboard = if !status.clipboard_enabled { "关闭" } else if status.clipboard_connected { "已连接" } else { "连接中" };
    if status.relayed {
        return format!("跨网中转 / 剪贴板 {clipboard} / 不转发输入和音频");
    }
    let audio = if status.audio_failed { "失败暂停" } else if status.audio_unavailable { "等待已绑定局域网" } else if status.audio_waiting { "等待 UDP 接收端口" } else if status.audio_running { "局域网 UDP" } else { "关闭或等待协商" };
    // 需要人工确认时把热键直接写出来, 否则用户只看到"输入暂停"而不知道该按什么.
    let reconfirm = if status.requires_manual_activation { format!(" [输入已重建, 按 {} 确认后可再次移至边缘]", status.input_hotkey) } else { String::new() };
    format!("局域网 / 输入 {input}{reconfirm} / 剪贴板 {clipboard} / 音频 {audio}")
}

fn input_mode_index(mode: InputMode) -> i32 {
    match mode {
        InputMode::Off => 0,
        InputMode::Send => 1,
        InputMode::Receive => 2,
    }
}

fn input_mode_from_index(index: i32) -> InputMode {
    match index {
        1 => InputMode::Send,
        2 => InputMode::Receive,
        _ => InputMode::Off,
    }
}

fn cursor_mode_index(cursor_mode: CursorMode) -> i32 {
    match cursor_mode {
        CursorMode::Desktop => 0,
        CursorMode::Auto => 1,
        CursorMode::Game => 2,
    }
}

fn cursor_mode_from_index(index: i32) -> CursorMode {
    match index {
        1 => CursorMode::Auto,
        2 => CursorMode::Game,
        _ => CursorMode::Desktop,
    }
}

fn input_edge_index(edge: ScreenEdge) -> i32 {
    match edge {
        ScreenEdge::Left => 0,
        ScreenEdge::Right => 1,
        ScreenEdge::Top => 2,
        ScreenEdge::Bottom => 3,
    }
}

fn input_edge_from_index(index: i32) -> ScreenEdge {
    match index {
        0 => ScreenEdge::Left,
        2 => ScreenEdge::Top,
        3 => ScreenEdge::Bottom,
        _ => ScreenEdge::Right,
    }
}

fn log_level_index(level: LogLevel) -> i32 {
    match level {
        LogLevel::Error => 0,
        LogLevel::Warn => 1,
        LogLevel::Info => 2,
        LogLevel::Debug => 3,
        LogLevel::Trace => 4,
    }
}

fn log_level_from_index(index: i32) -> LogLevel {
    match index {
        0 => LogLevel::Error,
        1 => LogLevel::Warn,
        3 => LogLevel::Debug,
        4 => LogLevel::Trace,
        _ => LogLevel::Info,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        interaction_notification_text, next_log_auto_scroll, normalized_restored_window_size,
    };
    use crate::runtime_control::InteractionRequest;
    use uuid::Uuid;

    #[test]
    fn relay_form_preserves_direct_target_and_validates_enabled_settings() {
        use super::*;
        use slint::platform::{Platform, WindowAdapter, software_renderer::MinimalSoftwareWindow};
        struct TestPlatform;
        impl Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<std::rc::Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(Default::default()))
            }
        }
        slint::platform::set_platform(Box::new(TestPlatform)).unwrap();
        let window = AppWindow::new().unwrap();
        let runtime = RuntimeConfig {
            connection: Some(ConnectionPreference::Join),
            peer_query: "desk".into(),
            ..Default::default()
        };
        let settings = AppSettings {
            device_name: "test".into(), relay: None, clipboard: Default::default(),
            transfer: Default::default(), discovery: Default::default(), ui: Default::default(),
            notifications_enabled: false,
        };
        apply_settings_to_window(&window, &runtime, &settings);
        window.set_relay_enabled(true);
        window.set_relay_server_url("https://example.com/path1/path2/synly".into());
        assert!(settings_from_window(&window, &runtime.input).is_err());
        window.set_relay_bearer_token("test-only-bearer-token".into());
        let (saved, settings, _) = settings_from_window(&window, &runtime.input).unwrap();
        assert_eq!(saved.peer_query, runtime.peer_query);
        assert!(settings.relay.as_ref().unwrap().enabled);
        apply_settings_to_window(&window, &saved, &settings);
        window.set_relay_enabled(false);
        let (direct, disabled, _) = settings_from_window(&window, &saved.input).unwrap();
        assert_eq!(direct.peer_query, runtime.peer_query);
        let relay = disabled.relay.unwrap();
        assert!(!relay.enabled);
        assert_eq!(relay.endpoint, settings.relay.unwrap().endpoint);
    }

    #[test]
    fn hidden_pairing_notification_does_not_expose_pin() {
        let request = InteractionRequest::ShowHostPin {
            request_id: Uuid::nil(),
            remote_label: "peer".to_string(),
            bootstrap_short: "ABCD".to_string(),
            bootstrap_randomart: String::new(),
            session_short: "EFGH".to_string(),
            session_randomart: String::new(),
            pin: "123456".to_string(),
            fixed_pin: true,
        };

        let (title, body) = interaction_notification_text(&request);

        assert!(!title.contains("123456"));
        assert!(!body.contains("123456"));
        assert!(body.contains("ABCD"));
    }

    #[test]
    fn log_auto_scroll_stops_on_up_and_resumes_at_bottom() {
        assert!(!next_log_auto_scroll(true, false, true));
        assert!(!next_log_auto_scroll(false, false, false));
        assert!(next_log_auto_scroll(false, true, false));
        assert!(next_log_auto_scroll(true, false, false));
    }

    #[test]
    fn oversized_logical_window_size_is_clamped() {
        let size = normalized_restored_window_size(2880.0, 1568.0);

        assert_eq!(size.width, 1180.0);
        assert_eq!(size.height, 760.0);
    }

    #[test]
    fn logical_window_size_is_preserved_inside_supported_bounds() {
        let size = normalized_restored_window_size(980.0, 640.0);

        assert_eq!(size.width, 980.0);
        assert_eq!(size.height, 640.0);
    }
}
