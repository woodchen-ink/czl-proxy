//! 迁移清单: 逐字拷贝自 Go 版 pkg/sync/migrations.go (中控 sql_guard 按语句形态放行, 不要改写)
//!
//! 只能在末尾追加, 不修改既有项: 已应用的 id 记在 app_migrations, 改了也不会重跑

pub(super) struct Migration {
    pub id: &'static str,
    pub statements: &'static [&'static str],
}

pub(super) const MIGRATIONS: &[Migration] = &[
    Migration {
        id: "0001_initial_schema",
        statements: &[
            r#"CREATE TABLE IF NOT EXISTS path_stats (
				path TEXT PRIMARY KEY,
				request_count INTEGER DEFAULT 0,
				error_count INTEGER DEFAULT 0,
				bytes_transferred INTEGER DEFAULT 0,
				status_2xx INTEGER DEFAULT 0,
				status_3xx INTEGER DEFAULT 0,
				status_4xx INTEGER DEFAULT 0,
				status_5xx INTEGER DEFAULT 0,
				cache_hits INTEGER DEFAULT 0,
				cache_misses INTEGER DEFAULT 0,
				cache_hit_rate REAL DEFAULT 0.0,
				bytes_saved INTEGER DEFAULT 0,
				avg_latency TEXT,
				last_access_time INTEGER,
				updated_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_stats_request_count ON path_stats(request_count DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_stats_updated_at ON path_stats(updated_at)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_stats_last_access ON path_stats(last_access_time)"#,
            r#"CREATE TABLE IF NOT EXISTS banned_ips (
				ip TEXT PRIMARY KEY,
				ban_time INTEGER NOT NULL,
				ban_end_time INTEGER NOT NULL,
				reason TEXT,
				error_count INTEGER DEFAULT 0,
				is_active BOOLEAN DEFAULT 1,
				unban_time INTEGER,
				unban_reason TEXT,
				updated_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_banned_ips_ban_end_time ON banned_ips(ban_end_time)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_banned_ips_is_active ON banned_ips(is_active)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_banned_ips_updated_at ON banned_ips(updated_at)"#,
            r#"CREATE TABLE IF NOT EXISTS banned_ips_history (
				id INTEGER PRIMARY KEY AUTOINCREMENT,
				ip TEXT NOT NULL,
				ban_time INTEGER NOT NULL,
				ban_end_time INTEGER NOT NULL,
				reason TEXT,
				error_count INTEGER DEFAULT 0,
				unban_time INTEGER,
				unban_reason TEXT,
				created_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_banned_ips_history_ip ON banned_ips_history(ip)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_banned_ips_history_created_at ON banned_ips_history(created_at DESC)"#,
            r#"CREATE TABLE IF NOT EXISTS config_maps (
				path TEXT PRIMARY KEY,
				default_target TEXT NOT NULL,
				enabled BOOLEAN DEFAULT 1,
				extension_rules TEXT,
				cache_config TEXT,
				created_at INTEGER NOT NULL,
				updated_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_config_maps_enabled ON config_maps(enabled)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_config_maps_updated_at ON config_maps(updated_at)"#,
            r#"CREATE TABLE IF NOT EXISTS config_other (
				key TEXT PRIMARY KEY,
				value TEXT NOT NULL,
				description TEXT,
				updated_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_config_other_updated_at ON config_other(updated_at)"#,
        ],
    },
    Migration {
        id: "0002_add_metrics_tables",
        statements: &[
            r#"CREATE TABLE IF NOT EXISTS status_codes (
				status_code TEXT PRIMARY KEY,
				count INTEGER DEFAULT 0,
				updated_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_status_codes_updated_at ON status_codes(updated_at)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_status_codes_count ON status_codes(count DESC)"#,
            r#"CREATE TABLE IF NOT EXISTS latency_distribution (
				bucket TEXT PRIMARY KEY,
				count INTEGER DEFAULT 0,
				updated_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_latency_distribution_updated_at ON latency_distribution(updated_at)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_latency_distribution_count ON latency_distribution(count DESC)"#,
            r#"INSERT OR IGNORE INTO latency_distribution (bucket, count, updated_at) VALUES ('lt10ms', 0, 0)"#,
            r#"INSERT OR IGNORE INTO latency_distribution (bucket, count, updated_at) VALUES ('10-50ms', 0, 0)"#,
            r#"INSERT OR IGNORE INTO latency_distribution (bucket, count, updated_at) VALUES ('50-200ms', 0, 0)"#,
            r#"INSERT OR IGNORE INTO latency_distribution (bucket, count, updated_at) VALUES ('200-1000ms', 0, 0)"#,
            r#"INSERT OR IGNORE INTO latency_distribution (bucket, count, updated_at) VALUES ('gt1s', 0, 0)"#,
        ],
    },
    Migration {
        id: "0003_add_path_timeseries",
        statements: &[
            r#"CREATE TABLE IF NOT EXISTS path_timeseries (
				path TEXT NOT NULL,
				ts_hour INTEGER NOT NULL,
				node_id TEXT NOT NULL DEFAULT 'default',
				requests INTEGER DEFAULT 0,
				bytes INTEGER DEFAULT 0,
				errors INTEGER DEFAULT 0,
				updated_at INTEGER NOT NULL,
				PRIMARY KEY (path, ts_hour, node_id)
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_timeseries_ts_hour ON path_timeseries(ts_hour DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_timeseries_path ON path_timeseries(path)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_timeseries_updated_at ON path_timeseries(updated_at)"#,
        ],
    },
    Migration {
        id: "0004_add_referer_daily",
        statements: &[
            r#"CREATE TABLE IF NOT EXISTS referer_daily (
				host TEXT NOT NULL,
				ts_date INTEGER NOT NULL,
				node_id TEXT NOT NULL DEFAULT 'default',
				requests INTEGER DEFAULT 0,
				bytes INTEGER DEFAULT 0,
				errors INTEGER DEFAULT 0,
				updated_at INTEGER NOT NULL,
				PRIMARY KEY (host, ts_date, node_id)
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_referer_daily_ts_date ON referer_daily(ts_date DESC)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_referer_daily_host ON referer_daily(host)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_referer_daily_updated_at ON referer_daily(updated_at)"#,
        ],
    },
    Migration {
        id: "0005_add_config_maps_extra_config",
        statements: &[r#"ALTER TABLE config_maps ADD COLUMN extra_config TEXT"#],
    },
    Migration {
        id: "0006_node_scoped_metrics",
        statements: &[
            r#"DROP TABLE IF EXISTS path_stats"#,
            r#"CREATE TABLE path_stats (
				path TEXT NOT NULL,
				node_id TEXT NOT NULL DEFAULT 'default',
				request_count INTEGER DEFAULT 0,
				error_count INTEGER DEFAULT 0,
				bytes_transferred INTEGER DEFAULT 0,
				status_2xx INTEGER DEFAULT 0,
				status_3xx INTEGER DEFAULT 0,
				status_4xx INTEGER DEFAULT 0,
				status_5xx INTEGER DEFAULT 0,
				cache_hits INTEGER DEFAULT 0,
				cache_misses INTEGER DEFAULT 0,
				bytes_saved INTEGER DEFAULT 0,
				total_latency_ns INTEGER DEFAULT 0,
				last_access_time INTEGER,
				updated_at INTEGER NOT NULL,
				PRIMARY KEY (path, node_id)
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_stats_path ON path_stats(path)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_stats_node ON path_stats(node_id)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_path_stats_updated_at ON path_stats(updated_at)"#,
            r#"DROP TABLE IF EXISTS status_codes"#,
            r#"CREATE TABLE status_codes (
				status_code TEXT NOT NULL,
				node_id TEXT NOT NULL DEFAULT 'default',
				count INTEGER DEFAULT 0,
				updated_at INTEGER NOT NULL,
				PRIMARY KEY (status_code, node_id)
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_status_codes_node ON status_codes(node_id)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_status_codes_updated_at ON status_codes(updated_at)"#,
            r#"DROP TABLE IF EXISTS latency_distribution"#,
            r#"CREATE TABLE latency_distribution (
				bucket TEXT NOT NULL,
				node_id TEXT NOT NULL DEFAULT 'default',
				count INTEGER DEFAULT 0,
				updated_at INTEGER NOT NULL,
				PRIMARY KEY (bucket, node_id)
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_latency_distribution_node ON latency_distribution(node_id)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_latency_distribution_updated_at ON latency_distribution(updated_at)"#,
        ],
    },
    Migration {
        id: "0007_add_stats_resets",
        statements: &[
            r#"CREATE TABLE IF NOT EXISTS stats_resets (
				id INTEGER PRIMARY KEY AUTOINCREMENT,
				path TEXT NOT NULL DEFAULT '',
				reset_at INTEGER NOT NULL
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_stats_resets_reset_at ON stats_resets(reset_at)"#,
        ],
    },
    Migration {
        id: "0008_add_node_timeseries",
        statements: &[
            r#"CREATE TABLE IF NOT EXISTS node_timeseries (
				node_id TEXT NOT NULL,
				ts_hour INTEGER NOT NULL,
				requests INTEGER NOT NULL DEFAULT 0,
				bytes INTEGER NOT NULL DEFAULT 0,
				origin_bytes INTEGER NOT NULL DEFAULT 0,
				errors INTEGER NOT NULL DEFAULT 0,
				cache_hits INTEGER NOT NULL DEFAULT 0,
				cache_misses INTEGER NOT NULL DEFAULT 0,
				latency_ns INTEGER NOT NULL DEFAULT 0,
				big_bytes INTEGER NOT NULL DEFAULT 0,
				big_ns INTEGER NOT NULL DEFAULT 0,
				big_count INTEGER NOT NULL DEFAULT 0,
				speed_lt1 INTEGER NOT NULL DEFAULT 0,
				speed_1_5 INTEGER NOT NULL DEFAULT 0,
				speed_5_20 INTEGER NOT NULL DEFAULT 0,
				speed_20_50 INTEGER NOT NULL DEFAULT 0,
				speed_gt50 INTEGER NOT NULL DEFAULT 0,
				updated_at INTEGER NOT NULL DEFAULT 0,
				PRIMARY KEY (node_id, ts_hour)
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_node_timeseries_hour ON node_timeseries(ts_hour)"#,
        ],
    },
    Migration {
        id: "0009_referer_details_and_archive",
        statements: &[
            r#"ALTER TABLE referer_daily ADD COLUMN blocked INTEGER NOT NULL DEFAULT 0"#,
            r#"ALTER TABLE referer_daily ADD COLUMN redirected INTEGER NOT NULL DEFAULT 0"#,
            r#"ALTER TABLE referer_daily ADD COLUMN distinct_paths INTEGER NOT NULL DEFAULT 0"#,
            r#"ALTER TABLE referer_daily ADD COLUMN top_paths TEXT"#,
            r#"CREATE TABLE IF NOT EXISTS referer_hosts (
				host TEXT PRIMARY KEY,
				first_date INTEGER NOT NULL,
				last_date INTEGER NOT NULL,
				requests INTEGER NOT NULL DEFAULT 0,
				bytes INTEGER NOT NULL DEFAULT 0,
				errors INTEGER NOT NULL DEFAULT 0,
				blocked INTEGER NOT NULL DEFAULT 0,
				redirected INTEGER NOT NULL DEFAULT 0,
				peak_date INTEGER NOT NULL DEFAULT 0,
				peak_requests INTEGER NOT NULL DEFAULT 0,
				peak_paths TEXT,
				updated_at INTEGER NOT NULL DEFAULT 0
			)"#,
            r#"CREATE INDEX IF NOT EXISTS idx_referer_hosts_last_date ON referer_hosts(last_date)"#,
        ],
    },
];
