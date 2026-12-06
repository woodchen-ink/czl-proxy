//! 404 频次封禁 (节点本地状态, 持久化到 `data/banned_ips.json`)
//!
//! 参数每次从当前配置读取, 改配置即时生效; 未启用时中间件不调用本模块。

use super::ban_store::{BanRecord, BanStore};
use crate::config::IpBanConfig;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use tracing::{info, warn};

pub const BAN_FILE: &str = "data/banned_ips.json";
const BAN_REASON: &str = "404错误次数超过阈值";

/// 生效参数: 配置里的非正值回退默认
#[derive(Debug, Clone, Copy)]
pub struct BanParams {
    pub threshold: i64,
    pub window: chrono::Duration,
    pub duration: chrono::Duration,
}

impl BanParams {
    pub fn from_config(c: &IpBanConfig) -> Self {
        let pos = |v: i64, d: i64| if v > 0 { v } else { d };
        Self {
            threshold: pos(c.error_threshold, 10),
            window: chrono::Duration::minutes(pos(c.window_minutes, 5)),
            duration: chrono::Duration::minutes(pos(c.ban_duration_minutes, 5)),
        }
    }
}

/// 清理间隔 (分钟), 非正值回退 1
pub fn cleanup_interval_minutes(c: &IpBanConfig) -> u64 {
    u64::try_from(c.cleanup_interval_minutes)
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(1)
}

struct ErrorRecord {
    count: i64,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
}

pub struct BanManager {
    banned: RwLock<HashMap<IpAddr, DateTime<Utc>>>,
    errors: Mutex<HashMap<IpAddr, ErrorRecord>>,
    store: Arc<BanStore>,
}

impl BanManager {
    /// 加载持久化的活跃封禁, 已过期的顺手标记解封
    pub fn load(path: &str) -> Self {
        let store = Arc::new(BanStore::new(path));
        let now = Utc::now();
        let mut banned = HashMap::new();
        let mut expired = Vec::new();
        match store.active() {
            Ok(active) => {
                for (ip, r) in active {
                    match ip.parse::<IpAddr>() {
                        Ok(addr) if r.ban_end_time > now => {
                            banned.insert(addr, r.ban_end_time);
                        }
                        _ => expired.push(ip),
                    }
                }
            }
            Err(e) => warn!(error = %e, "加载封禁数据失败"),
        }
        if !expired.is_empty()
            && let Err(e) = store.remove(&expired, "自动解封（启动时检测到已过期）")
        {
            warn!(error = %e, "标记过期封禁失败");
        }
        info!(
            active = banned.len(),
            expired = expired.len(),
            "封禁数据已加载"
        );
        Self {
            banned: RwLock::new(banned),
            errors: Mutex::new(HashMap::new()),
            store,
        }
    }

    /// 仍在封禁中则返回解封时刻
    pub fn ban_end(&self, ip: IpAddr) -> Option<DateTime<Utc>> {
        let end = *self
            .banned
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&ip)?;
        (end > Utc::now()).then_some(end)
    }

    /// 记一次 404; 窗口内达到阈值即封禁 (计数清零避免重复封禁)
    pub fn record_error(&self, ip: IpAddr, params: BanParams) {
        let now = Utc::now();
        let ban_count = {
            let mut errors = self.errors.lock().unwrap_or_else(PoisonError::into_inner);
            let r = errors.entry(ip).or_insert(ErrorRecord {
                count: 0,
                first: now,
                last: now,
            });
            if r.first < now - params.window {
                r.count = 0;
                r.first = now;
            }
            r.count += 1;
            r.last = now;
            if r.count >= params.threshold {
                let c = r.count;
                r.count = 0;
                r.first = now;
                Some(c)
            } else {
                None
            }
        };
        if let Some(count) = ban_count {
            self.ban(ip, now, count, params.duration);
        }
    }

    fn ban(&self, ip: IpAddr, now: DateTime<Utc>, count: i64, duration: chrono::Duration) {
        let end = now + duration;
        self.banned
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(ip, end);
        warn!(%ip, until = %end, count, "IP 已被封禁");
        let record = BanRecord {
            ip: ip.to_string(),
            ban_time: now,
            ban_end_time: end,
            reason: BAN_REASON.to_owned(),
            error_count: count,
            is_active: true,
            unban_time: None,
            unban_reason: String::new(),
        };
        self.persist(move |s| s.add(record));
    }

    /// 手动解封; 不在封禁中返回 false
    pub fn unban(&self, ip: IpAddr) -> bool {
        let removed = self
            .banned
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ip)
            .is_some();
        if removed {
            info!(%ip, "手动解封");
            let ips = vec![ip.to_string()];
            self.persist(move |s| s.remove(&ips, "手动解封"));
        }
        removed
    }

    /// 当前封禁列表 (IP → 解封时刻)
    pub fn banned(&self) -> Vec<(IpAddr, DateTime<Utc>)> {
        let now = Utc::now();
        self.banned
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, end)| **end > now)
            .map(|(ip, end)| (*ip, *end))
            .collect()
    }

    /// (封禁中 IP 数, 404 计数中 IP 数)
    pub fn counts(&self) -> (usize, usize) {
        let banned = self.banned().len();
        let errors = self
            .errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        (banned, errors)
    }

    pub fn store(&self) -> Arc<BanStore> {
        Arc::clone(&self.store)
    }

    /// 清理窗口外的计数与过期封禁
    pub fn cleanup(&self, params: BanParams) {
        let now = Utc::now();
        self.errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, r| r.last >= now - params.window);
        let mut expired = Vec::new();
        self.banned
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|ip, end| {
                let keep = *end > now;
                if !keep {
                    expired.push(ip.to_string());
                }
                keep
            });
        if !expired.is_empty() {
            info!(count = expired.len(), "过期封禁已自动解封");
            self.persist(move |s| s.remove(&expired, "自动解封（封禁时间已过期）"));
        }
    }

    /// 文件写入放到阻塞线程, 不卡请求
    fn persist<F>(&self, f: F)
    where
        F: FnOnce(&BanStore) -> Result<(), super::ban_store::BanStoreError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            if let Err(e) = f(&store) {
                warn!(error = %e, "保存封禁记录失败");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(threshold: i64) -> BanParams {
        BanParams {
            threshold,
            window: chrono::Duration::minutes(1),
            duration: chrono::Duration::minutes(5),
        }
    }

    #[tokio::test]
    async fn bans_at_threshold_and_unbans() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.json");
        let m = BanManager::load(path.to_str().unwrap());
        let ip: IpAddr = "1.2.3.4".parse().unwrap();
        m.record_error(ip, params(3));
        m.record_error(ip, params(3));
        assert!(m.ban_end(ip).is_none());
        m.record_error(ip, params(3));
        assert!(m.ban_end(ip).is_some());
        assert!(m.unban(ip));
        assert!(m.ban_end(ip).is_none());
        assert!(!m.unban(ip));
    }

    #[test]
    fn params_fallback() {
        let p = BanParams::from_config(&IpBanConfig::default());
        assert_eq!(p.threshold, 10);
        assert_eq!(p.window, chrono::Duration::minutes(5));
    }
}
