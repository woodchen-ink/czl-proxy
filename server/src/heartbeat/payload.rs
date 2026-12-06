//! 内存原值 ↔ D1 行; `node_id` 在这里统一盖章

use super::counters_from_row;
use crate::d1::{
    BulkMetrics, BulkPayload, Cursors, LatencyRow, NodeTimeseriesRow, PathStatRow,
    PathTimeseriesRow, RefererDailyRow, RefererPathHits, StatusCodeRow,
};
use crate::metrics::{PathCounters, UploadData};

pub fn build(data: UploadData, node_id: &str, now_ms: i64, cursors: Cursors) -> BulkPayload {
    let node = || node_id.to_owned();
    BulkPayload {
        path_stats: data
            .path_stats
            .into_iter()
            .map(|p| {
                let c = p.counters;
                PathStatRow {
                    path: p.path,
                    node_id: node(),
                    request_count: c.request_count,
                    error_count: c.error_count,
                    bytes_transferred: c.bytes_transferred,
                    status_2xx: c.status_2xx,
                    status_3xx: c.status_3xx,
                    status_4xx: c.status_4xx,
                    status_5xx: c.status_5xx,
                    cache_hits: c.cache_hits,
                    cache_misses: c.cache_misses,
                    bytes_saved: c.bytes_saved,
                    total_latency_ns: c.total_latency_ns,
                    last_access_time: c.last_access_time,
                    updated_at: now_ms,
                }
            })
            .collect(),
        status_codes: data
            .status_codes
            .into_iter()
            .map(|(status_code, count)| StatusCodeRow {
                status_code,
                node_id: node(),
                count,
                updated_at: now_ms,
            })
            .collect(),
        latency: data
            .latency
            .into_iter()
            .map(|(bucket, count)| LatencyRow {
                bucket,
                node_id: node(),
                count,
                updated_at: now_ms,
            })
            .collect(),
        timeseries: data
            .path_series
            .into_iter()
            .map(|b| PathTimeseriesRow {
                path: b.path,
                ts_hour: b.hour,
                node_id: node(),
                requests: b.requests,
                bytes: b.bytes,
                errors: b.errors,
                updated_at: now_ms,
            })
            .collect(),
        referer_daily: data
            .referer_daily
            .into_iter()
            .map(|d| RefererDailyRow {
                host: d.host,
                ts_date: d.date,
                node_id: node(),
                requests: d.requests,
                bytes: d.bytes,
                errors: d.errors,
                updated_at: now_ms,
                blocked: d.blocked,
                redirected: d.redirected,
                distinct_paths: d.distinct_paths,
                top_paths: d
                    .top_paths
                    .into_iter()
                    .map(|p| RefererPathHits {
                        path: p.path,
                        requests: p.requests,
                    })
                    .collect(),
            })
            .collect(),
        node_series: data
            .node_hours
            .into_iter()
            .map(|p| NodeTimeseriesRow {
                node_id: node(),
                ts_hour: p.ts / 3600,
                requests: p.requests,
                bytes: p.bytes,
                origin_bytes: p.origin_bytes,
                errors: p.errors,
                cache_hits: p.cache_hits,
                cache_misses: p.cache_misses,
                latency_ns: p.latency_ns,
                big_bytes: p.big_bytes,
                big_ns: p.big_ns,
                big_count: p.big_count,
                speed: p.speed,
                updated_at: now_ms,
            })
            .collect(),
        cursors,
    }
}

type RestoreParts = (
    Vec<(String, PathCounters)>,
    Vec<(u16, i64)>,
    Vec<(String, i64)>,
);

pub fn restore_parts(bulk: BulkMetrics) -> RestoreParts {
    let paths = bulk
        .path_stats
        .iter()
        .filter(|r| !r.path.is_empty())
        .map(|r| (r.path.clone(), counters_from_row(r)))
        .collect();
    let codes = bulk
        .status_codes
        .iter()
        .filter_map(|r| Some((r.status_code.trim().parse().ok()?, r.count)))
        .collect();
    let latency = bulk
        .latency
        .into_iter()
        .map(|r| (r.bucket, r.count))
        .collect();
    (paths, codes, latency)
}
