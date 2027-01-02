#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
mod brand_icon;
#[cfg(target_os = "windows")]
mod child_programs;
#[cfg(target_os = "windows")]
mod desktop_tray;
#[cfg(target_os = "windows")]
mod folder_choice;
#[cfg(target_os = "windows")]
mod notices;
#[cfg(target_os = "windows")]
mod remote_pages;
#[cfg(target_os = "windows")]
mod remote_rules;
#[cfg(target_os = "windows")]
mod single_instance;

use anyhow::Result;
#[cfg(target_os = "windows")]
use mirk_server::paths::Places;
use mirk_server::{
    default_token_path, default_user_db_path, load_or_create_token, spawn_server_with_shutdown,
    AppState, DaemonMode, DesktopHook,
};
use mirk_store::MirkStore;
use std::net::{SocketAddr, TcpStream};
#[cfg(target_os = "windows")]
use std::path::PathBuf;
use std::time::Duration;

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The second question needs no connection, and connections within the computer break now and then.
fn port_in_use(addr: &SocketAddr) -> bool {
    TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
        || std::net::TcpListener::bind(addr).is_err()
}

/// One small HTTP call to a Mirk on this computer: the status and the body of the answer, when all of
/// it came.
fn local_request(
    addr: &SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> Option<(u16, String)> {
    use std::io::{Read, Write};
    let mut stream = TcpStream::connect_timeout(addr, Duration::from_millis(400)).ok()?;
    // On a busy computer the answer can take a while. Giving up too early would start a second Mirk
    // on the same data.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    let request = format!(
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n{auth}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let has_ended = stream.read_to_end(&mut buf).is_ok();
    let end = buf.windows(4).position(|end| end == b"\r\n\r\n")?;
    let (head, body) = (String::from_utf8_lossy(&buf[..end]), &buf[end + 4..]);
    let length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        let is_length = name.eq_ignore_ascii_case("content-length");
        is_length.then(|| value.trim().parse::<usize>().ok())?
    });
    if !length.map_or(has_ended, |length| body.len() >= length) {
        return None;
    }
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, String::from_utf8_lossy(body).into_owned()))
}

/// A Mirk that answers on this computer.
#[derive(Debug, PartialEq, Eq)]
struct RunningMirk {
    /// Very old versions do not tell it.
    version: Option<String>,
    /// Versions before 0.7.9 do not tell it.
    pid: Option<u32>,
}

/// Asks the instance on `addr` what it is. `None` = nothing answered as Mirk.
#[cfg(target_os = "windows")]
fn running_mirk(addr: &SocketAddr) -> Option<RunningMirk> {
    mirk_in(&local_request(addr, "GET", "/health", None, "")?.1)
}

fn mirk_in(health: &str) -> Option<RunningMirk> {
    let json: serde_json::Value = serde_json::from_str(health.trim()).ok()?;
    json.get("status")?;
    Some(RunningMirk {
        version: json["version"].as_str().map(str::to_string),
        pid: json["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok()),
    })
}

/// Stops a Mirk of another version, so that this one can take its place.
#[cfg(target_os = "windows")]
fn stop_other_mirk(mirk: &RunningMirk) {
    use mirk_bridge::processes;
    let all = processes::list();
    if let Some(program) = program_of(mirk, &all, std::process::id()) {
        processes::stop_tree_of(program);
    }
}

#[cfg(not(target_os = "windows"))]
fn stop_other_mirk(_mirk: &RunningMirk) {}

/// The program that is this Mirk. One that does not name itself is stopped only when there is no
/// other it could be; else it stays, and this window uses another port.
#[cfg(target_os = "windows")]
fn program_of<'a>(
    mirk: &RunningMirk,
    all: &'a [mirk_bridge::processes::Program],
    own: u32,
) -> Option<&'a mirk_bridge::processes::Program> {
    let mut found = all.iter().filter(|p| {
        let is_mirk = p.name.to_lowercase().starts_with("mirk");
        is_mirk && p.pid != own && !p.has_ended && mirk.pid.is_none_or(|pid| pid == p.pid)
    });
    let program = found.next()?;
    found.next().is_none().then_some(program)
}

/// Time for running requests to finish, and for programs started by Mirk to be stopped.
const DRAIN_TIME: Duration = Duration::from_secs(3);
const CHILD_STOP_TIME: Duration = Duration::from_secs(4);

/// The Mirk service this window talks to.
struct Service {
    addr: SocketAddr,
    /// Set when it runs inside this process.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    own: Option<OwnService>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
struct OwnService {
    stop: tokio::sync::watch::Sender<bool>,
    ended: std::sync::mpsc::Receiver<()>,
}

#[cfg(target_os = "windows")]
impl OwnService {
    /// Ends the service and every program it started. Leaving the process without this would keep
    /// a running claude or codex alive.
    fn stop(self) {
        let programs = child_programs::ChildPrograms::running();
        let _ = self.stop.send(true);
        let _ = self
            .ended
            .recv_timeout(DRAIN_TIME + CHILD_STOP_TIME + Duration::from_secs(1));
        programs.stop_leftovers();
    }
}

/// Resolves when the service shall stop, never when nobody can ask for it any more.
async fn stop_requested(mut stop: tokio::sync::watch::Receiver<bool>) {
    if stop.wait_for(|stop| *stop).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn start_service(bind: SocketAddr, store: MirkStore, hook: Option<DesktopHook>) -> Result<Service> {
    let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel::<Result<SocketAddr>>(1);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let (ended_tx, ended_rx) = std::sync::mpsc::channel();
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
            // same-origin token flow: the Studio page receives this token from the daemon it
            // is served by; other tools read it from ~/.mirk/token
            let state = load_or_create_token(&default_token_path()).and_then(|token| {
                let state = AppState::with_token(DaemonMode::Local, store, token)?;
                Ok(state.with_user_integrations())
            });
            let started = match state {
                Ok(mut state) => {
                    if let Some(hook) = hook {
                        state = state.with_desktop_hook(hook);
                    }
                    spawn_server_with_shutdown(bind, state, stop_requested(stop_rx.clone())).await
                }
                Err(e) => Err(e),
            };
            match started {
                Ok((actual_addr, handle)) => {
                    let _ = addr_tx.send(Ok(actual_addr));
                    let out_of_time = async {
                        stop_requested(stop_rx).await;
                        tokio::time::sleep(DRAIN_TIME).await;
                    };
                    tokio::select! {
                        _ = handle => {}
                        _ = out_of_time => {}
                    }
                }
                Err(e) => {
                    let _ = addr_tx.send(Err(e));
                }
            }
        });
        // Drops every task that is still running; their guards end the programs they started.
        rt.shutdown_timeout(CHILD_STOP_TIME);
        let _ = ended_tx.send(());
    });

    // The service usually answers in about 8 s, but a busy computer or the first start of a
    // Store install (Windows prepares the package) takes up to half a minute. Giving up
    // earlier closed Mirk Studio without ever showing a window.
    let addr = addr_rx
        .recv_timeout(Duration::from_secs(90))
        .map_err(|e| anyhow::anyhow!("Could not start the Mirk background service: {e}"))??;
    Ok(Service {
        addr,
        own: Some(OwnService {
            stop: stop_tx,
            ended: ended_rx,
        }),
    })
}

/// The address to serve on: `MIRK_BIND` like the other Mirk programs, as long as it is this computer.
fn bind_address(from_env: Option<&str>) -> SocketAddr {
    from_env
        .and_then(|addr| addr.parse().ok())
        .filter(|addr: &SocketAddr| addr.ip().is_loopback())
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 7420)))
}

/// The ports to use, in this order, while another program holds the usual one.
fn spare_ports(taken: u16) -> impl Iterator<Item = u16> {
    (1..=5).filter_map(move |step| taken.checked_add(step))
}

/// Like [`running_mirk`], but asks again when no answer comes at all. Connections within the computer
/// break now and then, and a second Mirk on the same data would end the work of the first.
fn surely_running_mirk(addr: &SocketAddr) -> Option<RunningMirk> {
    let begin = std::time::Instant::now();
    for pause in [0, 200, 600, 1500] {
        // Another program can hold the port and stay silent, and the window waits for this.
        if begin.elapsed() > Duration::from_secs(8) {
            break;
        }
        std::thread::sleep(Duration::from_millis(pause));
        if let Some((_, health)) = local_request(addr, "GET", "/health", None, "") {
            return mirk_in(&health);
        }
    }
    None
}

fn is_this_release(mirk: &RunningMirk) -> bool {
    mirk.version.as_deref() == Some(APP_VERSION)
}

fn ensure_service(bind: SocketAddr, hook: Option<DesktopHook>) -> Result<Service> {
    let shared = Service {
        addr: bind,
        own: None,
    };
    if port_in_use(&bind) {
        match surely_running_mirk(&bind) {
            // The same release already serves here (e.g. `mirkd`): share it.
            Some(mirk) if is_this_release(&mirk) => return Ok(shared),
            // An older Mirk (or unknown version) is holding the port: replace it.
            Some(mirk) => {
                stop_other_mirk(&mirk);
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

    // Once, and not within the time that the service has to start: after an update the database is
    // copied and gets its new form. When that fails, another port does not help.
    let store = MirkStore::open(default_user_db_path())?;
    if !port_in_use(&bind) {
        if let Ok(service) = start_service(bind, store.clone(), hook.clone()) {
            return Ok(service);
        }
        // It looked free only because the connection broke.
        if surely_running_mirk(&bind).is_some_and(|mirk| is_this_release(&mirk)) {
            return Ok(shared);
        }
    }
    // Port still occupied: run on another one so the current UI always loads. The page's saved
    // choices belong to its port, so the same few are tried first.
    for port in spare_ports(bind.port()) {
        let spare = SocketAddr::new(bind.ip(), port);
        if !port_in_use(&spare) {
            if let Ok(service) = start_service(spare, store.clone(), hook.clone()) {
                return Ok(service);
            }
        }
    }
    start_service(SocketAddr::from(([127, 0, 0, 1], 0)), store, hook)
}

/// Everything the window reacts to besides its own window events.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
enum DesktopCmd {
    Drag,
    Minimize,
    ToggleMaximize,
    Close,
    Resize(tao::window::ResizeDirection),
    /// The Mirk page changed its title, e.g. because a chat needs the person.
    PageTitle(String),
    /// The script of the Mirk page runs; which load of the page it was.
    PageReady(u32),
    /// A file of the Mirk page did not arrive; for which load of the page.
    PageBroken(u32),
    /// The Mirk page got (`true`) or lost the keyboard.
    PageFocus(bool),
    /// The person wants to choose a project folder.
    AskForFolder,
    /// The folder window is closed.
    FolderAsked,
    /// The folder that was dropped on the window is to be opened, not only named in a message.
    OpenDropped,
    /// Runs this in the Mirk page.
    TellPage(String),
    /// An answer is there or a chat asks something, and the person is in another window.
    AskAttention,
    /// The same with words: Windows shows which chat it is.
    News(notices::News),
    /// How large the Mirk page is drawn, 1 is normal.
    Zoom(f64),
    /// The Mirk page asks for something about the page of a session.
    RemoteRequest(remote_rules::RemoteRequest),
    /// Something happened in the page of a session or in a sign-in window.
    Remote(remote_pages::RemoteEvent),
    Open,
    NewChat,
    /// The person has clicked on the news about this chat.
    OpenChat(String),
    /// Something was switched in the menu of the icon next to the clock.
    ChoicesChanged,
    Quit,
    ExitNow,
    /// Only to look at the timers again.
    Wake,
}

#[cfg(target_os = "windows")]
fn parse_page_message(raw: &str, from: &str) -> Option<DesktopCmd> {
    use tao::window::ResizeDirection;
    let raw = raw.trim();
    if raw.starts_with("remote:") {
        return remote_rules::parse_request(raw).map(DesktopCmd::RemoteRequest);
    }
    if let Some(percent) = raw.strip_prefix("win:zoom:") {
        let percent: u32 = percent.parse().ok()?;
        return Some(DesktopCmd::Zoom(f64::from(percent.clamp(50, 200)) / 100.0));
    }
    if let Some(news) = raw.strip_prefix("win:news:") {
        return notices::parse(news).map(DesktopCmd::News);
    }
    match raw {
        "win:drag" => Some(DesktopCmd::Drag),
        "win:minimize" => Some(DesktopCmd::Minimize),
        "win:toggle_maximize" => Some(DesktopCmd::ToggleMaximize),
        "win:close" => Some(DesktopCmd::Close),
        "win:ready" => Some(DesktopCmd::PageReady(load_of(from))),
        "win:broken" => Some(DesktopCmd::PageBroken(load_of(from))),
        "win:focus" => Some(DesktopCmd::PageFocus(true)),
        "win:blur" => Some(DesktopCmd::PageFocus(false)),
        "win:choose_folder" => Some(DesktopCmd::AskForFolder),
        "win:open_dropped" => Some(DesktopCmd::OpenDropped),
        "win:attention" => Some(DesktopCmd::AskAttention),
        "win:resize:n" => Some(DesktopCmd::Resize(ResizeDirection::North)),
        "win:resize:s" => Some(DesktopCmd::Resize(ResizeDirection::South)),
        "win:resize:e" => Some(DesktopCmd::Resize(ResizeDirection::East)),
        "win:resize:w" => Some(DesktopCmd::Resize(ResizeDirection::West)),
        "win:resize:nw" => Some(DesktopCmd::Resize(ResizeDirection::NorthWest)),
        "win:resize:ne" => Some(DesktopCmd::Resize(ResizeDirection::NorthEast)),
        "win:resize:sw" => Some(DesktopCmd::Resize(ResizeDirection::SouthWest)),
        "win:resize:se" => Some(DesktopCmd::Resize(ResizeDirection::SouthEast)),
        _ => None,
    }
}

/// The address of a repeated load. The old page stays alive until the new one is there, so each says
/// which one it is.
#[cfg(target_os = "windows")]
fn load_address(url: &str, load: u32) -> String {
    format!("{}/?load={load}", url.trim_end_matches('/'))
}

/// Which load the page at this address is.
#[cfg(target_os = "windows")]
fn load_of(address: &str) -> u32 {
    let number = address.split_once("?load=").map_or("", |(_, rest)| rest);
    let end = number.find(|c: char| !c.is_ascii_digit());
    number[..end.unwrap_or(number.len())].parse().unwrap_or(0)
}

/// Loads the page again until its script runs. A connection that breaks while the page loads would
/// leave the start picture there for good, and a broken page cannot help itself. A page that runs is
/// never loaded again: it may hold typed text.
#[cfg(target_os = "windows")]
struct FirstLoad {
    /// `None` when the page is there, or when there is no use in trying again.
    again_at: Option<std::time::Instant>,
    runs_since: Option<std::time::Instant>,
    is_broken: bool,
    tries: u32,
}

#[cfg(target_os = "windows")]
impl FirstLoad {
    const TRIES: u32 = 6;
    /// The news about a lost file and the first words of the page overtake each other. Later files are
    /// not part of the start.
    const START: Duration = Duration::from_secs(2);

    fn begin(now: std::time::Instant) -> Self {
        Self {
            again_at: Some(now + Self::patience(0)),
            runs_since: None,
            is_broken: false,
            tries: 0,
        }
    }

    /// Longer each time, because the first start on a busy computer can be slow for good reasons.
    fn patience(tries: u32) -> Duration {
        Duration::from_secs(8) * 2u32.pow(tries)
    }

    fn page_runs(&mut self, load: u32, now: std::time::Instant) {
        if load != self.tries {
            return;
        }
        self.runs_since.get_or_insert(now);
        if !self.is_broken {
            self.again_at = None;
        }
    }

    /// The script can run without the styles, and the other way round.
    fn page_is_broken(&mut self, load: u32, now: std::time::Instant) {
        let is_start = self
            .runs_since
            .is_none_or(|since| now < since + Self::START);
        if load == self.tries && is_start && !self.is_broken && self.tries < Self::TRIES {
            self.is_broken = true;
            self.again_at = Some(now + Duration::from_millis(500));
        }
    }

    /// Whether the page has to be loaded again now.
    fn is_due(&mut self, now: std::time::Instant) -> bool {
        if self.again_at.is_none_or(|at| now < at) {
            return false;
        }
        self.tries += 1;
        self.runs_since = None;
        self.is_broken = false;
        let goes_on = self.tries < Self::TRIES;
        self.again_at = goes_on.then(|| now + Self::patience(self.tries));
        true
    }
}

/// Injected into the Mirk page (never into the page of a session) before its own scripts run. Owns
/// all window chrome behaviour so the window can always be moved, resized, minimized and closed —
/// independent of the page's own JS, overlays or UI version.
#[cfg(target_os = "windows")]
const DESKTOP_CHROME_SCRIPT: &str = r#"
(() => {
  // WebView2 also runs this in the frames of the page, such as a preview.
  if (window.top !== window) return;
  if (window.__MIRK_CHROME_INIT__) return;
  window.__MIRK_CHROME_INIT__ = true;
  window.__MIRK_DESKTOP__ = true;
  window.__MIRK_NATIVE_CHROME__ = true;
  // The page may show Claude's page of a session, see remote_rules.rs.
  window.__MIRK_REMOTE_PAGES__ = true;

  const send = (cmd) => { try { window.ipc.postMessage(cmd); } catch (_) {} };
  // A file that does not arrive tells nobody but its own element.
  window.addEventListener('error', (ev) => {
    const file = ev.target;
    if (file instanceof HTMLScriptElement || (file instanceof HTMLLinkElement && file.rel === 'stylesheet')) send('win:broken');
  }, true);
  window.addEventListener('focus', () => send('win:focus'));
  window.addEventListener('blur', () => send('win:blur'));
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
    use winsafe::{co, prelude::Handle, HWND};
    let _ = HWND::NULL.MessageBox(text, single_instance::WINDOW_TITLE, co::MB::ICONWARNING);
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

/// Files of a project that Mirk shows. They come from the app's address, but are not the app.
#[cfg(target_os = "windows")]
fn is_preview(app_origin: &str, target: &str) -> bool {
    let path = target.strip_prefix(app_origin);
    path.is_some_and(|path| path.starts_with("/preview/"))
}

/// Explorer keeps the picture of an app under this name. Never put the version into it.
#[cfg(target_os = "windows")]
const APP_USER_MODEL_ID: &str = "WAPISolutions.MirkStudio";

/// The Store package brings its own identity; another one would split its taskbar button.
#[cfg(target_os = "windows")]
fn is_packaged(exe: &std::path::Path) -> bool {
    let path = exe.to_string_lossy().to_lowercase();
    path.contains("\\windowsapps\\")
        || exe
            .parent()
            .is_some_and(|dir| dir.join("AppxManifest.xml").is_file())
}

/// Gives the taskbar button an identity of its own. Without one Explorer names the button after the
/// path of the program and draws what it once read from that file, which for a file that was just
/// downloaded can be the generic picture. With one it shows the icon the window itself carries.
/// Must run before the first window exists.
#[cfg(target_os = "windows")]
fn set_taskbar_identity() {
    if std::env::current_exe().is_ok_and(|exe| is_packaged(&exe)) {
        return;
    }
    if let Err(err) = winsafe::SetCurrentProcessExplicitAppUserModelID(APP_USER_MODEL_ID) {
        let _ = write_studio_log(&format!("could not set the taskbar identity: {err}"));
    }
}

#[cfg(target_os = "windows")]
fn app_icon(size: u32) -> Option<tao::window::Icon> {
    use tao::{dpi::PhysicalSize, platform::windows::IconExtWindows, window::Icon};
    // Resource id 1 is embedded by build.rs (assets/mirk.ico).
    Icon::from_resource(1, Some(PhysicalSize::new(size, size)))
        .or_else(|err| {
            let _ = write_studio_log(&format!("the {size} px icon could not be read: {err}"));
            Icon::from_rgba(brand_icon::mark_rgba(size), size, size)
        })
        .ok()
}

#[cfg(target_os = "windows")]
fn set_window_icons(window: &tao::window::Window) {
    use tao::platform::windows::WindowExtWindows;
    window.set_window_icon(app_icon(32));
    window.set_taskbar_icon(app_icon(256));
}

/// `%LOCALAPPDATA%\MirkStudio\{name}`: where a WebView2 keeps its profile.
#[cfg(target_os = "windows")]
fn webview_profile_dir(name: &str) -> PathBuf {
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MirkStudio")
        .join(name);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Where a second start and the tray reach the window. Empty until the window exists and again as
/// soon as it quits.
#[cfg(target_os = "windows")]
type WindowLink =
    std::sync::Arc<std::sync::Mutex<Option<tao::event_loop::EventLoopProxy<DesktopCmd>>>>;

#[cfg(target_os = "windows")]
fn desktop_hook(link: &WindowLink) -> DesktopHook {
    let link = link.clone();
    std::sync::Arc::new(move |action| {
        let cmd = match action {
            "open" => DesktopCmd::Open,
            "new_chat" => DesktopCmd::NewChat,
            "quit" => DesktopCmd::Quit,
            _ => return false,
        };
        let link = link.lock().unwrap_or_else(|e| e.into_inner());
        link.as_ref()
            .is_some_and(|window| window.send_event(cmd).is_ok())
    })
}

/// The page may offer `__mirkNewChat`; older pages have the button.
#[cfg(target_os = "windows")]
const NEW_CHAT_SCRIPT: &str = "window.__mirkNewChat ? window.__mirkNewChat() \
     : document.getElementById('new-chat-top-btn')?.click()";

#[cfg(target_os = "windows")]
fn run_native_frameless_window(
    service: Service,
    link: &WindowLink,
    instance: Option<single_instance::Instance>,
    data_dir: PathBuf,
) -> Result<()> {
    use tao::{
        dpi::LogicalSize,
        event::{Event, StartCause, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        platform::windows::WindowBuilderExtWindows,
        window::WindowBuilder,
    };
    use wry::{WebViewBuilder, WebViewBuilderExtWindows};

    let url = format!("http://{}", service.addr);
    let event_loop = EventLoopBuilder::<DesktopCmd>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title(single_instance::WINDOW_TITLE)
        .with_window_classname(single_instance::WINDOW_CLASS)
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
    let window = std::rc::Rc::new(window);

    let mut web_context = wry::WebContext::new(Some(webview_profile_dir("WebView2")));
    let app_origin = url.clone();
    let nav_origin = app_origin.clone();
    let popup_origin = app_origin.clone();
    let last_popup = std::sync::Mutex::new(None::<std::time::Instant>);
    let page_proxy = proxy.clone();
    let places = Places::usual().kept_in(mirk_server::auth::chosen_folders_path());
    let drops = folder_choice::Drops::new(places.clone(), proxy.clone());
    let window_drops = drops.clone();
    let title_proxy = event_loop.create_proxy();
    let webview_res = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(&url)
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
            // A shown page can ask for windows without end, and nobody has clicked.
            let is_too_soon = {
                let mut last = last_popup.lock().unwrap_or_else(|e| e.into_inner());
                let last = last.replace(std::time::Instant::now());
                last.is_some_and(|last| last.elapsed() < std::time::Duration::from_secs(1))
            };
            let is_elsewhere =
                !is_app_url(&popup_origin, &target) || is_preview(&popup_origin, &target);
            if is_elsewhere && !is_too_soon {
                open_in_system_browser(&target);
            }
            wry::NewWindowResponse::Deny
        })
        .with_download_started_handler(|_, _| false)
        // WebView2 does not tell a page where a dropped file is, only the window learns that. The
        // price: nothing else can be dropped on the page, for example text of another window.
        .with_drag_drop_handler(move |event| {
            window_drops.dragged(event);
            true
        })
        .with_devtools(cfg!(debug_assertions))
        .with_browser_accelerator_keys(cfg!(debug_assertions))
        // The page has its own menu. That of WebView2 offers to save or to print the page. Without it
        // there is none at all in a preview, where the keys do the same.
        .with_default_context_menus(false)
        // "Paste" in that menu. WebView2 would ask for it like for a page of the web.
        .with_clipboard(true)
        .with_document_title_changed_handler(move |title| {
            let _ = title_proxy.send_event(DesktopCmd::PageTitle(title));
        })
        .with_ipc_handler(move |req| {
            // Only the Mirk page commands the window, whatever else may ever be loaded here.
            let from = req.uri().to_string();
            if !is_app_url(&app_origin, &from) || is_preview(&app_origin, &from) {
                return;
            }
            if let Some(cmd) = parse_page_message(req.body(), &from) {
                let _ = page_proxy.send_event(cmd);
            }
        })
        .build(&*window);

    let webview = match webview_res {
        Ok(wv) => wv,
        Err(err) => {
            // No WebView2 (e.g. a stripped Windows LTSC): show Mirk in the browser instead. The
            // daemon lives in this process, so keep it running until the user closes the box.
            let log = write_studio_log(&format!("the window could not be created: {err}"))
                .map(|p| format!("\n\nDetails: {}", p.display()))
                .unwrap_or_default();
            open_in_system_browser(&url);
            show_message_box(&format!(
                "Mirk opened in your web browser because its own window could not start \
                 (Microsoft Edge WebView2 is missing or failed: {err}).\n\n\
                 Mirk keeps running while this box is open. Close it to quit Mirk.{log}"
            ));
            if let Some(own) = service.own {
                own.stop();
            }
            return Ok(());
        }
    };

    let mut remote = remote_pages::RemotePage::new(
        window.clone(),
        (*event_loop).clone(),
        proxy.clone(),
        webview_profile_dir("RemotePages"),
    );
    let mut webview = Some(webview);
    let mut tray: Option<desktop_tray::Tray> = None;
    let mut chosen = desktop_tray::load_choices(&data_dir);
    let sender = notices::Sender {
        app_id: APP_USER_MODEL_ID,
        is_packaged: std::env::current_exe().is_ok_and(|exe| is_packaged(&exe)),
        picture: webview_profile_dir("Notices").join("mirk.png"),
    };
    let old = sender.clone();
    std::thread::spawn(move || old.take_away());
    let mut notices = notices::Notices::new(sender, proxy.clone());
    let mut own_service = service.own;
    let mut quitting = false;
    let mut in_tray = false;
    let mut page_in_sight = true;
    let mut first_load = FirstLoad::begin(std::time::Instant::now());
    let mut asks_for_folder = false;
    let link = link.clone();
    *link.lock().unwrap_or_else(|e| e.into_inner()) = Some(proxy.clone());

    event_loop.run(move |event, _, control_flow| {
        match event {
            Event::NewEvents(StartCause::Init) => {
                // Explorer asks for the icons once more now that the button exists.
                set_window_icons(&window);
                match desktop_tray::Tray::new(&proxy, chosen) {
                    Ok(created) => tray = Some(created),
                    // Without the icon a hidden Mirk could not be reached, so closing quits.
                    Err(err) => {
                        let _ = write_studio_log(&format!("no icon in the tray: {err}"));
                    }
                }
            }
            Event::WindowEvent {
                window_id, event, ..
            } if window_id != window.id() => remote.popup_window_event(window_id, &event),
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => {
                    let _ = proxy.send_event(DesktopCmd::Close);
                }
                WindowEvent::Resized(_) => remote.window_resized(),
                WindowEvent::Moved(_) => remote.window_moved(),
                WindowEvent::Focused(true) => {
                    notices.clear();
                    if in_tray && window.is_visible() {
                        // Another program showed the window, see `single_instance`.
                        let _ = proxy.send_event(DesktopCmd::Open);
                    }
                    remote.window_focused();
                }
                _ => {}
            },
            Event::UserEvent(cmd) if quitting && !matches!(cmd, DesktopCmd::ExitNow) => {}
            Event::UserEvent(cmd) => match cmd {
                DesktopCmd::Drag => {
                    let _ = window.drag_window();
                }
                DesktopCmd::Minimize => window.set_minimized(true),
                DesktopCmd::ToggleMaximize => window.set_maximized(!window.is_maximized()),
                DesktopCmd::Resize(dir) => {
                    if !window.is_maximized() {
                        let _ = window.drag_resize_window(dir);
                    }
                }
                DesktopCmd::PageTitle(title) => {
                    // Shown on the taskbar button and in Alt+Tab.
                    let title: String = title
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(120)
                        .collect();
                    let title = title.trim();
                    window.set_title(if title.is_empty() {
                        single_instance::WINDOW_TITLE
                    } else {
                        title
                    });
                }
                DesktopCmd::PageReady(load) => {
                    first_load.page_runs(load, std::time::Instant::now());
                }
                DesktopCmd::PageBroken(load) => {
                    first_load.page_is_broken(load, std::time::Instant::now());
                }
                DesktopCmd::PageFocus(focused) => remote.mirk_page_focused(focused),
                DesktopCmd::AskForFolder if asks_for_folder => {}
                DesktopCmd::AskForFolder => {
                    asks_for_folder = true;
                    folder_choice::ask(places.clone(), proxy.clone());
                }
                DesktopCmd::FolderAsked => asks_for_folder = false,
                DesktopCmd::OpenDropped => drops.open(),
                DesktopCmd::AskAttention => {
                    if !window.is_focused() {
                        let kind = tao::window::UserAttentionType::Informational;
                        window.request_user_attention(Some(kind));
                    }
                }
                DesktopCmd::News(news) => {
                    if chosen.notices && (in_tray || !window.is_focused()) {
                        if let Err(err) = notices.show(&news) {
                            let _ = write_studio_log(&format!("Windows shows no notice: {err}"));
                        }
                    }
                }
                DesktopCmd::Zoom(scale) => {
                    if let Some(page) = &webview {
                        let _ = page.zoom(scale);
                    }
                }
                DesktopCmd::TellPage(script) => {
                    if let Some(page) = &webview {
                        let _ = page.evaluate_script(&script);
                    }
                }
                DesktopCmd::RemoteRequest(request) => remote.request(request),
                DesktopCmd::Remote(event) => remote.handle(event),
                DesktopCmd::Close if chosen.keep_running && tray.is_some() => {
                    in_tray = true;
                    window.set_visible(false);
                    remote.set_window_hidden(true);
                }
                DesktopCmd::Open | DesktopCmd::NewChat | DesktopCmd::OpenChat(_) => {
                    if in_tray {
                        in_tray = false;
                        window.set_visible(true);
                        set_window_icons(&window);
                        remote.set_window_hidden(false);
                    }
                    if window.is_minimized() {
                        window.set_minimized(false);
                    }
                    window.set_focus();
                    notices.clear();
                    let script = match cmd {
                        DesktopCmd::NewChat => Some(NEW_CHAT_SCRIPT.to_string()),
                        DesktopCmd::OpenChat(chat) => Some(format!(
                            "window.__mirkOpenChat?.({})",
                            serde_json::json!(chat)
                        )),
                        _ => None,
                    };
                    if let (Some(page), Some(script)) = (&webview, script) {
                        let _ = page.evaluate_script(&script);
                    }
                }
                DesktopCmd::ChoicesChanged => {
                    if let Some(tray) = &tray {
                        chosen = tray.choices();
                    }
                    if !chosen.notices {
                        notices.clear();
                    }
                    if let Err(err) = desktop_tray::save_choices(&data_dir, chosen) {
                        let _ = write_studio_log(&format!("could not save a setting: {err}"));
                    }
                }
                DesktopCmd::Close | DesktopCmd::Quit => {
                    quitting = true;
                    *link.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    if let Some(instance) = &instance {
                        instance.withdraw();
                    }
                    remote.close_all();
                    notices.clear();
                    window.set_visible(false);
                    tray = None;
                    let (own, proxy) = (own_service.take(), proxy.clone());
                    std::thread::spawn(move || {
                        if let Some(own) = own {
                            own.stop();
                        }
                        let _ = proxy.send_event(DesktopCmd::ExitNow);
                    });
                }
                DesktopCmd::ExitNow => {
                    webview = None;
                    *control_flow = ControlFlow::Exit;
                    return;
                }
                DesktopCmd::Wake => {}
            },
            _ => {}
        }

        let now = std::time::Instant::now();
        remote.tick(now);
        if let Some(page) = &webview {
            if !quitting && first_load.is_due(now) {
                let _ = page.load_url(&load_address(&url, first_load.tries));
            }
            // A page that knows that nobody sees it stops its timers and animations.
            let in_sight = !in_tray && !window.is_minimized();
            if in_sight != page_in_sight {
                page_in_sight = in_sight;
                let _ = page.set_visible(in_sight);
                // Windows gave it the keyboard while it was still hidden.
                if in_sight && window.is_focused() && !remote.has_keyboard() {
                    let _ = page.focus();
                }
            }
            for script in remote.take_states().iter().filter_map(|s| s.script()) {
                let _ = page.evaluate_script(&script);
            }
        }
        let load_again = first_load.again_at.filter(|_| !quitting);
        *control_flow = [remote.next_tick(), load_again]
            .into_iter()
            .flatten()
            .min()
            .map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
    });
}

#[cfg(target_os = "windows")]
fn main() -> Result<()> {
    use single_instance::Start;
    if let Some(code) = mirk_bridge::ssh_sign_in::help_ssh() {
        std::process::exit(code);
    }
    set_taskbar_identity();

    let token_path = default_token_path();
    let data_dir = token_path
        .parent()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let token = || load_or_create_token(&token_path).ok();
    let instance = match single_instance::start(&data_dir, token) {
        Start::First(instance) => instance,
        Start::HandedOver => return Ok(()),
        Start::Stuck => {
            let _ = write_studio_log("another Mirk is running but does not answer");
            show_message_box(
                "Mirk is already running but does not answer.\n\n\
                 Close it in Task Manager (Mirk Studio), then start Mirk again.",
            );
            return Ok(());
        }
    };

    let link = WindowLink::default();
    let bind = bind_address(std::env::var("MIRK_BIND").ok().as_deref());
    let service = match ensure_service(bind, Some(desktop_hook(&link))) {
        Ok(service) => service,
        Err(err) => {
            report_startup_failure("the local Mirk service did not start", &err);
            return Err(err);
        }
    };
    if let Some(instance) = &instance {
        instance.announce(service.own.as_ref().map(|_| service.addr.port()));
    }
    if let Err(err) = run_native_frameless_window(service, &link, instance, data_dir) {
        report_startup_failure("the window could not be created", &err);
        return Err(err);
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn main() -> Result<()> {
    if let Some(code) = mirk_bridge::ssh_sign_in::help_ssh() {
        std::process::exit(code);
    }
    let bind = bind_address(std::env::var("MIRK_BIND").ok().as_deref());
    let service = ensure_service(bind, None)?;
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(format!("http://{}", service.addr))
        .spawn();
    // Keep background daemon alive on macOS/Linux until Ctrl+C
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_computer_can_be_the_address() {
        let default = bind_address(None);
        assert_eq!(default.to_string(), "127.0.0.1:7420");
        assert_eq!(bind_address(Some("127.0.0.1:7433")).port(), 7433);
        for other in ["0.0.0.0:7433", "192.168.1.5:7433", "nonsense", ""] {
            assert_eq!(bind_address(Some(other)), default, "{other}");
        }
    }
}

#[cfg(test)]
mod spare_port_tests {
    use super::*;

    #[test]
    fn a_taken_port_is_replaced_by_the_same_few_others() {
        assert_eq!(
            spare_ports(7420).collect::<Vec<_>>(),
            [7421, 7422, 7423, 7424, 7425]
        );
        assert_eq!(spare_ports(u16::MAX).count(), 0);
    }
}

#[cfg(all(test, target_os = "windows"))]
mod desktop_tests {
    use super::*;
    use tao::{dpi::PhysicalSize, platform::windows::IconExtWindows, window::Icon};

    #[test]
    fn a_shown_page_is_not_the_app() {
        let app = "http://127.0.0.1:7420";
        assert!(is_preview(app, "http://127.0.0.1:7420/preview/p-1/a.html"));
        for other in [
            app,
            "http://127.0.0.1:7420/",
            "http://127.0.0.1:7420/?next=/preview/p-1",
            "http://127.0.0.1:7421/preview/p-1/a.html",
            "https://example.com/preview/p-1/a.html",
        ] {
            assert!(!is_preview(app, other), "{other}");
        }
    }

    #[test]
    fn only_the_mirk_that_answers_is_stopped() {
        let program = |pid, name: &str| mirk_bridge::processes::Program {
            pid,
            parent: 1,
            name: name.to_string(),
            started: Some(1),
            has_ended: false,
        };
        let mirk = |pid| RunningMirk { version: None, pid };
        let all = [
            program(1, "explorer.exe"),
            program(2, "Mirk-Studio-Windows-x64 (3).exe"),
            program(3, "mirkd.exe"),
            program(9, "Mirk-Studio.exe"),
        ];
        let pid = |mirk: &RunningMirk, all| program_of(mirk, all, 9).map(|p| p.pid);
        assert_eq!(pid(&mirk(Some(3)), &all), Some(3));
        assert_eq!(pid(&mirk(Some(1)), &all), None, "not a Mirk");
        assert_eq!(pid(&mirk(Some(9)), &all), None, "this one");
        assert_eq!(pid(&mirk(None), &all), None, "one of two");
        assert_eq!(pid(&mirk(None), &all[..2]), Some(2));
    }

    #[test]
    fn the_embedded_icon_loads_in_every_size() {
        for size in [16, 20, 24, 32, 40, 48, 64, 128, 256] {
            if let Err(err) = Icon::from_resource(1, Some(PhysicalSize::new(size, size))) {
                panic!("{size} px: {err}");
            }
        }
        assert!(Icon::from_resource(999, Some(PhysicalSize::new(32, 32))).is_err());
    }

    #[test]
    fn the_drawn_icon_is_usable() {
        for size in [16, 32, 256] {
            let pixels = brand_icon::mark_rgba(size);
            assert_eq!(pixels.len(), (size * size * 4) as usize);
            assert_eq!(pixels[3], 0, "the corner is transparent");
            let centre = ((size / 2 * size + size / 2) * 4 + 3) as usize;
            assert_eq!(pixels[centre], 255, "the centre is solid");
            assert!(Icon::from_rgba(pixels, size, size).is_ok());
        }
    }

    #[test]
    fn windows_accepts_the_taskbar_identity() {
        winsafe::SetCurrentProcessExplicitAppUserModelID(APP_USER_MODEL_ID).unwrap();
        assert_eq!(
            winsafe::GetCurrentProcessExplicitAppUserModelID().unwrap(),
            APP_USER_MODEL_ID
        );
    }

    #[test]
    fn a_store_package_keeps_its_own_identity() {
        let packaged = r"C:\Program Files\WindowsApps\Mirk_1.0_x64__abc\Mirk-Studio.exe";
        assert!(is_packaged(std::path::Path::new(packaged)));
        let portable = r"C:\Users\me\Downloads\Mirk-Studio (2).exe";
        assert!(!is_packaged(std::path::Path::new(portable)));
    }

    #[test]
    fn only_a_page_that_does_not_run_is_loaded_again() {
        let start = std::time::Instant::now();
        let after = |seconds: u64| start + Duration::from_secs(seconds);

        let mut load = FirstLoad::begin(start);
        load.page_runs(0, start);
        load.page_is_broken(0, after(60));
        assert!(!load.is_due(after(1000)));

        // Without its styles the script runs all the same, before or after the news about them.
        for is_first in [true, false] {
            let mut load = FirstLoad::begin(start);
            if is_first {
                load.page_runs(0, start);
            }
            load.page_is_broken(0, start);
            load.page_runs(0, start);
            assert!(!load.is_due(start));
            assert!(load.is_due(after(1)));
            // The page before is not gone yet.
            load.page_runs(0, after(2));
            assert!(load.is_due(after(100)));
            load.page_runs(2, after(101));
            assert!(!load.is_due(after(1000)));
        }

        // Nothing is heard at all. It does not go on for ever.
        let mut load = FirstLoad::begin(start);
        let loads = (1..4000).filter(|second| load.is_due(after(*second)));
        assert_eq!(loads.collect::<Vec<_>>(), [8, 24, 56, 120, 248, 504]);
    }

    #[test]
    fn a_mirk_is_asked_again_when_the_connection_breaks() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mirk = std::thread::spawn(move || {
            // Nothing comes, then only a half, then all.
            for part in [0, 1, 2] {
                let (mut stream, _) = listener.accept().unwrap();
                if part == 0 {
                    continue;
                }
                let _ = stream.read(&mut [0; 1024]).unwrap();
                let health = format!(r#"{{"status":"ok","version":"{APP_VERSION}"}}"#);
                let length = health.len();
                let told = &health[..length * part / 2];
                write!(
                    stream,
                    "HTTP/1.0 200 OK\r\nContent-Length: {length}\r\n\r\n{told}"
                )
                .unwrap();
            }
        });
        assert!(surely_running_mirk(&addr).is_some_and(|mirk| is_this_release(&mirk)));
        mirk.join().unwrap();
    }

    #[test]
    fn a_page_says_which_load_it_is() {
        let url = "http://127.0.0.1:7420";
        assert_eq!(load_of(url), 0);
        assert_eq!(load_of("http://127.0.0.1:7420/"), 0);
        for load in [1, 12] {
            let address = load_address(url, load);
            assert!(is_app_url(url, &address));
            assert_eq!(load_of(&address), load);
            assert_eq!(load_of(&format!("{address}#chat")), load);
        }
    }

    #[test]
    fn a_taken_port_is_known_without_a_connection() {
        // It listens, but takes no connection: its line for them is full after a few.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap();
        assert!(port_in_use(&addr));
        assert!(std::net::TcpListener::bind(addr).is_err());
        drop(taken);
        assert!(!port_in_use(&addr));
    }

    #[test]
    fn page_messages_become_commands() {
        assert!(matches!(
            parse_page_message("win:close", ""),
            Some(DesktopCmd::Close)
        ));
        assert!(matches!(
            parse_page_message("win:blur", ""),
            Some(DesktopCmd::PageFocus(false))
        ));
        assert!(matches!(
            parse_page_message("win:choose_folder", ""),
            Some(DesktopCmd::AskForFolder)
        ));
        assert!(matches!(
            parse_page_message("win:open_dropped", ""),
            Some(DesktopCmd::OpenDropped)
        ));
        assert!(matches!(
            parse_page_message(r#"remote:{"action":"hide"}"#, ""),
            Some(DesktopCmd::RemoteRequest(
                remote_rules::RemoteRequest::Hide {}
            ))
        ));
        for (message, expected) in [("win:zoom:110", 1.1), ("win:zoom:9999", 2.0)] {
            let Some(DesktopCmd::Zoom(scale)) = parse_page_message(message, "") else {
                panic!("{message}");
            };
            assert!((scale - expected).abs() < 0.001);
        }
        for unknown in ["", "win:", "win:quit", "quit", "remote:hide", "win:zoom:x"] {
            assert!(parse_page_message(unknown, "").is_none(), "{unknown}");
        }
    }

    #[test]
    fn without_a_window_nobody_is_told() {
        let hook = desktop_hook(&WindowLink::default());
        assert!(!hook("open"));
        assert!(!hook("anything"));
    }
}
