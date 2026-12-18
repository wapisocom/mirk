//! AI-Synced Integrated Workspace Terminal for Mirk Studio.
//!
//! Provides a persistent per-thread terminal session (PowerShell / CMD on Windows with
//! `CREATE_NO_WINDOW`, Bash / Sh on Unix) that streams live stdout/stderr over WebSocket,
//! mirrors AI `run_command` executions into the same terminal history, tracks directory changes
//! (`cd` / `Set-Location`) within allowed workspace roots, supports instant process-tree kill,
//! and synthesizes a compact terminal context capsule so AI turns automatically understand
//! recent commands, outputs, and non-zero exit codes without manual copy-paste.

use crate::paths;
use chrono::Utc;
use mirk_bridge::{redact_sensitive_text, MorseLiveProgress};
use mirk_core::protocol::ServerWsEvent;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{broadcast, Notify};

const MAX_TERMINAL_ENTRIES: usize = 24;
const MAX_ENTRY_OUTPUT_CHARS: usize = 12_288;
const USER_CMD_MAX_WALL_TIME: Duration = Duration::from_secs(600);
const MAX_TERMINAL_CMD_LEN: usize = 8_192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalShell {
    Powershell,
    Cmd,
    Bash,
    Sh,
}

impl TerminalShell {
    pub fn default_for_host() -> Self {
        if cfg!(target_os = "windows") {
            Self::Powershell
        } else if Path::new("/bin/bash").exists() {
            Self::Bash
        } else {
            Self::Sh
        }
    }

    pub fn available_for_host() -> Vec<&'static str> {
        if cfg!(target_os = "windows") {
            vec!["powershell", "cmd"]
        } else if Path::new("/bin/bash").exists() {
            vec!["bash", "sh"]
        } else {
            vec!["sh"]
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Powershell => "powershell",
            Self::Cmd => "cmd",
            Self::Bash => "bash",
            Self::Sh => "sh",
        }
    }

    pub fn parse_for_host(raw: Option<&str>, fallback: Self) -> Self {
        let Some(s) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return fallback;
        };
        let lower = s.to_ascii_lowercase();
        if cfg!(target_os = "windows") {
            match lower.as_str() {
                "cmd" | "cmd.exe" => Self::Cmd,
                "powershell" | "pwsh" | "ps" => Self::Powershell,
                _ => fallback,
            }
        } else {
            match lower.as_str() {
                "sh" => Self::Sh,
                "bash" if Path::new("/bin/bash").exists() => Self::Bash,
                _ => fallback,
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalHistoryEntry {
    pub cmd_id: String,
    pub source: String,
    pub shell: String,
    pub cwd: String,
    pub command: String,
    pub output: String,
    pub exit_code: Option<i32>,
    pub running: bool,
    pub started_at: String,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalSnapshot {
    pub cwd: String,
    pub workspace_root: String,
    pub shell: String,
    pub available_shells: Vec<&'static str>,
    pub running_cmd_id: Option<String>,
    pub entries: Vec<TerminalHistoryEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalExecStarted {
    pub status: &'static str,
    pub cmd_id: String,
    pub cwd: String,
    pub shell: String,
}

struct ActiveRunningProc {
    cmd_id: String,
    cancel: Arc<Notify>,
    pid: Option<u32>,
}

struct ThreadTerminalState {
    workspace_root: PathBuf,
    cwd: PathBuf,
    shell: TerminalShell,
    entries: VecDeque<TerminalHistoryEntry>,
    active: Option<ActiveRunningProc>,
}

impl ThreadTerminalState {
    fn new(workspace_root: PathBuf) -> Self {
        Self {
            cwd: workspace_root.clone(),
            workspace_root,
            shell: TerminalShell::default_for_host(),
            entries: VecDeque::with_capacity(MAX_TERMINAL_ENTRIES),
            active: None,
        }
    }

    fn sync_workspace_root(&mut self, root: &Path) {
        if self.workspace_root != root {
            self.workspace_root = root.to_path_buf();
            self.cwd = root.to_path_buf();
        } else if !self.cwd.is_dir() {
            self.cwd = root.to_path_buf();
        }
    }

    fn push_entry(&mut self, entry: TerminalHistoryEntry) {
        if self.entries.len() >= MAX_TERMINAL_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    fn append_output_chunk(&mut self, cmd_id: &str, chunk: &str) {
        if let Some(entry) = self.entries.iter_mut().rev().find(|e| e.cmd_id == cmd_id) {
            entry.output.push_str(chunk);
            if entry.output.len() > MAX_ENTRY_OUTPUT_CHARS {
                let keep_bytes = MAX_ENTRY_OUTPUT_CHARS - 64;
                let mut cut = entry.output.len().saturating_sub(keep_bytes);
                while cut < entry.output.len() && !entry.output.is_char_boundary(cut) {
                    cut += 1;
                }
                entry.output = format!("…[truncated earlier output]…\n{}", &entry.output[cut..]);
            }
        }
    }

    fn finish_entry(&mut self, cmd_id: &str, exit_code: i32, duration_ms: u64) {
        if let Some(entry) = self.entries.iter_mut().rev().find(|e| e.cmd_id == cmd_id) {
            entry.running = false;
            entry.exit_code = Some(exit_code);
            entry.duration_ms = Some(duration_ms);
        }
        if self.active.as_ref().is_some_and(|act| act.cmd_id == cmd_id) {
            self.active = None;
        }
    }

    fn to_snapshot(&self) -> TerminalSnapshot {
        TerminalSnapshot {
            cwd: self.cwd.display().to_string(),
            workspace_root: self.workspace_root.display().to_string(),
            shell: self.shell.as_str().to_string(),
            available_shells: TerminalShell::available_for_host(),
            running_cmd_id: self.active.as_ref().map(|a| a.cmd_id.clone()),
            entries: self.entries.iter().cloned().collect(),
        }
    }
}

fn apply_no_window(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

fn kill_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .output();
    }
}

/// Parses standalone directory-change commands (`cd`, `cd /d`, `chdir`, `Set-Location`, `sl`)
/// so the persistent per-thread terminal working directory updates cleanly across invocations.
fn parse_builtin_cd(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.contains(['&', '|', ';', '\n', '\r', '>', '<']) {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("cd")
        || trimmed.eq_ignore_ascii_case("chdir")
        || trimmed.eq_ignore_ascii_case("set-location")
        || trimmed.eq_ignore_ascii_case("sl")
    {
        return Some("");
    }
    for prefix in [
        "cd /d ",
        "cd /D ",
        "cd ",
        "chdir ",
        "Set-Location ",
        "set-location ",
        "sl ",
    ] {
        if trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let target = trimmed[prefix.len()..]
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            return Some(target);
        }
    }
    None
}

fn is_builtin_clear(raw: &str) -> bool {
    let t = raw.trim();
    t.eq_ignore_ascii_case("clear")
        || t.eq_ignore_ascii_case("cls")
        || t.eq_ignore_ascii_case("clear-host")
}

#[derive(Clone, Default)]
pub struct WorkspaceTerminalHub {
    inner: Arc<Mutex<HashMap<String, ThreadTerminalState>>>,
}

impl WorkspaceTerminalHub {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, ThreadTerminalState>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn snapshot(&self, thread_id: &str, workspace_root: &Path) -> TerminalSnapshot {
        let mut map = self.lock_map();
        let st = map
            .entry(thread_id.to_string())
            .or_insert_with(|| ThreadTerminalState::new(workspace_root.to_path_buf()));
        st.sync_workspace_root(workspace_root);
        st.to_snapshot()
    }

    pub fn set_shell(
        &self,
        thread_id: &str,
        workspace_root: &Path,
        shell_raw: Option<&str>,
    ) -> TerminalSnapshot {
        let mut map = self.lock_map();
        let st = map
            .entry(thread_id.to_string())
            .or_insert_with(|| ThreadTerminalState::new(workspace_root.to_path_buf()));
        st.sync_workspace_root(workspace_root);
        st.shell = TerminalShell::parse_for_host(shell_raw, st.shell);
        st.to_snapshot()
    }

    pub fn clear(
        &self,
        thread_id: &str,
        session_id: &str,
        workspace_root: &Path,
        events_tx: &broadcast::Sender<ServerWsEvent>,
    ) -> TerminalSnapshot {
        let snap = {
            let mut map = self.lock_map();
            let st = map
                .entry(thread_id.to_string())
                .or_insert_with(|| ThreadTerminalState::new(workspace_root.to_path_buf()));
            st.sync_workspace_root(workspace_root);
            st.entries.clear();
            st.to_snapshot()
        };
        let _ = events_tx.send(ServerWsEvent::TerminalEvent {
            session_id: session_id.to_string(),
            thread_id: thread_id.to_string(),
            cmd_id: String::new(),
            phase: "cleared".to_string(),
            source: "user".to_string(),
            shell: snap.shell.clone(),
            cwd: snap.cwd.clone(),
            command: None,
            chunk: None,
            exit_code: None,
            duration_ms: None,
        });
        snap
    }

    pub fn kill_active(&self, thread_id: &str) -> bool {
        let proc_opt = {
            let map = self.lock_map();
            map.get(thread_id)
                .and_then(|st| st.active.as_ref())
                .map(|a| (Arc::clone(&a.cancel), a.pid))
        };
        if let Some((notify, pid)) = proc_opt {
            kill_process_tree(pid);
            notify.notify_waiters();
            true
        } else {
            false
        }
    }

    pub fn remove_thread(&self, thread_id: &str) {
        self.kill_active(thread_id);
        self.lock_map().remove(thread_id);
    }

    /// Records live AI `run_command` events into the thread's shared terminal history and streams
    /// them to Mirk Studio so the user watches AI shell commands in real time.
    pub fn record_ai_progress(
        &self,
        thread_id: &str,
        session_id: &str,
        workspace_root: &Path,
        ev: &MorseLiveProgress,
        events_tx: &broadcast::Sender<ServerWsEvent>,
    ) {
        let MorseLiveProgress::TerminalCommand {
            cmd_id,
            phase,
            cwd,
            command,
            chunk,
            exit_code,
            duration_ms,
        } = ev
        else {
            return;
        };

        let shell_name = {
            let mut map = self.lock_map();
            let st = map
                .entry(thread_id.to_string())
                .or_insert_with(|| ThreadTerminalState::new(workspace_root.to_path_buf()));
            st.sync_workspace_root(workspace_root);
            let sh = st.shell.as_str().to_string();
            match phase.as_str() {
                "started" => {
                    st.push_entry(TerminalHistoryEntry {
                        cmd_id: cmd_id.clone(),
                        source: "ai".to_string(),
                        shell: sh.clone(),
                        cwd: cwd.clone(),
                        command: command.clone(),
                        output: String::new(),
                        exit_code: None,
                        running: true,
                        started_at: Utc::now().to_rfc3339(),
                        duration_ms: None,
                    });
                }
                "stdout" | "stderr" => {
                    if let Some(c) = chunk.as_deref() {
                        st.append_output_chunk(cmd_id, c);
                    }
                }
                "exited" => {
                    if let Some(c) = chunk.as_deref() {
                        st.append_output_chunk(cmd_id, c);
                    }
                    st.finish_entry(cmd_id, exit_code.unwrap_or(-1), duration_ms.unwrap_or(0));
                }
                _ => {}
            }
            sh
        };

        let _ = events_tx.send(ServerWsEvent::TerminalEvent {
            session_id: session_id.to_string(),
            thread_id: thread_id.to_string(),
            cmd_id: cmd_id.clone(),
            phase: phase.clone(),
            source: "ai".to_string(),
            shell: shell_name,
            cwd: cwd.clone(),
            command: Some(command.clone()),
            chunk: chunk.clone(),
            exit_code: *exit_code,
            duration_ms: *duration_ms,
        });
    }

    /// Synthesizes a compact, secret-redacted context capsule of recent terminal activity
    /// (current CWD, last commands, stdout/stderr, and exit codes — prioritizing any failed
    /// command) so AI turns automatically grasp terminal state without manual copy-paste.
    pub fn build_ai_context_capsule(
        &self,
        thread_id: &str,
        workspace_root: &Path,
    ) -> Option<String> {
        let map = self.lock_map();
        let st = map.get(thread_id)?;
        if st.entries.is_empty() && st.cwd == workspace_root {
            return None;
        }

        let mut out = format!(
            "[MIRK INTEGRATED WORKSPACE TERMINAL SNAPSHOT]\nActive shell: {} | Current terminal directory: `{}`\n",
            st.shell.as_str(),
            st.cwd.display()
        );

        let recent: Vec<&TerminalHistoryEntry> = st.entries.iter().rev().take(5).collect();
        for entry in recent.into_iter().rev() {
            let status_tag = match (entry.running, entry.exit_code) {
                (true, _) => "RUNNING".to_string(),
                (false, Some(0)) => "exit 0 (OK)".to_string(),
                (false, Some(code)) => format!("exit {code} (FAILED)"),
                (false, None) => "completed".to_string(),
            };
            out.push_str(&format!(
                "\n- [{}] `{}` (in `{}`) -> {}\n",
                entry.source, entry.command, entry.cwd, status_tag
            ));
            let trimmed_out = entry.output.trim();
            if !trimmed_out.is_empty() {
                let cap = if entry.exit_code.is_some_and(|c| c != 0) {
                    1_500
                } else {
                    550
                };
                let snippet = if trimmed_out.chars().count() > cap {
                    let tail: String = trimmed_out
                        .chars()
                        .rev()
                        .take(cap)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    format!("…{tail}")
                } else {
                    trimmed_out.to_string()
                };
                out.push_str("  Output:\n  ```\n  ");
                out.push_str(&redact_sensitive_text(&snippet).replace('\n', "\n  "));
                out.push_str("\n  ```\n");
            }
        }
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_user_command(
        &self,
        thread_id: String,
        session_id: String,
        workspace_root: PathBuf,
        allowed_roots: Arc<Vec<PathBuf>>,
        raw_command: String,
        shell_override: Option<String>,
        events_tx: broadcast::Sender<ServerWsEvent>,
    ) -> Result<TerminalExecStarted, String> {
        let trimmed = raw_command.trim().to_string();
        if trimmed.is_empty() {
            return Err("Command must not be empty.".to_string());
        }
        if trimmed.len() > MAX_TERMINAL_CMD_LEN {
            return Err(format!(
                "Command exceeds maximum length ({MAX_TERMINAL_CMD_LEN} bytes)."
            ));
        }

        if is_builtin_clear(&trimmed) {
            let snap = self.clear(&thread_id, &session_id, &workspace_root, &events_tx);
            return Ok(TerminalExecStarted {
                status: "cleared",
                cmd_id: String::new(),
                cwd: snap.cwd,
                shell: snap.shell,
            });
        }

        let cmd_id = format!("term-{}", uuid::Uuid::new_v4());
        let safe_cmd_display = redact_sensitive_text(&trimmed);

        // Built-in persistent `cd` / `Set-Location` handler validated against `allowed_roots`.
        if let Some(cd_target) = parse_builtin_cd(&trimmed) {
            let (shell_str, final_cwd, code, msg) = {
                let mut map = self.lock_map();
                let st = map
                    .entry(thread_id.clone())
                    .or_insert_with(|| ThreadTerminalState::new(workspace_root.clone()));
                st.sync_workspace_root(&workspace_root);
                if st.active.is_some() {
                    return Err(
                        "Another command is currently running in this terminal. Stop it first."
                            .to_string(),
                    );
                }
                st.shell = TerminalShell::parse_for_host(shell_override.as_deref(), st.shell);
                let candidate = if cd_target.is_empty() || cd_target == "~" {
                    workspace_root.clone()
                } else {
                    let p = Path::new(cd_target);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        st.cwd.join(p)
                    }
                };
                let resolved = paths::canonical(&candidate)
                    .map_err(|_| format!("Directory not found: `{cd_target}`"))
                    .and_then(|canon| {
                        let s = canon.to_string_lossy();
                        let input = paths::stored_dir_input(&s);
                        paths::validate_user_dir(&input, &allowed_roots)
                    });
                let sh = st.shell.as_str().to_string();
                match resolved {
                    Ok(valid_dir) => {
                        st.cwd = valid_dir.clone();
                        let cwd_s = valid_dir.display().to_string();
                        st.push_entry(TerminalHistoryEntry {
                            cmd_id: cmd_id.clone(),
                            source: "user".to_string(),
                            shell: sh.clone(),
                            cwd: cwd_s.clone(),
                            command: safe_cmd_display.clone(),
                            output: format!("Changed directory to {cwd_s}\n"),
                            exit_code: Some(0),
                            running: false,
                            started_at: Utc::now().to_rfc3339(),
                            duration_ms: Some(1),
                        });
                        (
                            sh,
                            cwd_s.clone(),
                            0,
                            format!("Changed directory to {cwd_s}\n"),
                        )
                    }
                    Err(why) => {
                        let cwd_s = st.cwd.display().to_string();
                        let err_out = format!("cd: {why}\n");
                        st.push_entry(TerminalHistoryEntry {
                            cmd_id: cmd_id.clone(),
                            source: "user".to_string(),
                            shell: sh.clone(),
                            cwd: cwd_s.clone(),
                            command: safe_cmd_display.clone(),
                            output: err_out.clone(),
                            exit_code: Some(1),
                            running: false,
                            started_at: Utc::now().to_rfc3339(),
                            duration_ms: Some(1),
                        });
                        (sh, cwd_s, 1, err_out)
                    }
                }
            };

            let _ = events_tx.send(ServerWsEvent::TerminalEvent {
                session_id: session_id.clone(),
                thread_id: thread_id.clone(),
                cmd_id: cmd_id.clone(),
                phase: "started".to_string(),
                source: "user".to_string(),
                shell: shell_str.clone(),
                cwd: final_cwd.clone(),
                command: Some(safe_cmd_display.clone()),
                chunk: None,
                exit_code: None,
                duration_ms: None,
            });
            let _ = events_tx.send(ServerWsEvent::TerminalEvent {
                session_id,
                thread_id,
                cmd_id: cmd_id.clone(),
                phase: "exited".to_string(),
                source: "user".to_string(),
                shell: shell_str.clone(),
                cwd: final_cwd.clone(),
                command: Some(safe_cmd_display),
                chunk: Some(msg),
                exit_code: Some(code),
                duration_ms: Some(1),
            });
            return Ok(TerminalExecStarted {
                status: "completed",
                cmd_id,
                cwd: final_cwd,
                shell: shell_str,
            });
        }

        let cancel_notify = Arc::new(Notify::new());
        let (exec_cwd, chosen_shell) = {
            let mut map = self.lock_map();
            let st = map
                .entry(thread_id.clone())
                .or_insert_with(|| ThreadTerminalState::new(workspace_root.clone()));
            st.sync_workspace_root(&workspace_root);
            if st.active.is_some() {
                return Err(
                    "Another command is currently running in this terminal. Stop it first."
                        .to_string(),
                );
            }
            st.shell = TerminalShell::parse_for_host(shell_override.as_deref(), st.shell);
            (st.cwd.clone(), st.shell)
        };

        let mut cmd = match chosen_shell {
            TerminalShell::Powershell => {
                let mut c = Command::new("powershell");
                c.args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    &trimmed,
                ]);
                c
            }
            TerminalShell::Cmd => {
                let mut c = Command::new("cmd");
                c.args(["/C", &trimmed]);
                c
            }
            TerminalShell::Bash => {
                let mut c = Command::new("bash");
                c.args(["-c", &trimmed]);
                c
            }
            TerminalShell::Sh => {
                let mut c = Command::new("sh");
                c.args(["-c", &trimmed]);
                c
            }
        };
        cmd.current_dir(&exec_cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_no_window(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(_) if chosen_shell == TerminalShell::Powershell && cfg!(target_os = "windows") => {
                let mut fb = Command::new("cmd");
                fb.args(["/C", &trimmed])
                    .current_dir(&exec_cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                apply_no_window(&mut fb);
                fb.spawn()
                    .map_err(|e| format!("Failed to launch terminal shell: {e}"))?
            }
            Err(e) => return Err(format!("Failed to launch `{}`: {e}", chosen_shell.as_str())),
        };

        let pid = child.id();
        let cwd_str = exec_cwd.display().to_string();
        let shell_str = chosen_shell.as_str().to_string();

        {
            let mut map = self.lock_map();
            if let Some(st) = map.get_mut(&thread_id) {
                st.active = Some(ActiveRunningProc {
                    cmd_id: cmd_id.clone(),
                    cancel: Arc::clone(&cancel_notify),
                    pid,
                });
                st.push_entry(TerminalHistoryEntry {
                    cmd_id: cmd_id.clone(),
                    source: "user".to_string(),
                    shell: shell_str.clone(),
                    cwd: cwd_str.clone(),
                    command: safe_cmd_display.clone(),
                    output: String::new(),
                    exit_code: None,
                    running: true,
                    started_at: Utc::now().to_rfc3339(),
                    duration_ms: None,
                });
            }
        }

        let _ = events_tx.send(ServerWsEvent::TerminalEvent {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            cmd_id: cmd_id.clone(),
            phase: "started".to_string(),
            source: "user".to_string(),
            shell: shell_str.clone(),
            cwd: cwd_str.clone(),
            command: Some(safe_cmd_display.clone()),
            chunk: None,
            exit_code: None,
            duration_ms: None,
        });

        let hub_clone = self.clone();
        let tid_bg = thread_id.clone();
        let sid_bg = session_id;
        let cid_bg = cmd_id.clone();
        let sh_bg = shell_str.clone();
        let cwd_bg = cwd_str.clone();
        let cmd_bg = safe_cmd_display;

        tokio::spawn(async move {
            let started_at = Instant::now();
            let mut stdout_pipe = child.stdout.take();
            let mut stderr_pipe = child.stderr.take();

            let hub_out = hub_clone.clone();
            let tx_out = events_tx.clone();
            let tid_out = tid_bg.clone();
            let sid_out = sid_bg.clone();
            let cid_out = cid_bg.clone();
            let sh_out = sh_bg.clone();
            let cwd_out = cwd_bg.clone();
            let cmd_out = cmd_bg.clone();

            let out_task = tokio::spawn(async move {
                if let Some(ref mut s) = stdout_pipe {
                    let mut buf = [0u8; 2048];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let piece =
                                    redact_sensitive_text(&String::from_utf8_lossy(&buf[..n]));
                                {
                                    let mut map = hub_out.lock_map();
                                    if let Some(st) = map.get_mut(&tid_out) {
                                        st.append_output_chunk(&cid_out, &piece);
                                    }
                                }
                                let _ = tx_out.send(ServerWsEvent::TerminalEvent {
                                    session_id: sid_out.clone(),
                                    thread_id: tid_out.clone(),
                                    cmd_id: cid_out.clone(),
                                    phase: "stdout".to_string(),
                                    source: "user".to_string(),
                                    shell: sh_out.clone(),
                                    cwd: cwd_out.clone(),
                                    command: Some(cmd_out.clone()),
                                    chunk: Some(piece),
                                    exit_code: None,
                                    duration_ms: None,
                                });
                            }
                        }
                    }
                }
            });

            let hub_err = hub_clone.clone();
            let tx_err = events_tx.clone();
            let tid_err = tid_bg.clone();
            let sid_err = sid_bg.clone();
            let cid_err = cid_bg.clone();
            let sh_err = sh_bg.clone();
            let cwd_err = cwd_bg.clone();
            let cmd_err = cmd_bg.clone();

            let err_task = tokio::spawn(async move {
                if let Some(ref mut s) = stderr_pipe {
                    let mut buf = [0u8; 2048];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let piece =
                                    redact_sensitive_text(&String::from_utf8_lossy(&buf[..n]));
                                {
                                    let mut map = hub_err.lock_map();
                                    if let Some(st) = map.get_mut(&tid_err) {
                                        st.append_output_chunk(&cid_err, &piece);
                                    }
                                }
                                let _ = tx_err.send(ServerWsEvent::TerminalEvent {
                                    session_id: sid_err.clone(),
                                    thread_id: tid_err.clone(),
                                    cmd_id: cid_err.clone(),
                                    phase: "stderr".to_string(),
                                    source: "user".to_string(),
                                    shell: sh_err.clone(),
                                    cwd: cwd_err.clone(),
                                    command: Some(cmd_err.clone()),
                                    chunk: Some(piece),
                                    exit_code: None,
                                    duration_ms: None,
                                });
                            }
                        }
                    }
                }
            });

            let mut trailing_note: Option<String> = None;
            let exit_code = tokio::select! {
                res = tokio::time::timeout(USER_CMD_MAX_WALL_TIME, child.wait()) => {
                    match res {
                        Ok(Ok(status)) => status.code().unwrap_or(-1),
                        Ok(Err(e)) => {
                            trailing_note = Some(format!("\n[Process error: {e}]\n"));
                            -1
                        }
                        Err(_) => {
                            kill_process_tree(pid);
                            let _ = child.kill().await;
                            trailing_note = Some("\n[Command timed out after 10m — terminated]\n".to_string());
                            -1
                        }
                    }
                }
                _ = cancel_notify.notified() => {
                    kill_process_tree(pid);
                    let _ = child.kill().await;
                    trailing_note = Some("\n[Process terminated by user]\n".to_string());
                    130
                }
            };

            let _ = tokio::time::timeout(Duration::from_millis(250), out_task).await;
            let _ = tokio::time::timeout(Duration::from_millis(250), err_task).await;
            let dur_ms = started_at.elapsed().as_millis() as u64;

            {
                let mut map = hub_clone.lock_map();
                if let Some(st) = map.get_mut(&tid_bg) {
                    if let Some(ref note) = trailing_note {
                        st.append_output_chunk(&cid_bg, note);
                    }
                    st.finish_entry(&cid_bg, exit_code, dur_ms);
                }
            }

            let _ = events_tx.send(ServerWsEvent::TerminalEvent {
                session_id: sid_bg,
                thread_id: tid_bg,
                cmd_id: cid_bg,
                phase: "exited".to_string(),
                source: "user".to_string(),
                shell: sh_bg,
                cwd: cwd_bg,
                command: Some(cmd_bg),
                chunk: trailing_note,
                exit_code: Some(exit_code),
                duration_ms: Some(dur_ms),
            });
        });

        Ok(TerminalExecStarted {
            status: "started",
            cmd_id,
            cwd: cwd_str,
            shell: shell_str,
        })
    }
}
