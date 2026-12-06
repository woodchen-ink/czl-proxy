//! 心跳上报 (`/metrics/bulk`): 五类统计合成一个请求, 上行捎游标, 下行捎比游标新的配置与重置代际
//!
//! 字段名与中控 `legacy.ts` / `db.ts` 写死的列一致, 改名要两侧同改并重新部署中控。

use super::client::{D1Client, D1Error};
use super::columns::{ConfigMap, ConfigOther};
use crate::serde_util::{lenient_i64, nullable};
use reqwest::Method;
use serde::{Deserialize, Serialize};

/// `(path, node_id)` 累计统计; 派生值不落库, 读侧按原值重算
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathStatRow {
    #[serde(deserialize_with = "nullable")]
    pub path: String,
    #[serde(deserialize_with = "nullable")]
    pub node_id: String,
    #[serde(deserialize_with = "lenient_i64")]
    pub request_count: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub error_count: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub bytes_transferred: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub status_2xx: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub status_3xx: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub status_4xx: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub status_5xx: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub cache_hits: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub cache_misses: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub bytes_saved: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub total_latency_ns: i64,
    #[serde(deserialize_with = "lenient_i64", skip_serializing_if = "is_zero")]
    pub last_access_time: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub updated_at: i64,
}

/// 单键计数表 (`status_codes` 的 `status_code` / `latency_distribution` 的 `bucket`)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusCodeRow {
    #[serde(deserialize_with = "status_code_text")]
    pub status_code: String,
    #[serde(deserialize_with = "nullable")]
    pub node_id: String,
    #[serde(deserialize_with = "lenient_i64")]
    pub count: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LatencyRow {
    #[serde(deserialize_with = "nullable")]
    pub bucket: String,
    #[serde(deserialize_with = "nullable")]
    pub node_id: String,
    #[serde(deserialize_with = "lenient_i64")]
    pub count: i64,
    #[serde(deserialize_with = "lenient_i64")]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PathTimeseriesRow {
    pub path: String,
    pub ts_hour: i64,
    pub node_id: String,
    pub requests: i64,
    pub bytes: i64,
    pub errors: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RefererPathHits {
    #[serde(rename = "p")]
    pub path: String,
    #[serde(rename = "n")]
    pub requests: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RefererDailyRow {
    pub host: String,
    pub ts_date: i64,
    pub node_id: String,
    pub requests: i64,
    pub bytes: i64,
    pub errors: i64,
    pub updated_at: i64,
    pub blocked: i64,
    pub redirected: i64,
    pub distinct_paths: i64,
    /// 中控按此字段是否存在判断节点是否支持迁移 0009 的新列, 空也要发 `[]`
    pub top_paths: Vec<RefererPathHits>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeTimeseriesRow {
    pub node_id: String,
    pub ts_hour: i64,
    pub requests: i64,
    pub bytes: i64,
    pub origin_bytes: i64,
    pub errors: i64,
    pub cache_hits: i64,
    pub cache_misses: i64,
    pub latency_ns: i64,
    pub big_bytes: i64,
    pub big_ns: i64,
    pub big_count: i64,
    pub speed: Vec<i64>,
    pub updated_at: i64,
}

/// 上行游标: 本节点已应用到的配置版本与重置代际
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Cursors {
    pub config_version: i64,
    pub reset_seen: i64,
}

/// 一次心跳上报; 各段为空时不发该字段, 中控跳过空段
#[derive(Debug, Default, Serialize)]
pub struct BulkPayload {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub path_stats: Vec<PathStatRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub status_codes: Vec<StatusCodeRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub latency: Vec<LatencyRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub timeseries: Vec<PathTimeseriesRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub referer_daily: Vec<RefererDailyRow>,
    #[serde(skip_serializing_if = "Vec::is_empty", rename = "node_timeseries")]
    pub node_series: Vec<NodeTimeseriesRow>,
    pub cursors: Cursors,
}

/// 重置 marker; `path` 为空表示全部路径, `reset_at` (ms) 同时是代际位点
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct StatsReset {
    #[serde(deserialize_with = "lenient_i64")]
    pub id: i64,
    #[serde(deserialize_with = "nullable")]
    pub path: String,
    #[serde(deserialize_with = "lenient_i64")]
    pub reset_at: i64,
}

/// 心跳下行; 各槽位为空表示没有比游标新的内容
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PulseState {
    #[serde(deserialize_with = "lenient_i64")]
    pub config_version: i64,
    #[serde(deserialize_with = "nullable")]
    pub config_maps: Vec<ConfigMap>,
    #[serde(deserialize_with = "nullable")]
    pub config_other: Vec<ConfigOther>,
    #[serde(deserialize_with = "nullable")]
    pub resets: Vec<StatsReset>,
}

/// 启动恢复读回的本节点累计统计
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BulkMetrics {
    #[serde(deserialize_with = "nullable")]
    pub path_stats: Vec<PathStatRow>,
    #[serde(deserialize_with = "nullable")]
    pub status_codes: Vec<StatusCodeRow>,
    #[serde(deserialize_with = "nullable")]
    pub latency: Vec<LatencyRow>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(v: &i64) -> bool {
    *v == 0
}

/// `status_code` 列是 TEXT, 老数据也可能是数字
fn status_code_text<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde_json::Value;
    Ok(match Value::deserialize(d)? {
        Value::String(s) => s,
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    })
}

impl D1Client {
    /// 上报并完成一次心跳交换; 下行解析失败只损失这一轮下发, 不算上报失败
    pub async fn bulk_upload(&self, payload: &BulkPayload) -> Result<PulseState, D1Error> {
        let v = self
            .call(Method::POST, "/metrics/bulk", Some(payload))
            .await?;
        Ok(Self::field::<PulseState>(v, "state").unwrap_or_default())
    }

    /// 读回某节点自己的累计统计 (启动恢复内存计数, 绝不能读全节点合计)
    pub async fn bulk_fetch_node(&self, node_id: &str) -> Result<BulkMetrics, D1Error> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("node_id", node_id)
            .finish();
        let v = self
            .call::<()>(Method::GET, &format!("/metrics/bulk?{query}"), None)
            .await?;
        Self::field(v, "data")
    }

    /// 清理 `ts_hour < cutoff_hour` 的路径时间序列, 返回删除条数
    pub async fn prune_timeseries(&self, cutoff_hour: i64) -> Result<i64, D1Error> {
        let path = format!("/metrics/path-timeseries?cutoff_hour={cutoff_hour}");
        let v = self.call::<()>(Method::DELETE, &path, None).await?;
        Self::field(v, "deleted")
    }

    /// 清理 `ts_date < cutoff_date` 的 referer 天序列, 返回删除条数
    pub async fn prune_referer_daily(&self, cutoff_date: i64) -> Result<i64, D1Error> {
        let path = format!("/metrics/referer-daily?cutoff_date={cutoff_date}");
        let v = self.call::<()>(Method::DELETE, &path, None).await?;
        Self::field(v, "deleted")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn empty_payload_sends_only_cursors() {
        let p = BulkPayload {
            cursors: Cursors {
                config_version: 5,
                reset_seen: 7,
            },
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"cursors":{"config_version":5,"reset_seen":7}}"#
        );
    }

    #[test]
    fn pulse_state_tolerates_nulls_and_floats() {
        let s: PulseState = serde_json::from_str(
            r#"{"config_version":1.7e12,"config_maps":null,"resets":[{"id":1,"path":null,"reset_at":123}]}"#,
        )
        .unwrap();
        assert_eq!(s.config_version, 1_700_000_000_000);
        assert!(s.config_maps.is_empty());
        assert_eq!(s.resets[0].path, "");
        assert_eq!(s.resets[0].reset_at, 123);
    }

    #[test]
    fn bulk_metrics_reads_d1_rows() {
        let m: BulkMetrics = serde_json::from_str(
            r#"{"path_stats":[{"path":"/a","node_id":"n","request_count":3,"total_latency_ns":9,"last_access_time":null}],
                "status_codes":[{"status_code":200,"count":4}],"latency":[{"bucket":"lt10ms","count":2}]}"#,
        )
        .unwrap();
        assert_eq!(m.path_stats[0].request_count, 3);
        assert_eq!(m.status_codes[0].status_code, "200");
        assert_eq!(m.latency[0].count, 2);
    }
}
