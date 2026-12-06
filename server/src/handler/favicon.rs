//! `/favicon.ico`: 配了 FaviconURL 就经受限客户端取远程图标 (≤5MB), 否则读本地 `web/public/favicon.ico`

use super::not_found;
use crate::app::AppState;
use crate::proxy::mirror::check_target;
use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use std::time::Duration;
use tracing::warn;

const LOCAL_FAVICON: &str = "web/public/favicon.ico";
const MAX_BYTES: usize = 5 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

pub async fn serve(state: &AppState) -> Response {
    let remote = state.live.get().config.favicon_url.clone();
    let bytes = if remote.is_empty() {
        match tokio::fs::read(LOCAL_FAVICON).await {
            Ok(b) => b,
            Err(_) => return not_found(),
        }
    } else {
        match fetch(state, &remote).await {
            Ok(b) => b,
            Err(e) => {
                warn!(url = %remote, error = %e, "获取远程 favicon 失败");
                return not_found();
            }
        }
    };
    let mut resp = Response::new(Body::from(bytes));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/x-icon"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000"),
    );
    resp
}

async fn fetch(state: &AppState, raw: &str) -> Result<Vec<u8>, String> {
    let url = reqwest::Url::parse(raw).map_err(|e| e.to_string())?;
    check_target(&url).map_err(|e| e.to_string())?;
    let mut resp = state
        .mirror_client
        .get(url)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() != StatusCode::OK {
        return Err(format!("status {}", resp.status()));
    }
    // 超过上限直接截断 (与 Go 版 LimitReader 一致)
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        let room = MAX_BYTES - out.len();
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() >= MAX_BYTES {
            break;
        }
    }
    Ok(out)
}
