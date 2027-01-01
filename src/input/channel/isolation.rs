//! 用真实回环连接验证同端口分发和背压隔离, 不启动平台捕获或系统注入.
use super::{InputHostChannel, InputMessage, connect, read_message, read_preamble, write_message};
use std::time::Duration;
use synly_core::transport::auxiliary::{ClipboardLink, Routes};
use synly_core::{crypto, device::TrustedDeviceConfig, identity};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

#[tokio::test]
async fn control_and_input_progress_while_clipboard_reader_is_stopped() {
    tokio::time::timeout(Duration::from_secs(5), run())
        .await
        .unwrap()
        .unwrap();
}

async fn run() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let device = identity::generate_device_config("host".into())?;
    let client = identity::generate_device_config("client".into())?;
    let trusted = TrustedDeviceConfig {
        device_id: client.device_id,
        device_name: client.device_name.clone(),
        public_key: client.identity_public_key.clone(),
        tls_root_certificate: crypto::device_tls_root_certificate(&client)?,
        trusted_at_ms: 0,
        last_seen_ms: 0,
        successful_sessions: 0,
    };
    let acceptor = crypto::build_server_acceptor(&device, &[trusted])?;
    let connector =
        crypto::build_client_connector(&client, &crypto::device_tls_root_certificate(&device)?)?;
    let (client, (server, _)) = tokio::try_join!(TcpStream::connect(address), listener.accept())?;
    let (mut control_client, mut control_host) = tokio::try_join!(
        connector.connect(crypto::server_name()?, client),
        acceptor.accept(server)
    )?;
    let request = Uuid::new_v4().to_string();
    let client_secret = crypto::export_input_master_secret_from_client(&control_client, &request)?;
    let host_secret = crypto::export_input_master_secret_from_server(&control_host, &request)?;
    let routes = Routes::default();
    let mut clipboard_host =
        ClipboardLink::host(&routes, crypto::clipboard_server(&control_host)?)?;
    let mut clipboard_client =
        ClipboardLink::client(address, crypto::clipboard_client(&control_client)?);
    let channel = InputHostChannel::create()?;
    let id = channel.offer().session_id;
    let mut input = routes.register(id)?;
    assert!(routes.register(id).is_err());

    // 两条辅助连接并发到达, 只按前导 ID 分流, 然后独立验证各自的会话凭据.
    let dispatch = async {
        let mut clipboard_peer = None;
        for _ in 0..2 {
            let (mut socket, peer) = listener.accept().await?;
            let route = read_preamble(&mut socket).await?;
            if route != id {
                clipboard_peer = Some(peer);
            }
            assert!(routes.dispatch(route, socket));
        }
        anyhow::Ok(clipboard_peer.expect("必须接入独立剪贴板连接"))
    };
    let accept_input = async {
        let socket = input.recv().await.unwrap();
        channel
            .accept_after_preamble(socket, id, &host_secret)
            .await
    };
    let (clipboard_peer, mut file_rx, mut file_tx, mut input_rx, mut input_tx) = tokio::try_join!(
        dispatch,
        clipboard_host.establish(),
        clipboard_client.establish(),
        accept_input,
        connect(address, channel.offer(), &client_secret)
    )?;
    let ports = [
        control_client.get_ref().0.local_addr()?,
        clipboard_peer,
        input_tx.get_ref().0.local_addr()?,
    ];
    assert_eq!(
        ports
            .into_iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3
    );

    let flood = async {
        let bytes = vec![1u8; 64 * 1024];
        loop {
            file_tx.write_all(&bytes).await.unwrap();
        }
    };
    let independent = async {
        let mut start = [0u8; 1024];
        file_rx.read_exact(&mut start).await?;
        // 不再读取文件数据. 保持写入任务存活, 直至 TCP 发送队列积压.
        tokio::time::sleep(Duration::from_millis(30)).await;
        control_client.write_u32(42).await?;
        control_client.flush().await?;
        assert_eq!(control_host.read_u32().await?, 42);
        write_message(&mut input_tx, &InputMessage::Heartbeat { generation: 7 }).await?;
        assert!(matches!(
            read_message(&mut input_rx).await?,
            InputMessage::Heartbeat { generation: 7 }
        ));
        anyhow::Ok(())
    };
    tokio::select! { _ = flood => unreachable!(), result = independent => result? }
    // 输入重建时旧 ID 不再接纳迟到的连接, 主控制连接保持可用.
    drop(input);
    drop((input_rx, input_tx));
    let (_stale, (socket, _)) = tokio::try_join!(TcpStream::connect(address), listener.accept())?;
    assert!(!routes.dispatch(id, socket));
    control_host.write_u8(19).await?;
    control_host.flush().await?;
    assert_eq!(control_client.read_u8().await?, 19);
    Ok(())
}
