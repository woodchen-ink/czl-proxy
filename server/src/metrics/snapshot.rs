//! 推给中控的本节点实时数据 (每 15s), 数值一律是原始量, 由中控跨节点求和后再格式化

use super::latency_hist::LatencyHistSnapshot;
use super::node_series::NodeSeriesPoint;
use super::runtime_stats::RuntimeStats;
use super::state::{LATENCY_BUCKETS, RawPathStat, RefererStat, RequestLog};
use super::{Metrics, lock};
use crate::app::now_ms;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub struct LiveStats {
    pub uptime_sec: i64,
    pub active_requests: i64,
    pub requests_per_second: f64,
    pub current_bandwidth_bps: f64,
    pub bandwidth_history: BTreeMap<String, i64>,
    /// Go 版是 goroutine 数, 这里是 tokio 存活任务数
    pub num_goroutine: usize,
    /// Go 版是堆内存, 这里取进程 RSS
    pub memory_bytes: u64,
    pub latency_sum_ns: i64,
    pub min_latency_ns: i64,
    pub max_latency_ns: i64,
    pub total_bytes: i64,
    pub session_requests: i64,
    pub status_codes: BTreeMap<String, i64>,
    pub latency_distribution: BTreeMap<String, i64>,
    pub path_stats: Vec<RawPathStat>,
    pub top_referers: Vec<RefererStat>,
    pub recent_requests: Vec<RequestLog>,
    /// 最近 60 分钟的分钟桶, 中控据此画节点实时曲线, 不经 D1
    pub minute_series: Vec<NodeSeriesPoint>,
    pub runtime: RuntimeStats,
    pub latency_hist: LatencyHistSnapshot,
}

impl Metrics {
    pub fn live(&self) -> LiveStats {
        let runtime = lock(&self.runtime).sample(Instant::now());
        let now = now_ms();
        let now_sec = now / 1000;
        let uptime = self.started.elapsed();
        let tasks = tokio::runtime::Handle::try_current()
            .map(|h| h.metrics().num_alive_tasks())
            .unwrap_or_default();
        let st = self.state();
        LiveStats {
            uptime_sec: i64::try_from(uptime.as_secs()).unwrap_or(i64::MAX),
            active_requests: self.active.load(Ordering::Relaxed),
            requests_per_second: st.rps.per_second(now_sec, uptime.as_secs_f64()),
            current_bandwidth_bps: st.bandwidth.current_bps(now),
            bandwidth_history: st.bandwidth.history(),
            num_goroutine: tasks,
            memory_bytes: runtime.rss_bytes,
            latency_sum_ns: st.latency_sum_ns,
            min_latency_ns: if st.min_latency_ns == i64::MAX {
                0
            } else {
                st.min_latency_ns
            },
            max_latency_ns: st.max_latency_ns,
            total_bytes: st.total_bytes,
            session_requests: st.session_requests,
            status_codes: st
                .status_codes
                .iter()
                .map(|(c, n)| (c.to_string(), *n))
                .collect(),
            latency_distribution: LATENCY_BUCKETS
                .iter()
                .zip(st.latency_buckets)
                .map(|(b, n)| ((*b).to_owned(), n))
                .collect(),
            path_stats: st.path_stats(),
            top_referers: st.top_referers(),
            recent_requests: st.recent(),
            minute_series: st.node_series.minutes(now_sec),
            latency_hist: st.latency_hist.snapshot(now_sec),
            runtime,
        }
    }
}
