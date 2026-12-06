//! IP 网段分类: 内网判定 (访客 IP 解析 / 封禁豁免) 与出站禁止网段 (SSRF 防护)

use std::net::IpAddr;

/// 本机 / 内网: 回环、私有 (RFC 1918 与 IPv6 ULA)、链路本地单播
pub fn is_internal(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// 出站请求禁止访问的地址: 内网 + 多播 + 未指定地址
pub fn is_blocked_outbound(ip: IpAddr) -> bool {
    is_internal(ip)
        || match ip.to_canonical() {
            IpAddr::V4(v4) => v4.is_multicast() || v4.is_unspecified() || v4.is_broadcast(),
            IpAddr::V6(v6) => v6.is_multicast() || v6.is_unspecified(),
        }
}

/// 常见内网主机名
pub fn is_internal_hostname(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn classify() {
        for s in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(is_internal(ip(s)), "{s}");
        }
        for s in ["8.8.8.8", "2606:4700::1", "100.64.0.1"] {
            assert!(!is_internal(ip(s)), "{s}");
        }
        for s in ["0.0.0.0", "224.0.0.1", "ff02::1", "::"] {
            assert!(is_blocked_outbound(ip(s)), "{s}");
        }
        assert!(is_internal_hostname("LocalHost"));
        assert!(is_internal_hostname("db.internal"));
        assert!(!is_internal_hostname("example.com"));
    }
}
