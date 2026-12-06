//! 节点配置: 结构 (与 Go 版 JSON 对齐)、规范化流水线、热更新持有者

mod manager;
mod normalize;
mod types;

pub use manager::{ConfigError, ConfigManager};
pub use types::*;
