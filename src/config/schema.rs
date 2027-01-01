use crate::audio::AudioLayout;
use crate::input::{CursorMode, InputMode, KeyMappingConfig, ScreenEdge};
use crate::path_expand::expand_config_path_string;
use crate::protocol::TransferLimits;
use crate::settings::{AudioMode, ClipboardMode, ConnectionPreference, LogLevel};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub use synly_core::device::{
    DeviceConfig, DiscoveryConfig, LndDiscoveryConfig, TrustedDeviceConfig,
};

const CLIPBOARD_CACHE_DIR_NAME: &str = "clipboard-cache";
const DEFAULT_CLIPBOARD_MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// 关闭中转时保留地址和凭据, 下次启用时不必重新填写.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaySettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub host_via_relay: bool,
    #[serde(default)]
    pub selected_host: Option<Uuid>,
    #[serde(flatten)]
    pub endpoint: synly_core::relay::RelayConfig,
}

impl RelaySettings {
    pub fn active_for(&self, role: Option<ConnectionPreference>) -> bool {
        self.enabled && match role {
            Some(ConnectionPreference::Host) => self.host_via_relay,
            Some(ConnectionPreference::Join) => self.selected_host.is_some(),
            None => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SynlyConfig {
    pub relay: Option<RelaySettings>,
    pub device: DeviceConfig,
    pub clipboard: ClipboardConfig,
    pub transfer: TransferConfig,
    pub notifications: NotificationConfig,
    pub discovery: DiscoveryConfig,
    pub ui: UiConfig,
    pub update: UpdateConfig,
    pub gui_state: GuiState,
    pub runtime: RuntimeConfig,
    pub trusted_devices: Vec<TrustedDeviceConfig>,
    /// 首选活跃设备, 跨 host 重启保留.
    pub preferred_active: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub connection: Option<ConnectionPreference>,
    pub instance_name: String,
    pub peer_query: String,
    pub port: Option<u16>,
    pub clipboard_mode: ClipboardMode,
    pub audio_mode: AudioMode,
    pub audio_layout: AudioLayout,
    pub input: InputConfig,
    pub accept: bool,
    pub trust_device: bool,
    pub trusted_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InputConfig {
    pub mode: InputMode,
    pub edge: ScreenEdge,
    pub hotkey: String,
    pub elevate_on_start: bool,
    pub reverse_mouse_wheel: bool,
    pub reverse_trackpad: bool,
    pub native_scroll_macos_to_windows: bool,
    pub native_scroll_windows_to_macos: bool,
    #[serde(default)]
    pub block_switch_on_press: bool,
    pub filter_app_events: bool,
    /// 接受控制期间保持系统清醒, 防止被控端空闲熄屏.
    #[serde(default = "default_true")]
    pub keep_awake: bool,
    pub key_mapping: KeyMappingConfig,
    pub cursor_mode: CursorMode,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UiConfig {
    pub start_hidden: bool,
    pub close_to_tray: bool,
    pub launch_at_login: bool,
    pub resume_last_session: bool,
    pub hide_dock_when_hidden: bool,
    pub log_level: LogLevel,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UpdateConfig {
    pub auto_check: bool,
    pub skipped_version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GuiState {
    pub first_run_completed: bool,
    pub window_width: u32,
    pub window_height: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClipboardConfig {
    pub max_file_bytes: u64,
    pub max_cache_bytes: Option<u64>,
    pub cache_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TransferConfig {
    pub max_meta_bytes: u64,
    pub max_frame_data_bytes: u64,
    pub max_clipboard_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NotificationConfig {
    pub enabled: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            mode: InputMode::Off,
            edge: ScreenEdge::Right,
            hotkey: crate::input::Hotkey::DEFAULT.to_string(),
            elevate_on_start: false,
            reverse_mouse_wheel: false,
            reverse_trackpad: false,
            native_scroll_macos_to_windows: false,
            native_scroll_windows_to_macos: false,
            block_switch_on_press: false,
            filter_app_events: true,
            keep_awake: true,
            key_mapping: KeyMappingConfig::default(),
            cursor_mode: CursorMode::default(),
        }
    }
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_CLIPBOARD_MAX_FILE_BYTES,
            max_cache_bytes: None,
            cache_dir: None,
        }
    }
}

impl Default for TransferConfig {
    fn default() -> Self {
        let limits = TransferLimits::default();
        Self {
            max_meta_bytes: limits.max_meta_len as u64,
            max_frame_data_bytes: limits.max_frame_data_len as u64,
            max_clipboard_bytes: limits.max_clipboard_binary_len as u64,
        }
    }
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            start_hidden: false,
            close_to_tray: true,
            launch_at_login: false,
            resume_last_session: false,
            hide_dock_when_hidden: true,
            log_level: LogLevel::Info,
        }
    }
}

impl Default for GuiState {
    fn default() -> Self {
        Self {
            first_run_completed: false,
            window_width: 1080,
            window_height: 720,
        }
    }
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            skipped_version: String::new(),
        }
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            connection: None,
            instance_name: String::new(),
            peer_query: String::new(),
            port: None,
            clipboard_mode: ClipboardMode::Off,
            audio_mode: AudioMode::Off,
            audio_layout: AudioLayout::Stereo,
            input: InputConfig::default(),
            accept: false,
            trust_device: false,
            trusted_only: false,
        }
    }
}

impl SynlyConfig {
    pub fn active_relay(&self) -> Option<&synly_core::relay::RelayConfig> {
        self.relay.as_ref().filter(|relay| relay.active_for(self.runtime.connection)).map(|relay| &relay.endpoint)
    }

    pub fn relay_peer(&self) -> Option<Uuid> {
        self.relay.as_ref().filter(|relay| relay.enabled).and_then(|relay| relay.selected_host)
    }

    pub fn select_peer(&mut self, query: &str) -> Result<()> {
        if let Some(id) = query.trim().strip_prefix("relay:") {
            let id = Uuid::parse_str(id).context("中转连接需要完整的主机 ID")?;
            if id.is_nil() || id == self.device.device_id { bail!("请选择其他中转主机"); }
            let relay = self.relay.as_mut().filter(|relay| relay.enabled).context("请先启用中转发现")?;
            relay.selected_host = Some(id);
        } else {
            if let Some(relay) = self.relay.as_mut() { relay.selected_host = None; }
            self.runtime.peer_query = query.trim().to_owned();
        }
        self.runtime.connection = Some(ConnectionPreference::Join);
        Ok(())
    }

    /// 只在会话副本上屏蔽直连偏好, 保存和回填表单始终使用原始配置.
    pub fn session_runtime(&self) -> RuntimeConfig {
        let mut runtime = self.runtime.clone();
        if self.active_relay().is_some() {
            runtime.peer_query = if runtime.connection == Some(ConnectionPreference::Join) {
                "relay:".into()
            } else {
                String::new()
            };
            runtime.port = None;
            runtime.audio_mode = AudioMode::Off;
            runtime.audio_layout = AudioLayout::Stereo;
            runtime.input = InputConfig::default();
        }
        runtime
    }

    pub fn load_or_create() -> Result<Self> {
        super::store::load_or_create()
    }

    pub fn clipboard_cache_dir(&self) -> Result<PathBuf> {
        let base_dir = clipboard_cache_base_dir()?;
        match &self.clipboard.cache_dir {
            Some(path) => resolve_configured_path(path, &base_dir),
            None => Ok(base_dir.join(CLIPBOARD_CACHE_DIR_NAME)),
        }
    }

    pub fn save_settings(&self) -> Result<()> {
        super::store::save_settings(self)
    }

    pub fn save_trusted_devices(&self) -> Result<()> {
        super::store::save_trusted_devices(self)
    }

    pub fn save_gui_state(&self) -> Result<()> {
        super::store::save_gui_state(self)
    }

    pub fn trusted_device(&self, device_id: &Uuid) -> Option<&TrustedDeviceConfig> {
        self.trusted_devices
            .iter()
            .find(|device| device.device_id == *device_id && !device.public_key.trim().is_empty())
    }

    pub fn remember_trusted_device(
        &mut self,
        device_id: Uuid,
        device_name: String,
        public_key: String,
        tls_root_certificate: String,
    ) {
        let now = unix_time_ms();
        if let Some(device) = self
            .trusted_devices
            .iter_mut()
            .find(|device| device.device_id == device_id)
        {
            device.device_name = device_name;
            device.public_key = public_key;
            device.tls_root_certificate = tls_root_certificate;
            if device.trusted_at_ms == 0 {
                device.trusted_at_ms = now;
            }
            device.last_seen_ms = now;
            device.successful_sessions = device.successful_sessions.saturating_add(1);
        } else {
            self.trusted_devices.push(TrustedDeviceConfig {
                device_id,
                device_name,
                public_key,
                tls_root_certificate,
                trusted_at_ms: now,
                last_seen_ms: now,
                successful_sessions: 1,
            });
            self.trusted_devices.sort_by_key(|device| device.device_id);
        }
    }

    pub fn note_trusted_device_session(&mut self, device_id: Uuid, device_name: &str) {
        let now = unix_time_ms();
        if let Some(device) = self
            .trusted_devices
            .iter_mut()
            .find(|device| device.device_id == device_id)
        {
            device.device_name = device_name.to_string();
            device.last_seen_ms = now;
            device.successful_sessions = device.successful_sessions.saturating_add(1);
        }
    }

    pub fn revoke_trusted_device(&mut self, device_id: Uuid) -> bool {
        let previous_len = self.trusted_devices.len();
        self.trusted_devices
            .retain(|device| device.device_id != device_id);
        self.trusted_devices.len() != previous_len
    }
}

impl TransferConfig {
    pub fn to_limits(&self) -> Result<TransferLimits> {
        let max_meta_len = usize::try_from(self.max_meta_bytes)
            .context("transfer.max_meta_bytes exceeds this platform's supported size")?;
        let max_frame_data_len = usize::try_from(self.max_frame_data_bytes)
            .context("transfer.max_frame_data_bytes exceeds this platform's supported size")?;
        let max_clipboard_binary_len = usize::try_from(self.max_clipboard_bytes)
            .context("transfer.max_clipboard_bytes exceeds this platform's supported size")?;
        if max_meta_len == 0 {
            bail!("transfer.max_meta_bytes must be greater than 0");
        }
        if max_frame_data_len == 0 {
            bail!("transfer.max_frame_data_bytes must be greater than 0");
        }
        if max_clipboard_binary_len == 0 {
            bail!("transfer.max_clipboard_bytes must be greater than 0");
        }
        Ok(TransferLimits {
            max_meta_len,
            max_frame_data_len,
            max_clipboard_binary_len,
        })
    }
}

pub(super) fn resolve_configured_path(path: &Path, base_dir: &Path) -> Result<PathBuf> {
    let raw = path.to_string_lossy();
    let path = expand_config_path_string(&raw).context("configured path cannot be empty")?;
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(base_dir.join(path))
    }
}

fn clipboard_cache_base_dir() -> Result<PathBuf> {
    crate::paths::cache_dir()
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
