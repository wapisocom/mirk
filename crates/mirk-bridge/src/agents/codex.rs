//! Codex through `codex app-server --stdio`: live text, approvals during a turn, a real Stop, and
//! the same sessions as the person's own Codex.

use super::codex_approvals::{self as approvals, short_path, Ask};
use super::codex_server::{self as server, Server, QUICK};
use super::last_list::{self, FolderStamp};
use super::rpc::{Incoming, RpcError};
use super::{child, LiveText, TurnCommand, EVENT_BUFFER};
use super::{
    Access, AgentError, AgentEvent, AgentKind, Decision, EndedCommand, Said, SessionInfo,
    SessionState, StepNews, StepWhat, Turn, TurnHandle, TurnOutcome, TurnRequest, TurnStatus,
};
use crate::morse_agent::MorseUsage;
use crate::session_importer::{is_remote_codex_originator, redact_sensitive_text};
use mirk_core::planning::Proposal;
use mirk_core::steps::{StepKind, StepState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Opening a session can start the person's MCP servers.
const OPEN_LIMIT: Duration = Duration::from_secs(120);
/// `turn/start` answers at once; the work follows as messages.
const SEND_LIMIT: Duration = Duration::from_secs(60);
/// How long Codex may take to stop a turn.
const STOP_LIMIT: Duration = Duration::from_secs(15);
/// How long Mirk waits for a turn that Codex did not confirm in time, to stop it.
const LATE_TURN_LIMIT: Duration = Duration::from_secs(2 * 60);
const MAX_LISTED: usize = 300;

pub(super) async fn start_turn(req: TurnRequest) -> Result<Turn, AgentError> {
    let program = child::find_program(AgentKind::Codex, req.program.clone()).await?;
    let server = server::connect_signed_in(&program).await?;
    let Opened {
        place,
        incoming,
        setup,
        reviewer,
    } = open_thread(&server, &req, summary_limit(&req, &program)).await?;
    let (handle, commands) = TurnHandle::new();
    let (events, receiver) = mpsc::channel(EVENT_BUFFER);
    let session = AgentEvent::Session {
        id: place.thread.clone(),
        forked: req.fork && req.session_id.is_some(),
    };
    // The channel is new, so there is room.
    let _ = events.try_send(session);
    let mut message = turn_params(&place.thread, &req, &setup);
    message["approvalsReviewer"] = reviewer;
    let planning = match req.access {
        Access::Plan => Some(Planning::begin(&server, &req, &setup, &mut message).await),
        _ => {
            // Somebody left the session in this mode: the person in their own Codex, or a crash.
            if setup["collaborationMode"]["mode"] == "plan" {
                message["collaborationMode"] = mode("default", &req, &setup);
            }
            None
        }
    };
    let run = Run {
        place,
        incoming,
        events,
        access: req.access,
        planning,
        project: req.cwd.clone(),
        far: req.program.as_deref().is_some_and(crate::ssh::is_address),
        live: LiveText::default(),
        messages: Vec::new(),
        open: Vec::new(),
        changes: HashMap::new(),
        helpers: HashMap::new(),
        helper_names: HashMap::new(),
        helper_words: HashMap::new(),
        said: Vec::new(),
        early: Vec::new(),
        handing: JoinSet::new(),
        last_activity: String::new(),
        usage: MorseUsage::default(),
        stop_until: None,
        unconfirmed: false,
    };
    let task = tokio::spawn(run.play(message, commands));
    Ok((handle, receiver, task))
}

pub(super) async fn live_sessions(
    program: Option<PathBuf>,
) -> Result<Vec<SessionInfo>, AgentError> {
    let program = child::find_program(AgentKind::Codex, program).await?;
    let chats = FolderStamp::of(server::chats_folder(&program)).await;
    let running = server::running(&program).await;
    if running.is_none() {
        if let Some(answer) = last_list::still_good(&program, chats) {
            return answer;
        }
    }
    let answer = read_sessions(&program, running).await;
    last_list::keep(&program, chats, &answer);
    answer
}

/// Starts the server when none is `running`.
async fn read_sessions(program: &Path, running: Option<Arc<Server>>) -> last_list::Answer {
    let server = match running {
        Some(server) => server,
        None => server::connect(program).await?.0,
    };
    let server = server::Listing::new(server);
    let mut sessions = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let params = json!({
            "limit": 100,
            "cursor": cursor,
            "sortKey": "recency_at",
            "sortDirection": "desc",
            // Empty means all of them; left out would mean only the present one.
            "modelProviders": [],
            "sourceKinds": ["cli", "vscode", "exec", "appServer"],
            "archived": false,
        });
        let page = server.rpc.request("thread/list", params, Some(QUICK)).await;
        let page = page.map_err(server::too_old_or)?;
        let threads = page["data"].as_array().into_iter().flatten();
        sessions.extend(threads.filter_map(session_info));
        cursor = page["nextCursor"].clone();
        if cursor.is_null() || sessions.len() >= MAX_LISTED {
            return Ok(sessions);
        }
    }
}

/// The next chat starts a fresh app-server; see [`super::restart`].
pub(super) async fn restart(program: &Path) {
    server::forget_program(program).await;
    last_list::forget(program);
    if !crate::ssh::is_address(program) {
        crate::usage::forget_codex_limits();
    }
}

fn session_info(thread: &Value) -> Option<SessionInfo> {
    let title = [&thread["name"], &thread["preview"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find_map(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("Untitled chat");
    let status = &thread["status"];
    let waits_for = |flag: &str| {
        let flags = status["activeFlags"].as_array();
        flags.is_some_and(|flags| flags.iter().any(|f| f == flag))
    };
    let state = match status["type"].as_str() {
        Some("active") if waits_for("waitingOnApproval") => SessionState::NeedsApproval,
        Some("active") if waits_for("waitingOnUserInput") => SessionState::NeedsInput,
        Some("active") => SessionState::Working,
        _ => SessionState::Idle,
    };
    let seconds = [&thread["recencyAt"], &thread["updatedAt"]]
        .into_iter()
        .find_map(Value::as_i64);
    Some(SessionInfo {
        kind: AgentKind::Codex,
        id: thread["id"].as_str()?.to_string(),
        title: redact_sensitive_text(&title.chars().take(100).collect::<String>()),
        cwd: thread["cwd"].as_str().map(str::to_string),
        updated_at_ms: seconds.map(|s| s.saturating_mul(1000)),
        state,
        // Codex tells only when somebody tries to continue the session.
        open_elsewhere: false,
        remote: thread["originator"]
            .as_str()
            .is_some_and(is_remote_codex_originator),
    })
}

// ---------------------------------------------------------------------------------------------
// Opening the session

/// Codex's names for what the tool may do: the sandbox, its other name in answers, who decides.
fn access_words(access: Access) -> (&'static str, &'static str, &'static str) {
    match access {
        Access::ReadOnly => ("read-only", "readOnly", "never"),
        Access::Ask => ("read-only", "readOnly", "on-request"),
        // The work that follows goes on in the open session, and on Windows it could not get more
        // access than it was opened with; see `turn_params`.
        Access::Plan => ("workspace-write", "readOnly", "never"),
        // Codex keeps its sandbox. What it asks for beyond that, `approvals::allowed_by` decides.
        Access::AutoEdit | Access::Auto | Access::FullAuto => {
            ("workspace-write", "workspaceWrite", "on-request")
        }
    }
}

const AUTO_REVIEW: &str = "auto_review";

/// Who answers when Codex wants more than its sandbox allows. Only in `Auto` may another model of
/// Codex do it: it lets harmless requests through and refuses the others.
fn reviewer(access: Access) -> &'static str {
    match access {
        Access::Auto => AUTO_REVIEW,
        _ => "user",
    }
}

/// An open session, taken for one turn.
struct Opened {
    place: Place,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    /// Codex's whole answer.
    setup: Value,
    /// See [`reviewer`].
    reviewer: Value,
}

const SUMMARY_LIMIT: &str = "model_auto_compact_token_limit";

/// Codex names the point at which it sums up, not the whole window. It never waits longer than the
/// model allows.
fn summary_limit(req: &TurnRequest, program: &Path) -> Option<u64> {
    let limit = req.context_window? / 100 * 85;
    (!has_own_limit(&server::settings_file(program))).then_some(limit)
}

fn has_own_limit(settings: &Path) -> bool {
    let text = std::fs::read_to_string(settings).unwrap_or_default();
    text.lines()
        .any(|line| line.trim_start().starts_with(SUMMARY_LIMIT))
}

/// Starts, continues or copies a session.
async fn open_thread(
    server: &Arc<Server>,
    req: &TurnRequest,
    summary_limit: Option<u64>,
) -> Result<Opened, AgentError> {
    let (sandbox, _, approval) = access_words(req.access);
    let mut params = json!({
        "cwd": req.cwd.to_string_lossy(),
        "sandbox": sandbox,
        "approvalPolicy": approval,
        "approvalsReviewer": reviewer(req.access),
    });
    if let Some(limit) = summary_limit {
        params["config"] = json!({ SUMMARY_LIMIT: limit });
    }
    let method = match (&req.session_id, req.fork) {
        (None, _) => {
            params["model"] = json!(req.model);
            params["serviceName"] = "mirk".into();
            "thread/start"
        }
        (Some(id), fork) => {
            params["threadId"] = json!(id);
            params["excludeTurns"] = true.into();
            if fork {
                "thread/fork"
            } else {
                "thread/resume"
            }
        }
    };
    let mut taken = None;
    if let Some(id) = req.session_id.as_ref().filter(|_| !req.fork) {
        // Continuing a session with a running turn would put the message into that turn.
        let incoming = server.follow_when_left(id).await;
        let incoming = incoming.ok_or_else(still_working)?;
        taken = Some((Place::new(server.clone(), id.clone()), incoming));
    }
    // A task of its own: when the person stops now, Codex opens the session all the same. It must
    // then be left again, or it stays closed to the person's own Codex.
    let (opened, result) = oneshot::channel();
    let server = server.clone();
    tokio::spawn(async move {
        // Nobody may be waiting any more; dropping the opened session leaves it.
        let _ = opened.send(open(server, method, params, taken).await);
    });
    result.await.unwrap_or_else(|_| Err(not_opened()))
}

/// `taken` is the session to continue.
async fn open(
    server: Arc<Server>,
    method: &str,
    mut params: Value,
    mut taken: Option<(Place, mpsc::UnboundedReceiver<Incoming>)>,
) -> Result<Opened, AgentError> {
    let ask = |params: &Value| {
        let params = params.clone();
        server.rpc.request(method, params, Some(OPEN_LIMIT))
    };
    let mut answer = ask(&params).await;
    let is_unknown = |error: &RpcError| matches!(error, RpcError::Remote { message, .. } if message.contains(AUTO_REVIEW));
    // Some versions know only the person. `Auto` works like `AutoEdit` there.
    if params["approvalsReviewer"] == AUTO_REVIEW && answer.as_ref().is_err_and(is_unknown) {
        params["approvalsReviewer"] = reviewer(Access::AutoEdit).into();
        answer = ask(&params).await;
    }
    let setup = answer.map_err(|error| {
        if let (Some((place, _)), RpcError::Remote { .. }) = (&mut taken, &error) {
            place.not_opened();
        }
        open_error(error)
    })?;
    let thread = setup["thread"]["id"].as_str().ok_or_else(not_opened)?;
    let (place, incoming) = match taken {
        Some(taken) if taken.0.thread == thread => taken,
        _ => {
            let incoming = server.follow(thread).ok_or_else(still_working)?;
            (Place::new(server, thread.to_string()), incoming)
        }
    };
    if setup["thread"]["status"]["type"] == "active" {
        return Err(still_working());
    }
    Ok(Opened {
        place,
        incoming,
        setup,
        reviewer: params["approvalsReviewer"].take(),
    })
}

fn open_error(error: RpcError) -> AgentError {
    match error {
        RpcError::Remote { message, .. } if message.contains("active writer") => AgentError::Busy(
            "This chat is open in another Codex window. Close it there, or continue here with a \
             copy."
                .to_string(),
        ),
        RpcError::Remote { message, .. }
            if [
                "no rollout found",
                "invalid session id",
                "invalid thread id",
            ]
            .iter()
            .any(|why| message.contains(why)) =>
        {
            AgentError::SessionGone("Codex no longer has this chat. Start a new one.".to_string())
        }
        error => server::too_old_or(error).into(),
    }
}

fn not_opened() -> AgentError {
    AgentError::Failed("Codex did not open the chat. Try again.".to_string())
}

fn still_working() -> AgentError {
    AgentError::Busy("Codex is still working on the last message of this chat.".to_string())
}

fn input_of(text: &str, images: &[PathBuf]) -> Vec<Value> {
    let mut input = vec![json!({"type": "text", "text": text, "text_elements": []})];
    let picture = |path: &PathBuf| json!({"type": "localImage", "path": path.to_string_lossy()});
    input.extend(images.iter().map(picture));
    input
}

fn turn_params(thread: &str, req: &TurnRequest, setup: &Value) -> Value {
    let (_, sandbox, approval) = access_words(req.access);
    let mut params = json!({
        "threadId": thread,
        "clientUserMessageId": uuid::Uuid::new_v4().to_string(),
        "input": input_of(&req.prompt, &req.images),
        "cwd": req.cwd.to_string_lossy(),
        "model": req.model,
        "effort": req.effort,
        "approvalPolicy": approval,
    });
    // A session that was used a moment ago is still open in Codex, which then ignores the access
    // asked for while opening it. The person's own settings, such as more folders, count only when
    // nothing has to be replaced.
    //
    // On Windows Codex also answers with less access when its sandbox is not set up. Insisting on
    // more starts that sandbox all the same, and it then changes the permissions of everything in
    // the folder for temporary files, for minutes. There, Codex asks, and Mirk allows the edits.
    let far = req.program.as_deref().is_some_and(crate::ssh::is_address);
    let has = setup["sandbox"]["type"].as_str();
    if has != Some(sandbox) && sandbox == "readOnly" {
        params["sandboxPolicy"] = json!({"type": sandbox, "networkAccess": false});
    } else if has != Some(sandbox) && (!cfg!(windows) || far) {
        params["sandboxPolicy"] = json!({
            "type": sandbox,
            "writableRoots": [],
            "networkAccess": false,
            "excludeTmpdirEnvVar": false,
            "excludeSlashTmp": false,
        });
    }
    params
}

/// Codex's own way of working. `null` as instructions are those of the mode.
fn mode(name: &str, req: &TurnRequest, setup: &Value) -> Value {
    let model = req
        .model
        .as_ref()
        .map_or(setup["model"].clone(), |m| json!(m));
    let settings = json!({
        "model": model,
        "reasoning_effort": req.effort,
        "developer_instructions": null,
    });
    json!({"mode": name, "settings": settings})
}

/// A turn that only makes a plan.
struct Planning {
    /// Whether Codex itself says what the plan is.
    has_mode: bool,
    plan: Option<String>,
    /// Access and mode of a turn stay for the next ones, so this puts them back.
    back: Value,
}

impl Planning {
    async fn begin(server: &Server, req: &TurnRequest, setup: &Value, message: &mut Value) -> Self {
        let has_mode = server.has_plan_mode().await;
        let mut back = json!({"threadId": message["threadId"], "sandboxPolicy": setup["sandbox"]});
        if has_mode {
            message["collaborationMode"] = mode("plan", req, setup);
            back["collaborationMode"] = mode("default", req, setup);
        } else if let Some(text) = message["input"][0].get_mut("text") {
            let note = mirk_core::planning::BETWEEN_LINES;
            *text = format!("{}\n\n{note}", text.as_str().unwrap_or_default()).into();
        }
        Self {
            has_mode,
            plan: None,
            back,
        }
    }

    fn found(self, reply: &str) -> Option<Proposal> {
        match self.has_mode {
            true => {
                let plan = self.plan.filter(|plan| !plan.trim().is_empty());
                plan.map(|plan| Proposal::new(&plan, reply))
            }
            false => mirk_core::planning::plan_in(reply),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The running turn

/// The turn's hold on its session. However the turn ends, Codex must not go on unseen.
struct Place {
    server: Arc<Server>,
    thread: String,
    /// The running turn.
    turn: Option<String>,
    left: bool,
}

impl Place {
    fn new(server: Arc<Server>, thread: String) -> Self {
        Self {
            server,
            thread,
            turn: None,
            left: false,
        }
    }

    /// Codex refused to open the session.
    fn not_opened(&mut self) {
        self.server.not_opened(&self.thread);
        self.left = true;
    }

    /// Waits, so that a next turn finds the session free.
    async fn leave(&mut self) {
        self.server.unfollow(&self.thread).await;
        self.left = true;
    }
}

impl Drop for Place {
    /// Only when opening or the turn was given up in the middle.
    fn drop(&mut self) {
        let (false, Ok(runtime)) = (self.left, tokio::runtime::Handle::try_current()) else {
            return;
        };
        let (server, thread) = (self.server.clone(), self.thread.clone());
        let turn = self.turn.take();
        server.will_unfollow(&thread);
        runtime.spawn(async move {
            if let Some(turn) = turn {
                interrupt(&server, &thread, &turn).await;
            }
            server.unfollow(&thread).await;
        });
    }
}

async fn interrupt(server: &Server, thread: &str, turn: &str) {
    let params = json!({"threadId": thread, "turnId": turn});
    // It fails when the turn has just ended, which is as good.
    let _ = server
        .rpc
        .request("turn/interrupt", params, Some(STOP_LIMIT))
        .await;
}

struct OpenAsk {
    /// The id for the person's answer.
    id: String,
    /// Codex's own id.
    request: Value,
    ask: Ask,
    can_allow_session: bool,
}

/// A message that Codex got during the turn.
struct Handed {
    /// Mirk's own id.
    id: String,
    /// Codex repeats this one.
    client_id: String,
    text: String,
    state: Reading,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    Waits,
    /// It is part of the chat now. When nothing follows any more, no model has seen it.
    Recorded,
    Read,
}

/// The id of the message, what Codex says to it, and who wants to know.
type HandedOver = (String, Result<Value, RpcError>, oneshot::Sender<bool>);

struct Run {
    place: Place,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    events: mpsc::Sender<AgentEvent>,
    access: Access,
    planning: Option<Planning>,
    project: PathBuf,
    /// Codex runs on another computer, whose files Mirk cannot look at.
    far: bool,
    live: LiveText,
    /// What Codex wrote so far: item id and text.
    messages: Vec<(String, String)>,
    open: Vec<OpenAsk>,
    /// The file changes that were announced, by item. The request to allow them only has the id.
    changes: HashMap<String, Value>,
    /// Running turns of helper agents by their thread.
    helpers: HashMap<String, String>,
    /// The helpers that have a step, by their thread, and whether its title says what they do.
    helper_names: HashMap<String, bool>,
    /// The last message of each of them. It is what the helper returns.
    helper_words: HashMap<String, String>,
    said: Vec<Handed>,
    /// Messages that came before Codex had begun the turn.
    early: Vec<(Said, oneshot::Sender<bool>)>,
    handing: JoinSet<HandedOver>,
    last_activity: String,
    usage: MorseUsage,
    /// Set once the person pressed Stop.
    stop_until: Option<Instant>,
    /// Codex may still begin the turn, but did not say so in time.
    unconfirmed: bool,
}

/// Stops a turn that begins only after Mirk has given up waiting for it.
async fn stop_late_turn(mut place: Place, mut incoming: mpsc::UnboundedReceiver<Incoming>) {
    let begins = async {
        while let Some(message) = incoming.recv().await {
            match message {
                Incoming::Notification { method, params }
                    if method == "turn/started" && params["threadId"] == place.thread.as_str() =>
                {
                    return params["turn"]["id"].as_str().map(str::to_string);
                }
                Incoming::Notification { .. } => {}
                Incoming::Request { id, method, .. } => place.server.rpc.refuse(id, &method),
                Incoming::Closed(_) => return None,
            }
        }
        None
    };
    let turn = tokio::time::timeout(LATE_TURN_LIMIT, begins).await;
    if let Ok(Some(turn)) = turn {
        interrupt(&place.server, &place.thread, &turn).await;
    }
    place.leave().await;
}

impl Run {
    async fn play(
        mut self,
        message: Value,
        commands: mpsc::UnboundedReceiver<TurnCommand>,
    ) -> Result<TurnOutcome, AgentError> {
        let status = self.follow_turn(message, commands).await;
        if let Some(event) = self.live.flush() {
            self.emit(event).await;
        }
        for ask in std::mem::take(&mut self.open) {
            self.emit(AgentEvent::ApprovalGone(ask.id)).await;
        }
        let (server, thread) = (self.place.server.clone(), self.place.thread.clone());
        if let Some(planning) = &self.planning {
            let method = "thread/settings/update";
            // If it fails, the next turn leaves the mode by itself.
            let back = server
                .rpc
                .request(method, planning.back.clone(), Some(QUICK));
            let _ = back.await;
        }
        if self.unconfirmed {
            tokio::spawn(stop_late_turn(self.place, self.incoming));
        } else {
            self.place.leave().await;
        }
        if matches!(status, Err(AgentError::NotSignedIn(_))) {
            server::forget(&server).await;
        }
        let status = status?;
        let reply = self.live.text().trim().to_string();
        let planning = self.planning.filter(|_| status == TurnStatus::Completed);
        let plan = planning.and_then(|planning| planning.found(&reply));
        Ok(TurnOutcome {
            status,
            reply: plan.as_ref().map_or(reply, |plan| plan.plan.clone()),
            session_id: Some(thread),
            usage: (self.usage.requests > 0).then_some(self.usage),
            plan,
        })
    }

    async fn follow_turn(
        &mut self,
        message: Value,
        mut commands: mpsc::UnboundedReceiver<TurnCommand>,
    ) -> Result<TurnStatus, AgentError> {
        let rpc = self.place.server.rpc.clone();
        let started = rpc.request("turn/start", message, Some(SEND_LIMIT));
        tokio::pin!(started);
        let mut confirmed = false;
        let mut has_handle = true;
        loop {
            tokio::select! {
                // What Codex sends after its answer needs the id of the turn from it.
                biased;
                answer = &mut started, if !confirmed => match answer {
                    Ok(answer) => {
                        confirmed = true;
                        if let Some(turn) = answer["turn"]["id"].as_str() {
                            self.began(turn);
                        }
                    }
                    Err(error @ RpcError::TimedOut { .. }) if self.place.turn.is_none() => {
                        self.unconfirmed = true;
                        return Err(error.while_sending());
                    }
                    // The turn has begun without it.
                    Err(RpcError::TimedOut { .. }) => confirmed = true,
                    Err(_) if self.stop_until.is_some() => return Ok(TurnStatus::Stopped),
                    Err(error) => return Err(error.while_sending()),
                },
                command = commands.recv(), if has_handle => match command {
                    Some(TurnCommand::Decide { approval_id, decision, done }) => {
                        // Without an answer the approval counts as gone.
                        if let Some(result) = self.decide(&approval_id, &decision).await {
                            let _ = done.send(result);
                        }
                    }
                    Some(TurnCommand::Say { said, done }) => self.say(said, done),
                    Some(TurnCommand::Stop) => self.stop().await,
                    None => has_handle = false,
                },
                Some(Ok((id, answer, done))) = self.handing.join_next() => {
                    let _ = done.send(self.is_handed_over(&id, &answer));
                }
                () = tokio::time::sleep_until(self.stop_until.unwrap_or_else(Instant::now)),
                    if self.stop_until.is_some() =>
                {
                    return self.force_stop();
                }
                () = self.live.due() => {
                    if let Some(event) = self.live.flush() {
                        self.emit(event).await;
                    }
                }
                message = self.incoming.recv() => {
                    let lost = || Incoming::Closed("Codex is no longer running.".to_string());
                    if let Some(end) = self.receive(message.unwrap_or_else(lost)).await {
                        self.place.turn = None;
                        return end;
                    }
                }
            }
        }
    }

    /// Codex told the id of the turn, in its answer or in the message about its beginning.
    fn began(&mut self, turn: &str) {
        if self.place.turn.is_none() {
            self.place.turn = Some(turn.to_string());
            if self.stop_until.is_some() {
                self.interrupt(self.place.thread.clone(), turn.to_string());
            }
            for (said, done) in std::mem::take(&mut self.early) {
                self.say(said, done);
            }
        }
    }

    /// Adds a message to the running turn. Leaving without `done` says that Codex did not get it.
    fn say(&mut self, said: Said, done: oneshot::Sender<bool>) {
        if self.said.iter().any(|known| known.id == said.id) {
            let _ = done.send(true);
            return;
        }
        if self.stop_until.is_some() {
            return;
        }
        let Some(turn) = &self.place.turn else {
            self.early.push((said, done));
            return;
        };
        let client_id = uuid::Uuid::new_v4().to_string();
        let params = json!({
            "threadId": self.place.thread,
            "expectedTurnId": turn,
            "clientUserMessageId": client_id,
            "input": input_of(&said.text, &said.images),
        });
        let id = said.id.clone();
        self.said.push(Handed {
            id: said.id,
            client_id,
            text: said.text,
            state: Reading::Waits,
        });
        let rpc = self.place.server.rpc.clone();
        self.handing.spawn(async move {
            let answer = rpc.request("turn/steer", params, Some(SEND_LIMIT)).await;
            (id, answer, done)
        });
    }

    fn is_handed_over(&mut self, id: &str, answer: &Result<Value, RpcError>) -> bool {
        // Without an answer nobody knows, and the end of the turn will tell.
        let is_refused = matches!(answer, Err(error) if !error.maybe_sent());
        if is_refused {
            // The turn is just ending, or it is of a kind that takes no messages.
            self.said.retain(|known| known.id != id);
        }
        !is_refused
    }

    /// A message of the person is part of the chat now.
    fn recorded(&mut self, item: &Value) {
        let client_id = item["clientId"].as_str();
        let parts = item["content"].as_array().into_iter().flatten();
        let text: String = parts.filter_map(|part| part["text"].as_str()).collect();
        let is_it = |said: &&mut Handed| {
            said.state == Reading::Waits
                && client_id.map_or(said.text == text, |id| id == said.client_id)
        };
        if let Some(said) = self.said.iter_mut().find(is_it) {
            said.state = Reading::Recorded;
        }
    }

    /// The model has begun something new, so it has seen all that was in the chat.
    async fn goes_on(&mut self) {
        let recorded = |said: &&mut Handed| said.state == Reading::Recorded;
        while let Some(said) = self.said.iter_mut().find(recorded) {
            said.state = Reading::Read;
            let id = said.id.clone();
            self.emit_after_text(AgentEvent::Read(id)).await;
        }
    }

    fn interrupt(&self, thread: String, turn: String) {
        let server = self.place.server.clone();
        tokio::spawn(async move { interrupt(&server, &thread, &turn).await });
    }

    /// Text and activity may be left out when nobody reads them; the reply has all of the text.
    async fn emit(&self, event: AgentEvent) {
        if matches!(event, AgentEvent::Text(_) | AgentEvent::Activity(_)) {
            let _ = self.events.try_send(event);
        } else {
            let _ = self.events.send(event).await;
        }
    }

    /// Sends the text written so far first, so that the order stays right.
    async fn emit_after_text(&mut self, event: AgentEvent) {
        if let Some(text) = self.live.flush() {
            self.emit(text).await;
        }
        self.emit(event).await;
    }

    async fn show_activity(&mut self, line: String) {
        if line != self.last_activity {
            self.last_activity.clone_from(&line);
            self.emit_after_text(AgentEvent::Activity(line)).await;
        }
    }

    /// Handles one message. `Some` is the end of the turn.
    async fn receive(&mut self, message: Incoming) -> Option<Result<TurnStatus, AgentError>> {
        match message {
            Incoming::Request { id, method, params } => {
                self.asked(id, &method, &params).await;
                None
            }
            Incoming::Notification { method, params } => self.told(&method, &params).await,
            Incoming::Closed(why) => Some(if self.stop_until.is_some() {
                Ok(TurnStatus::Stopped)
            } else {
                Err(AgentError::MaybeSent(format!(
                    "{why} Your message had arrived, so Mirk does not send it again. Codex may \
                     have done a part of the work."
                )))
            }),
        }
    }

    async fn told(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Option<Result<TurnStatus, AgentError>> {
        let thread = params["threadId"].as_str().unwrap_or_default();
        let own = thread == self.place.thread;
        let item = &params["item"];
        match method {
            "item/started" | "item/completed" if own && item["type"] == "userMessage" => {
                self.recorded(item);
            }
            "item/agentMessage/delta" | "item/plan/delta" if own => {
                self.goes_on().await;
                let id = params["itemId"].as_str().unwrap_or_default();
                self.add_text(id, params["delta"].as_str().unwrap_or_default())
                    .await;
            }
            "item/started" | "item/completed" => {
                let done = method == "item/completed";
                if own && !done {
                    self.goes_on().await;
                }
                match item["type"].as_str() {
                    Some("agentMessage") if own && done => self.set_text(item).await,
                    Some("plan") => {
                        if own && done {
                            self.set_text(item).await;
                            self.note_plan(item);
                        }
                    }
                    Some("agentMessage") if done => {
                        let text = item["text"].as_str().unwrap_or_default().to_string();
                        self.helper_words.insert(thread.to_string(), text);
                    }
                    Some("agentMessage") => {}
                    kind => {
                        if let (Some("fileChange"), Some(id)) = (kind, item["id"].as_str()) {
                            self.changes.insert(id.to_string(), item["changes"].clone());
                        }
                        if done {
                            if let Some(ended) = ended_command(item) {
                                self.emit_after_text(AgentEvent::Command(ended)).await;
                            }
                            if kind == Some("fileChange") && item["status"] == "completed" {
                                self.emit_after_text(AgentEvent::Edited).await;
                            }
                        }
                        if let Some(line) = activity(item, &self.project).filter(|_| !done) {
                            self.show_activity(line).await;
                        }
                        self.tell_step(thread, item, done).await;
                    }
                }
            }
            "turn/started" => {
                if let Some(turn) = params["turn"]["id"].as_str() {
                    if own {
                        self.began(turn);
                    } else {
                        self.helpers.insert(thread.to_string(), turn.to_string());
                        let by = self.place.server.parent_of(thread);
                        let by = by.unwrap_or_else(|| self.place.thread.clone());
                        self.helper_works(thread, &by, "").await;
                    }
                }
            }
            "turn/completed" if own => {
                let turn = &params["turn"];
                // The end of an earlier turn of this session.
                if turn["id"].as_str() != self.place.turn.as_deref() {
                    return None;
                }
                for item in turn["items"].as_array().into_iter().flatten() {
                    if item["type"] == "agentMessage" {
                        self.set_text(item).await;
                    }
                    if item["type"] == "plan" {
                        self.note_plan(item);
                    }
                }
                return Some(match turn["status"].as_str() {
                    Some("completed") => Ok(TurnStatus::Completed),
                    Some("interrupted") => Ok(TurnStatus::Stopped),
                    _ => Err(turn_error(&turn["error"])),
                });
            }
            "turn/completed" => {
                self.helpers.remove(thread);
                let state = match params["turn"]["status"].as_str() {
                    Some("completed") => StepState::Done,
                    Some("failed") => StepState::Failed,
                    _ => StepState::Unfinished,
                };
                let words = self.helper_words.remove(thread).unwrap_or_default();
                let news = StepNews::ends(&helper_step(thread), state, None, &words);
                self.emit_after_text(AgentEvent::Step(news)).await;
            }
            // Codex tries again by itself; the real end comes with `turn/completed`.
            "error" if own && params["willRetry"] == true => {
                let line = "Codex lost its connection and tries again".to_string();
                self.show_activity(line).await;
            }
            "turn/plan/updated" if own => {
                let news = super::plan_of(&params["plan"], "step");
                self.emit_after_text(AgentEvent::Plan(news)).await;
            }
            "thread/tokenUsage/updated" => self.count(params),
            "serverRequest/resolved" => {
                let request = &params["requestId"];
                if let Some(i) = self.open.iter().position(|ask| ask.request == *request) {
                    let id = self.open.remove(i).id;
                    self.emit(AgentEvent::ApprovalGone(id)).await;
                }
            }
            _ => {}
        }
        None
    }

    /// Tells about an item as a step of the answer.
    async fn tell_step(&mut self, thread: &str, item: &Value, done: bool) {
        match item["type"].as_str() {
            Some("collabAgentToolCall") => {
                let prompt = item["prompt"].as_str().unwrap_or_default().trim();
                let title = prompt.lines().next().unwrap_or_default();
                // Without a task it only waits for a helper or ends it, maybe one of an earlier answer.
                let helpers = item["receiverThreadIds"].as_array();
                let helpers = helpers.filter(|_| !title.is_empty()).into_iter().flatten();
                for helper in helpers.filter_map(Value::as_str) {
                    self.helper_works(helper, thread, title).await;
                }
            }
            Some("subAgentActivity") if item["kind"] == "started" => {
                let helper = item["agentThreadId"].as_str().unwrap_or(thread);
                self.helper_works(helper, thread, "").await;
            }
            _ => {}
        }
        let (Some(id), Some(what)) = (item["id"].as_str(), step(item, &self.project)) else {
            return;
        };
        // Two threads may use the same ids.
        let id = format!("{thread}:{id}");
        let news = match done {
            true => end_of(&id, item, what),
            false => StepNews::begins(&id, None, what),
        };
        let parent = (thread != self.place.thread).then(|| helper_step(thread));
        let news = StepNews { parent, ..news };
        self.emit_after_text(AgentEvent::Step(news)).await;
    }

    /// A helper is one step. Its first sign may not say what it does.
    async fn helper_works(&mut self, helper: &str, by: &str, title: &str) {
        let is_named = !title.is_empty();
        let known = self.helper_names.get(helper);
        if helper == self.place.thread || known.is_some_and(|had| *had || !is_named) {
            return;
        }
        self.helper_names.insert(helper.to_string(), is_named);
        let what = StepWhat::new(StepKind::Helper, if is_named { title } else { "Helper" });
        let parent = (by != self.place.thread).then(|| helper_step(by));
        let news = StepNews::begins(&helper_step(helper), parent.as_deref(), what);
        self.emit_after_text(AgentEvent::Step(news)).await;
    }

    async fn add_text(&mut self, id: &str, piece: &str) {
        let known = self.messages.iter().position(|(known, _)| known == id);
        let at = known.unwrap_or_else(|| {
            self.messages.push((id.to_string(), String::new()));
            self.messages.len() - 1
        });
        self.messages[at].1.push_str(piece);
        let goes_on = known.is_some() && at + 1 == self.messages.len();
        let event = if goes_on {
            self.live.push(piece)
        } else {
            self.live.set(whole_text(&self.messages))
        };
        if let Some(event) = event {
            self.emit(event).await;
        }
    }

    /// The final text of a message replaces what was streamed.
    async fn set_text(&mut self, item: &Value) {
        let id = item["id"].as_str().unwrap_or_default();
        let text = item["text"].as_str().unwrap_or_default().to_string();
        match self.messages.iter_mut().find(|(known, _)| known == id) {
            Some((_, known)) => *known = text,
            None => self.messages.push((id.to_string(), text)),
        }
        if let Some(event) = self.live.set(whole_text(&self.messages)) {
            self.emit(event).await;
        }
    }

    fn note_plan(&mut self, item: &Value) {
        if let (Some(planning), Some(plan)) = (&mut self.planning, item["text"].as_str()) {
            planning.plan = Some(plan.trim().to_string());
        }
    }

    /// Every request to the model reports its own numbers; helpers count too.
    fn count(&mut self, params: &Value) {
        let of_earlier_turn = params["threadId"].as_str() == Some(self.place.thread.as_str())
            && params["turnId"].as_str() != self.place.turn.as_deref();
        if of_earlier_turn {
            return;
        }
        let last = &params["tokenUsage"]["last"];
        let count = |name: &str| last[name].as_u64().unwrap_or(0);
        self.usage.requests += 1;
        self.usage.prompt_tokens += count("inputTokens");
        self.usage.cached_tokens += count("cachedInputTokens");
        self.usage.completion_tokens += count("outputTokens");
        if params["threadId"].as_str() == Some(self.place.thread.as_str()) {
            self.usage.context_tokens = count("inputTokens") + count("outputTokens");
        }
    }

    async fn asked(&mut self, request: Value, method: &str, params: &Value) {
        let rpc = &self.place.server.rpc;
        let item = params["itemId"].as_str().unwrap_or_default();
        let changes = self.changes.get(item);
        let Some((ask, mut card)) = approvals::read(method, params, changes, &self.project) else {
            rpc.refuse(request, method);
            return;
        };
        let known = |open: &OpenAsk| open.request == request;
        if self.open.iter().any(known) {
            return;
        }
        let only_plans = self.access == Access::Plan && !ask.is_question();
        let decision = if self.stop_until.is_some() || only_plans {
            Some(Decision::Deny)
        } else {
            let access = match self.access {
                // Only with a look at the files is it sure that a change stays in the project.
                Access::AutoEdit | Access::Auto if self.far => Access::Ask,
                access => access,
            };
            approvals::allowed_by(access, &ask, params, changes, &self.project)
                .then_some(Decision::Allow)
        };
        if let Some(Ok(answer)) = decision.map(|decision| approvals::answer(&ask, &decision)) {
            rpc.respond(request, answer);
            return;
        }
        if card.cwd.is_none() {
            card.cwd = Some(self.project.display().to_string());
        }
        self.open.push(OpenAsk {
            id: card.id.clone(),
            request,
            ask,
            can_allow_session: card.can_allow_session,
        });
        self.emit_after_text(AgentEvent::Approval(card)).await;
    }

    /// `None` when the approval is no longer open.
    async fn decide(&mut self, id: &str, decision: &Decision) -> Option<Result<(), AgentError>> {
        let i = self.open.iter().position(|ask| ask.id == id)?;
        let open = &self.open[i];
        let decision = match decision {
            Decision::AllowForSession if !open.can_allow_session => &Decision::Allow,
            decision => decision,
        };
        let answer = match approvals::answer(&open.ask, decision) {
            Ok(answer) => answer,
            Err(why) => return Some(Err(AgentError::Failed(why.to_string()))),
        };
        let open = self.open.remove(i);
        self.place.server.rpc.respond(open.request, answer);
        self.emit(AgentEvent::ApprovalGone(open.id)).await;
        Some(Ok(()))
    }

    async fn stop(&mut self) {
        if self.stop_until.is_some() {
            return;
        }
        self.stop_until = Some(Instant::now() + STOP_LIMIT);
        self.early.clear();
        // Stopping a turn also denies what it asked for.
        for ask in std::mem::take(&mut self.open) {
            self.emit(AgentEvent::ApprovalGone(ask.id)).await;
        }
        let mut turns: Vec<(String, String)> = self.helpers.clone().into_iter().collect();
        if let Some(turn) = &self.place.turn {
            turns.insert(0, (self.place.thread.clone(), turn.clone()));
        }
        for (thread, turn) in turns {
            self.interrupt(thread, turn);
        }
    }

    /// Codex did not stop in time.
    fn force_stop(&mut self) -> Result<TurnStatus, AgentError> {
        if self.place.server.running_turns() > 1 {
            self.unconfirmed = self.place.turn.is_none();
            // Ending the program would end the other chats too.
            return Err(AgentError::MaybeSent(
                "Codex does not react to Stop and may still be working on this message."
                    .to_string(),
            ));
        }
        self.place.turn = None;
        self.place.server.rpc.stop();
        Ok(TurnStatus::Stopped)
    }
}

/// All messages as one answer. The end of the last one stays as it is: more may follow.
fn whole_text(messages: &[(String, String)]) -> String {
    let mut whole = String::new();
    for (_, text) in messages.iter().filter(|(_, text)| !text.is_empty()) {
        if !whole.is_empty() {
            whole.truncate(whole.trim_end().len());
            whole.push_str("\n\n");
        }
        whole.push_str(text);
    }
    whole
}

/// Why a turn failed, in Codex's own words.
pub(super) fn turn_error(error: &Value) -> AgentError {
    let message = error["message"].as_str().unwrap_or_default().trim();
    // Some come as the raw answer of the service.
    let inner = serde_json::from_str::<Value>(message).unwrap_or_default();
    let message = [
        &inner["detail"],
        &inner["error"]["message"],
        &inner["message"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .unwrap_or(message);
    let message = redact_sensitive_text(message);
    if error["codexErrorInfo"] == "unauthorized" {
        return AgentError::NotSignedIn(format!("Codex needs you to sign in again. {message}"));
    }
    AgentError::Failed(if message.is_empty() {
        "Codex could not finish this message.".to_string()
    } else {
        message
    })
}

/// One short line about what Codex does now, for the items of the app-server and of `codex exec`.
pub(super) fn activity(item: &Value, project: &std::path::Path) -> Option<String> {
    let text = |name: &str| item[name].as_str().unwrap_or_default();
    let line = match item["type"].as_str()? {
        "commandExecution" | "command_execution" => match item["commandActions"].as_array() {
            Some(actions) if actions.len() == 1 => command_activity(&actions[0]),
            _ => format!("Running: {}", without_shell(text("command"))),
        },
        "fileChange" | "file_change" => {
            let changes = item["changes"].as_array().into_iter().flatten();
            let paths = changes.filter_map(|change| change["path"].as_str());
            let names: Vec<String> = paths.map(|path| short_path(path, project)).collect();
            format!("Editing: {}", names.join(", "))
        }
        "mcpToolCall" | "mcp_tool_call" => format!("Using {}: {}", text("server"), text("tool")),
        "webSearch" | "web_search" if text("query").is_empty() => "Searching the web".to_string(),
        "webSearch" | "web_search" => format!("Searching the web: {}", text("query")),
        "reasoning" => "Thinking".to_string(),
        "collabAgentToolCall" | "collab_tool_call" => "Working with a helper agent".to_string(),
        "subAgentActivity" if text("kind") == "started" => "Starting a helper agent".to_string(),
        "imageView" => "Looking at an image".to_string(),
        "imageGeneration" => "Making an image".to_string(),
        "contextCompaction" => "Summing up the chat to make room".to_string(),
        _ => return None,
    };
    let first = line.lines().next().unwrap_or_default();
    let short: String = first.chars().take(160).collect();
    Some(redact_sensitive_text(&short))
}

/// The id of the step for a helper.
fn helper_step(thread: &str) -> String {
    format!("helper:{thread}")
}

/// What an item is as a step.
fn step(item: &Value, project: &Path) -> Option<StepWhat> {
    let text = |name: &str| item[name].as_str().unwrap_or_default();
    let (kind, title) = match item["type"].as_str()? {
        "commandExecution" => {
            let title = without_shell(text("command")).to_string();
            (kind_of_command(item), title)
        }
        "fileChange" => {
            let changes: Vec<&Value> = item["changes"].as_array().into_iter().flatten().collect();
            let is_deleted = |change: &&Value| change["kind"]["type"] == "delete";
            let kind = match !changes.is_empty() && changes.iter().all(is_deleted) {
                true => StepKind::Delete,
                false => StepKind::Edit,
            };
            let paths = changes.iter().filter_map(|change| change["path"].as_str());
            let paths: Vec<&str> = paths.collect();
            if let [path] = paths[..] {
                return Some(StepWhat::on_file(kind, path, project));
            }
            let names: Vec<String> = paths.iter().map(|path| short_path(path, project)).collect();
            (kind, names.join(", "))
        }
        "mcpToolCall" => {
            let title = format!("{} ({})", text("tool"), text("server"));
            (StepKind::Tool, title)
        }
        "webSearch" if text("query").is_empty() => (StepKind::Web, "a search".to_string()),
        "webSearch" => (StepKind::Web, text("query").to_string()),
        "imageView" => return Some(StepWhat::on_file(StepKind::Read, text("path"), project)),
        "imageGeneration" => (StepKind::Tool, "Make an image".to_string()),
        _ => return None,
    };
    Some(StepWhat::new(kind, &title))
}

/// Codex reads files with commands and then has their contents as the output. It names those that
/// only look.
fn kind_of_command(item: &Value) -> StepKind {
    let actions = item["commandActions"].as_array().into_iter().flatten();
    let kinds: Vec<&str> = actions
        .map(|action| action["type"].as_str().unwrap_or_default())
        .collect();
    let looks = |kind: &&str| matches!(*kind, "read" | "listFiles" | "search");
    if kinds.is_empty() || !kinds.iter().all(looks) {
        StepKind::Command
    } else if kinds.iter().all(|kind| *kind == "search") {
        StepKind::Search
    } else {
        StepKind::Read
    }
}

/// The news of an item that is over.
fn end_of(id: &str, item: &Value, what: StepWhat) -> StepNews {
    let code = item["exitCode"].as_i64();
    let code = code.and_then(|code| i32::try_from(code).ok());
    let output = output_of(item);
    // `rg` and `grep` say in this way that they found nothing.
    let found_nothing =
        what.kind == StepKind::Search && code == Some(1) && output.trim().is_empty();
    let state = match item["status"].as_str() {
        Some("declined") => StepState::Refused,
        _ if found_nothing => StepState::Done,
        Some("failed") => StepState::Failed,
        _ if code.is_some_and(|code| code != 0) => StepState::Failed,
        _ => StepState::Done,
    };
    let has_code = what.kind == StepKind::Command || state == StepState::Failed;
    StepNews {
        what: Some(what),
        ..StepNews::ends(id, state, code.filter(|_| has_code), &output)
    }
}

fn output_of(item: &Value) -> String {
    let text = |value: &Value| value.as_str().map(str::to_string);
    match item["type"].as_str() {
        Some("commandExecution") => text(&item["aggregatedOutput"]).unwrap_or_default(),
        Some("mcpToolCall") => text(&item["error"]["message"]).unwrap_or_else(|| {
            let parts = item["result"]["content"].as_array().into_iter().flatten();
            let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
            texts.join("\n")
        }),
        _ => String::new(),
    }
}

/// The command of an item that is over. Codex sends no exit code for one that was not allowed.
fn ended_command(item: &Value) -> Option<EndedCommand> {
    if !matches!(
        item["type"].as_str()?,
        "commandExecution" | "command_execution"
    ) {
        return None;
    }
    let code = item["exitCode"].as_i64().or(item["exit_code"].as_i64());
    let code = code.and_then(|code| i32::try_from(code).ok());
    let output = item["aggregatedOutput"]
        .as_str()
        .or(item["aggregated_output"].as_str())
        .unwrap_or_default();
    Some(EndedCommand::new(
        without_shell(item["command"].as_str()?),
        code,
        output,
    ))
}

fn command_activity(action: &Value) -> String {
    let text = |name: &str| action[name].as_str().unwrap_or_default();
    match action["type"].as_str() {
        Some("read") => format!("Reading: {}", text("name")),
        Some("listFiles") => "Looking through the files".to_string(),
        Some("search") if !text("query").is_empty() => format!("Searching for: {}", text("query")),
        Some("search") => "Searching the files".to_string(),
        _ => format!("Running: {}", without_shell(text("command"))),
    }
}

/// `/bin/bash -lc "npm test"` is "npm test" for a person.
fn without_shell(command: &str) -> &str {
    let inner = [" -lc ", " -Command "]
        .iter()
        .find_map(|flag| command.split_once(flag))
        .map_or(command, |(_, inner)| inner.trim());
    inner
        .strip_prefix(['"', '\''])
        .and_then(|inner| inner.strip_suffix(['"', '\'']))
        .unwrap_or(inner)
}

#[cfg(test)]
mod tests {
    use super::super::fake_agent::FakeAgent;
    use super::*;

    fn request(fake: &FakeAgent) -> TurnRequest {
        TurnRequest {
            program: Some(fake.program()),
            cwd: fake.dir().to_path_buf(),
            prompt: "Hi".into(),
            model: Some("gpt-6.3-astra".into()),
            effort: Some("high".into()),
            access: Access::Ask,
            session_id: None,
            fork: false,
            client_id: "task-1".into(),
            images: Vec::new(),
            context_window: None,
        }
    }

    fn resume(fake: &FakeAgent, id: &str) -> TurnRequest {
        TurnRequest {
            session_id: Some(id.into()),
            ..request(fake)
        }
    }

    fn reply(result: Value) -> Value {
        json!({"send": {"id": "$last/id", "result": result}})
    }

    fn note(method: &str, params: Value) -> Value {
        json!({"send": {"method": method, "params": params}})
    }

    fn hello() -> Vec<Value> {
        vec![
            json!({"expect": {"method": "initialize", "params": {"clientInfo": {"name": "mirk"}}}}),
            reply(json!({"userAgent": "mirk/0.179.0"})),
            json!({"expect": {"method": "initialized"}}),
        ]
    }

    fn account(account: Value) -> Vec<Value> {
        vec![
            json!({"expect": {"method": "account/read"}}),
            reply(json!({"account": account, "requiresOpenaiAuth": true})),
        ]
    }

    fn signed_in() -> Vec<Value> {
        account(json!({"type": "chatgpt", "email": "a@example.com", "planType": "plus"}))
    }

    /// Opening the session `t1` and sending the message; the turn is `u1`.
    fn open(method: &str, sandbox: &str) -> Vec<Value> {
        let thread = json!({"id": "t1", "status": {"type": "idle"}});
        vec![
            json!({"expect": {"method": method}}),
            reply(json!({"thread": thread, "sandbox": {"type": sandbox}})),
            json!({"expect": {"method": "turn/start", "params": {"threadId": "t1"}}}),
            reply(json!({"turn": {"id": "u1", "status": "inProgress"}})),
        ]
    }

    fn item(state: &str, thread: &str, item: Value) -> Value {
        let method = format!("item/{state}");
        note(
            &method,
            json!({"threadId": thread, "turnId": "u1", "item": item}),
        )
    }

    fn end(status: &str) -> Vec<Value> {
        let turn = json!({"id": "u1", "status": status, "items": [], "error": null});
        vec![
            note("turn/completed", json!({"threadId": "t1", "turn": turn})),
            json!({"expect": {"method": "thread/unsubscribe", "params": {"threadId": "t1"}}}),
            reply(json!({"status": "unsubscribed"})),
        ]
    }

    fn fake(parts: &[Vec<Value>]) -> FakeAgent {
        FakeAgent::new(&parts.concat())
    }

    async fn finish(turn: Turn) -> (Vec<AgentEvent>, Result<TurnOutcome, AgentError>) {
        let (_handle, mut receiver, task) = turn;
        let mut events = Vec::new();
        while let Some(event) = receiver.recv().await {
            events.push(event);
        }
        (events, task.await.unwrap())
    }

    async fn next_approval(
        events: &mut mpsc::Receiver<AgentEvent>,
    ) -> super::super::ApprovalRequest {
        while let Some(event) = events.recv().await {
            if let AgentEvent::Approval(card) = event {
                return card;
            }
        }
        panic!("no approval");
    }

    fn session(id: &str, forked: bool) -> AgentEvent {
        AgentEvent::Session {
            id: id.into(),
            forked,
        }
    }

    #[test]
    fn the_persons_own_limit_stays() {
        let fake = FakeAgent::new(&[]);
        let program = fake.program();
        let limit = |window| {
            let request = TurnRequest {
                context_window: window,
                ..request(&fake)
            };
            summary_limit(&request, &program)
        };
        assert_eq!(limit(None), None);
        assert_eq!(limit(Some(200_000)), Some(170_000));
        let own = "model = \"gpt\"\nmodel_auto_compact_token_limit = 90000\n";
        std::fs::write(server::settings_file(&program), own).unwrap();
        assert_eq!(limit(Some(200_000)), None);
    }

    #[tokio::test]
    async fn a_chat_goes_on_in_the_same_session_and_server() {
        let delta = |id: &str, text: &str| {
            note(
                "item/agentMessage/delta",
                json!({"threadId": "t1", "turnId": "u1", "itemId": id, "delta": text}),
            )
        };
        let tokens = json!({"inputTokens": 10, "cachedInputTokens": 4, "outputTokens": 3});
        let usage = |turn: &str| {
            let params = json!({"threadId": "t1", "turnId": turn, "tokenUsage": {"last": tokens}});
            note("thread/tokenUsage/updated", params)
        };
        let command = json!({"id": "c1", "type": "commandExecution", "command": "bash -lc 'npm test'",
            "commandActions": [{"type": "unknown", "command": "npm test"}]});
        let mut ended = command.clone();
        ended["exitCode"] = json!(1);
        ended["aggregatedOutput"] = json!("1 failed");
        let fake = fake(&[
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            vec![
                usage("an earlier turn"),
                delta("m1", "I "),
                delta("m1", "look"),
                item(
                    "completed",
                    "t1",
                    json!({"id": "m1", "type": "agentMessage", "text": "I look."}),
                ),
                item("started", "t1", command.clone()),
                item("completed", "t1", ended),
                item(
                    "completed",
                    "a helper",
                    json!({"id": "x", "type": "agentMessage", "text": "No"}),
                ),
                delta("m2", "All"),
                usage("u1"),
                usage("u1"),
                item(
                    "completed",
                    "t1",
                    json!({"id": "m2", "type": "agentMessage", "text": "All good."}),
                ),
            ],
            end("completed"),
            signed_in(),
            open("thread/resume", "readOnly"),
            end("completed"),
        ]);
        let (events, outcome) = finish(start_turn(request(&fake)).await.unwrap()).await;
        assert_eq!(events[0], session("t1", false));
        let mut events = events;
        events.retain(|event| !matches!(event, AgentEvent::Step(_)));
        let activity = AgentEvent::Activity("Running: npm test".into());
        let at = events.iter().position(|event| *event == activity).unwrap();
        assert_eq!(events[at - 1], AgentEvent::Text("I look.".into()));
        let ended = EndedCommand::new("npm test", Some(1), "1 failed");
        assert_eq!(events[at + 1], AgentEvent::Command(ended));
        let whole = "I look.\n\nAll good.";
        assert_eq!(*events.last().unwrap(), AgentEvent::Text(whole.into()));
        let outcome = outcome.unwrap();
        assert_eq!(outcome.reply, whole);
        assert_eq!(outcome.status, TurnStatus::Completed);
        assert_eq!(outcome.session_id.as_deref(), Some("t1"));
        let usage = outcome.usage.unwrap();
        assert_eq!((usage.requests, usage.prompt_tokens), (2, 20));

        assert_eq!(usage.context_tokens, 13);

        let mut next = resume(&fake, "t1");
        next.access = Access::AutoEdit;
        next.images = vec!["shot.png".into()];
        next.context_window = Some(200_000);
        finish(start_turn(next).await.unwrap()).await.1.unwrap();

        assert_eq!(fake.off_script(), Vec::<String>::new());
        assert_eq!(fake.starts().len(), 1);
        assert_eq!(fake.starts()[0].api_keys, Vec::<String>::new());
        let sent = |method: &str| -> Vec<Value> {
            let all = fake.received().into_iter();
            all.filter(|m| m["method"] == method)
                .map(|m| m["params"].clone())
                .collect()
        };
        let start = &sent("thread/start")[0];
        assert_eq!(start["cwd"], *fake.dir().to_string_lossy());
        assert_eq!(
            (&start["sandbox"], &start["approvalPolicy"]),
            (&json!("read-only"), &json!("on-request"))
        );
        assert_eq!(start["approvalsReviewer"], "user");
        assert_eq!(start["config"], Value::Null);
        let resumed = &sent("thread/resume")[0];
        assert_eq!(resumed["excludeTurns"], true);
        assert_eq!(resumed["config"], json!({ SUMMARY_LIMIT: 170_000 }));
        let turns = sent("turn/start");
        assert_eq!(
            turns[0]["input"],
            json!([{"type": "text", "text": "Hi", "text_elements": []}])
        );
        assert_eq!(
            (&turns[0]["model"], &turns[0]["effort"]),
            (&json!("gpt-6.3-astra"), &json!("high"))
        );
        assert!(
            turns[0].get("sandboxPolicy").is_none(),
            "Codex already has this access"
        );
        assert_eq!(
            turns[1]["input"][1],
            json!({"type": "localImage", "path": "shot.png"})
        );
    }

    fn to_plan(fake: &FakeAgent) -> TurnRequest {
        TurnRequest {
            access: Access::Plan,
            ..request(fake)
        }
    }

    #[tokio::test]
    async fn codex_plans_in_its_own_mode_and_can_work_after_that() {
        let thread = json!({"id": "t1", "status": {"type": "idle"}});
        let plans = json!({"collaborationMode": {"mode": "plan",
            "settings": {"model": "gpt-6.3-astra", "reasoning_effort": "high"}},
            "sandboxPolicy": {"type": "readOnly"}, "approvalPolicy": "never"});
        let works = json!({"mode": "default", "settings": {"model": "gpt-6.3-astra"}});
        let back = json!({"threadId": "t1", "sandboxPolicy": {"type": "workspaceWrite"},
            "collaborationMode": works});
        let plan = json!({"id": "p1", "type": "plan", "text": "1. A\n2. B\n"});
        let text = json!({"id": "m1", "type": "agentMessage", "text": "I looked."});
        let may_i = json!({"threadId": "t1", "turnId": "u1", "itemId": "c1",
            "command": "npm test"});
        let fake = fake(&[
            hello(),
            signed_in(),
            vec![
                json!({"expect": {"method": "thread/start",
                    "params": {"sandbox": "workspace-write"}}}),
                reply(json!({"thread": thread, "sandbox": {"type": "workspaceWrite"}})),
                json!({"expect": {"method": "collaborationMode/list"}}),
                reply(json!({"data": [{"name": "Plan", "mode": "plan"}, {"name": "Default"}]})),
                json!({"expect": {"method": "turn/start", "params": plans}}),
                reply(json!({"turn": {"id": "u1", "status": "inProgress"}})),
                json!({"send": {"id": 77, "method": "item/commandExecution/requestApproval",
                    "params": may_i}}),
                json!({"expect": {"id": 77, "result": {"decision": "decline"}}}),
                item("completed", "t1", text),
                item("completed", "t1", plan),
                end("completed")[0].clone(),
                json!({"expect": {"method": "thread/settings/update", "params": back}}),
                reply(json!({})),
            ],
            end("completed")[1..].to_vec(),
            signed_in(),
            vec![
                // As if putting the mode back had failed.
                json!({"expect": {"method": "thread/resume"}}),
                reply(
                    json!({"thread": thread, "sandbox": {"type": "workspaceWrite"},
                    "collaborationMode": {"mode": "plan"}}),
                ),
                json!({"expect": {"method": "turn/start",
                    "params": {"collaborationMode": works}}}),
                reply(json!({"turn": {"id": "u1", "status": "inProgress"}})),
            ],
            end("completed"),
        ]);
        let (events, outcome) = finish(start_turn(to_plan(&fake)).await.unwrap()).await;
        let outcome = outcome.unwrap();
        assert_eq!(outcome.plan_text(), Some("1. A\n2. B"));
        assert_eq!(outcome.reply, "1. A\n2. B");
        let asked = |event: &AgentEvent| matches!(event, AgentEvent::Approval(_));
        assert!(!events.iter().any(asked));
        let mut work = resume(&fake, "t1");
        work.access = Access::AutoEdit;
        let outcome = finish(start_turn(work).await.unwrap()).await.1.unwrap();
        assert_eq!(outcome.plan, None);
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_older_codex_writes_its_plan_between_two_lines() {
        let thread = json!({"id": "t1", "status": {"type": "idle"}});
        let text = "I looked.\n<plan>\n1. A\n</plan>";
        let text = json!({"id": "m1", "type": "agentMessage", "text": text});
        let unknown = json!({"code": -32601, "message": "Method not found"});
        let fake = fake(&[
            hello(),
            signed_in(),
            vec![
                json!({"expect": {"method": "thread/start"}}),
                reply(json!({"thread": thread, "sandbox": {"type": "readOnly"}})),
                json!({"expect": {"method": "collaborationMode/list"}}),
                json!({"send": {"id": "$last/id", "error": unknown}}),
                json!({"expect": {"method": "turn/start"}, "as": "turn"}),
                reply(json!({"turn": {"id": "u1", "status": "inProgress"}})),
                item("completed", "t1", text),
                end("completed")[0].clone(),
                json!({"expect": {"method": "thread/settings/update"}}),
                json!({"send": {"id": "$last/id", "error": unknown}}),
            ],
            end("completed")[1..].to_vec(),
        ]);
        let turn = start_turn(to_plan(&fake)).await.unwrap();
        let outcome = finish(turn).await.1.unwrap();
        assert_eq!(outcome.plan_text(), Some("1. A"));
        assert_eq!(fake.off_script(), Vec::<String>::new());
        let sent = fake.received();
        let of = |method: &str| sent.iter().find(|m| m["method"] == method).unwrap();
        let params = &of("turn/start")["params"];
        assert!(params["collaborationMode"].is_null());
        let text = params["input"][0]["text"].as_str().unwrap();
        assert!(text.contains("<plan>"), "{text}");
        let back = &of("thread/settings/update")["params"];
        assert!(back.get("collaborationMode").is_none(), "{back}");
    }

    #[tokio::test]
    async fn an_older_codex_asks_the_person_instead_of_its_own_reviewer() {
        let why = "unknown variant `auto_review`, expected `user` or `guardian_subagent`";
        let refusal = json!({"code": -32600, "message": why});
        let fake = fake(&[
            hello(),
            signed_in(),
            vec![
                json!({"expect": {"method": "thread/start"}}),
                json!({"send": {"id": "$last/id", "error": refusal}}),
            ],
            open("thread/start", "workspaceWrite"),
            end("completed"),
        ]);
        let mut auto = request(&fake);
        auto.access = Access::Auto;
        finish(start_turn(auto).await.unwrap()).await.1.unwrap();
        let asked = fake.received().into_iter();
        let reviewers: Vec<_> = asked
            .map(|message| message["params"]["approvalsReviewer"].clone())
            .filter(|reviewer| !reviewer.is_null())
            .collect();
        assert_eq!(reviewers, ["auto_review", "user", "user"]);
    }

    /// Codex takes a message during the turn; it is `$steer` from then on.
    fn steer(answer: Value) -> Vec<Value> {
        let params = json!({"threadId": "t1", "expectedTurnId": "u1"});
        vec![
            json!({"expect": {"method": "turn/steer", "params": params}, "as": "steer"}),
            json!({"send": answer}),
        ]
    }

    fn taken() -> Value {
        json!({"id": "$steer/id", "result": {"turnId": "u1"}})
    }

    fn written_down(client_id: &str) -> Value {
        let content = json!([{"type": "text", "text": "and the tests"}]);
        let message = json!({"id": "i9", "type": "userMessage", "clientId": client_id,
            "content": content});
        item("completed", "t1", message)
    }

    fn answer(id: &str, text: &str) -> Vec<Value> {
        let start = json!({"id": id, "type": "agentMessage", "text": ""});
        let end = json!({"id": id, "type": "agentMessage", "text": text});
        vec![item("started", "t1", start), item("completed", "t1", end)]
    }

    /// Says one thing during a turn. Returns whether Codex got it, what happened, and the end.
    async fn say_during(steps: &[Vec<Value>]) -> (bool, Vec<AgentEvent>, TurnOutcome) {
        let before = [hello(), signed_in(), open("thread/start", "readOnly")];
        let fake = fake(&[before.concat(), steps.concat()]);
        let (handle, receiver, task) = start_turn(request(&fake)).await.unwrap();
        let says = handle.clone();
        let has_it = tokio::spawn(async move {
            let said = Said {
                id: "t-2".into(),
                text: "and the tests".into(),
                images: vec!["shot.png".into()],
            };
            says.say(said).await
        });
        let (events, outcome) = finish((handle, receiver, task)).await;
        assert_eq!(fake.off_script(), Vec::<String>::new());
        (has_it.await.unwrap(), events, outcome.unwrap())
    }

    fn read() -> AgentEvent {
        AgentEvent::Read("t-2".into())
    }

    #[tokio::test]
    async fn codex_reads_a_message_in_the_running_turn() {
        let (has_it, events, outcome) = say_during(&[
            answer("m1", "First."),
            steer(taken()),
            vec![written_down("$steer/params/clientUserMessageId")],
            answer("m2", "Second."),
            end("completed"),
        ])
        .await;
        assert!(has_it);
        let at = events.iter().position(|event| *event == read()).unwrap();
        assert_eq!(events[at - 1], AgentEvent::Text("First.".into()));
        assert_eq!(outcome.reply, "First.\n\nSecond.");
    }

    #[tokio::test]
    async fn a_message_that_no_model_has_seen_is_not_read() {
        // It is written down when the turn is already over, and nothing follows.
        let (has_it, events, _) = say_during(&[
            answer("m1", "First."),
            steer(taken()),
            vec![written_down("$steer/params/clientUserMessageId")],
            end("completed"),
        ])
        .await;
        assert!(has_it);
        assert!(!events.contains(&read()));
        // The message at the beginning of the turn is another one.
        let (_, events, _) = say_during(&[
            steer(taken()),
            vec![written_down("another")],
            answer("m1", "First."),
            end("completed"),
        ])
        .await;
        assert!(!events.contains(&read()));
    }

    #[tokio::test]
    async fn a_turn_that_takes_no_message_says_so() {
        let error = json!({"code": -32600, "message": "no active turn to steer"});
        let (has_it, events, outcome) = say_during(&[
            steer(json!({"id": "$steer/id", "error": error})),
            answer("m1", "First."),
            end("completed"),
        ])
        .await;
        assert!(!has_it);
        assert!(!events.contains(&read()));
        assert_eq!(outcome.reply, "First.");
    }

    #[tokio::test]
    async fn approvals_reach_the_person_and_the_answers_codex() {
        let ask = |id: Value, method: &str, thread: &str, more: Value| {
            let mut params = json!({"threadId": thread, "turnId": "u1", "itemId": "i1"});
            params
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            json!({"send": {"id": id, "method": method, "params": params}})
        };
        let command = "item/commandExecution/requestApproval";
        let question = json!({"questions": [{"id": "q", "question": "Which?", "options": null}]});
        let helper = json!({"id": "h", "type": "subAgentActivity", "kind": "started", "agentThreadId": "t2"});
        let fake = fake(&[
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            vec![
                ask(json!(0), command, "t1", json!({"command": "npm test"})),
                json!({"expect": {"id": 0, "result": {"decision": "acceptForSession"}}}),
                note(
                    "serverRequest/resolved",
                    json!({"threadId": "t1", "requestId": 0}),
                ),
                ask(json!("q-1"), "item/tool/requestUserInput", "t1", question),
                json!({"expect": {"id": "q-1", "result": {"answers": {"q": {"answers": ["Blue"]}}}}}),
                item("started", "t1", helper),
                ask(json!(2), command, "t2", json!({"command": "rm x"})),
                json!({"expect": {"id": 2, "result": {"decision": "decline"}}}),
                ask(json!(3), command, "t1", json!({"command": "sleep 1"})),
                note(
                    "serverRequest/resolved",
                    json!({"threadId": "t1", "requestId": 3}),
                ),
                ask(json!(4), "item/tool/call", "t1", json!({})),
                json!({"expect": {"id": 4, "error": {"code": -32601}}}),
                ask(json!(5), command, "nobody's", json!({"command": "ls"})),
                json!({"expect": {"id": 5, "error": {"code": -32601}}}),
            ],
            end("completed"),
        ]);
        let (handle, mut events, task) = start_turn(request(&fake)).await.unwrap();
        let card = next_approval(&mut events).await;
        assert_eq!(card.detail, "npm test");
        assert_eq!(card.cwd, Some(fake.dir().display().to_string()));
        handle
            .decide(&card.id, Decision::AllowForSession)
            .await
            .unwrap();
        handle.decide(&card.id, Decision::Allow).await.unwrap_err();
        assert_eq!(events.recv().await, Some(AgentEvent::ApprovalGone(card.id)));

        let card = next_approval(&mut events).await;
        assert_eq!(card.questions[0].text, "Which?");
        let error = handle.decide(&card.id, Decision::Allow).await.unwrap_err();
        assert!(error.to_string().contains("Answer"), "{error}");
        let answers = [("q".to_string(), vec!["Blue".to_string()])].into();
        handle
            .decide(&card.id, Decision::Answers(answers))
            .await
            .unwrap();

        let of_helper = next_approval(&mut events).await;
        assert_eq!(of_helper.detail, "rm x");
        handle.decide(&of_helper.id, Decision::Deny).await.unwrap();

        // Codex took this one back by itself.
        let gone = next_approval(&mut events).await;
        assert_eq!(
            events.recv().await,
            Some(AgentEvent::ApprovalGone(gone.id.clone()))
        );
        handle.decide(&gone.id, Decision::Allow).await.unwrap_err();
        task.await.unwrap().unwrap();
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn auto_edit_answers_for_files_of_the_project() {
        let project = std::env::temp_dir().join(format!("mirk-codex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&project).unwrap();
        let change = |name: &str| {
            let path = project.join(name);
            json!([{"path": path, "kind": {"type": "add"}, "diff": "hello"}])
        };
        let ask = |id: u64, item: &str| {
            let params = json!({"threadId": "t1", "turnId": "u1", "itemId": item});
            json!({"send": {"id": id, "method": "item/fileChange/requestApproval", "params": params}})
        };
        let file = |id: &str, name: &str| {
            item(
                "started",
                "t1",
                json!({"id": id, "type": "fileChange", "changes": change(name)}),
            )
        };
        let fake = fake(&[
            hello(),
            signed_in(),
            open("thread/start", "workspaceWrite"),
            vec![
                file("a", "new.txt"),
                ask(1, "a"),
                json!({"expect": {"id": 1, "result": {"decision": "accept"}}}),
                file("b", "../outside.txt"),
                ask(2, "b"),
                json!({"expect": {"id": 2, "result": {"decision": "decline"}}}),
            ],
            end("completed"),
        ]);
        let mut req = request(&fake);
        req.access = Access::AutoEdit;
        req.cwd.clone_from(&project);
        let (handle, mut events, task) = start_turn(req).await.unwrap();
        let card = next_approval(&mut events).await;
        assert!(card.detail.contains("outside.txt"), "{}", card.detail);
        handle.decide(&card.id, Decision::Deny).await.unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(fake.off_script(), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&project);
    }

    #[tokio::test]
    async fn stop_interrupts_the_turn_and_closes_its_approvals() {
        let params = json!({"threadId": "t1", "turnId": "u1", "itemId": "i", "command": "x"});
        let fake = fake(&[
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            vec![
                note(
                    "item/agentMessage/delta",
                    json!({"threadId": "t1", "itemId": "m", "delta": "Half"}),
                ),
                json!({"send": {"id": 1, "method": "item/commandExecution/requestApproval", "params": params}}),
                json!({"expect": {"method": "turn/interrupt", "params": {"threadId": "t1", "turnId": "u1"}}}),
                reply(json!({})),
            ],
            end("interrupted"),
        ]);
        let (handle, mut events, task) = start_turn(request(&fake)).await.unwrap();
        let card = next_approval(&mut events).await;
        handle.stop().await;
        handle.stop().await;
        assert_eq!(events.recv().await, Some(AgentEvent::ApprovalGone(card.id)));
        let outcome = task.await.unwrap().unwrap();
        assert_eq!(outcome.status, TurnStatus::Stopped);
        assert_eq!(outcome.reply, "Half");
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_turn_that_is_given_up_does_not_go_on_unseen() {
        let fake = fake(&[
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            vec![
                item("started", "t1", json!({"id": "r", "type": "reasoning"})),
                json!({"expect": {"method": "turn/interrupt", "params": {"turnId": "u1"}}}),
                reply(json!({})),
                json!({"expect": {"method": "thread/unsubscribe"}}),
                json!({"note": "left"}),
            ],
        ]);
        let (_handle, mut events, task) = start_turn(request(&fake)).await.unwrap();
        while events.recv().await != Some(AgentEvent::Activity("Thinking".into())) {}
        task.abort();
        for _ in 0..200 {
            if fake.notes() == ["left"] {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{:?}", fake.off_script());
    }

    async fn until_noted(fake: &FakeAgent, note: &str) {
        for _ in 0..400 {
            if fake.notes().iter().any(|noted| noted == note) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no {note:?}: {:?}", fake.off_script());
    }

    #[tokio::test]
    async fn a_session_that_opens_after_stop_is_left_again() {
        let leave = || {
            vec![
                json!({"expect": {"method": "thread/unsubscribe", "params": {"threadId": "t1"}}}),
                reply(json!({"status": "unsubscribed"})),
            ]
        };
        let active = json!({"id": "t1", "status": {"type": "active"}});
        let fake = fake(&[
            hello(),
            signed_in(),
            vec![
                json!({"expect": {"method": "thread/resume"}}),
                json!({"note": "opening"}),
                json!({"wait_ms": 500}),
                reply(json!({"thread": {"id": "t1"}})),
            ],
            leave(),
            // The next message waits until that is over.
            signed_in(),
            open("thread/resume", "readOnly"),
            end("completed"),
            // Another turn runs in it.
            signed_in(),
            vec![
                json!({"expect": {"method": "thread/resume"}}),
                reply(json!({"thread": active})),
            ],
            leave(),
            vec![json!({"note": "left"})],
        ]);
        let opening = tokio::spawn(start_turn(resume(&fake, "t1")));
        until_noted(&fake, "opening").await;
        opening.abort();
        // The account is read before the session is opened, which this script does not expect yet.
        for _ in 0..400 {
            if fake
                .received()
                .iter()
                .any(|m| m["method"] == "thread/unsubscribe")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let turn = start_turn(resume(&fake, "t1")).await.unwrap();
        finish(turn).await.1.unwrap();
        let error = start_turn(resume(&fake, "t1")).await.unwrap_err();
        assert!(matches!(error, AgentError::Busy(_)), "{error:?}");
        until_noted(&fake, "left").await;
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn stop_reaches_a_turn_that_codex_has_not_confirmed_yet() {
        let thread = json!({"id": "t1", "status": {"type": "idle"}});
        let fake = fake(&[
            hello(),
            signed_in(),
            vec![
                json!({"expect": {"method": "thread/start"}}),
                reply(json!({"thread": thread})),
                json!({"expect": {"method": "turn/start"}, "as": "start"}),
                json!({"note": "sent"}),
                json!({"wait_ms": 800}),
                note(
                    "turn/started",
                    json!({"threadId": "t1", "turn": {"id": "u1"}}),
                ),
                json!({"expect": {"method": "turn/interrupt", "params": {"turnId": "u1"}}}),
                reply(json!({})),
                json!({"send": {"id": "$start/id", "result": {"turn": {"id": "u1"}}}}),
            ],
            end("interrupted"),
        ]);
        let (handle, _events, task) = start_turn(request(&fake)).await.unwrap();
        until_noted(&fake, "sent").await;
        handle.stop().await;
        let outcome = task.await.unwrap().unwrap();
        assert_eq!(outcome.status, TurnStatus::Stopped);
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_turn_that_begins_too_late_is_stopped() {
        let fake = fake(&[
            hello(),
            vec![
                json!({"wait_ms": 200}),
                note(
                    "turn/started",
                    json!({"threadId": "t1", "turn": {"id": "u1"}}),
                ),
                json!({"expect": {"method": "turn/interrupt", "params": {"turnId": "u1"}}}),
                reply(json!({})),
                json!({"expect": {"method": "thread/unsubscribe"}}),
                reply(json!({})),
            ],
        ]);
        let (server, _) = server::connect(&fake.program()).await.unwrap();
        let incoming = server.follow("t1").unwrap();
        stop_late_turn(Place::new(server.clone(), "t1".into()), incoming).await;
        assert_eq!(server.running_turns(), 0);
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn another_account_gets_a_new_server() {
        let part = || vec![json!({"args": ["app-server"], "once": true})];
        let fake = fake(&[
            part(),
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            end("completed"),
            part(),
            hello(),
            signed_in(),
            open("thread/resume", "readOnly"),
            end("completed"),
        ]);
        let sign_in = fake.dir().join("auth.json");
        std::fs::write(&sign_in, "first").unwrap();
        let first = start_turn(request(&fake)).await.unwrap();
        finish(first).await.1.unwrap();
        std::fs::write(&sign_in, "the other").unwrap();
        let second = start_turn(resume(&fake, "t1")).await.unwrap();
        finish(second).await.1.unwrap();
        assert_eq!(fake.starts().len(), 2);
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_session_that_is_open_elsewhere_can_be_copied() {
        let writer = json!({"code": -32600, "message": "thread t0 already has an active writer"});
        let fake = fake(&[
            hello(),
            signed_in(),
            vec![
                json!({"expect": {"method": "thread/resume", "params": {"threadId": "t0"}}}),
                json!({"send": {"id": "$last/id", "error": writer}}),
            ],
            signed_in(),
            open("thread/fork", "readOnly"),
            end("completed"),
        ]);
        let error = start_turn(resume(&fake, "t0")).await.unwrap_err();
        assert!(
            matches!(&error, AgentError::Busy(why) if why.contains("copy")),
            "{error:?}"
        );
        let mut copy = resume(&fake, "t0");
        copy.fork = true;
        let (events, outcome) = finish(start_turn(copy).await.unwrap()).await;
        assert_eq!(events, [session("t1", true)]);
        assert_eq!(outcome.unwrap().session_id.as_deref(), Some("t1"));
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn after_a_crash_the_message_is_not_repeated_and_the_next_one_works() {
        let part = |once: bool| vec![json!({"args": ["app-server"], "once": once})];
        let fake = fake(&[
            part(true),
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            vec![
                json!({"stderr": "out of memory\n"}),
                json!({"wait_ms": 100}),
                json!({"exit": 3}),
            ],
            part(false),
            hello(),
            signed_in(),
            open("thread/resume", "readOnly"),
            end("completed"),
        ]);
        let (events, outcome) = finish(start_turn(request(&fake)).await.unwrap()).await;
        assert_eq!(events, [session("t1", false)], "the id is known in time");
        let error = outcome.unwrap_err();
        assert!(
            matches!(&error, AgentError::MaybeSent(why) if why.contains("out of memory")),
            "{error:?}"
        );
        let next = start_turn(resume(&fake, "t1")).await.unwrap();
        finish(next).await.1.unwrap();
        assert_eq!(fake.starts().len(), 2);
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_new_sign_in_is_noticed_without_waiting() {
        let part = || vec![json!({"args": ["app-server"], "once": true})];
        let fake = fake(&[
            part(),
            hello(),
            // A list first, so that the server already runs when the message comes.
            vec![
                json!({"expect": {"method": "thread/list"}}),
                reply(json!({"data": [], "nextCursor": null})),
            ],
            account(json!({"type": "apiKey"})),
            part(),
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            end("completed"),
            part(),
            hello(),
            account(Value::Null),
        ]);
        assert_eq!(live_sessions(Some(fake.program())).await.unwrap(), []);
        finish(start_turn(request(&fake)).await.unwrap())
            .await
            .1
            .unwrap();
        // What a sign-out does.
        restart(&fake.program()).await;
        let error = start_turn(request(&fake)).await.unwrap_err();
        assert!(
            matches!(&error, AgentError::NotSignedIn(why) if why.contains("ChatGPT")),
            "{error:?}"
        );
        assert_eq!(fake.starts().len(), 3);
    }

    #[tokio::test]
    async fn a_list_starts_codex_rarely() {
        let list = |id: &str| {
            vec![
                json!({"args": ["app-server"], "once": true}),
                json!({"expect": {"method": "initialize"}}),
                reply(json!({})),
                json!({"expect": {"method": "thread/list"}, "skip_others": true}),
                reply(json!({"data": [{"id": id}], "nextCursor": null})),
            ]
        };
        let fake = fake(&[list("a"), list("b"), list("c")]);
        let program = fake.program();
        let ask = || async {
            let sessions = live_sessions(Some(fake.program())).await.unwrap();
            sessions[0].id.clone()
        };
        let minutes = |n: u64| last_list::age(&fake.program(), Duration::from_secs(n * 60));
        assert_eq!(ask().await, "a");
        // As if nobody had used it for a while.
        server::forget_program(&program).await;
        assert_eq!(ask().await, "a");
        minutes(6);
        assert_eq!(ask().await, "a", "no chat has changed");
        let day = fake.dir().join("sessions/2026/12/24");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-1.jsonl"), "{}").unwrap();
        assert_eq!(ask().await, "b");
        server::forget_program(&program).await;
        std::fs::write(day.join("rollout-2.jsonl"), "{}").unwrap();
        assert_eq!(ask().await, "b", "too early for the next start");
        assert_eq!(fake.starts().len(), 2);
        // After a sign-in the next question is a real one.
        restart(&program).await;
        assert_eq!(ask().await, "c");
        assert_eq!(fake.starts().len(), 3);
    }

    #[tokio::test]
    async fn sessions_are_listed_with_their_state() {
        let thread = |id: &str, name: Value, status: Value| {
            json!({"id": id, "name": name, "preview": "\n First line \nmore", "cwd": "/work",
                "recencyAt": 1_797_979_012, "updatedAt": 5, "status": status})
        };
        let active = |flags: Value| json!({"type": "active", "activeFlags": flags});
        let fake = fake(&[
            hello(),
            vec![
                json!({"expect": {"method": "thread/list", "params": {"modelProviders": [], "cursor": null}}}),
                reply(json!({"nextCursor": "more", "data": [
                    thread("a", json!("Named"), active(json!(["waitingOnApproval"]))),
                    thread("b", Value::Null, active(json!(["waitingOnUserInput"]))),
                ]})),
                json!({"expect": {"method": "thread/list", "params": {"cursor": "more"}}}),
                reply(json!({"nextCursor": null, "data": [
                    thread("c", json!(""), active(json!([]))),
                    thread("d", Value::Null, json!({"type": "notLoaded"})),
                ]})),
            ],
        ]);
        let sessions = live_sessions(Some(fake.program())).await.unwrap();
        let states: Vec<_> = sessions.iter().map(|s| (s.id.as_str(), s.state)).collect();
        assert_eq!(
            states,
            [
                ("a", SessionState::NeedsApproval),
                ("b", SessionState::NeedsInput),
                ("c", SessionState::Working),
                ("d", SessionState::Idle),
            ]
        );
        assert_eq!(
            (sessions[0].title.as_str(), sessions[2].title.as_str()),
            ("Named", "First line")
        );
        assert_eq!(sessions[0].updated_at_ms, Some(1_797_979_012_000));
    }

    #[test]
    fn a_session_that_a_phone_began_is_remote() {
        let is_remote = |originator: Value| {
            let thread = json!({"id": "a", "source": "vscode", "originator": originator});
            session_info(&thread).unwrap().remote
        };
        assert!(is_remote(json!("codex_work_mobile")));
        assert!(is_remote(json!("codex_chatgpt_ios_remote")));
        assert!(is_remote(json!("codex_chatgpt_android_remote")));
        for other in [
            json!("codex_work_desktop"),
            json!("mirk"),
            json!(7),
            Value::Null,
        ] {
            assert!(!is_remote(other));
        }
    }

    #[test]
    fn an_open_session_gets_the_new_access() {
        let fake = FakeAgent::new(&[]);
        let policy = |access, has: &str| {
            let req = TurnRequest {
                access,
                ..request(&fake)
            };
            let setup = json!({"sandbox": {"type": has}});
            turn_params("t1", &req, &setup)["sandboxPolicy"]["type"].clone()
        };
        for (access, sandbox) in [
            (Access::ReadOnly, "readOnly"),
            (Access::Ask, "readOnly"),
            (Access::FullAuto, "workspaceWrite"),
        ] {
            assert_eq!(policy(access, sandbox), Value::Null);
        }
        assert_eq!(policy(Access::Ask, "workspaceWrite"), "readOnly");
        // Another model of Codex decides only when the person chose that.
        for access in [
            Access::ReadOnly,
            Access::Ask,
            Access::AutoEdit,
            Access::FullAuto,
        ] {
            assert_eq!(reviewer(access), "user", "{access:?}");
        }
        assert_eq!(reviewer(Access::Auto), "auto_review");
        assert_eq!(policy(Access::ReadOnly, "dangerFullAccess"), "readOnly");
        // On Windows, less access is what Codex chose by itself.
        let more = policy(Access::AutoEdit, "readOnly");
        assert_eq!(more.as_str(), (!cfg!(windows)).then_some("workspaceWrite"));
    }

    #[test]
    fn failures_are_told_in_plain_words() {
        let error =
            json!({"message": "{\"detail\":\"No such model\"}", "codexErrorInfo": "badRequest"});
        assert_eq!(
            turn_error(&error),
            AgentError::Failed("No such model".into())
        );
        let error = json!({"message": "401", "codexErrorInfo": "unauthorized"});
        assert!(matches!(turn_error(&error), AgentError::NotSignedIn(_)));
        assert!(matches!(turn_error(&Value::Null), AgentError::Failed(why) if !why.is_empty()));
    }

    /// The news of the steps in a turn with these messages.
    async fn steps_of(messages: Vec<Value>) -> Vec<String> {
        let fake = fake(&[
            hello(),
            signed_in(),
            open("thread/start", "readOnly"),
            messages,
            end("completed"),
        ]);
        let (events, outcome) = finish(start_turn(request(&fake)).await.unwrap()).await;
        outcome.unwrap();
        super::super::steps::told_steps(&events)
    }

    /// An item that begins and ends, with the fields that come with its end.
    fn whole(thread: &str, begins: Value, ends: Value) -> Vec<Value> {
        let mut over = begins.clone();
        let ends = ends.as_object().unwrap().clone();
        over.as_object_mut().unwrap().extend(ends);
        vec![
            item("started", thread, begins),
            item("completed", thread, over),
        ]
    }

    #[tokio::test]
    async fn the_items_of_codex_become_steps() {
        let command = |id: &str| {
            json!({"id": id, "type": "commandExecution", "command": "bash -lc 'npm test'",
                "commandActions": [{"type": "unknown", "command": "npm test"}]})
        };
        let change = |id: &str, kind: &str, paths: &[&str]| {
            let change = |path: &&str| json!({"path": path, "kind": {"type": kind}});
            let changes: Vec<Value> = paths.iter().map(change).collect();
            json!({"id": id, "type": "fileChange", "changes": changes})
        };
        let mcp = json!({"id": "5", "type": "mcpToolCall", "server": "shop", "tool": "order"});
        let search = json!({"id": "6", "type": "webSearch", "query": ""});
        let told = steps_of(
            [
                whole(
                    "t1",
                    command("1"),
                    json!({"status": "failed", "exitCode": 1, "aggregatedOutput": "1 failed"}),
                ),
                whole("t1", command("2"), json!({"status": "declined"})),
                whole(
                    "t1",
                    change("3", "update", &["a.rs", "b.rs"]),
                    json!({"status": "completed"}),
                ),
                whole(
                    "t1",
                    change("4", "delete", &["a.rs"]),
                    json!({"status": "completed"}),
                ),
                whole(
                    "t1",
                    mcp,
                    json!({"status": "completed", "result": {"content": [{"text": "ordered"}]}}),
                ),
                whole("t1", search, json!({"query": "rust"})),
                whole("t1", json!({"id": "7", "type": "reasoning"}), json!({})),
            ]
            .concat(),
        )
        .await;
        let expected = [
            r#"t1:1 Command "npm test" Running"#,
            r#"t1:1 Command "npm test" Failed 1 "1 failed""#,
            r#"t1:2 Command "npm test" Running"#,
            r#"t1:2 Command "npm test" Refused"#,
            r#"t1:3 Edit "a.rs, b.rs" Running"#,
            r#"t1:3 Edit "a.rs, b.rs" Done"#,
            r#"t1:4 Delete "a.rs" at a.rs Running"#,
            r#"t1:4 Delete "a.rs" at a.rs Done"#,
            r#"t1:5 Tool "order (shop)" Running"#,
            r#"t1:5 Tool "order (shop)" Done "ordered""#,
            r#"t1:6 Web "a search" Running"#,
            r#"t1:6 Web "rust" Done"#,
        ];
        assert_eq!(told, expected);
    }

    #[tokio::test]
    async fn a_command_that_only_looks_is_no_command() {
        let looks = |id: &str, kind: &str, command: &str| {
            json!({"id": id, "type": "commandExecution", "command": command,
                "commandActions": [{"type": kind, "command": command}]})
        };
        let over = |code: i64, output: &str| {
            let status = if code == 0 { "completed" } else { "failed" };
            json!({"status": status, "exitCode": code, "aggregatedOutput": output})
        };
        let told = steps_of(
            [
                whole("t1", looks("1", "read", "cat .env"), over(0, "A=1")),
                // This is how a search says that it found nothing.
                whole("t1", looks("2", "search", "rg x"), over(1, "")),
                whole("t1", looks("3", "search", "rg ("), over(2, "bad pattern")),
            ]
            .concat(),
        )
        .await;
        let ends: Vec<&String> = told.iter().skip(1).step_by(2).collect();
        let expected = [
            r#"t1:1 Read "cat .env" Done "A=1""#,
            r#"t1:2 Search "rg x" Done"#,
            r#"t1:3 Search "rg (" Failed 2 "bad pattern""#,
        ];
        assert_eq!(ends, expected);
    }

    #[tokio::test]
    async fn a_helper_of_codex_has_its_steps_below_it() {
        let turn = |state: &str, status: &str| {
            let turn = json!({"id": "u2", "status": status});
            note(
                &format!("turn/{state}"),
                json!({"threadId": "h", "turn": turn}),
            )
        };
        let call = json!({"id": "1", "type": "collabAgentToolCall", "prompt": "Look at it.\nThen say so.",
            "receiverThreadIds": ["h"]});
        let read = json!({"id": "1", "type": "imageView", "path": "a.png"});
        let words = |text: &str| json!({"id": text, "type": "agentMessage", "text": text});
        let begins = json!({"id": "0", "type": "subAgentActivity", "kind": "started",
            "agentThreadId": "h"});
        let told = steps_of(
            [
                // Its first sign does not say what it does.
                whole("t1", begins, json!({})),
                // This only waits for one of an earlier answer.
                whole(
                    "t1",
                    json!({"id": "9", "type": "collabAgentToolCall", "prompt": null,
                        "receiverThreadIds": ["old"]}),
                    json!({}),
                ),
                vec![turn("started", "inProgress")],
                whole("t1", call, json!({})),
                whole("h", read, json!({})),
                whole("h", words("I look."), json!({})),
                whole("h", words("It is a cat."), json!({})),
                vec![turn("completed", "completed")],
            ]
            .concat(),
        )
        .await;
        let expected = [
            r#"helper:h Helper "Helper" Running"#,
            r#"helper:h Helper "Look at it." Running"#,
            r#"h:1<helper:h Read "a.png" Running"#,
            r#"h:1<helper:h Read "a.png" Done"#,
            r#"helper:h Done "It is a cat.""#,
        ];
        assert_eq!(told, expected);
    }

    #[tokio::test]
    async fn a_helper_of_a_helper_stands_below_that_one() {
        let began = |thread: &str| {
            let turn = json!({"id": format!("u-{thread}"), "status": "inProgress"});
            note("turn/started", json!({"threadId": thread, "turn": turn}))
        };
        let made = |thread: &str, by: &str| {
            let thread = json!({"id": thread, "parentThreadId": by});
            note("thread/started", json!({"thread": thread}))
        };
        let told = steps_of(vec![
            made("h", "t1"),
            began("h"),
            made("h2", "h"),
            began("h2"),
        ])
        .await;
        let expected = [
            r#"helper:h Helper "Helper" Running"#,
            r#"helper:h2<helper:h Helper "Helper" Running"#,
        ];
        assert_eq!(told, expected);
    }
}
