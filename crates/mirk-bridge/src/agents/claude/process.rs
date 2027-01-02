//! One running `claude` with stream-json in both directions, and the short commands.
//!
//! The messages are those of the published Agent SDK (`sdk.d.ts`, 0.3.356): besides the chat, both
//! sides send `control_request` and answer with one `control_response` for its `request_id`.

use super::super::child::{AgentChild, ErrorTail};
use super::super::rpc::{write_json_line, JsonLines};
use super::super::{AgentError, AgentKind};
use super::background::Watch;
use serde_json::{json, Value};
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::ChildStdout;
use tokio::sync::mpsc;

/// Claude ends by itself when its input ends; it saves the session and its tools stop.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// How long the last words of a program may arrive after its output has ended.
const LAST_WORDS: Duration = Duration::from_millis(500);

pub(super) struct Process {
    child: AgentChild,
    lines: JsonLines<ChildStdout>,
    input: mpsc::UnboundedSender<Value>,
    requests: u64,
    /// Whether it asks before everything that changes something, once it is in plan mode. One that was
    /// started with full access never does, and neither does one with rules "for this chat".
    pub(super) asks_for_all: bool,
    pub(super) watch: Watch,
}

impl Process {
    pub(super) async fn spawn(
        program: &Path,
        args: &[String],
        cwd: &Path,
    ) -> Result<Self, AgentError> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut child = AgentChild::spawn(AgentKind::Claude, program, &args, Some(cwd)).await?;
        let (Some(mut stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
            return Err(AgentError::Failed(
                "Claude Code cannot be reached.".to_string(),
            ));
        };
        // A task of its own: Claude may be busy writing while a big picture is sent to it.
        let (input, mut to_write) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            while let Some(message) = to_write.recv().await {
                if write_json_line(&mut stdin, &message).await.is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            lines: JsonLines::new(stdout),
            watch: Watch::new(input.downgrade()),
            input,
            requests: 0,
            asks_for_all: false,
        })
    }

    /// `None` when the program ends. Safe in `select!`.
    pub(super) async fn next(&mut self) -> Option<Value> {
        let message = self.lines.next().await?;
        self.watch.note(&message);
        Some(message)
    }

    /// Fails only when the program is ending, which [`Process::next`] tells.
    pub(super) fn send(&self, message: Value) {
        let _ = self.input.send(message);
    }

    /// Returns the id its answer will have.
    pub(super) fn request(&mut self, request: Value) -> String {
        self.requests += 1;
        let id = format!("mirk-{}", self.requests);
        self.send(json!({"type": "control_request", "request_id": id, "request": request}));
        id
    }

    pub(super) fn respond(&self, request_id: &str, response: Value) {
        self.send(json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": response},
        }));
    }

    /// Answers a `control_request` that Mirk has no use for; other messages are left alone.
    pub(super) fn refuse_request(&self, message: &Value) {
        if message["type"] != "control_request" {
            return;
        }
        let id = message["request_id"].as_str().unwrap_or_default();
        match message["request"]["subtype"].as_str().unwrap_or_default() {
            "can_use_tool" => self.respond(id, super::ask::nobody_there()),
            // A form of an MCP server.
            "elicitation" => self.respond(id, json!({"action": "decline"})),
            // By the protocol a dialog of an unknown kind is not answered at all.
            "request_user_dialog" => {}
            other => self.send(json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": id,
                    "error": format!("Mirk does not support {other}"),
                },
            })),
        }
    }

    /// Lets the program end properly, then makes sure that it is gone.
    pub(super) async fn close(self) {
        let Self {
            child,
            mut lines,
            input,
            // What still runs ends with the program.
            watch: _watch,
            ..
        } = self;
        drop(input);
        // It could not end while it waits for somebody to read.
        let rest = tokio::spawn(async move { while lines.next().await.is_some() {} });
        child.finish(CLOSE_GRACE).await;
        rest.abort();
    }

    pub(super) async fn kill(self) {
        self.child.finish(Duration::ZERO).await;
    }

    /// For a program whose output has ended: how it ended, and its last words.
    pub(super) async fn ended(self) -> (Option<ExitStatus>, ErrorTail) {
        let errors = self.child.errors();
        let status = self.child.finish(CLOSE_GRACE).await;
        wait_for_words(&errors).await;
        (status, errors)
    }
}

async fn wait_for_words(errors: &ErrorTail) {
    let words = async {
        while errors.text().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let _ = tokio::time::timeout(LAST_WORDS, words).await;
}

/// What a short command wrote.
pub(super) struct Said {
    pub(super) ok: bool,
    pub(super) stdout: String,
    /// Its last lines.
    pub(super) stderr: String,
}

/// Runs e.g. `claude auth status`. `None` when it does not end within `limit`.
pub(super) async fn command(
    program: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<Option<Said>, AgentError> {
    let mut child = AgentChild::spawn(AgentKind::Claude, program, args, None).await?;
    let errors = child.errors();
    drop(child.take_stdin());
    let run = async {
        let mut stdout = Vec::new();
        if let Some(mut pipe) = child.take_stdout() {
            let _ = pipe.read_to_end(&mut stdout).await;
        }
        (stdout, child.wait().await.ok())
    };
    let Ok((stdout, status)) = tokio::time::timeout(limit, run).await else {
        child.finish(Duration::ZERO).await;
        return Ok(None);
    };
    if stdout.is_empty() {
        wait_for_words(&errors).await;
    }
    if let Some(why) = errors.connection_problem(AgentKind::Claude, status) {
        return Err(AgentError::Unreachable(why));
    }
    Ok(Some(Said {
        ok: status.is_some_and(|status| status.success()),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: errors.text(),
    }))
}
