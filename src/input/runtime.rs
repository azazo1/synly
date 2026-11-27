use super::channel::{InputChannelOffer, InputHostChannel};
use super::keep_awake::KeepAwake;
use super::mapping::KeyMapper;
use super::platform::{self, NativeEvent};
use super::protocol::{InputMessage, read_message, write_message};
use super::scroll::{PreciseWheelConverter, ScrollTransformer};
use super::switch_guard::SwitchGuard;
use super::{
    DisplayRect, Hotkey, InputMode, InputPlatform, KeyMappingConfig, KeySnapshot, LocalInputRole,
    ScreenEdge,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::{self, Instant, MissedTickBehavior};
use synly_core::transport::stream::AsyncByteStream;

const MOTION_INTERVAL: Duration = Duration::from_micros(8_333);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(250);
// 对端可能在一次同步系统调用上停顿较久 (例如 Windows 输入代理刚启动时的握手),
// 1 秒会把这种停顿误判成链路失效, 因此留出更宽的容忍度.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
const RETURN_COOLDOWN: Duration = Duration::from_millis(300);
const PRESSED_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const GAME_MODE_POLL: Duration = MOTION_INTERVAL;
const EDGE_INSET: i32 = 8;
const JUMP_ZONE_SIZE: i32 = 1;
const OVERFLOW_POLL: Duration = Duration::from_millis(50);
const RECONNECT_MIN: Duration = Duration::from_secs(2);
const RECONNECT_MAX: Duration = Duration::from_secs(20);
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputRuntimeOptions {
    pub mode: InputMode,
    pub path: synly_core::transport::routing::PathPolicy,
    pub edge: ScreenEdge,
    pub hotkey: Hotkey,
    pub reverse_mouse_wheel: bool,
    pub reverse_trackpad: bool,
    pub native_scroll_macos_to_windows: bool,
    pub native_scroll_windows_to_macos: bool,
    pub block_switch_on_press: bool,
    pub filter_app_events: bool,
    /// 接受控制期间保持系统清醒, 防止被控端空闲熄屏.
    pub keep_awake: bool,
    pub key_mapping: KeyMappingConfig,
    pub cursor_mode: CursorMode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum CursorMode {
    #[default]
    Desktop,
    Auto,
    Game,
}

impl CursorMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "桌面光标",
            Self::Auto => "自动切换",
            Self::Game => "游戏光标",
        }
    }
}

#[derive(Clone)]
pub struct InputSocketInbox {
    sockets: Arc<Mutex<mpsc::Receiver<InputSocketConnection>>>,
}

impl InputSocketInbox {
    pub fn new(sockets: mpsc::Receiver<InputSocketConnection>) -> Self {
        Self {
            sockets: Arc::new(Mutex::new(sockets)),
        }
    }

    async fn recv(&self) -> Option<InputSocketConnection> {
        self.sockets.lock().await.recv().await
    }
}

pub struct InputSocketConnection {
    pub session_id: uuid::Uuid,
    pub socket: TcpStream,
}

impl InputSocketConnection {
    pub fn new(session_id: uuid::Uuid, socket: TcpStream) -> Self {
        Self { session_id, socket }
    }
}

pub enum InputSessionContext {
    /// 已经通过主 TLS 与随机代次绑定, 不再建立辅助 TCP/TLS.
    Multiplexed { stream: synly_core::transport::stream::ByteStream },
    Host {
        channel: InputHostChannel,
        sockets: InputSocketInbox,
    },
    Client {
        offer: InputChannelOffer,
        remote_addr: SocketAddr,
    },
}

impl InputSessionContext {
    pub fn host(channel: InputHostChannel, sockets: InputSocketInbox) -> Self {
        Self::Host { channel, sockets }
    }

    pub fn client(offer: InputChannelOffer, remote_addr: SocketAddr) -> Self {
        Self::Client { offer, remote_addr }
    }
}

/// 输入子流与上层会话共享的状态: 是否正在控制对端, 以及用户是否请求重置连接.
#[derive(Clone, Default)]
pub struct InputSessionSignals {
    activity: Option<Arc<AtomicBool>>,
    reset: Option<Arc<AtomicBool>>,
}

impl InputSessionSignals {
    pub fn activity(activity: Option<Arc<AtomicBool>>) -> Self {
        Self { activity, reset: None }
    }

    pub fn with_reset(activity: Option<Arc<AtomicBool>>, reset: Option<Arc<AtomicBool>>) -> Self {
        Self { activity, reset }
    }

    fn set_activity(&self, active: bool) {
        if let Some(flag) = &self.activity {
            flag.store(active, Ordering::Release);
        }
    }

    fn request_reset(&self) {
        if let Some(flag) = &self.reset {
            flag.store(true, Ordering::Release);
        }
    }
}

/// 用户按下重置热键后结束本次输入子流, 由上层重新建立链路.
#[derive(Debug)]
pub struct InputResetRequested;

impl std::fmt::Display for InputResetRequested {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("用户请求重置输入流连接")
    }
}

impl std::error::Error for InputResetRequested {}

pub fn is_input_reset(error: &anyhow::Error) -> bool {
    error.is::<InputResetRequested>()
}

pub async fn run_input_session(
    context: InputSessionContext,
    master_secret: [u8; 32],
    local_role: LocalInputRole,
    options: InputRuntimeOptions,
    input_activity: Option<Arc<AtomicBool>>,
) -> Result<()> {
    run_input_session_with_gate(
        context,
        master_secret,
        local_role,
        options,
        InputSessionSignals::activity(input_activity),
        false,
    )
    .await
}

/// 功能路径切换后的新连接必须先经过用户热键确认, 不能由残留边缘坐标激活.
pub async fn run_input_session_with_gate(
    context: InputSessionContext,
    master_secret: [u8; 32],
    local_role: LocalInputRole,
    options: InputRuntimeOptions,
    signals: InputSessionSignals,
    mut require_manual_activation: bool,
) -> Result<()> {
    signals.set_activity(false);
    let filter_app_events = options.filter_app_events && matches!(local_role, LocalInputRole::Send);
    let mut platform =
        platform::start_with_filter(options.mode, options.hotkey, filter_app_events)?;
    tracing::info!(role = ?local_role, "输入同步运行时已启动");
    match context {
        InputSessionContext::Multiplexed { stream } => {
            let result = run_established(stream, local_role, &options, &mut platform, &signals, require_manual_activation).await;
            cleanup_platform(&platform);
            result
        }
        InputSessionContext::Host { channel, sockets } => loop {
            let connection = sockets
                .recv()
                .await
                .context("输入辅助连接等待期间主会话已结束")?;
            match time::timeout(
                AUTH_TIMEOUT,
                channel.accept_after_preamble(
                    connection.socket,
                    connection.session_id,
                    &master_secret,
                ),
            )
            .await
            {
                Ok(Ok(stream)) => {
                    if let Err(err) = run_established(
                        stream,
                        local_role,
                        &options,
                        &mut platform,
                        &signals,
                        require_manual_activation,
                    )
                    .await
                    {
                        cleanup_platform(&platform);
                        if platform_is_terminal(&platform) || is_input_reset(&err) {
                            return Err(err);
                        }
                        require_manual_activation = true;
                        tracing::warn!(error = %err, "输入辅助连接已断开, 重连后等待用户手动激活");
                    }
                }
                Ok(Err(err)) => {
                    cleanup_platform(&platform);
                    tracing::warn!(error = %err, "输入辅助连接认证失败");
                }
                Err(_) => {
                    cleanup_platform(&platform);
                    tracing::warn!("输入辅助连接认证超时");
                }
            }
        },
        InputSessionContext::Client { offer, remote_addr } => {
            let mut delay = RECONNECT_MIN;
            loop {
                let established = match time::timeout(
                    AUTH_TIMEOUT,
                    super::channel::connect(remote_addr, &offer, &master_secret),
                )
                .await
                {
                    Ok(Ok(stream)) => {
                        delay = RECONNECT_MIN;
                        run_established(
                            stream,
                            local_role,
                            &options,
                            &mut platform,
                            &signals,
                            require_manual_activation,
                        )
                        .await
                    }
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(anyhow::anyhow!("输入辅助连接认证超时")),
                };
                cleanup_platform(&platform);
                if let Err(err) = established {
                    if platform_is_terminal(&platform) || is_input_reset(&err) {
                        return Err(err);
                    }
                    require_manual_activation = true;
                    tracing::warn!(error = %err, retry_secs = delay.as_secs(), "输入辅助连接将在退避后重连, 新连接等待用户手动激活");
                    time::sleep(delay).await;
                    delay = Duration::from_secs(
                        delay
                            .as_secs()
                            .saturating_mul(2)
                            .min(RECONNECT_MAX.as_secs()),
                    );
                }
            }
        }
    }
}

fn cleanup_platform(platform: &platform::PlatformHandle) {
    let _ = platform.backend.set_capture(false);
    let _ = platform.backend.release_all();
}

fn platform_is_terminal(platform: &platform::PlatformHandle) -> bool {
    platform.failed.load(std::sync::atomic::Ordering::Acquire)
        || platform
            .overflowed
            .load(std::sync::atomic::Ordering::Acquire)
}

async fn run_established<T: AsyncByteStream + 'static>(
    stream: T,
    local_role: LocalInputRole,
    options: &InputRuntimeOptions,
    platform: &mut platform::PlatformHandle,
    signals: &InputSessionSignals,
    require_manual_activation: bool,
) -> Result<()> {
    signals.set_activity(false);
    let local_layout = platform.backend.layout()?;
    let local_platform = InputPlatform::current();
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<InputMessage>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            write_message(&mut writer, &message).await?;
        }
        writer.shutdown().await?;
        Result::<()>::Ok(())
    });
    let _writer_abort = AbortOnDrop(writer_task.abort_handle());
    tx.send(InputMessage::Hello {
        platform: local_platform,
        layout: local_layout.clone(),
    })
    .await?;
    let (remote_platform, remote_layout) = match time::timeout(AUTH_TIMEOUT, read_message(&mut reader)).await.context("输入布局交换超时")?? {
        InputMessage::Hello { platform, layout } => (platform, layout),
        InputMessage::Proof { .. } => bail!("输入通道认证完成后收到了重复证明"),
        _ => bail!("输入通道在布局交换前收到了事件"),
    };
    tracing::info!(
        local_displays = local_layout.displays.len(),
        remote_displays = remote_layout.displays.len(),
        "输入通道布局交换完成"
    );

    // 读取帧必须由单独任务连续完成, 避免 select 取消半包读取后破坏帧边界.
    let (mut incoming, incoming_motion, reader_task) = spawn_input_reader(reader);
    let _reader_abort = AbortOnDrop(reader_task.abort_handle());

    let session = match local_role {
        LocalInputRole::Send => {
            run_sender_with_activity(
                &mut incoming,
                &tx,
                platform,
                local_layout,
                options.edge,
                remote_platform,
                options,
                signals,
                require_manual_activation,
            )
            .await
        }
        LocalInputRole::Receive => {
            // 接受控制期间阻止被控端空闲休眠与熄屏.
            let _keep_awake = options.keep_awake.then(KeepAwake::acquire).flatten();
            run_receiver_with_activity(
                &mut incoming,
                &incoming_motion,
                &tx,
                platform,
                local_layout,
                options,
                platform::foreground_cursor_captured,
                signals,
            )
            .await
        }
    };
    reader_task.abort();
    let _ = reader_task.await;
    drop(tx);
    let writer_result = match time::timeout(Duration::from_secs(2), writer_task).await {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!("输入辅助通道关闭超时, 强制断开");
            return if session.is_err() {
                session
            } else {
                Err(anyhow::anyhow!("输入辅助通道关闭超时"))
            };
        }
    };
    let writer_result = writer_result.map_err(anyhow::Error::from)?;
    writer_result?;
    session
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn spawn_input_reader<R>(
    mut reader: R,
) -> (
    mpsc::Receiver<Result<InputMessage>>,
    Arc<IncomingMotion>,
    tokio::task::JoinHandle<()>,
)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(256);
    let motion = Arc::new(IncomingMotion::default());
    let reader_motion = Arc::clone(&motion);
    let task = tokio::spawn(async move {
        loop {
            match read_message(&mut reader).await {
                Ok(InputMessage::Motion { generation, dx, dy }) => {
                    reader_motion.push(generation, dx, dy);
                }
                Ok(message) => {
                    if !matches!(message, InputMessage::Heartbeat { .. })
                        && let Some(motion) = reader_motion.take()
                    {
                        // 通道已满时保留合并后的位移, 不能为了送运动而挡住心跳这类控制消息.
                        match tx.try_send(Ok(motion.into_message())) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => reader_motion.restore(motion),
                            Err(TrySendError::Closed(_)) => break,
                        }
                    }
                    if tx.send(Ok(message)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "输入通道 reader 已停止");
                    let _ = tx.send(Err(err)).await;
                    break;
                }
            }
        }
    });
    (rx, motion, task)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CoalescedMotion {
    pub generation: u64,
    pub dx: i32,
    pub dy: i32,
}

impl CoalescedMotion {
    fn into_message(self) -> InputMessage {
        InputMessage::Motion { generation: self.generation, dx: self.dx, dy: self.dy }
    }
}

#[derive(Default)]
pub(super) struct IncomingMotion {
    pending: StdMutex<Option<CoalescedMotion>>,
}

impl IncomingMotion {
    pub(super) fn push(&self, generation: u64, dx: i32, dy: i32) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match pending.as_mut() {
            Some(motion) if motion.generation == generation => {
                motion.dx = motion.dx.saturating_add(dx);
                motion.dy = motion.dy.saturating_add(dy);
            }
            _ => {
                *pending = Some(CoalescedMotion { generation, dx, dy });
            }
        }
    }

    /// 投递失败时把刚取出的位移放回, 避免为了等待通道空间而丢掉这段移动.
    pub(super) fn restore(&self, motion: CoalescedMotion) {
        self.push(motion.generation, motion.dx, motion.dy);
    }

    pub(super) fn take(&self) -> Option<CoalescedMotion> {
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }
}

#[derive(Default)]
struct PressedState {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
}

impl PressedState {
    fn from_snapshot(snapshot: &KeySnapshot) -> Self {
        Self {
            keys: snapshot.usages.iter().copied().collect(),
            buttons: snapshot.buttons.iter().copied().collect(),
        }
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    fn key(&mut self, usage: u16, down: bool, repeat: bool) {
        if down && !repeat {
            self.keys.insert(usage);
        } else if !down {
            self.keys.remove(&usage);
        }
    }

    fn button(&mut self, button: u8, down: bool) {
        if down {
            self.buttons.insert(button);
        } else {
            self.buttons.remove(&button);
        }
    }

    fn describe(&self) -> String {
        describe_pressed(
            &self.keys.iter().copied().collect::<Vec<_>>(),
            &self.buttons.iter().copied().collect::<Vec<_>>(),
        )
    }
}

fn describe_pressed(usages: &[u16], buttons: &[u8]) -> String {
    let mut parts = Vec::new();
    if !usages.is_empty() {
        let keys = usages
            .iter()
            .map(|usage| super::hotkey::key_name(*usage))
            .collect::<Vec<_>>()
            .join(",");
        parts.push(format!("keys={keys}"));
    }
    if !buttons.is_empty() {
        let names = buttons
            .iter()
            .map(|button| mouse_button_name(*button))
            .collect::<Vec<_>>()
            .join(",");
        parts.push(format!("buttons={names}"));
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join(" ")
    }
}

fn mouse_button_name(button: u8) -> &'static str {
    match button {
        1 => "left",
        2 => "middle",
        3 => "right",
        4 => "x1",
        5 => "x2",
        _ => "unknown",
    }
}

struct SenderControl {
    generation: u64,
    active: bool,
    activation_confirmed: bool,
    recovery: SenderRecoveryGuard,
    cooldown_until: Instant,
    local_pressed: PressedState,
    switch_guard: Option<SwitchGuard>,
    pending_return_request: Option<(u64, f32)>,
    signals: InputSessionSignals,
}

impl SenderControl {
    fn new(
        platform: &platform::PlatformHandle,
        layout: super::DesktopLayout,
        edge: ScreenEdge,
        signals: InputSessionSignals,
        block_switch_on_press: bool,
    ) -> Result<Self> {
        signals.set_activity(false);
        let mut control = Self {
            generation: 0,
            active: false,
            activation_confirmed: false,
            recovery: SenderRecoveryGuard::new(Arc::clone(&platform.backend), layout, edge),
            cooldown_until: Instant::now(),
            local_pressed: PressedState::default(),
            switch_guard: block_switch_on_press.then(SwitchGuard::default),
            pending_return_request: None,
            signals,
        };
        if block_switch_on_press {
            // 本机控制期间也监听短按, 避免仅轮询快照漏掉按下再松开的轨迹.
            platform.backend.set_keyboard_capture(true)?;
            control.refresh_pressed(platform);
        }
        Ok(control)
    }

    fn refresh_pressed(&mut self, platform: &platform::PlatformHandle) {
        match platform.backend.refresh_pressed_state() {
            Ok(snapshot) => self.update_snapshot(&snapshot),
            Err(error) => {
                tracing::warn!(error = %error, "刷新本机按键状态失败, 保留事件累计状态");
            }
        }
    }

    fn update_snapshot(&mut self, snapshot: &KeySnapshot) {
        let mut refreshed = PressedState::from_snapshot(snapshot);
        for button in self.local_pressed.buttons.iter().copied() {
            if button > 3 {
                refreshed.buttons.insert(button);
            }
        }
        self.local_pressed = refreshed;
        self.update_switch_pressed(false);
    }

    fn update_switch_pressed(&mut self, newly_pressed: bool) {
        if let Some(guard) = &mut self.switch_guard {
            let now = Instant::now();
            if newly_pressed {
                guard.press(now);
            }
            guard.update_pressed(!self.local_pressed.is_empty(), now);
        }
    }

    fn can_switch(&self) -> bool {
        self.switch_guard.as_ref().is_none_or(SwitchGuard::can_switch)
    }

    fn deactivate(&mut self) {
        self.active = false;
        self.signals.set_activity(false);
        self.activation_confirmed = false;
        self.cooldown_until = Instant::now() + RETURN_COOLDOWN;
        self.pending_return_request = None;
    }
}

impl Drop for SenderControl {
    fn drop(&mut self) {
        if self.switch_guard.is_some()
            && let Err(error) = self.recovery.backend.set_keyboard_capture(false)
        {
            tracing::warn!(error = %error, "关闭本机键盘监听失败");
        }
    }
}

#[cfg(any(test, feature = "input-screen-mock"))]
pub(super) async fn run_sender(
    incoming: &mut mpsc::Receiver<Result<InputMessage>>,
    tx: &mpsc::Sender<InputMessage>,
    platform: &mut platform::PlatformHandle,
    local_layout: super::DesktopLayout,
    source_edge: ScreenEdge,
    remote_platform: InputPlatform,
    options: &InputRuntimeOptions,
) -> Result<()> {
    let signals = InputSessionSignals::default();
    run_sender_with_activity(
        incoming,
        tx,
        platform,
        local_layout,
        source_edge,
        remote_platform,
        options,
        &signals,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_sender_with_activity(
    incoming: &mut mpsc::Receiver<Result<InputMessage>>,
    tx: &mpsc::Sender<InputMessage>,
    platform: &mut platform::PlatformHandle,
    local_layout: super::DesktopLayout,
    source_edge: ScreenEdge,
    remote_platform: InputPlatform,
    options: &InputRuntimeOptions,
    signals: &InputSessionSignals,
    require_manual_activation: bool,
) -> Result<()> {
    let local_platform = InputPlatform::current();
    let mut key_mapper = KeyMapper::new(&options.key_mapping, local_platform, remote_platform)?;
    let mut control = SenderControl::new(
        platform,
        local_layout.clone(),
        source_edge,
        signals.clone(),
        options.block_switch_on_press,
    )?;
    let mut last_heartbeat = Instant::now();
    let mut motion_tick = time::interval(MOTION_INTERVAL);
    motion_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut heartbeat = time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut pressed_poll = time::interval(PRESSED_REFRESH_INTERVAL);
    pressed_poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut overflow_poll = time::interval(OVERFLOW_POLL);
    let mut timeout_tick = time::interval(HEARTBEAT_INTERVAL);
    let mut motion_logged = false;
    let mut last_activation_ready = None;
    let mut press_blocked = false;
    let mut secure_desktop = false;
    let mut secure_input = false;
    let scroll_transformer = ScrollTransformer::new(
        options.native_scroll_macos_to_windows,
        options.native_scroll_windows_to_macos,
    );
    let mut precise_wheel = PreciseWheelConverter::default();

    tracing::info!(
        edge = ?source_edge,
        displays = ?local_layout.displays,
        "输入发送端已准备边缘切换"
    );

    loop {
        tokio::select! {
            biased;
            message = incoming.recv() => {
                let message = message.context("输入辅助读取任务已停止")??;
                match message {
                    InputMessage::ReturnRequest { generation: remote_generation, edge_position }
                        if control.active
                            && remote_generation == control.generation =>
                    {
                            if options.block_switch_on_press {
                                // 等本轮本机可靠事件与运动采样处理完毕再判断, 不抢在按键前批准返回.
                                control.pending_return_request =
                                    Some((control.generation, edge_position));
                            } else {
                                sender_return_now(
                                    tx,
                                    platform,
                                    &local_layout,
                                    source_edge,
                                    edge_position,
                                    &mut control,
                                )?;
                            }
                        }
                    InputMessage::Deactivate { generation: remote_generation, edge_position }
                        if control.active && remote_generation == control.generation => {
                            control.recovery.recover_at(edge_position);
                            control.deactivate();
                            key_mapper.clear();
                        }
                    InputMessage::Heartbeat { generation: remote_generation }
                        if !control.active || remote_generation == control.generation => {
                        last_heartbeat = Instant::now();
                        if control.active
                            && remote_generation == control.generation
                            && !control.activation_confirmed
                        {
                            control.activation_confirmed = true;
                            tracing::info!(generation = control.generation, "对端已确认接管输入控制");
                        }
                    }
                    InputMessage::Heartbeat { .. }
                    | InputMessage::Deactivate { .. } => {}
                    InputMessage::Return { .. } => {}
                    InputMessage::Hello { .. } => {}
                    InputMessage::SecureDesktop { active } => {
                        if secure_desktop != active {
                            secure_desktop = active;
                            tracing::info!(secure_desktop, "对端安全桌面状态变化");
                        }
                        if active {
                            control.pending_return_request = None;
                        }
                    }
                    InputMessage::Proof { .. } => bail!("输入通道收到重复认证消息"),
                    _ => {}
                }
            }
            // 心跳和超时必须先于高频本机输入事件被轮询: 分支带 biased, 本机输入事件持续就绪时
            // 后面的分支会被饿住, 导致心跳停止发送和对端超时判定被无限推迟.
            _ = heartbeat.tick() => {
                enqueue_message(tx, InputMessage::Heartbeat { generation: control.generation })?;
            }
            _ = timeout_tick.tick() => {
                if control.active
                    && Instant::now().duration_since(last_heartbeat)
                        >= sender_heartbeat_timeout(control.activation_confirmed)
                {
                    let _ = platform.backend.set_capture(false);
                    bail!("输入辅助通道心跳超时");
                }
            }
            Some(event) = platform.events.recv() => {
                match event {
                    NativeEvent::Emergency => {
                        if control.active {
                            control.recovery.recover();
                            control.deactivate();
                            key_mapper.clear();
                            let _ = tx.try_send(InputMessage::Deactivate {
                                generation: control.generation,
                                edge_position: None,
                            });
                            tracing::info!(generation = control.generation, "重置热键已收回本机控制");
                        }
                        // 无论是否处于确认门槛, 用户按下热键都结束本次子流并由上层重建连接.
                        // 上层会清掉确认门槛, 因此重建后再次移至屏幕边缘即可重新控制.
                        platform.motion.take();
                        signals.request_reset();
                        tracing::info!(generation = control.generation, "用户请求重置输入流连接");
                        return Err(InputResetRequested.into());
                    }
                    NativeEvent::Key { usage, modifiers: _, down, repeat }
                        if control.active || options.block_switch_on_press => {
                        control.local_pressed.key(usage, down, repeat);
                        control.update_switch_pressed(down && !repeat);
                        if control.active
                            && let Some(mapped) = key_mapper.map_key(usage, down, repeat)
                        {
                            enqueue_message(tx, InputMessage::Key {
                                generation: control.generation,
                                usage: mapped.usage,
                                modifiers: mapped.modifiers,
                                down: mapped.down,
                                repeat: mapped.repeat,
                            })?;
                        }
                    }
                    NativeEvent::Button { button, down } => {
                        control.local_pressed.button(button, down);
                        control.update_switch_pressed(down);
                        if control.active {
                            enqueue_message(tx, InputMessage::Button {
                                generation: control.generation,
                                button,
                                down,
                            })?;
                        }
                    }
                    NativeEvent::Wheel { x, y, source, pixels } if control.active => {
                        let transform = |x, y| {
                            scroll_transformer.transform(
                                x,
                                y,
                                source,
                                local_platform,
                                remote_platform,
                                options.reverse_mouse_wheel,
                                options.reverse_trackpad,
                            )
                        };
                        // macOS 触控板 -> Windows: 转发像素级增量为高精度滚轮, 其余保持按行/格.
                        let precise = pixels.filter(|_| {
                            local_platform == InputPlatform::Macos
                                && remote_platform == InputPlatform::Windows
                        });
                        if let Some((pixel_x, pixel_y)) = precise {
                            let (pixel_x, pixel_y) = transform(pixel_x, pixel_y);
                            let (x, y) = precise_wheel.convert(pixel_x, pixel_y);
                            if x != 0 || y != 0 {
                                enqueue_message(tx, InputMessage::PreciseWheel {
                                    generation: control.generation,
                                    x,
                                    y,
                                })?;
                            }
                        } else {
                            let (x, y) = transform(x, y);
                            enqueue_message(tx, InputMessage::Wheel {
                                generation: control.generation,
                                x,
                                y,
                            })?;
                        }
                    }
                    NativeEvent::ReliableQueueOverflow => {
                        if control.active {
                            control.recovery.recover();
                            let _ = tx.try_send(InputMessage::Deactivate {
                                generation: control.generation,
                                edge_position: None,
                            });
                        }
                        bail!("本机输入可靠事件队列已满, 已停止远程控制");
                    }
                    NativeEvent::Failed(message) => {
                        bail!("本机输入捕获失败: {message}")
                    }
                    _ => {}
                }
            }
            _ = motion_tick.tick() => {
                if secure_input {
                    continue;
                }
                let sample = platform.motion.take();
                if let Some(guard) = &mut control.switch_guard {
                    guard.poll(Instant::now(), sample.updated);
                }
                if control.pending_return_request.is_some() {
                    finish_pending_sender_return(
                        tx,
                        platform,
                        &local_layout,
                        source_edge,
                        &mut control,
                    )?;
                }
                if control.active {
                    if sample.dx == 0 && sample.dy == 0 {
                        continue;
                    }
                    enqueue_message(tx, InputMessage::Motion {
                        generation: control.generation,
                        dx: sample.dx,
                        dy: sample.dy,
                    })?;
                } else if !require_manual_activation && Instant::now() >= control.cooldown_until {
                    let point = match (sample.position_updated, sample.position) {
                        (true, Some(point)) => point,
                        _ if sample.dx != 0 || sample.dy != 0 => {
                            platform.backend.cursor_position()?
                        }
                        _ => continue,
                    };
                    let activation_edge_position = sender_activation_edge_position(
                        &local_layout,
                        source_edge,
                        point,
                        sample.dx,
                        sample.dy,
                    );
                    let activation_ready = activation_edge_position.is_some();
                    if last_activation_ready != Some(activation_ready) {
                        tracing::info!(
                            point = ?point,
                            edge = ?source_edge,
                            activation_ready,
                            displays = ?local_layout.displays,
                            "输入发送端边缘判定状态变化"
                        );
                        last_activation_ready = Some(activation_ready);
                    }
                    if !activation_ready {
                        press_blocked = false;
                    }
                    if !motion_logged {
                        tracing::info!(
                            dx = sample.dx,
                            dy = sample.dy,
                            point = ?point,
                            edge = ?source_edge,
                            "输入发送端收到首次鼠标运动"
                        );
                        motion_logged = true;
                    }
                    if let Some(edge_position) = activation_edge_position {
                        let snapshot = if options.block_switch_on_press {
                            match platform.backend.refresh_pressed_state() {
                                Ok(snapshot) => snapshot,
                                Err(error) => {
                                    tracing::warn!(
                                        error = %error,
                                        "刷新本机按键状态失败, 使用事件累计状态"
                                    );
                                    platform.backend.snapshot()
                                }
                            }
                        } else {
                            platform.backend.snapshot()
                        };
                        if options.block_switch_on_press {
                            control.update_snapshot(&snapshot);
                            let blocked = !control.can_switch();
                            if blocked && !press_blocked {
                                let pressed = control.local_pressed.describe();
                                tracing::info!(
                                    point = ?point,
                                    edge = ?source_edge,
                                    pressed,
                                    "当前鼠标轨迹禁止切换, 需停止并完成冷却"
                                );
                            }
                            press_blocked = blocked;
                            if blocked {
                                continue;
                            }
                        }
                        control.generation = control.generation.wrapping_add(1).max(1);
                        let pressed = key_mapper.map_snapshot(&snapshot);
                        control.local_pressed = PressedState::from_snapshot(&snapshot);
                        control.pending_return_request = None;
                        enqueue_message(tx, InputMessage::Activate {
                            generation: control.generation,
                            source_edge,
                            edge_position,
                            pressed,
                        })?;
                        platform.backend.set_capture(true)?;
                        control.active = true;
                        control.signals.set_activity(true);
                        control.activation_confirmed = false;
                        last_heartbeat = Instant::now();
                        control.recovery.arm(edge_position);
                        tracing::info!(
                            generation = control.generation,
                            edge = ?source_edge,
                            point = ?point,
                            edge_position,
                            "鼠标已进入对端桌面"
                        );
                    }
                }
            }
            _ = overflow_poll.tick() => {
                platform.backend.health_check()?;
                let secure_input_active = platform.backend.secure_input_state();
                if secure_input_active != secure_input {
                    secure_input = secure_input_active;
                    if secure_input_active {
                        if control.active {
                            control.recovery.recover();
                            control.deactivate();
                            key_mapper.clear();
                            let _ = tx.try_send(InputMessage::Deactivate {
                                generation: control.generation,
                                edge_position: None,
                            });
                        }
                        tracing::warn!("macOS Secure Input 已启用, 输入同步已暂停");
                    } else {
                        last_activation_ready = None;
                        tracing::info!("macOS Secure Input 已关闭, 输入同步已恢复");
                    }
                }
                if platform.overflowed.load(std::sync::atomic::Ordering::Acquire) {
                    if control.active {
                        control.recovery.recover();
                        let _ = tx.try_send(InputMessage::Deactivate {
                            generation: control.generation,
                            edge_position: None,
                        });
                    }
                    bail!("本机输入可靠事件队列已满, 已停止远程控制");
                }
            }
            _ = pressed_poll.tick() => {
                if !options.block_switch_on_press {
                    continue;
                }
                control.refresh_pressed(platform);
            }
        }
    }
}

fn sender_activation_edge_position(
    layout: &super::DesktopLayout,
    edge: ScreenEdge,
    point: super::Point,
    dx: i32,
    dy: i32,
) -> Option<f32> {
    if layout.is_jump_zone_point(edge, point, JUMP_ZONE_SIZE) {
        Some(layout.normalized_edge_position(edge, point))
    } else {
        layout.crossed_outer_edge_position(edge, point, dx, dy)
    }
}

fn sender_heartbeat_timeout(activation_confirmed: bool) -> Duration {
    if activation_confirmed {
        HEARTBEAT_TIMEOUT
    } else {
        ACTIVATION_TIMEOUT
    }
}

struct SenderRecoveryGuard {
    backend: Arc<dyn platform::InputBackend>,
    layout: super::DesktopLayout,
    edge: ScreenEdge,
    edge_position: Option<f32>,
}

impl SenderRecoveryGuard {
    fn new(
        backend: Arc<dyn platform::InputBackend>,
        layout: super::DesktopLayout,
        edge: ScreenEdge,
    ) -> Self {
        Self {
            backend,
            layout,
            edge,
            edge_position: None,
        }
    }

    fn arm(&mut self, edge_position: f32) {
        self.edge_position = Some(edge_position);
    }

    fn disarm(&mut self) {
        self.edge_position = None;
    }

    fn recover(&mut self) {
        self.recover_at(None);
    }

    fn recover_at(&mut self, edge_position: Option<f32>) {
        let Some(edge_position) = edge_position.or(self.edge_position.take()) else {
            return;
        };
        let _ = restore_sender(&*self.backend, &self.layout, self.edge, edge_position);
    }
}

impl Drop for SenderRecoveryGuard {
    fn drop(&mut self) {
        self.recover();
    }
}

fn deactivate_sender(
    platform: &platform::PlatformHandle,
    layout: &super::DesktopLayout,
    edge: ScreenEdge,
    edge_position: f32,
) -> Result<()> {
    restore_sender(&*platform.backend, layout, edge, edge_position)
}

fn sender_return_now(
    tx: &mpsc::Sender<InputMessage>,
    platform: &platform::PlatformHandle,
    layout: &super::DesktopLayout,
    edge: ScreenEdge,
    edge_position: f32,
    control: &mut SenderControl,
) -> Result<()> {
    enqueue_message(
        tx,
        InputMessage::Return {
            generation: control.generation,
            edge_position,
        },
    )?;
    deactivate_sender(platform, layout, edge, edge_position)?;
    control.recovery.disarm();
    control.deactivate();
    tracing::info!(generation = control.generation, "控制已从对端返回本机");
    Ok(())
}

fn finish_pending_sender_return(
    tx: &mpsc::Sender<InputMessage>,
    platform: &platform::PlatformHandle,
    layout: &super::DesktopLayout,
    edge: ScreenEdge,
    control: &mut SenderControl,
) -> Result<()> {
    // 被阻断的边缘请求不留到冷却结束后自动执行, 避免光标早已移开却突然返回.
    if let Some((generation, edge_position)) = control.pending_return_request.take()
        && control.active
        && generation == control.generation
        && control.can_switch()
    {
        sender_return_now(tx, platform, layout, edge, edge_position, control)?;
    }
    Ok(())
}

fn restore_sender(
    backend: &dyn platform::InputBackend,
    layout: &super::DesktopLayout,
    edge: ScreenEdge,
    edge_position: f32,
) -> Result<()> {
    let target = layout.point_inside_edge(edge, edge_position, EDGE_INSET);
    let warp_result = backend.warp_cursor(target);
    backend.set_capture(false)?;
    warp_result
}

fn enqueue_message(tx: &mpsc::Sender<InputMessage>, message: InputMessage) -> Result<()> {
    tx.try_send(message).map_err(|err| match err {
        TrySendError::Full(_) => anyhow::anyhow!("输入辅助发送队列已满"),
        TrySendError::Closed(_) => anyhow::anyhow!("输入辅助发送队列已关闭"),
    })
}

#[cfg(any(test, feature = "input-receiver-mock"))]
pub(super) async fn run_receiver(
    incoming: &mut mpsc::Receiver<Result<InputMessage>>,
    incoming_motion: &IncomingMotion,
    tx: &mpsc::Sender<InputMessage>,
    platform: &mut platform::PlatformHandle,
    local_layout: super::DesktopLayout,
    options: &InputRuntimeOptions,
    foreground_captured: impl Fn() -> bool,
) -> Result<()> {
    let signals = InputSessionSignals::default();
    run_receiver_with_activity(
        incoming,
        incoming_motion,
        tx,
        platform,
        local_layout,
        options,
        foreground_captured,
        &signals,
    )
    .await
}
struct ReceiverActivity<'a>(&'a InputSessionSignals);
impl Drop for ReceiverActivity<'_> {
    fn drop(&mut self) {
        self.0.set_activity(false);
    }
}
#[allow(clippy::too_many_arguments)]
async fn run_receiver_with_activity(
    incoming: &mut mpsc::Receiver<Result<InputMessage>>,
    incoming_motion: &IncomingMotion,
    tx: &mpsc::Sender<InputMessage>,
    platform: &mut platform::PlatformHandle,
    local_layout: super::DesktopLayout,
    options: &InputRuntimeOptions,
    foreground_captured: impl Fn() -> bool,
    signals: &InputSessionSignals,
) -> Result<()> {
    let _activity = ReceiverActivity(signals);
    signals.set_activity(false);
    let mut generation = 0u64;
    let mut active = false;
    let mut return_edge = ScreenEdge::Left;
    let mut cursor = None;
    let (mut secure_desktop, mut secure_primary) = platform.backend.secure_desktop_state();
    let mut secure_input = false;
    let mut cursor_mode_active = match options.cursor_mode {
        CursorMode::Desktop => false,
        CursorMode::Auto => foreground_captured(),
        CursorMode::Game => true,
    };
    tracing::info!(
        game = cursor_mode_active,
        mode = ?options.cursor_mode,
        "接收端游戏光标模式初始状态"
    );
    let mut last_heartbeat = Instant::now();
    let mut timeout_tick = time::interval(HEARTBEAT_INTERVAL);
    timeout_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut overflow_poll = time::interval(OVERFLOW_POLL);
    let mut heartbeat = time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut motion_tick = time::interval(MOTION_INTERVAL);
    motion_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut monitor_tick = time::interval(GAME_MODE_POLL);
    monitor_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        signals.set_activity(active);
        tokio::select! {
            biased;
            _ = heartbeat.tick() => {
                enqueue_message(tx, InputMessage::Heartbeat { generation })?;
            }
            _ = timeout_tick.tick() => {
                if active && Instant::now().duration_since(last_heartbeat) >= HEARTBEAT_TIMEOUT {
                    platform.backend.release_all()?;
                    bail!("输入辅助通道心跳超时");
                }
            }
            _ = overflow_poll.tick() => {
                platform.backend.health_check()?;
                let secure_input_active = platform.backend.secure_input_state();
                if secure_input_active != secure_input {
                    secure_input = secure_input_active;
                    if secure_input_active {
                        if active {
                            let edge_position =
                                cursor.map(|point| local_layout.edge_position(return_edge, point));
                            if let Err(error) = platform.backend.release_all() {
                                tracing::warn!(error = %error, "暂停 Secure Input 时释放按键失败");
                            }
                            active = false;
                            cursor = None;
                            let _ = tx.try_send(InputMessage::Deactivate {
                                generation,
                                edge_position,
                            });
                        }
                        tracing::warn!("macOS Secure Input 已启用, 输入同步已暂停");
                    } else {
                        tracing::info!("macOS Secure Input 已关闭, 输入同步已恢复");
                    }
                }
                if platform.overflowed.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = platform.backend.release_all();
                    bail!("本机输入可靠事件队列已满, 已停止远程控制");
                }
            }
            _ = monitor_tick.tick() => {
                let mode = options.cursor_mode;
                if mode == CursorMode::Game {
                    if !cursor_mode_active {
                        tracing::info!("已启用游戏光标模式");
                    }
                    cursor_mode_active = true;
                    continue;
                }
                let captured = foreground_captured();
                let game = match mode {
                    CursorMode::Desktop => cursor_mode_active && captured,
                    CursorMode::Auto => captured,
                    CursorMode::Game => true,
                };
                if game == cursor_mode_active {
                    continue;
                }
                cursor_mode_active = game;
                if !game && active {
                    match platform.backend.cursor_position() {
                        Ok(point) => {
                            cursor = Some(point);
                            tracing::info!(
                                generation,
                                point = ?cursor,
                                "已切回桌面光标模式, 使用真实光标位置重新锚定"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                generation,
                                "切回桌面光标模式时无法读取真实位置, 保留原锚点"
                            );
                        }
                    }
                } else {
                    tracing::info!(
                        game,
                        foreground_cursor_captured = captured,
                        mode = ?mode,
                        "光标模式已切换"
                    );
                }
            }
            message = incoming.recv() => {
                let message = message.context("输入辅助读取任务已停止")??;
                match message {
                    InputMessage::Activate { generation: incoming_generation, source_edge, edge_position, pressed }
                        if !secure_input => {
                        if incoming_generation <= generation {
                            continue;
                        }
                        platform.backend.release_all()?;
                        generation = incoming_generation;
                        active = true;
                        return_edge = source_edge.opposite();
                        last_heartbeat = Instant::now();
                        if cursor_mode_active {
                            tracing::info!(
                                generation,
                                edge = ?return_edge,
                                "游戏光标模式接管, 跳过边缘定位"
                            );
                        } else if secure_desktop {
                            // 安全桌面期间窗口消息 warp 不可用, 跳过窗口定位,
                            // 用实际光标位置锚定并钳制到主屏.
                            let entry = local_layout.point_inside_edge(
                                return_edge,
                                edge_position,
                                EDGE_INSET,
                            );
                            let anchor = match platform.backend.cursor_position() {
                                Ok(point) => point,
                                Err(error) => {
                                    tracing::warn!(
                                        generation,
                                        error = %error,
                                        "安全桌面下无法读取实际光标位置, 回退到边缘入口"
                                    );
                                    entry
                                }
                            };
                            cursor = Some(clamp_secure_target(anchor, secure_primary));
                            tracing::info!(
                                generation,
                                point = ?cursor,
                                "安全桌面接管, 跳过窗口 warp, 使用实际光标位置锚定"
                            );
                        } else {
                            let entry = local_layout.point_inside_edge(
                                return_edge,
                                edge_position,
                                EDGE_INSET,
                            );
                            match platform.backend.warp_cursor(entry) {
                                Ok(()) => cursor = Some(entry),
                                Err(error) if foreground_captured() => {
                                    cursor_mode_active = true;
                                    tracing::warn!(
                                        generation,
                                        error = %error,
                                        "前台游戏锁定光标, 无法定位到边缘, 已切换游戏光标模式"
                                    );
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        apply_snapshot(&*platform.backend, &pressed)?;
                        enqueue_message(tx, InputMessage::Heartbeat { generation })?;
                        tracing::info!(generation, edge = ?return_edge, "开始接受对端控制");
                    }
                    InputMessage::Deactivate { generation: incoming_generation, .. }
                        if incoming_generation == generation => {
                        platform.backend.release_all()?;
                        active = false;
                        cursor = None;
                    }
                    InputMessage::Heartbeat { generation: incoming_generation } if incoming_generation == generation => {
                        last_heartbeat = Instant::now();
                    }
                    InputMessage::Heartbeat { .. } => {}
                    InputMessage::Return { generation: incoming_generation, .. }
                        if active && incoming_generation == generation => {
                            platform.backend.release_all()?;
                            active = false;
                            cursor = None;
                            tracing::info!(generation, "对端已批准返回, 控制已归还本机");
                    }
                    InputMessage::Key { generation: incoming_generation, usage, modifiers, down, repeat }
                        if active && incoming_generation == generation => {
                            platform.backend.inject_key(usage, modifiers, down, repeat)?;
                        }
                    InputMessage::Button { generation: incoming_generation, button, down }
                        if active && incoming_generation == generation => {
                            platform.backend.inject_button(button, down)?;
                        }
                    InputMessage::Wheel { generation: incoming_generation, x, y }
                        if active && incoming_generation == generation => {
                            platform.backend.inject_wheel(x, y)?;
                    }
                    InputMessage::PreciseWheel { generation: incoming_generation, x, y }
                        if active && incoming_generation == generation => {
                            platform.backend.inject_precise_wheel(x, y)?;
                    }
                    InputMessage::Motion { generation: incoming_generation, dx, dy }
                        if active && incoming_generation == generation => {
                            if cursor_mode_active {
                                platform.backend.inject_motion(dx, dy)?;
                            } else if let Some(edge_position) = apply_receiver_motion(
                                &*platform.backend,
                                &local_layout,
                                return_edge,
                                &mut cursor,
                                dx,
                                dy,
                                secure_primary,
                            )? {
                                enqueue_message(tx, InputMessage::ReturnRequest { generation, edge_position })?;
                            }
                    }
                    InputMessage::Proof { .. } => bail!("输入通道收到重复认证消息"),
                    InputMessage::Hello { .. } => {}
                    InputMessage::SecureDesktop { active } if secure_desktop != active => {
                        secure_desktop = active;
                        tracing::info!(secure_desktop, "对端安全桌面状态变化");
                    }
                    _ => {}
                }
            }
            _ = motion_tick.tick() => {
                if let Some(motion) = incoming_motion.take()
                    && active
                    && motion.generation == generation
                {
                    if cursor_mode_active {
                        platform.backend.inject_motion(motion.dx, motion.dy)?;
                    } else if let Some(edge_position) = apply_receiver_motion(
                        &*platform.backend,
                        &local_layout,
                        return_edge,
                        &mut cursor,
                        motion.dx,
                        motion.dy,
                        secure_primary,
                    )? {
                        enqueue_message(tx, InputMessage::ReturnRequest { generation, edge_position })?;
                    }
                }
            }
            Some(event) = platform.events.recv() => {
                match event {
                    NativeEvent::Emergency => {
                        if active {
                            platform.backend.release_all()?;
                            let edge_position =
                                cursor.map(|point| local_layout.edge_position(return_edge, point));
                            active = false;
                            cursor = None;
                            let _ = tx.try_send(InputMessage::Deactivate {
                                generation,
                                edge_position,
                            });
                            tracing::info!(generation, "接收端重置热键已停止远程控制");
                        }
                        // 释放消息已经排队, 结束本次子流并由上层重新建立连接.
                        signals.request_reset();
                        tracing::info!(generation, "用户请求重置输入流连接");
                        return Err(InputResetRequested.into());
                    }
                    NativeEvent::SecureDesktop {
                        active: secure,
                        primary,
                    } => {
                        secure_desktop = secure;
                        secure_primary = primary;
                        if secure {
                            if let Some(cursor) = cursor.as_mut()
                                && let Some(primary) = primary
                            {
                                *cursor = clamp_point(*cursor, primary);
                            }
                            tracing::info!(generation, "本机进入安全桌面, 保持远程控制");
                        } else {
                            if active && cursor.is_some() {
                                match platform.backend.cursor_position() {
                                    Ok(point) => cursor = Some(point),
                                    Err(error) => {
                                        // 桌面切换瞬间 GetCursorPos 可能暂时失败,
                                        // 保留原锚点并继续控制, 避免辅助连接被误杀.
                                        tracing::warn!(
                                            error = %error,
                                            generation,
                                            "离开安全桌面后暂时无法读取光标位置, 保留原锚点"
                                        );
                                    }
                                }
                            }
                            tracing::info!(generation, "本机已离开安全桌面, 重新锚定光标");
                        }
                        if active {
                            enqueue_message(tx, InputMessage::SecureDesktop { active: secure })?;
                        }
                    }
                    NativeEvent::ReliableQueueOverflow => {
                        bail!("本机重置热键事件队列已满")
                    }
                    NativeEvent::Failed(message) => {
                        bail!("本机输入注入后端失败: {message}")
                    }
                    _ => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_receiver_motion(
    backend: &dyn platform::InputBackend,
    layout: &super::DesktopLayout,
    return_edge: ScreenEdge,
    cursor: &mut Option<super::Point>,
    dx: i32,
    dy: i32,
    secure_primary: Option<DisplayRect>,
) -> Result<Option<f32>> {
    let point = cursor.context("输入接收端缺少逻辑光标位置")?;
    match receiver_motion(layout, return_edge, point, dx, dy) {
        ReceiverMotion::Return(edge_position) => {
            let target = layout.move_within_layout(point, dx, dy);
            backend.inject_cursor(target)?;
            *cursor = Some(target);
            Ok(Some(edge_position))
        }
        ReceiverMotion::Move(target) => {
            let target = clamp_secure_target(target, secure_primary);
            backend.inject_cursor(target)?;
            *cursor = Some(target);
            Ok(None)
        }
    }
}

fn clamp_secure_target(target: super::Point, primary: Option<DisplayRect>) -> super::Point {
    match primary {
        Some(primary) => clamp_point(target, primary),
        None => target,
    }
}

fn clamp_point(point: super::Point, primary: DisplayRect) -> super::Point {
    super::Point {
        x: point.x.clamp(primary.x, primary.right().saturating_sub(1)),
        y: point.y.clamp(primary.y, primary.bottom().saturating_sub(1)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ReceiverMotion {
    Move(super::Point),
    Return(f32),
}

fn receiver_motion(
    layout: &super::DesktopLayout,
    return_edge: ScreenEdge,
    point: super::Point,
    dx: i32,
    dy: i32,
) -> ReceiverMotion {
    if let Some(edge_position) = layout.crossed_outer_edge_position(return_edge, point, dx, dy) {
        ReceiverMotion::Return(edge_position)
    } else {
        ReceiverMotion::Move(layout.move_within_layout(point, dx, dy))
    }
}

fn apply_snapshot(backend: &dyn platform::InputBackend, snapshot: &KeySnapshot) -> Result<()> {
    for usage in &snapshot.usages {
        backend.inject_key(*usage, snapshot.modifiers, true, false)?;
    }
    for button in &snapshot.buttons {
        backend.inject_button(*button, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ACTIVATION_TIMEOUT, AbortOnDrop, EDGE_INSET, HEARTBEAT_TIMEOUT, IncomingMotion,
        PressedState, ReceiverMotion, SenderRecoveryGuard, describe_pressed, enqueue_message,
        receiver_motion, run_receiver, run_sender, sender_activation_edge_position,
        sender_heartbeat_timeout, spawn_input_reader,
    };
    use crate::input::platform::{InputBackend, MotionAccumulator, NativeEvent, PlatformHandle};
    use crate::input::protocol::{InputMessage, write_message};
    use crate::input::{
        DesktopLayout, DisplayRect, Hotkey, InputMode, InputPlatform, InputRuntimeOptions,
        KeyMappingConfig, KeySnapshot, ModifierMask, Point, ScreenEdge,
    };
    use anyhow::Result;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc;
    use tokio::time::{Duration, sleep, timeout};

    #[derive(Default)]
    struct FakeBackend {
        capture: Mutex<bool>,
        keyboard_capture: AtomicBool,
        warped: Mutex<Option<Point>>,
        warp_fail: AtomicBool,
        recovery_actions: Mutex<Vec<&'static str>>,
        pressed: Mutex<Option<KeySnapshot>>,
        motions: Mutex<Vec<(i32, i32)>>,
        secure_input: AtomicBool,
    }

    impl InputBackend for FakeBackend {
        fn secure_input_state(&self) -> bool {
            self.secure_input.load(Ordering::Acquire)
        }

        fn layout(&self) -> Result<DesktopLayout> {
            DesktopLayout::new(vec![DisplayRect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            }])
        }

        fn cursor_position(&self) -> Result<Point> {
            Ok(Point { x: 99, y: 50 })
        }

        fn snapshot(&self) -> KeySnapshot {
            self.pressed
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                })
        }

        fn set_capture(&self, active: bool) -> Result<()> {
            *self.capture.lock().unwrap() = active;
            self.recovery_actions.lock().unwrap().push("capture");
            Ok(())
        }

        fn set_keyboard_capture(&self, active: bool) -> Result<()> {
            self.keyboard_capture.store(active, Ordering::Release);
            Ok(())
        }

        fn warp_cursor(&self, point: Point) -> Result<()> {
            if self.warp_fail.load(Ordering::Acquire) {
                anyhow::bail!("无法移动光标");
            }
            *self.warped.lock().unwrap() = Some(point);
            self.recovery_actions.lock().unwrap().push("warp");
            Ok(())
        }

        fn inject_key(
            &self,
            _usage: u16,
            _modifiers: ModifierMask,
            _down: bool,
            _repeat: bool,
        ) -> Result<()> {
            Ok(())
        }

        fn inject_button(&self, _button: u8, _down: bool) -> Result<()> {
            Ok(())
        }

        fn inject_cursor(&self, _point: Point) -> Result<()> {
            Ok(())
        }

        fn inject_motion(&self, dx: i32, dy: i32) -> Result<()> {
            self.motions.lock().unwrap().push((dx, dy));
            Ok(())
        }

        fn inject_wheel(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }

        fn release_all(&self) -> Result<()> {
            self.recovery_actions.lock().unwrap().push("release");
            Ok(())
        }
    }

    #[test]
    fn sender_recovery_guard_restores_cursor_on_drop() {
        let backend = Arc::new(FakeBackend::default());
        *backend.capture.lock().unwrap() = true;
        let layout = backend.layout().unwrap();
        let mut guard = SenderRecoveryGuard::new(
            Arc::clone(&backend) as Arc<dyn InputBackend>,
            layout,
            ScreenEdge::Right,
        );
        guard.arm(0.5);
        drop(guard);
        assert!(!*backend.capture.lock().unwrap());
        assert_eq!(
            *backend.warped.lock().unwrap(),
            Some(Point {
                x: 100 - EDGE_INSET - 1,
                y: 50
            })
        );
        assert_eq!(
            *backend.recovery_actions.lock().unwrap(),
            vec!["warp", "capture"],
        );
    }

    #[test]
    fn sender_activates_when_outward_motion_crosses_the_edge() {
        let layout = DesktopLayout::new(vec![DisplayRect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        }])
        .unwrap();

        assert_eq!(
            sender_activation_edge_position(
                &layout,
                ScreenEdge::Right,
                Point { x: 97, y: 50 },
                4,
                0,
            ),
            Some(0.5),
        );
        assert_eq!(
            sender_activation_edge_position(
                &layout,
                ScreenEdge::Right,
                Point { x: 97, y: 50 },
                2,
                0,
            ),
            None,
        );
    }

    #[test]
    fn sender_uses_a_longer_timeout_until_activation_is_confirmed() {
        assert_eq!(sender_heartbeat_timeout(false), ACTIVATION_TIMEOUT);
        assert_eq!(sender_heartbeat_timeout(true), HEARTBEAT_TIMEOUT);
    }

    #[tokio::test]
    async fn input_writer_queue_rejects_overflow_without_waiting() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        enqueue_message(
            &tx,
            crate::input::protocol::InputMessage::Heartbeat { generation: 1 },
        )
        .unwrap();
        assert!(
            enqueue_message(
                &tx,
                crate::input::protocol::InputMessage::Heartbeat { generation: 1 },
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn sender_keeps_heartbeating_while_local_events_stay_ready() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (events_tx, events) = mpsc::channel(64);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (_incoming_tx, mut incoming) = mpsc::channel(1);
        let (outgoing, mut messages) = mpsc::channel(64);
        let options = test_input_options(ScreenEdge::Left);
        // 未激活时本机按键事件只累计本地状态, 不产生远端消息, 因此这里只统计心跳.
        let flood = tokio::spawn(async move {
            let mut sent = 0u32;
            while events_tx
                .send(NativeEvent::Button {
                    button: 1,
                    down: false,
                })
                .await
                .is_ok()
            {
                sent += 1;
                if sent.is_multiple_of(8) {
                    tokio::task::yield_now().await;
                }
            }
        });
        let sender = tokio::spawn(async move {
            run_sender(
                &mut incoming,
                &outgoing,
                &mut platform,
                layout,
                ScreenEdge::Left,
                InputPlatform::current(),
                &options,
            )
            .await
        });
        let heartbeats = timeout(Duration::from_millis(1500), async {
            let mut count = 0u32;
            while count < 2 {
                if let InputMessage::Heartbeat { .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    count += 1;
                }
            }
            count
        })
        .await
        .expect("本机输入事件持续就绪时, 心跳仍须按间隔发送");
        assert_eq!(heartbeats, 2);
        flood.abort();
        sender.abort();
        let _ = sender.await;
    }

    #[tokio::test]
    async fn sender_activates_from_a_zero_delta_edge_position_update() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion: Arc::clone(&motion),
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (_incoming_tx, mut incoming) = mpsc::channel(1);
        let (outgoing, mut messages) = mpsc::channel(8);
        motion.add_at(0, 0, Point { x: 0, y: 50 });
        let input_options = test_input_options(ScreenEdge::Left);

        let task = tokio::spawn(async move {
            run_sender(
                &mut incoming,
                &outgoing,
                &mut platform,
                layout.clone(),
                ScreenEdge::Left,
                InputPlatform::current(),
                &input_options,
            )
            .await
        });
        let edge_position = timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Activate { edge_position, .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    break edge_position;
                }
            }
        })
        .await
        .expect("sender 应处理零 delta 的边缘坐标更新");

        assert_eq!(edge_position, 0.5);
        assert!(*backend.capture.lock().unwrap());
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn switched_sender_waits_and_hotkey_requests_input_reset() {
        let backend = Arc::new(FakeBackend::default()); let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default()); let (events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle { backend: Arc::clone(&backend) as Arc<dyn InputBackend>, events, motion: Arc::clone(&motion), overflowed: Arc::new(AtomicBool::new(false)), failed: Arc::new(AtomicBool::new(false)) };
        let (_incoming_tx, mut incoming) = mpsc::channel(1); let (outgoing, mut messages) = mpsc::channel(8);
        let options = test_input_options(ScreenEdge::Left); motion.add_at(0, 0, Point { x: 0, y: 50 });
        let reset = Arc::new(AtomicBool::new(false));
        let signals = super::InputSessionSignals::with_reset(None, Some(Arc::clone(&reset)));
        let task = tokio::spawn(async move { super::run_sender_with_activity(&mut incoming, &outgoing, &mut platform, layout, ScreenEdge::Left, InputPlatform::current(), &options, &signals, true).await });
        async fn activation(messages: &mut mpsc::Receiver<InputMessage>) { loop { if matches!(messages.recv().await.unwrap(), InputMessage::Activate { .. }) { return; } } }
        // 确认门槛未解除前, 边缘动作和残留坐标都不能激活.
        assert!(timeout(Duration::from_millis(40), activation(&mut messages)).await.is_err());
        assert!(!*backend.capture.lock().unwrap());
        motion.add_at(5, 0, Point { x: 0, y: 50 });
        assert!(timeout(Duration::from_millis(20), activation(&mut messages)).await.is_err());
        events_tx.send(NativeEvent::Emergency).await.unwrap();
        let session = timeout(Duration::from_secs(1), task).await.expect("重置热键应结束发送端");
        assert!(session.expect("发送端任务不应 panic").is_err(), "重置热键应返回重建请求");
        assert!(reset.load(Ordering::Acquire));
        assert!(!*backend.capture.lock().unwrap());
    }

    struct SwitchTestSender {
        backend: Arc<FakeBackend>,
        motion: Arc<MotionAccumulator>,
        events: mpsc::Sender<NativeEvent>,
        incoming: mpsc::Sender<Result<InputMessage>>,
        messages: mpsc::Receiver<InputMessage>,
        task: tokio::task::JoinHandle<Result<()>>,
    }

    impl SwitchTestSender {
        fn start(block_switch_on_press: bool) -> Self {
            let backend = Arc::new(FakeBackend::default());
            let layout = backend.layout().unwrap();
            let motion = Arc::new(MotionAccumulator::default());
            let (events_tx, events) = mpsc::channel(8);
            let mut platform = PlatformHandle {
                backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
                events,
                motion: Arc::clone(&motion),
                overflowed: Arc::new(AtomicBool::new(false)),
                failed: Arc::new(AtomicBool::new(false)),
            };
            let (incoming_tx, mut incoming) = mpsc::channel(8);
            let (outgoing, messages) = mpsc::channel(64);
            let mut options = test_input_options(ScreenEdge::Left);
            options.block_switch_on_press = block_switch_on_press;
            let task = tokio::spawn(async move {
                run_sender(
                    &mut incoming,
                    &outgoing,
                    &mut platform,
                    layout,
                    ScreenEdge::Left,
                    InputPlatform::current(),
                    &options,
                )
                .await
            });
            Self { backend, motion, events: events_tx, incoming: incoming_tx, messages, task }
        }

        async fn tick(&self, moved: bool) {
            if moved {
                self.motion.add_at(-2, 0, Point { x: 0, y: 50 });
            }
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
            assert!(!self.task.is_finished(), "发送端不应提前退出");
        }

        async fn stop_motion(&self) {
            tokio::time::advance(Duration::from_millis(60)).await;
            tokio::task::yield_now().await;
        }

        fn drain(&mut self) -> Vec<InputMessage> {
            let mut messages = Vec::new();
            while let Ok(message) = self.messages.try_recv() {
                messages.push(message);
            }
            messages
        }

        fn assert_no_switch(&mut self) {
            assert!(self.drain().iter().all(|message| !matches!(
                message,
                InputMessage::Activate { .. } | InputMessage::Return { .. }
            )));
        }

        async fn request_return(&self) {
            self.incoming.send(Ok(InputMessage::ReturnRequest {
                generation: 1,
                edge_position: 0.5,
            })).await.unwrap();
        }

        async fn shutdown(self) {
            self.task.abort();
            let _ = self.task.await;
            assert!(!self.backend.keyboard_capture.load(Ordering::Acquire));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sender_blocks_the_whole_trajectory_after_a_short_key_or_button_press() {
        let key = |down| NativeEvent::Key {
            usage: 0x04, modifiers: ModifierMask::default(), down, repeat: false,
        };
        for (down, up) in [
            (key(true), key(false)),
            (NativeEvent::Button { button: 1, down: true }, NativeEvent::Button { button: 1, down: false }),
        ] {
            let mut sender = SwitchTestSender::start(true);
            // 按键发生在屏幕内部, 且按下和松开都在下一次快照轮询前完成.
            sender.motion.add_at(1, 0, Point { x: 50, y: 50 });
            sender.tick(false).await;
            assert!(sender.backend.keyboard_capture.load(Ordering::Acquire));
            sender.events.send(down).await.unwrap();
            sender.events.send(up).await.unwrap();
            for _ in 0..50 {
                sender.tick(true).await;
                sender.assert_no_switch();
            }
            assert!(!*sender.backend.capture.lock().unwrap());

            // 先停止一次才开始冷却. 恢复连续移动不延长这次冷却.
            sender.stop_motion().await;
            for _ in 0..29 {
                sender.tick(true).await;
                sender.assert_no_switch();
            }
            sender.tick(true).await;
            assert!(sender.drain().iter().any(|message| matches!(message, InputMessage::Activate { .. })));
            assert!(*sender.backend.capture.lock().unwrap());
            sender.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sender_preserves_pressed_activation_when_switch_guard_is_disabled() {
        let mut sender = SwitchTestSender::start(false);
        *sender.backend.pressed.lock().unwrap() = Some(KeySnapshot {
            usages: vec![0x04], modifiers: ModifierMask::default(), buttons: vec![1],
        });
        sender.events.send(NativeEvent::Button { button: 1, down: true }).await.unwrap();
        sender.tick(true).await;
        assert!(sender.drain().iter().any(|message| matches!(
            message,
            InputMessage::Activate { pressed, .. } if pressed.buttons == vec![1]
        )));
        assert!(!sender.backend.keyboard_capture.load(Ordering::Acquire));
        sender.shutdown().await;
    }

    #[tokio::test]
    async fn sender_pauses_and_resumes_when_secure_input_changes() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion: Arc::clone(&motion),
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (_incoming_tx, mut incoming) = mpsc::channel(1);
        let (outgoing, mut messages) = mpsc::channel(8);
        let input_options = test_input_options(ScreenEdge::Right);

        let task = tokio::spawn(async move {
            run_sender(
                &mut incoming,
                &outgoing,
                &mut platform,
                layout.clone(),
                ScreenEdge::Right,
                InputPlatform::current(),
                &input_options,
            )
            .await
        });

        motion.add_at(4, 0, Point { x: 97, y: 50 });
        timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Activate { .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    break;
                }
            }
        })
        .await
        .expect("sender 应正常激活");
        assert!(*backend.capture.lock().unwrap());

        backend.secure_input.store(true, Ordering::Release);
        timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Deactivate { .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    break;
                }
            }
        })
        .await
        .expect("Secure Input 应触发 Deactivate");
        assert!(!*backend.capture.lock().unwrap());

        backend.secure_input.store(false, Ordering::Release);
        sleep(Duration::from_millis(350)).await;
        motion.add_at(4, 0, Point { x: 97, y: 50 });
        timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Activate { .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    break;
                }
            }
        })
        .await
        .expect("Secure Input 结束后 sender 应恢复激活");
        assert!(*backend.capture.lock().unwrap());

        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn receiver_pauses_and_resumes_when_secure_input_changes() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let incoming_motion = Arc::new(IncomingMotion::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion: Arc::clone(&motion),
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(8);
        let (outgoing, mut messages) = mpsc::channel(8);
        let mut input_options = test_input_options(ScreenEdge::Right);
        input_options.mode = InputMode::Receive;
        input_options.cursor_mode = super::CursorMode::Game;

        let task = tokio::spawn(async move {
            run_receiver(
                &mut incoming,
                &incoming_motion,
                &outgoing,
                &mut platform,
                layout.clone(),
                &input_options,
                || false,
            )
            .await
        });

        incoming_tx
            .send(Ok(InputMessage::Activate {
                generation: 1,
                source_edge: ScreenEdge::Left,
                edge_position: 0.5,
                pressed: KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                },
            }))
            .await
            .unwrap();
        incoming_tx
            .send(Ok(InputMessage::Motion {
                generation: 1,
                dx: 5,
                dy: 0,
            }))
            .await
            .unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                if backend.motions.lock().unwrap().contains(&(5, 0)) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("receiver 应接受对端控制");

        backend.secure_input.store(true, Ordering::Release);
        timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Deactivate { .. } =
                    messages.recv().await.expect("receiver 不应提前停止")
                {
                    break;
                }
            }
        })
        .await
        .expect("Secure Input 应触发 receiver 返回控制");
        incoming_tx
            .send(Ok(InputMessage::Motion {
                generation: 1,
                dx: 3,
                dy: 0,
            }))
            .await
            .unwrap();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(backend.motions.lock().unwrap().len(), 1);

        backend.secure_input.store(false, Ordering::Release);
        sleep(Duration::from_millis(100)).await;
        incoming_tx
            .send(Ok(InputMessage::Activate {
                generation: 2,
                source_edge: ScreenEdge::Left,
                edge_position: 0.5,
                pressed: KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                },
            }))
            .await
            .unwrap();
        incoming_tx
            .send(Ok(InputMessage::Motion {
                generation: 2,
                dx: 7,
                dy: 0,
            }))
            .await
            .unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                if backend.motions.lock().unwrap().len() >= 2 {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Secure Input 结束后 receiver 应恢复接受控制");

        task.abort();
        let _ = task.await;
    }

    fn test_input_options(edge: ScreenEdge) -> InputRuntimeOptions {
        InputRuntimeOptions {
            mode: InputMode::Send,
            path: synly_core::transport::routing::PathPolicy::PreferBluetooth,
            edge,
            hotkey: Hotkey::DEFAULT.parse().unwrap(),
            reverse_mouse_wheel: false,
            reverse_trackpad: false,
            native_scroll_macos_to_windows: false,
            native_scroll_windows_to_macos: false,
            block_switch_on_press: false,
            filter_app_events: false,
            keep_awake: true,
            key_mapping: KeyMappingConfig::default(),
            cursor_mode: super::CursorMode::Desktop,
        }
    }

    #[test]
    fn pressed_state_tracks_down_up_and_ignores_repeats() {
        let mut pressed = PressedState::default();
        pressed.key(0x04, true, true);
        assert!(pressed.is_empty());
        pressed.key(0x04, true, false);
        assert!(!pressed.is_empty());
        pressed.key(0x04, false, false);
        assert!(pressed.is_empty());
        pressed.button(1, true);
        assert!(!pressed.is_empty());
        pressed.button(1, false);
        assert!(pressed.is_empty());
        let from_snapshot = PressedState::from_snapshot(&KeySnapshot {
            usages: vec![0x04],
            modifiers: ModifierMask::default(),
            buttons: vec![1],
        });
        assert!(!from_snapshot.is_empty());
    }

    #[test]
    fn describe_pressed_lists_key_and_button_names() {
        assert_eq!(
            describe_pressed(&[0x04, 0xe1], &[1, 3]),
            "keys=a,left_shift buttons=left,right"
        );
        assert_eq!(describe_pressed(&[], &[]), "none");
    }

    #[tokio::test]
    async fn receiver_acknowledges_activation_before_motion_pressure() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(256);
        let incoming_motion = Arc::new(IncomingMotion::default());
        let (outgoing, mut messages) = mpsc::channel(16);
        incoming_tx
            .send(Ok(InputMessage::Activate {
                generation: 7,
                source_edge: ScreenEdge::Right,
                edge_position: 0.5,
                pressed: KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                },
            }))
            .await
            .unwrap();
        for _ in 0..200 {
            incoming_motion.push(7, 1, 0);
        }
        let activity = Arc::new(AtomicBool::new(false));
        let receiver_activity = Arc::clone(&activity);
        let signals = super::InputSessionSignals::activity(Some(receiver_activity));
        let task = tokio::spawn(async move {
            super::run_receiver_with_activity(
                &mut incoming,
                &incoming_motion,
                &outgoing,
                &mut platform,
                layout,
                &test_input_options(ScreenEdge::Left),
                || false,
                &signals,
            )
            .await
        });
        timeout(Duration::from_secs(1), async {
            loop {
                if matches!(
                    messages.recv().await,
                    Some(InputMessage::Heartbeat { generation: 7 })
                ) {
                    break;
                }
            }
        })
        .await
        .expect("接收端应在持续运动前确认新的 generation");
        assert!(activity.load(Ordering::Acquire));
        task.abort();
        let _ = task.await;
        assert!(!activity.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn receiver_requests_return_at_edge_and_waits_for_approval() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(256);
        let incoming_motion = Arc::new(IncomingMotion::default());
        let (outgoing, mut messages) = mpsc::channel(16);
        incoming_tx
            .send(Ok(InputMessage::Activate {
                generation: 7,
                source_edge: ScreenEdge::Right,
                edge_position: 0.5,
                pressed: KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                },
            }))
            .await
            .unwrap();

        let incoming_motion_for_task = Arc::clone(&incoming_motion);
        let task = tokio::spawn(async move {
            run_receiver(
                &mut incoming,
                &incoming_motion_for_task,
                &outgoing,
                &mut platform,
                layout,
                &test_input_options(ScreenEdge::Left),
                || false,
            )
            .await
        });

        // 等待接收端确认激活并安置光标.
        timeout(Duration::from_secs(1), async {
            loop {
                if matches!(
                    messages.recv().await,
                    Some(InputMessage::Heartbeat { generation: 7 })
                ) {
                    break;
                }
            }
        })
        .await
        .expect("接收端应确认激活");

        // 到达返回边缘: 应发送 ReturnRequest 而非自行返回.
        for _ in 0..200 {
            incoming_motion.push(7, -1, 0);
        }
        let edge_position = timeout(Duration::from_secs(1), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::ReturnRequest {
                        generation: 7,
                        edge_position,
                    }) => break edge_position,
                    Some(InputMessage::Return { .. }) => panic!("接收端不应自行返回"),
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await
        .expect("接收端应请求返回");
        assert_eq!(edge_position, 0.5);

        // 未获批准前保持接受控制: 不应出现 Return.
        for _ in 0..200 {
            incoming_motion.push(7, -1, 0);
        }
        let not_returned = timeout(Duration::from_millis(300), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::Return { .. }) => panic!("未获批准前不应返回"),
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await;
        assert!(not_returned.is_err(), "未获批准前应保持接受控制");

        // 对端批准返回后释放控制, 不再处理对端运动.
        incoming_tx
            .send(Ok(InputMessage::Return {
                generation: 7,
                edge_position: 0.5,
            }))
            .await
            .unwrap();
        for _ in 0..200 {
            incoming_motion.push(7, -1, 0);
        }
        let released = timeout(Duration::from_millis(300), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::ReturnRequest { .. }) => {
                        panic!("返回后不应再处理对端运动")
                    }
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await;
        assert!(released.is_err(), "返回后应停止接受控制");

        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn receiver_game_mode_injects_relative_motion_without_edge_return() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(256);
        let incoming_motion = Arc::new(IncomingMotion::default());
        let (outgoing, mut messages) = mpsc::channel(16);
        let mut options = test_input_options(ScreenEdge::Left);
        options.cursor_mode = super::CursorMode::Game;
        incoming_tx
            .send(Ok(InputMessage::Activate {
                generation: 7,
                source_edge: ScreenEdge::Right,
                edge_position: 0.5,
                pressed: KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                },
            }))
            .await
            .unwrap();

        let incoming_motion_for_task = Arc::clone(&incoming_motion);
        let task = tokio::spawn(async move {
            run_receiver(
                &mut incoming,
                &incoming_motion_for_task,
                &outgoing,
                &mut platform,
                layout,
                &options,
                || false,
            )
            .await
        });

        // 游戏模式下连续运动应直接相对注入, 不维护绝对光标, 也不产生边缘返回请求.
        for _ in 0..500 {
            incoming_motion.push(7, -3, 2);
        }
        let no_return = timeout(Duration::from_millis(300), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::ReturnRequest { .. }) => {
                        panic!("游戏模式不应请求边缘返回")
                    }
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await;
        assert!(no_return.is_err(), "游戏模式应持续接受控制");
        assert!(
            !backend.motions.lock().unwrap().is_empty(),
            "游戏模式应注入相对移动"
        );
        assert!(
            backend.warped.lock().unwrap().is_none(),
            "游戏模式接管不应 warp 光标"
        );

        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn receiver_falls_back_to_game_mode_when_warp_blocked_by_cursor_capture() {
        let backend = Arc::new(FakeBackend::default());
        backend.warp_fail.store(true, Ordering::Release);
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(256);
        let incoming_motion = Arc::new(IncomingMotion::default());
        let (outgoing, mut messages) = mpsc::channel(16);
        let options = test_input_options(ScreenEdge::Left);
        let captured = Arc::new(AtomicBool::new(true));
        incoming_tx
            .send(Ok(InputMessage::Activate {
                generation: 7,
                source_edge: ScreenEdge::Right,
                edge_position: 0.5,
                pressed: KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                },
            }))
            .await
            .unwrap();

        let incoming_motion_for_task = Arc::clone(&incoming_motion);
        let captured_for_task = Arc::clone(&captured);
        let task = tokio::spawn(async move {
            run_receiver(
                &mut incoming,
                &incoming_motion_for_task,
                &outgoing,
                &mut platform,
                layout,
                &options,
                move || captured_for_task.load(Ordering::Acquire),
            )
            .await
        });

        timeout(Duration::from_secs(1), async {
            loop {
                if matches!(
                    messages.recv().await,
                    Some(InputMessage::Heartbeat { generation: 7 })
                ) {
                    break;
                }
            }
        })
        .await
        .expect("接收端应确认激活");

        // warp 被游戏锁定后应降级为游戏光标模式, 运动直接相对注入.
        for _ in 0..500 {
            incoming_motion.push(7, -3, 2);
        }
        let no_return = timeout(Duration::from_millis(300), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::ReturnRequest { .. }) => {
                        panic!("游戏模式不应请求边缘返回")
                    }
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await;
        assert!(no_return.is_err(), "warp 失败后应保持游戏光标模式");
        assert!(
            !backend.motions.lock().unwrap().is_empty(),
            "warp 失败后应注入相对移动"
        );

        // Desktop 配置下 warp 被锁只是临时切到游戏模式, 捕获结束后应恢复桌面模式并保持控制.
        incoming_tx
            .send(Ok(InputMessage::Heartbeat { generation: 7 }))
            .await
            .unwrap();
        captured.store(false, Ordering::Release);
        sleep(Duration::from_millis(550)).await;
        incoming_tx
            .send(Ok(InputMessage::Heartbeat { generation: 7 }))
            .await
            .unwrap();
        incoming_motion.push(7, -100, 0);
        let edge_position = timeout(Duration::from_millis(800), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::ReturnRequest {
                        generation: 7,
                        edge_position,
                    }) => break edge_position,
                    Some(InputMessage::Deactivate { .. }) => {
                        panic!("捕获结束后不应释放控制")
                    }
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await
        .expect("捕获结束后应恢复桌面光标模式");
        assert_eq!(edge_position, 0.5);

        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn receiver_switches_to_desktop_when_cursor_capture_lost() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(1);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(256);
        let incoming_motion = Arc::new(IncomingMotion::default());
        let (outgoing, mut messages) = mpsc::channel(16);
        let mut options = test_input_options(ScreenEdge::Left);
        options.cursor_mode = super::CursorMode::Auto;
        let captured = Arc::new(AtomicBool::new(false));
        incoming_tx
            .send(Ok(InputMessage::Activate {
                generation: 7,
                source_edge: ScreenEdge::Right,
                edge_position: 0.5,
                pressed: KeySnapshot {
                    usages: Vec::new(),
                    modifiers: ModifierMask::default(),
                    buttons: Vec::new(),
                },
            }))
            .await
            .unwrap();

        let incoming_motion_for_task = Arc::clone(&incoming_motion);
        let captured_for_task = Arc::clone(&captured);
        let task = tokio::spawn(async move {
            run_receiver(
                &mut incoming,
                &incoming_motion_for_task,
                &outgoing,
                &mut platform,
                layout,
                &options,
                move || captured_for_task.load(Ordering::Acquire),
            )
            .await
        });

        timeout(Duration::from_secs(1), async {
            loop {
                if matches!(
                    messages.recv().await,
                    Some(InputMessage::Heartbeat { generation: 7 })
                ) {
                    break;
                }
            }
        })
        .await
        .expect("接收端应确认激活");

        // 先建立一段桌面逻辑光标, 再进入游戏捕获, 最后切回桌面时必须以真实位置重新锚定.
        incoming_motion.push(7, 10, 0);
        sleep(Duration::from_millis(50)).await;
        captured.store(true, Ordering::Release);
        sleep(Duration::from_millis(550)).await;
        incoming_tx
            .send(Ok(InputMessage::Heartbeat { generation: 7 }))
            .await
            .unwrap();
        captured.store(false, Ordering::Release);
        sleep(Duration::from_millis(550)).await;
        incoming_tx
            .send(Ok(InputMessage::Heartbeat { generation: 7 }))
            .await
            .unwrap();

        // 若还保留旧逻辑锚点, -30 会误触发返回; 真实锚点 (99, 50) 下仍应继续移动.
        incoming_motion.push(7, -30, 0);
        let no_premature_return = timeout(Duration::from_millis(300), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::ReturnRequest { .. }) => {
                        panic!("切回桌面模式后不应使用旧逻辑锚点")
                    }
                    Some(InputMessage::Deactivate { .. }) => {
                        panic!("捕获状态结束后不应释放控制")
                    }
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await;
        assert!(no_premature_return.is_err(), "应继续使用真实光标锚点");

        // 从真实锚点越过返回边时正常请求返回.
        incoming_motion.push(7, -100, 0);
        let edge_position = timeout(Duration::from_millis(800), async {
            loop {
                match messages.recv().await {
                    Some(InputMessage::ReturnRequest {
                        generation: 7,
                        edge_position,
                    }) => break edge_position,
                    Some(InputMessage::Deactivate { .. }) => {
                        panic!("捕获状态结束后不应发送 Deactivate")
                    }
                    Some(_) => {}
                    None => panic!("接收端不应提前停止"),
                }
            }
        })
        .await
        .expect("桌面模式应继续处理绝对移动");
        assert_eq!(edge_position, 0.5);

        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn sender_returns_immediately_when_requested_and_option_disabled() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(8);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion: Arc::clone(&motion),
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(8);
        let (outgoing, mut messages) = mpsc::channel(16);
        motion.add_at(4, 0, Point { x: 97, y: 50 });
        let input_options = test_input_options(ScreenEdge::Right);

        let task = tokio::spawn(async move {
            run_sender(
                &mut incoming,
                &outgoing,
                &mut platform,
                layout.clone(),
                ScreenEdge::Right,
                InputPlatform::current(),
                &input_options,
            )
            .await
        });

        timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Activate { generation, .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    assert_eq!(generation, 1);
                    break;
                }
            }
        })
        .await
        .expect("sender 应激活");

        // 对端请求返回: 选项关闭时应立即批准并恢复本机.
        incoming_tx
            .send(Ok(InputMessage::ReturnRequest {
                generation: 1,
                edge_position: 0.5,
            }))
            .await
            .unwrap();
        let edge_position = timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Return { edge_position, .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    break edge_position;
                }
            }
        })
        .await
        .expect("应批准对端返回");
        assert_eq!(edge_position, 0.5);
        assert!(!*backend.capture.lock().unwrap());

        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn sender_restores_at_receiver_reported_edge_position_on_deactivate() {
        let backend = Arc::new(FakeBackend::default());
        let layout = backend.layout().unwrap();
        let motion = Arc::new(MotionAccumulator::default());
        let (_events_tx, events) = mpsc::channel(8);
        let mut platform = PlatformHandle {
            backend: Arc::clone(&backend) as Arc<dyn InputBackend>,
            events,
            motion: Arc::clone(&motion),
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let (incoming_tx, mut incoming) = mpsc::channel(8);
        let (outgoing, mut messages) = mpsc::channel(16);
        motion.add_at(4, 0, Point { x: 97, y: 50 });
        let input_options = test_input_options(ScreenEdge::Right);

        let task = tokio::spawn(async move {
            run_sender(
                &mut incoming,
                &outgoing,
                &mut platform,
                layout.clone(),
                ScreenEdge::Right,
                InputPlatform::current(),
                &input_options,
            )
            .await
        });

        timeout(Duration::from_secs(1), async {
            loop {
                if let InputMessage::Activate { generation, .. } =
                    messages.recv().await.expect("sender 不应提前停止")
                {
                    assert_eq!(generation, 1);
                    break;
                }
            }
        })
        .await
        .expect("sender 应激活");

        incoming_tx
            .send(Ok(InputMessage::Deactivate {
                generation: 1,
                edge_position: Some(0.75),
            }))
            .await
            .unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                if !*backend.capture.lock().unwrap() && backend.warped.lock().unwrap().is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("应使用接收端报告的位置恢复本机");
        assert_eq!(
            *backend.warped.lock().unwrap(),
            Some(Point { x: 91, y: 75 })
        );
        assert!(!*backend.capture.lock().unwrap());

        task.abort();
        let _ = task.await;
    }

    #[tokio::test(start_paused = true)]
    async fn sender_return_requires_stop_and_cooldown_and_discards_blocked_requests() {
        let mut sender = SwitchTestSender::start(true);
        sender.tick(true).await;
        assert!(sender.drain().iter().any(|message| matches!(message, InputMessage::Activate { generation: 1, .. })));

        *sender.backend.pressed.lock().unwrap() = Some(KeySnapshot {
            usages: Vec::new(), modifiers: ModifierMask::default(), buttons: vec![1],
        });
        sender.events.send(NativeEvent::Button { button: 1, down: true }).await.unwrap();
        for _ in 0..40 {
            sender.request_return().await;
            sender.tick(true).await;
            sender.assert_no_switch();
        }

        // 松开后仍沿同一轨迹移动, 即使多次请求返回也不能获准.
        *sender.backend.pressed.lock().unwrap() = None;
        sender.events.send(NativeEvent::Button { button: 1, down: false }).await.unwrap();
        for _ in 0..40 {
            sender.request_return().await;
            sender.tick(true).await;
            sender.assert_no_switch();
        }
        sender.stop_motion().await;
        for _ in 0..29 {
            sender.request_return().await;
            sender.tick(true).await;
            sender.assert_no_switch();
        }

        // 冷却结束不会执行之前被阻断的请求, 必须有新的边缘请求.
        sender.tick(true).await;
        sender.assert_no_switch();
        assert!(*sender.backend.capture.lock().unwrap());
        sender.request_return().await;
        sender.tick(true).await;
        assert!(sender.drain().iter().any(|message| matches!(message, InputMessage::Return { generation: 1, .. })));
        assert!(!*sender.backend.capture.lock().unwrap());
        sender.shutdown().await;
    }

    #[tokio::test]
    async fn input_reader_keeps_frame_alignment_across_select_cancellation() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let (mut incoming, _motion, reader_task) = spawn_input_reader(reader);
        let expected = crate::input::protocol::InputMessage::Heartbeat { generation: 9 };
        let bytes = bincode::serialize(&expected).unwrap();
        let write_task = tokio::spawn(async move {
            writer.write_u32(bytes.len() as u32).await.unwrap();
            writer.write_all(&bytes[..1]).await.unwrap();
            sleep(Duration::from_millis(20)).await;
            writer.write_all(&bytes[1..]).await.unwrap();
        });

        tokio::select! {
            _ = sleep(Duration::from_millis(1)) => {}
            _ = incoming.recv() => panic!("分片帧不应提前完成"),
        }
        let actual = timeout(Duration::from_secs(1), incoming.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(actual, expected);

        write_task.await.unwrap();
        reader_task.abort();
        let _ = reader_task.await;
    }

    #[tokio::test]
    async fn input_reader_prioritizes_heartbeat_over_motion_pressure() {
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let (mut incoming, motion, reader_task) = spawn_input_reader(reader);
        let write_task = tokio::spawn(async move {
            write_message(
                &mut writer,
                &InputMessage::Activate {
                    generation: 5,
                    source_edge: ScreenEdge::Right,
                    edge_position: 0.5,
                    pressed: KeySnapshot {
                        usages: Vec::new(),
                        modifiers: ModifierMask::default(),
                        buttons: Vec::new(),
                    },
                },
            )
            .await
            .unwrap();
            for _ in 0..400 {
                write_message(
                    &mut writer,
                    &InputMessage::Motion {
                        generation: 5,
                        dx: 1,
                        dy: -1,
                    },
                )
                .await
                .unwrap();
            }
            write_message(&mut writer, &InputMessage::Heartbeat { generation: 5 })
                .await
                .unwrap();
        });

        assert!(matches!(
            timeout(Duration::from_secs(1), incoming.recv())
                .await
                .unwrap(),
            Some(Ok(InputMessage::Activate { generation: 5, .. }))
        ));
        assert!(matches!(
            timeout(Duration::from_secs(1), incoming.recv())
                .await
                .unwrap(),
            Some(Ok(InputMessage::Heartbeat { generation: 5 }))
        ));
        assert_eq!(
            motion.take(),
            Some(super::CoalescedMotion {
                generation: 5,
                dx: 400,
                dy: -400
            })
        );

        write_task.await.unwrap();
        reader_task.abort();
        let _ = reader_task.await;
    }

    #[tokio::test]
    async fn input_reader_flushes_motion_before_reliable_input() {
        let (mut writer, reader) = tokio::io::duplex(4096);
        let (mut incoming, motion, reader_task) = spawn_input_reader(reader);
        let write_task = tokio::spawn(async move {
            write_message(
                &mut writer,
                &InputMessage::Motion {
                    generation: 3,
                    dx: 7,
                    dy: -2,
                },
            )
            .await
            .unwrap();
            write_message(
                &mut writer,
                &InputMessage::Button {
                    generation: 3,
                    button: 1,
                    down: true,
                },
            )
            .await
            .unwrap();
        });

        assert_eq!(
            timeout(Duration::from_secs(1), incoming.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            InputMessage::Motion {
                generation: 3,
                dx: 7,
                dy: -2
            }
        );
        assert_eq!(
            timeout(Duration::from_secs(1), incoming.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            InputMessage::Button {
                generation: 3,
                button: 1,
                down: true
            }
        );
        assert_eq!(motion.take(), None);

        write_task.await.unwrap();
        reader_task.abort();
        let _ = reader_task.await;
    }

    #[test]
    fn receiver_uses_logical_cursor_across_consecutive_motion_frames() {
        let layout = DesktopLayout::new(vec![DisplayRect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        }])
        .unwrap();
        let first = receiver_motion(&layout, ScreenEdge::Left, Point { x: 8, y: 40 }, 30, 5);
        assert_eq!(first, ReceiverMotion::Move(Point { x: 38, y: 45 }));
        let ReceiverMotion::Move(point) = first else {
            panic!("第一次移动不应返回本机");
        };
        assert_eq!(
            receiver_motion(&layout, ScreenEdge::Left, point, 30, 5),
            ReceiverMotion::Move(Point { x: 68, y: 50 }),
        );
    }

    #[test]
    fn receiver_still_allows_edge_return_on_secure_desktop() {
        let layout = DesktopLayout::new(vec![DisplayRect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        }])
        .unwrap();
        let point = Point { x: 5, y: 50 };
        assert_eq!(
            receiver_motion(&layout, ScreenEdge::Left, point, -10, 0),
            ReceiverMotion::Return(0.5),
        );
        assert_eq!(
            receiver_motion(&layout, ScreenEdge::Left, point, -10, 0),
            ReceiverMotion::Return(0.5),
        );
    }

    #[test]
    fn secure_primary_clamp_keeps_cursor_on_primary_monitor() {
        let primary = DisplayRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            super::clamp_point(Point { x: -10, y: 500 }, primary),
            Point { x: 0, y: 500 },
        );
        assert_eq!(
            super::clamp_point(Point { x: 2500, y: 2000 }, primary),
            Point { x: 1919, y: 1079 },
        );
    }

    #[tokio::test]
    async fn input_io_task_is_aborted_when_session_is_dropped() {
        let task = tokio::spawn(std::future::pending::<()>());
        let guard = AbortOnDrop(task.abort_handle());
        drop(guard);
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
