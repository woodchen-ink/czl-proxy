//! 请求分发 (与 Go 版顺序一致): 清缓存转发 → 健康探测 → favicon → `/mirror/` → 路径代理

mod cache_hit;
mod cache_remote;
mod favicon;
mod mirror;
mod missing_page;
mod proxy;

use crate::app::AppState;
use crate::proxy::urlpath::decode_path;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

/// 中控经 CF 回源主机名探测, 路径是与中控的契约, 沿用旧名
pub const HEALTH_PATH: &str = "/__proxy-go/health";

/// 安全中间件算好的请求上下文
#[derive(Debug, Clone)]
pub struct ReqCtx {
    pub client_ip: IpAddr,
    /// 已解码路径 (对应 Go `r.URL.Path`)
    pub path: String,
}

impl ReqCtx {
    /// 中间件没跑时 (测试) 的兜底
    fn fallback(req: &Request) -> Self {
        Self {
            client_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            path: decode_path(req.uri().path()),
        }
    }
}

pub async fn dispatch(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let ctx = req
        .extensions()
        .get::<ReqCtx>()
        .cloned()
        .unwrap_or_else(|| ReqCtx::fallback(&req));
    match ctx.path.as_str() {
        "/api/cache/clear-url" => cache_remote::clear_url(&state, req).await,
        HEALTH_PATH => health(),
        "/favicon.ico" => favicon::serve(&state).await,
        p if p.starts_with("/mirror/") => mirror::serve(&state, &ctx, req).await,
        _ => proxy::serve(&state, &ctx, req).await,
    }
}

fn health() -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        ],
        "ok",
    )
        .into_response()
}

/// 同 Go `http.Error`: 纯文本 + 换行
pub fn text_error(status: StatusCode, msg: &str) -> Response {
    let mut resp = Response::new(Body::from(format!("{msg}\n")));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

pub fn not_found() -> Response {
    text_error(StatusCode::NOT_FOUND, "404 page not found")
}

/// 302 跳转 (上游决定的目标, 不缓存跳转本身)
pub fn found(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(v) => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            resp.headers_mut().insert(header::LOCATION, v);
            resp
        }
        Err(_) => text_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

/// 请求 Host (HTTP/2 取 :authority)
pub fn request_host(headers: &axum::http::HeaderMap, uri: &axum::http::Uri) -> String {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| uri.authority().map(|a| a.to_string()))
        .unwrap_or_default()
}

/// 缓存键用的原始 path + query (Go `r.URL.String()`)
pub fn raw_url(uri: &axum::http::Uri) -> String {
    uri.path_and_query()
        .map_or_else(|| uri.path().to_owned(), |p| p.as_str().to_owned())
}
