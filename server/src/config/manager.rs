//! 配置持有者: 当前配置放在 watch 通道里, 读取是一次 Arc 克隆, 订阅方 (路由匹配 / 缓存参数) 随配置热更新
//!
//! 节点配置只读: 由中控写 D1, 节点启动拉取、心跳热应用, 本地只写快照 `data/config.json` 作兜底。

use super::normalize::{blank_config, prepare};
use super::types::Config;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read config file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("write config file {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parse config: {0}")]
    Parse(#[from] serde_json::Error),
}

pub struct ConfigManager {
    tx: watch::Sender<Arc<Config>>,
    snapshot_path: PathBuf,
    /// 串行化快照写入 (tmp + rename)
    snapshot_lock: Mutex<()>,
}

impl ConfigManager {
    /// 用 D1 拉到的通用配置构建
    pub fn from_value(
        snapshot_path: impl Into<PathBuf>,
        data: serde_json::Value,
    ) -> Result<Self, ConfigError> {
        let mut cfg: Config = serde_json::from_value(data)?;
        prepare(&mut cfg);
        info!(paths = cfg.map.len(), "从 D1 加载配置");
        Ok(Self::new(snapshot_path.into(), cfg))
    }

    /// 从本地快照构建; 文件不存在时写入空白默认配置 (仅本地模式首次运行)
    pub fn from_file(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        let mut cfg = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Config>(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = blank_config();
                write_atomic(&path, &serde_json::to_vec_pretty(&cfg)?)?;
                info!("本地配置文件不存在, 已生成空白默认配置, 请在中控添加路径");
                cfg
            }
            Err(source) => return Err(ConfigError::Read { path, source }),
        };
        prepare(&mut cfg);
        info!(paths = cfg.map.len(), "从本地文件加载配置");
        Ok(Self::new(path, cfg))
    }

    fn new(snapshot_path: PathBuf, cfg: Config) -> Self {
        let (tx, _) = watch::channel(Arc::new(cfg));
        Self {
            tx,
            snapshot_path,
            snapshot_lock: Mutex::new(()),
        }
    }

    /// 当前配置
    pub fn current(&self) -> Arc<Config> {
        self.tx.borrow().clone()
    }

    /// 订阅配置变更
    pub fn subscribe(&self) -> watch::Receiver<Arc<Config>> {
        self.tx.subscribe()
    }

    /// 热应用心跳带回的远端配置, 成功后写快照
    pub fn apply_remote(&self, data: serde_json::Value) -> Result<(), ConfigError> {
        let mut cfg: Config = serde_json::from_value(data)?;
        prepare(&mut cfg);
        let paths = cfg.map.len();
        self.tx.send_replace(Arc::new(cfg));
        self.save_snapshot();
        info!(paths, "已热应用远端配置");
        Ok(())
    }

    /// 把当前配置原子写入兜底快照; 失败只记日志, 快照是可用性增强不是主链路
    pub fn save_snapshot(&self) {
        let cfg = self.current();
        let bytes = match serde_json::to_vec_pretty(cfg.as_ref()) {
            Ok(b) => b,
            Err(e) => {
                warn!(error = %e, "序列化配置快照失败");
                return;
            }
        };
        // 锁只保护文件写入顺序, 中毒 (另一次写入 panic) 不影响本次写入的正确性
        let _guard = self
            .snapshot_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(e) = write_atomic(&self.snapshot_path, &bytes) {
            warn!(error = %e, "写入配置快照失败");
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    let write_err = |source| ConfigError::Write {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(write_err)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".snapshot.tmp");
    std::fs::write(&tmp, bytes).map_err(write_err)?;
    std::fs::rename(&tmp, path).map_err(write_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::types::MIRROR_PATH_KEY;
    use serde_json::json;

    #[test]
    fn snapshot_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data/config.json");
        let data = json!({
            "MAP": {"/a": {"DefaultTargets": ["https://a", "https://b"], "RefererBan": {"Enabled": true, "Hosts": null}}},
            "Security": {"TrustedProxies": []},
        });
        let cm = ConfigManager::from_value(&path, data).unwrap();
        cm.save_snapshot();

        let back = ConfigManager::from_file(&path).unwrap().current();
        let a = &back.map["/a"];
        assert_eq!(a.targets(), vec!["https://a", "https://b"]);
        assert_eq!(a.referer_ban.as_ref().unwrap().mode, "blacklist");
        assert!(back.map.contains_key(MIRROR_PATH_KEY));
        assert_eq!(
            back.security.trusted_proxies.as_deref().map(<[_]>::len),
            Some(0)
        );
    }

    #[test]
    fn missing_file_creates_blank() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cm = ConfigManager::from_file(&path).unwrap();
        assert!(path.exists());
        // 只有自动补上的 /mirror
        assert_eq!(cm.current().map.len(), 1);
    }

    #[test]
    fn apply_remote_notifies_subscribers() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::from_value(dir.path().join("c.json"), json!({})).unwrap();
        let mut rx = cm.subscribe();
        cm.apply_remote(json!({"MAP": {"/x": {"DefaultTarget": "https://x"}}}))
            .unwrap();
        assert!(rx.has_changed().unwrap());
        assert!(rx.borrow_and_update().map.contains_key("/x"));
    }
}
