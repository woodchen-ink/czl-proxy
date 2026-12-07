//! 端到端: 本地起两个上游与节点路由, 用真实 HTTP 走一遍代理主路径
#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use czl_proxy::app::AppState;
use czl_proxy::cache::Caches;
use czl_proxy::config::ConfigManager;
use czl_proxy::control::HubEnv;
use czl_proxy::heartbeat::Heartbeat;
use czl_proxy::metrics::Metrics;
use czl_proxy::proxy::probe::Probe;
use czl_proxy::proxy::{mirror, upstream};
use czl_proxy::runtime::{Live, Snapshot};
use czl_proxy::security::BanManager;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;

async fn spawn(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

fn upstream_a() -> Router {
    Router::new()
        .route(
            "/a.txt",
            get(|| async {
                (
                    [
                        (header::CONTENT_SECURITY_POLICY, "default-src *"),
                        (header::CACHE_CONTROL, "no-cache"),
                        (header::EXPIRES, "0"),
                    ],
                    "hello",
                )
            }),
        )
        .route(
            "/icon.svg",
            get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], "<svg/>") }),
        )
        .route(
            "/echo/{*rest}",
            get(|headers: HeaderMap, uri: axum::http::Uri| async move {
                let h: serde_json::Map<String, serde_json::Value> = headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap_or(""))))
                    .collect();
                axum::Json(json!({"uri": uri.to_string(), "headers": h}))
            }),
        )
        .route(
            "/gone.webp",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    [
                        ("opc-request-id", "x"),
                        ("access-control-allow-origin", "*"),
                    ],
                    r#"{"code":"ObjectNotFound","message":"bucket-secret"}"#,
                )
            }),
        )
        .fallback(|| async { StatusCode::NOT_FOUND })
}

fn upstream_b() -> Router {
    Router::new()
        .route("/only-b.txt", get(|| async { "from-b" }))
        .fallback(|| async { StatusCode::NOT_FOUND.into_response() })
}

async fn node(a: &str, b: &str, dir: &std::path::Path) -> (String, Arc<Metrics>) {
    let state = build_state(a, b, dir, None);
    let metrics = Arc::clone(&state.metrics);
    (
        spawn(czl_proxy::router::build(Arc::new(state))).await,
        metrics,
    )
}

fn build_state(a: &str, b: &str, dir: &std::path::Path, hub: Option<HubEnv>) -> AppState {
    let cfg = json!({
        "MAP": {
            "/p": {"DefaultTarget": a, "DefaultTargets": [a, b], "Enabled": true},
            "/r": {"DefaultTarget": a, "RedirectMode": true, "Enabled": true},
            "/c": {"DefaultTarget": a, "Enabled": true, "CacheConfig": {"max_age": 0}},
            "/n": {"DefaultTarget": a, "Enabled": true, "NotFoundPage": true},
            "/g": {
                "DefaultTarget": a, "Enabled": true,
                "RefererBan": {"Enabled": true, "Hosts": ["bad.com"]},
                "RefererRedirect": {"Enabled": true, "Rules": [{"Hosts": ["alt.com"], "Target": "https://cdn2.example"}]}
            }
        },
        "Cache": {"max_age": 60},
        "Security": {"IPBan": {"Enabled": true, "ErrorThreshold": 3}}
    });
    let config = ConfigManager::from_value(dir.join("config.json"), cfg).unwrap();
    let up = upstream::build_client().unwrap();
    let caches = Caches::open_in(
        dir.join("cache").to_str().unwrap(),
        dir.join("mirror_cache").to_str().unwrap(),
        &config.current(),
    )
    .unwrap();
    caches.start();
    let metrics = Metrics::new();
    metrics.start();
    AppState {
        node_id: "test-1".into(),
        live: Live::new(Snapshot::build(config.current(), "test-1")),
        config,
        sync: None,
        probe: Probe::new(up.clone()),
        upstream: up,
        mirror_client: mirror::build_client().unwrap(),
        bans: BanManager::load(dir.join("bans.json").to_str().unwrap()),
        caches,
        hub,
        upgrader: czl_proxy::upgrade::Upgrader::default(),
        restart: tokio::sync::watch::Sender::new(false),
        metrics,
        heartbeat: Heartbeat::new(dir.join("reset_seen")),
    }
}

#[tokio::test]
async fn proxy_paths() {
    let dir = tempfile::tempdir().unwrap();
    let a = spawn(upstream_a()).await;
    let b = spawn(upstream_b()).await;
    let (n, metrics) = node(&a, &b, dir.path()).await;
    let c = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let r = c.get(format!("{n}/")).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "Welcome to CZL proxy.");
    let r = c
        .get(format!("{n}/__proxy-go/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "ok");

    // 主源命中: 剥 CSP, Cache-Control 以本节点配置为准
    let r = c.get(format!("{n}/p/a.txt")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get(header::CONTENT_SECURITY_POLICY).is_none());
    assert!(r.headers().get(header::EXPIRES).is_none());
    assert_eq!(r.headers()[header::CACHE_CONTROL], "public, max-age=3600");
    assert_eq!(r.headers()["czl-proxy-alttarget"], "0");
    assert_eq!(r.text().await.unwrap(), "hello");

    // 第二次命中本地缓存, 支持 Range
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let r = c.get(format!("{n}/p/a.txt")).send().await.unwrap();
    assert_eq!(r.headers()["czl-proxy-cache-hit"], "1");
    assert_eq!(r.headers()[header::CACHE_CONTROL], "public, max-age=3600");
    assert_eq!(r.text().await.unwrap(), "hello");
    let r = c
        .get(format!("{n}/p/a.txt"))
        .header(header::RANGE, "bytes=1-2")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.text().await.unwrap(), "el");
    // 带 query 是不同的 key
    let r = c.get(format!("{n}/p/a.txt?v=2")).send().await.unwrap();
    assert_eq!(r.headers()["czl-proxy-cache-hit"], "0");

    // 主源 404 回落到备源
    let r = c.get(format!("{n}/p/only-b.txt")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["czl-proxy-alttarget"], "1");
    assert_eq!(r.text().await.unwrap(), "from-b");

    // SVG 沙箱
    let r = c.get(format!("{n}/p/icon.svg")).send().await.unwrap();
    assert!(
        r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .starts_with("sandbox")
    );

    // 回源头与路径转义
    let r = c
        .get(format!("{n}/p/echo/a%20b(1).png?x=1"))
        .header(header::ACCEPT, "image/avif,*/*")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()[header::VARY], "Accept");
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["uri"], "/echo/a%20b%281%29.png?x=1");
    assert_eq!(v["headers"]["accept"], "image/avif");
    assert_eq!(v["headers"]["x-real-ip"], "127.0.0.1");
    assert_eq!(v["headers"]["referer"], format!("{a}/"));

    // 路径级不缓存: 不读不写
    let r = c.get(format!("{n}/c/a.txt")).send().await.unwrap();
    r.bytes().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let r = c.get(format!("{n}/c/a.txt")).send().await.unwrap();
    assert_eq!(r.headers()["czl-proxy-cache-hit"], "0");
    assert_eq!(
        r.headers()[header::CACHE_CONTROL],
        "no-store, no-cache, must-revalidate"
    );

    // 302
    let r = c.get(format!("{n}/r/x y.txt?q=1")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FOUND);
    assert_eq!(r.headers()[header::LOCATION], format!("{a}/x%20y.txt?q=1"));

    // Referer 分流与拦截
    let r = c
        .get(format!("{n}/g/a.txt"))
        .header(header::REFERER, "https://m.alt.com/x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()[header::LOCATION], "https://cdn2.example/a.txt");
    let r = c
        .get(format!("{n}/g/a.txt"))
        .header(header::REFERER, "https://bad.com/")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    // mirror 拒绝内网目标
    let r = c
        .get(format!("{n}/mirror/http://127.0.0.1:1/x"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");

    // 未匹配 404; 本机地址不计入封禁
    for _ in 0..5 {
        let r = c.get(format!("{n}/nope")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    // 统计: 响应体下发完才记一条, 字节数为实际下发量; 未匹配的不计
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let live = metrics.live();
    assert_eq!(live.active_requests, 0);
    let p = live.path_stats.iter().find(|s| s.path == "/p").unwrap();
    assert_eq!(p.counters.cache_hits, 2);
    assert!(p.counters.bytes_transferred >= 12);
    let g = live.path_stats.iter().find(|s| s.path == "/g").unwrap();
    assert_eq!((g.counters.status_3xx, g.counters.status_4xx), (1, 1));
    assert!(live.path_stats.iter().all(|s| s.path != "/nope"));
    assert!(live.recent_requests.iter().any(|r| r.path == "/r/x y.txt"));
}

#[tokio::test]
async fn missing_page_replaces_origin_404() {
    let dir = tempfile::tempdir().unwrap();
    let a = spawn(upstream_a()).await;
    let (n, _) = node(&a, &a, dir.path()).await;
    let c = reqwest::Client::new();
    let get = |path: &str, accept: &str| {
        c.get(format!("{n}{path}"))
            .header(header::ACCEPT, accept)
            .send()
    };

    // 浏览器直接打开: 页面; 状态码仍是 404, 源站内容与响应头不外露
    let r = get("/n/gone.webp", "text/html,*/*").await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        r.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(r.headers()[header::CACHE_CONTROL], "public, max-age=60");
    assert_eq!(r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    assert!(r.headers().get("opc-request-id").is_none());
    let body = r.text().await.unwrap();
    assert!(body.contains("<h1>404</h1>") && !body.contains("bucket-secret"));

    // 图片标签等: 一行纯文本
    let r = get("/n/gone.webp", "image/webp,*/*").await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "private, max-age=60");
    assert_eq!(
        r.text().await.unwrap(),
        "404 Not Found
"
    );

    // 未开启的路径原样透传
    let r = get("/p/gone.webp", "text/html").await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert!(r.text().await.unwrap().contains("bucket-secret"));
}

#[tokio::test]
async fn bans_after_threshold_via_forwarded_ip() {
    let dir = tempfile::tempdir().unwrap();
    let a = spawn(upstream_a()).await;
    let (n, _) = node(&a, &a, dir.path()).await;
    let c = reqwest::Client::new();
    // 本机连入视为反代, 取 XFF 最右一项作为访客
    let get = || {
        c.get(format!("{n}/nope"))
            .header("x-forwarded-for", "8.8.8.8")
            .send()
    };
    for _ in 0..3 {
        assert_eq!(get().await.unwrap().status(), StatusCode::NOT_FOUND);
    }
    let r = get().await.unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers().contains_key(header::RETRY_AFTER));
    let v: serde_json::Value = r.json().await.unwrap();
    assert!(v["remaining_seconds"].as_i64().unwrap() > 0);
}

/// 本地起一个假中控, 走一遍 hello → welcome → cmd / ack → rpc → snapshot
#[tokio::test]
async fn control_channel_protocol() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(build_state(
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
        dir.path(),
        Some(HubEnv {
            base,
            token: "tok".into(),
        }),
    ));
    let cursor_file = dir.path().join("control_cursor");
    czl_proxy::control::spawn_with(
        &state,
        czl_proxy::control::Options {
            cursor_file: cursor_file.clone(),
            lookup_egress: false,
        },
    );

    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, resp: Response| {
        assert_eq!(req.uri().path(), "/node/ws");
        assert_eq!(req.headers()["authorization"], "Bearer tok");
        assert_eq!(req.headers()["x-node-id"], "test-1");
        Ok(resp)
    })
    .await
    .unwrap();

    // 收下一条 JSON 消息 (跳过保活)
    async fn next_json<S>(ws: &mut S) -> serde_json::Value
    where
        S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        loop {
            let m = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
                .await
                .expect("timeout")
                .unwrap()
                .unwrap();
            if let Message::Text(t) = m
                && t.as_str() != "ping"
            {
                return serde_json::from_str(t.as_str()).unwrap();
            }
        }
    }
    async fn next_of<S>(ws: &mut S, t: &str) -> serde_json::Value
    where
        S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        loop {
            let v = next_json(ws).await;
            if v["t"] == t {
                return v;
            }
        }
    }

    let hello = next_of(&mut ws, "hello").await;
    assert_eq!(hello["node_id"], "test-1");
    assert_eq!(hello["cursor"], 0);
    let snap = next_of(&mut ws, "snapshot").await;
    assert!(snap["data"]["cache"]["proxy"]["enabled"].is_boolean());
    assert!(snap["data"]["path_stats"].is_array());
    assert!(snap["data"]["latency_hist"]["bounds_us"].is_array());

    // 游标为 0: 只快进不重放
    let send = |v: serde_json::Value| Message::text(v.to_string());
    ws.send(send(
        json!({"t": "welcome", "latest_seq": 5, "server_time": 0}),
    ))
    .await
    .unwrap();
    ws.send(send(
        json!({"t": "cmd", "seq": 5, "type": "pulse", "payload": {}}),
    ))
    .await
    .unwrap();
    let ack = next_of(&mut ws, "ack").await;
    assert_eq!(
        (ack["seq"].as_i64(), ack["message"].as_str()),
        (Some(5), Some("already applied"))
    );

    ws.send(send(json!({"t": "cmd", "seq": 6, "type": "cache_enable", "payload": {"type": "proxy", "enabled": false}})))
        .await
        .unwrap();
    let ack = next_of(&mut ws, "ack").await;
    assert_eq!(
        (ack["seq"].as_i64(), ack["ok"].as_bool()),
        (Some(6), Some(true))
    );
    assert!(!state.caches.proxy.is_enabled());
    assert_eq!(std::fs::read_to_string(&cursor_file).unwrap(), "6");

    ws.send(send(json!({"t": "cmd", "seq": 7, "type": "cache_clear", "payload": {"type": "all", "scope": "prefix", "prefix": "/p"}})))
        .await
        .unwrap();
    let ack = next_of(&mut ws, "ack").await;
    assert_eq!(ack["result"]["cleared_items"], 0);

    ws.send(send(
        json!({"t": "rpc", "id": "r1", "method": "security_stats", "params": {}}),
    ))
    .await
    .unwrap();
    let res = next_of(&mut ws, "rpc_res").await;
    assert_eq!(
        (res["id"].as_str(), res["ok"].as_bool()),
        (Some("r1"), Some(true))
    );
    assert_eq!(res["data"]["config"]["ErrorThreshold"], 3);

    ws.send(send(
        json!({"t": "rpc", "id": "r2", "method": "nope", "params": {}}),
    ))
    .await
    .unwrap();
    let res = next_of(&mut ws, "rpc_res").await;
    assert_eq!(res["ok"], false);
}
