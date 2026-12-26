//! The last known provider list, so that the Providers list is there at once.
//!
//! A real check starts the command line tools of every vendor. On a busy computer one of them can
//! need twenty seconds, and nothing may wait for that: pages get the last known list, and the
//! check goes on in the background. The list also survives a restart.

use crate::discovery::{is_switched_on, ProviderRefresh};
use crate::{AppState, ServerWsEvent};
use mirk_bridge::{ProviderId, ProviderProbeDetail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::debug;

/// How long a page waits for a fresh check before it gets the last known list.
pub(crate) const FRESH_WAIT: Duration = Duration::from_millis(600);
/// Pages that ask within this time after a check get its result instead of the next check.
pub(crate) const CHECK_GOOD_FOR: Duration = Duration::from_secs(30);
/// A longer list on disk is not one that Mirk wrote.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

type Check = watch::Receiver<Option<Arc<ProviderRefresh>>>;

#[derive(Default)]
struct Latest {
    /// Number of the check that produced the list; 0 = read from disk or nothing yet.
    check: u64,
    details: Option<Vec<ProviderProbeDetail>>,
    /// When that check was done.
    checked: Option<Instant>,
    /// Number of the last check that began before [`KnownProviders::expire`].
    outdated: u64,
    read_from_disk: bool,
}

/// What is known of a tool without a look at its models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownTool {
    pub provider: ProviderId,
    pub installed: bool,
    pub authenticated: bool,
    pub enabled: bool,
    pub program: Option<PathBuf>,
}

/// A provider: installed, signed in, and its models.
type Shown = (ProviderId, bool, bool, Vec<String>);

#[derive(Default)]
pub(crate) struct KnownProviders {
    latest: Mutex<Latest>,
    checks: AtomicU64,
    running: Mutex<Option<Check>>,
    /// A page got an old or empty list and wants to hear when the check is done.
    somebody_waits: AtomicBool,
    /// Off in tests that do not name a home of their own: the file is the person's.
    uses_file: AtomicBool,
}

fn file_in(home: &Path) -> PathBuf {
    home.join(".mirk").join("known-providers.json")
}

fn read_file(home: &Path) -> Option<Vec<ProviderProbeDetail>> {
    let path = file_in(home);
    if std::fs::metadata(&path).ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    let list: Vec<ProviderProbeDetail> =
        serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    (!list.is_empty()).then_some(list)
}

/// Written to a second file first: a power cut must not leave half a list behind.
fn write_file(home: &Path, details: &[ProviderProbeDetail]) -> std::io::Result<()> {
    let path = file_in(home);
    let mut list = details.to_vec();
    for d in &mut list {
        // Filled in again from the real keys whenever the list is used.
        d.report.has_api_key = false;
        d.report.api_key_prefix = None;
    }
    let text = serde_json::to_vec(&list)?;
    if std::fs::read(&path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    let Some(dir) = path.parent().filter(|d| d.is_dir()) else {
        return Ok(());
    };
    let draft = dir.join(format!("known-providers.{}.tmp", std::process::id()));
    std::fs::write(&draft, text)?;
    std::fs::rename(&draft, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&draft);
    })
}

impl KnownProviders {
    /// Keeps the list for the next start.
    pub(crate) fn use_file(&self) {
        self.uses_file.store(true, Ordering::Relaxed);
    }

    /// Number for a check that starts now. A check that started earlier never replaces its result.
    pub(crate) fn begin_check(&self) -> u64 {
        self.checks.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Keeps the result of a check and returns the newest list, which can be a later check's.
    pub(crate) fn finish_check(
        &self,
        check: u64,
        details: Vec<ProviderProbeDetail>,
        home: &Path,
    ) -> Vec<ProviderProbeDetail> {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        if latest.check > check {
            return latest.details.clone().unwrap_or(details);
        }
        latest.check = check;
        latest.details = Some(details.clone());
        latest.checked = (check > latest.outdated).then(Instant::now);
        if self.uses_file.load(Ordering::Relaxed) {
            if let Err(err) = write_file(home, &details) {
                debug!("the known provider list was not saved: {err}");
            }
        }
        details
    }

    /// Something has changed: the next page starts a new check. One that runs already may have looked
    /// too early, so its result is shown but does not count as fresh.
    pub(crate) fn expire(&self) {
        {
            let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
            latest.checked = None;
            latest.outdated = self.checks.load(Ordering::SeqCst);
        }
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        *running = None;
    }

    pub(crate) fn is_newer_than(&self, age: Duration) -> bool {
        let latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        latest.checked.is_some_and(|at| at.elapsed() < age)
    }

    fn list(&self, home: &Path) -> Option<Vec<ProviderProbeDetail>> {
        self.read(home, <[_]>::to_vec)
    }

    /// What a page shows of the providers, to notice a change.
    pub(crate) fn shown(&self, home: &Path) -> Option<Vec<Shown>> {
        let provider = |detail: &ProviderProbeDetail| {
            let r = &detail.report;
            let models = r.models.iter().map(|m| m.slug.clone()).collect();
            (r.provider_id, r.installed, r.authenticated, models)
        };
        self.read(home, |list| list.iter().map(provider).collect())
    }

    fn read<T>(&self, home: &Path, look: impl FnOnce(&[ProviderProbeDetail]) -> T) -> Option<T> {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let may_read = self.uses_file.load(Ordering::Relaxed);
        if may_read && latest.details.is_none() && !latest.read_from_disk {
            latest.read_from_disk = true;
            latest.details = read_file(home);
        }
        latest.details.as_deref().map(look)
    }
}

impl AppState {
    /// The provider list for a page: fresh when the check is quick, else the last known one.
    /// `None` only on the very first start, while the first check still runs. Clients hear
    /// `ProvidersUpdated` when a check that they did not wait for is done.
    pub(crate) async fn provider_list(&self) -> Option<Arc<ProviderRefresh>> {
        if self
            .discovery
            .known
            .is_newer_than(self.discovery.check_good_for)
        {
            return self.known_provider_list();
        }
        let mut check = self.shared_provider_check();
        let fresh = tokio::time::timeout(self.discovery.fresh_wait, async {
            check.wait_for(|done| done.is_some()).await.ok()?.clone()
        })
        .await;
        if let Ok(Some(done)) = fresh {
            return Some(done);
        }
        self.discovery
            .known
            .somebody_waits
            .store(true, Ordering::SeqCst);
        // It may have ended just before the line above; then nobody would send the event.
        let done = check.borrow().clone();
        done.or_else(|| self.known_provider_list())
    }

    /// Like [`Self::provider_list`], for work that needs a list: waits on the very first start.
    pub(crate) async fn provider_list_or_wait(&self) -> Arc<ProviderRefresh> {
        if let Some(computer) = &self.computer {
            return computer.list.clone();
        }
        if let Some(list) = self.provider_list().await {
            return list;
        }
        let mut check = self.shared_provider_check();
        let done = check.wait_for(|done| done.is_some()).await;
        match done.ok().and_then(|done| done.clone()) {
            Some(list) => list,
            None => Arc::new(self.refresh_providers_cached().await),
        }
    }

    /// The last known list with today's switches and keys; starts nothing.
    pub(crate) fn known_provider_list(&self) -> Option<Arc<ProviderRefresh>> {
        if let Some(computer) = &self.computer {
            return Some(computer.list.clone());
        }
        let mut details = self.discovery.known.list(&self.discovery.home())?;
        self.apply_switches_and_keys(&mut details);
        Some(Arc::new(self.provider_refresh_from(details)))
    }

    /// The tools of [`Self::known_provider_list`] without their models, whose scores take time.
    pub(crate) fn known_tools(&self) -> Option<Vec<KnownTool>> {
        let switches = self.store.provider_preferences().unwrap_or_default();
        let tool = |detail: &ProviderProbeDetail| {
            let report = &detail.report;
            KnownTool {
                provider: report.provider_id,
                installed: report.installed,
                authenticated: report.authenticated,
                enabled: is_switched_on(&switches, report),
                program: report.binary_path.as_ref().map(PathBuf::from),
            }
        };
        let tools = |list: &[ProviderProbeDetail]| list.iter().map(tool).collect();
        self.discovery.known.read(&self.discovery.home(), tools)
    }

    /// [`Self::known_tools`], or those of the first check if it is quick.
    pub(crate) async fn tools(&self) -> Option<Vec<KnownTool>> {
        if let Some(tools) = self.known_tools() {
            return Some(tools);
        }
        self.provider_list().await?;
        self.known_tools()
    }

    /// The running check, or a new one: many pages asking at once start the tools only once.
    pub(crate) fn shared_provider_check(&self) -> Check {
        let mut running = self
            .discovery
            .known
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(check) = running.as_ref() {
            if check.borrow().is_none() && check.has_changed().is_ok() {
                return check.clone();
            }
        }
        let (tx, rx) = watch::channel(None);
        *running = Some(rx.clone());
        let state = self.clone();
        tokio::spawn(async move {
            let done = state.refresh_providers_cached().await;
            let _ = tx.send(Some(Arc::new(done)));
            if state
                .discovery
                .known
                .somebody_waits
                .swap(false, Ordering::SeqCst)
            {
                let _ = state.events_tx.send(ServerWsEvent::ProvidersUpdated);
            }
        });
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::DiscoveryRuntime;
    use crate::DaemonMode;
    use mirk_bridge::{DiscoveryService, ProviderCredentials};
    use mirk_store::MirkStore;

    /// An own home folder, removed at the end of the test.
    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("mirk-known-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A Mirk whose pages never wait for a check, with an empty home folder.
    fn impatient(home: &Path) -> AppState {
        std::fs::create_dir_all(home.join(".mirk")).unwrap();
        let mut runtime = DiscoveryRuntime::with(
            DiscoveryService::new(),
            Some(ProviderCredentials::default()),
            Some(home.to_path_buf()),
        );
        runtime.fresh_wait = Duration::ZERO;
        let mut state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap());
        state.discovery = Arc::new(runtime);
        state
    }

    fn named(list: &[ProviderProbeDetail], version: &str) -> Vec<ProviderProbeDetail> {
        let mut list = list.to_vec();
        list[0].report.version = Some(version.to_string());
        list
    }

    #[tokio::test]
    async fn a_page_never_waits_and_hears_when_the_check_is_done() {
        let home = TempHome::new();
        let state = impatient(&home.0);
        let mut events = state.events_tx.subscribe();

        // Very first start: nothing is known, and the answer comes at once all the same.
        assert!(state.provider_list().await.is_none());
        let told = tokio::time::timeout(Duration::from_secs(60), async {
            while !matches!(events.recv().await, Ok(ServerWsEvent::ProvidersUpdated)) {}
        });
        told.await.expect("the page is told when the check is done");
        let known = state.known_provider_list().expect("now it is known");
        assert_eq!(known.details.len(), ProviderId::ALL.len());

        // After a restart the list is there before any check.
        let restarted = impatient(&home.0);
        let list = restarted.provider_list().await.expect("read from disk");
        assert_eq!(list.details.len(), ProviderId::ALL.len());

        // A test without a home of its own leaves the person's file alone.
        let list = |known: &KnownProviders| known.shown(&home.0).is_some();
        let without_home = KnownProviders::default();
        assert!(!list(&without_home));
        std::fs::remove_file(file_in(&home.0)).unwrap();
        without_home.finish_check(without_home.begin_check(), known.details.clone(), &home.0);
        assert!(list(&without_home) && !file_in(&home.0).exists());
    }

    fn made_up(provider: ProviderId, usable: bool) -> ProviderProbeDetail {
        serde_json::from_value(serde_json::json!({
            "provider_id": provider, "company_name": "", "sdk_label": "", "installed": true,
            "authenticated": usable, "enabled": usable, "ready": usable,
            "binary_path": format!("/bin/{}", provider.as_str()), "version": null,
            "auth_detail": "", "install_hint": "", "login_hint": "", "models": [],
            "auth_state": if usable { "authenticated" } else { "not_authenticated" },
            "auth_source": "cli",
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_check_is_shared_for_a_moment_and_the_tools_follow_the_switches() {
        let home = TempHome::new();
        let mut state = impatient(&home.0);
        assert_eq!(state.known_tools(), None);
        let runtime = Arc::get_mut(&mut state.discovery).unwrap();
        runtime.check_good_for = Duration::from_secs(60);
        let known = &state.discovery.known;
        let (claude, codex) = (ProviderId::ClaudeCode, ProviderId::OpenAiCodex);
        let list = vec![made_up(claude, true), made_up(codex, false)];
        known.finish_check(known.begin_check(), list, &home.0);
        assert!(!known.is_newer_than(Duration::ZERO));
        assert_eq!(state.provider_list().await.unwrap().reports.len(), 2);
        state.provider_list_or_wait().await;
        assert!(known.running.lock().unwrap().is_none(), "a check started");

        let tool = |provider: ProviderId, usable: bool, enabled: bool| KnownTool {
            provider,
            installed: true,
            authenticated: usable,
            enabled,
            program: Some(format!("/bin/{}", provider.as_str()).into()),
        };
        let expected = [tool(claude, true, true), tool(codex, false, false)];
        assert_eq!(state.tools().await.unwrap(), expected);
        let switch =
            |provider: ProviderId, on| state.store.set_provider_enabled(provider.as_str(), on);
        switch(claude, false).unwrap();
        switch(codex, true).unwrap();
        let expected = [tool(claude, true, false), tool(codex, false, true)];
        assert_eq!(state.tools().await.unwrap(), expected);
        let list = state.provider_list().await.unwrap();
        let on: Vec<_> = list.reports.iter().map(|r| (r.enabled, r.ready)).collect();
        assert_eq!(on, [(false, false), (true, false)]);
        known.expire();
        assert!(!known.is_newer_than(Duration::MAX));
    }

    #[test]
    fn a_check_from_before_a_change_does_not_count_as_fresh() {
        let home = TempHome::new();
        let known = KnownProviders::default();
        let claude = |usable| vec![made_up(ProviderId::ClaudeCode, usable)];
        let early = known.begin_check();
        let (_running, check) = watch::channel(None);
        *known.running.lock().unwrap() = Some(check);
        known.expire();
        assert!(known.running.lock().unwrap().is_none(), "nobody joins it");
        known.finish_check(early, claude(false), &home.0);
        assert!(!known.is_newer_than(Duration::MAX));
        assert!(!known.shown(&home.0).unwrap()[0].2, "it is shown anyway");
        known.finish_check(known.begin_check(), claude(true), &home.0);
        assert!(known.is_newer_than(Duration::MAX));
    }

    #[tokio::test]
    async fn an_early_check_that_ends_late_does_not_replace_a_newer_one() {
        let home = TempHome::new();
        let state = impatient(&home.0);
        let list = state.provider_list_or_wait().await.details.clone();

        let known = KnownProviders::default();
        let (early, late) = (known.begin_check(), known.begin_check());
        known.finish_check(late, named(&list, "new"), &home.0);
        let kept = known.finish_check(early, named(&list, "old"), &home.0);
        assert_eq!(kept[0].report.version.as_deref(), Some("new"));
        let shown = known.list(&home.0).unwrap();
        assert_eq!(shown[0].report.version.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn the_saved_list_holds_no_key_and_a_broken_file_is_ignored() {
        let home = TempHome::new();
        let state = impatient(&home.0);
        let mut list = state.provider_list_or_wait().await.details.clone();
        list[0].report.has_api_key = true;
        list[0].report.api_key_prefix = Some("sk-secret-part".to_string());
        write_file(&home.0, &list).unwrap();
        let text = std::fs::read_to_string(file_in(&home.0)).unwrap();
        assert!(!text.contains("sk-secret-part"));

        std::fs::write(file_in(&home.0), "{ half a li").unwrap();
        assert!(impatient(&home.0).known_provider_list().is_none());
    }
}
