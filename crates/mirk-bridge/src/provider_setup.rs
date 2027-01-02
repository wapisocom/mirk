//! One-click provider setup: install the official CLI, start the sign-in, watch for it to finish.
//!
//! * Install: only fixed, official packages (a [`ProviderId`] maps to a package name; nothing a
//!   client sends reaches a command line). npm failures are summarised so the real `npm error`
//!   line is shown instead of `npm warn` / `npm notice` noise.
//! * Sign-in: Gemini goes through `gemini --acp` (`initialize` -> `authenticate`), which lets the
//!   CLI open the browser itself and write its own settings. When that cannot work (no browser,
//!   old CLI) or for the other CLIs, a real terminal window is opened; on a machine without a
//!   display the sign-in goes on in Mirk's page ([`crate::page_sign_in`]), or the exact command is
//!   returned for the user to run. Antigravity signs in through `agy login`, which opens the browser
//!   by itself. The result states honestly what happened and whether the user still has to act.
//! * [`login_status_poll`] watches the sign-in state (2 s interval, up to 2 min) and can be
//!   cancelled with a [`CancelHandle`].

use crate::agents::{self, child::AgentChild, AgentKind};
use crate::auth_detect::{self, AuthEnv, AuthReport, AuthState};
use crate::page_sign_in;
use crate::path_norm::{try_quote_shell_arg, ShellDialect};
use crate::providers::{
    open_system_url, provider_cli_binary, provider_cli_binary_async, ProviderId, SdkActionOutcome,
};
use crate::sdk_bin::{self, Platform};
use crate::tool_install::{self, InstallPlaces, Tool};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);
pub const LOGIN_POLL_MAX_WAIT: Duration = Duration::from_secs(300);
pub const LOGIN_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Node can take many seconds to start the Gemini CLI for the first time.
const ACP_EARLY_WAIT: Duration = Duration::from_secs(15);
const ACP_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
/// Long enough to notice an `agy` that cannot sign in at all.
const AGY_LOGIN_EARLY_WAIT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------------------------
// Result types (additive: `SdkActionOutcome` itself is unchanged)
// ---------------------------------------------------------------------------------------------

/// What the UI should do after an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextStep {
    /// Start the sign-in (`launch_provider_sdk_login_detailed`).
    Login,
    /// Wait for / check the sign-in (`login_status_poll`, Verify).
    Verify,
    /// Something must be installed first (Node.js, the app).
    Install,
    /// Installed, but Mirk must be restarted to see it (PATH).
    Restart,
    None,
}

/// `SdkActionOutcome` plus the information a one-click flow needs. Serialises flat: the four
/// original fields stay at the top level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkActionDetail {
    #[serde(flatten)]
    pub outcome: SdkActionOutcome,
    pub next_step: NextStep,
    /// The user still has to finish something outside Mirk (browser / terminal): poll with
    /// [`login_status_poll`].
    #[serde(default)]
    pub awaiting_user: bool,
    /// Command to run in the user's own terminal when Mirk could not open one.
    #[serde(default)]
    pub manual_command: Option<String>,
    /// Sign-in URL the user must open, when no browser could be launched.
    #[serde(default)]
    pub login_url: Option<String>,
    /// To be typed at `login_url`.
    #[serde(default)]
    pub user_code: Option<String>,
    /// `login_url` shows a code that Mirk needs ([`crate::answer_page_sign_in`]).
    #[serde(default)]
    pub asks_code: bool,
}

impl SdkActionDetail {
    fn new(provider: ProviderId, action: &str, ok: bool, message: impl Into<String>) -> Self {
        Self {
            outcome: SdkActionOutcome {
                provider_id: provider,
                action: action.to_string(),
                ok,
                message: message.into(),
            },
            next_step: NextStep::None,
            awaiting_user: false,
            manual_command: None,
            login_url: None,
            user_code: None,
            asks_code: false,
        }
    }
    fn next(mut self, n: NextStep) -> Self {
        self.next_step = n;
        self
    }
    fn awaiting(mut self) -> Self {
        self.awaiting_user = true;
        self
    }
    fn manual(mut self, cmd: impl Into<String>) -> Self {
        self.manual_command = Some(cmd.into());
        self
    }
}

/// Cooperative cancellation for sign-in watchers and the background ACP process.
#[derive(Debug, Clone, Default)]
pub struct CancelHandle(Arc<AtomicBool>);

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

static ACTIVE_LOGINS: Mutex<Option<HashMap<ProviderId, CancelHandle>>> = Mutex::new(None);

fn register_login(provider: ProviderId) -> CancelHandle {
    let handle = CancelHandle::new();
    if let Ok(mut g) = ACTIVE_LOGINS.lock() {
        if let Some(old) = g
            .get_or_insert_with(HashMap::new)
            .insert(provider, handle.clone())
        {
            old.cancel();
        }
    }
    handle
}

/// Stops a running background sign-in helper (the Gemini ACP process) for `provider`.
pub fn cancel_provider_login(provider: ProviderId) {
    if let Ok(mut g) = ACTIVE_LOGINS.lock() {
        if let Some(h) = g.as_mut().and_then(|m| m.remove(&provider)) {
            h.cancel();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Auth status of one provider (cheap) and the sign-in watcher
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderAuthStatus {
    pub provider_id: ProviderId,
    pub installed: bool,
    pub state: AuthState,
    /// Legacy boolean: `Unknown` counts as usable.
    pub authenticated: bool,
    pub detail: String,
    pub needs_setup: bool,
}

fn status_from(provider: ProviderId, installed: bool, rep: &AuthReport) -> ProviderAuthStatus {
    ProviderAuthStatus {
        provider_id: provider,
        installed,
        state: rep.state,
        authenticated: installed && rep.state.usable(),
        detail: rep.detail.clone(),
        needs_setup: rep.needs_setup,
    }
}

/// Current sign-in state of one provider, without model discovery or the other providers.
/// `fresh` bypasses the short-lived CLI answer cache. Blocking work runs on the blocking pool.
pub async fn provider_auth_status(provider: ProviderId, fresh: bool) -> ProviderAuthStatus {
    tokio::task::spawn_blocking(move || provider_auth_status_blocking(provider, fresh))
        .await
        .unwrap_or_else(|_| ProviderAuthStatus {
            provider_id: provider,
            installed: false,
            state: AuthState::Unknown,
            authenticated: false,
            detail: "Status check failed".to_string(),
            needs_setup: false,
        })
}

pub fn provider_auth_status_blocking(provider: ProviderId, fresh: bool) -> ProviderAuthStatus {
    let home = sdk_bin::user_home_dir();
    let env = AuthEnv::real(&home);
    match provider {
        ProviderId::ClaudeCode => {
            let bin = provider_cli_binary(provider);
            let rep = match &bin {
                Some(_) => auth_detect::detect_claude_auth(&env, bin.as_deref(), fresh),
                None => AuthReport {
                    state: AuthState::NotAuthenticated,
                    source: auth_detect::AuthSource::None,
                    detail: "Claude Code is not set up yet".to_string(),
                    needs_setup: false,
                },
            };
            status_from(provider, bin.is_some(), &rep)
        }
        ProviderId::OpenAiCodex => {
            let bin = provider_cli_binary(provider);
            let rep = auth_detect::detect_codex_auth(&env, bin.as_deref(), fresh);
            status_from(provider, bin.is_some(), &rep)
        }
        ProviderId::GoogleGemini => {
            let bin = provider_cli_binary(provider);
            let rep = auth_detect::detect_gemini_auth(&env).report;
            status_from(provider, bin.is_some(), &rep)
        }
        ProviderId::Antigravity => {
            let bin = provider_cli_binary(provider);
            let rep = auth_detect::detect_antigravity_auth(&env, bin.as_deref(), fresh);
            status_from(provider, bin.is_some(), &rep)
        }
        ProviderId::OllamaLocal => {
            let installed = provider_cli_binary(provider).is_some();
            let rt = tokio::runtime::Handle::try_current();
            let (alive, n) = match rt {
                Ok(h) => h.block_on(crate::providers::probe_ollama_models_quick_pub()),
                Err(_) => (false, 0),
            };
            let (state, detail) = if alive && n > 0 {
                (AuthState::Authenticated, "Ollama running".to_string())
            } else if alive {
                (
                    AuthState::NotAuthenticated,
                    "Ollama is running but no models are downloaded yet".to_string(),
                )
            } else {
                (
                    AuthState::NotAuthenticated,
                    "Ollama is installed but not running. Start the Ollama app, then press Verify."
                        .to_string(),
                )
            };
            ProviderAuthStatus {
                provider_id: provider,
                installed: installed || alive,
                state,
                authenticated: state.usable(),
                detail,
                needs_setup: false,
            }
        }
        ProviderId::MorseApi => {
            let creds = crate::model_discovery::credentials_from_env_and_home(&home);
            let has_key = creds.has_api_key(ProviderId::MorseApi);
            let state = if has_key {
                AuthState::Authenticated
            } else {
                AuthState::NotAuthenticated
            };
            ProviderAuthStatus {
                provider_id: provider,
                installed: true,
                state,
                authenticated: has_key,
                detail: if has_key {
                    "Morse API key active".to_string()
                } else {
                    "Paste your Morse API key (sk_morse_...) in Providers".to_string()
                },
                needs_setup: false,
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LoginPollOptions {
    pub max_wait: Duration,
    pub interval: Duration,
}

impl Default for LoginPollOptions {
    fn default() -> Self {
        Self {
            max_wait: LOGIN_POLL_MAX_WAIT,
            interval: LOGIN_POLL_INTERVAL,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginPollOutcome {
    pub provider_id: ProviderId,
    /// The sign-in finished (state is `Authenticated`, or `Unknown` = usable but unverifiable).
    pub authenticated: bool,
    pub state: AuthState,
    pub detail: String,
    pub needs_setup: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub polls: u32,
    pub elapsed_ms: u64,
}

/// Watches one provider's sign-in state every `interval` until it is usable, `max_wait` passes
/// (default 2 min / 2 s) or `cancel` is triggered. Each check is a fresh one (no cached answer).
pub async fn login_status_poll(
    provider: ProviderId,
    opts: LoginPollOptions,
    cancel: &CancelHandle,
) -> LoginPollOutcome {
    let started = Instant::now();
    let mut polls = 0u32;
    loop {
        polls += 1;
        let st = provider_auth_status(provider, true).await;
        let done = st.installed && st.state != AuthState::NotAuthenticated && !st.needs_setup;
        let cancelled = cancel.is_cancelled();
        let timed_out = !done && started.elapsed() + opts.interval > opts.max_wait;
        if done {
            restart_programs(provider).await;
        }
        if done || cancelled || timed_out {
            return LoginPollOutcome {
                provider_id: provider,
                authenticated: done,
                state: st.state,
                detail: st.detail,
                needs_setup: st.needs_setup,
                timed_out: timed_out && !done && !cancelled,
                cancelled: cancelled && !done,
                polls,
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
        }
        tokio::time::sleep(opts.interval).await;
    }
}

/// Lets Mirk's running programs of this tool go: they keep the sign-in and the version they have
/// started with.
async fn restart_programs(provider: ProviderId) {
    let Some(kind) = AgentKind::from_provider(provider) else {
        return;
    };
    if let Some(program) = provider_cli_binary_async(provider).await {
        agents::restart(kind, &program).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// Use this `npm` instead of looking one up (tests).
    pub npm_bin: Option<PathBuf>,
    pub timeout: Duration,
    /// Open nodejs.org / download pages when something is missing.
    pub open_pages: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            npm_bin: None,
            timeout: INSTALL_TIMEOUT,
            open_pages: true,
        }
    }
}

fn provider_label(p: ProviderId) -> &'static str {
    match p {
        ProviderId::ClaudeCode => "Claude Code",
        ProviderId::OpenAiCodex => "Codex",
        ProviderId::GoogleGemini => "Gemini CLI",
        ProviderId::Antigravity => "Antigravity",
        ProviderId::MorseApi => "Morse",
        ProviderId::OllamaLocal => "Ollama",
    }
}

fn npm_package(p: ProviderId) -> Option<&'static str> {
    match p {
        ProviderId::ClaudeCode => Some("@anthropic-ai/claude-code"),
        ProviderId::OpenAiCodex => Some("@openai/codex"),
        ProviderId::GoogleGemini => Some("@google/gemini-cli"),
        _ => None,
    }
}

fn cli_command_name(p: ProviderId) -> &'static str {
    match p {
        ProviderId::ClaudeCode => "claude",
        ProviderId::OpenAiCodex => "codex",
        ProviderId::GoogleGemini => "gemini",
        ProviderId::Antigravity => "agy",
        ProviderId::MorseApi => "morse",
        ProviderId::OllamaLocal => "ollama",
    }
}

/// Keeps the lines that explain an `npm install` failure: `npm error` / `npm ERR!` lines first
/// (warn / notice / log-file pointers are noise), with friendly text for the usual causes.
pub fn summarize_npm_failure(stderr: &str, stdout: &str) -> String {
    let all = format!("{stderr}\n{stdout}");
    let lower = all.to_ascii_lowercase();
    if lower.contains("eacces")
        || lower.contains("eperm") && !lower.contains("operation not permitted, rename")
    {
        return "npm can't write to its global folder (permission denied). Set a user folder with \"npm config set prefix ~/.npm-global\" or use a Node version manager, then retry.".to_string();
    }
    if [
        "enotfound",
        "etimedout",
        "econnreset",
        "eai_again",
        "econnrefused",
        "network",
    ]
    .iter()
    .any(|k| lower.contains(k))
        && lower.contains("npm")
    {
        return "npm could not reach the package registry. Check your internet connection or proxy and retry.".to_string();
    }
    let strip = |l: &str| {
        let l = l.trim();
        let l = l
            .strip_prefix("npm error")
            .or_else(|| l.strip_prefix("npm ERR!"))
            .unwrap_or(l);
        l.trim().to_string()
    };
    let mut errors: Vec<String> = all
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("npm error") || l.starts_with("npm ERR!"))
        .map(strip)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("A complete log")
                && !l.contains("-debug-")
                && !l.starts_with("code ")
                || l.starts_with("code ")
        })
        .collect();
    errors.dedup();
    if errors.is_empty() {
        errors = all
            .lines()
            .map(str::trim)
            .filter(|l| {
                !l.is_empty()
                    && !l.starts_with("npm warn")
                    && !l.starts_with("npm WARN")
                    && !l.starts_with("npm notice")
            })
            .map(ToString::to_string)
            .collect();
        let n = errors.len();
        errors = errors.split_off(n.saturating_sub(3));
    }
    let text: String = errors.into_iter().take(4).collect::<Vec<_>>().join(" · ");
    let text: String = text.chars().take(400).collect();
    if text.is_empty() {
        "npm failed without an error message".to_string()
    } else {
        text
    }
}

/// A launcher the person's own npm made: not the vendor's program, and not what Mirk set up in its
/// own Node.js folder.
fn came_with_npm(bin: &Path) -> bool {
    if bin.parent().is_some_and(sdk_bin::is_mirk_node_dir) {
        return false;
    }
    sdk_bin::is_cmd_script(bin)
        || std::fs::canonicalize(bin)
            .is_ok_and(|real| real.components().any(|c| c.as_os_str() == "node_modules"))
}

/// Installs the official CLI of `provider` (compat wrapper around the detailed variant).
pub async fn install_provider_sdk(provider: ProviderId) -> Result<SdkActionOutcome> {
    Ok(install_provider_sdk_detailed(provider).await?.outcome)
}

pub async fn install_provider_sdk_detailed(provider: ProviderId) -> Result<SdkActionDetail> {
    install_provider_sdk_with(provider, InstallOptions::default()).await
}

/// Install with injectable `npm` / timeout (tests). Never returns `Err` for an expected failure:
/// the outcome carries `ok: false` and a readable message.
pub async fn install_provider_sdk_with(
    provider: ProviderId,
    opts: InstallOptions,
) -> Result<SdkActionDetail> {
    let label = provider_label(provider);
    match provider {
        ProviderId::Antigravity => {
            let has_it = tokio::task::spawn_blocking(|| Tool::Antigravity.find().is_some());
            if has_it.await.unwrap_or(false) {
                // It updates itself.
                return Ok(SdkActionDetail::new(
                    provider,
                    "install",
                    true,
                    "Antigravity is ready. Next: sign in.",
                )
                .next(NextStep::Login));
            }
            Ok(install_official(Tool::Antigravity).await)
        }
        ProviderId::OllamaLocal => {
            if opts.open_pages {
                open_system_url("https://ollama.com/download");
            }
            Ok(SdkActionDetail::new(
                provider,
                "install",
                true,
                "The official Ollama download page was opened in your browser. Click 'Verify' after installing.",
            )
            .next(NextStep::Verify))
        }
        ProviderId::MorseApi => Ok(SdkActionDetail::new(
            provider,
            "install",
            true,
            "Morse API support is built right into Mirk Studio. Paste your sk_morse_... API key to connect.",
        )
        .next(NextStep::Login)),
        ProviderId::ClaudeCode | ProviderId::OpenAiCodex | ProviderId::GoogleGemini => {
            // An npm installation the person already has is updated with npm; everything else comes
            // straight from the vendor and needs no Node.js.
            if opts.npm_bin.is_none() {
                if let Some(tool) = Tool::from_provider(provider) {
                    let by_npm = tokio::task::spawn_blocking(move || {
                        tool.find().is_some_and(|bin| came_with_npm(&bin))
                            && sdk_bin::locate_sdk_binary(&["npm"], &[]).is_some()
                    });
                    if !by_npm.await.unwrap_or(false) {
                        return Ok(install_official(tool).await);
                    }
                }
            }
            let pkg = npm_package(provider).unwrap_or_default();
            let npm = match opts.npm_bin.clone() {
                Some(n) => Some(n),
                None => sdk_bin::locate_sdk_binary_async(&["npm"], &[]).await,
            };
            let Some(npm) = npm else {
                return Ok(SdkActionDetail::new(
                    provider,
                    "install",
                    false,
                    format!("{label} could not be set up yet. Mirk will try again."),
                )
                .next(NextStep::Install));
            };

            let spec = format!("{pkg}@latest");
            let mut cmd = match sdk_bin::cli_command(
                &npm,
                &["install", "-g", "--no-fund", "--no-audit", &spec],
            ) {
                Ok(c) => c,
                Err(e) => {
                    return Ok(SdkActionDetail::new(
                        provider,
                        "install",
                        false,
                        format!("Could not start npm: {e}"),
                    ))
                }
            };
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            sdk_bin::apply_no_window_tokio(&mut cmd);
            // Windows does not replace the file of a running program.
            restart_programs(provider).await;
            let out = match tokio::time::timeout(opts.timeout, cmd.output()).await {
                Err(_) => {
                    let mins = (opts.timeout.as_secs() / 60).max(1);
                    return Ok(SdkActionDetail::new(
                        provider,
                        "install",
                        false,
                        format!("The installer didn't finish within {mins} minutes. Check your internet connection and press Connect to retry."),
                    ));
                }
                Ok(Err(e)) => {
                    return Ok(SdkActionDetail::new(
                        provider,
                        "install",
                        false,
                        format!("Could not run npm: {e}"),
                    ))
                }
                Ok(Ok(o)) => o,
            };
            if !out.status.success() {
                let msg = summarize_npm_failure(
                    &String::from_utf8_lossy(&out.stderr),
                    &String::from_utf8_lossy(&out.stdout),
                );
                return Ok(SdkActionDetail::new(
                    provider,
                    "install",
                    false,
                    format!("Install error: {msg}"),
                ));
            }
            sdk_bin::forget_lookup_caches();
            restart_programs(provider).await;
            let name = cli_command_name(provider);
            let found = opts.npm_bin.is_some()
                || sdk_bin::locate_sdk_binary_async(&[name], &[])
                    .await
                    .is_some();
            if found {
                Ok(SdkActionDetail::new(
                    provider,
                    "install",
                    true,
                    format!("{label} is ready. Next: sign in."),
                )
                .next(NextStep::Login))
            } else {
                Ok(SdkActionDetail::new(
                    provider,
                    "install",
                    false,
                    format!("{label} is almost ready. Mirk will finish setting it up shortly."),
                )
                .next(NextStep::Verify))
            }
        }
    }
}

/// Sets up `tool` from its vendor's own download (see [`tool_install`]).
async fn install_official(tool: Tool) -> SdkActionDetail {
    let provider = tool.provider();
    let label = provider_label(provider);
    let done = |ok: bool, m: String| SdkActionDetail::new(provider, "install", ok, m);
    let find = move || async move {
        tokio::task::spawn_blocking(move || tool.find())
            .await
            .ok()
            .flatten()
    };
    let was_there = find().await.is_some();
    let mut result = tool_install::install_tool(tool, &InstallPlaces::default()).await;
    sdk_bin::forget_lookup_caches();
    if let Err(e) = &result {
        tracing::warn!(
            tool = tool.program(),
            code = e.code.as_str(),
            "setup failed: {e}"
        );
    }
    let bin = find().await;
    let found = bin.is_some();
    // An installer can complain at the end and still leave a working program.
    if let (Err(_), false, Some(bin)) = (&result, was_there, &bin) {
        if tool_install::tool_answers(bin).await {
            result = Ok(());
        }
    }
    match result {
        Ok(()) if found => {
            done(true, format!("{label} is ready. Next: sign in.")).next(NextStep::Login)
        }
        Ok(()) => done(
            false,
            format!("{label} is almost ready. Mirk will finish setting it up shortly."),
        )
        .next(NextStep::Verify),
        Err(e) => done(false, e.message(label)).next(NextStep::Install),
    }
}

// ---------------------------------------------------------------------------------------------
// Terminal launching
// ---------------------------------------------------------------------------------------------

/// A prepared way to open a terminal window running one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLaunch {
    pub program: String,
    pub args: Vec<String>,
    /// A helper script to write (path, contents, executable) before starting `program`.
    pub script: Option<(PathBuf, String)>,
}

fn posix_command_line(bin: &Path, args: &[&str]) -> Result<String, String> {
    let quote = |s: &str| try_quote_shell_arg(s, ShellDialect::Posix).map_err(|e| e.to_string());
    let mut parts = Vec::new();
    // The launchers in Mirk's own Node.js folder start `node` by name.
    if let Some(dir) = bin.parent().filter(|d| sdk_bin::is_mirk_node_dir(d)) {
        parts.push(format!("PATH={}:\"$PATH\"", quote(&dir.to_string_lossy())?));
    }
    parts.push(quote(&bin.to_string_lossy())?);
    for a in args {
        parts.push(quote(a)?);
    }
    Ok(parts.join(" "))
}

/// Pure: decides how to open a terminal on `plat`. `which` resolves a program name on `PATH`.
/// Windows: `cmd /C start "<title>" <bin> <args>` (arguments validated for `cmd.exe`).
/// macOS: a temporary `.command` script opened with `open` (Terminal.app).
/// Linux: the first installed terminal emulator, only when a display exists.
pub fn plan_terminal_launch(
    plat: Platform,
    gui_available: bool,
    which: &dyn Fn(&str) -> Option<PathBuf>,
    bin: &Path,
    args: &[&str],
    title: &str,
    tmp_dir: &Path,
) -> Result<TerminalLaunch, String> {
    match plat {
        Platform::Windows => {
            sdk_bin::check_launch_args(bin, args, Platform::Windows).map_err(|e| e.to_string())?;
            let bad = |s: &str| {
                s.chars()
                    .any(|c| matches!(c, '%' | '"' | '&' | '|' | '<' | '>' | '^' | '\r' | '\n'))
            };
            if bad(&bin.to_string_lossy()) || bad(title) {
                return Err(
                    "the program path contains characters cmd.exe cannot start safely".to_string(),
                );
            }
            let mut a = vec![
                "/C".to_string(),
                "start".to_string(),
                title.to_string(),
                bin.to_string_lossy().to_string(),
            ];
            a.extend(args.iter().map(|s| (*s).to_string()));
            Ok(TerminalLaunch {
                program: "cmd".to_string(),
                args: a,
                script: None,
            })
        }
        Platform::Macos => {
            let line = posix_command_line(bin, args)?;
            let script = format!(
                "#!/bin/bash\nclear\n{line}\nstatus=$?\necho\necho \"Finished (exit code $status). You can close this window.\"\nread -n 1 -s -r -p \"Press any key to close...\"\nrm -f \"$0\"\n"
            );
            let path = tmp_dir.join(format!("mirk-signin-{}.command", uuid::Uuid::new_v4()));
            Ok(TerminalLaunch {
                program: "open".to_string(),
                args: vec![path.to_string_lossy().to_string()],
                script: Some((path, script)),
            })
        }
        Platform::Linux => {
            if !gui_available {
                return Err("no graphical session".to_string());
            }
            let line = posix_command_line(bin, args)?;
            let inner = format!("{line}; echo; printf 'Press Enter to close...'; read _");
            // (program, leading args before the command)
            let candidates: [(&str, &[&str]); 7] = [
                ("x-terminal-emulator", &["-e"]),
                ("gnome-terminal", &["--"]),
                ("konsole", &["-e"]),
                ("xfce4-terminal", &["-x"]),
                ("kitty", &[]),
                ("alacritty", &["-e"]),
                ("xterm", &["-e"]),
            ];
            for (prog, lead) in candidates {
                if let Some(path) = which(prog) {
                    let mut a: Vec<String> = lead.iter().map(|s| (*s).to_string()).collect();
                    a.extend(["sh".to_string(), "-c".to_string(), inner.clone()]);
                    return Ok(TerminalLaunch {
                        program: path.to_string_lossy().to_string(),
                        args: a,
                        script: None,
                    });
                }
            }
            Err("no terminal emulator found".to_string())
        }
    }
}

fn which_on_path(name: &str) -> Option<PathBuf> {
    let path = sdk_bin::real_env("PATH")?;
    sdk_bin::split_path_list(&path, Platform::current())
        .into_iter()
        .map(|d| d.join(name))
        .find(|p| sdk_bin::is_launchable_file(p, Platform::current()))
}

fn gui_available(plat: Platform) -> bool {
    match plat {
        Platform::Windows | Platform::Macos => true,
        Platform::Linux => {
            sdk_bin::real_env("DISPLAY").is_some() || sdk_bin::real_env("WAYLAND_DISPLAY").is_some()
        }
    }
}

/// Opens a real terminal running `bin args`. `Err` carries the reason (no display, no terminal).
fn open_terminal(bin: &Path, args: &[&str], title: &str) -> Result<(), String> {
    let plat = Platform::current();
    let plan = plan_terminal_launch(
        plat,
        gui_available(plat),
        &which_on_path,
        bin,
        args,
        title,
        &std::env::temp_dir(),
    )?;
    if let Some((path, contents)) = &plan.script {
        std::fs::write(path, contents).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
    }
    let mut cmd = std::process::Command::new(&plan.program);
    cmd.args(&plan.args);
    sdk_bin::apply_no_window_std(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not start {}: {e}", plan.program))
}

/// Shell-ready text of a command, shown when no terminal could be opened.
fn manual_line(program: &str, args: &[&str]) -> String {
    std::iter::once(program)
        .chain(args.iter().copied())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The command a person can paste: the short name when their `PATH` has it, else the full path
/// (the tools Mirk sets up are not on `PATH`).
fn manual_command(provider: ProviderId, bin: &Path, args: &[&str]) -> String {
    let short = manual_line(cli_command_name(provider), args);
    let dirs = sdk_bin::real_env("PATH")
        .map(|p| sdk_bin::split_path_list(&p, Platform::current()))
        .unwrap_or_default();
    if bin.parent().is_some_and(|d| dirs.iter().any(|p| p == d)) {
        return short;
    }
    if cfg!(windows) {
        // As PowerShell, the normal Windows terminal, wants it.
        let path = bin.to_string_lossy().replace('\'', "''");
        return manual_line(&format!("& '{path}'"), args);
    }
    posix_command_line(bin, args).unwrap_or(short)
}

/// Starts a sign-in in a real terminal, or explains how to do it by hand.
fn terminal_login(
    provider: ProviderId,
    bin: &Path,
    args: &[&str],
    title: &str,
    after: &str,
) -> SdkActionDetail {
    let manual = manual_command(provider, bin, args);
    match open_terminal(bin, args, title) {
        Ok(()) => SdkActionDetail::new(
            provider,
            "login",
            true,
            format!(
                "A terminal window opened for {title}. {after} This card updates automatically."
            ),
        )
        .next(NextStep::Verify)
        .awaiting()
        .manual(manual),
        Err(why) => {
            tracing::info!(provider = provider.as_str(), %why, "could not open a terminal for sign-in");
            SdkActionDetail::new(
                provider,
                "login",
                false,
                format!("Couldn't open a terminal. Run \"{manual}\" in your own terminal once to sign in, then press Verify."),
            )
            .next(NextStep::Verify)
            .manual(manual)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Gemini sign-in through ACP
// ---------------------------------------------------------------------------------------------

/// How the ACP sign-in attempt stands after the early-wait window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpLogin {
    /// The CLI finished authenticating already.
    Authenticated,
    /// The CLI is waiting for the user (it opened the browser); a background task keeps the
    /// process alive until it finishes, is cancelled or times out.
    Waiting,
    /// The CLI could not open a browser and asks for a pasted code: this flow cannot finish it.
    NeedsCode(Option<String>),
    /// ACP is not usable (old CLI, error): fall back to a terminal.
    Failed(String),
}

enum AcpEvent {
    Line(String),
    Text(String),
    Closed,
}

pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// First `https://` URL in `text` (up to whitespace), for the manual-code fallback.
pub fn extract_login_url(text: &str) -> Option<String> {
    let clean = strip_ansi(text);
    let start = clean.find("https://")?;
    let url: String = clean[start..]
        .chars()
        .take_while(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    (url.len() > 12).then_some(url)
}

/// Drives `gemini --acp`: `initialize`, then `authenticate` with `oauth-personal`. Returns once the
/// outcome is known or `early_wait` elapsed; a still-waiting login keeps running in the
/// background (cancel via `cancel`, or `total` timeout) and the process is killed at the end.
pub async fn gemini_acp_login(
    bin: &Path,
    cancel: CancelHandle,
    early_wait: Duration,
    total: Duration,
) -> AcpLogin {
    let mut cmd = match sdk_bin::cli_command(bin, &["--acp"]) {
        Ok(c) => c,
        Err(e) => return AcpLogin::Failed(e.to_string()),
    };
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .current_dir(sdk_bin::user_home_dir());
    sdk_bin::apply_no_window_tokio(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return AcpLogin::Failed(format!("could not start: {e}")),
    };
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return AcpLogin::Failed("no pipes".to_string());
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AcpEvent>();
    let tx_out = tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            let _ = tx_out.send(AcpEvent::Line(l));
        }
        let _ = tx_out.send(AcpEvent::Closed);
    });
    tokio::spawn(async move {
        let mut r = BufReader::new(stderr);
        let mut buf = [0u8; 2048];
        loop {
            match tokio::io::AsyncReadExt::read(&mut r, &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = tx.send(AcpEvent::Text(
                        String::from_utf8_lossy(&buf[..n]).to_string(),
                    ));
                }
            }
        }
    });

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}"#;
    if stdin
        .write_all(format!("{init}\n").as_bytes())
        .await
        .is_err()
    {
        return AcpLogin::Failed("could not talk to the CLI".to_string());
    }
    let _ = stdin.flush().await;

    let (res_tx, res_rx) = tokio::sync::oneshot::channel::<AcpLogin>();
    let res_tx = Arc::new(Mutex::new(Some(res_tx)));
    let report = {
        let res_tx = res_tx.clone();
        move |r: AcpLogin| {
            if let Ok(mut g) = res_tx.lock() {
                if let Some(t) = g.take() {
                    let _ = t.send(r);
                }
            }
        }
    };
    let supervisor_cancel = cancel.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let mut sent_auth = false;
        let mut text_seen = String::new();
        let outcome_done = loop {
            if supervisor_cancel.is_cancelled() || started.elapsed() > total {
                break false;
            }
            let ev = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
            let ev = match ev {
                Err(_) => continue,
                Ok(None) => break false,
                Ok(Some(e)) => e,
            };
            match ev {
                AcpEvent::Closed => {
                    // The process ended: success only if authenticate already answered OK.
                    report(AcpLogin::Failed(
                        "the CLI exited before signing in".to_string(),
                    ));
                    break false;
                }
                AcpEvent::Text(t) => {
                    text_seen.push_str(&t);
                    let low = strip_ansi(&text_seen).to_ascii_lowercase();
                    if low.contains("authorization code") || low.contains("enter the code") {
                        report(AcpLogin::NeedsCode(extract_login_url(&text_seen)));
                        break false;
                    }
                }
                AcpEvent::Line(l) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(l.trim()) else {
                        // Non-JSON on stdout can still be the manual-code prompt.
                        text_seen.push_str(&l);
                        let low = strip_ansi(&text_seen).to_ascii_lowercase();
                        if low.contains("authorization code") {
                            report(AcpLogin::NeedsCode(extract_login_url(&text_seen)));
                            break false;
                        }
                        continue;
                    };
                    match v.get("id").and_then(serde_json::Value::as_i64) {
                        Some(1) => {
                            if v.get("error").is_some() {
                                report(AcpLogin::Failed("initialize was refused".to_string()));
                                break false;
                            }
                            let offered = v
                                .pointer("/result/authMethods")
                                .and_then(serde_json::Value::as_array)
                                .is_some_and(|a| {
                                    a.iter().any(|m| {
                                        m.get("id").and_then(serde_json::Value::as_str)
                                            == Some("oauth-personal")
                                    })
                                });
                            if !offered {
                                report(AcpLogin::Failed(
                                    "this Gemini CLI does not offer Google sign-in over ACP"
                                        .to_string(),
                                ));
                                break false;
                            }
                            if !sent_auth {
                                sent_auth = true;
                                let auth = r#"{"jsonrpc":"2.0","id":2,"method":"authenticate","params":{"methodId":"oauth-personal"}}"#;
                                if stdin
                                    .write_all(format!("{auth}\n").as_bytes())
                                    .await
                                    .is_err()
                                {
                                    report(AcpLogin::Failed(
                                        "could not talk to the CLI".to_string(),
                                    ));
                                    break false;
                                }
                                let _ = stdin.flush().await;
                            }
                        }
                        Some(2) => {
                            if v.get("error").is_some() {
                                report(AcpLogin::Failed(
                                    "the CLI rejected the sign-in".to_string(),
                                ));
                                break false;
                            }
                            report(AcpLogin::Authenticated);
                            break true;
                        }
                        _ => {}
                    }
                }
            }
        };
        let _ = outcome_done;
        // Nothing more to wait for: make sure the caller is released, then stop the process.
        report(AcpLogin::Waiting);
        let _ = child.kill().await;
    });

    match tokio::time::timeout(early_wait, res_rx).await {
        Ok(Ok(r)) => r,
        // Still in progress: the user is signing in in the browser.
        _ => AcpLogin::Waiting,
    }
}

// ---------------------------------------------------------------------------------------------
// Sign-in entry points
// ---------------------------------------------------------------------------------------------

/// Starts the official sign-in of `provider` (compat wrapper around the detailed variant).
pub async fn launch_provider_sdk_login(provider: ProviderId) -> Result<SdkActionOutcome> {
    let detail = launch_provider_sdk_login_detailed(provider, LoginHow::default()).await?;
    Ok(detail.outcome)
}

/// How a sign-in is wanted.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoginHow {
    /// The person does not sit at this computer, so nothing may open on its screen.
    pub from_afar: bool,
    /// The tool is signed in, and the person wants another account.
    pub again: bool,
}

/// The file in which a tool keeps its sign-in, and when it was changed. `None` for those that keep
/// it somewhere else.
pub fn sign_in_changed_at(provider: ProviderId) -> Option<std::time::SystemTime> {
    let home = sdk_bin::user_home_dir();
    let env = AuthEnv::real(&home);
    let file = auth_detect::sign_in_file(&env, provider)?;
    std::fs::metadata(file).ok()?.modified().ok()
}

/// Starts the official sign-in and reports honestly what happened (`ok`, whether the user must
/// still act, the next step, the manual command if no terminal could be opened).
pub async fn launch_provider_sdk_login_detailed(
    provider: ProviderId,
    how: LoginHow,
) -> Result<SdkActionDetail> {
    auth_detect::invalidate_auth_cache();
    let on_page = how.from_afar || !gui_available(Platform::current());
    let cancel = register_login(provider);
    let missing = |name: &str| {
        SdkActionDetail::new(
            provider,
            "login",
            false,
            format!("{name} is still being set up. Try again in a moment."),
        )
        .next(NextStep::Install)
    };
    Ok(match provider {
        ProviderId::ClaudeCode => match provider_cli_binary_async(provider).await {
            None => missing("Claude Code"),
            Some(bin) if on_page => page_login(provider, bin, cancel).await,
            Some(bin) => {
                // They keep the old sign-in and would answer the next message with it.
                agents::restart(AgentKind::Claude, &bin).await;
                tokio::task::spawn_blocking(move || {
                    terminal_login(
                        provider,
                        &bin,
                        &["auth", "login"],
                        "Claude Code sign-in",
                        "Approve your Claude account in the browser.",
                    )
                })
                .await?
            }
        },
        ProviderId::OpenAiCodex => match provider_cli_binary_async(provider).await {
            None => missing("Codex"),
            Some(bin) if on_page => page_login(provider, bin, cancel).await,
            Some(bin) => {
                tokio::task::spawn_blocking(move || {
                    terminal_login(
                        provider,
                        &bin,
                        &["login"],
                        "OpenAI Codex sign-in",
                        "Sign in with ChatGPT in the browser.",
                    )
                })
                .await?
            }
        },
        ProviderId::GoogleGemini => match provider_cli_binary_async(provider).await {
            None => missing("the Gemini CLI"),
            Some(bin) => gemini_login(provider, bin, cancel).await?,
        },
        ProviderId::Antigravity => match provider_cli_binary_async(provider).await {
            None => missing("Antigravity"),
            Some(bin) => {
                let wait = (!on_page).then_some(AGY_LOGIN_EARLY_WAIT);
                antigravity_login(provider, bin, cancel, wait, how.again).await?
            }
        },
        ProviderId::OllamaLocal => match provider_cli_binary(provider) {
            None => {
                open_system_url("https://ollama.com/download");
                SdkActionDetail::new(provider, "login", false, "Install Ollama first.")
                    .next(NextStep::Install)
            }
            Some(bin) => {
                tokio::task::spawn_blocking(move || {
                    // `ollama list` also starts Ollama when it is not running. Only a computer
                    // without any model needs the big download.
                    let listed =
                        sdk_bin::run_blocking(&bin, &["list"], Duration::from_secs(30), None);
                    let models = listed
                        .ok()
                        .filter(|run| run.code == Some(0))
                        .map_or(0, |run| {
                            run.stdout
                                .lines()
                                .skip(1)
                                .filter(|l| !l.trim().is_empty())
                                .count()
                        });
                    if models > 0 {
                        return SdkActionDetail::new(
                            provider,
                            "login",
                            true,
                            format!("Ollama is running with {models} model(s)."),
                        )
                        .next(NextStep::Verify);
                    }
                    terminal_login(
                        provider,
                        &bin,
                        &["pull", "qwen2.5-coder:7b"],
                        "Ollama model download",
                        "The model (about 4.7 GB) downloads there.",
                    )
                })
                .await?
            }
        },
        ProviderId::MorseApi => {
            open_system_url("https://console.trymorse.ai");
            SdkActionDetail::new(
                provider,
                "login",
                true,
                "Opened console.trymorse.ai. Create an sk_morse_... API key and paste it in the Morse card.",
            )
            .next(NextStep::Verify)
        }
    })
}

/// The tool tells Mirk's page what to open.
async fn page_login(provider: ProviderId, bin: PathBuf, cancel: CancelHandle) -> SdkActionDetail {
    let detail = |ok: bool, message: String| SdkActionDetail::new(provider, "login", ok, message);
    let Some(now) = page_sign_in::start(provider, bin, cancel).await else {
        return detail(false, "The sign-in did not start. Try again.".into());
    };
    if now.ended.is_some() {
        let is_in = now.ended == Some(true);
        let next = if is_in {
            NextStep::Verify
        } else {
            NextStep::None
        };
        let message = now.trouble.unwrap_or_else(|| "Signed in.".into());
        return detail(is_in, message).next(next);
    }
    let mut detail = detail(true, now.words()).next(NextStep::Verify).awaiting();
    detail.login_url = now.url;
    detail.user_code = now.code;
    detail.asks_code = now.asks;
    detail
}

async fn gemini_login(
    provider: ProviderId,
    bin: PathBuf,
    cancel: CancelHandle,
) -> Result<SdkActionDetail> {
    let plat = Platform::current();
    if gui_available(plat) {
        match gemini_acp_login(&bin, cancel, ACP_EARLY_WAIT, ACP_TOTAL_TIMEOUT).await {
            AcpLogin::Authenticated => {
                return Ok(SdkActionDetail::new(
                    provider,
                    "login",
                    true,
                    "Gemini sign-in completed.",
                )
                .next(NextStep::Verify))
            }
            AcpLogin::Waiting => {
                return Ok(SdkActionDetail::new(
                    provider,
                    "login",
                    true,
                    "Finish signing in to Google in your browser. This card updates automatically.",
                )
                .next(NextStep::Verify)
                .awaiting())
            }
            AcpLogin::NeedsCode(_) | AcpLogin::Failed(_) => {
                // fall through to the terminal flow
            }
        }
    }
    tokio::task::spawn_blocking(move || {
        terminal_login(
            provider,
            &bin,
            &[],
            "Google Gemini sign-in",
            "Choose \"Login with Google\" and finish in the browser.",
        )
    })
    .await
    .map_err(Into::into)
}

/// `agy login` opens the browser by itself and ends when the person has signed in there. Without
/// an `early_wait`, it goes on in Mirk's page.
async fn antigravity_login(
    provider: ProviderId,
    bin: PathBuf,
    cancel: CancelHandle,
    early_wait: Option<Duration>,
    again: bool,
) -> Result<SdkActionDetail> {
    let detail = |ok: bool, message: &str| {
        SdkActionDetail::new(provider, "login", ok, message).next(NextStep::Verify)
    };
    let program = bin.clone();
    let now = tokio::task::spawn_blocking(move || {
        let home = sdk_bin::user_home_dir();
        auth_detect::detect_antigravity_auth(&AuthEnv::real(&home), Some(&program), true)
    })
    .await?;
    if now.state == AuthState::Authenticated && !again {
        return Ok(detail(
            true,
            "Antigravity is signed in with your Google account.",
        ));
    }
    if now.detail == auth_detect::ANTIGRAVITY_TOO_OLD {
        return Ok(detail(false, &now.detail));
    }
    let Some(early_wait) = early_wait else {
        return Ok(page_login(provider, bin, cancel).await);
    };
    let child = match AgentChild::spawn(AgentKind::Antigravity, &bin, &["login"], None).await {
        Ok(child) => child,
        Err(error) => return Ok(detail(false, &error.to_string())),
    };
    let sign_in = tokio::spawn(follow_antigravity_login(
        child,
        bin,
        cancel,
        ACP_TOTAL_TIMEOUT,
    ));
    Ok(match tokio::time::timeout(early_wait, sign_in).await {
        Ok(Ok(Ok(()))) => detail(true, "Antigravity sign-in completed."),
        Ok(Ok(Err(url))) => {
            let mut failed = detail(
                false,
                "Antigravity could not start the sign-in. Try again in a moment.",
            );
            failed.login_url = url;
            failed
        }
        Ok(Err(error)) => return Err(error.into()),
        // Goes on by itself.
        Err(_) => detail(
            true,
            "Your browser opens for the sign-in. Finish signing in to Google there. This card updates automatically.",
        )
        .awaiting(),
    })
}

/// Waits for the end of `agy login`. An error carries the address it printed, if there was one.
async fn follow_antigravity_login(
    mut child: AgentChild,
    program: PathBuf,
    cancel: CancelHandle,
    limit: Duration,
) -> Result<(), Option<String>> {
    const MAX_OUTPUT: u64 = 64 * 1024;
    let mut text = Vec::new();
    let stdout = child.take_stdout();
    let read = async {
        if let Some(stdout) = stdout {
            let mut stdout = tokio::io::AsyncReadExt::take(stdout, MAX_OUTPUT);
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut text).await;
        }
        // Its end is what counts, not that of its output.
        std::future::pending::<()>().await;
    };
    let cancelled = async {
        while !cancel.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    let status = tokio::select! {
        status = child.wait() => status.ok(),
        () = read => None,
        () = cancelled => None,
        () = tokio::time::sleep(limit) => None,
    };
    let errors = child.errors();
    child.finish(Duration::ZERO).await;
    if status.is_some_and(|status| status.success()) {
        auth_detect::invalidate_auth_cache();
        // The one that runs may still work without the new sign-in.
        agents::restart(AgentKind::Antigravity, &program).await;
        return Ok(());
    }
    let printed = String::from_utf8_lossy(&text);
    Err(extract_login_url(&printed).or_else(|| extract_login_url(&errors.text())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mirk-setup-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn npm_summary_prefers_error_lines_over_warn_and_notice() {
        let stderr = "npm warn deprecated @github/keytar@7.10.6: x\nnpm warn deprecated y\nnpm notice New major version available\nnpm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/@google%2fnope\nnpm error A complete log of this run can be found in: /x/_logs/2026-debug-0.log\n";
        let s = summarize_npm_failure(stderr, "");
        assert!(s.contains("E404"), "{s}");
        assert!(s.contains("404 Not Found"), "{s}");
        assert!(
            !s.contains("deprecated") && !s.contains("notice") && !s.contains("complete log"),
            "{s}"
        );
    }

    #[test]
    fn npm_summary_recognises_permission_and_network_problems() {
        let eacces = "npm warn a\nnpm warn b\nnpm warn c\nnpm error code EACCES\nnpm error syscall mkdir\nnpm error path /usr/lib/node_modules\n";
        let s = summarize_npm_failure(eacces, "");
        assert!(
            s.contains("permission denied") && s.contains("npm config set prefix"),
            "{s}"
        );
        let net = "npm error code ENOTFOUND\nnpm error network request to https://registry.npmjs.org failed\n";
        assert!(summarize_npm_failure(net, "").contains("registry"));
        // No `npm error` lines at all: last meaningful lines, without warn / notice.
        let odd = "npm warn x\nsomething broke\nnpm notice y\n";
        assert_eq!(summarize_npm_failure(odd, ""), "something broke");
        assert!(!summarize_npm_failure("", "").is_empty());
    }

    #[tokio::test]
    async fn antigravity_signs_in_through_its_own_login_command() {
        use crate::agents::fake_agent::FakeAgent;
        use serde_json::json;
        let login = |end: &[serde_json::Value]| {
            let mut steps = vec![
                json!({"args": ["--version"]}),
                json!({"raw": "1.6.2"}),
                json!({"exit": 0}),
                json!({"args": ["login", "--status"]}),
                json!({"exit": 1}),
                json!({"args": ["login"]}),
            ];
            steps.extend_from_slice(end);
            FakeAgent::new(&steps)
        };
        let start = |fake: &FakeAgent, wait: u64| {
            let (bin, cancel) = (fake.program(), CancelHandle::new());
            let wait = Some(Duration::from_millis(wait));
            let run = antigravity_login(ProviderId::Antigravity, bin, cancel.clone(), wait, false);
            (run, cancel)
        };
        let fake = login(&[json!({"exit": 0})]);
        let done = start(&fake, 30_000).0.await.unwrap();
        assert!(
            done.outcome.ok && !done.awaiting_user,
            "{}",
            done.outcome.message
        );
        let last = fake.starts().pop().unwrap();
        assert_eq!(last.args, ["login"]);
        assert!(last.api_keys.is_empty());

        let address = "https://accounts.google.com/o/oauth2/auth?x=1";
        let fake = login(&[
            json!({"raw": format!("Open {address}")}),
            json!({"wait_ms": 300}),
            json!({"exit": 1}),
        ]);
        let failed = start(&fake, 30_000).0.await.unwrap();
        assert!(!failed.outcome.ok);
        assert_eq!(failed.login_url.as_deref(), Some(address));

        // It is signed in. Only who wants another account signs in again.
        let signed_in = FakeAgent::new(&[
            json!({"args": ["--version"]}),
            json!({"raw": "1.6.2"}),
            json!({"exit": 0}),
            json!({"args": ["login", "--status"]}),
            json!({"exit": 0}),
            json!({"args": ["login"]}),
            json!({"exit": 0}),
        ]);
        for again in [false, true] {
            let (wait, cancel) = (Some(Duration::from_secs(30)), CancelHandle::new());
            let (provider, bin) = (ProviderId::Antigravity, signed_in.program());
            let done = antigravity_login(provider, bin, cancel, wait, again)
                .await
                .unwrap();
            assert!(done.outcome.ok);
            let last = signed_in.starts().pop().unwrap();
            assert_eq!(last.args == ["login"], again, "{:?}", last.args);
        }

        // The person takes a while in the browser, and then gives up.
        let fake = login(&[json!({"wait_ms": 60_000}), json!({"note": "still there"})]);
        let (run, cancel) = start(&fake, 50);
        let waiting = run.await.unwrap();
        assert!(waiting.outcome.ok && waiting.awaiting_user);
        cancel.cancel();
    }

    #[test]
    fn terminal_plan_per_platform() {
        let none = |_: &str| None;
        let tmpd = Path::new("/tmp");
        // Windows: validated `cmd /C start`, .cmd path kept; hostile characters refused.
        let w = plan_terminal_launch(
            Platform::Windows,
            true,
            &none,
            Path::new(r"C:\Users\A\AppData\Roaming\npm\gemini.cmd"),
            &[],
            "Google Gemini sign-in",
            tmpd,
        )
        .unwrap();
        assert_eq!(w.program, "cmd");
        assert_eq!(&w.args[..3], ["/C", "start", "Google Gemini sign-in"]);
        assert!(plan_terminal_launch(
            Platform::Windows,
            true,
            &none,
            Path::new(r"C:\a&b\gemini.cmd"),
            &[],
            "t",
            tmpd
        )
        .is_err());
        // macOS: a .command script, single-quoted command line, opened with `open`.
        let m = plan_terminal_launch(
            Platform::Macos,
            true,
            &none,
            Path::new("/Users/me/it's here/claude"),
            &["auth", "login"],
            "t",
            tmpd,
        )
        .unwrap();
        assert_eq!(m.program, "open");
        let (path, body) = m.script.unwrap();
        assert!(path.to_string_lossy().ends_with(".command"));
        assert!(body.contains("auth") && body.contains("login") && body.starts_with("#!/bin/bash"));
        // Linux: needs a display and a terminal.
        assert!(plan_terminal_launch(
            Platform::Linux,
            false,
            &none,
            Path::new("/x/gemini"),
            &[],
            "t",
            tmpd
        )
        .is_err());
        assert!(plan_terminal_launch(
            Platform::Linux,
            true,
            &none,
            Path::new("/x/gemini"),
            &[],
            "t",
            tmpd
        )
        .is_err());
        let which =
            |n: &str| (n == "gnome-terminal").then(|| PathBuf::from("/usr/bin/gnome-terminal"));
        let l = plan_terminal_launch(
            Platform::Linux,
            true,
            &which,
            Path::new("/x/gemini"),
            &[],
            "t",
            tmpd,
        )
        .unwrap();
        assert_eq!(l.program, "/usr/bin/gnome-terminal");
        assert_eq!(l.args[0], "--");
        assert!(l.args.last().unwrap().contains("'/x/gemini'"));
    }

    #[test]
    fn a_tool_outside_path_is_named_with_its_full_path() {
        let bin = Path::new("/nowhere/it's here/codex");
        let line = manual_command(ProviderId::OpenAiCodex, bin, &["login"]);
        assert!(
            line.contains("/nowhere/it") && line.contains("login"),
            "{line}"
        );
        let on_path = sdk_bin::real_env("PATH")
            .and_then(|p| sdk_bin::split_path_list(&p, Platform::current()).pop())
            .unwrap();
        let line = manual_command(ProviderId::OpenAiCodex, &on_path.join("codex"), &["login"]);
        assert_eq!(line, "codex login");
    }

    #[test]
    fn mirks_own_gemini_finds_its_node_in_a_terminal() {
        let node = sdk_bin::user_home_dir()
            .join(".mirk")
            .join("tools")
            .join("node");
        let bin = node.join("24.0.0").join("bin").join("gemini");
        let line = posix_command_line(&bin, &[]).unwrap();
        assert!(
            line.starts_with("PATH=") && line.contains(":\"$PATH\" "),
            "{line}"
        );
        let other = posix_command_line(Path::new("/usr/bin/gemini"), &[]).unwrap();
        assert!(!other.contains("PATH="), "{other}");
        // Mirk replaces its own copy; only the person's own npm installation is updated with npm.
        assert!(!came_with_npm(&node.join("24.0.0").join("gemini.cmd")));
        assert!(came_with_npm(Path::new("/npm/gemini.cmd")));
    }

    #[test]
    fn login_url_extraction_strips_terminal_codes() {
        let t = "\u{1b}[2J\u{1b}[HPlease visit the following URL:\n\nhttps://accounts.google.com/o/oauth2/v2/auth?x=1&y=2\n\n\u{1b}[1G\u{1b}[0JEnter the authorization code";
        assert_eq!(
            extract_login_url(t).as_deref(),
            Some("https://accounts.google.com/o/oauth2/v2/auth?x=1&y=2")
        );
        assert!(extract_login_url("nothing").is_none());
    }

    #[test]
    fn cancel_handle_is_shared() {
        let c = CancelHandle::new();
        let d = c.clone();
        assert!(!d.is_cancelled());
        c.cancel();
        assert!(d.is_cancelled());
    }

    #[test]
    fn action_detail_serialises_flat_with_next_step() {
        let d = SdkActionDetail::new(ProviderId::GoogleGemini, "install", true, "ok")
            .next(NextStep::Login);
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["action"], "install");
        assert_eq!(v["next_step"], "login");
        assert_eq!(v["provider_id"], "google_gemini");
    }

    #[cfg(unix)]
    mod fake_cli {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let p = dir.join(name);
            let text = format!("#!/bin/sh\n{body}\n");
            // Written by another program: a file that is open for writing in this one cannot be run
            // while some other test starts something ("Text file busy").
            let copy = r#"printf %s "$1" > "$0""#;
            let mut sh = std::process::Command::new("sh");
            sh.args(["-c", copy]).arg(&p).arg(text);
            assert!(sh.status().unwrap().success());
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        fn opts(npm: PathBuf, timeout: Duration) -> InstallOptions {
            InstallOptions {
                npm_bin: Some(npm),
                timeout,
                open_pages: false,
            }
        }

        #[tokio::test]
        async fn npm_error_line_survives_three_warn_lines() {
            let d = tmp("npm-eacces");
            let npm = script(
                &d,
                "npm",
                "echo 'npm warn deprecated a' >&2; echo 'npm warn deprecated b' >&2; echo 'npm notice c' >&2; echo 'npm error code EACCES' >&2; exit 243",
            );
            let r = install_provider_sdk_with(
                ProviderId::GoogleGemini,
                opts(npm, Duration::from_secs(20)),
            )
            .await
            .unwrap();
            assert!(!r.outcome.ok);
            assert!(
                r.outcome.message.contains("permission denied"),
                "{}",
                r.outcome.message
            );
            assert!(!r.outcome.message.contains("deprecated"));
        }

        #[tokio::test]
        async fn successful_install_points_to_login() {
            let d = tmp("npm-ok");
            let npm = script(
                &d,
                "npm",
                "echo \"$@\" > \"$(dirname \"$0\")/args.txt\"; exit 0",
            );
            let r = install_provider_sdk_with(
                ProviderId::OpenAiCodex,
                opts(npm, Duration::from_secs(20)),
            )
            .await
            .unwrap();
            assert!(r.outcome.ok, "{}", r.outcome.message);
            assert_eq!(r.next_step, NextStep::Login);
            let args = std::fs::read_to_string(d.join("args.txt")).unwrap();
            assert!(
                args.contains("install -g --no-fund --no-audit @openai/codex@latest"),
                "{args}"
            );
        }

        #[tokio::test]
        async fn hung_installer_hits_the_injected_timeout() {
            let d = tmp("npm-hang");
            let npm = script(&d, "npm", "sleep 30");
            let started = Instant::now();
            let r = install_provider_sdk_with(
                ProviderId::GoogleGemini,
                opts(npm, Duration::from_millis(400)),
            )
            .await
            .unwrap();
            assert!(!r.outcome.ok);
            assert!(
                r.outcome.message.contains("didn't finish"),
                "{}",
                r.outcome.message
            );
            assert!(started.elapsed() < Duration::from_secs(10));
        }

        #[tokio::test]
        async fn acp_login_completes_with_a_fake_gemini() {
            let d = tmp("acp-ok");
            let bin = script(
                &d,
                "gemini",
                r#"while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"oauth-personal"}]}}';;
    *'"authenticate"'*) echo '{"jsonrpc":"2.0","id":2,"result":{}}'; exit 0;;
  esac
done"#,
            );
            let r = gemini_acp_login(
                &bin,
                CancelHandle::new(),
                Duration::from_secs(10),
                Duration::from_secs(20),
            )
            .await;
            assert_eq!(r, AcpLogin::Authenticated);
        }

        #[tokio::test]
        async fn acp_login_without_a_browser_asks_for_the_terminal_fallback() {
            let d = tmp("acp-code");
            let bin = script(
                &d,
                "gemini",
                r#"while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"oauth-personal"}]}}';;
    *'"authenticate"'*) echo 'Please visit the following URL to authorize the application:' >&2; echo 'https://accounts.google.com/o/oauth2/v2/auth?x=1' >&2; echo 'Enter the authorization code: ' >&2; sleep 30;;
  esac
done"#,
            );
            let started = Instant::now();
            let r = gemini_acp_login(
                &bin,
                CancelHandle::new(),
                Duration::from_secs(10),
                Duration::from_secs(20),
            )
            .await;
            assert_eq!(
                r,
                AcpLogin::NeedsCode(Some(
                    "https://accounts.google.com/o/oauth2/v2/auth?x=1".to_string()
                ))
            );
            assert!(started.elapsed() < Duration::from_secs(9));
        }

        #[tokio::test]
        async fn acp_login_waits_in_the_background_and_old_cli_fails_over() {
            let d = tmp("acp-wait");
            let waiting = script(
                &d,
                "gemini-wait",
                r#"while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"oauth-personal"}]}}';;
    *'"authenticate"'*) sleep 30;;
  esac
done"#,
            );
            let cancel = CancelHandle::new();
            let r = gemini_acp_login(
                &waiting,
                cancel.clone(),
                Duration::from_millis(800),
                Duration::from_secs(20),
            )
            .await;
            assert_eq!(r, AcpLogin::Waiting);
            cancel.cancel();
            let old = script(&d, "gemini-old", "echo 'Unknown argument: acp' >&2; exit 1");
            let r2 = gemini_acp_login(
                &old,
                CancelHandle::new(),
                Duration::from_secs(10),
                Duration::from_secs(20),
            )
            .await;
            assert!(matches!(r2, AcpLogin::Failed(_)), "{r2:?}");
        }

        #[tokio::test]
        async fn login_poll_times_out_and_can_be_cancelled() {
            // Gemini with an empty home: never signs in.
            let st = LoginPollOptions {
                max_wait: Duration::from_millis(700),
                interval: Duration::from_millis(100),
            };
            let started = Instant::now();
            let out = login_status_poll(ProviderId::GoogleGemini, st, &CancelHandle::new()).await;
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(out.polls >= 1);
            // Whatever the machine state, cancelling returns immediately.
            let c = CancelHandle::new();
            c.cancel();
            let out2 = login_status_poll(
                ProviderId::GoogleGemini,
                LoginPollOptions {
                    max_wait: Duration::from_secs(60),
                    interval: Duration::from_secs(5),
                },
                &c,
            )
            .await;
            assert!(out2.cancelled || out2.authenticated);
        }
    }
}
