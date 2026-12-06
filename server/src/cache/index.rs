//! 缓存索引落盘 `<dir>/index.bin`, 二进制格式与 Go 版一致 (两版可互相接管缓存目录)
//!
//! 文件 = "PGCI" + 版本 1 + 保存时间 (uvarint 秒) + 条目* + 结束标记 (空 URL + 条目数)
//! 条目 = URL / Accept / UA (uvarint 长度 + 字节) + 32 字节哈希 + Content-Type / Content-Encoding
//!        + 大小 / 最后访问 / 创建时间 / 访问次数 (uvarint)
//!
//! 恢复只接受"文件仍在且未过期"的条目, 已被新请求写入的 key 不覆盖; 之后清掉启动前就存在、
//! 索引里没有的文件 (孤儿 / 上次没提交的临时文件)。

use super::key::CacheKey;
use super::manager::{CacheItem, CacheManager, now_secs};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::SystemTime;
use tracing::{info, warn};

const MAGIC: &[u8; 4] = b"PGCI";
const VERSION: u8 = 1;
const MAX_STRING: u64 = 1 << 16;
pub const INDEX_FILE: &str = "index.bin";
const INDEX_TEMP: &str = "index.bin.tmp";

fn reserved(name: &str) -> bool {
    name == "config.json" || name == INDEX_FILE || name == INDEX_TEMP
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub url: String,
    pub accept: String,
    pub user_agent: String,
    pub hash: String,
    pub content_type: String,
    pub content_encoding: String,
    pub size: i64,
    pub last_access: i64,
    pub created_at: i64,
    pub access_count: i64,
}

fn put_uvarint(w: &mut impl Write, mut v: u64) -> std::io::Result<()> {
    let mut buf = [0u8; 10];
    let mut i = 0;
    while v >= 0x80 {
        buf[i] = (v as u8) | 0x80;
        v >>= 7;
        i += 1;
    }
    buf[i] = v as u8;
    w.write_all(&buf[..=i])
}

fn put_str(w: &mut impl Write, s: &str) -> std::io::Result<()> {
    put_uvarint(w, s.len() as u64)?;
    w.write_all(s.as_bytes())
}

fn nonneg(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// 写一个条目; 写不进这种格式的 (空 URL / 非 sha256 / 超长字符串) 返回 false 跳过
pub fn write_entry(w: &mut impl Write, e: &Entry) -> std::io::Result<bool> {
    let strings = [
        &e.url,
        &e.accept,
        &e.user_agent,
        &e.content_type,
        &e.content_encoding,
    ];
    let Ok(hash) = hex::decode(&e.hash) else {
        return Ok(false);
    };
    if e.url.is_empty() || hash.len() != 32 || strings.iter().any(|s| s.len() as u64 > MAX_STRING) {
        return Ok(false);
    }
    put_str(w, &e.url)?;
    put_str(w, &e.accept)?;
    put_str(w, &e.user_agent)?;
    w.write_all(&hash)?;
    put_str(w, &e.content_type)?;
    put_str(w, &e.content_encoding)?;
    for v in [e.size, e.last_access, e.created_at, e.access_count] {
        put_uvarint(w, nonneg(v))?;
    }
    Ok(true)
}

pub fn write_header(w: &mut impl Write, saved_at: i64) -> std::io::Result<()> {
    w.write_all(MAGIC)?;
    w.write_all(&[VERSION])?;
    put_uvarint(w, nonneg(saved_at))
}

pub fn write_trailer(w: &mut impl Write, count: u64) -> std::io::Result<()> {
    put_uvarint(w, 0)?;
    put_uvarint(w, count)
}

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("index file truncated")]
    Truncated,
    #[error("not a cache index file")]
    Magic,
    #[error("unsupported index version {0}")]
    Version(u8),
    #[error("index corrupted: {0}")]
    Corrupted(String),
    #[error("index io: {0}")]
    Io(std::io::Error),
}

impl From<std::io::Error> for IndexError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Self::Truncated
        } else {
            Self::Io(e)
        }
    }
}

pub struct Reader<R> {
    r: R,
    read: u64,
}

impl<R: BufRead> Reader<R> {
    pub fn new(mut r: R) -> Result<Self, IndexError> {
        let mut head = [0u8; 5];
        r.read_exact(&mut head)?;
        if &head[..4] != MAGIC {
            return Err(IndexError::Magic);
        }
        if head[4] != VERSION {
            return Err(IndexError::Version(head[4]));
        }
        let mut me = Self { r, read: 0 };
        me.uvarint()?;
        Ok(me)
    }

    fn uvarint(&mut self) -> Result<u64, IndexError> {
        let mut v = 0u64;
        for shift in (0..70).step_by(7) {
            let mut b = [0u8; 1];
            self.r.read_exact(&mut b)?;
            if shift == 63 && b[0] > 1 {
                return Err(IndexError::Corrupted("varint overflow".into()));
            }
            v |= u64::from(b[0] & 0x7f) << shift;
            if b[0] < 0x80 {
                return Ok(v);
            }
        }
        Err(IndexError::Corrupted("varint overflow".into()))
    }

    fn string(&mut self) -> Result<String, IndexError> {
        let n = self.uvarint()?;
        if n > MAX_STRING {
            return Err(IndexError::Corrupted(format!("string length {n}")));
        }
        let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
        self.r.read_exact(&mut buf)?;
        String::from_utf8(buf).map_err(|_| IndexError::Corrupted("non-utf8 string".into()))
    }

    fn int(&mut self) -> Result<i64, IndexError> {
        Ok(i64::try_from(self.uvarint()?).unwrap_or(i64::MAX))
    }

    /// 下一个条目; 结束标记返回 `None`
    pub fn next_entry(&mut self) -> Result<Option<Entry>, IndexError> {
        let url = self.string()?;
        if url.is_empty() {
            let count = self.uvarint()?;
            if count != self.read {
                return Err(IndexError::Corrupted(format!(
                    "read {} entries, trailer says {count}",
                    self.read
                )));
            }
            return Ok(None);
        }
        let accept = self.string()?;
        let user_agent = self.string()?;
        let mut hash = [0u8; 32];
        self.r.read_exact(&mut hash)?;
        let e = Entry {
            url,
            accept,
            user_agent,
            hash: hex::encode(hash),
            content_type: self.string()?,
            content_encoding: self.string()?,
            size: self.int()?,
            last_access: self.int()?,
            created_at: self.int()?,
            access_count: self.int()?,
        };
        self.read += 1;
        Ok(Some(e))
    }
}

impl CacheManager {
    /// 整份写索引 (临时文件 + 改名); 恢复未结束时跳过, 免得残缺索引盖掉完整的
    pub fn save_index(&self) -> std::io::Result<usize> {
        if !self.is_restored() {
            info!(dir = %self.dir.display(), "启动恢复尚未完成, 跳过保存索引");
            return Ok(0);
        }
        let _g = self
            .index_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changes = self.index_changes.load(Relaxed);
        let tmp = self.dir.join(INDEX_TEMP);
        let result = (|| {
            let mut w = BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
            write_header(&mut w, now_secs())?;
            let mut count = 0u64;
            for e in &self.items {
                let (k, i) = (e.key(), e.value());
                let entry = Entry {
                    url: k.url.clone(),
                    accept: k.accept.clone(),
                    user_agent: k.user_agent.clone(),
                    hash: i.hash.clone(),
                    content_type: i.content_type.clone(),
                    content_encoding: i.content_encoding.clone(),
                    size: i.size,
                    last_access: i.last_access(),
                    created_at: i.created_at,
                    access_count: i.access_count(),
                };
                if write_entry(&mut w, &entry)? {
                    count += 1;
                }
            }
            write_trailer(&mut w, count)?;
            let f = w
                .into_inner()
                .map_err(std::io::IntoInnerError::into_error)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, self.dir.join(INDEX_FILE))?;
            Ok(usize::try_from(count).unwrap_or(usize::MAX))
        })();
        match &result {
            Ok(n) => {
                self.index_saved.store(changes, Relaxed);
                info!(dir = %self.dir.display(), items = n, "缓存索引已保存");
            }
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        result
    }

    /// 自上次保存后条目有增删
    pub fn index_dirty(&self) -> bool {
        self.index_changes.load(Relaxed) != self.index_saved.load(Relaxed)
    }

    /// 启动恢复 (同步 IO, 后台线程执行); 只清 `started_at` 之前写入的孤儿, 之后的是本次运行在写的
    pub fn restore(&self, started_at: SystemTime) {
        let result = self.restore_inner(started_at);
        if let Err(e) = result {
            warn!(dir = %self.dir.display(), error = %e, "恢复缓存索引出错 (已恢复的部分照常使用)");
        }
        self.restored.send_replace(true);
    }

    fn restore_inner(&self, started_at: SystemTime) -> std::io::Result<()> {
        let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&self.dir)?.flatten().collect();
        let files: HashSet<String> = entries
            .iter()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !reserved(n) && !n.starts_with("temp-"))
            .collect();
        let (restored, skipped) = match self.load_index(&files) {
            Ok(r) => r,
            Err((r, e)) => {
                warn!(dir = %self.dir.display(), error = %e, "读取索引出错");
                r
            }
        };
        let mut removed = 0;
        for e in &entries {
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            if reserved(&name)
                || !e.file_type().is_ok_and(|t| t.is_file())
                || self.hashes.contains_key(&name)
            {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < started_at);
            if old && std::fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
        if restored + skipped + removed > 0 {
            info!(dir = %self.dir.display(), restored, skipped, removed, "缓存启动恢复完成");
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn load_index(
        &self,
        files: &HashSet<String>,
    ) -> Result<(usize, usize), ((usize, usize), IndexError)> {
        let f = match std::fs::File::open(self.dir.join(INDEX_FILE)) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => return Err(((0, 0), e.into())),
        };
        let mut r = Reader::new(BufReader::with_capacity(1 << 20, f)).map_err(|e| ((0, 0), e))?;
        let now = now_secs();
        let max_age = self.max_age.load(Relaxed);
        let (mut restored, mut skipped) = (0, 0);
        loop {
            let e = match r.next_entry() {
                Ok(Some(e)) => e,
                Ok(None) => return Ok((restored, skipped)),
                Err(err) => return Err(((restored, skipped), err)),
            };
            if !files.contains(&e.hash) || now - e.last_access > max_age {
                skipped += 1;
                continue;
            }
            let item = self.register_file(Arc::new(CacheItem::restore(
                e.hash,
                e.content_type,
                e.content_encoding,
                e.size,
                e.last_access,
                e.created_at,
                e.access_count,
            )));
            let key = CacheKey {
                url: e.url,
                accept: e.accept,
                user_agent: e.user_agent,
            };
            let size = item.size;
            match self.items.entry(key) {
                dashmap::Entry::Occupied(_) => skipped += 1,
                dashmap::Entry::Vacant(v) => {
                    v.insert(item);
                    self.add_item(size);
                    restored += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CacheConfig;

    fn entry(url: &str, hash_byte: u8) -> Entry {
        Entry {
            url: url.into(),
            accept: "image/webp".into(),
            user_agent: "chrome".into(),
            hash: hex::encode([hash_byte; 32]),
            content_type: "image/png".into(),
            content_encoding: String::new(),
            size: 300,
            last_access: now_secs(),
            created_at: 1_700_000_000,
            access_count: 129,
        }
    }

    #[test]
    fn codec_round_trip_and_truncation() {
        let mut buf = Vec::new();
        write_header(&mut buf, 1_234_567_890).unwrap();
        assert!(write_entry(&mut buf, &entry("/a", 1)).unwrap());
        assert!(
            !write_entry(
                &mut buf,
                &Entry {
                    hash: "zz".into(),
                    ..entry("/b", 2)
                }
            )
            .unwrap()
        );
        write_trailer(&mut buf, 1).unwrap();
        // 与 Go 版字节布局一致: 魔数 + 版本 + 保存时间 varint
        assert_eq!(&buf[..5], b"PGCI\x01");
        assert_eq!(&buf[5..10], &[0xd2, 0x85, 0xd8, 0xcc, 0x04]);

        let mut r = Reader::new(&buf[..]).unwrap();
        assert_eq!(r.next_entry().unwrap().unwrap(), entry_with_time(&buf));
        assert!(r.next_entry().unwrap().is_none());

        let mut r = Reader::new(&buf[..buf.len() - 3]).unwrap();
        assert!(matches!(r.next_entry(), Err(IndexError::Truncated)));
    }

    fn entry_with_time(buf: &[u8]) -> Entry {
        let mut r = Reader::new(buf).unwrap();
        let e = r.next_entry().unwrap().unwrap();
        Entry {
            last_access: e.last_access,
            ..entry("/a", 1)
        }
    }

    #[test]
    fn save_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = CacheConfig::with_defaults();
        let cm = CacheManager::new(dir.path(), &cfg).unwrap();
        cm.restore(SystemTime::now());
        for (url, body) in [("/a", "x"), ("/b", "x"), ("/c", "y")] {
            use sha2::Digest;
            let tmp = cm.temp_path();
            std::fs::write(&tmp, body).unwrap();
            let hash = hex::encode(sha2::Sha256::digest(body));
            cm.commit(
                CacheKey::url_only(url),
                &tmp,
                hash,
                "t".into(),
                String::new(),
                1,
            );
        }
        assert_eq!(cm.save_index().unwrap(), 3);
        // 孤儿文件与残留临时文件
        std::fs::write(dir.path().join("orphan"), "o").unwrap();
        std::fs::write(dir.path().join("temp-1"), "t").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));

        let cm2 = CacheManager::new(dir.path(), &cfg).unwrap();
        cm2.restore(SystemTime::now());
        let s = cm2.stats();
        assert_eq!((s.total_items, s.disk_file_count), (3, 2));
        assert!(!dir.path().join("orphan").exists());
        assert!(!dir.path().join("temp-1").exists());
        assert!(cm2.get(&CacheKey::url_only("/b"), false).is_some());
    }

    /// Go 编码器写出的文件: Rust 能读, 且按同样内容重写字节完全一致
    #[test]
    fn go_fixture_compat() {
        let go = include_bytes!("../../tests/fixtures/go_index.bin");
        let mut r = Reader::new(&go[..]).unwrap();
        let mut entries = Vec::new();
        while let Some(e) = r.next_entry().unwrap() {
            entries.push(e);
        }
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].url, "/b2/a b.jpg?x=1");
        assert_eq!(entries[0].access_count, 300);
        assert_eq!(entries[1].url, "/p/中文.txt");
        assert_eq!(entries[1].content_encoding, "gzip");

        let mut buf = Vec::new();
        write_header(&mut buf, 1_700_000_000).unwrap();
        for e in &entries {
            write_entry(&mut buf, e).unwrap();
        }
        write_trailer(&mut buf, 2).unwrap();
        assert_eq!(buf, go.to_vec());
    }
}
