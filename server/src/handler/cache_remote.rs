//! `POST /api/cache/clear-url`: 清缓存已收归中控, 节点只做透明转发 (鉴权由中控校验),
//! 站内路径请求补上本次请求的 host, 中控据此拼出 CDN 清理用的完整 URL

use super::request_host;
use crate::app::AppState;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use serde_json::{Map, Value, json};
use std::time::Duration;
use tracing::warn;

const MAX_BODY: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

fn json_response(status: StatusCode, body: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

fn error(status: StatusCode, msg: &str) -> Response {
    let mut body = json!({"code": status.as_u16(), "msg": msg})
        .to_string()
        .into_bytes();
    body.push(b'\n');
    json_response(status, body)
}

pub async fn clear_url(state: &AppState, req: Request) -> Response {
    if req.method() != Method::POST {
        return error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let Some(base) = state.hub.as_ref().map(|h| h.base.as_str()) else {
        return error(StatusCode::NOT_FOUND, "not found");
    };
    let host = request_host(req.headers(), req.uri());
    let auth = req.headers().get(header::AUTHORIZATION).cloned();
    let Ok(raw) = to_bytes(req.into_body(), MAX_BODY).await else {
        return error(StatusCode::BAD_REQUEST, "invalid request body");
    };
    let Ok(mut body) = serde_json::from_slice::<Map<String, Value>>(&raw) else {
        return error(StatusCode::BAD_REQUEST, "invalid request body");
    };
    if !body.contains_key("host") && !host.is_empty() {
        body.insert("host".to_owned(), Value::String(host));
    }

    let mut up = state
        .upstream
        .post(format!("{base}/api/cache/clear-url"))
        .timeout(TIMEOUT)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Value::Object(body).to_string());
    if let Some(a) = auth {
        up = up.header(header::AUTHORIZATION, a);
    }
    let mut resp = match up.send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "转发清缓存请求到中控失败");
            return error(StatusCode::BAD_GATEWAY, "failed to clear cache");
        }
    };
    let status = resp.status();
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = MAX_BODY - out.len();
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() >= MAX_BODY {
            break;
        }
    }
    json_response(status, out)
}
