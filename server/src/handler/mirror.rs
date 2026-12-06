//! `/mirror/<url>`: 任意 URL 透传, 带 CORS; 出站防护见 [`crate::proxy::mirror`]

use super::{ReqCtx, cache_hit, raw_url, request_host, text_error};
use crate::app::AppState;
use crate::cache::{CacheKey, content_length, tee};
use crate::metrics::{Outcome, RequestMeter};
use crate::proxy::headers::{
    CACHE_HIT, apply_cache_control, apply_svg_sandbox, copy_filtered, mirror_cache_config,
    path_cache_control,
};
use crate::proxy::mirror::extract_target;
use crate::proxy::upstream::has_body;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use std::time::Duration;
use tracing::warn;

const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// mirror 请求在逐路径统计里的键
const STATS_PREFIX: &str = "/mirror";

const CORS: [(header::HeaderName, &str); 3] = [
    (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
    (
        header::ACCESS_CONTROL_ALLOW_METHODS,
        "GET, POST, PUT, DELETE, OPTIONS, HEAD, PATCH",
    ),
    (header::ACCESS_CONTROL_ALLOW_HEADERS, "*"),
];

/// 上游自带的 CORS 头优先
fn with_cors(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    for (name, value) in CORS {
        if !h.contains_key(&name) {
            h.insert(name, HeaderValue::from_static(value));
        }
    }
    resp
}

pub async fn serve(state: &AppState, ctx: &ReqCtx, req: Request) -> Response {
    with_cors(forward(state, ctx, req).await)
}

async fn forward(state: &AppState, ctx: &ReqCtx, req: Request) -> Response {
    if req.method() == Method::OPTIONS {
        return Response::new(Body::empty());
    }
    let query = req.uri().query().unwrap_or_default();
    let url = match extract_target(&ctx.path, query) {
        Ok(u) => u,
        Err(e) => {
            warn!(path = %ctx.path, error = %e, "mirror 目标无效");
            return text_error(StatusCode::BAD_REQUEST, "Invalid URL");
        }
    };
    let (parts, body) = req.into_parts();
    let host = request_host(&parts.headers, &parts.uri);
    let meter = RequestMeter::begin(&state.metrics, ctx, &parts.headers, host);
    let cfg = state.live.get().config.clone();
    let mirror_cfg = mirror_cache_config(&cfg);
    let cache_control = path_cache_control(Some(mirror_cfg), &cfg.cache);
    let cm = &state.caches.mirror;
    let key = (parts.method == Method::GET && !mirror_cfg.is_no_cache())
        .then(|| CacheKey::url_only(raw_url(&parts.uri)));
    if let Some(key) = &key
        && let Some(item) = cm.get(key, false)
        && let Some(resp) = cache_hit::serve(cm, key, &item, &parts, &cache_control).await
    {
        return meter.wrap(STATS_PREFIX, resp, Outcome::hit(item.size));
    }

    let headers = upstream_headers(&parts.headers, &url);
    let mut up = state
        .mirror_client
        .request(parts.method.clone(), url.clone())
        .headers(headers);
    if has_body(&parts.headers) {
        up = up.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }
    let resp = match tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, up.send()).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            warn!(url = %url, error = %e, "mirror 转发失败");
            return text_error(StatusCode::BAD_GATEWAY, "Error forwarding request");
        }
        Err(_) => {
            warn!(url = %url, "mirror 等待响应超时");
            return text_error(StatusCode::BAD_GATEWAY, "Error forwarding request");
        }
    };

    let status = resp.status();
    let mut h = copy_filtered(resp.headers(), false);
    apply_svg_sandbox(&mut h);
    h.insert(CACHE_HIT, HeaderValue::from_static("0"));
    apply_cache_control(&mut h, &cache_control);
    let body = match key.filter(|_| status == StatusCode::OK && cm.is_enabled()) {
        Some(key) => {
            let text = |n| {
                resp.headers()
                    .get(n)
                    .and_then(|v: &HeaderValue| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned()
            };
            let (ct, ce) = (text(header::CONTENT_TYPE), text(header::CONTENT_ENCODING));
            let len = content_length(resp.headers());
            Body::from_stream(tee(cm.clone(), key, ct, ce, len, resp.bytes_stream()))
        }
        None => Body::from_stream(resp.bytes_stream()),
    };
    let mut out = Response::new(body);
    *out.status_mut() = status;
    *out.headers_mut() = h;
    meter.wrap(STATS_PREFIX, out, Outcome::origin())
}

fn upstream_headers(orig: &HeaderMap, url: &reqwest::Url) -> HeaderMap {
    let mut h = copy_filtered(orig, false);
    h.remove(header::HOST);
    let mut origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    if let Ok(v) = HeaderValue::from_str(&origin) {
        h.insert(header::ORIGIN, v);
    }
    if let Ok(v) = HeaderValue::from_str(&format!("{origin}/")) {
        h.insert(header::REFERER, v);
    }
    if !orig.contains_key(header::USER_AGENT) {
        h.insert(header::USER_AGENT, HeaderValue::from_static("Mozilla/5.0"));
    }
    h
}
