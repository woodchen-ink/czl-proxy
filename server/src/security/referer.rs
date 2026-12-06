//! Referer 黑 / 白名单
//!
//! host 走后缀语义: `x.com` 命中自身与所有子域, 不误伤 `evilx.com`。两种模式下 `block_empty` 语义一致:
//! 是否拒绝空 Referer。策略 = 默认规则 + 按子路径的例外规则 (先命中先用, 整体替换默认规则)。

use crate::config::{REFERER_MODE_WHITELIST, RefererBanConfig};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct RefererMatcher {
    hosts: Vec<String>,
    block_empty: bool,
    whitelist: bool,
}

impl RefererMatcher {
    /// 黑名单; 条目归一为纯 host (去 scheme / 端口 / 路径 / `*.` / 尾点), 去重
    pub fn blacklist(hosts: &[String], block_empty: bool) -> Self {
        Self::compile(hosts, block_empty, false)
    }

    /// 白名单: 只有命中才放行
    pub fn whitelist(hosts: &[String], block_empty: bool) -> Self {
        Self::compile(hosts, block_empty, true)
    }

    fn compile(hosts: &[String], block_empty: bool, whitelist: bool) -> Self {
        let mut seen = HashSet::new();
        let hosts = hosts
            .iter()
            .filter_map(|h| normalize_host(h))
            .filter(|h| seen.insert(h.clone()))
            .collect();
        Self {
            hosts,
            block_empty,
            whitelist,
        }
    }

    /// 是否配置了任何拦截条件; 白名单即使为空也生效 (拒绝所有带 Referer 的请求)
    pub fn has_rules(&self) -> bool {
        self.whitelist || !self.hosts.is_empty() || self.block_empty
    }

    /// 空 Referer 或解析不出 host 时按 `block_empty`; 白名单下未命中即拒
    pub fn is_blocked(&self, referer: &str) -> bool {
        let Some(host) = referer_host(referer) else {
            return self.block_empty;
        };
        let matched = self.hosts.iter().any(|h| {
            host == *h
                || host
                    .strip_suffix(h.as_str())
                    .is_some_and(|p| p.ends_with('.'))
        });
        matched != self.whitelist
    }
}

fn normalize_host(raw: &str) -> Option<String> {
    let mut h = raw.trim().to_ascii_lowercase();
    if let Some(i) = h.find("://") {
        h.drain(..i + 3);
    }
    if let Some(i) = h.find([':', '/', '?', '#']) {
        h.truncate(i);
    }
    let h = h.strip_prefix("*.").unwrap_or(&h);
    let h = h.trim_end_matches('.');
    (!h.is_empty()).then(|| h.to_owned())
}

fn referer_host(referer: &str) -> Option<String> {
    if referer.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(referer).ok()?;
    let host = match url.host()? {
        url::Host::Domain(d) => d.to_ascii_lowercase(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    (!host.is_empty()).then_some(host)
}

/// 一个作用域 (全局或某个路径映射) 的 Referer 策略
#[derive(Debug, Clone)]
pub struct RefererPolicy {
    default: Option<RefererMatcher>,
    scoped: Vec<(Vec<String>, Option<RefererMatcher>)>,
}

impl RefererPolicy {
    /// 由配置构建本节点上的策略 (默认规则 + 本节点生效的例外); `allow_whitelist` 为假 (全局规则) 时一律按黑名单;
    /// 没有任何实际规则时返回 `None`
    pub fn build(rb: &RefererBanConfig, node_id: &str, allow_whitelist: bool) -> Option<Self> {
        let compile = |enabled: bool, mode: &str, hosts: &[String], block_empty: bool| {
            enabled.then(|| {
                if allow_whitelist && mode == REFERER_MODE_WHITELIST {
                    RefererMatcher::whitelist(hosts, block_empty)
                } else {
                    RefererMatcher::blacklist(hosts, block_empty)
                }
            })
        };
        let policy = Self {
            default: compile(rb.enabled, &rb.mode, &rb.hosts, rb.block_empty),
            scoped: rb
                .rules_for_node(node_id)
                .into_iter()
                .map(|o| {
                    let m = compile(o.enabled, &o.mode, &o.hosts, o.block_empty);
                    (o.paths, m)
                })
                .collect(),
        };
        policy.has_rules().then_some(policy)
    }

    fn has_rules(&self) -> bool {
        std::iter::once(&self.default)
            .chain(self.scoped.iter().map(|(_, m)| m))
            .any(|m| m.as_ref().is_some_and(RefererMatcher::has_rules))
    }

    /// 按请求路径选规则后判断
    pub fn is_blocked(&self, path: &str, referer: &str) -> bool {
        let m = self
            .scoped
            .iter()
            .find(|(patterns, _)| match_path_patterns(patterns, path))
            .map_or(&self.default, |(_, m)| m);
        m.as_ref()
            .is_some_and(|m| m.has_rules() && m.is_blocked(referer))
    }
}

/// 模式为空视为全部命中; `*` 结尾前缀匹配, 否则匹配该路径及其子路径
pub fn match_path_patterns(patterns: &[String], path: &str) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => path.starts_with(prefix),
        None => {
            let p = p.trim_end_matches('/');
            path == p
                || path
                    .strip_prefix(p)
                    .is_some_and(|rest| rest.starts_with('/'))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RefererNodeOverride;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn suffix_semantics_and_normalization() {
        let m =
            RefererMatcher::blacklist(&s(&["https://Bad.com:8080/x", "*.evil.org.", " "]), false);
        assert!(m.is_blocked("https://bad.com/a"));
        assert!(m.is_blocked("http://a.b.bad.com/"));
        assert!(!m.is_blocked("https://evilbad.com/"));
        assert!(m.is_blocked("https://x.evil.org/"));
        assert!(!m.is_blocked(""));
        assert!(!m.is_blocked("not a url"));

        let w = RefererMatcher::whitelist(&s(&["mine.com"]), true);
        assert!(!w.is_blocked("https://cdn.mine.com/"));
        assert!(w.is_blocked("https://other.com/"));
        assert!(w.is_blocked(""));
        assert!(RefererMatcher::whitelist(&[], false).has_rules());
    }

    #[test]
    fn policy_scoped_overrides() {
        let rb = RefererBanConfig {
            enabled: true,
            mode: "blacklist".into(),
            hosts: s(&["bad.com"]),
            block_empty: false,
            node_overrides: vec![
                RefererNodeOverride {
                    paths: s(&["/b2/open*"]),
                    enabled: false,
                    ..Default::default()
                },
                RefererNodeOverride {
                    nodes: s(&["jp-1"]),
                    enabled: true,
                    hosts: s(&["jp.com"]),
                    ..Default::default()
                },
            ],
        };
        let p = RefererPolicy::build(&rb, "de-1", true).unwrap();
        assert!(p.is_blocked("/b2/x.jpg", "https://bad.com/"));
        assert!(
            !p.is_blocked("/b2/open/x.jpg", "https://bad.com/"),
            "例外关闭检查"
        );
        let jp = RefererPolicy::build(&rb, "jp-1", true).unwrap();
        assert!(
            jp.is_blocked("/b2/x.jpg", "https://jp.com/"),
            "节点例外整体替换默认"
        );
        assert!(!jp.is_blocked("/b2/x.jpg", "https://bad.com/"));

        let disabled = RefererBanConfig::default();
        assert!(RefererPolicy::build(&disabled, "x", true).is_none());
    }

    #[test]
    fn global_policy_ignores_whitelist_mode() {
        let rb = RefererBanConfig {
            enabled: true,
            mode: "whitelist".into(),
            hosts: s(&["mine.com"]),
            ..Default::default()
        };
        let p = RefererPolicy::build(&rb, "", false).unwrap();
        assert!(!p.is_blocked("/a", "https://other.com/"));
        assert!(p.is_blocked("/a", "https://mine.com/"));
    }

    #[test]
    fn path_patterns() {
        let p = s(&["/b2/random-video*", "/b2/videos/"]);
        assert!(match_path_patterns(&p, "/b2/random-video.mp4"));
        assert!(match_path_patterns(&p, "/b2/videos"));
        assert!(match_path_patterns(&p, "/b2/videos/a.mp4"));
        assert!(!match_path_patterns(&p, "/b2/videos2"));
        assert!(match_path_patterns(&[], "/x"));
    }
}
