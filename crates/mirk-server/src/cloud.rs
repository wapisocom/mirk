//! Codex chats that run in the cloud, and the chats of earlier versions' cloud agents.
//!
//! Codex works with the person's own sign-in ([`mirk_bridge::agents::codex_cloud`]). OpenAI offers
//! no way to read a cloud answer again later, so every piece is saved as soon as it arrives.
//! Mirk no longer connects to Claude, Antigravity and Jules in the cloud: those chats can be read,
//! and handed to a model of this computer.

use super::*;
use crate::agent_turns::LiveTurn;
use mirk_bridge::agents::{codex_cloud, Access, AgentError, AgentEvent, TurnRequest, TurnStatus};
use mirk_bridge::ProviderProbeDetail;
use mirk_store::{ChatThreadSummary, CloudThread, CLAUDE_REMOTE};

const CODEX: &str = "codex";
const CODEX_SOURCE: &str = "codex_cloud";
const CODEX_AGENT: Agent = Agent {
    source: CODEX_SOURCE,
    name: "Codex · Cloud",
};

/// Who answers in a chat with an agent that works elsewhere.
pub(crate) struct Agent {
    pub(crate) source: &'static str,
    pub(crate) name: &'static str,
}

/// Where a Codex chat stands, stored as [`CloudThread::reference`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Progress {
    session_id: Option<String>,
    /// The awaited answer as far as it was written.
    draft: String,
}

impl Progress {
    fn of(record: &CloudThread) -> Self {
        serde_json::from_str(&record.reference).unwrap_or_default()
    }

    fn json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }

    fn without_draft(mut self) -> Self {
        self.draft.clear();
        self
    }
}

pub(crate) fn is_codex(thread: &ChatThreadSummary) -> bool {
    thread.source_agent == CODEX_SOURCE
}

/// The cloud agent of an earlier version that this chat was with.
fn former_agent(source_agent: &str) -> Option<&'static str> {
    match source_agent {
        "claude_cloud" => Some("Claude"),
        "antigravity_cloud" => Some("Antigravity"),
        "jules_cloud" => Some("Jules"),
        _ => None,
    }
}

/// Whether the messages of this chat came from the cloud, at least the first ones.
pub(crate) fn is_cloud_chat(thread: &ChatThreadSummary) -> bool {
    is_codex(thread) || former_agent(&thread.source_agent).is_some()
}

/// Why this chat takes no message, or `None` when it does. After a hand-off it goes on here.
pub(crate) fn read_only(state: &AppState, thread: &ChatThreadSummary) -> Option<String> {
    let why = match former_agent(&thread.source_agent) {
        Some(name) => format!(
            "Mirk no longer connects to {name} in the cloud, so this chat can only be read. Hand it \
             to a model on this computer to go on."
        ),
        None if remote_sessions::is_gone(state, thread) => remote_sessions::GONE.into(),
        None => return None,
    };
    let messages = state.store.list_messages(&thread.thread_id);
    if messages.is_ok_and(|all| all.iter().any(|m| m.handoff.is_some())) {
        return None;
    }
    Some(why)
}

pub(crate) fn reply_message(
    thread_id: &str,
    message_id: String,
    agent: &Agent,
    text: String,
) -> ChatMessageRecord {
    ChatMessageRecord {
        message_id,
        thread_id: thread_id.into(),
        seq: 0,
        role: "assistant".into(),
        content: text,
        model_slug: None,
        model_name: Some(agent.name.into()),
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

/// A note of Mirk below the text it is about, if there is any.
fn with_note(text: &str, note: &str) -> String {
    let text = text.trim_end();
    if text.is_empty() {
        note.to_string()
    } else {
        format!("{text}\n\n> {note}")
    }
}

pub(crate) fn show(
    state: &AppState,
    thread: &ChatThreadSummary,
    agent: &Agent,
    phase: &str,
    detail: &str,
) {
    let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
        session_id: thread.session_id.clone(),
        agent_source: agent.source.into(),
        model_name: agent.name.into(),
        phase: phase.into(),
        detail: detail.into(),
        subagent_label: None,
        progress_pct: if phase == "writing" { 70 } else { 40 },
    });
}

pub(crate) fn show_draft(
    state: &AppState,
    thread: &ChatThreadSummary,
    agent: &Agent,
    task_id: &str,
    text: &str,
) {
    show(state, thread, agent, "writing", "Writing the answer");
    let _ = state.events_tx.send(ServerWsEvent::AgentStreamChunk {
        session_id: thread.session_id.clone(),
        job_id: task_id.into(),
        stream: mirk_core::protocol::StreamChannel::AssistantDraft,
        line: redact_sensitive_text(text),
    });
}

/// The work happens elsewhere, so nothing here waits for an approval.
pub(crate) fn begin(
    state: &AppState,
    thread: &ChatThreadSummary,
    task_id: &str,
    engine: EngineId,
) -> Result<()> {
    let session_id = &thread.session_id;
    state.store.drop_final_approval(session_id, task_id)?;
    let event = SessionEvent::PlanReady {
        selected_engine: engine,
        recommended_skills: Vec::new(),
        skills_need_confirm: false,
    };
    state.handle_apply_event(session_id, event)?;
    Ok(())
}

/// Ends the turn with an answer. `key` is its name at the source, when it is read from there too.
pub(crate) fn finish(
    state: &AppState,
    thread: &ChatThreadSummary,
    task_id: String,
    prompt: &str,
    agent: &Agent,
    text: String,
    key: Option<String>,
) -> axum::response::Response {
    let id = &thread.thread_id;
    let message = reply_message(id, new_id("m"), agent, text);
    let task = ThreadTaskItem {
        task_id,
        thread_id: id.clone(),
        step_index: 0,
        title: prompt.chars().take(72).collect(),
        status: "completed".into(),
        model_name: agent.name.into(),
        effort: String::new(),
    };
    let digest = Sha256::digest(message.content.as_bytes());
    let digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let event = SessionEvent::ExecutionFinished {
        exit_code: 0,
        output_digest: format!("sha256:{digest}"),
        touched_files: Vec::new(),
    };
    let key = key.as_deref();
    let saved = state.record_keyed_chat_step(&thread.session_id, &task, &message, key, event);
    if let Err(err) = saved {
        return internal_error("Recording the cloud reply", &err);
    }
    Json(serde_json::json!({
        "status": "completed",
        "thread": state.store.get_thread(id).ok().flatten(),
        "messages": state.store.list_messages(id).unwrap_or_default(),
        "tasks": state.store.list_thread_tasks(id).unwrap_or_default(),
        "session": state.store.get_or_create_session(&thread.session_id).ok(),
    }))
    .into_response()
}

/// One turn of a Codex cloud chat. The prompt is already saved.
pub(crate) async fn run_codex_message(
    state: AppState,
    thread: ChatThreadSummary,
    task_id: String,
    prompt: String,
) -> axum::response::Response {
    let refuse = |status: StatusCode, why: &str| {
        reject_chat_turn(&state, &thread, &task_id, &prompt, status, why)
    };
    let mut record = match state.store.get_cloud_thread(&thread.thread_id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            return refuse(
                StatusCode::CONFLICT,
                "This cloud chat has no record any more.",
            )
        }
        Err(err) => return internal_error("Reading the cloud chat", &err),
    };
    // Codex takes the repository from the folder. Without one it works without a repository.
    let cwd = match thread.working_dir {
        Some(_) => match state.thread_working_dir(&thread) {
            Ok(dir) => dir,
            Err(err) => return refuse(StatusCode::CONFLICT, &err.to_string()),
        },
        None => std::env::temp_dir(),
    };
    let program = match codex_program(&state).await {
        Ok(program) => program,
        Err(why) => return refuse(StatusCode::SERVICE_UNAVAILABLE, &why),
    };
    if let Err(err) = begin(&state, &thread, &task_id, EngineId::Codex) {
        return internal_error("Starting Codex in the cloud", &err);
    }
    let agent = &CODEX_AGENT;
    let detail = "Sending to Codex in the cloud";
    show(&state, &thread, agent, "thinking", detail);
    if let Err(err) = state.wait_for_free_chat(&thread.thread_id).await {
        return refuse(StatusCode::CONFLICT, &err.to_string());
    }
    let progress = Progress::of(&record).without_draft();
    let request = TurnRequest {
        program: Some(program),
        cwd,
        prompt: prompt.clone(),
        model: None,
        effort: None,
        access: Access::FullAuto,
        session_id: progress.session_id.clone(),
        fork: false,
        client_id: task_id.clone(),
        images: Vec::new(),
        context_window: None,
    };
    let turn = match codex_cloud::start_turn(request).await {
        Ok(turn) => turn,
        Err(err) => return refuse(StatusCode::BAD_GATEWAY, &err.to_string()),
    };
    // From here on Codex has the message, also when Mirk is closed.
    record.reference = progress.json();
    record.run_id = Some(task_id.clone());
    record.task_id = Some(task_id.clone());
    if let Err(err) = state.store.save_cloud_thread(&record) {
        warn!("noting an awaited cloud answer failed: {err}");
    }
    let save = {
        let (state, thread_id, run_id) = (state.clone(), thread.thread_id.clone(), task_id.clone());
        move |event: &AgentEvent| state.save_cloud_progress(&thread_id, &run_id, event)
    };
    let provider = ProviderId::OpenAiCodex;
    let mut live = LiveTurn::new(&state, &thread, &task_id, provider, turn, save);
    while let Some(event) = live.events.recv().await {
        live.note(&event);
        match event {
            AgentEvent::Text(text) => show_draft(&state, &thread, agent, &task_id, &text),
            AgentEvent::Activity(line) => show(&state, &thread, agent, "working", &line),
            _ => {}
        }
    }
    let (outcome, _) = live.outcome().await;
    let draft = match state.end_cloud_run(&thread.thread_id, &task_id) {
        Some(progress) => progress.draft,
        None => return refuse(StatusCode::CONFLICT, "This message was stopped."),
    };
    let text = match outcome {
        Ok(done) if done.status == TurnStatus::Stopped => {
            with_note(&done.reply, "This task was stopped in the cloud.")
        }
        Ok(done) if done.reply.trim().is_empty() => {
            "Codex finished without a written answer. Open chatgpt.com/codex to see what it did."
                .to_string()
        }
        Ok(done) => done.reply,
        Err(err) => {
            let status = match err {
                AgentError::NotSignedIn(_) => StatusCode::UNAUTHORIZED,
                AgentError::Busy(_) => StatusCode::CONFLICT,
                _ => StatusCode::BAD_GATEWAY,
            };
            let text = redact_sensitive_text(&draft);
            return refuse(status, &with_note(&text, &err.to_string()));
        }
    };
    let text = redact_sensitive_text(&text);
    finish(&state, &thread, task_id, &prompt, agent, text, None)
}

impl AppState {
    /// Saves the id of a new cloud chat, and the answer while it is awaited.
    fn save_cloud_progress(&self, thread_id: &str, run_id: &str, event: &AgentEvent) {
        let _one = self.cloud_records();
        let Ok(Some(mut record)) = self.store.get_cloud_thread(thread_id) else {
            return;
        };
        let mut progress = Progress::of(&record);
        match event {
            // Also after a Stop: the chat goes on there with the next message.
            AgentEvent::Session { id, .. } => progress.session_id = Some(id.clone()),
            AgentEvent::Text(text) if record.run_id.as_deref() == Some(run_id) => {
                progress.draft.clone_from(text);
            }
            _ => return,
        }
        record.reference = progress.json();
        if let Err(err) = self.store.save_cloud_thread(&record) {
            warn!("saving a cloud chat's position failed: {err}");
        }
    }

    /// Ends the wait for an answer. Only one caller gets it, so it is written into the chat once.
    fn end_cloud_run(&self, thread_id: &str, run_id: &str) -> Option<Progress> {
        let _one = self.cloud_records();
        let record = self.store.get_cloud_thread(thread_id).ok().flatten()?;
        let progress = Progress::of(&record);
        let next = progress.clone().without_draft().json();
        let ended = self.store.finish_cloud_run(thread_id, run_id, &next);
        ended.unwrap_or(false).then_some(progress)
    }

    pub(crate) fn cloud_records(&self) -> std::sync::MutexGuard<'_, ()> {
        self.cloud_records.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notes in the chat that Mirk stopped listening. Codex itself works on: only its own page can
    /// stop it. Nothing is written when the chat goes away.
    pub(crate) fn stop_cloud_run(&self, session_id: &str, chat_goes_away: bool) {
        let Ok(Some(record)) = self.store.cloud_thread_of_session(session_id) else {
            return;
        };
        if record.engine == CLAUDE_REMOTE {
            return remote_sessions::stop(self, &record, chat_goes_away);
        }
        let Some(run_id) = &record.run_id else { return };
        let Some(progress) = self.end_cloud_run(&record.thread_id, run_id) else {
            return;
        };
        if chat_goes_away {
            return;
        }
        let text = redact_sensitive_text(&progress.draft);
        let text = with_note(&text, codex_cloud::STOPPED_NOTE);
        let note = reply_message(&record.thread_id, new_id("m"), &CODEX_AGENT, text);
        if let Err(err) = self.store.append_message(&note) {
            warn!("saving a note in a cloud chat failed: {err}");
        }
    }

    /// Answers that were awaited when Mirk was closed cannot be read any more: what had arrived
    /// goes into the chat, with a note where to find the rest.
    pub(crate) fn settle_cloud_runs(&self) {
        let records = match self.store.awaited_cloud_threads() {
            Ok(records) => records,
            Err(err) => {
                warn!("reading the awaited cloud replies failed: {err}");
                return;
            }
        };
        for record in records {
            if record.engine == CLAUDE_REMOTE {
                remote_sessions::settle(self, &record);
                continue;
            }
            let Some(run_id) = &record.run_id else {
                continue;
            };
            let Some(progress) = self.end_cloud_run(&record.thread_id, run_id) else {
                continue;
            };
            // Written by the recovery of the interrupted turn.
            let task = record.task_id.as_deref().unwrap_or_default();
            let recovery_note = format!("error-restart-{task}");
            let messages = self.store.list_messages(&record.thread_id);
            let noted = messages.is_ok_and(|m| m.iter().any(|m| m.message_id == recovery_note));
            let text = redact_sensitive_text(&progress.draft);
            let text = match (noted, record.engine == CODEX) {
                (true, _) if text.trim().is_empty() => continue,
                (true, _) => text,
                (false, true) => with_note(&text, codex_cloud::STOPPED_NOTE),
                (false, false) => {
                    let page = record.url.as_deref().map(|url| format!(": {url}"));
                    format!(
                        "Mirk no longer connects to this cloud agent, so its answer does not \
                         appear here. See it on the agent's own page{}",
                        page.unwrap_or_else(|| ".".into())
                    )
                }
            };
            let id = format!("cloud-{run_id}");
            let message = reply_message(&record.thread_id, id, &CODEX_AGENT, text);
            let saved = self.store.insert_message_before(&message, &recovery_note);
            if let Err(err) = saved {
                warn!("saving a late cloud reply failed: {err}");
            }
        }
    }
}

/// Whether Codex can work in the cloud on this computer, or what is missing.
async fn codex_program(state: &AppState) -> Result<PathBuf, String> {
    let list = state.provider_list_or_wait().await;
    let codex = list
        .details
        .iter()
        .find(|d| d.report.provider_id == ProviderId::OpenAiCodex);
    let program = codex.and_then(|d| d.report.binary_path.as_ref());
    let (Some(codex), Some(program)) = (codex, program) else {
        return Err("Codex is still being set up. Try again in a moment.".into());
    };
    if let Some(why) = missing(codex) {
        return Err(why.into());
    }
    let program = PathBuf::from(program);
    if mirk_bridge::cloud::codex_works_in_cloud(&program).await == Some(false) {
        return Err("This version of Codex cannot work in the cloud. Update Codex.".into());
    }
    Ok(program)
}

fn missing(codex: &ProviderProbeDetail) -> Option<&'static str> {
    let report = &codex.report;
    if !report.installed {
        Some("Codex is not installed yet.")
    } else if !report.authenticated {
        Some("Sign in to Codex with your ChatGPT account first.")
    } else if report.auth_detail.to_ascii_lowercase().contains("api key") {
        Some("Codex works in the cloud only with a ChatGPT sign-in, not with an API key.")
    } else if !report.enabled {
        Some("Codex is switched off in Mirk.")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP

pub(crate) async fn remote_status_handler(
    State(state): State<AppState>,
) -> axum::response::Response {
    let reason = codex_program(&state).await.err();
    Json(serde_json::json!({
        "codex_cloud": { "available": reason.is_none(), "reason": reason }
    }))
    .into_response()
}

#[derive(Deserialize)]
pub(crate) struct NewCodexThreadBody {
    /// The name of a project, whose folder tells Codex the repository.
    folder_id: Option<String>,
    /// A cloud chat to continue: its id or its address.
    session_id: Option<String>,
}

/// The id in `text`: a UUID, or the last part of an address below `chatgpt.com/codex`.
fn session_id_in(text: &str) -> Option<String> {
    let text = text.trim();
    if let Ok(id) = Uuid::parse_str(text) {
        return Some(id.to_string());
    }
    let address = text.strip_prefix("https://").unwrap_or(text);
    let path = address
        .strip_prefix("www.")
        .unwrap_or(address)
        .strip_prefix("chatgpt.com/codex/")?;
    let path = path.split(['?', '#']).next()?;
    let last = path.trim_end_matches('/').rsplit('/').next()?;
    Uuid::parse_str(last).ok().map(|id| id.to_string())
}

/// An empty Codex cloud chat; the first message starts the task.
pub(crate) async fn create_codex_thread_handler(
    State(state): State<AppState>,
    Json(body): Json<NewCodexThreadBody>,
) -> axum::response::Response {
    let given = |text: Option<String>| text.filter(|t| !t.trim().is_empty());
    let session_id = match given(body.session_id) {
        None => None,
        Some(text) => match session_id_in(&text) {
            Some(id) => Some(id),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "This is not a Codex cloud chat. Copy its address from chatgpt.com/codex.",
                )
            }
        },
    };
    if let Some(id) = &session_id {
        match state.codex_thread_with(id) {
            Ok(Some(thread_id)) => {
                return Json(serde_json::json!({ "thread_id": thread_id })).into_response()
            }
            Ok(None) => {}
            Err(err) => return internal_error("Looking for the cloud chat", &err),
        }
    }
    let (folder, dir) = match given(body.folder_id) {
        None => ("Codex".to_string(), None),
        Some(folder) => match state.store.get_folder_working_dir(&folder) {
            Ok(Some(dir)) => (folder, Some(dir)),
            Ok(None) => return json_error(StatusCode::NOT_FOUND, "This project has no folder."),
            Err(err) => return internal_error("Reading the project", &err),
        },
    };
    let id = new_id("th");
    let progress = Progress {
        session_id,
        draft: String::new(),
    };
    let made = state
        .store
        .create_thread_full(
            &id,
            &folder,
            dir.as_deref(),
            "New chat",
            CODEX_SOURCE,
            None,
            None,
            0,
        )
        .and_then(|_| {
            state.store.save_cloud_thread(&CloudThread {
                thread_id: id.clone(),
                engine: CODEX.into(),
                repo: None,
                reference: progress.json(),
                run_id: None,
                task_id: None,
                url: None,
            })
        });
    match made {
        Ok(()) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "thread_id": id })),
        )
            .into_response(),
        Err(err) => internal_error("Creating the cloud chat", &err),
    }
}

impl AppState {
    /// The chat that already continues this cloud session: two would write into the same task.
    fn codex_thread_with(&self, session_id: &str) -> Result<Option<String>> {
        for thread in self.store.list_threads()?.iter().filter(|t| is_codex(t)) {
            let record = self.store.get_cloud_thread(&thread.thread_id)?;
            let progress = record.as_ref().map(Progress::of).unwrap_or_default();
            if progress.session_id.as_deref() == Some(session_id) {
                return Ok(Some(thread.thread_id.clone()));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_chats_are_found_by_id_or_address() {
        let id = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        for good in [
            id.to_string(),
            format!(" https://chatgpt.com/codex/tasks/{id}?tab=1 "),
            format!("chatgpt.com/codex/{id}/"),
        ] {
            assert_eq!(session_id_in(&good).as_deref(), Some(id), "{good}");
        }
        for bad in [
            "--last".to_string(),
            "https://chatgpt.com/codex/".to_string(),
            format!("https://example.com/codex/{id}"),
            format!("https://chatgpt.com/share/{id}"),
        ] {
            assert_eq!(session_id_in(&bad), None, "{bad}");
        }
    }
}
