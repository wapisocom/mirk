//! One-click "Connect" flow of a provider: install -> sign in -> verify, run as a background
//! job on the server so the studio only has to start it (`POST .../connect`), watch it
//! (`GET .../job`) and, if wanted, cancel it (`DELETE .../job`). On a computer without a screen the
//! person signs in on that page, and brings a code back (`POST .../job/answer`).
//!
//! Rules:
//! * local mode only (a hub answers 403), one flow per provider at a time (409);
//! * the packages are fixed in the bridge: nothing a client sends reaches a command line;
//! * a finished sign-in is only "done" after the provider really reports as signed in; then a
//!   forced model discovery for that provider runs (not subject to the 10 s limit that guards
//!   person-triggered refreshes);
//! * nothing here ever reports an account identity (no e-mail, no account id).

use super::{
    json_error, origin_from_headers, web::ViaDoor, AppState, DaemonMode, Json,
    ProviderActionRunner, ProviderOpGuard,
};
use axum::body::Bytes;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use chrono::Utc;
use mirk_bridge::{
    answer_page_sign_in, cancel_provider_login, install_provider_sdk_detailed,
    launch_provider_sdk_login_detailed, login_status_poll, page_sign_in, provider_auth_status,
    sign_in_changed_at, tool_install::Tool, AuthState, CancelHandle, LoginHow, LoginPollOptions,
    NextStep, PageSignIn, ProviderAuthStatus, ProviderId, SdkActionDetail, SdkActionOutcome,
};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;
use tracing::info;
use uuid::Uuid;

/// Longest a job record is kept after it finished (it is also replaced by the next job).
pub(crate) type JobMap = std::collections::HashMap<&'static str, ProviderJob>;

/// A job as the API shows it. Contains no account identity.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderJobView {
    pub job_id: String,
    pub provider_id: ProviderId,
    /// `installing` | `signing_in` | `verifying` | `done` | `failed`
    pub phase: &'static str,
    pub message: String,
    /// The job is still running.
    pub active: bool,
    /// `failed` because the person cancelled it.
    pub cancelled: bool,
    /// What the UI should offer next after a failure (`login` / `install` / `verify` /
    /// `restart` / `none`).
    pub next_step: NextStep,
    /// The person still has to finish something in the browser / a terminal.
    pub awaiting_user: bool,
    /// Command to run in the person's own terminal when none could be opened.
    pub manual_command: Option<String>,
    /// Sign-in URL to open by hand, when no browser could be launched.
    pub login_url: Option<String>,
    /// To be typed at `login_url`.
    pub user_code: Option<String>,
    /// `login_url` shows a code that belongs into `POST .../job/answer`.
    pub asks_code: bool,
    /// Why the sign-in began again.
    pub trouble: Option<String>,
    /// Number of models available once `done`.
    pub models: Option<usize>,
    pub started_at: String,
    pub updated_at: String,
}

impl ProviderJobView {
    fn nothing_to_do(&mut self) {
        self.awaiting_user = false;
        self.manual_command = None;
        self.login_url = None;
        self.user_code = None;
        self.asks_code = false;
        self.trouble = None;
    }
}

/// How the person wants to be connected.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub(crate) struct How {
    /// Signs in although the tool is signed in, for another account.
    again: bool,
    /// Nobody sits at this computer.
    #[serde(skip)]
    from_afar: bool,
}

pub(crate) struct ProviderJob {
    pub view: ProviderJobView,
    pub cancel: CancelHandle,
}

pub(crate) fn provider_name(pid: ProviderId) -> &'static str {
    match pid {
        ProviderId::ClaudeCode => "Claude Code",
        ProviderId::OpenAiCodex => "Codex",
        ProviderId::GoogleGemini => "Gemini",
        ProviderId::Antigravity => "Antigravity",
        ProviderId::MorseApi => "Morse",
        ProviderId::OllamaLocal => "Ollama",
    }
}

fn installing_message(pid: ProviderId) -> String {
    format!("Setting up {}…", provider_name(pid))
}

impl AppState {
    /// The tools that are being connected now. A page that was loaded again goes on with them.
    pub(crate) fn connecting(&self) -> Vec<&'static str> {
        let jobs = self.provider_jobs.lock().unwrap_or_else(|e| e.into_inner());
        let active = jobs.iter().filter(|(_, job)| job.view.active);
        active.map(|(id, _)| *id).collect()
    }

    fn job_update(&self, id: &'static str, f: impl FnOnce(&mut ProviderJobView)) {
        if let Ok(mut jobs) = self.provider_jobs.lock() {
            if let Some(j) = jobs.get_mut(id) {
                f(&mut j.view);
                j.view.updated_at = Utc::now().to_rfc3339();
            }
        }
    }

    fn job_phase(&self, pid: ProviderId, phase: &'static str, message: impl Into<String>) {
        let message = message.into();
        self.job_update(pid.as_str(), |v| {
            v.phase = phase;
            v.message = message;
            v.nothing_to_do();
        });
    }

    fn job_finish(&self, pid: ProviderId, ok: bool, message: impl Into<String>) {
        let message = message.into();
        self.job_update(pid.as_str(), |v| {
            v.phase = if ok { "done" } else { "failed" };
            v.message = message;
            v.active = false;
            v.nothing_to_do();
        });
    }

    fn job_fail(&self, pid: ProviderId, message: impl Into<String>, next: NextStep) {
        let message = message.into();
        self.job_update(pid.as_str(), |v| {
            v.phase = "failed";
            v.message = message;
            v.active = false;
            v.asks_code = false;
            v.user_code = None;
            v.awaiting_user = false;
            v.next_step = next;
        });
    }

    fn job_cancelled(&self, pid: ProviderId) {
        self.job_update(pid.as_str(), |v| {
            v.phase = "failed";
            v.cancelled = true;
            v.active = false;
            v.nothing_to_do();
            v.message = "Cancelled. Press Connect to start again.".to_string();
        });
    }

    fn current_job(&self, id: &str) -> Option<(ProviderJobView, CancelHandle)> {
        self.provider_jobs
            .lock()
            .ok()?
            .get(id)
            .map(|j| (j.view.clone(), j.cancel.clone()))
    }

    /// Install / sign-in launcher: the injected one in tests, the real bridge otherwise.
    pub(crate) async fn run_install(&self, pid: ProviderId) -> SdkActionDetail {
        match &self.provider_runner {
            Some(run) => detail_from_runner(run, pid, "install").await,
            None => {
                // Joins the background setup; a tool that is there gets its normal update below.
                if let Some(tool) = Tool::from_provider(pid).filter(|_| self.tool_setup.is_on()) {
                    let there = tokio::task::spawn_blocking(move || tool.find().is_some());
                    if !there.await.unwrap_or(false) {
                        return match self.ensure_tool(tool).await {
                            Ok(()) => SdkActionDetail {
                                next_step: NextStep::Login,
                                ..action_detail(
                                    pid,
                                    "install",
                                    true,
                                    format!("{} is ready.", provider_name(pid)),
                                )
                            },
                            Err(e) => SdkActionDetail {
                                next_step: NextStep::Install,
                                ..failed_detail(pid, "install", e.message)
                            },
                        };
                    }
                }
                install_provider_sdk_detailed(pid)
                    .await
                    .unwrap_or_else(|e| failed_detail(pid, "install", e.to_string()))
            }
        }
    }

    pub(crate) async fn run_login(&self, pid: ProviderId, how: LoginHow) -> SdkActionDetail {
        match &self.provider_runner {
            Some(run) => detail_from_runner(run, pid, "login").await,
            None => {
                let done = launch_provider_sdk_login_detailed(pid, how).await;
                self.forget_account(pid);
                done.unwrap_or_else(|e| failed_detail(pid, "login", e.to_string()))
            }
        }
    }

    /// What is known about the account of a tool. The next one has limits of its own.
    fn forget_account(&self, pid: ProviderId) {
        if pid == ProviderId::ClaudeCode {
            mirk_bridge::forget_claude_limits();
        }
        self.forget_refusals(pid);
        let mut known = self.usage_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, usage)) = known.as_mut() {
            usage.retain(|one| one.provider_id != pid);
        }
    }
}

fn failed_detail(pid: ProviderId, action: &str, message: String) -> SdkActionDetail {
    action_detail(pid, action, false, message)
}

fn action_detail(pid: ProviderId, action: &str, ok: bool, message: String) -> SdkActionDetail {
    SdkActionDetail {
        outcome: SdkActionOutcome {
            provider_id: pid,
            action: action.to_string(),
            ok,
            message,
        },
        next_step: NextStep::None,
        awaiting_user: false,
        manual_command: None,
        login_url: None,
        user_code: None,
        asks_code: false,
    }
}

async fn detail_from_runner(
    run: &ProviderActionRunner,
    pid: ProviderId,
    action: &'static str,
) -> SdkActionDetail {
    match run(pid, action).await {
        Ok(outcome) => {
            let ok = outcome.ok;
            SdkActionDetail {
                next_step: match (action, ok) {
                    ("install", true) => NextStep::Login,
                    ("login", true) => NextStep::Verify,
                    _ => NextStep::None,
                },
                awaiting_user: action == "login" && ok,
                ..action_detail(pid, action, ok, outcome.message)
            }
        }
        Err(e) => failed_detail(pid, action, e.to_string()),
    }
}

/// Polls `cancel` while `fut` runs; `None` when the job was cancelled first (the future is
/// dropped, which also kills a child process it owns).
async fn or_cancelled<T>(cancel: &CancelHandle, fut: impl Future<Output = T>) -> Option<T> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return Some(r),
            _ = tokio::time::sleep(Duration::from_millis(120)) => {
                if cancel.is_cancelled() {
                    return None;
                }
            }
        }
    }
}

fn is_signed_in(st: &ProviderAuthStatus) -> bool {
    st.installed && st.state != AuthState::NotAuthenticated && !st.needs_setup
}

/// Shows each step of a sign-in on the page, until it is over. An error says why it did not work.
async fn follow_page_sign_in(
    state: &AppState,
    pid: ProviderId,
    mut news: watch::Receiver<PageSignIn>,
) -> Result<(), String> {
    loop {
        let now = news.borrow_and_update().clone();
        match now.ended {
            Some(true) => return Ok(()),
            Some(false) => return Err(now.trouble.unwrap_or_default()),
            None => state.job_update(pid.as_str(), |v| {
                v.message = now.words();
                v.awaiting_user = now.url.is_some();
                v.login_url = now.url;
                v.user_code = now.code;
                v.asks_code = now.asks;
                v.trouble = now.trouble;
            }),
        }
        if news.changed().await.is_err() {
            return Err("The sign-in ended unexpectedly.".into());
        }
    }
}

/// How waiting for another sign-in has ended.
enum Waited {
    There,
    Cancelled,
    TooLong,
}

/// The tool counts as signed in all the time, so only its file shows when the new sign-in is there.
async fn another_sign_in(
    pid: ProviderId,
    before: SystemTime,
    options: LoginPollOptions,
    cancel: &CancelHandle,
) -> Waited {
    let started = Instant::now();
    loop {
        tokio::time::sleep(options.interval).await;
        if cancel.is_cancelled() {
            return Waited::Cancelled;
        }
        let now = tokio::task::spawn_blocking(move || sign_in_changed_at(pid));
        if now.await.ok().flatten().is_some_and(|now| now != before) {
            return Waited::There;
        }
        if started.elapsed() > options.max_wait {
            return Waited::TooLong;
        }
    }
}

/// The flow itself. Holds the per-provider lock (`_guard`) until it ends.
async fn run_connect_job(
    state: AppState,
    pid: ProviderId,
    how: How,
    cancel: CancelHandle,
    _guard: ProviderOpGuard,
) {
    let name = provider_name(pid);

    // 1. installed? Also where npm installs now, which is asked only once otherwise.
    let forget = mirk_bridge::sdk_bin::forget_lookup_caches;
    let _ = tokio::task::spawn_blocking(forget).await;
    let mut st = provider_auth_status(pid, true).await;
    // Antigravity counts as installed with its desktop app alone; its command-line tool is set up
    // too, but signing in does not depend on it.
    if !st.installed || state.tool_is_missing(pid).await {
        let needed = !st.installed;
        state.job_phase(pid, "installing", installing_message(pid));
        let Some(detail) = or_cancelled(&cancel, state.run_install(pid)).await else {
            return state.job_cancelled(pid);
        };
        if !detail.outcome.ok && needed {
            return state.job_fail(pid, detail.outcome.message.clone(), detail.next_step);
        }
        mirk_bridge::sdk_bin::forget_lookup_caches();
        st = provider_auth_status(pid, true).await;
        if !st.installed {
            // Ollama is a download the person completes: they press Connect again afterwards.
            let (msg, next) = if pid == ProviderId::OllamaLocal {
                (
                    "Finish the Ollama download, then press Connect again.".to_string(),
                    NextStep::Install,
                )
            } else {
                (
                    format!("{name} is almost ready. Mirk will finish setting it up shortly."),
                    NextStep::Verify,
                )
            };
            return state.job_fail(pid, msg, next);
        }
    }
    if cancel.is_cancelled() {
        return state.job_cancelled(pid);
    }

    // 2. signed in?
    let mut goes_on_alone = false;
    if how.again || !is_signed_in(&st) {
        let was_in = is_signed_in(&st);
        // A replaced launcher (tests) touches no tool of this computer.
        let is_real = state.provider_runner.is_none();
        if how.again && is_real {
            if let Some(why) = super::disruption_refusal(pid, "login").await {
                return state.job_fail(pid, why, NextStep::None);
            }
        }
        let before = tokio::task::spawn_blocking(move || sign_in_changed_at(pid));
        let before = before.await.ok().flatten();
        let message = if st.needs_setup {
            format!("{name} is signed in but not set up for background use. Finishing setup…")
        } else {
            format!("Finish signing in to {name}. This card updates automatically.")
        };
        state.job_phase(pid, "signing_in", message);
        let wants = LoginHow {
            from_afar: how.from_afar,
            again: how.again,
        };
        let Some(detail) = or_cancelled(&cancel, state.run_login(pid, wants)).await else {
            cancel_provider_login(pid);
            return state.job_cancelled(pid);
        };
        // A login that could not even start (nothing installed / restart needed) ends the job;
        // "no terminal could be opened" still lets the person sign in by hand while we watch. Not when
        // the tool is signed in already: watching would only find that.
        let by_hand = matches!(detail.next_step, NextStep::Verify | NextStep::Login);
        let keeps_waiting = detail.outcome.ok || detail.awaiting_user || (by_hand && !was_in);
        if !keeps_waiting {
            cancel_provider_login(pid);
            if cancel.is_cancelled() {
                return state.job_cancelled(pid);
            }
            return state.job_fail(pid, detail.outcome.message.clone(), detail.next_step);
        }
        state.job_update(pid.as_str(), |v| {
            v.message = detail.outcome.message.clone();
            v.awaiting_user = true;
            v.manual_command = detail.manual_command.clone();
            v.login_url = detail.login_url.clone();
        });
        let mut options = state.login_poll;
        let news = page_sign_in(pid);
        let in_a_window = was_in && is_real && detail.awaiting_user && news.is_none();
        if let Some(news) = news {
            options.max_wait = options.max_wait.max(mirk_bridge::page_sign_in::PATIENCE);
            let on_page = or_cancelled(&cancel, follow_page_sign_in(&state, pid, news));
            let ended = tokio::select! {
                ended = on_page => ended,
                // The person may also sign in with a terminal.
                _ = signed_in_elsewhere(pid, options, &cancel), if !was_in => Some(Ok(())),
            };
            match ended {
                Some(Ok(())) => {}
                Some(Err(why)) if !cancel.is_cancelled() => {
                    cancel_provider_login(pid);
                    return state.job_fail(pid, why, NextStep::Login);
                }
                _ => {
                    cancel_provider_login(pid);
                    return state.job_cancelled(pid);
                }
            }
        }
        if let (true, Some(before)) = (in_a_window, before) {
            match another_sign_in(pid, before, options, &cancel).await {
                Waited::There => {}
                Waited::Cancelled => {
                    cancel_provider_login(pid);
                    return state.job_cancelled(pid);
                }
                Waited::TooLong => {
                    cancel_provider_login(pid);
                    let msg = "Still waiting for the new sign-in. Press Verify after you finish, or Reconnect to start over.";
                    return state.job_fail(pid, msg, NextStep::Verify);
                }
            }
        }
        // Nobody can see when it is done. The old sign-in counts until then.
        goes_on_alone = in_a_window && before.is_none();
        let poll = login_status_poll(pid, options, &cancel).await;
        if poll.cancelled {
            cancel_provider_login(pid);
            return state.job_cancelled(pid);
        }
        if !poll.authenticated {
            cancel_provider_login(pid);
            let msg = if poll.timed_out {
                "Still waiting for sign-in. Press Verify after you finish, or Connect to start over."
                    .to_string()
            } else if poll.needs_setup {
                format!("{name} is signed in but not set up for background use. Press Connect to finish setup.")
            } else {
                poll.detail
            };
            return state.job_fail(pid, msg, NextStep::Verify);
        }
        if is_real {
            // Meanwhile somebody can have asked with the account from before.
            state.forget_account(pid);
        }
    }
    if !goes_on_alone {
        cancel_provider_login(pid);
    }
    if cancel.is_cancelled() {
        return state.job_cancelled(pid);
    }

    // 3. verify: the provider is really usable now -> enable it and discover its models.
    state.job_phase(
        pid,
        "verifying",
        format!("Verifying {name} and loading its models…"),
    );
    let _ = state.store.set_provider_enabled(pid.as_str(), true);
    // Reading its chat history can take minutes; nobody should wait for that to use it.
    state.import_history_of(pid);
    let refreshed = state.refresh_provider_system_forced(pid).await;
    let Some(d) = refreshed
        .details
        .iter()
        .find(|d| d.report.provider_id == pid)
    else {
        return state.job_fail(
            pid,
            format!("{name} was not found after setup."),
            NextStep::Verify,
        );
    };
    if d.report.ready {
        let n = d.report.models.len();
        state.job_update(pid.as_str(), |v| {
            v.models = Some(n);
        });
        let plural = if n == 1 { "model" } else { "models" };
        state.job_finish(pid, true, format!("{name} connected · {n} {plural}."));
    } else {
        let msg = if d.report.auth_detail.is_empty() {
            format!("{name} is not usable yet. Press Verify after signing in.")
        } else {
            d.report.auth_detail.clone()
        };
        state.job_fail(pid, msg, NextStep::Verify);
    }
}

/// Ends only when the provider is signed in.
async fn signed_in_elsewhere(pid: ProviderId, options: LoginPollOptions, cancel: &CancelHandle) {
    if !login_status_poll(pid, options, cancel).await.authenticated {
        std::future::pending().await
    }
}

/// Local mode only; resolves the provider. Shared by the three job endpoints.
fn gate(state: &AppState, provider_id: &str) -> Result<ProviderId, axum::response::Response> {
    if state.mode != DaemonMode::Local {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Installing provider tools and signing in is only available in the local Mirk app.",
        ));
    }
    ProviderId::from_slug(provider_id)
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "Unknown provider id"))
}

/// `POST /api/v1/providers/:id/connect`: starts the flow and returns at once (`202`).
pub(crate) async fn connect_provider_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
    far: Option<Extension<ViaDoor>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let pid = match gate(&state, &provider_id) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let asked = (!body.is_empty()).then(|| serde_json::from_slice(&body));
    let Ok(asked) = asked.transpose() else {
        return json_error(StatusCode::BAD_REQUEST, "This is no valid request");
    };
    let how = How {
        from_afar: far.is_some(),
        ..asked.unwrap_or_default()
    };
    let Some(guard) = state.try_lock_provider_op(pid) else {
        return json_error(
            StatusCode::CONFLICT,
            &format!("Already connecting {}…", provider_name(pid)),
        );
    };
    let now = Utc::now().to_rfc3339();
    let cancel = CancelHandle::new();
    let view = ProviderJobView {
        job_id: Uuid::new_v4().to_string(),
        provider_id: pid,
        phase: "verifying",
        message: format!("Checking {}…", provider_name(pid)),
        active: true,
        cancelled: false,
        next_step: NextStep::None,
        awaiting_user: false,
        manual_command: None,
        login_url: None,
        user_code: None,
        asks_code: false,
        trouble: None,
        models: None,
        started_at: now.clone(),
        updated_at: now,
    };
    if let Ok(mut jobs) = state.provider_jobs.lock() {
        jobs.insert(
            pid.as_str(),
            ProviderJob {
                view: view.clone(),
                cancel: cancel.clone(),
            },
        );
    }
    info!(
        target: "mirk::audit",
        "provider connect started: provider={} origin={:?} job={} at={}",
        pid.as_str(),
        origin_from_headers(&headers),
        view.job_id,
        view.started_at
    );
    let worker = state.clone();
    tokio::spawn(async move {
        let inner = {
            let (s, c) = (worker.clone(), cancel.clone());
            tokio::spawn(run_connect_job(s, pid, how, c, guard))
        };
        let result = inner.await;
        // A panicking flow must not leave the card spinning forever.
        if result.is_err() {
            worker.job_fail(pid, "Connecting failed unexpectedly.", NextStep::None);
        }
        let done = worker.current_job(pid.as_str()).map(|(v, _)| v);
        info!(
            target: "mirk::audit",
            "provider connect finished: provider={} phase={}",
            pid.as_str(),
            done.map(|v| v.phase).unwrap_or("unknown")
        );
    });
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "job": view, "job_id": view.job_id })),
    )
        .into_response()
}

/// `GET /api/v1/providers/:id/job`: the latest job of the provider (`404` when none ran).
pub(crate) async fn get_provider_job_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let pid = match gate(&state, &provider_id) {
        Ok(p) => p,
        Err(r) => return r,
    };
    match state.current_job(pid.as_str()) {
        Some((view, _)) => {
            (StatusCode::OK, Json(serde_json::json!({ "job": view }))).into_response()
        }
        None => json_error(StatusCode::NOT_FOUND, "No connect job for this provider"),
    }
}

#[derive(Deserialize)]
pub(crate) struct Answer {
    text: String,
}

/// `POST /api/v1/providers/:id/job/answer`: the code that the sign-in page showed. What comes of it
/// shows in the job.
pub(crate) async fn answer_provider_job_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(answer): Json<Answer>,
) -> impl IntoResponse {
    let pid = match gate(&state, &provider_id) {
        Ok(p) => p,
        Err(r) => return r,
    };
    match answer_page_sign_in(pid, &answer.text) {
        Ok(()) => (StatusCode::ACCEPTED, Json(serde_json::json!({}))).into_response(),
        Err(why) => json_error(StatusCode::CONFLICT, why),
    }
}

/// `DELETE /api/v1/providers/:id/job`: cancels a running job (also ends a running sign-in
/// helper process). A finished job is left as it is (`cancelled: false`).
pub(crate) async fn cancel_provider_job_handler(
    AxumPath(provider_id): AxumPath<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let pid = match gate(&state, &provider_id) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some((view, cancel)) = state.current_job(pid.as_str()) else {
        return json_error(StatusCode::NOT_FOUND, "No connect job for this provider");
    };
    if !view.active {
        return (
            StatusCode::OK,
            Json(serde_json::json!({ "cancelled": false, "job": view })),
        )
            .into_response();
    }
    cancel.cancel();
    cancel_provider_login(pid);
    info!(
        target: "mirk::audit",
        "provider connect cancelled: provider={}",
        pid.as_str()
    );
    // Give the worker a moment to wind down so the answer already shows the final state.
    for _ in 0..40 {
        if state
            .current_job(pid.as_str())
            .is_some_and(|(v, _)| !v.active)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let job = state.current_job(pid.as_str()).map(|(v, _)| v);
    (
        StatusCode::OK,
        Json(serde_json::json!({ "cancelled": true, "job": job })),
    )
        .into_response()
}
