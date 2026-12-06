//! 启动拉取配置与心跳配置位点
//!
//! 节点不回写 D1 (中控是配置的唯一写入方), 唯一例外是远端确认为空时把本地配置播种上去。
//! "拉取失败"与"远端确实为空"必须严格区分: 前者不知道远端有什么, 上传会用兜底配置抹掉线上。

use super::client::{D1Client, D1Error};
use super::columns::{self, CONFIG_VERSION_KEY, ConfigMap, ConfigOther};
use crate::config::Config;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tracing::{info, warn};

const FETCH_ATTEMPTS: u32 = 3;

/// 启动时拉到的远端状态
pub enum RemoteConfig {
    /// 远端有配置: 通用配置 JSON 与版本号
    Found {
        data: serde_json::Value,
        version: i64,
    },
    /// 远端确认为空
    Empty,
}

pub struct ConfigSync {
    client: D1Client,
    /// 本节点已应用的配置版本 (ms), 心跳上行游标; 只进不退
    cursor: AtomicI64,
}

impl ConfigSync {
    pub fn new(client: D1Client) -> Self {
        Self {
            client,
            cursor: AtomicI64::new(0),
        }
    }

    pub fn client(&self) -> &D1Client {
        &self.client
    }

    pub fn cursor(&self) -> i64 {
        self.cursor.load(Ordering::Acquire)
    }

    pub fn advance_cursor(&self, v: i64) {
        self.cursor.fetch_max(v, Ordering::AcqRel);
    }

    /// 拉取远端配置, 瞬时故障 (502 / 超时) 重试, 间隔 0 / 1 / 4 秒
    pub async fn fetch(&self) -> Result<RemoteConfig, D1Error> {
        let mut attempt = 0;
        loop {
            match self.fetch_once().await {
                Ok((maps, others)) if maps.is_empty() && others.is_empty() => {
                    return Ok(RemoteConfig::Empty);
                }
                Ok((maps, others)) => {
                    return Ok(RemoteConfig::Found {
                        data: columns::rebuild(&maps, &others),
                        version: columns::config_version(&others),
                    });
                }
                Err(e) => {
                    attempt += 1;
                    if attempt >= FETCH_ATTEMPTS {
                        return Err(e);
                    }
                    let delay = Duration::from_secs(u64::from(attempt * attempt));
                    warn!(attempt, error = %e, ?delay, "拉取配置失败, 稍后重试");
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn fetch_once(&self) -> Result<(Vec<ConfigMap>, Vec<ConfigOther>), D1Error> {
        Ok((
            self.client.config_maps().await?,
            self.client.config_other().await?,
        ))
    }

    /// 远端为空时播种本地配置, 并写入配置版本号
    pub async fn seed(&self, cfg: &Config, now_ms: i64) -> Result<(), D1Error> {
        let value = serde_json::to_value(cfg).map_err(D1Error::Decode)?;
        let (maps, mut others) = columns::to_columns(&value, now_ms);
        if !maps.is_empty() {
            self.client.upsert_config_maps(&maps).await?;
        }
        // 版本号显式维护而不是取 MAX(updated_at): 删除路径会让 MAX 回退, 版本必须单调
        others.push(ConfigOther {
            key: CONFIG_VERSION_KEY.to_owned(),
            value: now_ms.to_string(),
            description: String::new(),
            updated_at: now_ms,
        });
        self.client.upsert_config_other(&others).await?;
        self.advance_cursor(now_ms);
        info!(
            paths = maps.len(),
            version = now_ms,
            "远端配置为空, 已播种本地配置"
        );
        Ok(())
    }
}
