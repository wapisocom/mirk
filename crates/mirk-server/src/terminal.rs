//! AI-Synced Integrated Workspace Terminal for Mirk Studio.
//!
//! Provides a persistent per-thread terminal session (PowerShell / CMD on Windows with
//! `CREATE_NO_WINDOW`, Bash / Sh on Unix) that streams live stdout/stderr over WebSocket,
//! mirrors AI `run_command` executions into the same terminal history, tracks directory changes
//! (`cd` / `Set-Location`) within allowed workspace roots, supports instant process-tree kill,
//! and synthesizes a compact terminal context capsule so AI turns automatically understand
//! recent commands, outputs, and non-zero exit codes without manual copy-paste.

use crate::paths;
use chrono::{DateTime, Utc};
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
/// Live output goes to Studio at most this often per command; the pieces in between are joined.
/// A program that prints thousands of lines a second otherwise floods the event channel: the
/// page falls behind and events such as the finished chat reply are dropped.
const STREAM_FLUSH_EVERY: Duration = Duration::from_millis(120);

/// Keeps the last `max` bytes of `text` (on a char boundary), marking that earlier output was cut.
fn keep_tail(text: &mut String, max: usize, marker: &str) {
    if text.len() <= max {
        return;
    }
    let keep_bytes = max.saturating_sub(64);
    let mut cut = text.len().saturating_sub(keep_bytes);
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    *text = format!("{marker}{}", &text[cut..]);
}

/// Output of one running command that has not been sent to Studio yet.
#[derive(Default)]
struct PendingStream {
    text: String,
    last_sent: Option<Instant>,
    flush_scheduled: bool,
}

enum Queued {
    Send(String),
    Wait { schedule_flush: bool },
}

/// Who a live output stream belongs to, for building its events.
#[derive(Clone)]
struct StreamMeta {
    session_id: String,
    thread_id: String,
    cmd_id: String,
    source: &'static str,
    shell: String,
    cwd: String,
    command: String,
}

impl StreamMeta {
    fn event(
        &self,
        phase: &str,
        chunk: Option<String>,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
    ) -> ServerWsEvent {
        ServerWsEvent::TerminalEvent {
            session_id: self.session_id.clone(),
            thread_id: self.thread_id.clone(),
            cmd_id: self.cmd_id.clone(),
            phase: phase.to_string(),
            source: self.source.to_string(),
            shell: self.shell.clone(),
            cwd: self.cwd.clone(),
            command: Some(self.command.clone()),
            chunk,
            exit_code,
            duration_ms,
        }
    }

    /// A piece of the output. The command can be a whole script, and this is said eight times a second. So
    /// it comes along only when nobody can look it up any more: after Clear, or when many others ran since.
    fn output(&self, text: String, is_listed: bool) -> ServerWsEvent {
        let mut event = self.event("stdout", Some(text), None, None);
        if let ServerWsEvent::TerminalEvent { command, .. } = &mut event {
            command.take_if(|_| is_listed);
        }
        event
    }
}

/// Joins what was still waiting to be sent with the last piece of a command's output.
fn join_tail(pending: Option<String>, last: Option<String>) -> Option<String> {
    match (pending, last) {
        (Some(mut p), Some(l)) => {
            p.push_str(&l);
            Some(p)
        }
        (p, l) => p.or(l),
    }
}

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

/// What a session that goes on has seen of the terminal.
#[derive(Debug, Clone, Copy)]
pub struct Since {
    /// It was last shown the terminal then.
    pub shown: DateTime<Utc>,
    /// It ended its last work then.
    pub done: DateTime<Utc>,
}

/// When the last message that came with the terminal was written.
pub(crate) fn last_of(
    role: &str,
    messages: &[mirk_store::ChatMessageRecord],
) -> Option<DateTime<Utc>> {
    let last = messages.iter().rev().find(|m| {
        // What was typed in another program came without it. One that was read during an answer may
        // have been on its way when the last command ended.
        let reason = m.selection_reason.as_deref().unwrap_or_default();
        let is_other =
            reason.starts_with(crate::IMPORTED_FROM) || reason == mirk_store::READ_DURING_ANSWER;
        m.role == role && !is_other
    })?;
    crate::utc_time(&last.created_at)
}

impl Since {
    pub(crate) fn last_message(messages: &[mirk_store::ChatMessageRecord]) -> Option<Self> {
        Some(Self {
            shown: last_of("user", messages)?,
            done: last_of("assistant", messages)?,
        })
    }

    fn is_news(&self, entry: &TerminalHistoryEntry) -> bool {
        let seen = if entry.source == "user" {
            self.shown
        } else {
            self.done
        };
        // A command that has ended since then has a result to tell.
        let took = chrono::Duration::milliseconds(entry.duration_ms.unwrap_or(0) as i64);
        entry.running || crate::utc_time(&entry.started_at).is_none_or(|at| at + took > seen)
    }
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
    /// Live output per command id that is waiting for its next send.
    outbox: HashMap<String, PendingStream>,
}

impl ThreadTerminalState {
    fn new(workspace_root: PathBuf) -> Self {
        Self {
            cwd: workspace_root.clone(),
            workspace_root,
            shell: TerminalShell::default_for_host(),
            entries: VecDeque::with_capacity(MAX_TERMINAL_ENTRIES),
            active: None,
            outbox: HashMap::new(),
        }
    }

    /// Adds live output for `cmd_id`: returns it to send now when the last send was long enough
    /// ago, otherwise keeps it for the next one.
    fn queue_stream(&mut self, cmd_id: &str, piece: &str) -> Queued {
        let p = self.outbox.entry(cmd_id.to_string()).or_default();
        p.text.push_str(piece);
        keep_tail(
            &mut p.text,
            MAX_ENTRY_OUTPUT_CHARS,
            "\n…[output skipped while it streamed too fast]…\n",
        );
        let due = p
            .last_sent
            .is_none_or(|t| t.elapsed() >= STREAM_FLUSH_EVERY);
        if due {
            p.last_sent = Some(Instant::now());
            Queued::Send(std::mem::take(&mut p.text))
        } else if p.flush_scheduled {
            Queued::Wait {
                schedule_flush: false,
            }
        } else {
            p.flush_scheduled = true;
            Queued::Wait {
                schedule_flush: true,
            }
        }
    }

    /// Output still waiting for `cmd_id`, for a scheduled send.
    fn take_stream(&mut self, cmd_id: &str) -> Option<String> {
        let p = self.outbox.get_mut(cmd_id)?;
        p.flush_scheduled = false;
        if p.text.is_empty() {
            return None;
        }
        p.last_sent = Some(Instant::now());
        Some(std::mem::take(&mut p.text))
    }

    /// Ends the live stream of `cmd_id`, returning what was not sent yet.
    fn end_stream(&mut self, cmd_id: &str) -> Option<String> {
        self.outbox
            .remove(cmd_id)
            .map(|p| p.text)
            .filter(|t| !t.is_empty())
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

    fn lists(&self, cmd_id: &str) -> bool {
        self.entries.iter().any(|e| e.cmd_id == cmd_id)
    }

    fn append_output_chunk(&mut self, cmd_id: &str, chunk: &str) {
        if let Some(entry) = self.entries.iter_mut().rev().find(|e| e.cmd_id == cmd_id) {
            entry.output.push_str(chunk);
            keep_tail(
                &mut entry.output,
                MAX_ENTRY_OUTPUT_CHARS,
                "…[truncated earlier output]…\n",
            );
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
    mirk_bridge::sdk_bin::kill_process_tree(pid);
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
        // `get`: the cut may fall inside a letter such as `ğ`.
        if trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            let target = trimmed[prefix.len()..]
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            return Some(target);
        }
    }
    None
}

/// `cmd /C <command>` with UTF-8 output. The command line is passed as typed: the usual argument
/// quoting would turn `"` into `\"`, which `cmd` does not understand.
fn cmd_shell(command: &str) -> Command {
    let mut c = Command::new("cmd");
    let command = mirk_bridge::shell_text::cmd_utf8(command);
    #[cfg(windows)]
    c.raw_arg(format!("/S /C \"{command}\""));
    #[cfg(not(windows))]
    c.args(["/C", &command]);
    c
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
            // First, or the end of the command looks like one of its own.
            notify.notify_waiters();
            kill_process_tree(pid);
            true
        } else {
            false
        }
    }

    pub fn remove_thread(&self, thread_id: &str) {
        self.kill_active(thread_id);
        self.lock_map().remove(thread_id);
    }

    /// Records a piece of a running command's output and streams it to Studio, joining pieces
    /// that arrive within [`STREAM_FLUSH_EVERY`] so a chatty program cannot flood the channel.
    fn stream_output(
        &self,
        meta: &StreamMeta,
        piece: &str,
        events_tx: &broadcast::Sender<ServerWsEvent>,
    ) {
        let (queued, is_listed) = {
            let mut map = self.lock_map();
            let Some(st) = map.get_mut(&meta.thread_id) else {
                return;
            };
            st.append_output_chunk(&meta.cmd_id, piece);
            let queued = st.queue_stream(&meta.cmd_id, piece);
            (queued, st.lists(&meta.cmd_id))
        };
        match queued {
            Queued::Send(text) => {
                let _ = events_tx.send(meta.output(text, is_listed));
            }
            Queued::Wait {
                schedule_flush: true,
            } => {
                // a program that goes quiet must still show its last lines
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    let hub = self.clone();
                    let meta = meta.clone();
                    let tx = events_tx.clone();
                    rt.spawn(async move {
                        tokio::time::sleep(STREAM_FLUSH_EVERY).await;
                        let last = hub.lock_map().get_mut(&meta.thread_id).and_then(|st| {
                            let text = st.take_stream(&meta.cmd_id)?;
                            Some((text, st.lists(&meta.cmd_id)))
                        });
                        if let Some((text, is_listed)) = last {
                            let _ = tx.send(meta.output(text, is_listed));
                        }
                    });
                }
            }
            Queued::Wait { .. } => {}
        }
    }

    /// Ends a command's live stream, returning output that was not sent yet.
    fn end_stream(&self, thread_id: &str, cmd_id: &str) -> Option<String> {
        self.lock_map()
            .get_mut(thread_id)
            .and_then(|st| st.end_stream(cmd_id))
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

        let (shell_name, unsent) = {
            let mut map = self.lock_map();
            let st = map
                .entry(thread_id.to_string())
                .or_insert_with(|| ThreadTerminalState::new(workspace_root.to_path_buf()));
            st.sync_workspace_root(workspace_root);
            let sh = st.shell.as_str().to_string();
            let mut unsent = None;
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
                "exited" => {
                    if let Some(c) = chunk.as_deref() {
                        st.append_output_chunk(cmd_id, c);
                    }
                    st.finish_entry(cmd_id, exit_code.unwrap_or(-1), duration_ms.unwrap_or(0));
                    unsent = st.end_stream(cmd_id);
                }
                _ => {}
            }
            (sh, unsent)
        };

        let meta = StreamMeta {
            session_id: session_id.to_string(),
            thread_id: thread_id.to_string(),
            cmd_id: cmd_id.clone(),
            source: "ai",
            shell: shell_name,
            cwd: cwd.clone(),
            command: command.clone(),
        };
        match phase.as_str() {
            "stdout" | "stderr" => {
                if let Some(c) = chunk.as_deref() {
                    self.stream_output(&meta, c, events_tx);
                }
            }
            "exited" => {
                let tail = join_tail(unsent, chunk.clone());
                let _ = events_tx.send(meta.event("exited", tail, *exit_code, *duration_ms));
            }
            other => {
                let _ = events_tx.send(meta.event(other, chunk.clone(), *exit_code, *duration_ms));
            }
        }
    }

    /// The commands of a turn end with it. After a Stop nobody else tells that they are over.
    pub(crate) fn end_ai_commands(
        &self,
        thread_id: &str,
        session_id: &str,
        events_tx: &broadcast::Sender<ServerWsEvent>,
    ) {
        const NOTE: &str = "\n[Ended together with the answer]\n";
        let mut ended = Vec::new();
        if let Some(st) = self.lock_map().get_mut(thread_id) {
            let running = st.entries.iter().filter(|e| e.running && e.source == "ai");
            for entry in running.cloned().collect::<Vec<_>>() {
                let began = crate::utc_time(&entry.started_at);
                let took = began.map_or(0, |at| (Utc::now() - at).num_milliseconds().max(0));
                let tail = join_tail(st.end_stream(&entry.cmd_id), Some(NOTE.to_string()));
                st.append_output_chunk(&entry.cmd_id, NOTE);
                st.finish_entry(&entry.cmd_id, 130, took as u64);
                let meta = StreamMeta {
                    session_id: session_id.to_string(),
                    thread_id: thread_id.to_string(),
                    cmd_id: entry.cmd_id,
                    source: "ai",
                    shell: entry.shell,
                    cwd: entry.cwd,
                    command: entry.command,
                };
                ended.push(meta.event("exited", tail, Some(130), Some(took as u64)));
            }
        }
        for event in ended {
            let _ = events_tx.send(event);
        }
    }

    /// Synthesizes a compact, secret-redacted context capsule of recent terminal activity
    /// (current CWD, last commands, stdout/stderr, and exit codes — prioritizing any failed
    /// command) so AI turns automatically grasp terminal state without manual copy-paste.
    pub fn build_ai_context_capsule(
        &self,
        thread_id: &str,
        workspace_root: &Path,
        since: Option<&Since>,
    ) -> Option<String> {
        let map = self.lock_map();
        let st = map.get(thread_id)?;
        let is_news = |entry: &&TerminalHistoryEntry| since.is_none_or(|s| s.is_news(entry));
        let recent: Vec<_> = st.entries.iter().rev().filter(is_news).take(5).collect();
        (!recent.is_empty() || st.cwd != workspace_root).then(|| Self::told(st, recent))
    }

    /// The same for an agent that works: only what the person did there. It knows its own commands.
    pub(crate) fn news_of_the_person(
        &self,
        thread_id: &str,
        shown: DateTime<Utc>,
    ) -> Option<String> {
        let map = self.lock_map();
        let st = map.get(thread_id)?;
        let since = Since { shown, done: shown };
        let is_news =
            |entry: &&TerminalHistoryEntry| entry.source == "user" && since.is_news(entry);
        let recent: Vec<_> = st.entries.iter().rev().filter(is_news).take(5).collect();
        (!recent.is_empty()).then(|| Self::told(st, recent))
    }

    /// `recent`: the newest first.
    fn told(st: &ThreadTerminalState, recent: Vec<&TerminalHistoryEntry>) -> String {
        let mut out = format!(
            "[MIRK INTEGRATED WORKSPACE TERMINAL SNAPSHOT]\nActive shell: {} | Current terminal directory: `{}`\n",
            st.shell.as_str(),
            st.cwd.display()
        );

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
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_user_command(
        &self,
        thread_id: String,
        session_id: String,
        workspace_root: PathBuf,
        places: paths::Places,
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

        // Built-in persistent `cd` / `Set-Location` handler that stays within `places`.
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
                        places.check(&input)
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
                    &mirk_bridge::shell_text::powershell_utf8(&trimmed),
                ]);
                c
            }
            TerminalShell::Cmd => cmd_shell(&trimmed),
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
                let mut fb = cmd_shell(&trimmed);
                fb.current_dir(&exec_cwd)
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
        let meta = StreamMeta {
            session_id,
            thread_id: thread_id.clone(),
            cmd_id: cmd_id.clone(),
            source: "user",
            shell: shell_str.clone(),
            cwd: cwd_str.clone(),
            command: safe_cmd_display,
        };

        tokio::spawn(async move {
            let started_at = Instant::now();
            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();

            let pump = |pipe: Option<Box<dyn tokio::io::AsyncRead + Send + Unpin>>| {
                let hub = hub_clone.clone();
                let meta = meta.clone();
                let tx = events_tx.clone();
                tokio::spawn(async move {
                    let Some(mut s) = pipe else { return };
                    let mut buf = [0u8; 2048];
                    let mut text = mirk_bridge::shell_text::Utf8Chunks::default();
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => {
                                let rest = text.finish();
                                if !rest.is_empty() {
                                    hub.stream_output(&meta, &rest, &tx);
                                }
                                break;
                            }
                            Ok(n) => {
                                let piece = redact_sensitive_text(&text.push(&buf[..n]));
                                hub.stream_output(&meta, &piece, &tx);
                            }
                        }
                    }
                })
            };
            let out_task = pump(stdout_pipe.map(|p| Box::new(p) as Box<_>));
            let err_task = pump(stderr_pipe.map(|p| Box::new(p) as Box<_>));

            let mut trailing_note: Option<String> = None;
            let exit_code = tokio::select! {
                biased;
                _ = cancel_notify.notified() => {
                    kill_process_tree(pid);
                    let _ = child.kill().await;
                    trailing_note = Some("\n[Process terminated by user]\n".to_string());
                    130
                }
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
            };

            let _ = tokio::time::timeout(Duration::from_millis(250), out_task).await;
            let _ = tokio::time::timeout(Duration::from_millis(250), err_task).await;
            let dur_ms = started_at.elapsed().as_millis() as u64;

            {
                let mut map = hub_clone.lock_map();
                if let Some(st) = map.get_mut(&meta.thread_id) {
                    if let Some(ref note) = trailing_note {
                        st.append_output_chunk(&meta.cmd_id, note);
                    }
                    st.finish_entry(&meta.cmd_id, exit_code, dur_ms);
                }
            }
            let unsent = hub_clone.end_stream(&meta.thread_id, &meta.cmd_id);
            let tail = join_tail(unsent, trailing_note);
            let _ = events_tx.send(meta.event("exited", tail, Some(exit_code), Some(dur_ms)));
        });

        Ok(TerminalExecStarted {
            status: "started",
            cmd_id,
            cwd: cwd_str,
            shell: shell_str,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_that_goes_on_gets_only_the_news_of_the_terminal() {
        let at = |minute: u32| format!("2026-01-01T10:{minute:02}:00Z");
        let time = |minute| crate::utc_time(&at(minute)).unwrap();
        let since = Since {
            shown: time(10),
            done: time(20),
        };
        let news = |source: &str, minute, running, seconds: Option<u64>| {
            since.is_news(&TerminalHistoryEntry {
                cmd_id: "c".into(),
                source: source.into(),
                shell: "bash".into(),
                cwd: "/".into(),
                command: "npm test".into(),
                output: String::new(),
                exit_code: None,
                running,
                started_at: at(minute),
                duration_ms: seconds.map(|s| s * 1000),
            })
        };
        // The person ran something while the agent worked; the agent's own commands it knows.
        assert!(news("user", 15, false, None));
        assert!(!news("ai", 15, false, None));
        assert!(!news("user", 9, false, Some(30)));
        assert!(news("user", 9, true, None));
        assert!(news("ai", 21, false, None));
        // It ran when the session was last shown the terminal, and has ended since.
        assert!(news("user", 9, false, Some(90)));
    }

    #[test]
    fn commands_with_turkish_letters_do_not_break_the_cd_check() {
        for raw in ["echo ğ", "ş", "cd", "ağaç", "git ışık"] {
            let _ = parse_builtin_cd(raw);
        }
        assert_eq!(parse_builtin_cd("cd Öğrenci"), Some("Öğrenci"));
        assert_eq!(parse_builtin_cd("CD \"Yeni Klasör\""), Some("Yeni Klasör"));
    }

    fn ai_line(cmd_id: &str, phase: &str, chunk: Option<&str>) -> MorseLiveProgress {
        MorseLiveProgress::TerminalCommand {
            cmd_id: cmd_id.to_string(),
            phase: phase.to_string(),
            cwd: ".".to_string(),
            command: "scan".to_string(),
            chunk: chunk.map(str::to_string),
            exit_code: (phase == "exited").then_some(0),
            duration_ms: (phase == "exited").then_some(5),
        }
    }

    fn sent_output(rx: &mut broadcast::Receiver<ServerWsEvent>) -> (usize, String, bool) {
        let (mut events, mut text, mut exited) = (0, String::new(), false);
        while let Ok(ev) = rx.try_recv() {
            if let ServerWsEvent::TerminalEvent { phase, chunk, .. } = ev {
                if phase == "started" {
                    continue;
                }
                events += 1;
                exited |= phase == "exited";
                text.push_str(chunk.as_deref().unwrap_or(""));
            }
        }
        (events, text, exited)
    }

    #[tokio::test]
    async fn a_flood_of_output_is_batched_and_keeps_its_end() {
        let hub = WorkspaceTerminalHub::new();
        let (tx, mut rx) = broadcast::channel(64);
        let root = std::env::temp_dir();
        let started = std::time::Instant::now();
        hub.record_ai_progress("t", "s", &root, &ai_line("c", "started", None), &tx);
        for i in 0..2_000 {
            let line = format!("tried wallet {i}\n");
            hub.record_ai_progress("t", "s", &root, &ai_line("c", "stdout", Some(&line)), &tx);
        }
        hub.record_ai_progress(
            "t",
            "s",
            &root,
            &ai_line("c", "exited", Some("done\n")),
            &tx,
        );

        // the channel holds 64 events: had every line been its own event, the exit (and any chat
        // event behind it) would have been dropped
        let (events, text, exited) = sent_output(&mut rx);
        assert!(exited, "the exit event must arrive");
        // One event per interval, however long a busy computer needs for the lines.
        let intervals = started.elapsed().as_millis() / STREAM_FLUSH_EVERY.as_millis();
        assert!(
            (events as u128) < intervals + 5,
            "2000 lines in {intervals} intervals must not become {events} events"
        );
        // a burst larger than the cap keeps its end, like the history does
        assert!(text.ends_with("tried wallet 1999\ndone\n"));
        let history = hub.snapshot("t", &root).entries;
        assert!(history[0].output.ends_with("tried wallet 1999\ndone\n"));
    }

    #[tokio::test]
    async fn the_command_comes_with_its_output_only_when_it_is_not_in_the_list() {
        let hub = WorkspaceTerminalHub::new();
        let (tx, mut rx) = broadcast::channel(64);
        let root = std::env::temp_dir();
        let says = |text: &str| {
            hub.record_ai_progress("t", "s", &root, &ai_line("c", "stdout", Some(text)), &tx);
        };
        hub.record_ai_progress("t", "s", &root, &ai_line("c", "started", None), &tx);
        says("one\n");
        says("two\n");
        tokio::time::sleep(STREAM_FLUSH_EVERY * 3).await;
        hub.clear("t", "s", &root, &tx);
        says("three\n");
        says("four\n");
        tokio::time::sleep(STREAM_FLUSH_EVERY * 3).await;
        let mut said = Vec::new();
        while let Ok(ServerWsEvent::TerminalEvent { phase, command, .. }) = rx.try_recv() {
            said.push((phase, command.is_some()));
        }
        let before = said.iter().position(|(phase, _)| phase == "cleared");
        let (before, after) = said.split_at(before.unwrap());
        let of_output = |said: &[(String, bool)]| -> Vec<bool> {
            let output = said.iter().filter(|(phase, _)| phase == "stdout");
            output.map(|(_, has_command)| *has_command).collect()
        };
        let (before, after) = (of_output(before), of_output(after));
        assert!(!before.is_empty() && before.iter().all(|has| !has));
        assert!(!after.is_empty() && after.iter().all(|has| *has));
    }

    #[tokio::test]
    async fn the_last_lines_arrive_when_a_program_goes_quiet() {
        let hub = WorkspaceTerminalHub::new();
        let (tx, mut rx) = broadcast::channel(64);
        let root = std::env::temp_dir();
        hub.record_ai_progress("t", "s", &root, &ai_line("c", "started", None), &tx);
        hub.record_ai_progress("t", "s", &root, &ai_line("c", "stdout", Some("one\n")), &tx);
        hub.record_ai_progress("t", "s", &root, &ai_line("c", "stdout", Some("two\n")), &tx);
        let (_, first, _) = sent_output(&mut rx);
        assert_eq!(first, "one\n", "the first piece is sent at once");

        tokio::time::sleep(STREAM_FLUSH_EVERY * 3).await;
        let (events, later, exited) = sent_output(&mut rx);
        assert_eq!((events, later.as_str(), exited), (1, "two\n", false));
    }

    #[tokio::test]
    async fn a_command_the_person_stops_has_not_failed() {
        let hub = WorkspaceTerminalHub::new();
        let (tx, _rx) = broadcast::channel(64);
        let root = std::env::temp_dir();
        let (command, shell) = if cfg!(windows) {
            ("echo up& ping -n 900 127.0.0.1", "cmd")
        } else {
            ("echo up; exec sleep 900", "sh")
        };
        let started = hub.spawn_user_command(
            "t".into(),
            "s".into(),
            root.clone(),
            paths::Places::default().with(&root),
            command.into(),
            Some(shell.into()),
            tx,
        );
        started.unwrap();
        let entry = || hub.snapshot("t", &root).entries.into_iter().next().unwrap();
        let wait_for = |done: &'static dyn Fn(&TerminalHistoryEntry) -> bool| async move {
            for _ in 0..600 {
                if done(&entry()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("{:?}", entry().output);
        };
        wait_for(&|entry| entry.output.contains("up")).await;
        assert!(hub.kill_active("t"));
        wait_for(&|entry| entry.exit_code.is_some()).await;
        assert_eq!(entry().exit_code, Some(130));
    }
}
