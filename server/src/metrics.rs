//! 请求统计: 样本经有界通道送到单个消费任务, 按批持锁写入内存状态; 15s 实时快照与 5 分钟心跳读同一份状态
//!
//! 通道满时丢样本不阻塞请求 (每丢 1000 次告警一次)。只存原始量, 派生值 (命中率 / 平均延迟 / 均速)
//! 一律由中控在跨节点合并后重算。

mod latency_hist;
mod meter;
mod node_series;
mod path_series;
mod rates;
mod referer_daily;
mod runtime_stats;
mod snapshot;
mod state;

pub use meter::{Outcome, RequestMeter};
pub use node_series::NodeSeriesPoint;
pub use path_series::HourlyBucket;
pub use referer_daily::{DailyPoint, PathCount, TZ_OFFSET_SECS, local_day};
pub use snapshot::LiveStats;
pub use state::{LATENCY_BUCKETS, PathCounters, RawPathStat};

use crate::app::now_ms;
use runtime_stats::RuntimeSampler;
use state::State;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::warn;

const CHANNEL_CAPACITY: usize = 10_000;
const BATCH: usize = 1_000;

/// 请求被 Referer 规则处理的方式, 计入引用来源天桶
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RefererAction {
    #[default]
    Passed,
    /// 命中黑名单 / 不在白名单, 403
    Blocked,
    /// 命中路径级 302 分流
    Redirected,
}

/// 一次请求的统计样本
#[derive(Debug, Clone, Default)]
pub struct Sample {
    /// 完整路径 (最近请求 / 引用来源路径)
    pub full_path: String,
    /// 路径前缀 (逐路径统计的键)
    pub prefix: String,
    pub status: u16,
    /// 含响应体写完
    pub latency: Duration,
    pub bytes: i64,
    pub client_ip: String,
    pub host: String,
    pub referer: String,
    pub cache_hit: bool,
    pub bytes_saved: i64,
    /// 走完了代理流程 (命中或回源), 计入延迟直方图; 拦截 / 跳转不算
    pub proxied: bool,
    pub referer_action: RefererAction,
}

impl Sample {
    fn latency_ns(&self) -> i64 {
        i64::try_from(self.latency.as_nanos()).unwrap_or(i64::MAX)
    }
}

enum Event {
    Request(Box<Sample>),
    GlobalRefererBlocked { referer: String, path: String },
}

pub struct Metrics {
    tx: mpsc::Sender<Event>,
    rx: Mutex<Option<mpsc::Receiver<Event>>>,
    state: Mutex<State>,
    runtime: Mutex<RuntimeSampler>,
    active: AtomicI64,
    dropped: AtomicI64,
    started: Instant,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        Arc::new(Self {
            tx,
            rx: Mutex::new(Some(rx)),
            state: Mutex::new(State::new(now_ms())),
            runtime: Mutex::new(RuntimeSampler::default()),
            active: AtomicI64::new(0),
            dropped: AtomicI64::new(0),
            started: Instant::now(),
        })
    }

    /// 起消费任务 (只起一次)
    pub fn start(self: &Arc<Self>) {
        let Some(mut rx) = lock(&self.rx).take() else {
            return;
        };
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut buf = Vec::with_capacity(BATCH);
            while rx.recv_many(&mut buf, BATCH).await > 0 {
                this.apply_batch(&mut buf);
            }
        });
    }

    fn apply_batch(&self, events: &mut Vec<Event>) {
        let now = now_ms();
        let mut st = lock(&self.state);
        for ev in events.drain(..) {
            match ev {
                Event::Request(s) => st.apply(&s, now),
                Event::GlobalRefererBlocked { referer, path } => {
                    st.global_referer_blocked(&referer, &path, now / 1000);
                }
            }
        }
    }

    fn send(&self, ev: Event) {
        if self.tx.try_send(ev).is_err() {
            let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n % 1000 == 0 {
                warn!(
                    dropped = n,
                    capacity = CHANNEL_CAPACITY,
                    "指标通道已饱和, 丢弃样本"
                );
            }
        }
    }

    pub fn record(&self, s: Sample) {
        self.send(Event::Request(Box::new(s)));
    }

    /// 被全局 Referer 黑名单拦下的请求 (中间件层, 不进逐路径统计)
    pub fn record_global_referer_blocked(&self, referer: &str, path: &str) {
        if referer.is_empty() {
            return;
        }
        self.send(Event::GlobalRefererBlocked {
            referer: referer.to_owned(),
            path: path.to_owned(),
        });
    }

    pub(crate) fn begin(&self) {
        self.active.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn end(&self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// 心跳上报用的一份原值 (只读锁内拷贝, 序列化与网络在锁外)
    pub fn upload_data(&self, now_sec: i64, hours: usize, days: usize) -> UploadData {
        let st = self.state();
        UploadData {
            path_stats: st.path_stats(),
            status_codes: st
                .status_codes
                .iter()
                .filter(|(_, n)| **n > 0)
                .map(|(c, n)| (c.to_string(), *n))
                .collect(),
            latency: LATENCY_BUCKETS
                .iter()
                .zip(st.latency_buckets)
                .map(|(b, n)| ((*b).to_owned(), n))
                .collect(),
            path_series: st.path_series.snapshot_for_upload(now_sec, hours),
            referer_daily: st.referer_daily.snapshot_for_upload(now_sec, days),
            node_hours: st.node_series.hours(now_sec, hours),
        }
    }

    /// 启动恢复本节点的累计计数 (D1 里本节点自己的行)
    pub fn restore(
        &self,
        paths: Vec<(String, PathCounters)>,
        status_codes: &[(u16, i64)],
        latency: &[(String, i64)],
    ) {
        let mut st = self.state();
        for (p, c) in paths {
            st.restore_path(p, c);
        }
        for (code, n) in status_codes {
            st.status_codes.insert(*code, *n);
        }
        for (bucket, n) in latency {
            if let Some(i) = LATENCY_BUCKETS.iter().position(|b| b == bucket) {
                st.latency_buckets[i] = *n;
            }
        }
    }

    /// 清零匹配前缀的逐路径计数 (只动内存); 返回条数
    pub fn zero_paths(&self, prefix: &str) -> usize {
        self.state().zero_paths(prefix, now_ms() / 1000)
    }
}

/// 一次心跳要上报的原值
#[derive(Debug, Default)]
pub struct UploadData {
    pub path_stats: Vec<RawPathStat>,
    pub status_codes: Vec<(String, i64)>,
    pub latency: Vec<(String, i64)>,
    pub path_series: Vec<HourlyBucket>,
    pub referer_daily: Vec<DailyPoint>,
    pub node_hours: Vec<NodeSeriesPoint>,
}

/// 锁只保护计数, 中毒 (写入中途 panic) 时继续用已有数据
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
