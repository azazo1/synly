//! 中转只负责分组和接通字节流. 设备认证和业务数据仍走 Synly 会话.

#[cfg(feature = "server")]
pub mod server;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode, Url, header, redirect};
use serde::{Deserialize, Serialize};
use std::{fmt, net::SocketAddr, time::Duration};
use tokio::{io::AsyncReadExt, time::timeout};

pub const PROTOCOL: &str = "synly-relay-v1";
pub const WAIT: u8 = 0;
pub const PAIRED: u8 = 1;

pub fn valid_group(group: &str) -> bool {
    (1..=64).contains(&group.len())
        && group
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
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
    pub group: String,
    pub bearer_token: String,
}

impl fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayConfig")
            .field("group", &self.group)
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
            valid_group(&self.group),
            "中转组名应为 1-64 位英文字母, 数字, - 或 _"
        );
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

    pub async fn connect(&self, role: Role) -> Result<Tunnel> {
        self.connect_route(role, None).await
    }

    /// 独立剪贴板连接按已认证控制会话导出的路由 ID 配对.
    pub async fn connect_clipboard(&self, role: Role, id: u128) -> Result<Tunnel> {
        self.connect_route(role, Some(id)).await
    }

    async fn connect_route(&self, role: Role, route: Option<u128>) -> Result<Tunnel> {
        let mut url = self.validate()?;
        let action = match role {
            Role::Host => "host",
            Role::Join => "join",
        };
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("中转地址无法追加路径"))?
            .pop_if_empty()
            .extend(["v1", self.group.as_str(), action]);
        if let Some(id) = route {
            url.path_segments_mut()
                .map_err(|_| anyhow::anyhow!("中转地址无法追加路径"))?
                .push("clipboard")
                .push(&format!("{id:032x}"));
        }
        let client = Client::builder()
            .http1_only()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .tcp_keepalive(Duration::from_secs(20))
            .build()?;
        let mut tunnel = timeout(Duration::from_secs(12), async {
            let response = client
                .get(url)
                .bearer_auth(&self.bearer_token)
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
        tracing::info!(group = %self.group, ?role, "已接入中转服务, 等待同组设备");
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
