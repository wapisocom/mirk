//! Claude Code through `claude -p` with stream-json in both directions, the way the official Agent
//! SDK runs it: live text, approvals as cards, a real Stop, and the same session as everywhere else.
//!
//! [`process`] talks to the program, [`pool`] knows which sessions Mirk has open and keeps a program
//! ready for the next message, [`ask`] makes the cards, [`words`] all other texts.
//!
//! The person's text always goes through stdin. `--bare` is never used: it ignores the sign-in.

mod ask;
mod pool;
mod process;
#[cfg(test)]
mod tests;
mod transcript;
pub(super) mod words;

use super::child::find_program;
use super::{
    file_stamp, Access, AgentError, AgentEvent, AgentKind, Decision, EndedCommand, FileStamp,
    SessionInfo, SessionState, Turn, TurnCommand, TurnHandle, TurnOutcome, TurnRequest, TurnStatus,
    EVENT_BUFFER,
};
use crate::auth_detect::{parse_claude_auth_status, AuthState};
use crate::morse_agent::MorseUsage;
use crate::providers::{ensure_safe_model_id, is_safe_session_id};
use ask::Ask;
use base64::Engine;
use pool::{Hold, Kept, Taken};
use process::Process;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use transcript::SignsOfLife;
use words::{activity, blocks, one_line, Answer};

/// Starting takes a second or two, but a virus scanner or a busy computer can make it far longer.
const START_LIMIT: Duration = Duration::from_secs(120);
/// `claude auth status` and `claude agents --json`.
const COMMAND_LIMIT: Duration = Duration::from_secs(15);
/// How long a message waits for the list of sessions when nothing speaks for another window.
const LIST_LIMIT: Duration = Duration::from_secs(3);
/// A list this new is not asked for again.
const LIST_FRESH: Duration = Duration::from_secs(5);
/// While no session shows a sign of life, a page gets the last list again for this long.
const LIST_QUIET: Duration = Duration::from_secs(5 * 60);
/// The same while a session works or waits for the person: a permission that is asked for or given
/// leaves no sign. A little less than two of the minutes after which a page asks again.
const LIST_QUIET_BUSY: Duration = Duration::from_secs(110);
/// So many times a page's question goes to Claude again after a change: a session that begins to
/// wait writes nothing at that moment.
const ASK_AGAIN: u8 = 2;
/// How long the program waits for the next message.
const IDLE_TIME: Duration = Duration::from_secs(120);
/// After Stop, Claude gets this long to end its work properly.
const STOP_GRACE: Duration = Duration::from_secs(10);
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// How a program was started. A program that waits is used again only for the same.
#[derive(Debug, Clone, PartialEq)]
struct Launch {
    program: PathBuf,
    cwd: PathBuf,
    args: Vec<String>,
    /// Claude's own folder.
    config: PathBuf,
    /// The sign-in, where it is a file. A running program keeps the one it has started with.
    sign_in: FileStamp,
    /// See [`pool::restarts`].
    restarts: u64,
}

pub(super) async fn start_turn(req: TurnRequest) -> Result<Turn, AgentError> {
    let content = message_content(&req).await?;
    let mut args = arguments(&req)?;
    let program = find_program(AgentKind::Claude, req.program.clone()).await?;
    let config = config_of(&program, &req.cwd);
    if let Some(window) = req.context_window {
        if knows_the_window(&program) && !has_own_window(&config, &req.cwd) {
            args.extend([SUMMARY_WINDOW.to_string(), window.to_string()]);
        }
    }
    let launch = Launch {
        args,
        cwd: req.cwd.clone(),
        sign_in: file_stamp(&config.join(".credentials.json")),
        config,
        restarts: pool::restarts(&program),
        program,
    };
    let continued = req.session_id.as_deref();
    if continued.is_some_and(|id| !is_safe_session_id(id)) {
        return Err(words::start_failure("resume_target_not_found", ""));
    }
    let (process, hold) = match continued.filter(|_| !req.fork) {
        Some(id) => continue_session(id, &launch, req.access).await?,
        None => (start(&launch, continued, req.fork, req.access).await?, None),
    };

    let message_id = uuid::Uuid::new_v4().to_string();
    process.send(json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
        "session_id": "",
        "uuid": message_id,
    }));
    let (handle, commands) = TurnHandle::new();
    let (events, receiver) = mpsc::channel(EVENT_BUFFER);
    let running = Running {
        process,
        hold,
        launch,
        access: req.access,
        continued: req.session_id,
        session_id: None,
        message_id,
        events,
        answer: Answer::default(),
        open: BTreeMap::new(),
        error_kind: String::new(),
        commands: BTreeMap::new(),
        edits: BTreeSet::new(),
        new_tasks: BTreeMap::new(),
        arrived: false,
        stopping: None,
        context: 0,
    };
    Ok((handle, receiver, tokio::spawn(running.run(commands))))
}

/// Claude's own folder. That of another computer cannot be looked into: its address is a path that
/// never exists here, so nothing of this computer is taken for it.
fn config_of(program: &Path, cwd: &Path) -> PathBuf {
    if crate::ssh::is_address(program) {
        program.to_path_buf()
    } else {
        transcript::config_dir(cwd)
    }
}

/// Everything except `--resume`, which depends on the state of the session.
fn arguments(req: &TurnRequest) -> Result<Vec<String>, AgentError> {
    let mut args = vec![
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        // Approvals come as `can_use_tool` requests, as in the Agent SDK.
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
    ];
    match req.access {
        // Without a prompt, everything that is not allowed already is refused; the listed tools are
        // gone even when the person's own rules allow them.
        Access::ReadOnly => args.extend([
            "dontAsk",
            "--disallowedTools",
            "Bash,PowerShell,Edit,Write,NotebookEdit",
        ]),
        Access::Ask => args.push("default"),
        Access::AutoEdit => args.push("acceptEdits"),
        Access::FullAuto => args.push(FULL_ACCESS),
    }
    if let Some(model) = &req.model {
        ensure_safe_model_id(model).map_err(|e| AgentError::Failed(e.to_string()))?;
        args.extend(["--model", model]);
    }
    if let Some(effort) = &req.effort {
        if !effort.chars().all(|c| c.is_ascii_lowercase()) || effort.is_empty() {
            return Err(AgentError::Failed("Unknown effort level.".to_string()));
        }
        args.extend(["--effort", effort]);
    }
    Ok(args.into_iter().map(str::to_string).collect())
}

const FULL_ACCESS: &str = "bypassPermissions";
/// Claude sums up the chat by itself before it is larger than this.
const SUMMARY_WINDOW: &str = "--autocompact";

/// Programs from before that option.
static WITHOUT_WINDOW: Mutex<BTreeMap<PathBuf, FileStamp>> = Mutex::new(BTreeMap::new());

fn knows_the_window(program: &Path) -> bool {
    let without = WITHOUT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    // An update may have brought it.
    without.get(program) != Some(&file_stamp(program))
}

/// Whether the person has chosen a size for Claude themself.
fn has_own_window(config: &Path, cwd: &Path) -> bool {
    const VARIABLES: [&str; 2] = [
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
        "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
    ];
    if VARIABLES
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return true;
    }
    let project = cwd.join(".claude");
    let files = [
        config.join("settings.json"),
        project.join("settings.json"),
        project.join("settings.local.json"),
    ];
    files.iter().any(|file| {
        let text = std::fs::read(file).unwrap_or_default();
        let settings: Value = serde_json::from_slice(&text).unwrap_or_default();
        let has = |part: &Value| !part["autoCompactWindow"].is_null();
        has(&settings)
            || VARIABLES
                .iter()
                .any(|name| !settings["env"][name].is_null())
            || settings["modelSettings"]
                .as_object()
                .is_some_and(|models| models.values().any(has))
    })
}

/// The message as the Messages API has it: plain text, or text and pictures.
async fn message_content(req: &TurnRequest) -> Result<Value, AgentError> {
    if req.images.is_empty() {
        return Ok(req.prompt.as_str().into());
    }
    let mut content = Vec::new();
    for path in &req.images {
        content.push(image_block(path).await?);
    }
    if !req.prompt.trim().is_empty() {
        content.push(json!({"type": "text", "text": req.prompt}));
    }
    Ok(content.into())
}

async fn image_block(path: &Path) -> Result<Value, AgentError> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let failed = |why: &str| AgentError::Failed(format!("The picture {name} {why}."));
    let size = tokio::fs::metadata(path).await;
    if size.is_ok_and(|file| file.len() > MAX_IMAGE_BYTES) {
        return Err(failed("is larger than 20 MB"));
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| failed("could not be read"))?;
    let kind = match bytes.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => return Err(failed("is not a PNG, JPEG, GIF or WebP file")),
    };
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    let source = json!({"type": "base64", "media_type": kind, "data": data});
    Ok(json!({"type": "image", "source": source}))
}

/// Goes on in the same session, if possible with the program that still waits for it.
async fn continue_session(
    id: &str,
    launch: &Launch,
    access: Access,
) -> Result<(Process, Option<Hold>), AgentError> {
    let (hold, left, elsewhere, since) = match pool::take(id).await {
        Taken::Working => {
            return Err(AgentError::Busy(
                "Claude is still working on the last message in this chat.".to_string(),
            ))
        }
        Taken::Idle(kept) => {
            let elsewhere = kept.went_on_elsewhere();
            if !elsewhere && kept.launch == *launch {
                return Ok((kept.process, Some(kept.hold)));
            }
            kept.process.close().await;
            if !elsewhere {
                return Ok((
                    start(launch, Some(id), false, access).await?,
                    Some(kept.hold),
                ));
            }
            // A list from before would still have the program that was just ended.
            let since = Some(Instant::now());
            (kept.hold, kept.transcript, Elsewhere::Likely, since)
        }
        Taken::Free(hold) => {
            let left = pool::left(id);
            let elsewhere = match &left {
                Some(left) if left.has_changed() => Elsewhere::Likely,
                Some(_) => Elsewhere::Unlikely,
                None => Elsewhere::Unknown,
            };
            (hold, left, elsewhere, pool::free_since(id))
        }
    };
    let process = start_if_free(id, launch, access, elsewhere, since).await;
    if matches!(process, Err(AgentError::Busy(_))) {
        pool::remember(id, left);
    }
    Ok((process?, Some(hold)))
}

/// Starts the program for a session that another program may have open. A start already runs the
/// person's hooks in the session, so the list of open sessions comes first, unless it takes long or
/// most likely nobody else is there: then the person does not wait for one after the other.
async fn start_if_free(
    id: &str,
    launch: &Launch,
    access: Access,
    elsewhere: Elsewhere,
    since: Option<Instant>,
) -> Result<Process, AgentError> {
    let (first, at_most) = match elsewhere {
        Elsewhere::Unlikely => (Duration::ZERO, LIST_LIMIT),
        Elsewhere::Unknown => (LIST_LIMIT, COMMAND_LIMIT),
        Elsewhere::Likely => (COMMAND_LIMIT, COMMAND_LIMIT),
    };
    let (begin, now) = (Instant::now(), SystemTime::now());
    let now = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let program = launch.program.clone();
    let config = launch.config.clone();
    // A task of its own: a list that comes too late is still good for others.
    let mut list =
        tokio::spawn(async move { read_sessions(&program, &config, Wish::Now(since)).await });
    // The list may already have the program that is started below.
    let is_older = |at: i64| u128::try_from(at).unwrap_or_default() < now;
    let is_open = |list: &List| {
        list.sessions
            .iter()
            .any(|s| s.id == id && s.open_elsewhere && s.updated_at_ms.is_none_or(is_older))
    };
    // When the list cannot be read, Claude itself still refuses its background sessions.
    let early = tokio::time::timeout_at(begin + first, &mut list).await;
    let is_known = early.is_ok();
    if matches!(early, Ok(Ok(Ok(list))) if is_open(&list)) {
        return Err(words::busy());
    }
    let process = start(launch, Some(id), false, access).await;
    if !is_known {
        let late = tokio::time::timeout_at(begin + at_most, &mut list).await;
        if matches!(late, Ok(Ok(Ok(list))) if is_open(&list)) {
            // This may also be why the start has failed.
            if let Ok(process) = process {
                process.close().await;
            }
            return Err(words::busy());
        }
    }
    process
}

/// Whether another program may have the session open.
#[derive(Clone, Copy)]
enum Elsewhere {
    /// Nobody has written to it since Mirk.
    Unlikely,
    Unknown,
    /// Somebody has written to it since Mirk.
    Likely,
}

/// Starts the program and waits until it is ready for a message.
async fn start(
    launch: &Launch,
    session: Option<&str>,
    fork: bool,
    access: Access,
) -> Result<Process, AgentError> {
    let mut args = launch.args.clone();
    if let Some(id) = session {
        args.extend(["--resume".to_string(), id.to_string()]);
        if fork {
            args.push("--fork-session".to_string());
        }
    }
    let mut started = start_with(launch, &args).await;
    if let (Err(AgentError::TooOld(_)), Some(at)) =
        (&started, args.iter().position(|arg| arg == SUMMARY_WINDOW))
    {
        args.drain(at..at + 2);
        started = start_with(launch, &args).await;
        if started.is_ok() {
            let mut without = WITHOUT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
            without.insert(launch.program.clone(), file_stamp(&launch.program));
        }
    }
    match started {
        // Claude Code refuses full access to the administrator of a Unix system. It then asks
        // before commands instead.
        Err(AgentError::Failed(why)) if access == Access::FullAuto && why.contains("with root") => {
            for arg in &mut args {
                if arg == FULL_ACCESS {
                    *arg = "acceptEdits".to_string();
                }
            }
            start_with(launch, &args).await
        }
        started => started,
    }
}

async fn start_with(launch: &Launch, args: &[String]) -> Result<Process, AgentError> {
    let mut process = Process::spawn(&launch.program, args, &launch.cwd).await?;
    let request = process.request(json!({"subtype": "initialize"}));
    let hello = tokio::time::timeout(START_LIMIT, first_answer(&mut process, &request)).await;
    let account = match hello {
        Err(_) => {
            process.kill().await;
            return Err(AgentError::Failed(
                "Claude Code did not start in time. Try again.".to_string(),
            ));
        }
        Ok(First::Ready(account)) => account,
        Ok(First::Refused { reason, detail }) => {
            process.close().await;
            return Err(words::start_failure(&reason, &detail));
        }
        Ok(First::Ended) => {
            let (status, errors) = process.ended().await;
            let said = errors.text();
            if let Some(why) = errors.connection_problem(AgentKind::Claude, status) {
                return Err(AgentError::Unreachable(why));
            }
            return Err(if said.is_empty() {
                AgentError::Failed(errors.ended_message(AgentKind::Claude, status))
            } else {
                words::start_failure("", &said)
            });
        }
    };
    if let Some(key) = api_key(&account) {
        process.close().await;
        return Err(words::uses_api_key(&key));
    }
    // Asking costs another start of the program, so only when there seems to be no account.
    if no_account(&account) && signed_out(&launch.program).await {
        process.close().await;
        return Err(words::not_signed_in());
    }
    Ok(process)
}

enum First {
    /// With the `account` of the answer.
    Ready(Value),
    Refused {
        reason: String,
        detail: String,
    },
    Ended,
}

async fn first_answer(process: &mut Process, request: &str) -> First {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    while let Some(message) = process.next().await {
        let response = &message["response"];
        match message["type"].as_str() {
            Some("control_response") if response["request_id"] == request => {
                return if response["subtype"] == "success" {
                    First::Ready(response["response"]["account"].clone())
                } else {
                    First::Refused {
                        reason: String::new(),
                        detail: text(&response["error"]),
                    }
                };
            }
            // Written just before the program gives up.
            Some("result") => {
                return First::Refused {
                    reason: text(&message["startup_failure_reason"]),
                    detail: error_text(&message),
                }
            }
            _ => process.refuse_request(&message),
        }
    }
    First::Ended
}

/// The answer names no sign-in at all. An older version says nothing about the account.
fn no_account(account: &Value) -> bool {
    let missing = |field: &str| matches!(account[field].as_str(), None | Some("" | "none"));
    account.is_object()
        && ["tokenSource", "apiKeySource", "email"]
            .iter()
            .all(|f| missing(f))
}

/// Where Claude Code takes an API key from, if it would work with one. Mirk passes none on, but the
/// person's settings can name one, and it would be billed instead of the plan. Claude Code names
/// the plan only when it uses the plan's sign-in.
fn api_key(account: &Value) -> Option<String> {
    let text = |field: &str| account[field].as_str().unwrap_or_default();
    let token = text("tokenSource");
    if !text("subscriptionType").is_empty() || token.starts_with("CLAUDE_CODE_OAUTH_TOKEN") {
        return None;
    }
    if ["apiKeyHelper", "ANTHROPIC_AUTH_TOKEN"].contains(&token) {
        return Some(token.to_string());
    }
    let key = text("apiKeySource");
    (token != "claude.ai" && !["", "none", "oauth"].contains(&key)).then(|| key.to_string())
}

async fn signed_out(program: &Path) -> bool {
    let said = process::command(program, &["auth", "status"], COMMAND_LIMIT).await;
    let Ok(Some(said)) = said else { return false };
    parse_claude_auth_status(&said.stdout, said.ok)
        .is_some_and(|report| report.state == AuthState::NotAuthenticated)
}

fn error_text(result: &Value) -> String {
    let errors = result["errors"].as_array().into_iter().flatten();
    let mut texts = result["result"]
        .as_str()
        .into_iter()
        .chain(errors.filter_map(Value::as_str));
    let text = texts.find(|text| !text.trim().is_empty());
    text.unwrap_or_default().to_string()
}

fn interrupt() -> Value {
    json!({"subtype": "interrupt", "cancel_queued": true})
}

/// One turn from the sent message to its result.
struct Running {
    process: Process,
    hold: Option<Hold>,
    launch: Launch,
    access: Access,
    /// The session the turn should continue.
    continued: Option<String>,
    session_id: Option<String>,
    /// Claude repeats this id in what belongs to the message.
    message_id: String,
    events: mpsc::Sender<AgentEvent>,
    answer: Answer,
    /// Open approvals by request id.
    open: BTreeMap<String, Ask>,
    /// The kind of error in Claude's last message; empty when there was none.
    error_kind: String,
    /// Commands without a result yet, by the id of their step.
    commands: BTreeMap<String, String>,
    /// Steps without a result yet that change a file.
    edits: BTreeSet<String>,
    /// Titles of new tasks whose id is not known yet, by the id of their step.
    new_tasks: BTreeMap<String, String>,
    /// Claude has shown that it got the message.
    arrived: bool,
    /// Until when Claude may end by itself after Stop.
    stopping: Option<Instant>,
    /// What Claude's last request had in mind, with its answer.
    context: u64,
}

type TurnResult = Result<TurnOutcome, AgentError>;

/// How a turn ends.
enum End {
    /// The program can take the next message.
    Ready(TurnResult),
    /// The program must not be used again.
    Close(TurnResult),
    /// The program did not react to Stop.
    Kill,
    /// The program has ended by itself.
    Gone,
}

impl Running {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<TurnCommand>) -> TurnResult {
        let mut steered = true;
        let end = loop {
            let stop_at = self.stopping;
            tokio::select! {
                message = self.process.next() => match message {
                    None => break End::Gone,
                    Some(message) => if let Some(end) = self.on_message(&message).await {
                        break end;
                    },
                },
                command = commands.recv(), if steered => match command {
                    None => steered = false,
                    Some(TurnCommand::Stop) => self.stop().await,
                    Some(TurnCommand::Decide { approval_id, decision, done }) => {
                        self.decide(approval_id, decision, done).await;
                    }
                },
                () = self.answer.live.due() => {
                    let text = self.answer.live.flush();
                    self.show(text).await;
                }
                () = async {
                    match stop_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => break End::Kill,
            }
        };
        let text = self.answer.live.flush();
        self.show(text).await;
        for id in std::mem::take(&mut self.open).into_keys() {
            self.emit(AgentEvent::ApprovalGone(id)).await;
        }
        self.end(end).await
    }

    async fn end(mut self, end: End) -> TurnResult {
        let (result, time) = match end {
            // Mirk could not see that somebody goes on with the session on the other computer.
            End::Ready(result) if crate::ssh::is_address(&self.launch.program) => {
                (result, Duration::ZERO)
            }
            End::Ready(result) => (result, IDLE_TIME),
            End::Close(result) => (result, Duration::ZERO),
            End::Kill => {
                let stopped = self.outcome("", TurnStatus::Stopped, None);
                self.process.kill().await;
                return Ok(stopped);
            }
            End::Gone => {
                let stopped = self.outcome("", TurnStatus::Stopped, None);
                let (status, errors) = self.process.ended().await;
                if self.stopping.is_some() {
                    return Ok(stopped);
                }
                let why = errors.ended_message(AgentKind::Claude, status);
                return Err(if self.arrived {
                    AgentError::MaybeSent(format!(
                        "{why} Your message had arrived, so Mirk does not send it again. Claude \
                         may have done a part of the work."
                    ))
                } else {
                    AgentError::MaybeSent(format!(
                        "{why} Your message may have arrived, so Mirk does not send it again."
                    ))
                });
            }
        };
        match self.hold {
            Some(hold) => pool::keep(
                Kept {
                    process: self.process,
                    launch: self.launch,
                    hold,
                    transcript: None,
                },
                time,
            ),
            None => self.process.close().await,
        }
        result
    }

    async fn emit(&mut self, event: AgentEvent) {
        // Text that was held back belongs before the event.
        let text = self.answer.live.flush();
        self.show(text).await;
        self.show(Some(event)).await;
    }

    async fn show(&self, event: Option<AgentEvent>) {
        if let Some(event) = event {
            // The turn goes on when nobody listens any more.
            let _ = self.events.send(event).await;
        }
    }

    async fn on_message(&mut self, message: &Value) -> Option<End> {
        let own = message["parent_tool_use_id"].is_null();
        match message["type"].as_str()? {
            "system" => self.on_system(message).await,
            "stream_event" => {
                self.arrived = true;
                // Helpers of Claude write for Claude, not for the person.
                if own {
                    let event = self.answer.stream(&message["event"]);
                    self.show(event).await;
                }
            }
            "assistant" => self.on_assistant(message, own).await,
            "user" => self.on_results(message).await,
            "control_request" => self.on_request(message).await,
            "control_cancel_request" => {
                let id = message["request_id"].as_str()?;
                if self.open.remove(id).is_some() {
                    self.emit(AgentEvent::ApprovalGone(id.to_string())).await;
                }
            }
            "command_lifecycle" if message["command_uuid"] == self.message_id.as_str() => {
                self.arrived = true;
                // Stopped before Claude began: no result follows.
                if message["state"] == "cancelled" && self.stopping.is_some() {
                    return Some(End::Ready(Ok(self.outcome("", TurnStatus::Stopped, None))));
                }
            }
            // Another computer may be signed in to another account.
            "rate_limit_event" if !crate::ssh::is_address(&self.launch.program) => {
                crate::usage::note_claude_limits(&message["rate_limit_info"]);
            }
            "result" if self.is_ours(message) => return Some(self.on_result(message)),
            _ => {}
        }
        None
    }

    async fn on_system(&mut self, message: &Value) {
        match message["subtype"].as_str().unwrap_or_default() {
            "init" => {
                self.arrived = true;
                let id = message["session_id"].as_str().unwrap_or_default();
                if is_safe_session_id(id) && self.session_id.as_deref() != Some(id) {
                    if self.hold.as_ref().is_none_or(|hold| hold.id() != id) {
                        self.hold = Hold::new(id);
                    }
                    self.session_id = Some(id.to_string());
                    let forked = self.continued.as_deref().is_some_and(|old| old != id);
                    let id = id.to_string();
                    self.emit(AgentEvent::Session { id, forked }).await;
                }
            }
            "status" if message["status"] == "compacting" => {
                let line = "Summarizing the chat so far".to_string();
                self.emit(AgentEvent::Activity(line)).await;
            }
            "api_retry" => {
                let line = if message["usage_limit"].is_object() {
                    "Waiting for your Claude usage limit to reset".to_string()
                } else {
                    let (attempt, all) = (&message["attempt"], &message["max_retries"]);
                    format!("Claude does not answer. Trying again ({attempt} of {all})")
                };
                self.emit(AgentEvent::Activity(line)).await;
            }
            "permission_denied" => {
                let tool = one_line(message["tool_name"].as_str().unwrap_or_default(), 80);
                self.emit(AgentEvent::Activity(format!("Not allowed: {tool}")))
                    .await;
            }
            _ => {}
        }
    }

    async fn on_assistant(&mut self, message: &Value, own: bool) {
        self.arrived = true;
        if own {
            let request = message["message"]["usage"].as_object();
            if let Some(tokens) = request.map(tokens_of).filter(|t| t.prompt_tokens > 0) {
                self.context = tokens.prompt_tokens + tokens.completion_tokens;
            }
            let error = message["error"].as_str().unwrap_or_default();
            self.error_kind = error.to_string();
            // "max_output_tokens" is the only one that marks a real answer.
            if matches!(error, "" | "max_output_tokens") {
                let event = self.answer.message(message);
                self.show(event).await;
            }
        }
        for step in blocks(message, "tool_use") {
            let tool = step["name"].as_str().unwrap_or_default();
            if let (true, Some(id), Some(command)) = (
                matches!(tool, "Bash" | "PowerShell"),
                step["id"].as_str(),
                step["input"]["command"].as_str(),
            ) {
                // One that goes on in the background is not over when its result comes.
                if step["input"]["run_in_background"] != true {
                    self.commands.insert(id.to_string(), command.to_string());
                }
            }
            // Claude's own notes are not part of the project.
            let path = step["input"]["file_path"].as_str().unwrap_or_default();
            let is_note = words::is_own_note(path);
            if let ("Edit" | "MultiEdit" | "Write" | "NotebookEdit", Some(id), false) =
                (tool, step["id"].as_str(), is_note)
            {
                self.edits.insert(id.to_string());
            }
            // Helpers have lists of their own.
            if own {
                if let Some(news) = words::plan_news(tool, &step["input"]) {
                    self.emit(AgentEvent::Plan(news)).await;
                }
                if let ("TaskCreate", Some(id), Some(title)) =
                    (tool, step["id"].as_str(), step["input"]["subject"].as_str())
                {
                    self.new_tasks.insert(id.to_string(), title.to_string());
                }
            }
            if let Some(line) = activity(tool, &step["input"], &self.launch.cwd) {
                self.emit(AgentEvent::Activity(line)).await;
            }
        }
    }

    /// What Claude's tools answered. Of interest are the ends of commands and the ids of new tasks.
    async fn on_results(&mut self, message: &Value) {
        for result in blocks(message, "tool_result") {
            let id = result["tool_use_id"].as_str().unwrap_or_default();
            if let Some(command) = self.commands.remove(id) {
                let (exit_code, output) = words::command_result(result);
                let ended = EndedCommand::new(&command, exit_code, &output);
                self.emit(AgentEvent::Command(ended)).await;
            }
            if self.edits.remove(id) && result["is_error"] != true {
                self.emit(AgentEvent::Edited).await;
            }
            if let Some(title) = self.new_tasks.remove(id) {
                if let Some(news) = words::created_task(result, title) {
                    self.emit(AgentEvent::Plan(news)).await;
                }
            }
        }
    }

    async fn on_request(&mut self, message: &Value) {
        let request = &message["request"];
        let id = message["request_id"].as_str().unwrap_or_default();
        if request["subtype"] != "can_use_tool" {
            return self.process.refuse_request(message);
        }
        self.arrived = true;
        let (ask, approval) = Ask::read(id, request, &self.launch.cwd);
        if self.stopping.is_some() {
            self.process.respond(id, ask.stopped());
        } else if self.access == Access::ReadOnly && approval.questions.is_empty() {
            if let Ok(answer) = ask.answer(Decision::Deny) {
                self.process.respond(id, answer);
            }
        } else {
            self.open.insert(id.to_string(), ask);
            self.emit(AgentEvent::Approval(approval)).await;
        }
    }

    async fn decide(
        &mut self,
        id: String,
        decision: Decision,
        done: oneshot::Sender<Result<(), AgentError>>,
    ) {
        // Dropping `done` tells that the question is gone.
        let Some(ask) = self.open.get(&id) else {
            return;
        };
        match ask.answer(decision) {
            Ok(answer) => {
                self.process.respond(&id, answer);
                self.open.remove(&id);
                let _ = done.send(Ok(()));
                self.emit(AgentEvent::ApprovalGone(id)).await;
            }
            Err(why) => {
                let _ = done.send(Err(AgentError::Failed(why.to_string())));
            }
        }
    }

    async fn stop(&mut self) {
        if self.stopping.is_some() {
            return;
        }
        self.stopping = Some(Instant::now() + STOP_GRACE);
        for (id, ask) in std::mem::take(&mut self.open) {
            self.process.respond(&id, ask.stopped());
            self.emit(AgentEvent::ApprovalGone(id)).await;
        }
        self.process.request(interrupt());
    }

    /// Claude may first finish a turn it began by itself, e.g. after a background command.
    fn is_ours(&self, result: &Value) -> bool {
        let ours = self.message_id.as_str();
        match (
            result["user_message_uuids"].as_array(),
            result["user_message_uuid"].as_str(),
        ) {
            (Some(ids), _) => ids.iter().any(|id| id == ours),
            (None, Some(id)) => id == ours,
            // Turns without a message of a person name their origin; older versions name nothing.
            (None, None) => matches!(result["origin"]["kind"].as_str(), None | Some("human")),
        }
    }

    fn on_result(&mut self, result: &Value) -> End {
        let usage = usage(result).map(|usage| MorseUsage {
            context_tokens: self.context,
            ..usage
        });
        let completed = result["terminal_reason"] == "completed";
        if self.stopping.is_some() && !completed {
            let outcome = self.outcome("", TurnStatus::Stopped, usage);
            return End::Ready(Ok(outcome));
        }
        // A complete answer can carry the mark too, when a step was not allowed.
        let failed = result["subtype"] != "success" || (result["is_error"] == true && !completed);
        if failed {
            let error = words::failure(&self.error_kind, &error_text(result));
            // A new program reads the sign-in and the settings again.
            return End::Close(Err(error));
        }
        let text = result["result"].as_str().unwrap_or_default();
        if words::is_old_limit_text(text) {
            return End::Close(Err(words::failure("rate_limit", text)));
        }
        let outcome = self.outcome(text, TurnStatus::Completed, usage);
        End::Ready(if outcome.reply.is_empty() {
            Err(AgentError::Failed(
                "Claude Code finished without an answer.".to_string(),
            ))
        } else {
            Ok(outcome)
        })
    }

    fn outcome(
        &mut self,
        result: &str,
        status: TurnStatus,
        usage: Option<MorseUsage>,
    ) -> TurnOutcome {
        TurnOutcome {
            reply: self.answer.finish(result),
            session_id: self.session_id.clone().or_else(|| {
                // Stopped before Claude named it; the message is in no other session.
                let hold = self.hold.as_ref();
                hold.map(|hold| hold.id().to_string())
            }),
            status,
            usage,
        }
    }
}

/// The tokens of this turn. The cost in the result is left out: it counts the whole session, and
/// the person's plan covers it.
fn usage(result: &Value) -> Option<MorseUsage> {
    Some(MorseUsage {
        requests: u32::try_from(result["num_turns"].as_u64().unwrap_or(1)).unwrap_or(u32::MAX),
        ..tokens_of(result["usage"].as_object()?)
    })
}

fn tokens_of(usage: &serde_json::Map<String, Value>) -> MorseUsage {
    let count = |field: &str| usage.get(field).and_then(Value::as_u64).unwrap_or(0);
    let cached = count("cache_read_input_tokens");
    MorseUsage {
        prompt_tokens: count("input_tokens") + count("cache_creation_input_tokens") + cached,
        cached_tokens: cached,
        completion_tokens: count("output_tokens"),
        ..MorseUsage::default()
    }
}

/// The tokens in what `claude -p --output-format json` prints.
pub(crate) fn usage_of_print(stdout: &str) -> Option<MorseUsage> {
    let answer: Value = serde_json::from_str(stdout.trim()).ok()?;
    match answer.as_array() {
        Some(messages) => messages.iter().rev().find_map(usage),
        None => usage(&answer),
    }
}

pub(super) async fn live_sessions(
    program: Option<PathBuf>,
) -> Result<Vec<SessionInfo>, AgentError> {
    let program = find_program(AgentKind::Claude, program).await?;
    let config = config_of(&program, program.parent().unwrap_or(&program));
    let List {
        began,
        mut sessions,
        ..
    } = read_sessions(&program, &config, Wish::News).await?;
    for session in &mut sessions {
        let was_ours = pool::is_held(&session.id) || went_free_after(&session.id, began);
        session.open_elsewhere &= !was_ours;
    }
    Ok(sessions)
}

/// Whether Mirk let this session go after that moment. A list from then may still have Mirk's own
/// program.
fn went_free_after(id: &str, moment: Instant) -> bool {
    pool::free_since(id).is_some_and(|since| since > moment)
}

/// Ends what waits for the next message; see [`super::restart`].
pub(super) async fn restart(program: &Path) {
    pool::restart(program).await;
    // Another version or sign-in may answer where this one did not.
    let mut lists = LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    lists.remove(program);
}

/// What each program said last. Held while the program is asked.
type LastList = Arc<tokio::sync::Mutex<Last>>;
static LISTS: LazyLock<Mutex<BTreeMap<PathBuf, LastList>>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Last {
    list: Option<List>,
    /// When the program gave no list, and why, if that was the last time it was asked.
    failed: Option<(Instant, AgentError)>,
}

#[derive(Clone)]
struct List {
    began: Instant,
    ended: Instant,
    sessions: Vec<SessionInfo>,
    /// The files as they were just before the question.
    signs: SignsOfLife,
    /// How many more questions go to Claude although nothing changes.
    again: u8,
}

impl List {
    fn open_sessions(&self) -> Vec<String> {
        let open = self.sessions.iter().filter(|s| s.open_elsewhere);
        open.map(|s| s.id.clone()).collect()
    }

    /// Whether it is unclear who has a session open that Mirk let go since: Mirk may only have
    /// looked, because another program has it.
    fn is_unclear(&self) -> bool {
        let mut open = self.sessions.iter().filter(|s| s.open_elsewhere);
        open.any(|s| went_free_after(&s.id, self.began))
    }

    /// How long it is good while the files stay the same.
    fn quiet_time(&self) -> Duration {
        let is_idle = |s: &SessionInfo| s.state == SessionState::Idle;
        if self.sessions.iter().all(is_idle) {
            LIST_QUIET
        } else {
            LIST_QUIET_BUSY
        }
    }
}

/// How long a page does not ask again after a failure. An older version fails every time; a busy
/// computer only now and then.
fn failure_time(why: &AgentError) -> Duration {
    match why {
        AgentError::TooOld(_) => LIST_QUIET,
        _ => LIST_QUIET_BUSY,
    }
}

/// What a list of sessions is for.
#[derive(Clone, Copy)]
enum Wish {
    /// A page shows it: the program starts only when something may have changed.
    News,
    /// A session is about to go on: the list may not be from before this moment.
    Now(Option<Instant>),
}

/// The sessions of this computer that have a program, and background sessions that wait. Mirk's own
/// programs count as open too. Asking starts the whole program, so whoever comes meanwhile or right
/// after gets the same answer, unless it is from before the wished moment. Where it gave no list, a
/// page does not start it again for a while: on a busy computer that would only make it worse.
async fn read_sessions(program: &Path, config: &Path, wish: Wish) -> Result<List, AgentError> {
    let list = LISTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(program.to_path_buf())
        .or_default()
        .clone();
    let mut last = list.lock().await;
    let is_good = |list: &List| match wish {
        Wish::News => !list.is_unclear(),
        Wish::Now(since) => since.is_none_or(|since| list.began >= since),
    };
    let is_new = |list: &&List| list.ended.elapsed() < LIST_FRESH && is_good(list);
    if let Some(list) = last.list.as_ref().filter(is_new) {
        return Ok(list.clone());
    }
    let is_news = matches!(wish, Wish::News);
    match &last.failed {
        Some((at, why)) if is_news && at.elapsed() < failure_time(why) => return Err(why.clone()),
        _ => {}
    }
    let open = last.list.as_ref().map(List::open_sessions);
    let open = open.unwrap_or_default();
    let mut signs = SignsOfLife::look(config, open).await;
    let mut again = 0;
    if let Some(list) = &last.list {
        let changed = list.signs != signs;
        let is_quiet = !changed && list.again == 0 && list.ended.elapsed() < list.quiet_time();
        if is_news && is_quiet && is_good(list) {
            return Ok(list.clone());
        }
        again = if changed {
            ASK_AGAIN
        } else {
            list.again.saturating_sub(1)
        };
    }
    let began = Instant::now();
    let sessions = match ask_for_sessions(program).await {
        Ok(sessions) => sessions,
        Err(why) => {
            last.failed = Some((Instant::now(), why.clone()));
            return Err(why);
        }
    };
    let mut list = List {
        began,
        ended: Instant::now(),
        sessions,
        signs: SignsOfLife::default(),
        again,
    };
    signs.add_new(SignsOfLife::look(config, list.open_sessions()).await);
    list.signs = signs;
    *last = Last {
        list: Some(list.clone()),
        failed: None,
    };
    Ok(list)
}

/// `claude agents --json`
async fn ask_for_sessions(program: &Path) -> Result<Vec<SessionInfo>, AgentError> {
    let said = process::command(program, &["agents", "--json"], COMMAND_LIMIT).await?;
    let Some(said) = said else {
        return Err(AgentError::Failed(
            "Claude Code did not list its sessions in time.".to_string(),
        ));
    };
    let far = crate::ssh::is_address(program);
    // The shell of another computer may greet first.
    let list = match said.stdout.lines().position(|line| line.starts_with('[')) {
        Some(at) if far => said.stdout.split_inclusive('\n').skip(at).collect(),
        _ => said.stdout.clone(),
    };
    match serde_json::from_str::<Vec<Value>>(&list) {
        Ok(entries) => {
            // Claude Code counts the helper that lists the remote sessions as a session too.
            let is_helper = |entry: &&Value| {
                let id = entry["pid"].as_u64();
                !far && id.is_some_and(super::claude_cloud::is_own_process)
            };
            let entries = entries.iter().filter(|entry| !is_helper(entry));
            Ok(entries.filter_map(session_info).collect())
        }
        // Versions without this list take the words for something else.
        Err(_) if said.ok || said.stderr.contains("unknown option") => Err(AgentError::TooOld(
            "This version of Claude Code cannot list its sessions. Update Claude Code.".to_string(),
        )),
        Err(_) => Err(words::failure("", &said.stderr)),
    }
}

/// Entries that cannot be continued, because they have no session id, are left out.
fn session_info(entry: &Value) -> Option<SessionInfo> {
    let text = |field: &str| entry[field].as_str().filter(|text| !text.is_empty());
    let id = text("sessionId").filter(|id| is_safe_session_id(id))?;
    let cwd = text("cwd");
    let folder = || Path::new(cwd?).file_name()?.to_str();
    let waits_for = text("waitingFor").unwrap_or_default();
    let state = match (text("status"), text("state")) {
        (Some("busy"), _) | (None, Some("working")) => SessionState::Working,
        (Some("waiting"), _)
            if ["permission prompt", "sandbox request", "worker request"].contains(&waits_for) =>
        {
            SessionState::NeedsApproval
        }
        (Some("waiting"), _) | (None, Some("blocked")) => SessionState::NeedsInput,
        _ => SessionState::Idle,
    };
    // A background session goes on by itself as soon as it can, also without a program right now.
    let open = entry["pid"].is_u64() || matches!(text("state"), Some("working" | "blocked"));
    Some(SessionInfo {
        kind: AgentKind::Claude,
        id: id.to_string(),
        title: one_line(text("name").or_else(folder).unwrap_or("Claude Code"), 120),
        cwd: cwd.map(str::to_string),
        // The only time in the list.
        updated_at_ms: entry["startedAt"].as_i64(),
        state,
        open_elsewhere: open,
        remote: false,
    })
}
