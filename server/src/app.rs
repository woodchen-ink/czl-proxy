//! 启动装配: 节点身份 → D1 迁移 → 拉取配置 (失败退回快照只读) → 起 HTTP 服务

use crate::cache::Caches;
use crate::config::ConfigManager;
use crate::control::{self, HubEnv};
use crate::d1::{ConfigSync, D1Client, D1Env, RemoteConfig, migrations};
use crate::heartbeat::{Heartbeat, RESET_SEEN_FILE};
use crate::metrics::Metrics;
use crate::proxy::probe::Probe;
use crate::proxy::{mirror, upstream};
use crate::runtime::{Live, Snapshot};
use crate::security::{BAN_FILE, BanManager, BanParams, cleanup_interval_minutes};
use crate::upgrade::{self, Upgrader};
use crate::{node_id, router};
use anyhow::{Context, bail};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{error, info, warn};

pub const CONFIG_SNAPSHOT: &str = "data/config.json";
const LISTEN_ADDR: &str = "0.0.0.0:3336";
const MIGRATION_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIG_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// 停服时等在途请求的上限 (容器停止宽限期一般 10s)
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// 停服前最后一次心跳的上限 (与等在途请求合计不超过容器宽限期)
const FINAL_BEAT_TIMEOUT: Duration = Duration::from_secs(4);

/// 进程级共享状态
pub struct AppState {
    pub node_id: String,
    pub config: ConfigManager,
    /// 未接 D1 (单机部署) 时为空
    pub sync: Option<ConfigSync>,
    /// 由配置派生的路由表等, 配置变更时重建
    pub live: Live,
    /// 回源客户端 (连接池)
    pub upstream: reqwest::Client,
    /// 出站受限客户端 (mirror / 远程 favicon)
    pub mirror_client: reqwest::Client,
    pub probe: Probe,
    pub bans: BanManager,
    /// 代理与 mirror 的本地缓存
    pub caches: Caches,
    /// 中控地址与令牌 (WS 通道 / 清缓存转发 / 下载新程序); 未配置中控时为空
    pub hub: Option<HubEnv>,
    pub metrics: Arc<Metrics>,
    pub heartbeat: Heartbeat,
    pub upgrader: Upgrader,
    /// 置 true 请求停服后 exec `data/bin` 里的新程序 (自更新)
    pub restart: tokio::sync::watch::Sender<bool>,
}

/// 启动阶段得到的身份与配置, 其余运行时字段由 [`assemble`] 补齐
struct Core {
    node_id: String,
    config: ConfigManager,
    sync: Option<ConfigSync>,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub async fn run() -> anyhow::Result<()> {
    let state = Arc::new(assemble(init().await?)?);
    state.metrics.start();
    state.heartbeat.restore(&state).await;
    Heartbeat::spawn(&state);
    control::spawn(&state);
    state.caches.start();
    spawn_config_watcher(&state);
    spawn_ban_cleanup(&state);
    let listener = tokio::net::TcpListener::bind(LISTEN_ADDR)
        .await
        .with_context(|| format!("listen on {LISTEN_ADDR}"))?;
    info!(addr = LISTEN_ADDR, "代理服务已启动");

    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let app = router::build(Arc::clone(&state));
    let mut server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop_rx.wait_for(|s| *s).await;
        })
        .await
    });
    let mut restart_rx = state.restart.subscribe();
    tokio::select! {
        r = &mut server => {
            r.context("server task")?.context("serve")?;
            return Ok(());
        }
        () = shutdown_signal() => {}
        _ = restart_rx.wait_for(|r| *r) => info!("自更新: 开始停服"),
    }
    stop_tx.send_replace(true);
    // 停止接新请求后: 保存缓存索引与等在途请求 (最多 DRAIN_TIMEOUT) 并行
    let drain = async {
        if tokio::time::timeout(DRAIN_TIMEOUT, &mut server)
            .await
            .is_err()
        {
            warn!("在途请求未在时限内结束, 强制停止");
            server.abort();
        }
    };
    // 心跳在等在途请求之后: 让最后一批请求的统计也报上去
    let report = async {
        drain.await;
        let beat = state.heartbeat.beat(&state);
        if tokio::time::timeout(FINAL_BEAT_TIMEOUT, beat)
            .await
            .is_err()
        {
            warn!("停服前心跳未在时限内完成");
        }
    };
    tokio::join!(state.caches.save_all(), report);
    info!("服务已停止");
    if *state.restart.borrow() {
        // 只在失败时返回; 服务已停, 退出让容器重启策略拉起 (启动时会再转交一次新程序)
        let err = upgrade::exec_data_binary();
        bail!("exec 新程序失败: {err}");
    }
    Ok(())
}

fn assemble(core: Core) -> anyhow::Result<AppState> {
    let upstream = upstream::build_client().context("build upstream client")?;
    let caches = Caches::open(&core.config.current()).context("open cache dirs")?;
    let snapshot = Snapshot::build(core.config.current(), &core.node_id);
    info!(paths = snapshot.routes.len(), "路由表已就绪");
    Ok(AppState {
        live: Live::new(snapshot),
        probe: Probe::new(upstream.clone()),
        upstream,
        mirror_client: mirror::build_client().context("build mirror client")?,
        bans: BanManager::load(BAN_FILE),
        caches,
        hub: HubEnv::from_env(),
        upgrader: Upgrader::default(),
        restart: tokio::sync::watch::Sender::new(false),
        metrics: Metrics::new(),
        heartbeat: Heartbeat::new(RESET_SEEN_FILE),
        node_id: core.node_id,
        config: core.config,
        sync: core.sync,
    })
}

/// 配置变更 → 重建派生状态并清空探测缓存
fn spawn_config_watcher(state: &Arc<AppState>) {
    let state = Arc::clone(state);
    let mut rx = state.config.subscribe();
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let cfg = rx.borrow_and_update().clone();
            let snapshot = Snapshot::build(cfg, &state.node_id);
            info!(paths = snapshot.routes.len(), "配置已更新, 路由表已重建");
            state.caches.apply_config(&snapshot.config);
            state.live.set(snapshot);
            state.probe.clear();
        }
    });
}

/// 定期清理 404 计数与过期封禁, 间隔随配置
fn spawn_ban_cleanup(state: &Arc<AppState>) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        loop {
            let cfg = state.live.get().config.clone();
            let minutes = cleanup_interval_minutes(&cfg.security.ip_ban);
            tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
            let cfg = state.live.get().config.clone();
            state
                .bans
                .cleanup(BanParams::from_config(&cfg.security.ip_ban));
        }
    });
}

async fn init() -> anyhow::Result<Core> {
    let d1 = D1Env::from_env();
    let node_id = node_id::resolve(d1.is_some()).await;

    let Some(env) = d1 else {
        info!("未配置 D1_SYNC_URL / D1_SYNC_TOKEN, 以本地配置运行");
        let config = ConfigManager::from_file(CONFIG_SNAPSHOT)?;
        return Ok(Core {
            node_id,
            config,
            sync: None,
        });
    };

    let sync = ConfigSync::new(D1Client::new(&env.url, &env.token)?);
    run_migrations(sync.client()).await;
    let config = load_config(&sync).await?;
    Ok(Core {
        node_id,
        config,
        sync: Some(sync),
    })
}

/// 迁移失败不阻断启动, 下次启动续跑
async fn run_migrations(client: &D1Client) {
    match tokio::time::timeout(MIGRATION_TIMEOUT, migrations::run(client, now_ms())).await {
        Ok(Ok(r)) if r.applied.is_empty() => info!(tracked = r.skipped, "schema 已是最新"),
        Ok(Ok(r)) => info!(applied = ?r.applied, skipped = r.skipped, "已应用新迁移"),
        Ok(Err(e)) => error!(error = %e, "自动迁移失败, 下次启动重试"),
        Err(_) => error!("自动迁移超时, 下次启动重试"),
    }
}

async fn load_config(sync: &ConfigSync) -> anyhow::Result<ConfigManager> {
    let fetched = tokio::time::timeout(CONFIG_FETCH_TIMEOUT, sync.fetch()).await;
    match fetched {
        Ok(Ok(RemoteConfig::Found { data, version })) => {
            let config = ConfigManager::from_value(CONFIG_SNAPSHOT, data)?;
            sync.advance_cursor(version);
            // 快照的身份是"最近一次成功同步的线上配置", D1 不可达时才是可信兜底
            config.save_snapshot();
            Ok(config)
        }
        Ok(Ok(RemoteConfig::Empty)) => {
            let config = ConfigManager::from_file(CONFIG_SNAPSHOT)?;
            if let Err(e) = sync.seed(&config.current(), now_ms()).await {
                warn!(error = %e, "播种本地配置失败");
            }
            Ok(config)
        }
        Ok(Err(e)) => fallback_to_snapshot(&e.to_string()),
        Err(_) => fallback_to_snapshot("timeout"),
    }
}

/// 接了 D1 却拉不到配置: 有快照就只读服务 (下一次心跳自动拉齐), 没快照拒绝以空白配置启动
fn fallback_to_snapshot(reason: &str) -> anyhow::Result<ConfigManager> {
    if !Path::new(CONFIG_SNAPSHOT).exists() {
        bail!(
            "已启用 D1 但无法拉取线上配置 ({reason}), 且本地无配置快照 ({CONFIG_SNAPSHOT}): \
             拒绝以空白配置启动, 请确认 D1_SYNC_URL 可达后重启"
        );
    }
    let config = ConfigManager::from_file(CONFIG_SNAPSHOT)?;
    warn!(
        reason,
        paths = config.current().map.len(),
        "未能取到线上配置, 使用本地快照兜底; 快照可能落后于线上, 心跳成功后自动拉齐"
    );
    Ok(config)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!(error = %e, "监听 Ctrl-C 失败");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                error!(error = %e, "监听 SIGTERM 失败");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
    info!("收到停止信号, 开始停服");
}
