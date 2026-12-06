//! 5 分钟心跳: 本节点统计全量上报 D1 (`/metrics/bulk`), 同一请求上行游标、下行比游标新的配置与重置代际
//!
//! 定时器与中控 `pulse` 指令可能并发触发, 心跳整体串行。上报间隔受 D1 每日写入行数约束
//! (约 100 行 / 节点 / 次), 不要单独调小; 窗口只为容忍连续上报失败留补传余量。

mod payload;
mod resets;

use crate::app::{AppState, now_ms};
use crate::d1::{ConfigSync, Cursors, D1Client, PulseState, rebuild_config};
use crate::metrics::PathCounters;
use resets::ResetSeen;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

pub const INTERVAL: Duration = Duration::from_secs(300);
/// 小时桶上报窗口, 容忍约 6 小时的连续上报失败
const UPLOAD_HOURS: usize = 6;
/// 天桶上报窗口, 覆盖跨日边界并留一天余量
const UPLOAD_DAYS: usize = 2;
/// 每 12 小时清理一次 D1 旧数据
const PRUNE_EVERY: u64 = 12 * 3600 / INTERVAL.as_secs();
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(15);
pub const RESET_SEEN_FILE: &str = "data/reset_seen";

pub struct Heartbeat {
    /// 心跳串行锁, 内容是已完成的次数 (按次数触发清理)
    beats: tokio::sync::Mutex<u64>,
    resets: ResetSeen,
}

impl Heartbeat {
    pub fn new(reset_seen_file: impl Into<PathBuf>) -> Self {
        Self {
            beats: tokio::sync::Mutex::new(0),
            resets: ResetSeen::load(reset_seen_file.into()),
        }
    }

    /// 启动恢复: 读回本节点自己的累计计数 (绝不读全节点合计, 否则每次重启放大一轮),
    /// 再按位点补应用重置代际 (堵"上报了旧值后、收到 marker 前崩溃"的缝)
    pub async fn restore(&self, state: &AppState) {
        let Some(sync) = &state.sync else {
            return;
        };
        let fetched = tokio::time::timeout(
            REQUEST_TIMEOUT,
            sync.client().bulk_fetch_node(&state.node_id),
        )
        .await;
        match fetched {
            Ok(Ok(bulk)) => {
                let (paths, codes, latency) = payload::restore_parts(bulk);
                info!(
                    paths = paths.len(),
                    status_codes = codes.len(),
                    "已从 D1 恢复本节点累计统计"
                );
                state.metrics.restore(paths, &codes, &latency);
            }
            Ok(Err(e)) => warn!(error = %e, "读取本节点累计统计失败, 从零开始"),
            Err(_) => warn!("读取本节点累计统计超时, 从零开始"),
        }
        let catch_up = self
            .resets
            .catch_up(sync.client(), &state.metrics, &state.node_id);
        if tokio::time::timeout(CATCH_UP_TIMEOUT, catch_up)
            .await
            .is_err()
        {
            warn!("启动补应用重置代际超时, 下个心跳重试");
        }
    }

    /// 上报一次并应用下行状态; 未接 D1 时什么都不做
    pub async fn beat(&self, state: &AppState) {
        let Some(sync) = &state.sync else {
            return;
        };
        let mut beats = self.beats.lock().await;
        let now = now_ms();
        let data = state
            .metrics
            .upload_data(now / 1000, UPLOAD_HOURS, UPLOAD_DAYS);
        let cursors = Cursors {
            config_version: sync.cursor(),
            reset_seen: self.resets.seen(),
        };
        let body = payload::build(data, &state.node_id, now, cursors);
        let counts = (
            body.path_stats.len(),
            body.timeseries.len(),
            body.referer_daily.len(),
        );
        match tokio::time::timeout(REQUEST_TIMEOUT, sync.client().bulk_upload(&body)).await {
            Ok(Ok(pulse)) => {
                info!(
                    path_stats = counts.0,
                    timeseries = counts.1,
                    referer = counts.2,
                    "心跳上报完成"
                );
                self.resets
                    .apply(sync.client(), &state.metrics, &state.node_id, &pulse.resets)
                    .await;
                apply_config(state, sync, pulse);
            }
            Ok(Err(e)) => warn!(error = %e, "心跳上报失败"),
            Err(_) => warn!("心跳上报超时"),
        }
        *beats += 1;
        if (*beats).is_multiple_of(PRUNE_EVERY) {
            prune(sync.client(), now).await;
        }
    }

    /// 定时心跳; 首次在一个周期后 (启动时刚恢复过)
    pub fn spawn(state: &Arc<AppState>) {
        if state.sync.is_none() {
            return;
        }
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let mut tick =
                tokio::time::interval_at(tokio::time::Instant::now() + INTERVAL, INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                state.heartbeat.beat(&state).await;
            }
        });
    }
}

/// 远端配置版本比位点新且带了数据 → 热应用 (只触发本地重建, 节点不回写 D1)
fn apply_config(state: &AppState, sync: &ConfigSync, pulse: PulseState) {
    if pulse.config_version <= sync.cursor()
        || (pulse.config_maps.is_empty() && pulse.config_other.is_empty())
    {
        return;
    }
    let data = rebuild_config(&pulse.config_maps, &pulse.config_other);
    match state.config.apply_remote(data) {
        Ok(()) => {
            sync.advance_cursor(pulse.config_version);
            info!(version = pulse.config_version, "已热应用心跳带回的远端配置");
        }
        Err(e) => warn!(version = pulse.config_version, error = %e, "远端配置热应用失败"),
    }
}

/// 清理 31 天前的小时序列、35 天前的天序列与重置 marker (离线超过窗口的节点, 其 D1 行早已被删)
async fn prune(client: &D1Client, now_ms: i64) {
    let now_sec = now_ms / 1000;
    match client.prune_timeseries(now_sec / 3600 - 31 * 24).await {
        Ok(n) if n > 0 => info!(deleted = n, "已清理 31 天前的时间序列"),
        Ok(_) => {}
        Err(e) => warn!(error = %e, "清理旧时间序列失败"),
    }
    match client.prune_referer_daily(now_sec / 86_400 - 35).await {
        Ok(n) if n > 0 => info!(deleted = n, "已清理 35 天前的 referer 天序列"),
        Ok(_) => {}
        Err(e) => warn!(error = %e, "清理旧 referer 天序列失败"),
    }
    if let Err(e) = resets::prune(client, now_ms - 35 * 86_400_000).await {
        warn!(error = %e, "清理旧重置代际失败");
    }
}

/// 恢复用: D1 行 → 内存计数
fn counters_from_row(r: &crate::d1::PathStatRow) -> PathCounters {
    PathCounters {
        request_count: r.request_count,
        error_count: r.error_count,
        bytes_transferred: r.bytes_transferred,
        total_latency_ns: r.total_latency_ns,
        last_access_time: r.last_access_time,
        status_2xx: r.status_2xx,
        status_3xx: r.status_3xx,
        status_4xx: r.status_4xx,
        status_5xx: r.status_5xx,
        cache_hits: r.cache_hits,
        cache_misses: r.cache_misses,
        bytes_saved: r.bytes_saved,
    }
}
