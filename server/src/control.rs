//! 节点 ↔ 中控 (Worker Hub DO) 的 WebSocket 通道: 有序指令 / RPC / 15s 实时快照
//!
//! - 节点上行 `hello` / `snapshot` / `ack` / `rpc_res`, 中控下行 `welcome` / `cmd` / `rpc`
//! - 保活是纯文本 `ping`, 中控 auto-response 回 `pong` (不唤醒 DO)
//! - 指令按 seq 有序, 执行后落盘游标 (`data/control_cursor`); 重连 hello 带游标, 中控补发之后的指令。
//!   游标为 0 只快进不重放 (新节点与丢文件无法区分, 重放会把历史"清空统计"施加到新节点)

mod commands;
mod protocol;
mod rpc;

use crate::app::{AppState, now_ms};
use crate::upgrade;
use crate::version::VERSION;
use futures_util::{SinkExt, StreamExt};
use protocol::{Hello, Inbound, RpcResult, Snapshot, SnapshotMsg};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tracing::{info, warn};

const CURSOR_FILE: &str = "data/control_cursor";
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(15);
const PING_INTERVAL: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(70);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const CMD_QUEUE: usize = 1024;
/// 升级 RPC 成功后先把结果回给中控, 稍等再停服切换
const RESTART_DELAY: Duration = Duration::from_millis(500);
const EGRESS_IP_API: &str = "https://ip.czl.net/api/query";

/// 中控地址与令牌: `CONTROL_URL`, 缺省用 `D1_SYNC_URL` (同一个 Worker); 令牌复用 `D1_SYNC_TOKEN`
#[derive(Debug, Clone)]
pub struct HubEnv {
    pub base: String,
    pub token: String,
}

impl HubEnv {
    pub fn from_env() -> Option<Self> {
        let env = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let token = env("D1_SYNC_TOKEN")?;
        let base = env("CONTROL_URL").or_else(|| env("D1_SYNC_URL"))?;
        Some(Self {
            base: base.trim_end_matches('/').to_owned(),
            token,
        })
    }

    fn ws_url(&self) -> Option<String> {
        let mut u = url::Url::parse(&self.base).ok()?;
        let scheme = match u.scheme() {
            "https" => "wss",
            "http" => "ws",
            _ => return None,
        };
        u.set_scheme(scheme).ok()?;
        u.set_path("/node/ws");
        u.set_query(None);
        Some(u.into())
    }
}

#[derive(Debug, thiserror::Error)]
enum SessionError {
    #[error("connect: {0}")]
    Connect(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("connect timeout")]
    ConnectTimeout,
    #[error("read timeout")]
    ReadTimeout,
    #[error("closed by server")]
    Closed,
    #[error("command queue full")]
    QueueFull,
    #[error("invalid header value")]
    Header,
}

/// 通道参数 (测试用来避开 `data/` 与外网)
#[derive(Debug, Clone)]
pub struct Options {
    pub cursor_file: PathBuf,
    /// 连接前查出口 IP 供中控匹配回源主机名
    pub lookup_egress: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cursor_file: PathBuf::from(CURSOR_FILE),
            lookup_egress: true,
        }
    }
}

pub struct Client {
    hub: HubEnv,
    opts: Options,
    ws_url: String,
    node_id: String,
    cursor: AtomicI64,
    /// 当前会话的发送队列; 断线时为空
    outbox: Mutex<Option<mpsc::Sender<String>>>,
}

/// 起中控通道; 未配置中控时不启用 (单机部署)
pub fn spawn(state: &Arc<AppState>) {
    spawn_with(state, Options::default());
}

pub fn spawn_with(state: &Arc<AppState>, opts: Options) {
    let Some(hub) = state.hub.clone() else {
        info!("未配置中控地址或令牌, 不连接中控");
        return;
    };
    let Some(ws_url) = hub.ws_url() else {
        warn!(base = %hub.base, "中控地址无效");
        return;
    };
    let client = Arc::new(Client {
        hub,
        ws_url,
        node_id: state.node_id.clone(),
        cursor: AtomicI64::new(read_cursor(&opts.cursor_file)),
        opts,
        outbox: Mutex::new(None),
    });
    let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
    tokio::spawn(commands::run(
        Arc::clone(state),
        Arc::clone(&client),
        cmd_rx,
    ));
    info!(url = %client.ws_url, node = %client.node_id, "中控通道已启动");
    tokio::spawn(client.run(Arc::clone(state), cmd_tx));
}

impl Client {
    fn cursor(&self) -> i64 {
        self.cursor.load(Ordering::Acquire)
    }

    fn set_cursor(&self, seq: i64) {
        self.cursor.store(seq, Ordering::Release);
        let file = &self.opts.cursor_file;
        let tmp = file.with_extension("tmp");
        let written = file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&tmp, seq.to_string()))
            .and_then(|()| std::fs::rename(&tmp, file));
        if let Err(e) = written {
            warn!(error = %e, "写入指令游标失败");
        }
    }

    async fn send_text(&self, text: String) -> bool {
        let tx = self
            .outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match tx {
            Some(tx) => tx.send(text).await.is_ok(),
            None => false,
        }
    }

    async fn send_json<T: Serialize>(&self, v: &T) {
        match serde_json::to_string(v) {
            Ok(s) => {
                if !self.send_text(s).await {
                    warn!("未连上中控, 消息未发出");
                }
            }
            Err(e) => warn!(error = %e, "序列化上行消息失败"),
        }
    }

    async fn run(self: Arc<Self>, state: Arc<AppState>, cmd_tx: mpsc::Sender<Inbound>) {
        let (ipv4, ipv6) = if self.opts.lookup_egress {
            egress_ip(&state.upstream).await
        } else {
            Default::default()
        };
        let mut backoff = Duration::from_secs(1);
        loop {
            let started = Instant::now();
            let err = self.session(&state, &cmd_tx, &ipv4, &ipv6).await;
            if started.elapsed() > Duration::from_secs(60) {
                backoff = Duration::from_secs(1);
            }
            warn!(error = %err, backoff_secs = backoff.as_secs(), "中控连接中断, 稍后重连");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// 一次完整连接; 返回即代表连接已断
    async fn session(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        cmd_tx: &mpsc::Sender<Inbound>,
        ipv4: &str,
        ipv6: &str,
    ) -> SessionError {
        let ws = match self.connect().await {
            Ok(ws) => ws,
            Err(e) => return e,
        };
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::channel::<String>(64);
        *self.outbox.lock().unwrap_or_else(PoisonError::into_inner) = Some(out_tx);

        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                let sent =
                    tokio::time::timeout(WRITE_TIMEOUT, sink.send(Message::text(text))).await;
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        self.send_json(&Hello {
            t: "hello",
            node_id: &self.node_id,
            version: VERSION,
            cursor: self.cursor(),
            ipv4: ipv4.to_owned(),
            ipv6: ipv6.to_owned(),
            hostname: hostname(),
        })
        .await;
        info!(cursor = self.cursor(), "已连上中控");
        let ticker = tokio::spawn(Arc::clone(self).tick(Arc::clone(state)));

        let err = loop {
            let frame = match tokio::time::timeout(READ_TIMEOUT, stream.next()).await {
                Err(_) => break SessionError::ReadTimeout,
                Ok(None) => break SessionError::Closed,
                Ok(Some(Err(e))) => break SessionError::Connect(e),
                Ok(Some(Ok(f))) => f,
            };
            let text = match frame {
                Message::Text(t) => t,
                Message::Close(_) => break SessionError::Closed,
                _ => continue,
            };
            if text.as_str() == "pong" {
                continue;
            }
            let msg: Inbound = match serde_json::from_str(text.as_str()) {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "无法解析中控消息");
                    continue;
                }
            };
            if let Err(e) = self.dispatch(state, cmd_tx, msg) {
                break e;
            }
        };
        *self.outbox.lock().unwrap_or_else(PoisonError::into_inner) = None;
        ticker.abort();
        writer.abort();
        err
    }

    async fn connect(
        &self,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        SessionError,
    > {
        let mut req = self.ws_url.as_str().into_client_request()?;
        let h = req.headers_mut();
        let auth = HeaderValue::from_str(&format!("Bearer {}", self.hub.token))
            .map_err(|_| SessionError::Header)?;
        h.insert("Authorization", auth);
        h.insert(
            "X-Node-Id",
            HeaderValue::from_str(&self.node_id).map_err(|_| SessionError::Header)?,
        );
        match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(req)).await {
            Ok(Ok((ws, _))) => Ok(ws),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(SessionError::ConnectTimeout),
        }
    }

    fn dispatch(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        cmd_tx: &mpsc::Sender<Inbound>,
        msg: Inbound,
    ) -> Result<(), SessionError> {
        match msg.t.as_str() {
            "welcome" => {
                // 自更新程序首次连上中控即视为可用, 之后容器重启不再按崩溃计数回退
                upgrade::mark_healthy();
                // 游标为 0: 新节点或丢了游标文件, 只快进不重放; 中控序号比游标还小: 指令日志被重建过, 跟随中控
                let cur = self.cursor();
                if (cur == 0 && msg.latest_seq > 0) || msg.latest_seq < cur {
                    self.set_cursor(msg.latest_seq);
                }
            }
            // 不能丢: 丢了后面的指令照常执行并推进游标, 这条就永远补不回来; 断线让中控按游标重发
            "cmd" => cmd_tx.try_send(msg).map_err(|_| SessionError::QueueFull)?,
            "rpc" => {
                let (this, state) = (Arc::clone(self), Arc::clone(state));
                tokio::spawn(async move { this.handle_rpc(&state, msg).await });
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_rpc(&self, state: &AppState, msg: Inbound) {
        let result = rpc::call(
            state,
            &self.hub.base,
            &self.hub.token,
            &msg.method,
            msg.params,
        )
        .await;
        let upgraded = msg.method == "upgrade" && result.is_ok();
        let (ok, data, error) = match result {
            Ok(v) => (true, v, String::new()),
            Err(e) => (false, Value::Null, e),
        };
        self.send_json(&RpcResult {
            t: "rpc_res",
            id: msg.id,
            ok,
            data,
            error,
        })
        .await;
        // 新程序已就绪: 结果先回给中控, 再停服切换 (进程被替换)
        if upgraded {
            tokio::time::sleep(RESTART_DELAY).await;
            info!("请求停服并切换到新程序");
            state.restart.send_replace(true);
        }
    }

    /// 定时保活与实时快照 (连上即推一次)
    async fn tick(self: Arc<Self>, state: Arc<AppState>) {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await;
        let mut snap = tokio::time::interval(SNAPSHOT_INTERVAL);
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if !self.send_text("ping".to_owned()).await {
                        return;
                    }
                }
                _ = snap.tick() => self.push_snapshot(&state).await,
            }
        }
    }

    async fn push_snapshot(&self, state: &AppState) {
        let live = state.metrics.live();
        let mut cache = BTreeMap::new();
        cache.insert("proxy", state.caches.proxy.stats());
        cache.insert("mirror", state.caches.mirror.stats());
        let config_version = state.sync.as_ref().map_or(0, |s| s.cursor());
        self.send_json(&SnapshotMsg {
            t: "snapshot",
            data: Snapshot {
                live,
                at: now_ms(),
                cache,
                config_version,
            },
        })
        .await;
    }
}

fn read_cursor(file: &std::path::Path) -> i64 {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// 查本机出口 IP 供中控匹配回源主机名; 失败返回空, 不影响连接
async fn egress_ip(http: &reqwest::Client) -> (String, String) {
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Body {
        data: Data,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Data {
        ip: String,
    }
    let resp = http
        .get(EGRESS_IP_API)
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let ip = match resp {
        Ok(r) => r
            .json::<Body>()
            .await
            .map(|b| b.data.ip)
            .unwrap_or_default(),
        Err(_) => String::new(),
    };
    if ip.contains(':') {
        (String::new(), ip)
    } else {
        (ip, String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_from_base() {
        let hub = HubEnv {
            base: "https://i-manage.czl.net".into(),
            token: "t".into(),
        };
        assert_eq!(
            hub.ws_url().as_deref(),
            Some("wss://i-manage.czl.net/node/ws")
        );
        let hub = HubEnv {
            base: "ftp://x".into(),
            token: "t".into(),
        };
        assert!(hub.ws_url().is_none());
    }
}
