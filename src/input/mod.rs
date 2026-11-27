mod channel;
mod geometry;
mod hotkey;
mod keep_awake;
mod mapping;
#[cfg(all(
    any(target_os = "macos", target_os = "windows"),
    feature = "input-screen-mock"
))]
pub mod mock;
mod platform;
mod protocol;
#[cfg(feature = "input-receiver-mock")]
pub mod receiver_mock;
mod runtime;
mod scroll;
mod switch_guard;
#[cfg(all(target_os = "macos", feature = "input-macos-trackpad-debug"))]
pub mod trackpad_debug;
#[cfg(target_os = "macos")]
pub use platform::macos::permissions::{
    is_accessibility_trusted, request_accessibility, watch_accessibility_change,
};
#[cfg(windows)]
pub use platform::windows as windows_agent;

pub use channel::{
    InputChannelOffer, InputChannelRole, InputHostChannel, read_preamble as read_input_preamble,
};
pub use geometry::{DesktopLayout, DisplayRect, Point, ScreenEdge};
pub use hotkey::{Hotkey, ModifierMask};
pub use mapping::{InputPlatform, KeyMappingConfig, validate_key_mapping};
pub use protocol::KeySnapshot;
pub use runtime::{
    CursorMode, InputResetRequested, InputRuntimeOptions, InputSessionContext, InputSessionSignals,
    InputSocketConnection, InputSocketInbox, is_input_reset, run_input_session,
    run_input_session_with_gate,
};
pub use synly_core::input::InputMode;

use anyhow::Result;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalInputRole {
    Send,
    Receive,
}

pub fn negotiate_input(local: InputMode, remote: InputMode) -> Option<LocalInputRole> {
    match (local, remote) {
        (InputMode::Send, InputMode::Receive) => Some(LocalInputRole::Send),
        (InputMode::Receive, InputMode::Send) => Some(LocalInputRole::Receive),
        _ => None,
    }
}

pub fn ensure_platform_supported(mode: InputMode) -> Result<()> {
    if mode == InputMode::Off {
        return Ok(());
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        platform::ensure_permissions(mode)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Err(anyhow::anyhow!("鼠标键盘同步目前只支持 macOS 和 Windows"))
    }
}

#[cfg(windows)]
pub use platform::windows::{
    request_elevation as request_windows_input_elevation,
    request_elevation_for_auto_recovery as request_windows_input_elevation_for_auto_recovery,
    run_agent,
};

#[cfg(windows)]
pub use platform::windows::init_agent_tracing as init_windows_agent_tracing;

#[cfg(windows)]
pub use platform::windows::{
    init_tracing as init_windows_service_tracing, install as install_windows_input_service,
    mark_install_attempted as mark_windows_input_service_install_attempted,
    restart as restart_windows_input_service,
    restart_via_uac as request_windows_input_service_restart_via_uac,
    run_service as run_windows_input_service, service_installed as windows_input_service_installed,
    service_running as windows_input_service_running, status as windows_input_service_status,
    uninstall as uninstall_windows_input_service,
    uninstall_via_uac as request_windows_input_service_uninstall_via_uac,
};

#[cfg(windows)]
pub fn windows_input_agent_ready() -> bool {
    platform::windows::agent_ready()
}

#[cfg(windows)]
pub fn windows_input_elevation_requested() -> bool {
    platform::windows::agent_elevation_requested()
}

#[cfg(test)]
mod tests {
    use super::{InputMode, LocalInputRole, negotiate_input};

    #[test]
    fn input_direction_requires_complementary_modes() {
        assert_eq!(
            negotiate_input(InputMode::Send, InputMode::Receive),
            Some(LocalInputRole::Send)
        );
        assert_eq!(
            negotiate_input(InputMode::Receive, InputMode::Send),
            Some(LocalInputRole::Receive)
        );
        assert_eq!(negotiate_input(InputMode::Send, InputMode::Send), None);
        assert_eq!(negotiate_input(InputMode::Off, InputMode::Receive), None);
    }
}
