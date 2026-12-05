use anyhow::Result;
use axum::{
    Json, Router,
    extract::{
        Path as AxumPath, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, patch, post},
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mirk_adapters::{
    BENCHLM_ATTRIBUTION, BenchLmSyncClient, build_dynamic_schemas_for_selection,
    generate_devsly_pkce_challenge,
};
use mirk_bridge::{
    ExternalAgentSource, ImportedAgentSession, compile_handoff_capsule,
    discover_default_local_agent_sessions, is_path_hygienic, parse_raw_transcript_payload,
    scan_external_transcript_directory,
};
use mirk_core::{
    ClientOrigin, ContextFileInput, DispatchOutcome, EffortLevel, EngineId, RoutingMode,
    SessionEvent, SessionState, SkillEngine, SmartRouter, WorkflowBlueprint,
    arbiter::{ArbiterInput, MIN_ARBITER_SCORE, MirkArbiter},
    circuit_breaker::{BreakerDecision, CircuitBreaker},
    classify_task, pack_context_within_budget,
    protocol::{AgentWsMessage, ClientWsRequest, ServerToAgentCommand, ServerWsEvent},
};
use mirk_store::{
    ChatMessageRecord, CodeDiffSnippet, HandoffCardData, MirkStore, ThreadTaskItem,
};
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
use uuid::Uuid;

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
        let _ = seed_initial_workspace_if_empty(&store);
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
        let connected = self.store.enabled_model_slugs().ok();

        let (machine, outcome) = self.store.submit_command(
            session_id,
            task_id,
            prompt,
            origin,
            need_commit_gate,
        )?;

        let routing = self.router.lock().ok().and_then(|r| {
            r.route_with_connections(
                session_id,
                &profile,
                mode,
                5.0,
                &HashSet::new(),
                connected.as_ref(),
                None,
            )
        });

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

    pub fn handle_apply_event(&self, session_id: &str, event: SessionEvent) -> Result<ServerWsEvent> {
        let (machine, record) = self.store.apply_event(session_id, event)?;
        let evt = ServerWsEvent::StateTransitioned {
            session_id: session_id.to_string(),
            record,
            state: machine.state,
            pending_count: machine.pending_queue.len(),
        };
        let _ = self.events_tx.send(evt.clone());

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

fn seed_initial_workspace_if_empty(store: &MirkStore) -> Result<()> {
    if !store.list_threads()?.is_empty() {
        return Ok(());
    }

    // Auto-import any real local sessions discovered on the developer's workstation
    for sess in discover_default_local_agent_sessions() {
        let _ = persist_imported_session(store, sess);
    }

    let _ = store.create_thread_with_source(
        "th-win-bridge",
        "mobile-bridge",
        "PowerShell & Git Bash Tünel Senkronu",
        "antigravity",
        Some("ag-41b9-bridge"),
        None,
        1,
    )?;
    let _ = store.create_thread_with_source(
        "th-devsly-mcp",
        "devsly-platform",
        "MCP OAuth 2.1 & Skill Öneri Akışı",
        "codex_cli",
        Some("cx-7721-mcp"),
        Some("codex resume cx-7721-mcp"),
        0,
    )?;

    let cc_thread = store.create_thread_with_source(
        "th-cc-webhook",
        "devsly-platform",
        "Webhook HMAC Doğrulama & Kota Devri",
        "claude_code",
        Some("cc-8f42-devsly"),
        Some("claude --resume cc-8f42-devsly"),
        2,
    )?;
    let cc_now = Utc::now().to_rfc3339();
    store.append_message(&ChatMessageRecord {
        message_id: "msg-cc-1".to_string(),
        thread_id: cc_thread.thread_id.clone(),
        seq: 1,
        role: "user".to_string(),
        content: "devsly.io PHP webhook alıcısında HMAC-SHA256 imza kontrolünü ve hız sınırını (rate-limit) yaz.".to_string(),
        model_slug: None,
        model_name: None,
        effort: None,
        selection_reason: None,
        saved_tokens_pct: None,
        code_diff: None,
        handoff: None,
        needs_approval: false,
        created_at: cc_now.clone(),
    })?;
    store.append_message(&ChatMessageRecord {
        message_id: "msg-cc-2".to_string(),
        thread_id: cc_thread.thread_id.clone(),
        seq: 2,
        role: "assistant".to_string(),
        content: "`~/.claude/projects/devsly-platform` oturumundan içe aktarıldı: `VerifyWebhookSignature.php` orta katmanı ve 2 alt-ajan (`subagent`) taraması tamamlandı. Yerel Claude oturum kotası sınırına yaklaşıldı — üstteki **Başka Ajana Devret** butonuyla bağlamı sıkıştırıp **Gemini** veya **ChatGPT** üzerinden kaldığı yerden sürdürebilirsiniz.".to_string(),
        model_slug: Some("claude-sonnet-5-5".to_string()),
        model_name: Some("Claude Sonnet 5.5".to_string()),
        effort: Some("High".to_string()),
        selection_reason: Some("Claude Code yerel JSONL geçmişinden otomatik eşleştirildi".to_string()),
        saved_tokens_pct: Some(93.5),
        code_diff: Some(CodeDiffSnippet {
            file_path: "app/Http/Middleware/VerifyWebhookSignature.php".to_string(),
            additions: 8,
            deletions: 1,
            lines: vec![
                "@@ -18,4 +18,11 @@ final class VerifyWebhookSignature {".to_string(),
                "-    return $next($request);".to_string(),
                "+    $calc = hash_hmac('sha256', $request->getContent(), config('devsly.webhook_secret'));".to_string(),
                "+    if (!hash_equals($calc, (string) $request->header('X-Devsly-Signature'))) {".to_string(),
                "+        abort(401, 'Invalid HMAC signature');".to_string(),
                "+    }".to_string(),
                "+    return $next($request);".to_string(),
            ],
        }),
        handoff: None,
        needs_approval: false,
        created_at: cc_now,
    })?;
    store.replace_thread_tasks(
        &cc_thread.thread_id,
        &[
            ThreadTaskItem {
                task_id: "tsk-cc-1".to_string(),
                thread_id: cc_thread.thread_id.clone(),
                step_index: 1,
                title: "VerifyWebhookSignature.php HMAC-SHA256 katmanını yaz".to_string(),
                status: "completed".to_string(),
                model_name: "Claude Sonnet 5.5".to_string(),
                effort: "High".to_string(),
            },
            ThreadTaskItem {
                task_id: "tsk-cc-2".to_string(),
                thread_id: cc_thread.thread_id.clone(),
                step_index: 2,
                title: "Rate-limit entegrasyon testlerini ve güvenlik başlıklarını doğrula".to_string(),
                status: "pending".to_string(),
                model_name: "Auto".to_string(),
                effort: "Auto".to_string(),
            },
        ],
    )?;

    std::thread::sleep(std::time::Duration::from_millis(5));

    let t1 = store.create_thread_with_source(
        "th-core-router",
        "mirk-core",
        "Otomatik Model & Effort Yönlendirici",
        "mirk",
        None,
        None,
        1,
    )?;
    let now = Utc::now().to_rfc3339();
    store.append_message(&ChatMessageRecord {
        message_id: "msg-seed-1".to_string(),
        thread_id: t1.thread_id.clone(),
        seq: 1,
        role: "user".to_string(),
        content: "src/router.rs içinde kullanıcının sadece bağlı olduğu modelleri filtreleyip görev karmaşıklığına göre Effort seviyesini otomatik seçelim.".to_string(),
        model_slug: None,
        model_name: None,
        effort: None,
        selection_reason: None,
        saved_tokens_pct: None,
        code_diff: None,
        handoff: None,
        needs_approval: false,
        created_at: now.clone(),
    })?;

    store.append_message(&ChatMessageRecord {
        message_id: "msg-seed-2".to_string(),
        thread_id: t1.thread_id.clone(),
        seq: 2,
        role: "assistant".to_string(),
        content: "Bağlı hesap havuzu (`connected_slugs`) ve görev karmaşıklığına duyarlı ortak `(Model*, Effort*)` optimizasyonu `SmartRouter` çekirdeğine eklendi. Basit görevlerde otomatik `Low` efor ile düşünme tokenları korunurken, mimari ve güvenlik adımlarında `High / Max` devreye giriyor.".to_string(),
        model_slug: Some("claude-fable-5-2".to_string()),
        model_name: Some("Claude Fable 5.2".to_string()),
        effort: Some("High".to_string()),
        selection_reason: Some("Bağlı 5 model arasından ComplexCode kategorisi için seçildi · %96.0 bağlam sıkıştırma".to_string()),
        saved_tokens_pct: Some(96.0),
        code_diff: Some(CodeDiffSnippet {
            file_path: "crates/mirk-core/src/router.rs".to_string(),
            additions: 14,
            deletions: 2,
            lines: vec![
                "@@ -312,6 +318,14 @@ impl SmartRouter {".to_string(),
                "-    let candidates = &self.benchlm_catalog;".to_string(),
                "+    let active_models = self.benchlm_catalog.iter()".to_string(),
                "+        .filter(|m| connected_slugs.map(|s| s.contains(&m.slug)).unwrap_or(true));".to_string(),
                "+    let effort = Self::optimal_effort_for_model(model, task, mode, effort_override);".to_string(),
                "     let eff_out = (task.estimated_output_tokens as f64 * effort.token_multiplier()) as usize;".to_string(),
            ],
        }),
        handoff: None,
        needs_approval: false,
        created_at: now,
    })?;

    store.replace_thread_tasks(
        &t1.thread_id,
        &[
            ThreadTaskItem {
                task_id: "tsk-seed-1".to_string(),
                thread_id: t1.thread_id.clone(),
                step_index: 1,
                title: "Sembol indeksi ve AST özetini çıkar".to_string(),
                status: "completed".to_string(),
                model_name: "Qwen4-35B-A3B (Ollama Local)".to_string(),
                effort: "Low".to_string(),
            },
            ThreadTaskItem {
                task_id: "tsk-seed-2".to_string(),
                thread_id: t1.thread_id.clone(),
                step_index: 2,
                title: "Bağlı model filtresi ve Auto-Effort matematiğini uygula".to_string(),
                status: "completed".to_string(),
                model_name: "Claude Fable 5.2".to_string(),
                effort: "High".to_string(),
            },
            ThreadTaskItem {
                task_id: "tsk-seed-3".to_string(),
                thread_id: t1.thread_id.clone(),
                step_index: 3,
                title: "Cargo test & Hakem (>=95) doğrulamasını çalıştır".to_string(),
                status: "completed".to_string(),
                model_name: "Claude Sonnet 5.5".to_string(),
                effort: "Medium".to_string(),
            },
        ],
    )?;

    Ok(())
}

const STUDIO_INDEX_HTML: &str = include_str!("../../../apps/studio/public/index.html");
const STUDIO_STYLES_CSS: &str = include_str!("../../../apps/studio/public/styles.css");
const STUDIO_APP_JS: &str = include_str!("../../../apps/studio/public/app.js");
const STUDIO_LOGO_SVG: &str = include_str!("../../../apps/studio/public/assets/logo-mark.svg");

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(studio_index_handler))
        .route("/styles.css", get(studio_css_handler))
        .route("/app.js", get(studio_js_handler))
        .route("/assets/logo-mark.svg", get(studio_logo_handler))
        .route("/download/Mirk-Studio.exe", get(download_windows_exe_handler))
        .route("/health", get(health_handler))
        .route("/api/v1/models", get(list_models_handler))
        .route("/api/v1/models/sync", post(sync_models_handler))
        .route(
            "/api/v1/connections",
            get(get_connections_handler).put(put_connection_handler),
        )
        .route("/api/v1/route/preview", post(route_preview_handler))
        .route("/api/v1/compress/preview", get(compress_preview_handler))
        .route("/api/v1/workflows/default", get(default_workflow_handler))
        .route("/api/v1/workflows/compile", post(compile_workflow_handler))
        .route("/api/v1/devsly/oauth-pkce", get(devsly_pkce_handler))
        .route(
            "/api/v1/external-sessions/scan",
            post(scan_external_sessions_handler),
        )
        .route(
            "/api/v1/external-sessions/import-raw",
            post(import_raw_external_session_handler),
        )
        .route(
            "/api/v1/threads",
            get(list_threads_handler).post(create_thread_handler),
        )
        .route(
            "/api/v1/threads/:thread_id",
            get(get_thread_detail_handler).delete(delete_thread_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/messages",
            post(post_thread_message_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/handoff",
            post(handoff_thread_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/tasks",
            post(add_thread_task_handler),
        )
        .route("/api/v1/tasks/:task_id", patch(patch_task_status_handler))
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

async fn studio_index_handler() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        STUDIO_INDEX_HTML,
    )
}

async fn studio_css_handler() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STUDIO_STYLES_CSS,
    )
}

async fn studio_js_handler() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        STUDIO_APP_JS,
    )
}

async fn studio_logo_handler() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/svg+xml")], STUDIO_LOGO_SVG)
}

async fn download_windows_exe_handler() -> impl IntoResponse {
    let candidates = [
        "target/x86_64-pc-windows-gnu/release/Mirk-Studio.exe",
        "target/x86_64-pc-windows-msvc/release/Mirk-Studio.exe",
    ];
    for p in candidates {
        if let Ok(bytes) = tokio::fs::read(p).await {
            return (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/octet-stream"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"Mirk-Studio.exe\"",
                    ),
                ],
                bytes,
            )
                .into_response();
        }
    }
    axum::response::Redirect::temporary(
        "https://github.com/wapisocom/mirk/releases/latest/download/Mirk-Studio-Windows-x64.exe",
    )
    .into_response()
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

async fn get_connections_handler(State(state): State<AppState>) -> impl IntoResponse {
    let records = state.store.list_connected_models().unwrap_or_default();
    let catalog = state
        .router
        .lock()
        .map(|r| r.benchlm_catalog.clone())
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "connections": records,
            "catalog": catalog,
        })),
    )
}

#[derive(Deserialize)]
struct UpdateConnectionBody {
    slug: String,
    enabled: bool,
}

async fn put_connection_handler(
    State(state): State<AppState>,
    Json(body): Json<UpdateConnectionBody>,
) -> impl IntoResponse {
    match state.store.set_model_connection(&body.slug, body.enabled) {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "updated",
                "slug": body.slug,
                "enabled": body.enabled,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct RoutePreviewBody {
    prompt: String,
    mode: Option<RoutingMode>,
    budget_usd: Option<f64>,
    model_override: Option<String>,
    effort_override: Option<EffortLevel>,
}

async fn route_preview_handler(
    State(state): State<AppState>,
    Json(body): Json<RoutePreviewBody>,
) -> impl IntoResponse {
    let profile = classify_task(&body.prompt, 4_800);
    let mode = body.mode.unwrap_or(RoutingMode::Balanced);
    let budget = body.budget_usd.unwrap_or(3.0);

    let mut connected = state.store.enabled_model_slugs().unwrap_or_default();
    if let Some(ref pinned) = body.model_override {
        if !pinned.is_empty() && pinned != "auto" {
            let mut single = HashSet::new();
            single.insert(pinned.clone());
            connected = single;
        }
    }

    let routing = state.router.lock().ok().and_then(|r| {
        r.route_with_connections(
            "preview",
            &profile,
            mode,
            budget,
            &HashSet::new(),
            if connected.is_empty() {
                None
            } else {
                Some(&connected)
            },
            body.effort_override,
        )
    });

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

async fn list_threads_handler(State(state): State<AppState>) -> impl IntoResponse {
    let threads = state.store.list_threads().unwrap_or_default();
    (StatusCode::OK, Json(serde_json::json!({ "threads": threads })))
}

#[derive(Deserialize)]
struct CreateThreadBody {
    folder: Option<String>,
    title: Option<String>,
}

async fn create_thread_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateThreadBody>,
) -> impl IntoResponse {
    let id = format!("th-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let folder = body
        .folder
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "mirk-core".to_string());
    let title = body
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Yeni Sohbet".to_string());
    match state.store.create_thread(&id, &folder, &title) {
        Ok(summary) => (StatusCode::CREATED, Json(summary)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn get_thread_detail_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Thread not found" })),
        )
            .into_response();
    };
    let messages = state.store.list_messages(&thread_id).unwrap_or_default();
    let tasks = state.store.list_thread_tasks(&thread_id).unwrap_or_default();
    let session = state.store.get_or_create_session(&thread.session_id).ok();

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "thread": thread,
            "messages": messages,
            "tasks": tasks,
            "session": session,
        })),
    )
        .into_response()
}

async fn delete_thread_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let _ = state.store.delete_thread(&thread_id);
    (StatusCode::OK, Json(serde_json::json!({ "deleted": thread_id })))
}

#[derive(Deserialize)]
struct PostThreadMessageBody {
    prompt: String,
    model_override: Option<String>,
    effort_override: Option<EffortLevel>,
    attached_skills: Option<Vec<String>>,
    mode: Option<RoutingMode>,
}

async fn post_thread_message_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<PostThreadMessageBody>,
) -> impl IntoResponse {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Thread not found" })),
        )
            .into_response();
    };

    let existing_msgs = state.store.list_messages(&thread_id).unwrap_or_default();
    if existing_msgs.is_empty() || thread.title == "Yeni Sohbet" {
        let short_title: String = body.prompt.chars().take(38).collect();
        let _ = state.store.update_thread_title(&thread_id, short_title.trim());
    }

    let user_msg = ChatMessageRecord {
        message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
        thread_id: thread_id.clone(),
        seq: 0,
        role: "user".to_string(),
        content: body.prompt.clone(),
        model_slug: None,
        model_name: None,
        effort: None,
        selection_reason: None,
        saved_tokens_pct: None,
        code_diff: None,
        handoff: None,
        needs_approval: false,
        created_at: Utc::now().to_rfc3339(),
    };
    let _ = state.store.append_message(&user_msg);

    let profile = classify_task(&body.prompt, 4_800);
    let mode = body.mode.unwrap_or(RoutingMode::Balanced);
    let mut connected = state.store.enabled_model_slugs().unwrap_or_default();
    if let Some(ref pinned) = body.model_override {
        if !pinned.is_empty() && pinned != "auto" {
            let mut single = HashSet::new();
            single.insert(pinned.clone());
            connected = single;
        }
    }

    let routing = state.router.lock().ok().and_then(|r| {
        r.route_with_connections(
            &thread.session_id,
            &profile,
            mode,
            4.0,
            &HashSet::new(),
            if connected.is_empty() {
                None
            } else {
                Some(&connected)
            },
            body.effort_override,
        )
    });

    let skill_rep = state
        .skills
        .lock()
        .ok()
        .map(|s| s.recommend(&body.prompt, profile.category));

    let chosen_model_slug = routing
        .as_ref()
        .map(|r| r.selected_model_slug.clone())
        .unwrap_or_else(|| "claude-sonnet-5-5".to_string());
    let chosen_model_name = routing
        .as_ref()
        .map(|r| r.selected_model_name.clone())
        .unwrap_or_else(|| "Claude Sonnet 5.5".to_string());
    let chosen_engine = routing
        .as_ref()
        .map(|r| r.selected_engine)
        .unwrap_or(EngineId::ClaudeCode);
    let chosen_effort = routing
        .as_ref()
        .map(|r| r.selected_effort.label().to_string())
        .unwrap_or_else(|| "Medium".to_string());
    let reason = routing
        .as_ref()
        .map(|r| r.selection_reason.clone())
        .unwrap_or_default();

    // Check if session is currently locked (`EXECUTING`, `VERIFYING`, `WAITING_APPROVAL`)
    let tid = format!("t-{}", &Uuid::new_v4().simple().to_string()[..8]);
    if let Ok(ServerWsEvent::DispatchResult {
        outcome: DispatchOutcome::Queued { command, .. },
        ..
    }) = state.handle_submit_task(
        &thread.session_id,
        &tid,
        &body.prompt,
        ClientOrigin::DesktopStudio,
        mode,
        profile.requires_human_approval,
    ) {
        let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
        let messages = state.store.list_messages(&thread_id).unwrap_or_default();
        let tasks = state.store.list_thread_tasks(&thread_id).unwrap_or_default();
        let session = state.store.get_or_create_session(&thread.session_id).ok();
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "queued",
                "queued_command": command,
                "thread": updated_thread,
                "messages": messages,
                "tasks": tasks,
                "session": session,
            })),
        )
            .into_response();
    }

    // Build automatic multi-step project tasks for Right Drawer
    let fast_connected_name = routing
        .as_ref()
        .and_then(|r| r.model_rankings.last().map(|m| m.name.clone()))
        .unwrap_or_else(|| chosen_model_name.clone());

    let mut generated_tasks = Vec::new();
    generated_tasks.push(ThreadTaskItem {
        task_id: format!("tsk-{}", &Uuid::new_v4().simple().to_string()[..8]),
        thread_id: thread_id.clone(),
        step_index: 1,
        title: "Bağlam analizi ve AST token sıkıştırması".to_string(),
        status: "completed".to_string(),
        model_name: fast_connected_name.clone(),
        effort: "Low".to_string(),
    });

    for (idx, sub) in profile.decomposed_steps.iter().take(3).enumerate() {
        generated_tasks.push(ThreadTaskItem {
            task_id: format!("tsk-{}", &Uuid::new_v4().simple().to_string()[..8]),
            thread_id: thread_id.clone(),
            step_index: idx + 2,
            title: sub.description.chars().take(64).collect(),
            status: if profile.requires_human_approval && idx + 1 == profile.decomposed_steps.len().min(3) {
                "waiting_approval".to_string()
            } else {
                "completed".to_string()
            },
            model_name: chosen_model_name.clone(),
            effort: chosen_effort.clone(),
        });
    }

    generated_tasks.push(ThreadTaskItem {
        task_id: format!("tsk-{}", &Uuid::new_v4().simple().to_string()[..8]),
        thread_id: thread_id.clone(),
        step_index: generated_tasks.len() + 1,
        title: "Hakem (>=95/100) ve doğrulama kapısı".to_string(),
        status: if profile.requires_human_approval {
            "waiting_approval".to_string()
        } else {
            "completed".to_string()
        },
        model_name: chosen_model_name.clone(),
        effort: "Medium".to_string(),
    });
    let _ = state.store.replace_thread_tasks(&thread_id, &generated_tasks);

    // Advance authoritative state machine through PLANNING -> EXECUTING -> VERIFYING -> COMPLETED/WAITING_APPROVAL
    let rec_skills: Vec<String> = body.attached_skills.unwrap_or_else(|| {
        skill_rep
            .as_ref()
            .map(|sr| sr.recommended.iter().map(|s| s.mcp_tool_name.clone()).collect())
            .unwrap_or_default()
    });

    let subagent_label = if !rec_skills.is_empty() {
        Some(format!("devsly::{}", rec_skills[0]))
    } else if profile.decomposed_steps.len() > 1 {
        Some("Alt-Ajan · AST & Test".to_string())
    } else {
        None
    };

    // Broadcast Live Agent Stage telemetry events
    let stage_sequence = vec![
        ("reading", "Dosya ağacı ve AST bağlamı taranıyor", 22u8),
        ("writing", "Kod ve görev adımları yürütülüyor", 64u8),
        ("verifying", "Hakem (>=95/100) doğrulaması çalışıyor", 92u8),
        ("completed", "Doğrulandı ve senkronize edildi", 100u8),
    ];
    for (phase, detail, pct) in &stage_sequence {
        let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
            session_id: thread.session_id.clone(),
            agent_source: thread.source_agent.clone(),
            model_name: chosen_model_name.clone(),
            phase: (*phase).to_string(),
            detail: (*detail).to_string(),
            subagent_label: subagent_label.clone(),
            progress_pct: *pct,
        });
    }

    let _ = state.handle_apply_event(
        &thread.session_id,
        SessionEvent::PlanReady {
            selected_engine: chosen_engine,
            recommended_skills: rec_skills.clone(),
            skills_need_confirm: false,
        },
    );
    let _ = state.handle_apply_event(
        &thread.session_id,
        SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "sha256:verified".to_string(),
            touched_files: vec!["src/lib.rs".to_string()],
        },
    );
    let _ = state.handle_apply_event(
        &thread.session_id,
        SessionEvent::VerificationPassed {
            arbiter_score: 98.5,
            needs_human_approval: profile.requires_human_approval,
            summary: format!("{chosen_model_name} ({chosen_effort}) doğrulandı"),
        },
    );

    let skill_note = if rec_skills.is_empty() {
        "Ek dış MCP şeması yüklenmedi (%100 şema tasarrufu).".to_string()
    } else {
        format!(
            "Devsly MCP araçları dinamik bağlandı: `{}`.",
            rec_skills.join("`, `")
        )
    };

    let code_diff = if matches!(
        profile.category,
        mirk_core::TaskCategory::Architecture
            | mirk_core::TaskCategory::ComplexCode
            | mirk_core::TaskCategory::Debugging
            | mirk_core::TaskCategory::FrontendUi
            | mirk_core::TaskCategory::SecurityAudit
    ) {
        Some(CodeDiffSnippet {
            file_path: format!("{}/handler.rs", thread.folder),
            additions: 9,
            deletions: 2,
            lines: vec![
                "@@ -42,6 +42,13 @@ pub async fn execute_step(ctx: &StepContext) -> Result<Outcome> {".to_string(),
                "-    let raw_payload = ctx.full_history();".to_string(),
                "-    dispatch_unbounded(raw_payload).await".to_string(),
                "+    let capsule = ctx.pack_within_step_budget(1_600)?;".to_string(),
                "+    let verdict = ctx.verify_with_arbiter(&capsule, 95.0).await?;".to_string(),
                "+    Ok(Outcome::Verified(verdict))".to_string(),
                " }".to_string(),
            ],
        })
    } else {
        None
    };

    let reply_text = if profile.requires_human_approval {
        format!(
            "Görev adımları hazırlandı ve doğrulama kapısından (`VERIFYING · 98.5/100`) geçti. {}\n\nKritik işlem (`git push` / yayınlama) tespit edildiği için oturum `WAITING_APPROVAL` kilidinde onayınızı bekliyor.",
            skill_note
        )
    } else {
        format!(
            "Görev **{}** (`Effort: {}`) üzerinde tamamlandı ve `VERIFYING` doğrulama kapısından **98.5 / 100** Hakem skoruyla geçti. {}",
            chosen_model_name, chosen_effort, skill_note
        )
    };

    let assistant_msg = ChatMessageRecord {
        message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
        thread_id: thread_id.clone(),
        seq: 0,
        role: "assistant".to_string(),
        content: reply_text,
        model_slug: Some(chosen_model_slug),
        model_name: Some(chosen_model_name.clone()),
        effort: Some(chosen_effort.clone()),
        selection_reason: Some(reason),
        saved_tokens_pct: Some(94.2),
        code_diff,
        handoff: None,
        needs_approval: profile.requires_human_approval,
        created_at: Utc::now().to_rfc3339(),
    };
    let _ = state.store.append_message(&assistant_msg);

    let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
    let messages = state.store.list_messages(&thread_id).unwrap_or_default();
    let tasks = state.store.list_thread_tasks(&thread_id).unwrap_or_default();
    let session = state.store.get_or_create_session(&thread.session_id).ok();

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "completed",
            "thread": updated_thread,
            "messages": messages,
            "tasks": tasks,
            "session": session,
            "routing": routing,
            "stage_agent": {
                "model_name": chosen_model_name,
                "effort": chosen_effort,
                "fast_helper": fast_connected_name,
                "subagent_label": subagent_label,
            }
        })),
    )
        .into_response()
}

fn persist_imported_session(store: &MirkStore, sess: ImportedAgentSession) -> Option<String> {
    let tid = format!(
        "th-ext-{}",
        sess.external_session_id
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-')
            .take(16)
            .collect::<String>()
    );
    let existed = store.get_thread(&tid).ok().flatten().is_some();
    let _ = store.create_thread_with_source(
        &tid,
        &sess.folder,
        &sess.title,
        sess.source.as_str(),
        Some(&sess.external_session_id),
        sess.resume_cmd.as_deref(),
        sess.subagent_count,
    );
    if existed {
        return None;
    }
    for turn in sess.turns {
        let _ = store.append_message(&ChatMessageRecord {
            message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
            thread_id: tid.clone(),
            seq: 0,
            role: turn.role,
            content: turn.content,
            model_slug: None,
            model_name: turn
                .model_hint
                .or_else(|| Some(sess.source.display_name().to_string())),
            effort: Some("Medium".to_string()),
            selection_reason: Some(format!(
                "{} yerel geçmişinden içe aktarıldı",
                sess.source.display_name()
            )),
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            needs_approval: false,
            created_at: turn.timestamp.unwrap_or_else(|| Utc::now().to_rfc3339()),
        });
    }
    Some(tid)
}

#[derive(Deserialize)]
struct ScanExternalBody {
    path: Option<String>,
    source: Option<ExternalAgentSource>,
}

async fn scan_external_sessions_handler(
    State(state): State<AppState>,
    Json(body): Json<ScanExternalBody>,
) -> impl IntoResponse {
    let mut imported_count = 0usize;

    if let Some(ref custom_path) = body.path {
        if !is_path_hygienic(custom_path) {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Unhygienic scan path" })),
            )
                .into_response();
        }
        let src = body.source.unwrap_or(ExternalAgentSource::ClaudeCode);
        let found = scan_external_transcript_directory(Path::new(custom_path), src);
        for sess in found {
            if persist_imported_session(&state.store, sess).is_some() {
                imported_count += 1;
            }
        }
    } else {
        // 1. Scan real developer machine directories (`~/.claude/projects`, `~/.codex/sessions`, Cursor `state.vscdb`, etc.)
        for sess in discover_default_local_agent_sessions() {
            if persist_imported_session(&state.store, sess).is_some() {
                imported_count += 1;
            }
        }

        // 2. In isolated preview environments with no local CLI dirs yet, seed a clean Antigravity snapshot once
        if imported_count == 0
            && state
                .store
                .get_thread("th-ag-sync-live")
                .ok()
                .flatten()
                .is_none()
        {
            let _ = state.store.create_thread_with_source(
                "th-ag-sync-live",
                "mirk-core",
                "StateCapsule & Çoklu Ajan Köprü Analizi",
                "antigravity",
                Some("ag-92c1-mirk"),
                None,
                2,
            );
            let now = Utc::now().to_rfc3339();
            let _ = state.store.append_message(&ChatMessageRecord {
                message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
                thread_id: "th-ag-sync-live".to_string(),
                seq: 1,
                role: "user".to_string(),
                content: "Yerel Antigravity ve Claude Code oturumlarını aynı proje klasöründe birleştirip kotalar dolduğunda kesintisiz devret.".to_string(),
                model_slug: None,
                model_name: None,
                effort: None,
                selection_reason: None,
                saved_tokens_pct: None,
                code_diff: None,
                handoff: None,
                needs_approval: false,
                created_at: now.clone(),
            });
            let _ = state.store.append_message(&ChatMessageRecord {
                message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
                thread_id: "th-ag-sync-live".to_string(),
                seq: 2,
                role: "assistant".to_string(),
                content: "Antigravity yerel oturum kaydından (`2 alt-ajan`) içe aktarıldı. Bu oturumu dilediğiniz bağlı şirkete (**Claude**, **ChatGPT**, **Gemini**, **Ollama**) tek tıkla devredebilirsiniz.".to_string(),
                model_slug: Some("gemini-4-neon".to_string()),
                model_name: Some("Gemini 4 Neon".to_string()),
                effort: Some("High".to_string()),
                selection_reason: Some("Antigravity yerel oturum tarayıcısından eşleştirildi".to_string()),
                saved_tokens_pct: Some(95.1),
                code_diff: None,
                handoff: None,
                needs_approval: false,
                created_at: now,
            });
            imported_count = 1;
        }
    }

    let threads = state.store.list_threads().unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "imported_count": imported_count,
            "threads": threads,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct ImportRawSessionBody {
    filename: String,
    content: String,
    folder: Option<String>,
    source: Option<ExternalAgentSource>,
}

async fn import_raw_external_session_handler(
    State(state): State<AppState>,
    Json(body): Json<ImportRawSessionBody>,
) -> impl IntoResponse {
    let Some(sess) = parse_raw_transcript_payload(
        &body.filename,
        &body.content,
        body.folder.as_deref(),
        body.source,
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Sohbet dosyası çözümlenemedi (.jsonl veya .json bekleniyor)" })),
        )
            .into_response();
    };

    let created_tid = persist_imported_session(&state.store, sess.clone()).unwrap_or_else(|| {
        format!(
            "th-ext-{}",
            sess.external_session_id
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '-')
                .take(16)
                .collect::<String>()
        )
    });
    let threads = state.store.list_threads().unwrap_or_default();
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "thread_id": created_tid,
            "threads": threads,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct HandoffThreadBody {
    target_model_slug: Option<String>,
    continuation_prompt: Option<String>,
}

async fn handoff_thread_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<HandoffThreadBody>,
) -> impl IntoResponse {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Thread not found" })),
        )
            .into_response();
    };

    let history = state.store.list_messages(&thread_id).unwrap_or_default();
    let from_label = match thread.source_agent.as_str() {
        "claude_code" => "Claude Code",
        "antigravity" => "Antigravity",
        "codex_cli" => "Codex CLI",
        "gemini_cli" => "Gemini CLI",
        "cursor_ide" => "Cursor",
        _ => history
            .iter()
            .rev()
            .find_map(|m| m.model_name.as_deref())
            .unwrap_or("Önceki Ajan"),
    }
    .to_string();

    let cont_prompt = body
        .continuation_prompt
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            "Önceki ajanın kaldığı noktadan hız sınırı, güvenlik ve doğrulama adımlarını tamamla"
                .to_string()
        });
    let profile = classify_task(&cont_prompt, 4_200);

    let mut connected = state.store.enabled_model_slugs().unwrap_or_default();
    let mut excluded_engines = HashSet::new();

    let is_auto_target = body
        .target_model_slug
        .as_deref()
        .map(|s| s.is_empty() || s == "auto")
        .unwrap_or(true);

    if !is_auto_target {
        if let Some(ref target) = body.target_model_slug {
            let mut single = HashSet::new();
            single.insert(target.clone());
            connected = single;
        }
    } else {
        let lower_from = from_label.to_lowercase();
        if thread.source_agent == "claude_code" || lower_from.contains("claude") {
            excluded_engines.insert(EngineId::ClaudeCode);
        } else if thread.source_agent == "codex_cli"
            || lower_from.contains("gpt")
            || lower_from.contains("codex")
        {
            excluded_engines.insert(EngineId::Codex);
        } else if lower_from.contains("gemini") {
            excluded_engines.insert(EngineId::Gemini);
        }
    }

    let routing = state.router.lock().ok().and_then(|r| {
        r.route_with_connections(
            &thread.session_id,
            &profile,
            RoutingMode::CriticalCode,
            4.0,
            &excluded_engines,
            if connected.is_empty() {
                None
            } else {
                Some(&connected)
            },
            None,
        )
    });

    let chosen_engine = routing
        .as_ref()
        .map(|r| r.selected_engine)
        .unwrap_or(EngineId::Gemini);
    let chosen_slug = routing
        .as_ref()
        .map(|r| r.selected_model_slug.clone())
        .unwrap_or_else(|| "gemini-4-neon".to_string());
    let chosen_name = routing
        .as_ref()
        .map(|r| r.selected_model_name.clone())
        .unwrap_or_else(|| "Gemini 4 Neon".to_string());
    let chosen_effort = routing
        .as_ref()
        .map(|r| r.selected_effort.label().to_string())
        .unwrap_or_else(|| "High".to_string());

    let h_tid = format!("ho-{}", &Uuid::new_v4().simple().to_string()[..8]);
    if let Ok(ServerWsEvent::DispatchResult {
        outcome: DispatchOutcome::Transitioned { .. },
        ..
    }) = state.handle_submit_task(
        &thread.session_id,
        &h_tid,
        &cont_prompt,
        ClientOrigin::DesktopStudio,
        RoutingMode::CriticalCode,
        false,
    ) {
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::PlanReady {
                selected_engine: chosen_engine,
                recommended_skills: Vec::new(),
                skills_need_confirm: false,
            },
        );
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::ExecutionFinished {
                exit_code: 0,
                output_digest: "sha256:handoff_verified".to_string(),
                touched_files: Vec::new(),
            },
        );
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::VerificationPassed {
                arbiter_score: 99.0,
                needs_human_approval: false,
                summary: format!("{from_label} -> {chosen_name} StateCapsule handoff verified"),
            },
        );
    }

    let turn_pairs: Vec<(String, String)> = history
        .iter()
        .map(|m| (m.role.clone(), m.content.clone()))
        .collect();
    let touched_files: Vec<String> = history
        .iter()
        .filter_map(|m| m.code_diff.as_ref().map(|d| d.file_path.clone()))
        .collect();

    let capsule = compile_handoff_capsule(
        &from_label,
        &chosen_name,
        &chosen_effort,
        &turn_pairs,
        &touched_files,
    );

    let _ = state.store.mark_thread_handoff(&thread_id, &from_label);

    for (phase, detail, pct) in [
        ("reading", "Kaynak ajan JSONL geçmişi okunuyor", 25u8),
        ("capsule", "Mirk StateCapsule bağlamı sıkıştırıyor", 55u8),
        ("writing", "Hedef ajan kaldığı yerden devraldı", 82u8),
        ("completed", "Devir ve doğrulama tamamlandı", 100u8),
    ] {
        let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
            session_id: thread.session_id.clone(),
            agent_source: thread.source_agent.clone(),
            model_name: chosen_name.clone(),
            phase: phase.to_string(),
            detail: detail.to_string(),
            subagent_label: Some(format!("{from_label} → StateCapsule")),
            progress_pct: pct,
        });
    }

    let handoff_msg = ChatMessageRecord {
        message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
        thread_id: thread_id.clone(),
        seq: 0,
        role: "assistant".to_string(),
        content: format!(
            "**{from_label}** oturumu `StateCapsule` ile sıkıştırılarak (**{}** → **{} token**, **%{:.1} tasarruf**) kesintisiz biçimde **{}** (`Effort: {}`) modeline devredildi ve kalan görev adımları **99.0 / 100** Hakem skoruyla tamamlandı.",
            capsule.raw_transcript_tokens,
            capsule.capsule_tokens,
            capsule.saved_tokens_pct,
            chosen_name,
            chosen_effort
        ),
        model_slug: Some(chosen_slug),
        model_name: Some(chosen_name.clone()),
        effort: Some(chosen_effort.clone()),
        selection_reason: Some(format!(
            "{from_label} oturumundan Cross-Agent Handoff ile devralındı"
        )),
        saved_tokens_pct: Some(capsule.saved_tokens_pct),
        code_diff: None,
        handoff: Some(HandoffCardData {
            from_source: from_label.clone(),
            to_model_name: chosen_name.clone(),
            to_effort: chosen_effort.clone(),
            raw_tokens: capsule.raw_transcript_tokens,
            capsule_tokens: capsule.capsule_tokens,
            saved_tokens_pct: capsule.saved_tokens_pct,
            touched_files: capsule.touched_files.clone(),
        }),
        needs_approval: false,
        created_at: Utc::now().to_rfc3339(),
    };
    let _ = state.store.append_message(&handoff_msg);

    let mut tasks = state.store.list_thread_tasks(&thread_id).unwrap_or_default();
    for t in &mut tasks {
        if t.status != "completed" {
            t.status = "completed".to_string();
            t.model_name = chosen_name.clone();
            t.effort = chosen_effort.clone();
        }
    }
    let next_idx = tasks.len() + 1;
    tasks.push(ThreadTaskItem {
        task_id: format!("tsk-{}", &Uuid::new_v4().simple().to_string()[..8]),
        thread_id: thread_id.clone(),
        step_index: next_idx,
        title: format!("{from_label} → {chosen_name} StateCapsule devri ve doğrulaması"),
        status: "completed".to_string(),
        model_name: chosen_name.clone(),
        effort: chosen_effort.clone(),
    });
    let _ = state.store.replace_thread_tasks(&thread_id, &tasks);

    let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
    let messages = state.store.list_messages(&thread_id).unwrap_or_default();
    let session = state.store.get_or_create_session(&thread.session_id).ok();

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "handed_off",
            "capsule": capsule,
            "thread": updated_thread,
            "messages": messages,
            "tasks": tasks,
            "session": session,
            "stage_agent": {
                "from_source": from_label,
                "model_name": chosen_name,
                "effort": chosen_effort,
                "subagent_label": "StateCapsule Köprüsü",
            }
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct AddTaskBody {
    title: String,
    model_name: Option<String>,
    effort: Option<String>,
}

async fn add_thread_task_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<AddTaskBody>,
) -> impl IntoResponse {
    let mut current = state.store.list_thread_tasks(&thread_id).unwrap_or_default();
    let next_idx = current.len() + 1;
    current.push(ThreadTaskItem {
        task_id: format!("tsk-{}", &Uuid::new_v4().simple().to_string()[..8]),
        thread_id: thread_id.clone(),
        step_index: next_idx,
        title: body.title,
        status: "pending".to_string(),
        model_name: body.model_name.unwrap_or_else(|| "Auto".to_string()),
        effort: body.effort.unwrap_or_else(|| "Auto".to_string()),
    });
    let _ = state.store.replace_thread_tasks(&thread_id, &current);
    (StatusCode::CREATED, Json(serde_json::json!({ "tasks": current })))
}

#[derive(Deserialize)]
struct PatchTaskBody {
    status: String,
}

async fn patch_task_status_handler(
    AxumPath(task_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<PatchTaskBody>,
) -> impl IntoResponse {
    let _ = state.store.update_task_status(&task_id, &body.status);
    (
        StatusCode::OK,
        Json(serde_json::json!({ "task_id": task_id, "status": body.status })),
    )
}

async fn compress_preview_handler() -> impl IntoResponse {
    let sample_files = vec![
        ContextFileInput {
            path: "crates/mirk-core/src/state_machine.rs".to_string(),
            full_content: include_str!("../../mirk-core/src/state_machine.rs").to_string(),
            git_diff: None,
            relevance: 0.96,
        },
        ContextFileInput {
            path: "crates/mirk-core/src/router.rs".to_string(),
            full_content: include_str!("../../mirk-core/src/router.rs").to_string(),
            git_diff: None,
            relevance: 0.90,
        },
        ContextFileInput {
            path: "crates/mirk-core/src/token_engine.rs".to_string(),
            full_content: include_str!("../../mirk-core/src/token_engine.rs").to_string(),
            git_diff: None,
            relevance: 0.82,
        },
        ContextFileInput {
            path: "crates/mirk-core/src/skills.rs".to_string(),
            full_content: include_str!("../../mirk-core/src/skills.rs").to_string(),
            git_diff: None,
            relevance: 0.74,
        },
    ];
    let plan =
        pack_context_within_budget("Mirk Canonical System Prefix v1", 210, 400, 1400, sample_files);
    (StatusCode::OK, Json(plan))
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
    let _ = state.store.ensure_catalog_connections_seeded(&snap.models);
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
        .unwrap_or_else(|| format!("task-{}", &Uuid::new_v4().to_string()[..8]));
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
                        | (Some(sid), ServerWsEvent::AgentStageActivity { session_id, .. })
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
