//! Interactive terminals for the official cloud-agent command lines.
//!
//! Antigravity, Claude Code and Codex document no API that lets another app list or drive
//! their cloud sessions, but each ships an official interactive CLI for them
//! (`agy --remote-agent`, `claude --cloud` / `claude --teleport`, `codex cloud`). Mirk runs
//! that CLI in a real pseudo-terminal (ConPTY on Windows) and streams it to the Studio over
//! a WebSocket, so the cloud session runs inside Mirk with the vendor's own sign-in.
//!
//! Only the fixed launch profiles below can be started: the page picks a profile id, never a
//! program or an argument.

use crate::paths::usable_existing_dir;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A cloud CLI Mirk knows how to start.
#[derive(Debug, Clone, Copy)]
pub struct CloudCli {
    /// Program name looked up on PATH (`agy`, `claude`, `codex`).
    pub program: &'static str,
    /// Product name shown to the user.
    pub product: &'static str,
    /// Official install instructions.
    pub install_url: &'static str,
}

pub const CLOUD_CLIS: &[CloudCli] = &[
    CloudCli {
        program: "agy",
        product: "Antigravity CLI",
        install_url: "https://antigravity.google/docs/remote-agents",
    },
    CloudCli {
        program: "claude",
        product: "Claude Code",
        install_url: "https://code.claude.com/docs/en/setup",
    },
    CloudCli {
        program: "codex",
        product: "Codex CLI",
        install_url: "https://developers.openai.com/codex/cli",
    },
];

/// One way to open a cloud session: a CLI plus fixed arguments.
#[derive(Debug, Clone, Copy)]
pub struct CloudProfile {
    pub id: &'static str,
    pub program: &'static str,
    pub args: &'static [&'static str],
}

pub const CLOUD_PROFILES: &[CloudProfile] = &[
    // Antigravity Remote Agents: a new remote conversation, or the most recent one.
    CloudProfile {
        id: "agy-new",
        program: "agy",
        args: &["--remote-agent"],
    },
    CloudProfile {
        id: "agy-continue",
        program: "agy",
        args: &["--remote-agent", "-c"],
    },
    // Claude Code on the web: create or attach to a cloud session, or pick one to continue here.
    CloudProfile {
        id: "claude-cloud",
        program: "claude",
        args: &["--cloud"],
    },
    CloudProfile {
        id: "claude-teleport",
        program: "claude",
        args: &["--teleport"],
    },
    // Codex cloud tasks browser.
    CloudProfile {
        id: "codex-cloud",
        program: "codex",
        args: &["cloud"],
    },
];

pub fn find_profile(id: &str) -> Option<&'static CloudProfile> {
    CLOUD_PROFILES.iter().find(|p| p.id == id)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Finds `program` on PATH and in the folders its official installers use.
pub fn resolve_cli(program: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = home_dir() {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".bun").join("bin"));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(app_data).join("npm"));
    }
    let exts: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    dirs.iter()
        .flat_map(|d| exts.iter().map(move |e| d.join(format!("{program}{e}"))))
        .find(|p| p.is_file())
}

/// `{"agy": {"installed": true, ...}, ...}` for the Cloud tab.
pub fn cli_status() -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for cli in CLOUD_CLIS {
        out.insert(
            cli.program.to_string(),
            serde_json::json!({
                "installed": resolve_cli(cli.program).is_some(),
                "product": cli.product,
                "install_url": cli.install_url,
            }),
        );
    }
    serde_json::Value::Object(out)
}

/// The folder a session starts in: the requested project folder if it exists, else home.
pub fn working_dir(requested: Option<&str>) -> PathBuf {
    requested
        .and_then(usable_existing_dir)
        .or_else(home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

const MAX_SESSIONS: usize = 6;

/// Takes one of the few terminal slots, so a runaway page cannot start unlimited processes.
pub fn try_slot() -> Option<OwnedSemaphorePermit> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_SESSIONS)))
        .clone()
        .try_acquire_owned()
        .ok()
}

/// Variables that describe a running Claude Code session, not the user's own setup.
fn is_parent_session_var(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "CLAUDECODE",
        "CLAUDE_PID",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
        "CLAUDE_CODE_TERMINAL_MCP_TOOLS",
        "CLAUDE_CODE_ACCOUNT_UUID",
        "CLAUDE_CODE_ORGANIZATION_UUID",
        "CLAUDE_CODE_USER_EMAIL",
        "CLAUDE_CODE_DESKTOP_APP_VERSION",
    ];
    const PREFIXES: &[&str] = &[
        "CLAUDE_CODE_HOST_",
        "CLAUDE_CODE_CHILD_",
        "CLAUDE_CODE_MESSAGING_",
        "CLAUDE_AGENT_SDK_",
    ];
    EXACT.contains(&key) || PREFIXES.iter().any(|p| key.starts_with(p))
}

fn command_for(exe: &Path, args: &[&str], cwd: &Path) -> CommandBuilder {
    let ext = exe
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    // npm installs `.cmd` shims, which only cmd.exe can start. The arguments are the fixed
    // profile arguments above, never text from the page.
    let mut cmd = if ext == "cmd" || ext == "bat" {
        let mut c = CommandBuilder::new("cmd.exe");
        c.args(["/d", "/c"]);
        c.arg(exe);
        c
    } else {
        CommandBuilder::new(exe)
    };
    cmd.args(args);
    cmd.cwd(cwd);
    // When Mirk itself was started from a Claude Code session, that session's variables
    // would make the CLI think it is nested inside it. Each cloud session starts clean.
    for (key, _) in std::env::vars_os() {
        let Some(key) = key.to_str() else { continue };
        if is_parent_session_var(key) {
            cmd.env_remove(key);
        }
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd
}

/// Control messages the page sends as text frames; keystrokes arrive as binary frames.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Control {
    Resize { cols: u16, rows: u16 },
}

fn event(kind: &str, extra: serde_json::Value) -> Message {
    let mut v = serde_json::json!({ "type": kind });
    if let (Some(obj), serde_json::Value::Object(more)) = (v.as_object_mut(), extra) {
        obj.extend(more);
    }
    Message::Text(v.to_string())
}

fn clamp_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols: cols.clamp(20, 500),
        rows: rows.clamp(5, 200),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Runs `profile` in a pseudo-terminal and bridges it to `socket` until either side ends.
pub async fn run_session(
    socket: WebSocket,
    exe: PathBuf,
    profile: &'static CloudProfile,
    cwd: PathBuf,
    cols: u16,
    rows: u16,
    _slot: OwnedSemaphorePermit,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();

    let pair = match native_pty_system().openpty(clamp_size(cols, rows)) {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("Could not open a terminal: {e}");
            let _ = ws_tx
                .send(event("error", serde_json::json!({ "message": msg })))
                .await;
            return;
        }
    };
    let mut child = match pair
        .slave
        .spawn_command(command_for(&exe, profile.args, &cwd))
    {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Could not start {}: {e}", profile.program);
            let _ = ws_tx
                .send(event("error", serde_json::json!({ "message": msg })))
                .await;
            return;
        }
    };
    drop(pair.slave);
    let mut killer = child.clone_killer();
    let master = pair.master;
    let (reader, writer) = match (master.try_clone_reader(), master.take_writer()) {
        (Ok(r), Ok(w)) => (r, w),
        _ => {
            let _ = killer.kill();
            let msg = "Could not connect to the terminal.";
            let _ = ws_tx
                .send(event("error", serde_json::json!({ "message": msg })))
                .await;
            return;
        }
    };

    // Terminal output -> page. Blocking reads live on their own thread.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Keystrokes page -> terminal.
    let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut writer = writer;
        while let Ok(bytes) = in_rx.recv() {
            if writer
                .write_all(&bytes)
                .and_then(|_| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });

    // ConPTY keeps the output pipe open after the program ends, so wait on the process itself.
    let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel::<i64>();
    std::thread::spawn(move || {
        let code = child.wait().map(|s| i64::from(s.exit_code())).unwrap_or(-1);
        let _ = exit_tx.send(code);
    });

    let _ = ws_tx
        .send(event(
            "started",
            serde_json::json!({ "program": profile.program, "cwd": cwd.display().to_string() }),
        ))
        .await;

    let mut exit_code: Option<i64> = None;
    loop {
        tokio::select! {
            Some(chunk) = out_rx.recv() => {
                if ws_tx.send(Message::Binary(chunk)).await.is_err() {
                    break;
                }
            }
            code = &mut exit_rx => {
                exit_code = Some(code.unwrap_or(-1));
                break;
            }
            msg = ws_rx.next() => match msg {
                Some(Ok(Message::Binary(bytes))) => {
                    let _ = in_tx.send(bytes);
                }
                Some(Ok(Message::Text(text))) => {
                    if let Ok(Control::Resize { cols, rows }) = serde_json::from_str(&text) {
                        let _ = master.resize(clamp_size(cols, rows));
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
        }
    }

    match exit_code {
        Some(code) => {
            // Flush what the program printed last (its goodbye or error) before closing.
            while let Ok(Some(chunk)) =
                tokio::time::timeout(Duration::from_millis(250), out_rx.recv()).await
            {
                if ws_tx.send(Message::Binary(chunk)).await.is_err() {
                    break;
                }
            }
            let _ = ws_tx
                .send(event("exit", serde_json::json!({ "code": code })))
                .await;
            let _ = ws_tx.close().await;
        }
        // The page went away first: end the program with it.
        None => {
            let _ = killer.kill();
        }
    }
    drop(in_tx);
    drop(master);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_profile_uses_a_known_cli() {
        for p in CLOUD_PROFILES {
            assert!(
                CLOUD_CLIS.iter().any(|c| c.program == p.program),
                "{} uses an unknown CLI",
                p.id
            );
        }
        assert!(find_profile("agy-new").is_some());
        assert!(find_profile("cmd /c calc").is_none());
    }

    #[test]
    fn only_parent_session_variables_are_cleared() {
        assert!(is_parent_session_var("CLAUDECODE"));
        assert!(is_parent_session_var("CLAUDE_CODE_HOST_SESSION_ID"));
        assert!(!is_parent_session_var("CLAUDE_CODE_USE_BEDROCK"));
        assert!(!is_parent_session_var("PATH"));
    }

    #[test]
    fn sizes_are_clamped() {
        let s = clamp_size(0, 9999);
        assert_eq!((s.cols, s.rows), (20, 200));
    }

    #[test]
    fn resize_message_parses() {
        let c: Control = serde_json::from_str(r#"{"type":"resize","cols":120,"rows":40}"#).unwrap();
        let Control::Resize { cols, rows } = c;
        assert_eq!((cols, rows), (120, 40));
    }
}
