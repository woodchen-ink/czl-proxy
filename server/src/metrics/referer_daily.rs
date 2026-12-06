//! Referer host 维度的天级序列, 随心跳上报 D1 `referer_daily` (中控按 `(host, ts_date, node_id)` UPSERT MAX)
//!
//! 每 host 40 个天槽 (近 30 天 + 余量); 只上报当天请求 ≥10 的 host 控制基数。天按东八区切
//! (与中控 `lib/time.ts` 一致)。被引用路径只为最近 2 天计数, 每天最多 200 个, 上报前 10。

use super::RefererAction;
use super::path_series::ring_slot;
use std::collections::HashMap;

const DAY_SLOTS: usize = 40;
const MIN_REQUESTS_PER_DAY: i64 = 10;
const PATH_SLOTS: usize = 2;
const PATH_CAP: usize = 200;
const TOP_PATHS: usize = 10;
const PATH_MAX_LEN: usize = 200;
/// 中控按东八区切日; 中国大陆无夏令时, 固定偏移即可
pub const TZ_OFFSET_SECS: i64 = 8 * 3600;

pub fn local_day(now_sec: i64) -> i64 {
    (now_sec + TZ_OFFSET_SECS).div_euclid(86_400)
}

#[derive(Debug, Clone, Copy, Default)]
struct DayBucket {
    date: i64,
    requests: i64,
    bytes: i64,
    errors: i64,
    blocked: i64,
    redirected: i64,
}

#[derive(Debug, Default)]
struct PathDay {
    date: i64,
    paths: HashMap<String, i64>,
}

#[derive(Debug)]
struct HostSeries {
    days: [DayBucket; DAY_SLOTS],
    paths: [PathDay; PATH_SLOTS],
}

impl Default for HostSeries {
    fn default() -> Self {
        Self {
            days: [DayBucket::default(); DAY_SLOTS],
            paths: Default::default(),
        }
    }
}

/// 被引用路径及次数
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathCount {
    pub path: String,
    pub requests: i64,
}

/// 单条上报点
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyPoint {
    pub host: String,
    pub date: i64,
    pub requests: i64,
    pub bytes: i64,
    pub errors: i64,
    pub blocked: i64,
    pub redirected: i64,
    /// 当天不同路径数, 封顶 200; 超出路径窗口的老天为 0
    pub distinct_paths: i64,
    pub top_paths: Vec<PathCount>,
}

#[derive(Default)]
pub struct RefererDaily {
    series: HashMap<String, Box<HostSeries>>,
}

impl RefererDaily {
    /// `host` 已归一化 (小写 / 去端口); 被拦截的只计 blocked 不计 errors,
    /// 免得"拉黑后错误数暴涨"被误读成源站故障
    pub fn record(
        &mut self,
        host: &str,
        path: &str,
        bytes: i64,
        is_error: bool,
        action: RefererAction,
        now_sec: i64,
    ) {
        if host.is_empty() {
            return;
        }
        let day = local_day(now_sec);
        let s = match self.series.get_mut(host) {
            Some(s) => s,
            None => self.series.entry(host.to_owned()).or_default(),
        };
        let b = &mut s.days[ring_slot(day, DAY_SLOTS)];
        if b.date != day {
            *b = DayBucket {
                date: day,
                ..DayBucket::default()
            };
        }
        b.requests += 1;
        b.bytes += bytes;
        match action {
            RefererAction::Blocked => b.blocked += 1,
            RefererAction::Redirected => b.redirected += 1,
            RefererAction::Passed if is_error => b.errors += 1,
            RefererAction::Passed => {}
        }
        let path = truncate(path, PATH_MAX_LEN);
        if path.is_empty() {
            return;
        }
        let pd = &mut s.paths[ring_slot(day, PATH_SLOTS)];
        if pd.date != day {
            pd.date = day;
            pd.paths.clear();
        }
        if let Some(n) = pd.paths.get_mut(path) {
            *n += 1;
        } else if pd.paths.len() < PATH_CAP {
            pd.paths.insert(path.to_owned(), 1);
        }
    }

    /// 近 `days` 天中请求数达标的桶, 按 (date, host) 升序
    pub fn snapshot_for_upload(&self, now_sec: i64, days: usize) -> Vec<DailyPoint> {
        let days = if days == 0 || days > DAY_SLOTS {
            DAY_SLOTS
        } else {
            days
        };
        let cur = local_day(now_sec);
        let min = cur - (days as i64 - 1);
        let mut out = Vec::new();
        for (host, s) in &self.series {
            for b in &s.days {
                if !(min..=cur).contains(&b.date) || b.requests < MIN_REQUESTS_PER_DAY {
                    continue;
                }
                let (distinct_paths, top_paths) = s.top_paths(b.date);
                out.push(DailyPoint {
                    host: host.clone(),
                    date: b.date,
                    requests: b.requests,
                    bytes: b.bytes,
                    errors: b.errors,
                    blocked: b.blocked,
                    redirected: b.redirected,
                    distinct_paths,
                    top_paths,
                });
            }
        }
        out.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.host.cmp(&b.host)));
        out
    }
}

impl HostSeries {
    fn top_paths(&self, day: i64) -> (i64, Vec<PathCount>) {
        let pd = &self.paths[ring_slot(day, PATH_SLOTS)];
        if pd.date != day || pd.paths.is_empty() {
            return (0, Vec::new());
        }
        let mut list: Vec<PathCount> = pd
            .paths
            .iter()
            .map(|(p, n)| PathCount {
                path: p.clone(),
                requests: *n,
            })
            .collect();
        list.sort_by(|a, b| {
            b.requests
                .cmp(&a.requests)
                .then_with(|| a.path.cmp(&b.path))
        });
        list.truncate(TOP_PATHS);
        (i64::try_from(pd.paths.len()).unwrap_or(i64::MAX), list)
    }
}

/// 按字节截断到字符边界 (Go 按字节截, 可能截出半个字符; 这里保证仍是合法 UTF-8)
fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        &s[..s.floor_char_boundary(max)]
    }
}

/// 从 Referer 头取出小写 host (不含端口, IPv6 去方括号); 解析失败返回空串
pub fn referer_host(referer: &str) -> String {
    if referer.is_empty() {
        return String::new();
    }
    url::Url::parse(referer)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_actions_and_top_paths() {
        let mut r = RefererDaily::default();
        let now = 1_800_000_000;
        for i in 0..12 {
            let path = if i < 8 { "/a" } else { "/b" };
            r.record("x.com", path, 10, i == 0, RefererAction::Passed, now);
        }
        r.record("x.com", "/a", 0, true, RefererAction::Blocked, now);
        r.record("x.com", "/c", 0, false, RefererAction::Redirected, now);
        r.record("few.com", "/a", 1, false, RefererAction::Passed, now);
        let up = r.snapshot_for_upload(now, 2);
        assert_eq!(up.len(), 1);
        let p = &up[0];
        assert_eq!(
            (p.requests, p.errors, p.blocked, p.redirected),
            (14, 1, 1, 1)
        );
        assert_eq!(p.distinct_paths, 3);
        assert_eq!(p.top_paths[0].path, "/a");
        assert_eq!(p.top_paths[0].requests, 9);
    }

    #[test]
    fn day_cut_is_east8() {
        // 2026-12-07 15:59:59 UTC = 23:59:59 +08 → 次日 00:00:00 +08 换日
        let t = 1_796_659_199;
        assert_eq!(local_day(t) + 1, local_day(t + 1));
    }

    #[test]
    fn host_extraction() {
        assert_eq!(referer_host("https://Ex.COM:8443/p?q"), "ex.com");
        assert_eq!(referer_host("http://[::1]:80/"), "::1");
        assert_eq!(referer_host("not a url"), "");
    }
}
