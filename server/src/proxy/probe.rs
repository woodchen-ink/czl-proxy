//! 扩展名规则用的 HEAD 探测: 目标可达性 (缓存 2 分钟) 与文件大小 (缓存 5 分钟), 配置变更时清空

use super::urlpath::build_target_url;
use axum::http::{HeaderValue, header};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tracing::debug;

const ACCESS_TTL: Duration = Duration::from_secs(120);
const SIZE_TTL: Duration = Duration::from_secs(300);
const ACCESS_TIMEOUT: Duration = Duration::from_secs(15);
const SIZE_TIMEOUT: Duration = Duration::from_secs(5);
/// 超过这个条数时顺手清掉过期项, 防止无限增长
const SWEEP_AT: usize = 10_000;
pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

struct TtlCache<T: Copy> {
    ttl: Duration,
    items: Mutex<HashMap<String, (T, Instant)>>,
}

impl<T: Copy> TtlCache<T> {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            items: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: &str) -> Option<T> {
        let items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
        items
            .get(key)
            .filter(|(_, at)| at.elapsed() < self.ttl)
            .map(|(v, _)| *v)
    }

    fn put(&self, key: String, v: T) {
        let mut items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
        if items.len() >= SWEEP_AT {
            let ttl = self.ttl;
            items.retain(|_, (_, at)| at.elapsed() < ttl);
        }
        items.insert(key, (v, Instant::now()));
    }

    fn clear(&self) {
        self.items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("bad url: {0}")]
    Url(#[from] url::ParseError),
    #[error("request: {0}")]
    Request(#[from] reqwest::Error),
}

pub struct Probe {
    client: reqwest::Client,
    access: TtlCache<bool>,
    size: TtlCache<i64>,
}

impl Probe {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            access: TtlCache::new(ACCESS_TTL),
            size: TtlCache::new(SIZE_TTL),
        }
    }

    pub fn clear(&self) {
        self.access.clear();
        self.size.clear();
    }

    async fn head(
        &self,
        url: reqwest::Url,
        timeout: Duration,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let referer = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        let mut req = self
            .client
            .head(url)
            .timeout(timeout)
            .header(header::USER_AGENT, BROWSER_UA);
        if let Ok(v) = HeaderValue::from_str(&referer) {
            req = req.header(header::REFERER, v);
        }
        req.send().await
    }

    /// `base + path` 的 HEAD 是否 2xx / 3xx
    pub async fn accessible(&self, base: &str, path: &str) -> bool {
        let Ok(url) = build_target_url(base, path, "") else {
            return false;
        };
        let key = url.to_string();
        if let Some(v) = self.access.get(&key) {
            return v;
        }
        let ok = match self.head(url, ACCESS_TIMEOUT).await {
            Ok(resp) => {
                let s = resp.status();
                s.is_success() || s.is_redirection()
            }
            Err(e) => {
                debug!(url = %key, error = %e, "目标不可达");
                false
            }
        };
        self.access.put(key, ok);
        ok
    }

    /// `base + path` 的 Content-Length; 上游没给时为 -1 (不缓存)
    pub async fn file_size(&self, base: &str, path: &str) -> Result<i64, ProbeError> {
        let url = build_target_url(base, path, "")?;
        let key = url.to_string();
        if let Some(v) = self.size.get(&key) {
            return Ok(v);
        }
        let resp = self.head(url, SIZE_TIMEOUT).await?;
        let size = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(-1);
        if size > 0 {
            self.size.put(key, size);
        }
        Ok(size)
    }
}
