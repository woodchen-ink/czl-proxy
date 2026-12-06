//! 由配置派生、请求侧只读的运行时状态 (路由表 / 全局 Referer 策略 / 访客 IP 解析), 配置变更时整体重建

use crate::config::Config;
use crate::proxy::routes::RouteTable;
use crate::security::{ClientIpResolver, RefererPolicy};
use std::sync::{Arc, PoisonError, RwLock};

pub struct Snapshot {
    pub config: Arc<Config>,
    pub routes: RouteTable,
    /// 全局规则恒为黑名单
    pub global_referer: Option<RefererPolicy>,
    pub client_ip: ClientIpResolver,
}

impl Snapshot {
    pub fn build(config: Arc<Config>, node_id: &str) -> Self {
        Self {
            routes: RouteTable::build(&config, node_id),
            global_referer: RefererPolicy::build(&config.security.referer_ban, node_id, false),
            client_ip: ClientIpResolver::new(&config.security.effective_trusted_proxies()),
            config,
        }
    }
}

/// 当前快照; 读取是一次 Arc 克隆
pub struct Live(RwLock<Arc<Snapshot>>);

impl Live {
    pub fn new(s: Snapshot) -> Self {
        Self(RwLock::new(Arc::new(s)))
    }

    pub fn get(&self) -> Arc<Snapshot> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set(&self, s: Snapshot) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(s);
    }
}
