//! 已认证控制会话的独立 TCP 连接. 前导仅用于分发, 后续 TLS 必须独立认证.
use super::stream::ByteStream;
use crate::relay::{RelayConfig, Role};
use anyhow::{Context, Result, bail};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use uuid::Uuid;

const MAGIC: &[u8] = b"SYNLY-AUX\0\x01";
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn write_preamble<W: AsyncWrite + Unpin>(writer: &mut W, id: Uuid) -> Result<()> {
    let mut header = [0u8; MAGIC.len() + 16];
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    header[MAGIC.len()..].copy_from_slice(id.as_bytes());
    writer.write_all(&header).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_preamble<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Uuid> {
    let mut magic = [0; MAGIC.len()];
    reader.read_exact(&mut magic).await?;
    if magic != MAGIC {
        bail!("无法识别辅助连接前导");
    }
    let mut id = [0; 16];
    reader.read_exact(&mut id).await?;
    Ok(Uuid::from_bytes(id))
}

#[derive(Default, Clone)]
pub struct Routes(Arc<Mutex<HashMap<Uuid, mpsc::Sender<TcpStream>>>>);

pub struct Incoming {
    id: Uuid,
    routes: Routes,
    sockets: mpsc::Receiver<TcpStream>,
}

impl Routes {
    pub fn register(&self, id: Uuid) -> Result<Incoming> {
        let mut routes = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if id.is_nil() || routes.contains_key(&id) {
            bail!("辅助连接标识为空或已占用");
        }
        let (tx, sockets) = mpsc::channel(4);
        routes.insert(id, tx);
        Ok(Incoming {
            id,
            routes: self.clone(),
            sockets,
        })
    }

    pub fn dispatch(&self, id: Uuid, socket: TcpStream) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .is_some_and(|tx| tx.try_send(socket).is_ok())
    }
}

impl Incoming {
    pub fn id(&self) -> Uuid {
        self.id
    }
    pub async fn recv(&mut self) -> Option<TcpStream> {
        self.sockets.recv().await
    }
}

// 无论正常结束, 任务取消还是握手失败, 旧会话的路由都不能泄漏到下一次会话.
impl Drop for Incoming {
    fn drop(&mut self) {
        self.routes
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

pub enum ClipboardLink {
    RelayHost {
        relay: RelayConfig,
        id: Uuid,
        acceptor: TlsAcceptor,
    },
    RelayClient {
        relay: RelayConfig,
        id: Uuid,
        connector: TlsConnector,
    },
    Host {
        incoming: Incoming,
        acceptor: TlsAcceptor,
    },
    Client {
        address: SocketAddr,
        id: Uuid,
        connector: TlsConnector,
    },
}

impl ClipboardLink {
    pub fn host(routes: &Routes, (id, acceptor): (Uuid, TlsAcceptor)) -> Result<Self> {
        Ok(Self::Host {
            incoming: routes.register(id)?,
            acceptor,
        })
    }

    pub fn client(address: SocketAddr, (id, connector): (Uuid, TlsConnector)) -> Self {
        Self::Client {
            address,
            id,
            connector,
        }
    }

    pub fn for_client(
        address: Option<SocketAddr>,
        relay: Option<&RelayConfig>,
        (id, connector): (Uuid, TlsConnector),
    ) -> Result<Self> {
        match (address, relay) {
            (Some(address), None) => Ok(Self::client(address, (id, connector))),
            (None, Some(relay)) => Ok(Self::RelayClient {
                relay: relay.clone(),
                id,
                connector,
            }),
            _ => bail!("剪贴板需要且只能选择一种连接方式"),
        }
    }

    pub async fn establish(&mut self) -> Result<tokio_rustls::TlsStream<ByteStream>> {
        match self {
            Self::RelayHost {
                relay,
                id,
                acceptor,
            } => {
                let tunnel = relay.connect_clipboard(Role::Host, id.as_u128()).await?;
                let stream = tokio::time::timeout(
                    AUTH_TIMEOUT,
                    acceptor.accept(ByteStream::new(tunnel.stream)),
                )
                .await
                .context("中转剪贴板 TLS 接入超时")??;
                Ok(stream.into())
            }
            Self::RelayClient {
                relay,
                id,
                connector,
            } => {
                let tunnel = relay.connect_clipboard(Role::Join, id.as_u128()).await?;
                let stream = tokio::time::timeout(
                    AUTH_TIMEOUT,
                    connector.connect(
                        crate::crypto::server_name()?,
                        ByteStream::new(tunnel.stream),
                    ),
                )
                .await
                .context("中转剪贴板 TLS 连接超时")??;
                Ok(stream.into())
            }
            Self::Host { incoming, acceptor } => {
                let socket = incoming.recv().await.context("剪贴板路由已关闭")?;
                socket.set_nodelay(true)?;
                let stream =
                    tokio::time::timeout(AUTH_TIMEOUT, acceptor.accept(ByteStream::new(socket)))
                        .await
                        .context("剪贴板 TLS 接入超时")??;
                Ok(stream.into())
            }
            Self::Client {
                address,
                id,
                connector,
            } => tokio::time::timeout(AUTH_TIMEOUT, async {
                let mut socket = TcpStream::connect(*address).await?;
                socket.set_nodelay(true)?;
                write_preamble(&mut socket, *id).await?;
                let stream = connector
                    .connect(crate::crypto::server_name()?, ByteStream::new(socket))
                    .await?;
                Ok(stream.into())
            })
            .await
            .context("剪贴板 TCP 或 TLS 连接超时")?,
        }
    }
}
