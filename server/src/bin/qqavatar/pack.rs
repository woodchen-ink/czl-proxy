//! 第二趟: 逐个分区读回 QQ 号, 重算哈希排序, 写出 "分组累计数 + 有序 QQ 号" 的表文件

use super::format::{
    Algo, BUCKETS_PER_PART, PARTITIONS, digest, email, part_path, report_progress,
};
use super::scatter::{scatter, spill_path};
use anyhow::{Context, bail};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// (哈希第 2~9 字节, 第 10~17 字节, QQ 号); 首字节同分区, 不必比较
type Entry = (u64, u64, u32);

pub fn build(out: &Path, min: u32, max: u32) -> anyhow::Result<()> {
    let tmp = out.join(".spill");
    fs::create_dir_all(&tmp)?;
    for algo in Algo::ALL {
        fs::create_dir_all(out.join(algo.name()))?;
    }
    scatter(&tmp, min, max).context("分区")?;
    let counts = pack_all(&tmp, out).context("排序写表")?;
    let want = u64::from(max) - u64::from(min) + 1;
    for algo in Algo::ALL {
        let got = counts[algo.index()];
        if got != want {
            bail!("{} 条数 {got}, 应为 {want}", algo.name());
        }
    }
    fs::remove_dir(&tmp)?;
    write_manifest(out, min, max, want)
}

/// 并发处理 2×256 个分区; 每个分区约 1700 万条, 内存约 400MB, 所以只用一半核
fn pack_all(tmp: &Path, out: &Path) -> anyhow::Result<[u64; 2]> {
    let counts = [AtomicU64::new(0), AtomicU64::new(0)];
    let total = (Algo::ALL.len() * PARTITIONS) as u64;
    let (next, done, failed) = (AtomicU64::new(0), AtomicU64::new(0), AtomicBool::new(false));
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let workers = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Relaxed);
                    if i >= total || failed.load(Relaxed) {
                        return;
                    }
                    let (algo, part) =
                        (Algo::ALL[i as usize / PARTITIONS], i as usize % PARTITIONS);
                    let res = pack_part(
                        &spill_path(tmp, algo, part),
                        &part_path(out, algo, part),
                        algo,
                        part,
                    )
                    .with_context(|| format!("{}/{part:02x}", algo.name()));
                    match res {
                        Ok(n) => {
                            counts[algo.index()].fetch_add(n, Relaxed);
                            report_progress("写表", done.fetch_add(1, Relaxed) + 1, total);
                        }
                        Err(e) => {
                            failed.store(true, Relaxed);
                            first_err
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get_or_insert(e);
                            return;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = first_err
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(e);
    }
    Ok(counts.map(AtomicU64::into_inner))
}

fn pack_part(src: &Path, dst: &Path, algo: Algo, part: usize) -> anyhow::Result<u64> {
    let raw = fs::read(src)?;
    let mut es: Vec<Entry> = Vec::with_capacity(raw.len() / 4);
    for chunk in raw.as_chunks::<4>().0 {
        let qq = u32::from_le_bytes(*chunk);
        let h = digest(algo, email(qq).as_bytes());
        if usize::from(h[0]) != part {
            bail!("QQ 号 {qq} 不属于该分区, 溢写文件可能损坏");
        }
        es.push((be_u64(&h[1..9]), be_u64(&h[9..17]), qq));
    }
    drop(raw);
    es.sort_unstable_by_key(|e| (e.0, e.1));
    write_part(dst, &es)?;
    fs::remove_file(src)?;
    Ok(es.len() as u64)
}

fn be_u64(b: &[u8]) -> u64 {
    b.iter().fold(0, |acc, &x| acc << 8 | u64::from(x))
}

/// 先写临时文件再改名, 中断后不会留下半截的表文件
fn write_part(dst: &Path, es: &[Entry]) -> anyhow::Result<()> {
    let mut head = vec![0u32; BUCKETS_PER_PART + 1];
    for e in es {
        head[(e.0 >> 48) as usize + 1] += 1;
    }
    for i in 1..head.len() {
        head[i] += head[i - 1];
    }
    let tmp = dst.with_extension("bin.tmp");
    let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
    for v in &head {
        w.write_all(&v.to_le_bytes())?;
    }
    for e in es {
        w.write_all(&e.2.to_le_bytes())?;
    }
    w.into_inner()
        .map_err(std::io::IntoInnerError::into_error)?
        .sync_all()?;
    fs::rename(&tmp, dst)?;
    Ok(())
}

fn write_manifest(out: &Path, min: u32, max: u32, count: u64) -> anyhow::Result<()> {
    let manifest = serde_json::json!({
        "min": min,
        "max": max,
        "count": count,
        "algos": Algo::ALL.map(Algo::name),
        "partitions": PARTITIONS,
        "buckets_per_partition": BUCKETS_PER_PART,
        "built_at": chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    fs::write(
        out.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(())
}
