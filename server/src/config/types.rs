//! 配置结构: JSON 字段名与 Go 版逐一对齐, `data/config.json` 快照两版互读
//!
//! 反序列化按 Go `encoding/json` 的宽松语义: 缺字段取零值, `null` 当零值 (D1 往返常把空数组变成 null)。

use crate::serde_util::nullable;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// `/mirror` 系统路径的 DefaultTarget 哨兵值 (非真实 URL); mirror 转发走 `/mirror/` 前缀路由,
/// 这个 MAP 条目只用来挂缓存配置, 校验时必须跳过它
pub const MIRROR_TARGET_MARKER: &str = "mirror";
/// `/mirror` 系统路径在 MAP 中的 key
pub const MIRROR_PATH_KEY: &str = "/mirror";

pub const REFERER_MODE_BLACKLIST: &str = "blacklist";
pub const REFERER_MODE_WHITELIST: &str = "whitelist";

/// 缓存兜底默认值: 本地缓存与下发给浏览器的 Cache-Control 共用, 保证两者口径一致
pub const DEFAULT_CACHE_MAX_AGE: i64 = 30; // 分钟
pub const DEFAULT_CACHE_CLEANUP_TICK: i64 = 5; // 分钟
pub const DEFAULT_CACHE_MAX_SIZE_GB: i64 = 10;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(rename = "MAP", deserialize_with = "nullable")]
    pub map: HashMap<String, PathConfig>,
    #[serde(rename = "Compression", deserialize_with = "nullable")]
    pub compression: CompressionConfig,
    #[serde(rename = "Security", deserialize_with = "nullable")]
    pub security: SecurityConfig,
    #[serde(rename = "Cache", deserialize_with = "nullable")]
    pub cache: CacheConfig,
    #[serde(rename = "MirrorCache", deserialize_with = "nullable")]
    pub mirror_cache: CacheConfig,
    /// 可被环境变量 FAVICON_URL 覆盖
    #[serde(rename = "FaviconURL", deserialize_with = "nullable")]
    pub favicon_url: String,
    #[serde(rename = "CDN", deserialize_with = "nullable")]
    pub cdn: CdnConfig,
    /// 自定义 404 页面 HTML, 开了 `NotFoundPage` 的路径共用; 空用内置页
    #[serde(
        rename = "NotFoundHTML",
        deserialize_with = "nullable",
        skip_serializing_if = "String::is_empty"
    )]
    pub not_found_html: String,
}

/// 外部 CDN 缓存清理配置; 可配多个 provider, 同时只启用一个 (清理由中控执行, 节点只透传保存)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CdnConfig {
    #[serde(rename = "Providers", deserialize_with = "nullable")]
    pub providers: Vec<CdnProvider>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CdnProvider {
    #[serde(rename = "ID", deserialize_with = "nullable")]
    pub id: String,
    #[serde(rename = "Name", deserialize_with = "nullable")]
    pub name: String,
    #[serde(rename = "Type", deserialize_with = "nullable")]
    pub kind: String,
    #[serde(rename = "Enabled", deserialize_with = "nullable")]
    pub enabled: bool,
    #[serde(rename = "Credentials", deserialize_with = "nullable")]
    pub credentials: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PathConfig {
    /// 单源目标; 多源时等于 `default_targets[0]`。取源统一走 [`PathConfig::targets`]
    #[serde(rename = "DefaultTarget", deserialize_with = "nullable")]
    pub default_target: String,
    /// 有序回源列表, 第一个为主源; 单源时为空
    #[serde(
        rename = "DefaultTargets",
        deserialize_with = "nullable",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub default_targets: Vec<String>,
    #[serde(rename = "ExtensionMap", deserialize_with = "nullable")]
    pub extension_map: Vec<ExtRuleConfig>,
    #[serde(rename = "RedirectMode", deserialize_with = "nullable")]
    pub redirect_mode: bool,
    #[serde(rename = "Enabled", deserialize_with = "nullable")]
    pub enabled: bool,
    /// 路径级缓存配置, `None` 继承全局
    #[serde(rename = "CacheConfig")]
    pub cache_config: Option<CacheConfig>,
    /// 路径级 Referer 黑/白名单
    #[serde(rename = "RefererBan")]
    pub referer_ban: Option<RefererBanConfig>,
    /// 路径级 Referer 302 分流, 优先于 RefererBan
    #[serde(rename = "RefererRedirect")]
    pub referer_redirect: Option<RefererRedirectConfig>,
    /// 图片按格式 + 浏览器分桶缓存; 源站不做格式协商时保持关闭, 命中率高得多
    #[serde(rename = "CFImageOpt", deserialize_with = "nullable")]
    pub cf_image_opt: bool,
    /// 源站 404 换成节点的 404 响应; 默认关 (接口类路径的调用方要读源站内容)
    #[serde(rename = "NotFoundPage", deserialize_with = "nullable")]
    pub not_found_page: bool,
    /// 由 `extension_map` 预处理出的规则, 不序列化
    #[serde(skip)]
    pub ext_rules: Vec<ExtensionRule>,
}

/// 扩展名映射配置 (原始形态, 逗号分隔)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtRuleConfig {
    #[serde(rename = "Extensions", deserialize_with = "nullable")]
    pub extensions: String,
    #[serde(rename = "Target", deserialize_with = "nullable")]
    pub target: String,
    #[serde(rename = "SizeThreshold", deserialize_with = "nullable")]
    pub size_threshold: i64,
    #[serde(rename = "MaxSize", deserialize_with = "nullable")]
    pub max_size: i64,
    #[serde(rename = "RedirectMode", deserialize_with = "nullable")]
    pub redirect_mode: bool,
    #[serde(rename = "Domains", deserialize_with = "nullable")]
    pub domains: String,
}

/// 处理后的扩展名规则
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionRule {
    pub extensions: Vec<String>,
    pub target: String,
    pub size_threshold: i64,
    pub max_size: i64,
    pub redirect_mode: bool,
    /// 为空表示匹配所有域名
    pub domains: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompressionConfig {
    #[serde(rename = "Gzip", deserialize_with = "nullable")]
    pub gzip: CompressorConfig,
    #[serde(rename = "Brotli", deserialize_with = "nullable")]
    pub brotli: CompressorConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompressorConfig {
    #[serde(rename = "Enabled", deserialize_with = "nullable")]
    pub enabled: bool,
    #[serde(rename = "Level", deserialize_with = "nullable")]
    pub level: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    #[serde(rename = "IPBan", deserialize_with = "nullable")]
    pub ip_ban: IpBanConfig,
    /// 全局 Referer 黑名单 (恒为黑名单语义)
    #[serde(rename = "RefererBan", deserialize_with = "nullable")]
    pub referer_ban: RefererBanConfig,
    /// 除内置 Cloudflare 外的 CDN 入口。`None` 表示从未配置, 按 [`default_trusted_proxies`] 处理;
    /// `Some(空)` 表示只信 Cloudflare
    #[serde(rename = "TrustedProxies", skip_serializing_if = "Option::is_none")]
    pub trusted_proxies: Option<Vec<TrustedProxyConfig>>,
}

impl SecurityConfig {
    /// 实际生效的 CDN 入口列表
    pub fn effective_trusted_proxies(&self) -> Vec<TrustedProxyConfig> {
        self.trusted_proxies
            .clone()
            .unwrap_or_else(default_trusted_proxies)
    }
}

/// 未配置时的入口: EdgeOne 仅凭请求头, 与旧版行为一致
pub fn default_trusted_proxies() -> Vec<TrustedProxyConfig> {
    vec![TrustedProxyConfig {
        name: "EdgeOne".to_owned(),
        header: "EO-Client-IP".to_owned(),
        cidrs: Vec::new(),
    }]
}

/// 一个 CDN 入口; `cidrs` 为空时仅凭请求头 (可被直连节点的人伪造)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrustedProxyConfig {
    #[serde(rename = "Name", deserialize_with = "nullable")]
    pub name: String,
    #[serde(rename = "Header", deserialize_with = "nullable")]
    pub header: String,
    #[serde(rename = "CIDRs", deserialize_with = "nullable")]
    pub cidrs: Vec<String>,
}

/// Referer host 黑白名单; host 按后缀语义匹配, `block_empty` 控制是否拦截空 Referer
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RefererBanConfig {
    #[serde(rename = "Enabled", deserialize_with = "nullable")]
    pub enabled: bool,
    /// `blacklist` (缺省) / `whitelist`
    #[serde(rename = "Mode", deserialize_with = "nullable")]
    pub mode: String,
    #[serde(rename = "Hosts", deserialize_with = "nullable")]
    pub hosts: Vec<String>,
    #[serde(rename = "BlockEmpty", deserialize_with = "nullable")]
    pub block_empty: bool,
    /// 例外规则 (JSON 名沿用最初的"按节点覆盖"), 先命中先用
    #[serde(
        rename = "NodeOverrides",
        deserialize_with = "nullable",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub node_overrides: Vec<RefererNodeOverride>,
}

impl RefererBanConfig {
    pub fn is_whitelist(&self) -> bool {
        self.mode == REFERER_MODE_WHITELIST
    }

    /// 本节点上生效的例外规则 (保持顺序, 路径去空白)
    pub fn rules_for_node(&self, node_id: &str) -> Vec<RefererNodeOverride> {
        self.node_overrides
            .iter()
            .filter(|o| o.has_scope() && o.applies_to_node(node_id))
            .map(|o| RefererNodeOverride {
                paths: non_empty(&o.paths),
                ..o.clone()
            })
            .collect()
    }
}

/// 一条例外规则: `paths` (末尾 `*` 前缀匹配, 否则匹配该路径及其子路径) 和 / 或 `nodes` 限定范围
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RefererNodeOverride {
    #[serde(rename = "Nodes", deserialize_with = "nullable")]
    pub nodes: Vec<String>,
    #[serde(
        rename = "Paths",
        deserialize_with = "nullable",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub paths: Vec<String>,
    #[serde(rename = "Enabled", deserialize_with = "nullable")]
    pub enabled: bool,
    #[serde(rename = "Mode", deserialize_with = "nullable")]
    pub mode: String,
    #[serde(rename = "Hosts", deserialize_with = "nullable")]
    pub hosts: Vec<String>,
    #[serde(rename = "BlockEmpty", deserialize_with = "nullable")]
    pub block_empty: bool,
}

impl RefererNodeOverride {
    /// 有子路径或节点限定的条目才有效
    pub fn has_scope(&self) -> bool {
        !non_empty(&self.paths).is_empty() || !non_empty(&self.nodes).is_empty()
    }

    /// 节点限定为空或包含 `node_id`
    pub fn applies_to_node(&self, node_id: &str) -> bool {
        let nodes = non_empty(&self.nodes);
        nodes.is_empty() || (!node_id.is_empty() && nodes.iter().any(|n| n == node_id))
    }
}

fn non_empty(list: &[String]) -> Vec<String> {
    list.iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 路径级 Referer 302 分流, 规则按顺序先命中先跳; 空 Referer 不参与
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RefererRedirectConfig {
    #[serde(rename = "Enabled", deserialize_with = "nullable")]
    pub enabled: bool,
    #[serde(rename = "Rules", deserialize_with = "nullable")]
    pub rules: Vec<RefererRedirectRule>,
}

/// 命中 `hosts` 时 302 到 `target` + 剥掉路径前缀后的子路径 + 原 query
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RefererRedirectRule {
    #[serde(rename = "Hosts", deserialize_with = "nullable")]
    pub hosts: Vec<String>,
    #[serde(rename = "Target", deserialize_with = "nullable")]
    pub target: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct IpBanConfig {
    #[serde(rename = "Enabled", deserialize_with = "nullable")]
    pub enabled: bool,
    /// 窗口内 404 次数阈值
    #[serde(rename = "ErrorThreshold", deserialize_with = "nullable")]
    pub error_threshold: i64,
    #[serde(rename = "WindowMinutes", deserialize_with = "nullable")]
    pub window_minutes: i64,
    #[serde(rename = "BanDurationMinutes", deserialize_with = "nullable")]
    pub ban_duration_minutes: i64,
    #[serde(rename = "CleanupIntervalMinutes", deserialize_with = "nullable")]
    pub cleanup_interval_minutes: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    /// 缓存时长 (分钟); 路径级配 0 表示不缓存
    #[serde(deserialize_with = "nullable")]
    pub max_age: i64,
    /// 清理间隔 (分钟)
    #[serde(deserialize_with = "nullable")]
    pub cleanup_tick: i64,
    /// 容量上限 (GB)
    #[serde(deserialize_with = "nullable")]
    pub max_cache_size: i64,
}

impl CacheConfig {
    pub fn with_defaults() -> Self {
        Self {
            max_age: DEFAULT_CACHE_MAX_AGE,
            cleanup_tick: DEFAULT_CACHE_CLEANUP_TICK,
            max_cache_size: DEFAULT_CACHE_MAX_SIZE_GB,
        }
    }

    /// 显式要求不缓存 (路径级 `max_age == 0`); 调用方先判它再取时长
    pub fn is_no_cache(&self) -> bool {
        self.max_age == 0
    }

    /// 缓存多久 (分钟); 0 与非法负值都回退默认值, "要不要缓存"由 [`Self::is_no_cache`] 回答
    pub fn effective_max_age(&self) -> i64 {
        if self.max_age <= 0 {
            DEFAULT_CACHE_MAX_AGE
        } else {
            self.max_age
        }
    }

    /// 路径级: 本地缓存多久就让下游缓存多久, 0 下发 no-store
    pub fn client_cache_control(&self) -> String {
        if self.is_no_cache() {
            "no-store, no-cache, must-revalidate".to_owned()
        } else {
            self.cache_control_with_default()
        }
    }

    /// 全局级: 漏配 max_age 不应静默关掉全站缓存, 0 按默认时长
    pub fn cache_control_with_default(&self) -> String {
        format!("public, max-age={}", self.effective_max_age() * 60)
    }
}

impl PathConfig {
    /// 有序回源列表 (主源在前); 多源为空时退化为单源
    pub fn targets(&self) -> Vec<String> {
        let list: Vec<String> = non_empty(&self.default_targets);
        if !list.is_empty() {
            return list;
        }
        if self.default_target.is_empty() {
            Vec::new()
        } else {
            vec![self.default_target.clone()]
        }
    }

    /// 由 `extension_map` 重建 `ext_rules`
    pub fn process_extension_map(&mut self) {
        self.ext_rules = self
            .extension_map
            .iter()
            .map(|rule| ExtensionRule {
                extensions: split_csv(&rule.extensions),
                target: rule.target.clone(),
                size_threshold: rule.size_threshold,
                max_size: rule.max_size,
                redirect_mode: rule.redirect_mode,
                domains: split_csv(&rule.domains),
            })
            .filter(|r| !r.extensions.is_empty())
            .collect();
    }

    /// 扩展名对应的第一条规则
    pub fn ext_rule(&self, ext: &str) -> Option<&ExtensionRule> {
        self.ext_rules
            .iter()
            .find(|r| r.extensions.iter().any(|e| e == ext))
    }
}

fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}
