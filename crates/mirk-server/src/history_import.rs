//! Brings the histories of the tools on this computer into the chats.
//!
//! A pass looks at all of them and reads what is new. Pages ask for one again and again, and what is
//! there can be gigabytes, so a pass leaves the long transcripts out: they are read afterwards, one
//! by one and with pauses, and open pages hear about each chat that got something from them. Only
//! a sync that the person asks for reads everything at once.
//!
//! What was read is remembered in a small file next to the database, for the next start.

use super::*;
use crate::session_sync::Followed;
use mirk_bridge::gentle_reading::{self, Stop};
use mirk_bridge::known_transcripts::{KnownTranscripts, SavedTranscript};
use mirk_bridge::session_importer::{
    discover_local_sessions, read_long_transcript, AppNotes, AppPart, FoundSession, SessionSink,
    Transcript,
};
use mirk_store::ChatPart;
use std::collections::VecDeque;
use std::sync::{MutexGuard, Once, PoisonError};

/// How long a starting daemon leaves the first history import to the studio page, which asks for
/// one soon after it is shown and then refreshes its list. On a busy computer that takes a while,
/// and the same work must not be done twice.
const BOOT_IMPORT_DELAY: Duration = Duration::from_secs(60);

/// Raise it when Mirk understands transcripts better or notes other things about them: files of
/// another format are ignored, so everything is read again.
const FORMAT: u32 = 2;

#[derive(Serialize, Deserialize)]
struct KnownFile {
    format: u32,
    /// See [`KnownTranscripts::trusts_ends`]. It stays off once a new format turned it off, because
    /// the transcripts that were left for later then are still not noted here.
    trusts_ends: bool,
    transcripts: Vec<SavedTranscript>,
    followed: Vec<Followed>,
}

/// What a file of every version has.
#[derive(Deserialize)]
struct KnownFormat {
    format: u32,
}

/// What one history import pass did.
#[derive(Debug, Default, Clone, Serialize)]
pub(crate) struct ImportTally {
    /// New threads.
    pub(crate) created: usize,
    /// Existing threads that received new or changed messages.
    pub(crate) updated: usize,
    /// Existing threads that were already up to date.
    pub(crate) unchanged: usize,
    /// Sessions skipped because the user deleted them earlier or Mirk owns them.
    pub(crate) skipped_deleted_or_linked: usize,
    /// Sessions of providers whose connection is switched off.
    pub(crate) skipped_disconnected: usize,
    pub(crate) messages_added: usize,
    /// Chats belong together in another way than before, or were put away or taken back.
    pub(crate) regrouped: bool,
    pub(crate) scan: ScanReport,
}

impl ImportTally {
    pub(crate) fn changed(&self) -> usize {
        self.created + self.updated
    }

    pub(crate) fn record(&mut self, outcome: Option<ImportOutcome>) {
        let Some(o) = outcome else { return };
        if o.skipped_reason.is_some() {
            self.skipped_deleted_or_linked += 1;
        } else if o.created {
            self.created += 1;
            self.messages_added += o.appended;
        } else if o.appended + o.updated > 0 {
            self.updated += 1;
            self.messages_added += o.appended;
        } else {
            self.unchanged += 1;
        }
    }
}

/// Stores what a scan finds, if its company is connected.
pub(crate) struct ImportSink<'a> {
    store: &'a MirkStore,
    only: Option<ProviderId>,
    prefs: HashMap<String, bool>,
    history: Option<&'a HistoryImport>,
    tally: ImportTally,
    remote: Vec<RemoteMark>,
    /// Chats that are new or got messages.
    changed: Vec<String>,
}

impl<'a> ImportSink<'a> {
    pub(crate) fn new(store: &'a MirkStore, only: Option<ProviderId>) -> Self {
        Self {
            store,
            only,
            prefs: store.provider_preferences().unwrap_or_default(),
            history: None,
            tally: ImportTally::default(),
            remote: Vec::new(),
            changed: Vec::new(),
        }
    }

    /// For what runs by itself: nothing is stored while the person deletes a history.
    fn of(history: &'a HistoryImport, store: &'a MirkStore, only: Option<ProviderId>) -> Self {
        Self {
            history: Some(history),
            ..Self::new(store, only)
        }
    }

    /// `is_all`: the scan looked at everything there is, so what it did not find is gone.
    pub(crate) fn finish(self, scan: ScanReport, is_all: bool) -> ImportTally {
        agent_sessions::mark_remote(self.store, &self.remote);
        let mut tally = ImportTally { scan, ..self.tally };
        let grouped = note_apps(self.store, &tally.scan.apps, is_all)
            .and_then(|is_new| Ok(self.store.refresh_chat_parts()? || is_new));
        match grouped {
            Ok(grouped) => tally.regrouped |= grouped,
            Err(err) => warn!("finding out which chats belong together failed: {err:#}"),
        }
        tally
    }
}

/// Returns whether something is new.
fn note_apps(store: &MirkStore, apps: &AppNotes, is_all: bool) -> Result<bool> {
    let sessions = apps.sessions.iter().map(|session| mirk_store::AppSession {
        id: session.id.clone(),
        archived: session.archived,
        part_of: session.part_of.as_ref().map(|part| match part {
            AppPart::Branch(main) => (main.clone(), ChatPart::Branch),
            AppPart::Earlier(main) => (main.clone(), ChatPart::Earlier),
        }),
    });
    store.note_app_sessions(&sessions.collect::<Vec<_>>(), is_all && !apps.is_partial)
}

impl SessionSink for ImportSink<'_> {
    fn needs(&mut self, found: &FoundSession) -> bool {
        let source = found.source.as_str();
        if self
            .only
            .is_some_and(|only| !only.history_sources().contains(&source))
        {
            return false;
        }
        if !history_source_allowed(source, &self.prefs) {
            self.tally.skipped_disconnected += 1;
            return false;
        }
        // Of a new one the store can only say that it does not want it. That is worth asking when
        // reading is a lot of work.
        if found.is_new() && !found.is_long() {
            return true;
        }
        let id = &found.external_session_id;
        let known = self.store.unchanged_import(source, id, found.stored_mark());
        let Ok(Some(same)) = known else {
            return true;
        };
        // Its chat may be newer than what is known of the file.
        let tool = agent_sessions::tool_of_source(found.source).filter(|_| found.remote);
        self.remote.extend(tool.map(|tool| RemoteMark {
            tool: tool.into(),
            id: id.clone(),
            names: found.remote_ids.clone(),
        }));
        self.tally.record(Some(same));
        false
    }

    fn has_some(&mut self, found: &FoundSession) -> bool {
        let chat = self
            .store
            .thread_of_agent_session(&found.external_session_id);
        chat.is_ok_and(|chat| chat.is_some())
    }

    fn title_of(&mut self, found: &FoundSession) -> Option<String> {
        let title = self.store.source_title(&found.external_session_id);
        title.ok().flatten()
    }

    fn has_end(&mut self, end: ImportedAgentSession) -> Option<u64> {
        let remote = remote_mark_of(&end);
        let same = self.store.unchanged_end(&import_input(end, false)).ok()??;
        let mark = same.mark?;
        self.remote.extend(remote);
        if same.updated > 0 {
            self.changed.extend(same.thread_id.clone());
        }
        self.tally.record(Some(same));
        Some(mark)
    }

    fn store(&mut self, session: ImportedAgentSession) -> Option<Option<u64>> {
        let _storing = self.history.map(HistoryImport::storing);
        // The reading can take minutes, and the person may have changed this meanwhile.
        if let Ok(prefs) = self.store.provider_preferences() {
            self.prefs = prefs;
        }
        if gentle_reading::is_stopped() {
            return None;
        }
        if !history_source_allowed(session.source.as_str(), &self.prefs) {
            self.tally.skipped_disconnected += 1;
            return None;
        }
        let outcome = persist_imported_session(self.store, session, false);
        if let Some(done) = &outcome {
            if done.created || done.appended + done.updated > 0 {
                self.changed.extend(done.thread_id.clone());
            }
        }
        let mark = outcome.as_ref().map(|done| done.mark);
        self.tally.record(outcome);
        // One database connection serves everybody: let a waiting request go first.
        std::thread::sleep(Duration::from_millis(1));
        mark
    }

    fn is_helper(&mut self, source: ExternalAgentSource, id: &str) {
        let _storing = self.history.map(HistoryImport::storing);
        match self.store.forget_import(source.as_str(), id) {
            Ok(is_gone) => self.tally.regrouped |= is_gone,
            Err(err) => warn!(session = %id, error = %err, "removing the chat of a helper failed"),
        }
    }
}

/// What one import pass covers.
#[derive(Clone, Copy, Default)]
pub(crate) struct ImportScope {
    pub(crate) only: Option<ProviderId>,
    /// The person asked for it: open every transcript again, also those that did not change, and
    /// answer when all is done.
    pub(crate) reread: bool,
}

/// The last pass, for callers that waited for it.
struct FinishedImport {
    at: Instant,
    scope: ImportScope,
    prefs: HashMap<String, bool>,
    tally: ImportTally,
}

/// Something that is too long to be read in a pass.
pub(crate) enum LongRead {
    History(Transcript),
    /// The chat goes on in a session with a long transcript.
    Chat(String),
}

impl LongRead {
    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::History(a), Self::History(b)) => a.path() == b.path(),
            (Self::Chat(a), Self::Chat(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Default)]
struct Later {
    waiting: VecDeque<LongRead>,
    is_reading: bool,
    /// Goes up when everything that runs by itself has to end.
    round: u64,
}

pub(crate) struct HistoryImport {
    /// Held during a pass: two scans of the same folders at once only slow each other down.
    last: tokio::sync::Mutex<Option<FinishedImport>>,
    pub(crate) known: KnownTranscripts,
    file: Option<PathBuf>,
    loaded: Once,
    /// Held while the file is written. What it says about the sessions of Mirk's own chats.
    saved: Mutex<Vec<Followed>>,
    later: Mutex<Later>,
    /// Held while a transcript that was read is stored, and while a history is deleted.
    storing: Mutex<()>,
    /// How many long transcripts are still to be read.
    left: watch::Sender<usize>,
}

impl HistoryImport {
    pub(crate) fn new(store: &MirkStore) -> Self {
        let file = store.path().map(|path| {
            let mut name = path.into_os_string();
            name.push(".history.json");
            PathBuf::from(name)
        });
        Self {
            last: tokio::sync::Mutex::new(None),
            known: KnownTranscripts::default(),
            file,
            loaded: Once::new(),
            saved: Mutex::default(),
            later: Mutex::default(),
            storing: Mutex::default(),
            left: watch::Sender::new(0),
        }
    }

    fn later(&self) -> MutexGuard<'_, Later> {
        self.later.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn still_reading(&self) -> usize {
        *self.left.borrow()
    }

    pub(crate) fn storing(&self) -> MutexGuard<'_, ()> {
        self.storing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends what is read right now by itself. The rest is still read afterwards.
    pub(crate) fn break_off(&self) {
        self.later().round += 1;
    }

    /// Ends the pass and the reading that run by themselves.
    fn make_way(&self) {
        let mut later = self.later();
        later.round += 1;
        later.waiting.clear();
    }
}

impl AppState {
    /// Imports the history of the tools on this computer, one pass at a time. A caller that had to
    /// wait gets the result of the pass that ended meanwhile when it covers the same: running it
    /// again would find nothing new and the caller would not learn about the chats that just
    /// arrived.
    pub(crate) async fn import_history(&self, scope: ImportScope) -> ImportTally {
        let arrived = Instant::now();
        if scope.reread {
            self.history.make_way();
        }
        let state = self.clone();
        // A task of its own: when the page reloads its request is dropped, but the lock has to be
        // held until the pass really ends.
        let pass = tokio::spawn(async move {
            loop {
                let mut last = state.history.last.lock().await;
                let prefs = state.store.provider_preferences().unwrap_or_default();
                if let Some(done) = last.as_ref().filter(|done| {
                    done.at >= arrived
                        && done.scope.only == scope.only
                        && (done.scope.reread || !scope.reread)
                        // A provider switched on meanwhile was skipped by that pass.
                        && done.prefs == prefs
                }) {
                    return done.tally.clone();
                }
                let reader = state.clone();
                let pass = tokio::task::spawn_blocking(move || reader.import_pass(scope));
                match pass.await {
                    Ok(Some(tally)) => {
                        *last = Some(FinishedImport {
                            at: Instant::now(),
                            scope,
                            prefs,
                            tally: tally.clone(),
                        });
                        return tally;
                    }
                    // It made way for a sync that the person asked for, which waits for the lock.
                    Ok(None) if !*state.shutdown_tx.borrow() => {}
                    _ => return ImportTally::default(),
                }
            }
        });
        pass.await.unwrap_or_default()
    }

    /// Imports the chats of a company that was just connected. Nobody has to wait for that.
    pub(crate) fn import_history_of(&self, provider: ProviderId) {
        let state = self.clone();
        let scope = ImportScope {
            only: Some(provider),
            reread: false,
        };
        tokio::spawn(async move { state.import_history(scope).await });
    }

    /// Says when the work has to end: Mirk quits, or `round` is over.
    pub(crate) fn stop_reading(&self, round: Option<u64>) -> Stop {
        let (history, quits) = (Arc::clone(&self.history), self.shutdown_tx.subscribe());
        Arc::new(move || {
            *quits.borrow() || round.is_some_and(|round| history.later().round != round)
        })
    }

    /// `None`: it had to end before it was through. Blocks.
    pub(crate) fn import_pass(&self, scope: ImportScope) -> Option<ImportTally> {
        let known = &self.history.known;
        self.load_known();
        if scope.reread {
            // A pass that waited before this one may have left something to read.
            self.history.make_way();
        }
        let round = (!scope.reread).then(|| self.history.later().round);
        gentle_reading::run(false, self.stop_reading(round), || {
            if scope.reread {
                known.forget(None);
            }
            known.begin_scan();
            let mut sink = ImportSink::of(&self.history, &self.store, scope.only);
            let (scan, long) = discover_local_sessions(Some(known), !scope.reread, &mut sink);
            let tally = sink.finish(scan, !gentle_reading::is_stopped());
            if tally.regrouped {
                self.tell_chats_changed();
            }
            if gentle_reading::is_stopped() {
                return None;
            }
            known.drop_missing();
            self.save_known();
            self.read_later(long.into_iter().map(LongRead::History));
            Some(tally)
        })
    }

    /// Reads these when the other long ones are through. Returns at once.
    pub(crate) fn read_later(&self, long: impl IntoIterator<Item = LongRead>) {
        let mut new: VecDeque<_> = long.into_iter().collect();
        if new.is_empty() {
            return;
        }
        let mut later = self.history.later();
        let old = std::mem::take(&mut later.waiting);
        let old = old
            .into_iter()
            .filter(|old| !new.iter().any(|new| new.is_same(old)));
        let old: Vec<_> = old.collect();
        new.extend(old);
        later.waiting = new;
        let left = later.waiting.len() + usize::from(later.is_reading);
        self.history.left.send_replace(left);
        if !later.is_reading {
            later.is_reading = true;
            tokio::spawn(self.clone().read_long_ones());
        }
    }

    async fn read_long_ones(self) {
        loop {
            let (next, round) = {
                let mut later = self.history.later();
                if *self.shutdown_tx.borrow() {
                    later.waiting.clear();
                }
                let next = later.waiting.pop_front();
                later.is_reading = next.is_some();
                let left = later.waiting.len() + usize::from(later.is_reading);
                self.history.left.send_replace(left);
                match next {
                    Some(next) => (next, later.round),
                    None => return,
                }
            };
            let stop = self.stop_reading(Some(round));
            let state = self.clone();
            let work = tokio::task::spawn_blocking(move || {
                gentle_reading::run(true, stop, || {
                    state.read_long_one(next);
                    // For what came after the reading.
                    gentle_reading::pause();
                });
            });
            let _ = self.noting_remote_names(work).await;
        }
    }

    fn read_long_one(&self, long: LongRead) {
        match long {
            LongRead::History(transcript) => {
                let mut sink = ImportSink::of(&self.history, &self.store, None);
                let (id, path) = (transcript.session_id(), transcript.path().to_path_buf());
                let file = session_sync::stamp(&path);
                let known = &self.history.known;
                self.session_sync.alone(&id, Reading::Later, true, || {
                    read_long_transcript(transcript, known, &mut sink);
                });
                let changed = std::mem::take(&mut sink.changed);
                if sink.finish(ScanReport::default(), false).regrouped {
                    self.tell_chats_changed();
                }
                for id in changed {
                    if let Ok(Some(thread)) = self.store.get_thread(&id) {
                        self.tell_chat_changed(&thread);
                    }
                }
                if let Ok(Some(thread_id)) = self.store.thread_of_agent_session(&id) {
                    self.look_until_quiet(&id, &thread_id, file);
                }
            }
            LongRead::Chat(id) => {
                if let Ok(Some(thread)) = self.store.get_thread(&id) {
                    self.sync_thread_here(&thread, Reading::Later);
                }
            }
        }
        self.save_known();
    }

    /// Without any chat a page would say that there are none, although the long ones still come.
    pub(crate) async fn wait_for_a_chat(&self) {
        let mut left = self.history.left.subscribe();
        let is_empty = || {
            let page = self.store.list_threads_page(1, None, None);
            page.is_ok_and(|page| page.total == 0)
        };
        while *left.borrow_and_update() > 0 && is_empty() {
            if left.changed().await.is_err() {
                return;
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // The file for the next start

    pub(crate) fn load_known(&self) {
        let history = &self.history;
        history.loaded.call_once(|| {
            let Some(file) = &history.file else { return };
            let Ok(text) = std::fs::read(file) else {
                // Chats that are there already came from a Mirk that kept no such file.
                let chats = self.store.list_threads_page(1, None, None);
                if !chats.is_ok_and(|chats| chats.total == 0) {
                    history.known.distrust_ends();
                }
                return;
            };
            let format = serde_json::from_slice::<KnownFormat>(&text);
            if format.is_ok_and(|known| known.format != FORMAT) {
                history.known.distrust_ends();
                return;
            }
            // A strange file only means that the transcripts are read again.
            let Ok(saved) = serde_json::from_slice::<KnownFile>(&text) else {
                return;
            };
            if !saved.trusts_ends {
                history.known.distrust_ends();
            }
            history
                .known
                .restore(saved.transcripts, |source, id, proof| {
                    let proof = serde_json::from_value(proof.clone());
                    let holds = proof.map(|proof| self.store.restore_import(source, id, &proof));
                    matches!(holds, Ok(Ok(true)))
                });
            self.session_sync.restore(&self.store, saved.followed);
        });
    }

    /// Writes the file if there is something new.
    pub(crate) fn save_known(&self) {
        let history = &self.history;
        let Some(file) = &history.file else { return };
        self.load_known();
        let mut saved = history.saved.lock().unwrap_or_else(PoisonError::into_inner);
        let followed = self.session_sync.followed(&self.store);
        if !history.known.take_changed() && *saved == followed {
            return;
        }
        let transcripts = history.known.save(|source, id, mark| {
            let proof = self.store.import_proof(source, id, mark).ok().flatten()?;
            serde_json::to_value(proof).ok()
        });
        let known = KnownFile {
            format: FORMAT,
            trusts_ends: history.known.trusts_ends(),
            transcripts,
            followed,
        };
        if let Err(err) = write_known(file, &known) {
            warn!("remembering which transcripts were read failed: {err:#}");
            // The next pass tries again.
            history.known.note_change();
            return;
        }
        *saved = known.followed;
    }

    // -----------------------------------------------------------------------------------------
    // The first import

    /// The first history import of a daemon that no page talks to. It runs beside the server, which
    /// answers from the start.
    pub(crate) fn import_history_without_a_page(&self) {
        // Only a real Mirk does: tests and embedders never read the user's history by themselves.
        if self.devsly.is_enabled() && self.discovery.creds_override.is_none() {
            let state = self.clone();
            tokio::spawn(async move {
                let import = state.import_history_after(BOOT_IMPORT_DELAY);
                state.noting_remote_names(import).await;
            });
        }
    }

    async fn import_history_after(&self, delay: Duration) {
        let mut stop = self.shutdown_tx.subscribe();
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => return,
            () = tokio::time::sleep(delay) => {}
        }
        // Waits for a pass that is running; a full one makes another pointless.
        let last = self.history.last.lock().await;
        let done = last.as_ref().is_some_and(|last| last.scope.only.is_none());
        drop(last);
        if !done {
            self.import_history(ImportScope::default()).await;
        }
    }
}

/// Written to a second file first: a power cut must not leave half of it behind.
fn write_known(file: &Path, known: &KnownFile) -> Result<()> {
    let mut draft = file.as_os_str().to_owned();
    draft.push(format!(".{}.tmp", std::process::id()));
    let draft = PathBuf::from(draft);
    auth::write_private_file(&draft, &serde_json::to_string(known)?)?;
    std::fs::rename(&draft, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&draft);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_look_forgets_what_an_app_said() {
        let store = MirkStore::open_in_memory().unwrap();
        let session = |id: &str, part_of| mirk_bridge::session_importer::AppSession {
            id: id.into(),
            archived: false,
            part_of,
        };
        let earlier = Some(AppPart::Earlier("new".into()));
        let both = vec![session("new", None), session("old", earlier)];
        let notes = |sessions: &[mirk_bridge::session_importer::AppSession], is_partial| AppNotes {
            sessions: sessions.to_vec(),
            is_partial,
        };
        let note = |notes: AppNotes, is_all| note_apps(&store, &notes, is_all).unwrap();
        assert!(note(notes(&both, false), true));
        assert!(!note(notes(&both, false), true), "nothing is new");
        // One tool alone was read, or a note was just being written.
        assert!(!note(notes(&both[..1], false), false));
        assert!(!note(notes(&[], true), true));
        assert!(note(notes(&both[..1], false), true));
        assert!(!note(notes(&both[..1], false), true));
    }

    /// Synthetic home with one Claude Code chat: never read the developer's real histories.
    struct FakeHome {
        home: PathBuf,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _env: std::sync::MutexGuard<'static, ()>,
    }

    impl FakeHome {
        fn new() -> Self {
            static ENV: Mutex<()> = Mutex::new(());
            let env = ENV.lock().unwrap_or_else(|e| e.into_inner());
            let home = std::env::temp_dir().join(format!("mirk-sync-{}", Uuid::new_v4().simple()));
            std::fs::create_dir_all(home.join(".claude/projects/-w-app")).unwrap();
            let saved = [
                "HOME",
                "USERPROFILE",
                "APPDATA",
                "LOCALAPPDATA",
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
            ]
            .map(|k| (k, std::env::var_os(k)))
            .to_vec();
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
            // Windows keeps Antigravity / Cursor / Ollama histories under these two.
            std::env::set_var("APPDATA", home.join("AppData/Roaming"));
            std::env::set_var("LOCALAPPDATA", home.join("AppData/Local"));
            std::env::remove_var("CLAUDE_CONFIG_DIR");
            std::env::set_var("CODEX_HOME", home.join(".codex"));
            let fake = Self {
                home,
                saved,
                _env: env,
            };
            std::fs::write(fake.chat(), Self::line("u1", "hello")).unwrap();
            fake
        }

        fn chat(&self) -> PathBuf {
            self.home
                .join(".claude/projects/-w-app/11111111-2222-4333-8444-555555555555.jsonl")
        }

        fn line(uuid: &str, text: &str) -> String {
            format!(
                "{{\"type\":\"user\",\"uuid\":\"{uuid}\",\"cwd\":\"/w/app\",\"message\":{{\"content\":\"{text}\"}}}}\n"
            )
        }

        /// A database whose imports never start the Codex CLI of this computer.
        fn store() -> MirkStore {
            let store = MirkStore::open_in_memory().unwrap();
            store
                .set_provider_enabled(ProviderId::OpenAiCodex.as_str(), false)
                .unwrap();
            store
        }
    }

    impl Drop for FakeHome {
        fn drop(&mut self) {
            for (k, v) in self.saved.drain(..) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    const LONG_ID: &str = "22222222-2222-4333-8444-555555555555";

    const QUIET: ImportScope = ImportScope {
        only: None,
        reread: false,
    };

    fn mirk(store: &MirkStore) -> AppState {
        AppState::new(DaemonMode::Local, store.clone())
    }

    fn import(state: &AppState) -> ImportTally {
        state.import_pass(QUIET).unwrap()
    }

    #[test]
    fn sync_respects_disconnected_providers() {
        let _home = FakeHome::new();
        let store = MirkStore::open_in_memory().unwrap();
        let state = mirk(&store);
        store.set_provider_enabled("claude_code", false).unwrap();
        let off = import(&state);
        let off_threads = store.list_threads().unwrap().len();
        store.set_provider_enabled("claude_code", true).unwrap();
        assert_eq!(state.history.known.reads(), 0, "nobody needs it");
        let on = import(&state);
        let on_threads = store.list_threads().unwrap().len();
        let again = import(&state);

        assert_eq!(off.created, 0);
        assert_eq!(off.skipped_disconnected, 1);
        assert_eq!(off_threads, 0);
        assert_eq!(on.created, 1);
        assert_eq!(on_threads, 1);
        assert_eq!((again.created, again.unchanged), (0, 1));
    }

    fn texts(store: &MirkStore) -> Vec<String> {
        let threads = store.list_threads().unwrap();
        assert_eq!(threads.len(), 1);
        let messages = store.list_messages(&threads[0].thread_id).unwrap();
        messages.into_iter().map(|m| m.content).collect()
    }

    #[test]
    fn a_rescan_reads_only_what_changed_and_reports_the_same() {
        let home = FakeHome::new();
        let store = MirkStore::open_in_memory().unwrap();
        let state = mirk(&store);
        let first = import(&state);
        assert_eq!(first.created, 1);

        // Other text, same size and time: shows whether the file is opened.
        let written = std::fs::metadata(home.chat()).unwrap().modified().unwrap();
        let put = |text: String| {
            std::fs::write(home.chat(), text).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(home.chat());
            file.unwrap().set_modified(written).unwrap();
        };
        put(FakeHome::line("u1", "HELLO"));
        let second = import(&state);
        assert_eq!((second.unchanged, second.changed()), (1, 0));
        assert_eq!(second.scan, first.scan);
        assert_eq!(texts(&store), ["hello"]);

        // Another database was never given this chat, so it is read for it.
        let other = MirkStore::open_in_memory().unwrap();
        assert_eq!(import(&mirk(&other)).created, 1);
        assert_eq!(texts(&other), ["HELLO"]);

        put(FakeHome::line("u1", "hello") + &FakeHome::line("u2", "more"));
        let grown = import(&state);
        assert_eq!((grown.updated, grown.messages_added), (1, 1));
        assert_eq!(texts(&store), ["hello", "more"]);
    }

    #[test]
    fn deleted_chats_and_histories_behave_the_same_when_nothing_is_read() {
        let _home = FakeHome::new();
        let store = MirkStore::open_in_memory().unwrap();
        let state = mirk(&store);
        let import = || import(&state);
        import();
        assert_eq!(import().unchanged, 1);
        // Switched off and on again: nothing was lost, nothing comes twice.
        store.set_provider_enabled("claude_code", false).unwrap();
        assert_eq!(import().skipped_disconnected, 1);
        store.set_provider_enabled("claude_code", true).unwrap();
        assert_eq!(import().unchanged, 1);
        // The whole history of the provider removed: the next import brings it back.
        store.delete_threads_by_sources(&["claude_code"]).unwrap();
        assert_eq!(import().created, 1);
        assert_eq!(texts(&store), ["hello"]);
        // One chat deleted by the user: it stays away.
        let tid = store.list_threads().unwrap()[0].thread_id.clone();
        store.delete_thread(&tid).unwrap();
        for _ in 0..2 {
            let tally = import();
            assert_eq!((tally.skipped_deleted_or_linked, tally.changed()), (1, 0));
        }
        assert!(store.list_threads().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_caller_that_waited_shares_the_result_of_the_running_import() {
        let _home = FakeHome::new();
        let state = mirk(&FakeHome::store());
        let running = state.history.last.lock().await;
        let ask = |scope| {
            let state = state.clone();
            tokio::spawn(async move { state.import_history(scope).await })
        };
        let (a, b) = (ask(QUIET), ask(QUIET));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!a.is_finished() && !b.is_finished(), "one at a time");
        drop(running);
        // Both learn about the new chat; a second pass would have reported it as unchanged.
        assert_eq!(a.await.unwrap().created, 1);
        assert_eq!(b.await.unwrap().created, 1);
        // Asked after the pass ended: looks again.
        let later = state.import_history(QUIET).await;
        assert_eq!((later.created, later.unchanged), (0, 1));
        assert_eq!(state.history.known.reads(), 1);

        // A sync that wants more than the running one covers does its own pass.
        let running = state.history.last.lock().await;
        let quiet = ask(QUIET);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let full = ask(ImportScope {
            reread: true,
            ..QUIET
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(running);
        assert_eq!(quiet.await.unwrap().unchanged, 1);
        assert_eq!(full.await.unwrap().unchanged, 1);
        assert_eq!(state.history.known.reads(), 2);
        let last = state.history.last.lock().await;
        assert!(last.as_ref().unwrap().scope.reread);
    }

    #[tokio::test]
    async fn starting_does_not_import_but_a_daemon_without_a_page_does_so_later() {
        let _home = FakeHome::new();
        let store = FakeHome::store();
        let state = mirk(&store);
        assert!(store.list_threads().unwrap().is_empty());

        state.import_history_after(Duration::ZERO).await;
        assert_eq!(texts(&store), ["hello"]);
        // Someone already had everything imported: no second pass.
        let ended = |last: &Option<FinishedImport>| last.as_ref().unwrap().at;
        let at = ended(&*state.history.last.lock().await);
        state.import_history_after(Duration::ZERO).await;
        assert_eq!(ended(&*state.history.last.lock().await), at);

        // Stopped before its time came.
        let unused = FakeHome::store();
        let stopping = mirk(&unused);
        stopping.request_shutdown();
        stopping
            .import_history_after(Duration::from_secs(600))
            .await;
        assert!(unused.list_threads().unwrap().is_empty());
    }

    impl FakeHome {
        fn db(&self) -> PathBuf {
            self.home.join("data/mirk.db")
        }

        /// Mirk as it starts with the database in this file.
        fn started(&self, db: &Path) -> AppState {
            let store = MirkStore::open(db).unwrap();
            let codex = ProviderId::OpenAiCodex.as_str();
            store.set_provider_enabled(codex, false).unwrap();
            mirk(&store)
        }

        fn known_file(&self) -> PathBuf {
            self.home.join("data/mirk.db.history.json")
        }

        /// A chat [`LONG_ID`] of so many megabytes. Nearly all of it is what tools printed.
        fn write_long(&self, megabytes: usize) -> PathBuf {
            use std::io::Write;
            let path = self.chat().with_file_name(format!("{LONG_ID}.jsonl"));
            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(Self::line("l1", "long").as_bytes()).unwrap();
            let printed = "x".repeat(1 << 20);
            for _ in 0..megabytes {
                writeln!(
                    file,
                    r#"{{"type":"user","toolUseResult":{{"stdout":"{printed}"}}}}"#
                )
                .unwrap();
            }
            path
        }
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    fn titles(state: &AppState) -> Vec<String> {
        let threads = state.store.list_threads().unwrap().into_iter();
        let mut titles: Vec<_> = threads.map(|t| t.title).collect();
        titles.sort();
        titles
    }

    async fn all_is_read(state: &AppState) {
        let mut left = state.history.left.subscribe();
        let read = left.wait_for(|left| *left == 0);
        let read = tokio::time::timeout(Duration::from_secs(60), read).await;
        read.expect("still reading").unwrap();
    }

    #[test]
    fn a_second_start_reads_no_transcript() {
        let home = FakeHome::new();
        std::fs::write(
            home.chat().with_file_name("empty.jsonl"),
            "{\"type\":\"summary\"}\n",
        )
        .unwrap();
        let state = home.started(&home.db());
        let first = import(&state);
        assert_eq!((first.created, state.history.known.reads()), (1, 2));
        drop(state);
        let text = std::fs::read_to_string(home.known_file()).unwrap();
        assert!(!text.contains("\"content\"") && !text.contains("\"role\""));
        assert!(
            !text.contains("hello"),
            "a title is not kept outside of the database"
        );

        let state = home.started(&home.db());
        let again = import(&state);
        assert_eq!((again.changed(), again.unchanged), (0, 1));
        assert_eq!(again.scan, first.scan);
        assert_eq!(state.history.known.reads(), 0);
        // Nothing changed, so nothing is written.
        std::fs::remove_file(home.known_file()).unwrap();
        import(&state);
        assert!(!home.known_file().exists());

        // The session was deleted by the person: that is known without reading too.
        append(&home.chat(), &FakeHome::line("u2", "more"));
        assert_eq!(import(&state).updated, 1);
        let chat = state.store.list_threads().unwrap()[0].thread_id.clone();
        state.store.delete_thread(&chat).unwrap();
        drop(state);
        let state = home.started(&home.db());
        assert_eq!(import(&state).skipped_deleted_or_linked, 1);
        assert_eq!(state.history.known.reads(), 0);
        // A sync that the person asks for reads all the same.
        let full = ImportScope {
            reread: true,
            ..QUIET
        };
        state.import_pass(full).unwrap();
        assert_eq!(state.history.known.reads(), 2);
    }

    #[test]
    fn the_chat_of_a_helper_from_an_earlier_mirk_goes() {
        let store = MirkStore::open_in_memory().unwrap();
        let mut sink = ImportSink::new(&store, None);
        let text = r#"{"role":"user","content":"Do it"}"#;
        let codex = ExternalAgentSource::CodexCli;
        for name in ["helper.jsonl", "chat.jsonl"] {
            let read = mirk_bridge::session_importer::parse_raw_transcript_payload(
                name,
                text,
                None,
                Some(codex),
            );
            let mut session = read.unwrap();
            session.external_session_id = name.into();
            sink.store(session);
        }
        assert_eq!(store.list_threads().unwrap().len(), 2);
        sink.is_helper(codex, "helper.jsonl");
        let left = store.list_threads().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].external_session_id.as_deref(), Some("chat.jsonl"));
    }

    #[test]
    fn a_strange_file_only_means_reading_again() {
        let home = FakeHome::new();
        import(&home.started(&home.db()));
        let good = std::fs::read_to_string(home.known_file()).unwrap();
        let older = good.replace(&format!("\"format\":{FORMAT}"), "\"format\":0");
        assert_ne!(older, good);
        let half = &good[..good.len() / 2];
        for text in ["", "[]", "\u{0}\u{0}", half, &older] {
            std::fs::write(home.known_file(), text).unwrap();
            let state = home.started(&home.db());
            assert_eq!(import(&state).unchanged, 1, "{text}");
            assert_eq!(state.history.known.reads(), 1, "{text}");
            assert_eq!(texts(&state.store), ["hello"]);
        }
        // Written anew.
        let state = home.started(&home.db());
        import(&state);
        assert_eq!(state.history.known.reads(), 0);
        let files = std::fs::read_dir(home.home.join("data")).unwrap();
        let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
        assert!(names.into_iter().all(|name| !name.ends_with(".tmp")));
    }

    #[test]
    fn another_database_misses_no_chat() {
        let home = FakeHome::new();
        let state = home.started(&home.db());
        import(&state);
        drop(state);
        let backup = home.home.join("data/backup.db");
        std::fs::copy(home.db(), &backup).unwrap();
        append(&home.chat(), &FakeHome::line("u2", "more"));
        let state = home.started(&home.db());
        assert_eq!(import(&state).updated, 1);
        drop(state);

        // An older copy is put back, which has the chat, but not all of it.
        std::fs::copy(&backup, home.db()).unwrap();
        let state = home.started(&home.db());
        assert_eq!(import(&state).updated, 1);
        assert_eq!(texts(&state.store), ["hello", "more"]);
        drop(state);

        // An empty one takes its place.
        std::fs::remove_file(home.db()).unwrap();
        let state = home.started(&home.db());
        assert_eq!(import(&state).created, 1);
        assert_eq!(texts(&state.store), ["hello", "more"]);
    }

    #[tokio::test]
    async fn long_transcripts_come_after_the_others() {
        let home = FakeHome::new();
        let long = home.write_long(20);
        let state = home.started(&home.db());
        let mut events = state.events_tx.subscribe();
        let tally = state.import_history(QUIET).await;
        assert_eq!(tally.created, 1);
        assert_eq!(titles(&state), ["hello"]);
        assert_eq!(state.history.still_reading(), 1);
        all_is_read(&state).await;
        assert!(state.session_sync.is_looked_at_again(LONG_ID), "it is new");
        assert_eq!(titles(&state), ["hello", "long"]);
        let told = events.try_recv().unwrap();
        assert!(
            matches!(told, ServerWsEvent::ChatChanged { .. }),
            "{told:?}"
        );
        assert_eq!(state.history.known.reads(), 2);

        // Somebody goes on in it: the next pass does not read it again.
        append(&long, &FakeHome::line("l2", "more"));
        let tally = state.import_history(QUIET).await;
        assert_eq!((tally.unchanged, state.history.still_reading()), (2, 0));
        assert_eq!(state.history.known.reads(), 2);
        // Opening the chat does.
        let find = |title: &str| {
            let threads = state.store.list_threads().unwrap();
            let thread = threads.into_iter().find(|t| t.title == title);
            thread.unwrap().thread_id
        };
        let chat = state.store.get_thread(&find("long")).unwrap().unwrap();
        let messages = || state.store.list_messages(&chat.thread_id).unwrap().len();
        assert_eq!(messages(), 1);
        let state_of_home =
            state
                .clone()
                .with_discovery(Default::default(), None, Some(home.home.clone()));
        state_of_home.sync_before_turn(&chat).await;
        assert_eq!(messages(), 2);
        // The import knows about that, also after a restart.
        state.import_history(QUIET).await;
        assert_eq!(state.history.still_reading(), 0);
        drop((state_of_home, state));
        let state = home.started(&home.db());
        assert_eq!(state.import_history(QUIET).await.unchanged, 2);
        assert_eq!(
            (state.history.still_reading(), state.history.known.reads()),
            (0, 0)
        );

        // The work in it is over.
        append(&long, &FakeHome::line("l3", "the end"));
        let file = std::fs::OpenOptions::new().write(true).open(&long).unwrap();
        let earlier = std::time::SystemTime::now() - Duration::from_secs(3600);
        file.set_modified(earlier).unwrap();
        drop(file);
        state.import_history(QUIET).await;
        all_is_read(&state).await;
        assert_eq!(state.store.list_messages(&chat.thread_id).unwrap().len(), 3);
        drop(state);
    }

    #[tokio::test]
    async fn after_an_update_only_the_ends_of_long_transcripts_are_read() {
        let home = FakeHome::new();
        let long = home.write_long(20);
        append(&long, &FakeHome::line("l2", "the end"));
        let state = home.started(&home.db());
        state.import_history(QUIET).await;
        all_is_read(&state).await;
        assert_eq!(titles(&state), ["hello", "long"]);
        drop(state);
        let first_start = || {
            std::fs::remove_file(home.known_file()).unwrap();
            home.started(&home.db())
        };
        let counts =
            |state: &AppState| (state.history.still_reading(), state.history.known.reads());

        // The chats came from a Mirk that kept no such file: who knows what it understood.
        let state = first_start();
        let tally = state.import_history(QUIET).await;
        assert_eq!((tally.unchanged, tally.changed()), (1, 0));
        assert_eq!(state.history.still_reading(), 1);
        all_is_read(&state).await;
        drop(state);

        // This one understood it all, and only does not know the files: the short one is opened.
        let forgotten = |noted: String| {
            let mut noted: serde_json::Value = serde_json::from_str(&noted).unwrap();
            noted["transcripts"] = serde_json::json!([]);
            noted["trusts_ends"] = true.into();
            std::fs::write(home.known_file(), noted.to_string()).unwrap();
        };
        forgotten(std::fs::read_to_string(home.known_file()).unwrap());
        let state = home.started(&home.db());
        let tally = state.import_history(QUIET).await;
        assert_eq!((tally.unchanged, tally.changed()), (2, 0));
        assert_eq!(counts(&state), (0, 1));
        drop(state);
        let state = home.started(&home.db());
        assert_eq!(state.import_history(QUIET).await.unchanged, 2);
        assert_eq!(counts(&state), (0, 0), "that is noted too");
        drop(state);

        // An older version understood less: then the end shows nothing, also at later starts.
        let noted = std::fs::read_to_string(home.known_file()).unwrap();
        let older = noted.replace(&format!("\"format\":{FORMAT}"), "\"format\":0");
        std::fs::write(home.known_file(), older).unwrap();
        let state = home.started(&home.db());
        state.import_history(QUIET).await;
        assert_eq!(state.history.still_reading(), 1);
        drop(state);
        let noted = std::fs::read_to_string(home.known_file()).unwrap();
        assert!(noted.contains("\"trusts_ends\":false"));

        // The transcript has something that the chat does not have.
        append(&long, &FakeHome::line("l3", "more"));
        let state = first_start();
        state.import_history(QUIET).await;
        assert_eq!(state.history.still_reading(), 1);
        all_is_read(&state).await;
        let threads = state.store.list_threads().unwrap();
        let chat = threads.iter().find(|t| t.title == "long").unwrap();
        let messages = state.store.list_messages(&chat.thread_id).unwrap();
        assert_eq!(messages.last().unwrap().content, "more");
    }

    #[tokio::test]
    async fn a_long_gemini_chat_does_not_get_its_prompts_twice() {
        let home = FakeHome::new();
        std::fs::remove_file(home.chat()).unwrap();
        let project = home.home.join(".gemini/tmp/app");
        std::fs::create_dir_all(project.join("chats")).unwrap();
        let id = "33333333-2222-4333-8444-555555555555";
        let printed = "x".repeat(5 << 20);
        let transcript = [
            serde_json::json!({"sessionId": id, "projectHash": "h", "kind": "main"}),
            serde_json::json!({"id": "g1", "type": "user", "content": "Fix it"}),
            serde_json::json!({"id": "g2", "type": "info", "content": printed}),
        ]
        .map(|row| format!("{row}\n"));
        let file = project.join("chats/session-2026-12-20T10-00-abcdef12.jsonl");
        std::fs::write(file, transcript.concat()).unwrap();
        let other = "44444444-2222-4333-8444-555555555555";
        let log = [(id, "Fix it"), (other, "Only in the log")].map(|(id, text)| {
            serde_json::json!({"sessionId": id, "messageId": 0, "type": "user", "message": text})
        });
        std::fs::write(
            project.join("logs.json"),
            serde_json::json!(log).to_string(),
        )
        .unwrap();

        let state = mirk(&FakeHome::store());
        state.import_history(QUIET).await;
        assert_eq!(state.history.still_reading(), 1);
        assert!(titles(&state).is_empty());
        all_is_read(&state).await;
        for _ in 0..2 {
            state.import_history(QUIET).await;
            assert_eq!(titles(&state), ["Fix it", "Only in the log"]);
        }
        for thread in state.store.list_threads().unwrap() {
            assert_eq!(
                state.store.list_messages(&thread.thread_id).unwrap().len(),
                1
            );
        }
    }

    /// Reads a long transcript, slowly.
    async fn begin_a_slow_read(state: &AppState) {
        state.import_history(QUIET).await;
        while state.history.known.reads() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(state.history.still_reading(), 1);
    }

    #[tokio::test]
    async fn a_slow_read_stores_nothing_that_the_person_has_removed() {
        let home = FakeHome::new();
        home.write_long(64);
        let state = home.started(&home.db());
        begin_a_slow_read(&state).await;
        state
            .store
            .set_provider_enabled("claude_code", false)
            .unwrap();
        all_is_read(&state).await;
        assert_eq!(titles(&state), ["hello"]);
        drop(state);

        // The provider is on, but its history is deleted.
        std::fs::remove_file(home.known_file()).unwrap();
        let state = home.started(&home.db());
        state
            .store
            .set_provider_enabled("claude_code", true)
            .unwrap();
        begin_a_slow_read(&state).await;
        let provider = ProviderId::from_slug("claude_code").unwrap();
        let deleted = delete_provider_history_handler(
            AxumPath(provider.as_str().to_string()),
            State(state.clone()),
        );
        assert_eq!(deleted.await.into_response().status(), StatusCode::OK);
        all_is_read(&state).await;
        assert!(titles(&state).is_empty());
        assert!(home.known_file().exists());
        // The next pass takes it up again.
        state.import_history(QUIET).await;
        assert_eq!(state.history.still_reading(), 1);
        state.request_shutdown();
        all_is_read(&state).await;
    }

    #[tokio::test]
    async fn a_full_pass_ends_what_an_earlier_one_left_to_read() {
        let home = FakeHome::new();
        home.write_long(64);
        let state = home.started(&home.db());
        begin_a_slow_read(&state).await;
        let round = state.history.later().round;
        // It was waiting meanwhile, so it is not `import_history` that makes way.
        let full = ImportScope {
            reread: true,
            ..QUIET
        };
        let reader = state.clone();
        let pass = tokio::task::spawn_blocking(move || reader.import_pass(full));
        assert_eq!(pass.await.unwrap().unwrap().created, 1);
        assert!(state.history.later().round > round);
        assert_eq!(titles(&state), ["hello", "long"]);
        all_is_read(&state).await;
    }

    #[tokio::test]
    async fn a_page_without_chats_waits_for_the_first_long_one() {
        let home = FakeHome::new();
        std::fs::remove_file(home.chat()).unwrap();
        home.write_long(6);
        let state = mirk(&FakeHome::store());
        assert_eq!(state.import_history(QUIET).await.created, 0);
        state.wait_for_a_chat().await;
        assert_eq!(titles(&state), ["long"]);
        all_is_read(&state).await;
    }

    #[tokio::test]
    async fn quitting_ends_a_slow_read() {
        let home = FakeHome::new();
        let long = home.write_long(64);
        let state = home.started(&home.db());
        state.import_history(QUIET).await;
        assert_eq!(state.history.still_reading(), 1);
        while state.history.known.reads() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let begin = Instant::now();
        state.request_shutdown();
        all_is_read(&state).await;
        assert!(begin.elapsed() < Duration::from_secs(2));
        assert_eq!(titles(&state), ["hello"]);
        drop(state);

        // What was read is not read by the next start. The long one is out of the way for this,
        // because its reading begins as soon as an import is through.
        let state = home.started(&home.db());
        let away = long.with_extension("away");
        std::fs::rename(&long, &away).unwrap();
        assert_eq!(state.import_history(QUIET).await.unchanged, 1);
        assert_eq!(
            (state.history.known.reads(), state.history.still_reading()),
            (0, 0)
        );
        // What was not read to its end is.
        std::fs::rename(&away, &long).unwrap();
        state.import_history(QUIET).await;
        assert_eq!(state.history.still_reading(), 1);

        // A sync that the person asks for takes its place, and answers when all is there.
        let full = ImportScope {
            reread: true,
            ..QUIET
        };
        let tally = state.import_history(full).await;
        assert_eq!((tally.created, tally.unchanged), (1, 1));
        assert_eq!(titles(&state), ["hello", "long"]);
        all_is_read(&state).await;
    }
}
