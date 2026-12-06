//! 节点整体 (不分路径) 的流量序列: 请求 / 下发 / 回源 / 命中 / 下载速度
//!
//! 分钟级 60 槽随 15s 实时快照推给中控 (仪表盘最近 1 小时); 小时级 48 槽随心跳上报 D1
//! `node_timeseries`。下载速度只统计 ≥256KB 的响应 (小文件测的是延迟), 只存原始量,
//! 均速由读侧按合并后的 Σbytes / Σns 重算。

use super::path_series::{HOUR_SLOTS, ring_slot};
use serde::Serialize;

pub const BIG_TRANSFER_BYTES: i64 = 256 << 10;
const MINUTE_SLOTS: usize = 60;
/// 速度分档上界 (字节/秒): <1 / 1-5 / 5-20 / 20-50 / ≥50 MB/s
const SPEED_BOUNDS: [f64; 4] = [
    (1 << 20) as f64,
    (5 << 20) as f64,
    (20 << 20) as f64,
    (50 << 20) as f64,
];
const SPEED_BUCKETS: usize = SPEED_BOUNDS.len() + 1;

/// 单个请求对节点序列的贡献
#[derive(Debug, Clone, Copy)]
pub struct NodeSample {
    pub bytes: i64,
    pub latency_ns: i64,
    pub is_error: bool,
    pub cache_hit: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct NodeBucket {
    slot: i64,
    requests: i64,
    bytes: i64,
    origin_bytes: i64,
    errors: i64,
    hits: i64,
    misses: i64,
    latency_ns: i64,
    big_bytes: i64,
    big_ns: i64,
    big_count: i64,
    speed: [i64; SPEED_BUCKETS],
}

impl NodeBucket {
    #[allow(clippy::cast_precision_loss)]
    fn add(&mut self, s: NodeSample) {
        self.requests += 1;
        self.bytes += s.bytes;
        self.latency_ns += s.latency_ns;
        if s.is_error {
            self.errors += 1;
        }
        if s.cache_hit {
            self.hits += 1;
        } else {
            self.misses += 1;
            // 未命中的响应体都是从源站读来的
            self.origin_bytes += s.bytes;
        }
        if s.bytes >= BIG_TRANSFER_BYTES && s.latency_ns > 0 {
            self.big_bytes += s.bytes;
            self.big_ns += s.latency_ns;
            self.big_count += 1;
            let bps = s.bytes as f64 / (s.latency_ns as f64 / 1e9);
            let idx = SPEED_BOUNDS
                .iter()
                .position(|b| bps < *b)
                .unwrap_or(SPEED_BOUNDS.len());
            self.speed[idx] += 1;
        }
    }
}

/// 一个桶的原始量 (实时快照与 D1 上报共用)
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeSeriesPoint {
    /// 桶起点 unix 秒
    pub ts: i64,
    pub requests: i64,
    pub bytes: i64,
    pub origin_bytes: i64,
    pub errors: i64,
    pub cache_hits: i64,
    pub cache_misses: i64,
    pub latency_ns: i64,
    pub big_bytes: i64,
    pub big_ns: i64,
    pub big_count: i64,
    pub speed: Vec<i64>,
}

struct Ring {
    unit: i64,
    slots: Vec<NodeBucket>,
}

impl Ring {
    fn new(unit: i64, n: usize) -> Self {
        Self {
            unit,
            slots: vec![NodeBucket::default(); n],
        }
    }

    fn record(&mut self, now_sec: i64, s: NodeSample) {
        let slot = now_sec / self.unit;
        let len = self.slots.len();
        let b = &mut self.slots[ring_slot(slot, len)];
        if b.slot != slot {
            *b = NodeBucket {
                slot,
                ..NodeBucket::default()
            };
        }
        b.add(s);
    }

    /// 近 `n` 个槽 (含当前) 中有数据的桶, 按时间升序
    fn points(&self, now_sec: i64, n: usize) -> Vec<NodeSeriesPoint> {
        let n = if n == 0 || n > self.slots.len() {
            self.slots.len()
        } else {
            n
        };
        let cur = now_sec / self.unit;
        (cur - (n as i64 - 1)..=cur)
            .filter_map(|slot| {
                let b = &self.slots[ring_slot(slot, self.slots.len())];
                (b.slot == slot && b.requests > 0).then(|| NodeSeriesPoint {
                    ts: slot * self.unit,
                    requests: b.requests,
                    bytes: b.bytes,
                    origin_bytes: b.origin_bytes,
                    errors: b.errors,
                    cache_hits: b.hits,
                    cache_misses: b.misses,
                    latency_ns: b.latency_ns,
                    big_bytes: b.big_bytes,
                    big_ns: b.big_ns,
                    big_count: b.big_count,
                    speed: b.speed.to_vec(),
                })
            })
            .collect()
    }
}

pub struct NodeSeries {
    minutes: Ring,
    hours: Ring,
}

impl Default for NodeSeries {
    fn default() -> Self {
        Self {
            minutes: Ring::new(60, MINUTE_SLOTS),
            hours: Ring::new(3600, HOUR_SLOTS),
        }
    }
}

impl NodeSeries {
    pub fn record(&mut self, now_sec: i64, s: NodeSample) {
        self.minutes.record(now_sec, s);
        self.hours.record(now_sec, s);
    }

    /// 最近 60 分钟 (含当前分钟) 的分钟桶
    pub fn minutes(&self, now_sec: i64) -> Vec<NodeSeriesPoint> {
        self.minutes.points(now_sec, MINUTE_SLOTS)
    }

    /// 最近 `hours` 小时 (含当前小时) 的小时桶
    pub fn hours(&self, now_sec: i64, hours: usize) -> Vec<NodeSeriesPoint> {
        self.hours.points(now_sec, hours)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_bytes_and_speed_buckets() {
        let mut s = NodeSeries::default();
        let now = 1_800_000_000;
        // 1MB / 0.1s = 10MB/s → 第 3 档
        s.record(
            now,
            NodeSample {
                bytes: 1 << 20,
                latency_ns: 100_000_000,
                is_error: false,
                cache_hit: false,
            },
        );
        s.record(
            now,
            NodeSample {
                bytes: 100,
                latency_ns: 1_000,
                is_error: true,
                cache_hit: true,
            },
        );
        let m = s.minutes(now);
        assert_eq!(m.len(), 1);
        let p = &m[0];
        assert_eq!(
            (p.requests, p.cache_hits, p.cache_misses, p.errors),
            (2, 1, 1, 1)
        );
        assert_eq!(p.origin_bytes, 1 << 20);
        assert_eq!(p.big_count, 1);
        assert_eq!(p.speed, vec![0, 0, 1, 0, 0]);
        assert_eq!(s.hours(now, 6)[0].ts, now / 3600 * 3600);
        assert!(s.minutes(now + 3600).is_empty());
    }
}
