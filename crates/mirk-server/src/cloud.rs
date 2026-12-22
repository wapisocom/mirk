//! Cloud chats: a message goes to the vendor's cloud agent and its reply becomes a normal reply.

use super::*;
use mirk_bridge::cloud::{self, CloudCtx, CloudEngine, CloudError, CloudPoll, CloudRef};
use mirk_bridge::cloud_keys;
use mirk_store::CloudThread;

/// Pause between two looks at a running turn; it grows while nothing happens.
const POLL_MIN: Duration = Duration::from_secs(2);
const POLL_MAX: Duration = Duration::from_secs(15);

/// Vendor addresses for tests.
#[derive(Clone, Debug, Default)]
pub struct CloudBases {
    pub jules: Option<String>,
    pub gemini: Option<String>,
    pub anthropic: Option<String>,
}

fn context(state: &AppState) -> Option<CloudCtx> {
    let home = jules_home(state)?;
    let mut ctx = cloud_keys::load_cloud_ctx(&home);
    ctx.jules_base = state.jules_base.clone();
    if let Some(base) = &state.cloud_bases.gemini {
        ctx.gemini_base = base.clone();
    }
    if let Some(base) = &state.cloud_bases.anthropic {
        ctx.anthropic_base = base.clone();
    }
    Some(ctx)
}

/// The cloud agent that answers in this chat, or `None` for a chat of this computer.
pub(crate) fn engine_of(thread: &mirk_store::ChatThreadSummary) -> Option<CloudEngine> {
    [
        CloudEngine::Jules,
        CloudEngine::Antigravity,
        CloudEngine::Claude,
    ]
    .into_iter()
    .find(|e| e.source_agent() == thread.source_agent)
}

/// The stored record, or a fresh one for a Jules chat that came from the history sync.
fn record_of(
    state: &AppState,
    thread: &mirk_store::ChatThreadSummary,
    engine: CloudEngine,
) -> Result<CloudThread> {
    if let Some(record) = state.store.get_cloud_thread(&thread.thread_id)? {
        return Ok(record);
    }
    let session_id = thread
        .external_session_id
        .as_deref()
        .and_then(|id| id.strip_prefix("jules-"))
        .map(ToString::to_string);
    let reference = CloudRef {
        session_id,
        ..Default::default()
    };
    Ok(CloudThread {
        thread_id: thread.thread_id.clone(),
        engine: engine.as_str().into(),
        repo: None,
        reference: serde_json::to_string(&reference)?,
        run_id: None,
        task_id: None,
        url: None,
    })
}

fn key_of(ctx: &CloudCtx, engine: CloudEngine) -> Option<&String> {
    match engine {
        CloudEngine::Antigravity => ctx.keys.gemini.as_ref(),
        CloudEngine::Claude => ctx.keys.anthropic.as_ref(),
        _ => ctx.keys.jules.as_ref(),
    }
}

fn show_progress(
    state: &AppState,
    session_id: &str,
    engine: CloudEngine,
    job_id: &str,
    detail: &str,
    draft: &str,
) {
    let writing = !draft.is_empty();
    let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
        session_id: session_id.into(),
        agent_source: engine.source_agent().into(),
        model_name: engine.display_name().into(),
        phase: if writing { "writing" } else { "thinking" }.into(),
        detail: detail.into(),
        subagent_label: None,
        progress_pct: if writing { 70 } else { 40 },
    });
    if writing {
        let _ = state.events_tx.send(ServerWsEvent::AgentStreamChunk {
            session_id: session_id.into(),
            job_id: job_id.into(),
            stream: mirk_core::protocol::StreamChannel::AssistantDraft,
            line: draft.into(),
        });
    }
}

struct Answer {
    text: String,
    failed: bool,
    /// Only the key is missing or wrong: the answer comes once a valid one is saved.
    needs_key: bool,
}

/// Waits for the awaited answer of a chat. `None` when nobody waits for it any more.
async fn follow(
    state: &AppState,
    ctx: &CloudCtx,
    session_id: &str,
    engine: CloudEngine,
    record: &CloudThread,
    job_id: &str,
) -> Option<Answer> {
    let run_id = record.run_id.clone()?;
    let mut reference: CloudRef = serde_json::from_str(&record.reference).unwrap_or_default();
    let mut ctx = ctx.clone();
    let mut pause = POLL_MIN;
    let mut last = (String::new(), String::new());
    loop {
        let (next, answer) = match cloud::poll(&ctx, engine, &reference, &run_id).await {
            Ok(CloudPoll::Working {
                detail,
                draft,
                next,
            }) => {
                let now = (detail, draft);
                if now == last {
                    pause = (pause * 5 / 4).min(POLL_MAX);
                } else {
                    pause = POLL_MIN;
                    show_progress(state, session_id, engine, job_id, &now.0, &now.1);
                    last = now;
                }
                (Some(next), None)
            }
            Ok(CloudPoll::Done {
                reply, url, next, ..
            }) => {
                let text = match url {
                    Some(url) if !reply.contains(&url) => {
                        format!("{reply}\n\n[Open in {}]({url})", engine.display_name())
                    }
                    _ => reply,
                };
                let answer = Answer {
                    text,
                    failed: false,
                    needs_key: false,
                };
                (Some(next), Some(answer))
            }
            Ok(CloudPoll::Failed { message, next }) => {
                let answer = Answer {
                    text: message,
                    failed: true,
                    needs_key: false,
                };
                (Some(next), Some(answer))
            }
            // The agent works on without this computer's connection, so there is no time limit.
            Err(err) if err.is_retryable() => {
                pause = (pause * 2).min(POLL_MAX);
                let detail = format!("{err} Trying again…");
                show_progress(state, session_id, engine, job_id, &detail, &last.1);
                (None, None)
            }
            Err(CloudError::Key(text)) => {
                // The person may have saved another key since this turn began.
                let fresh = context(state).filter(|c| {
                    key_of(c, engine).is_some() && key_of(c, engine) != key_of(&ctx, engine)
                });
                let Some(fresh) = fresh else {
                    return Some(Answer {
                        text: CloudError::Key(text).to_string(),
                        failed: true,
                        needs_key: true,
                    });
                };
                ctx = fresh;
                (None, None)
            }
            Err(err) => {
                let answer = Answer {
                    text: err.to_string(),
                    failed: true,
                    needs_key: false,
                };
                (None, Some(answer))
            }
        };
        if let Some(next) = next {
            if next != reference {
                let json = serde_json::to_string(&next).unwrap_or_else(|_| "{}".into());
                match state
                    .store
                    .update_cloud_reference(&record.thread_id, &run_id, &json)
                {
                    Ok(true) => reference = next,
                    Ok(false) => return None,
                    Err(err) => warn!("saving a cloud chat's position failed: {err}"),
                }
            }
        }
        if let Some(answer) = answer {
            return state
                .store
                .finish_cloud_run(&record.thread_id, &run_id, None)
                .unwrap_or(true)
                .then_some(answer);
        }
        tokio::time::sleep(pause).await;
        let awaited = state.store.get_cloud_thread(&record.thread_id);
        if !matches!(&awaited, Ok(Some(r)) if r.run_id.as_deref() == Some(run_id.as_str())) {
            return None;
        }
    }
}

fn reply_message(
    thread_id: &str,
    message_id: String,
    engine: CloudEngine,
    text: String,
) -> ChatMessageRecord {
    ChatMessageRecord {
        message_id,
        thread_id: thread_id.into(),
        seq: 0,
        role: "assistant".into(),
        content: text,
        model_slug: None,
        model_name: Some(format!("{} · Cloud", engine.display_name())),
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

/// Sends the message. The Claude agent is made on first use, and once more if it was deleted.
async fn send(
    state: &AppState,
    ctx: &mut CloudCtx,
    engine: CloudEngine,
    reference: &CloudRef,
    prompt: &str,
    repo: Option<&str>,
) -> Result<cloud::Started, CloudError> {
    let first = reference.session_id.is_none();
    if engine == CloudEngine::Claude && first {
        prepare_claude(state, ctx).await?;
    }
    match cloud::start(ctx, engine, reference, prompt, repo).await {
        Err(CloudError::NotFound(_)) if engine == CloudEngine::Claude && first => {
            ctx.claude_agent_id = None;
            ctx.claude_environment_id = None;
            if let Some(home) = jules_home(state) {
                if let Err(err) = cloud_keys::save_claude_agent(&home, None) {
                    warn!("forgetting the Claude cloud agent failed: {err}");
                }
            }
            prepare_claude(state, ctx).await?;
            cloud::start(ctx, engine, reference, prompt, repo).await
        }
        other => other,
    }
}

async fn prepare_claude(state: &AppState, ctx: &mut CloudCtx) -> Result<(), CloudError> {
    // Two chats started together must not make two agents.
    static MAKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    if ctx.claude_agent_id.is_some() && ctx.claude_environment_id.is_some() {
        return Ok(());
    }
    let _making = MAKING.lock().await;
    let home = jules_home(state);
    let saved = home.as_deref().map(cloud_keys::load_cloud_ctx);
    let made = match saved.and_then(|s| s.claude_agent_id.zip(s.claude_environment_id)) {
        Some(made) => made,
        None => {
            let made = cloud::ensure_claude_agent(ctx).await?;
            if let Some(home) = &home {
                if let Err(err) = cloud_keys::save_claude_agent(home, Some(made.clone())) {
                    warn!("saving the Claude cloud agent failed: {err}");
                }
            }
            made
        }
    };
    ctx.claude_agent_id = Some(made.0);
    ctx.claude_environment_id = Some(made.1);
    Ok(())
}

/// Starts the turn and saves which answer is awaited. It runs to its end even when the turn is
/// stopped meanwhile, so the vendor never works on something Mirk does not know about.
async fn start_run(
    state: &AppState,
    ctx: &mut CloudCtx,
    thread: &mirk_store::ChatThreadSummary,
    engine: CloudEngine,
    task_id: &str,
    prompt: &str,
    mut record: CloudThread,
) -> Result<CloudThread, CloudError> {
    let reference: CloudRef = serde_json::from_str(&record.reference).unwrap_or_default();
    let repo = record.repo.clone();
    let started = send(state, ctx, engine, &reference, prompt, repo.as_deref()).await?;
    let run_id = started.run_id;
    record.reference = serde_json::to_string(&started.reference).unwrap_or_else(|_| "{}".into());
    record.run_id = Some(run_id.clone());
    record.task_id = Some(task_id.into());
    record.url = started.url.or(record.url);
    if let Err(err) = state.store.save_cloud_thread(&record) {
        // Most likely the chat was deleted meanwhile.
        if let Err(err) = cloud::cancel(ctx, engine, &started.reference, &run_id).await {
            warn!("stopping a cloud turn failed: {err}");
        }
        return Err(CloudError::Permanent(format!(
            "The cloud chat could not be saved: {err}"
        )));
    }
    if engine == CloudEngine::Jules {
        if let Some(id) = &started.reference.session_id {
            let id = format!("jules-{id}");
            if let Err(err) = state.store.own_cloud_session(&thread.thread_id, &id) {
                warn!("linking the Jules session failed: {err}");
            }
        }
    }
    let still_wanted = state
        .in_flight_chats
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&thread.session_id)
        .is_some_and(|tasks| tasks.contains(task_id));
    if !still_wanted && give_up(state, engine, &record, &run_id) {
        if let Err(err) = cloud::cancel(ctx, engine, &started.reference, &run_id).await {
            warn!("stopping a cloud turn failed: {err}");
        }
    }
    Ok(record)
}

/// Ends the wait for a turn the person stopped. `true`: the vendor has to be told.
fn give_up(state: &AppState, engine: CloudEngine, record: &CloudThread, run_id: &str) -> bool {
    let reference: CloudRef = serde_json::from_str(&record.reference).unwrap_or_default();
    let next = serde_json::to_string(&cloud::after_stop(engine, &reference, run_id)).ok();
    let stopped = matches!(
        state
            .store
            .finish_cloud_run(&record.thread_id, run_id, next.as_deref()),
        Ok(true)
    );
    if stopped && engine == CloudEngine::Jules {
        let page = record.url.as_deref().unwrap_or("https://jules.google.com");
        let text = format!(
            "Jules cannot be stopped from Mirk and keeps working on this. \
             Stop it or see the result on [jules.google.com]({page})."
        );
        let note = reply_message(&record.thread_id, new_id("m"), engine, text);
        if let Err(err) = state.store.append_message(&note) {
            warn!("saving a note in a Jules chat failed: {err}");
        }
    }
    stopped
}

/// Before the first message written here, an imported Jules chat gets what Jules did since the
/// last sync. Afterwards the sync leaves it alone.
pub(crate) async fn catch_up_with_jules(state: &AppState, thread: &mirk_store::ChatThreadSummary) {
    let Some(session) = thread.external_session_id.as_deref() else {
        return;
    };
    let Some(id) = session.strip_prefix("jules-") else {
        return;
    };
    if !matches!(state.store.get_cloud_thread(&thread.thread_id), Ok(None)) {
        return;
    }
    import_jules_sessions(state, &state.store, &mut ImportTally::default(), true).await;
    let progress = format!("jules:{id}:progress");
    if let Err(err) = state.store.drop_outdated_import(session, &progress, None) {
        warn!("removing an old Jules progress line failed: {err}");
    }
}

/// One turn of a cloud chat. The prompt is already saved.
pub(crate) async fn run_cloud_message(
    state: AppState,
    thread: mirk_store::ChatThreadSummary,
    engine: CloudEngine,
    task_id: String,
    prompt: String,
) -> axum::response::Response {
    let refuse = |status: StatusCode, why: &str| {
        reject_chat_turn(&state, &thread, &task_id, &prompt, status, why)
    };
    let Some(ctx) = context(&state) else {
        return refuse(
            StatusCode::CONFLICT,
            "Cloud chats are turned off in this Mirk.",
        );
    };
    let record = match record_of(&state, &thread, engine) {
        Ok(record) => record,
        Err(err) => return internal_error("Reading the cloud chat", &err),
    };
    if let Err(err) = state.handle_apply_event(
        &thread.session_id,
        SessionEvent::PlanReady {
            selected_engine: match engine {
                CloudEngine::Claude => EngineId::ClaudeCode,
                CloudEngine::Codex => EngineId::Codex,
                CloudEngine::Jules | CloudEngine::Antigravity => EngineId::Gemini,
            },
            recommended_skills: Vec::new(),
            skills_need_confirm: false,
        },
    ) {
        return internal_error("Starting the cloud agent", &err);
    }

    // An answer from before a restart comes first; the new message continues from it.
    if let Some(run_id) = record.run_id.clone() {
        let earlier = follow(&state, &ctx, &thread.session_id, engine, &record, &task_id).await;
        if let Some(earlier) = earlier.as_ref().filter(|a| a.needs_key) {
            return refuse(StatusCode::UNAUTHORIZED, &earlier.text);
        }
        let asked_by = record.task_id.as_deref();
        save_late_answer(&state, &thread, engine, &run_id, asked_by, earlier);
    }

    let name = engine.display_name();
    show_progress(
        &state,
        &thread.session_id,
        engine,
        &task_id,
        &format!("Sending to {name}"),
        "",
    );
    // A stop that is still on its way to the vendor goes first.
    let gate = state.cloud_gate(&thread.thread_id).lock_owned().await;
    let record = match record_of(&state, &thread, engine) {
        Ok(record) => record,
        Err(err) => return internal_error("Reading the cloud chat", &err),
    };
    let started = tokio::spawn({
        let (state, thread, mut ctx) = (state.clone(), thread.clone(), ctx.clone());
        let (task_id, prompt) = (task_id.clone(), prompt.clone());
        async move {
            let _gate = gate;
            start_run(&state, &mut ctx, &thread, engine, &task_id, &prompt, record).await
        }
    });
    let record = match started.await {
        Err(err) => return internal_error("Sending to the cloud agent", &err),
        Ok(Ok(record)) => record,
        Ok(Err(err)) => {
            let status = match err {
                CloudError::Key(_) => StatusCode::UNAUTHORIZED,
                _ => StatusCode::BAD_GATEWAY,
            };
            return refuse(status, &err.to_string());
        }
    };

    let Some(answer) = follow(&state, &ctx, &thread.session_id, engine, &record, &task_id).await
    else {
        return refuse(StatusCode::CONFLICT, "This message was stopped.");
    };
    if answer.needs_key {
        let why = format!(
            "{} {name} keeps working. Its answer appears here once a valid key is saved.",
            answer.text
        );
        return refuse(StatusCode::UNAUTHORIZED, &why);
    }
    if answer.failed {
        return refuse(StatusCode::BAD_GATEWAY, &answer.text);
    }
    let message = reply_message(&thread.thread_id, new_id("m"), engine, answer.text);
    let task = ThreadTaskItem {
        task_id,
        thread_id: thread.thread_id.clone(),
        step_index: 0,
        title: prompt.chars().take(72).collect(),
        status: "completed".into(),
        model_name: name.into(),
        effort: String::new(),
    };
    let digest = Sha256::digest(message.content.as_bytes());
    let event = SessionEvent::ExecutionFinished {
        exit_code: 0,
        output_digest: format!(
            "sha256:{}",
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ),
        touched_files: Vec::new(),
    };
    if let Err(err) = state.record_chat_step(&thread.session_id, &task, &message, event) {
        return internal_error("Recording the cloud reply", &err);
    }
    let id = &thread.thread_id;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "completed",
            "thread": state.store.get_thread(id).ok().flatten(),
            "messages": state.store.list_messages(id).unwrap_or_default(),
            "tasks": state.store.list_thread_tasks(id).unwrap_or_default(),
            "session": state.store.get_or_create_session(&thread.session_id).ok(),
        })),
    )
        .into_response()
}

/// Adds an answer that belongs to an earlier turn, above a message written since.
fn save_late_answer(
    state: &AppState,
    thread: &mirk_store::ChatThreadSummary,
    engine: CloudEngine,
    run_id: &str,
    asked_by: Option<&str>,
    answer: Option<Answer>,
) {
    let Some(answer) = answer.filter(|a| !a.needs_key) else {
        return;
    };
    let id = format!("cloud-{run_id}");
    let message = reply_message(&thread.thread_id, id, engine, answer.text);
    let machine = state.store.get_or_create_session(&thread.session_id).ok();
    let newer = machine.as_ref().and_then(|m| m.active_task.as_ref());
    let newer = newer.filter(|t| Some(t.task_id.as_str()) != asked_by);
    let newer = newer.map_or(String::new(), |t| format!("user-{}", t.task_id));
    if let Err(err) = state.store.insert_message_before(&message, &newer) {
        warn!("saving a late cloud reply failed: {err}");
    }
    if let Some(machine) = machine {
        state.broadcast_session_snapshot(&machine);
    }
}

impl AppState {
    /// Uses other vendor addresses for cloud chats (tests: local fakes).
    #[must_use]
    pub fn with_cloud_bases(mut self, bases: CloudBases) -> Self {
        if let Some(jules) = &bases.jules {
            self.jules_base = jules.clone();
        }
        self.cloud_bases = bases;
        self
    }

    fn cloud_gate(&self, thread_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.cloud_gates.lock().unwrap_or_else(|e| e.into_inner());
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        Arc::clone(gates.entry(thread_id.to_string()).or_default())
    }

    /// Stops the vendor's side too when the person stops a cloud turn. The next message waits
    /// until the vendor was told. An answer that an earlier turn asked for stays awaited, unless
    /// the chat goes away (`everything`).
    pub(crate) fn stop_cloud_run(&self, session_id: &str, everything: bool) {
        let Ok(Some(record)) = self.store.cloud_thread_of_session(session_id) else {
            return;
        };
        let (Some(run_id), Some(engine)) = (&record.run_id, CloudEngine::parse(&record.engine))
        else {
            return;
        };
        let stopped = self.store.get_or_create_session(session_id).ok();
        let stopped = stopped.and_then(|m| m.active_task).map(|t| t.task_id);
        if !everything && stopped != record.task_id {
            return;
        }
        if !give_up(self, engine, &record, run_id) {
            return;
        }
        let Some(ctx) = context(self) else { return };
        let reference: CloudRef = serde_json::from_str(&record.reference).unwrap_or_default();
        let run_id = run_id.clone();
        let gate = self.cloud_gate(&record.thread_id);
        let taken = Arc::clone(&gate).try_lock_owned();
        tokio::spawn(async move {
            let _gate = match taken {
                Ok(guard) => guard,
                Err(_) => gate.lock_owned().await,
            };
            if let Err(err) = cloud::cancel(&ctx, engine, &reference, &run_id).await {
                warn!("stopping a cloud turn failed: {err}");
            }
        });
    }

    /// Cloud agents keep working while Mirk is closed or has no valid key: picks up the answers
    /// still awaited, of all agents or of `only`.
    pub(crate) fn resume_cloud_runs(&self, only: Option<CloudEngine>) {
        let Some(ctx) = context(self) else { return };
        let records = match self.store.awaited_cloud_threads() {
            Ok(records) => records,
            Err(err) => {
                warn!("reading the awaited cloud replies failed: {err}");
                return;
            }
        };
        for record in records {
            let (Ok(Some(thread)), Some(engine), Some(run_id)) = (
                self.store.get_thread(&record.thread_id),
                CloudEngine::parse(&record.engine),
                record.run_id.clone(),
            ) else {
                continue;
            };
            let running = self
                .in_flight_chats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&thread.session_id)
                .is_some_and(|tasks| !tasks.is_empty());
            // A running turn waits by itself.
            if running || only.is_some_and(|o| o != engine) {
                continue;
            }
            let (state, ctx) = (self.clone(), ctx.clone());
            tokio::spawn(async move {
                let answer =
                    follow(&state, &ctx, &thread.session_id, engine, &record, &run_id).await;
                let asked_by = record.task_id.as_deref();
                save_late_answer(&state, &thread, engine, &run_id, asked_by, answer);
            });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP

/// What the Cloud tab shows about every engine, without revealing a key.
pub(crate) fn status_json(state: &AppState) -> serde_json::Value {
    let home = jules_home(state);
    let keys = home.as_deref().map(cloud_keys::load_cloud_keys);
    let engines: serde_json::Map<String, serde_json::Value> = CloudEngine::ALL
        .into_iter()
        .map(|e| {
            let key = keys.as_ref().and_then(|k| match e {
                CloudEngine::Jules => k.jules.as_deref(),
                CloudEngine::Antigravity => k.gemini.as_deref(),
                CloudEngine::Claude => k.anthropic.as_deref(),
                CloudEngine::Codex => None,
            });
            let status = serde_json::json!({
                "name": e.display_name(),
                "can_chat": home.is_some() && e != CloudEngine::Codex,
                "key_configured": key.is_some(),
                "key_prefix": key.map(masked_key_prefix),
                "key_page": cloud_keys::key_page(e),
            });
            (e.as_str().to_string(), status)
        })
        .collect();
    serde_json::Value::Object(engines)
}

fn answer_with_status(state: &AppState) -> axum::response::Response {
    Json(serde_json::json!({
        "jules": jules_status_json(state),
        "engines": status_json(state),
    }))
    .into_response()
}

pub(crate) async fn cloud_status_handler(
    State(state): State<AppState>,
) -> axum::response::Response {
    answer_with_status(&state)
}

#[derive(Deserialize)]
pub(crate) struct CloudKeyBody {
    api_key: String,
}

/// The engine and the home its key is stored in, or the refusal to answer with.
#[allow(clippy::result_large_err)]
fn key_target(
    state: &AppState,
    engine: &str,
) -> Result<(CloudEngine, std::path::PathBuf), axum::response::Response> {
    let engine = CloudEngine::parse(engine)
        .filter(|e| *e != CloudEngine::Codex)
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "Unknown cloud agent"))?;
    let home = jules_home(state).ok_or_else(|| {
        json_error(
            StatusCode::CONFLICT,
            "Cloud chats are turned off in this Mirk.",
        )
    })?;
    Ok((engine, home))
}

pub(crate) async fn set_key_handler(
    AxumPath(engine): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<CloudKeyBody>,
) -> axum::response::Response {
    let (engine, home) = match key_target(&state, &engine) {
        Ok(target) => target,
        Err(refusal) => return refusal,
    };
    let key = match validate_api_key_input(&body.api_key) {
        Ok(key) => key,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let Some(mut ctx) = context(&state) else {
        return json_error(StatusCode::CONFLICT, "Cloud chats are turned off.");
    };
    match engine {
        CloudEngine::Antigravity => ctx.keys.gemini = Some(key.clone()),
        CloudEngine::Claude => ctx.keys.anthropic = Some(key.clone()),
        _ => ctx.keys.jules = Some(key.clone()),
    }
    // One cheap call proves the key works before it is stored.
    if let Err(err) = cloud::check_key(&ctx, engine).await {
        let status = match err {
            CloudError::Key(_) => StatusCode::UNAUTHORIZED,
            _ => StatusCode::BAD_GATEWAY,
        };
        return json_error(status, &err.to_string());
    }
    if let Err(err) = cloud_keys::save_cloud_key(&home, engine, &key) {
        return internal_error("Saving the API key", &err);
    }
    info!(
        target: "mirk::audit",
        "cloud api key configured: engine={} prefix={}",
        engine.as_str(),
        masked_key_prefix(&key)
    );
    state.resume_cloud_runs(Some(engine));
    let mut tally = ImportTally::default();
    if engine == CloudEngine::Jules {
        let store = state.store.clone();
        import_jules_sessions(&state, &store, &mut tally, true).await;
    }
    Json(serde_json::json!({
        "jules": jules_status_json(&state),
        "engines": status_json(&state),
        "imported_count": tally.created,
        "updated_count": tally.updated,
    }))
    .into_response()
}

pub(crate) async fn clear_key_handler(
    AxumPath(engine): AxumPath<String>,
    State(state): State<AppState>,
) -> axum::response::Response {
    let (engine, home) = match key_target(&state, &engine) {
        Ok(target) => target,
        Err(refusal) => return refusal,
    };
    if let Err(err) = cloud_keys::clear_cloud_key(&home, engine) {
        return internal_error("Removing the API key", &err);
    }
    if engine == CloudEngine::Jules {
        mirk_bridge::jules::forget_jules_sync();
    }
    answer_with_status(&state)
}

#[derive(Deserialize)]
pub(crate) struct NewCloudThreadBody {
    engine: String,
    repo: Option<String>,
}

/// An empty cloud chat; the first message starts the agent.
pub(crate) async fn create_thread_handler(
    State(state): State<AppState>,
    Json(body): Json<NewCloudThreadBody>,
) -> axum::response::Response {
    let (engine, home) = match key_target(&state, &body.engine) {
        Ok(target) => target,
        Err(refusal) => return refusal,
    };
    let keys = cloud_keys::load_cloud_keys(&home);
    let key = match engine {
        CloudEngine::Antigravity => keys.gemini,
        CloudEngine::Claude => keys.anthropic,
        _ => keys.jules,
    };
    if key.is_none() {
        return json_error(
            StatusCode::CONFLICT,
            &format!("Connect {} first.", engine.display_name()),
        );
    }
    let typed = body.repo.as_deref().map(str::trim).unwrap_or("");
    let (repo, folder) = if typed.is_empty() {
        (None, engine.display_name().to_string())
    } else {
        match cloud::parse_repo(typed) {
            Ok((owner, name)) => (Some(format!("{owner}/{name}")), name),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, &err.to_string()),
        }
    };
    let id = new_id("th");
    let made = state
        .store
        .create_thread_full(
            &id,
            &folder,
            None,
            "New chat",
            engine.source_agent(),
            None,
            None,
            0,
        )
        .and_then(|thread| {
            state.store.save_cloud_thread(&CloudThread {
                thread_id: id.clone(),
                engine: engine.as_str().into(),
                repo,
                reference: "{}".into(),
                run_id: None,
                task_id: None,
                url: None,
            })?;
            Ok(thread)
        });
    match made {
        Ok(thread) => (StatusCode::CREATED, Json(thread)).into_response(),
        Err(err) => internal_error("Creating the cloud chat", &err),
    }
}
