//! 提供 HTTP/1.1 中转, 默认仅监听回环地址. 可由反向代理提供 HTTPS 入口.

use crate::{MAX_HOSTS, PAIRED, PROTOCOL, RelayHost, WAIT, valid_token};
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::{collections::HashMap, sync::{Arc, Mutex}, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    time::{sleep, timeout},
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "config_version")]
    pub version: u32,
    pub bearer_token: String,
}

fn config_version() -> u32 { 1 }

const MAX_SESSIONS: usize = 8;
const MAX_CLIPBOARD: usize = MAX_HOSTS * MAX_SESSIONS;
type Waiting = oneshot::Sender<(OnUpgrade, OwnedSemaphorePermit)>;

struct HostSlot {
    info: RelayHost,
    waiting: Option<Waiting>,
    capacity: Arc<Semaphore>,
}

#[derive(Default)]
struct Registry {
    hosts: HashMap<Uuid, HostSlot>,
    // 剪贴板由已认证会话导出的随机 ID 路由, 不进入设备列表.
    clipboard: HashMap<Uuid, Waiting>,
}

impl Registry {
    fn prune(&mut self) {
        self.hosts.retain(|_, slot| {
            if slot.waiting.as_ref().is_some_and(Waiting::is_closed) {
                slot.waiting = None;
            }
            slot.waiting.is_some() || slot.capacity.available_permits() < MAX_SESSIONS
        });
        self.clipboard.retain(|_, tx| !tx.is_closed());
    }
}

struct Server {
    token: String,
    registry: Mutex<Registry>,
    clipboard_capacity: Arc<Semaphore>,
}

impl Server {
    fn authorize(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let token = headers.get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        if !bool::from(token.as_bytes().ct_eq(self.token.as_bytes())) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(())
    }
}

pub fn router(config: Config) -> Result<Router> {
    ensure!(config.version == config_version() && valid_token(&config.bearer_token), "中转配置版本或 Bearer Token 无效");
    Ok(Router::new()
        .route("/v1/hosts", get(hosts))
        .route("/v1/{role}/{host}", get(upgrade))
        .route("/v1/{role}/clipboard/{channel}", get(upgrade))
        .with_state(Arc::new(Server {
            token: config.bearer_token,
            registry: Mutex::new(Registry::default()),
            clipboard_capacity: Arc::new(Semaphore::new(MAX_CLIPBOARD)),
        })))
}

async fn hosts(State(server): State<Arc<Server>>, headers: HeaderMap) -> Result<impl IntoResponse, StatusCode> {
    server.authorize(&headers)?;
    let mut registry = server.registry.lock().unwrap();
    registry.prune();
    let available = registry.hosts.values()
        .filter(|slot| slot.waiting.is_some() && slot.capacity.available_permits() > 0)
        .map(|slot| slot.info.clone()).collect::<Vec<_>>();
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(available)))
}

#[derive(Deserialize)]
struct Route {
    role: String,
    host: Option<Uuid>,
    channel: Option<Uuid>,
}

fn advertised_host(device_id: Uuid, headers: &HeaderMap) -> Result<RelayHost, StatusCode> {
    let device_name = headers.get("synly-name")
        .and_then(|v| URL_SAFE_NO_PAD.decode(v.as_bytes()).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let protocol_version = headers.get("synly-version")
        .and_then(|v| v.to_str().ok()?.parse().ok()).ok_or(StatusCode::BAD_REQUEST)?;
    let info = RelayHost { device_id, device_name, protocol_version };
    info.valid().then_some(info).ok_or(StatusCode::BAD_REQUEST)
}

async fn upgrade(
    State(server): State<Arc<Server>>,
    Path(route): Path<Route>,
    mut request: Request,
) -> Result<impl IntoResponse, StatusCode> {
    let headers = request.headers();
    server.authorize(headers)?;
    if request.method() != axum::http::Method::GET
        || !headers.get(header::UPGRADE).is_some_and(|v| v == PROTOCOL)
        || !headers.get(header::CONNECTION).and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|s| s.trim().eq_ignore_ascii_case("upgrade")))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut registry = server.registry.lock().unwrap();
    registry.prune();
    match route.role.as_str() {
        "host" => {
            let (tx, rx) = oneshot::channel();
            if let Some(id) = route.host {
                let info = advertised_host(id, headers)?;
                if registry.hosts.len() >= MAX_HOSTS && !registry.hosts.contains_key(&id) {
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
                let slot = registry.hosts.entry(id).or_insert_with(|| HostSlot {
                    info: info.clone(), waiting: None, capacity: Arc::new(Semaphore::new(MAX_SESSIONS)),
                });
                if slot.waiting.is_some() { return Err(StatusCode::CONFLICT); }
                slot.info = info;
                slot.waiting = Some(tx);
            } else {
                let id = route.channel.ok_or(StatusCode::BAD_REQUEST)?;
                if registry.clipboard.contains_key(&id) { return Err(StatusCode::CONFLICT); }
                if registry.clipboard.len() >= MAX_CLIPBOARD { return Err(StatusCode::TOO_MANY_REQUESTS); }
                registry.clipboard.insert(id, tx);
            }
            let stream = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                if let Err(error) = forward(stream, rx).await {
                    tracing::debug!(%error, "中转连接结束");
                }
            });
        }
        "join" => {
            let (tx, permit) = if let Some(id) = route.host {
                let slot = registry.hosts.get_mut(&id).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
                let permit = slot.capacity.clone().try_acquire_owned().map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
                (slot.waiting.take(), permit)
            } else {
                let id = route.channel.ok_or(StatusCode::BAD_REQUEST)?;
                let permit = server.clipboard_capacity.clone().try_acquire_owned().map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
                (registry.clipboard.remove(&id), permit)
            };
            tx.ok_or(StatusCode::SERVICE_UNAVAILABLE)?
                .send((hyper::upgrade::on(&mut request), permit))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        _ => return Err(StatusCode::NOT_FOUND),
    }
    Ok((StatusCode::SWITCHING_PROTOCOLS, [(header::CONNECTION, "Upgrade"), (header::UPGRADE, PROTOCOL)]))
}

async fn forward(
    host: OnUpgrade,
    mut next: oneshot::Receiver<(OnUpgrade, OwnedSemaphorePermit)>,
) -> Result<()> {
    let mut host = TokioIo::new(timeout(Duration::from_secs(10), host).await??);
    let (join, _permit) = loop {
        tokio::select! {
            result = &mut next => break result?,
            _ = host.read_u8() => return Ok(()),
            _ = sleep(Duration::from_secs(15)) => timeout(Duration::from_secs(5), host.write_u8(WAIT)).await??,
        }
    };
    let mut join = TokioIo::new(timeout(Duration::from_secs(10), join).await??);
    tokio::try_join!(host.write_u8(PAIRED), join.write_u8(PAIRED))?;
    tracing::info!("中转连接已接通");
    let (mut hr, mut hw) = tokio::io::split(host);
    let (mut jr, mut jw) = tokio::io::split(join);
    tokio::select! {
        result = tokio::io::copy(&mut hr, &mut jw) => result?,
        result = tokio::io::copy(&mut jr, &mut hw) => result?,
    };
    tracing::info!("中转会话断开");
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
