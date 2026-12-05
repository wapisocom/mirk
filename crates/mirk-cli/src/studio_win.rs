#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::Result;
use mirk_server::{spawn_server, AppState, DaemonMode};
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

fn ensure_background_daemon(bind: SocketAddr) -> Result<SocketAddr> {
    if TcpStream::connect_timeout(&bind, Duration::from_millis(160)).is_ok() {
        return Ok(bind);
    }

    let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel::<Result<SocketAddr>>(1);
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                let _ = addr_tx.send(Err(e.into()));
                return;
            }
        };

        rt.block_on(async move {
            let db_path = default_user_db_path();
            let store = match MirkStore::open(&db_path) {
                Ok(s) => s,
                Err(e) => {
                    let _ = addr_tx.send(Err(e));
                    return;
                }
            };
            let state = AppState::new(DaemonMode::Local, store);
            match spawn_server(bind, state).await {
                Ok((actual_addr, handle)) => {
                    let _ = addr_tx.send(Ok(actual_addr));
                    let _ = handle.await;
                }
                Err(e) => {
                    let _ = addr_tx.send(Err(e));
                }
            }
        });
    });

    addr_rx
        .recv_timeout(Duration::from_secs(8))
        .map_err(|e| anyhow::anyhow!("Mirk arka plan servisi başlatılamadı: {e}"))?
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
enum WinIpcCmd {
    Drag,
    Minimize,
    ToggleMaximize,
    Close,
    Resize(tao::window::ResizeDirection),
}

#[cfg(target_os = "windows")]
fn parse_win_ipc(raw: &str) -> Option<WinIpcCmd> {
    use tao::window::ResizeDirection;
    match raw.trim() {
        "win:drag" => Some(WinIpcCmd::Drag),
        "win:minimize" => Some(WinIpcCmd::Minimize),
        "win:toggle_maximize" => Some(WinIpcCmd::ToggleMaximize),
        "win:close" => Some(WinIpcCmd::Close),
        "win:resize:n" => Some(WinIpcCmd::Resize(ResizeDirection::North)),
        "win:resize:s" => Some(WinIpcCmd::Resize(ResizeDirection::South)),
        "win:resize:e" => Some(WinIpcCmd::Resize(ResizeDirection::East)),
        "win:resize:w" => Some(WinIpcCmd::Resize(ResizeDirection::West)),
        "win:resize:nw" => Some(WinIpcCmd::Resize(ResizeDirection::NorthWest)),
        "win:resize:ne" => Some(WinIpcCmd::Resize(ResizeDirection::NorthEast)),
        "win:resize:sw" => Some(WinIpcCmd::Resize(ResizeDirection::SouthWest)),
        "win:resize:se" => Some(WinIpcCmd::Resize(ResizeDirection::SouthEast)),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
fn run_native_frameless_window(url: &str) -> Result<()> {
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        window::WindowBuilder,
    };
    use wry::WebViewBuilder;

    let event_loop = EventLoopBuilder::<WinIpcCmd>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("Mirk")
        .with_decorations(false)
        .with_inner_size(LogicalSize::new(1420.0, 880.0))
        .with_min_inner_size(LogicalSize::new(900.0, 580.0))
        .build(&event_loop)?;

    let user_data_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MirkStudio")
        .join("WebView2");
    let _ = std::fs::create_dir_all(&user_data_dir);
    let mut web_context = wry::WebContext::new(Some(user_data_dir));

    let webview_res = WebViewBuilder::with_web_context(&mut web_context)
        .with_url(url)
        .with_initialization_script("window.__MIRK_DESKTOP__ = true;")
        .with_ipc_handler(move |req| {
            if let Some(cmd) = parse_win_ipc(req.body()) {
                let _ = proxy.send_event(cmd);
            }
        })
        .build(&window);

    let _webview = match webview_res {
        Ok(wv) => wv,
        Err(_) => {
            // Graceful fallback if WebView2 runtime is missing on stripped Windows LTSC
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", "", url])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            return Ok(());
        }
    };

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(cmd) => match cmd {
                WinIpcCmd::Drag => {
                    let _ = window.drag_window();
                }
                WinIpcCmd::Minimize => {
                    window.set_minimized(true);
                }
                WinIpcCmd::ToggleMaximize => {
                    window.set_maximized(!window.is_maximized());
                }
                WinIpcCmd::Close => {
                    *control_flow = ControlFlow::Exit;
                }
                WinIpcCmd::Resize(dir) => {
                    let _ = window.drag_resize_window(dir);
                }
            },
            _ => {}
        }
    });
}

fn main() -> Result<()> {
    let bind: SocketAddr = "127.0.0.1:7420".parse().expect("valid loopback addr");
    let active_addr = ensure_background_daemon(bind)?;
    let url = format!("http://{active_addr}");

    #[cfg(target_os = "windows")]
    {
        run_native_frameless_window(&url)?;
    }

    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(&url).spawn();
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
        }
        // Keep background daemon alive on macOS/Linux until Ctrl+C
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    #[allow(unreachable_code)]
    Ok(())
}
