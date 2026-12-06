//! 配置进入内存前的统一处理: 启动 (D1 / 快照) 与心跳热应用走同一条流水线,
//! 保证同一份数据从哪个入口进来行为都一致

use super::types::{
    CacheConfig, Config, MIRROR_PATH_KEY, MIRROR_TARGET_MARKER, PathConfig, REFERER_MODE_BLACKLIST,
    RefererNodeOverride,
};
use tracing::info;

/// 规范化 → 补 /mirror → 预处理扩展名规则 → 环境变量覆盖
pub(crate) fn prepare(cfg: &mut Config) {
    normalize(cfg);
    ensure_mirror_path(cfg);
    for pc in cfg.map.values_mut() {
        pc.process_extension_map();
    }
    apply_env_overrides(cfg);
}

/// 向后兼容: 旧配置缺 Enabled 时默认启用; 空 Mode 按黑名单; 多源列表归一
pub(crate) fn normalize(cfg: &mut Config) {
    for pc in cfg.map.values_mut() {
        if !pc.enabled && (!pc.default_target.is_empty() || !pc.default_targets.is_empty()) {
            pc.enabled = true;
        }
        if let Some(rb) = pc.referer_ban.as_mut() {
            if rb.mode.is_empty() {
                rb.mode = REFERER_MODE_BLACKLIST.to_owned();
            }
            normalize_overrides(&mut rb.node_overrides);
        }
        normalize_targets(pc);
    }
    normalize_overrides(&mut cfg.security.referer_ban.node_overrides);
}

fn normalize_overrides(list: &mut [RefererNodeOverride]) {
    for o in list {
        if o.mode.is_empty() {
            o.mode = REFERER_MODE_BLACKLIST.to_owned();
        }
    }
}

/// 剔除空白源; DefaultTarget 为空时用第一个回填; 只剩一个源时退化为单字段
pub(crate) fn normalize_targets(pc: &mut PathConfig) {
    pc.default_targets = pc
        .default_targets
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();
    if let Some(first) = pc.default_targets.first()
        && pc.default_target.is_empty()
    {
        pc.default_target = first.clone();
    }
    if pc.default_targets.len() == 1 {
        pc.default_targets.clear();
    }
}

/// 没有 mirror 标记路径时补一个 `/mirror` (只用来挂缓存配置)
pub(crate) fn ensure_mirror_path(cfg: &mut Config) {
    let has_mirror = cfg
        .map
        .values()
        .any(|pc| pc.default_target == MIRROR_TARGET_MARKER);
    if has_mirror {
        return;
    }
    cfg.map.insert(
        MIRROR_PATH_KEY.to_owned(),
        PathConfig {
            default_target: MIRROR_TARGET_MARKER.to_owned(),
            enabled: true,
            cache_config: Some(CacheConfig::with_defaults()),
            ..PathConfig::default()
        },
    );
    info!("自动添加 /mirror 系统路径");
}

fn apply_env_overrides(cfg: &mut Config) {
    if let Some(v) = env_nonempty("FAVICON_URL") {
        cfg.favicon_url = v;
    }
    let ban = &mut cfg.security.ip_ban;
    if let Some(v) = env_i64("SECURITY_404_THRESHOLD") {
        ban.error_threshold = v;
    }
    match env_nonempty("SECURITY_IPBAN_ENABLED").as_deref() {
        Some("false" | "0") => ban.enabled = false,
        Some("true" | "1") => ban.enabled = true,
        _ => {}
    }
    if let Some(v) = env_i64("SECURITY_WINDOW_MINUTES") {
        ban.window_minutes = v;
    }
    if let Some(v) = env_i64("SECURITY_BAN_DURATION") {
        ban.ban_duration_minutes = v;
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn env_i64(key: &str) -> Option<i64> {
    env_nonempty(key).and_then(|v| v.parse().ok())
}

/// 本地模式首次运行的空白配置: 不放样例路径, 没配置就是没配置
pub(crate) fn blank_config() -> Config {
    let mut cfg = Config {
        cache: CacheConfig::with_defaults(),
        mirror_cache: CacheConfig::with_defaults(),
        ..Config::default()
    };
    cfg.compression.gzip.enabled = true;
    cfg.compression.gzip.level = 6;
    cfg.compression.brotli.enabled = true;
    cfg.compression.brotli.level = 6;
    let ban = &mut cfg.security.ip_ban;
    ban.enabled = true;
    ban.error_threshold = 60;
    ban.window_minutes = 1;
    ban.ban_duration_minutes = 5;
    ban.cleanup_interval_minutes = 1440;
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_targets_cases() {
        let mut pc = PathConfig {
            default_targets: vec![" ".into(), "https://a".into(), "".into()],
            ..PathConfig::default()
        };
        normalize_targets(&mut pc);
        assert_eq!(pc.default_target, "https://a");
        assert!(pc.default_targets.is_empty(), "单源退化为 DefaultTarget");

        let mut pc = PathConfig {
            default_targets: vec!["https://a".into(), "https://b".into()],
            ..PathConfig::default()
        };
        normalize_targets(&mut pc);
        assert_eq!(pc.default_target, "https://a");
        assert_eq!(pc.targets(), vec!["https://a", "https://b"]);
    }

    #[test]
    fn mirror_path_added_once() {
        let mut cfg = Config::default();
        ensure_mirror_path(&mut cfg);
        ensure_mirror_path(&mut cfg);
        assert_eq!(cfg.map.len(), 1);
        assert_eq!(
            cfg.map[MIRROR_PATH_KEY].default_target,
            MIRROR_TARGET_MARKER
        );
    }

    #[test]
    fn legacy_enabled_defaults_true() {
        let mut cfg: Config =
            serde_json::from_str(r#"{"MAP":{"/a":{"DefaultTarget":"https://x"}}}"#)
                .unwrap_or_default();
        normalize(&mut cfg);
        assert!(cfg.map["/a"].enabled);
    }

    #[test]
    fn blank_config_has_no_paths() {
        assert!(blank_config().map.is_empty());
    }
}
