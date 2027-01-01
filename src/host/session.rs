use crate::app::{
    AuthenticatedSession, SyncSessionOptions, notification_peer, run_sync_session,
    run_with_session_notifications,
};
use crate::host::clipboard_hub::ClipboardHubHandle;
use crate::host::{HostEvent, SessionCapabilityProfile, runtime_options_for_profile};
use synly_core::transport::auxiliary::Routes;
use crate::runtime_control::RuntimeEvent;
use crate::runtime_options::RuntimeOptions;
use crate::system_notification::SystemNotifier;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// 为单个已认证连接启动主机会话任务.
///
/// 全量档位的会话会报告 ActiveSession 事件, 会话结束时发送 SessionFinished.
#[allow(clippy::too_many_arguments)]
pub(crate) struct HostSessionTask {
    pub(crate) instance: Uuid,
    pub(crate) task: JoinHandle<()>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_host_session(
    session: AuthenticatedSession,
    options: &RuntimeOptions,
    profile: SessionCapabilityProfile,
    routes: Routes,
    clipboard_hub: ClipboardHubHandle,
    session_shutdown: CancellationToken,
    events: mpsc::UnboundedSender<HostEvent>,
    notifier: SystemNotifier,
) -> HostSessionTask {
    let device_id = session.remote.device_id;
    let instance = Uuid::new_v4();
    let session_options = runtime_options_for_profile(options, profile);
    let control = options.control.clone();
    let notifier_for_task = notifier.clone();

    let task = tokio::spawn(async move {
        if profile == SessionCapabilityProfile::Full {
            control.report(RuntimeEvent::ActiveSession { device_id });
        }
        let result = run_with_session_notifications(
            &notifier_for_task,
            notification_peer(&session.remote),
            run_sync_session(
                session,
                SyncSessionOptions {
                    clipboard_mode: session_options.clipboard_mode,
                    audio_mode: session_options.audio_mode,
                    audio_layout: session_options.audio_layout,
                    input_mode: session_options.input_mode,
                    input_options: session_options.input.clone(),
                    routes: Some(routes),
                    clipboard_options: &session_options.clipboard,
                    transfer_limits: session_options.transfer_limits,
                    control: control.clone(),
                    clipboard_hub: Some(clipboard_hub),
                    capability_profile: profile,
                    session_shutdown: Some(session_shutdown),
                },
            ),
        )
        .await;
        match result {
            Ok(()) => tracing::info!(%device_id, "同步会话已结束"),
            Err(error) => tracing::warn!(%device_id, error = %error, "同步会话中断"),
        }
        let _ = events.send(HostEvent::SessionFinished {
            device_id,
            instance,
        });
    });
    HostSessionTask { instance, task }
}
