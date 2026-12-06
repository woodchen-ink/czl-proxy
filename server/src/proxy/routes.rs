//! 路径映射表: 最长前缀匹配, 每条预编译扩展名规则、Referer 策略与 Referer 分流
//!
//! 随配置整体重建, 请求侧只读。

use super::rules::ExtMatcher;
use crate::config::{Config, MIRROR_TARGET_MARKER, PathConfig};
use crate::security::{RefererMatcher, RefererPolicy};

pub struct RouteEntry {
    pub prefix: String,
    pub cfg: PathConfig,
    pub ext: ExtMatcher,
    pub referer_policy: Option<RefererPolicy>,
    /// 有序, 先命中先跳
    pub referer_redirects: Vec<(RefererMatcher, String)>,
}

pub struct RouteTable {
    /// 按前缀长度降序
    entries: Vec<RouteEntry>,
}

pub struct RouteMatch<'a> {
    pub entry: &'a RouteEntry,
    /// 去掉前缀后的子路径, 恒以 `/` 开头
    pub target_path: String,
}

impl RouteTable {
    pub fn build(cfg: &Config, node_id: &str) -> Self {
        let mut entries: Vec<RouteEntry> = cfg
            .map
            .iter()
            // `/mirror` 条目只挂缓存配置, 不是真实回源
            .filter(|(_, p)| p.default_target != MIRROR_TARGET_MARKER)
            .map(|(prefix, p)| RouteEntry {
                prefix: prefix.clone(),
                ext: ExtMatcher::new(&p.ext_rules),
                referer_policy: p
                    .referer_ban
                    .as_ref()
                    .and_then(|rb| RefererPolicy::build(rb, node_id, true)),
                referer_redirects: build_redirects(p),
                cfg: p.clone(),
            })
            .collect();
        entries.sort_by(|a, b| {
            b.prefix
                .len()
                .cmp(&a.prefix.len())
                .then_with(|| a.prefix.cmp(&b.prefix))
        });
        Self { entries }
    }

    pub fn find(&self, path: &str) -> Option<RouteMatch<'_>> {
        let entry = self.entries.iter().find(|e| path.starts_with(&e.prefix))?;
        let rest = &path[entry.prefix.len()..];
        let target_path = if rest.starts_with('/') {
            rest.to_owned()
        } else {
            format!("/{rest}")
        };
        Some(RouteMatch { entry, target_path })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 空 Referer 不参与分流; target 为空或 host 名单为空的规则跳过
fn build_redirects(p: &PathConfig) -> Vec<(RefererMatcher, String)> {
    let Some(rr) = p.referer_redirect.as_ref().filter(|r| r.enabled) else {
        return Vec::new();
    };
    rr.rules
        .iter()
        .filter_map(|rule| {
            let target = rule.target.trim();
            let m = RefererMatcher::blacklist(&rule.hosts, false);
            (!target.is_empty() && m.has_rules()).then(|| (m, target.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RefererRedirectConfig, RefererRedirectRule};

    fn path(target: &str) -> PathConfig {
        PathConfig {
            default_target: target.into(),
            ..Default::default()
        }
    }

    #[test]
    fn longest_prefix_and_target_path() {
        let mut cfg = Config::default();
        cfg.map.insert("/b2".into(), path("https://a"));
        cfg.map.insert("/b2/img".into(), path("https://b"));
        cfg.map.insert("/mirror".into(), path(MIRROR_TARGET_MARKER));
        let t = RouteTable::build(&cfg, "n");
        let m = t.find("/b2/img/x.png").unwrap();
        assert_eq!(m.entry.prefix, "/b2/img");
        assert_eq!(m.target_path, "/x.png");
        assert_eq!(t.find("/b2x").unwrap().target_path, "/x");
        assert!(t.find("/mirror/x").is_none());
        assert!(t.find("/other").is_none());
    }

    #[test]
    fn redirect_rules_compiled() {
        let mut p = path("https://a");
        p.referer_redirect = Some(RefererRedirectConfig {
            enabled: true,
            rules: vec![
                RefererRedirectRule {
                    hosts: vec!["x.com".into()],
                    target: " https://cdn2 ".into(),
                },
                RefererRedirectRule {
                    hosts: vec![],
                    target: "https://cdn3".into(),
                },
            ],
        });
        let r = build_redirects(&p);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].1, "https://cdn2");
        assert!(r[0].0.is_blocked("https://a.x.com/"));
        assert!(!r[0].0.is_blocked(""));
    }
}
