//! LAN 输入子流的重置和代次协商.
use super::*;

pub(super) async fn task_finished(task: &mut Option<tokio::task::JoinHandle<()>>) {
    match task {
        Some(handle) => {
            let _ = handle.await;
            task.take();
        }
        None => std::future::pending().await,
    }
}
/// 重置只关闭输入 TCP, 随后由 host 提供全新的连接标识和证书.
/// 重置是用户的显式动作, 新子流不再要求先按热键确认, 直接移到屏幕边缘即可重新控制.
pub(super) async fn reset(
    runtime: &mut CapabilityTaskRuntime,
    state: &CapabilityState,
    tasks: &mut SessionTaskAbortGuard,
    context: CapabilityRefreshContext<'_>,
    notify_peer: bool,
) -> Result<()> {
    let epoch = state.epoch();
    let generation = runtime.input_generation;
    runtime.stop_input().await;
    context.input_activity.store(false, Ordering::Release);
    runtime.input_blocked = None;
    runtime.input_requires_manual = false;
    if notify_peer
        && let Some(generation) = generation
        && let Err(error) = context
            .tx
            .send(Frame::Control(ControlMessage::InputReset {
                epoch,
                generation,
            }))
            .await
    {
        // 通知失败不阻止本端重建: 对端会在输入通道断开后自行暂停, 并接受随后到达的新路径方案.
        tracing::warn!(error = %error, ?epoch, "无法通知对端重置输入子流, 继续在本端重建");
    }
    tracing::info!(?epoch, "输入子流已按用户请求重置, 重新协商输入路径");
    refresh_capability_tasks(state, runtime, tasks, context).await
}
pub(super) async fn fail(
    runtime: &mut CapabilityTaskRuntime,
    state: &CapabilityState,
    context: CapabilityRefreshContext<'_>,
    notify: bool,
) -> Result<()> {
    let epoch = state.epoch();
    let generation = runtime.input_generation;
    runtime.input_requires_manual = true;
    runtime.stop_input().await;
    context.input_activity.store(false, Ordering::Release);
    runtime.input_blocked = Some(epoch);
    if notify && let Some(generation) = generation {
        context
            .tx
            .send(Frame::Control(ControlMessage::InputPathFailed {
                epoch,
                generation,
            }))
            .await?;
    }
    tracing::warn!(?epoch, "输入路径已暂停, 不影响主控制与剪贴板");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    fn runtime() -> CapabilityTaskRuntime {
        CapabilityTaskRuntime::new(&crate::clipboard::ClipboardRuntimeOptions {
            max_file_bytes: 1024,
            max_cache_bytes: None,
            cache_dir: PathBuf::from(".tmp/input-route-unused"),
        })
    }
    #[tokio::test]
    async fn completed_task_is_consumed_before_state_release() {
        let mut runtime = runtime();
        runtime.input_task = Some(tokio::spawn(async {}));
        task_finished(&mut runtime.input_task).await;
        assert!(runtime.input_task.is_none());
        runtime.stop_input().await;
    }
}
