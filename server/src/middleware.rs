//! 安全中间件 (最外层): 解析访客 IP → 全局 Referer 黑名单 → IP 封禁 → 执行 → 404 计数
//!
//! `/admin` 前缀放行 (沿用 Go 版)。封禁参数与开关每个请求从当前配置读取, 改配置即时生效。

use crate::app::AppState;
use crate::handler::{ReqCtx, text_error};
use crate::proxy::urlpath::decode_path;
use crate::security::{BanParams, is_internal};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use chrono::{DateTime, Local, Utc};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

pub async fn security(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let snap = state.live.get();
    let remote = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |c| c.0.ip());
    let ip = snap.client_ip.resolve(remote, req.headers());
    let path = decode_path(req.uri().path());
    let admin = path.starts_with("/admin");
    req.extensions_mut().insert(ReqCtx {
        client_ip: ip,
        path: path.clone(),
    });
    if admin {
        return next.run(req).await;
    }

    let referer = req
        .headers()
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if snap
        .global_referer
        .as_ref()
        .is_some_and(|p| p.is_blocked(&path, referer))
    {
        state.metrics.record_global_referer_blocked(referer, &path);
        return text_error(StatusCode::FORBIDDEN, "Forbidden: referer not allowed");
    }

    let ban_cfg = &snap.config.security.ip_ban;
    let ban_enabled = ban_cfg.enabled;
    if ban_enabled && let Some(end) = state.bans.ban_end(ip) {
        return banned(end);
    }
    let params = BanParams::from_config(ban_cfg);
    drop(snap);

    let resp = next.run(req).await;
    if ban_enabled && resp.status() == StatusCode::NOT_FOUND && !is_internal(ip) {
        state.bans.record_error(ip, params);
    }
    resp
}

fn banned(end: DateTime<Utc>) -> Response {
    let remaining = (end - Utc::now()).num_seconds().max(0);
    let body = serde_json::json!({
        "error": "IP temporarily banned due to excessive 404 errors",
        "message": "您的IP因频繁访问不存在的资源而被暂时封禁",
        "ban_end_time": end.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string(),
        "remaining_seconds": remaining,
    });
    let mut resp = Response::new(Body::from(body.to_string()));
    *resp.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(header::RETRY_AFTER, HeaderValue::from(remaining));
    resp
}
