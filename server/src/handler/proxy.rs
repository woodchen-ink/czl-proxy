//! 路径代理: 匹配 → Referer 分流 / 拦截 → (缓存) → 扩展名规则与 302 → 多源回落 → 流式响应

use super::{ReqCtx, found, not_found, request_host, text_error};
use crate::app::AppState;
use crate::proxy::headers::{
    ALT_TARGET, CACHE_HIT, add_vary_accept, apply_cache_control, apply_svg_sandbox, copy_filtered,
    path_cache_control,
};
use crate::proxy::rules::select_rule;
use crate::proxy::upstream::{Forward, has_body};
use crate::proxy::urlpath::{build_redirect_url, is_image_path};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use tracing::{info, warn};

pub async fn serve(state: &AppState, ctx: &ReqCtx, req: Request) -> Response {
    if ctx.path == "/" {
        let mut resp = Response::new(Body::from("Welcome to CZL proxy."));
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        return resp;
    }
    let snap = state.live.get();
    let Some(m) = snap.routes.find(&ctx.path) else {
        return not_found();
    };
    let entry = m.entry;
    let query = req.uri().query().unwrap_or_default().to_owned();
    let referer = req
        .headers()
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();

    // Referer 分流优先于黑名单, 都在缓存检查之前
    if let Some((_, target)) = entry
        .referer_redirects
        .iter()
        .find(|(matcher, _)| matcher.is_blocked(&referer))
    {
        let location = build_redirect_url(target, &m.target_path, &query);
        info!(path = %ctx.path, referer, location, "Referer 分流 302");
        return found(&location);
    }
    if entry
        .referer_policy
        .as_ref()
        .is_some_and(|p| p.is_blocked(&ctx.path, &referer))
    {
        return text_error(StatusCode::FORBIDDEN, "Forbidden: referer not allowed");
    }

    let cfg = &entry.cfg;
    let rule = if entry.ext.is_empty() {
        None
    } else {
        let host = request_host(&req);
        select_rule(
            &state.probe,
            &entry.ext,
            &cfg.default_target,
            &m.target_path,
            &host,
        )
        .await
    };

    // 选中的规则要求跳转, 否则看路径级跳转
    let redirect_base = match &rule {
        Some(r) if r.redirect_mode => Some(r.target.as_str()),
        _ if cfg.redirect_mode => Some(cfg.default_target.as_str()),
        _ => None,
    };
    if let Some(base) = redirect_base {
        return found(&build_redirect_url(base, &m.target_path, &query));
    }

    let (targets, alt) = match rule {
        Some(r) => (vec![r.target], true),
        None => (cfg.targets(), false),
    };
    let cache_control = path_cache_control(cfg.cache_config.as_ref(), &snap.config.cache);
    let is_image = is_image_path(&ctx.path);

    let (parts, body) = req.into_parts();
    let body =
        has_body(&parts.headers).then(|| reqwest::Body::wrap_stream(body.into_data_stream()));
    let fwd = Forward {
        method: parts.method.clone(),
        headers: &parts.headers,
        request_path: &ctx.path,
        target_path: &m.target_path,
        raw_query: &query,
        client_ip: ctx.client_ip,
    };
    match fwd.execute(&state.upstream, &targets, body).await {
        Ok(out) => into_response(
            out.response,
            alt || out.failed_over,
            is_image,
            &cache_control,
        ),
        Err(e) => {
            warn!(method = %parts.method, path = %ctx.path, error = %e, "回源失败");
            let mut resp = Response::new(Body::from("Internal Server Error"));
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            resp
        }
    }
}

fn into_response(
    up: reqwest::Response,
    alt: bool,
    is_image: bool,
    cache_control: &str,
) -> Response {
    let status = up.status();
    let mut h = copy_filtered(up.headers(), true);
    apply_svg_sandbox(&mut h);
    h.insert(CACHE_HIT, HeaderValue::from_static("0"));
    h.insert(
        ALT_TARGET,
        HeaderValue::from_static(if alt { "1" } else { "0" }),
    );
    if is_image {
        add_vary_accept(&mut h);
    }
    // 上游缓存头不可控, 一律以本节点配置为准
    apply_cache_control(&mut h, cache_control);
    let mut resp = Response::new(Body::from_stream(up.bytes_stream()));
    *resp.status_mut() = status;
    *resp.headers_mut() = h;
    resp
}
