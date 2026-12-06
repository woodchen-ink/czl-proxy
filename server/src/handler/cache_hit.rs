//! 缓存命中出口: 文件经 tower-http `ServeFile` 下发 (Range / If-Modified-Since / HEAD, 对应 Go `http.ServeFile`),
//! 再补缓存条目的类型与编码、SVG 沙箱和本节点的 Cache-Control

use crate::cache::{CacheItem, CacheKey, CacheManager};
use crate::proxy::headers::{CACHE_HIT, apply_cache_control, apply_svg_sandbox};
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::Response;
use std::sync::Arc;
use tower::ServiceExt;
use tower_http::services::ServeFile;

/// 文件已不在时作废条目并返回 `None` (调用方改走回源)
pub async fn serve(
    cm: &CacheManager,
    key: &CacheKey,
    item: &Arc<CacheItem>,
    parts: &Parts,
    cache_control: &str,
) -> Option<Response> {
    let path = cm.path_of(&item.hash);
    let mut req = Request::new(());
    *req.method_mut() = parts.method.clone();
    *req.uri_mut() = parts.uri.clone();
    *req.headers_mut() = parts.headers.clone();
    // 已压缩的缓存内容按原样下发, 不让 ServeFile 再协商编码
    req.headers_mut().remove(header::ACCEPT_ENCODING);
    let resp = match ServeFile::new(&path).oneshot(req).await {
        Ok(r) => r,
        Err(never) => match never {},
    };
    if resp.status() == StatusCode::NOT_FOUND {
        cm.invalidate(key);
        return None;
    }
    let mut resp = resp.map(Body::new);
    let h = resp.headers_mut();
    match HeaderValue::from_str(&item.content_type) {
        Ok(v) if !item.content_type.is_empty() => {
            h.insert(header::CONTENT_TYPE, v);
        }
        _ => {
            h.remove(header::CONTENT_TYPE);
        }
    }
    if let Ok(v) = HeaderValue::from_str(&item.content_encoding)
        && !item.content_encoding.is_empty()
    {
        h.insert(header::CONTENT_ENCODING, v);
    }
    apply_svg_sandbox(h);
    apply_cache_control(h, cache_control);
    h.insert(CACHE_HIT, HeaderValue::from_static("1"));
    Some(resp)
}
