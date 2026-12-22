#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::Result;
use mirk_server::{
    default_token_path, default_user_db_path, load_or_create_token, spawn_server, AppState,
    DaemonMode,
};
use mirk_store::MirkStore;
use std::net::{SocketAddr, TcpStream};
#[cfg(target_os = "windows")]
use std::path::PathBuf;
use std::time::Duration;

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn port_in_use(addr: &SocketAddr) -> bool {
    TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
}

/// Asks the instance on `addr` for its version.
/// `None` = nothing answered as Mirk, `Some(None)` = an old Mirk without version info.
fn running_mirk_version(addr: &SocketAddr) -> Option<Option<String>> {
    use std::io::{Read, Write};
    let mut stream = TcpStream::connect_timeout(addr, Duration::from_millis(400)).ok()?;
    // On a busy computer the answer can take a while. Giving up too early would start a second Mirk
    // on the same data.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    stream
        .write_all(b"GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let body = text.split("\r\n\r\n").nth(1)?;
    let json: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    json.get("status")?;
    Some(
        json.get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    )
}

/// Terminates an older Mirk process listening on `port` (left behind by v0.1.0,
/// which kept its server running hidden after the window was closed).
#[cfg(target_os = "windows")]
fn terminate_stale_mirk(port: u16) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let me = std::process::id();
    let Ok(out) = std::process::Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return;
    };
    let listing = String::from_utf8_lossy(&out.stdout);
    let local = format!(":{port}");
    let mut pids: Vec<u32> = listing
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            // Proto  Local  Foreign  State(localized)  PID
            if cols.len() >= 5
                && cols[1].ends_with(&local)
                && matches!(cols[2], "0.0.0.0:0" | "[::]:0" | "*:*")
            {
                cols.last()?.parse::<u32>().ok()
            } else {
                None
            }
        })
        .filter(|pid| *pid != me && *pid != 0)
        .collect();
    pids.sort_unstable();
    pids.dedup();

    for pid in pids {
        let image = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase())
            .unwrap_or_default();
        if image.contains("mirk") {
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn terminate_stale_mirk(_port: u16) {}

fn start_daemon_thread(bind: SocketAddr) -> Result<SocketAddr> {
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
            // same-origin token flow: the Studio page receives this token from the daemon it
            // is served by; other tools read it from ~/.mirk/token
            let state = match load_or_create_token(&default_token_path())
                .and_then(|token| AppState::with_token(DaemonMode::Local, store, token))
                .map(AppState::with_user_integrations)
            {
                Ok(s) => s,
                Err(e) => {
                    let _ = addr_tx.send(Err(e));
                    return;
                }
            };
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

    // The service usually answers in about 8 s, but a busy computer or the first start of a
    // Store install (Windows prepares the package) takes up to half a minute. Giving up
    // earlier closed Mirk Studio without ever showing a window.
    addr_rx
        .recv_timeout(Duration::from_secs(90))
        .map_err(|e| anyhow::anyhow!("Could not start the Mirk background service: {e}"))?
}

fn ensure_background_daemon(bind: SocketAddr) -> Result<SocketAddr> {
    if port_in_use(&bind) {
        match running_mirk_version(&bind) {
            // Same release already running (e.g. second window) — share it.
            Some(Some(v)) if v == APP_VERSION => return Ok(bind),
            // An older Mirk (or unknown version) is holding the port: replace it.
            Some(_) => {
                terminate_stale_mirk(bind.port());
                for _ in 0..25 {
                    if !port_in_use(&bind) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            // Some other program owns the port — leave it alone.
            None => {}
        }
    }

    if !port_in_use(&bind) {
        if let Ok(addr) = start_daemon_thread(bind) {
            return Ok(addr);
        }
    }
    // Port still occupied: run on a free loopback port so the current UI always loads.
    let fallback: SocketAddr = "127.0.0.1:0".parse().expect("valid loopback addr");
    start_daemon_thread(fallback)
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

/// Injected into every page before its own scripts run. Owns all window chrome
/// behaviour so the window can always be moved, resized, minimized and closed —
/// independent of the page's own JS, overlays or UI version.
#[cfg(target_os = "windows")]
const DESKTOP_CHROME_SCRIPT: &str = r#"
(() => {
  if (window.__MIRK_CHROME_INIT__) return;
  window.__MIRK_CHROME_INIT__ = true;
  window.__MIRK_DESKTOP__ = true;
  window.__MIRK_NATIVE_CHROME__ = true;

  const send = (cmd) => { try { window.ipc.postMessage(cmd); } catch (_) {} };
  const INTERACTIVE = 'button, a, input, textarea, select, option, label, summary, [role="button"], [contenteditable=""], [contenteditable="true"], [data-no-drag]';
  const CTRL_SEL = '#win-min-btn, #win-max-btn, #win-close-btn, [data-win-cmd]';

  const cmdFor = (el) => {
    const c = el.getAttribute('data-win-cmd');
    if (c) return c;
    if (el.id === 'win-min-btn') return 'minimize';
    if (el.id === 'win-max-btn') return 'toggle_maximize';
    return 'close';
  };

  document.addEventListener('mousedown', (ev) => {
    if (ev.button !== 0 || !(ev.target instanceof Element)) return;
    const t = ev.target;
    const grip = t.closest('[data-win-resize]');
    if (grip) {
      ev.preventDefault();
      send('win:resize:' + grip.getAttribute('data-win-resize'));
      return;
    }
    if (t.closest(CTRL_SEL) || t.closest(INTERACTIVE)) return;
    const bar = document.getElementById('app-titlebar');
    const onBar = bar ? !!t.closest('#app-titlebar, [data-win-drag]') : ev.clientY <= 32;
    if (!onBar) return;
    ev.preventDefault();
    send(ev.detail >= 2 ? 'win:toggle_maximize' : 'win:drag');
  }, true);

  document.addEventListener('click', (ev) => {
    if (!(ev.target instanceof Element)) return;
    const ctl = ev.target.closest(CTRL_SEL);
    if (!ctl) return;
    ev.preventDefault();
    ev.stopPropagation();
    send('win:' + cmdFor(ctl));
  }, true);

  document.addEventListener('keydown', (ev) => {
    if (ev.key === 'F4' && ev.altKey) { ev.preventDefault(); send('win:close'); }
    else if (ev.key === 'F11') { ev.preventDefault(); send('win:toggle_maximize'); }
  }, true);

  const ensureChrome = () => {
    if (!document.body) return;
    document.body.classList.add('is-desktop-app');

    const style = document.createElement('style');
    style.textContent = `
      .mirk-nat-grip{position:fixed;z-index:2147483646;background:transparent}
      .mirk-nat-grip[data-win-resize=n]{top:0;left:8px;right:8px;height:4px;cursor:ns-resize}
      .mirk-nat-grip[data-win-resize=s]{bottom:0;left:8px;right:8px;height:5px;cursor:ns-resize}
      .mirk-nat-grip[data-win-resize=w]{left:0;top:8px;bottom:8px;width:5px;cursor:ew-resize}
      .mirk-nat-grip[data-win-resize=e]{right:0;top:8px;bottom:8px;width:5px;cursor:ew-resize}
      .mirk-nat-grip[data-win-resize=nw]{top:0;left:0;width:9px;height:9px;cursor:nwse-resize}
      .mirk-nat-grip[data-win-resize=ne]{top:0;right:0;width:9px;height:9px;cursor:nesw-resize}
      .mirk-nat-grip[data-win-resize=sw]{bottom:0;left:0;width:9px;height:9px;cursor:nesw-resize}
      .mirk-nat-grip[data-win-resize=se]{bottom:0;right:0;width:9px;height:9px;cursor:nwse-resize}
      #mirk-native-winctrls{position:fixed;top:0;right:0;height:32px;display:flex;z-index:2147483647}
      #mirk-native-winctrls button{all:unset;width:46px;height:32px;display:flex;align-items:center;justify-content:center;color:#a1a1aa;cursor:default}
      #mirk-native-winctrls button:hover{background:rgba(127,127,127,.18);color:#fafafa}
      #mirk-native-winctrls button[data-win-cmd=close]:hover{background:#e11d48;color:#fff}
    `;
    document.head ? document.head.appendChild(style) : document.body.appendChild(style);

    // Resize edges: always present, above every overlay.
    if (!document.querySelector('.mirk-nat-grip')) {
      for (const d of ['n','s','e','w','nw','ne','sw','se']) {
        const g = document.createElement('div');
        g.className = 'mirk-nat-grip';
        g.setAttribute('data-win-resize', d);
        document.body.appendChild(g);
      }
    }

    // Caption buttons: use the page's integrated ones, or provide our own.
    const pageCtrls = document.getElementById('desktop-win-controls');
    if (pageCtrls) {
      pageCtrls.style.display = 'inline-flex';
    } else if (!document.getElementById('mirk-native-winctrls')) {
      const box = document.createElement('div');
      box.id = 'mirk-native-winctrls';
      box.innerHTML =
        '<button data-win-cmd="minimize" title="Minimize"><svg width="10" height="10" viewBox="0 0 10 10"><line x1="1" y1="5" x2="9" y2="5" stroke="currentColor" stroke-width="1.2"/></svg></button>' +
        '<button data-win-cmd="toggle_maximize" title="Maximize"><svg width="10" height="10" viewBox="0 0 10 10"><rect x="1.5" y="1.5" width="7" height="7" fill="none" stroke="currentColor" stroke-width="1.2"/></svg></button>' +
        '<button data-win-cmd="close" title="Close"><svg width="10" height="10" viewBox="0 0 10 10"><path d="M1.5 1.5L8.5 8.5M8.5 1.5L1.5 8.5" stroke="currentColor" stroke-width="1.3"/></svg></button>';
      document.body.appendChild(box);
    }
  };

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', ensureChrome);
  } else {
    ensureChrome();
  }
})();
"#;

/// Opens an external http(s) link in the user's default browser.
/// `rundll32 url.dll` is used instead of `cmd /C start` so that characters such as
/// `&` or `|` inside a URL can never be interpreted as shell syntax.
#[cfg(target_os = "windows")]
fn open_in_system_browser(url: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let safe = (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= 2048
        && !url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '"');
    if !safe {
        return;
    }
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

/// Appends `message` to `~/.mirk/logs/studio.log` and returns the log's path.
///
/// Mirk Studio has no console, so without this a failed start leaves no trace at all.
#[cfg(target_os = "windows")]
fn write_studio_log(message: &str) -> Option<PathBuf> {
    use std::io::Write;
    let dir = default_token_path().parent()?.join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("studio.log");
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    writeln!(f, "[unix {secs}] Mirk Studio {APP_VERSION}: {message}").ok()?;
    Some(path)
}

/// Shows a plain Windows message box and waits until the user closes it.
#[cfg(target_os = "windows")]
fn show_message_box(text: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // PowerShell's MessageBox needs no extra crate and no unsafe code; quotes are doubled
    // because the text is inside a single-quoted PowerShell string.
    let quoted = text.replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName PresentationFramework; \
         [void][System.Windows.MessageBox]::Show('{quoted}', 'Mirk Studio')"
    );
    let _ = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

/// Logs why Mirk Studio could not start and tells the user where to look.
#[cfg(target_os = "windows")]
fn report_startup_failure(what: &str, err: &dyn std::fmt::Display) {
    let detail = format!("{what}: {err:#}");
    let log = write_studio_log(&detail)
        .map(|p| format!("\n\nDetails were saved to {}", p.display()))
        .unwrap_or_default();
    show_message_box(&format!(
        "Mirk Studio could not start ({what}).\n\n{err}{log}"
    ));
}

/// True when `target` belongs to the local studio served by this process.
#[cfg(target_os = "windows")]
fn is_app_url(app_origin: &str, target: &str) -> bool {
    target == app_origin
        || target.strip_prefix(app_origin).is_some_and(|rest| {
            rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#')
        })
}

#[cfg(target_os = "windows")]
fn app_icon(size: u32) -> Option<tao::window::Icon> {
    use tao::{dpi::PhysicalSize, platform::windows::IconExtWindows, window::Icon};
    // Resource id 1 is embedded by build.rs (assets/mirk.ico).
    Icon::from_resource(1, Some(PhysicalSize::new(size, size))).ok()
}

#[cfg(target_os = "windows")]
fn run_native_frameless_window(url: &str) -> Result<()> {
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        platform::windows::WindowBuilderExtWindows,
        window::WindowBuilder,
    };
    use wry::{WebViewBuilder, WebViewBuilderExtWindows};

    let event_loop = EventLoopBuilder::<WinIpcCmd>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("Mirk Studio")
        .with_window_icon(app_icon(32))
        .with_taskbar_icon(app_icon(256))
        .with_decorations(false)
        // keeps the native drop shadow + snap behaviour of a normal window
        .with_undecorated_shadow(true)
        .with_resizable(true)
        .with_minimizable(true)
        .with_maximizable(true)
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

    let app_origin = url.trim_end_matches('/').to_string();
    let nav_origin = app_origin.clone();
    let popup_origin = app_origin.clone();
    let webview_res = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(url)
        .with_initialization_script(DESKTOP_CHROME_SCRIPT)
        // The window only ever shows the local studio. Any other link opens in the
        // user's browser; non-http(s) schemes (file:, javascript:, …) are refused.
        .with_navigation_handler(move |target| {
            if is_app_url(&nav_origin, &target) || target == "about:blank" {
                return true;
            }
            open_in_system_browser(&target);
            false
        })
        .with_new_window_req_handler(move |target, _features| {
            if !is_app_url(&popup_origin, &target) {
                open_in_system_browser(&target);
            }
            wry::NewWindowResponse::Deny
        })
        .with_download_started_handler(|_, _| false)
        .with_devtools(cfg!(debug_assertions))
        .with_browser_accelerator_keys(cfg!(debug_assertions))
        .with_ipc_handler(move |req| {
            if let Some(cmd) = parse_win_ipc(req.body()) {
                let _ = proxy.send_event(cmd);
            }
        })
        .build(&window);

    let _webview = match webview_res {
        Ok(wv) => wv,
        Err(err) => {
            // No WebView2 (e.g. a stripped Windows LTSC): show Mirk in the browser instead. The
            // daemon lives in this process, so keep it running until the user closes the box.
            let log = write_studio_log(&format!("the window could not be created: {err}"))
                .map(|p| format!("\n\nDetails: {}", p.display()))
                .unwrap_or_default();
            open_in_system_browser(url);
            show_message_box(&format!(
                "Mirk opened in your web browser because its own window could not start \
                 (Microsoft Edge WebView2 is missing or failed: {err}).\n\n\
                 Mirk keeps running while this box is open. Close it to quit Mirk.{log}"
            ));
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
                    if !window.is_maximized() {
                        let _ = window.drag_resize_window(dir);
                    }
                }
            },
            _ => {}
        }
    });
}

fn main() -> Result<()> {
    let bind: SocketAddr = "127.0.0.1:7420".parse().expect("valid loopback addr");
    let active_addr = match ensure_background_daemon(bind) {
        Ok(addr) => addr,
        Err(err) => {
            #[cfg(target_os = "windows")]
            report_startup_failure("the local Mirk service did not start", &err);
            return Err(err);
        }
    };
    let url = format!("http://{active_addr}");

    #[cfg(target_os = "windows")]
    {
        if let Err(err) = run_native_frameless_window(&url) {
            report_startup_failure("the window could not be created", &err);
            return Err(err);
        }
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
