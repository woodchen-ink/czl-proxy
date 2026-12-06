//! WS 消息 (以 `cloudflare-worker/src/hub/protocol.ts` 为准, 两边字段名必须一致)

use crate::cache::CacheStats;
use crate::metrics::LiveStats;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// 中控下行 (`welcome` / `cmd` / `rpc` 共用一个形状)
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Inbound {
    pub t: String,
    pub latest_seq: i64,
    pub seq: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub payload: Value,
    pub id: String,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct Hello<'a> {
    pub t: &'static str,
    pub node_id: &'a str,
    pub version: &'a str,
    pub cursor: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ipv4: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ipv6: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hostname: String,
}

#[derive(Debug, Serialize)]
pub struct Ack {
    pub t: &'static str,
    pub seq: i64,
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub result: Value,
}

#[derive(Debug, Serialize)]
pub struct RpcResult {
    pub t: &'static str,
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub data: Value,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct SnapshotMsg {
    pub t: &'static str,
    pub data: Snapshot,
}

/// 实时快照: 本节点统计原值 + 两个缓存的统计 + 已应用的配置版本
#[derive(Debug, Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    pub live: LiveStats,
    pub at: i64,
    pub cache: BTreeMap<&'static str, CacheStats>,
    pub config_version: i64,
}
