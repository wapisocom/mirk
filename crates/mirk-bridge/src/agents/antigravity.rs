//! Antigravity through `agy acp` (Agent Client Protocol), with the person's Google sign-in.
//!
//! [`start_turn`] returns once the session is open, which can take many seconds when `agy` has to
//! start. Until then nothing was sent, and giving up the future is safe.

mod approvals;
mod options;
mod server;
#[cfg(test)]
mod tests;

use self::approvals::{one_line, Open, ToolCall};
use self::options::SessionOptions;
use self::server::{plain_error, Message, Server, Session};
use super::child::find_program;
use super::last_list::{self, FolderStamp};
use super::rpc::{Incoming, RpcError};
use super::{
    Access, AgentError, AgentEvent, AgentKind, Decision, LiveText, SessionInfo, SessionState,
    StepNews, Turn, TurnCommand, TurnHandle, TurnOutcome, TurnRequest, TurnStatus, EVENT_BUFFER,
};
use crate::morse_agent::MorseUsage;
use crate::providers::is_safe_session_id;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// For opening a session: a long one is read from the disk completely.
const SETUP_LIMIT: Duration = Duration::from_secs(120);
const OPTION_LIMIT: Duration = Duration::from_secs(30);
/// How long `agy` may take to stop a turn before Mirk ends the program.
const STOP_LIMIT: Duration = Duration::from_secs(15);
/// The limits of `agy`.
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_IMAGES_BYTES: usize = 30 * 1024 * 1024;

pub(super) async fn start_turn(req: TurnRequest) -> Result<Turn, AgentError> {
    let failed = |why: &str| AgentError::Failed(why.to_string());
    let far = req.program.as_deref().is_some_and(crate::ssh::is_address);
    if !far && (!req.cwd.is_absolute() || !req.cwd.is_dir()) {
        return Err(failed("The project folder is not available."));
    }
    if req
        .session_id
        .as_deref()
        .is_some_and(|id| !is_safe_session_id(id))
    {
        return Err(failed("This chat has no valid Antigravity session."));
    }
    let program = find_program(AgentKind::Antigravity, req.program.clone()).await?;
    let images = read_images(&req.images).await?;

    let (server, new) = server::connect(&program).await?;
    let mut opened = open_session(&server, &req).await;
    if !new && matches!(opened, Err(AgentError::NotSignedIn(_))) {
        // The server reads the sign-in when it starts, so this one may not know the new one.
        server::forget(&server).await;
        let (server, _) = server::connect(&program).await?;
        opened = open_session(&server, &req).await;
    }
    let (session, forked) = opened?;
    if !images.is_empty() && !session.server.takes_images {
        return Err(failed("This version of Antigravity does not take images."));
    }

    let (events, receiver) = mpsc::channel(EVENT_BUFFER);
    let id = session.id.clone();
    let _ = events.try_send(AgentEvent::Session { id, forked });
    let mut prompt = vec![json!({"type": "text", "text": req.prompt})];
    prompt.extend(images);
    let (handle, commands) = TurnHandle::new();
    let turn = RunningTurn {
        session,
        events,
        access: req.access,
        cwd: req.cwd.display().to_string(),
        live: LiveText::default(),
        message: None,
        new_paragraph: false,
        activity: String::new(),
        tools: HashMap::new(),
        refused: HashSet::new(),
        open: Vec::new(),
        stopping: false,
        server_gone: false,
    };
    let task = tokio::spawn(turn.run(prompt, commands));
    Ok((handle, receiver, task))
}

/// The sessions of the Antigravity command line. When `agy` does not run, this starts it now and
/// then, so ask only while somebody looks at the list. The protocol does not tell which of them
/// another program has open.
pub(super) async fn live_sessions(
    program: Option<PathBuf>,
) -> Result<Vec<SessionInfo>, AgentError> {
    let program = find_program(AgentKind::Antigravity, program).await?;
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

/// Starts `agy` when it is not `running`.
async fn read_sessions(program: &Path, running: Option<Arc<Server>>) -> last_list::Answer {
    let server = match running {
        Some(server) => server,
        None => server::connect(program).await?.0,
    };
    let server = server::Listing::new(server);
    let sessions = server::list_sessions(&server).await?;
    let info = |session: &Value| {
        let id = session["sessionId"]
            .as_str()
            .filter(|id| is_safe_session_id(id))?;
        let title = one_line(session["title"].as_str().unwrap_or_default(), 200);
        let updated = session["updatedAt"].as_str();
        Some(SessionInfo {
            kind: AgentKind::Antigravity,
            id: id.to_string(),
            title: if title.is_empty() {
                "Antigravity chat".to_string()
            } else {
                title
            },
            cwd: session["cwd"].as_str().map(server::normal_folder),
            updated_at_ms: updated
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.timestamp_millis()),
            state: if server.is_working(id) {
                SessionState::Working
            } else {
                SessionState::Idle
            },
            open_elsewhere: false,
            remote: false,
        })
    };
    Ok(sessions.iter().filter_map(info).collect())
}

/// New chats get a new `agy`; turns that still run end normally.
pub(super) async fn restart(program: &Path) {
    server::forget_program(program).await;
    last_list::forget(program);
}

/// The images as parts of the message.
async fn read_images(paths: &[PathBuf]) -> Result<Vec<Value>, AgentError> {
    let mut images = Vec::new();
    let mut total = 0;
    for path in paths {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let failed = |why: &str| AgentError::Failed(format!("{name} {why}"));
        let ending = path.extension().unwrap_or_default().to_string_lossy();
        let kind = match ending.to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            _ => return Err(failed("is not a PNG, JPEG, WebP or GIF image.")),
        };
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|_| failed("cannot be read."))?;
        total += bytes.len();
        if bytes.len() > MAX_IMAGE_BYTES || total > MAX_IMAGES_BYTES {
            return Err(failed(
                "is too big. Antigravity takes 20 MB per image and 30 MB together.",
            ));
        }
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        images.push(json!({"type": "image", "mimeType": kind, "data": data}));
    }
    Ok(images)
}

/// Opens the session of the request with its access and model. `true` for a copy.
async fn open_session(
    server: &Arc<Server>,
    req: &TurnRequest,
) -> Result<(Session, bool), AgentError> {
    let busy = || {
        AgentError::Busy(
            "This chat is still answering. Wait until it is done, or stop it.".to_string(),
        )
    };
    let rpc = &server.rpc;
    // `\\?\` paths are for Windows itself; programs show and compare the plain form.
    let folder = req.cwd.display().to_string();
    let folder = folder
        .strip_prefix(r"\\?\")
        .filter(|f| !f.starts_with("UNC"))
        .unwrap_or(&folder);
    let mut params = json!({"cwd": folder, "mcpServers": []});
    let (mut session, answer, forked) = match req.session_id.as_deref() {
        Some(id) if !req.fork => {
            // First of all: opening a session again ends a turn that runs in it.
            let session = server.take(id).await.ok_or_else(busy)?;
            params["sessionId"] = id.into();
            let resumed = rpc
                .request("session/resume", params.clone(), Some(SETUP_LIMIT))
                .await;
            let answer = match resumed {
                // What it says when it could not read the session, with the advice to load it.
                Err(RpcError::Remote { code: -32603, .. }) => {
                    rpc.request("session/load", params, Some(SETUP_LIMIT)).await
                }
                resumed => resumed,
            };
            (session, answer.map_err(plain_error)?, false)
        }
        source => {
            let method = if source.is_some() {
                "session/fork"
            } else {
                "session/new"
            };
            if let Some(id) = source {
                params["sessionId"] = id.into();
            }
            let answer = rpc
                .request(method, params, Some(SETUP_LIMIT))
                .await
                .map_err(plain_error)?;
            let id = answer["sessionId"]
                .as_str()
                .filter(|id| is_safe_session_id(id));
            let id = id.ok_or_else(|| {
                AgentError::Failed("Antigravity did not open a new chat.".to_string())
            })?;
            let session = server.take(id).await.ok_or_else(busy)?;
            (session, answer, source.is_some())
        }
    };
    let mut options = SessionOptions::new(rpc.clone(), &session.id, &answer);
    options.set_access(req.access).await?;
    options
        .set_model(req.model.as_deref(), req.effort.as_deref())
        .await?;
    skip_old_messages(&mut session).await;
    Ok((session, forked))
}

/// Loading a session tells its whole story again, which is not part of the new answer.
async fn skip_old_messages(session: &mut Session) {
    if !session.mark() {
        return;
    }
    while let Some(message) = session.messages.recv().await {
        match message {
            Message::Agent(Incoming::Request { id, method, .. }) => {
                approvals::turn_away(&session.server.rpc, id, &method);
            }
            Message::Agent(Incoming::Notification { .. }) => {}
            Message::Mark | Message::Agent(Incoming::Closed(_)) => break,
        }
    }
}

struct RunningTurn {
    session: Session,
    events: mpsc::Sender<AgentEvent>,
    access: Access,
    cwd: String,
    live: LiveText,
    /// The id of the message that is being written.
    message: Option<String>,
    /// Something else happened since the last text.
    new_paragraph: bool,
    /// The last one, so that none is told twice.
    activity: String,
    tools: HashMap<String, ToolCall>,
    /// The uses of a tool that were not allowed.
    refused: HashSet<String>,
    open: Vec<Open>,
    stopping: bool,
    server_gone: bool,
}

impl RunningTurn {
    async fn run(
        mut self,
        prompt: Vec<Value>,
        mut commands: mpsc::UnboundedReceiver<TurnCommand>,
    ) -> Result<TurnOutcome, AgentError> {
        // Stopped while the session was still opening: the message is not sent at all.
        while let Ok(command) = commands.try_recv() {
            if matches!(command, TurnCommand::Stop) {
                return Ok(self.stopped());
            }
        }
        let server = self.session.server.clone();
        let params = json!({"sessionId": &self.session.id, "prompt": prompt});
        let answer = server.rpc.request("session/prompt", params, None);
        tokio::pin!(answer);
        let give_up = tokio::time::sleep(Duration::MAX);
        tokio::pin!(give_up);
        let mut has_handles = true;
        let answer = loop {
            tokio::select! {
                // The first look at `answer` sends the message, so nothing may come before it.
                biased;
                answer = &mut answer => break answer,
                command = commands.recv(), if has_handles => match command {
                    Some(TurnCommand::Decide { approval_id, decision, done }) => {
                        // Dropping `done` says that it is no longer open.
                        if let Some(result) = self.decide(&approval_id, &decision).await {
                            let _ = done.send(result);
                        }
                    }
                    Some(TurnCommand::Stop) if !self.stopping => {
                        self.stopping = true;
                        let params = json!({"sessionId": &self.session.id});
                        server.rpc.notify("session/cancel", params);
                        self.withdraw_all().await;
                        give_up.set(tokio::time::sleep(STOP_LIMIT));
                    }
                    // It takes one message at a time; dropping `done` says so.
                    Some(TurnCommand::Stop | TurnCommand::Say { .. }) => {}
                    None => has_handles = false,
                },
                () = &mut give_up, if self.stopping => {
                    // No new chat may use it.
                    server::forget(&server).await;
                    if server.has_other_users(&self.session) {
                        // It ends with its last chat; closing the session ends this one's work.
                        self.flush().await;
                        return Ok(self.stopped());
                    }
                    server.rpc.stop();
                    give_up.set(tokio::time::sleep(Duration::MAX));
                }
                () = self.live.due() => self.flush().await,
                Some(message) = self.session.messages.recv() => {
                    if let Message::Agent(message) = message {
                        self.receive(message).await;
                    }
                }
            }
        };
        self.receive_rest().await;
        self.withdraw_all().await;
        self.flush().await;
        self.outcome(answer)
    }

    /// The answer to the prompt overtakes the last messages of the turn.
    async fn receive_rest(&mut self) {
        if self.server_gone || !self.session.mark() {
            return;
        }
        while let Some(Message::Agent(message)) = self.session.messages.recv().await {
            self.receive(message).await;
            if self.server_gone {
                break;
            }
        }
    }

    fn outcome(&mut self, answer: Result<Value, RpcError>) -> Result<TurnOutcome, AgentError> {
        let (status, usage) = match answer {
            Ok(answer) => {
                let status = match answer["stopReason"].as_str() {
                    Some("cancelled") => TurnStatus::Stopped,
                    Some("refusal") if self.live.text().trim().is_empty() => {
                        return Err(AgentError::Failed(
                            "Antigravity declined to answer this message.".to_string(),
                        ));
                    }
                    _ => TurnStatus::Completed,
                };
                (status, read_usage(&answer))
            }
            Err(_) if self.stopping => (TurnStatus::Stopped, None),
            Err(error @ RpcError::Remote { .. }) => return Err(plain_error(error)),
            Err(error) => return Err(error.while_sending()),
        };
        let turn = TurnOutcome {
            status,
            usage,
            ..self.stopped()
        };
        let plans = self.access == Access::Plan && status == TurnStatus::Completed;
        let plan = plans.then(|| mirk_core::planning::plan_in(&turn.reply));
        Ok(match plan.flatten() {
            Some(plan) => TurnOutcome {
                reply: plan.plan.clone(),
                plan: Some(plan),
                ..turn
            },
            None => turn,
        })
    }

    fn stopped(&self) -> TurnOutcome {
        TurnOutcome {
            reply: self.live.text().to_string(),
            session_id: Some(self.session.id.clone()),
            status: TurnStatus::Stopped,
            usage: None,
            plan: None,
        }
    }

    async fn receive(&mut self, message: Incoming) {
        match message {
            Incoming::Notification { method, params } if method == "session/update" => {
                self.update(&params["update"]).await;
            }
            Incoming::Notification { method, params } if method == "$/cancel_request" => {
                self.withdraw(|open| open.rpc_id == params["requestId"])
                    .await;
            }
            Incoming::Notification { .. } => {}
            Incoming::Request { id, method, params } => self.asked(id, &method, &params).await,
            Incoming::Closed(_) => self.server_gone = true,
        }
    }

    async fn update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                let Some(text) = update["content"]["text"].as_str() else {
                    return;
                };
                let id = update["messageId"].as_str();
                let other = id.is_some() && self.message.as_deref() != id;
                self.message = id.map(str::to_string);
                let separate = (other || std::mem::take(&mut self.new_paragraph))
                    && !self.live.text().is_empty()
                    && !self.live.text().ends_with('\n');
                let event = if separate {
                    self.live.push(&format!("\n\n{text}"))
                } else {
                    self.live.push(text)
                };
                if let Some(event) = event {
                    let _ = self.events.send(event).await;
                }
            }
            "plan" => {
                let news = super::plan_of(&update["entries"], "content");
                let _ = self.events.send(AgentEvent::Plan(news)).await;
            }
            "agent_thought_chunk" => self.tell(Some("Thinking".to_string())).await,
            "tool_call" | "tool_call_update" => {
                self.new_paragraph = true;
                let Some(id) = update["toolCallId"].as_str() else {
                    return;
                };
                let tool = self.tools.entry(id.to_string()).or_default();
                tool.update(update);
                let begins = tool.begins(id, Path::new(&self.cwd));
                if matches!(update["status"].as_str(), Some("completed" | "failed")) {
                    let ended = tool.ended_command(update);
                    let edited = update["status"] == "completed" && tool.changes_files();
                    let end = tool.step_end(id, update, self.refused.contains(id));
                    self.tools.remove(id);
                    self.tell_step(begins).await;
                    if let Some(ended) = ended {
                        self.flush().await;
                        let _ = self.events.send(AgentEvent::Command(ended)).await;
                    }
                    if edited {
                        let _ = self.events.send(AgentEvent::Edited).await;
                    }
                    self.tell_step(Some(end)).await;
                    self.withdraw(|open| open.tool_call.as_deref() == Some(id))
                        .await;
                } else {
                    let activity = tool.activity();
                    self.tell(activity).await;
                    self.tell_step(begins).await;
                }
            }
            _ => {}
        }
    }

    async fn asked(&mut self, rpc_id: Value, method: &str, params: &Value) {
        let rpc = self.session.server.rpc.clone();
        if self.stopping {
            return approvals::turn_away(&rpc, rpc_id, method);
        }
        let opened = match method {
            approvals::PERMISSION => {
                let call = &params["toolCall"];
                let id = call["toolCallId"].as_str().unwrap_or_default();
                let mut tool = self.tools.get(id).cloned().unwrap_or_default();
                tool.update(call);
                Some(Open::permission(rpc_id.clone(), params, &tool, &self.cwd))
            }
            approvals::QUESTION => Open::form(rpc_id.clone(), params),
            _ => None,
        };
        let Some((open, request)) = opened else {
            return rpc.refuse(rpc_id, method);
        };
        // The person has decided these before the turn. Questions are always theirs.
        let decided = match self.access {
            Access::FullAuto => Some(Decision::Allow),
            Access::ReadOnly | Access::Plan => Some(Decision::Deny),
            Access::Ask | Access::AutoEdit | Access::Auto => None,
        };
        if let Some(decision) = decided.filter(|_| open.is_permission()) {
            if let Ok(answer) = open.answer(&decision) {
                self.note_refusal(&open, &decision);
                return rpc.respond(rpc_id, answer);
            }
        }
        self.open.push(open);
        self.flush().await;
        let _ = self.events.send(AgentEvent::Approval(request)).await;
    }

    /// `None` when the approval is no longer open.
    async fn decide(&mut self, id: &str, decision: &Decision) -> Option<Result<(), AgentError>> {
        let place = self.open.iter().position(|open| open.id == id)?;
        let answer = match self.open[place].answer(decision) {
            Ok(answer) => answer,
            Err(why) => return Some(Err(why)),
        };
        let open = self.open.remove(place);
        self.note_refusal(&open, decision);
        self.session.server.rpc.respond(open.rpc_id, answer);
        let _ = self.events.send(AgentEvent::ApprovalGone(open.id)).await;
        Some(Ok(()))
    }

    /// Takes questions back that agy no longer waits for.
    async fn withdraw(&mut self, gone: impl Fn(&Open) -> bool) {
        let (gone, open) = std::mem::take(&mut self.open).into_iter().partition(gone);
        self.open = open;
        let gone: Vec<Open> = gone;
        for open in gone {
            let answer = open.cancelled();
            self.session.server.rpc.respond(open.rpc_id, answer);
            let _ = self.events.send(AgentEvent::ApprovalGone(open.id)).await;
        }
    }

    async fn withdraw_all(&mut self) {
        self.withdraw(|_| true).await;
    }

    fn note_refusal(&mut self, open: &Open, decision: &Decision) {
        if *decision == Decision::Deny {
            self.refused.extend(open.tool_call.clone());
        }
    }

    async fn tell_step(&mut self, news: Option<StepNews>) {
        if let Some(news) = news {
            self.flush().await;
            let _ = self.events.send(AgentEvent::Step(news)).await;
        }
    }

    async fn tell(&mut self, activity: Option<String>) {
        let Some(activity) = activity.filter(|activity| *activity != self.activity) else {
            return;
        };
        self.activity.clone_from(&activity);
        self.flush().await;
        let _ = self.events.send(AgentEvent::Activity(activity)).await;
    }

    async fn flush(&mut self) {
        if let Some(event) = self.live.flush() {
            let _ = self.events.send(event).await;
        }
    }
}

/// The tokens of the turn, where agy reports them.
fn read_usage(answer: &Value) -> Option<MorseUsage> {
    let places = [
        &answer["usage"],
        &answer["_meta"]["antigravity"]["turnUsage"],
    ];
    places.into_iter().find_map(|usage| {
        let count = |name: &str| usage[name].as_u64();
        let (input, output) = (count("inputTokens"), count("outputTokens"));
        (input.is_some() || output.is_some()).then(|| MorseUsage {
            requests: 1,
            prompt_tokens: input.unwrap_or(0),
            cached_tokens: count("cachedReadTokens").unwrap_or(0),
            completion_tokens: output.unwrap_or(0),
            cost: None,
            context_tokens: 0,
        })
    })
}
