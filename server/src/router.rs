//! 路由: 全部请求进 [`handler::dispatch`] (按已解码路径分发, 与 Go 版一致), 外层套安全中间件

use crate::app::AppState;
use crate::{handler, middleware};
use axum::Router;
use std::sync::Arc;

pub use handler::HEALTH_PATH;

pub fn build(state: Arc<AppState>) -> Router {
    Router::new()
        .fallback(handler::dispatch)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::security,
        ))
        .with_state(state)
}
