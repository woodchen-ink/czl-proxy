//! 表格式 (中控 `cloudflare-worker/src/public/avatar.ts` 按同一格式读取, 两边改动要同步):
//!
//! - `<algo>/<哈希首字节两位十六进制>.bin`, algo 为 md5 / sha256, 每种 256 个文件
//! - 文件头: 65537 个 u32 LE, 按哈希第 2~3 字节分组的累计条数 (第 i 组是 `[head[i], head[i+1])`)
//! - 正文: u32 LE 的 QQ 号, 按 `<QQ号>@qq.com` 的完整哈希升序排列
//!
//! 只存 QQ 号不存哈希: 查找时在组内二分, 每步现场计算候选号的哈希比较, 命中即已验证, 不会误判

use md5::Md5;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const PARTITIONS: usize = 256;
pub const BUCKETS_PER_PART: usize = 1 << 16;
pub const HEADER_BYTES: u64 = (BUCKETS_PER_PART as u64 + 1) * 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    Md5,
    Sha256,
}

impl Algo {
    pub const ALL: [Self; 2] = [Self::Md5, Self::Sha256];

    pub fn name(self) -> &'static str {
        match self {
            Self::Md5 => "md5",
            Self::Sha256 => "sha256",
        }
    }

    pub fn size(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha256 => 32,
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

/// QQ 号拼成 Gravatar 哈希原文 (已是小写, 无需再规范化)
pub fn email(qq: u32) -> String {
    format!("{qq}@qq.com")
}

/// 计算哈希, md5 只占前 16 字节, 其余为 0
pub fn digest(algo: Algo, msg: &[u8]) -> [u8; 32] {
    let mut h = [0u8; 32];
    match algo {
        Algo::Md5 => h[..16].copy_from_slice(&Md5::digest(msg)),
        Algo::Sha256 => h.copy_from_slice(&Sha256::digest(msg)),
    }
    h
}

pub fn part_path(dir: &Path, algo: Algo, part: usize) -> PathBuf {
    dir.join(algo.name()).join(format!("{part:02x}.bin"))
}

/// 每过 5% 打一行进度
pub fn report_progress(stage: &str, done: u64, total: u64) {
    let step = (total / 20).max(1);
    if done.is_multiple_of(step) || done == total {
        println!("{stage} {}%", done * 100 / total);
    }
}
