//! 访客真实 IP (封禁 / 日志 / 统计 / 回源头共用)
//!
//! 节点通常在 Traefik 后面, 前面再套 CDN: 访客 → CDN 边缘 → Traefik → 节点。只有连到我们的那一跳可信:
//! 1. 定位对端: 连接来自本机 / 内网 (Traefik、docker 网关) 时取 X-Forwarded-For 最右一项, 否则就是直连地址
//! 2. 对端落在某个 CDN 的回源网段内, 才采信该 CDN 声明访客 IP 的请求头, 否则对端本身就是访客
//!
//! 未配网段的入口 (CIDRs 为空, 如 EdgeOne) 退回旧行为: 对端不属于任何已配网段时仍采信该头。

use super::net_class::is_internal;
use crate::config::TrustedProxyConfig;
use axum::http::HeaderMap;
use rust_web_utils::iputil::TrustedProxies;
use std::net::IpAddr;
use tracing::warn;

/// Cloudflare 官方回源网段 (https://www.cloudflare.com/ips/), 内置不依赖配置
const CLOUDFLARE_CIDRS: &[&str] = &[
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

struct Ingress {
    header: String,
    /// `None` = 未配网段, 仅凭请求头
    nets: Option<TrustedProxies>,
}

pub struct ClientIpResolver {
    /// 配了网段的在前, 未配网段的兜底在后; Cloudflare 恒在最前
    rules: Vec<Ingress>,
}

impl ClientIpResolver {
    pub fn new(extra: &[TrustedProxyConfig]) -> Self {
        let mut with_nets = Vec::new();
        let mut header_only = Vec::new();
        let cf = TrustedProxyConfig {
            name: "Cloudflare".to_owned(),
            header: "CF-Connecting-IP".to_owned(),
            cidrs: CLOUDFLARE_CIDRS.iter().map(|s| (*s).to_owned()).collect(),
        };
        for p in std::iter::once(&cf).chain(extra) {
            let header = p.header.trim();
            if header.is_empty() {
                continue;
            }
            if p.cidrs.iter().all(|c| c.trim().is_empty()) {
                header_only.push(Ingress {
                    header: header.to_owned(),
                    nets: None,
                });
                continue;
            }
            match TrustedProxies::new(header, &p.cidrs) {
                Ok(tp) => with_nets.push(Ingress {
                    header: header.to_owned(),
                    nets: Some(tp),
                }),
                // 非法网段由管理端校验, 这里跳过而不是让节点起不来
                Err(e) => warn!(ingress = %p.name, error = %e, "可信入口网段非法, 已跳过"),
            }
        }
        with_nets.extend(header_only);
        Self { rules: with_nets }
    }

    pub fn resolve(&self, remote: IpAddr, headers: &HeaderMap) -> IpAddr {
        let peer = peer_ip(remote, headers);
        for rule in &self.rules {
            match &rule.nets {
                Some(tp) if !tp.contains_ip(peer) => continue,
                // 对端已确认是别家 CDN, 不读这家的头
                None if self.peer_in_known_cdn(peer) => continue,
                _ => {}
            }
            if let Some(ip) = header_ip(headers, &rule.header) {
                return ip;
            }
            if rule.nets.is_some() {
                // 确认来自该 CDN 但没带头: 退回对端, 不再看别家的头
                return peer;
            }
        }
        peer
    }

    fn peer_in_known_cdn(&self, ip: IpAddr) -> bool {
        self.rules
            .iter()
            .any(|r| r.nets.as_ref().is_some_and(|tp| tp.contains_ip(ip)))
    }
}

fn header_ip(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<IpAddr>()
        .ok()
        .map(|ip| ip.to_canonical())
}

/// 连到 Traefik / 节点的那一跳: 直连地址是内网 (反代) 时才看 X-Forwarded-For 最右一项
fn peer_ip(remote: IpAddr, headers: &HeaderMap) -> IpAddr {
    let remote = remote.to_canonical();
    if !is_internal(remote) {
        return remote;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .rev()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.rsplit(','))
        .find_map(|p| p.trim().parse::<IpAddr>().ok())
        .map_or(remote, |ip| ip.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn resolves_by_trust_boundary() {
        let r = ClientIpResolver::new(&crate::config::default_trusted_proxies());
        let cf_edge = "162.158.1.1";
        type Case<'a> = (&'a str, &'a [(&'static str, &'a str)], &'a str);
        let cases: &[Case] = &[
            // 直连伪造 CF 头无效
            ("9.9.9.9", &[("cf-connecting-ip", "1.1.1.1")], "9.9.9.9"),
            // CF 直连
            (cf_edge, &[("cf-connecting-ip", "1.1.1.1")], "1.1.1.1"),
            // Traefik 后面: XFF 最右是 CF 边缘
            (
                "172.18.0.2",
                &[
                    ("x-forwarded-for", "6.6.6.6, 162.158.1.1"),
                    ("cf-connecting-ip", "2.2.2.2"),
                ],
                "2.2.2.2",
            ),
            // Traefik 后面直连访客, 伪造 CF 头无效, 但 EdgeOne 仅凭头 (旧行为)
            (
                "172.18.0.2",
                &[
                    ("x-forwarded-for", "5.5.5.5"),
                    ("cf-connecting-ip", "2.2.2.2"),
                ],
                "5.5.5.5",
            ),
            (
                "172.18.0.2",
                &[("x-forwarded-for", "5.5.5.5"), ("eo-client-ip", "3.3.3.3")],
                "3.3.3.3",
            ),
            // CF 边缘不读 EdgeOne 头
            (cf_edge, &[("eo-client-ip", "3.3.3.3")], cf_edge),
            // 内网直连没有 XFF
            ("127.0.0.1", &[], "127.0.0.1"),
        ];
        for (remote, hs, want) in cases {
            assert_eq!(
                r.resolve(ip(remote), &headers(hs)),
                ip(want),
                "{remote} {hs:?}"
            );
        }
    }

    #[test]
    fn explicit_empty_list_trusts_only_cloudflare() {
        let r = ClientIpResolver::new(&[]);
        assert_eq!(
            r.resolve(ip("5.5.5.5"), &headers(&[("eo-client-ip", "3.3.3.3")])),
            ip("5.5.5.5")
        );
    }
}
