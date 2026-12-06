//! 扩展名规则: 按扩展名 (无精确项时取 `*`) 选出候选, 按请求域名过滤, 再按文件大小区间与目标可达性挑一条

use super::probe::Probe;
use super::urlpath::extension;
use crate::config::ExtensionRule;
use std::collections::HashMap;
use tracing::debug;

pub struct ExtMatcher {
    exact: HashMap<String, Vec<ExtensionRule>>,
    wildcard: Vec<ExtensionRule>,
}

impl ExtMatcher {
    /// 阈值归一 (负数 → 0, 上限非正 → 无上限) 后分组, 组内按阈值升序、同阈值上限大的在前
    pub fn new(rules: &[ExtensionRule]) -> Self {
        let mut exact: HashMap<String, Vec<ExtensionRule>> = HashMap::new();
        let mut wildcard = Vec::new();
        for r in rules {
            let mut r = r.clone();
            r.size_threshold = r.size_threshold.max(0);
            if r.max_size <= 0 {
                r.max_size = i64::MAX;
            }
            for ext in &r.extensions {
                if ext == "*" {
                    wildcard.push(r.clone());
                } else {
                    exact
                        .entry(ext.to_ascii_lowercase())
                        .or_default()
                        .push(r.clone());
                }
            }
        }
        let sort = |v: &mut Vec<ExtensionRule>| {
            v.sort_by(|a, b| {
                a.size_threshold
                    .cmp(&b.size_threshold)
                    .then(b.max_size.cmp(&a.max_size))
            });
        };
        exact.values_mut().for_each(sort);
        sort(&mut wildcard);
        Self { exact, wildcard }
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.wildcard.is_empty()
    }

    fn candidates(&self, ext: &str) -> &[ExtensionRule] {
        self.exact.get(ext).map_or(&self.wildcard, |v| v)
    }
}

/// 规则未限定域名, 或请求 host (去端口) 不区分大小写命中其一
fn domain_matches(rule: &ExtensionRule, host: &str) -> bool {
    if rule.domains.is_empty() {
        return true;
    }
    let host = host.split(':').next().unwrap_or(host);
    rule.domains.iter().any(|d| d.eq_ignore_ascii_case(host))
}

/// 为请求选一条扩展名规则; 都不合适返回 `None` (走路径默认源)
pub async fn select_rule(
    probe: &Probe,
    ext: &ExtMatcher,
    default_target: &str,
    path: &str,
    host: &str,
) -> Option<ExtensionRule> {
    let candidates: Vec<&ExtensionRule> = ext
        .candidates(&extension(path))
        .iter()
        .filter(|r| domain_matches(r, host))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let need_size = candidates
        .iter()
        .any(|r| r.size_threshold > 0 || r.max_size < i64::MAX);
    if need_size {
        match probe.file_size(default_target, path).await {
            Ok(size) => {
                for r in candidates {
                    if (r.size_threshold..=r.max_size).contains(&size)
                        && probe.accessible(&r.target, path).await
                    {
                        debug!(path, size, target = %r.target, "选中扩展名规则");
                        return Some(r.clone());
                    }
                }
                return None;
            }
            // 拿不到大小时宽松回退: 第一条可达的规则
            Err(e) => debug!(path, error = %e, "获取文件大小失败, 宽松匹配"),
        }
    }
    for r in candidates {
        if probe.accessible(&r.target, path).await {
            return Some(r.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(exts: &[&str], target: &str, min: i64, max: i64) -> ExtensionRule {
        ExtensionRule {
            extensions: exts.iter().map(|s| (*s).to_owned()).collect(),
            target: target.into(),
            size_threshold: min,
            max_size: max,
            ..Default::default()
        }
    }

    #[test]
    fn grouping_and_order() {
        let m = ExtMatcher::new(&[
            rule(&["JPG", "png"], "a", 100, 0),
            rule(&["jpg"], "b", -5, 50),
            rule(&["jpg"], "c", 0, 0),
            rule(&["*"], "w", 0, 0),
        ]);
        let c: Vec<&str> = m
            .candidates("jpg")
            .iter()
            .map(|r| r.target.as_str())
            .collect();
        assert_eq!(c, ["c", "b", "a"]);
        assert_eq!(m.candidates("gif")[0].target, "w");
    }

    #[test]
    fn domain_filter() {
        let mut r = rule(&["jpg"], "a", 0, 0);
        assert!(domain_matches(&r, "x.com"));
        r.domains = vec!["IMG.x.com".into()];
        assert!(domain_matches(&r, "img.x.com:8443"));
        assert!(!domain_matches(&r, "x.com"));
    }
}
