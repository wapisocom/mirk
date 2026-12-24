//! Sets up missing command-line tools in the background when the app opens, so nobody has to
//! install Claude Code, Codex, Antigravity or Gemini by hand.
//!
//! * on only for the real local app (never for a hub, tests, CI or `MIRK_AUTO_INSTALL=0`);
//! * one tool at a time, across every Mirk that runs on this computer;
//! * a tool that is already there is never touched, updated or started;
//! * no connection is not a failure: it waits; a real failure is tried again after 15 minutes,
//!   2, 12 and then every 24 hours, also after a restart;
//! * signing in always stays with the person.

use super::{AppState, DaemonMode};
use chrono::Utc;
use futures_util::future::BoxFuture;
use mirk_bridge::tool_install::{self, InstallPlaces, Tool, ToolInstallError};
use mirk_bridge::ProviderId;
use mirk_core::protocol::ServerWsEvent;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};

const BACK_OFF_SECS: [i64; 4] = [15 * 60, 2 * 3600, 12 * 3600, 24 * 3600];
/// How often a tool that went missing while Mirk runs is noticed.
const RECHECK: Duration = Duration::from_secs(6 * 3600);
const OFFLINE_RETRY: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ToolView {
    /// `ready` | `queued` | `installing` | `waiting_for_network` | `retry_later` | `off`
    pub state: &'static str,
    pub message: String,
}

/// What is remembered about a tool that could not be set up.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Failure {
    attempts: usize,
    next_try_unix: i64,
    /// A newer Mirk may do better, so it starts afresh.
    app_version: String,
    error: String,
}

/// The parts that touch the computer; tests replace them.
#[derive(Clone)]
pub(crate) struct ToolSetupHooks {
    pub find: Arc<dyn Fn(Tool) -> bool + Send + Sync>,
    pub reachable: Arc<dyn Fn(Tool) -> BoxFuture<'static, bool> + Send + Sync>,
    pub install:
        Arc<dyn Fn(Tool) -> BoxFuture<'static, Result<(), ToolInstallError>> + Send + Sync>,
    /// Whether a tool that is there also starts.
    pub answers: Arc<dyn Fn(Tool) -> BoxFuture<'static, bool> + Send + Sync>,
    /// Time for Mirk's own start, and the first reading of the chats, to finish before the first
    /// download. Connect does not wait for it.
    pub start_delay: Duration,
    /// Pause between two looks at whether another Mirk is done.
    pub lock_pause: Duration,
}

impl ToolSetupHooks {
    fn real() -> Self {
        Self {
            find: Arc::new(|tool| tool.find().is_some()),
            reachable: Arc::new(|tool| {
                Box::pin(async move {
                    tool_install::tool_source_reachable(tool, &InstallPlaces::default()).await
                })
            }),
            install: Arc::new(|tool| {
                Box::pin(async move {
                    tool_install::install_tool(tool, &InstallPlaces::default()).await
                })
            }),
            answers: Arc::new(|tool| {
                Box::pin(async move {
                    match tokio::task::spawn_blocking(move || tool.find()).await {
                        Ok(Some(bin)) => tool_install::tool_answers(&bin).await,
                        _ => false,
                    }
                })
            }),
            start_delay: Duration::from_secs(90),
            lock_pause: Duration::from_secs(5),
        }
    }
}

pub(crate) struct ToolSetup {
    hooks: Option<ToolSetupHooks>,
    /// `~/.mirk`: holds `tool-setup.json` and `tool-setup.lock`.
    dir: PathBuf,
    /// The install queue of this process.
    queue: tokio::sync::Mutex<()>,
    views: Mutex<BTreeMap<&'static str, ToolView>>,
}

impl ToolSetup {
    pub fn off() -> Self {
        Self::new(None, PathBuf::new())
    }

    fn new(hooks: Option<ToolSetupHooks>, dir: PathBuf) -> Self {
        Self {
            hooks,
            dir,
            queue: tokio::sync::Mutex::new(()),
            views: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn is_on(&self) -> bool {
        self.hooks.is_some()
    }

    pub fn view(&self, program: &str) -> Option<ToolView> {
        self.views.lock().ok()?.get(program).cloned()
    }

    pub fn json(&self) -> serde_json::Value {
        let views = self.views.lock().map(|v| v.clone()).unwrap_or_default();
        serde_json::to_value(views).unwrap_or_default()
    }

    fn state_file(&self) -> PathBuf {
        self.dir.join("tool-setup.json")
    }

    /// An unreadable file counts as "nothing failed yet".
    fn failures(&self) -> BTreeMap<String, Failure> {
        std::fs::read(self.state_file())
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    fn save_failure(&self, tool: Tool, failure: Option<Failure>) {
        let mut all = self.failures();
        let changed = match failure {
            Some(f) => {
                all.insert(tool.program().to_string(), f);
                true
            }
            None => all.remove(tool.program()).is_some(),
        };
        if !changed {
            return;
        }
        let half = self.dir.join("tool-setup.json.new");
        let saved = serde_json::to_vec_pretty(&all)
            .map_err(std::io::Error::other)
            .and_then(|raw| std::fs::write(&half, raw))
            .and_then(|()| std::fs::rename(&half, self.state_file()));
        if let Err(e) = saved {
            warn!("remembering a tool setup failed: {e}");
        }
    }

    /// Seconds until `tool` may be tried again by itself.
    fn wait_secs(&self, tool: Tool) -> i64 {
        self.failures()
            .get(tool.program())
            .filter(|f| f.app_version == env!("CARGO_PKG_VERSION"))
            .map_or(0, |f| (f.next_try_unix - Utc::now().timestamp()).max(0))
    }

    fn note_failure(&self, tool: Tool, error: &ToolInstallError) {
        let before = self
            .failures()
            .get(tool.program())
            .filter(|f| f.app_version == env!("CARGO_PKG_VERSION"))
            .map_or(0, |f| f.attempts);
        let pause = BACK_OFF_SECS[before.min(BACK_OFF_SECS.len() - 1)];
        self.save_failure(
            tool,
            Some(Failure {
                attempts: before + 1,
                next_try_unix: Utc::now().timestamp() + pause,
                app_version: env!("CARGO_PKG_VERSION").to_string(),
                error: error.code.as_str().to_string(),
            }),
        );
    }
}

/// Why a tool is not there after [`AppState::ensure_tool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotReady {
    pub message: String,
}

fn name(tool: Tool) -> &'static str {
    super::provider_jobs::provider_name(tool.provider())
}

fn switched_off() -> bool {
    let off = |v: String| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    };
    std::env::var("MIRK_AUTO_INSTALL").is_ok_and(off) || std::env::var_os("CI").is_some()
}

/// Another Mirk is installing something right now.
struct Busy;

/// Held while this Mirk installs something; the system lets go of it if Mirk crashes. `None` when
/// this computer cannot lock files at all: waiting would not help then.
fn lock_computer(dir: &Path) -> Result<Option<std::fs::File>, Busy> {
    let _ = std::fs::create_dir_all(dir);
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("tool-setup.lock"));
    let Ok(file) = opened else {
        return Ok(None);
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err(Busy),
        Err(std::fs::TryLockError::Error(_)) => Ok(None),
    }
}

impl AppState {
    /// Called for the real app only; see the module text for when this stays off.
    pub(crate) fn enable_tool_setup(&mut self) {
        if self.mode == DaemonMode::Local
            && self.discovery.creds_override.is_none()
            && self.provider_runner.is_none()
            && !switched_off()
        {
            let dir = self.discovery.home().join(".mirk");
            self.tool_setup = Arc::new(ToolSetup::new(Some(ToolSetupHooks::real()), dir));
        }
    }

    /// Runs the background setup with replaced parts.
    #[cfg(test)]
    pub(crate) fn with_tool_setup(mut self, hooks: ToolSetupHooks, dir: PathBuf) -> Self {
        self.tool_setup = Arc::new(ToolSetup::new(Some(hooks), dir));
        self
    }

    fn set_tool_view(&self, tool: Tool, state: &'static str, message: String) {
        let view = ToolView { state, message };
        let changed = self
            .tool_setup
            .views
            .lock()
            .is_ok_and(|mut v| v.insert(tool.program(), view.clone()).as_ref() != Some(&view));
        if changed {
            let _ = self.events_tx.send(ServerWsEvent::ToolSetupUpdated {
                tools: self.tool_setup.json(),
            });
        }
    }

    fn tool_is_ready(&self, tool: Tool) {
        self.tool_setup.save_failure(tool, None);
        let before = self.tool_setup.view(tool.program());
        if before.is_some_and(|view| view.state != "ready") {
            // The pages that hear of it now ask for the providers.
            self.discovery.known.expire();
        }
        self.set_tool_view(tool, "ready", format!("{} is ready.", name(tool)));
    }

    /// Sets up everything that is missing, then keeps an eye on it until Mirk closes.
    pub(crate) fn spawn_tool_setup(&self) {
        let Some(hooks) = self.tool_setup.hooks.clone() else {
            return;
        };
        let state = self.clone();
        let mut stop = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            let work = async {
                // What is missing is shown at once; the work waits until the start is over.
                let mut missing = Vec::new();
                for tool in Tool::ALL {
                    if !tool.is_overridden() && !state.tool_works(tool).await {
                        state.set_tool_view(tool, "queued", format!("Setting up {}…", name(tool)));
                        missing.push(tool);
                    } else {
                        state.tool_is_ready(tool);
                    }
                }
                if !missing.is_empty() {
                    tokio::time::sleep(hooks.start_delay).await;
                }
                loop {
                    let tools = state.tool_setup.dir.join("tools");
                    let clear = move || tool_install::remove_old_work(&tools);
                    let _ = tokio::task::spawn_blocking(clear).await;
                    let pause = state.set_up_missing_tools().await;
                    tokio::time::sleep(pause).await;
                }
            };
            tokio::select! {
                () = work => {}
                _ = stop.wait_for(|s| *s) => {}
            }
        });
    }

    /// One round over all tools; returns when the next one is due.
    async fn set_up_missing_tools(&self) -> Duration {
        let mut next = RECHECK;
        for tool in Tool::ALL {
            if tool.is_overridden() {
                continue;
            }
            if self.tool_works(tool).await {
                self.tool_is_ready(tool);
                continue;
            }
            let wait = self.tool_setup.wait_secs(tool);
            if wait > 0 {
                self.set_tool_view(tool, "retry_later", retry_text(tool));
                next = next.min(Duration::from_secs(wait.unsigned_abs() + 1));
                continue;
            }
            self.wait_for_quiet_chats().await;
            if self.ensure_tool(tool).await.is_err() {
                let wait = self.tool_setup.wait_secs(tool).unsigned_abs();
                next = next.min(if wait > 0 {
                    Duration::from_secs(wait + 1)
                } else {
                    OFFLINE_RETRY
                });
            }
        }
        next
    }

    /// Answers come first: an install waits for running chats, but not forever.
    async fn wait_for_quiet_chats(&self) {
        for _ in 0..20 {
            let busy = self
                .chat_abort_handles
                .lock()
                .is_ok_and(|running| !running.is_empty());
            if !busy {
                return;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }

    async fn tool_present(&self, tool: Tool) -> bool {
        let Some(hooks) = self.tool_setup.hooks.clone() else {
            return false;
        };
        tokio::task::spawn_blocking(move || (hooks.find)(tool))
            .await
            .unwrap_or(false)
    }

    /// The tool is there. After a failed setup it also has to start: a broken file left behind
    /// must not end the retries.
    async fn tool_works(&self, tool: Tool) -> bool {
        if !self.tool_present(tool).await {
            return false;
        }
        if !self.tool_setup.failures().contains_key(tool.program()) {
            return true;
        }
        match self.tool_setup.hooks.clone() {
            Some(hooks) => (hooks.answers)(tool).await,
            None => false,
        }
    }

    /// The background setup is on and the command-line tool of `pid` is not there.
    pub(crate) async fn tool_is_missing(&self, pid: ProviderId) -> bool {
        match Tool::from_provider(pid) {
            Some(tool) if self.tool_setup.is_on() => !self.tool_present(tool).await,
            _ => false,
        }
    }

    /// Makes sure `tool` is there, joining the queue. The work goes on when the caller stops
    /// waiting (a cancelled Connect does not break a half-finished download).
    pub(crate) async fn ensure_tool(&self, tool: Tool) -> Result<(), NotReady> {
        let state = self.clone();
        tokio::spawn(async move { state.ensure_tool_now(tool).await })
            .await
            .unwrap_or_else(|_| {
                Err(NotReady {
                    message: retry_text(tool),
                })
            })
    }

    async fn ensure_tool_now(&self, tool: Tool) -> Result<(), NotReady> {
        let setup = &self.tool_setup;
        let Some(hooks) = setup.hooks.clone() else {
            return Err(NotReady {
                message: retry_text(tool),
            });
        };
        let _turn = setup.queue.lock().await;
        if self.tool_works(tool).await {
            self.tool_is_ready(tool);
            return Ok(());
        }
        // Another Mirk may be installing the very same thing.
        let mut lock = lock_computer(&setup.dir);
        let mut rounds = 0;
        while lock.is_err() && rounds < 120 {
            self.set_tool_view(tool, "installing", format!("Setting up {}…", name(tool)));
            tokio::time::sleep(hooks.lock_pause).await;
            lock = lock_computer(&setup.dir);
            rounds += 1;
        }
        if self.tool_works(tool).await {
            self.tool_is_ready(tool);
            return Ok(());
        }
        let Ok(lock) = lock else {
            // Never two installs at once; the next round looks again.
            return Err(NotReady {
                message: format!(
                    "{} is still being set up. Try again in a moment.",
                    name(tool)
                ),
            });
        };
        if !(hooks.reachable)(tool).await {
            let message = "Waiting for internet…".to_string();
            self.set_tool_view(tool, "waiting_for_network", message.clone());
            return Err(NotReady { message });
        }
        self.set_tool_view(tool, "installing", format!("Setting up {}…", name(tool)));
        info!("setting up {}", tool.program());
        let result = (hooks.install)(tool).await;
        drop(lock);
        mirk_bridge::sdk_bin::forget_lookup_caches();
        mirk_bridge::auth_detect::invalidate_auth_cache();
        let present = self.tool_present(tool).await;
        if let Err(e) = &result {
            warn!(
                code = e.code.as_str(),
                "setting up {} reported: {e}",
                tool.program()
            );
        }
        // An installer can complain at the end and still leave a working program.
        let result = match result {
            Err(_) if present && (hooks.answers)(tool).await => Ok(()),
            other => other,
        };
        match result {
            Ok(()) if present => {
                info!("{} is set up", tool.program());
                self.tool_is_ready(tool);
                Ok(())
            }
            Ok(()) => {
                warn!("{} was set up but cannot be found", tool.program());
                self.setup_failed(tool, None)
            }
            Err(e) => self.setup_failed(tool, Some(&e)),
        }
    }

    fn setup_failed(&self, tool: Tool, error: Option<&ToolInstallError>) -> Result<(), NotReady> {
        use mirk_bridge::tool_install::ToolInstallErrorCode as Code;
        if let Some(e) = error.filter(|e| e.code == Code::Network) {
            // The server answered before, so this is not "offline". Every try starts from the
            // beginning: without the growing pause a weak line would download all day.
            self.tool_setup.note_failure(tool, e);
            let message = "The download was interrupted. Mirk will try again soon.".to_string();
            self.set_tool_view(tool, "retry_later", message.clone());
            return Err(NotReady { message });
        }
        let missing = ToolInstallError {
            code: Code::Other,
            detail: "not found after the setup".to_string(),
        };
        let error = error.unwrap_or(&missing);
        self.tool_setup.note_failure(tool, error);
        let message = error.message(name(tool));
        self.set_tool_view(tool, "retry_later", message.clone());
        Err(NotReady { message })
    }
}

fn retry_text(tool: Tool) -> String {
    format!("Mirk will try to set up {} again soon.", name(tool))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_bridge::tool_install::ToolInstallErrorCode;
    use mirk_store::MirkStore;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A pretend computer: which tools it has, whether it is online, what an install does.
    #[derive(Default)]
    struct Computer {
        has: Mutex<HashSet<&'static str>>,
        online: AtomicBool,
        /// How an install fails.
        broken: Mutex<Option<ToolInstallErrorCode>>,
        /// The tool is there although its install reported a failure.
        there_anyway: AtomicBool,
        /// It is there but does not start.
        dead: AtomicBool,
        installs: Mutex<Vec<&'static str>>,
        running: AtomicUsize,
        overlap: AtomicBool,
    }

    fn hooks(pc: &Arc<Computer>) -> ToolSetupHooks {
        let (a, b, c, d) = (pc.clone(), pc.clone(), pc.clone(), pc.clone());
        ToolSetupHooks {
            find: Arc::new(move |t| a.has.lock().unwrap().contains(t.program())),
            reachable: Arc::new(move |_| {
                let online = b.online.load(Ordering::SeqCst);
                Box::pin(async move { online })
            }),
            install: Arc::new(move |t| {
                let pc = c.clone();
                Box::pin(async move {
                    if pc.running.fetch_add(1, Ordering::SeqCst) > 0 {
                        pc.overlap.store(true, Ordering::SeqCst);
                    }
                    pc.installs.lock().unwrap().push(t.program());
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    pc.running.fetch_sub(1, Ordering::SeqCst);
                    let broken = *pc.broken.lock().unwrap();
                    if broken.is_none() || pc.there_anyway.load(Ordering::SeqCst) {
                        pc.has.lock().unwrap().insert(t.program());
                    }
                    match broken {
                        Some(code) => Err(ToolInstallError {
                            code,
                            detail: "refused".to_string(),
                        }),
                        None => Ok(()),
                    }
                })
            }),
            answers: Arc::new(move |_| {
                let dead = d.dead.load(Ordering::SeqCst);
                Box::pin(async move { !dead })
            }),
            start_delay: Duration::ZERO,
            lock_pause: Duration::from_millis(1),
        }
    }

    fn folder() -> PathBuf {
        std::env::temp_dir().join(format!("mirk-setup-{}", uuid::Uuid::new_v4()))
    }

    fn state(pc: &Arc<Computer>, dir: &Path) -> AppState {
        AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap())
            .with_tool_setup(hooks(pc), dir.to_path_buf())
    }

    fn shown(s: &AppState, tool: Tool) -> &'static str {
        s.tool_setup.view(tool.program()).unwrap().state
    }

    #[tokio::test]
    async fn missing_tools_are_set_up_one_after_another_and_present_ones_left_alone() {
        let pc = Arc::new(Computer::default());
        pc.online.store(true, Ordering::SeqCst);
        pc.has.lock().unwrap().insert("claude");
        let dir = folder();
        let s = state(&pc, &dir);
        // Connect pressed while the background round runs.
        let (_, joined) = tokio::join!(s.set_up_missing_tools(), s.ensure_tool(Tool::Codex));
        joined.unwrap();
        assert_eq!(*pc.installs.lock().unwrap().iter().max().unwrap(), "gemini");
        assert_eq!(pc.installs.lock().unwrap().len(), 3);
        assert!(!pc.overlap.load(Ordering::SeqCst));
        for tool in Tool::ALL {
            assert_eq!(shown(&s, tool), "ready");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_automatic_setup_waits_for_the_start_but_connect_does_not() {
        let (pc, dir) = (Arc::new(Computer::default()), folder());
        pc.online.store(true, Ordering::SeqCst);
        let slow = ToolSetupHooks {
            start_delay: Duration::from_secs(3600),
            ..hooks(&pc)
        };
        let s = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap())
            .with_tool_setup(slow, dir.clone());
        s.spawn_tool_setup();
        s.ensure_tool(Tool::Claude).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(*pc.installs.lock().unwrap(), ["claude"]);
        s.request_shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_check_from_before_an_install_is_not_good_any_more() {
        let (pc, dir) = (Arc::new(Computer::default()), folder());
        pc.online.store(true, Ordering::SeqCst);
        let s = state(&pc, &dir);
        std::fs::create_dir_all(&dir).unwrap();
        let known = &s.discovery.known;
        let end = |check| known.finish_check(check, Vec::new(), &dir);
        end(known.begin_check());
        assert!(known.is_newer_than(Duration::MAX));
        let running = known.begin_check();
        s.ensure_tool(Tool::Claude).await.unwrap();
        assert!(!known.is_newer_than(Duration::MAX));
        end(running);
        assert!(!known.is_newer_than(Duration::MAX));
        end(known.begin_check());
        // It is still there, so nothing has changed.
        s.ensure_tool(Tool::Claude).await.unwrap();
        assert!(known.is_newer_than(Duration::MAX));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failure_waits_also_after_a_restart_but_connect_tries_at_once() {
        let pc = Arc::new(Computer::default());
        pc.online.store(true, Ordering::SeqCst);
        *pc.broken.lock().unwrap() = Some(ToolInstallErrorCode::Blocked);
        let dir = folder();
        let s = state(&pc, &dir);
        let next = s.set_up_missing_tools().await;
        assert_eq!(pc.installs.lock().unwrap().len(), 4);
        assert!(next <= Duration::from_secs(15 * 60 + 1));
        assert_eq!(shown(&s, Tool::Claude), "retry_later");

        let again = state(&pc, &dir);
        again.set_up_missing_tools().await;
        assert_eq!(pc.installs.lock().unwrap().len(), 4);

        *pc.broken.lock().unwrap() = None;
        again.ensure_tool(Tool::Claude).await.unwrap();
        assert_eq!(shown(&again, Tool::Claude), "ready");
        assert_eq!(again.tool_setup.wait_secs(Tool::Claude), 0);
        assert!(again.tool_setup.wait_secs(Tool::Codex) > 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_download_that_breaks_off_is_not_restarted_every_two_minutes() {
        let pc = Arc::new(Computer::default());
        pc.online.store(true, Ordering::SeqCst);
        *pc.broken.lock().unwrap() = Some(ToolInstallErrorCode::Network);
        let dir = folder();
        let s = state(&pc, &dir);
        let next = s.set_up_missing_tools().await;
        assert!(next > OFFLINE_RETRY, "{next:?}");
        s.set_up_missing_tools().await;
        assert_eq!(pc.installs.lock().unwrap().len(), 4);
        assert_eq!(shown(&s, Tool::Claude), "retry_later");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_tool_that_is_there_is_ready_even_when_its_installer_complained() {
        let pc = Arc::new(Computer::default());
        pc.online.store(true, Ordering::SeqCst);
        *pc.broken.lock().unwrap() = Some(ToolInstallErrorCode::Other);
        pc.there_anyway.store(true, Ordering::SeqCst);
        let dir = folder();
        let s = state(&pc, &dir);
        s.ensure_tool(Tool::Claude).await.unwrap();
        assert_eq!(shown(&s, Tool::Claude), "ready");
        pc.dead.store(true, Ordering::SeqCst);
        s.ensure_tool(Tool::Codex).await.unwrap_err();
        assert_eq!(shown(&s, Tool::Codex), "retry_later");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn nothing_is_installed_while_another_mirk_holds_the_lock() {
        let pc = Arc::new(Computer::default());
        pc.online.store(true, Ordering::SeqCst);
        let dir = folder();
        let s = state(&pc, &dir);
        let other = lock_computer(&dir).ok().flatten().unwrap();
        s.ensure_tool(Tool::Codex).await.unwrap_err();
        assert!(pc.installs.lock().unwrap().is_empty());
        assert!(s.tool_setup.failures().is_empty());
        drop(other);
        s.ensure_tool(Tool::Codex).await.unwrap();
        assert_eq!(*pc.installs.lock().unwrap(), ["codex"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn offline_is_not_a_failure() {
        let pc = Arc::new(Computer::default());
        let dir = folder();
        let s = state(&pc, &dir);
        let next = s.set_up_missing_tools().await;
        assert_eq!(next, OFFLINE_RETRY);
        assert!(pc.installs.lock().unwrap().is_empty());
        assert_eq!(shown(&s, Tool::Codex), "waiting_for_network");
        assert!(s.tool_setup.failures().is_empty());
        pc.online.store(true, Ordering::SeqCst);
        s.set_up_missing_tools().await;
        assert_eq!(shown(&s, Tool::Codex), "ready");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn it_is_off_unless_the_real_app_turns_it_on() {
        let store = || MirkStore::open_in_memory().unwrap();
        assert!(!AppState::new(DaemonMode::Local, store()).tool_setup.is_on());
        let mut hub = AppState::new(DaemonMode::Hub, store());
        hub.enable_tool_setup();
        assert!(!hub.tool_setup.is_on());
    }
}
