//! Server side of live model discovery: cache-only reads for passive endpoints, forced
//! refreshes for the explicit "verify / sync" actions, router + store synchronisation.
//!
//! Rules (see MODEL_KESFI_TASARIMI.md):
//! * `GET /providers` and friends never wait for an external API: they read
//!   `DiscoveryService::cached()` and kick off at most one background refresh every few seconds;
//! * only a run without error is written to the store (`upsert_discovered_models`); a failed
//!   run or a "last good" list never overwrites stored rows;
//! * a provider that is not ready (CLI gone, switched off, key removed) has its stored models
//!   marked unavailable (the user's on/off choice is kept);
//! * the router catalog is set to exactly the connected, router-runnable models (an empty list
//!   is valid: nothing connected means nothing is routed).

use super::{AppState, Duration, HashMap, HashSet, ProviderModelSpec, ProviderProbeReport};
use chrono::{DateTime, Utc};
use mirk_bridge::tool_install::Tool;
use mirk_bridge::{
    build_provider_routing_profiles, credentials_from_env_and_home, discoverer_for,
    probe_all_providers_detailed_with, DiscoveredModel, DiscoveryOutcome, DiscoveryService,
    ModelSource, ProviderCredentials, ProviderId, ProviderProbeDetail, RunnableVia,
};
use mirk_core::protocol::ServerWsEvent;
use mirk_core::{infer_model_archetype, ModelArchetype};
use mirk_store::DiscoveredModelInput;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{info, warn};

use crate::known_providers::{KnownProviders, CHECK_GOOD_FOR, FRESH_WAIT};

/// Minimum spacing of background refresh attempts triggered by passive reads.
const BG_REFRESH_SPACING: Duration = Duration::from_secs(20);
/// Minimum spacing of forced refreshes that a person triggers (Verify / sync). System-driven
/// forced refreshes (right after a sign-in finished) are not subject to it.
const USER_FORCE_SPACING: Duration = Duration::from_secs(10);
/// Rows not seen for this long are deleted.
const PRUNE_AFTER_DAYS: i64 = 30;
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);

/// Everything the server needs to run discovery. Cheap to clone through an `Arc`.
pub(crate) struct DiscoveryRuntime {
    pub service: DiscoveryService,
    /// Fixed credentials (tests). `None` = read `<home>/.mirk/credentials.json` + process env on
    /// every refresh so added/removed keys take effect immediately.
    pub creds_override: Option<ProviderCredentials>,
    pub home_override: Option<PathBuf>,
    bg_running: AtomicBool,
    last_bg: Mutex<Option<Instant>>,
    /// What was last applied per provider: skips redundant store writes.
    applied: Mutex<HashMap<ProviderId, Applied>>,
    seeded: AtomicBool,
    /// Spacing for person-triggered forced refreshes (`ZERO` when a custom service is injected:
    /// that service brings its own limiter).
    user_force_spacing: Duration,
    last_user_force: Mutex<Option<Instant>>,
    pub known: KnownProviders,
    /// How long a page waits for a fresh check (without limit when a service is injected).
    pub fresh_wait: Duration,
    /// How long pages share the result of a check (not at all when a service is injected).
    pub check_good_for: Duration,
}

impl DiscoveryRuntime {
    pub(crate) fn new() -> Self {
        // The bridge's own forced-run limiter is off: the server applies the 10 s spacing to
        // person-triggered calls only, so the refresh after a finished sign-in is never dropped.
        let mut rt = Self::with(
            DiscoveryService::new().with_min_force_interval(Duration::ZERO),
            None,
            None,
        );
        rt.user_force_spacing = USER_FORCE_SPACING;
        rt.fresh_wait = FRESH_WAIT;
        rt.check_good_for = CHECK_GOOD_FOR;
        rt
    }

    pub(crate) fn with(
        service: DiscoveryService,
        creds_override: Option<ProviderCredentials>,
        home_override: Option<PathBuf>,
    ) -> Self {
        let known = KnownProviders::default();
        if home_override.is_some() {
            known.use_file();
        }
        Self {
            service,
            creds_override,
            home_override,
            bg_running: AtomicBool::new(false),
            last_bg: Mutex::new(None),
            applied: Mutex::new(HashMap::new()),
            seeded: AtomicBool::new(false),
            user_force_spacing: Duration::ZERO,
            last_user_force: Mutex::new(None),
            known,
            fresh_wait: Duration::from_secs(3600),
            check_good_for: Duration::ZERO,
        }
    }

    pub(crate) fn creds(&self) -> ProviderCredentials {
        self.creds_override
            .clone()
            .unwrap_or_else(|| credentials_from_env_and_home(&self.home()))
    }

    pub(crate) fn home(&self) -> PathBuf {
        self.home_override.clone().unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
        })
    }
}

/// Result of a provider refresh.
pub struct ProviderRefresh {
    pub reports: Vec<ProviderProbeReport>,
    /// Same providers with the tri-state sign-in facts (`auth_state`, `needs_setup`, ...).
    pub details: Vec<ProviderProbeDetail>,
    pub active_models: Vec<ProviderModelSpec>,
    pub outcomes: HashMap<ProviderId, DiscoveryOutcome>,
}

/// A model can be routed only if a chat can really run through a connected path and is not gated.
pub fn router_runnable(m: &ProviderModelSpec) -> bool {
    m.runnable_via != RunnableVia::Api && !m.restricted
}

/// The person's switch for a provider; without one, what can be used is on.
pub(crate) fn is_switched_on(switches: &HashMap<String, bool>, r: &ProviderProbeReport) -> bool {
    let switch = switches.get(r.provider_id.as_str()).copied();
    switch.unwrap_or(r.installed && r.authenticated)
}

#[derive(Debug, Clone, PartialEq)]
struct Applied {
    fetched_at: DateTime<Utc>,
    is_ready: bool,
    /// The models themselves: of two checks at the same time, one can bring the older list with the
    /// time of the newer one. With only the time, the right list was never stored.
    models: Option<Vec<DiscoveredModelInput>>,
}

fn model_input(m: &ProviderModelSpec) -> DiscoveredModelInput {
    DiscoveredModelInput {
        slug: m.slug.clone(),
        api_model_id: m.api_model_id.clone(),
        display_name: m.name.clone(),
        context_window: (m.context_window_tokens > 0).then_some(m.context_window_tokens as i64),
        source: m.source.as_str().to_string(),
        runnable_via: m.runnable_via.as_str().to_string(),
        benchlm_match: m.benchlm_match.clone(),
        default_enabled: m.default_enabled(),
    }
}

impl AppState {
    /// Replaces the discovery service / credentials / home directory (tests, embedders).
    #[must_use]
    pub fn with_discovery(
        mut self,
        service: DiscoveryService,
        creds: Option<ProviderCredentials>,
        home: Option<PathBuf>,
    ) -> Self {
        self.discovery = Arc::new(DiscoveryRuntime::with(service, creds, home));
        self
    }

    /// Latest cached outcome per provider; never touches the network.
    fn cached_outcomes(&self) -> HashMap<ProviderId, DiscoveryOutcome> {
        ProviderId::ALL
            .into_iter()
            .filter_map(|p| self.discovery.service.cached(p).map(|o| (p, o)))
            .collect()
    }

    /// Seeds the last-good lists from the store once (so a provider that is down at startup
    /// still shows the previous live list instead of a static fallback).
    fn seed_discovery_from_store(&self) {
        if self.discovery.seeded.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(rows) = self.store.list_discovered_models(None) else {
            return;
        };
        let mut by_provider: HashMap<ProviderId, Vec<DiscoveredModel>> = HashMap::new();
        for r in rows {
            if !r.available || r.source != ModelSource::Live.as_str() {
                continue;
            }
            let Some(pid) = ProviderId::from_slug(&r.provider_id) else {
                continue;
            };
            let mut m = DiscoveredModel::new(
                &r.api_model_id,
                &r.display_name,
                ModelSource::Live,
                match r.runnable_via.as_str() {
                    "api" => RunnableVia::Api,
                    "both" => RunnableVia::Both,
                    _ => RunnableVia::Cli,
                },
            );
            m.context_window_tokens = r.context_window.and_then(|c| usize::try_from(c).ok());
            m.slug_hint = Some(r.slug);
            by_provider.entry(pid).or_default().push(m);
        }
        for (pid, models) in by_provider {
            self.discovery.service.seed_last_good(pid, models);
        }
    }

    /// Starts one background refresh (TTL-aware, no force) unless one ran very recently.
    /// Also calibrates real usage quotas on startup so exhausted models are flagged immediately.
    pub(crate) fn spawn_background_discovery(&self) {
        {
            let mut last = self
                .discovery
                .last_bg
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if last.is_some_and(|t| t.elapsed() < BG_REFRESH_SPACING) {
                return;
            }
            if self.discovery.bg_running.swap(true, Ordering::SeqCst) {
                return;
            }
            *last = Some(Instant::now());
        }
        let state = self.clone();
        tokio::spawn(async move {
            state.seed_discovery_from_store();
            let creds = state.discovery.creds();
            let home = state.discovery.home();
            let before = state.discovery.known.shown(&home);
            let outcomes = state
                .discovery
                .service
                .discover_all(&creds, &home, false)
                .await;
            let details = state.probe_details(&outcomes).await;
            let reports: Vec<ProviderProbeReport> =
                details.iter().map(|d| d.report.clone()).collect();
            state.apply_provider_reports(&reports, &outcomes);
            if state.discovery.known.shown(&home) != before {
                let _ = state.events_tx.send(ServerWsEvent::ProvidersUpdated);
            }
            if state.discovery.creds_override.is_none() {
                state.refresh_and_broadcast_usage(&reports, false).await;
            }
            state.discovery.bg_running.store(false, Ordering::SeqCst);
        });
    }

    /// Passive refresh used by `GET /providers`, workflows, toggles...: cache only, plus a
    /// background refresh when due.
    pub(crate) async fn refresh_providers_cached(&self) -> ProviderRefresh {
        self.seed_discovery_from_store();
        let outcomes = self.cached_outcomes();
        let refreshed = self.finish_refresh(outcomes).await;
        self.spawn_background_discovery();
        refreshed
    }

    /// A refresh result for a list that is already there.
    pub(crate) fn provider_refresh_from(
        &self,
        details: Vec<ProviderProbeDetail>,
    ) -> ProviderRefresh {
        self.seed_discovery_from_store();
        let outcomes = self.cached_outcomes();
        let reports: Vec<ProviderProbeReport> = details.iter().map(|d| d.report.clone()).collect();
        let active_models = self.apply_provider_reports(&reports, &outcomes);
        ProviderRefresh {
            reports,
            details,
            active_models,
            outcomes,
        }
    }

    /// Explicit refresh (`POST /providers/probe`, `POST /models/sync`): skips the TTL. Forced
    /// runs a person triggers are spaced 10 s apart (a faster repeat reads the cache).
    pub(crate) async fn refresh_providers_forced(&self) -> ProviderRefresh {
        self.seed_discovery_from_store();
        let force = {
            let mut last = self
                .discovery
                .last_user_force
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let allowed = last.is_none_or(|t| t.elapsed() >= self.discovery.user_force_spacing);
            if allowed {
                *last = Some(Instant::now());
            }
            allowed
        };
        if force {
            // Off the async threads: this waits for a tool that is answering right now.
            let forget = || {
                mirk_bridge::sdk_bin::forget_lookup_caches();
                mirk_bridge::auth_detect::invalidate_auth_cache();
            };
            let _ = tokio::task::spawn_blocking(forget).await;
        }
        let creds = self.discovery.creds();
        let home = self.discovery.home();
        let outcomes = self
            .discovery
            .service
            .discover_all(&creds, &home, force)
            .await;
        self.finish_refresh(outcomes).await
    }

    /// System-driven forced discovery of one provider (a sign-in or API key update just finished):
    /// always runs, the 10 s limit for person-triggered refreshes does not apply.
    pub(crate) async fn refresh_provider_system_forced(&self, pid: ProviderId) -> ProviderRefresh {
        self.seed_discovery_from_store();
        let creds = self.discovery.creds();
        let home = self.discovery.home();
        let d = discoverer_for(pid, &creds);
        self.discovery
            .service
            .discover(d.as_ref(), &home, true)
            .await;
        let outcomes = self.cached_outcomes();
        self.finish_refresh(outcomes).await
    }

    async fn finish_refresh(
        &self,
        outcomes: HashMap<ProviderId, DiscoveryOutcome>,
    ) -> ProviderRefresh {
        let details = self.probe_details(&outcomes).await;
        let reports: Vec<ProviderProbeReport> = details.iter().map(|d| d.report.clone()).collect();
        let active_models = self.apply_provider_reports(&reports, &outcomes);
        ProviderRefresh {
            reports,
            details,
            active_models,
            outcomes,
        }
    }

    /// Probes every provider. The on/off choices are read again afterwards: a probe can take
    /// seconds, and a switch moved meanwhile must not jump back.
    async fn probe_details(
        &self,
        outcomes: &HashMap<ProviderId, DiscoveryOutcome>,
    ) -> Vec<ProviderProbeDetail> {
        let creds = self.discovery.creds();
        let home = self.discovery.home();
        let prefs = self.store.provider_preferences().unwrap_or_default();
        let check = self.discovery.known.begin_check();
        let details = probe_all_providers_detailed_with(&prefs, outcomes, &creds, &home).await;
        let mut details = self.discovery.known.finish_check(check, details, &home);
        self.apply_switches_and_keys(&mut details);
        details
    }

    pub(crate) fn apply_switches_and_keys(&self, details: &mut [ProviderProbeDetail]) {
        let now = self.store.provider_preferences().unwrap_or_default();
        for d in details.iter_mut() {
            let r = &mut d.report;
            r.enabled = is_switched_on(&now, r);
            r.ready = r.enabled && r.installed && r.authenticated;
        }
        self.mark_api_keys(details);
    }

    /// Align `has_api_key` / `api_key_prefix` with the active credentials and re-score against the
    /// latest synced 200-model `benchlm_reference`.
    fn mark_api_keys(&self, details: &mut [ProviderProbeDetail]) {
        let creds = self.discovery.creds();
        let reference = self
            .benchlm_reference
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        for d in details {
            d.report.has_api_key = creds.has_api_key(d.report.provider_id);
            d.report.api_key_prefix = creds.masked_prefix(d.report.provider_id);
            let setup = Tool::from_provider(d.report.provider_id)
                .and_then(|t| self.tool_setup.view(t.program()));
            if let Some(setup) = setup.filter(|v| v.state != "ready" && !d.report.installed) {
                d.report.auth_detail = setup.message;
            }
            if !reference.is_empty() {
                mirk_bridge::apply_benchlm_scores(&mut d.report.models, &reference);
            }
        }
    }

    /// Pushes a probe result into the router and the store; returns the ready models (all of
    /// them, including API-only ones, which the picker shows).
    pub fn apply_provider_reports(
        &self,
        reports: &[ProviderProbeReport],
        outcomes: &HashMap<ProviderId, DiscoveryOutcome>,
    ) -> Vec<ProviderModelSpec> {
        let mut active_models = Vec::new();
        for rep in reports {
            if rep.ready {
                active_models.extend(rep.models.clone());
            }
        }

        // Router: exactly the connected models a chat can run through (empty is valid).
        let reference = self
            .benchlm_reference
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        if !reference.is_empty() {
            mirk_bridge::apply_benchlm_scores(&mut active_models, &reference);
        }
        let routable: Vec<ProviderModelSpec> = active_models
            .iter()
            .filter(|m| router_runnable(m))
            .cloned()
            .collect();
        let profiles = build_provider_routing_profiles(&routable, &reference);
        if let Ok(mut router) = self.router.lock() {
            router.set_connected_catalog(profiles);
        }

        // Store.
        let mut applied = self
            .discovery
            .applied
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for rep in reports {
            let pid = rep.provider_id;
            let outcome = outcomes.get(&pid);
            let prev = applied.get(&pid).cloned();
            let was_ready = prev.as_ref().map(|prev| prev.is_ready);
            if !rep.ready {
                if was_ready != Some(false) {
                    if let Err(err) = self.store.mark_provider_models_unavailable(pid.as_str()) {
                        warn!("marking {} models unavailable failed: {err}", pid.as_str());
                    }
                    let now = Applied {
                        fetched_at: prev.map_or_else(Utc::now, |prev| prev.fetched_at),
                        is_ready: false,
                        models: None,
                    };
                    applied.insert(pid, now);
                }
                continue;
            }
            // Ready: persist only an error-free run we have not stored yet.
            let Some(o) = outcome else { continue };
            if o.error.is_some() || o.source == ModelSource::LastGood {
                // Its list could not be read anew, but it is on: the known models work again.
                if was_ready != Some(true) {
                    let slugs: Vec<String> = rep.models.iter().map(|m| m.slug.clone()).collect();
                    match self
                        .store
                        .mark_provider_models_available(pid.as_str(), &slugs)
                    {
                        Ok(_) => {
                            let now = Applied {
                                fetched_at: o.fetched_at,
                                is_ready: true,
                                models: None,
                            };
                            applied.insert(pid, now);
                        }
                        Err(err) => {
                            warn!("marking {} models available failed: {err}", pid.as_str());
                        }
                    }
                }
                continue;
            }
            let now = Applied {
                fetched_at: o.fetched_at,
                is_ready: true,
                models: Some(rep.models.iter().map(model_input).collect()),
            };
            if prev.as_ref() == Some(&now) {
                continue;
            }
            let inputs = now.models.as_deref().unwrap_or_default();
            match self.store.upsert_discovered_models(pid.as_str(), inputs) {
                Ok(()) => {
                    applied.insert(pid, now);
                }
                Err(err) => warn!(
                    "storing discovered models of {} failed: {err}",
                    pid.as_str()
                ),
            }
        }
        active_models
    }

    /// Slugs the router may pick from for chat / preview: ready, router-runnable, enabled and
    /// available models; a pinned model is always included when it is router-runnable.
    pub(crate) fn chat_allowed_slugs(
        &self,
        active_models: &[ProviderModelSpec],
        pinned: Option<&str>,
        is_exhausted: &dyn Fn(&str) -> bool,
    ) -> HashSet<String> {
        let enabled = if self.computer.is_some() {
            self.models_on_there(active_models)
        } else {
            self.store
                .enabled_available_provider_model_slugs()
                .unwrap_or_default()
        };
        let mut set: HashSet<String> = active_models
            .iter()
            .filter(|m| router_runnable(m) && enabled.contains(&m.slug) && !is_exhausted(&m.slug))
            .map(|m| m.slug.clone())
            .collect();
        if let Some(p) = pinned.filter(|p| !p.is_empty() && *p != "auto") {
            if active_models
                .iter()
                .any(|m| m.slug == p && router_runnable(m))
                && !is_exhausted(p)
            {
                set.insert(p.to_string());
            }
        }
        // A model on this computer that nobody measured and whose name says nothing can be made for
        // anything, such as answering customers. The person can choose it; by itself it only helps out.
        let unknown: Vec<ProviderModelSpec> = active_models
            .iter()
            .filter(|m| m.provider_id == ProviderId::OllamaLocal && pinned != Some(m.slug.as_str()))
            .filter(|m| m.benchlm_match.is_none() && set.contains(&m.slug))
            .cloned()
            .collect();
        let unknown: HashSet<String> = build_provider_routing_profiles(&unknown, &[])
            .into_iter()
            .filter(|m| infer_model_archetype(m) == ModelArchetype::General)
            .map(|m| m.slug)
            .collect();
        let is_unknown = |slug: &String| unknown.contains(slug);
        if !set.iter().all(is_unknown) {
            set.retain(|slug| !is_unknown(slug));
        }
        set
    }

    /// Slugs that may judge an answer in Auto. Antigravity never judges, so when nothing else is left
    /// there is no Judge.
    pub(crate) fn judge_slugs(
        &self,
        active_models: &[ProviderModelSpec],
        is_exhausted: &dyn Fn(&str) -> bool,
    ) -> HashSet<String> {
        let mut slugs = self.chat_allowed_slugs(active_models, None, is_exhausted);
        for model in active_models {
            if model.provider_id == ProviderId::Antigravity {
                slugs.remove(&model.slug);
            }
        }
        slugs
    }

    /// Connected-model slugs for task submission / handoff: enabled + available provider
    /// models, plus a manually pinned model.
    pub(crate) fn routing_connected_slugs(&self, pinned: Option<&str>) -> HashSet<String> {
        let mut set = self
            .store
            .enabled_available_provider_model_slugs()
            .unwrap_or_default();
        if let Some(p) = pinned.filter(|p| !p.is_empty() && *p != "auto") {
            set.insert(p.to_string());
        }
        set
    }

    /// Starts the startup check with the refresh after it, background 200-model BenchLM
    /// leaderboard sync, and daily prune.
    pub(crate) fn spawn_discovery_maintenance(&self) {
        // First the check that the first page waits for, then the model lists.
        drop(self.shared_provider_check());
        if self.discovery.creds_override.is_none() {
            let state = self.clone();
            let mut stop_bench = self.shutdown_tx.subscribe();
            tokio::spawn(async move {
                let cache_path = crate::auth::default_benchlm_cache_path();
                let syncer = mirk_adapters::BenchLmSyncClient::default();
                let snap = tokio::select! {
                    s = syncer.load_or_sync(&cache_path, false) => s,
                    _ = stop_bench.wait_for(|s| *s) => return,
                };
                if !snap.models.is_empty() {
                    let _ = state.store.ensure_catalog_connections_seeded(&snap.models);
                    if let Ok(mut bench_ref) = state.benchlm_reference.lock() {
                        if snap.models.len() >= bench_ref.len() || !snap.stale {
                            *bench_ref = snap.models;
                        }
                    }
                }
            });
        }
        let (state, store) = (self.clone(), self.store.clone());
        let mut stop = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            loop {
                let cutoff = (Utc::now() - chrono::Duration::days(PRUNE_AFTER_DAYS)).to_rfc3339();
                match store.prune_stale_models(&cutoff) {
                    Ok(n) if n > 0 => {
                        info!("pruned {n} models not seen for {PRUNE_AFTER_DAYS} days")
                    }
                    Ok(_) => {}
                    Err(err) => warn!("pruning stale models failed: {err}"),
                }
                if let Err(err) = store.clear_old_outputs(&cutoff) {
                    warn!("clearing old outputs failed: {err:#}");
                }
                tokio::select! {
                    _ = tokio::time::sleep(PRUNE_EVERY) => {}
                    _ = stop.wait_for(|s| *s) => return,
                }
                // Not at the start: it has done so by a time that a wrong clock cannot change.
                store.remove_old_copies();
                if let Err(err) = state.tidy_copies().await {
                    warn!("tidying the copies of projects failed: {err:#}");
                }
                let tidied = state.clone();
                drop(tokio::task::spawn_blocking(move || {
                    if let Err(err) = tidied.tidy_changes() {
                        warn!("tidying the copies of changed files failed: {err:#}");
                    }
                }));
            }
        });
    }
}

/// Per-provider discovery summary for API responses: `{id, source, count, stale, error_kind}`.
pub fn discovery_summary(reports: &[ProviderProbeReport]) -> Vec<serde_json::Value> {
    reports
        .iter()
        .map(|r| {
            let d = r.discovery.as_ref();
            serde_json::json!({
                // same spelling as `provider_id` in the provider reports (serde snake_case)
                "id": serde_json::to_value(r.provider_id).unwrap_or_default(),
                "source": d.map(|d| d.source.as_str()).unwrap_or("fallback"),
                "count": d.map(|d| d.count).unwrap_or(r.models.len()),
                "stale": d.map(|d| d.stale).unwrap_or(false),
                "error_kind": d.and_then(|d| d.error_kind),
                "live": d.map(|d| d.live).unwrap_or(false),
                "has_api_key": r.has_api_key,
            })
        })
        .collect()
}

impl AppState {
    /// `{slug: {enabled, available}}` for every stored provider model. The picker greys out
    /// unavailable ones and a pinned model that became unavailable falls back to Auto.
    pub(crate) fn model_state_json(&self) -> serde_json::Value {
        let rows = self.store.list_discovered_models(None).unwrap_or_default();
        let map: serde_json::Map<String, serde_json::Value> = rows
            .into_iter()
            .map(|r| {
                (
                    r.slug,
                    serde_json::json!({ "enabled": r.enabled, "available": r.available }),
                )
            })
            .collect();
        serde_json::Value::Object(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonMode;
    use mirk_bridge::providers::specs_from_discovered;
    use mirk_store::MirkStore;

    #[test]
    fn an_unknown_local_model_only_helps_out() {
        let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap());
        let specs = |provider, id| {
            let model = DiscoveredModel::new(id, id, ModelSource::Live, RunnableVia::Cli);
            let specs = specs_from_discovered(provider, &[model]);
            let inputs: Vec<_> = specs.iter().map(model_input).collect();
            state
                .store
                .upsert_discovered_models(provider.as_str(), &inputs)
                .unwrap();
            specs
        };
        let local = specs(ProviderId::OllamaLocal, "shop-assistant");
        let slug = local[0].slug.clone();
        let allowed = |models: &[ProviderModelSpec], pinned: Option<&str>| {
            state
                .chat_allowed_slugs(models, pinned, &|_| false)
                .contains(&slug)
        };
        assert!(allowed(&local, None), "there is no other one");
        let all = [local.clone(), specs(ProviderId::ClaudeCode, "claude-zz-9")].concat();
        assert!(!allowed(&all, None));
        assert!(allowed(&all, Some(&slug)), "the person has chosen it");
        let mut measured = all.clone();
        measured[0].benchlm_match = Some("known".into());
        assert!(allowed(&measured, None));
        let known_family = specs(ProviderId::OllamaLocal, "qwen4-coder");
        let slugs = state.chat_allowed_slugs(&[all, known_family].concat(), None, &|_| false);
        assert_eq!(slugs.len(), 2, "{slugs:?}");
    }

    #[test]
    fn antigravity_never_judges() {
        let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap());
        let mut all = Vec::new();
        for provider in [ProviderId::ClaudeCode, ProviderId::Antigravity] {
            let id = "claude-opus-4-8";
            let model = DiscoveredModel::new(id, id, ModelSource::Live, RunnableVia::Cli);
            let specs = specs_from_discovered(provider, &[model]);
            let inputs: Vec<_> = specs.iter().map(model_input).collect();
            state
                .store
                .upsert_discovered_models(provider.as_str(), &inputs)
                .unwrap();
            all.extend(specs);
        }
        assert_eq!(state.chat_allowed_slugs(&all, None, &|_| false).len(), 2);
        let claude = HashSet::from(["claude-opus-4-8".to_string()]);
        assert_eq!(state.judge_slugs(&all, &|_| false), claude);
        // Not even when Claude Code is used up.
        let is_claude_code = |slug: &str| claude.contains(slug);
        assert!(state.judge_slugs(&all, &is_claude_code).is_empty());
    }
}
