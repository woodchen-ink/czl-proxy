//! 路径维度的小时序列: 每路径 48 个小时槽 (按自纪元小时取模), 落入新小时时清零重用
//!
//! 只记本节点流量, 跨节点在中控按 `(path, ts_hour)` 求和; 长期数据在 D1, 内存只做上报缓冲

use std::collections::HashMap;

pub const HOUR_SLOTS: usize = 48;

#[derive(Debug, Clone, Copy, Default)]
struct HourBucket {
    /// 自纪元小时数; 0 表示未占用
    hour: i64,
    requests: i64,
    bytes: i64,
    errors: i64,
}

/// 单条上报点
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HourlyBucket {
    pub path: String,
    pub hour: i64,
    pub requests: i64,
    pub bytes: i64,
    pub errors: i64,
}

#[derive(Default)]
pub struct PathSeries {
    series: HashMap<String, Box<[HourBucket; HOUR_SLOTS]>>,
}

fn slot_of(unit_index: i64, slots: usize) -> usize {
    // 序号恒非负 (自纪元), 取模结果落在 [0, slots)
    usize::try_from(unit_index.rem_euclid(slots as i64)).unwrap_or(0)
}

impl PathSeries {
    pub fn record(&mut self, path: &str, bytes: i64, is_error: bool, now_sec: i64) {
        if path.is_empty() {
            return;
        }
        let hour = now_sec / 3600;
        let slots = match self.series.get_mut(path) {
            Some(s) => s,
            None => self
                .series
                .entry(path.to_owned())
                .or_insert_with(|| Box::new([HourBucket::default(); HOUR_SLOTS])),
        };
        let b = &mut slots[slot_of(hour, HOUR_SLOTS)];
        if b.hour != hour {
            *b = HourBucket {
                hour,
                ..HourBucket::default()
            };
        }
        b.requests += 1;
        b.bytes += bytes;
        if is_error {
            b.errors += 1;
        }
    }

    /// 近 `hours` 小时 (含当前) 有数据的桶, 按 (path, hour) 升序
    pub fn snapshot_for_upload(&self, now_sec: i64, hours: usize) -> Vec<HourlyBucket> {
        let hours = if hours == 0 || hours > HOUR_SLOTS {
            HOUR_SLOTS
        } else {
            hours
        };
        let cur = now_sec / 3600;
        let min = cur - (hours as i64 - 1);
        let mut out: Vec<HourlyBucket> = self
            .series
            .iter()
            .flat_map(|(path, slots)| {
                slots
                    .iter()
                    .filter(move |b| {
                        (min..=cur).contains(&b.hour)
                            && (b.requests != 0 || b.bytes != 0 || b.errors != 0)
                    })
                    .map(move |b| HourlyBucket {
                        path: path.clone(),
                        hour: b.hour,
                        requests: b.requests,
                        bytes: b.bytes,
                        errors: b.errors,
                    })
            })
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path).then(a.hour.cmp(&b.hour)));
        out
    }
}

pub(super) fn ring_slot(unit_index: i64, slots: usize) -> usize {
    slot_of(unit_index, slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_and_slot_reuse() {
        let mut s = PathSeries::default();
        let h = 500_000 * 3600;
        s.record("/a", 10, false, h);
        s.record("/a", 5, true, h + 10);
        s.record("/a", 1, false, h - 3600 * 10); // 窗口外
        let up = s.snapshot_for_upload(h, 6);
        assert_eq!(up.len(), 1);
        assert_eq!((up[0].requests, up[0].bytes, up[0].errors), (2, 15, 1));
        // 48 小时后落回同一槽: 旧值清零
        s.record("/a", 7, false, h + 48 * 3600);
        let up = s.snapshot_for_upload(h + 48 * 3600, 1);
        assert_eq!((up[0].requests, up[0].bytes), (1, 7));
    }
}
