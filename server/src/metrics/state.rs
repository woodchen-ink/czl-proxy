//! 收集器内部状态: 全部在一把锁下, 由消费任务按批写入, 快照与心跳读取

use super::latency_hist::LatencyHist;
use super::node_series::{BIG_TRANSFER_BYTES, NodeSample, NodeSeries};
use super::path_series::PathSeries;
use super::rates::{Bandwidth, RequestsWindow};
use super::referer_daily::{RefererDaily, TZ_OFFSET_SECS, referer_host};
use super::{RefererAction, Sample};
use chrono::{DateTime, FixedOffset, Offset, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};

const RECENT_CAPACITY: usize = 100;
const TOP_REFERERS: usize = 20;
/// 引用来源 (完整 URL) 统计超过一天没访问即清理
const REFERER_TTL_SECS: i64 = 86_400;
const COMMON_STATUS: [u16; 15] = [
    200, 201, 204, 301, 302, 304, 400, 401, 403, 404, 429, 500, 502, 503, 504,
];
/// 延迟分布的桶名, 与中控 `latency_distribution.bucket` 一致
pub const LATENCY_BUCKETS: [&str; 5] = ["lt10ms", "10-50ms", "50-200ms", "200-1000ms", "gt1s"];

/// 逐路径累计原值 (JSON 字段名与快照 / D1 列一致)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PathCounters {
    pub request_count: i64,
    pub error_count: i64,
    pub bytes_transferred: i64,
    pub total_latency_ns: i64,
    pub last_access_time: i64,
    pub status_2xx: i64,
    pub status_3xx: i64,
    pub status_4xx: i64,
    pub status_5xx: i64,
    pub cache_hits: i64,
    pub cache_misses: i64,
    pub bytes_saved: i64,
}

impl PathCounters {
    fn add_basic(&mut self, s: &Sample, now_sec: i64) {
        self.request_count += 1;
        if s.status >= 400 {
            self.error_count += 1;
        }
        self.bytes_transferred += s.bytes;
        self.total_latency_ns += s.latency_ns();
        self.last_access_time = now_sec;
    }

    fn add(&mut self, s: &Sample, now_sec: i64) {
        self.add_basic(s, now_sec);
        match s.status {
            200..=299 => self.status_2xx += 1,
            300..=399 => self.status_3xx += 1,
            400..=499 => self.status_4xx += 1,
            500.. => self.status_5xx += 1,
            _ => {}
        }
        if s.cache_hit {
            self.cache_hits += 1;
            self.bytes_saved += s.bytes_saved;
        } else {
            self.cache_misses += 1;
        }
    }

    /// 清零累计, 只保留"刚被动过"的访问时间
    fn zero(&mut self, now_sec: i64) {
        *self = Self {
            last_access_time: now_sec,
            ..Self::default()
        };
    }
}

/// 快照 `path_stats` 的一行
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RawPathStat {
    pub path: String,
    #[serde(flatten)]
    pub counters: PathCounters,
}

/// 快照 `top_referers` 的一行 (沿用 Go `PathMetricsJSON` 字段)
#[derive(Debug, Clone, Serialize)]
pub struct RefererStat {
    pub path: String,
    pub request_count: i64,
    pub error_count: i64,
    pub bytes_transferred: i64,
    pub avg_latency: String,
    pub last_access_time: i64,
    pub status_2xx: i64,
    pub status_3xx: i64,
    pub status_4xx: i64,
    pub status_5xx: i64,
    pub cache_hits: i64,
    pub cache_misses: i64,
    pub cache_hit_rate: f64,
    pub bytes_saved: i64,
    pub nodes: [(); 0],
}

/// 最近请求 (字段名沿用 Go `RequestLog`, 中控与前端按此读取)
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RequestLog {
    pub time: DateTime<FixedOffset>,
    pub host: String,
    pub path: String,
    pub status: u16,
    pub latency: i64,
    pub bytes_sent: i64,
    #[serde(rename = "ClientIP")]
    pub client_ip: String,
    pub referer: String,
}

pub struct State {
    pub total_bytes: i64,
    pub latency_sum_ns: i64,
    pub min_latency_ns: i64,
    pub max_latency_ns: i64,
    pub session_requests: i64,
    pub status_codes: BTreeMap<u16, i64>,
    pub latency_buckets: [i64; 5],
    pub paths: HashMap<String, PathCounters>,
    referers: HashMap<String, PathCounters>,
    pub referer_daily: RefererDaily,
    pub path_series: PathSeries,
    pub node_series: NodeSeries,
    pub latency_hist: LatencyHist,
    pub bandwidth: Bandwidth,
    pub rps: RequestsWindow,
    recent: VecDeque<RequestLog>,
    last_referer_cleanup: i64,
}

impl State {
    pub fn new(now_ms: i64) -> Self {
        Self {
            total_bytes: 0,
            latency_sum_ns: 0,
            min_latency_ns: i64::MAX,
            max_latency_ns: 0,
            session_requests: 0,
            status_codes: COMMON_STATUS.iter().map(|c| (*c, 0)).collect(),
            latency_buckets: [0; 5],
            paths: HashMap::new(),
            referers: HashMap::new(),
            referer_daily: RefererDaily::default(),
            path_series: PathSeries::default(),
            node_series: NodeSeries::default(),
            latency_hist: LatencyHist::default(),
            bandwidth: Bandwidth::new(now_ms),
            rps: RequestsWindow::default(),
            recent: VecDeque::with_capacity(RECENT_CAPACITY),
            last_referer_cleanup: now_ms / 1000,
        }
    }

    pub fn apply(&mut self, s: &Sample, now_ms: i64) {
        let now_sec = now_ms / 1000;
        let latency_ns = s.latency_ns();
        self.session_requests += 1;
        self.rps.add(now_sec);
        *self.status_codes.entry(s.status).or_default() += 1;
        self.total_bytes += s.bytes;
        self.bandwidth.add(s.bytes, now_ms);
        self.latency_sum_ns += latency_ns;
        self.min_latency_ns = self.min_latency_ns.min(latency_ns);
        self.max_latency_ns = self.max_latency_ns.max(latency_ns);
        self.latency_buckets[latency_bucket(s.latency.as_millis())] += 1;

        let is_error = s.status >= 400;
        self.path_series
            .record(&s.prefix, s.bytes, is_error, now_sec);
        self.node_series.record(
            now_sec,
            NodeSample {
                bytes: s.bytes,
                latency_ns,
                is_error,
                cache_hit: s.cache_hit,
            },
        );
        if s.proxied && s.bytes < BIG_TRANSFER_BYTES {
            self.latency_hist.record(now_sec, s.cache_hit, s.latency);
        }
        counters(&mut self.paths, &s.prefix).add(s, now_sec);

        if !s.referer.is_empty() {
            counters(&mut self.referers, &s.referer).add_basic(s, now_sec);
            self.referer_daily.record(
                &referer_host(&s.referer),
                &s.full_path,
                s.bytes,
                is_error,
                s.referer_action,
                now_sec,
            );
        }
        if self.recent.len() == RECENT_CAPACITY {
            self.recent.pop_back();
        }
        self.recent.push_front(RequestLog {
            time: local_time(now_ms),
            host: s.host.clone(),
            path: s.full_path.clone(),
            status: s.status,
            latency: latency_ns,
            bytes_sent: s.bytes,
            client_ip: s.client_ip.clone(),
            referer: s.referer.clone(),
        });
        if now_sec - self.last_referer_cleanup >= 3600 {
            self.last_referer_cleanup = now_sec;
            self.referers
                .retain(|_, c| c.last_access_time >= now_sec - REFERER_TTL_SECS);
        }
    }

    /// 被全局黑名单拦下的请求只记进引用来源天桶
    pub fn global_referer_blocked(&mut self, referer: &str, path: &str, now_sec: i64) {
        self.referer_daily.record(
            &referer_host(referer),
            path,
            0,
            false,
            RefererAction::Blocked,
            now_sec,
        );
    }

    /// 有请求的路径原值, 按请求数降序
    pub fn path_stats(&self) -> Vec<RawPathStat> {
        let mut out: Vec<RawPathStat> = self
            .paths
            .iter()
            .filter(|(_, c)| c.request_count > 0)
            .map(|(p, c)| RawPathStat {
                path: p.clone(),
                counters: c.clone(),
            })
            .collect();
        out.sort_by(|a, b| {
            b.counters
                .request_count
                .cmp(&a.counters.request_count)
                .then_with(|| a.path.cmp(&b.path))
        });
        out
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn top_referers(&self) -> Vec<RefererStat> {
        let mut list: Vec<(&String, &PathCounters)> = self
            .referers
            .iter()
            .filter(|(_, c)| c.request_count > 0)
            .collect();
        list.sort_by(|a, b| {
            b.1.request_count
                .cmp(&a.1.request_count)
                .then_with(|| a.0.cmp(b.0))
        });
        list.truncate(TOP_REFERERS);
        list.into_iter()
            .map(|(p, c)| RefererStat {
                path: p.clone(),
                request_count: c.request_count,
                error_count: c.error_count,
                bytes_transferred: c.bytes_transferred,
                avg_latency: format!(
                    "{:.2}ms",
                    c.total_latency_ns as f64 / c.request_count as f64 / 1e6
                ),
                last_access_time: c.last_access_time,
                status_2xx: c.status_2xx,
                status_3xx: c.status_3xx,
                status_4xx: c.status_4xx,
                status_5xx: c.status_5xx,
                cache_hits: c.cache_hits,
                cache_misses: c.cache_misses,
                cache_hit_rate: 0.0,
                bytes_saved: c.bytes_saved,
                nodes: [],
            })
            .collect()
    }

    pub fn recent(&self) -> Vec<RequestLog> {
        self.recent.iter().cloned().collect()
    }

    /// 启动恢复: 逐路径累计覆盖为 D1 里本节点的值
    pub fn restore_path(&mut self, path: String, c: PathCounters) {
        self.paths.insert(path, c);
    }

    /// 清零匹配前缀 (整段匹配, `/abc` 不匹配 `/abcd`) 的路径计数, 空前缀清全部; 返回条数
    pub fn zero_paths(&mut self, prefix: &str, now_sec: i64) -> usize {
        let mut n = 0;
        for (key, c) in &mut self.paths {
            if prefix.is_empty() || segment_prefix(key, prefix) {
                c.zero(now_sec);
                n += 1;
            }
        }
        n
    }
}

fn counters<'a>(map: &'a mut HashMap<String, PathCounters>, key: &str) -> &'a mut PathCounters {
    // 命中时不分配键 (get_mut 后再 entry 在当前借用检查下过不了)
    if !map.contains_key(key) {
        map.insert(key.to_owned(), PathCounters::default());
    }
    map.get_mut(key).unwrap_or_else(|| unreachable!("键刚插入"))
}

fn segment_prefix(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn latency_bucket(ms: u128) -> usize {
    match ms {
        0..10 => 0,
        10..50 => 1,
        50..200 => 2,
        200..1000 => 3,
        _ => 4,
    }
}

fn local_time(now_ms: i64) -> DateTime<FixedOffset> {
    let tz = i32::try_from(TZ_OFFSET_SECS)
        .ok()
        .and_then(FixedOffset::east_opt)
        .unwrap_or_else(|| Utc.fix());
    DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_default()
        .with_timezone(&tz)
}
