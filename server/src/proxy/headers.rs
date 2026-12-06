//! 头部过滤与出口统一补的头 (SVG 沙箱 CSP / 下发给客户端的 Cache-Control)

use crate::config::{CacheConfig, Config, MIRROR_PATH_KEY};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};

/// RFC 7230 §6.1 hop-by-hop 头, 不转发
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// 上游的 CSP 不透传: 节点域名下的内容由我们自己决定策略
const SECURITY_STRIP: &[&str] = &[
    "content-security-policy",
    "content-security-policy-report-only",
    "x-content-security-policy",
    "x-webkit-csp",
];

/// SVG 被当作顶层文档打开时禁止脚本、表单与外链; `<img>` 渲染不受影响
const SVG_SANDBOX_CSP: &str =
    "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:";

pub const CACHE_HIT: HeaderName = HeaderName::from_static("czl-proxy-cache-hit");
pub const ALT_TARGET: HeaderName = HeaderName::from_static("czl-proxy-alttarget");

/// 复制头部, 去掉 hop-by-hop (含 Connection 里声明的) 与可选的 CSP 族
pub fn copy_filtered(src: &HeaderMap, strip_security: bool) -> HeaderMap {
    let extra: Vec<String> = src
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut dst = HeaderMap::with_capacity(src.len());
    for (name, value) in src {
        let n = name.as_str();
        if HOP_BY_HOP.contains(&n)
            || (strip_security && SECURITY_STRIP.contains(&n))
            || extra.iter().any(|e| e == n)
        {
            continue;
        }
        dst.append(name.clone(), value.clone());
    }
    dst
}

/// Content-Type 是 SVG 时设置沙箱 CSP (覆盖上游的); 所有写响应头的出口都要调用
pub fn apply_svg_sandbox(h: &mut HeaderMap) {
    let is_svg = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("image/svg+xml"));
    if is_svg {
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(SVG_SANDBOX_CSP),
        );
    }
}

/// 下发给客户端 / CDN 的 Cache-Control, 覆盖上游的并清掉 Expires
pub fn apply_cache_control(h: &mut HeaderMap, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        h.insert(header::CACHE_CONTROL, v);
    }
    h.remove(header::EXPIRES);
}

/// 路径级配 0 = 不缓存; 否则路径级 (max_age > 0) 优先, 再取全局 (0 按默认时长兜底)
pub fn path_cache_control(path_cache: Option<&CacheConfig>, global: &CacheConfig) -> String {
    match path_cache {
        Some(c) if c.is_no_cache() => c.client_cache_control(),
        Some(c) if c.max_age > 0 => c.cache_control_with_default(),
        _ => global.cache_control_with_default(),
    }
}

/// mirror 的缓存配置: `/mirror` 系统路径上配了时长就用它, 否则用 `MirrorCache`
pub fn mirror_cache_config(cfg: &Config) -> &CacheConfig {
    cfg.map
        .get(MIRROR_PATH_KEY)
        .and_then(|p| p.cache_config.as_ref())
        .filter(|c| c.max_age > 0)
        .unwrap_or(&cfg.mirror_cache)
}

/// 图片响应追加 `Vary: Accept` (按 token 判断, 不被 Accept-Encoding 误伤)
pub fn add_vary_accept(h: &mut HeaderMap) {
    let existing: Vec<String> = h
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    if existing
        .iter()
        .any(|t| t.eq_ignore_ascii_case("accept") || t == "*")
    {
        return;
    }
    let mut all = existing;
    all.push("Accept".to_owned());
    if let Ok(v) = HeaderValue::from_str(&all.join(", ")) {
        h.insert(header::VARY, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_hop_by_hop_and_csp() {
        let mut src = HeaderMap::new();
        src.insert("connection", HeaderValue::from_static("keep-alive, X-Foo"));
        src.insert("x-foo", HeaderValue::from_static("1"));
        src.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        src.insert("content-security-policy", HeaderValue::from_static("x"));
        src.append("set-cookie", HeaderValue::from_static("a=1"));
        src.append("set-cookie", HeaderValue::from_static("b=2"));
        let out = copy_filtered(&src, true);
        assert_eq!(out.len(), 2);
        assert_eq!(out.get_all("set-cookie").iter().count(), 2);
        assert!(copy_filtered(&src, false).contains_key("content-security-policy"));
    }

    #[test]
    fn svg_and_vary() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("Image/SVG+xml; charset=utf-8"),
        );
        apply_svg_sandbox(&mut h);
        assert!(h.contains_key(header::CONTENT_SECURITY_POLICY));

        let mut h = HeaderMap::new();
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        add_vary_accept(&mut h);
        assert_eq!(h[header::VARY], "Accept-Encoding, Accept");
        add_vary_accept(&mut h);
        assert_eq!(h[header::VARY], "Accept-Encoding, Accept");
    }

    #[test]
    fn cache_control_resolution() {
        let global = CacheConfig {
            max_age: 0,
            ..Default::default()
        };
        assert_eq!(path_cache_control(None, &global), "public, max-age=1800");
        let zero = CacheConfig::default();
        assert_eq!(
            path_cache_control(Some(&zero), &global),
            "no-store, no-cache, must-revalidate"
        );
        let p = CacheConfig {
            max_age: 60,
            ..Default::default()
        };
        assert_eq!(
            path_cache_control(Some(&p), &global),
            "public, max-age=3600"
        );
    }
}
