use anyhow::Result;
use clap::{Parser, ValueEnum};
use mirk_server::{
    default_token_path, default_user_db_path, load_or_create_token, shutdown_signal,
    spawn_server_with_shutdown, validate_bind, AppState, DaemonMode,
};
use mirk_store::MirkStore;
use std::net::SocketAddr;
use std::path::PathBuf;
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ModeArg {
    Local,
    Hub,
}

#[derive(Debug, Parser)]
#[command(
    name = "mirkd",
    about = "Mirk Hybrid Session State & Smart Router Daemon"
)]
struct Args {
    /// `local` listens on loopback only; `hub` may serve other machines (token mandatory).
    #[arg(long, value_enum, default_value = "local")]
    mode: ModeArg,

    #[arg(long, default_value = "127.0.0.1:7420", env = "MIRK_BIND")]
    bind: SocketAddr,

    /// Database file (default: ~/.mirk/mirk.db)
    #[arg(long, env = "MIRK_DB_PATH")]
    db: Option<PathBuf>,

    /// Access token (24-256 chars of [A-Za-z0-9._~-]). Prefer the environment variable;
    /// when omitted a random token is created in ~/.mirk/token (mode 0600).
    #[arg(long, env = "MIRK_HUB_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

fn main() -> Result<()> {
    if let Some(code) = mirk_bridge::ssh_sign_in::help_ssh() {
        std::process::exit(code);
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run());
    // A question to a computer that does not answer must not hold up the end.
    runtime.shutdown_timeout(std::time::Duration::from_secs(6));
    result
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let mode = match args.mode {
        ModeArg::Local => DaemonMode::Local,
        ModeArg::Hub => DaemonMode::Hub,
    };
    // fail before touching any file when the bind address is not allowed for this mode
    validate_bind(mode, args.bind)?;

    let token = match args.token {
        Some(t) => t,
        None => load_or_create_token(&default_token_path())?,
    };
    let db_path = args.db.unwrap_or_else(default_user_db_path);
    let store = MirkStore::open(&db_path)?;
    let state = AppState::with_token(mode, store.clone(), token)?.with_user_integrations();
    let (addr, handle) = spawn_server_with_shutdown(args.bind, state, shutdown_signal()).await?;

    info!(
        "mirkd ({:?} mode) listening on http://{} (WS client: ws://{}/ws/client, WS agent: ws://{}/ws/agent)",
        mode, addr, addr, addr
    );
    info!("database: {}", db_path.display());
    info!(
        "every /api and /ws request needs the access token (Authorization: Bearer ...); token file: {}",
        default_token_path().display()
    );
    if mode == DaemonMode::Hub && !addr.ip().is_loopback() {
        warn!("hub is listening on a network address over plain HTTP/WS: put it behind a TLS reverse proxy (wss://) before exposing it");
    }

    handle.await??;
    // all server tasks are gone: closing the last store handle lets SQLite fold the WAL back
    drop(store);
    info!("shutdown complete");
    Ok(())
}
