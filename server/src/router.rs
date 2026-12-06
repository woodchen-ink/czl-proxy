//! 路由: 目前只有中控健康探测, 代理路由在代理核心阶段接入

use crate::app::AppState;
use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use std::sync::Arc;

/// 中控经 CF 回源主机名探测, 路径是与中控的契约, 沿用旧名
pub const HEALTH_PATH: &str = "/__proxy-go/health";

pub fn build(state: Arc<AppState>) -> Router {
    Router::new()
        .route(HEALTH_PATH, get(health))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .with_state(state)
}

async fn health() -> impl IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        ],
        "ok",
    )
}
