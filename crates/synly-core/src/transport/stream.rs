//! 类型擦除的承载字节流.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// 只有直连设备地址能用于快速重连或辅助通道, 中转服务器不是目标设备.
pub struct SessionSocket {
    pub stream: ByteStream,
    pub direct: Option<std::net::SocketAddr>,
}

impl SessionSocket {
    pub fn direct(socket: tokio::net::TcpStream) -> std::io::Result<Self> {
        Ok(Self { direct: Some(socket.peer_addr()?), stream: ByteStream::new(socket) })
    }

    pub async fn join(relay: &crate::relay::RelayConfig, host_id: uuid::Uuid) -> anyhow::Result<Self> {
        let tunnel = relay.join(host_id).await?;
        Ok(Self { direct: None, stream: ByteStream::new(tunnel.stream) })
    }
}

pub trait AsyncByteStream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncByteStream for T {}

/// TLS 与业务层只依赖字节流, 系统地址由承载连接的元数据单独提供.
pub struct ByteStream(Box<dyn AsyncByteStream>);

impl ByteStream {
    pub fn new(stream: impl AsyncByteStream + 'static) -> Self {
        Self(Box::new(stream))
    }
}

impl fmt::Debug for ByteStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ByteStream").finish_non_exhaustive()
    }
}

impl AsyncRead for ByteStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for ByteStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}
