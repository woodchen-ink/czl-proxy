use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    // 自更新试运行用: 只打印版本号后退出
    if std::env::args().nth(1).as_deref() == Some("version") {
        println!("{}", czl_proxy::version::VERSION);
        return Ok(());
    }

    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        eprintln!("加载 .env 失败: {e}");
    }

    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // 句柄软上限 / panic 日志 / rustls 加密后端
    rust_web_utils::bootutil::Boot::new().apply();

    // 同一镜像下有自更新程序时转交过去 (成功则不返回)
    czl_proxy::upgrade::launch(czl_proxy::version::build_time());

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(czl_proxy::app::run())
}
