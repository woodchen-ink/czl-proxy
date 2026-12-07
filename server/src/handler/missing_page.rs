//! 源站 404 的替换响应 (路径开 `NotFoundPage`): 状态码仍是 404, 源站内容与响应头 (桶名 / 请求号) 不外露

use crate::proxy::headers::{ALT_TARGET, CACHE_HIT};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;

const DEFAULT_PAGE: &str = include_str!("missing_page.html");
const PLAIN: &str = "404 Not Found\n";
/// 缓存得短: 文件补传后很快就能访问到
const MAX_AGE_SECONDS: u32 = 60;

/// 浏览器直接打开 (Accept 含 text/html) 给页面, 图片标签 / 脚本等给一行纯文本
pub fn serve(request: &HeaderMap, upstream: &HeaderMap, custom: &str, no_cache: bool) -> Response {
    let wants_page = request
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("text/html"));
    let (content_type, body) = if !wants_page {
        ("text/plain; charset=utf-8", Body::from(PLAIN))
    } else if custom.trim().is_empty() {
        ("text/html; charset=utf-8", Body::from(DEFAULT_PAGE))
    } else {
        ("text/html; charset=utf-8", Body::from(custom.to_owned()))
    };
    // 纯文本版标 private: 外层 CDN 多半不按 Accept 分桶, 存下它会让直接打开的人看不到页面
    let cache_control = match (no_cache, wants_page) {
        (true, _) => "no-store".to_owned(),
        (false, true) => format!("public, max-age={MAX_AGE_SECONDS}"),
        (false, false) => format!("private, max-age={MAX_AGE_SECONDS}"),
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::NOT_FOUND;
    let h = resp.headers_mut();
    // 跨域脚本仍要能读到 404, 源站给的 CORS 头保留
    for (name, value) in upstream {
        if name.as_str().starts_with("access-control-") {
            h.append(name.clone(), value.clone());
        }
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(v) = HeaderValue::from_str(&cache_control) {
        h.insert(header::CACHE_CONTROL, v);
    }
    h.insert(header::VARY, HeaderValue::from_static("Accept"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(CACHE_HIT, HeaderValue::from_static("0"));
    h.insert(ALT_TARGET, HeaderValue::from_static("0"));
    resp
}
