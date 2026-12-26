//! What Mirk learned from the transcripts it has read, so that it does not read them again.
//!
//! Heavy users have gigabytes of them and a scan runs every minute or two. The owner of a
//! [`KnownTranscripts`] can save it in a file; losing that only means that everything is read again.

use crate::session_importer::{ExternalAgentSource, ImportedAgentSession};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

/// Transcripts from this size on are read after all others, and slowly.
pub const LONG_TRANSCRIPT: u64 = 4 << 20;

/// From this size on, a transcript in which somebody works is not read at every scan.
const COSTLY_TRANSCRIPT: u64 = 16 << 20;
/// Nobody has written for so long: the work in it is probably over.
const QUIET: Duration = Duration::from_secs(5 * 60);
/// While the work goes on, reading takes one part in so many of the time.
const SHARE: u32 = 100;

/// How long a transcript that changed can wait for a later scan. `last`: when it was read, and how
/// long that took.
pub fn wait_left(len: u64, modified: SystemTime, last: (SystemTime, Duration)) -> Duration {
    if len < COSTLY_TRANSCRIPT {
        return Duration::ZERO;
    }
    // A time in the future counts as now: a transcript that is written has the newest one, and a
    // clock that was set back must not stop the reading for long.
    let since = |time: SystemTime| SystemTime::now().duration_since(time);
    let (read_at, cost) = last;
    let until_quiet = QUIET.saturating_sub(since(modified).unwrap_or_default());
    let until_due = since(read_at).map(|passed| (cost * SHARE).saturating_sub(passed));
    until_quiet.min(until_due.unwrap_or_default())
}

fn can_wait(len: u64, modified: SystemTime, last: (SystemTime, Duration)) -> bool {
    !wait_left(len, modified, last).is_zero()
}

/// Which reader a transcript file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TranscriptParser {
    Jsonl(ExternalAgentSource),
    /// Claude Desktop Cowork log. It only holds the messages: the manifest names the session.
    CoworkAudit,
}

/// Tells whether a transcript changed since it was read, without opening it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    pub(crate) mtime: SystemTime,
    pub(crate) len: u64,
    pub(crate) parser: TranscriptParser,
    /// What shapes the result from outside the file (sub-agent count, project folder, manifest).
    pub(crate) context: String,
}

/// Why a transcript is not a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum NoSession {
    /// It holds no conversation, or cannot be read.
    Empty,
    Subagent,
}

/// Titles are often the first words of a chat, and this is saved in a file that nobody clears when a
/// chat is deleted. So only this is kept of them.
fn digest_of(title: &str) -> String {
    hex::encode(sha2::Sha256::digest(title.as_bytes()))
}

/// How a session was last stored. Titles and directories can also come from other files (the Codex
/// database), so they are compared on their own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredAs {
    /// Identifies what is in the store.
    pub(crate) mark: Option<u64>,
    source: ExternalAgentSource,
    id: String,
    /// See [`digest_of`].
    title: String,
    folder: String,
    working_dir: Option<String>,
}

impl StoredAs {
    pub fn new(session: &ImportedAgentSession, mark: Option<u64>) -> Self {
        Self {
            mark,
            source: session.source,
            id: session.external_session_id.clone(),
            title: digest_of(&session.title),
            folder: session.folder.clone(),
            working_dir: session.working_dir.clone(),
        }
    }

    /// Whether the session would be stored like that again. `title`: [`KnownTranscript::title`].
    pub(crate) fn is_as(&self, session: &ImportedAgentSession, title: Option<&String>) -> bool {
        let mut now = Self::new(session, self.mark);
        if let Some(title) = title.filter(|_| session.title.is_empty()) {
            now.title.clone_from(title);
        }
        *self == now
    }
}

/// All but what was said and done in the session.
pub fn without_messages(session: &ImportedAgentSession) -> ImportedAgentSession {
    ImportedAgentSession {
        source: session.source,
        external_session_id: session.external_session_id.clone(),
        folder: session.folder.clone(),
        working_dir: session.working_dir.clone(),
        title: session.title.clone(),
        resume_cmd: session.resume_cmd.clone(),
        subagent_count: session.subagent_count,
        touched_files: Vec::new(),
        turns: Vec::new(),
        transcript_path: session.transcript_path.clone(),
        bad_lines: session.bad_lines,
        remote: session.remote,
        remote_ids: session.remote_ids.clone(),
    }
}

/// What is remembered of a transcript that was read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct KnownTranscript {
    stamp: FileStamp,
    /// The session without its turns and touched files. After a restart its title is empty.
    pub(crate) session: Result<ImportedAgentSession, NoSession>,
    /// The [`digest_of`] the title that the session had before the restart.
    pub(crate) title: Option<String>,
    pub(crate) stored: Option<StoredAs>,
    read_at: SystemTime,
    /// How long the reading took.
    cost: Duration,
    /// The scan that runs now found the file.
    #[serde(skip)]
    is_there: bool,
}

/// One transcript in the file that keeps this for the next start.
#[derive(Debug, Serialize, Deserialize)]
pub struct SavedTranscript {
    path: PathBuf,
    #[serde(flatten)]
    known: KnownTranscript,
    /// What the store said about the session. See [`KnownTranscripts::restore`].
    proof: Option<Value>,
}

/// What is known of a file that a scan found.
pub(crate) enum Recalled {
    /// It is as it was, or changes all the time and can wait.
    Known(KnownTranscript),
    /// It has to be read. This is what it held before.
    Outdated(KnownTranscript),
    Unknown,
}

#[derive(Default)]
pub struct KnownTranscripts {
    known: Mutex<HashMap<PathBuf, KnownTranscript>>,
    /// The transcripts that were stored outside of a scan: their time of change, and when that was.
    /// A scan that reads one of them meanwhile may not know it yet, or have forgotten it.
    elsewhere: Mutex<HashMap<PathBuf, (SystemTime, SystemTime)>>,
    reads_ends_whole: AtomicBool,
    changed: AtomicBool,
    reads: AtomicUsize,
}

impl KnownTranscripts {
    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, KnownTranscript>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// There is something to save.
    pub fn note_change(&self) {
        self.changed.store(true, Ordering::Relaxed);
    }

    /// Whether there is something new to save. Says so once.
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::Relaxed)
    }

    /// How many transcripts were opened for a scan so far.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }

    pub(crate) fn count_read(&self) {
        self.reads.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether a long transcript that is not known counts as read when the store has its last
    /// messages. That is so unless [`Self::distrust_ends`] was called.
    pub fn trusts_ends(&self) -> bool {
        !self.reads_ends_whole.load(Ordering::Relaxed)
    }

    /// The store may have been filled by a Mirk that understood transcripts less well.
    pub fn distrust_ends(&self) {
        self.reads_ends_whole.store(true, Ordering::Relaxed);
    }

    /// Makes the next scan read every transcript again; with `sources`, only those of these agents.
    pub fn forget(&self, sources: Option<&[&str]>) {
        self.lock().retain(|_, known| {
            let source = match (&known.stored, &known.session) {
                (Some(stored), _) => stored.source,
                (None, Ok(session)) => session.source,
                (None, Err(_)) => return sources.is_some(),
            };
            sources.is_some_and(|sources| !sources.contains(&source.as_str()))
        });
        self.note_change();
    }

    /// Call before a scan of all folders, and [`Self::drop_missing`] after it.
    pub fn begin_scan(&self) {
        for known in self.lock().values_mut() {
            known.is_there = false;
        }
    }

    /// Forgets the files that are gone.
    pub fn drop_missing(&self) {
        let mut all = self.lock();
        let before = all.len();
        all.retain(|_, known| known.is_there);
        if all.len() != before {
            self.note_change();
        }
    }

    pub(crate) fn recall(&self, path: &Path, stamp: Option<&FileStamp>) -> Recalled {
        let mut all = self.lock();
        let (Some(known), Some(stamp)) = (all.get_mut(path), stamp) else {
            return Recalled::Unknown;
        };
        known.is_there = true;
        let last = (known.read_at, known.cost);
        if known.stamp == *stamp
            || (known.stamp.parser == stamp.parser && can_wait(stamp.len, stamp.mtime, last))
        {
            Recalled::Known(known.clone())
        } else {
            Recalled::Outdated(known.clone())
        }
    }

    pub(crate) fn remember(
        &self,
        path: &Path,
        stamp: &FileStamp,
        session: Result<&ImportedAgentSession, NoSession>,
        cost: Duration,
    ) {
        let known = KnownTranscript {
            stamp: stamp.clone(),
            session: session.map(without_messages),
            title: None,
            stored: None,
            read_at: SystemTime::now(),
            cost,
            is_there: true,
        };
        self.lock().insert(path.to_path_buf(), known);
        self.note_change();
    }

    /// Call only after the session is in the store.
    pub(crate) fn note_stored(&self, path: &Path, stamp: &FileStamp, stored: StoredAs) {
        if let Some(known) = self.lock().get_mut(path) {
            // Another scan may have read a newer version meanwhile.
            if known.stamp == *stamp {
                known.stored = Some(stored);
                self.note_change();
            }
        }
    }

    /// Whether somebody stored a newer version while this one was read, which can take minutes.
    /// `begin`: of the reading. What was stored before can be newer too, if an old file is put back.
    pub(crate) fn has_newer(&self, path: &Path, stamp: &FileStamp, begin: SystemTime) -> bool {
        let is_newer = |(modified, at)| at >= begin && modified > stamp.mtime;
        let elsewhere = self.elsewhere().get(path).copied();
        let all = self.lock();
        let known = all.get(path).filter(|k| k.stored.is_some());
        elsewhere.is_some_and(is_newer)
            || known.is_some_and(|k| is_newer((k.stamp.mtime, k.read_at)))
    }

    fn elsewhere(&self) -> MutexGuard<'_, HashMap<PathBuf, (SystemTime, SystemTime)>> {
        self.elsewhere
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the transcript was stored as it is now. `file`: its time of change and size.
    pub fn is_stored(&self, path: &Path, file: (SystemTime, u64)) -> bool {
        let all = self.lock();
        let known = all
            .get(path)
            .filter(|k| (k.stamp.mtime, k.stamp.len) == file);
        known.is_some_and(|k| k.stored.as_ref().is_some_and(|s| s.mark.is_some()))
    }

    /// When the transcript was last read, and how long that took.
    pub fn last_read(&self, path: &Path) -> Option<(SystemTime, Duration)> {
        self.lock().get(path).map(|k| (k.read_at, k.cost))
    }

    /// The transcript was read outside of a scan, and its session stored with this mark. `file`: its
    /// time of change and size before that.
    pub fn stored_elsewhere(
        &self,
        path: &Path,
        file: (SystemTime, u64),
        session: ImportedAgentSession,
        mark: Option<u64>,
        cost: Duration,
    ) {
        let now = SystemTime::now();
        self.elsewhere().insert(path.to_path_buf(), (file.0, now));
        if let Some(known) = self.lock().get_mut(path) {
            if known.session.is_ok() && known.stamp.mtime <= file.0 {
                (known.stamp.mtime, known.stamp.len) = file;
                (known.read_at, known.cost) = (now, cost);
                known.stored = Some(StoredAs::new(&session, mark));
                (known.session, known.title) = (Ok(session), None);
                self.note_change();
            }
        }
    }

    /// The new messages at the end of the transcript were stored outside of a scan. `end` is all that
    /// was read; what is known of the session as a whole stays. `file` and `mark` as above.
    pub fn end_stored_elsewhere(
        &self,
        path: &Path,
        file: (SystemTime, u64),
        end: ImportedAgentSession,
        mark: Option<u64>,
    ) {
        let now = SystemTime::now();
        self.elsewhere().insert(path.to_path_buf(), (file.0, now));
        if let Some(known) = self.lock().get_mut(path) {
            let KnownTranscript { session, title, .. } = known;
            let Ok(session) = session else { return };
            if known.stamp.mtime > file.0 {
                return;
            }
            if !end.title.is_empty() {
                (session.title, *title) = (end.title, None);
            }
            session.subagent_count = end.subagent_count;
            let mut stored = StoredAs::new(session, mark);
            if let Some(title) = title.as_ref().filter(|_| session.title.is_empty()) {
                stored.title.clone_from(title);
            }
            known.stored = Some(stored);
            (known.stamp.mtime, known.stamp.len) = file;
            known.read_at = now;
            self.note_change();
        }
    }

    /// All of it. `proof` gets the source, the session id and the mark of a stored session, and
    /// answers what tells the next run of Mirk that its store still has it.
    pub fn save(
        &self,
        mut proof: impl FnMut(&str, &str, u64) -> Option<Value>,
    ) -> Vec<SavedTranscript> {
        let mut all: Vec<_> = {
            let known = self.lock();
            // JSON has no words for other names and times.
            let can_be_saved = |(path, known): &(&PathBuf, &KnownTranscript)| {
                path.to_str().is_some() && known.stamp.mtime >= SystemTime::UNIX_EPOCH
            };
            let known = known.iter().filter(can_be_saved);
            known.map(|(p, k)| (p.clone(), k.clone())).collect()
        };
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all.into_iter()
            .map(|(path, mut known)| {
                if let Ok(session) = &mut known.session {
                    let title = std::mem::take(&mut session.title);
                    // From an earlier start only the digest is left.
                    if known.title.is_none() || !title.is_empty() {
                        known.title = Some(digest_of(&title));
                    }
                }
                let stored = known.stored.as_ref();
                let proof = stored
                    .and_then(|s| Some((s, s.mark?)))
                    .and_then(|(s, mark)| proof(s.source.as_str(), &s.id, mark));
                SavedTranscript { path, known, proof }
            })
            .collect()
    }

    /// Takes over what [`Self::save`] gave. `holds` gets the source, the session id and the proof: a
    /// session that this store does not have like that is read again.
    pub fn restore(
        &self,
        saved: Vec<SavedTranscript>,
        mut holds: impl FnMut(&str, &str, &Value) -> bool,
    ) {
        let mut restored = HashMap::new();
        for SavedTranscript { path, known, proof } in saved {
            let mut known = known;
            // Without a mark it was left out, which the store is asked about every time.
            if let Some(stored) = known.stored.as_ref().filter(|s| s.mark.is_some()) {
                let holds = proof
                    .as_ref()
                    .is_some_and(|proof| holds(stored.source.as_str(), &stored.id, proof));
                if !holds {
                    known.stored = None;
                }
            }
            restored.insert(path, known);
        }
        let mut all = self.lock();
        for (path, known) in restored {
            all.entry(path).or_insert(known);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_transcript_that_grows_can_wait() {
        let now = SystemTime::now();
        let ago = |secs| now - Duration::from_secs(secs);
        let cost = Duration::from_secs(4);
        let long = COSTLY_TRANSCRIPT;
        assert!(can_wait(long, now, (ago(60), cost)));
        assert!(!can_wait(long - 1, now, (ago(60), cost)), "read at once");
        assert!(!can_wait(long, ago(301), (ago(60), cost)), "quiet");
        assert!(!can_wait(long, now, (ago(401), cost)), "its time has come");
        // Clocks that are set back.
        let later = now + Duration::from_secs(9_000);
        assert!(can_wait(long, later, (ago(60), cost)));
        assert!(!can_wait(long, now, (later, cost)));
        // Whichever comes first.
        let left = wait_left(long, ago(290), (ago(60), cost));
        assert!(left <= Duration::from_secs(10) && left > Duration::from_secs(5));
    }
}
