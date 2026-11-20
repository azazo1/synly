use super::model::{
    AppCommand, AppLifecycle, AppSettings, AppSnapshot, DiscoveredPeerView, PendingInteraction,
    SessionView,
};
use crate::config::{RuntimeConfig, SynlyConfig};
use crate::discovery::{self, DiscoveredPeer};
use crate::protocol::{PROTOCOL_VERSION, RuntimeCapabilities};
use crate::runtime_control::{
    InteractionEnvelope, InteractionRequest, RuntimeCommand, RuntimeControl, RuntimeControlHandle,
    RuntimeEvent, RuntimeLifecycle, RuntimeTuning,
};
use crate::runtime_options::{RuntimeOptions, runtime_options_from_config};
use crate::settings::ConnectionPreference;
use anyhow::Result;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

const COMMAND_CAPACITY: usize = 64;
const SESSION_STOP_TIMEOUT: Duration = Duration::from_secs(5);

pub struct AppSupervisorHandle {
    commands: mpsc::Sender<AppCommand>,
    snapshots: watch::Receiver<AppSnapshot>,
}

impl Clone for AppSupervisorHandle {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            snapshots: self.snapshots.clone(),
        }
    }
}

impl AppSupervisorHandle {
    pub fn commands(&self) -> mpsc::Sender<AppCommand> {
        self.commands.clone()
    }

    pub fn snapshots(&self) -> watch::Receiver<AppSnapshot> {
        self.snapshots.clone()
    }
}

pub struct AppSupervisor {
    config: SynlyConfig,
    snapshot: AppSnapshot,
    snapshot_tx: watch::Sender<AppSnapshot>,
    command_rx: mpsc::Receiver<AppCommand>,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
    internal_rx: mpsc::UnboundedReceiver<InternalEvent>,
    session: Option<SessionHandle>,
    session_pin: Option<String>,
    force_start: bool,
    discovery_task: Option<JoinHandle<()>>,
    bluetooth_discovery: Option<tokio_util::sync::CancellationToken>,
    bluetooth_epoch: u64,
    discovery_epoch: u64,
    input_backend_generation: u64,
    pending_responses: HashMap<Uuid, oneshot::Sender<crate::runtime_control::InteractionResponse>>,
    runtime_active_session: Option<Uuid>,
    input_permission_monitor: Option<JoinHandle<()>>,
    #[cfg(windows)]
    input_elevation_pending: bool,
    discovered_peers: Vec<DiscoveredPeer>,
}

struct SessionHandle {
    id: Uuid,
    shutdown: tokio_util::sync::CancellationToken,
    capabilities: watch::Sender<RuntimeCapabilities>,
    tuning: watch::Sender<RuntimeTuning>,
    commands: mpsc::UnboundedSender<RuntimeCommand>,
    task: JoinHandle<()>,
}

enum InternalEvent {
    BluetoothPeer { epoch: u64, peer: super::model::BluetoothPeerView },
    BluetoothFinished { epoch: u64, result: Result<String, String> },
    BluetoothSettings(Result<(), String>),
    Discovery {
        epoch: u64,
        result: Result<Vec<DiscoveredPeer>, String>,
    },
    #[cfg_attr(not(windows), allow(dead_code))]
    InputElevation(bool),
    #[cfg(windows)]
    InputElevationRequest(std::result::Result<(), String>),
    #[cfg_attr(not(windows), allow(dead_code))]
    RefreshInputServiceStatus,
    Runtime {
        session_id: Uuid,
        event: RuntimeEvent,
    },
    SessionFinished {
        session_id: Uuid,
        result: Result<(), String>,
    },
}

impl AppSupervisor {
    pub fn new(config: SynlyConfig, force_start: bool) -> (Self, AppSupervisorHandle) {
        let mut snapshot =
            AppSnapshot::idle(config.runtime.clone(), AppSettings::from_config(&config));
        snapshot.trusted_devices = config.trusted_devices.clone();
        #[cfg(windows)]
        {
            snapshot.input_service_installed = crate::windows_input_agent::service_is_installed();
        }
        let (snapshot_tx, snapshots) = watch::channel(snapshot.clone());
        let (commands, command_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        (
            Self {
                config,
                snapshot,
                snapshot_tx,
                command_rx,
                internal_tx,
                internal_rx,
                session: None,
                session_pin: None,
                force_start,
                discovery_task: None,
                discovery_epoch: 0,
                bluetooth_discovery: None, bluetooth_epoch: 0,
                input_backend_generation: 0,
                pending_responses: HashMap::new(),
                runtime_active_session: None,
                input_permission_monitor: None,
                #[cfg(windows)]
                input_elevation_pending: false,
                discovered_peers: Vec::new(),
            },
            AppSupervisorHandle {
                commands,
                snapshots,
            },
        )
    }

    pub async fn run(mut self) {
        if !self.config.gui_state.first_run_completed {
            self.config.gui_state.first_run_completed = true;
            self.save_gui_state();
            self.publish();
        }
        self.spawn_discovery_loop();
        self.spawn_input_permission_monitor();
        let should_start = self.snapshot.desired.connection.is_some()
            && (self.force_start || self.snapshot.settings.ui.resume_last_session);
        if should_start {
            self.start_session().await;
        }

        loop {
            tokio::select! {
                command = self.command_rx.recv() => {
                    let Some(command) = command else { break };
                    if self.handle_command(command).await {
                        break;
                    }
                }
                event = self.internal_rx.recv() => {
                    let Some(event) = event else { break };
                    self.handle_internal_event(event).await;
                }
            }
        }

        self.cancel_bluetooth_discovery();
        self.stop_session().await;
        if let Some(task) = self.discovery_task.take() {
            task.abort();
        }
        if let Some(task) = self.input_permission_monitor.take() {
            task.abort();
        }
        self.snapshot.lifecycle = AppLifecycle::Stopping;
        self.publish();
    }

    async fn handle_command(&mut self, command: AppCommand) -> bool {
        match command {
            AppCommand::ApplySettings {
                runtime,
                mut settings,
                session_pin,
            } => {
                settings.device_name = settings.device_name.trim().to_string();
                let mut candidate = self.config.clone();
                apply_settings_to_config(&mut candidate, &runtime, &settings);
                if let Err(error) = validate_settings(&candidate).and_then(|_| {
                    runtime_options_from_config(&candidate, session_pin.clone(), false).map(|_| ())
                }) {
                    self.set_error(error.to_string());
                    self.publish();
                    return false;
                }
                if settings.ui.launch_at_login != self.snapshot.settings.ui.launch_at_login
                    && let Err(error) = crate::autostart::apply(settings.ui.launch_at_login)
                {
                    self.set_error(format!("无法更新登录启动设置: {error:#}"));
                    self.publish();
                    return false;
                }
                if settings.ui.log_level != self.snapshot.settings.ui.log_level
                    && let Err(error) =
                        crate::tracing_utils::set_log_level(settings.ui.log_level.as_filter())
                {
                    self.set_error(format!("无法更新日志级别: {error:#}"));
                    self.publish();
                    return false;
                }
                let discovery_changed = settings.discovery != self.snapshot.settings.discovery;
                let infrastructure_changed = settings.transfer != self.snapshot.settings.transfer
                    || session_pin != self.session_pin;
                let reconnect = self.session.is_some()
                    && (requires_reconnect(&self.snapshot.desired, &runtime)
                        || infrastructure_changed);
                self.snapshot.desired = runtime.clone();
                self.snapshot.settings = *settings;
                self.config = candidate;
                self.session_pin = session_pin;
                self.save_settings();
                if discovery_changed {
                    self.spawn_discovery_loop();
                }
                if reconnect {
                    self.snapshot.pending = Some(self.snapshot.desired.clone());
                    self.snapshot.lifecycle = AppLifecycle::Reconfiguring;
                    self.publish();
                    self.stop_session().await;
                    self.start_session().await;
                } else {
                    let capability_change = self.session.is_some()
                        && capability_fields_changed(
                            self.snapshot.applied.as_ref(),
                            &self.snapshot.desired,
                        );
                    self.update_capabilities();
                    self.update_tuning();
                    if self.session.is_some() {
                        let mut applied = self.snapshot.desired.clone();
                        if capability_change && let Some(previous) = self.snapshot.applied.as_ref()
                        {
                            applied.clipboard_mode = previous.clipboard_mode;
                            applied.audio_mode = previous.audio_mode;
                            applied.input.mode = previous.input.mode;
                        }
                        if let Some(previous) = self.snapshot.applied.as_ref() {
                            applied.audio_layout = previous.audio_layout;
                        }
                        self.snapshot.applied = Some(applied);
                        self.snapshot.pending = (capability_change
                            || audio_layout_pending(
                                self.snapshot.applied.as_ref(),
                                &self.snapshot.desired,
                            ))
                        .then(|| self.snapshot.desired.clone());
                    }
                    self.publish();
                }
            }
            AppCommand::Start => self.start_session().await,
            AppCommand::StartHosting => {
                self.snapshot.desired.connection = Some(ConnectionPreference::Host);
                self.config.runtime = self.snapshot.desired.clone();
                self.save_settings();
                self.restart_session().await;
            }
            AppCommand::RefreshDiscovery => {
                tracing::info!("用户请求刷新设备发现");
                self.spawn_discovery_loop();
            }
            AppCommand::RefreshBluetooth => self.refresh_bluetooth(),
            AppCommand::CancelBluetoothDiscovery => {
                self.cancel_bluetooth_discovery(); self.snapshot.bluetooth_status = "蓝牙刷新已取消".to_owned(); self.publish();
            }
            AppCommand::OpenBluetoothSettings => {
                let internal = self.internal_tx.clone();
                tokio::task::spawn_blocking(move || { let result = super::bluetooth_discovery::open_settings().map_err(|error| error.to_string()); let _ = internal.send(InternalEvent::BluetoothSettings(result)); });
            }
            AppCommand::ConnectBluetooth(address) => {
                let peer = synly_core::bluetooth::normalize_address(&address).ok().and_then(|address| self.snapshot.bluetooth_peers.iter().find(|peer| peer.address == address && peer.connectable).cloned());
                if self.session.is_some() { self.snapshot.bluetooth_status = "请先断开当前会话, 再选择蓝牙主连接".to_owned(); self.publish(); }
                else if let Some(peer) = peer {
                    self.cancel_bluetooth_discovery();
                    self.snapshot.desired.connection = Some(ConnectionPreference::Join);
                    self.snapshot.desired.bluetooth_enabled = true;
                    self.snapshot.desired.peer_query = format!("bluetooth:{}", peer.address);
                    self.config.runtime = self.snapshot.desired.clone(); self.save_settings(); self.start_session().await;
                } else { self.snapshot.bluetooth_status = "该设备没有当前可用的 Synly 服务, 请刷新后重试".to_owned(); self.publish(); }
            }
            AppCommand::ConnectPeer(peer) => {
                self.cancel_bluetooth_discovery();
                self.snapshot.desired.connection = Some(ConnectionPreference::Join);
                self.snapshot.desired.peer_query = peer;
                self.config.runtime = self.snapshot.desired.clone();
                self.save_settings();
                self.restart_session().await;
            }
            AppCommand::SetClipboardMode(mode) => {
                self.snapshot.desired.clipboard_mode = mode;
                self.config.runtime.clipboard_mode = mode;
                self.save_settings();
                if self.session.is_some() {
                    self.snapshot.pending = Some(self.snapshot.desired.clone());
                }
                self.update_capabilities();
                self.update_tuning();
                self.publish();
            }
            AppCommand::SetAudioMode(mode) => {
                self.snapshot.desired.audio_mode = mode;
                self.config.runtime.audio_mode = mode;
                self.save_settings();
                if self.session.is_some() {
                    self.snapshot.pending = Some(self.snapshot.desired.clone());
                }
                self.update_capabilities();
                self.update_tuning();
                self.publish();
            }
            AppCommand::SetAudioLayout(layout) => {
                if self.snapshot.desired.audio_layout != layout {
                    let connected = self.session.is_some();
                    self.snapshot.desired.audio_layout = layout;
                    self.config.runtime.audio_layout = layout;
                    self.save_settings();
                    if connected {
                        // 布局属于连接建立时的协商参数, 无法在现有通道上热改,
                        // 因此变更后立刻安全重连, 让新布局当场生效.
                        tracing::info!(?layout, "音频接收布局变化, 安全重连后生效");
                        self.snapshot.pending = Some(self.snapshot.desired.clone());
                        self.snapshot.lifecycle = AppLifecycle::Reconfiguring;
                        self.publish();
                        self.stop_session().await;
                        self.start_session().await;
                    } else {
                        self.snapshot.pending = audio_layout_pending(
                            self.snapshot.applied.as_ref(),
                            &self.snapshot.desired,
                        )
                        .then(|| self.snapshot.desired.clone());
                        tracing::info!(?layout, "音频接收布局已保存, 连接时生效");
                        self.publish();
                    }
                }
            }
            AppCommand::SetInputMode(mode) => {
                self.snapshot.desired.input.mode = mode;
                self.config.runtime.input.mode = mode;
                self.save_settings();
                if self.session.is_some() {
                    self.snapshot.pending = Some(self.snapshot.desired.clone());
                }
                self.update_capabilities();
                self.update_tuning();
                self.publish();
            }
            AppCommand::Disconnect => self.stop_session().await,
            AppCommand::DisconnectPeer(device_id) => self.disconnect_peer(device_id).await,
            AppCommand::SwitchActiveSession(device_id) => {
                if let Some(session) = &self.session {
                    let _ = session
                        .commands
                        .send(RuntimeCommand::SwitchActiveSession(device_id));
                }
            }
            AppCommand::RespondInteraction {
                request_id,
                response,
            } => {
                if let Some(sender) = self.pending_responses.remove(&request_id) {
                    let _ = sender.send(response);
                }
                if self
                    .snapshot
                    .interaction
                    .as_ref()
                    .is_some_and(|pending| pending.request.request_id() == request_id)
                {
                    self.snapshot.interaction = None;
                    self.restore_lifecycle_after_interaction();
                    self.publish();
                }
            }
            AppCommand::RevokeTrust(device_id) => {
                if self.config.revoke_trusted_device(device_id) {
                    self.save_trusted_devices();
                    self.snapshot.trusted_devices = self.config.trusted_devices.clone();
                    if let Some(session) = &self.session { let _ = session.commands.send(RuntimeCommand::RevokeTrust(device_id)); }
                    let was_preferred = self.config.preferred_active == Some(device_id);
                    if was_preferred {
                        self.config.preferred_active = None;
                        self.save_settings();
                    }
                    if was_preferred && let Some(session) = &self.session {
                        let _ = session.commands.send(RuntimeCommand::ClearPreferredActive);
                    }
                    if self
                        .snapshot
                        .sessions
                        .iter()
                        .any(|session| session.device_id == device_id)
                    {
                        self.disconnect_peer(device_id).await;
                    }
                    self.publish();
                }
            }
            AppCommand::RequestInputElevation => {
                #[cfg(windows)]
                {
                    if !self.input_elevation_pending {
                        self.input_elevation_pending = true;
                        let internal = self.internal_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let result = crate::windows_input_agent::request_elevation()
                                .map_err(|error| format!("{error:#}"));
                            let _ = internal.send(InternalEvent::InputElevationRequest(result));
                        });
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    crate::input::request_accessibility();
                    self.snapshot.input_elevation_ready = crate::input::is_accessibility_trusted();
                    if self.snapshot.input_elevation_ready {
                        self.restart_input_backend_if_active();
                    }
                    self.publish();
                }
                #[cfg(not(any(target_os = "macos", windows)))]
                {
                    self.snapshot.input_elevation_ready = true;
                    self.publish();
                }
            }
            AppCommand::UninstallInputService => {
                #[cfg(windows)]
                {
                    let internal = self.internal_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        match crate::windows_input_agent::request_service_uninstall_via_uac() {
                            Ok(()) => tracing::info!("Synly 输入服务已卸载"),
                            Err(error) => {
                                tracing::warn!(error = %error, "Synly 输入服务卸载失败")
                            }
                        }
                        let _ = internal.send(InternalEvent::RefreshInputServiceStatus);
                    });
                }
                #[cfg(not(windows))]
                {}
            }
            AppCommand::RefreshInputPermission => {
                #[cfg(target_os = "macos")]
                {
                    let ready = crate::input::is_accessibility_trusted();
                    if self.snapshot.input_elevation_ready != ready {
                        self.snapshot.input_elevation_ready = ready;
                        if ready {
                            self.restart_input_backend_if_active();
                        }
                        self.publish();
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {}
            }
            AppCommand::SaveWindowState { width, height } => {
                self.config.gui_state.window_width = width;
                self.config.gui_state.window_height = height;
                self.save_gui_state();
                self.publish();
            }
            AppCommand::SaveUpdateConfig(update) => {
                self.config.update = update;
                self.save_settings();
            }
            AppCommand::Shutdown => return true,
        }
        false
    }

    async fn handle_internal_event(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::BluetoothPeer { epoch, peer } if epoch == self.bluetooth_epoch && self.snapshot.bluetooth_scanning => {
                if let Some(previous) = self.snapshot.bluetooth_peers.iter_mut().find(|previous| previous.address == peer.address) { *previous = peer; }
                else { self.snapshot.bluetooth_peers.push(peer); }
                self.publish();
            }
            InternalEvent::BluetoothFinished { epoch, result } if epoch == self.bluetooth_epoch && self.snapshot.bluetooth_scanning => {
                self.bluetooth_discovery.take(); self.snapshot.bluetooth_scanning = false;
                self.snapshot.bluetooth_status = match result { Ok(status) => status, Err(error) => { tracing::warn!(error = %error, "蓝牙设备刷新失败"); format!("蓝牙刷新失败: {error}") } }; self.publish();
            }
            InternalEvent::BluetoothPeer { .. } | InternalEvent::BluetoothFinished { .. } => {}
            InternalEvent::BluetoothSettings(result) => {
                if let Err(error) = result { self.snapshot.bluetooth_status = format!("无法打开系统蓝牙设置: {error}"); self.publish(); }
            }
            InternalEvent::Discovery {
                epoch,
                result: Ok(peers),
            } if epoch == self.discovery_epoch => {
                self.discovered_peers = peers
                    .into_iter()
                    .filter(|peer| peer.device_id != self.config.device.device_id.to_string())
                    .collect();
                self.snapshot.discovered_peers = self
                    .discovered_peers
                    .iter()
                    .map(|peer| peer_view(peer, &self.config))
                    .collect();
                self.publish();
            }
            InternalEvent::Discovery {
                epoch,
                result: Err(error),
            } if epoch == self.discovery_epoch => {
                tracing::warn!(error = %error, "设备发现刷新失败");
            }
            InternalEvent::Discovery { .. } => {}
            InternalEvent::InputElevation(ready) => {
                if self.snapshot.input_elevation_ready == ready {
                    return;
                }
                self.snapshot.input_elevation_ready = ready;
                self.restart_input_backend_if_active();
                self.publish();
            }
            #[cfg(windows)]
            InternalEvent::InputElevationRequest(result) => {
                self.input_elevation_pending = false;
                match result {
                    Ok(()) => {
                        self.snapshot.input_elevation_ready = true;
                        self.restart_input_backend_if_active();
                    }
                    Err(error) => {
                        tracing::error!(error, "Windows 输入管理员代理启动失败");
                        self.set_error(error);
                    }
                }
                self.refresh_input_service_status();
                self.publish();
            }
            InternalEvent::RefreshInputServiceStatus => {
                self.refresh_input_service_status();
                self.publish();
            }
            InternalEvent::Runtime { session_id, event } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.handle_runtime_event(event);
                }
            }
            InternalEvent::SessionFinished { session_id, result } => {
                if self
                    .session
                    .as_ref()
                    .is_none_or(|session| session.id != session_id)
                {
                    return;
                }
                self.session = None;
                self.snapshot.applied = None;
                self.snapshot.pending = None;
                self.snapshot.interaction = None;
                self.snapshot.sessions.clear();
                self.runtime_active_session = None;
                self.snapshot.actual_capabilities = None;
                self.snapshot.remote_capabilities = None;
                self.snapshot.capability_epoch = None;
                self.snapshot.capabilities_acknowledged = true;
                self.pending_responses.clear();
                match result {
                    Ok(()) => {
                        if self.snapshot.lifecycle != AppLifecycle::Stopping {
                            self.snapshot.lifecycle = AppLifecycle::Idle;
                        }
                    }
                    Err(error) => self.set_error(error),
                }
                self.publish();
            }
        }
    }

    fn handle_runtime_event(&mut self, event: RuntimeEvent) {
        match event {
            RuntimeEvent::Lifecycle(lifecycle) => {
                self.snapshot.lifecycle = map_lifecycle(lifecycle);
            }
            RuntimeEvent::Connected(peer) => {
                self.cancel_bluetooth_discovery();
                if !self
                    .snapshot
                    .sessions
                    .iter()
                    .any(|session| session.device_id == peer.device_id)
                {
                    self.snapshot.sessions.push(SessionView {
                        device_id: peer.device_id,
                        display_name: peer.display_name,
                        active: false,
                        remote_capabilities: None,
                        capability_epoch: None,
                        capabilities_acknowledged: true,
                        transport: None,
                    });
                }
                self.snapshot.lifecycle = AppLifecycle::Connected;
                self.sync_active_flags();
                self.refresh_aggregate_capabilities();
            }
            RuntimeEvent::Disconnected(peer) => {
                self.snapshot
                    .sessions
                    .retain(|session| session.device_id != peer.device_id);
                if self.snapshot.sessions.is_empty() {
                    self.snapshot.lifecycle = match self.snapshot.desired.connection {
                        Some(ConnectionPreference::Host) => AppLifecycle::Hosting,
                        _ => AppLifecycle::Idle,
                    };
                    self.runtime_active_session = None;
                }
                self.sync_active_flags();
                self.refresh_aggregate_capabilities();
            }
            RuntimeEvent::ActiveSession { device_id } => {
                self.runtime_active_session = Some(device_id);
                self.snapshot.lifecycle = AppLifecycle::Connected;
                self.sync_active_flags();
                self.refresh_aggregate_capabilities();
            }
            RuntimeEvent::PreferredActiveChanged { device_id } => {
                if self.config.preferred_active != device_id {
                    self.config.preferred_active = device_id;
                    self.save_settings();
                }
            }
            RuntimeEvent::Interaction(envelope) => self.handle_interaction(envelope),
            RuntimeEvent::Capabilities {
                peer,
                local,
                remote,
                epoch,
                acknowledged,
            } => {
                if let Some(session) = self
                    .snapshot
                    .sessions
                    .iter_mut()
                    .find(|session| session.device_id == peer.device_id)
                {
                    session.remote_capabilities = Some(remote);
                    session.capability_epoch = Some(epoch);
                    session.capabilities_acknowledged = acknowledged;
                }
                let is_active = self.active_session_id() == Some(peer.device_id);
                if is_active {
                    self.snapshot.actual_capabilities = Some(local);
                    if let Some(applied) = self.snapshot.applied.as_mut() {
                        applied.clipboard_mode = local.clipboard_mode;
                        applied.audio_mode = local.audio_mode;
                        applied.input.mode = local.input_mode;
                    }
                    if acknowledged
                        && local.clipboard_mode == self.snapshot.desired.clipboard_mode
                        && local.audio_mode == self.snapshot.desired.audio_mode
                        && local.input_mode == self.snapshot.desired.input.mode
                    {
                        self.snapshot.pending = audio_layout_pending(
                            self.snapshot.applied.as_ref(),
                            &self.snapshot.desired,
                        )
                        .then(|| self.snapshot.desired.clone());
                    }
                }
                self.sync_active_flags();
                self.refresh_aggregate_capabilities();
            }
            RuntimeEvent::Transport { peer, status } => {
                if let Some(session) = self.snapshot.sessions.iter_mut().find(|session| session.device_id == peer.device_id) { session.transport = Some(status); }
            }
            RuntimeEvent::Error(error) => self.set_error(error),
        }
        self.publish();
    }

    fn active_session_id(&self) -> Option<Uuid> {
        self.snapshot
            .sessions
            .iter()
            .find(|session| session.active)
            .map(|session| session.device_id)
            .or_else(|| {
                self.snapshot
                    .sessions
                    .first()
                    .map(|session| session.device_id)
            })
    }

    fn sync_active_flags(&mut self) {
        let active = match self.snapshot.desired.connection {
            Some(ConnectionPreference::Join) => self
                .snapshot
                .sessions
                .first()
                .map(|session| session.device_id),
            _ => self.runtime_active_session,
        };
        for session in &mut self.snapshot.sessions {
            session.active = Some(session.device_id) == active;
        }
    }

    fn refresh_aggregate_capabilities(&mut self) {
        let Some(session) = self
            .snapshot
            .sessions
            .iter()
            .find(|session| session.active)
            .or_else(|| self.snapshot.sessions.first())
        else {
            self.snapshot.remote_capabilities = None;
            self.snapshot.capability_epoch = None;
            self.snapshot.capabilities_acknowledged = true;
            return;
        };
        self.snapshot.remote_capabilities = session.remote_capabilities;
        self.snapshot.capability_epoch = session.capability_epoch;
        self.snapshot.capabilities_acknowledged = session.capabilities_acknowledged;
    }

    fn handle_interaction(&mut self, envelope: InteractionEnvelope) {
        let request_id = envelope.request.request_id();
        if matches!(envelope.request, InteractionRequest::Clear { .. }) {
            if let Some(pending) = self.snapshot.interaction.as_ref() {
                self.pending_responses.remove(&pending.request.request_id());
            }
            self.snapshot.interaction = None;
            self.restore_lifecycle_after_interaction();
            return;
        }
        if let Some(previous) = self.snapshot.interaction.as_ref() {
            let old_id = previous.request.request_id();
            if old_id != request_id {
                self.pending_responses.remove(&old_id);
            }
        }
        if let Some(response) = envelope.response {
            self.pending_responses.insert(request_id, response);
        }
        self.snapshot.lifecycle = AppLifecycle::Pairing;
        self.snapshot.interaction = Some(PendingInteraction {
            request: envelope.request,
        });
    }

    fn restore_lifecycle_after_interaction(&mut self) {
        if self.snapshot.lifecycle != AppLifecycle::Pairing {
            return;
        }
        self.snapshot.lifecycle = if self.snapshot.sessions.is_empty() {
            match self.snapshot.desired.connection {
                Some(ConnectionPreference::Host) => AppLifecycle::Hosting,
                Some(ConnectionPreference::Join) => AppLifecycle::Connecting,
                None => AppLifecycle::Idle,
            }
        } else {
            AppLifecycle::Connected
        };
    }

    async fn restart_session(&mut self) {
        self.stop_session().await;
        self.start_session().await;
    }

    async fn start_session(&mut self) {
        if self.session.is_some() {
            return;
        }
        self.cancel_bluetooth_discovery();
        let mut options =
            match runtime_options_from_config(&self.config, self.session_pin.clone(), false) {
                Ok(options) => options,
                Err(error) => {
                    self.set_error(error.to_string());
                    self.publish();
                    return;
                }
            };
        let capabilities = self.current_capabilities();
        let tuning = tuning_from_options(&options, self.input_backend_generation);
        let (control, control_handle) = RuntimeControl::new(capabilities, tuning);
        let commands = control.commands();
        if let Err(error) = crate::input::ensure_platform_supported(options.input_mode) {
            self.set_error(error.to_string());
            self.publish();
            return;
        }
        options.control = control;
        if options.connection == ConnectionPreference::Join {
            let query = options.pairing.peer_query.clone();
            if let Some(query) = query.as_deref()
                && let Some(peer) = crate::app::known_peer_for_query(&self.discovered_peers, query)
            {
                tracing::info!(
                    peer = %peer.display_name(),
                    device_id = %peer.device_id,
                    port = peer.port,
                    addresses = ?peer.addresses,
                    "使用当前发现结果作为连接候选, 跳过重新发现"
                );
                options.pairing.known_peer = Some(peer);
            }
        }
        self.snapshot.lifecycle = match options.connection {
            ConnectionPreference::Host => AppLifecycle::Hosting,
            ConnectionPreference::Join => AppLifecycle::Connecting,
        };
        self.snapshot.applied = Some(self.snapshot.desired.clone());
        self.snapshot.pending = None;
        self.snapshot.last_error = None;
        self.publish();

        let session_id = Uuid::new_v4();
        let session_config = self.config.clone();
        let internal = self.internal_tx.clone();
        let RuntimeControlHandle {
            shutdown,
            capabilities,
            tuning,
            events,
            commands: commands_rx,
        } = control_handle;
        let task = tokio::spawn(async move {
            let result = crate::app::run(session_config, options, commands_rx)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = internal.send(InternalEvent::SessionFinished { session_id, result });
        });
        self.session = Some(SessionHandle {
            id: session_id,
            shutdown,
            capabilities,
            tuning,
            commands,
            task,
        });
        self.spawn_runtime_event_forwarder(session_id, events, self.internal_tx.clone());
    }

    async fn stop_session(&mut self) {
        let Some(mut session) = self.session.take() else {
            self.snapshot.lifecycle = AppLifecycle::Idle;
            self.snapshot.applied = None;
            self.publish();
            return;
        };
        self.snapshot.lifecycle = AppLifecycle::Stopping;
        self.publish();
        session.shutdown.cancel();
        if tokio::time::timeout(SESSION_STOP_TIMEOUT, &mut session.task)
            .await
            .is_err()
        {
            session.task.abort();
            let _ = session.task.await;
        }
        self.snapshot.lifecycle = AppLifecycle::Idle;
        self.snapshot.applied = None;
        self.snapshot.interaction = None;
        self.snapshot.sessions.clear();
        self.runtime_active_session = None;
        self.snapshot.actual_capabilities = None;
        self.snapshot.remote_capabilities = None;
        self.snapshot.capability_epoch = None;
        self.snapshot.capabilities_acknowledged = true;
        self.pending_responses.clear();
        self.publish();
    }

    /// 断开指定对端.
    ///
    /// host 侧由 runtime 逐个结束对应会话; join 侧只连接一个对端, 而且它的 runtime 不接收
    /// 运行时命令, 所以这里直接结束整个会话, 否则设备列表里的 "断开" 不会有任何反应.
    async fn disconnect_peer(&mut self, device_id: Uuid) {
        let join_side = self.snapshot.desired.connection != Some(ConnectionPreference::Host);
        let is_current_peer = self.snapshot.sessions.is_empty()
            || self
                .snapshot
                .sessions
                .iter()
                .any(|session| session.device_id == device_id);
        if join_side && is_current_peer && self.session.is_some() {
            tracing::info!(%device_id, "join 侧断开当前对端, 结束本次会话");
            self.stop_session().await;
            return;
        }
        if let Some(session) = &self.session {
            let _ = session
                .commands
                .send(RuntimeCommand::DisconnectPeer(device_id));
        }
    }

    fn update_capabilities(&mut self) {
        let capabilities = self.current_capabilities();
        if let Some(session) = &self.session {
            let _ = session.capabilities.send(capabilities);
        }
    }

    fn current_capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            clipboard_mode: self.snapshot.desired.clipboard_mode,
            audio_mode: self.snapshot.desired.audio_mode,
            input_mode: self.snapshot.desired.input.mode,
        }
    }

    fn update_tuning(&mut self) {
        let Some(tuning) = self.session.as_ref().map(|session| session.tuning.clone()) else {
            return;
        };
        match runtime_options_from_config(&self.config, self.session_pin.clone(), false) {
            Ok(options) => {
                let _ = tuning.send(tuning_from_options(&options, self.input_backend_generation));
            }
            Err(error) => self.set_error(error.to_string()),
        }
    }

    fn restart_input_backend_if_active(&mut self) {
        if self.session.is_none()
            || self.snapshot.desired.input.mode == crate::input::InputMode::Off
        {
            return;
        }
        self.input_backend_generation = self.input_backend_generation.saturating_add(1);
        self.update_tuning();
    }

    fn cancel_bluetooth_discovery(&mut self) {
        if let Some(cancel) = self.bluetooth_discovery.take() {
            cancel.cancel(); self.bluetooth_epoch = self.bluetooth_epoch.saturating_add(1);
            self.snapshot.bluetooth_scanning = false; self.snapshot.bluetooth_status = "蓝牙刷新已停止, 点击刷新重新查询".to_owned();
        }
    }
    fn refresh_bluetooth(&mut self) {
        if self.snapshot.bluetooth_scanning { return; }
        if !self.snapshot.sessions.is_empty() || matches!(self.snapshot.lifecycle, AppLifecycle::Connecting | AppLifecycle::Pairing | AppLifecycle::Reconfiguring | AppLifecycle::Stopping) {
            self.snapshot.bluetooth_status = "会话运行或连接期间暂停手动蓝牙查询, 请先断开".to_owned(); self.publish(); return;
        }
        self.bluetooth_epoch = self.bluetooth_epoch.saturating_add(1); let epoch = self.bluetooth_epoch;
        self.snapshot.bluetooth_peers.clear(); self.snapshot.bluetooth_scanning = true;
        self.snapshot.bluetooth_status = "查询系统已配对设备和 Synly 服务中, 可取消刷新".to_owned();
        let cancel = tokio_util::sync::CancellationToken::new(); self.bluetooth_discovery = Some(cancel.clone());
        let internal = self.internal_tx.clone();
        tokio::spawn(async move {
            let output = internal.clone(); let cancel_rows = cancel.clone();
            let result = super::bluetooth_discovery::browse(cancel, move |peer| {
                if output.send(InternalEvent::BluetoothPeer { epoch, peer }).is_err() { cancel_rows.cancel(); }
            }).await.map_err(|error| error.to_string());
            let _ = internal.send(InternalEvent::BluetoothFinished { epoch, result });
        }); self.publish();
    }

    fn spawn_discovery_loop(&mut self) {
        if let Some(task) = self.discovery_task.take() {
            task.abort();
        }
        self.discovery_epoch = self.discovery_epoch.saturating_add(1);
        let epoch = self.discovery_epoch;
        let discovery_config = self.config.discovery.clone();
        let internal = self.internal_tx.clone();
        self.discovery_task = Some(tokio::spawn(async move {
            let mut peers = discovery::continuous_browse(discovery_config);
            if internal
                .send(InternalEvent::Discovery {
                    epoch,
                    result: Ok(peers.borrow().clone()),
                })
                .is_err()
            {
                return;
            }
            while peers.changed().await.is_ok() {
                if internal
                    .send(InternalEvent::Discovery {
                        epoch,
                        result: Ok(peers.borrow().clone()),
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn spawn_input_permission_monitor(&mut self) {
        #[cfg(windows)]
        {
            let internal = self.internal_tx.clone();
            self.input_permission_monitor = Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(1));
                let mut previous = None;
                loop {
                    ticker.tick().await;
                    let ready = crate::input::windows_input_agent_ready();
                    if previous != Some(ready) {
                        previous = Some(ready);
                        if internal.send(InternalEvent::InputElevation(ready)).is_err() {
                            break;
                        }
                        if !ready && crate::input::windows_input_elevation_requested() {
                            tracing::warn!("Windows 输入代理连接丢失, 自动尝试恢复");
                            let internal = internal.clone();
                            tokio::task::spawn_blocking(move || {
                                match crate::windows_input_agent::request_elevation_for_auto_recovery()
                                {
                                    Ok(()) => {
                                        let _ =
                                            internal.send(InternalEvent::InputElevation(true));
                                    }
                                    Err(error) => {
                                        tracing::warn!(
                                            error = %error,
                                            "自动恢复 Windows 输入代理失败"
                                        );
                                    }
                                }
                            });
                        }
                    }
                }
            }));
        }
    }

    fn spawn_runtime_event_forwarder(
        &self,
        session_id: Uuid,
        mut events: mpsc::UnboundedReceiver<RuntimeEvent>,
        internal: mpsc::UnboundedSender<InternalEvent>,
    ) {
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if internal
                    .send(InternalEvent::Runtime { session_id, event })
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    fn save_settings(&mut self) {
        if let Err(error) = self.config.save_settings() {
            self.set_error(format!("无法保存设置: {error:#}"));
        }
    }

    fn save_gui_state(&mut self) {
        if let Err(error) = self.config.save_gui_state() {
            self.set_error(format!("无法保存 GUI 状态: {error:#}"));
        }
    }

    fn save_trusted_devices(&mut self) {
        if let Err(error) = self.config.save_trusted_devices() {
            self.set_error(format!("无法保存可信设备: {error:#}"));
        }
        self.snapshot.trusted_devices = self.config.trusted_devices.clone();
    }

    fn set_error(&mut self, error: String) {
        tracing::error!(error = %error, "应用状态进入错误");
        self.snapshot.lifecycle = AppLifecycle::Error;
        self.snapshot.last_error = Some(error);
    }

    fn publish(&self) {
        self.snapshot_tx.send_replace(self.snapshot.clone());
    }

    fn refresh_input_service_status(&mut self) {
        #[cfg(windows)]
        {
            self.snapshot.input_service_installed =
                crate::windows_input_agent::service_is_installed();
        }
    }
}

fn apply_settings_to_config(
    config: &mut SynlyConfig,
    runtime: &RuntimeConfig,
    settings: &AppSettings,
) {
    config.device.device_name = settings.device_name.trim().to_string();
    config.clipboard = settings.clipboard.clone();
    config.transfer = settings.transfer.clone();
    config.discovery = settings.discovery.clone();
    config.ui = settings.ui.clone();
    config.notifications.enabled = settings.notifications_enabled;
    config.runtime = runtime.clone();
}

fn validate_settings(config: &SynlyConfig) -> Result<()> {
    if config.device.device_name.trim().is_empty() {
        anyhow::bail!("设备名不能为空");
    }
    if config.clipboard.max_file_bytes == 0 {
        anyhow::bail!("剪贴板单文件限制必须大于 0");
    }
    if config.clipboard.max_cache_bytes == Some(0) {
        anyhow::bail!("剪贴板缓存限制必须大于 0, 或留空表示不限制");
    }
    config.transfer.to_limits()?;
    discovery::validate_config(&config.discovery)
}

fn tuning_from_options(options: &RuntimeOptions, input_backend_generation: u64) -> RuntimeTuning {
    let mut tuning = options.control.tuning().borrow().clone();
    tuning.input_backend_generation = input_backend_generation;
    tuning
}

fn requires_reconnect(previous: &RuntimeConfig, next: &RuntimeConfig) -> bool {
    previous.connection != next.connection
        || previous.peer_query != next.peer_query
        || previous.port != next.port
        || previous.trusted_only != next.trusted_only
        || previous.bluetooth_enabled != next.bluetooth_enabled
}

fn audio_layout_pending(applied: Option<&RuntimeConfig>, desired: &RuntimeConfig) -> bool {
    applied.is_some_and(|applied| applied.audio_layout != desired.audio_layout)
}

fn capability_fields_changed(applied: Option<&RuntimeConfig>, desired: &RuntimeConfig) -> bool {
    applied.is_some_and(|applied| {
        applied.clipboard_mode != desired.clipboard_mode
            || applied.audio_mode != desired.audio_mode
            || applied.input.mode != desired.input.mode
    })
}

fn map_lifecycle(lifecycle: RuntimeLifecycle) -> AppLifecycle {
    match lifecycle {
        RuntimeLifecycle::Idle => AppLifecycle::Idle,
        RuntimeLifecycle::Hosting => AppLifecycle::Hosting,
        RuntimeLifecycle::Discovering => AppLifecycle::Discovering,
        RuntimeLifecycle::Connecting => AppLifecycle::Connecting,
        RuntimeLifecycle::Pairing => AppLifecycle::Pairing,
        RuntimeLifecycle::Connected => AppLifecycle::Connected,
        RuntimeLifecycle::Reconfiguring => AppLifecycle::Reconfiguring,
        RuntimeLifecycle::Error => AppLifecycle::Error,
        RuntimeLifecycle::Stopping => AppLifecycle::Stopping,
    }
}

fn peer_view(peer: &DiscoveredPeer, config: &SynlyConfig) -> DiscoveredPeerView {
    let device_id = Uuid::parse_str(&peer.device_id).ok();
    DiscoveredPeerView {
        trusted: device_id
            .as_ref()
            .is_some_and(|device_id| config.trusted_device(device_id).is_some()),
        device_id: peer.device_id.clone(),
        display_name: peer.display_name(),
        addresses: peer
            .addresses
            .iter()
            .map(|address| format!("{address}:{}", peer.port))
            .collect(),
        source: peer.source.label().to_string(),
        protocol_version: peer.protocol_version,
        compatible: peer.protocol_version == PROTOCOL_VERSION,
        clipboard_mode: peer.clipboard_mode.label().to_string(),
        audio_mode: peer.audio_mode.label().to_string(),
        input_mode: peer.input_mode.label().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        ClipboardConfig, DeviceConfig, DiscoveryConfig, GuiState, NotificationConfig,
        TransferConfig, UiConfig,
    };
    use crate::input::InputMode;
    use crate::protocol::CapabilityEpoch;
    use crate::settings::{AudioMode, ClipboardMode};

    #[test]
    fn reconnect_classification_keeps_hot_fields_in_session() {
        let current = RuntimeConfig::default();
        let mut hot = current.clone();
        hot.clipboard_mode = ClipboardMode::Both;
        hot.audio_mode = AudioMode::Receive;
        hot.input.mode = InputMode::Receive;
        hot.instance_name = "desk-b".to_string();
        assert!(!requires_reconnect(&current, &hot));

        let mut peer = current.clone();
        peer.peer_query = "peer-b".to_string();
        assert!(requires_reconnect(&current, &peer));
        let mut bluetooth = current.clone();
        bluetooth.bluetooth_enabled = true;
        assert!(requires_reconnect(&current, &bluetooth));
    }

    #[test]
    fn acknowledged_capabilities_promote_pending_settings() {
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        let mut desired = supervisor.snapshot.desired.clone();
        desired.clipboard_mode = ClipboardMode::Both;
        supervisor.snapshot.desired = desired.clone();
        supervisor.snapshot.applied = Some(RuntimeConfig::default());
        supervisor.snapshot.pending = Some(desired);
        let peer = crate::runtime_control::RuntimePeerSummary {
            device_id: Uuid::new_v4(),
            display_name: "peer".to_string(),
        };
        supervisor.handle_runtime_event(RuntimeEvent::Connected(peer.clone()));

        let capabilities = RuntimeCapabilities {
            clipboard_mode: ClipboardMode::Both,
            audio_mode: AudioMode::Off,
            input_mode: InputMode::Off,
        };
        supervisor.handle_runtime_event(RuntimeEvent::Capabilities {
            peer,
            local: capabilities,
            remote: capabilities,
            epoch: CapabilityEpoch {
                host_generation: 1,
                client_generation: 1,
            },
            acknowledged: true,
        });

        assert!(supervisor.snapshot.pending.is_none());
        assert_eq!(
            supervisor.snapshot.applied.as_ref().unwrap().clipboard_mode,
            ClipboardMode::Both
        );
        assert!(supervisor.snapshot.capabilities_acknowledged);
    }

    #[test]
    fn capability_ack_keeps_layout_pending_until_new_session() {
        use crate::audio::AudioLayout;
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        supervisor.snapshot.applied = Some(RuntimeConfig::default());
        supervisor.snapshot.desired.audio_layout = AudioLayout::Surround71;
        supervisor.snapshot.pending = Some(supervisor.snapshot.desired.clone());
        let peer = crate::runtime_control::RuntimePeerSummary {
            device_id: Uuid::new_v4(),
            display_name: "peer".into(),
        };
        supervisor.handle_runtime_event(RuntimeEvent::Connected(peer.clone()));
        let capabilities = RuntimeCapabilities {
            clipboard_mode: supervisor.snapshot.desired.clipboard_mode,
            audio_mode: supervisor.snapshot.desired.audio_mode,
            input_mode: supervisor.snapshot.desired.input.mode,
        };
        let event = || RuntimeEvent::Capabilities {
            peer: peer.clone(),
            local: capabilities,
            remote: capabilities,
            epoch: CapabilityEpoch {
                host_generation: 1,
                client_generation: 1,
            },
            acknowledged: true,
        };
        supervisor.handle_runtime_event(event());
        assert_eq!(
            supervisor.snapshot.applied.as_ref().unwrap().audio_layout,
            AudioLayout::Stereo
        );
        assert_eq!(
            supervisor.snapshot.pending.as_ref().unwrap().audio_layout,
            AudioLayout::Surround71
        );
        // 模拟新连接已从 desired 构造, 随后的 ACK 才能清除布局待生效状态.
        supervisor.snapshot.applied = Some(supervisor.snapshot.desired.clone());
        supervisor.handle_runtime_event(event());
        assert!(supervisor.snapshot.pending.is_none());
    }

    #[test]
    fn transport_status_updates_only_the_authenticated_peer_and_clears_on_disconnect() {
        use crate::runtime_control::{RuntimePeerSummary, TransportStatus};
        use synly_core::transport::routing::{TransportKind, AvailableLinks, RouteChoice};
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        let peer = RuntimePeerSummary { device_id: Uuid::new_v4(), display_name: "peer".into() };
        let other = RuntimePeerSummary { device_id: Uuid::new_v4(), display_name: "other".into() };
        let status = TransportStatus { primary: TransportKind::Lan, available: AvailableLinks { lan: true, bluetooth: true }, input: RouteChoice::Selected(TransportKind::Bluetooth), input_running: true, clipboard: Some(TransportKind::Lan), clipboard_choice: RouteChoice::Selected(TransportKind::Lan), clipboard_switching: false, clipboard_failed: false, audio: Some(TransportKind::Lan), audio_waiting: false, audio_failed: false, audio_unavailable: false, switching: false, failed: false, requires_manual_activation: true, input_hotkey: "ctrl+alt+shift+esc".to_owned() };
        supervisor.handle_runtime_event(RuntimeEvent::Connected(peer.clone()));
        supervisor.handle_runtime_event(RuntimeEvent::Transport { peer: other, status: status.clone() });
        assert!(supervisor.snapshot.sessions[0].transport.is_none());
        supervisor.handle_runtime_event(RuntimeEvent::Transport { peer: peer.clone(), status: status.clone() });
        assert_eq!(supervisor.snapshot.sessions[0].transport, Some(status));
        supervisor.handle_runtime_event(RuntimeEvent::Disconnected(peer));
        assert!(supervisor.snapshot.sessions.is_empty());
    }

    #[test]
    fn connected_event_preserves_peer_display_name_without_discovery_match() {
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        let peer = crate::runtime_control::RuntimePeerSummary {
            device_id: Uuid::new_v4(),
            display_name: "direct-peer".to_string(),
        };

        supervisor.handle_runtime_event(RuntimeEvent::Connected(peer.clone()));

        assert_eq!(supervisor.snapshot.sessions.len(), 1);
        assert_eq!(supervisor.snapshot.sessions[0].device_id, peer.device_id);
        assert_eq!(
            supervisor.snapshot.sessions[0].display_name,
            peer.display_name
        );
    }

    #[test]
    fn unavailable_elevated_agent_does_not_disable_base_input() {
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        supervisor.snapshot.input_elevation_ready = false;
        supervisor.snapshot.desired.input.mode = InputMode::Receive;

        assert_eq!(
            supervisor.current_capabilities().input_mode,
            InputMode::Receive
        );
    }

    #[tokio::test]
    async fn join_side_disconnect_peer_stops_the_session() {
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        let device_id = Uuid::new_v4();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            task_shutdown.cancelled().await;
        });
        let (capabilities, _) = watch::channel(RuntimeCapabilities {
            clipboard_mode: ClipboardMode::Off,
            audio_mode: AudioMode::Off,
            input_mode: InputMode::Off,
        });
        let (tuning, _) = watch::channel(test_tuning());
        supervisor.session = Some(SessionHandle {
            id: Uuid::new_v4(),
            shutdown,
            capabilities,
            tuning,
            commands: mpsc::unbounded_channel().0,
            task,
        });
        supervisor.snapshot.desired.connection = Some(ConnectionPreference::Join);
        supervisor.snapshot.sessions = vec![SessionView {
            device_id,
            display_name: "host".to_string(),
            active: true,
            remote_capabilities: None,
            capability_epoch: None,
            capabilities_acknowledged: true,
            transport: None,
        }];

        // join 侧的 runtime 不接收运行时命令, 断开列表里的对端必须直接结束会话.
        supervisor
            .handle_command(AppCommand::DisconnectPeer(device_id))
            .await;

        assert!(supervisor.session.is_none());
        assert!(supervisor.snapshot.sessions.is_empty());
        assert_eq!(supervisor.snapshot.lifecycle, AppLifecycle::Idle);
    }

    #[tokio::test]
    async fn stale_session_finish_does_not_clear_current_session() {
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        let current_session_id = Uuid::new_v4();
        let stale_session_id = Uuid::new_v4();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            task_shutdown.cancelled().await;
        });
        let capabilities = RuntimeCapabilities {
            clipboard_mode: ClipboardMode::Off,
            audio_mode: AudioMode::Off,
            input_mode: InputMode::Off,
        };
        let (capabilities, _) = watch::channel(capabilities);
        let (tuning, _) = watch::channel(test_tuning());
        supervisor.session = Some(SessionHandle {
            id: current_session_id,
            shutdown: shutdown.clone(),
            capabilities,
            tuning,
            commands: mpsc::unbounded_channel().0,
            task,
        });
        supervisor.snapshot.applied = Some(RuntimeConfig::default());

        supervisor
            .handle_internal_event(InternalEvent::SessionFinished {
                session_id: stale_session_id,
                result: Ok(()),
            })
            .await;

        assert_eq!(
            supervisor.session.as_ref().map(|session| session.id),
            Some(current_session_id)
        );
        assert!(supervisor.snapshot.applied.is_some());
        shutdown.cancel();
        supervisor.session.take().unwrap().task.await.unwrap();
    }

    fn test_tuning() -> RuntimeTuning {
        RuntimeTuning {
            notifications_enabled: true,
            input_backend_generation: 0,
            device_name: "test-device".to_string(),
            instance_name: None,
            discovery: DiscoveryConfig::default(),
            input: crate::input::InputRuntimeOptions {
                mode: InputMode::Off,
                path: synly_core::transport::routing::PathPolicy::PreferBluetooth,
                edge: crate::input::ScreenEdge::Right,
                hotkey: crate::input::Hotkey::DEFAULT.parse().unwrap(),
                reverse_mouse_wheel: false,
                reverse_trackpad: false,
                native_scroll_macos_to_windows: false,
                native_scroll_windows_to_macos: false,
                block_switch_on_press: false,
                filter_app_events: false,
                keep_awake: true,
                key_mapping: crate::input::KeyMappingConfig::default(),
                cursor_mode: crate::input::CursorMode::Desktop,
            },
            clipboard: crate::clipboard::ClipboardRuntimeOptions {
                path: synly_core::transport::routing::PathPolicy::Auto,
                max_file_bytes: 1,
                max_cache_bytes: None,
                cache_dir: std::path::PathBuf::from("."),
            },
        }
    }

    #[tokio::test]
    async fn bluetooth_refresh_epochs_reject_late_rows_and_completion_after_cancel_or_connect() {
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false);
        let cancel = tokio_util::sync::CancellationToken::new(); supervisor.bluetooth_discovery = Some(cancel.clone());
        supervisor.bluetooth_epoch = 4; supervisor.snapshot.bluetooth_scanning = true;
        let row = |address: &str| super::super::model::BluetoothPeerView { address: address.to_owned(), display_name: "同名设备".to_owned(), connectable: false, detail: String::new() };
        supervisor.handle_internal_event(InternalEvent::BluetoothPeer { epoch: 4, peer: row("AA:BB:CC:DD:EE:00") }).await;
        supervisor.handle_internal_event(InternalEvent::BluetoothPeer { epoch: 4, peer: row("AA:BB:CC:DD:EE:01") }).await;
        assert_eq!(supervisor.snapshot.bluetooth_peers.len(), 2);
        let mut ready = row("AA:BB:CC:DD:EE:00"); ready.connectable = true;
        supervisor.handle_internal_event(InternalEvent::BluetoothPeer { epoch: 4, peer: ready }).await;
        assert_eq!(supervisor.snapshot.bluetooth_peers.len(), 2); assert!(supervisor.snapshot.bluetooth_peers[0].connectable);
        assert!(supervisor.config.trusted_devices.is_empty());
        supervisor.handle_runtime_event(RuntimeEvent::Connected(crate::runtime_control::RuntimePeerSummary { device_id: Uuid::new_v4(), display_name: "在线".to_owned() }));
        assert!(cancel.is_cancelled()); assert!(!supervisor.snapshot.bluetooth_scanning);
        supervisor.handle_internal_event(InternalEvent::BluetoothPeer { epoch: 4, peer: row("AA:BB:CC:DD:EE:02") }).await;
        supervisor.handle_internal_event(InternalEvent::BluetoothFinished { epoch: 4, result: Ok("迟到".to_owned()) }).await;
        assert_eq!(supervisor.snapshot.bluetooth_peers.len(), 2); assert_ne!(supervisor.snapshot.bluetooth_status, "迟到");
        supervisor.refresh_bluetooth(); assert!(!supervisor.snapshot.bluetooth_scanning); assert!(supervisor.bluetooth_discovery.is_none());
    }

    #[tokio::test]
    async fn bluetooth_selection_rejects_absent_or_unavailable_services_without_changing_target() {
        let (mut supervisor, _) = AppSupervisor::new(test_config(), false); let original = supervisor.snapshot.desired.clone();
        supervisor.snapshot.bluetooth_peers.push(super::super::model::BluetoothPeerView { address: "AA:BB:CC:DD:EE:00".to_owned(), display_name: "同名设备".to_owned(), connectable: false, detail: String::new() });
        for address in ["无效", "AA:BB:CC:DD:EE:00", "AA:BB:CC:DD:EE:01"] {
            assert!(!supervisor.handle_command(AppCommand::ConnectBluetooth(address.to_owned())).await);
            assert!(supervisor.session.is_none()); assert_eq!(supervisor.snapshot.desired, original); assert!(supervisor.config.trusted_devices.is_empty());
        }
    }

    fn test_config() -> SynlyConfig {
        SynlyConfig {
            device: DeviceConfig {
                device_id: Uuid::nil(),
                device_name: "test-device".to_string(),
                identity_private_key: String::new(),
                identity_public_key: String::new(),
            },
            clipboard: ClipboardConfig::default(),
            transfer: TransferConfig::default(),
            notifications: NotificationConfig::default(),
            discovery: DiscoveryConfig::default(),
            ui: UiConfig::default(),
            update: crate::config::UpdateConfig::default(),
            gui_state: GuiState::default(),
            runtime: RuntimeConfig::default(),
            trusted_devices: Vec::new(),
            preferred_active: None,
        }
    }
}
