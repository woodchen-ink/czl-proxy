//! 按中控同样的读法查表 (两次区间读取 + 组内二分), 用于核对产物

use super::format::{Algo, HEADER_BYTES, digest, email, part_path};
use anyhow::{Context, bail};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub fn lookup(dir: &Path, hex_hash: &str) -> anyhow::Result<Option<u32>> {
    let target = hex::decode(hex_hash.trim().to_ascii_lowercase()).context("哈希不是十六进制")?;
    let Some(algo) = Algo::ALL.into_iter().find(|a| a.size() == target.len()) else {
        bail!(
            "哈希长度 {} 字节, 只支持 md5 (16) / sha256 (32)",
            target.len()
        );
    };
    let mut f = File::open(part_path(dir, algo, usize::from(target[0])))?;

    let bucket = u64::from(target[1]) << 8 | u64::from(target[2]);
    let mut head = [0u8; 8];
    read_at(&mut f, bucket * 4, &mut head)?;
    let start = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let end = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    if end <= start {
        return Ok(None);
    }
    let mut ids = vec![0u8; (end - start) as usize * 4];
    read_at(&mut f, HEADER_BYTES + u64::from(start) * 4, &mut ids)?;

    let qq_at =
        |i: usize| u32::from_le_bytes([ids[i * 4], ids[i * 4 + 1], ids[i * 4 + 2], ids[i * 4 + 3]]);
    let (mut lo, mut hi) = (0usize, ids.len() / 4);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let qq = qq_at(mid);
        let h = digest(algo, email(qq).as_bytes());
        match h[..algo.size()].cmp(&target[..]) {
            std::cmp::Ordering::Equal => return Ok(Some(qq)),
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    Ok(None)
}

fn read_at(f: &mut File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(buf)
}
