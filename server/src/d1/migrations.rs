//! D1 schema 演进由节点持有, 启动时经 `/admin/sql/batch` 推送; worker 只是按白名单放行的 SQL 执行器
//!
//! 每个迁移连同 `app_migrations` 记录一起单独一个 batch (D1 batch 是事务), 第一个失败即停,
//! 下次启动从失败处续跑。与 Go 版共用 `app_migrations`, 已应用的 id 两版都会跳过。

mod schema;

use super::client::{D1Client, D1Error, SqlStatement};
use serde_json::Value;
use std::collections::HashSet;
use tracing::info;

const ENSURE_TABLE: &str = "CREATE TABLE IF NOT EXISTS app_migrations (
			id TEXT PRIMARY KEY,
			applied_at INTEGER NOT NULL
		)";
const RECORD: &str = "INSERT INTO app_migrations (id, applied_at) VALUES (?, ?)";

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("ensure app_migrations table: {0}")]
    EnsureTable(D1Error),
    #[error("load applied migrations: {0}")]
    LoadApplied(D1Error),
    #[error("apply migration {id}: {source}")]
    Apply { id: &'static str, source: D1Error },
}

#[derive(Debug, Default)]
pub struct MigrationReport {
    pub applied: Vec<&'static str>,
    pub skipped: usize,
}

pub async fn run(client: &D1Client, now_ms: i64) -> Result<MigrationReport, MigrationError> {
    client
        .execute_batch(&[SqlStatement::new(ENSURE_TABLE)])
        .await
        .map_err(MigrationError::EnsureTable)?;

    let rows = client
        .query("SELECT id FROM app_migrations", Vec::new())
        .await
        .map_err(MigrationError::LoadApplied)?;
    let applied: HashSet<&str> = rows
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str))
        .collect();

    let mut report = MigrationReport::default();
    for m in schema::MIGRATIONS {
        if applied.contains(m.id) {
            report.skipped += 1;
            continue;
        }
        let mut stmts: Vec<SqlStatement> =
            m.statements.iter().map(|s| SqlStatement::new(*s)).collect();
        stmts.push(SqlStatement::with_params(
            RECORD,
            vec![Value::from(m.id), Value::from(now_ms)],
        ));
        client
            .execute_batch(&stmts)
            .await
            .map_err(|source| MigrationError::Apply { id: m.id, source })?;
        info!(id = m.id, "迁移已应用");
        report.applied.push(m.id);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::schema::MIGRATIONS;

    #[test]
    fn ids_sorted_and_unique() {
        let ids: Vec<&str> = MIGRATIONS.iter().map(|m| m.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ids, sorted);
        assert_eq!(ids.len(), 9);
        assert!(MIGRATIONS.iter().all(|m| !m.statements.is_empty()));
    }
}
