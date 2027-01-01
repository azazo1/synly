use crate::app::{configure_session_socket, print_host_ready, run_advertisement_updates};
use crate::config::SynlyConfig;
use crate::discovery::{self, Advertisement};
use crate::protocol::PROTOCOL_VERSION;
use crate::runtime_control::RuntimeEvent;
use crate::runtime_options::RuntimeOptions;
use anyhow::{Context, Result};
use std::{net::SocketAddr, time::Duration};
use synly_core::relay::{RelayConfig, RelayHost, Tunnel};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub(super) enum Listener {
    Lan(TcpListener),
    Relay(mpsc::Receiver<Tunnel>),
}

pub(super) enum Incoming {
    Lan(TcpStream),
    Relay(Tunnel),
}

impl Listener {
    pub(super) async fn start(
        config: &SynlyConfig,
        options: &RuntimeOptions,
        shutdown: CancellationToken,
    ) -> Result<(Self, JoinHandle<Result<()>>)> {
        if let Some(relay) = config.active_relay() {
            let (tx, rx) = mpsc::channel(1);
            let host = RelayHost {
                device_id: config.device.device_id,
                device_name: options.instance_name.clone().unwrap_or_else(|| config.device.device_name.clone()),
                protocol_version: PROTOCOL_VERSION,
            };
            tracing::info!(device = %host.device_id, "注册中转主机, 不监听局域网端口");
            let task = tokio::spawn(register(relay.clone(), host, tx, shutdown));
            return Ok((Self::Relay(rx), task));
        }
        let listener = TcpListener::bind(("0.0.0.0", options.pairing.port.unwrap_or(0)))
            .await
            .context("failed to bind TCP listener")?;
        let address = listener.local_addr()?;
        let port = address.port();
        let mut capabilities = options.control.capabilities();
        let initial = *capabilities.borrow_and_update();
        let details = Advertisement {
            protocol_version: PROTOCOL_VERSION,
            port,
            device: config.device.clone(),
            clipboard_mode: initial.clipboard_mode,
            audio_mode: initial.audio_mode,
            input_mode: initial.input_mode,
            instance_name: options.instance_name.clone(),
        };
        let advertisement = discovery::advertise(&details, &options.discovery).await?;
        let task = tokio::spawn(run_advertisement_updates(
            details,
            options.discovery.clone(),
            capabilities,
            options.control.tuning(),
            advertisement,
            shutdown,
        ));
        options.control.report(RuntimeEvent::Listening(address));
        print_host_ready(&config.device, options, port);
        Ok((Self::Lan(listener), task))
    }

    pub(super) async fn accept(&mut self) -> Result<(Incoming, SocketAddr)> {
        match self {
            Self::Lan(listener) => {
                let (socket, addr) = listener.accept().await?;
                configure_session_socket(&socket)?;
                Ok((Incoming::Lan(socket), addr))
            }
            Self::Relay(rx) => {
                let tunnel = rx.recv().await.context("中转注册任务已停止")?;
                let addr = tunnel.endpoint;
                Ok((Incoming::Relay(tunnel), addr))
            }
        }
    }
}

/// 直连时按前导分发输入和剪贴板辅助连接. 中转由服务器按会话路由分发.
pub(super) async fn route_lan(
    mut socket: TcpStream,
    address: SocketAddr,
    routes: &super::Routes,
) -> Option<TcpStream> {
    use synly_core::transport::auxiliary::read_preamble;
    use tokio::time::timeout;
    let mut first = [0];
    if !matches!(timeout(Duration::from_millis(100), socket.peek(&mut first)).await, Ok(Ok(1)) if first[0] == b'S')
    {
        return Some(socket);
    }
    match timeout(Duration::from_secs(1), read_preamble(&mut socket)).await {
        Ok(Ok(id)) => {
            if !routes.dispatch(id, socket) {
                tracing::warn!(%address, %id, "辅助连接没有对应的会话路由, 已拒绝");
            }
        }
        Ok(Err(error)) => tracing::warn!(%address, %error, "辅助连接前导验证失败"),
        Err(_) => tracing::warn!(%address, "辅助连接前导读取超时"),
    }
    None
}

// 单独持有待配对的连接, 避免 host 事件循环的 select 取消正在等待的注册.
async fn register(
    relay: RelayConfig,
    host: RelayHost,
    tx: mpsc::Sender<Tunnel>,
    shutdown: CancellationToken,
) -> Result<()> {
    let mut backoff = 1;
    loop {
        let result = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            _ = tx.closed() => return Ok(()),
            result = relay.register(&host) => result,
        };
        match result {
            Ok(tunnel) => {
                backoff = 1;
                tokio::select! {
                    _ = shutdown.cancelled() => return Ok(()),
                    result = tx.send(tunnel) => if result.is_err() { return Ok(()); },
                }
            }
            Err(error) => {
                tracing::warn!(%error, backoff, "中转连接失败, 稍后重新注册");
                tokio::select! {
                    _ = shutdown.cancelled() => return Ok(()),
                    _ = tx.closed() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                }
                backoff = (backoff * 2).min(20);
            }
        }
    }
}
