//! `/mirror/<url>` 任意 URL 透传与远程 favicon 共用的出站防护 (SSRF)
//!
//! 客户端换用自定义 DNS 解析器, 每次建连 (含跟随的 302 与 DNS 重绑) 都过滤内网地址;
//! 字面量 IP 不经解析器, 由 [`check_target`] 与重定向策略拦截。

use crate::security::{is_blocked_outbound, is_internal_hostname};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const MIRROR_PREFIX: &str = "/mirror/";

#[derive(Debug, thiserror::Error)]
pub enum TargetError {
    #[error("invalid url")]
    Invalid,
    #[error("unsupported scheme {0}")]
    Scheme(String),
    #[error("missing host")]
    NoHost,
    #[error("target host not allowed: {0}")]
    Blocked(String),
}

/// 只允许 http/https, 字面量 IP 与内网主机名直接拒绝 (域名的解析结果由解析器把关)
pub fn check_target(url: &Url) -> Result<(), TargetError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TargetError::Scheme(url.scheme().to_owned()));
    }
    match url.host() {
        None => Err(TargetError::NoHost),
        Some(url::Host::Ipv4(ip)) if is_blocked_outbound(IpAddr::V4(ip)) => {
            Err(TargetError::Blocked(ip.to_string()))
        }
        Some(url::Host::Ipv6(ip)) if is_blocked_outbound(IpAddr::V6(ip)) => {
            Err(TargetError::Blocked(ip.to_string()))
        }
        Some(url::Host::Domain("")) => Err(TargetError::NoHost),
        Some(url::Host::Domain(d)) if is_internal_hostname(d) => {
            Err(TargetError::Blocked(d.to_owned()))
        }
        Some(_) => Ok(()),
    }
}

/// 从 mirror 请求的已解码路径与原 query 取出目标 URL; 补全被合并的 `//`, 无 scheme 时按 https
pub fn extract_target(path: &str, raw_query: &str) -> Result<Url, TargetError> {
    let rest = path
        .strip_prefix(MIRROR_PREFIX)
        .ok_or(TargetError::Invalid)?;
    if rest.is_empty() {
        return Err(TargetError::Invalid);
    }
    let mut actual = rest.to_owned();
    for scheme in ["https:/", "http:/"] {
        if actual.starts_with(scheme) && !actual.starts_with(&format!("{scheme}/")) {
            actual.insert(scheme.len(), '/');
            break;
        }
    }
    if !raw_query.is_empty() {
        actual.push('?');
        actual.push_str(raw_query);
    }
    let url = match Url::parse(&actual) {
        Ok(u) => u,
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            Url::parse(&format!("https://{actual}")).map_err(|_| TargetError::Invalid)?
        }
        Err(_) => return Err(TargetError::Invalid),
    };
    check_target(&url)?;
    Ok(url)
}

/// 解析后丢弃内网地址; 全部被丢弃则建连失败
struct SafeResolver;

impl Resolve for SafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            if is_internal_hostname(&host) {
                return Err(format!("target host not allowed: {host}").into());
            }
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| !is_blocked_outbound(a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(format!("target host resolves to blocked ip: {host}").into());
            }
            let addrs: Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// 出站受限的客户端 (mirror / favicon): 跟随重定向时同样校验目标
pub fn build_client() -> reqwest::Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("stopped after 10 redirects");
        }
        match check_target(attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(e),
        }
    });
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(200)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(policy)
        .dns_resolver(Arc::new(SafeResolver))
        .no_proxy()
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_fixes_scheme() {
        let u = extract_target("/mirror/https:/example.com/a b.js", "v=1").unwrap();
        assert_eq!(u.as_str(), "https://example.com/a%20b.js?v=1");
        let u = extract_target("/mirror/example.com/x", "").unwrap();
        assert_eq!(u.as_str(), "https://example.com/x");
        let u = extract_target("/mirror/http://example.com/", "").unwrap();
        assert_eq!(u.scheme(), "http");
    }

    #[test]
    fn rejects_unsafe_targets() {
        for p in [
            "/mirror/",
            "/mirror/http://127.0.0.1/",
            "/mirror/http://[::1]/",
            "/mirror/http://10.0.0.1:8080/x",
            "/mirror/https://localhost/x",
            "/mirror/https://db.internal/x",
            "/mirror/ftp://example.com/x",
        ] {
            assert!(extract_target(p, "").is_err(), "{p}");
        }
    }
}
