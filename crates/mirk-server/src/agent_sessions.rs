//! The sessions that Claude Code, Codex and Antigravity have right now, wherever they were started.
//!
//! Asking a tool starts its program, so a page always gets the last known list at once and hears
//! `AgentSessionsUpdated` when the check in the background found something else.

use super::*;
use mirk_bridge::agents::{self, AgentKind, SessionInfo};

/// A tool is asked at most this often, and only when a page wants the list.
const PAUSE: Duration = Duration::from_secs(20);
const LIMIT: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct AgentSessions {
    tools: Mutex<HashMap<AgentKind, Known>>,
}

#[derive(Default)]
struct Known {
    sessions: Vec<SessionInfo>,
    error: Option<String>,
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

/// The program of every tool that is installed and switched on.
async fn usable_tools(state: &AppState) -> HashMap<AgentKind, Option<PathBuf>> {
    let list = match state.known_provider_list() {
        Some(list) => Some(list),
        None => state.provider_list().await,
    };
    let reports = list.iter().flat_map(|list| &list.reports);
    reports
        .filter(|r| r.installed && r.enabled)
        .filter_map(|r| {
            let program = r.binary_path.as_ref().map(PathBuf::from);
            Some((AgentKind::from_provider(r.provider_id)?, program))
        })
        .collect()
}

impl AppState {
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
            let mut newer = Vec::new();
            let changed = {
                let mut tools = state.agent_sessions.tools();
                let known = tools.entry(kind).or_default();
                let first = known.checked_at.is_none();
                known.running = false;
                known.checked_at = Some(Utc::now().to_rfc3339());
                let (sessions, error) = match answer {
                    Ok(sessions) => (sessions, None),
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
            sessions.extend(known.sessions.iter().cloned());
            if let Some(why) = &known.error {
                errors.push(serde_json::json!({ "kind": kind, "message": why }));
            }
            checked_at = checked_at.max(known.checked_at.clone());
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at_ms));
    let sessions: Vec<_> = sessions
        .into_iter()
        .map(|session| {
            let thread = state.store.thread_of_agent_session(&session.id);
            let mut row = serde_json::json!(session);
            row["thread_id"] = serde_json::json!(thread.ok().flatten());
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
    match found() {
        Ok(Some(thread_id)) => return answer(&thread_id),
        Ok(None) => {}
        Err(err) => return internal_error("Looking for the chat", &err),
    }
    let session = state.agent_sessions.tools().get(&body.kind).and_then(|k| {
        let mut sessions = k.sessions.iter();
        sessions.find(|s| s.id == body.id).cloned()
    });
    let Some(session) = session else {
        return json_error(StatusCode::NOT_FOUND, "This session no longer exists.");
    };
    let (reader, kind, id) = (state.clone(), body.kind, body.id.clone());
    let import = move || reader.import_opened_session(kind, &id);
    if let Ok(Some(thread_id)) = tokio::task::spawn_blocking(import).await {
        return answer(&thread_id);
    }
    let Some(cwd) = session.cwd.as_deref() else {
        return json_error(StatusCode::CONFLICT, "This session has no project folder.");
    };
    let dir = match paths::validate_user_dir(cwd, &state.allowed_roots) {
        Ok(dir) => dir.to_string_lossy().into_owned(),
        Err(why) => {
            let why = format!("The folder of this session cannot be used: {why}");
            return json_error(StatusCode::CONFLICT, &why);
        }
    };
    let dir = paths::stored_dir_input(&dir);
    let folder = Path::new(dir.as_ref()).file_name();
    let folder = folder.map_or("Project".into(), |name| name.to_string_lossy());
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
        Ok(()) => answer(&id),
        Err(err) => internal_error("Opening the session", &err),
    }
}

/// Without it the chat would look as if the session were empty. An `error-` message is Mirk's own
/// and is never sent to a tool.
fn earlier_messages_note(thread_id: &str, kind: AgentKind) -> ChatMessageRecord {
    ChatMessageRecord {
        message_id: format!("error-earlier-{thread_id}"),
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
        needs_approval: false,
        created_at: Utc::now().to_rfc3339(),
    }
}
