//! 本地磁盘缓存 (代理 `data/cache` 与 mirror `data/mirror_cache` 各一份)

mod index;
mod key;
mod manager;
mod writer;

pub use index::INDEX_FILE;
pub use key::CacheKey;
pub use manager::{CacheItem, CacheManager, CacheStats};
pub use writer::tee;

use crate::config::Config;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::warn;

/// 上游声明的 Content-Length
pub fn content_length(h: &axum::http::HeaderMap) -> Option<u64> {
    h.get(axum::http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub const PROXY_CACHE_DIR: &str = "data/cache";
pub const MIRROR_CACHE_DIR: &str = "data/mirror_cache";
/// 运行中条目有增删时保存索引的间隔
const INDEX_SAVE_INTERVAL: Duration = Duration::from_secs(600);

pub struct Caches {
    pub proxy: Arc<CacheManager>,
    pub mirror: Arc<CacheManager>,
}

impl Caches {
    pub fn open(cfg: &Config) -> std::io::Result<Self> {
        Self::open_in(PROXY_CACHE_DIR, MIRROR_CACHE_DIR, cfg)
    }

    pub fn open_in(proxy_dir: &str, mirror_dir: &str, cfg: &Config) -> std::io::Result<Self> {
        Ok(Self {
            proxy: Arc::new(CacheManager::new(proxy_dir, &cfg.cache)?),
            mirror: Arc::new(CacheManager::new(mirror_dir, &cfg.mirror_cache)?),
        })
    }

    /// 缓存参数随配置下发
    pub fn apply_config(&self, cfg: &Config) {
        if !self.proxy.apply_config(&cfg.cache) {
            warn!("proxy 缓存配置含非正值, 保留现值");
        }
        if !self.mirror.apply_config(&cfg.mirror_cache) {
            warn!("mirror 缓存配置含非正值, 保留现值");
        }
    }

    pub fn by_type(&self, kind: &str) -> Option<&Arc<CacheManager>> {
        match kind {
            "proxy" => Some(&self.proxy),
            "mirror" => Some(&self.mirror),
            _ => None,
        }
    }

    /// 后台恢复索引、定时清理、定时保存索引
    pub fn start(&self) {
        let started = SystemTime::now();
        for cm in [&self.proxy, &self.mirror] {
            let c = Arc::clone(cm);
            tokio::task::spawn_blocking(move || c.restore(started));
            let c = Arc::clone(cm);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(c.cleanup_interval_secs())).await;
                    let c2 = Arc::clone(&c);
                    let _ = tokio::task::spawn_blocking(move || c2.cleanup()).await;
                }
            });
            let c = Arc::clone(cm);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(INDEX_SAVE_INTERVAL).await;
                    if c.index_dirty() {
                        save(&c).await;
                    }
                }
            });
        }
    }

    /// 停服时保存两份索引
    pub async fn save_all(&self) {
        tokio::join!(save(&self.proxy), save(&self.mirror));
    }
}

async fn save(cm: &Arc<CacheManager>) {
    let c = Arc::clone(cm);
    match tokio::task::spawn_blocking(move || c.save_index()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => warn!(dir = %cm.dir().display(), error = %e, "保存缓存索引失败"),
        Err(e) => warn!(error = %e, "保存缓存索引任务异常"),
    }
}
