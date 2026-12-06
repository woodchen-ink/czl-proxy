//! 指令执行: 串行 (清缓存 / pulse 可能耗时, 不阻塞读循环与保活), 执行后落盘游标再回 ack

use super::Client;
use super::protocol::{Ack, Inbound};
use crate::app::AppState;
use crate::cache::CacheManager;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::{info, warn};

pub async fn run(state: Arc<AppState>, client: Arc<Client>, mut rx: mpsc::Receiver<Inbound>) {
    while let Some(msg) = rx.recv().await {
        // 已执行过的 (重连补发与在途指令重叠) 只补 ack 不重做
        if msg.seq <= client.cursor() {
            client
                .send_json(&Ack {
                    t: "ack",
                    seq: msg.seq,
                    ok: true,
                    message: "already applied".into(),
                    result: Value::Null,
                })
                .await;
            continue;
        }
        let started = Instant::now();
        let result = execute(&state, &msg.kind, msg.payload).await;
        let ok = result.is_ok();
        info!(seq = msg.seq, kind = %msg.kind, ok, elapsed_ms = started.elapsed().as_millis(), "执行指令");
        client.set_cursor(msg.seq);
        let (result, message) = match result {
            Ok(v) => (v, String::new()),
            Err(e) => (Value::Null, e),
        };
        client
            .send_json(&Ack {
                t: "ack",
                seq: msg.seq,
                ok,
                message,
                result,
            })
            .await;
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CacheClear {
    #[serde(rename = "type")]
    kind: String,
    scope: String,
    prefix: String,
    urls: Vec<String>,
    url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CacheEnable {
    #[serde(rename = "type")]
    kind: String,
    enabled: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Unban {
    ip: String,
}

fn parse<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| e.to_string())
}

async fn execute(state: &AppState, kind: &str, payload: Value) -> Result<Value, String> {
    match kind {
        "cache_clear" => {
            let p: CacheClear = parse(payload)?;
            let n = clear_cache(state, p).await?;
            Ok(json!({ "cleared_items": n }))
        }
        "cache_enable" => {
            let p: CacheEnable = parse(payload)?;
            let cm = state.caches.by_type(&p.kind).ok_or("invalid cache type")?;
            cm.set_enabled(p.enabled);
            Ok(Value::Null)
        }
        // 配置热应用与重置统计都复用心跳下行的既有逻辑, 这里只是把下一次心跳提前
        "pulse" => {
            state.heartbeat.beat(state).await;
            Ok(Value::Null)
        }
        "unban" => {
            let p: Unban = parse(payload)?;
            if !state.live.get().config.security.ip_ban.enabled {
                return Ok(json!({ "unbanned": false }));
            }
            let unbanned = p.ip.trim().parse().is_ok_and(|ip| state.bans.unban(ip));
            Ok(json!({ "unbanned": unbanned }))
        }
        other => Err(format!("unknown command {other:?}")),
    }
}

async fn clear_cache(state: &AppState, p: CacheClear) -> Result<usize, String> {
    let kind = if p.kind.is_empty() { "all" } else { &p.kind };
    let targets: Vec<Arc<CacheManager>> = if kind == "all" {
        vec![
            Arc::clone(&state.caches.proxy),
            Arc::clone(&state.caches.mirror),
        ]
    } else {
        vec![Arc::clone(
            state.caches.by_type(kind).ok_or("invalid cache type")?,
        )]
    };
    let scope = match p.scope.as_str() {
        "all" | "prefix" | "urls" | "url" => p.scope.clone(),
        other => return Err(format!("unknown scope {other:?}")),
    };
    let url = single_cache_url(&p.url);
    let mut total = 0;
    for cm in targets {
        // 恢复未完成时清理会被随后恢复的旧条目抵消
        cm.wait_restored().await;
        let (scope, prefix, urls, url) =
            (scope.clone(), p.prefix.clone(), p.urls.clone(), url.clone());
        let n = tokio::task::spawn_blocking(move || match scope.as_str() {
            "all" => {
                cm.clear_all();
                0
            }
            "prefix" => cm.clear_by_prefix(&prefix),
            "urls" => cm.clear_by_urls(&urls),
            _ => cm.clear_by_url(&url),
        })
        .await
        .map_err(|e| {
            warn!(error = %e, "清缓存任务异常");
            e.to_string()
        })?;
        total += n;
    }
    Ok(total)
}

/// 完整 URL 取路径, 站内路径原样 (与 Go `normalizeSingleCacheURL` 一致)
fn single_cache_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('/') {
        return s.to_owned();
    }
    match url::Url::parse(s) {
        Ok(u) if !u.path().is_empty() => u.path().to_owned(),
        _ => s.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_url_normalization() {
        assert_eq!(single_cache_url(" /a/b?x=1 "), "/a/b?x=1");
        assert_eq!(single_cache_url("https://cdn.x/a/b?x=1"), "/a/b");
        assert_eq!(single_cache_url(""), "");
    }
}
