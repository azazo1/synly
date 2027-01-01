//! 最新载荷有界保留, 网络完成与对端应用确认分开处理.
use super::{clipboard::{ClipboardOutbox, ClipboardStamp}, frames::FrameSender};
use crate::protocol::{ClipboardPayload, Frame};
use anyhow::{Result, anyhow};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use tokio::{sync::{mpsc, watch}, task::JoinHandle, time::Instant};
const ACK_WAIT: Duration = Duration::from_secs(15);
const MAX_ATTEMPTS: u8 = 4;
#[derive(Clone)]
pub struct ClipboardSender {
    latest: watch::Sender<Option<Arc<ClipboardPayload>>>,
    enabled: watch::Sender<(bool, u64)>,
    receipts: mpsc::Sender<(ClipboardStamp, bool)>,
}
pub struct ClipboardSenderGuard(JoinHandle<()>);
impl Drop for ClipboardSenderGuard { fn drop(&mut self) { self.0.abort(); } }
impl ClipboardSender {
    pub fn publish(&self, payload: ClipboardPayload) -> Result<()> {
        self.publish_shared(Arc::new(payload))
    }
    pub(super) fn publish_shared(&self, payload: Arc<ClipboardPayload>) -> Result<()> {
        if payload.is_empty() || !self.enabled.borrow().0 { return Ok(()); }
        self.latest.send(Some(payload)).map_err(|_| anyhow!("剪贴板交付任务已经关闭"))
    }
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.send_if_modified(|current| { if current.0 == enabled { false } else { current.0 = enabled; current.1 = current.1.saturating_add(1); true } });
        if !enabled { self.latest.send_replace(None); }
    }
    pub fn receipt(&self, stamp: ClipboardStamp, success: bool) {
        if let Err(error) = self.receipts.try_send((stamp, success)) { tracing::debug!(error = %error, "剪贴板应用回执邮箱已满或关闭, 等待下一次确认"); }
    }
}
type WriteFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
struct Sending { stamp: ClipboardStamp, write: WriteFuture }
struct Worker {
    latest: watch::Receiver<Option<Arc<ClipboardPayload>>>, latest_slot: watch::Sender<Option<Arc<ClipboardPayload>>>, enabled: watch::Receiver<(bool, u64)>, receipts: mpsc::Receiver<(ClipboardStamp, bool)>,
    sender: FrameSender, outbox: ClipboardOutbox, sending: Option<Sending>, deadline: Option<Instant>, attempts: u8, ack_wait: Duration,
}
pub fn start(sender: FrameSender) -> (ClipboardSender, ClipboardSenderGuard) { start_with_wait(sender, ACK_WAIT) }
fn start_with_wait(sender: FrameSender, ack_wait: Duration) -> (ClipboardSender, ClipboardSenderGuard) {
    let (latest_tx, latest) = watch::channel(None); let (enabled_tx, enabled) = watch::channel((true, 0)); let (receipts_tx, receipts) = mpsc::channel(32);
    let task = tokio::spawn(Worker { latest, latest_slot: latest_tx.clone(), enabled, receipts, sender, outbox: ClipboardOutbox::default(), sending: None, deadline: None, attempts: 0, ack_wait }.run());
    (ClipboardSender { latest: latest_tx, enabled: enabled_tx, receipts: receipts_tx }, ClipboardSenderGuard(task))
}
impl Worker {
    fn start_write(&mut self) -> Result<()> {
        if self.sending.is_some() || !self.enabled.borrow().0 || self.outbox.stamp().is_none() { return Ok(()); }
        if self.attempts >= MAX_ATTEMPTS { self.deadline = None; return Ok(()); }
        let sender = self.sender.clone();
        let transfer = self.outbox.transfer().expect("已检查最新载荷"); let stamp = transfer.stamp;
        self.attempts += 1; self.deadline = None;
        self.sending = Some(Sending { stamp, write: Box::pin(async move { sender.send_and_flush(Frame::ClipboardTransfer(transfer)).await }) });
        Ok(())
    }
    async fn run(mut self) {
        loop {
            // 丢弃旧写入的回执即可发出取消信号, 共享流始终由同一个写入器维护帧边界.
            tokio::select! { biased;
                changed = self.enabled.changed() => {
                    if changed.is_err() { return; }
                    self.enabled.borrow_and_update();
                    self.sending = None;
                    self.outbox.clear(); self.deadline = None; self.attempts = 0;
                }
                receipt = self.receipts.recv() => {
                    let Some((stamp, success)) = receipt else { return; };
                    if self.outbox.stamp() == Some(stamp) {
                        if success { self.outbox.applied(stamp); self.deadline = None; }
                        else if self.sending.is_none() { self.schedule(stamp); }
                    }
                }
                changed = self.latest.changed() => {
                    if changed.is_err() { return; }
                    let payload = self.latest.borrow_and_update().clone();
                    if self.enabled.borrow().0 {
                        if let Some(payload) = payload {
                            // 清理已经取走的单槽引用, 不能清除并发发布的更晚载荷.
                            self.latest_slot.send_if_modified(|slot| { if slot.as_ref().is_some_and(|value| Arc::ptr_eq(value, &payload)) { *slot = None; true } else { false } });
                            if let Err(error) = self.outbox.replace_shared(payload) { tracing::error!(error = %error, "剪贴板消息身份生成失败"); return; }
                            self.sending = None;
                            self.attempts = 0; self.deadline = None;
                            if let Err(error) = self.start_write() { tracing::warn!(error = %error, "无法开始剪贴板交付"); return; }
                        }
                    } else { self.outbox.clear(); self.deadline = None; }
                }
                result = async { match &mut self.sending { Some(sending) => sending.write.as_mut().await, None => std::future::pending().await } } => {
                    let stamp = self.sending.take().expect("写入完成须存在当前帧").stamp;
                    if let Err(error) = result { tracing::warn!(error = %error, %stamp.id, "剪贴板帧未完成写入, 等待有限重试"); }
                    if self.outbox.stamp() == Some(stamp) { self.schedule(stamp); }
                }
                _ = async { match self.deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await } } => {
                    if let Err(error) = self.start_write() { tracing::warn!(error = %error, "无法重试剪贴板交付"); return; }
                }
            }
        }
    }
    fn schedule(&mut self, stamp: ClipboardStamp) {
        if self.attempts >= MAX_ATTEMPTS { self.deadline = None; tracing::warn!(%stamp.id, "剪贴板应用未确认, 已暂停当前载荷的自动重试"); }
        else { self.deadline = Some(Instant::now() + self.ack_wait.saturating_mul(1 << self.attempts.saturating_sub(1))); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protocol::{ClipboardFile, ClipboardTransfer, ControlMessage, FrameReader, TransferLimits}, transport::{frames, stream::ByteStream}};
    use tokio::io::AsyncReadExt;
    fn payload(text: &str, size: usize) -> ClipboardPayload { ClipboardPayload { text: Some(text.to_owned()), rich_text: None, html: None, image: None, files: if size == 0 { vec![] } else { vec![ClipboardFile { name: "data.bin".to_owned(), bytes: vec![0x55; size] }] } } }
    async fn transfer<R: tokio::io::AsyncRead + Unpin>(reader: &mut FrameReader<R>) -> ClipboardTransfer {
        let Frame::ClipboardTransfer(transfer) = tokio::time::timeout(Duration::from_secs(2), reader.read_frame()).await.unwrap().unwrap() else { panic!("应发送可靠剪贴板帧") }; transfer
    }
    #[tokio::test]
    async fn missing_ack_retries_same_identity_and_stops_after_bounded_attempts() {
        let (stream, peer) = tokio::io::duplex(4096); let (raw, _inbox, _io) = frames::open(ByteStream::new(stream), None, TransferLimits::default());
        let (sender, _guard) = start_with_wait(raw, Duration::from_millis(5)); let mut reader = FrameReader::new(peer);
        sender.publish(payload("正文", 0)).unwrap(); let first = transfer(&mut reader).await;
        for _ in 1..MAX_ATTEMPTS { let retry = transfer(&mut reader).await; assert_eq!(retry.stamp, first.stamp); assert_eq!(retry.payload, first.payload); }
        assert!(tokio::time::timeout(Duration::from_millis(60), reader.read_frame()).await.is_err());
        sender.publish(payload("新内容", 0)).unwrap(); let next = transfer(&mut reader).await; assert!(next.stamp.sequence > first.stamp.sequence);
        sender.receipt(first.stamp, true); let retry = transfer(&mut reader).await; assert_eq!(retry.stamp, next.stamp);
        sender.receipt(next.stamp, true); assert!(tokio::time::timeout(Duration::from_millis(50), reader.read_frame()).await.is_err());
    }
    #[tokio::test]
    async fn latest_coalesces_while_large_write_blocks_and_control_keeps_progressing() {
        let (control, control_peer) = tokio::io::duplex(1024); let (clipboard, clipboard_peer) = tokio::io::duplex(128);
        let (raw, _inbox, _io) = frames::open(ByteStream::new(control), Some(ByteStream::new(clipboard)), TransferLimits::default());
        let (sender, _guard) = start_with_wait(raw.clone(), Duration::from_secs(1));
        sender.publish(payload("old", 256 * 1024)).unwrap();
        // 读过文件头并停在第一块中间, 不依赖机器能否在某个时间阈值内传完整个文件.
        let mut clipboard_peer = clipboard_peer;
        let mut prefix = [0u8; 1024];
        clipboard_peer.read_exact(&mut prefix).await.unwrap();
        for index in 0..50 { sender.publish(payload(&format!("latest-{index}"), 0)).unwrap(); }
        raw.send(Frame::Control(ControlMessage::Goodbye)).await.unwrap();
        assert!(matches!(tokio::time::timeout(Duration::from_secs(1), FrameReader::new(control_peer).read_frame()).await.unwrap().unwrap(), Frame::Control(ControlMessage::Goodbye)));
        // 即使旧文件被静默收完再丢弃也不算抢占. 只给一个块加头部的读取预算.
        let mut reader = FrameReader::new(prefix.as_slice().chain(clipboard_peer).take(68 * 1024));
        let latest = transfer(&mut reader).await;
        assert_eq!(latest.payload.text.as_deref(), Some("latest-49"));
        assert!(latest.payload.files.is_empty());
        let old = ClipboardStamp { id: uuid::Uuid::new_v4(), sequence: 1 };
        sender.receipt(old, true); sender.receipt(latest.stamp, true);
        assert!(tokio::time::timeout(Duration::from_millis(30), reader.read_frame()).await.is_err());
    }
    #[tokio::test]
    async fn disable_then_enable_cancels_in_flight_and_never_replays_old_transaction() {
        let (stream, peer) = tokio::io::duplex(128); let (raw, _inbox, _io) = frames::open(ByteStream::new(stream), None, TransferLimits::default());
        let (sender, _guard) = start_with_wait(raw, Duration::from_millis(5));
        sender.publish(payload("old", 128 * 1024)).unwrap();
        let mut peer = peer;
        let mut prefix = [0u8; 1024];
        peer.read_exact(&mut prefix).await.unwrap();
        sender.set_enabled(false); sender.set_enabled(true);
        sender.publish(payload("new", 0)).unwrap();
        let mut reader = FrameReader::new(prefix.as_slice().chain(peer));
        let next = transfer(&mut reader).await;
        assert_eq!(next.payload.text.as_deref(), Some("new"));
        sender.receipt(next.stamp, true);
    }
}
