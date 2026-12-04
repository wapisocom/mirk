use anyhow::Result;
use clap::{Parser, ValueEnum};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use std::net::SocketAddr;
use std::path::PathBuf;
use tracing::info;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ModeArg {
    Local,
    Hub,
}

#[derive(Debug, Parser)]
#[command(name = "mirkd", about = "Mirk Hybrid Session State & Smart Router Daemon")]
struct Args {
    #[arg(long, value_enum, default_value = "local")]
    mode: ModeArg,

    #[arg(long, default_value = "127.0.0.1:7420", env = "MIRK_BIND")]
    bind: SocketAddr,

    #[arg(long, default_value = ".mirk/mirk.db", env = "MIRK_DB_PATH")]
    db: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let mode = match args.mode {
        ModeArg::Local => DaemonMode::Local,
        ModeArg::Hub => DaemonMode::Hub,
    };

    let store = MirkStore::open(&args.db)?;
    let state = AppState::new(mode, store);
    let (addr, handle) = spawn_server(args.bind, state).await?;

    info!(
        "mirkd ({:?} mode) listening on http://{} (WS client: ws://{}/ws/client, WS agent: ws://{}/ws/agent)",
        mode, addr, addr, addr
    );

    handle.await??;
    Ok(())
}
