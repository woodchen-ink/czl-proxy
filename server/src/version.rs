//! 构建注入的版本信息 (CI 编译时设环境变量 `CZL_PROXY_VERSION` / `CZL_PROXY_BUILD_TIME`), 上报中控展示

/// 版本号, 本地构建为 `dev`
pub const VERSION: &str = match option_env!("CZL_PROXY_VERSION") {
    Some(v) => v,
    None => "dev",
};

/// CI 构建时刻 (unix 秒); 本地构建为 0, 此时不参与自更新判定
pub fn build_time() -> i64 {
    option_env!("CZL_PROXY_BUILD_TIME")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}
