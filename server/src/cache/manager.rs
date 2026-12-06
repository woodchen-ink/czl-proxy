//! 缓存管理: key → 条目, 同内容按 sha256 共用一个磁盘文件 (`<dir>/<hash>`), 访问即续期 (滑动过期)
//!
//! 规模计数增量维护, 统计 O(1): 逻辑口径 (`total_*`, 按 key) 与去重口径 (`disk_*`, 按物理文件);
//! 增删条目必须经 [`CacheManager::store_item`] / [`CacheManager::drop_entry`] 成对记账。

use super::key::{CacheKey, fallback_order, format_compatible};
use crate::config::{
    CacheConfig, DEFAULT_CACHE_CLEANUP_TICK, DEFAULT_CACHE_MAX_AGE, DEFAULT_CACHE_MAX_SIZE_GB,
};
use dashmap::DashMap;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use tokio::sync::watch;
use tracing::{info, warn};

const GB: i64 = 1024 * 1024 * 1024;

pub fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug)]
pub struct CacheItem {
    /// sha256 十六进制, 也是文件名
    pub hash: String,
    pub content_type: String,
    pub content_encoding: String,
    pub size: i64,
    pub created_at: i64,
    last_access: AtomicI64,
    access_count: AtomicI64,
}

impl CacheItem {
    pub fn new(hash: String, content_type: String, content_encoding: String, size: i64) -> Self {
        let now = now_secs();
        Self::restore(hash, content_type, content_encoding, size, now, now, 1)
    }

    pub fn restore(
        hash: String,
        content_type: String,
        content_encoding: String,
        size: i64,
        last_access: i64,
        created_at: i64,
        access_count: i64,
    ) -> Self {
        Self {
            hash,
            content_type,
            content_encoding,
            size,
            created_at,
            last_access: AtomicI64::new(last_access),
            access_count: AtomicI64::new(access_count),
        }
    }

    pub fn last_access(&self) -> i64 {
        self.last_access.load(Relaxed)
    }

    pub fn access_count(&self) -> i64 {
        self.access_count.load(Relaxed)
    }

    fn touch(&self) {
        self.last_access.store(now_secs(), Relaxed);
        self.access_count.fetch_add(1, Relaxed);
    }
}

/// 字段名与 Go 版快照一致
#[derive(Debug, Clone, Default, Serialize)]
pub struct CacheStats {
    pub total_items: i64,
    pub total_size: i64,
    pub disk_file_count: i64,
    pub disk_size: i64,
    pub hit_count: i64,
    pub miss_count: i64,
    pub hit_rate: f64,
    pub bytes_saved: i64,
    pub enabled: bool,
    pub format_fallback_hit: i64,
    pub image_cache_hit: i64,
    pub regular_cache_hit: i64,
}

#[derive(Default)]
struct Counters {
    hit: AtomicI64,
    miss: AtomicI64,
    bytes_saved: AtomicI64,
    fallback_hit: AtomicI64,
    image_hit: AtomicI64,
    regular_hit: AtomicI64,
    total_items: AtomicI64,
    total_size: AtomicI64,
    disk_files: AtomicI64,
    disk_size: AtomicI64,
}

pub struct CacheManager {
    pub(super) dir: PathBuf,
    pub(super) items: DashMap<CacheKey, Arc<CacheItem>>,
    pub(super) hashes: DashMap<String, Arc<CacheItem>>,
    pub(super) max_age: AtomicI64,
    max_size: AtomicI64,
    cleanup_tick: AtomicI64,
    enabled: AtomicBool,
    c: Counters,
    /// 条目增删计数与上次保存索引时的值, 相等说明索引不用重写
    pub(super) index_changes: AtomicI64,
    pub(super) index_saved: AtomicI64,
    pub(super) index_lock: std::sync::Mutex<()>,
    pub(super) restored: watch::Sender<bool>,
    temp_seq: AtomicU64,
}

impl CacheManager {
    pub fn new(dir: impl Into<PathBuf>, cfg: &CacheConfig) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        let cm = Self {
            dir,
            items: DashMap::new(),
            hashes: DashMap::new(),
            max_age: AtomicI64::new(DEFAULT_CACHE_MAX_AGE * 60),
            max_size: AtomicI64::new(DEFAULT_CACHE_MAX_SIZE_GB * GB),
            cleanup_tick: AtomicI64::new(DEFAULT_CACHE_CLEANUP_TICK * 60),
            enabled: AtomicBool::new(true),
            c: Counters::default(),
            index_changes: AtomicI64::new(0),
            index_saved: AtomicI64::new(0),
            index_lock: std::sync::Mutex::new(()),
            restored: watch::Sender::new(false),
            temp_seq: AtomicU64::new(0),
        };
        cm.apply_config(cfg);
        Ok(cm)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 三项都为正才生效, 否则保留现值
    pub fn apply_config(&self, cfg: &CacheConfig) -> bool {
        if cfg.max_age <= 0 || cfg.cleanup_tick <= 0 || cfg.max_cache_size <= 0 {
            return false;
        }
        self.max_age.store(cfg.max_age * 60, Relaxed);
        self.cleanup_tick.store(cfg.cleanup_tick * 60, Relaxed);
        self.max_size
            .store(cfg.max_cache_size.saturating_mul(GB), Relaxed);
        true
    }

    pub fn cleanup_interval_secs(&self) -> u64 {
        u64::try_from(self.cleanup_tick.load(Relaxed))
            .unwrap_or(300)
            .max(1)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Relaxed);
    }

    pub fn path_of(&self, hash: &str) -> PathBuf {
        self.dir.join(hash)
    }

    pub(super) fn temp_path(&self) -> PathBuf {
        let n = self.temp_seq.fetch_add(1, Relaxed);
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        self.dir
            .join(format!("temp-{}-{nanos}-{n}", std::process::id()))
    }

    /// 等启动恢复结束 (清缓存 / 保存索引前必须等)
    pub async fn wait_restored(&self) {
        let mut rx = self.restored.subscribe();
        // 发送端与 self 同生命周期, 不会提前关闭
        let _ = rx.wait_for(|done| *done).await;
    }

    pub fn is_restored(&self) -> bool {
        *self.restored.borrow()
    }

    fn expired(&self, item: &CacheItem, now: i64) -> bool {
        now - item.last_access() > self.max_age.load(Relaxed)
    }

    /// 查缓存; `image_fallback` 为真 (路径开 CFImageOpt 且是图片) 时精确未命中再按格式回退
    pub fn get(&self, key: &CacheKey, image_fallback: bool) -> Option<Arc<CacheItem>> {
        if !self.is_enabled() {
            return None;
        }
        if !image_fallback {
            return self.get_regular(key);
        }
        if let Some(item) = self.get_regular(key) {
            self.c.image_hit.fetch_add(1, Relaxed);
            return Some(item);
        }
        for format in fallback_order(&key.accept) {
            let alt = key.with_accept(format);
            if let Some(item) = self.get_regular(&alt)
                && format_compatible(&key.accept, format, &item.content_type)
            {
                self.c.fallback_hit.fetch_add(1, Relaxed);
                return Some(item);
            }
        }
        None
    }

    fn get_regular(&self, key: &CacheKey) -> Option<Arc<CacheItem>> {
        let Some(item) = self.items.get(key).map(|e| Arc::clone(e.value())) else {
            self.c.miss.fetch_add(1, Relaxed);
            return None;
        };
        let path = self.path_of(&item.hash);
        let gone = !path.exists();
        if gone || self.expired(&item, now_secs()) {
            self.drop_entry(key, &item);
            if !gone {
                let _ = std::fs::remove_file(&path);
            }
            self.c.miss.fetch_add(1, Relaxed);
            return None;
        }
        item.touch();
        self.c.hit.fetch_add(1, Relaxed);
        self.c.regular_hit.fetch_add(1, Relaxed);
        self.c.bytes_saved.fetch_add(item.size, Relaxed);
        Some(item)
    }

    /// 删除一个 key 及其文件 (命中后发现文件已不在时用)
    pub fn invalidate(&self, key: &CacheKey) {
        if let Some((_, item)) = self.items.remove(key) {
            self.sub_item(item.size);
            self.drop_file(&item);
            let _ = std::fs::remove_file(self.path_of(&item.hash));
        }
    }

    /// 写入 key; 覆盖同一 key 时先扣旧项 (幂等)
    pub(super) fn store_item(&self, key: CacheKey, item: Arc<CacheItem>) {
        let size = item.size;
        if let Some(old) = self.items.insert(key, item) {
            self.sub_item(old.size);
        }
        self.add_item(size);
    }

    /// 登记物理文件; 已有同 hash 的返回已有那份
    pub(super) fn register_file(&self, item: Arc<CacheItem>) -> Arc<CacheItem> {
        let entry = self.hashes.entry(item.hash.clone()).or_insert_with(|| {
            self.c.disk_files.fetch_add(1, Relaxed);
            self.c.disk_size.fetch_add(item.size, Relaxed);
            Arc::clone(&item)
        });
        Arc::clone(entry.value())
    }

    /// 删掉 key (仍指向 `item` 时) 与其物理文件登记 (仍是 `item` 时); 不删磁盘文件
    pub(super) fn drop_entry(&self, key: &CacheKey, item: &Arc<CacheItem>) {
        if self
            .items
            .remove_if(key, |_, v| Arc::ptr_eq(v, item))
            .is_some()
        {
            self.sub_item(item.size);
        }
        self.drop_file(item);
    }

    fn drop_file(&self, item: &Arc<CacheItem>) {
        if self
            .hashes
            .remove_if(&item.hash, |_, v| Arc::ptr_eq(v, item))
            .is_some()
        {
            self.c.disk_files.fetch_sub(1, Relaxed);
            self.c.disk_size.fetch_sub(item.size, Relaxed);
        }
    }

    pub(super) fn add_item(&self, size: i64) {
        self.index_changes.fetch_add(1, Relaxed);
        self.c.total_items.fetch_add(1, Relaxed);
        self.c.total_size.fetch_add(size, Relaxed);
    }

    fn sub_item(&self, size: i64) {
        self.index_changes.fetch_add(1, Relaxed);
        self.c.total_items.fetch_sub(1, Relaxed);
        self.c.total_size.fetch_sub(size, Relaxed);
    }

    /// 已登记且文件仍在的同内容条目; 文件已丢的顺手清掉登记
    fn lookup_hash(&self, hash: &str) -> Option<Arc<CacheItem>> {
        let item = self.hashes.get(hash).map(|e| Arc::clone(e.value()))?;
        if self.path_of(hash).exists() {
            return Some(item);
        }
        self.drop_file(&item);
        None
    }

    /// 写完的临时文件落成缓存 (同步 IO, 在阻塞线程调用)
    pub(super) fn commit(
        &self,
        key: CacheKey,
        temp: &Path,
        hash: String,
        content_type: String,
        content_encoding: String,
        size: i64,
    ) {
        if !self.is_enabled() {
            let _ = std::fs::remove_file(temp);
            return;
        }
        if let Some(existing) = self.lookup_hash(&hash) {
            let _ = std::fs::remove_file(temp);
            self.store_item(key, existing);
            return;
        }
        if let Err(e) = std::fs::rename(temp, self.path_of(&hash)) {
            warn!(error = %e, "缓存文件改名失败");
            let _ = std::fs::remove_file(temp);
            return;
        }
        let item = self.register_file(Arc::new(CacheItem::new(
            hash,
            content_type,
            content_encoding,
            size,
        )));
        self.store_item(key, item);
    }

    /// 清掉过期项; 剩余总量仍超上限时按最后访问时间从旧到新淘汰 (单趟遍历)
    pub fn cleanup(&self) {
        let now = now_secs();
        let max_size = self.max_size.load(Relaxed);
        let mut total = 0i64;
        let mut doomed = Vec::new();
        let mut survivors = Vec::new();
        for e in &self.items {
            let item = Arc::clone(e.value());
            if self.expired(&item, now) {
                doomed.push((e.key().clone(), item));
            } else {
                total += item.size;
                survivors.push((e.key().clone(), item));
            }
        }
        if total > max_size {
            survivors.sort_by_key(|(_, i)| i.last_access());
            for s in survivors {
                if total <= max_size {
                    break;
                }
                total -= s.1.size;
                doomed.push(s);
            }
        }
        if doomed.is_empty() {
            return;
        }
        let n = doomed.len();
        for (key, item) in doomed {
            let _ = std::fs::remove_file(self.path_of(&item.hash));
            self.drop_entry(&key, &item);
        }
        info!(dir = %self.dir.display(), count = n, "清理过期 / 超量缓存");
    }

    /// 删除匹配的 key 与其文件, 返回删除的 key 数 (调用前先 [`Self::wait_restored`])
    pub fn clear_matching(&self, matches: impl Fn(&str) -> bool) -> usize {
        let victims: Vec<(CacheKey, Arc<CacheItem>)> = self
            .items
            .iter()
            .filter(|e| matches(&e.key().url))
            .map(|e| (e.key().clone(), Arc::clone(e.value())))
            .collect();
        for (key, item) in &victims {
            self.drop_entry(key, item);
            let _ = std::fs::remove_file(self.path_of(&item.hash));
        }
        victims.len()
    }

    /// 前缀匹配 (前缀去尾 `/`)
    pub fn clear_by_prefix(&self, prefix: &str) -> usize {
        let p = prefix.trim_end_matches('/');
        let n = self.clear_matching(|u| u.starts_with(p));
        info!(dir = %self.dir.display(), prefix = p, count = n, "按前缀清缓存");
        n
    }

    /// 精确匹配一组 URL (两边去尾 `/`)
    pub fn clear_by_urls(&self, urls: &[String]) -> usize {
        let set: std::collections::HashSet<&str> =
            urls.iter().map(|u| u.trim_end_matches('/')).collect();
        if set.is_empty() {
            return 0;
        }
        self.clear_matching(|u| set.contains(u.trim_end_matches('/')))
    }

    /// 单个 URL, 忽略 query / fragment 与尾 `/`
    pub fn clear_by_url(&self, raw: &str) -> usize {
        let target = normalize_match_url(raw);
        if target.is_empty() {
            return 0;
        }
        self.clear_matching(|u| normalize_match_url(u) == target)
    }

    /// 清空全部条目、文件与命中统计
    pub fn clear_all(&self) {
        self.items.clear();
        self.hashes.clear();
        match std::fs::read_dir(&self.dir) {
            Ok(rd) => {
                for e in rd.flatten() {
                    if e.file_name() != "config.json" {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
            Err(e) => warn!(error = %e, "读取缓存目录失败"),
        }
        for a in [
            &self.c.hit,
            &self.c.miss,
            &self.c.bytes_saved,
            &self.c.fallback_hit,
            &self.c.image_hit,
            &self.c.regular_hit,
            &self.c.total_items,
            &self.c.total_size,
            &self.c.disk_files,
            &self.c.disk_size,
        ] {
            a.store(0, Relaxed);
        }
        self.index_changes.fetch_add(1, Relaxed);
        info!(dir = %self.dir.display(), "已清空缓存");
    }

    /// 某 URL 有 URL-only 条目 (404 自愈前的廉价探测)
    pub fn has_url_cached(&self, url: &str) -> bool {
        self.is_enabled() && self.items.contains_key(&CacheKey::url_only(url.trim()))
    }

    pub fn stats(&self) -> CacheStats {
        let hit = self.c.hit.load(Relaxed);
        let miss = self.c.miss.load(Relaxed);
        let total = hit + miss;
        #[allow(clippy::cast_precision_loss)]
        let hit_rate = if total > 0 {
            hit as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        CacheStats {
            total_items: self.c.total_items.load(Relaxed),
            total_size: self.c.total_size.load(Relaxed),
            disk_file_count: self.c.disk_files.load(Relaxed),
            disk_size: self.c.disk_size.load(Relaxed),
            hit_count: hit,
            miss_count: miss,
            hit_rate,
            bytes_saved: self.c.bytes_saved.load(Relaxed),
            enabled: self.is_enabled(),
            format_fallback_hit: self.c.fallback_hit.load(Relaxed),
            image_cache_hit: self.c.image_hit.load(Relaxed),
            regular_cache_hit: self.c.regular_hit.load(Relaxed),
        }
    }
}

fn normalize_match_url(raw: &str) -> &str {
    let s = raw.trim();
    let s = s.find(['?', '#']).map_or(s, |i| &s[..i]);
    if s == "/" { s } else { s.trim_end_matches('/') }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(cm: &CacheManager, url: &str, body: &[u8]) -> String {
        use sha2::Digest;
        let hash = hex::encode(sha2::Sha256::digest(body));
        let tmp = cm.temp_path();
        std::fs::write(&tmp, body).unwrap();
        cm.commit(
            CacheKey::url_only(url),
            &tmp,
            hash.clone(),
            "text/plain".into(),
            String::new(),
            i64::try_from(body.len()).unwrap(),
        );
        hash
    }

    #[test]
    fn dedup_accounting_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let cm = CacheManager::new(dir.path(), &CacheConfig::with_defaults()).unwrap();
        let h = put(&cm, "/a/1", b"same");
        put(&cm, "/a/2", b"same");
        put(&cm, "/b/1", b"other");
        put(&cm, "/b/1", b"other");
        let s = cm.stats();
        assert_eq!((s.total_items, s.disk_file_count, s.disk_size), (3, 2, 9));
        assert!(cm.get(&CacheKey::url_only("/a/2"), false).is_some());
        assert_eq!(cm.clear_by_prefix("/a/"), 2);
        assert!(!cm.path_of(&h).exists());
        let s = cm.stats();
        assert_eq!((s.total_items, s.disk_file_count, s.total_size), (1, 1, 5));
        assert_eq!(cm.clear_by_url("/b/1/?x=1"), 1);
        assert_eq!(cm.stats().total_items, 0);
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn missing_file_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cm = CacheManager::new(dir.path(), &CacheConfig::with_defaults()).unwrap();
        let h = put(&cm, "/x", b"data");
        std::fs::remove_file(cm.path_of(&h)).unwrap();
        assert!(cm.get(&CacheKey::url_only("/x"), false).is_none());
        let s = cm.stats();
        assert_eq!((s.total_items, s.disk_file_count, s.miss_count), (0, 0, 1));
    }

    #[test]
    fn capacity_eviction_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let cm = CacheManager::new(dir.path(), &CacheConfig::with_defaults()).unwrap();
        put(&cm, "/old", b"aaaa");
        put(&cm, "/new", b"bbbb");
        cm.items
            .get(&CacheKey::url_only("/old"))
            .unwrap()
            .last_access
            .store(now_secs() - 10, Relaxed);
        cm.max_size.store(5, Relaxed);
        cm.cleanup();
        assert!(cm.items.contains_key(&CacheKey::url_only("/new")));
        assert!(!cm.items.contains_key(&CacheKey::url_only("/old")));
    }
}
