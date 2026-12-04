use anyhow::Result;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as AxumPath, State,
    },
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use mirk_adapters::{
    BENCHLM_ATTRIBUTION, BenchLmSyncClient, build_dynamic_schemas_for_selection,
    generate_devsly_pkce_challenge,
};
use mirk_bridge::is_path_hygienic;
use mirk_core::{
    arbiter::{ArbiterInput, MIN_ARBITER_SCORE, MirkArbiter},
    circuit_breaker::{BreakerDecision, CircuitBreaker},
    classify_task,
    protocol::{AgentWsMessage, ClientWsRequest, ServerToAgentCommand, ServerWsEvent},
    ClientOrigin, DispatchOutcome, EngineId, RoutingMode, SessionEvent, SessionState, SkillEngine,
    SmartRouter, WorkflowBlueprint,
};
use mirk_store::MirkStore;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{
    net::TcpListener,
    sync::{broadcast, mpsc},
};
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    Local,
    Hub,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectedAgentInfo {
    pub agent_id: String,
    pub os: String,
    pub arch: String,
    pub default_shell: String,
    pub detected_clis: Vec<String>,
}

struct RegisteredAgentHandle {
    info: ConnectedAgentInfo,
    tx: mpsc::UnboundedSender<ServerToAgentCommand>,
}

#[derive(Clone)]
pub struct AppState {
    pub mode: DaemonMode,
    pub store: MirkStore,
    pub router: Arc<Mutex<SmartRouter>>,
    pub skills: Arc<Mutex<SkillEngine>>,
    pub breakers: Arc<Mutex<HashMap<String, CircuitBreaker>>>,
    pub events_tx: broadcast::Sender<ServerWsEvent>,
    agents: Arc<Mutex<HashMap<String, RegisteredAgentHandle>>>,
}

impl AppState {
    pub fn new(mode: DaemonMode, store: MirkStore) -> Self {
        let (events_tx, _) = broadcast::channel(1024);
        Self {
            mode,
            store,
            router: Arc::new(Mutex::new(SmartRouter::new())),
            skills: Arc::new(Mutex::new(SkillEngine::with_devsly_catalog())),
            breakers: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
            agents: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn connected_agents(&self) -> Vec<ConnectedAgentInfo> {
        self.agents
            .lock()
            .map(|m| m.values().map(|h| h.info.clone()).collect())
            .unwrap_or_default()
    }

    /// Dispatches a task submission with Smart Router $U(m, T)$ + Devsly Top-$k$ Skill Scoring
    /// and strict FIFO session locking.
    pub fn handle_submit_task(
        &self,
        session_id: &str,
        task_id: &str,
        prompt: &str,
        origin: ClientOrigin,
        mode: RoutingMode,
        requires_approval_on_commit: bool,
    ) -> Result<ServerWsEvent> {
        let profile = classify_task(prompt, 4_000);
        let need_commit_gate = requires_approval_on_commit || profile.requires_human_approval;

        let (machine, outcome) = self.store.submit_command(
            session_id,
            task_id,
            prompt,
            origin,
            need_commit_gate,
        )?;

        let routing = self
            .router
            .lock()
            .ok()
            .and_then(|r| r.route(session_id, &profile, mode, 5.0, &HashSet::new()));

        let skill_report = self
            .skills
            .lock()
            .ok()
            .map(|s| s.recommend(prompt, profile.category));

        if let DispatchOutcome::Transitioned { ref record, state } = outcome {
            let _ = self.events_tx.send(ServerWsEvent::StateTransitioned {
                session_id: session_id.to_string(),
                record: record.clone(),
                state,
                pending_count: machine.pending_queue.len(),
            });
        }

        let resp = ServerWsEvent::DispatchResult {
            session_id: session_id.to_string(),
            outcome,
            routing: routing.map(Box::new),
            skills: skill_report.map(Box::new),
        };
        let _ = self.events_tx.send(resp.clone());
        Ok(resp)
    }

    /// Applies an authoritative state event, broadcasts the transition, and auto-drains
    /// the FIFO `PENDING_QUEUE` if the session settled into a terminal cycle state.
    pub fn handle_apply_event(&self, session_id: &str, event: SessionEvent) -> Result<ServerWsEvent> {
        let (machine, record) = self.store.apply_event(session_id, event)?;
        let evt = ServerWsEvent::StateTransitioned {
            session_id: session_id.to_string(),
            record,
            state: machine.state,
            pending_count: machine.pending_queue.len(),
        };
        let _ = self.events_tx.send(evt.clone());

        // If terminal (`COMPLETED` or `ROLLED_BACK`) and pending_queue has waiting items, pop FIFO head!
        if matches!(
            machine.state,
            SessionState::Completed | SessionState::RolledBack
        ) && !machine.pending_queue.is_empty()
        {
            if let Ok((updated, Some((_popped_cmd, next_rec)))) =
                self.store.drain_next_queued_if_ready(session_id)
            {
                let _ = self.events_tx.send(ServerWsEvent::StateTransitioned {
                    session_id: session_id.to_string(),
                    record: next_rec,
                    state: updated.state,
                    pending_count: updated.pending_queue.len(),
                });
            }
        }

        Ok(evt)
    }

    /// Sends an execution job over the outbound WebSocket tunnel to an attached local bridge agent.
    pub fn dispatch_job_to_bridge(
        &self,
        session_id: &str,
        job_id: &str,
        engine: EngineId,
        working_dir: &str,
        prompt_or_cmd: &str,
        verify_cmd: Option<String>,
    ) -> Result<()> {
        if !is_path_hygienic(working_dir) {
            anyhow::bail!("Rejected unhygienic working_dir `{working_dir}`");
        }

        // Ensure session is in EXECUTING before running bridge job; if in PLANNING, advance cleanly.
        let current = self.store.get_or_create_session(session_id)?;
        if current.state == SessionState::Planning {
            let _ = self.handle_apply_event(
                session_id,
                SessionEvent::PlanReady {
                    selected_engine: engine,
                    recommended_skills: Vec::new(),
                    skills_need_confirm: false,
                },
            )?;
        } else if current.state != SessionState::Executing {
            anyhow::bail!(
                "Session `{session_id}` must be in PLANNING or EXECUTING before bridge dispatch (found {:?})",
                current.state
            );
        }

        let tx = {
            let guard = self
                .agents
                .lock()
                .map_err(|_| anyhow::anyhow!("Agents lock poisoned"))?;
            guard
                .values()
                .next()
                .map(|h| h.tx.clone())
                .ok_or_else(|| anyhow::anyhow!("No active mirk-bridge agent connected"))?
        };

        tx.send(ServerToAgentCommand::ExecuteJob {
            session_id: session_id.to_string(),
            job_id: job_id.to_string(),
            engine,
            working_dir: working_dir.to_string(),
            prompt_or_cmd: prompt_or_cmd.to_string(),
            verify_cmd,
        })
        .map_err(|_| anyhow::anyhow!("Bridge agent channel closed"))?;

        Ok(())
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/api/v1/models", get(list_models_handler))
        .route("/api/v1/models/sync", post(sync_models_handler))
        .route("/api/v1/route/preview", post(route_preview_handler))
        .route("/api/v1/workflows/default", get(default_workflow_handler))
        .route("/api/v1/workflows/compile", post(compile_workflow_handler))
        .route("/api/v1/devsly/oauth-pkce", get(devsly_pkce_handler))
        .route("/api/v1/sessions", get(list_sessions_handler))
        .route("/api/v1/sessions/:session_id", get(get_session_handler))
        .route(
            "/api/v1/sessions/:session_id/commands",
            post(post_command_handler),
        )
        .route(
            "/api/v1/sessions/:session_id/events",
            post(post_event_handler),
        )
        .route("/ws/client", get(ws_client_upgrade))
        .route("/ws/agent", get(ws_agent_upgrade))
        .with_state(state)
}

#[derive(Deserialize)]
struct RoutePreviewBody {
    prompt: String,
    mode: Option<RoutingMode>,
    budget_usd: Option<f64>,
}

async fn list_models_handler(State(state): State<AppState>) -> impl IntoResponse {
    let models = state
        .router
        .lock()
        .map(|r| r.benchlm_catalog.clone())
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "attribution": BENCHLM_ATTRIBUTION,
            "count": models.len(),
            "models": models,
        })),
    )
}

async fn sync_models_handler(State(state): State<AppState>) -> impl IntoResponse {
    let syncer = BenchLmSyncClient::default();
    let snap = syncer
        .load_or_sync(Path::new(".mirk/benchlm_snapshot.json"), true)
        .await;
    let count = snap.models.len();
    if let Ok(mut r) = state.router.lock() {
        r.replace_benchlm_catalog(snap.models);
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "synced",
            "attribution": snap.attribution,
            "source_last_updated": snap.source_last_updated,
            "count": count,
        })),
    )
}

async fn route_preview_handler(
    State(state): State<AppState>,
    Json(body): Json<RoutePreviewBody>,
) -> impl IntoResponse {
    let profile = classify_task(&body.prompt, 4_800);
    let mode = body.mode.unwrap_or(RoutingMode::Balanced);
    let budget = body.budget_usd.unwrap_or(3.0);

    let routing = state
        .router
        .lock()
        .ok()
        .and_then(|r| r.route("preview", &profile, mode, budget, &HashSet::new()));

    let skills = state
        .skills
        .lock()
        .ok()
        .map(|s| s.recommend(&body.prompt, profile.category));

    let dynamic_schemas = skills
        .as_ref()
        .map(build_dynamic_schemas_for_selection)
        .unwrap_or_default();

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "task_profile": profile,
            "routing": routing,
            "skills": skills,
            "dynamic_mcp_schemas": dynamic_schemas,
        })),
    )
}

async fn default_workflow_handler(State(state): State<AppState>) -> impl IntoResponse {
    let wf = WorkflowBlueprint::default_fullstack_ship_workflow();
    let compiled = match (state.router.lock(), state.skills.lock()) {
        (Ok(r), Ok(s)) => wf.compile_plan("wf-default", &r, &s, 5.0).ok(),
        _ => None,
    };
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "blueprint": wf,
            "compiled": compiled,
        })),
    )
}

async fn compile_workflow_handler(
    State(state): State<AppState>,
    Json(wf): Json<WorkflowBlueprint>,
) -> impl IntoResponse {
    let res = match (state.router.lock(), state.skills.lock()) {
        (Ok(r), Ok(s)) => wf.compile_plan("wf-custom", &r, &s, 5.0),
        _ => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "Router lock unavailable"})),
            )
                .into_response();
        }
    };
    match res {
        Ok(compiled) => (StatusCode::OK, Json(compiled)).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn devsly_pkce_handler() -> impl IntoResponse {
    let pkce = generate_devsly_pkce_challenge("mirk-studio", "http://127.0.0.1:7420/oauth/callback");
    (StatusCode::OK, Json(pkce))
}

/// Spawns `mirkd` on `bind_addr` (pass `127.0.0.1:0` for ephemeral test ports)
/// and returns `(bound_socket_addr, join_handle)`.
pub async fn spawn_server(
    bind_addr: SocketAddr,
    state: AppState,
) -> Result<(SocketAddr, tokio::task::JoinHandle<Result<()>>)> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let app = build_router(state);
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await?;
        Ok(())
    });
    Ok((local_addr, handle))
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    mode: DaemonMode,
    min_arbiter_score: f64,
    connected_agents: Vec<ConnectedAgentInfo>,
}

async fn health_handler(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        mode: state.mode,
        min_arbiter_score: MIN_ARBITER_SCORE,
        connected_agents: state.connected_agents(),
    })
}

async fn list_sessions_handler(State(state): State<AppState>) -> impl IntoResponse {
    match state.store.list_sessions() {
        Ok(list) => (StatusCode::OK, Json(serde_json::json!({ "sessions": list }))).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn get_session_handler(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    match state.store.get_or_create_session(&session_id) {
        Ok(machine) => (StatusCode::OK, Json(machine)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct RestSubmitBody {
    task_id: Option<String>,
    prompt: String,
    origin: Option<ClientOrigin>,
    mode: Option<RoutingMode>,
    requires_approval_on_commit: Option<bool>,
}

async fn post_command_handler(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<RestSubmitBody>,
) -> impl IntoResponse {
    let task_id = body
        .task_id
        .unwrap_or_else(|| format!("task-{}", &uuid::Uuid::new_v4().to_string()[..8]));
    let origin = body.origin.unwrap_or(ClientOrigin::Cli);
    let mode = body.mode.unwrap_or(RoutingMode::Balanced);
    let req_approval = body.requires_approval_on_commit.unwrap_or(false);

    match state.handle_submit_task(&session_id, &task_id, &body.prompt, origin, mode, req_approval)
    {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn post_event_handler(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(event): Json<SessionEvent>,
) -> impl IntoResponse {
    match state.handle_apply_event(&session_id, event) {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn ws_client_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_client_ws(socket, state))
}

async fn handle_client_ws(socket: WebSocket, state: AppState) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<ServerWsEvent>();
    let mut bcast_rx = state.events_tx.subscribe();
    let subscribed_session = Arc::new(Mutex::new(None::<String>));
    let sub_reader = Arc::clone(&subscribed_session);

    let send_task = tokio::spawn(async move {
        loop {
            let outbound = tokio::select! {
                Some(msg) = direct_rx.recv() => msg,
                Ok(bmsg) = bcast_rx.recv() => {
                    let filter_sid = sub_reader.lock().ok().and_then(|g| g.clone());
                    let matches_sub = match (&filter_sid, &bmsg) {
                        (None, _) => true,
                        (Some(sid), ServerWsEvent::StateTransitioned { session_id, .. })
                        | (Some(sid), ServerWsEvent::DispatchResult { session_id, .. })
                        | (Some(sid), ServerWsEvent::AgentStreamChunk { session_id, .. })
                        | (Some(sid), ServerWsEvent::ArbiterEvaluated { session_id, .. })
                        | (Some(sid), ServerWsEvent::SessionSnapshot { session_id, .. }) => {
                            sid == session_id
                        }
                        _ => true,
                    };
                    if !matches_sub {
                        continue;
                    }
                    bmsg
                }
                else => break,
            };

            if let Ok(json) = serde_json::to_string(&outbound) {
                if ws_tx.send(Message::Text(json)).await.is_err() {
                    break;
                }
            }
        }
    });

    while let Some(Ok(frame)) = ws_rx.next().await {
        let Message::Text(text) = frame else {
            continue;
        };
        let req = match serde_json::from_str::<ClientWsRequest>(&text) {
            Ok(r) => r,
            Err(err) => {
                let _ = direct_tx.send(ServerWsEvent::Error {
                    code: "INVALID_JSON".to_string(),
                    message: err.to_string(),
                });
                continue;
            }
        };

        match req {
            ClientWsRequest::Ping => {
                let _ = direct_tx.send(ServerWsEvent::Pong);
            }
            ClientWsRequest::Subscribe { session_id, .. } => {
                if let Ok(mut guard) = subscribed_session.lock() {
                    *guard = Some(session_id.clone());
                }
                if let Ok(machine) = state.store.get_or_create_session(&session_id) {
                    let _ = direct_tx.send(ServerWsEvent::SessionSnapshot {
                        session_id,
                        state: machine.state,
                        transition_seq: machine.transition_seq,
                        pending_queue: machine.pending_queue.into_iter().collect(),
                        last_arbiter_score: machine.last_arbiter_score,
                    });
                }
            }
            ClientWsRequest::SubmitTask {
                session_id,
                task_id,
                prompt,
                origin,
                mode,
                requires_approval_on_commit,
            } => {
                if let Err(err) = state.handle_submit_task(
                    &session_id,
                    &task_id,
                    &prompt,
                    origin,
                    mode,
                    requires_approval_on_commit,
                ) {
                    let _ = direct_tx.send(ServerWsEvent::Error {
                        code: "SUBMIT_ERROR".to_string(),
                        message: err.to_string(),
                    });
                }
            }
            ClientWsRequest::ApplyEvent { session_id, event } => {
                if let Err(err) = state.handle_apply_event(&session_id, event) {
                    let _ = direct_tx.send(ServerWsEvent::Error {
                        code: "STATE_VIOLATION".to_string(),
                        message: err.to_string(),
                    });
                }
            }
            ClientWsRequest::DispatchToBridge {
                session_id,
                job_id,
                engine,
                working_dir,
                prompt_or_cmd,
                verify_cmd,
            } => {
                if let Err(err) = state.dispatch_job_to_bridge(
                    &session_id,
                    &job_id,
                    engine,
                    &working_dir,
                    &prompt_or_cmd,
                    verify_cmd,
                ) {
                    let _ = direct_tx.send(ServerWsEvent::Error {
                        code: "BRIDGE_DISPATCH_ERROR".to_string(),
                        message: err.to_string(),
                    });
                }
            }
        }
    }

    send_task.abort();
}

async fn ws_agent_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_agent_ws(socket, state))
}

async fn handle_agent_ws(socket: WebSocket, state: AppState) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ServerToAgentCommand>();

    let writer = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            if let Ok(json) = serde_json::to_string(&cmd) {
                if ws_tx.send(Message::Text(json)).await.is_err() {
                    break;
                }
            }
        }
    });

    let mut registered_id: Option<String> = None;

    while let Some(Ok(frame)) = ws_rx.next().await {
        let Message::Text(text) = frame else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<AgentWsMessage>(&text) else {
            warn!("Malformed AgentWsMessage: {text}");
            continue;
        };

        match msg {
            AgentWsMessage::Register {
                agent_id,
                os,
                arch,
                default_shell,
                detected_clis,
            } => {
                info!("Bridge agent `{agent_id}` ({os}/{arch}, shell={default_shell}) connected");
                registered_id = Some(agent_id.clone());
                if let Ok(mut guard) = state.agents.lock() {
                    guard.insert(
                        agent_id.clone(),
                        RegisteredAgentHandle {
                            info: ConnectedAgentInfo {
                                agent_id: agent_id.clone(),
                                os,
                                arch,
                                default_shell,
                                detected_clis,
                            },
                            tx: cmd_tx.clone(),
                        },
                    );
                }
                let _ = cmd_tx.send(ServerToAgentCommand::Registered { agent_id });
            }
            AgentWsMessage::Heartbeat { .. } => {}
            AgentWsMessage::StreamChunk {
                session_id,
                job_id,
                stream,
                line,
            } => {
                let _ = state.events_tx.send(ServerWsEvent::AgentStreamChunk {
                    session_id,
                    job_id,
                    stream,
                    line,
                });
            }
            AgentWsMessage::JobCompleted {
                session_id,
                exec_exit_code,
                verify_exit_code,
                output_digest,
                touched_files,
                ..
            } => {
                // Mandatory two-phase transition: EXECUTING -> VERIFYING -> (Arbiter >= 95) -> COMPLETED/WAITING_APPROVAL
                let _ = state.handle_apply_event(
                    &session_id,
                    SessionEvent::ExecutionFinished {
                        exit_code: exec_exit_code,
                        output_digest,
                        touched_files,
                    },
                );

                let overall_exit = if exec_exit_code != 0 {
                    exec_exit_code
                } else {
                    verify_exit_code
                };

                let arbiter_report = MirkArbiter::evaluate(&ArbiterInput {
                    state_invariants_intact: true,
                    step_budget_satisfied: true,
                    loaded_skill_schemas: 3,
                    token_compression_ratio: 0.75,
                    verification_exit_code: overall_exit,
                    linter_warnings: 0,
                    router_feasible_and_optimal: true,
                    safety_and_path_hygiene_ok: true,
                });
                let _ = state.store.record_arbiter_audit(&session_id, &arbiter_report);
                let _ = state.events_tx.send(ServerWsEvent::ArbiterEvaluated {
                    session_id: session_id.clone(),
                    report: arbiter_report.clone(),
                });

                if arbiter_report.passed {
                    if let Ok(mut cb_map) = state.breakers.lock() {
                        cb_map.entry(session_id.clone()).or_default().record_success();
                    }
                    let _ = state.handle_apply_event(
                        &session_id,
                        SessionEvent::VerificationPassed {
                            arbiter_score: arbiter_report.total_score,
                            needs_human_approval: false,
                            summary: format!(
                                "Bridge execution & verification passed ({:.1}/100)",
                                arbiter_report.total_score
                            ),
                        },
                    );
                } else {
                    let decision = state
                        .breakers
                        .lock()
                        .map(|mut map| {
                            map.entry(session_id.clone()).or_default().record_failure(
                                EngineId::ClaudeCode,
                                &format!("EXIT_{overall_exit}"),
                                &arbiter_report.findings.join("; "),
                                &[EngineId::Gemini, EngineId::Codex],
                            )
                        })
                        .unwrap_or(BreakerDecision::HaltAndAwaitApproval {
                            consecutive_failures: 2,
                            error_fingerprint: "err".to_string(),
                            reason: "Breaker lock fallback".to_string(),
                        });

                    let tripped = !matches!(decision, BreakerDecision::RetryCurrentEngine { .. });
                    let _ = state.handle_apply_event(
                        &session_id,
                        SessionEvent::VerificationFailed {
                            error_code: format!("EXIT_{overall_exit}"),
                            error_message: format!("{decision:?}"),
                            circuit_tripped: tripped,
                            escalate_to_approval: tripped,
                        },
                    );
                }
            }
        }
    }

    if let Some(id) = registered_id {
        if let Ok(mut guard) = state.agents.lock() {
            guard.remove(&id);
        }
    }
    writer.abort();
}
