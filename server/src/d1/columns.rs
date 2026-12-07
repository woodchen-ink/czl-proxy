//! D1 配置的列式存储 (`config_maps` / `config_other`) 与通用配置 JSON 的互转
//!
//! 启动下载与心跳热应用共用 [`rebuild`]: 同一份 D1 数据从哪个入口进来都必须得到逐字节一致的配置。

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use tracing::warn;

/// `config_other` 里的配置版本号 (ms); `__` 前缀是同步层内部 key, 不进业务配置
pub const CONFIG_VERSION_KEY: &str = "__config_version";

/// 没有专属列、经 `extra_config` 持久化的 PathConfig 字段; 与中控 `admin/config.ts` 的 EXTRA_KEYS 一致
const EXTRA_CONFIG_KEYS: &[&str] = &[
    "DefaultTargets",
    "RedirectMode",
    "CFImageOpt",
    "RefererBan",
    "RefererRedirect",
    "NotFoundPage",
];

fn nullable_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

/// D1 里 enabled 可能是 0/1 也可能是布尔
fn int_or_bool<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Bool(b) => i64::from(b),
        Value::Number(n) => n.as_i64().unwrap_or(0),
        _ => 0,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigMap {
    #[serde(deserialize_with = "nullable_string")]
    pub path: String,
    #[serde(deserialize_with = "nullable_string")]
    pub default_target: String,
    #[serde(deserialize_with = "int_or_bool")]
    pub enabled: i64,
    #[serde(
        deserialize_with = "nullable_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub extension_rules: String,
    #[serde(
        deserialize_with = "nullable_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub cache_config: String,
    #[serde(
        deserialize_with = "nullable_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub extra_config: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigOther {
    #[serde(deserialize_with = "nullable_string")]
    pub key: String,
    /// JSON 文本
    #[serde(deserialize_with = "nullable_string")]
    pub value: String,
    #[serde(
        deserialize_with = "nullable_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub description: String,
    pub updated_at: i64,
}

/// 列式行 → 通用配置 JSON
pub fn rebuild(maps: &[ConfigMap], others: &[ConfigOther]) -> Value {
    let mut config = Map::new();
    if !maps.is_empty() {
        let map: Map<String, Value> = maps
            .iter()
            .map(|cm| (cm.path.clone(), Value::Object(rebuild_path(cm))))
            .collect();
        config.insert("MAP".to_owned(), Value::Object(map));
    }
    for other in others.iter().filter(|o| !o.key.starts_with("__")) {
        if let Ok(v) = serde_json::from_str::<Value>(&other.value) {
            config.insert(other.key.clone(), v);
        }
    }
    Value::Object(config)
}

fn rebuild_path(cm: &ConfigMap) -> Map<String, Value> {
    let mut pc = Map::new();
    pc.insert(
        "DefaultTarget".into(),
        Value::String(cm.default_target.clone()),
    );
    pc.insert("Enabled".into(), Value::Bool(cm.enabled == 1));
    if !cm.extension_rules.is_empty() {
        match serde_json::from_str::<Value>(&cm.extension_rules) {
            Ok(v @ Value::Array(_)) => {
                pc.insert("ExtensionMap".into(), v);
            }
            _ => warn!(path = %cm.path, "extension_rules 解析失败, 已忽略"),
        }
    }
    if !cm.cache_config.is_empty()
        && let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(&cm.cache_config)
    {
        pc.insert("CacheConfig".into(), v);
    }
    if !cm.extra_config.is_empty() {
        match serde_json::from_str::<Value>(&cm.extra_config) {
            Ok(Value::Object(extra)) => pc.extend(extra),
            _ => warn!(path = %cm.path, "extra_config 解析失败, 已忽略"),
        }
    }
    pc
}

/// 通用配置 JSON → 列式行 (只用于远端为空时播种)
pub fn to_columns(config: &Value, now_ms: i64) -> (Vec<ConfigMap>, Vec<ConfigOther>) {
    let Some(obj) = config.as_object() else {
        return (Vec::new(), Vec::new());
    };
    let maps = obj
        .get("MAP")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(path, v)| v.as_object().map(|pc| path_to_row(path, pc, now_ms)))
                .collect()
        })
        .unwrap_or_default();
    let others = obj
        .iter()
        .filter(|(k, _)| k.as_str() != "MAP")
        .filter_map(|(k, v)| {
            Some(ConfigOther {
                key: k.clone(),
                value: serde_json::to_string(v).ok()?,
                description: String::new(),
                updated_at: now_ms,
            })
        })
        .collect();
    (maps, others)
}

fn path_to_row(path: &str, pc: &Map<String, Value>, now_ms: i64) -> ConfigMap {
    let json_of = |key: &str| {
        pc.get(key)
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_default()
    };
    // 缺 Enabled 时默认启用
    let enabled = pc.get("Enabled").and_then(Value::as_bool).unwrap_or(true);
    let extra: Map<String, Value> = EXTRA_CONFIG_KEYS
        .iter()
        .filter_map(|k| {
            pc.get(*k)
                .filter(|v| !is_zero(v))
                .map(|v| ((*k).to_owned(), v.clone()))
        })
        .collect();
    ConfigMap {
        path: path.to_owned(),
        default_target: pc
            .get("DefaultTarget")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        enabled: i64::from(enabled),
        extension_rules: json_of("ExtensionMap"),
        cache_config: json_of("CacheConfig"),
        // 只写非零值, 让单源 / 无这些字段的配置保持 extra_config 为空
        extra_config: if extra.is_empty() {
            String::new()
        } else {
            Value::Object(extra).to_string()
        },
        created_at: now_ms,
        updated_at: now_ms,
    }
}

fn is_zero(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Number(_) => false,
    }
}

/// 从 config_other 行解析配置版本号, 缺失或损坏为 0
pub fn config_version(others: &[ConfigOther]) -> i64 {
    others
        .iter()
        .find(|o| o.key == CONFIG_VERSION_KEY)
        .and_then(|o| serde_json::from_str::<i64>(&o.value).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rebuild_merges_columns_and_skips_internal_keys() {
        let maps: Vec<ConfigMap> = serde_json::from_value(json!([{
            "path": "/a", "default_target": "https://a", "enabled": 1,
            "extension_rules": "[{\"Extensions\":\"jpg\",\"Target\":\"https://img\"}]",
            "cache_config": null,
            "extra_config": "{\"DefaultTargets\":[\"https://a\",\"https://b\"],\"CFImageOpt\":true}",
            "created_at": 1, "updated_at": 2
        }]))
        .unwrap();
        let others = vec![
            ConfigOther {
                key: "Cache".into(),
                value: "{\"max_age\":60}".into(),
                ..Default::default()
            },
            ConfigOther {
                key: CONFIG_VERSION_KEY.into(),
                value: "123".into(),
                ..Default::default()
            },
        ];
        let v = rebuild(&maps, &others);
        assert_eq!(v["MAP"]["/a"]["Enabled"], json!(true));
        assert_eq!(v["MAP"]["/a"]["CFImageOpt"], json!(true));
        assert_eq!(
            v["MAP"]["/a"]["ExtensionMap"][0]["Target"],
            json!("https://img")
        );
        assert_eq!(v["Cache"]["max_age"], json!(60));
        assert!(v.get(CONFIG_VERSION_KEY).is_none());
        assert_eq!(config_version(&others), 123);
    }

    #[test]
    fn to_columns_writes_only_nonzero_extra() {
        let cfg = json!({
            "MAP": {
                "/single": {"DefaultTarget": "https://s", "DefaultTargets": [], "CFImageOpt": false},
                "/multi": {"DefaultTarget": "https://a", "DefaultTargets": ["https://a", "https://b"], "Enabled": false}
            },
            "Cache": {"max_age": 30}
        });
        let (maps, others) = to_columns(&cfg, 7);
        let single = maps.iter().find(|m| m.path == "/single").unwrap();
        assert!(single.extra_config.is_empty());
        assert_eq!(single.enabled, 1);
        let multi = maps.iter().find(|m| m.path == "/multi").unwrap();
        assert_eq!(multi.enabled, 0);
        assert!(multi.extra_config.contains("https://b"));
        assert_eq!(others.len(), 1);

        // 往返: 列式 → 通用 JSON 后字段不丢
        let back = rebuild(&maps, &others);
        assert_eq!(
            back["MAP"]["/multi"]["DefaultTargets"][1],
            json!("https://b")
        );
    }
}
