//! Starts the tools' programs: found the way Mirk finds them everywhere, without a window, with the
//! tool's own sign-in instead of an API key, and never left running behind Mirk.

use super::{AgentError, AgentKind};
use crate::provider_setup::strip_ansi;
use crate::sdk_bin::{self, ProcessTreeGuard};
use crate::session_importer::redact_sensitive_text;
use crate::ssh::{self, Far};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

pub(crate) const API_KEY_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AGY_ADC_AUTH",
];
pub(crate) const API_KEY_PREFIX: &str = "GOOGLE_GENAI_USE_";

/// Variables that would make Claude Code, Codex or Antigravity work with (and bill) an API key.
pub fn is_api_key_var(name: &str) -> bool {
    // Windows does not tell upper and lower case apart here.
    let name = name.to_ascii_uppercase();
    API_KEY_VARS.contains(&name.as_str()) || name.starts_with(API_KEY_PREFIX)
}

/// The names of those variables that Mirk itself got.
pub fn inherited_api_key_vars() -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| is_api_key_var(name))
        .collect()
}

/// Leaves `cmd` with the tool's own sign-in: it inherits none of those variables.
pub fn use_own_sign_in(cmd: &mut Command) {
    for name in inherited_api_key_vars() {
        cmd.env_remove(name);
    }
}

/// The program of `kind`: the given one, or the installed one.
pub async fn find_program(kind: AgentKind, given: Option<PathBuf>) -> Result<PathBuf, AgentError> {
    if let Some(program) = given {
        return Ok(program);
    }
    // The search looks into many folders and may ask npm.
    tokio::task::spawn_blocking(move || kind.tool().find())
        .await
        .ok()
        .flatten()
        .ok_or(AgentError::NotInstalled)
}

/// A running tool. Dropping it ends the program and everything it started.
pub struct AgentChild {
    kind: AgentKind,
    /// `None` only while the program is being ended.
    running: Option<Running>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    errors: ErrorTail,
}

struct Running {
    // First, because it drops first: it finds the tool's children through the tool itself.
    tree: ProcessTreeGuard,
    child: Child,
    /// The tool on another computer; `child` is then the `ssh` that carries it.
    far: FarSlot,
}

type FarSlot = Arc<Mutex<Option<Far>>>;

/// How long the end of a tool on another computer is waited for.
const FAR_END: Duration = Duration::from_secs(5);

impl Running {
    /// Ends it here, and there too: a tool does not always notice that its connection is gone.
    fn stop(self) {
        let far = lock(&self.far).take();
        drop(self);
        if let Some(far) = far {
            let (done, ended) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                far.end();
                let _ = done.send(());
            });
            let _ = ended.recv_timeout(FAR_END);
        }
    }
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for AgentChild {
    /// Stopping a tree takes a moment, longer on a busy computer, and must not hold up other chats.
    fn drop(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(move || running.stop())),
            Err(_) => running.stop(),
        }
    }
}

impl AgentChild {
    /// Starts `program` in `cwd`. Arguments must not carry the person's text: put that on stdin.
    pub async fn spawn(
        kind: AgentKind,
        program: &Path,
        args: &[&str],
        cwd: Option<&Path>,
    ) -> Result<Self, AgentError> {
        let failed = |why: String| {
            AgentError::Failed(format!("{} could not be started: {why}", kind.name()))
        };
        let host = ssh::parse(program).map(|(host, _)| host.to_string());
        let mut cmd = if host.is_some() {
            ssh::tool_command(program, args, cwd)?
        } else {
            let mut cmd = sdk_bin::cli_command(program, args).map_err(|e| failed(e.to_string()))?;
            if let Some(cwd) = cwd {
                cmd.current_dir(cwd);
            }
            cmd
        };
        use_own_sign_in(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        sdk_bin::apply_no_window_tokio(&mut cmd);
        // An antivirus program may read a big program completely before it starts. The guard is made
        // in there too: giving up while waiting must not leave the program running.
        tokio::task::spawn_blocking(move || {
            let mut child = cmd.spawn()?;
            let errors = ErrorTail::follow(child.stderr.take(), host);
            Ok(Self {
                kind,
                stdin: child.stdin.take(),
                stdout: child.stdout.take(),
                running: Some(Running {
                    tree: ProcessTreeGuard::new(child.id()),
                    child,
                    far: errors.far.clone(),
                }),
                errors,
            })
        })
        .await
        .map_err(|e| failed(e.to_string()))?
        .map_err(|e: std::io::Error| failed(e.to_string()))
    }

    pub fn kind(&self) -> AgentKind {
        self.kind
    }

    /// `None` after the first call.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// `None` after the first call.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// Waits for the program to end by itself. Can be given up and called again.
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let Some(running) = &mut self.running else {
            return Err(std::io::ErrorKind::NotFound.into());
        };
        let status = running.child.wait().await?;
        // The process id may belong to another program from here on.
        running.tree.disarm();
        // Without its connection the tool there may still run.
        if status.code() != Some(ssh::SSH_FAILED) {
            lock(&running.far).take();
        }
        Ok(status)
    }

    /// Gives the program `grace` to end by itself, then ends it with everything it started.
    /// `Some` is the status of a program that ended by itself.
    pub async fn finish(mut self, grace: Duration) -> Option<std::process::ExitStatus> {
        if let Ok(Ok(status)) = tokio::time::timeout(grace, self.wait()).await {
            return Some(status);
        }
        if let Some(running) = self.running.take() {
            let _ = tokio::task::spawn_blocking(move || running.stop()).await;
        }
        None
    }

    /// The end of what the program wrote to stderr; stays usable after the program is gone.
    pub fn errors(&self) -> ErrorTail {
        self.errors.clone()
    }
}

/// The last part of a program's stderr, for error messages.
#[derive(Clone, Default)]
pub struct ErrorTail {
    bytes: Arc<Mutex<Vec<u8>>>,
    /// The other computer, for a tool that runs there.
    host: Option<String>,
    /// Known as soon as the tool there has started.
    far: FarSlot,
    connected: Arc<AtomicBool>,
}

impl ErrorTail {
    const MAX_BYTES: usize = 4 * 1024;
    const MAX_LINES: usize = 4;

    /// Reads all of `stderr`, so that the program never waits for room in the pipe.
    fn follow(stderr: Option<ChildStderr>, host: Option<String>) -> Self {
        let tail = Self {
            host,
            ..Self::default()
        };
        if let Some(mut stderr) = stderr {
            let tail = tail.clone();
            tokio::spawn(async move {
                let mut chunk = [0u8; 4096];
                while let Ok(n @ 1..) = stderr.read(&mut chunk).await {
                    let mut bytes = lock(&tail.bytes);
                    bytes.extend_from_slice(&chunk[..n]);
                    tail.look_for_start(&mut bytes);
                    let excess = bytes.len().saturating_sub(Self::MAX_BYTES);
                    bytes.drain(..excess);
                }
            });
        }
        tail
    }

    /// Takes out the line with which a tool on another computer begins.
    fn look_for_start(&self, bytes: &mut Vec<u8>) {
        let Some(host) = &self.host else { return };
        if self.connected.load(Ordering::Relaxed) {
            return;
        }
        let mut from = 0;
        while let Some(length) = bytes[from..].iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&bytes[from..from + length]);
            if let Some(far) = Far::from_line(host, &line) {
                *lock(&self.far) = Some(far);
                self.connected.store(true, Ordering::Relaxed);
                bytes.drain(..=from + length);
                return;
            }
            from += length + 1;
        }
    }

    /// Why a tool on another computer did not start or go on, if that was not its own doing.
    pub fn connection_problem(
        &self,
        kind: AgentKind,
        status: Option<std::process::ExitStatus>,
    ) -> Option<String> {
        let host = self.host.as_deref()?;
        let name = kind.name();
        match status?.code()? {
            ssh::SSH_FAILED if self.connected.load(Ordering::Relaxed) => {
                Some(format!("The connection to {host} was lost."))
            }
            ssh::NO_FOLDER => Some(format!("The project folder does not exist on {host}.")),
            126 | 127 => Some(format!("{name} is not installed on {host} any more.")),
            code => ssh::problem(
                host,
                Some(code),
                &String::from_utf8_lossy(&lock(&self.bytes)),
            )
            .map(|why| why.to_string()),
        }
    }

    /// The last few lines without colour codes and secrets; empty when there were none.
    pub fn text(&self) -> String {
        let bytes = lock(&self.bytes);
        let text = strip_ansi(&String::from_utf8_lossy(&bytes));
        drop(bytes);
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let last = &lines[lines.len().saturating_sub(Self::MAX_LINES)..];
        redact_sensitive_text(&last.join("\n"))
    }

    /// "Codex stopped unexpectedly (exit code: 1). <its last words>"
    pub fn ended_message(
        &self,
        kind: AgentKind,
        status: Option<std::process::ExitStatus>,
    ) -> String {
        if let Some(why) = self.connection_problem(kind, status) {
            return why;
        }
        let status = status.map_or(String::new(), |s| format!(" ({s})"));
        format!(
            "{} stopped unexpectedly{status}. {}",
            kind.name(),
            self.text()
        )
        .trim_end()
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake_agent::FakeAgent;
    use super::*;
    use serde_json::json;

    #[test]
    fn every_api_key_variable_is_known() {
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_GENAI_USE_VERTEXAI",
            "GOOGLE_GENAI_USE_GCA",
            "AGY_ADC_AUTH",
            "openai_api_key",
        ] {
            assert!(is_api_key_var(name), "{name}");
        }
        for name in ["PATH", "CODEX_HOME", "MORSE_API_KEY", "ANTHROPIC_BASE_URL"] {
            assert!(!is_api_key_var(name), "{name}");
        }
    }

    #[tokio::test]
    async fn a_failing_tool_is_reported_with_its_last_words() {
        // Nothing else reads this one, so other tests may run at the same time.
        std::env::set_var("GOOGLE_GENAI_USE_MIRK_TEST", "1");
        let fake = FakeAgent::new(&[
            json!({"stderr": "\u{1b}[31mfirst\u{1b}[0m\n"}),
            json!({"stderr": "token sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789 is bad\n"}),
            json!({"exit": 3}),
        ]);
        let mut child = AgentChild::spawn(
            AgentKind::Codex,
            &fake.program(),
            &["app-server", "--stdio"],
            Some(fake.dir()),
        )
        .await
        .unwrap();
        let errors = child.errors();
        let status = child.wait().await.unwrap();
        assert_eq!(status.code(), Some(3));
        // The reader may still be a moment behind the end of the program.
        for _ in 0..100 {
            if errors.text().contains("is bad") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let message = errors.ended_message(AgentKind::Codex, Some(status));
        assert!(
            message.starts_with("Codex stopped unexpectedly ("),
            "{message}"
        );
        assert!(message.contains("first\ntoken"), "{message}");
        assert!(!message.contains("abcdefghij"), "{message}");
        let start = &fake.starts()[0];
        assert_eq!(start.args, ["app-server", "--stdio"]);
        assert!(start
            .env
            .iter()
            .any(|name| name.eq_ignore_ascii_case("PATH")));
        assert_eq!(start.api_keys, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_tool_that_goes_on_is_ended() {
        let fake = FakeAgent::new(&[json!({"send": {"ready": true}}), json!({"wait_ms": 60_000})]);
        let mut child = AgentChild::spawn(AgentKind::Claude, &fake.program(), &[], None)
            .await
            .unwrap();
        let mut stdout = child.take_stdout().unwrap();
        stdout.read_exact(&mut [0u8; 5]).await.unwrap();
        assert!(child.finish(Duration::from_millis(10)).await.is_none());
        // Its output ends only when the program is gone.
        let mut rest = Vec::new();
        let end = stdout.read_to_end(&mut rest);
        let ended = tokio::time::timeout(Duration::from_secs(10), end).await;
        assert!(ended.is_ok(), "the tool kept running");
    }

    #[tokio::test]
    async fn giving_a_tool_up_ends_it_without_holding_up_others() {
        let fake = FakeAgent::new(&[json!({"send": {"ready": true}}), json!({"wait_ms": 60_000})]);
        let mut child = AgentChild::spawn(AgentKind::Claude, &fake.program(), &[], None)
            .await
            .unwrap();
        let mut stdout = child.take_stdout().unwrap();
        stdout.read_exact(&mut [0u8; 5]).await.unwrap();
        // This test has one thread, so the program could not be gone already if it was waited for.
        drop(child);
        let mut rest = Vec::new();
        let end = stdout.read_to_end(&mut rest);
        let ended = tokio::time::timeout(Duration::from_secs(30), end).await;
        assert!(ended.is_ok(), "the tool kept running");
    }

    #[tokio::test]
    async fn a_missing_program_is_a_plain_error() {
        let missing = std::env::temp_dir().join("mirk-no-such-tool.exe");
        let result = AgentChild::spawn(AgentKind::Codex, &missing, &[], None).await;
        assert!(matches!(result, Err(AgentError::Failed(why)) if why.starts_with("Codex could")));
    }
}
