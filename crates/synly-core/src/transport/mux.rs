//! 已认证 LAN 流的三路复用. 短消息优先, 连续数据由本地有界缓冲和 TCP 反压,
//! 不在网络上发送逐片信用, 也不等待应用层往返再发送下一批数据.

use super::stream::ByteStream;
use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const LANES: usize = 3;
const CLIPBOARD: usize = 2;
const HEADER: usize = 3;
const MAX_PACKET: usize = 32 * 1024;
const LOCAL_BUFFER: usize = 128 * 1024;
const PRIORITY_BURST: usize = 8;

pub struct MuxChannels {
    pub control: ByteStream,
    pub input: ByteStream,
    pub clipboard: ByteStream,
}

pub struct MuxGuard {
    shutdown: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    failure: watch::Receiver<Option<String>>,
}

impl MuxGuard {
    pub fn failure(&self) -> watch::Receiver<Option<String>> {
        self.failure.clone()
    }
}

impl Drop for MuxGuard {
    fn drop(&mut self) {
        self.shutdown.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub fn open(stream: ByteStream) -> (MuxChannels, MuxGuard) {
    let shutdown = CancellationToken::new();
    let (failure_tx, failure) = watch::channel(None);
    let (reader, writer) = tokio::io::split(stream);
    let mut tasks = Vec::with_capacity(5);
    let mut lane = || {
        let (app, tunnel) = tokio::io::duplex(LOCAL_BUFFER);
        let (read, mut write) = tokio::io::split(tunnel);
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
        tasks.push(spawn_task(
            async move {
                while let Some(data) = rx.recv().await {
                    write.write_all(&data).await?;
                }
                write.shutdown().await?;
                Ok(())
            },
            shutdown.clone(),
            failure_tx.clone(),
        ));
        (ByteStream::new(app), read, Some(tx))
    };
    let (control, rc, tc) = lane();
    let (input, ri, ti) = lane();
    let (clipboard, rb, tb) = lane();
    tasks.push(spawn_task(
        receive(reader, [tc, ti, tb]),
        shutdown.clone(),
        failure_tx.clone(),
    ));
    tasks.push(spawn_task(
        schedule(writer, [rc, ri, rb]),
        shutdown.clone(),
        failure_tx,
    ));
    (
        MuxChannels {
            control,
            input,
            clipboard,
        },
        MuxGuard {
            shutdown,
            tasks,
            failure,
        },
    )
}

fn spawn_task(
    work: impl Future<Output = Result<()>> + Send + 'static,
    shutdown: CancellationToken,
    failure: watch::Sender<Option<String>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            result = work => result,
        };
        if let Err(error) = result {
            tracing::debug!(%error, "局域网复用连接已关闭");
            failure.send_if_modified(|value| {
                if value.is_none() {
                    *value = Some(format!("{error:#}"));
                    true
                } else {
                    false
                }
            });
            shutdown.cancel();
        }
    })
}

async fn receive(
    mut reader: ReadHalf<ByteStream>,
    mut deliveries: [Option<mpsc::Sender<Vec<u8>>>; LANES],
) -> Result<()> {
    loop {
        let mut header = [0; HEADER];
        reader
            .read_exact(&mut header)
            .await
            .context("LAN 承载已断开")?;
        let lane = deliveries
            .get_mut(header[0] as usize)
            .context("无效的复用通道")?;
        let tx = lane.as_ref().context("已结束的通道收到数据")?;
        let size = usize::from(u16::from_be_bytes([header[1], header[2]]));
        if size == 0 {
            lane.take();
            continue;
        }
        if size > MAX_PACKET {
            bail!("复用数据包过大");
        }
        let mut bytes = vec![0; size];
        reader.read_exact(&mut bytes).await?;
        tx.send(bytes).await.context("复用通道接收任务已关闭")?;
    }
}

async fn schedule(
    mut writer: WriteHalf<ByteStream>,
    [mut control, mut input, mut clipboard]: [ReadHalf<DuplexStream>; LANES],
) -> Result<()> {
    let mut open = [true; LANES];
    let mut burst = 0;
    // 预留头部, 大块写入时不再为每个包分配和拼接 Vec.
    let mut c = vec![0; HEADER + MAX_PACKET];
    let mut i = vec![0; HEADER + MAX_PACKET];
    let mut b = vec![0; HEADER + MAX_PACKET];
    while open.iter().any(|v| *v) {
        let (lane, n) = if burst >= PRIORITY_BURST {
            tokio::select! {
                biased;
                n = clipboard.read(&mut b[HEADER..]), if open[2] => (CLIPBOARD, n?),
                n = control.read(&mut c[HEADER..]), if open[0] => (0, n?),
                n = input.read(&mut i[HEADER..]), if open[1] => (1, n?),
            }
        } else {
            tokio::select! {
                biased;
                n = control.read(&mut c[HEADER..]), if open[0] => (0, n?),
                n = input.read(&mut i[HEADER..]), if open[1] => (1, n?),
                n = clipboard.read(&mut b[HEADER..]), if open[2] => (CLIPBOARD, n?),
            }
        };
        let buf = match lane {
            0 => &mut c,
            1 => &mut i,
            _ => &mut b,
        };
        buf[0] = lane as u8;
        buf[1..HEADER].copy_from_slice(&(n as u16).to_be_bytes());
        writer.write_all(&buf[..HEADER + n]).await?;
        // TLS flush 只排空本地待写数据, 不等待对端确认. 空闲前必须排空最后一个短包.
        writer.flush().await?;
        if n == 0 {
            open[lane] = false;
        }
        burst = if lane == CLIPBOARD {
            0
        } else {
            burst.saturating_add(1)
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn bulk_stream_needs_no_reverse_traffic() {
        let (stream, mut peer) = tokio::io::duplex(2048);
        let (mut channels, _guard) = open(ByteStream::new(stream));
        let payload = vec![0x57; 4 * 1024 * 1024];
        let length = payload.len();
        let send = tokio::spawn(async move {
            channels.clipboard.write_all(&payload).await.unwrap();
        });
        let mut received = 0;
        tokio::time::timeout(Duration::from_secs(5), async {
            // 对端只读, 绝不向发送方回写任何数据.
            while received < length {
                assert_eq!(peer.read_u8().await.unwrap(), CLIPBOARD as u8);
                let size = peer.read_u16().await.unwrap() as usize;
                assert!((1..=MAX_PACKET).contains(&size));
                let mut buf = vec![0; size];
                peer.read_exact(&mut buf).await.unwrap();
                assert!(buf.iter().all(|&b| b == 0x57));
                received += size;
            }
            send.await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(received, length);
    }

    #[tokio::test]
    async fn invalid_lane_or_size_closes_session() {
        for header in [[3, 0, 1], [2, 128, 1]] {
            let (a, mut peer) = tokio::io::duplex(2048);
            let (mut channels, guard) = open(ByteStream::new(a));
            let mut failure = guard.failure();
            peer.write_all(&header).await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), failure.changed())
                .await
                .unwrap()
                .unwrap();
            assert!(failure.borrow().is_some());
            assert_eq!(
                channels.input.read_u8().await.unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[tokio::test]
    async fn dropping_guard_releases_channel_readers() {
        let (a, _peer) = tokio::io::duplex(2048);
        let (mut channels, guard) = open(ByteStream::new(a));
        drop(guard);
        let mut byte = [0];
        let n = tokio::time::timeout(Duration::from_secs(1), channels.input.read(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0);
    }
}
