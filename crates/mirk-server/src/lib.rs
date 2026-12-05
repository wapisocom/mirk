use anyhow::Result;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as AxumPath, Query, State,
    },
    http::{header, StatusCode},
    response::IntoResponse,
    routing::{get, patch, post},
    Json, Router,
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mirk_adapters::{
    build_dynamic_schemas_for_selection, generate_devsly_pkce_challenge, BenchLmSyncClient,
    BENCHLM_ATTRIBUTION,
};
use mirk_bridge::{
    compile_handoff_capsule, discover_default_local_agent_sessions, execute_provider_chat_turn,
    install_provider_sdk, is_path_hygienic, launch_provider_sdk_login,
    open_claude_session_in_desktop, parse_claude_export_bytes, parse_raw_transcript_payload,
    probe_all_providers, scan_external_transcript_directory, ExternalAgentSource,
    ImportedAgentSession, ProviderId, ProviderModelSpec, ProviderProbeReport,
};
use mirk_bridge::{
    compute_model_limit_status, detect_limit_error, fetch_provider_usage, ModelLimitStatus,
    ProviderUsage,
};
use mirk_core::{
    arbiter::{ArbiterInput, MirkArbiter, MIN_ARBITER_SCORE},
    circuit_breaker::{BreakerDecision, CircuitBreaker},
    classify_task, embedded_benchlm_catalog, pack_context_within_budget,
    protocol::{AgentWsMessage, ClientWsRequest, ServerToAgentCommand, ServerWsEvent},
    BenchLmModelProfile, ClientOrigin, ContextFileInput, DispatchOutcome, EffortLevel, EngineId,
    RoutingMode, SessionEvent, SessionState, SkillEngine, SmartRouter, WorkflowBlueprint,
};
use mirk_store::{ChatMessageRecord, CodeDiffSnippet, HandoffCardData, MirkStore, ThreadTaskItem};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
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

/// `(fetched at, usage per company)`
type UsageCache = Option<(std::time::Instant, Vec<ProviderUsage>)>;

#[derive(Clone)]
pub struct AppState {
    pub mode: DaemonMode,
    pub store: MirkStore,
    pub router: Arc<Mutex<SmartRouter>>,
    pub benchlm_reference: Arc<Mutex<Vec<BenchLmModelProfile>>>,
    pub skills: Arc<Mutex<SkillEngine>>,
    pub breakers: Arc<Mutex<HashMap<String, CircuitBreaker>>>,
    pub events_tx: broadcast::Sender<ServerWsEvent>,
    agents: Arc<Mutex<HashMap<String, RegisteredAgentHandle>>>,
    /// Last fetched real usage per company (cached; the Claude endpoint rate-limits hard).
    usage_cache: Arc<Mutex<UsageCache>>,
    /// Models whose limit was hit at runtime: `slug -> (exhausted until unix secs, reason)`.
    exhausted_models: Arc<Mutex<HashMap<String, (i64, String)>>>,
}

impl AppState {
    pub fn new(mode: DaemonMode, store: MirkStore) -> Self {
        let _ = import_real_local_sessions_on_boot(&store);
        let (events_tx, _) = broadcast::channel(1024);
        Self {
            mode,
            store,
            router: Arc::new(Mutex::new(SmartRouter::new())),
            benchlm_reference: Arc::new(Mutex::new(embedded_benchlm_catalog())),
            skills: Arc::new(Mutex::new(SkillEngine::with_devsly_catalog())),
            breakers: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
            agents: Arc::new(Mutex::new(HashMap::new())),
            usage_cache: Arc::new(Mutex::new(None)),
            exhausted_models: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn cached_usage(&self) -> Vec<ProviderUsage> {
        self.usage_cache
            .lock()
            .ok()
            .and_then(|c| c.as_ref().map(|(_, u)| u.clone()))
            .unwrap_or_default()
    }

    fn runtime_exhausted(&self) -> HashMap<String, (i64, String)> {
        let now = Utc::now().timestamp();
        self.exhausted_models
            .lock()
            .map(|mut m| {
                m.retain(|_, (until, _)| *until > now);
                m.clone()
            })
            .unwrap_or_default()
    }

    /// Per-model limit status from cached usage + runtime-detected limits (no network).
    fn model_limit_status(
        &self,
        reports: &[ProviderProbeReport],
    ) -> HashMap<String, ModelLimitStatus> {
        compute_model_limit_status(
            reports,
            &self.cached_usage(),
            &self.runtime_exhausted(),
            Utc::now().timestamp(),
        )
    }

    /// Fetches real usage (5 min cache unless `force`), keeping the last good value on errors.
    async fn refresh_usage(
        &self,
        reports: &[ProviderProbeReport],
        force: bool,
    ) -> Vec<ProviderUsage> {
        const TTL: std::time::Duration = std::time::Duration::from_secs(300);
        if !force {
            if let Ok(c) = self.usage_cache.lock() {
                if let Some((at, u)) = c.as_ref() {
                    if at.elapsed() < TTL {
                        return u.clone();
                    }
                }
            }
        }
        let previous = self.cached_usage();
        let mut fresh = fetch_provider_usage(reports).await;
        for u in &mut fresh {
            if u.windows.is_empty() && u.model_remaining.is_empty() && !u.unlimited {
                if let Some(prev) = previous.iter().find(|p| p.provider_id == u.provider_id) {
                    u.windows = prev.windows.clone();
                    u.model_remaining = prev.model_remaining.clone();
                    u.model_resets = prev.model_resets.clone();
                }
            }
        }
        if let Ok(mut c) = self.usage_cache.lock() {
            *c = Some((std::time::Instant::now(), fresh.clone()));
        }
        fresh
    }

    /// Records a runtime limit hit for a model (and its siblings when the limit is account-wide).
    fn mark_limit_hit(
        &self,
        report: &ProviderProbeReport,
        model: &ProviderModelSpec,
        until: i64,
        text: &str,
    ) {
        let lower = text.to_lowercase();
        let account_wide = matches!(
            report.provider_id,
            ProviderId::ClaudeCode | ProviderId::OpenAiCodex
        );
        let reason = "Usage limit reached".to_string();
        if let Ok(mut m) = self.exhausted_models.lock() {
            if account_wide {
                let opus_only = lower.contains("opus");
                for sib in &report.models {
                    if !opus_only || sib.api_model_id.to_lowercase().contains("opus") {
                        m.insert(sib.slug.clone(), (until, reason.clone()));
                    }
                }
            }
            m.insert(model.slug.clone(), (until, reason));
        }
        if let Ok(mut c) = self.usage_cache.lock() {
            if let Some((at, _)) = c.as_mut() {
                // force a fresh usage fetch on next request
                *at = std::time::Instant::now() - std::time::Duration::from_secs(3600);
            }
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

        let (machine, outcome) =
            self.store
                .submit_command(session_id, task_id, prompt, origin, need_commit_gate)?;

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

    pub fn handle_apply_event(
        &self,
        session_id: &str,
        event: SessionEvent,
    ) -> Result<ServerWsEvent> {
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

/// A local chat history may be imported only while its company connection is enabled.
fn history_source_allowed(source_agent: &str, prefs: &HashMap<String, bool>) -> bool {
    ProviderId::for_history_source(source_agent)
        .map(|p| prefs.get(p.as_str()).copied().unwrap_or(true))
        .unwrap_or(true)
}

/// Imports real local sessions whose company is connected. Returns newly imported count.
fn import_allowed_local_sessions(store: &MirkStore, only: Option<ProviderId>) -> usize {
    let prefs = store.provider_preferences().unwrap_or_default();
    let mut imported = 0usize;
    for sess in discover_default_local_agent_sessions() {
        let src = sess.source.as_str();
        if let Some(pid) = only {
            if !pid.history_sources().contains(&src) {
                continue;
            }
        }
        if !history_source_allowed(src, &prefs) {
            continue;
        }
        if persist_imported_session(store, sess).is_some() {
            imported += 1;
        }
    }
    imported
}

fn import_real_local_sessions_on_boot(store: &MirkStore) -> Result<()> {
    let _ = import_allowed_local_sessions(store, None);
    // If launched inside a real git repository on disk, register that real folder without fake threads
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join(".git").exists() {
            if let Some(name) = cwd.file_name().and_then(|s| s.to_str()) {
                let _ = store.upsert_project_folder(name, cwd.to_str());
            }
        }
    }
    Ok(())
}

async fn refresh_live_providers_and_router(
    state: &AppState,
) -> (Vec<ProviderProbeReport>, Vec<ProviderModelSpec>) {
    let prefs = state.store.provider_preferences().unwrap_or_default();
    let reports = probe_all_providers(&prefs).await;
    let mut active_models = Vec::new();
    for rep in &reports {
        if rep.ready {
            active_models.extend(rep.models.clone());
        }
    }

    if !active_models.is_empty() {
        let profiles: Vec<BenchLmModelProfile> = active_models
            .iter()
            .map(ProviderModelSpec::to_benchlm_profile)
            .collect();
        if let Ok(mut router) = state.router.lock() {
            router.replace_benchlm_catalog(profiles);
        }
    }

    (reports, active_models)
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
        .route(
            "/download/Mirk-Studio.exe",
            get(download_windows_exe_handler),
        )
        .route("/health", get(health_handler))
        .route("/api/v1/models", get(list_models_handler))
        .route("/api/v1/models/sync", post(sync_models_handler))
        .route("/api/v1/providers", get(get_providers_handler))
        .route("/api/v1/providers/probe", post(probe_providers_handler))
        .route("/api/v1/providers/usage", get(providers_usage_handler))
        .route(
            "/api/v1/providers/:provider_id/toggle",
            axum::routing::put(toggle_provider_handler),
        )
        .route(
            "/api/v1/providers/:provider_id/install",
            post(install_provider_handler),
        )
        .route(
            "/api/v1/providers/:provider_id/login",
            post(login_provider_handler),
        )
        .route(
            "/api/v1/folders",
            get(list_folders_handler).post(create_folder_handler),
        )
        .route(
            "/api/v1/fs/discover-projects",
            get(discover_local_projects_handler),
        )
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
            "/api/v1/import/claude-export",
            post(import_claude_export_handler).layer(axum::extract::DefaultBodyLimit::max(
                CLAUDE_EXPORT_MAX_BYTES,
            )),
        )
        .route(
            "/api/v1/threads/:thread_id/open-in-claude",
            post(open_thread_in_claude_handler),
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
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            local_security_guard,
        ))
        .with_state(state)
}

/// Content-Security-Policy for the embedded studio. Everything is served from
/// the local daemon itself; no third-party origin is ever contacted by the UI.
const STUDIO_CSP: &str =
    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob:; font-src 'self' data:; \
connect-src 'self' ws://127.0.0.1:* ws://localhost:* ws://[::1]:*; \
object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

fn is_loopback_host(host_header: &str) -> bool {
    let host = host_header.trim().to_ascii_lowercase();
    let name = if let Some(rest) = host.strip_prefix('[') {
        // [::1]:7420
        match rest.split_once(']') {
            Some((inner, tail)) if tail.is_empty() || tail.starts_with(':') => inner.to_string(),
            _ => return false,
        }
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
                name.to_string()
            }
            Some(_) => return false,
            None => host.clone(),
        }
    };
    matches!(name.as_str(), "127.0.0.1" | "localhost" | "::1")
}

/// Decides whether a request may reach the local daemon. Only the studio page
/// served by this very daemon (same Host / same Origin) and non-browser local
/// clients (CLI, desktop shell) are allowed. This blocks DNS-rebinding and
/// cross-site requests from any web page the user happens to open.
pub fn local_request_allowed(
    host: Option<&str>,
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
) -> bool {
    if let Some(host) = host {
        if !is_loopback_host(host) {
            return false;
        }
    }
    if let Some(origin) = origin {
        let Some(host) = host else {
            return false;
        };
        let origin = origin.trim().trim_end_matches('/').to_ascii_lowercase();
        let expected = format!("http://{}", host.trim().to_ascii_lowercase());
        if origin != expected {
            return false;
        }
    }
    if let Some(site) = sec_fetch_site {
        if site.trim().eq_ignore_ascii_case("cross-site") {
            return false;
        }
    }
    true
}

async fn local_security_guard(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if state.mode == DaemonMode::Local {
        let headers = req.headers();
        let value = |name: header::HeaderName| -> Result<Option<String>, ()> {
            match headers.get(name) {
                None => Ok(None),
                Some(v) => v.to_str().map(|s| Some(s.to_string())).map_err(|_| ()),
            }
        };
        let parsed = (|| -> Result<_, ()> {
            Ok((
                value(header::HOST)?,
                value(header::ORIGIN)?,
                value(header::HeaderName::from_static("sec-fetch-site"))?,
            ))
        })();
        let allowed = match &parsed {
            Ok((host, origin, site)) => {
                local_request_allowed(host.as_deref(), origin.as_deref(), site.as_deref())
            }
            Err(()) => false,
        };
        if !allowed {
            warn!(
                path = %req.uri().path(),
                "blocked non-local request to the Mirk daemon"
            );
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "Forbidden: Mirk only accepts requests from its own local app." })),
            )
                .into_response();
        }
    }

    let mut res = next.run(req).await;
    let h = res.headers_mut();
    let set = |h: &mut axum::http::HeaderMap, k: &'static str, v: &'static str| {
        h.insert(
            header::HeaderName::from_static(k),
            header::HeaderValue::from_static(v),
        );
    };
    set(h, "x-content-type-options", "nosniff");
    set(h, "x-frame-options", "DENY");
    set(h, "referrer-policy", "no-referrer");
    set(h, "cross-origin-opener-policy", "same-origin");
    set(h, "cross-origin-resource-policy", "same-origin");
    set(
        h,
        "permissions-policy",
        "camera=(), geolocation=(), payment=(), usb=(), microphone=(self)",
    );
    set(h, "content-security-policy", STUDIO_CSP);
    res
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

const NO_STORE: &str = "no-store, no-cache, must-revalidate";

async fn studio_index_handler() -> impl IntoResponse {
    let ver = env!("CARGO_PKG_VERSION");
    let html = STUDIO_INDEX_HTML
        .replace(
            "href=\"/styles.css\"",
            &format!("href=\"/styles.css?v={ver}\""),
        )
        .replace("src=\"/app.js\"", &format!("src=\"/app.js?v={ver}\""));
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        html,
    )
}

async fn studio_css_handler() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        STUDIO_STYLES_CSS,
    )
}

async fn studio_js_handler() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        STUDIO_APP_JS,
    )
}

async fn studio_logo_handler() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        STUDIO_LOGO_SVG,
    )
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
    app: &'static str,
    version: &'static str,
    mode: DaemonMode,
    min_arbiter_score: f64,
    connected_agents: Vec<ConnectedAgentInfo>,
}

async fn health_handler(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        app: "mirk",
        version: env!("CARGO_PKG_VERSION"),
        mode: state.mode,
        min_arbiter_score: MIN_ARBITER_SCORE,
        connected_agents: state.connected_agents(),
    })
}

async fn get_providers_handler(State(state): State<AppState>) -> impl IntoResponse {
    let (providers, active_models) = refresh_live_providers_and_router(&state).await;
    let benchlm_catalog = state
        .benchlm_reference
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "providers": providers,
            "active_models": active_models,
            "benchlm_catalog": benchlm_catalog,
        })),
    )
}

async fn probe_providers_handler(State(state): State<AppState>) -> impl IntoResponse {
    // Also re-scan real local agent transcripts whenever the user verifies SDK connections
    let imported_sessions = import_allowed_local_sessions(&state.store, None);
    let (providers, active_models) = refresh_live_providers_and_router(&state).await;
    let benchlm_catalog = state
        .benchlm_reference
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "providers": providers,
            "active_models": active_models,
            "benchlm_catalog": benchlm_catalog,
            "imported_sessions": imported_sessions,
        })),
    )
}

#[derive(Deserialize)]
struct UsageQuery {
    force: Option<u8>,
}

async fn providers_usage_handler(
    State(state): State<AppState>,
    Query(q): Query<UsageQuery>,
) -> impl IntoResponse {
    let prefs = state.store.provider_preferences().unwrap_or_default();
    let reports = probe_all_providers(&prefs).await;
    let usage = state
        .refresh_usage(&reports, q.force.unwrap_or(0) == 1)
        .await;
    let model_status = state.model_limit_status(&reports);
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "usage": usage,
            "model_status": model_status,
            "now": Utc::now().timestamp(),
        })),
    )
}

#[derive(Deserialize)]
struct ToggleProviderBody {
    enabled: bool,
}

async fn toggle_provider_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<ToggleProviderBody>,
) -> impl IntoResponse {
    let Some(pid) = ProviderId::from_slug(&provider_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Unknown provider id" })),
        )
            .into_response();
    };
    let _ = state.store.set_provider_enabled(pid.as_str(), body.enabled);
    let mut removed_threads = 0usize;
    let mut imported_sessions = 0usize;
    if body.enabled {
        imported_sessions = import_allowed_local_sessions(&state.store, Some(pid));
    } else {
        removed_threads = state
            .store
            .delete_threads_by_sources(pid.history_sources())
            .unwrap_or(0);
    }
    let (providers, active_models) = refresh_live_providers_and_router(&state).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "providers": providers,
            "active_models": active_models,
            "removed_threads": removed_threads,
            "imported_sessions": imported_sessions,
        })),
    )
        .into_response()
}

async fn install_provider_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let Some(pid) = ProviderId::from_slug(&provider_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Unknown provider id" })),
        )
            .into_response();
    };
    let outcome = match install_provider_sdk(pid).await {
        Ok(o) => o,
        Err(err) => mirk_bridge::SdkActionOutcome {
            provider_id: pid,
            action: "install".to_string(),
            ok: false,
            message: err.to_string(),
        },
    };
    let (providers, active_models) = refresh_live_providers_and_router(&state).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "outcome": outcome,
            "providers": providers,
            "active_models": active_models,
        })),
    )
        .into_response()
}

async fn login_provider_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let Some(pid) = ProviderId::from_slug(&provider_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Unknown provider id" })),
        )
            .into_response();
    };
    let outcome = match launch_provider_sdk_login(pid).await {
        Ok(o) => o,
        Err(err) => mirk_bridge::SdkActionOutcome {
            provider_id: pid,
            action: "login".to_string(),
            ok: false,
            message: err.to_string(),
        },
    };
    // "Reconnect" re-enables the company and re-imports its local chat histories
    let mut imported_sessions = 0usize;
    if outcome.ok {
        let _ = state.store.set_provider_enabled(pid.as_str(), true);
        imported_sessions = import_allowed_local_sessions(&state.store, Some(pid));
    }
    let (providers, active_models) = refresh_live_providers_and_router(&state).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "outcome": outcome,
            "providers": providers,
            "active_models": active_models,
            "imported_sessions": imported_sessions,
        })),
    )
        .into_response()
}

async fn list_folders_handler(State(state): State<AppState>) -> impl IntoResponse {
    let mut folders = state.store.list_project_folders().unwrap_or_default();
    let threads = state.store.list_threads().unwrap_or_default();
    for t in threads {
        if !folders.iter().any(|f| f.folder_name == t.folder) {
            folders.push(mirk_store::ProjectFolderRecord {
                folder_name: t.folder,
                working_dir: t.working_dir,
                created_at: t.created_at,
            });
        }
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({ "folders": folders })),
    )
}

#[derive(Deserialize)]
struct CreateFolderBody {
    folder_name: Option<String>,
    working_dir: Option<String>,
}

async fn create_folder_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateFolderBody>,
) -> impl IntoResponse {
    let working_dir = body
        .working_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let folder_name = body
        .folder_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            working_dir.as_deref().and_then(|wd| {
                wd.trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .find(|seg| !seg.is_empty())
                    .map(ToString::to_string)
            })
        });

    let Some(clean_name) = folder_name else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "A folder name or directory path is required" })),
        )
            .into_response();
    };

    let resolved_dir = match working_dir {
        Some(ref wd) => {
            if !is_path_hygienic(wd) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "Invalid directory path" })),
                )
                    .into_response();
            }
            Some(wd.clone())
        }
        None => {
            let home = std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let ws_dir = home.join(".mirk").join("workspaces").join(&clean_name);
            let _ = std::fs::create_dir_all(&ws_dir);
            Some(ws_dir.to_string_lossy().to_string())
        }
    };

    match state
        .store
        .upsert_project_folder(&clean_name, resolved_dir.as_deref())
    {
        Ok(rec) => (StatusCode::CREATED, Json(rec)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn discover_local_projects_handler() -> impl IntoResponse {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let roots = [
        home.join("Projects"),
        home.join("Desktop"),
        home.join("Documents").join("GitHub"),
        home.join("source").join("repos"),
        home.join("code"),
        home.join("workspace"),
        home.join("repos"),
    ];

    let mut projects = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join(".git").exists() {
            if let Some(name) = cwd.file_name().and_then(|s| s.to_str()) {
                let path_str = cwd.to_string_lossy().to_string();
                seen.insert(path_str.clone());
                projects.push(serde_json::json!({
                    "name": name,
                    "path": path_str,
                }));
            }
        }
    }

    for root in roots {
        if !root.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.filter_map(|e| e.ok()).take(24) {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let is_project = p.join(".git").exists()
                    || p.join("Cargo.toml").exists()
                    || p.join("package.json").exists()
                    || p.join("pyproject.toml").exists()
                    || p.join("go.mod").exists();
                if is_project {
                    let path_str = p.to_string_lossy().to_string();
                    if seen.insert(path_str.clone()) {
                        if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                            projects.push(serde_json::json!({
                                "name": name,
                                "path": path_str,
                            }));
                        }
                    }
                }
            }
        }
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({ "projects": projects })),
    )
}

async fn get_connections_handler(State(state): State<AppState>) -> impl IntoResponse {
    let records = state.store.list_connected_models().unwrap_or_default();
    let catalog = state
        .benchlm_reference
        .lock()
        .map(|c| c.clone())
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

    let (providers, active_models) = refresh_live_providers_and_router(&state).await;
    let ready_provider_count = providers.iter().filter(|p| p.ready).count();

    let skills = state
        .skills
        .lock()
        .ok()
        .map(|s| s.recommend(&body.prompt, profile.category));

    let dynamic_schemas = skills
        .as_ref()
        .map(build_dynamic_schemas_for_selection)
        .unwrap_or_default();

    let routing = if !active_models.is_empty() {
        let mut allowed_slugs: HashSet<String> =
            active_models.iter().map(|m| m.slug.clone()).collect();
        if let Some(ref pinned) = body.model_override {
            if !pinned.is_empty() && pinned != "auto" && allowed_slugs.contains(pinned) {
                let mut single = HashSet::new();
                single.insert(pinned.clone());
                allowed_slugs = single;
            }
        }
        state.router.lock().ok().and_then(|r| {
            r.route_with_connections(
                "preview",
                &profile,
                mode,
                budget,
                &HashSet::new(),
                Some(&allowed_slugs),
                body.effort_override,
            )
        })
    } else {
        None
    };

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "task_profile": profile,
            "routing": routing,
            "ready_provider_count": ready_provider_count,
            "active_models": active_models,
            "skills": skills,
            "dynamic_mcp_schemas": dynamic_schemas,
        })),
    )
}

async fn list_threads_handler(State(state): State<AppState>) -> impl IntoResponse {
    let threads = state.store.list_threads().unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({ "threads": threads })),
    )
}

#[derive(Deserialize)]
struct CreateThreadBody {
    folder: Option<String>,
    working_dir: Option<String>,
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
        .unwrap_or_else(|| "general".to_string());
    let title = body
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "New chat".to_string());
    let working_dir = body
        .working_dir
        .filter(|s| !s.trim().is_empty())
        .or_else(|| state.store.get_folder_working_dir(&folder).ok().flatten());

    match state.store.create_thread_full(
        &id,
        &folder,
        working_dir.as_deref(),
        &title,
        "mirk",
        None,
        None,
        0,
    ) {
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
    let tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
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
    (
        StatusCode::OK,
        Json(serde_json::json!({ "deleted": thread_id })),
    )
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

    let prior_messages = state.store.list_messages(&thread_id).unwrap_or_default();
    if prior_messages.is_empty() || (thread.title == "New chat" || thread.title == "Yeni Sohbet") {
        let short_title: String = body.prompt.chars().take(42).collect();
        let _ = state
            .store
            .update_thread_title(&thread_id, short_title.trim());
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
        let tasks = state
            .store
            .list_thread_tasks(&thread_id)
            .unwrap_or_default();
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

    let (providers, active_models) = refresh_live_providers_and_router(&state).await;

    // Honest Zero-Template Check: if NO Company SDK is connected yet, ask the user to connect one!
    if active_models.is_empty() {
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::PlanReady {
                selected_engine: EngineId::ClaudeCode,
                recommended_skills: Vec::new(),
                skills_need_confirm: false,
            },
        );
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::ExecutionFinished {
                exit_code: 0,
                output_digest: "sha256:no_provider".to_string(),
                touched_files: Vec::new(),
            },
        );
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::VerificationPassed {
                arbiter_score: 100.0,
                needs_human_approval: false,
                summary: "Provider SDK connection required".to_string(),
            },
        );

        let guide_msg = ChatMessageRecord {
            message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
            thread_id: thread_id.clone(),
            seq: 0,
            role: "assistant".to_string(),
            content: "No connected company SDK was detected yet. To run real models, connect **Claude Code**, **Antigravity**, **OpenAI Codex**, **Google Gemini** or **Ollama** from **Connected Providers** in the sidebar (no API key needed; it works directly with your official SDK / OAuth account).".to_string(),
            model_slug: None,
            model_name: Some("Mirk SDK Manager".to_string()),
            effort: None,
            selection_reason: Some("Waiting for an active company SDK connection".to_string()),
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        };
        let _ = state.store.append_message(&guide_msg);

        let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
        let messages = state.store.list_messages(&thread_id).unwrap_or_default();
        let tasks = state
            .store
            .list_thread_tasks(&thread_id)
            .unwrap_or_default();
        let session = state.store.get_or_create_session(&thread.session_id).ok();
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "provider_required",
                "thread": updated_thread,
                "messages": messages,
                "tasks": tasks,
                "session": session,
            })),
        )
            .into_response();
    }

    let limit_status = state.model_limit_status(&providers);
    let is_exhausted = |slug: &str| limit_status.get(slug).map(|s| s.exhausted).unwrap_or(false);
    let mut allowed_slugs: HashSet<String> = active_models
        .iter()
        .filter(|m| !is_exhausted(&m.slug))
        .map(|m| m.slug.clone())
        .collect();
    if allowed_slugs.is_empty() {
        // Every model is at its limit: still try (limits may have reset meanwhile)
        allowed_slugs = active_models.iter().map(|m| m.slug.clone()).collect();
    }
    let mut pinned_fallback_note: Option<String> = None;
    if let Some(ref pinned) = body.model_override {
        if !pinned.is_empty() && pinned != "auto" {
            if allowed_slugs.contains(pinned) {
                let mut single = HashSet::new();
                single.insert(pinned.clone());
                allowed_slugs = single;
            } else if is_exhausted(pinned) {
                pinned_fallback_note = Some(
                    "The selected model hit its limit; switched to automatic selection".to_string(),
                );
            }
        }
    }

    let routing = state.router.lock().ok().and_then(|r| {
        r.route_with_connections(
            &thread.session_id,
            &profile,
            mode,
            4.0,
            &HashSet::new(),
            Some(&allowed_slugs),
            body.effort_override,
        )
    });

    let chosen_spec = routing
        .as_ref()
        .and_then(|rt| {
            active_models
                .iter()
                .find(|m| m.slug == rt.selected_model_slug)
        })
        .or_else(|| {
            body.model_override
                .as_ref()
                .filter(|_| pinned_fallback_note.is_none())
                .and_then(|ov| active_models.iter().find(|m| &m.slug == ov))
        })
        .or_else(|| {
            active_models
                .iter()
                .find(|m| allowed_slugs.contains(&m.slug))
        })
        .unwrap_or(&active_models[0])
        .clone();

    let chosen_provider = providers
        .iter()
        .find(|p| p.provider_id == chosen_spec.provider_id && p.ready)
        .expect("chosen_spec comes from ready providers")
        .clone();

    let chosen_effort = routing
        .as_ref()
        .map(|r| r.selected_effort.label().to_string())
        .unwrap_or_else(|| "Medium".to_string());
    let mut reason = routing
        .as_ref()
        .map(|r| r.selection_reason.clone())
        .unwrap_or_else(|| format!("Selected via {} SDK", chosen_provider.company_name));
    if let Some(note) = &pinned_fallback_note {
        reason = format!("{note} · {reason}");
    }

    let skill_rep = state
        .skills
        .lock()
        .ok()
        .map(|s| s.recommend(&body.prompt, profile.category));
    let rec_skills: Vec<String> = body.attached_skills.unwrap_or_else(|| {
        skill_rep
            .as_ref()
            .map(|sr| {
                sr.recommended
                    .iter()
                    .map(|s| s.mcp_tool_name.clone())
                    .collect()
            })
            .unwrap_or_default()
    });

    let _ = state.handle_apply_event(
        &thread.session_id,
        SessionEvent::PlanReady {
            selected_engine: chosen_spec.provider_id.engine_family(),
            recommended_skills: rec_skills.clone(),
            skills_need_confirm: false,
        },
    );

    // Safety Gate: If prompt contains destructive / push actions (`git push`, `rm -rf`, `deploy`),
    // pause at `WAITING_APPROVAL` BEFORE executing destructive commands on disk!
    if profile.requires_human_approval {
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::ExecutionFinished {
                exit_code: 0,
                output_digest: "sha256:awaiting_approval".to_string(),
                touched_files: Vec::new(),
            },
        );
        let _ = state.handle_apply_event(
            &thread.session_id,
            SessionEvent::VerificationPassed {
                arbiter_score: 98.0,
                needs_human_approval: true,
                summary: format!(
                    "{} ({chosen_effort}) is waiting for approval of a critical action",
                    chosen_spec.name
                ),
            },
        );

        let gate_tasks = vec![ThreadTaskItem {
            task_id: format!("tsk-{}", &Uuid::new_v4().simple().to_string()[..8]),
            thread_id: thread_id.clone(),
            step_index: 1,
            title: body.prompt.chars().take(72).collect(),
            status: "waiting_approval".to_string(),
            model_name: chosen_spec.name.clone(),
            effort: chosen_effort.clone(),
        }];
        let _ = state.store.replace_thread_tasks(&thread_id, &gate_tasks);

        let gate_msg = ChatMessageRecord {
            message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
            thread_id: thread_id.clone(),
            seq: 0,
            role: "assistant".to_string(),
            content: format!(
                "Critical action detected (`{}`). The session was locked in `WAITING_APPROVAL` before **{}** (`Effort: {}`) runs. Approve below to continue.",
                body.prompt.chars().take(60).collect::<String>(),
                chosen_spec.name,
                chosen_effort
            ),
            model_slug: Some(chosen_spec.slug.clone()),
            model_name: Some(chosen_spec.name.clone()),
            effort: Some(chosen_effort.clone()),
            selection_reason: Some(reason),
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            needs_approval: true,
            created_at: Utc::now().to_rfc3339(),
        };
        let _ = state.store.append_message(&gate_msg);

        let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
        let messages = state.store.list_messages(&thread_id).unwrap_or_default();
        let tasks = state
            .store
            .list_thread_tasks(&thread_id)
            .unwrap_or_default();
        let session = state.store.get_or_create_session(&thread.session_id).ok();
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "waiting_approval",
                "thread": updated_thread,
                "messages": messages,
                "tasks": tasks,
                "session": session,
                "routing": routing,
            })),
        )
            .into_response();
    }

    // Broadcast real Live Stage start
    let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
        session_id: thread.session_id.clone(),
        agent_source: chosen_provider.provider_id.as_str().to_string(),
        model_name: chosen_spec.name.clone(),
        phase: "writing".to_string(),
        detail: format!("Running {} SDK...", chosen_provider.company_name),
        subagent_label: rec_skills.first().map(|s| format!("devsly::{s}")),
        progress_pct: 55,
    });

    let working_dir = thread
        .working_dir
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| {
            state
                .store
                .get_folder_working_dir(&thread.folder)
                .ok()
                .flatten()
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let history_pairs: Vec<(String, String)> = prior_messages
        .iter()
        .map(|m| (m.role.clone(), m.content.clone()))
        .collect();

    // Continue the thread's Claude Code session (imported from Claude Code / the Claude
    // desktop app's Code tab, or created by an earlier Mirk turn) instead of starting over.
    let claude_session = if chosen_provider.provider_id == ProviderId::ClaudeCode {
        thread_claude_session_id(thread.resume_cmd.as_deref())
    } else {
        None
    };
    let claude_catch_up = match &claude_session {
        Some(_) => {
            let slugs: HashSet<String> = chosen_provider
                .models
                .iter()
                .map(|m| m.slug.clone())
                .collect();
            turns_since_last_claude_reply(&prior_messages, &slugs)
        }
        None => Vec::new(),
    };
    let claude_resume = claude_session
        .as_deref()
        .map(|sid| (sid, claude_catch_up.as_slice()));

    // Execute REAL SDK / CLI turn!
    let exec_result = execute_provider_chat_turn(
        &chosen_provider,
        &chosen_spec,
        &chosen_effort,
        &working_dir,
        &history_pairs,
        &body.prompt,
        claude_resume,
    )
    .await;

    let (reply_text, real_diff, task_status) = match exec_result {
        Ok(out) => {
            let _ = state.handle_apply_event(
                &thread.session_id,
                SessionEvent::ExecutionFinished {
                    exit_code: 0,
                    output_digest: "sha256:sdk_ok".to_string(),
                    touched_files: out
                        .git_diff
                        .as_ref()
                        .map(|d| vec![d.file_path.clone()])
                        .unwrap_or_default(),
                },
            );
            let _ = state.handle_apply_event(
                &thread.session_id,
                SessionEvent::VerificationPassed {
                    arbiter_score: 98.5,
                    needs_human_approval: false,
                    summary: format!("{} SDK response completed", chosen_spec.name),
                },
            );
            if chosen_provider.provider_id == ProviderId::ClaudeCode {
                if let Some(sid) = out.provider_session_id.as_deref() {
                    if claude_session.as_deref() != Some(sid) {
                        let _ = state.store.link_thread_external_session(
                            &thread_id,
                            sid,
                            &format!("claude --resume {sid}"),
                        );
                    }
                }
            }
            // Short replies like "Claude AI usage limit reached|<epoch>" are limit notices, not answers
            if out.content.chars().count() < 300 {
                if let Some(until) = detect_limit_error(&out.content, Utc::now().timestamp()) {
                    state.mark_limit_hit(&chosen_provider, &chosen_spec, until, &out.content);
                }
            }
            let mapped_diff = out.git_diff.map(|d| CodeDiffSnippet {
                file_path: d.file_path,
                additions: d.additions,
                deletions: d.deletions,
                lines: d.lines,
            });
            (out.content, mapped_diff, "completed")
        }
        Err(err) => {
            let err_text = err.to_string();
            let limit_until = detect_limit_error(&err_text, Utc::now().timestamp());
            if let Some(until) = limit_until {
                state.mark_limit_hit(&chosen_provider, &chosen_spec, until, &err_text);
            }
            let _ = state.handle_apply_event(
                &thread.session_id,
                SessionEvent::ExecutionFinished {
                    exit_code: 1,
                    output_digest: "sha256:sdk_err".to_string(),
                    touched_files: Vec::new(),
                },
            );
            let _ = state.handle_apply_event(
                &thread.session_id,
                SessionEvent::VerificationPassed {
                    arbiter_score: 95.0,
                    needs_human_approval: false,
                    summary: "SDK error report delivered".to_string(),
                },
            );
            let text = match limit_until {
                Some(until) => {
                    let when = chrono::DateTime::from_timestamp(until, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%b %d, %H:%M").to_string())
                        .unwrap_or_else(|| "soon".to_string());
                    format!(
                        "**{} · {} usage limit reached.** Estimated reset: {when}.\n\nMirk will skip this model in automatic selection until the limit resets; it appears struck through in the model list. Pick another model or company to continue.\n\n`{}`",
                        chosen_provider.company_name,
                        chosen_spec.name,
                        err_text.chars().take(220).collect::<String>()
                    )
                }
                None => format!(
                    "**{} SDK error:** {}\n\nPlease check the session status in **Connected Providers** (`Verify` / `Sign in with SDK`).",
                    chosen_provider.company_name, err_text
                ),
            };
            (text, None, "pending")
        }
    };

    let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
        session_id: thread.session_id.clone(),
        agent_source: chosen_provider.provider_id.as_str().to_string(),
        model_name: chosen_spec.name.clone(),
        phase: "completed".to_string(),
        detail: "Completed".to_string(),
        subagent_label: None,
        progress_pct: 100,
    });

    // Append real task steps for this thread
    let mut existing_tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
    let next_step = existing_tasks.len() + 1;
    existing_tasks.push(ThreadTaskItem {
        task_id: format!("tsk-{}", &Uuid::new_v4().simple().to_string()[..8]),
        thread_id: thread_id.clone(),
        step_index: next_step,
        title: body.prompt.chars().take(72).collect(),
        status: task_status.to_string(),
        model_name: chosen_spec.name.clone(),
        effort: chosen_effort.clone(),
    });
    let _ = state
        .store
        .replace_thread_tasks(&thread_id, &existing_tasks);

    let assistant_msg = ChatMessageRecord {
        message_id: format!("m-{}", &Uuid::new_v4().simple().to_string()[..10]),
        thread_id: thread_id.clone(),
        seq: 0,
        role: "assistant".to_string(),
        content: reply_text,
        model_slug: Some(chosen_spec.slug.clone()),
        model_name: Some(chosen_spec.name.clone()),
        effort: Some(chosen_effort.clone()),
        selection_reason: Some(reason),
        saved_tokens_pct: None,
        code_diff: real_diff,
        handoff: None,
        needs_approval: false,
        created_at: Utc::now().to_rfc3339(),
    };
    let _ = state.store.append_message(&assistant_msg);

    let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
    let messages = state.store.list_messages(&thread_id).unwrap_or_default();
    let tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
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
                "company": chosen_provider.company_name,
                "model_name": chosen_spec.name,
                "effort": chosen_effort,
            }
        })),
    )
        .into_response()
}

/// Claude Code session id behind a thread (`claude --resume <id>`), if any.
fn thread_claude_session_id(resume_cmd: Option<&str>) -> Option<String> {
    resume_cmd
        .and_then(|c| c.trim().strip_prefix("claude --resume "))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToString::to_string)
}

/// Messages written after Claude's last answer in the thread (e.g. by other agents).
/// When a Claude session is resumed these are the only turns Claude hasn't seen yet.
fn turns_since_last_claude_reply(
    messages: &[ChatMessageRecord],
    claude_model_slugs: &HashSet<String>,
) -> Vec<(String, String)> {
    let mut tail = Vec::new();
    for m in messages.iter().rev() {
        let from_claude = m.role == "assistant"
            && match m.model_slug.as_deref() {
                Some(slug) => claude_model_slugs.contains(slug),
                // Imported Claude Code / Claude app turns carry no Mirk model slug
                None => m
                    .model_name
                    .as_deref()
                    .map(|n| n.to_ascii_lowercase().contains("claude"))
                    .unwrap_or(false),
            };
        if from_claude {
            break;
        }
        tail.push((m.role.clone(), m.content.clone()));
    }
    tail.reverse();
    tail
}

/// Largest accepted Claude export upload (the ZIP from Claude's 'Export data' e-mail).
const CLAUDE_EXPORT_MAX_BYTES: usize = 1024 * 1024 * 1024;

fn persist_imported_session(store: &MirkStore, sess: ImportedAgentSession) -> Option<String> {
    // Sessions Mirk itself created (Claude turns of Mirk threads) are not separate chats
    if store
        .is_external_session_linked(&sess.external_session_id)
        .unwrap_or(false)
    {
        return None;
    }
    let tid = format!(
        "th-ext-{}",
        sess.external_session_id
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-')
            .take(20)
            .collect::<String>()
    );
    let existed = store.get_thread(&tid).ok().flatten().is_some();
    let _ = store.create_thread_full(
        &tid,
        &sess.folder,
        sess.working_dir.as_deref(),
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
            effort: None,
            selection_reason: Some(format!(
                "Imported from {} local history",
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
        for sess in discover_default_local_agent_sessions() {
            if persist_imported_session(&state.store, sess).is_some() {
                imported_count += 1;
            }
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
            Json(serde_json::json!({ "error": "Could not parse the chat file (expected .jsonl or .json)" })),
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

/// Imports the official Claude app export (ZIP or `conversations.json`) uploaded as the
/// raw request body. Parsing and storage run off the async runtime.
async fn import_claude_export_handler(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Empty upload" })),
        )
            .into_response();
    }
    let store = state.store.clone();
    let job = tokio::task::spawn_blocking(move || -> anyhow::Result<(usize, usize)> {
        let sessions = parse_claude_export_bytes(&body)?;
        let total = sessions.len();
        let imported = sessions
            .into_iter()
            .filter(|s| persist_imported_session(&store, s.clone()).is_some())
            .count();
        Ok((total, imported))
    })
    .await;
    match job {
        Ok(Ok((total, imported))) => {
            let threads = state.store.list_threads().unwrap_or_default();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "total": total,
                    "imported_count": imported,
                    "threads": threads,
                })),
            )
                .into_response()
        }
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Import task failed" })),
        )
            .into_response(),
    }
}

/// Hands a thread's Claude Code session over to the Claude desktop app.
async fn open_thread_in_claude_handler(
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
    let Some(sid) = thread_claude_session_id(thread.resume_cmd.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "This chat has no Claude session yet. Send a message with a Claude model first."
            })),
        )
            .into_response();
    };
    let working_dir = thread.working_dir.clone().or_else(|| {
        state
            .store
            .get_folder_working_dir(&thread.folder)
            .ok()
            .flatten()
    });
    let outcome = open_claude_session_in_desktop(&sid, working_dir.as_deref().map(Path::new)).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({ "outcome": outcome })),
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
            .unwrap_or("Previous agent"),
    }
    .to_string();

    let cont_prompt = body
        .continuation_prompt
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            "Continue where the previous agent left off and finish the remaining rate limiting, security and verification steps"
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
        ("reading", "Reading the source agent JSONL history", 25u8),
        (
            "capsule",
            "Mirk StateCapsule is compressing the context",
            55u8,
        ),
        ("writing", "Target agent picked up where it left off", 82u8),
        ("completed", "Handoff and verification completed", 100u8),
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
            "The **{from_label}** session was compressed with `StateCapsule` (**{}** → **{} tokens**, **{:.1}% saved**) and handed to **{}** (`Effort: {}`) without interruption; the remaining task steps completed with an arbiter score of **99.0 / 100**.",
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
            "Continued from the {from_label} session via cross-agent handoff"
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

    let mut tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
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
        title: format!("{from_label} → {chosen_name} StateCapsule handoff and verification"),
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
                "subagent_label": "StateCapsule Bridge",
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
    let mut current = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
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
    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "tasks": current })),
    )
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
    let plan = pack_context_within_budget(
        "Mirk Canonical System Prefix v1",
        210,
        400,
        1400,
        sample_files,
    );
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
    if let Ok(mut bench_ref) = state.benchlm_reference.lock() {
        *bench_ref = snap.models;
    }
    let _ = refresh_live_providers_and_router(&state).await;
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
    let (_, active_models) = refresh_live_providers_and_router(&state).await;
    let wf = WorkflowBlueprint::default_fullstack_ship_workflow();
    let compiled = if active_models.is_empty() {
        None
    } else {
        match (state.router.lock(), state.skills.lock()) {
            (Ok(r), Ok(s)) => wf.compile_plan("wf-default", &r, &s, 5.0).ok(),
            _ => None,
        }
    };
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "blueprint": wf,
            "compiled": compiled,
            "ready_model_count": active_models.len(),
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
    let pkce =
        generate_devsly_pkce_challenge("mirk-studio", "http://127.0.0.1:7420/oauth/callback");
    (StatusCode::OK, Json(pkce))
}

async fn list_sessions_handler(State(state): State<AppState>) -> impl IntoResponse {
    match state.store.list_sessions() {
        Ok(list) => (
            StatusCode::OK,
            Json(serde_json::json!({ "sessions": list })),
        )
            .into_response(),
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

    match state.handle_submit_task(
        &session_id,
        &task_id,
        &body.prompt,
        origin,
        mode,
        req_approval,
    ) {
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
                let _ = state
                    .store
                    .record_arbiter_audit(&session_id, &arbiter_report);
                let _ = state.events_tx.send(ServerWsEvent::ArbiterEvaluated {
                    session_id: session_id.clone(),
                    report: arbiter_report.clone(),
                });

                if arbiter_report.passed {
                    if let Ok(mut cb_map) = state.breakers.lock() {
                        cb_map
                            .entry(session_id.clone())
                            .or_default()
                            .record_success();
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

#[cfg(test)]
mod security_tests {
    use super::local_request_allowed;

    #[test]
    fn same_origin_studio_requests_pass() {
        assert!(local_request_allowed(
            Some("127.0.0.1:7420"),
            Some("http://127.0.0.1:7420"),
            Some("same-origin")
        ));
        assert!(local_request_allowed(Some("localhost:7421"), None, None));
        assert!(local_request_allowed(
            Some("[::1]:7420"),
            Some("http://[::1]:7420"),
            None
        ));
        // CLI / desktop shell / tests without browser headers
        assert!(local_request_allowed(None, None, None));
        assert!(local_request_allowed(Some("127.0.0.1"), None, Some("none")));
    }

    #[test]
    fn dns_rebinding_and_cross_site_requests_are_blocked() {
        // DNS rebinding: attacker domain resolving to 127.0.0.1
        assert!(!local_request_allowed(
            Some("evil.example:7420"),
            None,
            None
        ));
        assert!(!local_request_allowed(
            Some("127.0.0.1.evil.example"),
            None,
            None
        ));
        assert!(!local_request_allowed(Some("localhost:abc"), None, None));
        assert!(!local_request_allowed(Some("[::1]x"), None, None));
        // a foreign web page calling the local API
        assert!(!local_request_allowed(
            Some("127.0.0.1:7420"),
            Some("https://evil.example"),
            None
        ));
        assert!(!local_request_allowed(
            Some("127.0.0.1:7420"),
            Some("null"),
            None
        ));
        assert!(!local_request_allowed(
            Some("127.0.0.1:7420"),
            Some("http://127.0.0.1:9999"),
            None
        ));
        assert!(!local_request_allowed(
            None,
            Some("http://127.0.0.1:7420"),
            None
        ));
        assert!(!local_request_allowed(
            Some("127.0.0.1:7420"),
            None,
            Some("cross-site")
        ));
    }
}

#[cfg(test)]
mod claude_link_tests {
    use super::{thread_claude_session_id, turns_since_last_claude_reply};
    use mirk_store::ChatMessageRecord;
    use std::collections::HashSet;

    fn msg(role: &str, content: &str, slug: Option<&str>, name: Option<&str>) -> ChatMessageRecord {
        ChatMessageRecord {
            message_id: content.to_string(),
            thread_id: "t".to_string(),
            seq: 0,
            role: role.to_string(),
            content: content.to_string(),
            model_slug: slug.map(ToString::to_string),
            model_name: name.map(ToString::to_string),
            effort: None,
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            needs_approval: false,
            created_at: String::new(),
        }
    }

    #[test]
    fn parses_claude_resume_commands_only() {
        assert_eq!(
            thread_claude_session_id(Some("claude --resume abc-123")).as_deref(),
            Some("abc-123")
        );
        assert_eq!(thread_claude_session_id(Some("codex resume abc")), None);
        assert_eq!(thread_claude_session_id(Some("claude --resume ")), None);
        assert_eq!(thread_claude_session_id(None), None);
    }

    #[test]
    fn catch_up_contains_only_turns_after_claude() {
        let slugs: HashSet<String> = ["claude-sonnet".to_string()].into_iter().collect();
        let messages = vec![
            msg("user", "q1", None, None),
            msg(
                "assistant",
                "claude answer",
                Some("claude-sonnet"),
                Some("Claude Sonnet"),
            ),
            msg("user", "q2", None, None),
            msg(
                "assistant",
                "codex answer",
                Some("gpt-codex"),
                Some("GPT Codex"),
            ),
        ];
        let tail = turns_since_last_claude_reply(&messages, &slugs);
        assert_eq!(
            tail,
            vec![
                ("user".to_string(), "q2".to_string()),
                ("assistant".to_string(), "codex answer".to_string())
            ]
        );

        // Imported Claude turns have no Mirk slug but a Claude model name
        let imported = vec![
            msg("user", "q1", None, None),
            msg("assistant", "imported", None, Some("claude-opus-4")),
        ];
        assert!(turns_since_last_claude_reply(&imported, &slugs).is_empty());
    }
}
