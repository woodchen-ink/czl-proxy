//! 路径代理: 匹配 → Referer 分流 / 拦截 → 缓存 → 扩展名规则与 302 → 多源回落 → 流式响应 (边下发边落盘)

use super::{ReqCtx, cache_hit, found, missing_page, not_found, raw_url, request_host, text_error};
use crate::app::AppState;
use crate::cache::{CacheKey, CacheManager, content_length, tee};
use crate::metrics::{Outcome, RefererAction, RequestMeter};
use crate::proxy::headers::{
    ALT_TARGET, CACHE_HIT, add_vary_accept, apply_cache_control, apply_svg_sandbox, copy_filtered,
    path_cache_control,
};
use crate::proxy::rules::select_rule;
use crate::proxy::upstream::{Forward, has_body};
use crate::proxy::urlpath::{build_redirect_url, is_image_path};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use std::sync::Arc;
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
    let (parts, body) = req.into_parts();
    let host = request_host(&parts.headers, &parts.uri);
    let meter = RequestMeter::begin(&state.metrics, ctx, &parts.headers, host.clone());
    let prefix = entry.prefix.as_str();
    let query = parts.uri.query().unwrap_or_default().to_owned();
    let hv = |name| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let referer = hv(header::REFERER);

    // Referer 分流优先于黑名单, 都在缓存检查之前 (防止已缓存内容被盗链方拿到)
    if let Some((_, target)) = entry
        .referer_redirects
        .iter()
        .find(|(matcher, _)| matcher.is_blocked(referer))
    {
        let location = build_redirect_url(target, &m.target_path, &query);
        info!(path = %ctx.path, referer, location, "Referer 分流 302");
        let resp = found(&location);
        let outcome = Outcome::referer(RefererAction::Redirected);
        meter.record(prefix, resp.status().as_u16(), outcome);
        return resp;
    }
    if entry
        .referer_policy
        .as_ref()
        .is_some_and(|p| p.is_blocked(&ctx.path, referer))
    {
        meter.record(prefix, 403, Outcome::referer(RefererAction::Blocked));
        return text_error(StatusCode::FORBIDDEN, "Forbidden: referer not allowed");
    }

    let cfg = &entry.cfg;
    let cache_control = path_cache_control(cfg.cache_config.as_ref(), &snap.config.cache);
    let is_image = is_image_path(&ctx.path);
    let cm = &state.caches.proxy;
    let url = raw_url(&parts.uri);
    // 路径配为不缓存时也不读: 改配置前落盘的旧副本仍在磁盘上
    let no_cache = cfg.cache_config.as_ref().is_some_and(|c| c.is_no_cache());
    let key = (parts.method == Method::GET && !no_cache).then(|| {
        CacheKey::generate(
            &url,
            &ctx.path,
            hv(header::ACCEPT),
            hv(header::USER_AGENT),
            cfg.cf_image_opt,
        )
    });
    if let Some(key) = &key
        && let Some(item) = cm.get(key, cfg.cf_image_opt && is_image)
        && let Some(mut resp) = cache_hit::serve(cm, key, &item, &parts, &cache_control).await
    {
        resp.headers_mut()
            .insert(ALT_TARGET, HeaderValue::from_static("0"));
        return meter.wrap(prefix, resp, Outcome::hit(item.size));
    }

    let rule = if entry.ext.is_empty() {
        None
    } else {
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
        let resp = found(&build_redirect_url(base, &m.target_path, &query));
        meter.record(prefix, resp.status().as_u16(), Outcome::plain());
        return resp;
    }

    let (targets, alt) = match rule {
        Some(r) => (vec![r.target], true),
        None => (cfg.targets(), false),
    };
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
    let up = match fwd.execute(&state.upstream, &targets, body).await {
        Ok(out) => out,
        Err(e) => {
            warn!(method = %parts.method, path = %ctx.path, error = %e, "回源失败");
            let mut resp = Response::new(Body::from("Internal Server Error"));
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            return resp;
        }
    };
    let status = up.response.status();
    if parts.method == Method::GET && status == StatusCode::NOT_FOUND {
        self_heal(cm, &url);
    }
    // 只替换读请求: 写接口的 404 内容是给调用方看的
    if cfg.not_found_page
        && status == StatusCode::NOT_FOUND
        && matches!(parts.method, Method::GET | Method::HEAD)
    {
        let resp = missing_page::serve(
            &parts.headers,
            up.response.headers(),
            &snap.config.not_found_html,
            no_cache,
        );
        return meter.wrap(prefix, resp, Outcome::origin());
    }
    let store = key.filter(|_| status == StatusCode::OK && cm.is_enabled());
    let resp = into_response(
        up.response,
        alt || up.failed_over,
        is_image,
        &cache_control,
        store.map(|k| (Arc::clone(cm), k)),
    );
    meter.wrap(prefix, resp, Outcome::origin())
}

/// 源站 404 时清掉本地对该 URL 的残留缓存 (先 O(1) 探测, 命中才全量清)
pub(super) fn self_heal(cm: &Arc<CacheManager>, url: &str) {
    if !cm.has_url_cached(url) {
        return;
    }
    let (cm, url) = (Arc::clone(cm), url.to_owned());
    tokio::spawn(async move {
        cm.wait_restored().await;
        let n = tokio::task::spawn_blocking(move || {
            let n = cm.clear_by_url(&url);
            (n, url)
        })
        .await;
        if let Ok((n, url)) = n
            && n > 0
        {
            info!(url, items = n, "源站 404, 已清除本地残留缓存");
        }
    });
}

fn into_response(
    up: reqwest::Response,
    alt: bool,
    is_image: bool,
    cache_control: &str,
    store: Option<(Arc<CacheManager>, CacheKey)>,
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
    let body = match store {
        Some((cm, key)) => {
            let text = |n| {
                up.headers()
                    .get(n)
                    .and_then(|v: &HeaderValue| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned()
            };
            let (ct, ce) = (text(header::CONTENT_TYPE), text(header::CONTENT_ENCODING));
            let len = content_length(up.headers());
            Body::from_stream(tee(cm, key, ct, ce, len, up.bytes_stream()))
        }
        None => Body::from_stream(up.bytes_stream()),
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    *resp.headers_mut() = h;
    resp
}
