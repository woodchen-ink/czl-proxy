//! 第一趟: 遍历号段算两种哈希, 按哈希首字节把 QQ 号追加到 2×256 个溢写文件
//! (全量 40 多亿条放不进内存, 先分区落盘, 第二趟再逐个分区排序)

use super::format::{Algo, PARTITIONS, digest, email, report_progress};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

const CHUNK: u64 = 1 << 20;
const SLOTS: usize = Algo::ALL.len() * PARTITIONS;

pub fn spill_path(tmp: &Path, algo: Algo, part: usize) -> PathBuf {
    tmp.join(format!("{}-{part:02x}.part", algo.name()))
}

pub fn scatter(tmp: &Path, min: u32, max: u32) -> anyhow::Result<()> {
    let mut spills = Vec::with_capacity(SLOTS);
    for algo in Algo::ALL {
        for p in 0..PARTITIONS {
            let f = File::create(spill_path(tmp, algo, p))?;
            spills.push(Mutex::new(BufWriter::with_capacity(256 << 10, f)));
        }
    }
    let total = u64::from(max) - u64::from(min) + 1;
    let chunks = total.div_ceil(CHUNK);
    let (next, done, failed) = (AtomicU64::new(0), AtomicU64::new(0), AtomicBool::new(false));
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let c = next.fetch_add(1, Relaxed);
                    if c >= chunks || failed.load(Relaxed) {
                        return;
                    }
                    let lo = u64::from(min) + c * CHUNK;
                    let hi = (lo + CHUNK).min(u64::from(max) + 1);
                    if let Err(e) = scatter_range(&spills, lo, hi) {
                        failed.store(true, Relaxed);
                        lock(&first_err).get_or_insert(e);
                        return;
                    }
                    report_progress("分区", done.fetch_add(1, Relaxed) + 1, chunks);
                }
            });
        }
    });
    if let Some(e) = lock(&first_err).take() {
        return Err(e);
    }
    for w in spills {
        w.into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flush()?;
    }
    Ok(())
}

/// 算一段号的哈希, 先在本地按分区攒好再加锁整块写出, 减少锁竞争
fn scatter_range(spills: &[Mutex<BufWriter<File>>], lo: u64, hi: u64) -> anyhow::Result<()> {
    let mut local = vec![Vec::<u8>::new(); SLOTS];
    for n in lo..hi {
        let qq = u32::try_from(n)?;
        let msg = email(qq);
        for algo in Algo::ALL {
            let slot = algo.index() * PARTITIONS + usize::from(digest(algo, msg.as_bytes())[0]);
            local[slot].extend_from_slice(&qq.to_le_bytes());
        }
    }
    for (slot, data) in local.iter().enumerate() {
        if !data.is_empty() {
            lock(&spills[slot]).write_all(data)?;
        }
    }
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
