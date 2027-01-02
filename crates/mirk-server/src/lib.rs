mod agent_sessions;
mod agent_turns;
mod answer_check;
pub mod auth;
mod background_work;
mod changes;
mod cloud;
mod computers;
mod corrections;
mod discovery;
mod drafts;
mod folders;
mod history_import;
mod known_providers;
mod live_chat;
mod live_text;
mod local_folders;
pub mod measure;
mod message_search;
mod ongoing_task;
pub mod paths;
mod pictures;
mod pins;
mod planning;
mod preview;
mod project_copies;
mod project_files;
mod provider_jobs;
mod remote_sessions;
mod repeats;
#[cfg(test)]
mod replay;
mod restore;
mod session_sync;
mod sign_ins;
mod staying;
mod step_log;
pub mod terminal;
mod token_use;
mod tool_setup;
mod turn_checks;
mod visitor;
pub mod web;

use crate::agent_turns::{Call, Place, Purpose, Resume, TurnScope};
use crate::answer_check::{Answer, AnswerCheck, Findings, Worker};
use crate::history_import::{HistoryImport, ImportScope, ImportSink, ImportTally};
use crate::session_sync::Reading;
use anyhow::Result;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Extension, Path as AxumPath, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, patch, post, put},
    Json, Router,
};
use chrono::Utc;
use futures_util::{FutureExt, SinkExt, StreamExt};
use mirk_adapters::{build_dynamic_schemas_for_selection, BenchLmSyncClient, BENCHLM_ATTRIBUTION};
use mirk_bridge::agents::AgentKind;
use mirk_bridge::session_importer::read_transcript_directory;
use mirk_bridge::{
    ask_for_limits, compute_model_limit_status, detect_limit_error, fetch_provider_usage,
    is_morse_empty, limit_reset_told, refused_slugs, LimitQuestion, ModelLimitStatus,
    ProviderUsage, Refusal, REFUSAL_HOLDS,
};
use mirk_bridge::{
    clear_provider_api_key, compile_handoff_capsule, delete_morse_session_jsonl,
    execute_arbiter_review_turn_with_creds, masked_key_prefix, normalize_morse_base_url,
    normalize_timestamp, open_claude_session_in_desktop, parse_claude_export_bytes,
    parse_raw_transcript_payload_all, persist_morse_session_jsonl, redact_sensitive_text,
    save_provider_api_key, validate_api_key_input, verify_morse_api_key, ExternalAgentSource,
    ImportedAgentSession, MorsePersistedTurn, ProviderId, ProviderModelSpec, ProviderProbeReport,
    RealGitDiff, ScanReport,
};
use mirk_core::state_machine::{ChatTurn, ExecutionApproval};
use mirk_core::steps::AnswerWork;
use mirk_core::{
    arbiter::{
        measure_routing_choice, RoutingChoiceCheck, MIN_ARBITER_SCORE, TURN_HYGIENE_FINDING,
    },
    circuit_breaker::{BreakerDecision, CircuitBreaker},
    classify_task, compile_relay_baton, embedded_benchlm_catalog, extract_completed_step_relay,
    pack_context_within_budget, plan_task,
    protocol::{AgentWsMessage, ClientWsRequest, ServerToAgentCommand, ServerWsEvent},
    should_invoke_arbiter, synthesize_multi_agent_reply, ArbiterMode, BenchLmModelProfile,
    ClientOrigin, CompletedStepRelay, ContextFileInput, DispatchOutcome, EffortLevel, EngineId,
    MirkArbiter, Note, RoutingMode, SessionEvent, SessionState, SkillEngine, SmartRouter,
    TurnExecutionMetrics, WorkflowBlueprint,
};
use mirk_store::NEEDS_CHANGES;
use mirk_store::{
    AnswerCourse, ArbiterVerdictData, ChatMessageRecord, CodeDiffSnippet, HandoffCardData,
    ImportOutcome, ImportedMessageInput, ImportedThreadInput, LastMessages, MirkStore,
    PipelineStepSummary, RemoteMark, ThreadCursor, ThreadFilter, ThreadTaskItem,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{broadcast, mpsc, watch, Semaphore},
};

pub use auth::{
    default_agent_id_path, default_benchlm_cache_path, default_token_path, default_user_db_path,
    load_or_create_agent_id, load_or_create_token, mirk_home_dir, read_client_token,
};
pub use discovery::{discovery_summary, router_runnable, ProviderRefresh};
pub use measure::{evaluate_measured, self_check_inputs, MeasuredInputs, MeasuredReport};
use tracing::{debug, info, warn};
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
    /// Unique per WebSocket connection (an agent id can be re-registered only after its
    /// previous connection is gone).
    conn_id: String,
    info: ConnectedAgentInfo,
    tx: mpsc::Sender<ServerToAgentCommand>,
}

/// A job handed to a bridge agent. Only that very connection may report on it.
struct PendingJob {
    session_id: String,
    conn_id: String,
    agent_id: String,
    engine: EngineId,
    working_dir: String,
}

/// Server-minted, single-use approval token bound to one `WAITING_APPROVAL` episode.
struct ApprovalNonce {
    nonce: String,
    transition_seq: u64,
    issued: Instant,
}

const APPROVAL_NONCE_TTL: Duration = Duration::from_secs(15 * 60);
/// Longest accepted prompt / command text.
const MAX_PROMPT_CHARS: usize = 200_000;
const MAX_VERIFY_CMD_CHARS: usize = 8_192;
const MAX_TOUCHED_FILES: usize = 1_000;
const MAX_CLIENT_WS_CONNECTIONS: usize = 64;
const MAX_AGENT_WS_CONNECTIONS: usize = 16;
/// Largest WebSocket message accepted from clients and agents.
const WS_MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const WS_OUTBOUND_QUEUE: usize = 256;
const MAX_IN_FLIGHT_REQUESTS: usize = 256;

/// Session / task / job ids end up in the DB, logs and URLs.
pub fn valid_ident(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Unguessable id with the full 122 random bits of a UUID.
fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

/// Free text coming from clients (approver names, reasons): no control characters, bounded.
fn sanitize_label(s: &str, max_chars: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Why an externally supplied session event was not applied.
#[derive(Debug)]
pub enum ExternalEventError {
    /// The event kind may only be produced by the daemon itself.
    Forbidden(String),
    /// `ApproveAction` without a valid single-use nonce.
    ApprovalNonce(String),
    /// The state machine refused the transition.
    State(anyhow::Error),
}

impl std::fmt::Display for ExternalEventError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Forbidden(m) | Self::ApprovalNonce(m) => f.write_str(m),
            Self::State(e) => write!(f, "{e}"),
        }
    }
}

const USAGE_TTL: Duration = Duration::from_secs(300);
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
    jobs: Arc<Mutex<HashMap<String, PendingJob>>>,
    approval_nonces: Arc<Mutex<HashMap<String, ApprovalNonce>>>,
    chat_workers: Arc<Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>>,
    in_flight_chats: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    chat_abort_handles: Arc<Mutex<HashMap<String, (String, tokio::task::AbortHandle)>>>,
    /// Models whose last run failed for another reason than a usage limit.
    recent_failures: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// Bearer token every `/api` and `/ws` request must present.
    auth_token: Arc<str>,
    limiter: Arc<auth::RateLimiter>,
    in_flight: Arc<Semaphore>,
    repeats: Arc<repeats::Repeats>,
    client_ws: auth::ConnectionCounter,
    agent_ws: auth::ConnectionCounter,
    /// Where chats may work on this computer.
    places: paths::Places,
    shutdown_tx: Arc<watch::Sender<bool>>,
    /// Last fetched real usage per company (cached; the Claude endpoint rate-limits hard).
    usage_cache: Arc<Mutex<UsageCache>>,
    /// Models whose limit was hit at runtime: `slug -> (exhausted until unix secs, reason)`.
    exhausted_models: Arc<Mutex<HashMap<String, Refusal>>>,
    /// Live model discovery (cache, background refresh, store/router sync).
    discovery: Arc<discovery::DiscoveryRuntime>,
    /// Providers with an installer / sign-in flow running right now (one at a time each).
    provider_ops: Arc<Mutex<HashSet<&'static str>>>,
    /// Replaces the real installer / sign-in launcher (tests only).
    provider_runner: Option<ProviderActionRunner>,
    /// Sets up missing command-line tools by itself (off until [`AppState::with_user_integrations`]).
    tool_setup: Arc<tool_setup::ToolSetup>,
    /// Latest "Connect" job per provider (see `provider_jobs`).
    provider_jobs: Arc<Mutex<provider_jobs::JobMap>>,
    /// How the Connect flow waits for a sign-in (tests shorten it).
    login_poll: mirk_bridge::LoginPollOptions,
    /// Shared AI-synced workspace terminal sessions per chat thread.
    pub terminals: terminal::WorkspaceTerminalHub,
    previews: Arc<preview::Previews>,
    file_lists: Arc<project_files::Lists>,
    /// DevSly network lookups and skills catalog (off until [`AppState::with_user_integrations`]).
    pub devsly: Arc<mirk_bridge::DevslyHub>,
    /// Held while the record of a cloud chat is read, changed and written.
    cloud_records: Arc<Mutex<()>>,
    /// Reaches the desktop window that runs in this process, if there is one.
    desktop_hook: Option<DesktopHook>,
    /// Turns that run through the tools' own protocols, and what they ask.
    agent_turns: Arc<agent_turns::AgentTurns>,
    folders: Arc<folders::Folders>,
    copies: Arc<project_copies::Copies>,
    agent_sessions: Arc<agent_sessions::AgentSessions>,
    remote_sessions: Arc<remote_sessions::RemoteSessions>,
    /// What the running answers have shown so far.
    drafts: Arc<drafts::Drafts>,
    live_texts: Arc<live_text::LiveTexts>,
    /// What the tools do for the running answers, step by step.
    steps: Arc<step_log::StepLogs>,
    session_sync: Arc<session_sync::SessionSync>,
    live_chats: Arc<live_chat::LiveChats>,
    history: Arc<HistoryImport>,
    /// The other computers that are connected.
    computers: Arc<computers::Computers>,
    sign_ins: Arc<sign_ins::SignIns>,
    /// The page on the internet, when Mirk runs as a service.
    web: Option<Arc<web::Web>>,
    /// Set in a view for the chats of another computer, see [`AppState::on`].
    computer: Option<Arc<computers::Computer>>,
    /// The state such a view was made from.
    at_home: Option<Arc<AppState>>,
}

/// Tells the desktop window to `open`, start a `new_chat` or `quit`.
/// Returns `false` while there is no window that could do it.
pub type DesktopHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Boxed launcher for `install` / `login` (see [`AppState::with_provider_action_runner`]).
pub type ProviderActionRunner = Arc<
    dyn Fn(
            ProviderId,
            &'static str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<mirk_bridge::SdkActionOutcome>> + Send>,
        > + Send
        + Sync,
>;

/// Releases the per-provider setup lock when the request ends (also when the client
/// disconnects and the handler future is dropped).
struct ProviderOpGuard {
    ops: Arc<Mutex<HashSet<&'static str>>>,
    id: &'static str,
}

impl Drop for ProviderOpGuard {
    fn drop(&mut self) {
        if let Ok(mut ops) = self.ops.lock() {
            ops.remove(self.id);
        }
    }
}

impl AppState {
    /// State with a fresh random in-memory token (see [`AppState::auth_token`]).
    pub fn new(mode: DaemonMode, store: MirkStore) -> Self {
        Self::build(mode, store, auth::generate_token())
    }

    /// State using a caller supplied token (e.g. loaded from `~/.mirk/token`).
    pub fn with_token(mode: DaemonMode, store: MirkStore, token: String) -> Result<Self> {
        if !auth::is_valid_token_format(&token) {
            anyhow::bail!(
                "Invalid access token: it must be {}-{} characters of [A-Za-z0-9._~-]",
                auth::TOKEN_MIN_LEN,
                auth::TOKEN_MAX_LEN
            );
        }
        Ok(Self::build(mode, store, token))
    }

    fn build(mode: DaemonMode, store: MirkStore, token: String) -> Self {
        register_boot_folder(&store);
        let history = Arc::new(HistoryImport::new(&store));
        // headroom for bursts; terminal output is batched so it cannot crowd out chat events
        let (events_tx, _) = broadcast::channel(4096);
        let (shutdown_tx, _) = watch::channel(false);
        let mut initial_benchlm = embedded_benchlm_catalog();
        if let Ok(raw) = std::fs::read_to_string(default_benchlm_cache_path()) {
            if let Ok(snap) = serde_json::from_str::<mirk_adapters::BenchLmSnapshot>(&raw) {
                if snap.models.len() >= initial_benchlm.len() {
                    initial_benchlm = snap.models;
                }
            }
        }
        let mut router = SmartRouter::new();
        match store.router_outcomes() {
            Ok(rows) => router.restore_outcomes(rows),
            Err(err) => warn!("loading what the router learned failed: {err}"),
        }
        Self {
            mode,
            store,
            router: Arc::new(Mutex::new(router)),
            benchlm_reference: Arc::new(Mutex::new(initial_benchlm)),
            skills: Arc::new(Mutex::new(SkillEngine::with_devsly_catalog())),
            breakers: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
            agents: Arc::new(Mutex::new(HashMap::new())),
            jobs: Arc::new(Mutex::new(HashMap::new())),
            approval_nonces: Arc::new(Mutex::new(HashMap::new())),
            chat_workers: Arc::new(Mutex::new(HashMap::new())),
            in_flight_chats: Arc::new(Mutex::new(HashMap::new())),
            chat_abort_handles: Arc::new(Mutex::new(HashMap::new())),
            recent_failures: Arc::new(Mutex::new(HashMap::new())),
            auth_token: Arc::from(token),
            limiter: Arc::new(auth::RateLimiter::new(600, Duration::from_secs(10))),
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT_REQUESTS)),
            repeats: Arc::default(),
            client_ws: auth::ConnectionCounter::new(MAX_CLIENT_WS_CONNECTIONS),
            agent_ws: auth::ConnectionCounter::new(MAX_AGENT_WS_CONNECTIONS),
            places: paths::Places::usual(),
            shutdown_tx: Arc::new(shutdown_tx),
            usage_cache: Arc::new(Mutex::new(None)),
            exhausted_models: Arc::new(Mutex::new(HashMap::new())),
            discovery: Arc::new(discovery::DiscoveryRuntime::new()),
            provider_ops: Arc::new(Mutex::new(HashSet::new())),
            provider_runner: None,
            tool_setup: Arc::new(tool_setup::ToolSetup::off()),
            provider_jobs: Arc::new(Mutex::new(HashMap::new())),
            login_poll: mirk_bridge::LoginPollOptions::default(),
            terminals: terminal::WorkspaceTerminalHub::new(),
            previews: Arc::default(),
            file_lists: Arc::default(),
            devsly: Arc::new(mirk_bridge::DevslyHub::disabled()),
            cloud_records: Arc::default(),
            desktop_hook: None,
            agent_turns: Arc::default(),
            folders: Arc::default(),
            copies: Arc::default(),
            agent_sessions: Arc::default(),
            remote_sessions: Arc::default(),
            drafts: Arc::default(),
            live_texts: Arc::default(),
            steps: Arc::default(),
            session_sync: Arc::default(),
            live_chats: Arc::default(),
            history,
            computers: Arc::default(),
            sign_ins: Arc::default(),
            web: None,
            computer: None,
            at_home: None,
        }
    }

    /// Lets `POST /api/v1/desktop/activate` reach the desktop window of this process.
    #[must_use]
    pub fn with_desktop_hook(mut self, hook: DesktopHook) -> Self {
        self.desktop_hook = Some(hook);
        self
    }

    /// Turns on integrations that reach the internet with the user's own settings (DevSly
    /// lookups with their key, the cached DevSly skills catalog). Tests leave them off.
    #[must_use]
    pub fn with_user_integrations(mut self) -> Self {
        let hub = Arc::new(mirk_bridge::DevslyHub::for_user(&self.discovery.home()));
        self.devsly = hub;
        self.discovery.known.use_file();
        let mirk_home = self.discovery.home().join(".mirk");
        self.places = self.places.kept_in(auth::chosen_folders_path());
        mirk_bridge::keep_claude_limits(mirk_home.join("claude-limits.json"));
        self.enable_tool_setup();
        self
    }

    /// For Mirk as a service: it can open a page on the internet. Such a computer runs other things
    /// too, websites for example, so the local page no longer gives the token to whoever asks for it.
    pub fn with_web(mut self, folder: &Path) -> Result<Self> {
        self.web = Some(web::Web::load(folder)?);
        Ok(self)
    }

    /// Uses the given DevSly hub (tests: a fake catalog or a local API).
    #[must_use]
    pub fn with_devsly(mut self, hub: Arc<mirk_bridge::DevslyHub>) -> Self {
        self.devsly = hub;
        self
    }

    /// Changes how long / how often the Connect flow checks for a finished sign-in (tests).
    #[must_use]
    pub fn with_login_poll(mut self, opts: mirk_bridge::LoginPollOptions) -> Self {
        self.login_poll = opts;
        self
    }

    /// Replaces the installer / sign-in launcher (tests: never run a real package manager).
    #[must_use]
    pub fn with_provider_action_runner(mut self, runner: ProviderActionRunner) -> Self {
        self.provider_runner = Some(runner);
        self
    }

    /// Takes the per-provider setup lock; `None` when a flow for it is already running.
    fn try_lock_provider_op(&self, pid: ProviderId) -> Option<ProviderOpGuard> {
        let id = pid.as_str();
        let mut ops = self.provider_ops.lock().ok()?;
        ops.insert(id).then(|| ProviderOpGuard {
            ops: Arc::clone(&self.provider_ops),
            id,
        })
    }

    /// The bearer token clients must present. Treat it like a password.
    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// The folder of a chat on this computer.
    fn thread_working_dir(&self, thread: &mirk_store::ChatThreadSummary) -> Result<PathBuf> {
        if let Some(host) = &thread.computer {
            anyhow::bail!("This is not possible for chats that work on {host}.");
        }
        let dir = match &thread.working_dir {
            Some(dir) => dir.clone(),
            None => self
                .store
                .get_folder_working_dir(&thread.folder)?
                .ok_or_else(|| {
                    anyhow::anyhow!("Choose a directory for project '{}'.", thread.folder)
                })?,
        };
        let input = paths::stored_dir_input(&dir);
        self.places.check(&input).map_err(|why| {
            anyhow::anyhow!(
                "Cannot use the project directory '{dir}': {why}. Choose its current location."
            )
        })
    }

    /// Adds a directory (e.g. a temp project dir) to the roots `working_dir` / scan paths
    /// may point into.
    #[must_use]
    pub fn with_allowed_root(mut self, root: impl AsRef<Path>) -> Self {
        self.places = self.places.with(root);
        self
    }

    /// Replaces the per-client request budget (default: 600 requests / 10 s).
    #[must_use]
    pub fn with_rate_limit(mut self, max_requests: u32, window: Duration) -> Self {
        self.limiter = Arc::new(auth::RateLimiter::new(max_requests, window));
        self
    }

    /// Asks every WebSocket handler and the HTTP server to wind down.
    pub fn request_shutdown(&self) {
        // Work that asks later has to hear it too, also when nobody listens now.
        self.shutdown_tx.send_replace(true);
    }

    fn is_closing(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// For what an answer can do without: a closing Mirk does not begin it, or breaks it off, and
    /// saves the answer as it is.
    async fn unless_closing<T>(
        &self,
        work: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut closing = self.shutdown_tx.subscribe();
        tokio::select! {
            biased;
            _ = closing.wait_for(|stop| *stop) => anyhow::bail!("Mirk is closing."),
            done = work => done,
        }
    }

    fn token_matches(&self, presented: &str) -> bool {
        auth::constant_time_eq(presented.as_bytes(), self.auth_token.as_bytes())
    }

    /// Does this request carry the daemon token (Bearer header, or WebSocket sub-protocol)?
    fn headers_authorized(&self, headers: &HeaderMap) -> bool {
        if let Some(t) = auth::bearer_token(headers) {
            if self.token_matches(&t) {
                return true;
            }
        }
        if let Some((_, t)) = auth::ws_protocol_token(headers) {
            return self.token_matches(&t);
        }
        false
    }

    fn request_authorized(&self, headers: &HeaderMap) -> bool {
        self.headers_authorized(headers)
    }

    fn cached_usage(&self) -> Vec<ProviderUsage> {
        self.usage_cache
            .lock()
            .ok()
            .and_then(|c| c.as_ref().map(|(_, u)| u.clone()))
            .unwrap_or_default()
    }

    fn refused_models(&self) -> HashMap<String, Refusal> {
        let now = Utc::now().timestamp();
        self.exhausted_models
            .lock()
            .map(|mut m| {
                m.retain(|_, refusal| refusal.until > now);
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
            &self.refused_models(),
            Utc::now().timestamp(),
        )
    }

    pub(crate) fn broadcast_usage_snapshot(&self, reports: &[ProviderProbeReport]) {
        if self.computer.is_some() {
            // The meters show the accounts of this computer.
            return;
        }
        let usage = self.cached_usage();
        let model_status = self.model_limit_status(reports);
        if usage.is_empty() && model_status.is_empty() {
            return;
        }
        let _ = self.events_tx.send(ServerWsEvent::UsageUpdated {
            usage: serde_json::to_value(&usage).unwrap_or(serde_json::Value::Array(Vec::new())),
            model_status: serde_json::to_value(&model_status)
                .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
            now: Utc::now().timestamp(),
        });
    }

    pub(crate) async fn refresh_and_broadcast_usage(
        &self,
        reports: &[ProviderProbeReport],
        force: bool,
    ) -> Vec<ProviderUsage> {
        if self.computer.is_some() {
            return Vec::new();
        }
        let usage = self.refresh_usage(reports, force).await;
        self.broadcast_usage_snapshot(reports);
        usage
    }

    async fn ensure_usage_warmed(&self, reports: &[ProviderProbeReport]) {
        if self.discovery.creds_override.is_some() || self.computer.is_some() {
            return;
        }
        let empty = self
            .usage_cache
            .lock()
            .map(|c| c.is_none())
            .unwrap_or(false);
        if empty {
            self.refresh_and_broadcast_usage(reports, false).await;
        }
    }

    /// Fetches real usage (5 min cache unless `force`), keeping the last good value on errors.
    async fn refresh_usage(
        &self,
        reports: &[ProviderProbeReport],
        force: bool,
    ) -> Vec<ProviderUsage> {
        if !force {
            if let Ok(c) = self.usage_cache.lock() {
                if let Some((at, u)) = c.as_ref() {
                    if at.elapsed() < USAGE_TTL {
                        return u.clone();
                    }
                }
            }
        }
        let previous = self.cached_usage();
        let mut fresh = fetch_provider_usage(reports).await;
        let knows_claude = |all: &[ProviderUsage]| {
            all.iter()
                .any(|u| u.provider_id == ProviderId::ClaudeCode && !u.windows.is_empty())
        };
        if knows_claude(&previous) && !knows_claude(&fresh) {
            self.forget_refusals(ProviderId::ClaudeCode);
        }
        for u in &mut fresh {
            // The others told it themselves. When they have nothing, the account has changed or its
            // time is over.
            if u.provider_id == ProviderId::MorseApi
                && u.windows.is_empty()
                && u.balance_usd.is_none()
                && !u.unlimited
            {
                if let Some(prev) = previous.iter().find(|p| p.provider_id == u.provider_id) {
                    u.windows = prev.windows.clone();
                    u.balance_usd = prev.balance_usd;
                }
            }
        }
        if let Ok(mut c) = self.usage_cache.lock() {
            *c = Some((std::time::Instant::now(), fresh.clone()));
        }
        fresh
    }

    /// Asks the tools for their limits in the background, because no message may wait for that.
    pub(crate) fn look_at_limits(&self, reports: &[ProviderProbeReport], why: LimitQuestion) {
        if self.discovery.creds_override.is_some() || self.computer.is_some() {
            return;
        }
        let (state, reports) = (self.clone(), reports.to_vec());
        tokio::spawn(async move {
            let news = ask_for_limits(&reports, why).await;
            if !news.is_empty() {
                state.keep_limits(news);
                state.broadcast_usage_snapshot(&reports);
            }
        });
    }

    /// Replaces only what is new: a whole refresh would ask Morse once more.
    fn keep_limits(&self, news: Vec<ProviderUsage>) {
        let mut known = self.usage_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, usage)) = known.as_mut() {
            usage.retain(|old| news.iter().all(|new| new.provider_id != old.provider_id));
            usage.extend(news);
        }
    }

    /// A refusal counts for one account, and until the person wants to try again.
    pub(crate) fn forget_refusals(&self, provider: ProviderId) {
        let prefix = match provider {
            ProviderId::ClaudeCode => "claude-",
            ProviderId::OpenAiCodex => "codex-",
            ProviderId::GoogleGemini => "gemini-",
            ProviderId::Antigravity => "agy-",
            ProviderId::MorseApi => "morse-",
            ProviderId::OllamaLocal => "ollama-",
        };
        let mut refused = self
            .exhausted_models
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // With an outdated `agy`, Claude Code answers for its Claude models.
        let is_claude = provider == ProviderId::ClaudeCode;
        let is_shared = |slug: &str| is_claude && slug.starts_with("agy-claude-");
        refused.retain(|slug, _| !slug.starts_with(prefix) && !is_shared(slug));
    }

    /// A model has refused a message because of a limit: notes this for all models that share the
    /// limit, and tells the pages.
    fn mark_limit_hit(
        &self,
        all_reports: &[ProviderProbeReport],
        report: &ProviderProbeReport,
        model: &ProviderModelSpec,
        until: i64,
        text: &str,
    ) {
        let now = Utc::now().timestamp();
        let until = match AgentKind::from_provider(report.provider_id) {
            Some(_) => until.min(now + REFUSAL_HOLDS),
            None => until,
        };
        let refusal = Refusal {
            until,
            told: limit_reset_told(text, now),
            reason: match is_morse_empty(report, text) {
                true => "Insufficient Morse balance",
                false => "Usage limit reached",
            }
            .to_string(),
        };
        if let Ok(mut m) = self.exhausted_models.lock() {
            for slug in refused_slugs(all_reports, report, model, text) {
                m.insert(slug, refusal.clone());
            }
        }
        if let Ok(mut c) = self.usage_cache.lock() {
            if let Some((at, _)) = c.as_mut() {
                // force a fresh usage fetch on next request
                *at = std::time::Instant::now()
                    .checked_sub(USAGE_TTL)
                    .unwrap_or(*at);
            }
        }
        self.broadcast_usage_snapshot(all_reports);
        if report.provider_id == ProviderId::OpenAiCodex {
            self.look_at_limits(all_reports, LimitQuestion::Now);
        }
    }

    /// The chat's session with a tool, when the next message can go on in it. After "Compact
    /// context" the old session still holds everything that was compacted, so the tool starts a new
    /// one from the summary.
    fn session_that_goes_on(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        earlier: &[ChatMessageRecord],
        report: &ProviderProbeReport,
    ) -> Option<(mirk_store::AgentSession, OwnReplies)> {
        let tool = agent_turns::tool_name(AgentKind::from_provider(report.provider_id)?);
        let session = self.store.agent_session(&thread.thread_id, tool);
        let session = session.ok().flatten()?;
        let own = OwnReplies::of(report, &thread.source_agent, &session);
        (!own.compacted_since(earlier)).then_some((session, own))
    }

    /// These tools continue their own session, so the next turn in this chat reads most of the
    /// context from a cache. The router counts that when it compares costs.
    fn note_warm_session(&self, session_id: &str, provider: ProviderId) {
        if AgentKind::from_provider(provider).is_some() {
            if let Ok(mut r) = self.here().router.lock() {
                r.mark_session_warm(session_id, provider.engine_family());
            }
        }
    }

    /// Ends the chat turn running in `session_id`, together with the CLI it started.
    /// Stops what runs in a chat. `chat_goes_away`: also a cloud answer that is still awaited.
    fn stop_running_turn(&self, session_id: &str, chat_goes_away: bool) {
        // First: the turn's guard sees that it was stopped, and leaves the session to the caller.
        let ran = self
            .in_flight_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        if ran.is_some() {
            self.tell_chats_working(None);
        }
        if let Some((_, abort_handle)) = self
            .chat_abort_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
        {
            abort_handle.abort();
        }
        // Last: a message still being sent sees that its turn is gone and stops its own run.
        self.stop_cloud_run(session_id, chat_goes_away);
    }

    /// The same for a turn of this computer, with what it had written. Nobody has saved that yet.
    fn stop_answer(
        &self,
        session_id: &str,
        chat_goes_away: bool,
    ) -> Option<(String, ChatMessageRecord)> {
        // The ending turn forgets its draft, so it is read on both sides of the stop.
        let before = self.drafts.get(session_id);
        self.stop_running_turn(session_id, chat_goes_away);
        let draft = self.drafts.get(session_id).or(before);
        // The message counts them.
        self.steps.end(session_id, None);
        let draft = draft?;
        let task_id = draft.task_id().to_string();
        Some((task_id, draft.stopped()?))
    }

    /// The question whether a message may run is off the screen.
    fn forget_approval(&self, session_id: &str) {
        if let Ok(mut nonces) = self.approval_nonces.lock() {
            nonces.remove(session_id);
        }
    }

    fn note_model_failure(&self, slug: &str) {
        self.recent_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(slug.to_string(), std::time::Instant::now());
    }

    fn clear_model_failure(&self, slug: &str) {
        self.recent_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(slug);
    }

    /// Leaves models whose last run failed out of Auto for a while, unless nothing else is left.
    fn without_recent_failures(&self, allowed: HashSet<String>) -> HashSet<String> {
        let mut failures = self
            .recent_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        failures.retain(|_, at| at.elapsed() < MODEL_FAILURE_PAUSE);
        let rest: HashSet<String> = allowed
            .iter()
            .filter(|slug| !failures.contains_key(*slug))
            .cloned()
            .collect();
        if rest.is_empty() {
            allowed
        } else {
            rest
        }
    }

    /// Teaches the router how good an answer of a model was and how much that counts, see
    /// [`mirk_core::outcome`], and saves it for the next start.
    fn learn(&self, slug: &str, category: mirk_core::TaskCategory, good: f64, weight: f64) {
        // A view has only a copy.
        let learned = self.here().router.lock().ok().and_then(|mut r| {
            r.record_outcome(slug, category, good, weight);
            r.model_outcome(slug, category)
        });
        if let Some(outcome) = learned {
            if let Err(err) = self.store.save_router_outcome(slug, category, outcome) {
                warn!("saving what the router learned failed: {err}");
            }
        }
    }

    /// The person says that the answer to this task did not repair it.
    fn learn_that_it_is_wrong(&self, task_id: &str) {
        match self.store.note_still_wrong(task_id) {
            // Of several models nobody knows whose fault it is, and an error is no answer.
            Ok(Some(answer)) if answer.steps == 1 && answer.ended != "failed" => {
                self.learn(&answer.model, answer.category, 0.0, 1.0);
            }
            Ok(_) => {}
            Err(err) => warn!("Could not note that an answer was wrong: {err:#}"),
        }
    }

    pub fn connected_agents(&self) -> Vec<ConnectedAgentInfo> {
        self.agents
            .lock()
            .map(|m| {
                m.values()
                    .filter(|h| !h.tx.is_closed())
                    .map(|h| h.info.clone())
                    .collect()
            })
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
        self.submit_task(
            session_id,
            task_id,
            prompt,
            origin,
            mode,
            requires_approval_on_commit,
            mirk_core::PermissionMode::Ask,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_task(
        &self,
        session_id: &str,
        task_id: &str,
        prompt: &str,
        origin: ClientOrigin,
        mode: RoutingMode,
        requires_approval_on_commit: bool,
        perm_mode: mirk_core::PermissionMode,
        chat: Option<ChatTurn>,
    ) -> Result<ServerWsEvent> {
        if !valid_ident(session_id) || !valid_ident(task_id) {
            anyhow::bail!("session_id and task_id must be 1-128 characters of [A-Za-z0-9._:-]");
        }
        if prompt.trim().is_empty() || prompt.chars().count() > MAX_PROMPT_CHARS {
            anyhow::bail!("prompt must be 1-{MAX_PROMPT_CHARS} characters");
        }
        let profile = classify_task(prompt, 4_000);
        let need_commit_gate =
            requires_approval_on_commit || mirk_core::requires_approval_for_mode(prompt, perm_mode);
        // Same slug space as the router's live catalog: enabled + available provider models.
        // Never "no filter": an empty set means nothing is routable.
        let connected = Some(self.routing_connected_slugs(None));
        // The models of another computer are asked for when the turn begins.
        let thread = chat
            .as_ref()
            .map(|chat| self.store.get_thread(&chat.thread_id));
        let is_far = matches!(thread, Some(Ok(Some(thread))) if thread.computer.is_some());

        let (machine, outcome) = self.store.submit_with_chat(
            session_id,
            task_id,
            prompt,
            origin,
            need_commit_gate,
            chat,
        )?;

        let router = self.router.lock().ok().filter(|_| !is_far);
        let routing = router.and_then(|r| {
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
        if let ServerWsEvent::DispatchResult {
            outcome: DispatchOutcome::Queued { .. },
            ..
        } = &resp
        {
            self.agent_turns.queue_changed.notify_waiters();
        }
        Ok(resp)
    }

    /// Applies ANY session event. This is the daemon's own path: it is used for events
    /// the server derives itself (plan, execution, verification). Never expose it to
    /// clients directly; use [`AppState::handle_external_event`].
    pub fn handle_apply_event(
        &self,
        session_id: &str,
        event: SessionEvent,
    ) -> Result<ServerWsEvent> {
        self.apply_event_at(session_id, event, None)
    }

    fn apply_event_at(
        &self,
        session_id: &str,
        event: SessionEvent,
        expected_seq: Option<u64>,
    ) -> Result<ServerWsEvent> {
        let transition = self
            .store
            .apply_event_and_settle(session_id, event, expected_seq)?;
        Ok(self.publish_transition(session_id, transition))
    }

    fn publish_transition(
        &self,
        session_id: &str,
        transition: mirk_store::SettledTransition,
    ) -> ServerWsEvent {
        let mirk_store::SettledTransition {
            session: machine,
            record,
            next,
        } = transition;
        let resume = record.event_name == "ApproveExecution";
        let evt = ServerWsEvent::StateTransitioned {
            session_id: session_id.to_string(),
            record,
            state: machine.state,
            pending_count: machine.pending_queue.len(),
        };
        let _ = self.events_tx.send(evt.clone());
        if resume {
            if let Some(task) = &machine.active_task {
                drop(self.spawn_chat_turn(session_id.to_owned(), task.task_id.clone()));
            }
        }

        if let Some((updated, next_rec)) = next {
            let _ = self.events_tx.send(ServerWsEvent::StateTransitioned {
                session_id: session_id.to_string(),
                record: next_rec,
                state: updated.state,
                pending_count: updated.pending_queue.len(),
            });
            if let Some(task) = updated.active_task.filter(|t| t.chat.is_some()) {
                drop(self.spawn_chat_turn(session_id.to_owned(), task.task_id));
            }
        }

        evt
    }

    fn record_chat_step(
        &self,
        session_id: &str,
        task: &ThreadTaskItem,
        msg: &ChatMessageRecord,
        event: SessionEvent,
    ) -> Result<()> {
        self.record_keyed_chat_step(session_id, task, msg, None, event)
    }

    /// `key`: see [`MirkStore::commit_chat_step_with_key`].
    fn record_keyed_chat_step(
        &self,
        session_id: &str,
        task: &ThreadTaskItem,
        msg: &ChatMessageRecord,
        key: Option<&str>,
        event: SessionEvent,
    ) -> Result<()> {
        let extra = MeasuredInputs::default();
        self.record_chat_step_with_inputs(session_id, task, msg, key, event, extra)
    }

    fn record_chat_step_with_inputs(
        &self,
        session_id: &str,
        task: &ThreadTaskItem,
        msg: &ChatMessageRecord,
        key: Option<&str>,
        event: SessionEvent,
        mut extra: MeasuredInputs,
    ) -> Result<()> {
        let evaluate = move |machine: &mirk_core::SessionMachine| {
            extra.state_invariants_intact = Some(machine.state == SessionState::Verifying);
            evaluate_measured(&extra).report
        };
        let committed = self
            .store
            .commit_chat_step_with_key(session_id, task, msg, key, event, evaluate)?;
        self.publish_transition(session_id, committed.transition);
        if let Some((report, verified)) = committed.verification {
            let _ = self.events_tx.send(ServerWsEvent::ArbiterEvaluated {
                session_id: session_id.into(),
                report,
            });
            self.publish_transition(session_id, verified);
        }
        Ok(())
    }

    /// Single-use nonce a client must echo to approve the current `WAITING_APPROVAL` episode.
    /// `None` unless the session is currently waiting for approval.
    pub fn issue_approval_nonce(&self, session_id: &str) -> Option<String> {
        let machine = self.store.get_or_create_session(session_id).ok()?;
        let mut map = self.approval_nonces.lock().ok()?;
        if machine.state != SessionState::WaitingApproval {
            map.remove(session_id);
            return None;
        }
        if let Some(n) = map.get(session_id) {
            if n.transition_seq == machine.transition_seq && n.issued.elapsed() < APPROVAL_NONCE_TTL
            {
                return Some(n.nonce.clone());
            }
        }
        let nonce = auth::generate_token();
        map.insert(
            session_id.to_string(),
            ApprovalNonce {
                nonce: nonce.clone(),
                transition_seq: machine.transition_seq,
                issued: Instant::now(),
            },
        );
        Some(nonce)
    }

    fn verify_approval_nonce(
        &self,
        session_id: &str,
        presented: Option<&str>,
    ) -> Result<u64, ExternalEventError> {
        let fail = |m: &str| Err(ExternalEventError::ApprovalNonce(m.to_string()));
        let Some(presented) = presented else {
            return fail(
                "Approval requires the single-use `nonce` of the pending approval (read it from GET /api/v1/sessions/:id)",
            );
        };
        let machine = self
            .store
            .get_or_create_session(session_id)
            .map_err(ExternalEventError::State)?;
        let Ok(map) = self.approval_nonces.lock() else {
            return fail("Approval nonce store unavailable");
        };
        let Some(n) = map.get(session_id) else {
            return fail("No approval is pending for this session (or the nonce was already used)");
        };
        if n.transition_seq != machine.transition_seq || n.issued.elapsed() >= APPROVAL_NONCE_TTL {
            return fail("The approval nonce is stale; fetch the session again");
        }
        if !auth::constant_time_eq(presented.as_bytes(), n.nonce.as_bytes()) {
            return fail("Invalid approval nonce");
        }
        Ok(n.transition_seq)
    }

    /// The only way clients (REST `/events`, WS `apply_event`) may move a session.
    ///
    /// * `PlanReady`, `ExecutionFinished`, `VerificationPassed/Failed` and `SubmitTask` are
    ///   daemon-internal facts and are refused: a client cannot claim a score or a result.
    /// * `ApproveAction` needs the server-issued single-use nonce; its `origin` and
    ///   `approver` are normalised server side.
    pub fn handle_external_event(
        &self,
        session_id: &str,
        event: SessionEvent,
        nonce: Option<&str>,
        origin: ClientOrigin,
    ) -> Result<ServerWsEvent, ExternalEventError> {
        if !valid_ident(session_id) {
            return Err(ExternalEventError::Forbidden(
                "Invalid session id".to_string(),
            ));
        }
        let mut expected_seq = None;
        let event = match event {
            SessionEvent::ApproveAction { approver, .. } => {
                expected_seq = Some(self.verify_approval_nonce(session_id, nonce)?);
                let approver = sanitize_label(&approver, 64);
                SessionEvent::ApproveAction {
                    approver: if approver.is_empty() {
                        "operator".to_string()
                    } else {
                        approver
                    },
                    origin,
                }
            }
            SessionEvent::RejectAction { reason, .. } => SessionEvent::RejectAction {
                reason: sanitize_label(&reason, 500),
                origin,
            },
            e @ SessionEvent::TriggerRollback { .. } => {
                let machine = self
                    .store
                    .get_or_create_session(session_id)
                    .map_err(ExternalEventError::State)?;
                let running = self
                    .chat_workers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(session_id)
                    .is_some_and(|worker| worker.strong_count() > 0);
                if running
                    && matches!(
                        machine.state,
                        SessionState::Planning | SessionState::Executing | SessionState::Verifying
                    )
                    && machine
                        .active_task
                        .as_ref()
                        .is_some_and(|task| task.chat.is_some())
                {
                    return Err(ExternalEventError::State(anyhow::anyhow!(
                        "The provider is executing this chat turn"
                    )));
                }
                expected_seq = Some(machine.transition_seq);
                e
            }
            e @ (SessionEvent::ConfirmSkills { .. }
            | SessionEvent::RejectSkills
            | SessionEvent::ResetToIdle
            | SessionEvent::AttemptDirectComplete) => e,
            SessionEvent::SubmitTask { .. } => {
                return Err(ExternalEventError::Forbidden(
                    "Submit tasks through the commands endpoint / submit_task".to_string(),
                ))
            }
            SessionEvent::RequestExecutionApproval
            | SessionEvent::PlanReady { .. }
            | SessionEvent::TaskFailed { .. }
            | SessionEvent::ExecutionFinished { .. }
            | SessionEvent::ChangesNeeded { .. }
            | SessionEvent::VerificationPassed { .. }
            | SessionEvent::VerificationFailed { .. } => {
                return Err(ExternalEventError::Forbidden(
                    "This event is produced by the daemon only and cannot be sent by clients"
                        .to_string(),
                ))
            }
        };
        let is_approve = matches!(event, SessionEvent::ApproveAction { .. });
        let resp = self
            .apply_event_at(session_id, event, expected_seq)
            .map_err(ExternalEventError::State)?;
        if is_approve {
            // single use: the nonce dies with the approval it authorised
            if let Ok(mut map) = self.approval_nonces.lock() {
                map.remove(session_id);
            }
        }
        Ok(resp)
    }

    /// Picks the bridge agent for `engine`: an explicit `agent_id`, else the agent that
    /// has the engine's CLI installed (lexicographically first when several do).
    fn select_agent(
        &self,
        engine: EngineId,
        agent_id: Option<&str>,
    ) -> Result<(String, String, mpsc::Sender<ServerToAgentCommand>)> {
        let guard = self
            .agents
            .lock()
            .map_err(|_| anyhow::anyhow!("Agents lock poisoned"))?;
        let live = || guard.values().filter(|h| !h.tx.is_closed());
        if let Some(wanted) = agent_id {
            return live()
                .find(|h| h.info.agent_id == wanted)
                .map(|h| (h.conn_id.clone(), h.info.agent_id.clone(), h.tx.clone()))
                .ok_or_else(|| anyhow::anyhow!("Bridge agent `{wanted}` is not connected"));
        }
        let cli = match engine {
            EngineId::ClaudeCode => "claude",
            EngineId::Gemini => "gemini",
            EngineId::Codex => "codex",
            EngineId::LocalLlm => "ollama",
        };
        let mut candidates: Vec<&RegisteredAgentHandle> = live().collect();
        let with_cli: Vec<&RegisteredAgentHandle> = candidates
            .iter()
            .copied()
            .filter(|h| h.info.detected_clis.iter().any(|c| c == cli))
            .collect();
        if !with_cli.is_empty() {
            candidates = with_cli;
        }
        candidates.sort_by(|a, b| a.info.agent_id.cmp(&b.info.agent_id));
        candidates
            .first()
            .map(|h| (h.conn_id.clone(), h.info.agent_id.clone(), h.tx.clone()))
            .ok_or_else(|| anyhow::anyhow!("No active mirk-bridge agent connected"))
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
        self.dispatch_job_to_agent(
            session_id,
            job_id,
            engine,
            working_dir,
            prompt_or_cmd,
            verify_cmd,
            None,
        )
    }

    /// Like [`AppState::dispatch_job_to_bridge`] but lets the caller name the target agent.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_job_to_agent(
        &self,
        session_id: &str,
        job_id: &str,
        engine: EngineId,
        working_dir: &str,
        prompt_or_cmd: &str,
        verify_cmd: Option<String>,
        agent_id: Option<&str>,
    ) -> Result<()> {
        if !valid_ident(session_id) || !valid_ident(job_id) {
            anyhow::bail!("session_id and job_id must be 1-128 characters of [A-Za-z0-9._:-]");
        }
        // the directory lives on the agent's machine: only a lexical check is possible here
        if let Err(why) = paths::check_path_lexically(working_dir) {
            anyhow::bail!("Rejected working_dir `{working_dir}`: {why}");
        }
        if prompt_or_cmd.trim().is_empty() || prompt_or_cmd.chars().count() > MAX_PROMPT_CHARS {
            anyhow::bail!("prompt_or_cmd must be 1-{MAX_PROMPT_CHARS} characters");
        }
        if verify_cmd
            .as_deref()
            .map(|v| v.chars().count() > MAX_VERIFY_CMD_CHARS)
            .unwrap_or(false)
        {
            anyhow::bail!("verify_cmd is too long");
        }
        if self
            .jobs
            .lock()
            .map(|j| j.contains_key(job_id))
            .unwrap_or(true)
        {
            anyhow::bail!("Job `{job_id}` already exists");
        }

        // Destructive / publishing commands (`git push`, `rm -rf`, deploys, ...) must pass the
        // human approval gate BEFORE they run, not after: never auto-dispatch them.
        let gated = |text: &str| classify_task(text, 4_000).requires_human_approval;
        if gated(prompt_or_cmd) || verify_cmd.as_deref().map(gated).unwrap_or(false) {
            anyhow::bail!(
                "The command looks destructive or publishing and needs human approval; it is not dispatched to a bridge agent automatically"
            );
        }

        // choose the agent BEFORE touching the session so a missing agent cannot strand it
        let (conn_id, target_agent, tx) = self.select_agent(engine, agent_id)?;

        let current = self.store.get_or_create_session(session_id)?;
        if current
            .active_task
            .as_ref()
            .is_some_and(|task| task.chat.is_some())
        {
            anyhow::bail!("This chat turn is already assigned to the local provider worker");
        }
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

        self.jobs
            .lock()
            .map_err(|_| anyhow::anyhow!("Jobs lock poisoned"))?
            .insert(
                job_id.to_string(),
                PendingJob {
                    session_id: session_id.to_string(),
                    conn_id,
                    agent_id: target_agent,
                    engine,
                    working_dir: working_dir.to_string(),
                },
            );

        let sent = tx.try_send(ServerToAgentCommand::ExecuteJob {
            session_id: session_id.to_string(),
            job_id: job_id.to_string(),
            engine,
            working_dir: working_dir.to_string(),
            prompt_or_cmd: prompt_or_cmd.to_string(),
            verify_cmd,
        });
        if sent.is_err() {
            if let Ok(mut j) = self.jobs.lock() {
                j.remove(job_id);
            }
            self.fail_session_after_job(session_id, "BRIDGE_UNAVAILABLE");
            anyhow::bail!("Bridge agent channel closed or full");
        }
        Ok(())
    }

    /// Puts an `EXECUTING` session whose job can no longer finish into the approval
    /// gate (the user decides), instead of leaving it locked forever.
    fn fail_session_after_job(&self, session_id: &str, code: &str) {
        let _ = self.handle_apply_event(
            session_id,
            SessionEvent::ExecutionFinished {
                exit_code: -1,
                output_digest: format!("sha256:{}", code.to_ascii_lowercase()),
                touched_files: Vec::new(),
            },
        );
        let _ = self.handle_apply_event(
            session_id,
            SessionEvent::VerificationFailed {
                error_code: code.to_string(),
                error_message: "The bridge job could not complete".to_string(),
                circuit_tripped: true,
                escalate_to_approval: true,
            },
        );
    }

    /// Is `job_id` an open job of `session_id` that was handed to connection `conn_id`?
    fn job_belongs_to(&self, conn_id: &str, session_id: &str, job_id: &str) -> bool {
        self.jobs
            .lock()
            .map(|j| {
                j.get(job_id)
                    .map(|p| p.conn_id == conn_id && p.session_id == session_id)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// Settles every job still open on a connection that went away.
    fn orphan_jobs_of_connection(&self, conn_id: &str) {
        let orphaned: Vec<(String, PendingJob)> = match self.jobs.lock() {
            Ok(mut j) => {
                let ids: Vec<String> = j
                    .iter()
                    .filter(|(_, p)| p.conn_id == conn_id)
                    .map(|(id, _)| id.clone())
                    .collect();
                ids.into_iter()
                    .filter_map(|id| j.remove(&id).map(|p| (id, p)))
                    .collect()
            }
            Err(_) => return,
        };
        for (job_id, p) in orphaned {
            warn!(job = %job_id, agent = %p.agent_id, "bridge agent disconnected with an open job");
            self.fail_session_after_job(&p.session_id, "AGENT_DISCONNECTED");
        }
    }

    /// Handles a `JobCompleted` frame from connection `conn_id`. Only the connection the
    /// job was dispatched to, for the session it was dispatched for, is believed.
    #[allow(clippy::too_many_arguments)]
    fn complete_job(
        &self,
        conn_id: &str,
        session_id: &str,
        job_id: &str,
        exec_exit_code: i32,
        verify_exit_code: i32,
        output_digest: String,
        touched_files: Vec<String>,
    ) -> Result<(), String> {
        let job = {
            let mut jobs = self.jobs.lock().map_err(|_| "jobs lock poisoned")?;
            match jobs.get(job_id) {
                Some(p) if p.conn_id == conn_id && p.session_id == session_id => {}
                _ => {
                    return Err(format!(
                        "unknown job `{job_id}` for this connection/session"
                    ))
                }
            }
            jobs.remove(job_id).ok_or("job vanished")?
        };
        if touched_files.len() > MAX_TOUCHED_FILES {
            warn!(job = %job_id, "agent reported an implausible number of touched files");
        }
        let touched_files: Vec<String> = touched_files
            .into_iter()
            .take(MAX_TOUCHED_FILES)
            .map(|f| f.chars().take(1024).collect())
            .collect();
        let output_digest: String = output_digest.chars().take(256).collect();

        // Hygiene is measured on what the agent says it touched, relative to the job's dir.
        let work = Path::new(&job.working_dir);
        let hygiene_ok = touched_files.iter().all(|f| {
            if paths::check_path_lexically(f).is_err() {
                return false;
            }
            let p = Path::new(f);
            // `has_root` also catches drive-less rooted paths such as `/etc/passwd` or `\\x`,
            // which Windows does not consider absolute but which still escape the job directory.
            let escapes_relative = p.is_absolute() || p.has_root();
            !escapes_relative || p.starts_with(work)
        });

        let exec_applied = self
            .handle_apply_event(
                session_id,
                SessionEvent::ExecutionFinished {
                    exit_code: exec_exit_code,
                    output_digest,
                    touched_files,
                },
            )
            .is_ok();
        if !exec_applied {
            return Err("session was not EXECUTING; result ignored".to_string());
        }

        let overall_exit = if exec_exit_code != 0 {
            exec_exit_code
        } else {
            verify_exit_code
        };
        // Only what the daemon can actually observe is measured; everything else is
        // reported as NOT MEASURED and excluded from the score (see `measure.rs`).
        let measured = evaluate_measured(&MeasuredInputs {
            state_invariants_intact: Some(exec_applied),
            verification_exit_code: Some(overall_exit),
            safety_and_path_hygiene_ok: Some(hygiene_ok),
            ..Default::default()
        });
        let arbiter_report = measured.report;
        let _ = self.store.record_arbiter_audit(session_id, &arbiter_report);
        let _ = self.events_tx.send(ServerWsEvent::ArbiterEvaluated {
            session_id: session_id.to_string(),
            report: arbiter_report.clone(),
        });

        if arbiter_report.passed {
            if let Ok(mut cb_map) = self.breakers.lock() {
                cb_map
                    .entry(session_id.to_string())
                    .or_default()
                    .record_success();
            }
            let _ = self.handle_apply_event(
                session_id,
                SessionEvent::VerificationPassed {
                    arbiter_score: arbiter_report.total_score,
                    // the state machine adds the task's own approval requirement
                    needs_human_approval: false,
                    summary: format!(
                        "Bridge execution & verification passed ({:.1}/100 over measured dimensions)",
                        arbiter_report.total_score
                    ),
                },
            );
        } else {
            let alternatives: Vec<EngineId> = [EngineId::Gemini, EngineId::Codex]
                .into_iter()
                .filter(|e| *e != job.engine)
                .collect();
            let decision = self
                .breakers
                .lock()
                .map(|mut map| {
                    map.entry(session_id.to_string())
                        .or_default()
                        .record_failure(
                            job.engine,
                            &format!("EXIT_{overall_exit}"),
                            &arbiter_report.findings.join("; "),
                            &alternatives,
                        )
                })
                .unwrap_or(BreakerDecision::HaltAndAwaitApproval {
                    consecutive_failures: 2,
                    error_fingerprint: "err".to_string(),
                    reason: "Breaker lock fallback".to_string(),
                });

            let tripped = !matches!(decision, BreakerDecision::RetryCurrentEngine { .. });
            let _ = self.handle_apply_event(
                session_id,
                SessionEvent::VerificationFailed {
                    error_code: format!("EXIT_{overall_exit}"),
                    error_message: format!("{decision:?}"),
                    circuit_tripped: tripped,
                    escalate_to_approval: tripped,
                },
            );
        }
        Ok(())
    }
}

/// A local chat history may be imported only while its company connection is enabled.
fn history_source_allowed(source_agent: &str, prefs: &HashMap<String, bool>) -> bool {
    if source_agent == "morse_api" {
        return true;
    }
    ProviderId::for_history_source(source_agent)
        .map(|p| prefs.get(p.as_str()).copied().unwrap_or(true))
        .unwrap_or(true)
}

/// If launched inside a real git repository on disk, registers that real folder without fake
/// threads.
fn register_boot_folder(store: &MirkStore) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    if !cwd.join(".git").exists() {
        return;
    }
    if let Some(name) = cwd.file_name().and_then(|s| s.to_str()) {
        if matches!(store.get_folder_working_dir(name), Ok(None)) {
            let _ = store.upsert_project_folder(name, cwd.to_str());
        }
    }
}

async fn refresh_live_providers_and_router(
    state: &AppState,
) -> (Vec<ProviderProbeReport>, Vec<ProviderModelSpec>) {
    // Passive: reads the discovery cache only (a background refresh starts when due), then
    // synchronises router + store. Never calls an external API itself.
    let r = state.provider_list_or_wait().await;
    (r.reports.clone(), r.active_models.clone())
}

const STUDIO_INDEX_HTML: &str = include_str!("../../../apps/studio/public/index.html");
const STUDIO_STYLES_CSS: &str = include_str!("../../../apps/studio/public/styles.css");
const STUDIO_APP_JS: &str = include_str!("../../../apps/studio/public/app.js");
const STUDIO_START_JS: &str = include_str!("../../../apps/studio/public/start.js");
const STUDIO_LOGO_SVG: &str = include_str!("../../../apps/studio/public/assets/logo-mark.svg");

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(studio_index_handler))
        .route("/styles.css", get(studio_css_handler))
        .route("/app.js", get(studio_js_handler))
        .route("/start.js", get(studio_start_handler))
        .route("/preview/:ticket/*file", get(preview::file_handler))
        .route("/api/v1/previews/:ticket", get(preview::changed_handler))
        .route(
            "/api/v1/threads/:thread_id/preview",
            get(preview::list_handler),
        )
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
            "/api/v1/providers/:provider_id/connect",
            post(provider_jobs::connect_provider_handler),
        )
        .route(
            "/api/v1/providers/:provider_id/job",
            get(provider_jobs::get_provider_job_handler)
                .delete(provider_jobs::cancel_provider_job_handler),
        )
        .route(
            "/api/v1/providers/:provider_id/job/answer",
            post(provider_jobs::answer_provider_job_handler),
        )
        .route(
            "/api/v1/providers/:provider_id/api-key",
            post(set_provider_api_key_handler).delete(delete_provider_api_key_handler),
        )
        .route(
            "/api/v1/providers/:provider_id/history",
            axum::routing::delete(delete_provider_history_handler),
        )
        .route(
            "/api/v1/folders",
            get(list_folders_handler).post(create_folder_handler),
        )
        .route(
            "/api/v1/folders/:folder_name",
            axum::routing::delete(remove_folder_handler),
        )
        .route(
            "/api/v1/fs/discover-projects",
            get(local_folders::projects_handler),
        )
        .route("/api/v1/fs/folder", get(local_folders::folder_handler))
        .route("/api/v1/files", get(project_files::handler))
        .route("/api/v1/search", get(message_search::handler))
        .route(
            "/api/v1/connections",
            get(get_connections_handler).put(put_connection_handler),
        )
        .route("/api/v1/route/preview", post(route_preview_handler))
        .route(
            "/api/v1/computers",
            get(computers::list_handler).post(computers::connect_handler),
        )
        .route(
            "/api/v1/computers/:host",
            axum::routing::delete(computers::disconnect_handler),
        )
        .route(
            "/api/v1/computers/:host/check",
            post(computers::check_handler),
        )
        .route(
            "/api/v1/computers/:host/folders",
            get(computers::folders_handler),
        )
        .route(
            "/api/v1/computers/:host/sessions",
            get(computers::sessions_handler),
        )
        .route(
            "/api/v1/computers/:host/sessions/open",
            post(computers::open_session_handler),
        )
        .route("/api/v1/computer-sign-ins", post(sign_ins::begin_handler))
        .route(
            "/api/v1/computer-sign-ins/:id",
            get(sign_ins::look_handler)
                .post(sign_ins::answer_handler)
                .delete(sign_ins::end_handler),
        )
        .route("/api/v1/devsly/status", get(devsly_status_handler))
        .route(
            "/api/v1/devsly/key",
            put(devsly_set_key_handler).delete(devsly_clear_key_handler),
        )
        .route("/api/v1/approvals", get(agent_turns::all_approvals_handler))
        .route(
            "/api/v1/threads/:thread_id/approvals",
            get(agent_turns::list_approvals_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/approvals/:approval_id",
            post(agent_turns::decide_approval_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/background/:task_id/stop",
            post(background_work::stop_handler),
        )
        .route("/api/v1/agent-sessions", get(agent_sessions::list_handler))
        .route(
            "/api/v1/agent-sessions/open",
            post(agent_sessions::open_handler),
        )
        .route("/api/v1/pins", post(pins::pin_handler))
        .route("/api/v1/remote/status", get(cloud::remote_status_handler))
        .route(
            "/api/v1/remote/codex/threads",
            post(cloud::create_codex_thread_handler),
        )
        .route(
            "/api/v1/remote/sessions",
            get(remote_sessions::list_handler),
        )
        .route(
            "/api/v1/remote/claude/open",
            post(remote_sessions::open_handler),
        )
        .route(
            "/api/v1/remote/claude/threads/:thread_id/refresh",
            post(remote_sessions::refresh_handler),
        )
        .route("/api/v1/devsly/lookup", post(devsly_lookup_handler))
        .route("/api/v1/devsly/skills", get(devsly_skills_handler))
        .route("/api/v1/skills/inspect", post(skill_inspect_handler))
        .route("/api/v1/skills/install", post(skill_install_handler))
        .route("/api/v1/skills/installed", get(skills_installed_handler))
        .route("/api/v1/compress/preview", get(compress_preview_handler))
        .route("/api/v1/tokens", get(token_use::report))
        .route("/api/v1/threads/:thread_id/tokens", get(token_use::of_chat))
        .route("/api/v1/workflows/default", get(default_workflow_handler))
        .route("/api/v1/workflows/compile", post(compile_workflow_handler))
        .route(
            "/api/v1/external-sessions/scan",
            post(scan_external_sessions_handler),
        )
        .route(
            "/api/v1/external-sessions/import-raw",
            post(import_raw_external_session_handler)
                .layer(axum::extract::DefaultBodyLimit::max(IMPORT_RAW_MAX_BYTES)),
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
            get(get_thread_detail_handler)
                .patch(change_thread_handler)
                .delete(delete_thread_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/messages",
            post(post_thread_message_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/cancel",
            post(cancel_thread_turn_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/queue/:queue_id/now",
            post(send_waiting_now_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/compact",
            post(compact_thread_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/terminal",
            get(get_thread_terminal_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/terminal/exec",
            post(exec_thread_terminal_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/terminal/kill",
            post(kill_thread_terminal_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/terminal/clear",
            post(clear_thread_terminal_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/terminal/shell",
            post(set_thread_terminal_shell_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/handoff",
            post(handoff_thread_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/pictures",
            post(pictures::add).layer(axum::extract::DefaultBodyLimit::max(pictures::MAX_BYTES)),
        )
        .route(
            "/api/v1/threads/:thread_id/pictures/:name",
            get(pictures::show),
        )
        .route(
            "/api/v1/threads/:thread_id/changes",
            get(changes::list_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/changes/file",
            get(changes::file_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/restore",
            get(restore::plan_handler).post(restore::restore_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/copy",
            get(project_copies::shown_handler).post(project_copies::make_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/copy/back",
            post(project_copies::back_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/copy/plan",
            get(project_copies::plan_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/copy/add",
            post(project_copies::add_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/copy/join",
            post(project_copies::join_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/copy/remove",
            post(project_copies::remove_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/messages/:message_id/correct",
            get(corrections::open_handler).post(corrections::correct_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/versions/:version_id",
            get(corrections::version_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/versions/:version_id/use",
            post(corrections::use_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/steps",
            get(step_log::list_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/steps/:task/:seq",
            get(step_log::step_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/tasks",
            post(add_thread_task_handler),
        )
        .route(
            "/api/v1/threads/:thread_id/tasks/clear",
            post(clear_thread_tasks_handler),
        )
        .route(
            "/api/v1/tasks/:task_id",
            patch(patch_task_status_handler).delete(delete_task_handler),
        )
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
        .route("/api/v1/desktop/activate", post(desktop_activate_handler))
        .route(
            "/api/v1/web",
            get(web::report_handler).post(web::change_handler),
        )
        .route("/ws/client", get(ws_client_upgrade))
        .route("/ws/agent", get(ws_agent_upgrade))
        .layer(axum::extract::DefaultBodyLimit::max(
            DEFAULT_BODY_LIMIT_BYTES,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            repeats::once,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            security_middleware,
        ))
        .with_state(state)
}

/// Content-Security-Policy for the embedded studio. Everything is served from
/// the local daemon itself; no third-party origin is ever contacted by the UI.
const STUDIO_CSP: &str =
    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob:; font-src 'self' data:; \
connect-src 'self' ws://127.0.0.1:* ws://localhost:*; \
frame-src 'self' http://localhost:* http://127.0.0.1:* https://localhost:*; \
object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// The same for a browser elsewhere. `ws:` and the addresses of this computer mean nothing there, and
/// older versions of Safari do not count the WebSocket as a part of the page.
fn far_csp(origin: &str) -> String {
    let socket = origin.replacen("https://", "wss://", 1);
    STUDIO_CSP
        .replace("ws://127.0.0.1:* ws://localhost:*", &socket)
        .replace(
            " http://localhost:* http://127.0.0.1:* https://localhost:*",
            "",
        )
}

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

/// Somebody opens the page of Mirk in a tab of its own, for example with a link in a chat or in a
/// mail. The website with the link sees nothing of it, and the page alone changes nothing.
fn is_visit(req: &axum::extract::Request) -> bool {
    let says = |name: &str, value: &str| req.headers().get(name).is_some_and(|it| it == value);
    req.method() == axum::http::Method::GET
        && req.uri().path() == "/"
        && says("sec-fetch-mode", "navigate")
        && says("sec-fetch-dest", "document")
}

/// Largest request body accepted by any route except the Claude export upload.
const DEFAULT_BODY_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// Routes under these prefixes require the daemon token. Static studio assets and a
/// minimal `/health` stay public so the page can load and clients can probe liveness.
fn path_requires_auth(path: &str) -> bool {
    path.starts_with("/api/") || path.starts_with("/ws/")
}

/// Per-request wall-clock budget. Chat turns, installers, probes and imports legitimately
/// run for minutes; everything else must answer quickly.
fn request_timeout(path: &str) -> Duration {
    // A chat turn answers when it is finished. The provider limits and Stop end it, not this.
    if (path.starts_with("/api/v1/threads/") && path.ends_with("/messages"))
        || path.ends_with("/handoff")
    {
        return Duration::from_secs(6 * 60 * 60);
    }
    let long = path.starts_with("/api/v1/providers")
        || path.starts_with("/api/v1/import/")
        || path.starts_with("/api/v1/external-sessions")
        || path.starts_with("/api/v1/models/sync")
        || path == "/api/v1/agent-sessions/open"
        || path == "/api/v1/web"
        || path.starts_with("/api/v1/remote/claude/")
        // Git reads all files of the project for these, and deleting a chat may need that too.
        || path.strip_prefix("/api/v1/threads/").is_some_and(|rest| {
            let mut rest = rest.split('/').skip(1);
            matches!(rest.next(), None | Some("copy" | "restore" | "versions" | "messages"))
        })
        || path.ends_with("/open-in-claude");
    if long {
        Duration::from_secs(20 * 60)
    } else if path.starts_with("/ws/") {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(120)
    }
}

fn json_error(status: StatusCode, message: &str) -> axum::response::Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// Logs the real error and hands the client a generic message (no SQL / path leaks).
fn internal_error(context: &str, err: &dyn std::fmt::Display) -> axum::response::Response {
    warn!("{context}: {err}");
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("{context} failed (see daemon log)"),
    )
}

#[derive(serde::Deserialize)]
struct DesktopActivateBody {
    action: String,
}

/// A second start of the desktop app calls this to bring the first window forward.
/// 204 = the window was told, 409 = no window (yet), 400 = unknown action.
async fn desktop_activate_handler(
    State(state): State<AppState>,
    Json(body): Json<DesktopActivateBody>,
) -> axum::response::Response {
    if !matches!(body.action.as_str(), "open" | "new_chat" | "quit") {
        return json_error(StatusCode::BAD_REQUEST, "Unknown desktop action");
    }
    match &state.desktop_hook {
        Some(tell) if tell(&body.action) => StatusCode::NO_CONTENT.into_response(),
        _ => json_error(StatusCode::CONFLICT, "No Mirk window is open"),
    }
}

/// Outer middleware: all checks, then the security headers on whatever comes out.
async fn security_middleware(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let far = req.extensions().get::<web::ViaDoor>();
    let far = far.map(|via| Arc::clone(&via.origin));
    // Nothing below this address may ever be a page of Mirk, whatever is asked for there.
    let shown = req.uri().path().starts_with(preview::PREFIX).then(|| {
        let host = req.headers().get(header::HOST);
        let host = host.and_then(|host| host.to_str().ok());
        let near = host.filter(|host| is_loopback_host(host));
        let near = near.map(|host| format!("http://{host}"));
        let origin = far.as_deref().map(str::to_string).or(near);
        (req.uri().path().to_string(), origin)
    });
    let mut res = gate_request(state, req, next).await;
    let h = res.headers_mut();
    if let Some((path, origin)) = shown {
        preview::protect(h, &path, origin.as_deref(), far.is_some());
        return res;
    }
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
    let far_policy = far.and_then(|origin| far_csp(&origin).parse().ok());
    if let Some(policy) = far_policy {
        h.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    res
}

async fn gate_request(
    state: AppState,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let path = req.uri().path().to_string();
    let is_shown = req.method() == axum::http::Method::GET && state.previews.knows(&path);
    // The door has made these checks in its own way: who came through it is not local.
    let via = req.extensions().get::<web::ViaDoor>();
    let is_signed_in = via.map(|via| via.is_signed_in);

    // 1. Browser protections (DNS rebinding / cross-site) for the local daemon.
    if state.mode == DaemonMode::Local && is_signed_in.is_none() {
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
            // A page that is shown has an origin of its own, so its files are asked for from
            // elsewhere. Who asks knows the ticket.
            Ok((host, _, _)) if is_shown => local_request_allowed(host.as_deref(), None, None),
            Ok((host, origin, _)) if is_visit(&req) => {
                local_request_allowed(host.as_deref(), origin.as_deref(), None)
            }
            Ok((host, origin, site)) => {
                local_request_allowed(host.as_deref(), origin.as_deref(), site.as_deref())
            }
            Err(()) => false,
        };
        if !allowed {
            warn!(
                path = %path,
                peer = ?peer,
                "blocked non-local request to the Mirk daemon"
            );
            return json_error(
                StatusCode::FORBIDDEN,
                "Forbidden: Mirk only accepts requests from its own local app.",
            );
        }
    }

    let is_allowed = match is_signed_in {
        Some(is_signed_in) => is_signed_in,
        None => state.request_authorized(req.headers()),
    };
    // Everybody on this computer has the same address. None of them may keep its owner from closing
    // the page that is open to the internet.
    let is_about_the_door = is_signed_in.is_none() && is_allowed && path == "/api/v1/web";

    // 2. Per-client request budget (also locks out clients that keep failing auth). A page that is
    // shown may load what it likes: it must not take the budget of Mirk's own page.
    if let Some(peer) = peer.filter(|_| !is_shown && !is_about_the_door) {
        if let Err(retry_after) = state.limiter.check(peer.ip()) {
            let mut res = json_error(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
            if let Ok(v) = header::HeaderValue::from_str(&retry_after.to_string()) {
                res.headers_mut().insert(header::RETRY_AFTER, v);
            }
            return res;
        }
    }

    // 3. Authentication.
    if path_requires_auth(&path) && !is_allowed {
        if let Some(peer) = peer {
            state.limiter.record_auth_failure(peer.ip());
        }
        warn!(path = %path, peer = ?peer, "rejected unauthenticated request");
        let mut res = json_error(
            StatusCode::UNAUTHORIZED,
            "Unauthorized: a valid Mirk access token is required",
        );
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return res;
    }

    // 4. Concurrency cap, 5. wall-clock timeout, 6. panic isolation.
    let Ok(_permit) = state.in_flight.clone().try_acquire_owned() else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "Server is busy");
    };
    let work = std::panic::AssertUnwindSafe(next.run(req)).catch_unwind();
    match tokio::time::timeout(request_timeout(&path), work).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => {
            warn!(path = %path, "request handler panicked");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
        }
        Err(_) => json_error(StatusCode::GATEWAY_TIMEOUT, "The request timed out"),
    }
}

/// Refuses to expose an unauthenticated-by-design local daemon to the network.
/// Only hub mode (token mandatory) may listen on a non-loopback address.
pub fn validate_bind(mode: DaemonMode, addr: SocketAddr) -> Result<()> {
    if !addr.ip().is_loopback() && mode != DaemonMode::Hub {
        anyhow::bail!(
            "Refusing to bind {addr}: local mode only listens on loopback addresses. \
Use `--mode hub` (token authentication is mandatory there) to serve other machines."
        );
    }
    Ok(())
}

/// Resolves on SIGINT or SIGTERM (Ctrl+C on Windows).
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

/// Starts the daemon; it runs until the task is aborted or [`AppState::request_shutdown`].
pub async fn spawn_server(
    bind_addr: SocketAddr,
    state: AppState,
) -> Result<(SocketAddr, tokio::task::JoinHandle<Result<()>>)> {
    spawn_server_with_shutdown(bind_addr, state, std::future::pending::<()>()).await
}

/// Starts the daemon with graceful shutdown: when `shutdown` resolves (or
/// [`AppState::request_shutdown`] is called) new connections stop, WebSockets are
/// closed and in-flight requests get 10 s to finish. The returned task resolves
/// afterwards, at which point the caller drops its `AppState`/store handles, which
/// closes SQLite and folds the WAL file back into the database.
pub async fn spawn_server_with_shutdown<F>(
    bind_addr: SocketAddr,
    state: AppState,
    shutdown: F,
) -> Result<(SocketAddr, tokio::task::JoinHandle<Result<()>>)>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    validate_bind(state.mode, bind_addr)?;
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let app = build_router(state.clone());
    if let Some(web) = &state.web {
        let previews = Arc::clone(&state.previews);
        web.start(app.clone(), previews, state.shutdown_tx.subscribe());
    }
    // Startup model discovery (background) + daily prune of long-unseen models.
    state.spawn_discovery_maintenance();
    state.spawn_tool_setup();
    let recovered = state.store.recover_interrupted_sessions_on_boot()?;
    if recovered > 0 {
        info!("mirkd boot recovery unlocked {recovered} interrupted session(s)");
    }
    state.settle_file_writes();
    state.settle_cloud_runs();
    let copies = state.clone();
    drop(tokio::spawn(async move {
        if let Err(err) = copies.tidy_copies().await {
            warn!("tidying the copies of projects failed: {err:#}");
        }
    }));
    state.follow_background_work();
    state.import_history_without_a_page();
    let tidied = state.clone();
    drop(tokio::task::spawn_blocking(move || {
        if let Err(err) = tidied.tidy_pictures() {
            warn!("tidying the pictures failed: {err:#}");
        }
        if let Err(err) = tidied.tidy_changes() {
            warn!("tidying the copies of changed files failed: {err:#}");
        }
    }));
    let mut watcher = state.shutdown_tx.subscribe();
    let mut watcher_graceful = state.shutdown_tx.subscribe();
    let trigger = state.clone();
    let turns = Arc::clone(&state.agent_turns);
    let handle = tokio::spawn(async move {
        let graceful = async move {
            tokio::select! {
                _ = shutdown => {},
                _ = watcher_graceful.wait_for(|stop| *stop) => {},
            }
            trigger.request_shutdown();
            // Answers open questions with "deny" and ends the requests that wait for an answer.
            tokio::spawn(async move { trigger.agent_turns.stop_all().await });
        };
        let serve = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(graceful);
        let drain_deadline = async move {
            let _ = watcher.wait_for(|stop| *stop).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        };
        tokio::select! {
            r = serve => r?,
            _ = drain_deadline => warn!("graceful shutdown timed out; closing remaining connections"),
        }
        turns.stop_all().await;
        info!("mirkd stopped");
        Ok(())
    });
    Ok((local_addr, handle))
}

const NO_STORE: &str = "no-store, no-cache, must-revalidate";

async fn studio_index_handler(
    far: Option<Extension<web::ViaDoor>>,
    asked: HeaderMap,
) -> axum::response::Response {
    static PACKED: std::sync::OnceLock<Packed> = std::sync::OnceLock::new();
    let html = || {
        let ver = env!("CARGO_PKG_VERSION");
        STUDIO_INDEX_HTML
            .replace(
                "href=\"/styles.css\"",
                &format!("href=\"/styles.css?v={ver}\""),
            )
            .replace("src=\"/app.js\"", &format!("src=\"/app.js?v={ver}\""))
    };
    let kind = "text/html; charset=utf-8";
    if far.is_some() {
        return send_far(&PACKED, &asked, kind, html);
    }
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, NO_STORE),
    ];
    (headers, html()).into_response()
}

/// A large part of the page, packed for browsers that are far away.
struct Packed {
    mark: String,
    gzip: Vec<u8>,
}

impl Packed {
    fn of(text: &str) -> std::io::Result<Self> {
        use std::io::Write;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gzip.write_all(text.as_bytes())?;
        let mark: String = Sha256::digest(text)[..12]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            mark: format!("\"{mark}\""),
            gzip: gzip.finish()?,
        })
    }
}

/// Sends it packed, and only when the browser does not have it yet.
fn send_far(
    kept: &std::sync::OnceLock<Packed>,
    asked: &HeaderMap,
    kind: &'static str,
    text: impl Fn() -> String,
) -> axum::response::Response {
    let has = |name: header::HeaderName, part: &str| {
        let value = asked.get(name).and_then(|value| value.to_str().ok());
        value.is_some_and(|value| value.contains(part))
    };
    if kept.get().is_none() {
        if let Ok(packed) = Packed::of(&text()) {
            let _ = kept.set(packed);
        }
    }
    let Some(packed) = kept.get().filter(|_| has(header::ACCEPT_ENCODING, "gzip")) else {
        let headers = [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, NO_STORE),
        ];
        return (headers, text()).into_response();
    };
    let headers = [
        (header::CONTENT_TYPE, kind),
        // It may be kept, but not used before asking.
        (header::CACHE_CONTROL, "private, no-cache"),
        (header::ETAG, packed.mark.as_str()),
        (header::VARY, "accept-encoding"),
    ];
    if has(header::IF_NONE_MATCH, &packed.mark) {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    let gzip = [(header::CONTENT_ENCODING, "gzip")];
    (headers, gzip, packed.gzip.clone()).into_response()
}

async fn studio_css_handler(
    far: Option<Extension<web::ViaDoor>>,
    asked: HeaderMap,
) -> axum::response::Response {
    static PACKED: std::sync::OnceLock<Packed> = std::sync::OnceLock::new();
    if far.is_some() {
        return send_far(&PACKED, &asked, "text/css; charset=utf-8", || {
            STUDIO_STYLES_CSS.to_string()
        });
    }
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        STUDIO_STYLES_CSS,
    )
        .into_response()
}

async fn studio_start_handler() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        STUDIO_START_JS,
    )
}

/// Client-side glue injected in front of the studio script. It is the "same origin" token
/// flow: the page that the daemon itself serves receives the daemon token (local mode only, and only
/// for its own user; everybody else is asked for it) and attaches it to same-origin
/// `fetch`/`WebSocket` traffic. It also supplies the single-use approval nonce for approve clicks.
/// (Provider install / sign-in never asks for confirmation: it is a feature of the local app.)
const STUDIO_AUTH_SHIM: &str = r##"(function () {
  "use strict";
  var EMBEDDED_TOKEN = __MIRK_TOKEN__;
  // This browser is not on the computer of Mirk. It signed in with the password.
  var IS_WEB = __MIRK_IS_WEB__;
  window.MIRK_WEB = IS_WEB;
  var nativeFetch = window.fetch.bind(window);
  var NativeWebSocket = window.WebSocket;
  var asked = false;
  function sameOrigin(u) {
    try { return new URL(u, window.location.href).origin === window.location.origin; }
    catch (e) { return false; }
  }
  function signInAgain() { window.location.replace("/sign-in"); }
  function token() {
    if (EMBEDDED_TOKEN) return EMBEDDED_TOKEN;
    try {
      if (IS_WEB) {
        var key = window.localStorage.getItem("mirk_web_key") || "";
        if (!key) signInAgain();
        return key;
      }
      var t = window.localStorage.getItem("mirk_token");
      if (!t && !asked) {
        asked = true;
        t = (window.prompt(__MIRK_QUESTION__) || "").trim();
        if (t) window.localStorage.setItem("mirk_token", t);
      }
      return t || "";
    } catch (e) { return ""; }
  }
  function forgetToken() {
    if (EMBEDDED_TOKEN || IS_WEB) return;
    asked = false;
    try { window.localStorage.removeItem("mirk_token"); } catch (e) {}
  }
  window.fetch = async function (input, init) {
    if (typeof input !== "string" || !sameOrigin(input)) return nativeFetch(input, init);
    var url = new URL(input, window.location.href);
    var opts = Object.assign({}, init || {});
    var headers = new Headers(opts.headers || {});
    var method = String(opts.method || "GET").toUpperCase();
    var t = token();
    if (t) headers.set("Authorization", "Bearer " + t);
    var m;
    m = url.pathname.match(/^\/api\/v1\/sessions\/([^/]+)\/events$/);
    if (method === "POST" && m && typeof opts.body === "string") {
      try {
        var evt = JSON.parse(opts.body);
        if (evt && evt.type === "approve_action" && !evt.nonce) {
          var sr = await nativeFetch("/api/v1/sessions/" + m[1], { headers: { Authorization: "Bearer " + t } });
          if (sr.ok) {
            var sj = await sr.json();
            if (sj.approval_nonce) { evt.nonce = sj.approval_nonce; opts.body = JSON.stringify(evt); }
          }
        }
      } catch (e) {}
    }
    opts.headers = headers;
    var res = await nativeFetch(input, opts);
    if (res.status === 401) forgetToken();
    if (IS_WEB && res.headers.get("x-mirk-sign-in")) signInAgain();
    return res;
  };
  function MirkWebSocket(url, protocols) {
    var protos = protocols === undefined ? [] : Array.isArray(protocols) ? protocols.slice() : [protocols];
    if (sameOrigin(String(url).replace(/^ws/, "http"))) {
      var t = token();
      if (t) protos.push("mirk.token." + t);
    }
    var socket = protos.length ? new NativeWebSocket(url, protos) : new NativeWebSocket(url);
    if (IS_WEB) {
      // A socket that is refused does not say why. An ordinary request does.
      var hasOpened = false;
      socket.addEventListener("open", function () { hasOpened = true; });
      socket.addEventListener("close", function () {
        if (!hasOpened) window.fetch("/api/v1/web").catch(function () {});
      });
    }
    return socket;
  }
  MirkWebSocket.prototype = NativeWebSocket.prototype;
  ["CONNECTING", "OPEN", "CLOSING", "CLOSED"].forEach(function (k) { MirkWebSocket[k] = NativeWebSocket[k]; });
  window.WebSocket = MirkWebSocket;
})();
"##;

/// What the page asks a person for whom it has no token.
fn token_question(mode: DaemonMode) -> String {
    if mode == DaemonMode::Hub {
        return "Mirk hub access token:".into();
    }
    let file = default_token_path();
    let file = file.display();
    format!("Mirk could not see that this is you, so it asks for its key. To see the key, run this on the computer with Mirk, with sudo if Mirk runs as root:\n\ncat {file}")
}

/// The script of the page, with the token if the page may have it.
fn studio_js(mode: DaemonMode, token: Option<&str>, is_web: bool) -> String {
    // Who came with the password is never asked for the token, and needs no path of this computer.
    let question = if is_web {
        String::new()
    } else {
        token_question(mode)
    };
    let shim = STUDIO_AUTH_SHIM
        .replace("__MIRK_TOKEN__", &serde_json::json!(token).to_string())
        .replace("__MIRK_IS_WEB__", if is_web { "true" } else { "false" })
        .replace(
            "__MIRK_QUESTION__",
            &serde_json::json!(question).to_string(),
        );
    format!("{shim}\n{STUDIO_APP_JS}")
}

async fn studio_js_handler(
    State(state): State<AppState>,
    far: Option<Extension<web::ViaDoor>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    asked: HeaderMap,
) -> axum::response::Response {
    static PACKED: std::sync::OnceLock<Packed> = std::sync::OnceLock::new();
    if far.is_some() {
        let kind = "application/javascript; charset=utf-8";
        return send_far(&PACKED, &asked, kind, || studio_js(state.mode, None, true));
    }
    // Only the loopback-only local daemon may hand its token to the page it serves.
    let may_have = state.mode == DaemonMode::Local && visitor::may_have_token(peer, &asked).await;
    let token = may_have.then(|| state.auth_token());
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        studio_js(state.mode, token, false),
    )
        .into_response()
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
    // Only a binary that ships next to the daemon is ever served (never a CWD-relative path).
    let candidates: Vec<PathBuf> = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .map(|dir| vec![dir.join("Mirk-Studio.exe")])
        .unwrap_or_default();
    for p in candidates {
        if let Ok(bytes) = tokio::fs::read(&p).await {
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
    /// For a newer Mirk that takes the place of this one.
    pid: u32,
    mode: DaemonMode,
    min_arbiter_score: f64,
    /// A request with an id runs once, see [`repeats`].
    request_ids: bool,
    connected_agents: Vec<ConnectedAgentInfo>,
}

async fn health_handler(State(state): State<AppState>, headers: HeaderMap) -> Json<HealthResponse> {
    // Liveness is public; the machine inventory of connected agents is not.
    let connected_agents = if state.headers_authorized(&headers) {
        state.connected_agents()
    } else {
        Vec::new()
    };
    Json(HealthResponse {
        status: "ok",
        app: "mirk",
        version: env!("CARGO_PKG_VERSION"),
        pid: std::process::id(),
        mode: state.mode,
        min_arbiter_score: MIN_ARBITER_SCORE,
        request_ids: true,
        connected_agents,
    })
}

/// Everything the studio needs after a provider changed: without `model_state` it would go on
/// showing the models as they were before.
async fn provider_change_json(state: &AppState) -> serde_json::Map<String, serde_json::Value> {
    let refreshed = state.refresh_providers_cached().await;
    let usage = state.cached_usage();
    let model_status = state.model_limit_status(&refreshed.reports);
    let body = serde_json::json!({
        "providers": refreshed.details,
        "active_models": refreshed.active_models,
        "model_state": state.model_state_json(),
        "usage": usage,
        "model_status": model_status,
        // Chat history is read in the background; kept for clients that look at this field.
        "imported_sessions": 0,
        "tool_setup": state.tool_setup.json(),
        "connecting": state.connecting(),
    });
    match body {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    }
}

#[derive(Deserialize)]
struct ProvidersQuery {
    /// 1 = only the last known list, without a new check (sent after `ProvidersUpdated`).
    known: Option<u8>,
}

async fn get_providers_handler(
    State(state): State<AppState>,
    Query(q): Query<ProvidersQuery>,
) -> impl IntoResponse {
    let known = (q.known == Some(1))
        .then(|| state.known_provider_list())
        .flatten();
    let list = match known {
        Some(list) => Some(list),
        None => state.provider_list().await,
    };
    let empty = Vec::new();
    let reports = list.as_ref().map_or(&empty, |l| &l.reports);
    let benchlm_catalog = state
        .benchlm_reference
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    let usage = state.cached_usage();
    let model_status = state.model_limit_status(reports);
    (
        StatusCode::OK,
        Json(serde_json::json!({
            // The very first check of this computer still runs: nothing is known yet.
            "checking": list.is_none(),
            "providers": list.as_ref().map(|l| l.details.as_slice()).unwrap_or_default(),
            "active_models": list.as_ref().map(|l| l.active_models.as_slice()).unwrap_or_default(),
            "benchlm_catalog": benchlm_catalog,
            "model_state": state.model_state_json(),
            "usage": usage,
            "model_status": model_status,
            "tool_setup": state.tool_setup.json(),
            "connecting": state.connecting(),
        })),
    )
}

async fn probe_providers_handler(State(state): State<AppState>) -> impl IntoResponse {
    // Also re-scan the local agent transcripts whenever the user verifies SDK connections
    let imported_sessions = state.import_history(ImportScope::default()).await.changed();
    // Explicit user action: force live discovery (the bridge rate-limits it to 1 per 10 s).
    let refreshed = state.refresh_providers_forced().await;
    let discovery = discovery_summary(&refreshed.reports);
    if state.discovery.creds_override.is_none() {
        // "Verify" also asks whether a limit is over, and only the tools themselves know.
        mirk_bridge::try_claude_again();
        for tool in AgentKind::ALL.map(AgentKind::tool) {
            state.forget_refusals(tool.provider());
        }
        state
            .refresh_and_broadcast_usage(&refreshed.reports, true)
            .await;
        state.look_at_limits(&refreshed.reports, LimitQuestion::Now);
    }
    let usage = state.cached_usage();
    let model_status = state.model_limit_status(&refreshed.reports);
    let (providers, active_models) = (refreshed.details, refreshed.active_models);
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
            "discovery": discovery,
            "model_state": state.model_state_json(),
            "imported_sessions": imported_sessions,
            "usage": usage,
            "model_status": model_status,
        })),
    )
}

#[derive(Deserialize)]
struct SetProviderApiKeyBody {
    api_key: String,
    #[serde(default)]
    base_url: Option<String>,
}

async fn set_provider_api_key_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<SetProviderApiKeyBody>,
) -> impl IntoResponse {
    let Some(pid) = ProviderId::from_slug(&provider_id) else {
        return json_error(StatusCode::BAD_REQUEST, "Unknown provider id");
    };
    let clean_key = match validate_api_key_input(&body.api_key) {
        Ok(k) => k,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, &err.to_string()),
    };

    let mut balance_usd: Option<f64> = None;
    let mut prefix = masked_key_prefix(&clean_key);
    if pid == ProviderId::MorseApi {
        let current_creds = state.discovery.creds();
        let base = normalize_morse_base_url(
            body.base_url
                .as_deref()
                .or(current_creds.morse_base_url.as_deref()),
        );
        match verify_morse_api_key(&base, &clean_key).await {
            Ok(ver) => {
                prefix = ver.prefix;
                balance_usd = ver.balance_usd;
            }
            Err(err) => {
                return json_error(StatusCode::UNAUTHORIZED, &err.to_string());
            }
        }
    }

    let home = state.discovery.home();
    if let Err(err) = save_provider_api_key(&home, pid, &clean_key, body.base_url.as_deref()) {
        return internal_error("Saving the API key", &err);
    }
    if let Err(err) = state.store.set_provider_enabled(pid.as_str(), true) {
        return internal_error("Enabling the provider", &err);
    }
    // Clear any prior runtime exhaustion for this provider when a fresh key is saved.
    state.forget_refusals(pid);

    info!(
        target: "mirk::audit",
        "provider api key configured: provider={} prefix={prefix}",
        pid.as_str()
    );

    let refreshed = state.refresh_provider_system_forced(pid).await;
    if state.discovery.creds_override.is_none() {
        state
            .refresh_and_broadcast_usage(&refreshed.reports, true)
            .await;
    }
    let usage = state.cached_usage();
    let model_status = state.model_limit_status(&refreshed.reports);
    let benchlm_catalog = state
        .benchlm_reference
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    let model_count = refreshed
        .reports
        .iter()
        .find(|r| r.provider_id == pid)
        .map(|r| r.models.len())
        .unwrap_or(0);
    let bal_note = balance_usd
        .map(|b| format!(" · Balance ${b:.2}"))
        .unwrap_or_default();
    let message = format!(
        "Connected · {} ({prefix}) · {model_count} models ready{bal_note}.",
        pid.company_name()
    );

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "message": message,
            "prefix": prefix,
            "balance_usd": balance_usd,
            "providers": refreshed.details,
            "active_models": refreshed.active_models,
            "benchlm_catalog": benchlm_catalog,
            "model_state": state.model_state_json(),
            "usage": usage,
            "model_status": model_status,
        })),
    )
        .into_response()
}

async fn delete_provider_api_key_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let Some(pid) = ProviderId::from_slug(&provider_id) else {
        return json_error(StatusCode::BAD_REQUEST, "Unknown provider id");
    };
    let home = state.discovery.home();
    if let Err(err) = clear_provider_api_key(&home, pid) {
        return internal_error("Removing the API key", &err);
    }
    let _ = state.store.set_provider_enabled(pid.as_str(), false);
    info!(
        target: "mirk::audit",
        "provider api key removed: provider={}",
        pid.as_str()
    );
    let refreshed = state.refresh_providers_cached().await;
    state.broadcast_usage_snapshot(&refreshed.reports);
    let usage = state.cached_usage();
    let model_status = state.model_limit_status(&refreshed.reports);
    let benchlm_catalog = state
        .benchlm_reference
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "providers": refreshed.details,
            "active_models": refreshed.active_models,
            "benchlm_catalog": benchlm_catalog,
            "model_state": state.model_state_json(),
            "usage": usage,
            "model_status": model_status,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct UsageQuery {
    force: Option<u8>,
    /// 1 = the person looks at the limits, so old ones are worth a question to the tools.
    look: Option<u8>,
}

async fn providers_usage_handler(
    State(state): State<AppState>,
    Query(q): Query<UsageQuery>,
) -> impl IntoResponse {
    let refreshed = state.provider_list_or_wait().await;
    let usage = state
        .refresh_and_broadcast_usage(&refreshed.reports, q.force.unwrap_or(0) == 1)
        .await;
    if q.look == Some(1) {
        state.look_at_limits(&refreshed.reports, LimitQuestion::Look);
    }
    let model_status = state.model_limit_status(&refreshed.reports);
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
    if let Err(err) = state.store.set_provider_enabled(pid.as_str(), body.enabled) {
        return internal_error("Updating the provider setting", &err);
    };
    // Disconnecting never touches chat history: only the enabled flag changes (the models
    // become unavailable on the next refresh). Deleting history is a separate, explicit call.
    // Switching on answers at once too: the studio then starts a history sync of its own.
    (StatusCode::OK, Json(provider_change_json(&state).await)).into_response()
}

/// Explicit, separate "also delete the imported chat history" action. The studio asks the
/// person to confirm before calling it; disconnecting a provider never does this.
async fn delete_provider_history_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let Some(pid) = ProviderId::from_slug(&provider_id) else {
        return json_error(StatusCode::BAD_REQUEST, "Unknown provider id");
    };
    // A turn still running in one of these chats would keep working for a chat that is gone.
    let chats = state.store.chats_by_sources(pid.history_sources());
    let mut chats = chats.unwrap_or_default();
    let keep = state.keep_work_in_copies(&chats).await;
    chats.retain(|(thread_id, _)| !keep.contains(thread_id));
    for (thread_id, session_id) in &chats {
        state.stop_running_turn(session_id, true);
        state.end_background_work(thread_id);
    }
    // Their transcripts were copied from other computers.
    let sources = pid.history_sources();
    let far = state.store.chats_of_computers(sources).unwrap_or_default();
    let copies = far.iter().flat_map(|t| state.copies_of(t)).collect();
    // What is read right now must not come back into the list afterwards.
    state.history.break_off();
    let deleted = {
        let _nothing_is_stored = state.history.storing();
        let store = &state.store;
        let deleted = store.delete_threads_by_sources_but(pid.history_sources(), &keep);
        if deleted.is_ok() {
            state.history.known.forget(Some(pid.history_sources()));
        }
        deleted
    };
    match deleted {
        Ok(n) => {
            state.forget_copies(copies);
            for (thread_id, _) in &chats {
                state.terminals.remove_thread(thread_id);
                state.forget_pictures(thread_id);
                state.forget_changes(thread_id);
            }
            let reader = state.clone();
            let _ = tokio::task::spawn_blocking(move || reader.save_known()).await;
            info!(
                target: "mirk::audit",
                "provider history deleted: provider={} threads={n}",
                pid.as_str()
            );
            (
                StatusCode::OK,
                Json(serde_json::json!({ "removed_threads": n, "kept_threads": keep.len() })),
            )
                .into_response()
        }
        Err(err) => internal_error("Deleting the imported history", &err),
    }
}

/// Shared gate of the install / sign-in endpoints. The one-click "Connect" flow is a feature
/// of the local app, so there is no confirmation dialog; instead these endpoints only run in
/// local mode, take a per-provider lock (a second request gets 409) and are audit-logged.
/// The package list is fixed in the bridge (a `ProviderId` maps to an official package), so
/// nothing a client sends ever reaches a command line.
/// Reinstalling a provider's CLI, or signing it in again, while that provider's own tool
/// (Claude Code / Claude desktop, Gemini CLI, Codex, Antigravity) is running would pull the
/// program out from under it or replace the credentials it is using. Mirk refuses both and
/// says what to close; a first install or first sign-in never disturbs anything and proceeds.
async fn disruption_refusal(pid: ProviderId, action: &str) -> Option<String> {
    let st = mirk_bridge::provider_auth_status(pid, false).await;
    let disruptive = match action {
        "install" => st.installed,
        _ => st.installed && st.state != mirk_bridge::AuthState::NotAuthenticated,
    };
    if !disruptive {
        return None;
    }
    let running =
        tokio::task::spawn_blocking(move || mirk_bridge::running_agents::running_agents(pid))
            .await
            .unwrap_or_default();
    if running.is_empty() {
        return None;
    }
    let mut names: Vec<String> = running.iter().map(|a| a.name.clone()).collect();
    names.sort();
    names.dedup();
    let what = if action == "install" {
        "reinstall"
    } else {
        "sign in again to"
    };
    info!(
        target: "mirk::audit",
        "provider {action} refused: provider={} running={}",
        pid.as_str(),
        names.join(",")
    );
    Some(format!(
        "{} is running on this computer ({}). Mirk won't {what} it while it runs, so your open session and its sign-in are left untouched. Close it first, then try again.",
        provider_jobs::provider_name(pid),
        names.join(", ")
    ))
}

async fn run_provider_setup(
    state: &AppState,
    headers: &HeaderMap,
    provider_id: &str,
    action: &'static str,
    how: mirk_bridge::LoginHow,
) -> Result<mirk_bridge::SdkActionDetail, axum::response::Response> {
    if state.mode != DaemonMode::Local {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Installing provider tools and signing in is only available in the local Mirk app.",
        ));
    }
    let Some(pid) = ProviderId::from_slug(provider_id) else {
        return Err(json_error(StatusCode::BAD_REQUEST, "Unknown provider id"));
    };
    let Some(_guard) = state.try_lock_provider_op(pid) else {
        return Err(json_error(
            StatusCode::CONFLICT,
            &format!(
                "Already working on {}: wait for it to finish.",
                pid.as_str()
            ),
        ));
    };
    // A replaced launcher (tests) touches no tool of this computer.
    if state.provider_runner.is_none() {
        if let Some(msg) = disruption_refusal(pid, action).await {
            return Err(json_error(StatusCode::CONFLICT, &msg));
        }
    }
    let origin = origin_from_headers(headers);
    info!(
        target: "mirk::audit",
        "provider {action} started: provider={} origin={origin:?} at={}",
        pid.as_str(),
        Utc::now().to_rfc3339()
    );
    let outcome = if action == "install" {
        state.run_install(pid).await
    } else {
        state.run_login(pid, how).await
    };
    info!(
        target: "mirk::audit",
        "provider {action} finished: provider={} ok={}",
        pid.as_str(),
        outcome.outcome.ok
    );
    Ok(outcome)
}

/// The answer of an install or sign-in step: its outcome plus the refreshed providers.
async fn provider_setup_response(
    state: &AppState,
    detail: &mirk_bridge::provider_setup::SdkActionDetail,
) -> axum::response::Response {
    let mut body = provider_change_json(state).await;
    body.insert("outcome".into(), serde_json::json!(detail.outcome));
    body.insert("next_step".into(), serde_json::json!(detail.next_step));
    body.insert(
        "awaiting_user".into(),
        serde_json::json!(detail.awaiting_user),
    );
    body.insert(
        "manual_command".into(),
        serde_json::json!(detail.manual_command),
    );
    body.insert("login_url".into(), serde_json::json!(detail.login_url));
    (StatusCode::OK, Json(body)).into_response()
}

async fn install_provider_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let how = mirk_bridge::LoginHow::default();
    let detail = match run_provider_setup(&state, &headers, &provider_id, "install", how).await {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    provider_setup_response(&state, &detail).await
}

async fn login_provider_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
    far: Option<Extension<web::ViaDoor>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let how = mirk_bridge::LoginHow {
        from_afar: far.is_some(),
        again: false,
    };
    let detail = match run_provider_setup(&state, &headers, &provider_id, "login", how).await {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    // A started sign-in is not a finished one: only record the choice to use the provider
    // here; `ready` still requires the provider to actually report as authenticated.
    if detail.outcome.ok {
        if let Some(pid) = ProviderId::from_slug(&provider_id) {
            let _ = state.store.set_provider_enabled(pid.as_str(), true);
            state.import_history_of(pid);
        }
    }
    provider_setup_response(&state, &detail).await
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
                computer: t.computer,
            });
        }
    }
    // The page has only the newest chats, and a project can have older ones.
    #[derive(Serialize)]
    struct Folder {
        #[serde(flatten)]
        project: mirk_store::ProjectFolderRecord,
        chat_count: usize,
        /// Its chats are archived, or shown with those of another project.
        is_put_away: bool,
        updated_at: Option<String>,
    }
    let mut chats = state.store.folder_chats().unwrap_or_default();
    let folders = folders.into_iter().map(|project| {
        let chats = chats.remove(&project.folder_name);
        let count = chats.as_ref().map(|chats| chats.count);
        Folder {
            project,
            chat_count: count.unwrap_or(0),
            is_put_away: count == Some(0),
            updated_at: chats.filter(|c| c.count > 0).map(|c| c.updated_at),
        }
    });
    let folders: Vec<_> = folders.collect();
    (
        StatusCode::OK,
        Json(serde_json::json!({ "folders": folders })),
    )
}

/// Takes a project off the sidebar. Files on disk are never touched, and a project that still
/// holds chats is refused, so this can never lose a conversation.
async fn remove_folder_handler(
    AxumPath(folder_name): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    match state.store.remove_empty_project_folder(&folder_name) {
        Ok(mirk_store::FolderRemoval::Removed) => (
            StatusCode::OK,
            Json(serde_json::json!({ "removed": folder_name })),
        )
            .into_response(),
        Ok(mirk_store::FolderRemoval::NotFound) => {
            json_error(StatusCode::NOT_FOUND, "No such project")
        }
        Ok(mirk_store::FolderRemoval::HasChats(n)) => json_error(
            StatusCode::CONFLICT,
            &format!(
                "This project still has {n} chat{}. Delete them first.",
                if n == 1 { "" } else { "s" }
            ),
        ),
        Err(err) => internal_error("Removing the project", &err),
    }
}

#[derive(Deserialize)]
struct CreateFolderBody {
    folder_name: Option<String>,
    working_dir: Option<String>,
    /// The other computer that has the folder.
    computer: Option<String>,
}

async fn create_folder_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateFolderBody>,
) -> impl IntoResponse {
    let working_dir = body
        .working_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(host) = &body.computer {
        return state.add_folder_there(host, working_dir.as_deref()).await;
    }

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

    if clean_name.chars().count() > 200 || clean_name.chars().any(char::is_control) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid folder name");
    }

    let resolved_dir = match working_dir {
        Some(ref wd) => match state.places.check(wd) {
            Ok(canon) => canon,
            Err(why) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("Invalid directory path: {why}"),
                );
            }
        },
        None => {
            let home = std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            // the name becomes a directory: it must be a single plain segment
            if clean_name.contains(['/', '\\']) || clean_name == "." || clean_name == ".." {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "Folder name must not contain path separators",
                );
            }
            let ws_dir = home.join(".mirk").join("workspaces").join(&clean_name);
            // Otherwise the folder is made, and then no chat can work in it.
            let is_refused = clean_name.contains(['<', '>', ':', '"', '|', '?', '*'])
                || paths::check_path_lexically(&ws_dir.to_string_lossy()).is_err();
            if cfg!(windows) && is_refused {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "Windows does not allow this name for a folder. Leave out < > : \" | ? * and a \
                     dot at the end. Names such as CON are taken by Windows itself.",
                );
            }
            if let Err(err) = std::fs::create_dir_all(&ws_dir) {
                return internal_error("Creating the project directory", &err);
            }
            ws_dir
        }
    };

    let dir = resolved_dir.to_string_lossy();
    let dir = paths::stored_dir_input(&dir);
    let clean_name = match state.store.list_project_folders() {
        Ok(projects) => name_for_project(&clean_name, &dir, &projects),
        Err(err) => return internal_error("Creating the folder", &err),
    };
    match state.store.attach_project_folder(&clean_name, &dir) {
        Ok(rec) => {
            state.copies_follow(&dir).await;
            (StatusCode::CREATED, Json(rec)).into_response()
        }
        Err(err) => internal_error("Creating the folder", &err),
    }
}

/// The name of the project in `dir`. Two folders can have the same name, and the chats of one must
/// not move to the other. A project whose folder is gone was moved, so its name is free.
fn name_for_project(name: &str, dir: &str, projects: &[mirk_store::ProjectFolderRecord]) -> String {
    let is_here = |known: &str| {
        let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        };
        same(Path::new(known), Path::new(dir))
    };
    let local = |p: &&mirk_store::ProjectFolderRecord| p.computer.is_none();
    let known = projects.iter().filter(local).find(|p| {
        let is_named = p.folder_name == name || p.folder_name.starts_with(&format!("{name} ("));
        is_named && p.working_dir.as_deref().is_some_and(is_here)
    });
    if let Some(known) = known {
        return known.folder_name.clone();
    }
    let is_taken = |name: &str| {
        projects.iter().any(|p| {
            let other = p.working_dir.as_deref().map(Path::new);
            p.folder_name == name && (p.computer.is_some() || other.is_some_and(Path::is_dir))
        })
    };
    if !is_taken(name) {
        return name.to_string();
    }
    let parent = Path::new(dir).parent().and_then(Path::file_name);
    let parent = parent.map(|parent| format!("{name} ({})", parent.to_string_lossy()));
    let numbered = (2..).map(|number| format!("{name} ({number})"));
    let mut names = parent.into_iter().chain(numbered);
    names
        .find(|name| !is_taken(name))
        .unwrap_or_else(|| name.to_string())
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
    /// The open chat: its length and its warm session count, as they do when the message is sent.
    #[serde(default)]
    thread_id: Option<String>,
    mode: Option<RoutingMode>,
    budget_usd: Option<f64>,
    model_override: Option<String>,
    effort_override: Option<EffortLevel>,
    #[serde(default)]
    arbiter_mode: Option<ArbiterMode>,
    #[serde(default)]
    token_saver: mirk_core::TokenSaver,
    #[serde(default)]
    permission_mode: Option<mirk_core::PermissionMode>,
    /// Only a plan is wanted, see [`planning`].
    #[serde(default)]
    plan_first: bool,
    /// `false` leaves the full model list out of the answer.
    include_models: Option<bool>,
}

async fn route_preview_handler(
    State(state): State<AppState>,
    Json(body): Json<RoutePreviewBody>,
) -> impl IntoResponse {
    let earlier = body
        .thread_id
        .as_deref()
        .and_then(|id| state.store.list_messages(id).ok())
        .unwrap_or_default();
    let context_tokens = context_of(&earlier);
    let thread = body
        .thread_id
        .as_deref()
        .and_then(|id| state.store.get_thread(id).ok().flatten());
    // The Judge is one of this computer.
    let here = state.clone();
    let state = match thread.as_ref().and_then(|t| t.computer.as_deref()) {
        Some(host) => match state.view_of(host).await {
            Ok(view) => view,
            Err(why) => return json_error(StatusCode::CONFLICT, &why.to_string()),
        },
        None => state,
    };
    let session_id = thread
        .as_ref()
        .map_or("preview", |thread| thread.session_id.as_str());
    let plans = body.plan_first;
    let mut ongoing = ongoing_task::look_at(&body.prompt, &earlier, context_tokens);
    if let Ok(mut aim) = planning::Aim::of(plans, None, &earlier) {
        aim.settle(&mut ongoing);
    }
    let ongoing_task::Ongoing {
        mut profile,
        kept,
        is_unanswered,
        stands_for,
        ..
    } = ongoing;
    let perm_mode = body
        .permission_mode
        .unwrap_or(mirk_core::PermissionMode::Ask);
    profile.requires_human_approval = !plans
        && (mirk_core::requires_approval_for_mode(&body.prompt, perm_mode)
            || (body.permission_mode == Some(mirk_core::PermissionMode::Ask)
                && mirk_core::asks_for_changes(&body.prompt)));
    let saver = body.token_saver;
    let mode = saver.routing_mode(body.mode);
    let budget = body.budget_usd.unwrap_or(CHAT_TURN_BUDGET_USD);
    let arb_mode = body.arbiter_mode.unwrap_or(ArbiterMode::Auto);

    // Asked at every pause in typing, so the last known list has to do. Only while nothing is known
    // at all, this waits for the first check.
    let list = match state.known_provider_list() {
        Some(list) => list,
        None => state.provider_list_or_wait().await,
    };
    let (providers, active_models) = (list.reports.clone(), list.active_models.clone());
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

    state.ensure_usage_warmed(&providers).await;
    let limit_status = state.model_limit_status(&providers);
    let is_exhausted = |slug: &str| limit_status.get(slug).map(|s| s.exhausted).unwrap_or(false);

    let is_pinned_override = body
        .model_override
        .as_deref()
        .is_some_and(|p| !p.is_empty() && p != "auto");

    let planners = planning::planners(&state.agent_turns, &providers, &active_models);
    let pinned = body.model_override.as_ref().filter(|_| is_pinned_override);
    // `true` while nothing is connected: that is another problem.
    let can_plan = match pinned {
        Some(slug) => planners.contains(slug),
        None => active_models.is_empty() || !planners.is_empty(),
    };

    let far_judges = match state.computer.is_some() && arb_mode != ArbiterMode::Off {
        true => Some(here.judges().await),
        false => None,
    };
    let (mut routing, decomposition) = if !active_models.is_empty() {
        // Enabled + available + router-runnable models; a pinned one is always included.
        let judge_pool_slugs = state.judge_slugs(&active_models, &is_exhausted);
        let mut allowed_slugs = state.chat_allowed_slugs(
            &active_models,
            body.model_override.as_deref(),
            &is_exhausted,
        );
        if allowed_slugs.is_empty() {
            allowed_slugs =
                state
                    .chat_allowed_slugs(&active_models, body.model_override.as_deref(), &|_| false);
        }
        if let Some(ref pinned) = body.model_override {
            if !pinned.is_empty() && pinned != "auto" && allowed_slugs.contains(pinned) {
                let mut single = HashSet::new();
                single.insert(pinned.clone());
                allowed_slugs = single;
            }
        }
        if plans {
            allowed_slugs.retain(|slug| planners.contains(slug));
        }
        prefer_requested_effort(&active_models, &mut allowed_slugs, body.effort_override);
        if !is_pinned_override {
            allowed_slugs = state.without_recent_failures(allowed_slugs);
        }
        let kept_effort = kept.as_ref().and_then(|kept| {
            if !is_pinned_override && allowed_slugs.contains(&kept.slug) {
                allowed_slugs = HashSet::from([kept.slug.clone()]);
            }
            kept.effort.filter(|_| body.effort_override.is_none())
        });
        let seat = thread
            .as_ref()
            .filter(|_| !is_pinned_override && kept.is_none())
            .and_then(|thread| {
                let known = (&providers[..], &active_models[..]);
                state.seat_in(thread, &earlier, known, context_tokens, Utc::now())
            });
        state
            .router
            .lock()
            .ok()
            .map(|r| {
                let decomp = if !is_pinned_override && kept.is_none() && !plans {
                    plan_task(
                        &r,
                        session_id,
                        &profile,
                        context_tokens,
                        mode,
                        budget,
                        &HashSet::new(),
                        Some(&allowed_slugs),
                        body.effort_override,
                    )
                } else {
                    None
                };
                let dec = decomp
                    .as_ref()
                    .map(|d| d.monolithic_routing.clone())
                    .or_else(|| {
                        r.route_with_connections(
                            session_id,
                            &profile,
                            mode,
                            budget,
                            &HashSet::new(),
                            Some(&allowed_slugs),
                            body.effort_override,
                        )
                    });
                let next = staying::NextMessage {
                    prompt: stands_for.as_deref().unwrap_or(&body.prompt),
                    task: &profile,
                    models: &active_models,
                    allowed: &allowed_slugs,
                    mode,
                    effort: body.effort_override,
                    is_unanswered,
                };
                let (dec, decomp) = next.settle(&r, seat.as_ref(), dec, decomp);
                let dec = dec.map(|mut dec| {
                    let chosen = &dec.selected_model_slug;
                    let chosen = active_models.iter().find(|m| m.slug == *chosen);
                    let same = kept_effort
                        .zip(chosen)
                        .and_then(|(level, spec)| ongoing_task::nearest_effort(spec, level));
                    if let Some(level) = same {
                        dec.selected_effort = level;
                    }
                    if arb_mode == ArbiterMode::Off || plans {
                        dec.recommended_arbiter = None;
                    } else {
                        let pool = match &far_judges {
                            Some(judges) => &judges.allowed,
                            None => &judge_pool_slugs,
                        };
                        let judge_router = far_judges.as_ref().map(|judges| &judges.router);
                        let worker_to_judge = decomp
                            .as_ref()
                            .filter(|d| d.is_multi_agent)
                            .and_then(|d| d.steps.last())
                            .map(|s| s.routing.selected_model_slug.as_str())
                            .unwrap_or(&dec.selected_model_slug);
                        dec.recommended_arbiter = judge_router.unwrap_or(&*r).select_arbiter(
                            &profile,
                            worker_to_judge,
                            Some(pool),
                            &HashSet::new(),
                            arb_mode == ArbiterMode::Always,
                        );
                    }
                    dec
                });
                (dec, decomp)
            })
            .unwrap_or((None, None))
    } else {
        (None, None)
    };

    let multi_agent_active = decomposition.as_ref().is_some_and(|d| d.is_multi_agent);
    // Morse checks its own work.
    let is_by_morse = routing.as_ref().is_some_and(|routing| {
        let slug = &routing.selected_model_slug;
        let model = active_models.iter().find(|model| model.slug == *slug);
        model.is_some_and(|model| model.provider_id == ProviderId::MorseApi)
    });
    let checks_itself = is_by_morse && !multi_agent_active && arb_mode == ArbiterMode::Auto;
    let arbiter_will_run = routing
        .as_ref()
        .and_then(|r| r.recommended_arbiter.as_ref())
        .is_some()
        && !checks_itself
        && (should_invoke_arbiter(arb_mode, &profile, false)
            || (multi_agent_active && arb_mode != ArbiterMode::Off));
    if let Some(ref mut rt) = routing {
        if let Some(ref mut arb) = rt.recommended_arbiter {
            arb.will_invoke_on_prompt = arbiter_will_run;
        }
    }

    let devsly_skills = state
        .devsly
        .skill_index()
        .map(|ix| ix.search(&body.prompt, 4))
        .unwrap_or_default();
    let devsly_lookups: Vec<serde_json::Value> = if state.devsly.api_key().is_some() {
        mirk_bridge::devsly::detect_network_lookups(&body.prompt)
            .into_iter()
            .map(|(kind, target)| serde_json::json!({ "kind": kind, "target": target }))
            .collect()
    } else {
        Vec::new()
    };

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "devsly_skills": devsly_skills,
            "devsly_lookups": devsly_lookups,
            "task_profile": profile,
            "routing": routing,
            "decomposition": decomposition,
            "target_arbiter_score": MIN_ARBITER_SCORE,
            "arbiter_mode": arb_mode,
            "arbiter_will_run": arbiter_will_run,
            "can_plan": can_plan,
            "ready_provider_count": ready_provider_count,
            "active_models": (body.include_models != Some(false)).then_some(active_models),
            "skills": skills,
            "dynamic_mcp_schemas": dynamic_schemas,
        })),
    )
        .into_response()
}

/// Where the DevSly key comes from, without revealing it.
fn devsly_key_source(home: &std::path::Path) -> &'static str {
    let from_env = ["MIRK_DEVSLY_API_KEY", "DEVSLY_API_KEY"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
    if from_env {
        "environment"
    } else if mirk_bridge::load_stored_credentials(home)
        .devsly_api_key
        .is_some()
    {
        "settings"
    } else {
        "none"
    }
}

fn devsly_status_json(state: &AppState) -> serde_json::Value {
    let hub = &state.devsly;
    let key = hub.api_key();
    let index = hub.skill_index();
    serde_json::json!({
        "enabled": hub.is_enabled(),
        "key_configured": key.is_some(),
        "key_source": if hub.is_enabled() { devsly_key_source(hub.home()) } else { "none" },
        "key_prefix": key.as_deref().map(masked_key_prefix),
        "skills_catalog": index.as_ref().map(|ix| serde_json::json!({
            "repositories": ix.len(),
            "version": ix.version,
            "fetched_at": ix.fetched_at,
        })),
    })
}

async fn devsly_status_handler(State(state): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, Json(devsly_status_json(&state)))
}

#[derive(Deserialize)]
struct DevslyKeyBody {
    api_key: String,
}

async fn devsly_set_key_handler(
    State(state): State<AppState>,
    Json(body): Json<DevslyKeyBody>,
) -> axum::response::Response {
    if !state.devsly.is_enabled() {
        return json_error(StatusCode::CONFLICT, "DevSly is turned off in this Mirk.");
    }
    let key = match validate_api_key_input(&body.api_key) {
        Ok(k) => k,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    // One cheap lookup proves the key works before it is stored.
    if let Err(err) = state.devsly.verify_key(&key).await {
        return json_error(StatusCode::UNAUTHORIZED, &err.to_string());
    }
    if let Err(err) = mirk_bridge::devsly::save_devsly_api_key(state.devsly.home(), &key) {
        return internal_error("Saving the DevSly API key", &err);
    }
    info!(
        target: "mirk::audit",
        "devsly api key configured: prefix={}",
        masked_key_prefix(&key)
    );
    (StatusCode::OK, Json(devsly_status_json(&state))).into_response()
}

async fn devsly_clear_key_handler(State(state): State<AppState>) -> axum::response::Response {
    if !state.devsly.is_enabled() {
        return json_error(StatusCode::CONFLICT, "DevSly is turned off in this Mirk.");
    }
    if let Err(err) = mirk_bridge::devsly::clear_devsly_api_key(state.devsly.home()) {
        return internal_error("Removing the DevSly API key", &err);
    }
    (StatusCode::OK, Json(devsly_status_json(&state))).into_response()
}

#[derive(Deserialize)]
struct DevslyLookupBody {
    kind: String,
    target: String,
}

async fn devsly_lookup_handler(
    State(state): State<AppState>,
    Json(body): Json<DevslyLookupBody>,
) -> axum::response::Response {
    let Some(kind) = mirk_bridge::DevslyLookup::parse(&body.kind) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "kind must be one of dns, whois, ip_info, http_headers",
        );
    };
    if state.devsly.api_key().is_none() {
        return json_error(
            StatusCode::PRECONDITION_REQUIRED,
            "Add your DevSly API key in Settings → DevSly to run live lookups.",
        );
    }
    match state.devsly.lookup(kind, &body.target).await {
        Ok(v) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "kind": kind,
                "target": body.target.trim(),
                "data": mirk_bridge::devsly::compact_lookup(kind, &v),
            })),
        )
            .into_response(),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, &err.to_string()),
    }
}

#[derive(Deserialize)]
struct DevslySkillsQuery {
    q: String,
    limit: Option<usize>,
}

async fn devsly_skills_handler(
    State(state): State<AppState>,
    Query(q): Query<DevslySkillsQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(6).clamp(1, 20);
    let index = state.devsly.skill_index();
    let hits = index
        .as_ref()
        .map(|ix| ix.search(&q.q, limit))
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "query": q.q,
            "catalog_ready": index.is_some(),
            "skills": hits,
        })),
    )
}

#[derive(Deserialize)]
struct SkillRepoBody {
    repo: String,
    thread_id: Option<String>,
    /// `project` (the chat's folder) or `user` (all projects).
    scope: Option<String>,
    /// Folder names to install; all skills of the repository when absent.
    skills: Option<Vec<String>>,
    replace: Option<bool>,
}

#[derive(Deserialize)]
struct SkillsInstalledQuery {
    thread_id: Option<String>,
}

/// The chat's project folder, when it has one Mirk may write into.
fn skill_project_dir(state: &AppState, thread_id: Option<&str>) -> Option<PathBuf> {
    let id = thread_id.filter(|t| valid_ident(t))?;
    let thread = state.store.get_thread(id).ok().flatten()?;
    state.thread_working_dir(&thread).ok()
}

fn folder_label(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

/// Folders in `dir` that Mirk installed from `repo`.
fn installed_from(dir: &Path, repo: &str) -> Vec<String> {
    mirk_bridge::skill_install::installed_in(dir)
        .into_iter()
        .filter(|i| {
            i.repo
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case(repo))
        })
        .map(|i| i.folder)
        .collect()
}

/// Downloads a skills repository and says what installing it would put where. Writes nothing.
async fn skill_inspect_handler(
    State(state): State<AppState>,
    Json(body): Json<SkillRepoBody>,
) -> axum::response::Response {
    let repo = body.repo.trim();
    if !mirk_bridge::skill_install::valid_repo(repo) {
        return json_error(StatusCode::BAD_REQUEST, "repo must be owner/name");
    }
    let archive = match mirk_bridge::skill_install::fetch_repo(state.devsly.http(), repo).await {
        Ok(a) => a,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, &format!("{err:#}")),
    };
    let skills = archive.skills();
    let project = skill_project_dir(&state, body.thread_id.as_deref());
    let user_dir = mirk_bridge::skill_install::skills_dir(state.devsly.home());
    let project_json = match &project {
        Some(dir) => {
            let target = mirk_bridge::skill_install::skills_dir(dir);
            serde_json::json!({
                "available": true,
                "name": folder_label(dir),
                "dir": target.display().to_string(),
                "installed": installed_from(&target, repo),
            })
        }
        None => serde_json::json!({ "available": false }),
    };
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "repo": archive.repo,
            "license": archive.license(),
            "has_scripts": skills.iter().any(|s| s.has_scripts),
            "skills": skills,
            "project": project_json,
            "user": {
                "dir": user_dir.display().to_string(),
                "installed": installed_from(&user_dir, repo),
            },
            "github_url": format!("https://github.com/{}", archive.repo),
        })),
    )
        .into_response()
}

/// Copies a repository's skill folders into `.claude/skills` of the project or of the user.
async fn skill_install_handler(
    State(state): State<AppState>,
    Json(body): Json<SkillRepoBody>,
) -> axum::response::Response {
    let repo = body.repo.trim().to_string();
    if !mirk_bridge::skill_install::valid_repo(&repo) {
        return json_error(StatusCode::BAD_REQUEST, "repo must be owner/name");
    }
    let (root, label) = match body.scope.as_deref().unwrap_or("project") {
        "project" => match skill_project_dir(&state, body.thread_id.as_deref()) {
            Some(dir) => {
                let label = folder_label(&dir);
                (dir, label)
            }
            None => {
                return json_error(
                    StatusCode::CONFLICT,
                    "This chat has no project folder. Install for all projects instead.",
                )
            }
        },
        "user" => (
            state.devsly.home().to_path_buf(),
            "all projects".to_string(),
        ),
        _ => return json_error(StatusCode::BAD_REQUEST, "scope must be project or user"),
    };
    let archive = match mirk_bridge::skill_install::fetch_repo(state.devsly.http(), &repo).await {
        Ok(a) => a,
        Err(err) => return json_error(StatusCode::BAD_GATEWAY, &format!("{err:#}")),
    };
    let target = mirk_bridge::skill_install::skills_dir(&root);
    let folders = body.skills.unwrap_or_default();
    let replace = body.replace.unwrap_or(false);
    let dest = target.clone();
    let result = tokio::task::spawn_blocking(move || archive.install(&folders, &dest, replace))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    match result {
        Ok(results) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "repo": repo,
                "scope_label": label,
                "dir": target.display().to_string(),
                "results": results,
            })),
        )
            .into_response(),
        Err(err) => json_error(StatusCode::UNPROCESSABLE_ENTITY, &format!("{err:#}")),
    }
}

/// Skills in `.claude/skills` of the chat's project and of the user, with where they came from.
async fn skills_installed_handler(
    State(state): State<AppState>,
    Query(q): Query<SkillsInstalledQuery>,
) -> impl IntoResponse {
    let project = skill_project_dir(&state, q.thread_id.as_deref())
        .map(|d| {
            mirk_bridge::skill_install::installed_in(&mirk_bridge::skill_install::skills_dir(&d))
        })
        .unwrap_or_default();
    let user = mirk_bridge::skill_install::installed_in(&mirk_bridge::skill_install::skills_dir(
        state.devsly.home(),
    ));
    Json(serde_json::json!({ "project": project, "user": user }))
}

/// Threads per page unless the client asks for another size.
const THREAD_PAGE_DEFAULT: usize = 200;

#[derive(Deserialize)]
struct ListThreadsQuery {
    limit: Option<usize>,
    /// Cursor: `updated_at` + `before_id` of the last thread of the previous page.
    before: Option<String>,
    before_id: Option<String>,
    /// Words of the title, the project or the tool. What was said is found by `/api/v1/search`.
    q: Option<String>,
    /// `cloud` or `local` chats only, or `remote`: cloud chats and those opened for another device.
    origin: Option<String>,
    /// Only the chats that are put away, or only the others.
    archived: Option<bool>,
    /// Only the chats of this project.
    folder: Option<String>,
    /// Only the chats that are pinned.
    #[serde(default)]
    pinned: bool,
}

async fn list_threads_handler(
    State(state): State<AppState>,
    Query(q): Query<ListThreadsQuery>,
) -> impl IntoResponse {
    let cursor = q.before.map(|updated_at| ThreadCursor {
        updated_at,
        // Without a tie-break id every thread at that exact instant is returned again: harmless.
        thread_id: q.before_id.unwrap_or_else(|| "\u{10FFFF}".to_string()),
    });
    let limit = q.limit.unwrap_or(THREAD_PAGE_DEFAULT).clamp(1, 1000);
    let filter = ThreadFilter {
        query: q.q.as_deref(),
        origin: q.origin.as_deref(),
        archived: q.archived,
        folder: q.folder.as_deref(),
        pinned: q.pinned,
    };
    match state.store.list_chats(limit, cursor.as_ref(), filter) {
        Ok(page) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "threads": page.threads,
                "total": page.total,
                "cloud_total": page.cloud_total,
                "remote_total": page.remote_total,
                "archived_total": page.archived_total,
                "working_sessions": state.working_sessions(),
                "has_more": page.next_cursor.is_some(),
                "next_cursor": page.next_cursor,
            })),
        )
            .into_response(),
        Err(err) => internal_error("Listing threads", &err),
    }
}

#[derive(Deserialize)]
struct CreateThreadBody {
    folder: Option<String>,
    working_dir: Option<String>,
    title: Option<String>,
    /// Answer with a new chat of this project that nobody used yet, if there is one.
    #[serde(default)]
    reuse_empty: bool,
}

async fn create_thread_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateThreadBody>,
) -> impl IntoResponse {
    let id = new_id("th");
    let folder = body
        .folder
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "general".to_string());
    let title = body
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "New chat".to_string());
    if folder.chars().count() > 200 || title.chars().count() > 500 {
        return json_error(StatusCode::BAD_REQUEST, "Folder or title is too long");
    }
    let project = state.store.get_project_folder(&folder).ok().flatten();
    let is_far = project.as_ref().is_some_and(|p| p.computer.is_some());
    let folder_dir = project.and_then(|p| p.working_dir);
    let asked = body.working_dir.filter(|s| !s.trim().is_empty());
    // The page names the folder of the open chat. A copy is for that chat alone.
    let asked = asked.map(|dir| match state.store.place_in_copy(&dir) {
        Ok(Some(copy)) => copy.in_project,
        _ => dir,
    });
    let working_dir = match asked {
        // The project is on another computer, and so are its chats.
        _ if is_far => folder_dir,
        // The studio echoes the folder's own, already stored directory, or that of the open chat (it
        // may come from an imported transcript and not exist on this machine): accept that after a
        // lexical check. Any other directory must pass the full validation.
        Some(wd)
            if folder_dir.as_deref() == Some(wd.trim())
                || state.store.has_chat_in(&folder, wd.trim()).unwrap_or(false) =>
        {
            match paths::check_path_lexically(&paths::stored_dir_input(&wd)) {
                Ok(()) => Some(wd.trim().to_string()),
                Err(why) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        &format!("Invalid working_dir: {why}"),
                    );
                }
            }
        }
        Some(wd) => match state.places.check(&wd) {
            Ok(canon) => Some(paths::stored_dir_input(&canon.to_string_lossy()).into_owned()),
            Err(why) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("Invalid working_dir: {why}"),
                );
            }
        },
        None => match folder_dir {
            Some(dir) => Some(dir),
            None => match std::env::current_dir() {
                Ok(dir) => Some(dir.to_string_lossy().into_owned()),
                Err(err) => return internal_error("Choosing the directory for a new chat", &err),
            },
        },
    };

    if body.reuse_empty {
        let empty = state.store.empty_chat(&folder, working_dir.as_deref());
        let empty = empty.ok().flatten().filter(|thread| {
            let session = state.store.get_or_create_session(&thread.session_id);
            session.is_ok_and(|session| session.state == SessionState::Idle)
        });
        if let Some(thread) = empty {
            return (StatusCode::OK, Json(thread)).into_response();
        }
    }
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
        Err(err) => internal_error("Creating the thread", &err),
    }
}

/// What the person changes of a chat. The rest stays as it is.
#[derive(Deserialize)]
struct ChangeThreadBody {
    working_dir: Option<String>,
    title: Option<String>,
    archived: Option<bool>,
}

async fn change_thread_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<ChangeThreadBody>,
) -> axum::response::Response {
    let Some(thread) = state.store.get_thread(&thread_id).ok().flatten() else {
        return json_error(StatusCode::NOT_FOUND, "Thread not found");
    };
    let title = body.title.as_deref().map(str::trim);
    if title.is_some_and(|title| title.is_empty() || title.chars().any(char::is_control)) {
        return json_error(StatusCode::BAD_REQUEST, "A chat needs a name");
    }
    if title.is_some_and(|title| title.chars().count() > 200) {
        return json_error(StatusCode::BAD_REQUEST, "The name is too long");
    }
    if let Some(dir) = &body.working_dir {
        if thread.copy.is_some() {
            return json_error(
                StatusCode::CONFLICT,
                "This chat works in a copy of its project. Remove the copy first, then choose another \
                 folder.",
            );
        }
        let dir = if let Some(host) = &thread.computer {
            match state.folder_there(host, dir).await {
                Ok(folder) => folder.path,
                Err(refused) => return refused,
            }
        } else {
            match state.places.check(dir) {
                Ok(dir) => paths::stored_dir_input(&dir.to_string_lossy()).into_owned(),
                Err(why) => return json_error(StatusCode::BAD_REQUEST, &why),
            }
        };
        if let Err(err) = state.store.set_thread_working_dir(&thread_id, &dir) {
            return internal_error("Reconnecting the chat directory", &err);
        }
        // The project was moved, not only this chat: its other and its new chats go along.
        let projects = state.store.list_project_folders().unwrap_or_default();
        let is_moved = thread.computer.is_none()
            && projects.iter().any(|project| {
                let old = project.working_dir.as_deref().map(Path::new);
                project.folder_name == thread.folder
                    && project.computer.is_none()
                    && old.is_some_and(|old| !old.is_dir())
            });
        if is_moved {
            if let Err(err) = state.store.attach_project_folder(&thread.folder, &dir) {
                return internal_error("Moving the project", &err);
            }
            state.copies_follow(&dir).await;
        }
    }
    if let Some(title) = title {
        if let Err(err) = state.store.rename_chat(&thread_id, title) {
            return internal_error("Renaming the chat", &err);
        }
    }
    if let Some(archived) = body.archived {
        if let Err(err) = state.store.set_chat_archived(&thread_id, archived) {
            return internal_error("Archiving the chat", &err);
        }
    }
    if title.is_some() || body.archived.is_some() {
        state.tell_chats_changed();
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct ThreadQuery {
    /// Only so many of the last messages. For a page that has the others.
    last: Option<usize>,
    /// The marks of the messages that the page has, one after the other.
    have: Option<String>,
    /// The page hears the text of this task as it is written.
    hears: Option<String>,
}

const MARK_LENGTH: usize = 10;

/// Stands for a message as it is now.
fn mark_of(message: &ChatMessageRecord) -> String {
    use std::hash::Hasher;
    struct Feed(std::collections::hash_map::DefaultHasher);
    impl std::io::Write for Feed {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.write(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut feed = Feed(Default::default());
    // Writing into it cannot fail.
    let _ = serde_json::to_writer(&mut feed, message);
    let mut mark = format!("{:016x}", feed.0.finish());
    mark.truncate(MARK_LENGTH);
    mark
}

/// The messages for a page. Each has a mark, so that it does not have to come again.
fn marked(messages: &[ChatMessageRecord]) -> Vec<serde_json::Value> {
    without_known(messages, "")
}

/// Of those that the page has already (`have`), only the name.
fn without_known(messages: &[ChatMessageRecord], have: &str) -> Vec<serde_json::Value> {
    let have: HashSet<&[u8]> = have.as_bytes().chunks_exact(MARK_LENGTH).collect();
    let for_page = |message: &ChatMessageRecord| {
        let mark = mark_of(message);
        if have.contains(mark.as_bytes()) {
            return serde_json::json!({ "message_id": message.message_id, "is_known": true });
        }
        let mut value = serde_json::to_value(message).unwrap_or_default();
        value["mark"] = mark.into();
        value
    };
    messages.iter().map(for_page).collect()
}

async fn get_thread_detail_handler(
    AxumPath(thread_id): AxumPath<String>,
    Query(query): Query<ThreadQuery>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Thread not found" })),
        )
            .into_response();
    };
    if query.last.is_none() {
        state.sync_opened_thread(&thread_id).await;
    }
    let messages_now = || {
        let messages = match query.last {
            Some(last) => state.store.last_messages(&thread_id, last),
            None => {
                let messages = state.store.list_messages(&thread_id);
                messages.map(|messages| LastMessages {
                    all: messages.len(),
                    messages,
                    plans: Default::default(),
                })
            }
        };
        messages.unwrap_or_default()
    };
    // An answer and the end of its turn are stored in one step. If that happens in between, the page
    // would hear of the end without the answer, so the messages are read again.
    let session_now = || state.store.get_or_create_session(&thread.session_id).ok();
    let seq =
        |session: &Option<mirk_core::SessionMachine>| session.as_ref().map(|s| s.transition_seq);
    let mut session = session_now();
    let mut shown = messages_now();
    for _ in 0..3 {
        let now = session_now();
        if seq(&now) == seq(&session) {
            break;
        }
        session = now;
        shown = messages_now();
    }
    let tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
    // The text of a turn that has just ended is in the messages already.
    let at_work = session
        .as_ref()
        .filter(|s| !s.state.is_terminal_cycle_end());
    let task = at_work.and_then(|s| s.active_task.as_ref());
    let draft = state.drafts.get(&thread.session_id);
    let is_at_work = |id: &str| task.is_some_and(|task| task.task_id == id);
    let draft = draft.filter(|draft| is_at_work(draft.task_id()));
    let live_work = state.steps.live(&thread.session_id);
    let live_work = live_work.filter(|work| is_at_work(&work.task));

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "thread": thread,
            "messages": without_known(&shown.messages, query.have.as_deref().unwrap_or_default()),
            "message_count": shown.all,
            "plan_states": shown.plans,
            "outside_work": state.live_chats.work_in(&thread_id),
            "background_work": state.background_work(&thread_id),
            "tasks": tasks,
            "versions": state.store.chat_versions(&thread_id).unwrap_or_default(),
            "plan": state.store.agent_plan(&thread_id).ok().flatten(),
            "session": session.map(mirk_core::SessionMachine::for_page),
            "draft": draft.map(|draft| draft.live(query.hears.as_deref())),
            "live_work": live_work,
        })),
    )
        .into_response()
}

/// `sure`: also when the chat works in a copy of its project, and that has something that is nowhere else.
#[derive(Deserialize)]
struct DeleteQuery {
    #[serde(default)]
    sure: bool,
}

async fn delete_thread_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Query(query): Query<DeleteQuery>,
) -> axum::response::Response {
    // The list shows the chat once, so what it stands for goes with it. A copy in which somebody went
    // on a moment ago is none any more. The page learns which chats that were.
    if let Err(err) = state.store.refresh_chat_parts() {
        return internal_error("Deleting the thread", &err);
    }
    let ids = match state.store.chat_with_copies(&thread_id) {
        Ok(ids) => ids,
        Err(err) => return internal_error("Deleting the thread", &err),
    };
    let threads = ids.iter().filter_map(|id| state.store.get_thread(id).ok()?);
    let threads: Vec<_> = threads.collect();
    for thread in threads.iter().filter(|_| !query.sure) {
        if let Err(why) = state.may_lose_copy(thread).await {
            return why.into_response();
        }
    }
    // First those for which something can still come in between: then nothing has happened to the others.
    let (in_copies, others): (Vec<_>, Vec<_>) =
        threads.iter().partition(|thread| thread.copy.is_some());
    for thread in &in_copies {
        let stopped = state.stop_for_good(thread);
        if let Err(why) = state.remove_copy_with_chat(thread, query.sure).await {
            state.give_up(thread, &stopped);
            return why.stopped(stopped.is_some()).into_response();
        }
    }
    let mut copies = Vec::new();
    for thread in others.into_iter().chain(in_copies) {
        // A turn that is still running would keep changing files for a chat that no longer exists.
        state.stop_running_turn(&thread.session_id, true);
        state.end_background_work(&thread.thread_id);
        copies.extend(state.copies_of(thread));
    }
    if let Err(err) = state.store.delete_chats(&ids) {
        return internal_error("Deleting the thread", &err);
    }
    state.forget_copies(copies);
    let is_remote = |t: &mirk_store::ChatThreadSummary| t.remote || remote_sessions::is_claude(t);
    if threads.iter().any(is_remote) {
        state.tell_remote_sessions_changed();
    }
    for id in &ids {
        state.terminals.remove_thread(id);
        state.forget_pictures(id);
        state.forget_changes(id);
        delete_morse_session_jsonl(&state.discovery.home(), id);
    }
    state.tell_chats_changed();
    (StatusCode::OK, Json(serde_json::json!({ "deleted": ids }))).into_response()
}

#[derive(Deserialize)]
struct ExecThreadTerminalBody {
    command: String,
    #[serde(default)]
    shell: Option<String>,
}

#[derive(Deserialize)]
struct SetThreadTerminalShellBody {
    shell: String,
}

fn resolve_local_terminal_target(
    state: &AppState,
    thread_id: &str,
) -> std::result::Result<(mirk_store::ChatThreadSummary, PathBuf), axum::response::Response> {
    if state.mode == DaemonMode::Hub {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Integrated workspace terminal is only available in local desktop mode.",
        ));
    }
    if !valid_ident(thread_id) {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid thread id"));
    }
    let Some(thread) = state.store.get_thread(thread_id).ok().flatten() else {
        return Err(json_error(StatusCode::NOT_FOUND, "Thread not found"));
    };
    let working_dir = state
        .thread_working_dir(&thread)
        .map_err(|err| json_error(StatusCode::CONFLICT, &err.to_string()))?;
    Ok((thread, working_dir))
}

async fn get_thread_terminal_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let (_, working_dir) = match resolve_local_terminal_target(&state, &thread_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let snap = state.terminals.snapshot(&thread_id, &working_dir);
    (StatusCode::OK, Json(snap)).into_response()
}

async fn set_thread_terminal_shell_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<SetThreadTerminalShellBody>,
) -> impl IntoResponse {
    let (_, working_dir) = match resolve_local_terminal_target(&state, &thread_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let snap = state
        .terminals
        .set_shell(&thread_id, &working_dir, Some(&body.shell));
    (StatusCode::OK, Json(snap)).into_response()
}

async fn exec_thread_terminal_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<ExecThreadTerminalBody>,
) -> impl IntoResponse {
    let (thread, working_dir) = match resolve_local_terminal_target(&state, &thread_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match state.terminals.spawn_user_command(
        thread_id,
        thread.session_id,
        working_dir,
        state.places.clone(),
        body.command,
        body.shell,
        state.events_tx.clone(),
    ) {
        Ok(started) => (StatusCode::ACCEPTED, Json(started)).into_response(),
        Err(why) => json_error(StatusCode::CONFLICT, &why),
    }
}

async fn kill_thread_terminal_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    if let Err(resp) = resolve_local_terminal_target(&state, &thread_id) {
        return resp;
    }
    let killed = state.terminals.kill_active(&thread_id);
    (
        StatusCode::OK,
        Json(serde_json::json!({ "killed": killed })),
    )
        .into_response()
}

async fn clear_thread_terminal_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let (thread, working_dir) = match resolve_local_terminal_target(&state, &thread_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let snap = state.terminals.clear(
        &thread_id,
        &thread.session_id,
        &working_dir,
        &state.events_tx,
    );
    (StatusCode::OK, Json(snap)).into_response()
}

#[derive(Clone, Serialize, Deserialize)]
struct PostThreadMessageBody {
    prompt: String,
    model_override: Option<String>,
    effort_override: Option<EffortLevel>,
    attached_skills: Option<Vec<String>>,
    mode: Option<RoutingMode>,
    #[serde(default)]
    arbiter_mode: Option<ArbiterMode>,
    #[serde(default)]
    token_saver: mirk_core::TokenSaver,
    #[serde(default)]
    auto_finish: Option<bool>,
    #[serde(default)]
    permission_mode: Option<mirk_core::PermissionMode>,
    #[serde(default)]
    handoff: bool,
    /// When the chat is busy, the tool that works there gets the message at once if it can. Without
    /// this the message waits for the end of the answer.
    #[serde(default)]
    now: bool,
    /// The names of its pictures, see [`pictures`].
    #[serde(default)]
    pictures: Vec<String>,
    /// Only a plan is wanted, see [`planning`].
    #[serde(default)]
    plan_first: bool,
    /// The message with the plan that is to be carried out.
    #[serde(default)]
    starts_plan: Option<String>,
    /// When another chat works in the same folder. Without this it begins at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    beside: Option<project_copies::Beside>,
    /// The page has the messages of the chat. While the message only waits, they do not come again.
    #[serde(default, skip_serializing)]
    knows_chat: bool,
}

/// Whether the person has to approve a message before it runs. "Ask First", chosen in the app, also
/// covers ordinary changes: without an approval the agents may only read, so asking them for an edit
/// would end in a refusal.
fn needs_approval(prompt: &str, body: &PostThreadMessageBody) -> bool {
    let mode = body
        .permission_mode
        .unwrap_or(mirk_core::PermissionMode::Ask);
    mirk_core::requires_approval_for_mode(prompt, mode)
        || (body.permission_mode == Some(mirk_core::PermissionMode::Ask)
            && mirk_core::asks_for_changes(prompt))
}

/// What the tool may do. Read-only is for a person who chose "Ask First" and has not approved. A
/// request without a mode (handoff, `mirk session send`) works like the app's default, behind the
/// strict gate of [`needs_approval`].
fn exec_permission(
    mode: Option<mirk_core::PermissionMode>,
    approval: ExecutionApproval,
) -> mirk_core::PermissionMode {
    match mode {
        None => mirk_core::PermissionMode::AutoEdit,
        Some(mirk_core::PermissionMode::Ask) if approval == ExecutionApproval::Granted => {
            mirk_core::PermissionMode::AutoEdit
        }
        Some(mode) => mode,
    }
}

/// Whether the answer to a message waits for the end of the turn. A page that waits for six turns has
/// no connection left for a Stop or an approval, so it asks not to and follows the events.
#[derive(Deserialize)]
struct WaitQuery {
    #[serde(default = "waits")]
    wait: bool,
}

fn waits() -> bool {
    true
}

async fn post_thread_message_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Query(query): Query<WaitQuery>,
    headers: HeaderMap,
    Json(mut body): Json<PostThreadMessageBody>,
) -> axum::response::Response {
    body.handoff = false;
    let id = repeats::id_of(&headers);
    submit_chat_message(thread_id, state, body, query.wait, id).await
}

#[derive(Clone, Default, Deserialize)]
struct CancelThreadBody {
    #[serde(default)]
    clear_queue: bool,
    /// Empties the queue and leaves the running turn alone.
    #[serde(default)]
    queue_only: bool,
    /// "Run now": what waits for the person goes on. Nothing is stopped.
    #[serde(default)]
    run_held: bool,
    #[serde(default)]
    queue_id: Option<String>,
    /// The id of the message that is meant, when the page has no answer to it yet (see [`repeats`]).
    #[serde(default)]
    message_request: Option<String>,
    /// The marks of the messages that the page has, see [`ThreadQuery`].
    #[serde(default)]
    have: Option<String>,
}

/// "Send now" on a waiting message: the working tool gets it before all others that wait. When it
/// cannot take it, the message runs next.
async fn send_waiting_now_handler(
    AxumPath((thread_id, queue_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> axum::response::Response {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return json_error(StatusCode::NOT_FOUND, "Thread not found");
    };
    match state.store.send_waiting_now(&thread.session_id, &queue_id) {
        Ok(Some(machine)) => {
            state.broadcast_session_snapshot(&machine);
            state.agent_turns.queue_changed.notify_waiters();
            Json(serde_json::json!({ "status": "queue_updated", "session": machine.for_page() }))
                .into_response()
        }
        Ok(None) => json_error(StatusCode::CONFLICT, "This message is no longer waiting."),
        Err(err) => internal_error("Sending the waiting message", &err),
    }
}

async fn cancel_thread_turn_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    body: Option<Json<CancelThreadBody>>,
) -> axum::response::Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Thread not found" })),
        )
            .into_response();
    };

    let single = body
        .queue_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if single.is_some() || body.queue_only {
        let mut machine = match state.store.get_or_create_session(&thread.session_id) {
            Ok(m) => m,
            Err(err) => return internal_error("Reading the queue", &err),
        };
        let ids: Vec<String> = match single {
            Some(qid) => vec![qid.to_string()],
            None => machine
                .pending_queue
                .iter()
                .map(|q| q.queue_id.clone())
                .collect(),
        };
        let mut removed = false;
        for qid in &ids {
            match state.store.remove_queued_command(&thread.session_id, qid) {
                Ok((m, done)) => {
                    machine = m;
                    removed |= done;
                }
                Err(err) => return internal_error("Removing queued message", &err),
            }
        }
        state.broadcast_session_snapshot(&machine);
        let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
        // What only waited is in no message, so a page that has them keeps them.
        let messages = body.have.is_none().then(|| {
            let messages = state.store.list_messages(&thread_id);
            marked(&messages.unwrap_or_default())
        });
        let tasks = state
            .store
            .list_thread_tasks(&thread_id)
            .unwrap_or_default();
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "queue_updated",
                "removed": removed,
                "thread": updated_thread,
                "messages": messages,
                "tasks": tasks,
                "session": machine.for_page(),
            })),
        )
            .into_response();
    }

    let (machine, promoted) = if body.run_held {
        match state.store.run_held(&thread.session_id) {
            Ok(res) => res,
            Err(err) => return internal_error("Running the waiting message", &err),
        }
    } else {
        if let Some(id) = body.message_request.filter(|id| repeats::is_id(id)) {
            state.repeats.stop(&id).await;
        }
        let answer = state.stop_answer(&thread.session_id, false);
        let stopped = match state.store.force_reset_session(
            &thread.session_id,
            body.clear_queue,
            "Stopped by user",
            answer.as_ref().map(|(task, answer)| (&**task, answer)),
        ) {
            Ok(res) => res,
            Err(err) => return internal_error("Cancelling active turn", &err),
        };
        state.forget_approval(&thread.session_id);
        if answer.is_some() {
            state.tell_chat_changed(&thread);
        }
        stopped
    };
    state.broadcast_session_snapshot(&machine);
    state.begin_promoted(&machine, promoted);

    let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
    let messages = state.store.list_messages(&thread_id).unwrap_or_default();
    let tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "cancelled",
            "thread": updated_thread,
            "messages": without_known(&messages, body.have.as_deref().unwrap_or_default()),
            "tasks": tasks,
            "session": machine.for_page(),
        })),
    )
        .into_response()
}

/// Cost ceiling the router plans one chat turn with; the preview must use the same one.
const CHAT_TURN_BUDGET_USD: f64 = 4.0;
/// System prompt, tools and the files a turn usually reads.
const BASE_CONTEXT_TOKENS: usize = 4_800;
/// Most of a conversation that is sent along with a message.
const MAX_HISTORY_TOKENS: usize = 20_000;

/// How long Auto avoids a model after its run failed.
const MODEL_FAILURE_PAUSE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

const COMPACT_CHECKPOINT_SLUG: &str = "mirk-context-compactor";
/// Shown as the effort when Mirk leaves it to the provider.
const PROVIDER_DEFAULT: &str = "Provider default";

async fn compact_thread_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> axum::response::Response {
    compact_thread_conversation(state, thread_id)
}

fn compact_thread_conversation(state: AppState, thread_id: String) -> axum::response::Response {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Thread not found" })),
        )
            .into_response();
    };
    // The answer would come after the summary, and the tool then goes on with its full session.
    if state.has_chat_worker(&thread.session_id) {
        return json_error(
            StatusCode::CONFLICT,
            "Mirk is still working in this chat. Wait for the answer, then summarize it.",
        );
    }
    let all_msgs = match state.store.list_messages(&thread_id) {
        Ok(m) => m,
        Err(err) => return internal_error("Reading chat messages for compaction", &err),
    };
    let slice_start = all_msgs
        .iter()
        .rposition(|m| m.model_slug.as_deref() == Some(COMPACT_CHECKPOINT_SLUG))
        .unwrap_or(0);
    let pairs: Vec<(String, String)> = all_msgs[slice_start..]
        .iter()
        .filter(|m| Note::is_talk(&m.message_id) && (m.role == "user" || m.role == "assistant"))
        .map(|m| (m.role.clone(), m.as_text()))
        .collect();

    if pairs.len() <= 2 {
        let tasks = state
            .store
            .list_thread_tasks(&thread_id)
            .unwrap_or_default();
        let session = state.store.get_or_create_session(&thread.session_id).ok();
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "already_compact",
                "saved_pct": 0,
                "compacted_turns": 0,
                "thread": thread,
                "messages": marked(&all_msgs),
                "tasks": tasks,
                "session": session.map(mirk_core::SessionMachine::for_page),
            })),
        )
            .into_response();
    }

    let compacted = mirk_bridge::compact_conversation_history(&pairs);
    let summary_text = if let Some(cap) = compacted.summary_capsule {
        cap
    } else {
        // Force a compact digest even for medium-length threads when explicitly requested by user
        let mut lines = Vec::new();
        for (role, text) in &pairs {
            let one_line: String = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(180)
                .collect();
            if !one_line.is_empty() {
                lines.push(format!(
                    "- {}: {}",
                    if role == "user" { "User" } else { "Assistant" },
                    one_line
                ));
            }
        }
        format!(
            "[Compacted Conversation Memory — {} message(s)]\n{}",
            pairs.len(),
            lines.join("\n")
        )
    };
    let before_chars: usize = pairs.iter().map(|(_, text)| text.chars().count()).sum();
    let after_chars = summary_text.chars().count();
    if after_chars >= before_chars {
        // A summary longer than the chat would only cost more.
        let tasks = state
            .store
            .list_thread_tasks(&thread_id)
            .unwrap_or_default();
        let session = state.store.get_or_create_session(&thread.session_id).ok();
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "already_compact",
                "saved_pct": 0,
                "compacted_turns": 0,
                "thread": thread,
                "messages": marked(&all_msgs),
                "tasks": tasks,
                "session": session.map(mirk_core::SessionMachine::for_page),
            })),
        )
            .into_response();
    }
    let saved_pct = ((before_chars - after_chars) * 100 / before_chars) as u8;

    let checkpoint_msg = ChatMessageRecord {
        message_id: format!("compact-{}", new_id("c")),
        thread_id: thread_id.clone(),
        seq: 0,
        role: "assistant".to_string(),
        content: format!(
            "<think>\n{summary_text}\n</think>\n\n**Context compacted** · **{}** message(s) are now a summary that is **{}%** shorter. The next replies continue from this summary.",
            pairs.len(),
            saved_pct
        ),
        model_slug: Some(COMPACT_CHECKPOINT_SLUG.to_string()),
        model_name: Some("Mirk Context Compactor".to_string()),
        effort: None,
        selection_reason: Some(format!("Conversation text {saved_pct}% shorter")),
        saved_tokens_pct: Some(f64::from(saved_pct)),
        code_diff: None,
        handoff: None,
        arbiter: None,
        pictures: Vec::new(),
        work: None,
        planning: None,
        plan_state: None,
        needs_approval: false,
        created_at: Utc::now().to_rfc3339(),
    };
    if let Err(err) = state.store.append_message(&checkpoint_msg) {
        return internal_error("Saving compaction checkpoint", &err);
    }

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
            "status": "compacted",
            "saved_pct": saved_pct,
            "compacted_turns": pairs.len(),
            "thread": updated_thread,
            "messages": marked(&messages),
            "tasks": tasks,
            "session": session.map(mirk_core::SessionMachine::for_page),
        })),
    )
        .into_response()
}

/// Runs a message in its chat. With `wait` the answer comes when the turn is finished; without it
/// as soon as the turn is started, for clients that do not stay connected for a whole turn.
/// `id` is the client's own name for the message, see [`repeats`]: with it the client can tell
/// whether the message is in the chat, and Mirk takes it only once, also after a restart.
async fn submit_chat_message(
    thread_id: String,
    state: AppState,
    mut body: PostThreadMessageBody,
    wait: bool,
    id: Option<String>,
) -> axum::response::Response {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Thread not found" })),
        )
            .into_response();
    };
    if let Err(why) = state.accepts(&thread, &body) {
        return why.into_response();
    }
    if body.prompt.trim().eq_ignore_ascii_case("/compact") {
        if cloud::is_codex(&thread) {
            return json_error(
                StatusCode::CONFLICT,
                "Codex keeps its own memory in the cloud, so this chat cannot be compacted.",
            );
        }
        if remote_sessions::is_claude(&thread) && !remote_sessions::is_gone(&state, &thread) {
            return json_error(
                StatusCode::CONFLICT,
                "This session runs elsewhere and keeps its own memory, so it cannot be compacted.",
            );
        }
        state.heal_stranded_chat_session(&thread.session_id);
        return compact_thread_conversation(state, thread_id);
    }

    state.heal_stranded_chat_session(&thread.session_id);

    let started = |task_id: &str| {
        let answer = serde_json::json!({
            "status": "started",
            "task_id": task_id,
            "thread_id": thread_id,
            "session_id": thread.session_id,
            "note": "Sent to the chat. Follow it with `mirk session watch`; if it needs approval, it waits there.",
        });
        (StatusCode::ACCEPTED, Json(answer)).into_response()
    };
    let is_named = id.is_some();
    let task_id = id.map_or_else(|| new_id("t"), |id| format!("t-{id}"));
    if is_named {
        match state.store.knows_task(&thread.session_id, &task_id) {
            Ok(false) => {}
            Ok(true) => return started(&task_id),
            Err(err) => return internal_error("Looking for the message", &err),
        }
    }
    let session = state.store.get_or_create_session(&thread.session_id);
    let settled = session.and_then(|session| Ok((session, state.store.list_messages(&thread_id)?)));
    match settled {
        Ok((session, messages)) => {
            if let Err(why) = planning::settle(&mut body, &session, &messages) {
                return why.into_response();
            }
            // One for an answer that works there already goes along with it.
            let goes_along = body.plan_first || session.active_task.is_some();
            let beside = state.settle_beside(&thread, body.beside, goes_along);
            if let Err(why) = beside.await {
                return why.into_response();
            }
            if planning::changes_plan(&body, &messages) && thread.computer.is_none() {
                if let Some(why) = state.why_not_planned(&body).await {
                    let answer = serde_json::json!({ "code": "cannot_plan", "error": why });
                    return (StatusCode::CONFLICT, Json(answer)).into_response();
                }
            }
        }
        Err(err) => return internal_error("Reading the chat", &err),
    }
    let chat = ChatTurn {
        thread_id: thread_id.clone(),
        request: match serde_json::to_value(&body) {
            Ok(request) => request,
            Err(err) => return internal_error("Encoding the chat request", &err),
        },
        approval: ExecutionApproval::NotRequested,
        claimed: false,
        needs_resubmission: false,
    };
    let dispatch = match state.submit_task(
        &thread.session_id,
        &task_id,
        &body.prompt,
        ClientOrigin::DesktopStudio,
        body.mode.unwrap_or(RoutingMode::Balanced),
        false,
        body.permission_mode
            .unwrap_or(mirk_core::PermissionMode::Ask),
        Some(chat),
    ) {
        Ok(result) => result,
        Err(err) => return internal_error("Submitting the chat request", &err),
    };
    // Whoever writes in a chat has not put it away.
    if state.store.take_chat_back(&thread_id).unwrap_or(false) {
        state.tell_chats_changed();
    }
    if let ServerWsEvent::DispatchResult {
        outcome: DispatchOutcome::Queued { command, .. },
        ..
    } = dispatch
    {
        let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
        let messages = (!body.knows_chat).then(|| {
            let messages = state.store.list_messages(&thread_id);
            marked(&messages.unwrap_or_default())
        });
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
                "session": session.map(mirk_core::SessionMachine::for_page),
            })),
        )
            .into_response();
    }

    let session_id = thread.session_id.clone();
    if !wait {
        drop(state.spawn_chat_turn(session_id, task_id.clone()));
        return started(&task_id);
    }
    match state.spawn_chat_turn(session_id.clone(), task_id).await {
        Ok(response) => response,
        Err(err) if err.is_cancelled() => {
            let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
            let messages = state.store.list_messages(&thread_id).unwrap_or_default();
            let tasks = state
                .store
                .list_thread_tasks(&thread_id)
                .unwrap_or_default();
            let session = state.store.get_or_create_session(&session_id).ok();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "status": "cancelled",
                    "thread": updated_thread,
                    "messages": marked(&messages),
                    "tasks": tasks,
                    "session": session.map(mirk_core::SessionMachine::for_page),
                })),
            )
                .into_response()
        }
        Err(err) => internal_error("Running the chat request", &err),
    }
}

impl AppState {
    /// Whether a chat takes this message at all. Nothing has been done for it until then, so every way
    /// in which a message arrives asks here first.
    fn accepts(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        body: &PostThreadMessageBody,
    ) -> Result<(), restore::Refused> {
        use restore::Refused;
        if body.prompt.trim().is_empty() {
            return Err(Refused::bad_request("The message is empty"));
        }
        let length = body.prompt.chars().count();
        if length > MAX_PROMPT_CHARS {
            return Err(Refused::bad_request(format!(
                "This message has {length} characters, and {MAX_PROMPT_CHARS} is the most. Save the \
                 text as a file and write its path here."
            )));
        }
        if let Some(why) = cloud::read_only(self, thread).filter(|_| !body.handoff) {
            return Err(Refused::new("cloud_chat_read_only", why));
        }
        self.picture_files(&thread.thread_id, &body.pictures)
            .map_err(Refused::bad_request)?;
        let is_elsewhere = cloud::is_codex(thread)
            || remote_sessions::is_claude(thread) && !remote_sessions::is_gone(self, thread);
        if is_elsewhere && (body.plan_first || body.starts_plan.is_some()) {
            return Err(Refused::new(
                "runs_elsewhere",
                "This chat runs elsewhere, and Mirk cannot ask for a plan first there.",
            ));
        }
        Ok(())
    }
}

/// Ensures an interrupted, panicked, or aborted chat worker never leaves `session_id` wedged in
/// `PLANNING`/`EXECUTING`/`VERIFYING`, and always drains any subsequent FIFO queued turns.
struct ChatTurnExecutionGuard {
    state: AppState,
    session_id: String,
    task_id: String,
    finished_cleanly: bool,
}

impl Drop for ChatTurnExecutionGuard {
    fn drop(&mut self) {
        self.state.steps.end(&self.session_id, Some(&self.task_id));
        self.state.live_texts.end(&self.session_id, &self.task_id);
        let draft = self.state.drafts.remove(&self.session_id, &self.task_id);
        if let Some(draft) = &draft {
            let events = &self.state.events_tx;
            let terminals = &self.state.terminals;
            terminals.end_ai_commands(draft.thread_id(), &self.session_id, events);
        }
        let mut stopped = true;
        {
            let mut active = self
                .state
                .in_flight_chats
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(set) = active.get_mut(&self.session_id) {
                stopped = !set.remove(&self.task_id);
                if set.is_empty() {
                    active.remove(&self.session_id);
                }
            }
        }
        if !stopped {
            let session = self.state.store.get_or_create_session(&self.session_id);
            let state = match self.finished_cleanly {
                true => session.map_or(SessionState::Failed, |session| session.state),
                false => SessionState::Failed,
            };
            let session_id = self.session_id.clone();
            let ended = mirk_core::protocol::EndedWork { session_id, state };
            self.state.tell_chats_working(Some(ended));
        }
        {
            let mut aborts = self
                .state
                .chat_abort_handles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if aborts
                .get(&self.session_id)
                .is_some_and(|(tid, _)| tid == &self.task_id)
            {
                aborts.remove(&self.session_id);
            }
        }
        // Whoever stopped the turn resets the session too. A second event here could begin the next
        // message of the queue, and that reset would then hit it.
        if !self.finished_cleanly && !stopped {
            // The session keeps its task and its queue, so that the next start tells in the chat
            // what became of them. An event here would take the next message from the queue.
            if self.state.is_closing() {
                if let Some(draft) = draft {
                    self.state.save_draft(&self.session_id, draft);
                }
                return;
            }
            self.state
                .end_broken_turn(&self.session_id, &self.task_id, draft);
        }
    }
}

impl AppState {
    /// A turn ended without saying so: Mirk itself failed. The chat keeps what was written and tells
    /// what happened, because nobody waits for the reply to the request.
    fn end_broken_turn(&self, session_id: &str, task_id: &str, draft: Option<drafts::Draft>) {
        self.steps.end(session_id, Some(task_id));
        let Ok(machine) = self.store.get_or_create_session(session_id) else {
            return;
        };
        let works = matches!(
            machine.state,
            SessionState::Planning
                | SessionState::WaitingSkillConfirm
                | SessionState::Executing
                | SessionState::Verifying
        );
        let task = machine.active_task.as_ref();
        let Some(task) = task.filter(|task| works && task.task_id == task_id) else {
            return;
        };
        let reason = "This turn stopped because of an error in Mirk itself. The log of the daemon has the details.";
        let failed = SessionEvent::TaskFailed {
            reason: reason.to_string(),
        };
        let thread = task.chat.as_ref().map(|chat| &chat.thread_id);
        let thread = thread.and_then(|id| self.store.get_thread(id).ok()?);
        if let Some(thread) = thread {
            let kept = draft.and_then(|draft| draft.broken_by(reason));
            let status = StatusCode::INTERNAL_SERVER_ERROR;
            let message = kept.unwrap_or_else(|| ChatMessageRecord {
                work: Some(AnswerWork::of(task_id)),
                ..failed_turn_message(&thread, task_id, status, reason)
            });
            let item = failed_turn_item(&thread, task_id, &task.prompt);
            if let Err(err) = self.store.note_cut_start(task_id) {
                warn!("Could not note that the work on a plan was cut off: {err:#}");
            }
            if self
                .record_chat_step(session_id, &item, &message, failed.clone())
                .is_ok()
            {
                return;
            }
        }
        let _ = self.apply_event_at(session_id, failed, Some(machine.transition_seq));
    }

    /// The chat got messages that belong to no running turn: open pages read it again.
    fn tell_chat_changed(&self, thread: &mirk_store::ChatThreadSummary) {
        let _ = self.events_tx.send(ServerWsEvent::ChatChanged {
            session_id: thread.session_id.clone(),
            thread_id: thread.thread_id.clone(),
        });
    }

    /// Says what happens before a model has the message.
    fn tell_stage(&self, thread: &mirk_store::ChatThreadSummary, detail: &str) {
        let _ = self.events_tx.send(ServerWsEvent::AgentStageActivity {
            session_id: thread.session_id.clone(),
            agent_source: String::new(),
            model_name: String::new(),
            phase: "thinking".to_string(),
            detail: detail.to_string(),
            subagent_label: None,
            progress_pct: 10,
        });
    }

    /// The lists of chats look different now.
    fn tell_chats_changed(&self) {
        let _ = self.events_tx.send(ServerWsEvent::ChatsChanged);
    }

    /// The sessions of the chats in which a turn runs or is about to.
    fn working_sessions(&self) -> Vec<String> {
        let chats = self
            .in_flight_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut sessions: Vec<_> = chats.keys().cloned().collect();
        sessions.sort();
        sessions
    }

    fn tell_chats_working(&self, ended: Option<mirk_core::protocol::EndedWork>) {
        let session_ids = self.working_sessions();
        // Its next message has begun already.
        let ended = ended.filter(|ended| !session_ids.contains(&ended.session_id));
        let _ = self
            .events_tx
            .send(ServerWsEvent::ChatsWorking { session_ids, ended });
    }

    fn broadcast_session_snapshot(&self, machine: &mirk_core::SessionMachine) {
        let _ = self.events_tx.send(ServerWsEvent::SessionSnapshot {
            session_id: machine.session_id.clone(),
            state: machine.state,
            transition_seq: machine.transition_seq,
            pending_queue: machine.pending_queue.iter().cloned().collect(),
            last_arbiter_score: machine.last_arbiter_score,
        });
    }

    /// Whether a turn runs in this chat, or is about to.
    fn has_chat_worker(&self, session_id: &str) -> bool {
        self.in_flight_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .is_some_and(|set| !set.is_empty())
    }

    /// Detects and unlocks a session whose persisted SQLite state claims to be mid-execution
    /// (`PLANNING`, `WAITING_SKILL_CONFIRM`, `EXECUTING`, `VERIFYING`) or holding an idle queue
    /// when zero live workers or bridge jobs exist in memory for that session.
    fn heal_stranded_chat_session(&self, session_id: &str) {
        if self.has_chat_worker(session_id) {
            return;
        }
        let has_bridge_job = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|j| j.session_id == session_id);
        if has_bridge_job {
            return;
        }
        let Ok(machine) = self.store.get_or_create_session(session_id) else {
            return;
        };
        let stranded_active = matches!(
            machine.state,
            SessionState::Planning
                | SessionState::WaitingSkillConfirm
                | SessionState::Executing
                | SessionState::Verifying
        );
        let stranded_idle_backlog = !machine.state.is_locked() && machine.has_next();
        if !stranded_active && !stranded_idle_backlog {
            return;
        }
        if let Ok((healed, promoted)) = self.store.force_reset_session(
            session_id,
            false,
            "Recovered stranded session state automatically",
            None,
        ) {
            self.broadcast_session_snapshot(&healed);
            self.begin_promoted(&healed, promoted);
        }
    }

    /// The next message of a queue has taken the session, so its turn begins.
    fn begin_promoted(
        &self,
        machine: &mirk_core::SessionMachine,
        promoted: Option<(
            mirk_core::state_machine::PendingCommand,
            mirk_core::state_machine::TransitionRecord,
        )>,
    ) {
        let Some((next, record)) = promoted else {
            return;
        };
        let _ = self.events_tx.send(ServerWsEvent::StateTransitioned {
            session_id: machine.session_id.clone(),
            record,
            state: machine.state,
            pending_count: machine.pending_queue.len(),
        });
        if next.chat.is_some() {
            drop(self.spawn_chat_turn(machine.session_id.clone(), next.task_id));
        }
    }

    /// Whoever has it locked is the only one who works in the chat.
    fn chat_worker(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut workers = self.chat_workers.lock().unwrap_or_else(|e| e.into_inner());
        workers.retain(|_, worker| worker.strong_count() != 0);
        let entry = workers.entry(session_id.to_string()).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            *entry = Arc::downgrade(&lock);
            lock
        })
    }

    /// Serialize transcript writes and provider work for an individual session. A dropped
    /// HTTP connection does not cancel the provider or strand later messages.
    fn spawn_chat_turn(
        &self,
        session_id: String,
        task_id: String,
    ) -> tokio::task::JoinHandle<axum::response::Response> {
        let state = self.clone();
        self.in_flight_chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.clone())
            .or_default()
            .insert(task_id.clone());
        self.tell_chats_working(None);
        let lock = self.chat_worker(&session_id);
        let abort_map = Arc::clone(&self.chat_abort_handles);
        let session_for_abort = session_id.clone();
        let task_for_abort = task_id.clone();
        let (abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<tokio::task::AbortHandle>();
        let handle = tokio::spawn(async move {
            // Declared first, so released last: the next turn waits until this one is cleaned up.
            let _guard;
            let mut exec_guard = ChatTurnExecutionGuard {
                state: state.clone(),
                session_id: session_id.clone(),
                task_id: task_id.clone(),
                finished_cleanly: false,
            };
            _guard = lock.lock().await;
            if let Ok(my_abort) = abort_rx.try_recv() {
                if let Ok(mut aborts) = abort_map.lock() {
                    aborts.insert(session_id.clone(), (task_id.clone(), my_abort));
                }
            }
            // Not claimed: the next start tells in the chat that this message did not run.
            if state.is_closing() {
                exec_guard.finished_cleanly = true;
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Mirk is closing, so this message did not run. Send it again.",
                );
            }
            let chat = match state.store.claim_chat_turn(&session_id, &task_id) {
                Ok(chat) => chat,
                Err(err) => return internal_error("Loading queued chat", &err),
            };
            let Some(chat) = chat else {
                exec_guard.finished_cleanly = true;
                return json_error(
                    StatusCode::CONFLICT,
                    "This turn is no longer pending execution",
                );
            };
            let thread = state.store.get_thread(&chat.thread_id);
            let body = serde_json::from_value::<PostThreadMessageBody>(chat.request);
            let response = match (thread, body) {
                (Ok(Some(thread)), Ok(body))
                    if thread.session_id == session_id && chat.needs_resubmission =>
                {
                    reject_chat_turn(
                        &state,
                        &thread,
                        &task_id,
                        &body.prompt,
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "This queued message was saved by an older version without its execution settings. Send it again to run it.",
                    )
                }
                (Ok(Some(thread)), Ok(body)) if thread.session_id == session_id => {
                    run_chat_message(state.clone(), thread, task_id.clone(), body, chat.approval)
                        .await
                }
                (Err(err), _) => internal_error("Reading the chat thread", &err),
                (_, Err(err)) => internal_error("Reading the saved chat request", &err),
                _ => json_error(StatusCode::NOT_FOUND, "Chat thread no longer exists"),
            };
            if response.status().is_success() {
                exec_guard.finished_cleanly = true;
            } else {
                let draft = state.drafts.get(&session_id);
                let draft = draft.filter(|draft| draft.task_id() == task_id);
                state.end_broken_turn(&session_id, &task_id, draft);
                exec_guard.finished_cleanly = true;
            }
            response
        });
        let abort_handle = handle.abort_handle();
        let _ = abort_tx.send(abort_handle.clone());
        if let Ok(mut aborts) = self.chat_abort_handles.lock() {
            aborts
                .entry(session_for_abort)
                .or_insert_with(|| (task_for_abort, abort_handle));
        }
        handle
    }
}

/// Says in the chat why there is no answer.
fn failed_turn_message(
    thread: &mirk_store::ChatThreadSummary,
    task_id: &str,
    status: StatusCode,
    reason: &str,
) -> ChatMessageRecord {
    let source = if status == StatusCode::SERVICE_UNAVAILABLE {
        "Mirk SDK Manager"
    } else {
        "Mirk"
    };
    ChatMessageRecord {
        message_id: format!("error-{task_id}"),
        thread_id: thread.thread_id.clone(),
        seq: 0,
        role: "assistant".into(),
        content: reason.into(),
        model_slug: None,
        model_name: Some(source.into()),
        effort: None,
        selection_reason: (status == StatusCode::CONFLICT)
            .then(|| "Project directory unavailable".into()),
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

fn failed_turn_item(
    thread: &mirk_store::ChatThreadSummary,
    task_id: &str,
    prompt: &str,
) -> ThreadTaskItem {
    ThreadTaskItem {
        task_id: task_id.into(),
        thread_id: thread.thread_id.clone(),
        step_index: 0,
        title: prompt.chars().take(72).collect(),
        status: "failed".into(),
        model_name: String::new(),
        effort: String::new(),
    }
}

fn reject_chat_turn(
    state: &AppState,
    thread: &mirk_store::ChatThreadSummary,
    task_id: &str,
    prompt: &str,
    status: StatusCode,
    reason: &str,
) -> axum::response::Response {
    let msg = failed_turn_message(thread, task_id, status, reason);
    let task = failed_turn_item(thread, task_id, prompt);
    if let Err(err) = state.record_chat_step(
        &thread.session_id,
        &task,
        &msg,
        SessionEvent::TaskFailed {
            reason: reason.into(),
        },
    ) {
        return internal_error("Recording the failed chat request", &err);
    }
    (
        status,
        Json(serde_json::json!({ "status": "failed", "error": reason })),
    )
        .into_response()
}

async fn run_chat_message(
    state: AppState,
    thread: mirk_store::ChatThreadSummary,
    task_id: String,
    body: PostThreadMessageBody,
    approval: ExecutionApproval,
) -> axum::response::Response {
    let began = tokio::time::Instant::now();
    let thread_id = thread.thread_id.clone();
    // What was written in a terminal comes before this message.
    state.sync_before_turn(&thread).await;
    let mut prior_messages = match state.store.list_messages(&thread_id) {
        Ok(messages) => messages,
        Err(err) => return internal_error("Loading chat history", &err),
    };
    // A resumed request already has its own prompt and approval card in the transcript.
    let user_id = format!("user-{task_id}");
    let gate_id = format!("gate-{task_id}");
    let saved = prior_messages.iter().find(|m| m.message_id == user_id);
    let written_at = saved.and_then(|m| utc_time(&m.created_at));
    let saved = saved.is_some();
    let own = [user_id.clone(), gate_id.clone()];
    let is_earlier = |m: &ChatMessageRecord| !own.contains(&m.message_id);
    prior_messages.retain(is_earlier);
    let plan_id = body.starts_plan.as_deref().filter(|_| !body.handoff);
    let aim = planning::Aim::of(body.plan_first, plan_id, &prior_messages);
    let (mut aim, not_begun) = match aim {
        Ok(aim) => (aim, None),
        Err(why) => (planning::Aim::Work, Some(why)),
    };
    let title = aim.title(&body.prompt);
    // The title of a remote session comes from claude.ai.
    let has_no_name = ["New chat", "Yeni Sohbet"].contains(&thread.title.as_str());
    let chat_title = mirk_bridge::chat_title(&body.prompt);
    if has_no_name && !chat_title.is_empty() && !remote_sessions::is_claude(&thread) {
        let _ = state.store.update_thread_title(&thread_id, &chat_title);
        state.tell_chats_changed();
    }

    if !saved {
        let user_msg = ChatMessageRecord {
            message_id: user_id,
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
            arbiter: None,
            pictures: body.pictures.clone(),
            work: None,
            planning: aim.mark(),
            plan_state: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        };
        if let Err(err) = state.store.append_message(&user_msg) {
            return internal_error("Saving the chat prompt", &err);
        }
        // One from the queue left it when the turn began; until now it was in neither of the two.
        state.tell_chat_changed(&thread);
    }
    if let Some(why) = not_begun {
        let conflict = StatusCode::CONFLICT;
        return reject_chat_turn(&state, &thread, &task_id, &title, conflict, why.error);
    }

    // A hand-off asks for a model of this computer.
    if !body.handoff {
        if cloud::is_codex(&thread) {
            return cloud::run_codex_message(state, thread, task_id, body.prompt).await;
        }
        if remote_sessions::is_claude(&thread) && !remote_sessions::is_gone(&state, &thread) {
            return remote_sessions::run_message(state, thread, task_id, body.prompt).await;
        }
        // Still in the queue from an earlier version, or from before the session was gone.
        if let Some(why) = cloud::read_only(&state, &thread) {
            let conflict = StatusCode::CONFLICT;
            return reject_chat_turn(&state, &thread, &task_id, &title, conflict, &why);
        }
    }

    let (state, working_dir) = match state.place_of(&thread).await {
        Ok(place) => place,
        Err(err) => {
            return reject_chat_turn(
                &state,
                &thread,
                &task_id,
                &title,
                StatusCode::CONFLICT,
                &err.to_string(),
            );
        }
    };
    let place = folders::place_of(thread.computer.as_deref(), &working_dir);
    let mut has_waited = false;
    let waits = |chat: &str, what| {
        has_waited = true;
        let other = state.store.get_thread(chat).ok().flatten();
        let words = match other.filter(|_| what == folders::Use::Works) {
            Some(other) => format!("Waiting for \"{}\" to finish", other.title),
            None => "Waiting until Mirk has written the files".to_string(),
        };
        state.tell_stage(&thread, &words);
    };
    let folders = Arc::clone(&state.folders);
    let what = match aim.plans() {
        true => folders::Use::Looks,
        false => folders::Use::Works,
    };
    let after_others = !aim.plans() && state.comes_after_others(&thread, body.beside);
    let hold = folders.enter(&place, &thread_id, what, after_others, waits);
    let hold = hold.await;
    let _watch = state.watch_copy(&thread, &task_id).await;
    if has_waited {
        prior_messages = match state.store.list_messages(&thread_id) {
            Ok(messages) => messages,
            Err(err) => return internal_error("Loading chat history", &err),
        };
        prior_messages.retain(is_earlier);
    }

    let context_tokens = context_of(&prior_messages);
    let subject = aim.subject(&body.prompt).to_string();
    let mut ongoing = ongoing_task::look_at(&subject, &prior_messages, context_tokens);
    aim.settle(&mut ongoing);
    let ongoing_task::Ongoing {
        profile,
        kept,
        still_wrong,
        is_unanswered,
        stands_for,
    } = ongoing;
    if let Some(task) = still_wrong {
        state.learn_that_it_is_wrong(&task);
    }
    let kept = kept.filter(|_| !body.handoff);
    let saver = body.token_saver;
    let mode = saver.routing_mode(body.mode);
    let arb_mode = body.arbiter_mode.unwrap_or(ArbiterMode::Auto);

    // The terminal and the skills of a chat are of this computer.
    let is_far = state.computer.is_some();
    let (providers, active_models) = refresh_live_providers_and_router(&state).await;
    if active_models.is_empty() {
        return reject_chat_turn(
            &state,
            &thread,
            &task_id,
            &title,
            StatusCode::SERVICE_UNAVAILABLE,
            "No connected provider is available. Connect a provider before sending this request.",
        );
    }

    state.ensure_usage_warmed(&providers).await;
    let limit_status = state.model_limit_status(&providers);
    state.look_at_limits(&providers, LimitQuestion::BeforeTurn);
    let is_exhausted = |slug: &str| limit_status.get(slug).map(|s| s.exhausted).unwrap_or(false);
    // Enabled + available + router-runnable (API-only models are not runnable through the
    // chat path yet); a pinned model is forced in when it is runnable and not exhausted.
    let judge_pool_slugs = state.judge_slugs(&active_models, &is_exhausted);
    let mut allowed_slugs = state.chat_allowed_slugs(
        &active_models,
        body.model_override.as_deref(),
        &is_exhausted,
    );
    let source = body
        .handoff
        .then(|| handoff_source(&thread.source_agent, &prior_messages, &active_models));
    if allowed_slugs.is_empty() && !body.handoff {
        // Every model is at its limit: still try (limits may have reset meanwhile)
        allowed_slugs = state.chat_allowed_slugs(&active_models, None, &|_| false);
    }
    let mut pinned_fallback_note: Option<String> = None;
    if let Some((_, source_provider)) = &source {
        if let Some(target) = &body.model_override {
            allowed_slugs.retain(|slug| slug == target);
        } else if let Some(source_provider) = source_provider {
            for model in &active_models {
                if model.provider_id == *source_provider {
                    allowed_slugs.remove(&model.slug);
                }
            }
        }
    } else if let Some(ref pinned) = body.model_override {
        if !pinned.is_empty() && pinned != "auto" {
            if allowed_slugs.contains(pinned) && !is_exhausted(pinned) {
                let mut single = HashSet::new();
                single.insert(pinned.clone());
                allowed_slugs = single;
            } else if is_exhausted(pinned) {
                pinned_fallback_note = Some(
                    "The selected model hit its limit; switched to automatic selection".to_string(),
                );
            } else if let Some(m) = active_models
                .iter()
                .find(|m| &m.slug == pinned && m.restricted)
            {
                let why = m
                    .restriction_reason
                    .as_deref()
                    .unwrap_or("Restricted on current account");
                pinned_fallback_note = Some(format!(
                    "{} ({why}); switched to automatic selection",
                    m.name
                ));
            } else {
                // Gone from the provider's list, API-only (no chat path yet) or not connected.
                pinned_fallback_note = Some(
                    "The selected model is not available right now; switched to automatic selection"
                        .to_string(),
                );
            }
        }
    }

    let pictures = match state.picture_files(&thread_id, &body.pictures) {
        Ok(files) => files,
        Err(why) => {
            let gone = StatusCode::GONE;
            return reject_chat_turn(&state, &thread, &task_id, &title, gone, why);
        }
    };
    if !pictures.is_empty() {
        let can_see = |model: &ProviderModelSpec| {
            let report = providers
                .iter()
                .find(|p| p.provider_id == model.provider_id);
            report.is_some_and(|report| state.agent_turns.can_ask(report))
        };
        let seeing = active_models.iter().filter(|m| can_see(m));
        let seeing: HashSet<&str> = seeing.map(|m| m.slug.as_str()).collect();
        allowed_slugs.retain(|slug| seeing.contains(slug.as_str()));
        if allowed_slugs.is_empty() {
            let why = "The chosen model cannot look at pictures here. Choose Auto or a model of \
                       Claude, Codex or Antigravity, or send the message without pictures.";
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            return reject_chat_turn(&state, &thread, &task_id, &title, status, why);
        }
    }

    if aim.plans() {
        let planners = planning::planners(&state.agent_turns, &providers, &active_models);
        let pinned = body
            .model_override
            .as_deref()
            .filter(|_| allowed_slugs.len() == 1);
        let pinned = pinned.and_then(|slug| active_models.iter().find(|m| m.slug == slug));
        allowed_slugs.retain(|slug| planners.contains(slug));
        if allowed_slugs.is_empty() {
            let why = planning::nobody_plans(pinned.map(|model| model.name.as_str()));
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            return reject_chat_turn(&state, &thread, &task_id, &title, status, &why);
        }
    }

    prefer_requested_effort(&active_models, &mut allowed_slugs, body.effort_override);
    let is_pinned_active = body
        .model_override
        .as_deref()
        .is_some_and(|p| !p.is_empty() && p != "auto")
        && pinned_fallback_note.is_none();
    if !is_pinned_active && !body.handoff {
        allowed_slugs = state.without_recent_failures(allowed_slugs);
    }
    // "Apply it now" belongs to the task before it, so the same model goes on with the same effort.
    // Only a new choice of the person changes that, or a model that cannot be used any more.
    let has_kept_model = !is_pinned_active
        && kept
            .as_ref()
            .is_some_and(|kept| allowed_slugs.contains(&kept.slug));
    let mut may_take_over = allowed_slugs.clone();
    if let Some(kept) = kept.as_ref().filter(|_| has_kept_model) {
        allowed_slugs = HashSet::from([kept.slug.clone()]);
    }
    let may_stay = !is_pinned_active && !body.handoff && kept.is_none();
    let seat = may_stay.then_some(&thread).and_then(|thread| {
        let known = (&providers[..], &active_models[..]);
        let now = written_at.unwrap_or_else(Utc::now);
        state.seat_in(thread, &prior_messages, known, context_tokens, now)
    });
    let kept_effort = kept
        .as_ref()
        .and_then(|kept| kept.effort)
        .filter(|_| body.effort_override.is_none());
    let effort_for = |spec: &ProviderModelSpec, routed: Option<EffortLevel>| {
        let same = kept_effort.and_then(|level| ongoing_task::nearest_effort(spec, level));
        spec.chat_effort(body.effort_override, same.or(routed))
    };

    let (routing, decomposition) = state
        .router
        .lock()
        .ok()
        .map(|r| {
            // The model that makes a plan also carries it out.
            let is_work = matches!(aim, planning::Aim::Work);
            let decomp = if !is_pinned_active && !body.handoff && kept.is_none() && is_work {
                plan_task(
                    &r,
                    &thread.session_id,
                    &profile,
                    context_tokens,
                    mode,
                    CHAT_TURN_BUDGET_USD,
                    &HashSet::new(),
                    Some(&allowed_slugs),
                    body.effort_override,
                )
            } else {
                None
            };
            let rt = decomp
                .as_ref()
                .map(|d| d.monolithic_routing.clone())
                .or_else(|| {
                    r.route_with_connections(
                        &thread.session_id,
                        &profile,
                        mode,
                        CHAT_TURN_BUDGET_USD,
                        &HashSet::new(),
                        Some(&allowed_slugs),
                        body.effort_override,
                    )
                });
            let next = staying::NextMessage {
                prompt: stands_for.as_deref().unwrap_or(&body.prompt),
                task: &profile,
                models: &active_models,
                allowed: &allowed_slugs,
                mode,
                effort: body.effort_override,
                is_unanswered,
            };
            next.settle(&r, seat.as_ref(), rt, decomp)
        })
        .unwrap_or((None, None));

    let is_multi_agent = decomposition.as_ref().is_some_and(|d| d.is_multi_agent);

    let Some(mut chosen_spec) = routing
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
                .and_then(|ov| {
                    active_models
                        .iter()
                        .find(|m| &m.slug == ov && router_runnable(m))
                })
        })
        .or_else(|| {
            active_models
                .iter()
                .find(|m| allowed_slugs.contains(&m.slug))
        })
        .or_else(|| active_models.iter().find(|m| router_runnable(m)))
        .filter(|m| !body.handoff || allowed_slugs.contains(&m.slug))
        .cloned()
    else {
        return reject_chat_turn(
            &state,
            &thread,
            &task_id,
            &title,
            StatusCode::SERVICE_UNAVAILABLE,
            "No eligible model is available for this request.",
        );
    };

    // The router may name a model whose provider is no longer ready (override / allow-list
    // paths): answer with an error instead of panicking the request task.
    let Some(mut chosen_provider) = providers
        .iter()
        .find(|p| p.provider_id == chosen_spec.provider_id && p.ready)
        .cloned()
    else {
        return reject_chat_turn(
            &state,
            &thread,
            &task_id,
            &title,
            StatusCode::SERVICE_UNAVAILABLE,
            "The selected model's provider is not connected. Pick another model.",
        );
    };

    let routed = routing.as_ref().map(|decision| decision.selected_effort);
    let mut chosen_effort = match effort_for(&chosen_spec, routed) {
        Ok(level) => level
            .map_or(PROVIDER_DEFAULT, EffortLevel::label)
            .to_string(),
        Err(err) => {
            return reject_chat_turn(
                &state,
                &thread,
                &task_id,
                &title,
                StatusCode::UNPROCESSABLE_ENTITY,
                &err.to_string(),
            );
        }
    };
    let mut reason = if is_multi_agent {
        decomposition
            .as_ref()
            .map(|d| d.rationale.clone())
            .unwrap_or_default()
    } else {
        routing
            .as_ref()
            .filter(|_| chosen_effort != PROVIDER_DEFAULT)
            .map(|r| r.selection_reason.clone())
            .unwrap_or_else(|| format!("Selected via {} SDK", chosen_provider.company_name))
    };
    if has_kept_model || kept_effort.is_some() {
        let did_not_pass = kept.as_ref().is_some_and(|kept| kept.did_not_pass);
        let same = match (has_kept_model, kept_effort.is_some()) {
            (_, true) if did_not_pass => {
                &format!("Goes on at {chosen_effort}, because the last try did not pass")
            }
            (true, true) => "Goes on with the same model and effort",
            (true, false) => "Goes on with the same model",
            _ => "Goes on with the same effort",
        };
        reason = format!("{same} · {reason}");
    }
    if let Some(note) = &pinned_fallback_note {
        reason = format!("{note} · {reason}");
    }

    let user_picked_skills: Vec<String> = body.attached_skills.clone().unwrap_or_default();
    let rec_skills: Vec<String> = body.attached_skills.clone().unwrap_or_else(|| {
        // Real DevSly catalog matches; the built-in list only when the catalog is not loaded.
        let live: Vec<String> = state
            .devsly
            .skill_index()
            .map(|ix| ix.search(&subject, 3))
            .unwrap_or_default()
            .into_iter()
            .map(|h| h.name)
            .collect();
        if !live.is_empty() {
            return live;
        }
        state
            .skills
            .lock()
            .ok()
            .map(|s| s.recommend(&subject, profile.category))
            .map(|sr| {
                sr.recommended
                    .iter()
                    .map(|s| s.mcp_tool_name.clone())
                    .collect()
            })
            .unwrap_or_default()
    });

    let planned_display_label = if is_multi_agent {
        decomposition
            .as_ref()
            .map(|d| {
                d.steps
                    .iter()
                    .map(|s| s.routing.selected_model_name.as_str())
                    .collect::<Vec<_>>()
                    .join(" → ")
            })
            .unwrap_or_else(|| chosen_spec.name.clone())
    } else {
        chosen_spec.name.clone()
    };

    let permission_mode = body.permission_mode;
    let requires_approval = match &aim {
        planning::Aim::Work => needs_approval(&body.prompt, &body),
        planning::Aim::Plan { .. } => false,
        // Whoever starts a plan has read what is going to happen.
        planning::Aim::Start(_) => mirk_core::requires_approval_for_mode(
            &body.prompt,
            permission_mode.unwrap_or(mirk_core::PermissionMode::Ask),
        ),
    };

    // Claude Code, Codex and Antigravity ask during the turn, where the person sees what for.
    let can_ask = |provider: ProviderId| {
        let report = providers.iter().find(|p| p.provider_id == provider);
        report.is_some_and(|p| state.agent_turns.can_ask(p))
    };
    let planned_can_ask = match decomposition.as_ref().filter(|_| is_multi_agent) {
        Some(plan) => plan.steps.iter().all(|step| {
            let slug = &step.routing.selected_model_slug;
            let model = active_models.iter().find(|m| m.slug == *slug);
            model.is_some_and(|m| can_ask(m.provider_id))
        }),
        None => can_ask(chosen_spec.provider_id),
    };
    let is_open = approval != ExecutionApproval::Granted;
    let needs_gate = requires_approval && is_open;
    let starts = aim.started().is_some();
    let ask_during_turn = (needs_gate || starts && is_open)
        && permission_mode == Some(mirk_core::PermissionMode::Ask)
        && planned_can_ask;
    let exec_perm = match starts && !ask_during_turn && !needs_gate {
        true => exec_permission(permission_mode, ExecutionApproval::Granted),
        false => exec_permission(permission_mode, approval),
    };
    if ask_during_turn || aim.plans() {
        let session_id = &thread.session_id;
        if let Err(err) = state.store.drop_final_approval(session_id, &task_id) {
            return internal_error("Starting the turn", &err);
        }
    }
    if ask_during_turn {
        // Another model may take over only if it asks as well.
        let askers = active_models.iter().filter(|m| can_ask(m.provider_id));
        let askers: HashSet<String> = askers.map(|m| m.slug.clone()).collect();
        may_take_over.retain(|slug| askers.contains(slug));
    }

    if needs_gate && !ask_during_turn {
        let gate_task = ThreadTaskItem {
            task_id: task_id.clone(),
            thread_id: thread_id.clone(),
            step_index: 1,
            title: title.chars().take(72).collect(),
            status: "waiting_approval".to_string(),
            model_name: planned_display_label.clone(),
            effort: chosen_effort.clone(),
        };
        let gate_msg = ChatMessageRecord {
            message_id: gate_id,
            thread_id: thread_id.clone(),
            seq: 0,
            role: "assistant".to_string(),
            content: format!(
                "**Your approval is needed** before **{1}** (`Effort: {2}`) works on: `{0}`\n\nIf you approve, it may change files in this project folder for this request.",
                body.prompt.chars().take(60).collect::<String>(),
                planned_display_label,
                chosen_effort
            ),
            model_slug: Some(chosen_spec.slug.clone()),
            model_name: Some(planned_display_label),
            effort: Some(chosen_effort.clone()),
            selection_reason: Some(reason),
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: None,
            pictures: Vec::new(),
            work: None,
            planning: None,
            plan_state: None,
            needs_approval: true,
            created_at: Utc::now().to_rfc3339(),
        };
        if let Err(err) = state.record_chat_step(
            &thread.session_id,
            &gate_task,
            &gate_msg,
            SessionEvent::RequestExecutionApproval,
        ) {
            return internal_error("Saving the approval request", &err);
        }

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
                "messages": marked(&messages),
                "tasks": tasks,
                "session": session.map(mirk_core::SessionMachine::for_page),
                "routing": routing,
                "decomposition": decomposition,
            })),
        )
            .into_response();
    }

    if let Err(err) = state.handle_apply_event(
        &thread.session_id,
        SessionEvent::PlanReady {
            selected_engine: chosen_spec.provider_id.engine_family(),
            recommended_skills: rec_skills.clone(),
            skills_need_confirm: false,
        },
    ) {
        return internal_error("Starting the selected provider", &err);
    }

    let compact_start = if body.handoff {
        0
    } else {
        prior_messages
            .iter()
            .rposition(|m| m.model_slug.as_deref() == Some(COMPACT_CHECKPOINT_SLUG))
            .unwrap_or(0)
    };
    let history_pairs: Vec<(String, String)> = prior_messages[compact_start..]
        .iter()
        .filter(|m| {
            let note = Note::of(&m.message_id);
            if note == Some(Note::Gate) || !body.handoff && note == Some(Note::Error) {
                return false;
            }
            let control_message = m.role == "user" && m.content == DEFAULT_HANDOFF_REQUEST;
            !body.handoff || !control_message
        })
        .map(|m| {
            let role = if body.handoff && Note::of(&m.message_id) == Some(Note::Error) {
                "status".to_string()
            } else {
                m.role.clone()
            };
            let content = if m.model_slug.as_deref() == Some(COMPACT_CHECKPOINT_SLUG) {
                if let (Some(a), Some(b)) = (m.content.find("<think>"), m.content.find("</think>"))
                {
                    m.content[a + "<think>".len()..b].trim().to_string()
                } else {
                    m.content.clone()
                }
            } else {
                m.as_text()
            };
            (role, content)
        })
        .collect();
    let capsule = if let Some((from, _)) = source {
        let mut files = match state.store.imported_thread_files(&thread_id) {
            Ok(files) => files,
            Err(err) => return internal_error("Reading files for the handoff", &err),
        };
        files.extend(
            prior_messages
                .iter()
                .filter_map(|m| m.code_diff.as_ref().map(|d| d.file_path.clone())),
        );
        Some(compile_handoff_capsule(
            &from,
            &chosen_spec.name,
            &chosen_effort,
            &history_pairs,
            &files,
        ))
    } else {
        None
    };

    // Runtime telemetry for Mirk's 95.0 internal quality scorecard & Arbiter audit.
    let mut all_relay_budgets_satisfied = true;
    let mut contracts_preserved = true;
    let mut failover_recoveries = 0usize;
    let mut pipeline_steps_summary: Vec<PipelineStepSummary> = Vec::new();
    let mut final_worker_spec = chosen_spec.clone();
    let mut final_worker_provider = chosen_provider.clone();
    let mut final_worker_effort = chosen_effort.clone();
    // The chat's session with a tool, and what was said since it last answered here.
    let session_with = |report: &ProviderProbeReport| {
        let goes_on = || state.session_that_goes_on(&thread, &prior_messages, report);
        let (session, own) = (!body.handoff).then(goes_on).flatten()?;
        Some((session.id, own.turns_since(&prior_messages)))
    };
    let chat_session = session_with(&chosen_provider).filter(|_| !is_multi_agent);
    let terminal_context = |news: Option<&terminal::Since>| {
        let terminals = (!is_far).then_some(&state.terminals)?;
        terminals.build_ai_context_capsule(&thread_id, &working_dir, news)
    };
    // A session that goes on knows what it has done itself and what it was shown before.
    let shown = chat_session
        .as_ref()
        .filter(|(_, others)| others.is_empty())
        .and_then(|_| terminal::Since::last_message(&prior_messages));
    let mut terminal_context_capsule = terminal_context(None);
    let mut news_capsule = shown.as_ref().map(|shown| terminal_context(Some(shown)));

    // Live DevSly data (WHOIS / DNS / IP / headers) when the message asks about a domain.
    let devsly_lookups = if body.handoff {
        Vec::new()
    } else {
        let wanted = mirk_bridge::devsly::detect_network_lookups(&body.prompt);
        if !wanted.is_empty() && state.devsly.api_key().is_some() {
            let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
                session_id: thread.session_id.clone(),
                agent_source: "devsly".to_string(),
                model_name: chosen_spec.name.clone(),
                phase: "checking".to_string(),
                detail: format!(
                    "DevSly · {}",
                    wanted
                        .iter()
                        .map(|(k, t)| format!("{} {t}", k.label()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                subagent_label: Some("DevSly".to_string()),
                progress_pct: 20,
            });
        }
        state.devsly.lookups_for_prompt(&body.prompt).await
    };
    let picked_skills: Vec<String> = user_picked_skills
        .iter()
        .filter(|s| s.contains('/') && !s.contains(char::is_whitespace))
        .take(4)
        .cloned()
        .collect();
    let mut extra_context = String::new();
    // The Judge sees the same live data, so it can check the answer against it.
    let mut judged_request = match aim.started() {
        Some(plan) => plan.judged(&body.prompt),
        None => ongoing_task::words_of_the_task(&body.prompt, &prior_messages),
    };
    if !devsly_lookups.is_empty() {
        judged_request.lookups = mirk_bridge::devsly::lookup_context_block(&devsly_lookups);
    }
    if !body.pictures.is_empty() {
        judged_request.message.push_str(
            "\n[Pictures came with this request. If you cannot see them, do not hold that against \
             the answer.]",
        );
    }
    // Only until the chat has an answer that saw the files.
    let is_answer =
        |m: &&ChatMessageRecord| m.role == "assistant" && Note::of(&m.message_id).is_none();
    let last_answer = prior_messages.iter().rfind(is_answer);
    let last_answer = last_answer.map(|answer| answer.created_at.as_str());
    match state.store.files_differ_since(&thread_id, last_answer) {
        Ok(true) => extra_context.push_str(corrections::FILES_DIFFER),
        Ok(false) => {}
        Err(err) => warn!("Looking for earlier versions of a chat failed: {err:#}"),
    }
    if !devsly_lookups.is_empty() {
        extra_context.push_str(&mirk_bridge::devsly::lookup_context_block(&devsly_lookups));
    }
    if !picked_skills.is_empty() {
        extra_context.push_str(
            "[Agent skills the user picked from the DevSly catalog for this request. Read them \
on GitHub if your tools allow and follow what applies; never install anything without asking.]\n",
        );
        // What each skill does, from the catalog, so the model can use it even without a browser,
        // and where its SKILL.md is on disk when the user installed it.
        let index = state.devsly.skill_index();
        let installed: Vec<mirk_bridge::skill_install::InstalledSkill> = [
            mirk_bridge::skill_install::skills_dir(&working_dir),
            mirk_bridge::skill_install::skills_dir(state.devsly.home()),
        ]
        .iter()
        .filter(|_| !is_far)
        .flat_map(|d| mirk_bridge::skill_install::installed_in(d))
        .collect();
        for s in &picked_skills {
            let desc = index
                .as_ref()
                .and_then(|ix| ix.describe(s))
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            extra_context.push_str(&format!("- {s}{desc} (https://github.com/{s})\n"));
            for i in installed
                .iter()
                .filter(|i| i.repo.as_deref().is_some_and(|r| r.eq_ignore_ascii_case(s)))
            {
                extra_context.push_str(&format!(
                    "  Installed on this computer: read {} before you start.\n",
                    i.skill_md
                ));
            }
        }
    }
    // Only a tool that begins a session has to hear it. Nobody goes on in one of another folder.
    if let Some(words) = state.words_about_copy(&thread) {
        let whole = terminal_context_capsule.take().unwrap_or_default();
        terminal_context_capsule = Some(format!("{words}{whole}"));
    }
    if !extra_context.is_empty() {
        let with_extra = |capsule: Option<String>| match capsule {
            Some(t) => format!("{extra_context}\n{t}"),
            None => extra_context.clone(),
        };
        news_capsule = news_capsule.map(|capsule| Some(with_extra(capsule)));
        terminal_context_capsule = Some(with_extra(terminal_context_capsule));
    }

    let auto_finish = body.auto_finish.unwrap_or(false) && !body.handoff && !aim.plans();
    let used_checklist_in_turn = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Questions that were answered before are no steps of this request. Steps that get done during
    // this turn stay in the list, so that the numbers of the others do not change.
    let earlier_tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
    let mut no_steps: HashSet<String> = earlier_tasks
        .into_iter()
        .filter(|task| !matches!(task.status.as_str(), "pending" | "in_progress"))
        .map(|task| task.task_id)
        .collect();
    no_steps.insert(task_id.clone());
    let no_steps = Arc::new(no_steps);

    let sid = thread.session_id.as_str();
    state.drafts.begin(sid, &task_id, &thread_id);
    let steps = state.steps.begin(&state, &thread, &task_id);

    // Live progress of one provider call, labelled with the model that really runs. A relay step
    // must not replace the relay's own task list with the step's private checklist.
    let progress_for = |provider: &ProviderProbeReport,
                        spec: &ProviderModelSpec,
                        effort: &str,
                        owns_checklist: bool| {
        let stream_tx = state.events_tx.clone();
        let stream_sid = thread.session_id.clone();
        let stream_tid = task_id.clone();
        let stream_src = provider.provider_id.as_str().to_string();
        let stream_mname = spec.name.clone();
        let stream_effort = effort.to_string();
        let term_hub_cb = state.terminals.clone();
        let term_thread_id = thread_id.clone();
        let term_wdir = working_dir.clone();
        let store_cb = state.store.clone();
        let used_chk_cb = Arc::clone(&used_checklist_in_turn);
        let no_steps_cb = Arc::clone(&no_steps);
        let (plan_state, plan_thread) = (&state, &thread);
        let drafts = Arc::clone(&state.drafts);
        drafts.change(sid, &task_id, |d| d.runs(spec, effort));
        move |prog: mirk_bridge::MorseLiveProgress| match prog {
            mirk_bridge::MorseLiveProgress::Stage { phase, detail } => {
                // The tools' own protocols report these two only for what the tool did itself.
                if ["working", "approval"].contains(&phase.as_str()) {
                    drafts.change(&stream_sid, &stream_tid, drafts::Draft::works);
                }
                let _ = stream_tx.send(ServerWsEvent::AgentStageActivity {
                    session_id: stream_sid.clone(),
                    agent_source: stream_src.clone(),
                    model_name: stream_mname.clone(),
                    phase,
                    detail,
                    subagent_label: None,
                    progress_pct: 62,
                });
            }
            mirk_bridge::MorseLiveProgress::Draft {
                draft_markdown,
                detail,
            } => {
                let Some(whole) = drafts.shows(&stream_sid, &stream_tid, draft_markdown) else {
                    return;
                };
                let _ = stream_tx.send(ServerWsEvent::AgentStageActivity {
                    session_id: stream_sid.clone(),
                    agent_source: stream_src.clone(),
                    model_name: stream_mname.clone(),
                    phase: "writing".to_string(),
                    detail,
                    subagent_label: None,
                    progress_pct: 70,
                });
                plan_state.tell_text(&stream_sid, &stream_tid, whole);
            }
            ref term_ev @ mirk_bridge::MorseLiveProgress::TerminalCommand { .. } => {
                drafts.change(&stream_sid, &stream_tid, drafts::Draft::works);
                term_hub_cb.record_ai_progress(
                    &term_thread_id,
                    &stream_sid,
                    &term_wdir,
                    term_ev,
                    &stream_tx,
                );
            }
            mirk_bridge::MorseLiveProgress::Edited | mirk_bridge::MorseLiveProgress::Step(_) => {}
            mirk_bridge::MorseLiveProgress::TasksChanged { .. } if !owns_checklist => {}
            mirk_bridge::MorseLiveProgress::TasksChanged { tasks } => {
                let step = |task: &mirk_bridge::MorseTaskStep| {
                    Some(mirk_core::PlanStep {
                        id: None,
                        title: task.title.clone(),
                        status: mirk_core::StepStatus::from_tool(&task.status)?,
                    })
                };
                let steps = tasks.iter().filter_map(step).collect();
                let news = mirk_core::PlanNews::All(steps);
                agent_turns::note_plan(
                    plan_state,
                    plan_thread,
                    &stream_tid,
                    &stream_mname,
                    "",
                    news,
                );
                used_chk_cb.store(true, std::sync::atomic::Ordering::Relaxed);
                // The model only knows its steps; the other rows of the chat stay above them.
                let mut items = store_cb
                    .list_thread_tasks(&term_thread_id)
                    .unwrap_or_default();
                items.retain(|task| no_steps_cb.contains(&task.task_id));
                let above = items.iter().map(|task| task.step_index).max().unwrap_or(0);
                items.extend(
                    tasks
                        .into_iter()
                        .enumerate()
                        .map(|(idx, t)| ThreadTaskItem {
                            task_id: t.id,
                            thread_id: term_thread_id.clone(),
                            step_index: above + idx + 1,
                            title: t.title,
                            status: t.status,
                            model_name: stream_mname.clone(),
                            effort: stream_effort.clone(),
                        }),
                );
                let _ = store_cb.replace_thread_tasks(&term_thread_id, &items);
                broadcast_thread_tasks_raw(&store_cb, &stream_tx, &term_thread_id, &stream_sid);
            }
        }
    };
    let scope = TurnScope {
        state: &state,
        thread: &thread,
        task_id: &task_id,
        working_dir: &working_dir,
        permission: exec_perm,
        ask_during_turn,
        plans: aim.plans(),
        found_plan: Default::default(),
        saver,
        note: Mutex::default(),
        checks: Mutex::default(),
        said: Mutex::default(),
        pictures,
        plan_pictures: aim
            .started()
            .and_then(|plan| state.picture_files(&thread_id, &plan.pictures).ok())
            .unwrap_or_default(),
        is_plan_fresh: aim.started().is_some_and(|plan| plan.is_fresh()),
        pictures_in: Mutex::default(),
        left_behind: Mutex::default(),
        times: Mutex::default(),
        steps,
        changes: changes::Keeper::new(&state, &thread, &task_id, &working_dir, hold),
    };
    // What the model is to do, for one that knows nothing of the chat.
    let whole_request = match aim.started() {
        Some(plan) => plan.words(&body.prompt, false),
        None => body.prompt.clone(),
    };
    // The session this message's own answer ran in: what follows it goes on there.
    let mut pass_session: Option<String> = None;
    let mut passes = 0;
    // Finished steps of a relay that failed later: their files are on disk, so the user sees them.
    let mut partial_relay: Option<String> = None;

    let turn_execution: Result<String, (ProviderProbeReport, ProviderModelSpec, String)> =
        if is_multi_agent {
            let plan = decomposition.as_ref().expect("checked is_multi_agent");
            let total_steps = plan.steps.len();

            // Pre-populate planned specialist steps in the thread's Tasks drawer.
            for step in &plan.steps {
                let sub_item = ThreadTaskItem {
                    task_id: format!("{task_id}-step-{}", step.subtask.step_index),
                    thread_id: thread_id.clone(),
                    step_index: step.subtask.step_index,
                    title: format!(
                        "[{}/{}] {}",
                        step.subtask.step_index, total_steps, step.subtask.title
                    ),
                    status: "pending".to_string(),
                    model_name: step.routing.selected_model_name.clone(),
                    effort: step.routing.selected_effort.label().to_string(),
                };
                let _ = state.store.upsert_chat_task(&sub_item);
            }

            let mut completed_relays: Vec<CompletedStepRelay> = Vec::with_capacity(total_steps);
            let mut step_outputs: Vec<(CompletedStepRelay, String)> =
                Vec::with_capacity(total_steps);
            let mut runtime_excluded: HashSet<String> = HashSet::new();
            let mut pipeline_failure: Option<(ProviderProbeReport, ProviderModelSpec, String)> =
                None;

            for (idx, step) in plan.steps.iter().enumerate() {
                let sub_task_id = format!("{task_id}-step-{}", step.subtask.step_index);

                // Resolve active specialist for this step (re-routing if an earlier step marked it exhausted).
                let mut resolved = if !runtime_excluded.contains(&step.routing.selected_model_slug)
                {
                    active_models
                        .iter()
                        .find(|m| m.slug == step.routing.selected_model_slug && router_runnable(m))
                        .and_then(|spec| {
                            providers
                                .iter()
                                .find(|p| p.provider_id == spec.provider_id && p.ready)
                                .map(|prov| (spec.clone(), prov.clone()))
                        })
                } else {
                    None
                };

                if resolved.is_none() {
                    let rem: HashSet<String> = allowed_slugs
                        .difference(&runtime_excluded)
                        .cloned()
                        .collect();
                    let rerouted = state.router.lock().ok().and_then(|r| {
                        r.route_with_connections(
                            &thread.session_id,
                            &step.subtask.profile,
                            mode,
                            2.0,
                            &HashSet::new(),
                            Some(&rem),
                            body.effort_override,
                        )
                    });
                    if let Some(rt) = rerouted {
                        resolved = active_models
                            .iter()
                            .find(|m| m.slug == rt.selected_model_slug && router_runnable(m))
                            .and_then(|spec| {
                                providers
                                    .iter()
                                    .find(|p| p.provider_id == spec.provider_id && p.ready)
                                    .map(|prov| (spec.clone(), prov.clone()))
                            });
                    }
                }

                let Some((mut step_spec, mut step_provider)) = resolved else {
                    let _ = state.store.update_task_status(&sub_task_id, "failed");
                    pipeline_failure = Some((
                        chosen_provider.clone(),
                        chosen_spec.clone(),
                        format!(
                            "No connected specialist available for step {}/{} ({})",
                            idx + 1,
                            total_steps,
                            step.subtask.title
                        ),
                    ));
                    break;
                };

                let mut step_effort = step_spec
                    .chat_effort(body.effort_override, Some(step.routing.selected_effort))
                    .ok()
                    .flatten()
                    .map_or(PROVIDER_DEFAULT, EffortLevel::label)
                    .to_string();

                let _ = state.store.upsert_chat_task(&ThreadTaskItem {
                    task_id: sub_task_id.clone(),
                    thread_id: thread_id.clone(),
                    step_index: step.subtask.step_index,
                    title: format!(
                        "[{}/{}] {}",
                        step.subtask.step_index, total_steps, step.subtask.title
                    ),
                    status: "in_progress".to_string(),
                    model_name: step_spec.name.clone(),
                    effort: step_effort.clone(),
                });

                let downstream_titles: Vec<String> = plan.steps[idx + 1..]
                    .iter()
                    .map(|s| {
                        format!(
                            "{} ({})",
                            s.subtask.title,
                            s.subtask.profile.category.label()
                        )
                    })
                    .collect();

                let (step_prompt, step_relay_tokens) = if idx == 0 {
                    let mut p = format!(
                        "[MIRK SEAMLESS MULTI-AGENT PIPELINE — STEP 1/{total_steps}]\n\
Role: {} ({})\n\
Overarching User Request:\n{}\n",
                        step.subtask.title,
                        step.subtask.profile.category.label(),
                        body.prompt
                    );
                    if !downstream_titles.is_empty() {
                        p.push_str(&format!(
                            "\nUpcoming Downstream Specialists (establish clean interfaces/types for them; focus strictly on your step): {}\n",
                            downstream_titles.join(" -> ")
                        ));
                    }
                    p.push_str(&format!(
                        "\n[YOUR ASSIGNED SUB-TASK — STEP 1/{total_steps}]\n{}\n\n\
Write in the exact same human language as the Overarching User Request.\n",
                        step.subtask.objective
                    ));
                    if let Some(ref term_ctx) = terminal_context_capsule {
                        p.push('\n');
                        p.push_str(term_ctx);
                    }
                    (p, 0usize)
                } else {
                    let baton = compile_relay_baton(
                        &body.prompt,
                        step,
                        total_steps,
                        &completed_relays,
                        &downstream_titles,
                    );
                    let mut relay_prompt = baton.prompt_for_agent;
                    if let Some(ref context) = terminal_context_capsule {
                        relay_prompt.push('\n');
                        relay_prompt.push_str(context);
                    }
                    all_relay_budgets_satisfied &= baton.budget_satisfied;
                    contracts_preserved &= baton.contracts_preserved;
                    let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
                        session_id: thread.session_id.clone(),
                        agent_source: step_provider.provider_id.as_str().to_string(),
                        model_name: step_spec.name.clone(),
                        phase: "relaying".to_string(),
                        detail: format!(
                            "Step {}/{total_steps} · Relaying {} tokens -> {} ({})...",
                            idx + 1,
                            baton.baton_tokens,
                            step_spec.name,
                            step.subtask.profile.category.label()
                        ),
                        subagent_label: Some(format!("Step {}/{total_steps}", idx + 1)),
                        progress_pct: (20 + (idx * 55 / total_steps)) as u8,
                    });
                    (relay_prompt, baton.baton_tokens)
                };

                let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
                    session_id: thread.session_id.clone(),
                    agent_source: step_provider.provider_id.as_str().to_string(),
                    model_name: step_spec.name.clone(),
                    phase: "writing".to_string(),
                    detail: format!(
                        "Step {}/{total_steps} · {} executing {}...",
                        idx + 1,
                        step_spec.name,
                        step.subtask.title
                    ),
                    subagent_label: Some(step.subtask.profile.category.label().to_string()),
                    progress_pct: (30 + (idx * 55 / total_steps)) as u8,
                });

                let title = &step.subtask.title;
                let part = format!("Step {} of {total_steps} · {title}", idx + 1);
                scope.steps.part(&part);
                state.drafts.change(sid, &task_id, |d| {
                    d.runs_step(PipelineStepSummary {
                        step_index: idx + 1,
                        title: step.subtask.title.clone(),
                        category: step.subtask.profile.category.label().to_string(),
                        model_slug: String::new(),
                        model_name: String::new(),
                        effort: String::new(),
                        relay_tokens: step_relay_tokens,
                        touched_files: Vec::new(),
                        failover_from: None,
                    });
                });
                let step_history: &[(String, String)] = if idx == 0 { &history_pairs } else { &[] };
                let mut failover_from: Option<String> = None;
                let mut step_outcome = scope
                    .run(Call {
                        purpose: Purpose::Step,
                        report: &step_provider,
                        spec: &step_spec,
                        effort: &step_effort,
                        history: step_history,
                        prompt: &step_prompt,
                        tasks: &[],
                        auto_finish: false,
                        place: Place::Aside,
                        progress: Some(&progress_for(
                            &step_provider,
                            &step_spec,
                            &step_effort,
                            false,
                        )),
                    })
                    .await;

                // Automatic mid-pipeline failover so completed upstream steps are never lost!
                if let Err(ref first_err) = step_outcome {
                    let err_str = first_err.to_string();
                    let hit_limit = detect_limit_error(&err_str, Utc::now().timestamp());
                    if let Some(until) = hit_limit {
                        state.mark_limit_hit(
                            &providers,
                            &step_provider,
                            &step_spec,
                            until,
                            &err_str,
                        );
                        let fresh_limits = state.model_limit_status(&providers);
                        for (slug, st) in fresh_limits {
                            if st.exhausted {
                                runtime_excluded.insert(slug);
                            }
                        }
                    }
                    runtime_excluded.insert(step_spec.slug.clone());
                    let mut rem: HashSet<String> = allowed_slugs
                        .difference(&runtime_excluded)
                        .cloned()
                        .collect();
                    if hit_limit.is_some() && step_spec.provider_id == ProviderId::Antigravity {
                        rem = not_of(step_spec.provider_id, &active_models, rem);
                    }
                    if !rem.is_empty() && !agent_turns::must_stay_here(first_err) {
                        let fallback_rt = state.router.lock().ok().and_then(|r| {
                            r.route_with_connections(
                                &thread.session_id,
                                &step.subtask.profile,
                                mode,
                                2.0,
                                &HashSet::new(),
                                Some(&rem),
                                body.effort_override,
                            )
                        });
                        if let Some(alt_rt) = fallback_rt {
                            if let Some((alt_spec, alt_prov)) = active_models
                                .iter()
                                .find(|m| {
                                    m.slug == alt_rt.selected_model_slug && router_runnable(m)
                                })
                                .and_then(|spec| {
                                    providers
                                        .iter()
                                        .find(|p| p.provider_id == spec.provider_id && p.ready)
                                        .map(|prov| (spec.clone(), prov.clone()))
                                })
                            {
                                let alt_effort = alt_spec
                                    .chat_effort(body.effort_override, Some(alt_rt.selected_effort))
                                    .ok()
                                    .flatten()
                                    .map_or(PROVIDER_DEFAULT, EffortLevel::label)
                                    .to_string();
                                let prev_name = step_spec.name.clone();
                                let retry = scope
                                    .run(Call {
                                        purpose: Purpose::Step,
                                        report: &alt_prov,
                                        spec: &alt_spec,
                                        effort: &alt_effort,
                                        history: step_history,
                                        prompt: &step_prompt,
                                        tasks: &[],
                                        auto_finish: false,
                                        place: Place::Aside,
                                        progress: Some(&progress_for(
                                            &alt_prov,
                                            &alt_spec,
                                            &alt_effort,
                                            false,
                                        )),
                                    })
                                    .await;
                                // An error of a model that has worked on it is the one to show.
                                if !retry
                                    .as_ref()
                                    .is_err_and(|e| !agent_turns::must_stay_here(e))
                                {
                                    failover_from = Some(prev_name);
                                    failover_recoveries += 1;
                                    step_spec = alt_spec;
                                    step_provider = alt_prov;
                                    step_effort = alt_effort;
                                    step_outcome = retry;
                                }
                            }
                        }
                    }
                }

                match step_outcome {
                    Ok(step_out) => {
                        let diff_path = step_out.git_diff.as_ref().map(|d| d.file_path.clone());
                        let diff_lines = step_out.git_diff.as_ref().map(|d| d.lines.clone());
                        let relay = extract_completed_step_relay(
                            idx + 1,
                            total_steps,
                            &step.subtask.title,
                            step.subtask.profile.category,
                            &step_spec.slug,
                            &step_spec.name,
                            &step_effort,
                            &steps_first(&step_out.content),
                            diff_path.as_deref(),
                            diff_lines.as_deref(),
                            failover_from.clone(),
                        );
                        let _ = state.store.upsert_chat_task(&ThreadTaskItem {
                            task_id: sub_task_id,
                            thread_id: thread_id.clone(),
                            step_index: step.subtask.step_index,
                            title: format!(
                                "[{}/{}] {}",
                                step.subtask.step_index, total_steps, step.subtask.title
                            ),
                            status: "completed".to_string(),
                            model_name: step_spec.name.clone(),
                            effort: step_effort.clone(),
                        });
                        // No quality score exists for a single step: only a judge review (below)
                        // feeds the router's outcome posteriors.
                        pipeline_steps_summary.push(PipelineStepSummary {
                            step_index: idx + 1,
                            title: step.subtask.title.clone(),
                            category: step.subtask.profile.category.label().to_string(),
                            model_slug: step_spec.slug.clone(),
                            model_name: step_spec.name.clone(),
                            effort: step_effort.clone(),
                            relay_tokens: step_relay_tokens,
                            touched_files: relay.touched_files.clone(),
                            failover_from,
                        });
                        final_worker_spec = step_spec;
                        final_worker_provider = step_provider;
                        final_worker_effort = step_effort;
                        completed_relays.push(relay.clone());
                        step_outputs.push((relay, step_out.content));
                        let so_far = synthesize_multi_agent_reply(&step_outputs);
                        state.keep_draft(sid, &task_id, |d| {
                            d.finishes(so_far, &pipeline_steps_summary);
                        });
                    }
                    Err(err) => {
                        let _ = state.store.update_task_status(&sub_task_id, "failed");
                        pipeline_failure = Some((step_provider, step_spec, err.to_string()));
                        break;
                    }
                }
            }

            if let Some(failure) = pipeline_failure {
                for step in &plan.steps[step_outputs.len()..] {
                    let step_task = format!("{task_id}-step-{}", step.subtask.step_index);
                    // The failed step keeps its own status; the ones after it never started.
                    if step.subtask.step_index != plan.steps[step_outputs.len()].subtask.step_index
                    {
                        let _ = state.store.update_task_status(&step_task, "cancelled");
                    }
                }
                if !step_outputs.is_empty() {
                    partial_relay = Some(synthesize_multi_agent_reply(&step_outputs));
                }
                Err(failure)
            } else {
                chosen_spec = final_worker_spec.clone();
                chosen_provider = final_worker_provider.clone();
                chosen_effort = final_worker_effort.clone();
                Ok(synthesize_multi_agent_reply(&step_outputs))
            }
        } else {
            // Single-Agent Fast Path (preserves native Claude session resume & cross-agent handoff capsule)
            let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
                session_id: thread.session_id.clone(),
                agent_source: chosen_provider.provider_id.as_str().to_string(),
                model_name: chosen_spec.name.clone(),
                phase: "writing".to_string(),
                detail: match aim.plans() {
                    true => format!("Planning with {}…", chosen_spec.name),
                    false => format!("Working with {}…", chosen_spec.name),
                },
                subagent_label: user_picked_skills.first().map(|s| format!("Skill · {s}")),
                progress_pct: 55,
            });

            let handoff_prompt = capsule.as_ref().map(|c| {
                format!(
                    "{}\n\n[Continuation request]\n{}",
                    c.system_handoff_prompt, body.prompt
                )
            });

            if auto_finish {
                let pre_tasks = state
                    .store
                    .list_thread_tasks(&thread_id)
                    .unwrap_or_default();
                let has_pending = pre_tasks
                    .iter()
                    .any(|t| t.status == "pending" || t.status == "in_progress");
                if has_pending {
                    used_checklist_in_turn.store(true, std::sync::atomic::Ordering::Relaxed);
                    if !pre_tasks.iter().any(|t| t.status == "in_progress") {
                        if let Some(first_p) = pre_tasks.iter().find(|t| t.status == "pending") {
                            let _ = state
                                .store
                                .update_task_status(&first_p.task_id, "in_progress");
                            broadcast_thread_tasks_raw(
                                &state.store,
                                &state.events_tx,
                                &thread_id,
                                &thread.session_id,
                            );
                        }
                    }
                }
            }

            let base_single_prompt = handoff_prompt.as_deref().unwrap_or(&whole_request);
            let with_context = |context: Option<&str>, request: &str| {
                let mut prompt = match context {
                    Some(context) => format!("{context}\n[USER REQUEST]\n{request}"),
                    None => request.to_string(),
                };
                for note in [aim.note(), saver.note()].into_iter().flatten() {
                    prompt.push_str("\n\n");
                    prompt.push_str(note);
                }
                prompt
            };
            let context = terminal_context_capsule.as_deref();
            let effective_single_prompt = with_context(context, base_single_prompt);
            // The same for the session that goes on: it knows the rest.
            let known_plan = aim.started().map(|plan| plan.words(&body.prompt, true));
            let news = known_plan.as_deref().unwrap_or(base_single_prompt);
            let mut news_prompt = news_capsule
                .as_ref()
                .map(|context| with_context(context.as_deref(), news));

            const MAX_AUTO_FINISH_PASSES: usize = 8;
            let max_passes = if auto_finish {
                MAX_AUTO_FINISH_PASSES
            } else {
                1
            };
            let mut rolling_history: Vec<(String, String)> = if body.handoff {
                Vec::new()
            } else {
                history_pairs.clone()
            };
            let mut pass_prompt = effective_single_prompt.clone();
            let mut pass_contents: Vec<String> = Vec::new();
            let mut prev_progress_sig: Option<(usize, String)> = None;
            let mut stall_streak = 0usize;
            let mut first_pass_error: Option<String> = None;

            for pass_idx in 0..max_passes {
                let pass_began = Utc::now();
                passes = pass_idx + 1;
                let pass_initial_tasks: Vec<mirk_bridge::MorseTaskStep> = if auto_finish {
                    state
                        .store
                        .list_thread_tasks(&thread_id)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|t| !no_steps.contains(&t.task_id))
                        .map(|t| mirk_bridge::MorseTaskStep {
                            id: t.task_id,
                            title: t.title,
                            status: t.status,
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let resume = if pass_idx == 0 {
                    chat_session.as_ref().map(|session| Resume {
                        news: news_prompt.as_deref(),
                        ..Resume::from(session)
                    })
                } else {
                    pass_session.as_deref().map(|session_id| Resume {
                        session_id,
                        catch_up: &[],
                        news: news_prompt.as_deref(),
                    })
                };
                let mut single_res = scope
                    .run(Call {
                        purpose: Purpose::Answer,
                        report: &chosen_provider,
                        spec: &chosen_spec,
                        effort: &chosen_effort,
                        history: &rolling_history,
                        prompt: &pass_prompt,
                        tasks: &pass_initial_tasks,
                        auto_finish,
                        place: Place::Chat(resume),
                        progress: Some(&progress_for(
                            &chosen_provider,
                            &chosen_spec,
                            &chosen_effort,
                            !aim.plans(),
                        )),
                    })
                    .await;

                // Pass 1 in Auto: when a model hits its limit or its CLI fails, another one answers.
                if pass_idx == 0 {
                    if let Err(ref first_err) = single_res {
                        let err_str = first_err.to_string();
                        let hit_limit = detect_limit_error(&err_str, Utc::now().timestamp());
                        if let Some(until) = hit_limit {
                            state.mark_limit_hit(
                                &providers,
                                &chosen_provider,
                                &chosen_spec,
                                until,
                                &err_str,
                            );
                        }
                        // A turn that ran into the time limit has worked for an hour: say so instead
                        // of starting it all over with another model.
                        let timed_out = err_str.contains(" timed out after ");
                        let stays = agent_turns::must_stay_here(first_err);
                        // One that only cannot plan is as good as before for everything else.
                        let cannot_plan = scope.plans
                            && !planning::can_plan(&state.agent_turns, &chosen_provider);
                        if hit_limit.is_none() && !stays && !cannot_plan {
                            state.note_model_failure(&chosen_spec.slug);
                        }
                        if !is_pinned_active && !body.handoff && !timed_out && !stays {
                            let fresh_limits = state.model_limit_status(&providers);
                            let mut rem = state.chat_allowed_slugs(&active_models, None, &|slug| {
                                slug == chosen_spec.slug
                                    || fresh_limits.get(slug).is_some_and(|s| s.exhausted)
                            });
                            if ask_during_turn || scope.plans {
                                rem.retain(|slug| may_take_over.contains(slug));
                            }
                            // A missing CLI or an expired sign-in affects all of its models, and
                            // Antigravity does not say which of them a limit is for.
                            let is_antigravity = chosen_spec.provider_id == ProviderId::Antigravity;
                            if hit_limit.is_none() || is_antigravity {
                                rem = not_of(chosen_spec.provider_id, &active_models, rem);
                            }
                            if !rem.is_empty() {
                                let fallback_rt = state.router.lock().ok().and_then(|r| {
                                    r.route_with_connections(
                                        &thread.session_id,
                                        &profile,
                                        mode,
                                        CHAT_TURN_BUDGET_USD,
                                        &HashSet::new(),
                                        Some(&rem),
                                        body.effort_override,
                                    )
                                });
                                if let Some(alt_rt) = fallback_rt {
                                    if let Some((alt_spec, alt_prov)) = active_models
                                        .iter()
                                        .find(|m| {
                                            m.slug == alt_rt.selected_model_slug
                                                && router_runnable(m)
                                        })
                                        .and_then(|spec| {
                                            providers
                                                .iter()
                                                .find(|p| {
                                                    p.provider_id == spec.provider_id && p.ready
                                                })
                                                .map(|prov| (spec.clone(), prov.clone()))
                                        })
                                    {
                                        let alt_effort =
                                            effort_for(&alt_spec, Some(alt_rt.selected_effort))
                                                .ok()
                                                .flatten()
                                                .map_or(PROVIDER_DEFAULT, EffortLevel::label)
                                                .to_string();
                                        let _ = state.events_tx.send(
                                            ServerWsEvent::AgentStageActivity {
                                                session_id: thread.session_id.clone(),
                                                agent_source: alt_prov
                                                    .provider_id
                                                    .as_str()
                                                    .to_string(),
                                                model_name: alt_spec.name.clone(),
                                                phase: "writing".to_string(),
                                                detail: format!("Switched to {}…", alt_spec.name),
                                                subagent_label: None,
                                                progress_pct: 60,
                                            },
                                        );
                                        let alt_session = session_with(&alt_prov);
                                        let retry = scope
                                            .run(Call {
                                                purpose: Purpose::Answer,
                                                report: &alt_prov,
                                                spec: &alt_spec,
                                                effort: &alt_effort,
                                                history: &rolling_history,
                                                prompt: &pass_prompt,
                                                tasks: &pass_initial_tasks,
                                                auto_finish,
                                                place: Place::Chat(
                                                    alt_session.as_ref().map(Resume::from),
                                                ),
                                                progress: Some(&progress_for(
                                                    &alt_prov,
                                                    &alt_spec,
                                                    &alt_effort,
                                                    !aim.plans(),
                                                )),
                                            })
                                            .await;
                                        // An error of a model that has worked on it is the one to show.
                                        if !retry
                                            .as_ref()
                                            .is_err_and(|e| !agent_turns::must_stay_here(e))
                                        {
                                            if retry.is_ok() {
                                                failover_recoveries += 1;
                                                reason = format!(
                                                    "{} failed, so {} answered · {reason}",
                                                    chosen_spec.name, alt_spec.name
                                                );
                                            }
                                            chosen_spec = alt_spec.clone();
                                            chosen_provider = alt_prov.clone();
                                            chosen_effort = alt_effort.clone();
                                            final_worker_spec = alt_spec;
                                            final_worker_provider = alt_prov;
                                            final_worker_effort = alt_effort;
                                            single_res = retry;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                match single_res {
                    Ok(mut out) => {
                        state.clear_model_failure(&chosen_spec.slug);
                        if let Some(sid) = &out.provider_session_id {
                            state
                                .note_warm_session(&thread.session_id, chosen_provider.provider_id);
                            pass_session = Some(sid.clone());
                        }
                        let reported_done = mirk_bridge::take_finished_steps(&mut out.content);
                        let pass_had_diff = out.git_diff.is_some();
                        pass_contents.push(out.content.clone());
                        let so_far = merge_multi_pass_replies(&pass_contents);
                        state.keep_draft(sid, &task_id, |d| d.finishes(so_far, &[]));

                        if !auto_finish {
                            break;
                        }

                        // CLIs have no `update_task` tool: they name the steps they finished in their
                        // reply, and only those are ticked off.
                        if chosen_provider.provider_id != ProviderId::MorseApi {
                            let mut finished = 0usize;
                            for number in &reported_done {
                                let item = number
                                    .checked_sub(1)
                                    .and_then(|i| pass_initial_tasks.get(i));
                                if let Some(item) = item.filter(|t| t.status != "completed") {
                                    let _ = state.store.update_task_status(&item.id, "completed");
                                    finished += 1;
                                }
                            }
                            if finished > 0 {
                                broadcast_thread_tasks_raw(
                                    &state.store,
                                    &state.events_tx,
                                    &thread_id,
                                    &thread.session_id,
                                );
                            }
                        }

                        let mut after_tasks = state
                            .store
                            .list_thread_tasks(&thread_id)
                            .unwrap_or_default();
                        let checklist_indices: Vec<usize> = after_tasks
                            .iter()
                            .enumerate()
                            .filter(|(_, t)| !no_steps.contains(&t.task_id))
                            .map(|(i, _)| i)
                            .collect();
                        let unfinished_count = checklist_indices
                            .iter()
                            .filter(|&&i| {
                                after_tasks[i].status == "pending"
                                    || after_tasks[i].status == "in_progress"
                            })
                            .count();

                        if unfinished_count == 0 && !out.hit_round_limit {
                            break;
                        }
                        if pass_idx + 1 >= max_passes {
                            break;
                        }

                        let done_cnt = checklist_indices
                            .iter()
                            .filter(|&&i| after_tasks[i].status == "completed")
                            .count();
                        let next_id = checklist_indices
                            .iter()
                            .find(|&&i| {
                                after_tasks[i].status == "in_progress"
                                    || after_tasks[i].status == "pending"
                            })
                            .map(|&i| after_tasks[i].task_id.clone())
                            .unwrap_or_default();
                        let sig = (done_cnt, next_id);
                        if prev_progress_sig.as_ref() == Some(&sig)
                            && !pass_had_diff
                            && !out.hit_round_limit
                        {
                            stall_streak += 1;
                            if stall_streak >= 1 {
                                break;
                            }
                        } else {
                            stall_streak = 0;
                        }
                        prev_progress_sig = Some(sig);

                        // Promote the first pending checklist item to `in_progress` if none is active.
                        let any_running = checklist_indices
                            .iter()
                            .any(|&i| after_tasks[i].status == "in_progress");
                        if !any_running {
                            if let Some(&first_pend_idx) = checklist_indices
                                .iter()
                                .find(|&&i| after_tasks[i].status == "pending")
                            {
                                let tid_to_run = after_tasks[first_pend_idx].task_id.clone();
                                let _ = state.store.update_task_status(&tid_to_run, "in_progress");
                                after_tasks[first_pend_idx].status = "in_progress".to_string();
                                broadcast_thread_tasks_raw(
                                    &state.store,
                                    &state.events_tx,
                                    &thread_id,
                                    &thread.session_id,
                                );
                            }
                        }

                        let next_step_title = checklist_indices
                            .iter()
                            .find(|&&i| {
                                after_tasks[i].status == "in_progress"
                                    || after_tasks[i].status == "pending"
                            })
                            .map(|&i| after_tasks[i].title.as_str())
                            .unwrap_or("remaining work");

                        let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
                            session_id: thread.session_id.clone(),
                            agent_source: chosen_provider.provider_id.as_str().to_string(),
                            model_name: chosen_spec.name.clone(),
                            phase: "writing".to_string(),
                            detail: format!(
                                "Auto-Finish Pass {}/{} · Continuing: {}…",
                                pass_idx + 2,
                                max_passes,
                                next_step_title
                            ),
                            subagent_label: Some(format!("Pass {}/{}", pass_idx + 2, max_passes)),
                            progress_pct: (60 + ((pass_idx + 1) * 24 / max_passes)) as u8,
                        });

                        rolling_history.push(("user".to_string(), scope.with_said(&pass_prompt)));
                        rolling_history.push((
                            "assistant".to_string(),
                            compact_pass_output_for_history(&out.content),
                        ));

                        let mut checklist_block = String::new();
                        for (step_no, &idx) in checklist_indices.iter().enumerate() {
                            let item = &after_tasks[idx];
                            checklist_block.push_str(&format!(
                                "{}. [{}] {}\n",
                                step_no + 1,
                                item.status,
                                item.title
                            ));
                        }
                        let shown = pass_session.as_ref().map(|_| terminal::Since {
                            shown: pass_began,
                            done: pass_began,
                        });
                        let prefix = |shown: Option<&terminal::Since>| {
                            let context = terminal_context(shown);
                            context.map(|c| format!("{c}\n")).unwrap_or_default()
                        };

                        let goal = scope.with_said(base_single_prompt);
                        let how_to_report = if chosen_provider.provider_id == ProviderId::MorseApi {
                            "call `update_task(step, \"completed\")` as each step finishes"
                        } else {
                            "report each finished step as described in the task checklist"
                        };
                        let go_on = if checklist_block.is_empty() {
                            format!(
                            "[MIRK AUTO-FINISH CONTINUATION — PASS {}/{}]\n\
Original user goal:\n{goal}\n\n\
Your previous pass reached the tool-call round limit before finishing. Continue immediately from where you stopped without repeating completed work, save all required changes on disk, and provide the final answer when complete.",
                            pass_idx + 2,
                            max_passes
                        )
                        } else {
                            format!(
                            "[MIRK AUTO-FINISH CONTINUATION — PASS {}/{}]\n\
Original user goal:\n{goal}\n\n\
Current project task checklist:\n{checklist_block}\n\
Continue immediately with the `in_progress` and `pending` tasks above without repeating `completed` steps. \
Apply and verify all required workspace edits/commands, {how_to_report}, and provide a concise final summary in the user's language once all steps are `completed`.",
                            pass_idx + 2,
                            max_passes
                        )
                        };
                        pass_prompt = format!("{}{go_on}", prefix(None));
                        news_prompt = shown.map(|shown| format!("{}{go_on}", prefix(Some(&shown))));
                    }
                    Err(err) => {
                        if pass_idx == 0 {
                            first_pass_error = Some(err.to_string());
                        } else {
                            let unfinished = state.drafts.get(sid);
                            let unfinished = unfinished.map(|d| d.unfinished(&chosen_spec.slug));
                            pass_contents.extend(unfinished.filter(|text| !text.is_empty()));
                            pass_contents.push(format!(
                                "> **Auto-Finish paused on continuation pass {}:** {}",
                                pass_idx + 1,
                                err
                            ));
                        }
                        break;
                    }
                }
            }

            if let Some(err_msg) = first_pass_error {
                Err((chosen_provider.clone(), chosen_spec.clone(), err_msg))
            } else {
                Ok(merge_multi_pass_replies(&pass_contents))
            }
        };

    let mut arbiter_verdict: Option<ArbiterVerdictData> = None;
    // Only what went wrong, without the part of the answer that stays above it.
    let mut error_text: Option<String> = None;
    let mut found = Findings::default();

    let (reply_text, task_status, display_model_name) = match turn_execution {
        // Nothing was done yet that could be tested or judged.
        Ok(text) if scope.plans => (text, "completed", chosen_spec.name.clone()),
        Ok(current_content) => {
            let worker_attribution = if is_multi_agent && !pipeline_steps_summary.is_empty() {
                pipeline_steps_summary
                    .iter()
                    .map(|s| s.model_name.as_str())
                    .collect::<Vec<_>>()
                    .join(" → ")
            } else {
                chosen_spec.name.clone()
            };

            let mut request = judged_request.clone();
            request.message = scope.with_said(&request.message);
            let check = AnswerCheck {
                scope: &scope,
                worker: Worker {
                    report: &final_worker_provider,
                    spec: &final_worker_spec,
                    effort: &final_worker_effort,
                    names: &worker_attribution,
                    is_relay: is_multi_agent,
                    // An answer of several passes is no single one there.
                    session: pass_session.as_deref().filter(|_| {
                        let provider = final_worker_provider.provider_id;
                        passes == 1
                            && saver != mirk_core::TokenSaver::Off
                            && AgentKind::from_provider(provider).is_some()
                    }),
                },
                mode: arb_mode,
                profile: &profile,
                request,
                prompt: scope.with_said(&whole_request),
                history: &history_pairs,
                earlier: &prior_messages,
                judges: (!is_far).then_some((
                    &providers[..],
                    &active_models[..],
                    &judge_pool_slugs,
                )),
            };
            let mut answer = Answer {
                text: current_content,
                diff: scope.changes.diff(),
            };
            found = check.run(&mut answer).await;
            let Answer {
                text: current_content,
                diff: current_diff,
            } = answer;
            if let Some((good, weight)) = found.lesson {
                state.learn(&final_worker_spec.slug, profile.category, good, weight);
            }
            let review = found.review.take();

            // Compute Mirk's deterministic 95.0 Self-Evaluation Scorecard across Execution,
            // Specialist Model Routing, and Inter-Agent Relay Data Flow.
            let non_judge_alternative_existed = active_models.iter().any(|m| {
                allowed_slugs.contains(&m.slug) && !m.slug.to_ascii_lowercase().contains("fable")
            });
            let used_fable_as_worker = (!is_pinned_active)
                && non_judge_alternative_existed
                && (chosen_spec.slug.to_ascii_lowercase().contains("fable")
                    || pipeline_steps_summary
                        .iter()
                        .any(|s| s.model_slug.to_ascii_lowercase().contains("fable")));
            let (planned_count, completed_count) = if is_multi_agent {
                (
                    decomposition.as_ref().map_or(0, |d| d.steps.len()),
                    pipeline_steps_summary.len(),
                )
            } else {
                (1, 1)
            };

            // Did the model(s) that ran match the router's choice? Regret is not counted for a
            // pinned model (the user's choice) or after a failover (already deducted as such).
            let routing_checks: Vec<(Option<RoutingChoiceCheck>, bool)> = if is_multi_agent {
                decomposition
                    .as_ref()
                    .map(|plan| {
                        plan.steps
                            .iter()
                            .zip(&pipeline_steps_summary)
                            .map(|(step, done)| {
                                (
                                    measure_routing_choice(
                                        &step.routing.model_rankings,
                                        &step.routing.selected_model_slug,
                                        &done.model_slug,
                                    ),
                                    done.failover_from.is_none(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                vec![(
                    routing.as_ref().and_then(|rt| {
                        measure_routing_choice(
                            &rt.model_rankings,
                            &rt.selected_model_slug,
                            &chosen_spec.slug,
                        )
                    }),
                    failover_recoveries == 0,
                )]
            };
            let mut all_steps_feasible = true;
            let mut regrets = Vec::new();
            for (check, count_regret) in &routing_checks {
                match check {
                    Some(c) => {
                        all_steps_feasible &= c.feasible;
                        if *count_regret && !is_pinned_active {
                            regrets.push(c.utility_regret);
                        }
                    }
                    // An automatic choice the router never ranked was not vetted by it.
                    None if !is_pinned_active => all_steps_feasible = false,
                    None => {}
                }
            }
            let mean_utility_regret = if regrets.is_empty() {
                0.0
            } else {
                regrets.iter().sum::<f64>() / regrets.len() as f64
            };

            // The session must still be executing this exact chat turn.
            let state_invariants_intact = state
                .store
                .get_or_create_session(&thread.session_id)
                .is_ok_and(|m| {
                    m.state == SessionState::Executing
                        && m.active_task.as_ref().is_some_and(|t| {
                            t.task_id == task_id
                                && t.chat.as_ref().is_some_and(|c| c.thread_id == thread_id)
                        })
                });

            let hygiene_findings = turn_checks::output_hygiene_findings(&current_content);
            let tests = scope.seen_tests(current_diff.is_some());
            let failed_test = tests.as_ref().and_then(|tests| tests.failed()).cloned();
            let turn_checks_failed =
                !hygiene_findings.is_empty() || !state_invariants_intact || failed_test.is_some();

            let scorecard = MirkArbiter::evaluate_turn_quality(&TurnExecutionMetrics {
                state_invariants_intact,
                planned_steps: planned_count,
                completed_steps: completed_count,
                failover_recoveries,
                is_multi_agent,
                all_steps_feasible,
                mean_utility_regret,
                net_decomposition_gain: decomposition
                    .as_ref()
                    .map(|d| d.net_utility_gain)
                    .unwrap_or(0.0),
                arbiter_reservation_respected: !used_fable_as_worker,
                all_relay_budgets_satisfied,
                upstream_contracts_preserved: contracts_preserved,
                loaded_skill_schemas: rec_skills.len(),
                safety_and_path_hygiene_ok: hygiene_findings.is_empty(),
                external_judge_score: review.as_ref().and_then(|(review, _)| review.score),
                tests_failed: failed_test.is_some(),
            });

            // Whether the task may close by itself once the tests pass.
            let else_fine = hygiene_findings.is_empty() && state_invariants_intact;
            let has_only_tests_left = matches!(
                found.course,
                Some(AnswerCourse::SettledByTests | AnswerCourse::SentBack)
            );
            let approved = has_only_tests_left
                || review
                    .as_ref()
                    .is_none_or(|(review, _)| review.verdict == "approved");
            let only_tests_failed = failed_test.is_some() && else_fine && approved;

            let mut run_check_issues: Vec<String> = scorecard
                .findings
                .iter()
                .filter(|f| f.as_str() != TURN_HYGIENE_FINDING)
                .cloned()
                .collect();
            run_check_issues.extend(hygiene_findings);
            if let Some(run) = &failed_test {
                let code = run.exit_code.map(|code| format!(" (exit code {code})"));
                let text = format!("Failed: {}{}", run.command, code.unwrap_or_default());
                run_check_issues.push(text);
            }

            arbiter_verdict = Some(if let Some((review, role_reason)) = review {
                let judge_unscored = review.score.is_none();
                let judge_score = review.score.unwrap_or(scorecard.total_score);
                let mut issues = review.issues;
                let mut findings = review.findings;
                // A judge approval cannot hide a failed run check (leaked secret, lost turn).
                let (verdict, score) = if turn_checks_failed {
                    // Next to remarks that were worked in, these would look so too.
                    let is_settled = found.course == Some(AnswerCourse::SettledByTests);
                    if !findings.is_empty() && !is_settled {
                        findings.extend(run_check_issues.iter().map(|text| {
                            mirk_core::JudgeFinding {
                                severity: "high".to_string(),
                                text: text.clone(),
                                fix: None,
                            }
                        }));
                    }
                    issues.extend(run_check_issues);
                    let verdict = if failed_test.is_some() {
                        NEEDS_CHANGES.to_string()
                    } else if review.verdict == "approved" {
                        "advisory".to_string()
                    } else {
                        review.verdict
                    };
                    (verdict, judge_score.min(scorecard.total_score))
                } else {
                    (review.verdict, judge_score)
                };
                ArbiterVerdictData {
                    judge_model_slug: review.judge_model_slug,
                    judge_model_name: review.judge_model_name,
                    verdict,
                    score,
                    min_required: MIN_ARBITER_SCORE,
                    summary: review.summary,
                    issues,
                    role_reason,
                    execution_score: Some(scorecard.execution_score),
                    routing_score: Some(scorecard.routing_score),
                    data_flow_score: Some(scorecard.data_flow_score),
                    refinement_applied: found.is_corrected,
                    refined_in_session: found.in_session,
                    pipeline_steps: pipeline_steps_summary,
                    criteria: review.criteria,
                    judge_unscored,
                    findings,
                    initial_score: found.first_score,
                    tests,
                    only_tests_failed,
                    course: found.course,
                }
            } else {
                ArbiterVerdictData {
                    judge_model_slug: "mirk-internal-arbiter".to_string(),
                    judge_model_name: "Mirk Arbiter".to_string(),
                    // Without a judge model nothing reviewed the reply's content, so the turn is
                    // never reported as verified: only the run checks below were applied.
                    verdict: if failed_test.is_some() {
                        NEEDS_CHANGES.to_string()
                    } else if scorecard.passed {
                        "unverified".to_string()
                    } else {
                        "advisory".to_string()
                    },
                    score: scorecard.total_score,
                    min_required: MIN_ARBITER_SCORE,
                    summary: if let Some(run) = &failed_test {
                        let judge = found.no_answer.as_ref();
                        let judge = judge.map(|why| format!(" The Judge did not answer: {why}"));
                        format!(
                            "The tests fail: {}.{}",
                            run.command,
                            judge.unwrap_or_default()
                        )
                    } else if let Some(why) = &found.no_answer {
                        format!("The Judge did not answer: {why}")
                    } else if found.course == Some(AnswerCourse::TestsDecided) {
                        "The tests pass and the change is small, so no Judge looked at it."
                            .to_string()
                    } else if is_multi_agent {
                        format!(
                            "No judge model reviewed this {completed_count}-agent relay. Run checks only: execution, model routing, relay data flow, secret hygiene."
                        )
                    } else {
                        "No judge model reviewed this reply. Run checks only: execution, model routing, secret hygiene.".to_string()
                    },
                    issues: run_check_issues,
                    role_reason:
                        "Run checks only: without a judge model Mirk does not assess reply content"
                            .to_string(),
                    execution_score: Some(scorecard.execution_score),
                    routing_score: Some(scorecard.routing_score),
                    data_flow_score: Some(scorecard.data_flow_score),
                    refinement_applied: found.is_corrected,
                    refined_in_session: found.in_session,
                    pipeline_steps: pipeline_steps_summary,
                    criteria: Vec::new(),
                    judge_unscored: false,
                    findings: Vec::new(),
                    initial_score: None,
                    tests,
                    only_tests_failed,
                    course: found.course,
                }
            });
            let is_accepted = arbiter_verdict
                .as_ref()
                .is_none_or(|verdict| verdict.verdict != NEEDS_CHANGES);

            (
                current_content,
                if is_accepted {
                    "completed"
                } else {
                    NEEDS_CHANGES
                },
                worker_attribution,
            )
        }
        Err((failed_provider, failed_spec, err_text)) => {
            let now = Utc::now().timestamp();
            let limit_until = detect_limit_error(&err_text, now);
            if let Some(until) = limit_until {
                state.mark_limit_hit(&providers, &failed_provider, &failed_spec, until, &err_text);
            }
            let text = match limit_until {
                Some(until) => {
                    let at = |time: i64, format: &str| {
                        chrono::DateTime::from_timestamp(time, 0)
                            .map(|d| d.with_timezone(&chrono::Local).format(format).to_string())
                            .unwrap_or_else(|| "soon".to_string())
                    };
                    let when = match limit_reset_told(&err_text, now) {
                        Some(told) => format!("resets {}", at(told, "%b %d, %H:%M")),
                        None => format!("Mirk tries it again after {}", at(until, "%H:%M")),
                    };
                    format!(
                        "**{} · {} usage limit reached** ({when}).\n\nQuota ratios have been updated automatically and exhausted models are marked **Unavailable**. Connect another provider (such as **Morse API**, **OpenAI**, **Gemini**, or **Ollama**) or select an available model to continue.",
                        failed_provider.company_name,
                        failed_spec.name,
                    )
                }
                None => format!(
                    "**{} ({}):** {}",
                    failed_provider.company_name, failed_spec.name, err_text
                ),
            };
            let unfinished = state.drafts.get(sid);
            let unfinished = unfinished.map(|d| d.unfinished(&failed_spec.slug));
            let unfinished = unfinished.filter(|text| !text.is_empty());
            error_text = Some(text.clone());
            chosen_provider = failed_provider;
            chosen_spec = failed_spec.clone();
            match partial_relay {
                Some(finished) => (
                    format!(
                        "{}\n\n---\n\n**The remaining steps did not run.** {text}",
                        [Some(finished), unfinished]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join("\n\n")
                    ),
                    "failed",
                    failed_spec.name,
                ),
                None => {
                    let text = match unfinished {
                        Some(unfinished) => format!("{unfinished}\n\n---\n\n{text}"),
                        None => text,
                    };
                    (text, "failed", failed_spec.name)
                }
            }
        }
    };

    // Also what a call changed that failed later.
    let code_diff = scope.changes.diff().map(|diff| CodeDiffSnippet {
        file_path: diff.file_path,
        additions: diff.additions,
        deletions: diff.deletions,
        lines: diff.lines,
    });

    if state.discovery.creds_override.is_none() {
        let st_bg = state.clone();
        let reps_bg = providers.clone();
        tokio::spawn(async move {
            st_bg.refresh_and_broadcast_usage(&reps_bg, true).await;
            st_bg.look_at_limits(&reps_bg, LimitQuestion::AfterTurn);
        });
    }

    let task = ThreadTaskItem {
        task_id: task_id.clone(),
        thread_id: thread_id.clone(),
        step_index: 0,
        title: title.chars().take(72).collect(),
        status: task_status.to_string(),
        model_name: display_model_name.clone(),
        effort: chosen_effort.clone(),
    };

    let note = scope.note.lock().unwrap_or_else(|e| e.into_inner()).take();
    let reply_text = match note.filter(|_| task_status != "failed") {
        Some(note) => format!("> {note}\n\n{reply_text}"),
        None => reply_text,
    };
    let completed_handoff = capsule.as_ref().filter(|_| task_status != "failed");
    // All passes, corrections and the Judge are over. The answer counts its steps when it is saved.
    state.steps.end(sid, Some(&task_id));
    let assistant_msg = ChatMessageRecord {
        message_id: if task_status == "failed" {
            format!("error-{task_id}")
        } else {
            new_id("m")
        },
        thread_id: thread_id.clone(),
        seq: 0,
        role: "assistant".to_string(),
        content: reply_text,
        model_slug: Some(chosen_spec.slug.clone()),
        model_name: Some(display_model_name),
        effort: Some(chosen_effort.clone()),
        selection_reason: Some(reason),
        saved_tokens_pct: completed_handoff.map(|c| c.saved_tokens_pct),
        code_diff,
        handoff: completed_handoff.map(|c| HandoffCardData {
            from_source: c.from_source.clone(),
            to_model_name: c.to_model_name.clone(),
            to_effort: c.to_effort.clone(),
            raw_tokens: c.raw_transcript_tokens,
            capsule_tokens: c.capsule_tokens,
            saved_tokens_pct: c.saved_tokens_pct,
            touched_files: c.touched_files.clone(),
        }),
        arbiter: arbiter_verdict,
        pictures: Vec::new(),
        work: Some(AnswerWork::of(&task_id)),
        planning: scope.found_plan().filter(|_| task_status == "completed"),
        plan_state: None,
        needs_approval: false,
        created_at: Utc::now().to_rfc3339(),
    };
    let event = if task_status == "failed" {
        SessionEvent::TaskFailed {
            reason: format!(
                "{} could not deliver the requested reply",
                chosen_provider.company_name
            ),
        }
    } else {
        SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: format!(
                "sha256:{}",
                Sha256::digest(assistant_msg.content.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            ),
            touched_files: assistant_msg
                .code_diff
                .iter()
                .map(|d| d.file_path.clone())
                .collect(),
        }
    };
    let measured_turn_inputs = MeasuredInputs {
        state_invariants_intact: Some(true),
        step_budget_satisfied: Some(all_relay_budgets_satisfied),
        loaded_skill_schemas: Some(rec_skills.len().min(5)),
        verification_exit_code: scope.tests_exit_code(),
        linter_warnings: None,
        // Measured per turn on the message scorecard above. Not fed here: a sub-95 score would
        // move the session back to EXECUTING and `commit_chat_step` would then refuse to save
        // the reply.
        router_feasible_and_optimal: None,
        safety_and_path_hygiene_ok: None,
    };
    if let Err(err) = state.record_chat_step_with_inputs(
        &thread.session_id,
        &task,
        &assistant_msg,
        None,
        event,
        measured_turn_inputs,
    ) {
        return internal_error("Recording the chat outcome", &err);
    }
    if let Err(err) = state
        .store
        .token_use_led_to(&task_id, &assistant_msg.message_id)
    {
        warn!("Could not note which answer the tokens belong to: {err:#}");
    }
    let times = *scope.times.lock().unwrap_or_else(|e| e.into_inner());
    let [started_ms, ready_ms, first_ms] = times.since(began);
    let mut before = prior_messages.iter().rev();
    let before = before.find(|m| m.role == "assistant" && Note::of(&m.message_id).is_none());
    let facts = mirk_store::TurnFacts {
        task_id: task_id.clone(),
        thread_id: thread_id.clone(),
        provider: chosen_provider.provider_id.as_str(),
        model: chosen_spec.slug.clone(),
        model_name: chosen_spec.name.clone(),
        effort: chosen_effort.clone(),
        category: profile.category,
        chosen: match failover_recoveries {
            0 if is_pinned_active || body.handoff => "person",
            0 => "auto",
            _ => "took_over",
        },
        steps: decomposition
            .as_ref()
            .filter(|_| is_multi_agent)
            .map_or(1, |plan| plan.steps.len()),
        model_before: before.and_then(|m| m.model_slug.clone()),
        started_ms,
        ready_ms,
        first_ms,
        total_ms: agent_turns::millis(began.elapsed()),
        check_ms: found.took.map(agent_turns::millis),
        asked: times.asked,
        tests: match found.first_tests.map(|tests| tests.status) {
            Some(mirk_core::TestStatus::Passed) => "passed",
            Some(mirk_core::TestStatus::Failed) => "failed",
            _ => "none",
        },
        judge: found.first_verdict,
        rework: found.rework,
        ended: task_status,
    };
    // The time for a plan says nothing about the time for work.
    if !scope.plans {
        if let Err(err) = state.store.add_turn(&facts) {
            warn!("Could not note how long the answer took: {err:#}");
        }
    }
    if task_status == "completed" && !scope.plans {
        close_fixed_tasks(&state, &thread, &prior_messages, &scope);
    }
    if task_status == "completed"
        && used_checklist_in_turn.load(std::sync::atomic::Ordering::Relaxed)
    {
        let _ = state.store.delete_task(&task_id);
        broadcast_thread_tasks_raw(
            &state.store,
            &state.events_tx,
            &thread_id,
            &thread.session_id,
        );
    }

    if task_status != "failed"
        && (chosen_provider.provider_id == ProviderId::MorseApi
            || thread.source_agent == "morse_api")
    {
        let _ = state.store.tag_thread_morse_session(&thread_id);
    }

    let _ = state.events_tx.send(ServerWsEvent::AgentStageActivity {
        session_id: thread.session_id.clone(),
        agent_source: chosen_provider.provider_id.as_str().to_string(),
        model_name: chosen_spec.name.clone(),
        phase: task_status.to_string(),
        detail: if task_status == "failed" {
            "Provider failed"
        } else if task_status == NEEDS_CHANGES {
            "Reply saved, the work needs changes"
        } else {
            "Reply saved"
        }
        .into(),
        subagent_label: None,
        progress_pct: 100,
    });

    let updated_thread = state.store.get_thread(&thread_id).ok().flatten();
    let messages = state.store.list_messages(&thread_id).unwrap_or_default();

    if task_status != "failed"
        && (chosen_provider.provider_id == ProviderId::MorseApi
            || updated_thread
                .as_ref()
                .is_some_and(|t| t.source_agent == "morse_api"))
    {
        if let Some(ref ut) = updated_thread {
            let persisted_turns: Vec<MorsePersistedTurn> = messages
                .iter()
                .filter(|m| {
                    (m.role == "user" || m.role == "assistant") && Note::is_talk(&m.message_id)
                })
                .map(|m| MorsePersistedTurn {
                    message_id: m.message_id.clone(),
                    role: m.role.clone(),
                    content: m.content.clone(),
                    model_name: m.model_name.clone(),
                    created_at: Some(m.created_at.clone()),
                    touched_files: m.code_diff.iter().map(|d| d.file_path.clone()).collect(),
                })
                .collect();
            let _ = persist_morse_session_jsonl(
                &state.discovery.home(),
                &thread_id,
                &ut.folder,
                ut.working_dir.as_deref(),
                &ut.title,
                &persisted_turns,
            );
        }
    }
    let tasks = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
    let session = state.store.get_or_create_session(&thread.session_id).ok();

    (
        if task_status == "failed" {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::OK
        },
        Json(serde_json::json!({
            "status": if completed_handoff.is_some() { "handed_off" } else { task_status },
            "error": error_text,
            "capsule": completed_handoff,
            "thread": updated_thread,
            "messages": marked(&messages),
            "tasks": tasks,
            "session": session.map(mirk_core::SessionMachine::for_page),
            "routing": routing,
            "devsly_lookups": devsly_lookups,
            "stage_agent": {
                "company": chosen_provider.company_name,
                "model_name": chosen_spec.name,
                "effort": chosen_effort,
                "from_source": completed_handoff.map(|c| &c.from_source),
                "subagent_label": completed_handoff.map(|_| "StateCapsule Bridge"),
            }
        })),
    )
        .into_response()
}

/// The store looks for this beginning too.
const IMPORTED_FROM: &str = "Imported from ";

/// The `selection_reason` of messages that were read from a tool's own files.
fn imported_from(source: ExternalAgentSource) -> String {
    format!("{IMPORTED_FROM}{} local history", source.display_name())
}

/// The models of `slugs` that belong to another provider, or all when there are none.
fn not_of(
    provider: ProviderId,
    models: &[ProviderModelSpec],
    slugs: HashSet<String>,
) -> HashSet<String> {
    let others = models.iter().filter(|model| model.provider_id != provider);
    let others = others.filter(|model| slugs.contains(&model.slug));
    let others: HashSet<String> = others.map(|model| model.slug.clone()).collect();
    if others.is_empty() {
        slugs
    } else {
        others
    }
}

/// Tokens that the next message of a chat brings along, for the router.
fn context_of(messages: &[ChatMessageRecord]) -> usize {
    let mut history = 0;
    for m in messages.iter().rev() {
        history += mirk_core::estimate_tokens(&m.content);
        if history >= MAX_HISTORY_TOKENS || m.model_slug.as_deref() == Some(COMPACT_CHECKPOINT_SLUG)
        {
            break;
        }
    }
    BASE_CONTEXT_TOKENS + history.min(MAX_HISTORY_TOKENS)
}

fn utc_time(text: &str) -> Option<chrono::DateTime<Utc>> {
    let time = chrono::DateTime::parse_from_rfc3339(text).ok()?;
    Some(time.with_timezone(&Utc))
}

/// Tells the replies written in the chat's own session with a tool from all others. Continuing that
/// session brings them back, so only what came after the last one has to be sent along.
struct OwnReplies {
    slugs: HashSet<String>,
    /// Answers of these models count from here on. `None`: Mirk never ran a turn in the session.
    since: Option<chrono::DateTime<Utc>>,
    /// The chat was imported from this tool.
    imported: bool,
    /// How messages read from this tool's own files begin their [`ChatMessageRecord::selection_reason`].
    read_from: Vec<String>,
}

impl OwnReplies {
    fn of(
        report: &ProviderProbeReport,
        source_agent: &str,
        session: &mirk_store::AgentSession,
    ) -> Self {
        let since = if report.provider_id == ProviderId::ClaudeCode {
            // Older versions continued the session of Claude Code too, but of no other tool.
            Some(chrono::DateTime::<Utc>::MIN_UTC)
        } else {
            session.since.as_deref().and_then(utc_time)
        };
        let sources = report.provider_id.history_sources();
        let names = [
            ExternalAgentSource::ClaudeCode,
            ExternalAgentSource::ClaudeApp,
            ExternalAgentSource::CodexCli,
            ExternalAgentSource::Antigravity,
        ]
        .into_iter()
        .filter(|source| sources.contains(&source.as_str()));
        Self {
            slugs: report.models.iter().map(|m| m.slug.clone()).collect(),
            since,
            imported: sources.contains(&source_agent),
            read_from: names.map(imported_from).collect(),
        }
    }

    /// Relay steps, replies whose rework only the chat or only the session has, and Mirk's notes
    /// were not written there.
    fn contain(&self, m: &ChatMessageRecord) -> bool {
        if m.role != "assistant" || Note::of(&m.message_id).is_some() {
            return false;
        }
        if m.arbiter.as_ref().is_some_and(|a| {
            a.refinement_applied != a.refined_in_session || !a.pipeline_steps.is_empty()
        }) {
            return false;
        }
        match m.model_slug.as_deref() {
            Some(slug) => {
                let at = utc_time(&m.created_at);
                self.slugs.contains(slug) && self.since.is_some_and(|since| Some(since) <= at)
            }
            // Imported turns carry no Mirk model slug, but most say where they come from.
            None => match m.selection_reason.as_deref() {
                Some(reason) if reason.starts_with(IMPORTED_FROM) => {
                    self.read_from.iter().any(|from| from == reason)
                }
                _ => self.imported,
            },
        }
    }

    /// What the tool has not seen yet, such as answers of other models.
    fn turns_since(&self, messages: &[ChatMessageRecord]) -> Vec<(String, String)> {
        let mut tail = Vec::new();
        for m in messages.iter().rev() {
            if self.contain(m) {
                break;
            }
            if Note::is_talk(&m.message_id) {
                tail.push((m.role.clone(), m.as_text()));
            }
        }
        tail.reverse();
        tail
    }

    fn compacted_since(&self, messages: &[ChatMessageRecord]) -> bool {
        messages
            .iter()
            .rev()
            .take_while(|m| !self.contain(m))
            .any(|m| m.model_slug.as_deref() == Some(COMPACT_CHECKPOINT_SLUG))
    }
}

/// Largest accepted Claude export upload (the ZIP from Claude's 'Export data' e-mail).
const CLAUDE_EXPORT_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Largest accepted JSON body of a single uploaded transcript (a long Claude Code session alone
/// is >1 MB; the generic 2 MiB limit rejected real files).
const IMPORT_RAW_MAX_BYTES: usize = 64 * 1024 * 1024;

fn import_input(mut sess: ImportedAgentSession, force: bool) -> ImportedThreadInput {
    sess.assign_missing_keys();
    let reason = imported_from(sess.source);
    let messages = sess
        .turns
        .iter()
        .enumerate()
        .map(|(i, turn)| ImportedMessageInput {
            message_id: new_id("m"),
            key: turn.key.clone().unwrap_or_else(|| format!("pos:{i}")),
            role: turn.role.clone(),
            content: turn.content.clone(),
            model_name: turn
                .model_hint
                .clone()
                .or_else(|| Some(sess.source.display_name().to_string())),
            created_at: turn.timestamp.as_deref().and_then(normalize_timestamp),
        })
        .collect();
    ImportedThreadInput {
        thread_id: sess.stable_thread_id(),
        source_agent: sess.source.as_str().to_string(),
        default_model_name: sess.source.display_name().to_string(),
        folder: sess.folder,
        working_dir: sess.working_dir,
        title: sess.title,
        external_session_id: sess.external_session_id,
        resume_cmd: sess.resume_cmd,
        subagent_count: sess.subagent_count,
        selection_reason: reason,
        messages,
        touched_files: sess.touched_files,
        force,
        computer: None,
    }
}

/// `None` when the session was not opened for another device.
fn remote_mark_of(sess: &ImportedAgentSession) -> Option<RemoteMark> {
    let tool = agent_sessions::tool_of_source(sess.source).filter(|_| sess.remote);
    tool.map(|tool| RemoteMark {
        tool: tool.into(),
        id: sess.external_session_id.clone(),
        names: sess.remote_ids.clone(),
    })
}

/// Creates or refreshes the thread of an imported provider session (idempotent, atomic).
/// `force` is for explicit user uploads: it also revives sessions the user deleted before.
fn persist_imported_session(
    store: &MirkStore,
    sess: ImportedAgentSession,
    force: bool,
) -> Option<ImportOutcome> {
    persist_session_of(store, sess, force, None)
}

/// The same for a session of another computer.
fn persist_session_of(
    store: &MirkStore,
    sess: ImportedAgentSession,
    force: bool,
    computer: Option<String>,
) -> Option<ImportOutcome> {
    let remote = remote_mark_of(&sess);
    let input = ImportedThreadInput {
        computer,
        ..import_input(sess, force)
    };
    let stored = store.upsert_imported_session(&input);
    // Also when the import left the session out because a chat of Mirk goes on in it.
    if let Some(mark) = remote {
        agent_sessions::mark_remote(store, &[mark]);
    }
    match stored {
        Ok(o) => Some(o),
        Err(err) => {
            warn!(session = %input.external_session_id, error = %err, "importing a session failed");
            None
        }
    }
}

#[derive(Deserialize)]
struct ScanExternalBody {
    path: Option<String>,
    source: Option<ExternalAgentSource>,
    /// The user asked for this sync: open every transcript again. The name is from the time when it
    /// also read cloud services.
    #[serde(default)]
    cloud: bool,
}

async fn scan_external_sessions_handler(
    State(state): State<AppState>,
    Json(body): Json<ScanExternalBody>,
) -> impl IntoResponse {
    let store = state.store.clone();
    let tally = if let Some(ref custom_path) = body.path {
        let canon = match state.places.check(custom_path) {
            Ok(c) => c,
            Err(why) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("Invalid scan path: {why}"),
                );
            }
        };
        let src = body.source.unwrap_or(ExternalAgentSource::ClaudeCode);
        // directory walking, parsing and storing are blocking work
        tokio::task::spawn_blocking(move || {
            let prefs = store.provider_preferences().unwrap_or_default();
            if !history_source_allowed(src.as_str(), &prefs) {
                return ImportTally {
                    skipped_disconnected: 1,
                    ..Default::default()
                };
            }
            let mut sink = ImportSink::new(&store, None);
            let scan = read_transcript_directory(&canon, src, &mut sink);
            sink.finish(scan, false)
        })
        .await
    } else {
        // Respects the per-company connection switches.
        // A sync the user asked for also opens the transcripts that look unchanged.
        let scope = ImportScope {
            only: None,
            reread: body.cloud,
        };
        let tally = state.noting_remote_names(state.import_history(scope)).await;
        state
            .sync_all_threads(match body.cloud {
                true => Reading::Now,
                false => Reading::InPassing,
            })
            .await;
        state.wait_for_a_chat().await;
        Ok(tally)
    };
    let Ok(tally) = tally else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Scan task failed");
    };

    let page = state
        .store
        .list_threads_page(THREAD_PAGE_DEFAULT, None, None)
        .ok();
    let (threads, total, next_cursor, cloud_total, remote_total) = match page {
        Some(p) => (
            p.threads,
            p.total,
            p.next_cursor,
            p.cloud_total,
            p.remote_total,
        ),
        None => (Vec::new(), 0, None, 0, 0),
    };
    (
        StatusCode::OK,
        Json(serde_json::json!({
            // `imported_count` keeps its old meaning (new threads); `updated_count` counts
            // existing threads that gained messages.
            "imported_count": tally.created,
            "updated_count": tally.updated,
            "unchanged_count": tally.unchanged,
            "skipped_deleted_count": tally.skipped_deleted_or_linked,
            "skipped_disconnected_count": tally.skipped_disconnected,
            "messages_added": tally.messages_added,
            "scan": tally.scan,
            // Long transcripts that are read after this answer. A `chat_changed` event tells about
            // each chat that got something new from them.
            "still_reading": state.history.still_reading(),
            "threads": threads,
            "total_threads": total,
            "cloud_total": cloud_total,
            "remote_total": remote_total,
            "next_cursor": next_cursor,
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
    let store = state.store.clone();
    let job = tokio::task::spawn_blocking(move || {
        let sessions = parse_raw_transcript_payload_all(
            &body.filename,
            &body.content,
            body.folder.as_deref(),
            body.source,
        );
        let total = sessions.len();
        let mut tally = ImportTally::default();
        let mut first_tid: Option<String> = None;
        for sess in sessions {
            let outcome = persist_imported_session(&store, sess, true);
            if first_tid.is_none() {
                first_tid = outcome.as_ref().and_then(|o| o.thread_id.clone());
            }
            tally.record(outcome);
        }
        (total, first_tid, tally)
    })
    .await;
    let Ok((total, first_tid, tally)) = job else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Import task failed");
    };
    let Some(thread_id) = first_tid else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Could not parse the chat file (expected .jsonl or .json with at least one non-empty conversation)" })),
        )
            .into_response();
    };
    let threads = state.store.list_threads().unwrap_or_default();
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "thread_id": thread_id,
            "conversations": total,
            "imported_count": tally.created,
            "updated_count": tally.updated,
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
    let job = tokio::task::spawn_blocking(move || -> anyhow::Result<(usize, ImportTally)> {
        let sessions = parse_claude_export_bytes(&body)?;
        let total = sessions.len();
        let mut tally = ImportTally::default();
        for s in sessions {
            // An explicit upload: revives conversations deleted earlier and updates grown ones.
            tally.record(persist_imported_session(&store, s, true));
        }
        Ok((total, tally))
    })
    .await;
    match job {
        Ok(Ok((total, tally))) => {
            let imported = tally.created;
            let threads = state.store.list_threads().unwrap_or_default();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "total": total,
                    "imported_count": imported,
                    "updated_count": tally.updated,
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
    let session = state.store.agent_session_of(&thread_id, "claude");
    let Ok(Some(sid)) = session else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "This chat has no Claude session yet. Send a message with a Claude model first."
            })),
        )
            .into_response();
    };
    let dir = match state.thread_working_dir(&thread) {
        Ok(dir) => dir,
        Err(err) => return json_error(StatusCode::CONFLICT, &err.to_string()),
    };
    let outcome = open_claude_session_in_desktop(&sid, Some(&dir)).await;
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
    // As in `PostThreadMessageBody`.
    effort_override: Option<EffortLevel>,
    arbiter_mode: Option<ArbiterMode>,
    #[serde(default)]
    token_saver: mirk_core::TokenSaver,
    auto_finish: Option<bool>,
    permission_mode: Option<mirk_core::PermissionMode>,
    attached_skills: Option<Vec<String>>,
    #[serde(default)]
    pictures: Vec<String>,
}

const DEFAULT_HANDOFF_REQUEST: &str =
    "Continue the previous agent's work from the handoff summary.";

async fn handoff_thread_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Query(query): Query<WaitQuery>,
    headers: HeaderMap,
    Json(body): Json<HandoffThreadBody>,
) -> axum::response::Response {
    let prompt = body
        .continuation_prompt
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HANDOFF_REQUEST.into());
    let message = PostThreadMessageBody {
        prompt,
        model_override: body
            .target_model_slug
            .filter(|s| !s.is_empty() && s != "auto"),
        effort_override: body.effort_override,
        arbiter_mode: body.arbiter_mode,
        token_saver: body.token_saver,
        auto_finish: body.auto_finish,
        permission_mode: body.permission_mode,
        attached_skills: body.attached_skills,
        mode: Some(RoutingMode::CriticalCode),
        handoff: true,
        now: false,
        pictures: body.pictures,
        plan_first: false,
        starts_plan: None,
        beside: None,
        knows_chat: false,
    };
    // A handoff is a chat turn. It uses the same FIFO, approval and provider execution
    // path, with a strict target and a compressed copy of the previous agent's context.
    let id = repeats::id_of(&headers);
    submit_chat_message(thread_id, state, message, query.wait, id).await
}

/// Closes the open tasks of the chat that only waited for tests which pass now.
fn close_fixed_tasks(
    state: &AppState,
    thread: &mirk_store::ChatThreadSummary,
    earlier: &[ChatMessageRecord],
    scope: &TurnScope<'_>,
) {
    if !scope.tests_passed() {
        return;
    }
    let is_fixed = |task_id: &str| {
        let question = format!("user-{task_id}");
        let mut later = earlier.iter().skip_while(|m| m.message_id != question);
        later.next();
        let during = |m: &ChatMessageRecord| {
            m.selection_reason.as_deref() == Some(mirk_store::READ_DURING_ANSWER)
        };
        let mut answers = later.take_while(|m| m.role != "user" || during(m));
        let Some(verdict) = answers.find_map(|m| m.arbiter.as_ref()) else {
            return false;
        };
        let runs = verdict.tests.iter().flat_map(|tests| &tests.runs);
        let mut failed = runs
            .filter(|run| run.status == mirk_core::TestStatus::Failed)
            .peekable();
        verdict.only_tests_failed
            && failed.peek().is_some()
            && failed.all(|run| scope.have_passed(run))
    };
    let tasks = state
        .store
        .list_thread_tasks(&thread.thread_id)
        .unwrap_or_default();
    let open = tasks.iter().filter(|task| task.status == NEEDS_CHANGES);
    let mut changed = false;
    for task in open.filter(|task| is_fixed(&task.task_id)) {
        changed |= state
            .store
            .update_task_status(&task.task_id, "completed")
            .unwrap_or(false);
    }
    if changed {
        broadcast_thread_tasks_raw(
            &state.store,
            &state.events_tx,
            &thread.thread_id,
            &thread.session_id,
        );
    }
}

/// Among eligible models, prefer ones that can apply the requested effort. When none
/// can, keep the selection so the caller can explain its transport-specific limitation.
fn prefer_requested_effort(
    models: &[ProviderModelSpec],
    allowed: &mut HashSet<String>,
    requested: Option<EffortLevel>,
) {
    let Some(level) = requested else { return };
    let supported: HashSet<_> = models
        .iter()
        .filter(|m| allowed.contains(&m.slug) && m.chat_effort(Some(level), None).is_ok())
        .map(|m| m.slug.clone())
        .collect();
    if !supported.is_empty() {
        *allowed = supported;
    }
}

fn handoff_source(
    source_agent: &str,
    history: &[ChatMessageRecord],
    models: &[ProviderModelSpec],
) -> (String, Option<ProviderId>) {
    let last_reply = history.iter().rev().find(|m| {
        m.role == "assistant"
            && !m.needs_approval
            && m.model_slug.is_some()
            && Note::is_talk(&m.message_id)
    });
    let source_provider = last_reply
        .and_then(|m| m.model_slug.as_deref())
        .and_then(|slug| models.iter().find(|m| m.slug == slug))
        .map(|m| m.provider_id)
        // An agent in the cloud is not the tool on this computer, which may well go on for it.
        .or_else(|| {
            ProviderId::for_history_source(source_agent)
                .filter(|_| !source_agent.ends_with("_cloud"))
        });
    let label = last_reply
        .and_then(|m| m.model_name.as_deref())
        .unwrap_or(match source_agent {
            "claude_code" => "Claude Code",
            "claude_app" => "Claude app",
            "antigravity" => "Antigravity",
            "codex_cli" => "Codex CLI",
            "gemini_cli" => "Gemini CLI",
            "cursor_ide" => "Cursor",
            "morse_api" => "Morse",
            "codex_cloud" => "Codex",
            "claude_cloud" | "claude_remote" => "Claude",
            "antigravity_cloud" => "Antigravity",
            "jules_cloud" => "Jules",
            _ => "Previous agent",
        });
    (label.to_string(), source_provider)
}

fn broadcast_thread_tasks_raw(
    store: &MirkStore,
    events_tx: &broadcast::Sender<ServerWsEvent>,
    thread_id: &str,
    session_id: &str,
) {
    if let Ok(tasks) = store.list_thread_tasks(thread_id) {
        let serialized: Vec<serde_json::Value> = tasks
            .into_iter()
            .filter_map(|t| serde_json::to_value(t).ok())
            .collect();
        let _ = events_tx.send(ServerWsEvent::TasksUpdated {
            session_id: session_id.to_string(),
            thread_id: thread_id.to_string(),
            tasks: serialized,
        });
    }
}

fn split_thought_and_prose(content: &str) -> (Vec<String>, String) {
    let mut thoughts = Vec::new();
    let mut rest = content;
    let mut prose = String::with_capacity(content.len());
    while let Some(open) = rest.find("<think>") {
        prose.push_str(&rest[..open]);
        let after = &rest[open + "<think>".len()..];
        if let Some(close) = after.find("</think>") {
            let t = after[..close].trim();
            if !t.is_empty() {
                thoughts.push(t.to_string());
            }
            rest = &after[close + "</think>".len()..];
        } else {
            let t = after.trim();
            if !t.is_empty() {
                thoughts.push(t.to_string());
            }
            rest = "";
            break;
        }
    }
    prose.push_str(rest);
    (thoughts, prose.trim().to_string())
}

/// The tool steps that Morse lists between its thoughts, such as "• read_file(a.rs)". A model can also
/// think in a list, and what it only plans is no step.
fn steps_of(thoughts: &[String]) -> Vec<&str> {
    let is_step = |line: &&str| {
        let step = line
            .strip_prefix("• ")
            .and_then(|step| step.split_once('('));
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        step.is_some_and(|(tool, _)| !tool.is_empty() && tool.chars().all(is_name))
    };
    let lines = thoughts.iter().flat_map(|block| block.lines());
    lines.map(str::trim).filter(is_step).collect()
}

/// A finished answer for the notes that go to the next specialist, which only hold its beginning: first
/// what was done, then the text. Without steps it stays as it is.
fn steps_first(content: &str) -> std::borrow::Cow<'_, str> {
    let (thoughts, prose) = split_thought_and_prose(content);
    match steps_of(&thoughts) {
        steps if steps.is_empty() => content.into(),
        steps => format!("{}\n\n{prose}", steps.join("\n")).into(),
    }
}

fn compact_pass_output_for_history(content: &str) -> String {
    let (thoughts, prose) = split_thought_and_prose(content);
    let mut steps = steps_of(&thoughts);
    steps.truncate(16);
    let clipped_prose: String = prose.chars().take(1_100).collect();
    if steps.is_empty() {
        clipped_prose
    } else {
        format!(
            "[Completed tool steps: {}]\n{}",
            steps.join(", "),
            clipped_prose
        )
    }
}

fn merge_multi_pass_replies(passes: &[String]) -> String {
    if passes.len() <= 1 {
        return passes.first().cloned().unwrap_or_default();
    }
    let mut all_thoughts: Vec<String> = Vec::new();
    let mut prose_parts: Vec<String> = Vec::new();
    // Each pass whole: the person has read it while it was written.
    for p in passes {
        let (thoughts, prose) = split_thought_and_prose(p);
        all_thoughts.extend(thoughts);
        if !prose.is_empty() {
            prose_parts.push(prose);
        }
    }
    let combined_prose = prose_parts.join("\n\n");
    if all_thoughts.is_empty() {
        combined_prose
    } else {
        format!(
            "<think>\n{}\n</think>\n\n{}",
            all_thoughts.join("\n\n"),
            combined_prose.trim()
        )
    }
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
    let existing = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
    let next_step = existing.len() + 1;
    let task = ThreadTaskItem {
        task_id: new_id("tsk"),
        thread_id: thread_id.clone(),
        step_index: next_step,
        title: body.title,
        status: "pending".to_string(),
        model_name: body.model_name.unwrap_or_else(|| "Auto".to_string()),
        effort: body.effort.unwrap_or_else(|| "Auto".to_string()),
    };
    if let Err(err) = state.store.upsert_chat_task(&task) {
        return internal_error("Adding a task", &err);
    }
    if let Ok(Some(thread)) = state.store.get_thread(&thread_id) {
        broadcast_thread_tasks_raw(
            &state.store,
            &state.events_tx,
            &thread_id,
            &thread.session_id,
        );
    }
    let current = match state.store.list_thread_tasks(&thread_id) {
        Ok(tasks) => tasks,
        Err(err) => return internal_error("Reading tasks", &err),
    };
    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "tasks": current })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct PatchTaskBody {
    status: String,
}

async fn patch_task_status_handler(
    AxumPath(task_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<PatchTaskBody>,
) -> axum::response::Response {
    const STATUSES: [&str; 5] = ["pending", "in_progress", "completed", "failed", "cancelled"];
    if !STATUSES.contains(&body.status.as_str()) {
        return json_error(StatusCode::BAD_REQUEST, "Unknown task status");
    }
    match state.store.update_task_status(&task_id, &body.status) {
        Ok(true) => (
            StatusCode::OK,
            Json(serde_json::json!({ "task_id": task_id, "status": body.status })),
        )
            .into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, "This step no longer exists"),
        Err(err) => internal_error("Updating the step", &err),
    }
}

async fn delete_task_handler(
    AxumPath(task_id): AxumPath<String>,
    State(state): State<AppState>,
) -> axum::response::Response {
    match state.store.delete_task(&task_id) {
        Ok(Some(thread_id)) => {
            if let Ok(Some(thread)) = state.store.get_thread(&thread_id) {
                broadcast_thread_tasks_raw(
                    &state.store,
                    &state.events_tx,
                    &thread_id,
                    &thread.session_id,
                );
            }
            let current = state
                .store
                .list_thread_tasks(&thread_id)
                .unwrap_or_default();
            (
                StatusCode::OK,
                Json(serde_json::json!({ "deleted": true, "task_id": task_id, "tasks": current })),
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Task not found" })),
        )
            .into_response(),
        Err(err) => internal_error("Deleting task", &err),
    }
}

#[derive(Default, Deserialize)]
struct ClearTasksBody {
    #[serde(default)]
    all: bool,
}

async fn clear_thread_tasks_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    body: Option<Json<ClearTasksBody>>,
) -> axum::response::Response {
    let clear_all = body.map(|b| b.all).unwrap_or(false);
    let res = if clear_all {
        state
            .store
            .replace_thread_tasks(&thread_id, &[])
            .map(|()| 0usize)
    } else {
        state.store.clear_completed_tasks(&thread_id)
    };
    if let Err(err) = res {
        return internal_error("Clearing tasks", &err);
    }
    if let Ok(Some(thread)) = state.store.get_thread(&thread_id) {
        broadcast_thread_tasks_raw(
            &state.store,
            &state.events_tx,
            &thread_id,
            &thread.session_id,
        );
    }
    let current = state
        .store
        .list_thread_tasks(&thread_id)
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({ "tasks": current })),
    )
        .into_response()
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
    // Where each score comes from: an exact BenchLM match, or the penalised "unrated" prior
    // (no BenchLM entry for this model: the number is a placeholder, not a measurement).
    let models: Vec<serde_json::Value> = models
        .iter()
        .map(|m| {
            let mut v = serde_json::to_value(m).unwrap_or(serde_json::Value::Null);
            if let Some(o) = v.as_object_mut() {
                let src = if m.evidence == mirk_core::EvidenceConfidence::Unrated {
                    "unrated_prior"
                } else {
                    "benchlm"
                };
                o.insert("score_source".into(), serde_json::json!(src));
            }
            v
        })
        .collect();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "attribution": BENCHLM_ATTRIBUTION,
            "score_source": "benchlm_exact_match",
            "count": models.len(),
            "models": models,
        })),
    )
}

async fn sync_models_handler(State(state): State<AppState>) -> impl IntoResponse {
    let syncer = BenchLmSyncClient::default();
    let snap = syncer
        .load_or_sync(&default_benchlm_cache_path(), true)
        .await;
    let count = snap.models.len();
    let stale = snap.stale;
    let _ = state.store.ensure_catalog_connections_seeded(&snap.models);
    if let Ok(mut bench_ref) = state.benchlm_reference.lock() {
        *bench_ref = snap.models;
    }
    // Explicit sync: also force live model discovery (bridge limits it to 1 per 10 s).
    let refreshed = state.refresh_providers_forced().await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": if stale { "offline" } else { "synced" },
            "attribution": snap.attribution,
            "source_last_updated": snap.source_last_updated,
            "count": count,
            "discovery": discovery_summary(&refreshed.reports),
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

async fn list_sessions_handler(State(state): State<AppState>) -> impl IntoResponse {
    match state.store.list_sessions() {
        Ok(list) => {
            let list = list.into_iter().map(mirk_core::SessionMachine::for_page);
            let list: Vec<_> = list.collect();
            Json(serde_json::json!({ "sessions": list })).into_response()
        }
        Err(err) => internal_error("Listing sessions", &err),
    }
}

async fn get_session_handler(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    if !valid_ident(&session_id) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid session id");
    }
    match state.store.get_or_create_session(&session_id) {
        Ok(machine) => {
            let mut body = serde_json::to_value(machine.for_page()).unwrap_or_default();
            // While a human decision is pending, hand out the single-use nonce that the
            // approval must echo (it is bound to this very `transition_seq`).
            if let Some(nonce) = state.issue_approval_nonce(&session_id) {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert(
                        "approval_nonce".to_string(),
                        serde_json::Value::String(nonce),
                    );
                }
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(err) => internal_error("Reading the session", &err),
    }
}

#[derive(Deserialize)]
struct RestSubmitBody {
    task_id: Option<String>,
    prompt: String,
    origin: Option<ClientOrigin>,
    mode: Option<RoutingMode>,
    requires_approval_on_commit: Option<bool>,
    #[serde(default)]
    model_override: Option<String>,
    #[serde(default)]
    effort_override: Option<EffortLevel>,
}

async fn post_command_handler(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RestSubmitBody>,
) -> axum::response::Response {
    let model = body
        .model_override
        .filter(|slug| !slug.is_empty() && slug != "auto");
    let thread_id = state.store.thread_id_of_session(&session_id).ok().flatten();
    if let Some(wanted) = &model {
        // Somebody typed it, so a wrong name must not silently become another model.
        let thread = thread_id
            .as_deref()
            .and_then(|id| state.store.get_thread(id).ok().flatten());
        let models = match thread.and_then(|thread| thread.computer) {
            Some(host) => match state.view_of(&host).await {
                Ok(there) => refresh_live_providers_and_router(&there).await.1,
                Err(why) => return json_error(StatusCode::CONFLICT, &why.to_string()),
            },
            None => refresh_live_providers_and_router(&state).await.1,
        };
        if !models.iter().any(|m| m.slug == *wanted) {
            let mut known: Vec<&str> = models.iter().map(|m| m.slug.as_str()).collect();
            known.sort_unstable();
            let why = format!(
                "Mirk knows no model `{wanted}`. Available: {}",
                known.join(", ")
            );
            return json_error(StatusCode::BAD_REQUEST, &why);
        }
    }
    // The session of a chat runs like a message typed into that chat.
    if let Some(thread_id) = thread_id {
        let message = PostThreadMessageBody {
            prompt: body.prompt,
            model_override: model,
            effort_override: body.effort_override,
            attached_skills: None,
            mode: body.mode,
            arbiter_mode: None,
            token_saver: mirk_core::TokenSaver::default(),
            auto_finish: None,
            permission_mode: body
                .requires_approval_on_commit
                .unwrap_or(false)
                .then_some(mirk_core::PermissionMode::Ask),
            handoff: false,
            now: false,
            pictures: Vec::new(),
            plan_first: false,
            starts_plan: None,
            beside: None,
            knows_chat: false,
        };
        let id = repeats::id_of(&headers);
        return submit_chat_message(thread_id, state, message, false, id).await;
    }
    if model.is_some() || body.effort_override.is_some() {
        let why = "A model or an effort can only be chosen for the session of a chat.";
        return json_error(StatusCode::BAD_REQUEST, why);
    }
    let task_id = body.task_id.unwrap_or_else(|| new_id("task"));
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
        Ok(resp) => {
            let mut out = serde_json::to_value(&resp).unwrap_or_default();
            if state.connected_agents().is_empty() {
                if let Some(obj) = out.as_object_mut() {
                    obj.insert(
                        "note".to_string(),
                        "Waiting: no agent is connected. Start one with `mirk agent`, or use the session of a chat.".into(),
                    );
                }
            }
            (StatusCode::OK, Json(out)).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// Who is calling? Browser traffic (Studio) carries `Origin`/`Sec-Fetch-*`; scripts do not.
/// This replaces any `origin` a client claims inside an event.
fn origin_from_headers(headers: &HeaderMap) -> ClientOrigin {
    if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
        ClientOrigin::DesktopStudio
    } else {
        ClientOrigin::Cli
    }
}

fn external_event_status(err: &ExternalEventError) -> StatusCode {
    match err {
        ExternalEventError::Forbidden(_) => StatusCode::FORBIDDEN,
        ExternalEventError::ApprovalNonce(_) => StatusCode::PRECONDITION_REQUIRED,
        ExternalEventError::State(_) => StatusCode::CONFLICT,
    }
}

/// Splits the optional `nonce` out of a client event payload (the `SessionEvent` type has
/// no such field, so it travels next to it and is removed before parsing).
fn split_nonce(mut raw: serde_json::Value) -> (serde_json::Value, Option<String>) {
    let nonce = raw
        .as_object_mut()
        .and_then(|o| o.remove("nonce"))
        .and_then(|v| v.as_str().map(ToString::to_string));
    (raw, nonce)
}

async fn post_event_handler(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(raw): Json<serde_json::Value>,
) -> impl IntoResponse {
    let (raw, nonce) = split_nonce(raw);
    let event: SessionEvent = match serde_json::from_value(raw) {
        Ok(e) => e,
        Err(err) => {
            return json_error(StatusCode::BAD_REQUEST, &format!("Invalid event: {err}"));
        }
    };
    match state.handle_external_event(
        &session_id,
        event,
        nonce.as_deref(),
        origin_from_headers(&headers),
    ) {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => json_error(external_event_status(&err), &err.to_string()),
    }
}

/// Browsers carry the token in a `mirk.token.<t>` sub-protocol; the handshake must echo
/// exactly that protocol back or the browser drops the connection.
fn with_token_protocol(ws: WebSocketUpgrade, headers: &HeaderMap) -> WebSocketUpgrade {
    let ws = ws
        .max_message_size(WS_MAX_MESSAGE_BYTES)
        .max_frame_size(WS_MAX_MESSAGE_BYTES);
    match auth::ws_protocol_token(headers) {
        Some((full, _)) => ws.protocols([full]),
        None => ws,
    }
}

#[derive(Deserialize)]
struct ClientWsQuery {
    /// The page puts the text of an answer together from its parts, see [`live_text`].
    #[serde(default)]
    parts: u8,
}

async fn ws_client_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Query(query): Query<ClientWsQuery>,
    far: Option<Extension<web::ViaDoor>>,
    headers: HeaderMap,
) -> axum::response::Response {
    let Some(permit) = state.client_ws.try_acquire() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many WebSocket connections",
        );
    };
    let origin = origin_from_headers(&headers);
    let session = far.and_then(|far| far.0.ended);
    let heard = live_text::Heard::by(query.parts == 1);
    with_token_protocol(ws, &headers)
        .on_upgrade(move |socket| handle_client_ws(socket, state, origin, session, heard, permit))
}

/// A phone that goes out of reach does not say so. It is asked so often whether it is still there.
const FAR_PING: Duration = Duration::from_secs(30);
const FAR_SILENCE: Duration = Duration::from_secs(90);

/// Extracts `nonce` / `agent_id` that travel next to the typed request.
fn split_ws_extras(raw: &mut serde_json::Value) -> (Option<String>, Option<String>) {
    let Some(obj) = raw.as_object_mut() else {
        return (None, None);
    };
    let as_string = |v: serde_json::Value| v.as_str().map(ToString::to_string);
    let top = obj.remove("nonce").and_then(as_string);
    let inner = obj
        .get_mut("event")
        .and_then(|e| e.as_object_mut())
        .and_then(|e| e.remove("nonce"))
        .and_then(as_string);
    let agent = obj.remove("agent_id").and_then(as_string);
    (top.or(inner), agent)
}

/// `session` belongs to a browser elsewhere: it turns true when that signs out.
async fn handle_client_ws(
    socket: WebSocket,
    state: AppState,
    origin: ClientOrigin,
    mut session: Option<watch::Receiver<bool>>,
    mut heard: live_text::Heard,
    _permit: auth::ConnectionPermit,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (direct_tx, mut direct_rx) = mpsc::channel::<ServerWsEvent>(WS_OUTBOUND_QUEUE);
    let mut bcast_rx = state.events_tx.subscribe();
    let mut shutdown_send = state.shutdown_tx.subscribe();
    let mut shutdown_read = state.shutdown_tx.subscribe();
    let subscribed_session = Arc::new(Mutex::new(None::<String>));
    let sub_reader = Arc::clone(&subscribed_session);
    // Ends when this function does.
    let (open_chat, open_rx) = watch::channel(live_chat::OpenChat::default());
    if origin != ClientOrigin::Cli && state.mode != DaemonMode::Hub {
        tokio::spawn(state.clone().follow_open_chat(open_rx));
    }

    let send_origin = origin;
    let is_far = session.is_some();
    let live_texts = Arc::clone(&state.live_texts);
    let send_task = tokio::spawn(async move {
        let mut ping = tokio::time::interval(FAR_PING);
        loop {
            let outbound = tokio::select! {
                _ = ping.tick(), if is_far => {
                    if ws_tx.send(Message::Ping(Vec::new())).await.is_err() {
                        break;
                    }
                    continue;
                }
                msg = direct_rx.recv() => match msg {
                    Some(m) => m,
                    None => break,
                },
                b = bcast_rx.recv() => match b {
                    Ok(bmsg) => {
                        if matches!(
                            bmsg,
                            ServerWsEvent::ToolSetupUpdated { .. }
                                | ServerWsEvent::ProvidersUpdated
                                | ServerWsEvent::ComputersUpdated
                                | ServerWsEvent::AgentSessionsUpdated
                                | ServerWsEvent::ChatChanged { .. }
                                | ServerWsEvent::ChatsChanged
                                | ServerWsEvent::ChatsWorking { .. }
                                | ServerWsEvent::UsageUpdated { .. }
                                | ServerWsEvent::TerminalEvent { .. }
                                | ServerWsEvent::TasksUpdated { .. }
                                | ServerWsEvent::PlanUpdated { .. }
                                | ServerWsEvent::StepsUpdated { .. }
                                | ServerWsEvent::OutsideWork { .. }
                                | ServerWsEvent::BackgroundWork { .. }
                        ) && send_origin == ClientOrigin::Cli
                        {
                            continue;
                        }
                        let filter_sid = sub_reader.lock().ok().and_then(|g| g.clone());
                        let matches_sub = match (&filter_sid, &bmsg) {
                            // The text of an answer is for whoever has its chat open.
                            (
                                None,
                                ServerWsEvent::AgentStreamChunk {
                                    stream: mirk_core::protocol::StreamChannel::AssistantDraft,
                                    ..
                                },
                            ) => false,
                            (None, _) => true,
                            // The page also marks chats that are not open but wait for the person.
                            (Some(sid), ServerWsEvent::AgentApproval { session_id, .. })
                            | (Some(sid), ServerWsEvent::AgentApprovalClosed { session_id, .. })
                            | (
                                Some(sid),
                                ServerWsEvent::StateTransitioned {
                                    session_id,
                                    state: SessionState::WaitingApproval,
                                    ..
                                },
                            ) => {
                                send_origin != ClientOrigin::Cli || sid == session_id
                            }
                            (Some(sid), ServerWsEvent::StateTransitioned { session_id, .. })
                            | (Some(sid), ServerWsEvent::DispatchResult { session_id, .. })
                            | (Some(sid), ServerWsEvent::AgentStreamChunk { session_id, .. })
                            | (Some(sid), ServerWsEvent::AgentStageActivity { session_id, .. })
                            | (Some(sid), ServerWsEvent::ArbiterEvaluated { session_id, .. })
                            | (Some(sid), ServerWsEvent::SessionSnapshot { session_id, .. })
                            | (Some(sid), ServerWsEvent::TerminalEvent { session_id, .. })
                            | (Some(sid), ServerWsEvent::PlanUpdated { session_id, .. })
                            | (Some(sid), ServerWsEvent::StepsUpdated { session_id, .. })
                            | (Some(sid), ServerWsEvent::OutsideWork { session_id, .. })
                            | (Some(sid), ServerWsEvent::BackgroundWork { session_id, .. })
                            | (Some(sid), ServerWsEvent::TasksUpdated { session_id, .. }) => {
                                sid == session_id
                            }
                            _ => true,
                        };
                        if !matches_sub {
                            continue;
                        }
                        match live_texts.for_page(bmsg, &mut heard) {
                            Some(news) => news,
                            None => continue,
                        }
                    }
                    // a slow client missed events: say so instead of silently losing them
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        // The page forgets what it has heard too, and loads the text.
                        heard.forget();
                        ServerWsEvent::Error {
                            code: "EVENTS_LAGGED".to_string(),
                            message: format!(
                                "{missed} events were dropped because this client reads too slowly; re-subscribe to resync"
                            ),
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = shutdown_send.changed() => {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
            };

            if let Ok(json) = serde_json::to_string(&outbound) {
                if ws_tx.send(Message::Text(json)).await.is_err() {
                    break;
                }
            }
        }
    });

    // coarse per-connection flood guard: at most 100 requests per second
    let mut window_start = Instant::now();
    let mut window_count = 0u32;

    loop {
        let signed_out = async {
            match &mut session {
                Some(ended) => drop(ended.wait_for(|ended| *ended).await),
                None => std::future::pending().await,
            }
        };
        let is_silent = async {
            match is_far {
                true => tokio::time::sleep(FAR_SILENCE).await,
                false => std::future::pending().await,
            }
        };
        let frame = tokio::select! {
            f = ws_rx.next() => match f {
                Some(Ok(frame)) => frame,
                _ => break,
            },
            _ = shutdown_read.changed() => break,
            () = signed_out => break,
            () = is_silent => break,
        };
        let Message::Text(text) = frame else {
            continue;
        };
        if window_start.elapsed() >= Duration::from_secs(1) {
            window_start = Instant::now();
            window_count = 0;
        }
        window_count += 1;
        if window_count > 100 {
            let _ = direct_tx
                .send(ServerWsEvent::Error {
                    code: "RATE_LIMITED".to_string(),
                    message: "Too many messages".to_string(),
                })
                .await;
            continue;
        }
        let mut raw = match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) => v,
            Err(err) => {
                let _ = direct_tx
                    .send(ServerWsEvent::Error {
                        code: "INVALID_JSON".to_string(),
                        message: err.to_string(),
                    })
                    .await;
                continue;
            }
        };
        let (nonce, agent_id) = split_ws_extras(&mut raw);
        let req = match serde_json::from_value::<ClientWsRequest>(raw) {
            Ok(r) => r,
            Err(err) => {
                let _ = direct_tx
                    .send(ServerWsEvent::Error {
                        code: "INVALID_JSON".to_string(),
                        message: err.to_string(),
                    })
                    .await;
                continue;
            }
        };

        match req {
            ClientWsRequest::Ping => {
                let _ = direct_tx.send(ServerWsEvent::Pong).await;
            }
            ClientWsRequest::Subscribe { session_id, .. } => {
                if !valid_ident(&session_id) {
                    let _ = direct_tx
                        .send(ServerWsEvent::Error {
                            code: "INVALID_SESSION_ID".to_string(),
                            message: "session_id must be 1-128 characters of [A-Za-z0-9._:-]"
                                .to_string(),
                        })
                        .await;
                    continue;
                }
                if let Ok(mut guard) = subscribed_session.lock() {
                    *guard = Some(session_id.clone());
                }
                open_chat.send_modify(|open| open.session_id = Some(session_id.clone()));
                if let Ok(machine) = state.store.get_or_create_session(&session_id) {
                    let _ = direct_tx
                        .send(ServerWsEvent::SessionSnapshot {
                            session_id,
                            state: machine.state,
                            transition_seq: machine.transition_seq,
                            pending_queue: machine.pending_queue.into_iter().collect(),
                            last_arbiter_score: machine.last_arbiter_score,
                        })
                        .await;
                }
            }
            ClientWsRequest::Watch { is_visible } => {
                open_chat.send_modify(|open| open.is_hidden = !is_visible);
            }
            ClientWsRequest::SubmitTask {
                session_id,
                task_id,
                prompt,
                mode,
                requires_approval_on_commit,
                ..
            } => {
                // the origin is a property of the connection, not of what the client claims
                if let Err(err) = state.handle_submit_task(
                    &session_id,
                    &task_id,
                    &prompt,
                    origin,
                    mode,
                    requires_approval_on_commit,
                ) {
                    let _ = direct_tx
                        .send(ServerWsEvent::Error {
                            code: "SUBMIT_ERROR".to_string(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            ClientWsRequest::ApplyEvent { session_id, event } => {
                if let Err(err) =
                    state.handle_external_event(&session_id, event, nonce.as_deref(), origin)
                {
                    let code = match err {
                        ExternalEventError::Forbidden(_) => "EVENT_FORBIDDEN",
                        ExternalEventError::ApprovalNonce(_) => "APPROVAL_NONCE_REQUIRED",
                        ExternalEventError::State(_) => "STATE_VIOLATION",
                    };
                    let _ = direct_tx
                        .send(ServerWsEvent::Error {
                            code: code.to_string(),
                            message: err.to_string(),
                        })
                        .await;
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
                if let Err(err) = state.dispatch_job_to_agent(
                    &session_id,
                    &job_id,
                    engine,
                    &working_dir,
                    &prompt_or_cmd,
                    verify_cmd,
                    agent_id.as_deref(),
                ) {
                    let _ = direct_tx
                        .send(ServerWsEvent::Error {
                            code: "BRIDGE_DISPATCH_ERROR".to_string(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
        }
    }

    send_task.abort();
}

async fn ws_agent_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> axum::response::Response {
    let Some(permit) = state.agent_ws.try_acquire() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many bridge agent connections",
        );
    };
    with_token_protocol(ws, &headers)
        .on_upgrade(move |socket| handle_agent_ws(socket, state, permit))
}

/// Free-text fields an agent reports about itself end up in `/health` and the logs.
fn clean_agent_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(64).collect()
}

async fn handle_agent_ws(socket: WebSocket, state: AppState, _permit: auth::ConnectionPermit) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<ServerToAgentCommand>(64);
    let conn_id = new_id("conn");
    let mut shutdown_write = state.shutdown_tx.subscribe();
    let mut shutdown_read = state.shutdown_tx.subscribe();

    let writer = tokio::spawn(async move {
        let mut keepalive = tokio::time::interval(Duration::from_secs(30));
        keepalive.tick().await;
        loop {
            let cmd = tokio::select! {
                c = cmd_rx.recv() => match c {
                    Some(c) => c,
                    None => break,
                },
                _ = keepalive.tick() => ServerToAgentCommand::Ping,
                _ = shutdown_write.changed() => {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
            };
            if let Ok(json) = serde_json::to_string(&cmd) {
                if ws_tx.send(Message::Text(json)).await.is_err() {
                    break;
                }
            }
        }
    });

    let mut registered_id: Option<String> = None;
    // an agent that neither answers pings nor sends output for this long is dead
    const IDLE_LIMIT: Duration = Duration::from_secs(120);

    loop {
        let frame = tokio::select! {
            f = tokio::time::timeout(IDLE_LIMIT, ws_rx.next()) => match f {
                Ok(Some(Ok(frame))) => frame,
                Ok(_) => break,
                Err(_) => {
                    warn!("bridge agent connection idle for {IDLE_LIMIT:?}; closing");
                    break;
                }
            },
            _ = shutdown_read.changed() => break,
        };
        let Message::Text(text) = frame else {
            continue;
        };
        // never log frame contents: they can carry prompts, commands and code
        let Ok(msg) = serde_json::from_str::<AgentWsMessage>(&text) else {
            warn!(bytes = text.len(), "Malformed AgentWsMessage");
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
                if registered_id.is_some() {
                    continue;
                }
                if !auth::is_valid_agent_id(&agent_id) {
                    warn!("bridge agent sent an invalid agent id; closing");
                    break;
                }
                let info = ConnectedAgentInfo {
                    agent_id: agent_id.clone(),
                    os: clean_agent_text(&os),
                    arch: clean_agent_text(&arch),
                    default_shell: clean_agent_text(&default_shell),
                    detected_clis: detected_clis
                        .iter()
                        .take(32)
                        .map(|c| clean_agent_text(c))
                        .collect(),
                };
                // An id that is held by a live connection cannot be taken over.
                let inserted = match state.agents.lock() {
                    Ok(mut guard) => {
                        let taken = guard
                            .get(&agent_id)
                            .map(|h| !h.tx.is_closed())
                            .unwrap_or(false);
                        if !taken {
                            guard.insert(
                                agent_id.clone(),
                                RegisteredAgentHandle {
                                    conn_id: conn_id.clone(),
                                    info: info.clone(),
                                    tx: cmd_tx.clone(),
                                },
                            );
                        }
                        !taken
                    }
                    Err(_) => false,
                };
                if !inserted {
                    warn!(agent = %agent_id, "rejected duplicate registration of a connected agent id");
                    break;
                }
                info!(
                    "Bridge agent `{agent_id}` ({}/{}, shell={}) connected",
                    info.os, info.arch, info.default_shell
                );
                registered_id = Some(agent_id.clone());
                let _ = cmd_tx
                    .send(ServerToAgentCommand::Registered { agent_id })
                    .await;
            }
            AgentWsMessage::Heartbeat { .. } => {}
            AgentWsMessage::StreamChunk {
                session_id,
                job_id,
                stream,
                line,
            } => {
                if registered_id.is_none() || !state.job_belongs_to(&conn_id, &session_id, &job_id)
                {
                    warn!("dropped stream chunk for a job that is not assigned to this agent");
                    continue;
                }
                let line: String = line.chars().take(16 * 1024).collect();
                let _ = state.events_tx.send(ServerWsEvent::AgentStreamChunk {
                    session_id,
                    job_id,
                    stream,
                    line,
                    from: 0,
                });
            }
            AgentWsMessage::JobCompleted {
                session_id,
                job_id,
                exec_exit_code,
                verify_exit_code,
                output_digest,
                touched_files,
            } => {
                if registered_id.is_none() {
                    warn!("ignored JobCompleted from an unregistered connection");
                    continue;
                }
                if let Err(why) = state.complete_job(
                    &conn_id,
                    &session_id,
                    &job_id,
                    exec_exit_code,
                    verify_exit_code,
                    output_digest,
                    touched_files,
                ) {
                    warn!(job = %job_id, "rejected JobCompleted: {why}");
                }
            }
        }
    }

    if let Some(id) = registered_id {
        if let Ok(mut guard) = state.agents.lock() {
            if guard
                .get(&id)
                .map(|h| h.conn_id == conn_id)
                .unwrap_or(false)
            {
                guard.remove(&id);
            }
        }
    }
    state.orphan_jobs_of_connection(&conn_id);
    writer.abort();
}

#[cfg(test)]
mod security_tests {
    use super::{local_request_allowed, STUDIO_APP_JS};

    #[test]
    fn page_and_core_know_comments_by_the_same_line() {
        let line = format!("const COMMENTS_HEAD = {:?};", mirk_core::COMMENTS_HEAD);
        assert!(STUDIO_APP_JS.contains(&line));
    }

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
mod step_tests {
    use super::{compact_pass_output_for_history, steps_first};

    #[test]
    fn only_what_morse_did_counts_as_a_step() {
        let plan = "I plan:\n• Delete the loader\n• Look (again) at it";
        let content = format!(
            "<think>\n{plan}\n\n• read_file(a.rs)\n• run_command(cat <<E\nx\nE)\n</think>\n\nDone."
        );
        let steps = "• read_file(a.rs), • run_command(cat <<E";
        let expected = format!("[Completed tool steps: {steps}]\nDone.");
        assert_eq!(compact_pass_output_for_history(&content), expected);
        let notes = "• read_file(a.rs)\n• run_command(cat <<E\n\nDone.";
        assert_eq!(steps_first(&content), notes);
        let other = "<think>\nOnly a thought.\n</think>\n\nDone.";
        assert_eq!(steps_first(other), other);
    }
}

#[cfg(test)]
mod own_reply_tests {
    use super::{imported_from, utc_time, OwnReplies, COMPACT_CHECKPOINT_SLUG};
    use chrono::Utc;
    use mirk_bridge::ExternalAgentSource;
    use mirk_store::ChatMessageRecord;

    fn claude_replies() -> OwnReplies {
        OwnReplies {
            slugs: ["claude-sonnet".to_string()].into(),
            since: Some(chrono::DateTime::<Utc>::MIN_UTC),
            imported: false,
            read_from: vec![imported_from(ExternalAgentSource::ClaudeCode)],
        }
    }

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
            arbiter: None,
            pictures: Vec::new(),
            work: None,
            planning: None,
            plan_state: None,
            needs_approval: false,
            created_at: "2026-12-20T10:00:00Z".to_string(),
        }
    }

    #[test]
    fn messages_from_a_terminal_count_for_the_tool_that_wrote_them() {
        let read = |id: &str, source| ChatMessageRecord {
            selection_reason: Some(imported_from(source)),
            ..msg("assistant", id, None, Some("Some model"))
        };
        let own = claude_replies();
        let mut messages = vec![
            msg("user", "q1", None, None),
            read("in the terminal", ExternalAgentSource::ClaudeCode),
        ];
        assert!(own.turns_since(&messages).is_empty());
        messages.push(read("elsewhere", ExternalAgentSource::CodexCli));
        assert_eq!(own.turns_since(&messages).len(), 1);
    }

    #[test]
    fn answers_from_before_the_session_are_sent_along() {
        // An imported Codex chat in which version 0.7.5 let Codex answer without its session.
        let own = |since: Option<&str>| OwnReplies {
            slugs: ["gpt-codex".to_string()].into(),
            since: since.and_then(utc_time),
            imported: true,
            read_from: vec![imported_from(ExternalAgentSource::CodexCli)],
        };
        let mut messages = vec![
            msg("user", "imported question", None, None),
            msg("assistant", "imported answer", None, Some("Codex CLI")),
            msg("user", "q", None, None),
            msg("assistant", "one-shot answer", Some("gpt-codex"), None),
        ];
        assert_eq!(own(None).turns_since(&messages).len(), 2);
        let linked = own(Some("2026-12-21T10:00:00Z"));
        assert_eq!(linked.turns_since(&messages).len(), 2);
        messages.push(ChatMessageRecord {
            created_at: "2026-12-21T10:00:05Z".to_string(),
            ..msg("assistant", "in the session", Some("gpt-codex"), None)
        });
        assert!(linked.turns_since(&messages).is_empty());
    }

    #[test]
    fn catch_up_contains_only_turns_after_claude() {
        let own = claude_replies();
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
        let tail = own.turns_since(&messages);
        assert_eq!(
            tail,
            vec![
                ("user".to_string(), "q2".to_string()),
                ("assistant".to_string(), "codex answer".to_string())
            ]
        );

        // Imported turns have no Mirk slug. They count for the tool they came from.
        let imported = vec![
            msg("user", "q1", None, None),
            msg("assistant", "imported", None, Some("claude-opus-4")),
        ];
        assert_eq!(own.turns_since(&imported).len(), 2);
        let own = OwnReplies {
            imported: true,
            ..own
        };
        assert!(own.turns_since(&imported).is_empty());
    }

    #[test]
    fn notes_and_replies_from_outside_the_session_do_not_hide_missed_turns() {
        let own = claude_replies();
        let claude = |id: &str| msg("assistant", id, Some("claude-sonnet"), Some("Claude"));
        let messages = [
            msg("user", "q1", None, None),
            claude("in session"),
            msg("user", "q2", None, None),
            claude("error-task-2"),
            msg("user", "q3", None, None),
            claude("gate-task-3"),
        ];
        let missed: Vec<String> = own
            .turns_since(&messages)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert_eq!(missed, ["q2", "q3"]);

        // After a compaction the old session is left, until Claude has answered again.
        let mut compacted = messages[..2].to_vec();
        assert!(!own.compacted_since(&compacted));
        compacted.push(msg(
            "assistant",
            "compact-1",
            Some(COMPACT_CHECKPOINT_SLUG),
            None,
        ));
        assert!(own.compacted_since(&compacted));
        compacted.push(claude("new session"));
        assert!(!own.compacted_since(&compacted));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn a_failed_model_is_left_out_of_auto_unless_it_is_the_only_one() {
        let s = state(DaemonMode::Local);
        let both: HashSet<String> = ["a", "b"].map(String::from).into();
        s.note_model_failure("a");
        assert_eq!(
            s.without_recent_failures(both.clone()),
            HashSet::from(["b".to_string()])
        );
        let only_a = HashSet::from(["a".to_string()]);
        assert_eq!(s.without_recent_failures(only_a.clone()), only_a);
        s.clear_model_failure("a");
        assert_eq!(s.without_recent_failures(both.clone()), both);
    }

    #[test]
    fn two_folders_with_the_same_name_are_two_projects() {
        let root = std::env::temp_dir().join(new_id("mirk-names"));
        let dir = |name: &str| root.join(name).to_string_lossy().into_owned();
        for name in ["one/app", "two/app", "three/app"] {
            std::fs::create_dir_all(dir(name)).unwrap();
        }
        let project =
            |name: &str, dir: String, computer: Option<&str>| mirk_store::ProjectFolderRecord {
                folder_name: name.into(),
                working_dir: Some(dir),
                created_at: String::new(),
                computer: computer.map(String::from),
            };
        let mut known = Vec::new();
        assert_eq!(name_for_project("app", &dir("one/app"), &known), "app");
        known.push(project("app", dir("one/app"), None));
        assert_eq!(name_for_project("app", &dir("one/app"), &known), "app");
        let second = name_for_project("app", &dir("two/app"), &known);
        assert_eq!(second, "app (two)");
        known.push(project(&second, dir("two/app"), None));
        assert_eq!(name_for_project("app", &dir("two/app"), &known), second);
        // Its folder was moved.
        let moved = [project("app", dir("old/app"), None)];
        assert_eq!(name_for_project("app", &dir("one/app"), &moved), "app");
        // The same path on another computer is another folder.
        let far = [project("app", dir("one/app"), Some("server"))];
        assert_eq!(name_for_project("app", &dir("one/app"), &far), "app (one)");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_was_learned_is_there_after_a_restart() {
        let store = MirkStore::open_in_memory().unwrap();
        let first = AppState::new(DaemonMode::Local, store.clone());
        let cat = mirk_core::TaskCategory::ComplexCode;
        first.learn("test-model", cat, 0.9, 1.0);
        let learned = first
            .router
            .lock()
            .unwrap()
            .model_outcome("test-model", cat);
        assert!(learned.is_some());
        let second = AppState::new(DaemonMode::Local, store);
        let restored = second
            .router
            .lock()
            .unwrap()
            .model_outcome("test-model", cat);
        assert_eq!(restored, learned);
    }

    fn state(mode: DaemonMode) -> AppState {
        AppState::new(mode, MirkStore::open_in_memory().unwrap())
    }

    #[test]
    fn idents_are_bounded_and_plain() {
        assert!(valid_ident("sess-th-0123456789abcdef"));
        assert!(valid_ident("a.b_c:d-e"));
        assert!(!valid_ident(""));
        assert!(!valid_ident("has space"));
        assert!(!valid_ident("../x"));
        assert!(!valid_ident(&"a".repeat(129)));
    }

    #[test]
    fn generated_ids_carry_the_full_uuid() {
        let id = new_id("th");
        assert_eq!(id.len(), "th-".len() + 32);
        assert_ne!(new_id("th"), id);
    }

    #[test]
    fn bind_policy_allows_network_only_for_hub() {
        let lan: SocketAddr = "0.0.0.0:7420".parse().unwrap();
        let lo: SocketAddr = "127.0.0.1:7420".parse().unwrap();
        let lo6: SocketAddr = "[::1]:7420".parse().unwrap();
        assert!(validate_bind(DaemonMode::Local, lan).is_err());
        assert!(validate_bind(DaemonMode::Local, "192.168.1.5:7420".parse().unwrap()).is_err());
        assert!(validate_bind(DaemonMode::Local, lo).is_ok());
        assert!(validate_bind(DaemonMode::Local, lo6).is_ok());
        assert!(validate_bind(DaemonMode::Hub, lan).is_ok());
    }

    #[test]
    fn with_token_rejects_weak_tokens() {
        let store = MirkStore::open_in_memory().unwrap();
        assert!(AppState::with_token(DaemonMode::Hub, store.clone(), "short".into()).is_err());
        assert!(AppState::with_token(DaemonMode::Hub, store, "a".repeat(32)).is_ok());
    }

    #[test]
    fn nonce_is_split_from_event_payloads() {
        let (raw, nonce) = split_nonce(
            serde_json::json!({"type":"approve_action","approver":"x","origin":"cli","nonce":"n1"}),
        );
        assert_eq!(nonce.as_deref(), Some("n1"));
        assert!(raw.get("nonce").is_none());
        let ev: SessionEvent = serde_json::from_value(raw).unwrap();
        assert!(matches!(ev, SessionEvent::ApproveAction { .. }));
    }

    #[test]
    fn labels_lose_control_characters_and_are_bounded() {
        assert_eq!(sanitize_label("  Bob\n\u{7}  ", 64), "Bob");
        assert_eq!(sanitize_label(&"x".repeat(500), 10).len(), 10);
    }

    #[test]
    fn only_safe_events_pass_the_external_gate() {
        let st = state(DaemonMode::Local);
        for evt in [
            SessionEvent::PlanReady {
                selected_engine: EngineId::ClaudeCode,
                recommended_skills: vec![],
                skills_need_confirm: false,
            },
            SessionEvent::ExecutionFinished {
                exit_code: 0,
                output_digest: String::new(),
                touched_files: vec![],
            },
            SessionEvent::VerificationPassed {
                arbiter_score: 100.0,
                needs_human_approval: false,
                summary: String::new(),
            },
            SessionEvent::VerificationFailed {
                error_code: String::new(),
                error_message: String::new(),
                circuit_tripped: false,
                escalate_to_approval: false,
            },
            SessionEvent::SubmitTask {
                task_id: "t".into(),
                prompt: "p".into(),
                origin: ClientOrigin::Cli,
                requires_approval_on_commit: false,
            },
        ] {
            let err = st
                .handle_external_event("s1", evt, None, ClientOrigin::Cli)
                .unwrap_err();
            assert!(matches!(err, ExternalEventError::Forbidden(_)), "{err}");
        }
        // invalid session ids never reach the store
        assert!(st
            .handle_external_event("bad id", SessionEvent::ResetToIdle, None, ClientOrigin::Cli)
            .is_err());
    }

    #[test]
    fn approval_nonce_is_only_issued_while_waiting_and_is_stable() {
        let st = state(DaemonMode::Local);
        st.handle_submit_task(
            "s-n",
            "t1",
            "x",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            true,
        )
        .unwrap();
        assert!(st.issue_approval_nonce("s-n").is_none());
        for evt in [
            SessionEvent::PlanReady {
                selected_engine: EngineId::ClaudeCode,
                recommended_skills: vec![],
                skills_need_confirm: false,
            },
            SessionEvent::ExecutionFinished {
                exit_code: 0,
                output_digest: String::new(),
                touched_files: vec![],
            },
            SessionEvent::VerificationPassed {
                arbiter_score: 99.0,
                needs_human_approval: false,
                summary: String::new(),
            },
        ] {
            st.handle_apply_event("s-n", evt).unwrap();
        }
        let a = st.issue_approval_nonce("s-n").unwrap();
        assert_eq!(a, st.issue_approval_nonce("s-n").unwrap());
        assert!(auth::is_valid_token_format(&a));
    }

    #[test]
    fn auth_applies_to_api_and_ws_only() {
        assert!(path_requires_auth("/api/v1/threads"));
        assert!(path_requires_auth("/ws/client"));
        assert!(!path_requires_auth("/"));
        assert!(!path_requires_auth("/app.js"));
        assert!(!path_requires_auth("/health"));
    }

    #[test]
    fn long_running_routes_get_longer_timeouts() {
        // Longer than the longest turn, or a healthy turn is reported as failed.
        for route in ["/api/v1/threads/x/messages", "/api/v1/threads/x/handoff"] {
            assert!(request_timeout(route) > Duration::from_secs(2 * 60 * 60));
        }
        for what in ["", "/copy", "/copy/add", "/restore", "/messages/m/correct"] {
            let route = format!("/api/v1/threads/x{what}");
            assert!(
                request_timeout(&route) > Duration::from_secs(300),
                "{route}"
            );
        }
        for route in ["/api/v1/threads", "/api/v1/threads/x/terminal"] {
            assert!(request_timeout(route) < Duration::from_secs(300), "{route}");
        }
        assert!(request_timeout("/api/v1/threads/x/messages") > request_timeout("/api/v1/threads"));
        assert!(request_timeout("/api/v1/providers/probe") > Duration::from_secs(300));
        assert!(request_timeout("/ws/client") < Duration::from_secs(60));
    }

    #[test]
    fn origin_is_derived_from_browser_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(origin_from_headers(&h), ClientOrigin::Cli);
        h.insert(header::ORIGIN, "http://127.0.0.1:7420".parse().unwrap());
        assert_eq!(origin_from_headers(&h), ClientOrigin::DesktopStudio);
    }
}

#[cfg(test)]
mod usage_limit_tests {
    use super::*;
    use mirk_bridge::model_discovery::{DiscoveredModel, ModelSource, RunnableVia};
    use mirk_bridge::{specs_from_discovered, DiscoveryService, ProviderCredentials};

    fn report(provider_id: ProviderId, models: &[&str]) -> ProviderProbeReport {
        let model = |id: &&str| DiscoveredModel::new(id, id, ModelSource::Live, RunnableVia::Cli);
        let models: Vec<_> = models.iter().map(model).collect();
        ProviderProbeReport {
            provider_id,
            company_name: String::new(),
            sdk_label: String::new(),
            installed: true,
            authenticated: true,
            enabled: true,
            ready: true,
            binary_path: None,
            version: None,
            auth_detail: String::new(),
            install_hint: String::new(),
            login_hint: String::new(),
            models: specs_from_discovered(provider_id, &models),
            desktop_app: None,
            discovery: None,
            has_api_key: false,
            api_key_prefix: None,
        }
    }

    /// Asks no tool of this computer.
    fn state() -> AppState {
        AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap()).with_discovery(
            DiscoveryService::default(),
            Some(ProviderCredentials::default()),
            None,
        )
    }

    #[test]
    fn a_refusal_holds_for_an_hour_and_ends_only_for_its_own_provider() {
        let s = state();
        let all = [
            report(ProviderId::ClaudeCode, &["claude-opus-4-8"]),
            report(ProviderId::OpenAiCodex, &["gpt-6", "gpt-6-mini"]),
            report(ProviderId::Antigravity, &["claude-opus-4-8", "gemini-3"]),
            report(ProviderId::MorseApi, &["carbon"]),
        ];
        let now = Utc::now().timestamp();
        let refuse = |place: usize, text: &str| {
            let report = &all[place];
            s.mark_limit_hit(&all, report, &report.models[0], now + 9 * 3600, text);
        };
        let used_up = || {
            let limits = s.model_limit_status(&all).into_values();
            // No tool has said when its limit ends.
            let used_up = limits.filter(|limit| limit.exhausted && limit.resets_at.is_none());
            let refused = s.refused_models();
            let mut used_up: Vec<_> = used_up
                .map(|limit| {
                    let hours = (refused[&limit.slug].until - now + 60) / 3600;
                    (limit.slug, hours)
                })
                .collect();
            used_up.sort();
            used_up
        };
        let hours = |slug: &str, hours: i64| (slug.to_string(), hours);
        let mut expected = vec![
            hours("agy-claude-opus-4-8", 1),
            hours("claude-opus-4-8", 1),
            hours("codex-gpt-6", 1),
            hours("codex-gpt-6-mini", 1),
            hours("morse-carbon", 9),
        ];
        refuse(0, "You've hit your weekly limit");
        assert_eq!(used_up(), expected[1..2], "Antigravity has its own limits");
        refuse(1, "You've hit your usage limit.");
        refuse(2, "RESOURCE_EXHAUSTED: quota");
        refuse(3, "Morse usage limit reached (insufficient_balance)");
        assert_eq!(used_up(), expected);
        for (provider, prefix) in [
            (ProviderId::ClaudeCode, "claude-"),
            (ProviderId::OpenAiCodex, "codex-"),
            (ProviderId::Antigravity, "agy-"),
        ] {
            s.forget_refusals(provider);
            let is_shared = |slug: &str| prefix == "claude-" && slug.starts_with("agy-claude-");
            expected.retain(|(slug, _)| !slug.starts_with(prefix) && !is_shared(slug));
            assert_eq!(used_up(), expected);
        }
        assert_eq!(expected.len(), 1);
    }

    #[test]
    fn another_provider_goes_on_when_there_is_one() {
        let models = [
            report(ProviderId::Antigravity, &["gemini-3", "gemini-4"]).models,
            report(ProviderId::ClaudeCode, &["claude-opus-4-8"]).models,
        ]
        .concat();
        let slugs = |all: &[&str]| all.iter().map(ToString::to_string).collect::<HashSet<_>>();
        let rest = |all: &[&str]| not_of(ProviderId::Antigravity, &models, slugs(all));
        let both = ["agy-gemini-4", "claude-opus-4-8"];
        assert_eq!(rest(&both), slugs(&both[1..]));
        assert_eq!(rest(&both[..1]), slugs(&both[..1]));
    }

    #[test]
    fn new_limits_replace_only_their_own() {
        let s = state();
        let usage = |provider: &str, used: f64| -> ProviderUsage {
            let window = serde_json::json!({"key": "w", "label": "Weekly", "used_percent": used});
            let usage = serde_json::json!({"provider_id": provider, "windows": [window],
                "source": "", "unlimited": false, "fetched_at": 1});
            serde_json::from_value(usage).unwrap()
        };
        let used = || -> Vec<(ProviderId, f64)> {
            let known = s.cached_usage().into_iter();
            let one = |u: ProviderUsage| (u.provider_id, u.windows[0].used_percent);
            known.map(one).collect()
        };
        s.keep_limits(vec![usage("open_ai_codex", 5.0)]);
        assert!(used().is_empty(), "the first whole refresh finds them");
        let known = vec![usage("open_ai_codex", 10.0), usage("claude_code", 20.0)];
        *s.usage_cache.lock().unwrap() = Some((std::time::Instant::now(), known));
        s.keep_limits(vec![usage("open_ai_codex", 30.0)]);
        let expected = [
            (ProviderId::ClaudeCode, 20.0),
            (ProviderId::OpenAiCodex, 30.0),
        ];
        assert_eq!(used(), expected);
    }
}

#[cfg(test)]
mod history_import_tests {
    use super::*;
    use mirk_bridge::ImportedTurn;

    fn turn(key: &str, role: &str, text: &str, ts: &str) -> ImportedTurn {
        ImportedTurn {
            role: role.to_string(),
            content: text.to_string(),
            model_hint: None,
            tool_actions: vec![],
            timestamp: Some(ts.to_string()),
            key: Some(key.to_string()),
        }
    }

    fn session(id: &str, turns: Vec<ImportedTurn>) -> ImportedAgentSession {
        ImportedAgentSession {
            source: ExternalAgentSource::CodexCli,
            external_session_id: id.to_string(),
            folder: "proj".to_string(),
            working_dir: None,
            title: "T".to_string(),
            resume_cmd: None,
            subagent_count: 0,
            touched_files: vec![],
            turns,
            transcript_path: String::new(),
            bad_lines: 0,
            remote: false,
            remote_ids: Vec::new(),
        }
    }

    // R10 at the server level: a session continued in the terminal is refreshed, not frozen.
    #[test]
    fn rescan_picks_up_new_turns_of_a_grown_session() {
        let store = MirkStore::open_in_memory().unwrap();
        let two = session(
            "rollout-2025-05-07T10-aaa",
            vec![
                turn("1", "user", "q1", "2024-01-01T00:00:00Z"),
                turn("2", "assistant", "a1", "2024-01-01T00:00:05Z"),
            ],
        );
        let first = persist_imported_session(&store, two.clone(), false).unwrap();
        assert!(first.created);
        let mut four = two;
        four.turns
            .push(turn("3", "user", "q2", "2024-01-02T00:00:00Z"));
        four.turns
            .push(turn("4", "assistant", "a2", "2024-01-02T00:00:09Z"));
        let second = persist_imported_session(&store, four.clone(), false).unwrap();
        assert!(!second.created);
        assert_eq!(second.appended, 2);
        let tid = second.thread_id.unwrap();
        assert_eq!(store.list_messages(&tid).unwrap().len(), 4);
        assert_eq!(
            store.get_thread(&tid).unwrap().unwrap().updated_at,
            "2024-01-02T00:00:09+00:00"
        );
        // A third scan with nothing new changes nothing.
        let third = persist_imported_session(&store, four, false).unwrap();
        assert_eq!((third.appended, third.updated), (0, 0));
    }

    // R5: same-day sessions with a long common id prefix are two threads.
    #[test]
    fn long_common_prefix_ids_make_separate_threads() {
        let store = MirkStore::open_in_memory().unwrap();
        let a = session(
            "rollout-2025-05-07T10-11-22-aaaa",
            vec![turn("1", "user", "a", "2025-05-07T10:00:00Z")],
        );
        let b = session(
            "rollout-2025-05-07T17-33-44-bbbb",
            vec![turn("1", "user", "b", "2025-05-07T17:00:00Z")],
        );
        persist_imported_session(&store, a, false).unwrap();
        persist_imported_session(&store, b, false).unwrap();
        assert_eq!(store.list_threads().unwrap().len(), 2);
    }

    #[test]
    fn deleted_history_stays_deleted_but_an_upload_revives_it() {
        let store = MirkStore::open_in_memory().unwrap();
        let s = session(
            "sess-del",
            vec![turn("1", "user", "x", "2025-01-01T00:00:00Z")],
        );
        let o = persist_imported_session(&store, s.clone(), false).unwrap();
        store.delete_thread(&o.thread_id.unwrap()).unwrap();
        let again = persist_imported_session(&store, s.clone(), false).unwrap();
        assert_eq!(again.skipped_reason.as_deref(), Some("deleted"));
        assert!(store.list_threads().unwrap().is_empty());
        let forced = persist_imported_session(&store, s, true).unwrap();
        assert!(forced.created);
    }
}
