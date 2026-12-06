//! RPC: 中控现场查询本节点的本地状态 (封禁是节点本地的), 以及单节点滚动升级

use crate::app::AppState;
use crate::metrics::TZ_OFFSET_SECS;
use crate::security::{BanParams, cleanup_interval_minutes};
use crate::upgrade::Request as UpgradeRequest;
use crate::version::{self, VERSION};
use chrono::{DateTime, FixedOffset, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::time::Duration;

const UPGRADE_TIMEOUT: Duration = Duration::from_secs(240);
const DEFAULT_HISTORY: usize = 100;

/// 与 Go 版一致: 东八区 `YYYY-MM-DD HH:MM:SS`
fn fmt_time(t: DateTime<Utc>) -> String {
    let tz = i32::try_from(TZ_OFFSET_SECS)
        .ok()
        .and_then(FixedOffset::east_opt);
    match tz {
        Some(tz) => t.with_timezone(&tz).format("%Y-%m-%d %H:%M:%S").to_string(),
        None => t.format("%Y-%m-%d %H:%M:%S").to_string(),
    }
}

fn remaining_secs(end: DateTime<Utc>) -> i64 {
    (end - Utc::now()).num_seconds()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct IpParam {
    ip: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LimitParam {
    limit: i64,
}

pub async fn call(
    state: &AppState,
    base: &str,
    token: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let ban_enabled = state.live.get().config.security.ip_ban.enabled;
    match method {
        "security_banned" => {
            let list: Vec<Value> = if ban_enabled {
                state
                    .bans
                    .banned()
                    .into_iter()
                    .map(|(ip, end)| {
                        json!({
                            "ip": ip.to_string(),
                            "ban_end_time": fmt_time(end),
                            "remaining_seconds": remaining_secs(end),
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            Ok(json!({ "count": list.len(), "banned_ips": list }))
        }
        "security_stats" => Ok(security_stats(state, ban_enabled)),
        "security_check" => {
            let p: IpParam = serde_json::from_value(params).unwrap_or_default();
            let mut res = json!({ "ip": p.ip, "banned": false });
            if ban_enabled
                && let Ok(ip) = p.ip.trim().parse::<IpAddr>()
                && let Some(end) = state.bans.ban_end(ip)
            {
                res["banned"] = json!(true);
                res["ban_end_time"] = json!(fmt_time(end));
                res["remaining_seconds"] = json!(remaining_secs(end));
            }
            Ok(res)
        }
        "security_history" => {
            let p: LimitParam = serde_json::from_value(params).unwrap_or_default();
            let limit = usize::try_from(p.limit)
                .ok()
                .filter(|n| *n > 0)
                .unwrap_or(DEFAULT_HISTORY);
            security_history(state, ban_enabled, limit).await
        }
        "upgrade" => {
            // 滚动升级不走指令日志: 指令会在重连时补发, 7 天后重放一次旧版本升级是灾难
            let req: UpgradeRequest = serde_json::from_value(params).map_err(|e| e.to_string())?;
            let apply =
                state
                    .upgrader
                    .apply(&state.upstream, &req, base, token, version::build_time());
            match tokio::time::timeout(UPGRADE_TIMEOUT, apply).await {
                Ok(Ok(())) => Ok(json!({ "from": VERSION, "to": req.version })),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("upgrade timed out".into()),
            }
        }
        other => Err(format!("unknown rpc {other:?}")),
    }
}

fn security_stats(state: &AppState, enabled: bool) -> Value {
    if !enabled {
        return json!({
            "banned_ips_count": 0,
            "error_records_count": 0,
            "enabled": false,
            "config": {
                "ErrorThreshold": 0, "WindowMinutes": 0,
                "BanDurationMinutes": 0, "CleanupIntervalMinutes": 0,
            },
        });
    }
    let cfg = state.live.get().config.security.ip_ban.clone();
    let p = BanParams::from_config(&cfg);
    let (banned, errors) = state.bans.counts();
    json!({
        "banned_ips_count": banned,
        "error_records_count": errors,
        "enabled": true,
        "config": {
            "Enabled": true,
            "ErrorThreshold": p.threshold,
            "WindowMinutes": p.window.num_minutes(),
            "BanDurationMinutes": p.duration.num_minutes(),
            "CleanupIntervalMinutes": cleanup_interval_minutes(&cfg),
        },
    })
}

async fn security_history(state: &AppState, enabled: bool, limit: usize) -> Result<Value, String> {
    if !enabled {
        return Ok(json!({ "history": [], "total": 0 }));
    }
    let store = state.bans.store();
    let records = tokio::task::spawn_blocking(move || store.history(limit))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let items: Vec<Value> = records
        .into_iter()
        .map(|r| {
            let mut item = json!({
                "ip": r.ip,
                "ban_time": fmt_time(r.ban_time),
                "ban_end_time": fmt_time(r.ban_end_time),
                "reason": r.reason,
                "error_count": r.error_count,
                "is_active": r.is_active,
            });
            if let Some(t) = r.unban_time {
                item["unban_time"] = json!(fmt_time(t));
            }
            if !r.unban_reason.is_empty() {
                item["unban_reason"] = json!(r.unban_reason);
            }
            item
        })
        .collect();
    Ok(json!({ "total": items.len(), "history": items }))
}
