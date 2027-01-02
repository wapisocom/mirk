//! The sessions that Claude Code, Codex and Antigravity have right now, wherever they were started.
//!
//! Asking a tool starts its program, so a page always gets the last known list at once and hears
//! `AgentSessionsUpdated` when the check in the background found something else.

use super::*;
use mirk_bridge::agents::{self, AgentKind, SessionInfo};
use mirk_store::RemoteMark;

/// A tool is asked at most this often, and only when a page wants the list. Pages ask every 60
/// seconds; with the same time here, about every second question would come a moment too early.
const PAUSE: Duration = Duration::from_secs(55);
const LIMIT: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct AgentSessions {
    tools: Mutex<HashMap<AgentKind, Known>>,
}

#[derive(Default)]
struct Known {
    sessions: Vec<SessionInfo>,
    error: Option<String>,
    /// When `sessions` came from the tool. A failure does not make an old list newer.
    checked_at: Option<String>,
    /// The tool has answered with a list at least once.
    listed: bool,
    asked: Option<Instant>,
    running: bool,
}

impl AgentSessions {
    fn tools(&self) -> std::sync::MutexGuard<'_, HashMap<AgentKind, Known>> {
        self.tools.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Notes in their chats that these sessions were opened for another device. Returns whether that is
/// news.
pub(crate) fn mark_remote(store: &MirkStore, sessions: &[RemoteMark]) -> bool {
    match store.mark_remote_sessions(sessions) {
        Ok(new) => new > 0,
        Err(err) => {
            warn!("marking remote sessions failed: {err}");
            false
        }
    }
}

/// The tool whose sessions a history source holds, when they can be remote.
pub(crate) fn tool_of_source(source: ExternalAgentSource) -> Option<&'static str> {
    let kind = match source {
        ExternalAgentSource::ClaudeCode | ExternalAgentSource::ClaudeApp => AgentKind::Claude,
        ExternalAgentSource::CodexCli => AgentKind::Codex,
        ExternalAgentSource::Antigravity => AgentKind::Antigravity,
        _ => return None,
    };
    Some(agent_turns::tool_name(kind))
}

/// The program of every tool that is installed and switched on.
async fn usable_tools(state: &AppState) -> HashMap<AgentKind, Option<PathBuf>> {
    let tools = state.tools().await.unwrap_or_default().into_iter();
    tools
        .filter(|tool| tool.installed && tool.enabled)
        .filter_map(|tool| Some((AgentKind::from_provider(tool.provider)?, tool.program)))
        .collect()
}

/// What a tool answered to the question for its sessions.
type Listed = Result<Vec<SessionInfo>, String>;

impl AppState {
    /// Finds the remote ones among the sessions of a tool, and marks the chats that have them.
    async fn find_remote_sessions(
        &self,
        kind: AgentKind,
        answer: Listed,
    ) -> (Listed, HashSet<String>) {
        let state = self.clone();
        let work = tokio::task::spawn_blocking(move || {
            let listed = answer.as_deref().unwrap_or_default();
            let home = state.discovery.home();
            let remote = agents::remote_sessions(kind, &home, listed);
            let mut names = match kind {
                AgentKind::Claude => agents::running_claude_bridges(&home),
                _ => HashMap::new(),
            };
            let sessions: Vec<_> = remote
                .iter()
                .map(|id| RemoteMark {
                    tool: agent_turns::tool_name(kind).into(),
                    id: id.clone(),
                    names: names.remove(id).unwrap_or_default(),
                })
                .collect();
            if mark_remote(&state.store, &sessions) && kind == AgentKind::Claude {
                state.tell_remote_sessions_changed();
                state.tell_chats_changed();
            }
            (answer, remote)
        });
        work.await.unwrap_or_else(|_| {
            let why = format!("The sessions of {} cannot be read right now.", kind.name());
            (Err(why), HashSet::new())
        })
    }

    fn check_agent_sessions(&self, kind: AgentKind, program: Option<PathBuf>) {
        {
            let mut tools = self.agent_sessions.tools();
            let known = tools.entry(kind).or_default();
            if known.running || known.asked.is_some_and(|at| at.elapsed() < PAUSE) {
                return;
            }
            known.running = true;
            known.asked = Some(Instant::now());
        }
        let state = self.clone();
        tokio::spawn(async move {
            // A task of its own, so that a failure there does not leave the tool "running".
            let check = tokio::spawn(agents::live_sessions(kind, program));
            let answer = match tokio::time::timeout(LIMIT, check).await {
                Ok(Ok(answer)) => answer.map_err(|err| err.to_string()),
                _ => Err(format!("{} does not answer right now.", kind.name())),
            };
            let (answer, remote) = state.find_remote_sessions(kind, answer).await;
            let mut newer = Vec::new();
            let changed = {
                let mut tools = state.agent_sessions.tools();
                let known = tools.entry(kind).or_default();
                let first = !known.listed && known.error.is_none();
                known.running = false;
                if answer.is_ok() {
                    known.checked_at = Some(Utc::now().to_rfc3339());
                }
                let (sessions, error) = match answer {
                    Ok(mut sessions) => {
                        // Once remote, a session stays so, also when it is not open that way now.
                        let was = |id: &str| known.sessions.iter().any(|s| s.remote && s.id == id);
                        for session in &mut sessions {
                            session.remote |= remote.contains(&session.id) || was(&session.id);
                        }
                        (sessions, None)
                    }
                    // The last list is still the best guess.
                    Err(why) => (known.sessions.clone(), Some(why)),
                };
                let changed = first || known.sessions != sessions || known.error != error;
                // Without an earlier list nothing is known to be new. The history scan at the start
                // reads what was written before.
                if known.listed {
                    let is_new = |s: &&SessionInfo| !known.sessions.contains(s);
                    newer.extend(sessions.iter().filter(is_new).cloned());
                }
                known.listed |= error.is_none();
                known.sessions = sessions;
                known.error = error;
                changed
            };
            if changed {
                let _ = state.events_tx.send(ServerWsEvent::AgentSessionsUpdated);
            }
            // Somebody may have written in the session of a chat.
            for session in newer {
                state.sync_changed_session(&session.id).await;
            }
        });
    }
}

pub(crate) async fn list_handler(State(state): State<AppState>) -> axum::response::Response {
    let usable = usable_tools(&state).await;
    for (kind, program) in &usable {
        state.check_agent_sessions(*kind, program.clone());
    }
    let (mut sessions, mut errors, mut checked_at) = (Vec::new(), Vec::new(), None);
    {
        let tools = state.agent_sessions.tools();
        for kind in AgentKind::ALL {
            let Some(known) = tools.get(&kind).filter(|_| usable.contains_key(&kind)) else {
                continue;
            };
            let listed = known.sessions.iter().cloned();
            sessions.extend(listed.map(|session| (session, known.checked_at.clone())));
            if let Some(why) = &known.error {
                errors.push(serde_json::json!({ "kind": kind, "message": why }));
            }
            checked_at = checked_at.max(known.checked_at.clone());
        }
    }
    sessions.sort_by_key(|(s, _)| std::cmp::Reverse(s.updated_at_ms));
    let sessions: Vec<_> = sessions
        .into_iter()
        .map(|(session, checked_at)| {
            let store = &state.store;
            let thread = store.thread_of_agent_session(&session.id);
            // Its transcript may have told more than the tool does.
            let marked = store.is_remote_session(agent_turns::tool_name(session.kind), &session.id);
            // Its chat was deleted in Mirk. The session itself is still there and can be opened.
            let deleted = store.is_external_session_tombstoned(&session.id);
            let mut row = serde_json::json!(session);
            row["thread_id"] = serde_json::json!(thread.ok().flatten());
            row["remote"] = (session.remote || marked.unwrap_or(false)).into();
            row["deleted"] = deleted.unwrap_or(false).into();
            row["checked_at"] = serde_json::json!(checked_at);
            row
        })
        .collect();
    Json(serde_json::json!({
        "sessions": sessions, "errors": errors, "checked_at": checked_at
    }))
    .into_response()
}

#[derive(Deserialize)]
pub(crate) struct OpenBody {
    kind: AgentKind,
    id: String,
}

/// The chat of a session: the one that has it, else an imported one, else a new one that goes on
/// in the session.
pub(crate) async fn open_handler(
    State(state): State<AppState>,
    Json(body): Json<OpenBody>,
) -> axum::response::Response {
    // Two clicks must not make two chats.
    static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = OPENING.lock().await;
    let found = || state.store.thread_of_agent_session(&body.id);
    let answer =
        |thread_id: &str| Json(serde_json::json!({ "thread_id": thread_id })).into_response();
    let session = state.agent_sessions.tools().get(&body.kind).and_then(|k| {
        let mut sessions = k.sessions.iter();
        sessions.find(|s| s.id == body.id).cloned()
    });
    let is_remote = session.as_ref().is_some_and(|session| session.remote);
    // Its chat may be a new one, which then belongs in the list of remote chats too.
    let mark = || {
        if is_remote {
            let mark = RemoteMark {
                tool: agent_turns::tool_name(body.kind).into(),
                id: body.id.clone(),
                // The next look at the running sessions adds them.
                names: Vec::new(),
            };
            mark_remote(&state.store, &[mark]);
        }
    };
    match found() {
        Ok(Some(thread_id)) => {
            mark();
            return answer(&thread_id);
        }
        Ok(None) => {}
        Err(err) => return internal_error("Looking for the chat", &err),
    }
    let Some(session) = session else {
        return json_error(StatusCode::NOT_FOUND, "This session no longer exists.");
    };
    let (reader, kind, id) = (state.clone(), body.kind, body.id.clone());
    let import = move || reader.import_opened_session(kind, &id);
    if let Ok(Some(thread_id)) = tokio::task::spawn_blocking(import).await {
        mark();
        return answer(&thread_id);
    }
    let Some(cwd) = session.cwd.as_deref() else {
        return json_error(StatusCode::CONFLICT, "This session has no project folder.");
    };
    let dir = match state.places.check(cwd) {
        Ok(dir) => dir.to_string_lossy().into_owned(),
        Err(why) => {
            let why = format!("The folder of this session cannot be used: {why}");
            return json_error(StatusCode::CONFLICT, &why);
        }
    };
    let dir = paths::stored_dir_input(&dir);
    let of_copy = state.store.place_in_copy(&dir).ok().flatten();
    let folder = match &of_copy {
        Some(copy) => copy.project.as_str().into(),
        None => Path::new(dir.as_ref())
            .file_name()
            .map_or("Project".into(), |name| name.to_string_lossy()),
    };
    let title: String = match session.title.trim() {
        "" => "New chat".to_string(),
        title => title.chars().take(80).collect(),
    };
    let id = new_id("th");
    let store = &state.store;
    let made = store
        .create_thread_full(&id, &folder, Some(&dir), &title, "mirk", None, None, 0)
        .and_then(|_| {
            let tool = agent_turns::tool_name(body.kind);
            let command = agent_turns::resume_command(body.kind, &body.id);
            store.link_agent_session(&id, tool, &body.id, Some(&command), false)?;
            store.append_message(&earlier_messages_note(&id, body.kind))
        });
    match made {
        Ok(()) => {
            mark();
            answer(&id)
        }
        Err(err) => internal_error("Opening the session", &err),
    }
}

/// How the id of the note below begins.
pub(crate) const EARLIER_MESSAGES: &str = "error-earlier-";

/// Without it the chat would look as if the session were empty. An `error-` message is Mirk's own
/// and is never sent to a tool.
pub(crate) fn earlier_messages_note(thread_id: &str, kind: AgentKind) -> ChatMessageRecord {
    ChatMessageRecord {
        message_id: format!("{EARLIER_MESSAGES}{thread_id}"),
        thread_id: thread_id.to_string(),
        seq: 0,
        role: "assistant".to_string(),
        content: format!(
            "Mirk cannot show the earlier messages of this session. They are kept in {0}, and {0} \
             goes on from there.",
            kind.name()
        ),
        model_slug: None,
        model_name: Some("Mirk".to_string()),
        effort: None,
        selection_reason: None,
        saved_tokens_pct: None,
        code_diff: None,
        handoff: None,
        arbiter: None,
        pictures: Vec::new(),
        work: None,
        planning: None,
        plan_state: None,
        needs_approval: false,
        created_at: Utc::now().to_rfc3339(),
    }
}
