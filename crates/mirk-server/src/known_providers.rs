//! The last known provider list, so that the Providers list is there at once.
//!
//! A real check starts the command line tools of every vendor. On a busy computer one of them can
//! need twenty seconds, and nothing may wait for that: pages get the last known list, and the
//! check goes on in the background. The list also survives a restart.

use crate::discovery::ProviderRefresh;
use crate::{AppState, ServerWsEvent};
use mirk_bridge::ProviderProbeDetail;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::watch;
use tracing::debug;

/// How long a page waits for a fresh check before it gets the last known list.
pub(crate) const FRESH_WAIT: Duration = Duration::from_millis(600);
/// A longer list on disk is not one that Mirk wrote.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

type Check = watch::Receiver<Option<Arc<ProviderRefresh>>>;

#[derive(Default)]
struct Latest {
    /// Number of the check that produced the list; 0 = read from disk or nothing yet.
    check: u64,
    details: Option<Vec<ProviderProbeDetail>>,
    read_from_disk: bool,
}

#[derive(Default)]
pub(crate) struct KnownProviders {
    latest: Mutex<Latest>,
    checks: AtomicU64,
    running: Mutex<Option<Check>>,
    /// A page got an old or empty list and wants to hear when the check is done.
    somebody_waits: AtomicBool,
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
        if let Err(err) = write_file(home, &details) {
            debug!("the known provider list was not saved: {err}");
        }
        details
    }

    fn list(&self, home: &Path) -> Option<Vec<ProviderProbeDetail>> {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        if latest.details.is_none() && !latest.read_from_disk {
            latest.read_from_disk = true;
            latest.details = read_file(home);
        }
        latest.details.clone()
    }
}

impl AppState {
    /// The provider list for a page: fresh when the check is quick, else the last known one.
    /// `None` only on the very first start, while the first check still runs. Clients hear
    /// `ProvidersUpdated` when a check that they did not wait for is done.
    pub(crate) async fn provider_list(&self) -> Option<Arc<ProviderRefresh>> {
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
        let mut details = self.discovery.known.list(&self.discovery.home())?;
        self.apply_switches_and_keys(&mut details);
        Some(Arc::new(self.provider_refresh_from(details)))
    }

    /// The running check, or a new one: many pages asking at once start the tools only once.
    fn shared_provider_check(&self) -> Check {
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
    use mirk_bridge::{DiscoveryService, ProviderCredentials, ProviderId};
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
