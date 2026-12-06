//! 访客 IP 判定、Referer 策略、404 频次封禁、出站网段限制

mod ban;
mod ban_store;
mod client_ip;
mod net_class;
mod referer;

pub use ban::{BAN_FILE, BanManager, BanParams, cleanup_interval_minutes};
pub use ban_store::{BanRecord, BanStore};
pub use client_ip::ClientIpResolver;
pub use net_class::{is_blocked_outbound, is_internal, is_internal_hostname};
pub use referer::{RefererMatcher, RefererPolicy, match_path_patterns};
