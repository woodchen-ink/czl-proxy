//! 进程级运行指标: CPU / 内存 / tokio 运行时繁忙度 / 文件句柄 / 线程, 随实时快照推给中控判断节点自身开销
//!
//! CPU 与 worker 忙碌时长是累计量, 保留近 1 分钟的采样, 上报"最新 - 窗口起点"的差值与窗口长度, 比例由中控算。
//! Rust 没有 GC, `gc_*` 字段恒为 0 (协议沿用 Go 版)。`/proc` 读不到 (非 Linux) 的字段为 0。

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
    /// 进程常驻内存
    pub rss_bytes: u64,
    /// Go 版是运行时向系统申请的内存, 这里同 RSS
    pub sys_bytes: u64,
    /// tokio worker 线程数
    pub num_workers: usize,
    /// 窗口内全部 worker 忙碌 (非 park) 时长之和; 除以 `window_sec * num_workers` 即繁忙度
    pub busy_sec: f64,
    /// 全局注入队列里等待调度的任务数 (瞬时值)
    pub global_queue_depth: usize,
    /// 已打开的文件句柄数 (含 socket)
    pub open_fds: u64,
    /// 文件句柄软上限; 不限为 0
    pub max_fds: u64,
    /// 进程线程数 (tokio worker + blocking 线程池 + 其他)
    pub threads: u64,
}

struct Sample {
    at: Instant,
    cpu_sec: f64,
    busy_sec: f64,
}

#[derive(Default)]
pub struct RuntimeSampler {
    /// 按时间升序, 首项是窗口起点
    samples: VecDeque<Sample>,
}

impl RuntimeSampler {
    pub fn sample(&mut self, now: Instant) -> RuntimeStats {
        let proc = read_proc();
        let tokio = TokioStats::read();
        let mut out = RuntimeStats {
            num_cpu: std::thread::available_parallelism().map_or(1, usize::from),
            rss_bytes: proc.rss_bytes,
            sys_bytes: proc.rss_bytes,
            num_workers: tokio.num_workers,
            global_queue_depth: tokio.global_queue_depth,
            open_fds: proc.open_fds,
            max_fds: proc.max_fds,
            threads: proc.threads,
            ..RuntimeStats::default()
        };
        self.samples.push_back(Sample {
            at: now,
            cpu_sec: proc.cpu_sec,
            busy_sec: tokio.busy_sec,
        });
        // 窗口起点取"距今不超过 WINDOW 的最早一个"; 只剩当前这一个时没有增量可算
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|s| now.duration_since(s.at) >= WINDOW)
        {
            self.samples.pop_front();
        }
        if let Some(base) = self.samples.front() {
            let window = now.duration_since(base.at).as_secs_f64();
            if window > 0.0 {
                out.window_sec = window;
                out.cpu_sec = (proc.cpu_sec - base.cpu_sec).max(0.0);
                out.busy_sec = (tokio.busy_sec - base.busy_sec).max(0.0);
            }
        }
        out
    }
}

#[derive(Default)]
struct TokioStats {
    num_workers: usize,
    global_queue_depth: usize,
    busy_sec: f64,
}

impl TokioStats {
    /// 当前 tokio 运行时的指标; 不在运行时内调用时全为 0
    fn read() -> Self {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return Self::default();
        };
        let m = handle.metrics();
        let workers = m.num_workers();
        Self {
            num_workers: workers,
            global_queue_depth: m.global_queue_depth(),
            busy_sec: (0..workers)
                .map(|w| m.worker_total_busy_duration(w).as_secs_f64())
                .sum(),
        }
    }
}

#[derive(Default)]
struct ProcStats {
    /// 累计 CPU 秒 (用户态 + 内核态)
    cpu_sec: f64,
    rss_bytes: u64,
    threads: u64,
    open_fds: u64,
    max_fds: u64,
}

#[cfg(target_os = "linux")]
fn read_proc() -> ProcStats {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    ProcStats {
        cpu_sec: process_cpu_seconds().unwrap_or(0.0),
        rss_bytes: status_field(&status, "VmRSS:").map_or(0, |kb| kb * 1024),
        threads: status_field(&status, "Threads:").unwrap_or(0),
        // read_dir 自己也占一个句柄, 扣掉
        open_fds: std::fs::read_dir("/proc/self/fd").map_or(0, |d| {
            u64::try_from(d.count().saturating_sub(1)).unwrap_or(u64::MAX)
        }),
        max_fds: std::fs::read_to_string("/proc/self/limits")
            .ok()
            .and_then(|s| parse_max_open_files(&s))
            .unwrap_or(0),
    }
}

#[cfg(not(target_os = "linux"))]
fn read_proc() -> ProcStats {
    ProcStats::default()
}

/// 进程累计 CPU 秒: `/proc/self/stat` 第 14 / 15 列, 单位 USER_HZ (Linux 用户态接口恒为 100)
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

/// `/proc/self/status` 中 `<key>   <数字> [单位]` 一行的数字
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn status_field(status: &str, key: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
}

/// `/proc/self/limits` 的 `Max open files  <soft>  <hard>  files`; soft 为 unlimited 时返回 None
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_max_open_files(limits: &str) -> Option<u64> {
    limits
        .lines()
        .find_map(|l| l.strip_prefix("Max open files"))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_fields() {
        let status = "Name:\tczl-proxy\nVmRSS:\t   20788 kB\nThreads:\t9\n";
        assert_eq!(status_field(status, "VmRSS:"), Some(20788));
        assert_eq!(status_field(status, "Threads:"), Some(9));
        assert_eq!(status_field(status, "VmSwap:"), None);

        let limits = "Limit                     Soft Limit           Hard Limit           Units     \n\
                      Max open files            1048576              1048576              files     \n";
        assert_eq!(parse_max_open_files(limits), Some(1_048_576));
        let unlimited =
            "Max open files            unlimited            unlimited            files\n";
        assert_eq!(parse_max_open_files(unlimited), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn samples_tokio_workers() {
        let mut s = RuntimeSampler::default();
        let first = s.sample(Instant::now());
        assert_eq!(first.num_workers, 2);
        assert!(first.window_sec.abs() < f64::EPSILON);
        let second = s.sample(Instant::now() + Duration::from_secs(1));
        assert!(second.window_sec > 0.0);
        assert!(second.busy_sec >= 0.0);
    }
}
