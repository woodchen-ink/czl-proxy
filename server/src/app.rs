//! 启动装配: 节点身份 → D1 迁移 → 拉取配置 (失败退回快照只读) → 起 HTTP 服务

use crate::config::ConfigManager;
use crate::d1::{ConfigSync, D1Client, D1Env, RemoteConfig, migrations};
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

/// 进程级共享状态
pub struct AppState {
    pub node_id: String,
    pub config: ConfigManager,
    /// 未接 D1 (单机部署) 时为空
    pub sync: Option<ConfigSync>,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub async fn run() -> anyhow::Result<()> {
    let state = Arc::new(init().await?);
    let listener = tokio::net::TcpListener::bind(LISTEN_ADDR)
        .await
        .with_context(|| format!("listen on {LISTEN_ADDR}"))?;
    info!(addr = LISTEN_ADDR, "代理服务已启动");
    axum::serve(
        listener,
        router::build(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("serve")?;
    info!("服务已停止");
    Ok(())
}

async fn init() -> anyhow::Result<AppState> {
    let d1 = D1Env::from_env();
    let node_id = node_id::resolve(d1.is_some()).await;

    let Some(env) = d1 else {
        info!("未配置 D1_SYNC_URL / D1_SYNC_TOKEN, 以本地配置运行");
        let config = ConfigManager::from_file(CONFIG_SNAPSHOT)?;
        return Ok(AppState {
            node_id,
            config,
            sync: None,
        });
    };

    let sync = ConfigSync::new(D1Client::new(&env.url, &env.token)?);
    run_migrations(sync.client()).await;
    let config = load_config(&sync).await?;
    Ok(AppState {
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
