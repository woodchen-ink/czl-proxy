//! qqavatar: 生成 "QQ 邮箱哈希 → QQ 号" 对照表, 供中控 `/avatar` 把 Gravatar 哈希还原成 QQ 头像
//!
//! ```text
//! cargo run --release -p czl-proxy --bin qqavatar -- build  -out D:\qqavatar [-min 10000] [-max 4294967295]
//! cargo run --release -p czl-proxy --bin qqavatar -- lookup -out D:\qqavatar <md5 或 sha256 哈希>
//! ```
//!
//! 产物 (表格式见 [`format`]) 用 `scripts/qqavatar-upload.ps1` 上传到 R2 桶 `proxy-go-qqavatar` (沿用旧名)。
//! 本地离线工具, 不进节点镜像。bin 是 crate 根, 子模块需 `#[path]` 指到 `qqavatar/` 目录。

#[path = "qqavatar/format.rs"]
mod format;
#[path = "qqavatar/lookup.rs"]
mod lookup;
#[path = "qqavatar/pack.rs"]
mod pack;
#[path = "qqavatar/scatter.rs"]
mod scatter;

use anyhow::{Context, bail};
use std::path::PathBuf;
use std::time::Instant;

const USAGE: &str =
    "用法: qqavatar build -out <目录> [-min N] [-max N] | qqavatar lookup -out <目录> <哈希>";

fn main() {
    if let Err(e) = run() {
        eprintln!("错误: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let opts = Opts::parse(args)?;
    match cmd.as_str() {
        "build" => {
            if !opts.positional.is_empty() {
                bail!("{USAGE}");
            }
            let (min, max) = (opts.min.unwrap_or(10_000), opts.max.unwrap_or(u32::MAX));
            if min == 0 || min > max {
                bail!("参数无效: 0 < min <= max <= {}", u32::MAX);
            }
            let start = Instant::now();
            pack::build(&opts.out, min, max)?;
            println!("完成, 用时 {}s", start.elapsed().as_secs());
        }
        "lookup" => {
            let [hash] = opts.positional.as_slice() else {
                bail!("{USAGE}");
            };
            match lookup::lookup(&opts.out, hash)? {
                Some(qq) => println!("{qq}"),
                None => println!("未命中"),
            }
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

struct Opts {
    out: PathBuf,
    min: Option<u32>,
    max: Option<u32>,
    positional: Vec<String>,
}

impl Opts {
    /// 与 Go 版 flag 一致: `-out` / `--out` 均可, 值放在下一个参数
    fn parse(mut args: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        let (mut out, mut min, mut max, mut positional) = (None, None, None, Vec::new());
        while let Some(a) = args.next() {
            let mut value = |name: &str| args.next().with_context(|| format!("{name} 缺少取值"));
            match a.trim_start_matches('-') {
                "out" if a.starts_with('-') => out = Some(PathBuf::from(value("-out")?)),
                "min" if a.starts_with('-') => min = Some(value("-min")?.parse().context("-min")?),
                "max" if a.starts_with('-') => max = Some(value("-max")?.parse().context("-max")?),
                _ => positional.push(a),
            }
        }
        let out = out.with_context(|| format!("-out 必填\n{USAGE}"))?;
        Ok(Self {
            out,
            min,
            max,
            positional,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::format::{Algo, digest, email};
    use super::{lookup::lookup, pack::build};

    #[test]
    fn build_and_lookup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (min, max) = (10_000, 210_000);
        build(dir.path(), min, max)?;
        for qq in [min, 12_345, 99_999, 123_456, max] {
            let e = email(qq);
            for algo in Algo::ALL {
                let h = hex::encode(&digest(algo, e.as_bytes())[..algo.size()]);
                assert_eq!(lookup(dir.path(), &h)?, Some(qq), "{qq} {h}");
            }
        }
        // 号段外与非 QQ 邮箱都不应命中
        for addr in ["9999@qq.com", "210001@qq.com", "someone@example.com"] {
            let h = hex::encode(&digest(Algo::Md5, addr.as_bytes())[..16]);
            assert_eq!(lookup(dir.path(), &h)?, None, "{addr}");
        }
        Ok(())
    }
}
