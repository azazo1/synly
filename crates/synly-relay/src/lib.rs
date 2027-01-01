//! 中转只负责发现主机和接通字节流. 设备认证和业务数据仍走 Synly 会话.

#[cfg(feature = "server")]
pub mod server;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode, Url, header, redirect};
use serde::{Deserialize, Serialize};
use std::{fmt, net::SocketAddr, time::Duration};
use tokio::{io::AsyncReadExt, time::timeout};
use uuid::Uuid;

pub const PROTOCOL: &str = "synly-relay-v1";
pub const WAIT: u8 = 0;
pub const PAIRED: u8 = 1;

const MAX_HOSTS: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayHost {
    pub device_id: Uuid,
    pub device_name: String,
    pub protocol_version: u16,
}

impl RelayHost {
    fn valid(&self) -> bool {
        !self.device_id.is_nil() && self.protocol_version != 0 && !self.device_name.trim().is_empty()
            && self.device_name.len() <= 256 && !self.device_name.chars().any(char::is_control)
    }
}

pub fn valid_token(token: &str) -> bool {
    let body = token.trim_end_matches('=');
    (16..=512).contains(&token.len())
        && body.len() >= 16
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    pub server_url: String,
    pub bearer_token: String,
}

impl fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayConfig")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Host,
    Join,
}

pub struct Tunnel {
    pub stream: reqwest::Upgraded,
    /// 中转端点, 仅用于连接诊断, 不能当作设备直连地址.
    pub endpoint: SocketAddr,
}

impl RelayConfig {
    pub fn validate(&self) -> Result<Url> {
        ensure!(
            valid_token(&self.bearer_token),
            "中转 Bearer Token 格式不正确"
        );
        let url = Url::parse(&self.server_url).context("中转地址无效")?;
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "中转地址不能包含用户信息, 查询参数或片段"
        );
        ensure!(
            url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))),
            "中转必须使用 HTTPS, 仅本机回环地址允许 HTTP"
        );
        Ok(url)
    }

    fn request(&self, path: &[&str]) -> Result<reqwest::RequestBuilder> {
        let mut url = self.validate()?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("中转地址无法追加路径"))?
            .pop_if_empty().push("v1").extend(path);
        let client = Client::builder()
            .http1_only()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .tcp_keepalive(Duration::from_secs(20))
            .build()?;
        Ok(client.get(url).bearer_auth(&self.bearer_token))
    }

    pub async fn browse(&self) -> Result<Vec<RelayHost>> {
        let mut response = self.request(&["hosts"])?
            .timeout(Duration::from_secs(4)).send().await.context("无法查询中转主机")?;
        ensure!(response.status() == StatusCode::OK, "中转发现失败: {}", response.status());
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(data.len() + chunk.len() <= 128 * 1024, "中转发现响应过大");
            data.extend_from_slice(&chunk);
        }
        let mut hosts: Vec<RelayHost> = serde_json::from_slice(&data).context("中转服务返回了无效的设备列表")?;
        ensure!(hosts.len() <= MAX_HOSTS && hosts.iter().all(RelayHost::valid), "中转设备信息无效");
        hosts.sort_by_key(|host| host.device_id);
        hosts.dedup_by_key(|host| host.device_id);
        hosts.sort_by(|a, b| a.device_name.cmp(&b.device_name));
        Ok(hosts)
    }

    pub async fn register(&self, host: &RelayHost) -> Result<Tunnel> {
        ensure!(host.valid(), "中转主机信息无效");
        let request = self.request(&["host", &host.device_id.to_string()])?
            .header("synly-name", URL_SAFE_NO_PAD.encode(&host.device_name))
            .header("synly-version", host.protocol_version);
        Self::connect_route(Role::Host, request).await
    }

    pub async fn join(&self, host_id: Uuid) -> Result<Tunnel> {
        let request = self.request(&["join", &host_id.to_string()])?;
        Self::connect_route(Role::Join, request).await
    }

    /// 独立剪贴板连接按已认证控制会话导出的路由 ID 配对.
    pub async fn connect_clipboard(&self, role: Role, id: u128) -> Result<Tunnel> {
        let action = match role {
            Role::Host => "host",
            Role::Join => "join",
        };
        let request = self.request(&[action, "clipboard", &format!("{id:032x}")])?;
        Self::connect_route(role, request).await
    }

    async fn connect_route(role: Role, request: reqwest::RequestBuilder) -> Result<Tunnel> {
        let mut tunnel = timeout(Duration::from_secs(12), async {
            let response = request
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, PROTOCOL)
                .send()
                .await
                .context("连接中转服务失败")?;
            ensure!(
                response.status() == StatusCode::SWITCHING_PROTOCOLS,
                "中转接入失败: {}",
                response.status()
            );
            ensure!(
                response
                    .headers()
                    .get(header::UPGRADE)
                    .is_some_and(|v| v == PROTOCOL),
                "中转协议不匹配"
            );
            let endpoint = response.remote_addr().context("中转连接缺少端点地址")?;
            Ok::<_, anyhow::Error>(Tunnel {
                stream: response.upgrade().await?,
                endpoint,
            })
        })
        .await
        .context("中转接入超时")??;
        tracing::info!(?role, "已接入中转服务, 等待对端");
        // 等待期间才有心跳. 接通后不再插入控制字节, 也不额外缓存文件.
        loop {
            let signal = timeout(Duration::from_secs(40), tunnel.stream.read_u8())
                .await
                .context("等待中转心跳超时")??;
            match signal {
                PAIRED => return Ok(tunnel),
                WAIT if role == Role::Host => continue,
                _ => anyhow::bail!("中转服务状态无效"),
            }
        }
    }
}
