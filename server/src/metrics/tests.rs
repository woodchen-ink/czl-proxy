#![allow(clippy::unwrap_used)]

use super::*;

fn sample(prefix: &str, status: u16, bytes: i64, hit: bool) -> Sample {
    Sample {
        full_path: format!("{prefix}/x.png"),
        prefix: prefix.to_owned(),
        status,
        latency: Duration::from_millis(20),
        bytes,
        client_ip: "1.2.3.4".into(),
        host: "cdn.example.com".into(),
        referer: "https://blog.example.com/post".into(),
        cache_hit: hit,
        bytes_saved: if hit { bytes } else { 0 },
        proxied: true,
        referer_action: RefererAction::Passed,
    }
}

fn apply(m: &Metrics, samples: Vec<Sample>) {
    let mut evs = samples
        .into_iter()
        .map(|s| Event::Request(Box::new(s)))
        .collect();
    m.apply_batch(&mut evs);
}

#[test]
fn live_snapshot_raw_values() {
    let m = Metrics::new();
    apply(
        &m,
        vec![
            sample("/img", 200, 100, true),
            sample("/img", 200, 300, false),
            sample("/api", 502, 10, false),
        ],
    );
    let live = m.live();
    assert_eq!(live.session_requests, 3);
    assert_eq!(live.total_bytes, 410);
    assert_eq!(live.status_codes["200"], 2);
    assert_eq!(live.status_codes["404"], 0, "常见状态码预置为 0");
    assert_eq!(live.latency_distribution["10-50ms"], 3);
    assert_eq!(live.path_stats[0].path, "/img");
    let img = &live.path_stats[0].counters;
    assert_eq!(
        (img.cache_hits, img.cache_misses, img.bytes_saved),
        (1, 1, 100)
    );
    assert_eq!(live.recent_requests[0].path, "/api/x.png", "最新在前");
    assert_eq!(live.top_referers[0].request_count, 3);
    assert_eq!(live.latency_hist.hit.iter().sum::<i64>(), 1);

    let v = serde_json::to_value(&live).unwrap();
    assert!(v["path_stats"][0]["total_latency_ns"].is_i64());
    assert!(v["recent_requests"][0]["ClientIP"].is_string());
    assert_eq!(v["top_referers"][0]["nodes"], serde_json::json!([]));
}

#[test]
fn upload_restore_and_zero() {
    let m = Metrics::new();
    apply(
        &m,
        vec![sample("/a", 200, 1, false), sample("/ab", 404, 1, false)],
    );
    let up = m.upload_data(now_ms() / 1000, 6, 2);
    assert_eq!(up.path_stats.len(), 2);
    assert_eq!(up.status_codes.len(), 2, "只报计数大于 0 的状态码");
    assert_eq!(up.latency.len(), 5);
    assert_eq!(up.node_hours.len(), 1);

    m.restore(
        vec![(
            "/c".into(),
            PathCounters {
                request_count: 9,
                ..PathCounters::default()
            },
        )],
        &[(200, 50)],
        &[("gt1s".into(), 4)],
    );
    let live = m.live();
    assert_eq!(live.status_codes["200"], 50);
    assert_eq!(live.latency_distribution["gt1s"], 4);

    // `/a` 不误伤 `/ab`
    assert_eq!(m.zero_paths("/a"), 1);
    let up = m.upload_data(now_ms() / 1000, 6, 2);
    assert!(up.path_stats.iter().all(|p| p.path != "/a"));
    assert_eq!(m.zero_paths(""), 3);
}
