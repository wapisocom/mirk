#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::Result;
use mirk_server::{AppState, DaemonMode, spawn_server};
use mirk_store::MirkStore;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

fn default_user_db_path() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".mirk")
        .join("mirk.db")
}

fn launch_frameless_app_window(url: &str) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let app_arg = format!("--app={url}");
        let direct_edge = std::process::Command::new("msedge")
            .args([&app_arg, "--window-size=1420,880"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();

        if direct_edge.is_err() {
            let cmd_edge = std::process::Command::new("cmd")
                .args(["/C", "start", "", "msedge", &app_arg])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            if cmd_edge.is_err() {
                let _ = std::process::Command::new("cmd")
                    .args(["/C", "start", "", url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let bind: SocketAddr = "127.0.0.1:7420".parse().expect("valid loopback addr");
    let url = format!("http://{bind}");

    // If an instance of Mirk is already running in the background, simply reopen the window!
    if TcpStream::connect_timeout(&bind, Duration::from_millis(180)).is_ok() {
        launch_frameless_app_window(&url);
        return Ok(());
    }

    let db_path = default_user_db_path();
    let store = MirkStore::open(&db_path)?;
    let state = AppState::new(DaemonMode::Local, store);
    let (addr, handle) = spawn_server(bind, state).await?;
    launch_frameless_app_window(&format!("http://{addr}"));
    handle.await??;
    Ok(())
}
