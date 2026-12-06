//! 近 5 分钟 <256KB 响应的耗时直方图, 命中与回源分开; 只报各档原始计数, 分位数由中控在合并后算
//!
//! 大文件的耗时是下载时间 (归下载速度统计), 小响应的耗时才反映处理开销; 命中不回源,
//! 它的分位数就是节点自身 (查索引 + 读盘 + 写回) 的耗时。

use super::path_series::ring_slot;
use serde::Serialize;
use std::time::Duration;

const WINDOW_MINUTES: i64 = 5;
const SLOTS: usize = 6;
/// 各档上界 (微秒), 约 1.5 倍等比; 末尾另有一个溢出档
const BOUNDS_US: [i64; 29] = [
    100, 150, 250, 400, 600, 1_000, 1_500, 2_500, 4_000, 6_000, 10_000, 15_000, 25_000, 40_000,
    60_000, 100_000, 150_000, 250_000, 400_000, 600_000, 1_000_000, 1_500_000, 2_500_000,
    4_000_000, 6_000_000, 10_000_000, 15_000_000, 30_000_000, 60_000_000,
];
const BUCKETS: usize = BOUNDS_US.len() + 1;

#[derive(Clone, Copy)]
struct Slot {
    minute: i64,
    hit: [i64; BUCKETS],
    origin: [i64; BUCKETS],
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            minute: 0,
            hit: [0; BUCKETS],
            origin: [0; BUCKETS],
        }
    }
}

/// 快照里的延迟直方图
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatencyHistSnapshot {
    /// 各档上界, 计数比它多一个溢出档
    pub bounds_us: Vec<i64>,
    pub window_sec: i64,
    pub hit: Vec<i64>,
    pub origin: Vec<i64>,
}

#[derive(Default)]
pub struct LatencyHist {
    slots: [Slot; SLOTS],
}

fn bucket_index(d: Duration) -> usize {
    let us = i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
    BOUNDS_US
        .iter()
        .position(|b| us < *b)
        .unwrap_or(BOUNDS_US.len())
}

impl LatencyHist {
    pub fn record(&mut self, now_sec: i64, cache_hit: bool, d: Duration) {
        let minute = now_sec / 60;
        let s = &mut self.slots[ring_slot(minute, SLOTS)];
        if s.minute != minute {
            *s = Slot {
                minute,
                ..Slot::default()
            };
        }
        let counts = if cache_hit { &mut s.hit } else { &mut s.origin };
        counts[bucket_index(d)] += 1;
    }

    pub fn snapshot(&self, now_sec: i64) -> LatencyHistSnapshot {
        let mut out = LatencyHistSnapshot {
            bounds_us: BOUNDS_US.to_vec(),
            window_sec: WINDOW_MINUTES * 60,
            hit: vec![0; BUCKETS],
            origin: vec![0; BUCKETS],
        };
        let cur = now_sec / 60;
        for minute in cur - WINDOW_MINUTES + 1..=cur {
            let s = &self.slots[ring_slot(minute, SLOTS)];
            if s.minute != minute {
                continue;
            }
            for i in 0..BUCKETS {
                out.hit[i] += s.hit[i];
                out.origin[i] += s.origin[i];
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_window() {
        let mut h = LatencyHist::default();
        let now = 1_800_000_000;
        h.record(now, true, Duration::from_micros(50));
        h.record(now, false, Duration::from_secs(120));
        h.record(now - 600, false, Duration::from_micros(50)); // 窗口外
        let s = h.snapshot(now);
        assert_eq!(s.hit[0], 1);
        assert_eq!(s.origin[BUCKETS - 1], 1);
        assert_eq!(s.origin.iter().sum::<i64>(), 1);
    }
}
