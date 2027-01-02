//! Claude Code through `claude -p` with stream-json in both directions, the way the official Agent
//! SDK runs it: live text, approvals as cards, a real Stop, and the same session as everywhere else.
//!
//! [`process`] talks to the program, [`pool`] knows which sessions Mirk has open and keeps a program
//! ready for the next message, [`ask`] makes the cards, [`words`] all other texts.
//!
//! The person's text always goes through stdin. `--bare` is never used: it ignores the sign-in.

mod ask;
pub(super) mod background;
mod pool;
mod process;
#[cfg(test)]
mod tests;
mod transcript;
pub(super) mod words;

use super::child::find_program;
use super::{
    file_stamp, Access, AgentError, AgentEvent, AgentKind, Decision, EndedCommand, FileStamp, Said,
    SessionInfo, SessionState, StepNews, Turn, TurnCommand, TurnHandle, TurnOutcome, TurnRequest,
    TurnStatus, EVENT_BUFFER,
};
use crate::auth_detect::{parse_claude_auth_status, AuthState};
use crate::morse_agent::MorseUsage;
use crate::providers::{ensure_safe_model_id, is_safe_session_id};
use ask::Ask;
use base64::Engine;
use mirk_core::planning::Proposal;
use mirk_core::steps::StepState;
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
/// How long a program that waits may take to change its model, effort or access. A new start takes
/// longer than it should ever need.
const CHANGE_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 3 });
/// How long the program waits for the next message.
const IDLE_TIME: Duration = Duration::from_secs(120);
/// After Stop, Claude gets this long to end its work properly.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// A message that came too late for a turn gets one of its own, and so does the news of a helper that
/// is done. Claude begins it at once.
const NEXT_TURN_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
/// A finished answer waits so long without a word for the helpers. Mirk gives up a silent turn a
/// little later, and that would look like a failure.
const HELPER_SILENCE: Duration = Duration::from_secs(if cfg!(test) { 4 } else { 55 * 60 });
const SILENT_HELPER: &str =
    "A helper of Claude has not reported for 55 minutes, so it was stopped.";
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// How a program was started. A program that waits is used again only for the same, apart from its
/// [`Choice`].
#[derive(Debug, Clone, PartialEq)]
struct Launch {
    program: PathBuf,
    cwd: PathBuf,
    /// Without those for the choice.
    args: Vec<String>,
    choice: Choice,
    /// Claude's own folder.
    config: PathBuf,
    /// The sign-in, where it is a file.
    sign_in: FileStamp,
    /// See [`pool::restarts`].
    restarts: u64,
}

/// What a program can also change while it runs.
#[derive(Debug, Clone, PartialEq)]
struct Choice {
    /// Claude's name for what it may do without a question.
    mode: &'static str,
    model: Option<String>,
    effort: Option<String>,
}

impl Launch {
    fn all_args(&self) -> Vec<String> {
        let Choice {
            mode,
            model,
            effort,
        } = &self.choice;
        let mut args = self.args.clone();
        args.extend(["--permission-mode".to_string(), mode.to_string()]);
        for (name, value) in [("--model", model), ("--effort", effort)] {
            args.extend(value.iter().flat_map(|value| [name.into(), value.clone()]));
        }
        args
    }

    /// Whether the program that this one has started can go on for `next`.
    fn differs_only_in_choice(&self, next: &Self, has_commands: bool) -> bool {
        let mut own = self.clone();
        own.choice = next.choice.clone();
        // Claude also writes the file when it renews its sign-in, and reads it again after a change.
        // That is no reason to end a dev server.
        if has_commands {
            own.sign_in = next.sign_in;
        }
        own == *next
    }
}

pub(super) async fn start_turn(req: TurnRequest) -> Result<Turn, AgentError> {
    let content = message_content(&req.prompt, &req.images).await?;
    let (mut args, choice) = arguments(&req)?;
    let program = find_program(AgentKind::Claude, req.program.clone()).await?;
    let config = config_of(&program, &req.cwd);
    if let Some(window) = req.context_window {
        if knows_the_window(&program) && !has_own_window(&config, &req.cwd) {
            args.extend([SUMMARY_WINDOW.to_string(), window.to_string()]);
        }
    }
    let launch = Launch {
        args,
        choice,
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
    let (mut process, hold) = match continued.filter(|_| !req.fork) {
        Some(id) => {
            // What a new start of the program ends is news that the person has to see.
            let before = background::of(id);
            let going_on = continue_session(id, &launch, req.access).await?;
            background::forget_ended(id, &before);
            going_on
        }
        None => (start(&launch, continued, req.fork, req.access).await?, None),
    };
    process.watch.is_working = true;
    if req.access == Access::Plan {
        // Claude asks Mirk before a command, and no model decides that it may run. Versions that do
        // not know the setting refuse it, which changes nothing.
        let settings = json!({"useAutoModeDuringPlan": false});
        process.request(json!({"subtype": "apply_flag_settings", "settings": settings}));
    }

    let message_id = uuid::Uuid::new_v4().to_string();
    process.send(user_message(content, &message_id));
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
        plan: None,
        open: BTreeMap::new(),
        error_kind: String::new(),
        commands: BTreeMap::new(),
        edits: BTreeSet::new(),
        begun: BTreeSet::new(),
        ended: BTreeMap::new(),
        background: BTreeSet::new(),
        tasks: BTreeMap::new(),
        refused: BTreeSet::new(),
        new_tasks: BTreeMap::new(),
        arrived: false,
        stopping: None,
        context: 0,
        said: Vec::new(),
        early: Vec::new(),
        tells_fates: None,
        is_answered: false,
        used: None,
        next_turn_until: None,
        heard: Instant::now(),
        is_idle: false,
        has_helper_news: false,
        asks_with_news: None,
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

pub(super) fn let_go(session: &str) {
    pool::let_go(session);
}

/// Everything except `--resume`, which depends on the state of the session.
fn arguments(req: &TurnRequest) -> Result<(Vec<String>, Choice), AgentError> {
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
    ];
    let mode = match req.access {
        // Without a prompt, everything that is not allowed already is refused; the listed tools are
        // gone even when the person's own rules allow them.
        Access::ReadOnly => {
            args.extend([
                "--disallowedTools",
                "Bash,PowerShell,Edit,Write,NotebookEdit",
            ]);
            "dontAsk"
        }
        Access::Plan => ONLY_PLANS,
        Access::Ask => "default",
        Access::Auto if checks_commands(req.model.as_deref()) => OWN_CHECK,
        Access::AutoEdit | Access::Auto => EDITS_ONLY,
        Access::FullAuto => FULL_ACCESS,
    };
    if let Some(model) = &req.model {
        ensure_safe_model_id(model).map_err(|e| AgentError::Failed(e.to_string()))?;
    }
    if let Some(effort) = &req.effort {
        if !effort.chars().all(|c| c.is_ascii_lowercase()) || effort.is_empty() {
            return Err(AgentError::Failed("Unknown effort level.".to_string()));
        }
    }
    let choice = Choice {
        mode,
        model: req.model.clone(),
        effort: req.effort.clone(),
    };
    Ok((args.into_iter().map(str::to_string).collect(), choice))
}

/// Claude's names for what it may do without a question.
const ONLY_PLANS: &str = "plan";
const FULL_ACCESS: &str = "bypassPermissions";
const EDITS_ONLY: &str = "acceptEdits";
/// Claude looks at each command first and stops the risky ones.
const OWN_CHECK: &str = "auto";

/// Whether Claude offers [`OWN_CHECK`] with this model: Opus and Sonnet from 4.6, Haiku from 5.5, and
/// Fable.
fn checks_commands(model: Option<&str>) -> bool {
    let Some(name) = model.and_then(|model| model.strip_prefix("claude-")) else {
        return false;
    };
    let mut parts = name.split('-');
    let family = parts.next().unwrap_or_default();
    // A date is no version.
    let mut number = || parts.next().and_then(|part| part.parse::<u8>().ok());
    let version = (number().unwrap_or(0), number().unwrap_or(0));
    match family {
        "opus" | "sonnet" => version >= (4, 6),
        "haiku" => version >= (5, 5),
        "fable" => true,
        _ => false,
    }
}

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
async fn message_content(text: &str, images: &[PathBuf]) -> Result<Value, AgentError> {
    if images.is_empty() {
        return Ok(text.into());
    }
    let mut content = Vec::new();
    for path in images {
        content.push(image_block(path).await?);
    }
    if !text.trim().is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    Ok(content.into())
}

fn user_message(content: Value, id: &str) -> Value {
    json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
        "session_id": "",
        "uuid": id,
    })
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
        Taken::Idle(mut kept) => {
            let elsewhere = kept.went_on_elsewhere();
            let has_commands = kept.process.watch.has_commands();
            // Otherwise it would not even ask before it changes something.
            let can_plan = kept.process.asks_for_all || access != Access::Plan;
            if !elsewhere
                && can_plan
                && kept.launch.differs_only_in_choice(launch, has_commands)
                && change(&mut kept.process, &kept.launch.choice, &launch.choice).await
            {
                return Ok((kept.process, Some(kept.hold)));
            }
            kept.process.watch.why_ended = if elsewhere {
                "The chat went on in another window."
            } else if !can_plan {
                "Claude Code had to start afresh to only plan."
            } else {
                "Claude Code had to start afresh."
            };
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

/// Has a program that waits go on with another model, effort or access. That is far faster than a new
/// start, and what Claude has left running goes on. `false`: the program must not be used.
async fn change(process: &mut Process, old: &Choice, new: &Choice) -> bool {
    if old == new {
        return true;
    }
    let mut open = BTreeSet::new();
    let mode = json!({"subtype": "set_permission_mode", "mode": new.mode});
    // The old model may not know this one, so the model comes first then.
    let mode_last = new.mode == OWN_CHECK && old.model != new.model;
    if old.mode != new.mode && !mode_last {
        open.insert(process.request(mode.clone()));
    }
    let mut to_model = None;
    if old.model != new.model {
        let Some(model) = &new.model else {
            return false;
        };
        let id = process.request(json!({"subtype": "set_model", "model": model}));
        open.insert(id.clone());
        to_model = Some((id, String::new()));
    }
    if old.mode != new.mode && mode_last {
        open.insert(process.request(mode));
    }
    if old.effort != new.effort {
        // `null` is the model's own.
        let settings = json!({"effortLevel": new.effort});
        let wish = json!({"subtype": "apply_flag_settings", "settings": settings});
        open.insert(process.request(wish));
    }
    // Older versions do not know it, and then nobody knows what became of the rest.
    let look = process.request(json!({"subtype": "get_settings"}));
    let answers = async {
        while let Some(message) = process.next().await {
            let answer = &message["response"];
            let id = answer["request_id"].as_str().unwrap_or_default();
            if message["type"] != "control_response" {
                process.refuse_request(&message);
            } else if id == look {
                let is = |name: &str, wanted: Option<&str>| {
                    wanted.is_none() || answer["response"]["applied"][name].as_str() == wanted
                };
                let model = to_model.as_ref().map(|(_, name)| name.as_str());
                return open.is_empty()
                    && is("model", model)
                    && is("effort", new.effort.as_deref());
            } else if open.remove(id) {
                if answer["subtype"] != "success" {
                    return false;
                }
                if let Some((_, name)) = to_model.as_mut().filter(|(asked, _)| asked == id) {
                    // Claude's own name for it, for example of "opus".
                    let model = answer["response"]["model"].as_str();
                    *name = model.unwrap_or_default().to_string();
                }
            }
        }
        false
    };
    let answers = tokio::time::timeout(CHANGE_LIMIT, answers).await;
    answers.unwrap_or(false)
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
    let mut args = launch.all_args();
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
    let refused = match &started {
        // Claude Code refuses full access to the administrator of a Unix system.
        Err(AgentError::Failed(why)) if access == Access::FullAuto => {
            why.contains("with root").then_some(FULL_ACCESS)
        }
        // A version from before that.
        Err(AgentError::Failed(why)) if access == Access::Auto => {
            why.contains("permission-mode").then_some(OWN_CHECK)
        }
        _ => None,
    };
    let Some(refused) = refused else {
        return started;
    };
    // It then asks before commands instead.
    for arg in &mut args {
        if arg == refused {
            *arg = EDITS_ONLY.to_string();
        }
    }
    start_with(launch, &args).await
}

async fn start_with(launch: &Launch, args: &[String]) -> Result<Process, AgentError> {
    let mut process = Process::spawn(&launch.program, args, &launch.cwd).await?;
    process.asks_for_all = args.iter().all(|arg| arg != FULL_ACCESS);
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

/// Never without a time.
async fn reached(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// `all`: also what waits for the end of this turn.
fn interrupt(all: bool) -> Value {
    json!({"subtype": "interrupt", "cancel_queued": all})
}

/// A message that Claude got during the turn.
struct Handed {
    /// Mirk's own id.
    id: String,
    /// Claude repeats this one.
    uuid: String,
    is_read: bool,
    /// Claude has answered it, or never will.
    is_over: bool,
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
    /// Claude has made the plan, and the turn ends with it.
    plan: Option<String>,
    /// Open approvals by request id.
    open: BTreeMap<String, Ask>,
    /// The kind of error in Claude's last message; empty when there was none.
    error_kind: String,
    /// Commands without a result yet, by the id of their step.
    commands: BTreeMap<String, String>,
    /// Steps without a result yet that change a file.
    edits: BTreeSet<String>,
    /// Steps without a result yet, and how those of them ended whose task is over already.
    begun: BTreeSet<String>,
    ended: BTreeMap<String, StepNews>,
    /// Steps that go on in the background after their result.
    background: BTreeSet<String>,
    /// The steps of tasks in the background, by the id of the task.
    tasks: BTreeMap<String, String>,
    /// Steps that were not allowed.
    refused: BTreeSet<String>,
    /// Titles of new tasks whose id is not known yet, by the id of their step.
    new_tasks: BTreeMap<String, String>,
    /// Claude has shown that it got the message.
    arrived: bool,
    /// Until when Claude may end by itself after Stop.
    stopping: Option<Instant>,
    /// What Claude's last request had in mind, with its answer.
    context: u64,
    said: Vec<Handed>,
    /// Messages that came before it was known whether Claude tells what becomes of them.
    early: Vec<(Said, oneshot::Sender<bool>)>,
    /// Whether Claude tells what becomes of each message. Without that, none is handed over during a
    /// turn. `None`: not known yet.
    tells_fates: Option<bool>,
    /// The message of the turn has its answer. A later one may still wait for its own.
    is_answered: bool,
    /// What the answers so far have used.
    used: Option<MorseUsage>,
    /// Until when Claude has to begin with a message that is still to be answered, or with the news
    /// of a helper.
    next_turn_until: Option<Instant>,
    /// When the last message of the program came.
    heard: Instant,
    /// Claude has ended a turn and not begun another one.
    is_idle: bool,
    /// A helper has ended, and Claude has not gone on with its news yet.
    has_helper_news: bool,
    /// Whether the last request to the model has these news in it. `None`: this version does not
    /// tell when it sends one.
    asks_with_news: Option<bool>,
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
    /// The program may do what the person did not allow, so it has no time left.
    Forbid(AgentError),
    /// The program has ended by itself.
    Gone,
}

impl Running {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<TurnCommand>) -> TurnResult {
        let mut steered = true;
        let end = loop {
            let (stop_at, next_turn_until) = (self.stopping, self.next_turn_until);
            let is_waiting = self.is_idle && self.is_answered && self.open.is_empty();
            let silent = is_waiting.then(|| self.heard + HELPER_SILENCE);
            tokio::select! {
                message = self.process.next() => match message {
                    None => break End::Gone,
                    Some(message) => {
                        self.heard = Instant::now();
                        if let Some(end) = self.on_message(&message).await {
                            break end;
                        }
                    }
                },
                command = commands.recv(), if steered => match command {
                    None => steered = false,
                    Some(TurnCommand::Stop) => if let Some(end) = self.stop().await {
                        break end;
                    },
                    Some(TurnCommand::Say { said, done }) => self.say(said, done).await,
                    Some(TurnCommand::Decide { approval_id, decision, done }) => {
                        self.decide(approval_id, decision, done).await;
                    }
                },
                () = self.answer.live.due() => {
                    let text = self.answer.live.flush();
                    self.show(text).await;
                }
                () = reached(stop_at) => break End::Kill,
                () = reached(next_turn_until.or(silent)) => {
                    if next_turn_until.is_some() && self.is_over() && self.waits_for_helper() {
                        // Those were news for another helper: it goes on, and Claude does not.
                        (self.next_turn_until, self.has_helper_news) = (None, false);
                        continue;
                    }
                    let why = next_turn_until.map_or(SILENT_HELPER, |_| "");
                    self.give_up_helpers();
                    let outcome = Ok(self.answered(why));
                    break if self.is_over() {
                        End::Ready(outcome)
                    } else {
                        // This program must not come back to the message: it is sent again.
                        End::Close(outcome)
                    };
                }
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
        let watch = &mut self.process.watch;
        watch.is_working = false;
        let (result, time) = match end {
            // Mirk could not see that somebody goes on with the session on the other computer.
            End::Ready(result) if crate::ssh::is_address(&self.launch.program) => {
                watch.why_ended = "On a connected computer it ends with the answer.";
                (result, Duration::ZERO)
            }
            End::Ready(result) => (result, IDLE_TIME),
            End::Close(result) => {
                watch.why_ended = "Claude Code had to start afresh.";
                (result, Duration::ZERO)
            }
            End::Kill => {
                watch.why_ended = "Claude Code did not react to Stop, so it was closed.";
                let stopped = self.outcome("", TurnStatus::Stopped, None);
                self.process.kill().await;
                return Ok(stopped);
            }
            End::Forbid(why) => {
                watch.why_ended = "Claude Code was closed, because it did not only plan.";
                self.process.kill().await;
                return Err(why);
            }
            End::Gone => {
                // Then only a helper was still at work, or Claude wrote about its news.
                let is_done = self.is_over();
                let used = self.used.take().filter(|_| is_done);
                let stopped = self.outcome("", TurnStatus::Stopped, used);
                let (status, errors) = self.process.ended().await;
                if self.stopping.is_some() {
                    return Ok(stopped);
                }
                let why = errors.ended_message(AgentKind::Claude, status);
                if is_done {
                    let status = TurnStatus::Completed;
                    return Ok(with_note(TurnOutcome { status, ..stopped }, &why));
                }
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
        if pool::begins_turn(message) {
            self.next_turn_until = None;
            self.is_idle = false;
        }
        match message["type"].as_str()? {
            "system" if self.access == Access::Plan && begins_work(message) => {
                let why = "Claude Code did not go into plan mode, so Mirk stopped it. Turn Plan \
                           first off, or choose another model.";
                return Some(End::Forbid(AgentError::Failed(why.to_string())));
            }
            "system" => self.on_system(message).await,
            "stream_event" => {
                self.arrived = true;
                // Helpers of Claude write for Claude, not for the person.
                if own {
                    self.begins_without_fates();
                    if message["event"]["type"] == "message_start" {
                        // News that came after the request are answered in a turn of their own.
                        self.has_helper_news &= self.asks_with_news == Some(false);
                    }
                    let event = self.answer.stream(&message["event"]);
                    self.show(event).await;
                }
            }
            "assistant" => {
                if own {
                    self.begins_without_fates();
                }
                self.on_assistant(message, own).await;
            }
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
                self.tells_fates = Some(true);
                for (said, done) in std::mem::take(&mut self.early) {
                    self.say(said, done).await;
                }
            }
            "command_lifecycle" => {
                let uuid = message["command_uuid"].as_str()?;
                let at = self.said.iter().position(|said| said.uuid == uuid)?;
                match message["state"].as_str()? {
                    "started" => self.read(at).await,
                    "completed" | "cancelled" | "discarded" | "refused" => {
                        self.said[at].is_over = true;
                        // Stopped before Claude began with it: no result follows here either.
                        if self.stopping.is_some() && self.is_idle && self.is_over() {
                            return Some(self.stopped());
                        }
                    }
                    _ => {}
                }
            }
            // Another computer may be signed in to another account.
            "rate_limit_event" if !crate::ssh::is_address(&self.launch.program) => {
                crate::usage::note_claude_limits(&message["rate_limit_info"]);
            }
            "result" => return self.on_turn_end(message).await,
            _ => {}
        }
        None
    }

    async fn on_system(&mut self, message: &Value) {
        if message["subtype"] == "task_notification" {
            self.task_ends(message).await;
        }
        match message["subtype"].as_str().unwrap_or_default() {
            "init" => {
                self.arrived = true;
                if self.access == Access::Auto && message["permissionMode"] == "default" {
                    // The person's organization or the model does not allow it, and Claude would ask
                    // before every change now.
                    let request = json!({"subtype": "set_permission_mode", "mode": EDITS_ONLY});
                    self.process.request(request);
                }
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
            "task_started" => {
                let id = |field: &str| message[field].as_str().map(str::to_string);
                if let (Some(task), Some(step)) = (id("task_id"), id("tool_use_id")) {
                    self.tasks.insert(task, step);
                }
            }
            "task_progress" if self.is_helper(message) => {
                let what = message["description"].as_str().unwrap_or_default();
                let line = format!("Helper: {}", one_line(what, 120));
                self.emit(AgentEvent::Activity(line)).await;
            }
            "task_notification" if self.is_helper(message) => {
                self.has_helper_news = true;
                self.asks_with_news = self.asks_with_news.map(|_| false);
            }
            "status" if message["status"] == "requesting" => self.asks_with_news = Some(true),
            // The last one is done, and Claude is about to go on.
            "background_tasks_changed"
                if self.is_idle
                    && self.is_answered
                    && !self.waits_for_helper()
                    && self.next_turn_until.is_none() =>
            {
                self.next_turn_until = Some(Instant::now() + NEXT_TURN_LIMIT);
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
                let step = message["tool_use_id"].as_str();
                self.refused.extend(step.map(str::to_string));
                let tool = one_line(message["tool_name"].as_str().unwrap_or_default(), 80);
                self.emit(AgentEvent::Activity(format!("Not allowed: {tool}")))
                    .await;
            }
            _ => {}
        }
    }

    /// The answer begins, and Claude has not said that it began with the message: this version never
    /// tells what becomes of one. Whoever has a further message then keeps it for later.
    fn begins_without_fates(&mut self) {
        if self.tells_fates.is_none() {
            self.tells_fates = Some(false);
            self.early.clear();
        }
    }

    fn is_helper(&self, message: &Value) -> bool {
        let mut helpers = self.process.watch.helpers().iter();
        helpers.any(|id| message["task_id"] == id.as_str())
    }

    /// Every message has its answer.
    fn is_over(&self) -> bool {
        self.is_answered && self.said.iter().all(|said| said.is_over)
    }

    /// Claude goes on by itself when it is done.
    fn waits_for_helper(&self) -> bool {
        !self.process.watch.helpers().is_empty()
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
            let what = words::step(tool, &step["input"], &self.launch.cwd);
            if let (Some(id), Some(what)) = (step["id"].as_str(), what) {
                self.begun.insert(id.to_string());
                if step["input"]["run_in_background"] == true {
                    self.background.insert(id.to_string());
                }
                let parent = message["parent_tool_use_id"].as_str();
                let news = StepNews::begins(id, parent, what);
                self.emit(AgentEvent::Step(news)).await;
            }
        }
    }

    /// How a step ended, by its result.
    fn end_of(&mut self, id: &str, result: &Value, is_command: bool) -> StepNews {
        self.begun.remove(id);
        let ended = self.ended.remove(id);
        let (code, text) = words::command_result(result);
        let code_of_command = code.filter(|_| is_command);
        if result["is_error"] == true {
            let is_refusal = [ask::NOT_ALLOWED, ask::CLOSED, ask::ONLY_PLANS]
                .iter()
                .any(|no| text.contains(no));
            if is_refusal || self.refused.contains(id) {
                return StepNews::ends(id, StepState::Refused, None, "");
            }
            if self.stopping.is_some() || words::was_cut_off(&text) {
                return StepNews::ends(id, StepState::Unfinished, None, "");
            }
            let text = match code {
                // The first line says the same.
                Some(_) => text
                    .split_once('\n')
                    .map_or("", |(_, rest)| rest)
                    .to_string(),
                None => text
                    .replace("<tool_use_error>", "")
                    .replace("</tool_use_error>", ""),
            };
            return StepNews::ends(id, StepState::Failed, code_of_command, &text);
        }
        if self.background.contains(id) || words::goes_on(&text) {
            // It can be over before Claude tells that it goes on.
            return ended.unwrap_or_else(|| StepNews::ends(id, StepState::Background, None, ""));
        }
        StepNews::ends(id, StepState::Done, code_of_command, &text)
    }

    /// A task is over. Claude tells this of what goes on in the background, but also of every command and
    /// helper that it waited for: then the result with the output comes after it.
    async fn task_ends(&mut self, message: &Value) {
        let task = message["task_id"].as_str().unwrap_or_default();
        let step = message["tool_use_id"].as_str();
        let Some(step) = step.or(self.tasks.get(task).map(String::as_str)) else {
            return;
        };
        let state = match message["status"].as_str() {
            Some("completed") => StepState::Done,
            Some("failed") => StepState::Failed,
            _ => StepState::Unfinished,
        };
        let said = message["summary"].as_str().unwrap_or_default();
        let news = StepNews::ends(step, state, words::code_in_summary(said), said);
        if self.begun.contains(step) {
            self.ended.insert(step.to_string(), news);
        } else {
            self.emit(AgentEvent::Step(news)).await;
        }
    }

    /// What Claude's tools answered. Of interest are the ends of the steps and the ids of new tasks.
    async fn on_results(&mut self, message: &Value) {
        for result in blocks(message, "tool_result") {
            let id = result["tool_use_id"].as_str().unwrap_or_default();
            let command = self.commands.remove(id);
            let is_command = command.is_some();
            if let Some(command) = command {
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
            let news = self.end_of(id, result, is_command);
            self.emit(AgentEvent::Step(news)).await;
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
        } else if let Some(while_planning) = self.while_planning(&request["tool_name"], &ask) {
            match while_planning {
                WhilePlanning::Answer(answer) => self.process.respond(id, answer),
                WhilePlanning::Ends(plan) => {
                    self.plan = Some(plan);
                    self.open.insert(id.to_string(), ask);
                    self.stop().await;
                }
            }
        } else {
            self.open.insert(id.to_string(), ask);
            self.emit(AgentEvent::Approval(approval)).await;
        }
    }

    /// What Mirk itself says to a tool that Claude wants to use while it only plans. `None`: the
    /// person decides.
    fn while_planning(&mut self, tool: &Value, ask: &Ask) -> Option<WhilePlanning> {
        if self.access != Access::Plan {
            return None;
        }
        let answer = match tool.as_str()? {
            "ExitPlanMode" => {
                let plan = ask.plan().unwrap_or_else(|| self.answer.finish(""));
                if !plan.trim().is_empty() {
                    return Some(WhilePlanning::Ends(plan));
                }
                ask.refused("Mirk could not read the plan. Write it as your answer.")
            }
            "Edit" | "MultiEdit" | "Write" | "NotebookEdit" if !ask.is_about_a_plan_file() => {
                ask.refused(ask::ONLY_PLANS)
            }
            "Bash" | "PowerShell" => ask.refused(ask::ONLY_PLANS),
            "Edit" | "MultiEdit" | "Write" | "WebSearch" => ask.answer(Decision::Allow).ok()?,
            _ => return None,
        };
        Some(WhilePlanning::Answer(answer))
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
                self.process.asks_for_all &= answer.get("updatedPermissions").is_none();
                self.process.respond(&id, answer);
                self.open.remove(&id);
                // Whoever asked goes on only now.
                self.heard = Instant::now();
                let _ = done.send(Ok(()));
                self.emit(AgentEvent::ApprovalGone(id)).await;
            }
            Err(why) => {
                let _ = done.send(Err(AgentError::Failed(why.to_string())));
            }
        }
    }

    async fn stop(&mut self) -> Option<End> {
        if self.stopping.is_some() {
            return None;
        }
        self.stopping = Some(Instant::now() + STOP_GRACE);
        self.next_turn_until = None;
        self.early.clear();
        for (id, ask) in std::mem::take(&mut self.open) {
            self.process.respond(&id, ask.stopped());
            self.emit(AgentEvent::ApprovalGone(id)).await;
        }
        // Helpers go on when only the answer is stopped.
        self.give_up_helpers();
        if self.is_idle && self.is_over() {
            return Some(self.stopped());
        }
        self.process.request(interrupt(true));
        None
    }

    /// Claude did nothing any more when the person stopped it.
    fn stopped(&mut self) -> End {
        let used = self.used.take();
        End::Ready(Ok(self.outcome("", TurnStatus::Stopped, used)))
    }

    /// Stops the helpers, and nothing waits for them any more, also when one does not react.
    fn give_up_helpers(&mut self) {
        for id in self.process.watch.give_up_helpers() {
            self.process.send(background::stop_request(&id));
        }
    }

    /// Gives Claude a further message. It reads it in this turn, after the steps that run right now,
    /// or answers it in a turn of its own when this one is just ending. Leaving without `done` says
    /// that Claude did not get it.
    async fn say(&mut self, said: Said, done: oneshot::Sender<bool>) {
        if self.said.iter().any(|known| known.id == said.id) {
            let _ = done.send(true);
            return;
        }
        if self.stopping.is_some() {
            return;
        }
        match self.tells_fates {
            Some(true) => {}
            Some(false) => return,
            None => return self.early.push((said, done)),
        }
        let Ok(content) = message_content(&said.text, &said.images).await else {
            return;
        };
        let uuid = uuid::Uuid::new_v4().to_string();
        self.process.send(user_message(content, &uuid));
        self.said.push(Handed {
            id: said.id,
            uuid,
            is_read: false,
            is_over: false,
        });
        let _ = done.send(true);
    }

    async fn read(&mut self, at: usize) {
        let said = &mut self.said[at];
        if !std::mem::replace(&mut said.is_read, true) {
            let id = said.id.clone();
            self.emit(AgentEvent::Read(id)).await;
        }
    }

    /// Claude has ended a turn. That is the end of Mirk's turn too when every message has its
    /// answer.
    async fn on_turn_end(&mut self, result: &Value) -> Option<End> {
        let lists = |uuid: &str| {
            let ids = result["user_message_uuids"].as_array();
            result["user_message_uuid"] == uuid
                || ids.is_some_and(|ids| ids.iter().any(|id| id == uuid))
        };
        let answers_this = self.is_ours(result);
        // Claude went on by itself, because a helper is done.
        let goes_on =
            self.is_answered && !matches!(result["origin"]["kind"].as_str(), None | Some("human"));
        self.is_answered |= answers_this;
        let answered: Vec<usize> = (0..self.said.len())
            .filter(|at| lists(&self.said[*at].uuid))
            .collect();
        for at in &answered {
            self.read(*at).await;
            self.said[*at].is_over = true;
        }
        let is_waited_for = !self.is_answered || self.said.iter().any(|said| !said.is_over);
        if !answers_this && answered.is_empty() && !goes_on {
            if self.stopping.is_none() && is_waited_for && self.is_answered {
                self.next_turn_until = Some(Instant::now() + NEXT_TURN_LIMIT);
            }
            return None;
        }
        self.is_idle = true;
        // A helper takes as long as it takes; everything else begins at once.
        let begins_soon = self.has_helper_news || (is_waited_for && self.is_answered);
        let is_waited_for = is_waited_for || begins_soon || self.waits_for_helper();
        if self.stopping.is_none() && begins_soon {
            self.next_turn_until = Some(Instant::now() + NEXT_TURN_LIMIT);
        }
        let had_answer = self.used.is_some();
        match self.on_result(result) {
            End::Ready(end) if is_waited_for && self.stopping.is_none() => {
                let text = result["result"].as_str().unwrap_or_default();
                if let Some(event) = self.answer.goes_on(text) {
                    self.emit(event).await;
                }
                let used = end.ok().and_then(|outcome| outcome.usage);
                self.used = Some(self.with_earlier(used));
                None
            }
            End::Ready(Ok(outcome)) => {
                let usage = match outcome.usage {
                    None if !had_answer => None,
                    usage => Some(self.with_earlier(usage)),
                };
                Some(End::Ready(Ok(TurnOutcome { usage, ..outcome })))
            }
            // The first message has its answer, so only the later one has failed.
            End::Close(Err(why)) if had_answer => {
                Some(End::Close(Ok(self.answered(&why.to_string()))))
            }
            end => Some(end),
        }
    }

    /// The answer as it is, with a word about what is missing.
    fn answered(&mut self, why: &str) -> TurnOutcome {
        let used = self.used.take();
        with_note(self.outcome("", TurnStatus::Completed, used), why)
    }

    /// What this answer and those before it have used.
    fn with_earlier(&mut self, usage: Option<MorseUsage>) -> MorseUsage {
        let (before, now) = (
            self.used.take().unwrap_or_default(),
            usage.unwrap_or_default(),
        );
        MorseUsage {
            requests: before.requests + now.requests,
            prompt_tokens: before.prompt_tokens + now.prompt_tokens,
            cached_tokens: before.cached_tokens + now.cached_tokens,
            completion_tokens: before.completion_tokens + now.completion_tokens,
            context_tokens: now.context_tokens.max(self.context),
            cost: now.cost,
        }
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
        let reply = self.answer.finish(result);
        // Mirk stopped the turn because the plan was there.
        let plan = self.plan.take().map(|plan| Proposal::new(&plan, &reply));
        let status = plan.as_ref().map_or(status, |_| TurnStatus::Completed);
        TurnOutcome {
            reply: plan.as_ref().map_or(reply, |plan| plan.plan.clone()),
            session_id: self.session_id.clone().or_else(|| {
                // Stopped before Claude named it; the message is in no other session.
                let hold = self.hold.as_ref();
                hold.map(|hold| hold.id().to_string())
            }),
            status,
            usage,
            plan,
        }
    }
}

enum WhilePlanning {
    Answer(Value),
    /// The turn ends with this plan. The person decides later, maybe after days.
    Ends(String),
}

/// Whether Claude says at the beginning of a turn that it does more than plan.
fn begins_work(message: &Value) -> bool {
    let mode = message["permissionMode"].as_str();
    message["subtype"] == "init" && mode.is_some_and(|mode| mode != ONLY_PLANS)
}

fn with_note(mut outcome: TurnOutcome, why: &str) -> TurnOutcome {
    if !why.is_empty() {
        outcome.reply = format!("{}\n\n> {why}", outcome.reply).trim().to_string();
    }
    outcome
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
