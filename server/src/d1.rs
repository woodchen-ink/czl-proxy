//! 与中控 D1 的同步 (REST 旧协议): 客户端、配置列式转换、启动配置拉取、schema 迁移

mod bulk;
mod client;
mod columns;
mod config_sync;
pub mod migrations;

pub use bulk::{
    BulkMetrics, BulkPayload, Cursors, LatencyRow, NodeTimeseriesRow, PathStatRow,
    PathTimeseriesRow, PulseState, RefererDailyRow, RefererPathHits, StatsReset, StatusCodeRow,
};
pub use client::{D1Client, D1Error, SqlStatement};
pub use columns::{ConfigMap, ConfigOther, rebuild as rebuild_config};
pub use config_sync::{ConfigSync, RemoteConfig};

/// 节点连中控的启动必需项; 两个变量都给了才启用 D1
#[derive(Clone)]
pub struct D1Env {
    pub url: String,
    pub token: String,
}

impl D1Env {
    pub fn from_env() -> Option<Self> {
        let get = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
        Some(Self {
            url: get("D1_SYNC_URL")?,
            token: get("D1_SYNC_TOKEN")?,
        })
    }
}
