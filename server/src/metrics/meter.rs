//! 单个请求的计量: 进入处理器时开始计时并计入活跃请求, 响应体下发完 (或连接断开) 时记一条样本
//!
//! 耗时与字节数都按"响应体写完"算 (与 Go 版一致): 包装后的响应体在被 hyper 丢弃时提交。

use super::{Metrics, RefererAction, Sample};
use crate::handler::ReqCtx;
use axum::body::{Body, Bytes, HttpBody};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use http_body::{Frame, SizeHint};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

/// 请求的处理结果 (样本里除字节数外的分类字段)
#[derive(Debug, Clone, Copy, Default)]
pub struct Outcome {
    pub cache_hit: bool,
    pub bytes_saved: i64,
    pub proxied: bool,
    pub referer: RefererAction,
}

impl Outcome {
    /// 跳转等未走代理流程的响应
    pub fn plain() -> Self {
        Self::default()
    }

    /// 回源
    pub fn origin() -> Self {
        Self {
            proxied: true,
            ..Self::default()
        }
    }

    /// 缓存命中, 节省的字节数取缓存条目大小
    pub fn hit(size: i64) -> Self {
        Self {
            cache_hit: true,
            bytes_saved: size,
            proxied: true,
            ..Self::default()
        }
    }

    pub fn referer(action: RefererAction) -> Self {
        Self {
            referer: action,
            ..Self::default()
        }
    }
}

pub struct RequestMeter {
    metrics: Arc<Metrics>,
    start: Instant,
    sample: Sample,
}

impl RequestMeter {
    pub fn begin(metrics: &Arc<Metrics>, ctx: &ReqCtx, headers: &HeaderMap, host: String) -> Self {
        metrics.begin();
        let referer = headers
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        Self {
            metrics: Arc::clone(metrics),
            start: Instant::now(),
            sample: Sample {
                full_path: ctx.path.clone(),
                client_ip: ctx.client_ip.to_string(),
                host,
                referer,
                ..Sample::default()
            },
        }
    }

    /// 无响应体 (或不关心下发字节) 的响应: 立即记录
    pub fn record(mut self, prefix: &str, status: u16, outcome: Outcome) {
        self.fill(prefix, status, outcome);
        self.commit(0);
    }

    /// 包装响应体, 下发完成时按实际字节数记录
    pub fn wrap(mut self, prefix: &str, resp: Response, outcome: Outcome) -> Response {
        self.fill(prefix, resp.status().as_u16(), outcome);
        let (parts, body) = resp.into_parts();
        let body = Body::new(MeteredBody {
            inner: body,
            bytes: 0,
            meter: Some(self),
        });
        Response::from_parts(parts, body)
    }

    fn fill(&mut self, prefix: &str, status: u16, o: Outcome) {
        let s = &mut self.sample;
        prefix.clone_into(&mut s.prefix);
        s.status = status;
        s.cache_hit = o.cache_hit;
        s.bytes_saved = o.bytes_saved;
        s.proxied = o.proxied;
        s.referer_action = o.referer;
    }

    fn commit(mut self, bytes: i64) {
        let mut sample = std::mem::take(&mut self.sample);
        sample.bytes = bytes;
        sample.latency = self.start.elapsed();
        self.metrics.record(sample);
    }
}

impl Drop for RequestMeter {
    fn drop(&mut self) {
        self.metrics.end();
    }
}

struct MeteredBody {
    inner: Body,
    bytes: i64,
    meter: Option<RequestMeter>,
}

impl HttpBody for MeteredBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        let r = Pin::new(&mut this.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(f))) = &r
            && let Some(d) = f.data_ref()
        {
            this.bytes += i64::try_from(d.len()).unwrap_or(i64::MAX);
        }
        r
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for MeteredBody {
    fn drop(&mut self) {
        if let Some(m) = self.meter.take() {
            m.commit(self.bytes);
        }
    }
}
