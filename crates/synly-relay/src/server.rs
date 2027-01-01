//! 仅在回环地址监听 HTTP/1.1, 由同机 HTTPS 反向代理终止外层 TLS.

use crate::{PAIRED, PROTOCOL, WAIT, valid_group, valid_token};
use anyhow::{Result, ensure};
use axum::{
    Router,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    time::{sleep, timeout},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    pub groups: HashMap<String, String>,
}

type Waiting = oneshot::Sender<(OnUpgrade, OwnedSemaphorePermit)>;
const MAX_SESSIONS: usize = 8;

struct Group {
    token: String,
    // None 是组内待接入的控制连接. 每个已认证会话另有一条独立剪贴板连接.
    waiting: Mutex<HashMap<Option<u128>, Waiting>>,
    capacity: Arc<Semaphore>,
    clipboard_capacity: Arc<Semaphore>,
}

#[derive(Deserialize)]
struct Route {
    group: String,
    role: String,
    id: Option<String>,
}

type Groups = Arc<HashMap<String, Group>>;

pub fn router(config: Config) -> Result<Router> {
    ensure!(
        config.version == 1 && !config.groups.is_empty(),
        "需要版本 1 和至少一个中转组"
    );
    let mut groups = HashMap::new();
    for (name, token) in config.groups {
        ensure!(
            valid_group(&name) && valid_token(&token),
            "中转组名或 Bearer Token 格式无效"
        );
        groups.insert(
            name,
            Group {
                token,
                waiting: Mutex::new(HashMap::new()),
                capacity: Arc::new(Semaphore::new(MAX_SESSIONS)),
                clipboard_capacity: Arc::new(Semaphore::new(MAX_SESSIONS)),
            },
        );
    }
    Ok(Router::new()
        .route("/v1/{group}/{role}", get(upgrade))
        .route("/v1/{group}/{role}/clipboard/{id}", get(upgrade))
        .with_state(Arc::new(groups)))
}

async fn upgrade(
    State(groups): State<Groups>,
    Path(Route {
        group: name,
        role,
        id,
    }): Path<Route>,
    mut request: Request,
) -> Result<impl IntoResponse, StatusCode> {
    let group = groups.get(&name).ok_or(StatusCode::UNAUTHORIZED)?;
    let headers = request.headers();
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !bool::from(token.as_bytes().ct_eq(group.token.as_bytes())) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if request.method() != axum::http::Method::GET
        || !headers.get(header::UPGRADE).is_some_and(|v| v == PROTOCOL)
        || !headers
            .get(header::CONNECTION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|s| s.trim().eq_ignore_ascii_case("upgrade"))
            })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let route = match id {
        None => None,
        Some(id) if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Some(u128::from_str_radix(&id, 16).map_err(|_| StatusCode::BAD_REQUEST)?)
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let stream = hyper::upgrade::on(&mut request);
    let mut waiting = group.waiting.lock().unwrap();
    waiting.retain(|_, tx| !tx.is_closed());
    match role.as_str() {
        "host" => {
            if waiting.contains_key(&route) {
                return Err(StatusCode::CONFLICT);
            }
            if route.is_some() && waiting.keys().flatten().count() >= MAX_SESSIONS {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
            let (tx, rx) = oneshot::channel();
            waiting.insert(route, tx);
            tokio::spawn(async move {
                if let Err(error) = forward(stream, rx, &name).await {
                    tracing::debug!(group = %name, %error, "中转连接结束");
                }
            });
        }
        "join" => {
            let capacity = if route.is_some() {
                &group.clipboard_capacity
            } else {
                &group.capacity
            };
            let permit = capacity
                .clone()
                .try_acquire_owned()
                .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
            let tx = waiting
                .remove(&route)
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            tx.send((stream, permit))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        _ => return Err(StatusCode::NOT_FOUND),
    }
    Ok((
        StatusCode::SWITCHING_PROTOCOLS,
        [(header::CONNECTION, "Upgrade"), (header::UPGRADE, PROTOCOL)],
    ))
}

async fn forward(
    host: OnUpgrade,
    mut next: oneshot::Receiver<(OnUpgrade, OwnedSemaphorePermit)>,
    group: &str,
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
    tracing::info!(%group, "同组连接已接通");
    // 任一端关闭就释放两端和组内名额, 不等待已失联设备的反向 EOF.
    let (mut hr, mut hw) = tokio::io::split(host);
    let (mut jr, mut jw) = tokio::io::split(join);
    tokio::select! {
        result = tokio::io::copy(&mut hr, &mut jw) => result?,
        result = tokio::io::copy(&mut jr, &mut hw) => result?,
    };
    tracing::info!(%group, "中转会话断开");
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
