//! 封禁记录持久化 `data/banned_ips.json`, 格式与 Go 版一致 (时间为 RFC 3339)
//!
//! 文件读写都是同步 IO, 调用方放在 `spawn_blocking` 里; 历史只留最近 [`HISTORY_LIMIT`] 条。

use crate::serde_util::nullable;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

const HISTORY_LIMIT: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BanRecord {
    pub ip: String,
    pub ban_time: DateTime<Utc>,
    pub ban_end_time: DateTime<Utc>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub error_count: i64,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unban_time: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unban_reason: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    #[serde(default, deserialize_with = "nullable")]
    active_bans: HashMap<String, BanRecord>,
    #[serde(default, deserialize_with = "nullable")]
    history: Vec<BanRecord>,
    #[serde(default)]
    last_update: Option<DateTime<Utc>>,
}

#[derive(Debug, thiserror::Error)]
pub enum BanStoreError {
    #[error("ban store io: {0}")]
    Io(#[from] std::io::Error),
    #[error("ban store json: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct BanStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl BanStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    fn load(&self) -> Result<Persisted, BanStoreError> {
        match std::fs::read(&self.path) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Persisted::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, mut p: Persisted) -> Result<(), BanStoreError> {
        p.last_update = Some(Utc::now());
        if p.history.len() > HISTORY_LIMIT {
            p.history.drain(..p.history.len() - HISTORY_LIMIT);
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&p)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// 读改写整个文件, 全程持锁
    fn update<T>(&self, f: impl FnOnce(&mut Persisted) -> T) -> Result<T, BanStoreError> {
        let _g = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut p = self.load()?;
        let out = f(&mut p);
        self.save(p)?;
        Ok(out)
    }

    pub fn active(&self) -> Result<HashMap<String, BanRecord>, BanStoreError> {
        let _g = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(self.load()?.active_bans)
    }

    /// 最近 `limit` 条历史 (0 = 全部), 旧在前
    pub fn history(&self, limit: usize) -> Result<Vec<BanRecord>, BanStoreError> {
        let _g = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut h = self.load()?.history;
        if limit > 0 && h.len() > limit {
            h.drain(..h.len() - limit);
        }
        Ok(h)
    }

    pub fn add(&self, record: BanRecord) -> Result<(), BanStoreError> {
        self.update(|p| {
            p.active_bans.insert(record.ip.clone(), record.clone());
            p.history.push(record);
        })
    }

    /// 解封 `ips` 中仍在活跃列表的, 同步更新历史里最近一条活跃记录
    pub fn remove(&self, ips: &[String], reason: &str) -> Result<(), BanStoreError> {
        let now = Utc::now();
        self.update(|p| {
            for ip in ips {
                let Some(mut record) = p.active_bans.remove(ip) else {
                    continue;
                };
                record.is_active = false;
                record.unban_time = Some(now);
                record.unban_reason = reason.to_owned();
                if let Some(h) = p
                    .history
                    .iter_mut()
                    .rev()
                    .find(|h| h.ip == *ip && h.is_active)
                {
                    *h = record;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn rec(ip: &str) -> BanRecord {
        let now = Utc::now();
        BanRecord {
            ip: ip.into(),
            ban_time: now,
            ban_end_time: now + Duration::minutes(5),
            reason: "r".into(),
            error_count: 3,
            is_active: true,
            unban_time: None,
            unban_reason: String::new(),
        }
    }

    #[test]
    fn add_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let s = BanStore::new(dir.path().join("banned_ips.json"));
        s.add(rec("1.2.3.4")).unwrap();
        s.add(rec("5.6.7.8")).unwrap();
        assert_eq!(s.active().unwrap().len(), 2);
        s.remove(&["1.2.3.4".into()], "手动解封").unwrap();
        assert_eq!(s.active().unwrap().len(), 1);
        let h = s.history(0).unwrap();
        assert!(!h[0].is_active && h[0].unban_reason == "手动解封");
        assert!(h[1].is_active);
    }

    #[test]
    fn reads_go_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("banned_ips.json");
        std::fs::write(
            &path,
            r#"{"active_bans":{"1.1.1.1":{"ip":"1.1.1.1","ban_time":"2026-12-01T10:00:00.123+08:00","ban_end_time":"2026-12-01T10:05:00+08:00","reason":"x","error_count":60,"is_active":true,"unban_time":"0001-01-01T00:00:00Z"}},"history":null,"last_update":"2026-12-01T10:00:00+08:00"}"#,
        )
        .unwrap();
        let s = BanStore::new(&path);
        let a = s.active().unwrap();
        assert_eq!(a["1.1.1.1"].error_count, 60);
        assert_eq!(
            a["1.1.1.1"].ban_end_time.to_rfc3339(),
            "2026-12-01T02:05:00+00:00"
        );
    }
}
