//! 本机 TCP + mTLS 实验, 不读写系统剪贴板, 不用真实设备或持久证书.
use std::io;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use synly_core::device::TrustedDeviceConfig;
use synly_core::protocol::{
    ClipboardFile, ClipboardPayload, ControlMessage, Frame, FrameReader, TransferLimits,
};
use synly_core::transport::{
    auxiliary::{ClipboardLink, Routes, read_preamble},
    frames,
    stream::ByteStream,
};
use synly_core::{crypto, identity};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

// 在 TLS 解密之后计数. 达到阈值后暂停读取, 让发送方真正遭遇 TCP 反压.
struct Gate<R> {
    inner: R,
    bytes: Arc<AtomicUsize>,
    threshold: usize,
    paused: Option<oneshot::Sender<usize>>,
    resume: Option<oneshot::Receiver<()>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for Gate<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let received = self.bytes.load(Ordering::Relaxed);
        if received >= self.threshold {
            if let Some(tx) = self.paused.take() {
                let _ = tx.send(received);
            }
            if let Some(rx) = &mut self.resume {
                if Pin::new(rx).poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.resume = None;
            }
        }
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        self.bytes
            .fetch_add(buf.filled().len() - before, Ordering::Relaxed);
        result
    }
}

fn payload(size: usize) -> ClipboardPayload {
    ClipboardPayload {
        text: None,
        rich_text: None,
        html: None,
        image: None,
        files: vec![ClipboardFile {
            name: "bulk.bin".into(),
            bytes: vec![0x5a; size],
        }],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "手动运行 LAN 回环吞吐和抢占实验"]
async fn lan_throughput_and_preemption() {
    tokio::time::timeout(Duration::from_secs(30), run())
        .await
        .unwrap();
}

struct Pair {
    listener: TcpListener,
    routes: Routes,
    client: ClipboardLink,
    host: ClipboardLink,
    client_control: ByteStream,
    host_control: ByteStream,
}

async fn pair() -> Pair {
    let client = identity::generate_device_config("sender".into()).unwrap();
    let server = identity::generate_device_config("receiver".into()).unwrap();
    let trusted = TrustedDeviceConfig {
        device_id: client.device_id,
        device_name: client.device_name.clone(),
        public_key: client.identity_public_key.clone(),
        tls_root_certificate: crypto::device_tls_root_certificate(&client).unwrap(),
        trusted_at_ms: 0,
        last_seen_ms: 0,
        successful_sessions: 0,
    };
    let acceptor = crypto::build_server_acceptor(&server, &[trusted]).unwrap();
    let connector = crypto::build_client_connector(
        &client,
        &crypto::device_tls_root_certificate(&server).unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (c, s) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let (c, s) = (c.unwrap(), s.unwrap().0);
    c.set_nodelay(true).unwrap();
    s.set_nodelay(true).unwrap();
    let (c, s) = tokio::join!(
        connector.connect(crypto::server_name().unwrap(), c),
        acceptor.accept(s)
    );
    let (c, s) = (c.unwrap(), s.unwrap());
    let routes = Routes::default();
    let client = ClipboardLink::client(
        listener.local_addr().unwrap(),
        crypto::clipboard_client(&c).unwrap(),
    );
    let host = ClipboardLink::host(&routes, crypto::clipboard_server(&s).unwrap()).unwrap();
    Pair {
        listener,
        routes,
        client,
        host,
        client_control: ByteStream::new(c),
        host_control: ByteStream::new(s),
    }
}

async fn accept(
    listener: &TcpListener,
    routes: &Routes,
    host: &mut ClipboardLink,
) -> tokio_rustls::TlsStream<ByteStream> {
    let (mut socket, _) = listener.accept().await.unwrap();
    let id = read_preamble(&mut socket).await.unwrap();
    assert!(routes.dispatch(id, socket));
    host.establish().await.unwrap()
}

#[tokio::test]
async fn clipboard_reconnects_without_replacing_control_or_delivering_a_partial_file() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let Pair {
            listener,
            routes,
            client,
            mut host,
            client_control,
            host_control,
        } = pair().await;
        let (tx, _rx, _guard) = frames::open_lan(client_control, client, TransferLimits::default());
        let (tx, _delivery) = tx.reliable_clipboard();
        let mut ctrl = FrameReader::new(host_control);
        let mut first = accept(&listener, &routes, &mut host).await;
        tx.send(Frame::Clipboard(payload(8 * 1024 * 1024)))
            .await
            .unwrap();
        let mut prefix = [0; 4096];
        tokio::io::AsyncReadExt::read_exact(&mut first, &mut prefix)
            .await
            .unwrap();
        drop(first);
        tx.send(Frame::Control(ControlMessage::CapabilitiesAck {
            generation: 5,
        }))
        .await
        .unwrap();
        assert!(matches!(
            ctrl.read_frame_on_lane(false).await.unwrap(),
            Frame::Control(ControlMessage::CapabilitiesAck { generation: 5 })
        ));
        let mut next = payload(128);
        next.text = Some("替换断开的文件".to_owned());
        tx.send(Frame::Clipboard(next.clone())).await.unwrap();
        let second = accept(&listener, &routes, &mut host).await;
        let Frame::ClipboardTransfer(transfer) = FrameReader::new(second)
            .read_frame_on_lane(true)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(transfer.stamp.sequence, 2);
        assert_eq!(*transfer.payload, next);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn route_id_alone_cannot_authenticate_another_control_session() {
    let first = pair().await;
    let mut second = pair().await;
    let ClipboardLink::Client { connector, .. } = first.client else {
        panic!()
    };
    let ClipboardLink::Client {
        connector: current, ..
    } = &mut second.client
    else {
        panic!()
    };
    *current = connector;
    tokio::time::timeout(Duration::from_secs(5), async {
        let (server, client) = tokio::join!(
            async {
                let (mut socket, _) = second.listener.accept().await.unwrap();
                let id = read_preamble(&mut socket).await.unwrap();
                assert!(second.routes.dispatch(id, socket));
                second.host.establish().await
            },
            second.client.establish()
        );
        assert!(server.is_err() && client.is_err());
    })
    .await
    .unwrap();
}

async fn run() {
    let Pair {
        listener,
        routes,
        client,
        mut host,
        client_control,
        host_control,
    } = pair().await;
    let (tx, _rx, _wa) = frames::open_lan(client_control, client, TransferLimits::default());
    let (tx, _delivery) = tx.reliable_clipboard();
    let (read, write) = tokio::io::split(accept(&listener, &routes, &mut host).await);
    const SIZE: usize = 32 * 1024 * 1024;
    let (paused, blocked) = oneshot::channel();
    let (resume, gate) = oneshot::channel();
    let bytes = Arc::new(AtomicUsize::new(0));
    let read = Gate {
        inner: read,
        bytes: bytes.clone(),
        threshold: SIZE + SIZE / 2,
        paused: Some(paused),
        resume: Some(gate),
    };
    let (_tx, mut rx, _wb) = frames::open(
        host_control,
        Some(ByteStream::new(tokio::io::join(read, write))),
        TransferLimits::default(),
    );
    let data = payload(SIZE);
    let started = Instant::now();
    tx.send(Frame::Clipboard(data)).await.unwrap();
    let Frame::ClipboardTransfer(full) = rx.recv().await.unwrap().unwrap() else {
        panic!()
    };
    let elapsed = started.elapsed();
    assert_eq!(full.payload.files[0].bytes.len(), SIZE);
    assert!(full.payload.files[0].bytes.iter().all(|&b| b == 0x5a));
    tx.clipboard_receipt(full.stamp, true);
    drop(full);
    println!(
        "32 MiB 回环: {:.2} MB/s",
        SIZE as f64 / elapsed.as_secs_f64() / 1e6
    );

    tx.send(Frame::Clipboard(payload(SIZE))).await.unwrap();
    let before = blocked.await.unwrap();
    tx.send(Frame::Control(ControlMessage::CapabilitiesAck {
        generation: 17,
    }))
    .await
    .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        frame,
        Frame::Control(ControlMessage::CapabilitiesAck { generation: 17 })
    ));
    let latest = ClipboardPayload {
        text: Some("新内容".into()),
        files: vec![],
        ..payload(0)
    };
    let changed = Instant::now();
    tx.send(Frame::Clipboard(latest.clone())).await.unwrap();
    resume.send(()).unwrap();
    let Frame::ClipboardTransfer(next) = rx.recv().await.unwrap().unwrap() else {
        panic!()
    };
    let drained = bytes.load(Ordering::Relaxed) - before;
    assert!(next.payload.files.is_empty());
    assert_eq!(*next.payload, latest);
    assert!(drained < SIZE / 2);
    println!(
        "抢占用时: {:?}, 排空及新内容共 {} KiB",
        changed.elapsed(),
        drained / 1024
    );
}
