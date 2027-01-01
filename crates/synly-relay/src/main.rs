use anyhow::{Context, Result};
use clap::Parser;
use std::{net::SocketAddr, path::PathBuf};
use synly_relay::server::router;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(
    version = option_env!("SYNLY_BUILD_VERSION").unwrap_or("dev-build"),
    about = "Synly 多主机中转服务"
)]
struct Args {
    /// 包含 Bearer Token 的 TOML 文件
    #[arg(long)]
    config: PathBuf,
    /// 中转服务的监听地址和端口.
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    let args = Args::parse();
    let text = std::fs::read_to_string(args.config).context("读取中转配置失败")?;
    let config = toml::from_str(&text)
        .map_err(|_| anyhow::anyhow!("中转配置无效, 请检查 bearer_token"))?;
    let app = router(config)?;
    let listener = TcpListener::bind(args.listen).await?;
    tracing::info!(address = %listener.local_addr()?, "Synly 中转服务已启动");
    axum::serve(listener, app).await?;
    Ok(())
}
