//! 边回源边落盘: 响应体照常流给客户端, 同时把每块交给后台任务写临时文件并算 sha256;
//! 上游完整结束才提交, 出错或客户端中途断开则删掉临时文件

use super::key::CacheKey;
use super::manager::CacheManager;
use axum::body::Bytes;
use futures_util::Stream;
use sha2::{Digest, Sha256};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

type BoxStream<E> = Pin<Box<dyn Stream<Item = Result<Bytes, E>> + Send>>;

pub struct Tee<E> {
    inner: BoxStream<E>,
    chunks: Option<mpsc::UnboundedSender<Bytes>>,
    done: Option<oneshot::Sender<()>>,
    /// 上游声明的长度: hyper 写够 Content-Length 就丢弃响应体, 等不到流结束, 收齐即算完整
    expected: Option<u64>,
    seen: u64,
}

impl<E> Tee<E> {
    fn finish(&mut self) {
        if let Some(d) = self.done.take() {
            let _ = d.send(());
        }
        self.chunks = None;
    }

    fn abort(&mut self) {
        self.chunks = None;
        self.done = None;
    }
}

impl<E> Stream for Tee<E> {
    type Item = Result<Bytes, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let polled = self.inner.as_mut().poll_next(cx);
        match &polled {
            Poll::Ready(Some(Ok(b))) => {
                if let Some(tx) = &self.chunks {
                    if tx.send(b.clone()).is_err() {
                        self.abort();
                    } else {
                        self.seen += b.len() as u64;
                        match self.expected {
                            Some(n) if self.seen == n => self.finish(),
                            Some(n) if self.seen > n => self.abort(),
                            _ => {}
                        }
                    }
                }
            }
            // 不发完成信号直接断开 = 放弃
            Poll::Ready(Some(Err(_))) => self.abort(),
            Poll::Ready(None) => match self.expected {
                Some(n) if self.seen != n => self.abort(),
                _ => self.finish(),
            },
            Poll::Pending => {}
        }
        polled
    }
}

/// 包装上游响应体; 后台任务在上游完整结束后把内容提交进 `cm`
pub fn tee<E: Send + 'static>(
    cm: Arc<CacheManager>,
    key: CacheKey,
    content_type: String,
    content_encoding: String,
    expected: Option<u64>,
    inner: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
) -> Tee<E> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();
    tokio::spawn(write_task(
        cm,
        key,
        content_type,
        content_encoding,
        rx,
        done_rx,
    ));
    Tee {
        inner: Box::pin(inner),
        chunks: Some(tx),
        done: Some(done_tx),
        expected,
        seen: 0,
    }
}

async fn write_task(
    cm: Arc<CacheManager>,
    key: CacheKey,
    content_type: String,
    content_encoding: String,
    mut rx: mpsc::UnboundedReceiver<Bytes>,
    done: oneshot::Receiver<()>,
) {
    let temp = cm.temp_path();
    let mut file = match tokio::fs::File::create(&temp).await {
        Ok(f) => f,
        Err(e) => {
            warn!(error = %e, "创建缓存临时文件失败");
            return;
        }
    };
    let mut hasher = Sha256::new();
    let mut size = 0i64;
    let mut ok = true;
    while let Some(chunk) = rx.recv().await {
        if let Err(e) = file.write_all(&chunk).await {
            warn!(error = %e, "写缓存临时文件失败");
            ok = false;
            break;
        }
        hasher.update(&chunk);
        size += i64::try_from(chunk.len()).unwrap_or(i64::MAX);
    }
    drop(rx);
    let complete = ok && done.await.is_ok() && file.sync_data().await.is_ok();
    drop(file);
    if !complete {
        let _ = tokio::fs::remove_file(&temp).await;
        return;
    }
    let hash = hex::encode(hasher.finalize());
    let _ = tokio::task::spawn_blocking(move || {
        cm.commit(key, &temp, hash, content_type, content_encoding, size);
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CacheConfig;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn commits_only_complete_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(CacheManager::new(dir.path(), &CacheConfig::with_defaults()).unwrap());
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from("ab")),
            Ok(Bytes::from("c")),
        ];
        let out: Vec<_> = tee(
            cm.clone(),
            CacheKey::url_only("/ok"),
            "t".into(),
            String::new(),
            None,
            futures_util::stream::iter(chunks),
        )
        .collect()
        .await;
        assert_eq!(out.len(), 2);

        let broken = vec![Ok(Bytes::from("ab")), Err(std::io::Error::other("x"))];
        let _: Vec<_> = tee(
            cm.clone(),
            CacheKey::url_only("/bad"),
            "t".into(),
            String::new(),
            None,
            futures_util::stream::iter(broken),
        )
        .collect()
        .await;

        for _ in 0..50 {
            if cm.stats().total_items == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let item = cm.get(&CacheKey::url_only("/ok"), false).unwrap();
        assert_eq!(std::fs::read(cm.path_of(&item.hash)).unwrap(), b"abc");
        assert!(cm.get(&CacheKey::url_only("/bad"), false).is_none());
        let files = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(files, 1, "失败的临时文件已删除");
    }
}
