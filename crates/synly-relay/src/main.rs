use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::{net::SocketAddr, path::PathBuf};
use synly_relay::server::router;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(
    version = option_env!("SYNLY_BUILD_VERSION").unwrap_or("dev-build"),
    about = "Synly 同组中转服务, 公网接入请在前面部署 HTTPS 反向代理"
)]
struct Args {
    /// 包含组名与 Bearer Token 的 TOML 文件
    #[arg(long)]
    config: PathBuf,
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    let args = Args::parse();
    ensure!(
        args.listen.ip().is_loopback(),
        "只允许监听本机回环地址, 公网请使用 HTTPS 反向代理"
    );
    let text = std::fs::read_to_string(args.config).context("读取中转配置失败")?;
    let config = toml::from_str(&text)
        .map_err(|_| anyhow::anyhow!("中转配置解析失败, 请检查版本和 groups 表"))?;
    let app = router(config)?;
    let listener = TcpListener::bind(args.listen).await?;
    tracing::info!(address = %listener.local_addr()?, "Synly 中转服务已启动");
    axum::serve(listener, app).await?;
    Ok(())
}
