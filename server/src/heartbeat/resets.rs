//! 重置代际: 中控重置统计时写 marker 到 D1 `stats_resets`, 节点经心跳下行收到比位点新的 marker
//! → 清零本地内存 → 删掉自己在 D1 的行 → 推进位点 (`data/reset_seen`, 只进不退)
//!
//! 删行失败不推进位点, 下个心跳重新带回同一 marker 再试 (重复清零只丢几分钟增量, 换来一定收敛)。
//! SQL 必须与中控 `sql_guard.ts` 白名单逐字一致。

use crate::d1::{D1Client, D1Error, SqlStatement, StatsReset};
use crate::metrics::Metrics;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, PoisonError};
use tracing::{info, warn};

const SQL_LATEST: &str = "SELECT MAX(reset_at) AS latest FROM stats_resets";
const SQL_SINCE: &str =
    "SELECT id, path, reset_at FROM stats_resets WHERE reset_at > ? ORDER BY reset_at ASC LIMIT 50";
const SQL_DELETE_OWN: &str = "DELETE FROM path_stats WHERE node_id = ?";
const SQL_DELETE_OWN_PREFIX: &str =
    "DELETE FROM path_stats WHERE node_id = ? AND (path = ? OR path LIKE ?)";
const SQL_PRUNE: &str = "DELETE FROM stats_resets WHERE reset_at < ?";

pub struct ResetSeen {
    file: PathBuf,
    /// 已应用的代际位点 (ms); 文件存在且可解析时才有值
    seen: AtomicI64,
    /// 文件里读到的位点是否可信 (缺失 / 损坏时启动只快进不重放)
    file_ok: bool,
    /// 串行化"推进 + 落盘", 文件才不会被旧值反超覆盖
    write_lock: Mutex<()>,
}

impl ResetSeen {
    pub fn load(file: PathBuf) -> Self {
        let parsed = std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok());
        Self {
            file,
            seen: AtomicI64::new(parsed.unwrap_or(0)),
            file_ok: parsed.is_some(),
            write_lock: Mutex::new(()),
        }
    }

    pub fn seen(&self) -> i64 {
        self.seen.load(Ordering::Acquire)
    }

    fn mark_applied(&self, reset_at: i64) {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if reset_at <= self.seen() {
            return;
        }
        self.seen.store(reset_at, Ordering::Release);
        if let Some(dir) = self.file.parent()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            warn!(error = %e, "创建重置位点目录失败");
            return;
        }
        let tmp = self.file.with_extension("tmp");
        let written = std::fs::write(&tmp, reset_at.to_string())
            .and_then(|()| std::fs::rename(&tmp, &self.file));
        if let Err(e) = written {
            warn!(error = %e, "写入重置位点文件失败");
        }
    }

    /// 启动时对齐代际, 在内存计数恢复之后调用
    ///
    /// 位点文件缺失或损坏: 无法区分新节点与丢文件的老节点, 重放历史 marker 可能误清合法数据,
    /// 只快进到最新 marker 不应用
    pub async fn catch_up(&self, client: &D1Client, metrics: &Metrics, node_id: &str) {
        if !self.file_ok {
            match latest(client).await {
                Ok(v) if v > 0 => self.mark_applied(v),
                Ok(_) => {}
                Err(e) => {
                    warn!(error = %e, "查询最新重置代际失败, 位点从当前时刻起算");
                    self.mark_applied(crate::app::now_ms());
                }
            }
            return;
        }
        match since(client, self.seen()).await {
            Ok(resets) => {
                let n = self.apply(client, metrics, node_id, &resets).await;
                if n > 0 {
                    info!(applied = n, "启动补应用了重置代际");
                }
            }
            Err(e) => warn!(error = %e, "启动补应用重置代际失败, 下个心跳重试"),
        }
    }

    /// 按代际升序应用; 返回实际应用条数
    pub async fn apply(
        &self,
        client: &D1Client,
        metrics: &Metrics,
        node_id: &str,
        resets: &[StatsReset],
    ) -> usize {
        let mut applied = 0;
        for r in resets {
            if r.reset_at <= self.seen() {
                continue;
            }
            let zeroed = metrics.zero_paths(&r.path);
            if let Err(e) = client.execute_batch(&[delete_own(node_id, &r.path)]).await {
                warn!(path = %r.path, error = %e, "应用重置代际时删除 D1 行失败, 下个心跳重试");
                break;
            }
            self.mark_applied(r.reset_at);
            let scope = if r.path.is_empty() {
                "全部路径"
            } else {
                &r.path
            };
            info!(scope, zeroed, reset_at = r.reset_at, "已应用重置代际");
            applied += 1;
        }
        applied
    }
}

fn delete_own(node_id: &str, prefix: &str) -> SqlStatement {
    if prefix.is_empty() {
        SqlStatement::with_params(SQL_DELETE_OWN, vec![json!(node_id)])
    } else {
        SqlStatement::with_params(
            SQL_DELETE_OWN_PREFIX,
            vec![json!(node_id), json!(prefix), json!(format!("{prefix}/%"))],
        )
    }
}

async fn latest(client: &D1Client) -> Result<i64, D1Error> {
    let rows = client.query(SQL_LATEST, Vec::new()).await?;
    Ok(rows
        .first()
        .and_then(|r| r.get("latest"))
        .and_then(Value::as_f64)
        .map_or(0, |v| v as i64))
}

async fn since(client: &D1Client, seen: i64) -> Result<Vec<StatsReset>, D1Error> {
    let rows = client.query(SQL_SINCE, vec![json!(seen)]).await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| serde_json::from_value(Value::Object(r)).ok())
        .collect())
}

pub async fn prune(client: &D1Client, cutoff_ms: i64) -> Result<(), D1Error> {
    client
        .execute_batch(&[SqlStatement::with_params(SQL_PRUNE, vec![json!(cutoff_ms)])])
        .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn mark_is_monotonic_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data").join("reset_seen");
        let r = ResetSeen::load(file.clone());
        assert!(!r.file_ok);
        r.mark_applied(100);
        r.mark_applied(50);
        assert_eq!(r.seen(), 100);
        let again = ResetSeen::load(file);
        assert!(again.file_ok);
        assert_eq!(again.seen(), 100);
    }

    #[test]
    fn delete_statement_shapes() {
        assert_eq!(delete_own("n", "").sql, SQL_DELETE_OWN);
        let s = delete_own("n", "/a");
        assert_eq!(s.sql, SQL_DELETE_OWN_PREFIX);
        assert_eq!(s.params[2], json!("/a/%"));
    }
}
