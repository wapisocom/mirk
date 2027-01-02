//! Other computers the person has connected through ssh. The tools there work in Mirk's own chats:
//! the router chooses among their models, and the Judge of this computer looks at what they changed.
//!
//! A chat of another computer runs on a view of [`AppState`], see [`AppState::on`]: the same store,
//! events and turns, but the models, limits and failures of that computer.

use crate::discovery::{is_switched_on, router_runnable, ProviderRefresh};
use crate::{internal_error, json_error, AppState, DaemonMode};
use anyhow::Result;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use mirk_bridge::agents::{self, AgentError, AgentKind};
use mirk_bridge::computers::{self as there, FarFolder, FarSession, FoundComputer};
use mirk_bridge::{build_provider_routing_profiles, ssh, ProviderModelSpec, Refusal};
use mirk_core::protocol::ServerWsEvent;
use mirk_core::SmartRouter;
use mirk_store::ChatThreadSummary;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// After this long the tools there are looked at again; until then the known ones are used.
const GOOD_FOR: Duration = Duration::from_secs(15 * 60);
/// A computer that could not be reached is not tried again before.
const FAILED_FOR: Duration = Duration::from_secs(60);

type Limits = Arc<Mutex<HashMap<String, Refusal>>>;
type Failures = Arc<Mutex<HashMap<String, Instant>>>;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What Mirk remembers of each computer while it runs.
#[derive(Default)]
pub(crate) struct Computers {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    /// Held while a computer is being connected, and while Mirk's key for it is deleted.
    keys: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(Default)]
struct Slot {
    /// Held while the computer is asked, so that everybody shares one answer.
    asking: tokio::sync::Mutex<()>,
    known: Mutex<Known>,
    limits: Limits,
    failures: Failures,
    /// One at a time writes the copies of the transcripts there. When each was fetched last.
    fetched: Mutex<HashMap<String, Instant>>,
    /// When fetching failed last, and how often in a row.
    not_fetched: Mutex<Option<(Instant, u32)>>,
    sessions: tokio::sync::Mutex<Option<(Instant, Arc<FarSessions>)>>,
    /// Which of them has which name on claude.ai. They can be read while the computer is asked.
    names: Mutex<HashMap<String, String>>,
}

/// The sessions there, and the tools that could not be asked.
#[derive(Default, Serialize)]
pub(crate) struct FarSessions {
    sessions: Vec<FarSession>,
    errors: Vec<ToolProblem>,
}

#[derive(Serialize)]
struct ToolProblem {
    kind: AgentKind,
    message: String,
}

/// An open chat asks at most this often whether its session has news there.
pub(crate) const FETCH_PAUSE: Duration = Duration::from_secs(10);
/// So long nobody asks by himself for news of an open chat after the computer did not answer. Each
/// time it takes five times as long, up to the second one.
const NOT_FETCHED_PAUSE: Duration = Duration::from_secs(60);
const LONGEST_NOT_FETCHED: Duration = Duration::from_secs(30 * 60);
/// A computer that somebody signed in to but never connected keeps Mirk's key for this long.
const UNUSED_KEY: Duration = Duration::from_secs(10 * 60);
const SESSIONS_GOOD_FOR: Duration = Duration::from_secs(5 * 60);
/// The same when a tool did not answer.
const PART_GOOD_FOR: Duration = Duration::from_secs(30);
/// The same when claude.ai lists a session that nobody knows: its name may be new.
const NAMES_GOOD_FOR: Duration = Duration::from_secs(60);

/// The copy of a transcript: computer, tool and session.
pub(crate) type Copy = (String, AgentKind, String);

/// The folder with the copies of transcripts, one folder for each computer.
pub(crate) fn mirrors(home: &Path) -> PathBuf {
    home.join(".mirk").join("computers")
}

fn mirror_of(home: &Path, host: &str) -> PathBuf {
    // A host may have characters that no file name can have.
    let hash = sha2::Sha256::digest(host.as_bytes());
    let name: String = hash.iter().take(12).map(|b| format!("{b:02x}")).collect();
    mirrors(home).join(name)
}

#[derive(Default, Clone)]
struct Known {
    found: Option<Arc<FoundComputer>>,
    /// Why the last look failed.
    problem: Option<String>,
    /// It is there, but the person has to sign in to it.
    needs_sign_in: bool,
    looked: Option<Instant>,
    looked_at: Option<DateTime<Utc>>,
}

impl Known {
    fn is_fresh(&self) -> bool {
        let good_for = if self.problem.is_some() {
            FAILED_FOR
        } else {
            GOOD_FOR
        };
        self.looked.is_some_and(|at| at.elapsed() < good_for)
    }

    fn answer(&self) -> Option<Result<Arc<FoundComputer>, String>> {
        match (&self.problem, &self.found) {
            (Some(why), _) => Some(Err(why.clone())),
            (None, Some(found)) => Some(Ok(found.clone())),
            (None, None) => None,
        }
    }
}

impl Computers {
    fn slot(&self, host: &str) -> Arc<Slot> {
        lock(&self.slots)
            .entry(host.to_string())
            .or_default()
            .clone()
    }

    async fn use_of_key(&self, host: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let of_host = lock(&self.keys)
            .entry(host.to_string())
            .or_default()
            .clone();
        of_host.lock_owned().await
    }

    fn forget(&self, host: &str) -> Option<Arc<Slot>> {
        lock(&self.slots).remove(host)
    }
}

/// The computer a view of [`AppState`] is for.
pub(crate) struct Computer {
    pub host: String,
    pub list: Arc<ProviderRefresh>,
}

pub(crate) struct Judges {
    pub list: Arc<ProviderRefresh>,
    pub allowed: HashSet<String>,
    pub router: SmartRouter,
}

/// One computer, for a page.
#[derive(Serialize)]
struct ComputerView {
    host: String,
    /// `ready`, `error`, or `unknown`: not looked at since Mirk started.
    state: &'static str,
    message: Option<String>,
    needs_sign_in: bool,
    os: Option<String>,
    checked_at: Option<String>,
    tools: Vec<ToolView>,
}

#[derive(Serialize)]
struct ToolView {
    provider_id: String,
    name: &'static str,
    installed: bool,
    signed_in: bool,
    /// Switched on under Connections; the switch counts for all computers.
    enabled: bool,
    version: Option<String>,
    models: usize,
    message: String,
}

impl AppState {
    /// The state of this computer, also when `self` is the view of another one.
    pub(crate) fn here(&self) -> &AppState {
        self.at_home.as_deref().unwrap_or(self)
    }

    /// Whether the person has connected `host`.
    pub(crate) fn is_connected(&self, host: &str) -> bool {
        let hosts = self.store.list_computers().unwrap_or_default();
        hosts.iter().any(|known| known == host)
    }

    /// The tools of `host`. Old news are good enough while new ones are fetched, unless `now`.
    async fn look_at_computer(&self, host: &str, now: bool) -> Result<Arc<FoundComputer>, String> {
        let slot = self.computers.slot(host);
        let asked = Instant::now();
        let known = lock(&slot.known).clone();
        if now {
            ssh::try_again(host);
        } else {
            if let Some(answer) = known.answer().filter(|_| known.is_fresh()) {
                return answer;
            }
            if let (Some(found), None) = (&known.found, &known.problem) {
                let (state, host) = (self.clone(), host.to_string());
                tokio::spawn(async move { state.ask_computer(&host, &slot, asked).await });
                return Ok(found.clone());
            }
        }
        // It goes on when a page does not wait for it any more.
        let (state, name) = (self.clone(), host.to_string());
        let ask = tokio::spawn(async move { state.ask_computer(&name, &slot, asked).await });
        ask.await
            .unwrap_or_else(|_| Err(format!("{host} could not be looked at.")))
    }

    async fn ask_computer(
        &self,
        host: &str,
        slot: &Slot,
        asked: Instant,
    ) -> Result<Arc<FoundComputer>, String> {
        let _turn = slot.asking.lock().await;
        // Somebody else may have asked meanwhile.
        let known = lock(&slot.known).clone();
        if known.looked.is_some_and(|at| at > asked) {
            if let Some(answer) = known.answer() {
                return answer;
            }
        }
        let switches = self.store.provider_preferences().unwrap_or_default();
        let found = there::find_tools(host, &switches).await;
        let answer = {
            let mut known = lock(&slot.known);
            known.looked = Some(Instant::now());
            known.looked_at = Some(Utc::now());
            match found {
                Ok(found) => {
                    let found = Arc::new(found);
                    known.found = Some(found.clone());
                    known.problem = None;
                    known.needs_sign_in = false;
                    // It answers again.
                    *lock(&slot.not_fetched) = None;
                    Ok(found)
                }
                Err(why) => {
                    known.problem = Some(why.to_string());
                    known.needs_sign_in = matches!(why, AgentError::SignIn(_));
                    Err(why.to_string())
                }
            }
        };
        if self.is_connected(host) {
            let _ = self.events_tx.send(ServerWsEvent::ComputersUpdated);
        }
        answer
    }

    /// Where a turn of `thread` runs: the state with the right models, and the folder.
    pub(crate) async fn place_of(&self, thread: &ChatThreadSummary) -> Result<(Self, PathBuf)> {
        let Some(host) = &thread.computer else {
            return Ok((self.clone(), self.thread_working_dir(thread)?));
        };
        let folder = thread
            .working_dir
            .as_deref()
            .filter(|dir| ssh::is_path(dir));
        let folder = folder.ok_or_else(|| {
            anyhow::anyhow!("Choose a folder on {host} for project '{}'.", thread.folder)
        })?;
        Ok((self.view_of(host).await?, PathBuf::from(folder)))
    }

    /// The view for the chats of `host`.
    pub(crate) async fn view_of(&self, host: &str) -> Result<Self> {
        anyhow::ensure!(
            self.is_connected(host),
            "{host} is not connected to Mirk any more. Press Connect to connect it again."
        );
        let found = self.look_at_computer(host, false).await;
        let found = found.map_err(anyhow::Error::msg)?;
        Ok(self.on(host, &found))
    }

    fn on(&self, host: &str, found: &FoundComputer) -> Self {
        let here = self.here();
        let switches = here.store.provider_preferences().unwrap_or_default();
        let reference = lock(&here.benchlm_reference).clone();
        ssh::set_search_path(host, &found.search_path);
        let mut details = found.tools.clone();
        for report in details.iter_mut().map(|detail| &mut detail.report) {
            report.enabled = is_switched_on(&switches, report);
            report.ready = report.enabled && report.installed && report.authenticated;
            if !reference.is_empty() {
                mirk_bridge::apply_benchlm_scores(&mut report.models, &reference);
            }
        }
        let reports: Vec<_> = details.iter().map(|detail| detail.report.clone()).collect();
        let ready = reports.iter().filter(|report| report.ready);
        let active_models: Vec<ProviderModelSpec> =
            ready.flat_map(|report| report.models.clone()).collect();
        let routable = active_models.iter().filter(|model| router_runnable(model));
        let routable: Vec<ProviderModelSpec> = routable.cloned().collect();
        // It knows all that Mirk has learned, but only the models there.
        let mut router = lock(&here.router).clone();
        router.set_connected_catalog(build_provider_routing_profiles(&routable, &reference));
        let list = ProviderRefresh {
            reports,
            details,
            active_models,
            outcomes: HashMap::new(),
        };
        let slot = here.computers.slot(host);
        Self {
            router: Arc::new(Mutex::new(router)),
            exhausted_models: slot.limits.clone(),
            recent_failures: slot.failures.clone(),
            // Mirk does not know how much is left of the accounts there.
            usage_cache: Arc::default(),
            computer: Some(Arc::new(Computer {
                host: host.to_string(),
                list: Arc::new(list),
            })),
            at_home: Some(Arc::new(here.clone())),
            ..here.clone()
        }
    }

    /// The models of another computer that Auto may choose: all but those the person switched off,
    /// and those that are off until somebody switches them on.
    pub(crate) fn models_on_there(&self, models: &[ProviderModelSpec]) -> HashSet<String> {
        let known = self.store.list_discovered_models(None).unwrap_or_default();
        let known: HashMap<String, bool> = known
            .into_iter()
            .map(|model| (model.slug, model.enabled))
            .collect();
        let is_on = |model: &&ProviderModelSpec| {
            let choice = known.get(&model.slug).copied();
            choice.unwrap_or_else(|| model.default_enabled())
        };
        let on = models.iter().filter(is_on);
        on.map(|model| model.slug.clone()).collect()
    }

    /// The models of this computer that may judge.
    pub(crate) async fn judges(&self) -> Judges {
        let list = match self.known_provider_list() {
            Some(list) => list,
            None => self.provider_list_or_wait().await,
        };
        let limits = self.model_limit_status(&list.reports);
        let is_exhausted = |slug: &str| limits.get(slug).is_some_and(|limit| limit.exhausted);
        Judges {
            allowed: self.judge_slugs(&list.active_models, &is_exhausted),
            router: lock(&self.router).clone(),
            list,
        }
    }

    fn computer_view(&self, host: &str) -> ComputerView {
        let known = lock(&self.computers.slot(host).known).clone();
        let switches = self.store.provider_preferences().unwrap_or_default();
        let found = known.found.as_ref();
        let tools = found.into_iter().flat_map(|found| &found.tools);
        let tools = tools.map(|detail| {
            let report = &detail.report;
            let kind = AgentKind::from_provider(report.provider_id);
            ToolView {
                provider_id: report.provider_id.as_str().to_string(),
                name: kind.map_or("", AgentKind::name),
                installed: report.installed,
                signed_in: report.authenticated,
                enabled: switches
                    .get(report.provider_id.as_str())
                    .copied()
                    .unwrap_or(true),
                version: report.version.clone(),
                models: report.models.len(),
                message: report.auth_detail.clone(),
            }
        });
        // Something else than the last look may have been refused.
        let refusal = ssh::refusal(host);
        let needs_sign_in = known.needs_sign_in || refusal.is_some();
        let problem = refusal.or(known.problem);
        ComputerView {
            host: host.to_string(),
            state: match (&problem, found) {
                (Some(_), _) => "error",
                (None, Some(_)) => "ready",
                (None, None) => "unknown",
            },
            tools: tools.collect(),
            message: problem,
            needs_sign_in,
            os: found.map(|found| found.os.clone()),
            checked_at: known.looked_at.map(|at| at.to_rfc3339()),
        }
    }

    /// Whether a turn runs in a chat of `host`.
    fn works_on(&self, host: &str) -> bool {
        let running = self.in_flight_chats.lock();
        let running: Vec<String> = running
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, tasks)| !tasks.is_empty())
            .map(|(session, _)| session.clone())
            .collect();
        let threads = self.store.list_threads().unwrap_or_default();
        threads.iter().any(|thread| {
            thread.computer.as_deref() == Some(host) && running.contains(&thread.session_id)
        })
    }
}

pub(crate) fn not_here(state: &AppState) -> Option<Response> {
    (state.mode == DaemonMode::Hub).then(|| {
        json_error(
            StatusCode::FORBIDDEN,
            "Other computers can only be connected in Mirk on your own computer.",
        )
    })
}

pub(crate) fn not_connected(host: &str) -> String {
    format!("{host} is not connected to Mirk.")
}

fn unknown(host: &str) -> Response {
    json_error(StatusCode::NOT_FOUND, &not_connected(host))
}

pub(crate) async fn list_handler(State(state): State<AppState>) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    let hosts = match state.store.list_computers() {
        Ok(hosts) => hosts,
        Err(err) => return internal_error("Listing the computers", &err),
    };
    let mut suggestions = tokio::task::spawn_blocking(there::suggestions)
        .await
        .unwrap_or_default();
    suggestions.retain(|name| !hosts.contains(name));
    let computers: Vec<_> = hosts.iter().map(|host| state.computer_view(host)).collect();
    Json(serde_json::json!({ "computers": computers, "suggestions": suggestions })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct ConnectBody {
    host: String,
}

/// Connects a computer: it has to answer and to have at least one of the tools.
pub(crate) async fn connect_handler(
    State(state): State<AppState>,
    Json(body): Json<ConnectBody>,
) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    let host = match ssh::typed_host(&body.host) {
        Ok(host) => host,
        Err(why) => return json_error(StatusCode::BAD_REQUEST, &why),
    };
    let host = host.as_str();
    let _key = state.computers.use_of_key(host).await;
    let found = match state.look_at_computer(host, true).await {
        Ok(found) => found,
        Err(why) => {
            let needs_sign_in = lock(&state.computers.slot(host).known).needs_sign_in;
            if !state.is_connected(host) {
                state.computers.forget(host);
            }
            let answer = serde_json::json!({
                "error": why, "needs_sign_in": needs_sign_in, "host": host
            });
            return (StatusCode::BAD_GATEWAY, Json(answer)).into_response();
        }
    };
    if !found.has_tools() {
        state.computers.forget(host);
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!(
                "{host} answers, but Mirk found no Claude Code, Codex or Antigravity there. \
                 Install one of them on {host}, then connect again."
            ),
        );
    }
    if let Err(err) = state.store.add_computer(host) {
        return internal_error("Saving the computer", &err);
    }
    let _ = state.events_tx.send(ServerWsEvent::ComputersUpdated);
    // The Remote tab then knows which of its sessions are there.
    let (reader, name) = (state.clone(), host.to_string());
    tokio::spawn(async move {
        let _ = reader.sessions_of(&name, SESSIONS_GOOD_FOR).await;
    });
    (StatusCode::CREATED, Json(state.computer_view(host))).into_response()
}

pub(crate) async fn check_handler(
    AxumPath(host): AxumPath<String>,
    State(state): State<AppState>,
) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    if !state.is_connected(&host) {
        return unknown(&host);
    }
    // The answer also says why it did not work.
    let _ = state.look_at_computer(&host, true).await;
    Json(state.computer_view(&host)).into_response()
}

/// Its chats stay and can be read. They go on when the computer is connected again.
pub(crate) async fn disconnect_handler(
    AxumPath(host): AxumPath<String>,
    State(state): State<AppState>,
) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    if state.works_on(&host) {
        return json_error(
            StatusCode::CONFLICT,
            &format!("A chat still works on {host}. Wait for it or stop it first."),
        );
    }
    match state.store.remove_computer(&host) {
        Ok(true) => {}
        Ok(false) => return unknown(&host),
        Err(err) => return internal_error("Removing the computer", &err),
    }
    if let Some(slot) = state.computers.forget(&host) {
        let found = lock(&slot.known).found.clone();
        let (here, host) = (state.clone(), host.clone());
        tokio::spawn(async move {
            // Its programs may wait for a next message.
            for detail in found.iter().flat_map(|found| &found.tools) {
                let report = &detail.report;
                let kind = AgentKind::from_provider(report.provider_id);
                if let (Some(kind), Some(program)) = (kind, &report.binary_path) {
                    agents::restart(kind, Path::new(program)).await;
                }
            }
            here.drop_unused_key(host).await;
        });
    }
    // Only copies; the messages stay in the chats.
    let _ = std::fs::remove_dir_all(mirror_of(&state.discovery.home(), &host));
    let _ = state.events_tx.send(ServerWsEvent::ComputersUpdated);
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
pub(crate) struct FoldersQuery {
    path: Option<String>,
}

pub(crate) async fn folders_handler(
    AxumPath(host): AxumPath<String>,
    Query(query): Query<FoldersQuery>,
    State(state): State<AppState>,
) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    if !state.is_connected(&host) {
        return unknown(&host);
    }
    match there::look_into_folder(&host, query.path.as_deref()).await {
        Ok(folder) => Json(folder).into_response(),
        Err(why) => {
            state.tell_if_refused(&why);
            json_error(status_of(&why), &why.to_string())
        }
    }
}

fn status_of(why: &AgentError) -> StatusCode {
    match why {
        AgentError::Unreachable(_) | AgentError::SignIn(_) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::BAD_REQUEST,
    }
}

impl AppState {
    /// The card of the computer then has a button for signing in.
    fn tell_if_refused(&self, why: &AgentError) {
        if matches!(why, AgentError::SignIn(_)) {
            let _ = self.events_tx.send(ServerWsEvent::ComputersUpdated);
        }
    }

    /// Deletes Mirk's key for a computer that is not connected, here and there.
    async fn drop_unused_key(&self, host: String) {
        let _key = self.computers.use_of_key(&host).await;
        if !self.is_connected(&host) && !self.sign_ins.is_open(&host) {
            let _ = tokio::task::spawn_blocking(move || ssh::drop_own_key(&host)).await;
        }
    }

    /// After a sign-in. The person has some time to install one of the tools there.
    pub(crate) async fn drop_key_if_never_used(self, host: String) {
        tokio::time::sleep(UNUSED_KEY).await;
        self.drop_unused_key(host).await;
    }

    /// The real path of a folder there that a chat may use.
    pub(crate) async fn folder_there(&self, host: &str, path: &str) -> Result<FarFolder, Response> {
        if let Some(refused) = not_here(self) {
            return Err(refused);
        }
        if !self.is_connected(host) {
            return Err(unknown(host));
        }
        let refuse = |status, why: &str| Err(json_error(status, why));
        let folder = match there::look_into_folder(host, Some(path)).await {
            Ok(folder) => folder,
            Err(why) => {
                self.tell_if_refused(&why);
                return refuse(status_of(&why), &why.to_string());
            }
        };
        match self.look_at_computer(host, false).await {
            Ok(found) if crate::paths::holds_credentials(&folder.path, &found.home) => refuse(
                StatusCode::BAD_REQUEST,
                "This folder holds credentials and cannot be used.",
            ),
            Ok(_) => Ok(folder),
            Err(why) => refuse(StatusCode::BAD_GATEWAY, &why),
        }
    }

    /// `POST /folders` with a computer.
    pub(crate) async fn add_folder_there(&self, host: &str, path: Option<&str>) -> Response {
        let folder = match self.folder_there(host, path.unwrap_or("~")).await {
            Ok(folder) => folder.path,
            Err(refused) => return refused,
        };
        let name = folder.rsplit('/').find(|part| !part.is_empty());
        match self
            .store
            .add_far_folder(name.unwrap_or("/"), &folder, host)
        {
            Ok(folder) => (StatusCode::CREATED, Json(folder)).into_response(),
            Err(err) => internal_error("Adding the project", &err),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Sessions that were begun there

/// `times`: how often in a row fetching has failed. At most half an hour.
fn pause_after(times: u32) -> Duration {
    let factor = 5u32.saturating_pow(times.saturating_sub(1));
    NOT_FETCHED_PAUSE
        .saturating_mul(factor)
        .min(LONGEST_NOT_FETCHED)
}

impl AppState {
    /// Brings the copy of a transcript up to date, unless that was done just now. Blocks.
    fn fetch_session(
        &self,
        host: &str,
        kind: AgentKind,
        id: &str,
        pause: Duration,
    ) -> Result<bool, AgentError> {
        let slot = self.computers.slot(host);
        let mut fetched = lock(&slot.fetched);
        if fetched.get(id).is_some_and(|at| at.elapsed() < pause) {
            return Ok(true);
        }
        let mirror = mirror_of(&self.discovery.home(), host);
        let had = there::copied(kind, id, &mirror);
        let found = there::copy_transcript(host, kind, id, &mirror);
        let mut failed = lock(&slot.not_fetched);
        match &found {
            Ok(_) => {
                *failed = None;
                fetched.insert(id.to_string(), Instant::now());
            }
            Err(why) => {
                // A long one can need several times.
                let goes_on = there::copied(kind, id, &mirror) > had;
                let before = failed.filter(|_| !goes_on).map_or(0, |(_, times)| times);
                *failed = Some((Instant::now(), before.saturating_add(1)));
                self.tell_if_refused(why);
            }
        }
        found
    }

    /// For a chat that stays open: in the background, because it can take a while, and seldom when
    /// the computer does not answer.
    pub(crate) fn follow_sessions_of(&self, thread: &ChatThreadSummary, pause: Duration) {
        let Some(host) = thread.computer.as_deref() else {
            return;
        };
        // Nothing connects before the person has signed in again.
        if ssh::refusal(host).is_some() {
            return;
        }
        let slot = self.computers.slot(host);
        let failed = *lock(&slot.not_fetched);
        if failed.is_some_and(|(at, times)| at.elapsed() < pause_after(times)) {
            return;
        }
        // Somebody fetches right now.
        if slot.fetched.try_lock().is_err() {
            return;
        }
        let (state, thread) = (self.clone(), thread.clone());
        tokio::task::spawn_blocking(move || state.fetch_sessions_of(&thread, pause));
    }

    /// The same for all sessions of a chat. Without an answer the chat stays as it is.
    pub(crate) fn fetch_sessions_of(&self, thread: &ChatThreadSummary, pause: Duration) {
        let Some(host) = thread.computer.as_deref() else {
            return;
        };
        if !self.is_connected(host) {
            return;
        }
        for kind in AgentKind::ALL {
            let tool = crate::agent_turns::tool_name(kind);
            let session = self.store.agent_session(&thread.thread_id, tool);
            if let Ok(Some(session)) = session {
                if let Err(why) = self.fetch_session(host, kind, &session.id, pause) {
                    tracing::info!("no news of a session on {host}: {why}");
                    return;
                }
            }
        }
    }

    /// The copies of the transcripts of a chat.
    pub(crate) fn copies_of(&self, thread: &ChatThreadSummary) -> Vec<Copy> {
        let Some(host) = thread.computer.as_deref() else {
            return Vec::new();
        };
        let copy = |kind: AgentKind| {
            let tool = crate::agent_turns::tool_name(kind);
            let session = self.store.agent_session(&thread.thread_id, tool).ok()??;
            Some((host.to_string(), kind, session.id))
        };
        AgentKind::ALL.into_iter().filter_map(copy).collect()
    }

    /// Removes them in the background: one may be fetched right now, which can take a while.
    pub(crate) fn forget_copies(&self, copies: Vec<Copy>) {
        if copies.is_empty() {
            return;
        }
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            for (host, kind, id) in copies {
                state.forget_copy(&host, kind, &id);
            }
        });
    }

    pub(crate) fn forget_copy(&self, host: &str, kind: AgentKind, id: &str) {
        let slot = self.computers.slot(host);
        let mut fetched = lock(&slot.fetched);
        fetched.remove(id);
        there::remove_copy(kind, id, &mirror_of(&self.discovery.home(), host));
    }

    /// Whether `path` is a copy from another computer that was not fetched since Mirk started.
    pub(crate) fn is_old_copy(&self, path: &Path, id: &str) -> bool {
        if !path.starts_with(mirrors(&self.discovery.home())) {
            return false;
        }
        let host = self.computer_of_copy(path);
        !host.is_some_and(|host| lock(&self.computers.slot(&host).fetched).contains_key(id))
    }

    /// After a turn of Mirk: what it wrote there must be known, or it would look new later.
    /// Returns whether it is.
    pub(crate) fn fetch_own_turn(&self, host: &str, kind: AgentKind, id: &str) -> bool {
        for pause in [0, 3, 12] {
            std::thread::sleep(Duration::from_secs(pause));
            if let Ok(found) = self.fetch_session(host, kind, id, Duration::ZERO) {
                return found;
            }
        }
        false
    }

    /// The computer whose transcript was copied to `path`.
    pub(crate) fn computer_of_copy(&self, path: &Path) -> Option<String> {
        let home = self.discovery.home();
        let mut hosts = self.store.list_computers().ok()?.into_iter();
        hosts.find(|host| path.starts_with(mirror_of(&home, host)))
    }

    async fn sessions_of(
        &self,
        host: &str,
        good_for: Duration,
    ) -> Result<Arc<FarSessions>, String> {
        let slot = self.computers.slot(host);
        let mut known = slot.sessions.lock().await;
        let is_good = |(at, all): &&(Instant, Arc<FarSessions>)| {
            let limit = match all.errors.is_empty() {
                true => good_for,
                false => good_for.min(PART_GOOD_FOR),
            };
            at.elapsed() < limit
        };
        if let Some((at, sessions)) = known.as_ref().filter(is_good) {
            tracing::debug!("sessions of {host} are {:?} old", at.elapsed());
            return Ok(sessions.clone());
        }
        let found = self.look_at_computer(host, false).await?;
        let switches = self.store.provider_preferences().unwrap_or_default();
        let asked = found.tools.iter().filter_map(|detail| {
            let report = &detail.report;
            let is_off = switches.get(report.provider_id.as_str()) == Some(&false);
            let kind = AgentKind::from_provider(report.provider_id)?;
            let program = PathBuf::from(report.binary_path.as_ref()?);
            let usable = report.installed && report.authenticated && !is_off;
            let host = host.to_string();
            usable.then_some(
                async move { (kind, there::sessions_there(&host, kind, &program).await) },
            )
        });
        let mut all = FarSessions::default();
        for (kind, answer) in futures_util::future::join_all(asked).await {
            match answer {
                Ok(sessions) => all.sessions.extend(sessions),
                Err(why) => {
                    // What it said before is better than nothing.
                    let before = known.iter().flat_map(|(_, before)| &before.sessions);
                    let before = before.filter(|session| session.info.kind == kind);
                    all.sessions.extend(before.cloned());
                    all.errors.push(ToolProblem {
                        kind,
                        message: why.to_string(),
                    });
                }
            }
        }
        all.sessions
            .sort_by_key(|session| std::cmp::Reverse(session.info.updated_at_ms));
        let all = Arc::new(all);
        *known = Some((Instant::now(), all.clone()));
        self.note_names(host, &slot, &all.sessions);
        Ok(all)
    }

    /// The Remote tab recognizes the sessions there by these names. A chat keeps those of its
    /// session, so that they are known also when the computer does not answer.
    fn note_names(&self, host: &str, slot: &Slot, sessions: &[FarSession]) {
        let of_session = |session: &FarSession| {
            let id = session.info.id.clone();
            let names = session.names.clone().into_iter();
            names.map(move |name| (name, id.clone()))
        };
        let names: HashMap<_, _> = sessions.iter().flat_map(of_session).collect();
        let has_chat = |session: &&FarSession| {
            let thread = self.store.thread_of_agent_session(&session.info.id);
            let thread = thread.ok().flatten();
            let thread = thread.and_then(|id| self.store.get_thread(&id).ok().flatten());
            thread.is_some_and(|thread| thread.computer.as_deref() == Some(host))
        };
        let named = sessions.iter().filter(|session| !session.names.is_empty());
        let marks: Vec<_> = named.filter(has_chat).map(mark_of).collect();
        let is_marked = crate::agent_sessions::mark_remote(&self.store, &marks);
        let before = std::mem::replace(&mut *lock(&slot.names), names.clone());
        if is_marked || before != names {
            self.tell_remote_sessions_changed();
        }
        if is_marked {
            self.tell_chats_changed();
        }
    }

    /// Asks the connected computers in the background which sessions they have. Those that want a
    /// sign-in first are left alone.
    pub(crate) fn ask_for_sessions_there(&self) {
        for host in self.store.list_computers().unwrap_or_default() {
            if ssh::refusal(&host).is_some() {
                continue;
            }
            let state = self.clone();
            tokio::spawn(async move {
                if let Err(why) = state.sessions_of(&host, NAMES_GOOD_FOR).await {
                    tracing::info!("the sessions of {host} are not known: {why}");
                }
            });
        }
    }

    /// The session behind a claude.ai name on one of the connected computers.
    pub(crate) async fn session_there(&self, name: &str) -> Option<(String, FarSession)> {
        let hosts = self.store.list_computers().unwrap_or_default();
        let ask = hosts.into_iter().map(|host| async move {
            // A session that was opened for other devices just now has a new name.
            for good_for in [SESSIONS_GOOD_FOR, Duration::from_secs(20)] {
                let sessions = self.sessions_of(&host, good_for).await.ok()?;
                let mut sessions = sessions.sessions.iter();
                let found = sessions.find(|session| session.names.iter().any(|n| n == name));
                if let Some(found) = found {
                    return Some((host, found.clone()));
                }
            }
            None
        });
        let found = futures_util::future::join_all(ask).await;
        found.into_iter().flatten().next()
    }

    /// The names under which claude.ai lists the known sessions of connected computers, each with
    /// the computer and the session's own id.
    pub(crate) fn known_names_there(&self) -> HashMap<String, (String, String)> {
        let hosts = self.store.list_computers().unwrap_or_default();
        let mut names = HashMap::new();
        for host in hosts {
            let slot = self.computers.slot(&host);
            let known = lock(&slot.names).clone().into_iter();
            names.extend(known.map(|(name, id)| (name, (host.clone(), id))));
        }
        names
    }

    /// The chat of a session there: the one that has it, else a new one with its messages.
    pub(crate) async fn open_session_there(
        &self,
        host: &str,
        session: &FarSession,
    ) -> Result<Result<String, Response>> {
        // Two clicks must not make two chats.
        static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _one = OPENING.lock().await;
        let info = &session.info;
        let tool = crate::agent_turns::tool_name(info.kind);
        let mark = || {
            if info.remote && crate::agent_sessions::mark_remote(&self.store, &[mark_of(session)]) {
                self.tell_remote_sessions_changed();
                self.tell_chats_changed();
            }
            let mut names = session.names.iter();
            names.try_for_each(|name| self.remove_empty_copy(name))
        };
        let of_other = || {
            let why = "Mirk already has this session from another computer. Go on with it there.";
            json_error(StatusCode::CONFLICT, why)
        };
        if let Some(thread_id) = self.store.thread_of_agent_session(&info.id)? {
            let thread = self.store.get_thread(&thread_id)?;
            if thread.is_none_or(|thread| thread.computer.as_deref() != Some(host)) {
                return Ok(Err(of_other()));
            }
            mark()?;
            return Ok(Ok(thread_id));
        }
        let (state, far, kind, id) = (self.clone(), host.to_string(), info.kind, info.id.clone());
        let import = tokio::task::spawn_blocking(move || {
            state.fetch_session(&far, kind, &id, Duration::ZERO)?;
            // This computer may have a transcript with the same id.
            let found = state.transcript_path(kind, &id);
            let mirror = mirror_of(&state.discovery.home(), &far);
            if found.is_some_and(|path| !path.starts_with(mirror)) {
                return Ok(Err(()));
            }
            Ok::<_, AgentError>(Ok(state.import_opened_session(kind, &id)))
        });
        match import.await? {
            Ok(Ok(Some(thread_id))) => {
                mark()?;
                return Ok(Ok(thread_id));
            }
            Ok(Ok(None)) => {}
            Ok(Err(())) => return Ok(Err(of_other())),
            Err(why) => return Ok(Err(json_error(status_of(&why), &why.to_string()))),
        }
        let Some(dir) = info.cwd.as_deref().filter(|dir| ssh::is_path(dir)) else {
            let why = "This session has no project folder.";
            return Ok(Err(json_error(StatusCode::CONFLICT, why)));
        };
        let name = dir.rsplit('/').find(|part| !part.is_empty()).unwrap_or("/");
        let folder = self.store.add_far_folder(name, dir, host)?.folder_name;
        let title: String = match info.title.trim() {
            "" => "New chat".to_string(),
            title => title.chars().take(80).collect(),
        };
        let thread_id = crate::new_id("th");
        let store = &self.store;
        store.create_thread_full(
            &thread_id,
            &folder,
            Some(dir),
            &title,
            "mirk",
            None,
            None,
            0,
        )?;
        let command = crate::agent_turns::resume_command(info.kind, &info.id);
        store.link_agent_session(&thread_id, tool, &info.id, Some(&command), false)?;
        let note = crate::agent_sessions::earlier_messages_note(&thread_id, info.kind);
        store.append_message(&note)?;
        mark()?;
        Ok(Ok(thread_id))
    }
}

fn mark_of(session: &FarSession) -> mirk_store::RemoteMark {
    mirk_store::RemoteMark {
        tool: crate::agent_turns::tool_name(session.info.kind).into(),
        id: session.info.id.clone(),
        names: session.names.clone(),
    }
}

#[derive(Deserialize)]
pub(crate) struct SessionsQuery {
    refresh: Option<String>,
}

pub(crate) async fn sessions_handler(
    AxumPath(host): AxumPath<String>,
    Query(query): Query<SessionsQuery>,
    State(state): State<AppState>,
) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    if !state.is_connected(&host) {
        return unknown(&host);
    }
    let forced = query.refresh.is_some_and(|wish| wish != "0");
    let good_for = if forced {
        Duration::ZERO
    } else {
        SESSIONS_GOOD_FOR
    };
    let (reader, name) = (state.clone(), host.clone());
    let ask = tokio::spawn(async move { reader.sessions_of(&name, good_for).await });
    let all = match ask.await {
        Ok(Ok(all)) => all,
        Ok(Err(why)) => return json_error(StatusCode::BAD_GATEWAY, &why),
        Err(err) => return internal_error("Asking for the sessions", &err),
    };
    let rows = all.sessions.iter().map(|session| {
        let thread = state.store.thread_of_agent_session(&session.info.id);
        let mut row = serde_json::json!(session.info);
        row["thread_id"] = serde_json::json!(thread.ok().flatten());
        row
    });
    let rows: Vec<_> = rows.collect();
    Json(serde_json::json!({ "sessions": rows, "errors": all.errors })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct OpenSessionBody {
    kind: AgentKind,
    id: String,
}

pub(crate) async fn open_session_handler(
    AxumPath(host): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<OpenSessionBody>,
) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    if !state.is_connected(&host) {
        return unknown(&host);
    }
    let all = match state.sessions_of(&host, SESSIONS_GOOD_FOR).await {
        Ok(all) => all,
        Err(why) => return json_error(StatusCode::BAD_GATEWAY, &why),
    };
    let mut sessions = all.sessions.iter().map(|session| &session.info);
    let Some(at) = sessions.position(|s| s.kind == body.kind && s.id == body.id) else {
        return json_error(StatusCode::NOT_FOUND, "This session no longer exists.");
    };
    match state.open_session_there(&host, &all.sessions[at]).await {
        Ok(Ok(thread_id)) => Json(serde_json::json!({ "thread_id": thread_id })).into_response(),
        Ok(Err(refused)) => refused,
        Err(err) => internal_error("Opening the session", &err),
    }
}
