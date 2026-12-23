//! Starts the tools' programs: found the way Mirk finds them everywhere, without a window, with the
//! tool's own sign-in instead of an API key, and never left running behind Mirk.

use super::{AgentError, AgentKind};
use crate::provider_setup::strip_ansi;
use crate::sdk_bin::{self, ProcessTreeGuard};
use crate::session_importer::redact_sensitive_text;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// Variables that would make Claude Code, Codex or Antigravity work with (and bill) an API key.
pub fn is_api_key_var(name: &str) -> bool {
    const EXACT: [&str; 7] = [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "AGY_ADC_AUTH",
    ];
    // Windows does not tell upper and lower case apart here.
    let name = name.to_ascii_uppercase();
    EXACT.contains(&name.as_str()) || name.starts_with("GOOGLE_GENAI_USE_")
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
}

impl Drop for AgentChild {
    /// Stopping a tree waits for a system command, which can take many seconds on a busy computer
    /// and must not hold up other chats.
    fn drop(&mut self) {
        let running = self.running.take();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(move || drop(running))),
            Err(_) => drop(running),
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
        let mut cmd = sdk_bin::cli_command(program, args).map_err(|e| failed(e.to_string()))?;
        use_own_sign_in(&mut cmd);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        sdk_bin::apply_no_window_tokio(&mut cmd);
        // An antivirus program may read a big program completely before it starts. The guard is made
        // in there too: giving up while waiting must not leave the program running.
        tokio::task::spawn_blocking(move || {
            let mut child = cmd.spawn()?;
            Ok(Self {
                kind,
                stdin: child.stdin.take(),
                stdout: child.stdout.take(),
                errors: ErrorTail::follow(child.stderr.take()),
                running: Some(Running {
                    tree: ProcessTreeGuard::new(child.id()),
                    child,
                }),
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
        Ok(status)
    }

    /// Gives the program `grace` to end by itself, then ends it with everything it started.
    /// `Some` is the status of a program that ended by itself.
    pub async fn finish(mut self, grace: Duration) -> Option<std::process::ExitStatus> {
        if let Ok(Ok(status)) = tokio::time::timeout(grace, self.wait()).await {
            return Some(status);
        }
        let running = self.running.take();
        let _ = tokio::task::spawn_blocking(move || drop(running)).await;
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
}

impl ErrorTail {
    const MAX_BYTES: usize = 4 * 1024;
    const MAX_LINES: usize = 4;

    /// Reads all of `stderr`, so that the program never waits for room in the pipe.
    fn follow(stderr: Option<ChildStderr>) -> Self {
        let tail = Self::default();
        if let Some(mut stderr) = stderr {
            let bytes = tail.bytes.clone();
            tokio::spawn(async move {
                let mut chunk = [0u8; 4096];
                while let Ok(n @ 1..) = stderr.read(&mut chunk).await {
                    let mut bytes = bytes.lock().unwrap_or_else(PoisonError::into_inner);
                    bytes.extend_from_slice(&chunk[..n]);
                    let excess = bytes.len().saturating_sub(Self::MAX_BYTES);
                    bytes.drain(..excess);
                }
            });
        }
        tail
    }

    /// The last few lines without colour codes and secrets; empty when there were none.
    pub fn text(&self) -> String {
        let bytes = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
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
