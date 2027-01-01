use super::*;
use crate::host::ActiveSlot;
use crate::protocol::ClipboardFile;
use crate::runtime_options::runtime_options_from_config;
use synly_core::transport::frames;
use synly_relay::{RelayConfig, RelayHost, server};

#[tokio::test]
async fn relay_pin_and_clipboard_file() {
    time::timeout(Duration::from_secs(10), check_transfer())
        .await
        .unwrap()
        .unwrap();
}

async fn check_transfer() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let relay = RelayConfig {
        server_url: format!("http://{}", listener.local_addr()?),
        bearer_token: "test-only-bearer-token".into(),
    };
    let router = server::router(server::Config {
        version: 1,
        bearer_token: relay.bearer_token.clone(),
    })?;
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut host = tests::sample_config_with_trusted_devices(vec![]);
    host.device = synly_core::identity::generate_device_config("host".into())?;
    host.runtime.connection = Some(ConnectionPreference::Host);
    host.runtime.accept = true;
    host.runtime.trust_device = false;
    host.runtime.clipboard_mode = ClipboardMode::Both;
    host.relay = Some(crate::config::RelaySettings {
        enabled: true,
        host_via_relay: true,
        selected_host: None,
        endpoint: relay.clone(),
    });
    let mut client = host.clone();
    client.device = synly_core::identity::generate_device_config("join".into())?;
    client.select_peer(&format!("relay:{}", host.device.device_id))?;
    client.runtime.peer_query.clear();
    let pin = Some("123456".to_owned());
    let mut options = runtime_options_from_config(&host, pin.clone(), false)?;
    let caps = *options.control.capabilities().borrow();
    let tuning = options.control.tuning().borrow().clone();
    let (control, _events) = RuntimeControl::new(caps, tuning);
    options.control = control;
    let join_options = runtime_options_from_config(&client, pin, false)?;
    let peer = choose_peer(
        join_options.pairing.peer_query.as_deref(),
        Duration::ZERO,
        false,
        &caps,
        &join_options.discovery,
    )
    .await?;
    assert_eq!(peer, PeerTarget::Relay);
    let accept = async {
        let tunnel = relay.register(&RelayHost {
            device_id: host.device.device_id,
            device_name: host.device.device_name.clone(),
            protocol_version: crate::protocol::PROTOCOL_VERSION,
        }).await?;
        let reserver = ActiveSlotReserver::new(Arc::new(std::sync::Mutex::new(
            ActiveSlot::with_preferred(None),
        )));
        let (session, _reservation) = handle_incoming_connection(
            BufReader::new(ByteStream::new(tunnel.stream)),
            tunnel.endpoint,
            &mut PairingThrottle::default(),
            &mut host,
            &options,
            &reserver,
        )
        .await?
        .context("中转配对未完成")?;
        Ok::<_, anyhow::Error>(session)
    };
    let join = async {
        loop {
            match connect_to_peer(&peer, &mut client, &join_options).await {
                Err(error) if error.downcast_ref::<PairingTerminal>().is_none() => {
                    tokio::task::yield_now().await
                }
                result => break result,
            }
        }
    };
    let (inbound, outbound) = tokio::try_join!(accept, join)?;
    assert_eq!(inbound.remote.device_id, client.device.device_id);
    assert_eq!(outbound.remote.device_id, host.device.device_id);
    assert!(outbound.remote_socket_addr.is_none());
    let payload = ClipboardPayload {
        text: Some("中转".into()),
        rich_text: None,
        html: None,
        image: None,
        files: vec![ClipboardFile {
            name: "example.bin".into(),
            bytes: vec![0x5a; 1024 * 1024 + 7],
        }],
    };
    let a = outbound.clipboard_link(None)?;
    let b = inbound.clipboard_link(None)?;
    let (tx, _outbox, _writer) = frames::open_lan(
        ByteStream::new(outbound.stream),
        a,
        join_options.transfer_limits,
    );
    let (tx, _sender) = tx.reliable_clipboard();
    let (_tx, mut inbox, _reader) =
        frames::open_lan(ByteStream::new(inbound.stream), b, options.transfer_limits);
    tx.send(Frame::Clipboard(payload.clone())).await?;
    let Frame::ClipboardTransfer(received) = inbox.recv().await.context("通道提前关闭")??
    else {
        bail!("未收到剪贴板帧")
    };
    assert_eq!(payload, *received.payload);
    tx.clipboard_receipt(received.stamp, true);
    Ok(())
}
