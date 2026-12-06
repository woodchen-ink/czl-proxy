//! 容器内自更新 (与 Go 版共用 `data/bin` 约定, 两版程序可互相升级 / 回退)
//!
//! 中控滚动升级经 RPC `upgrade` 下发目标版本, 节点从中控下载对应架构的程序 (中控代理 GitHub Release),
//! 校验 sha256 并试运行 `<bin> version` 后落到持久卷 `data/bin/proxy-go`, 优雅停服后 exec 原地换程序。
//!
//! 容器重启后入口仍是镜像程序, 由 [`launch`] 决定是否转交: `release.json` 记录升级时镜像程序的构建时间,
//! 镜像没换就用自更新程序, 换了 (容器重建) 以镜像为准并清掉 `data/bin`。新程序首次收到中控 `welcome`
//! 才算验证通过; 未验证前每转交一次计数, 满 3 次退回镜像程序 (防崩溃循环)。

use crate::version::VERSION;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

const BIN_DIR: &str = "data/bin";
/// 持久卷里的文件名, 旧镜像程序按它找自更新程序, 不随改名
const BIN_NAME: &str = "proxy-go";
const STATE_NAME: &str = "release.json";
const MAX_BIN_SIZE: u64 = 200 << 20;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    #[error("{0}")]
    Rejected(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("download: {0}")]
    Download(#[from] reqwest::Error),
}

fn rejected(msg: impl Into<String>) -> UpgradeError {
    UpgradeError::Rejected(msg.into())
}

/// `data/bin/release.json`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ReleaseState {
    version: String,
    build_time: i64,
    /// 升级时镜像程序的构建时间
    image_build_time: i64,
    /// 新程序已成功连上过中控
    healthy: bool,
    /// 未验证状态下被转交的次数
    attempts: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Asset {
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

/// 中控下发的升级参数; 下载地址由节点按中控地址自行拼, 不信任下发的 URL
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub build_time: i64,
    #[serde(default)]
    pub assets: HashMap<String, Asset>,
}

fn bin_path() -> PathBuf {
    Path::new(BIN_DIR).join(BIN_NAME)
}

fn state_path() -> PathBuf {
    Path::new(BIN_DIR).join(STATE_NAME)
}

/// Release 资产按 Go 的架构名登记
fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// 当前进程是否就是 `data/bin` 里的自更新程序
pub fn running_from_data() -> bool {
    let exe = std::env::current_exe().and_then(std::fs::canonicalize);
    let want = std::fs::canonicalize(bin_path());
    matches!((exe, want), (Ok(a), Ok(b)) if a == b)
}

fn read_state() -> Option<ReleaseState> {
    let b = std::fs::read(state_path()).ok()?;
    serde_json::from_slice(&b).ok()
}

fn write_state(st: &ReleaseState) -> std::io::Result<()> {
    let b = serde_json::to_vec(st).map_err(std::io::Error::other)?;
    let path = state_path();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, b)?;
    std::fs::rename(tmp, path)
}

/// 进程最早调用 (日志初始化之后, 运行时之前): 同一镜像下有自更新程序时 exec 过去, 成功则不返回
///
/// 构建时间为 0 (本地构建) 或非 Linux 时什么都不做
pub fn launch(build_time: i64) {
    if !cfg!(target_os = "linux") || build_time == 0 || running_from_data() {
        return;
    }
    let Some(mut st) = read_state() else {
        return;
    };
    if st.image_build_time != build_time {
        info!(
            image = build_time,
            recorded = st.image_build_time,
            "镜像已更新, 使用镜像程序并清理自更新程序"
        );
        let _ = std::fs::remove_dir_all(BIN_DIR);
        return;
    }
    if !st.healthy {
        if st.attempts >= MAX_ATTEMPTS {
            warn!(version = %st.version, attempts = st.attempts, "自更新程序多次启动都没连上中控, 退回镜像程序");
            let _ = std::fs::remove_dir_all(BIN_DIR);
            return;
        }
        st.attempts += 1;
        let _ = write_state(&st);
    }
    info!(version = %st.version, "转交给自更新程序");
    let err = exec_data_binary();
    warn!(error = %err, "exec 自更新程序失败, 继续使用镜像程序");
}

/// 用 `data/bin` 里的程序替换当前进程 (同 PID, 参数与环境不变); 只在失败时返回
pub fn exec_data_binary() -> std::io::Error {
    let target = match std::path::absolute(bin_path()) {
        Ok(p) => p,
        Err(e) => return e,
    };
    exec(&target)
}

#[cfg(unix)]
fn exec(target: &Path) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    std::process::Command::new(target)
        .args(std::env::args_os().skip(1))
        .exec()
}

#[cfg(not(unix))]
fn exec(_target: &Path) -> std::io::Error {
    std::io::Error::other("exec only supported on unix")
}

/// 自更新程序首次收到中控 `welcome` 后调用, 之后不再计入崩溃回退
pub fn mark_healthy() {
    if !running_from_data() {
        return;
    }
    let Some(mut st) = read_state() else {
        return;
    };
    if st.healthy {
        return;
    }
    st.healthy = true;
    st.attempts = 0;
    if let Err(e) = write_state(&st) {
        warn!(error = %e, "标记自更新程序可用失败");
    }
}

/// 一次只允许一个升级; 成功后由调用方触发停服 + exec
#[derive(Default)]
pub struct Upgrader {
    busy: AtomicBool,
}

impl Upgrader {
    /// 下载、校验、试运行并落盘新程序
    pub async fn apply(
        &self,
        http: &reqwest::Client,
        req: &Request,
        base: &str,
        token: &str,
        own_build_time: i64,
    ) -> Result<(), UpgradeError> {
        if !cfg!(target_os = "linux") {
            return Err(rejected("self-upgrade only supported on linux"));
        }
        if req.version.is_empty() || req.version.contains(['/', '\\', ' ']) {
            return Err(rejected(format!("invalid version {:?}", req.version)));
        }
        if req.version == VERSION {
            return Err(rejected(format!("already running {VERSION}")));
        }
        let asset = req
            .assets
            .get(arch())
            .filter(|a| a.sha256.len() == 64)
            .ok_or_else(|| {
                rejected(format!(
                    "release {} has no binary for {}",
                    req.version,
                    arch()
                ))
            })?;
        let from_data = running_from_data();
        if own_build_time == 0 && !from_data {
            // 镜像程序没注入构建时间, 容器重启后无法判断镜像是否换过, 自更新会悄悄失效
            return Err(rejected(
                "image binary has no build time, rebuild the container once before self-upgrade",
            ));
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(rejected("another upgrade is in progress"));
        }
        let result = self
            .install(http, req, asset, base, token, own_build_time, from_data)
            .await;
        self.busy.store(false, Ordering::Release);
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn install(
        &self,
        http: &reqwest::Client,
        req: &Request,
        asset: &Asset,
        base: &str,
        token: &str,
        own_build_time: i64,
        from_data: bool,
    ) -> Result<(), UpgradeError> {
        tokio::fs::create_dir_all(BIN_DIR).await?;
        let tmp = bin_path().with_extension("download");
        let url = format!(
            "{}/node/release/{}/{}",
            base.trim_end_matches('/'),
            req.version,
            arch()
        );
        let outcome = async {
            download(http, &url, token, &tmp, asset).await?;
            verify_runs(&tmp, &req.version).await
        }
        .await;
        if let Err(e) = outcome {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        // 自更新程序再升级: 镜像没变, 沿用原记录
        let image_build_time = if from_data {
            read_state().map_or(own_build_time, |s| s.image_build_time)
        } else {
            own_build_time
        };
        tokio::fs::rename(&tmp, bin_path()).await?;
        write_state(&ReleaseState {
            version: req.version.clone(),
            build_time: req.build_time,
            image_build_time,
            healthy: false,
            attempts: 0,
        })?;
        info!(version = %req.version, "新程序已就绪");
        Ok(())
    }
}

async fn download(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    dst: &Path,
    asset: &Asset,
) -> Result<(), UpgradeError> {
    let resp = http
        .get(url)
        .bearer_auth(token)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(rejected(format!(
            "download: HTTP {}",
            resp.status().as_u16()
        )));
    }
    let mut file = open_executable(dst).await?;
    let mut hasher = Sha256::new();
    let mut n: u64 = 0;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        n += chunk.len() as u64;
        if n > MAX_BIN_SIZE {
            return Err(rejected(format!("download: exceeds {MAX_BIN_SIZE} bytes")));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    file.sync_all().await?;
    if asset.size > 0 && n != asset.size {
        return Err(rejected(format!(
            "download: size {n}, expected {}",
            asset.size
        )));
    }
    let got = hex::encode(hasher.finalize());
    if !got.eq_ignore_ascii_case(&asset.sha256) {
        return Err(rejected(format!("sha256 mismatch: got {got}")));
    }
    Ok(())
}

async fn open_executable(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    opts.mode(0o755);
    opts.open(path).await
}

/// 试运行 `<bin> version`, 拦住架构不符 / 卷挂载了 noexec / 损坏的程序
async fn verify_runs(path: &Path, version: &str) -> Result<(), UpgradeError> {
    let out = tokio::time::timeout(
        VERIFY_TIMEOUT,
        tokio::process::Command::new(path)
            .arg("version")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| rejected("new binary timed out"))??;
    if !out.status.success() {
        return Err(rejected(format!(
            "new binary failed to run: {}",
            out.status
        )));
    }
    let got = String::from_utf8_lossy(&out.stdout);
    if !got.trim().starts_with(version) {
        return Err(rejected(format!(
            "new binary reports version {:?}, expected {version:?}",
            got.trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_json_matches_go() {
        let st = ReleaseState {
            version: "abc1234".into(),
            build_time: 1,
            image_build_time: 2,
            healthy: true,
            attempts: 0,
        };
        assert_eq!(
            serde_json::to_string(&st).unwrap_or_default(),
            r#"{"version":"abc1234","build_time":1,"image_build_time":2,"healthy":true,"attempts":0}"#
        );
    }

    #[test]
    fn arch_names_follow_go() {
        assert!(
            matches!(arch(), "amd64" | "arm64")
                || !matches!(std::env::consts::ARCH, "x86_64" | "aarch64")
        );
    }
}
