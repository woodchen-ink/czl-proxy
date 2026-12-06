//! 进程级运行指标: CPU / 内存, 随实时快照推给中控判断节点自身开销
//!
//! CPU 是累计量, 保留近 1 分钟的采样, 上报"最新 - 窗口起点"的差值与窗口长度, 占用率由中控算。
//! Rust 没有 GC, `gc_*` 字段恒为 0 (协议沿用 Go 版)。

use serde::Serialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);

/// 快照里的进程级指标; 累计类字段都是 `window_sec` 窗口内的增量
#[derive(Debug, Clone, Default, Serialize)]
pub struct RuntimeStats {
    pub num_cpu: usize,
    /// 0 表示刚启动, 还没有可比的采样
    pub window_sec: f64,
    pub cpu_sec: f64,
    pub gc_cpu_sec: f64,
    pub gc_count: u32,
    pub gc_pause_ns: u64,
    pub gc_pause_max_ns: u64,
    /// 进程常驻内存; 取不到 (非 Linux) 为 0
    pub rss_bytes: u64,
    /// Go 版是运行时向系统申请的内存, 这里同 RSS
    pub sys_bytes: u64,
}

#[derive(Default)]
pub struct RuntimeSampler {
    /// (采样时刻, 累计 CPU 秒), 按时间升序, 首项是窗口起点
    samples: VecDeque<(Instant, f64)>,
}

impl RuntimeSampler {
    pub fn sample(&mut self, now: Instant) -> RuntimeStats {
        let rss = process_rss_bytes();
        let mut out = RuntimeStats {
            num_cpu: std::thread::available_parallelism().map_or(1, usize::from),
            rss_bytes: rss,
            sys_bytes: rss,
            ..RuntimeStats::default()
        };
        let Some(cpu) = process_cpu_seconds() else {
            return out;
        };
        self.samples.push_back((now, cpu));
        // 窗口起点取"距今不超过 WINDOW 的最早一个"; 只剩当前这一个时没有增量可算
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|(t, _)| now.duration_since(*t) >= WINDOW)
        {
            self.samples.pop_front();
        }
        if let Some((base_at, base_cpu)) = self.samples.front() {
            let window = now.duration_since(*base_at).as_secs_f64();
            if window > 0.0 {
                out.window_sec = window;
                out.cpu_sec = (cpu - base_cpu).max(0.0);
            }
        }
        out
    }
}

/// 进程累计 CPU 秒 (用户态 + 内核态): `/proc/self/stat` 第 14 / 15 列, 单位 USER_HZ (Linux 用户态接口恒为 100)
#[cfg(target_os = "linux")]
#[allow(clippy::cast_precision_loss)]
fn process_cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // comm 字段可能含空格, 从最后一个 ')' 之后按空白切: 其后第 1 列是 state (总第 3 列)
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace().skip(11);
    let utime: u64 = fields.next()?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some((utime + stime) as f64 / 100.0)
}

#[cfg(not(target_os = "linux"))]
fn process_cpu_seconds() -> Option<f64> {
    None
}

/// `/proc/self/status` 的 `VmRSS` (kB)
#[cfg(target_os = "linux")]
fn process_rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        })
        .map_or(0, |kb| kb * 1024)
}

#[cfg(not(target_os = "linux"))]
fn process_rss_bytes() -> u64 {
    0
}
