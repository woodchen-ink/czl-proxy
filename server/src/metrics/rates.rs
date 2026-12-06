//! 滑动窗口速率: 当前带宽 (1 分钟窗口) / 近 5 个窗口的带宽历史 / 近 5 分钟 RPS

use super::path_series::ring_slot;
use super::referer_daily::TZ_OFFSET_SECS;
use std::collections::BTreeMap;

const BANDWIDTH_WINDOW_MS: i64 = 60_000;
const BANDWIDTH_HISTORY: usize = 5;
const RPS_BUCKET_SECS: i64 = 10;
const RPS_BUCKETS: usize = 30;
const RPS_WINDOW_SECS: i64 = RPS_BUCKET_SECS * RPS_BUCKETS as i64;

pub struct Bandwidth {
    last_update_ms: i64,
    current: i64,
    /// 键为窗口起点 (东八区 `YYYY-MM-DD HH:MM`), 字典序即时间序
    history: BTreeMap<String, i64>,
}

impl Bandwidth {
    pub fn new(now_ms: i64) -> Self {
        Self {
            last_update_ms: now_ms,
            current: 0,
            history: BTreeMap::new(),
        }
    }

    pub fn add(&mut self, bytes: i64, now_ms: i64) {
        if now_ms - self.last_update_ms < BANDWIDTH_WINDOW_MS {
            self.current += bytes;
            return;
        }
        self.history
            .insert(minute_key(self.last_update_ms), self.current);
        while self.history.len() > BANDWIDTH_HISTORY {
            self.history.pop_first();
        }
        self.current = bytes;
        self.last_update_ms = now_ms;
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn current_bps(&self, now_ms: i64) -> f64 {
        let elapsed = now_ms - self.last_update_ms;
        if elapsed <= 0 {
            return 0.0;
        }
        self.current as f64 / (elapsed as f64 / 1000.0)
    }

    pub fn history(&self) -> BTreeMap<String, i64> {
        self.history.clone()
    }
}

fn minute_key(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms + TZ_OFFSET_SECS * 1000)
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// 10 秒一桶, 30 桶覆盖 5 分钟
#[derive(Default)]
pub struct RequestsWindow {
    buckets: [(i64, i64); RPS_BUCKETS],
}

impl RequestsWindow {
    pub fn add(&mut self, now_sec: i64) {
        let slot = now_sec / RPS_BUCKET_SECS;
        let b = &mut self.buckets[ring_slot(slot, RPS_BUCKETS)];
        if b.0 != slot {
            *b = (slot, 0);
        }
        b.1 += 1;
    }

    /// 近 5 分钟平均 RPS; 运行不足 5 分钟按实际运行时长算
    #[allow(clippy::cast_precision_loss)]
    pub fn per_second(&self, now_sec: i64, uptime_secs: f64) -> f64 {
        let cur = now_sec / RPS_BUCKET_SECS;
        let total: i64 = self
            .buckets
            .iter()
            .filter(|(slot, _)| *slot > cur - RPS_BUCKETS as i64 && *slot <= cur)
            .map(|(_, n)| n)
            .sum();
        let window = uptime_secs.min(RPS_WINDOW_SECS as f64);
        if window <= 0.0 {
            return 0.0;
        }
        total as f64 / window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bandwidth_rolls_and_keeps_five() {
        let t0 = 1_800_000_000_000;
        let mut b = Bandwidth::new(t0);
        b.add(100, t0 + 1000);
        assert!((b.current_bps(t0 + 2000) - 50.0).abs() < f64::EPSILON);
        for i in 1..=7 {
            b.add(10, t0 + i * 61_000);
        }
        assert_eq!(b.history().len(), BANDWIDTH_HISTORY);
    }

    #[test]
    fn rps_window() {
        let mut w = RequestsWindow::default();
        let now = 1_800_000_000;
        for _ in 0..30 {
            w.add(now);
        }
        w.add(now - 400); // 窗口外
        assert!((w.per_second(now, 1000.0) - 0.1).abs() < 1e-9);
        assert!((w.per_second(now, 10.0) - 3.0).abs() < 1e-9);
    }
}
