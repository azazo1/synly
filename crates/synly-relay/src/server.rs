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

struct Group {
    token: String,
    // 一个待接入的 host 连接对应一个 join. 配对后 host 重新登记下一条连接.
    waiting: Mutex<Option<oneshot::Sender<(OnUpgrade, OwnedSemaphorePermit)>>>,
    capacity: Arc<Semaphore>,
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
                waiting: Mutex::new(None),
                capacity: Arc::new(Semaphore::new(8)),
            },
        );
    }
    Ok(Router::new()
        .route("/v1/{group}/{role}", get(upgrade))
        .with_state(Arc::new(groups)))
}

async fn upgrade(
    State(groups): State<Groups>,
    Path((name, role)): Path<(String, String)>,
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
    let stream = hyper::upgrade::on(&mut request);
    let mut waiting = group.waiting.lock().unwrap();
    match role.as_str() {
        "host" => {
            if waiting.as_ref().is_some_and(|tx| !tx.is_closed()) {
                return Err(StatusCode::CONFLICT);
            }
            let (tx, rx) = oneshot::channel();
            *waiting = Some(tx);
            tokio::spawn(async move {
                if let Err(error) = forward(stream, rx, &name).await {
                    tracing::debug!(group = %name, %error, "中转连接结束");
                }
            });
        }
        "join" => {
            let permit = group
                .capacity
                .clone()
                .try_acquire_owned()
                .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
            let tx = waiting.take().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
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
