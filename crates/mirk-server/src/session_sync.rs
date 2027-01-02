//! What the person writes in a terminal, in the session of a Mirk chat, appears in that chat too.
//!
//! The tool's transcript also holds Mirk's own turns. [`OwnTurns`] notes in the store that such a
//! turn runs; when the tool is done, everything up to that moment counts as known to the chat, and
//! only what is written later is added. A session without a note, from an older version, first gets
//! one: nobody can tell which of its old messages the chat already has.
//!
//! A transcript can grow all day. Of a long one of Claude Code only the end is read, back to a message
//! that the chat has. All others are read as a whole. So a session has one reader at a time, and a
//! large transcript is left alone for a while after it was read. Then a timer looks at it again,
//! until nobody writes in it any more.

use super::*;
use crate::agent_turns::tool_name;
use crate::history_import::LongRead;
use anyhow::Context;
use chrono::DateTime;
use mirk_bridge::agents::is_remote_antigravity_transcript;
use mirk_bridge::gentle_reading;
use mirk_bridge::known_transcripts::{wait_left, without_messages, LONG_TRANSCRIPT};
use mirk_bridge::session_importer::{read_claude_code_news, ImportedTurn, MAX_TRANSCRIPT_BYTES};
use mirk_bridge::{
    parse_generic_agent_jsonl_file, parse_raw_transcript_payload, read_claude_code_jsonl_file,
    TooLarge,
};
use mirk_core::planning::{PlanMark, APPROVED};
use mirk_store::{Covered, LinkedSession, OwnTurn};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{MutexGuard, PoisonError, TryLockError};
use std::time::SystemTime;

/// How long a page waits for the transcript of the chat it opens. Later news reach it as an event.
const PAGE_WAITS: Duration = Duration::from_millis(400);

/// From this size on, only the end of a transcript is read if that is enough.
const NOT_SHORT: u64 = 1 << 20;
/// Larger transcripts are not read again right after they were read.
const LARGE: u64 = 8 << 20;
/// How long they are left alone at least. Nobody works in one that did not change for so long.
const PAUSE: Duration = Duration::from_secs(60);
/// The pause is at least so many times as long as the reading was.
const PAUSE_PER_COST: u32 = 20;
/// The same for one that is not large.
const PAUSE_PER_SHORT: u32 = 5;
/// The clock can go on while the computer sleeps in the middle of a reading.
const LONGEST_SHORT_PAUSE: Duration = Duration::from_secs(10);
/// How often a transcript that could not be read is tried again before it changes.
const MOST_TRIES: u32 = 5;
/// The person waits for the news of the chat that is open.
const SHORT_PAUSE: Duration = Duration::from_secs(2);
/// The reading can seem long because the computer slept meanwhile.
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);

/// When a transcript was read, and how long that took.
type LastRead = (SystemTime, Duration);

/// The readers of one session take turns.
#[derive(Default)]
struct Turns {
    reading: Mutex<()>,
    /// So many wait who cannot do without the messages: anybody else makes way for them.
    urgent: AtomicUsize,
}

/// When a session is looked at again, although nobody asks.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    at: Instant,
    /// The person looks at the chat.
    is_open: bool,
}

pub(crate) struct SessionSync {
    /// Tells this run of Mirk from one that broke off in the middle of a turn.
    mirk: String,
    last_number: AtomicU64,
    /// Transcripts by session, with their state when nothing in them was left to add.
    files: Mutex<HashMap<String, (PathBuf, Option<Stamp>)>>,
    /// Sessions with more conversation than Mirk reads, with the state of their transcript then.
    too_large: Mutex<HashMap<String, Stamp>>,
    /// Transcripts that could not be read, and how often that was tried.
    not_read: Mutex<HashMap<String, (Option<Stamp>, u32)>>,
    /// When a session was last read, and how long that took.
    reads: Mutex<HashMap<String, LastRead>>,
    turns: Mutex<HashMap<String, Arc<Turns>>>,
    looks: Mutex<HashMap<String, Look>>,
    /// Held by the timer that reads for an open chat: two long sessions would fill the memory.
    looking: tokio::sync::Mutex<()>,
    /// [`PAUSE`], except in tests.
    pause: Duration,
}

/// The time of change and the size.
pub(crate) type Stamp = (SystemTime, u64);

/// How much of a hurry there is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// Nothing goes on without the messages, or the person asked for them.
    Now,
    /// The person opens the chat, which has the messages up to the last reading.
    Opened,
    /// Mirk looks by itself whether there is something new. A long transcript is left for later.
    InPassing,
    /// This is later. It still waits while somebody works in the session, see [`wait_left`].
    Later,
}

/// A transcript in which nothing is left for the chat that goes on in its session. This is saved for
/// the next start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Followed {
    id: String,
    path: PathBuf,
    stamp: Stamp,
    chat: ChatThen,
}

/// How the chat was then. Another or an older database has it otherwise.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ChatThen {
    until: DateTime<Utc>,
    updated_at: String,
}

impl ChatThen {
    /// `None` while Mirk works in the session.
    fn of(store: &MirkStore, session: &LinkedSession) -> Option<Self> {
        let covered = store.covered(session).ok()??;
        let thread = store.get_thread(&session.thread_id).ok()??;
        Some(Self {
            until: covered.until.filter(|_| covered.turn.is_none())?,
            updated_at: thread.updated_at,
        })
    }
}

pub(crate) fn stamp(path: &Path) -> Option<Stamp> {
    let file = std::fs::metadata(path).ok()?;
    Some((file.modified().ok()?, file.len()))
}

impl Default for SessionSync {
    fn default() -> Self {
        Self {
            mirk: new_id("run"),
            last_number: AtomicU64::new(0),
            files: Mutex::default(),
            too_large: Mutex::default(),
            not_read: Mutex::default(),
            reads: Mutex::default(),
            turns: Mutex::default(),
            looks: Mutex::default(),
            looking: tokio::sync::Mutex::default(),
            pause: PAUSE,
        }
    }
}

impl SessionSync {
    fn files(&self) -> std::sync::MutexGuard<'_, HashMap<String, (PathBuf, Option<Stamp>)>> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_unchanged(&self, id: &str, now: Option<Stamp>) -> bool {
        now.is_some() && self.files().get(id).is_some_and(|(_, then)| *then == now)
    }

    fn nothing_left(&self, id: &str, path: PathBuf, stamp: Option<Stamp>) {
        self.files().insert(id.to_string(), (path, stamp));
    }

    pub(crate) fn find(&self, kind: AgentKind, home: &Path, id: &str) -> Option<PathBuf> {
        let known = self.files().get(id).map(|(path, _)| path.clone());
        let path = known
            .filter(|path| path.is_file())
            .or_else(|| find_transcript(kind, home, id))
            .or_else(|| {
                let mut copies = entries(&computers::mirrors(home));
                copies.find_map(|there| find_transcript(kind, &there, id))
            })?;
        self.files()
            .entry(id.to_string())
            .and_modify(|(at, _)| at.clone_from(&path))
            .or_insert_with(|| (path.clone(), None));
        Some(path)
    }

    fn reads(&self) -> MutexGuard<'_, HashMap<String, LastRead>> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn looks(&self) -> MutexGuard<'_, HashMap<String, Look>> {
        self.looks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn is_looked_at_again(&self, id: &str) -> bool {
        self.looks().contains_key(id)
    }

    /// Does `work` as the only one who reads this session. Without a hurry it is broken off when
    /// somebody comes who has one. `None`: another one reads, and this one does not wait for that.
    pub(crate) fn alone<T>(
        &self,
        id: &str,
        reading: Reading,
        waits: bool,
        work: impl FnOnce() -> T,
    ) -> Option<T> {
        if id.is_empty() {
            return Some(work());
        }
        let turns = {
            let mut all = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(all.entry(id.to_string()).or_default())
        };
        let my_turn = || turns.reading.lock().unwrap_or_else(PoisonError::into_inner);
        if reading == Reading::Now {
            turns.urgent.fetch_add(1, Ordering::SeqCst);
            let _mine = my_turn();
            turns.urgent.fetch_sub(1, Ordering::SeqCst);
            return Some(work());
        }
        let _mine = match turns.reading.try_lock() {
            Ok(mine) => mine,
            Err(TryLockError::Poisoned(mine)) => mine.into_inner(),
            Err(TryLockError::WouldBlock) if waits => my_turn(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let others = Arc::clone(&turns);
        let stop = Arc::new(move || others.urgent.load(Ordering::SeqCst) > 0);
        Some(gentle_reading::also_stopped_by(stop, work))
    }

    fn pause_for(&self, reading: Reading) -> Duration {
        match reading {
            Reading::Opened => self.pause.min(SHORT_PAUSE),
            _ => self.pause,
        }
    }

    /// How long this transcript is left alone although it changed. `None`: it can be read.
    fn wait_left(
        &self,
        (modified, len): Stamp,
        last: Option<LastRead>,
        reading: Reading,
    ) -> Option<Duration> {
        let last = last.filter(|_| reading != Reading::Now)?;
        let pause = match SystemTime::now().duration_since(last.0) {
            Ok(passed) if len > LARGE => {
                let pause = last.1.saturating_mul(PAUSE_PER_COST).min(LONGEST_PAUSE);
                pause.max(self.pause_for(reading)).saturating_sub(passed)
            }
            // An open chat is looked at every second.
            Ok(passed) => last
                .1
                .saturating_mul(PAUSE_PER_SHORT)
                .min(LONGEST_SHORT_PAUSE)
                .saturating_sub(passed),
            _ => Duration::ZERO,
        };
        let wait = match reading {
            Reading::Opened => pause,
            _ => pause.max(wait_left(len, modified, last)),
        };
        (!wait.is_zero()).then_some(wait)
    }

    /// The transcript as it was when nothing was left in it.
    fn last_stamp(&self, id: &str) -> Option<Stamp> {
        self.files().get(id).and_then(|(_, stamp)| *stamp)
    }

    /// Whether somebody took over a newer version while this one was read, which can take minutes.
    /// `before`: [`Self::last_stamp`] when the reading began.
    fn has_newer(&self, id: &str, before: Option<Stamp>, read: Option<Stamp>) -> bool {
        let last = self.last_stamp(id);
        last != before && last.zip(read).is_some_and(|(last, read)| last.0 > read.0)
    }

    /// The sessions of Mirk's chats that need not be read at the next start.
    pub(crate) fn followed(&self, store: &MirkStore) -> Vec<Followed> {
        let sessions = store.linked_sessions().unwrap_or_default();
        let found = sessions.into_iter().filter_map(|session| {
            let (path, stamp) = self.files().get(&session.id).cloned()?;
            // JSON has no words for other names and times.
            path.to_str()?;
            Some(Followed {
                path,
                stamp: stamp.filter(|(modified, _)| *modified >= SystemTime::UNIX_EPOCH)?,
                chat: ChatThen::of(store, &session)?,
                id: session.id,
            })
        });
        let mut found: Vec<_> = found.collect();
        found.sort_by(|a, b| a.id.cmp(&b.id));
        found
    }

    pub(crate) fn restore(&self, store: &MirkStore, followed: Vec<Followed>) {
        let sessions = store.linked_sessions().unwrap_or_default();
        for known in followed {
            let session = sessions.iter().find(|session| session.id == known.id);
            let chat = session.and_then(|session| ChatThen::of(store, session));
            if chat.as_ref() == Some(&known.chat) {
                let mut files = self.files();
                files
                    .entry(known.id)
                    .or_insert((known.path, Some(known.stamp)));
            }
        }
    }

    /// The session in this transcript. One that is too large is not read again until it changes: it
    /// is read almost to its end before that is known.
    fn read(
        &self,
        kind: AgentKind,
        id: &str,
        path: &Path,
        stamp: Option<Stamp>,
    ) -> Option<ImportedAgentSession> {
        let too_large = || self.too_large.lock().unwrap_or_else(|e| e.into_inner());
        if stamp.is_some() && too_large().get(id).copied() == stamp {
            return None;
        }
        let (read, cost) = gentle_reading::timed(|| read_transcript(kind, path));
        if gentle_reading::is_stopped() {
            return None;
        }
        self.reads()
            .insert(id.to_string(), (SystemTime::now(), cost));
        match (&read, stamp) {
            (Err(err), Some(stamp)) if err.is::<TooLarge>() => {
                too_large().insert(id.to_string(), stamp)
            }
            _ => too_large().remove(id),
        };
        let mut not_read = self.not_read();
        match &read {
            Err(err) if !err.is::<TooLarge>() => {
                let tried = not_read.entry(id.to_string()).or_insert((stamp, 0));
                if tried.0 != stamp {
                    *tried = (stamp, 0);
                }
                tried.1 += 1;
            }
            _ => {
                not_read.remove(id);
            }
        }
        read.ok()
    }

    fn not_read(&self) -> MutexGuard<'_, HashMap<String, (Option<Stamp>, u32)>> {
        self.not_read.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last reading failed. Another program can hold a file for a moment.
    pub(crate) fn wants_another_try(&self, id: &str) -> bool {
        let not_read = self.not_read();
        not_read
            .get(id)
            .is_some_and(|(_, tries)| *tries < MOST_TRIES)
    }
}

// ---------------------------------------------------------------------------------------------
// Transcripts

fn source_of(kind: AgentKind) -> ExternalAgentSource {
    match kind {
        AgentKind::Claude => ExternalAgentSource::ClaudeCode,
        AgentKind::Codex => ExternalAgentSource::CodexCli,
        AgentKind::Antigravity => ExternalAgentSource::Antigravity,
    }
}

fn kind_of(tool: &str) -> Option<AgentKind> {
    AgentKind::ALL
        .into_iter()
        .find(|kind| tool_name(*kind) == tool)
}

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|entry| entry.path())
}

/// The first file below `dir` that fits, `depth` folders deep at most.
fn find_below(dir: &Path, depth: usize, fits: &dyn Fn(&str) -> bool) -> Option<PathBuf> {
    let mut folders = Vec::new();
    for path in entries(dir) {
        let name = path.file_name().and_then(|name| name.to_str());
        if name.is_some_and(fits) && path.is_file() {
            return Some(path);
        }
        if depth > 0 && path.is_dir() {
            folders.push(path);
        }
    }
    // The newest dates come last.
    folders.sort();
    let mut folders = folders.into_iter().rev();
    folders.find_map(|folder| find_below(&folder, depth - 1, fits))
}

/// The file in which the tool writes this session. No other transcript is opened.
fn find_transcript(kind: AgentKind, home: &Path, id: &str) -> Option<PathBuf> {
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if id.is_empty() || !id.chars().all(safe) {
        return None;
    }
    let own_or = |variable: &str, folder: &str| {
        let chosen = std::env::var_os(variable).map(PathBuf::from);
        [chosen, Some(home.join(folder))].into_iter().flatten()
    };
    match kind {
        AgentKind::Claude => {
            let name = format!("{id}.jsonl");
            own_or("CLAUDE_CONFIG_DIR", ".claude")
                .flat_map(|base| entries(&base.join("projects")).collect::<Vec<_>>())
                .map(|project| project.join(&name))
                .find(|path| path.is_file())
        }
        AgentKind::Codex => {
            let end = format!("-{id}.jsonl");
            own_or("CODEX_HOME", ".codex")
                .flat_map(|base| ["sessions", "archived_sessions"].map(|dir| base.join(dir)))
                .find_map(|dir| {
                    find_below(&dir, 3, &|name| {
                        name.starts_with("rollout-") && name.ends_with(&end)
                    })
                })
        }
        AgentKind::Antigravity => ["antigravity/brain", "antigravity-cli", "jetski/brain"]
            .into_iter()
            .flat_map(|place| {
                let place = home.join(".gemini").join(place);
                [place.join(id), place.join("brain").join(id)]
            })
            .find_map(|dir| find_below(&dir, 3, &|name| name == "transcript.jsonl")),
    }
}

/// The importer leaves out sessions that begin with a message of Mirk. Behind this line they do not.
fn first_line() -> String {
    serde_json::json!({"id": FIRST_LINE_ID, "role": "user", "content": "-"}).to_string()
}

const FIRST_LINE_ID: &str = "mirk-first-line";

fn read_transcript(kind: AgentKind, path: &Path) -> Result<ImportedAgentSession> {
    let other = || read_other_transcript(kind, path).context("no conversation in the transcript");
    let mut read = match kind {
        AgentKind::Claude => read_claude_code_jsonl_file(path)?,
        AgentKind::Codex => other()?,
        AgentKind::Antigravity => {
            let mut read = other()?;
            read.remote = is_remote_antigravity_transcript(path);
            read
        }
    };
    read.assign_missing_keys();
    Ok(read)
}

fn read_other_transcript(kind: AgentKind, path: &Path) -> Option<ImportedAgentSession> {
    let source = source_of(kind);
    let read = parse_generic_agent_jsonl_file(path, source, source.as_str());
    let mut read = read.ok().flatten();
    if read.is_none() && !gentle_reading::is_stopped() {
        if std::fs::metadata(path).ok()?.len() > MAX_TRANSCRIPT_BYTES as u64 {
            return None;
        }
        let text = std::fs::read(path).ok()?;
        let text = format!("{}\n{}", first_line(), String::from_utf8_lossy(&text));
        let name = path.file_name()?.to_str()?;
        read = parse_raw_transcript_payload(name, &text, None, Some(source));
        if let Some(session) = &mut read {
            let is_ours = |key: &String| key.ends_with(&format!(":{FIRST_LINE_ID}"));
            session
                .turns
                .retain(|t| !t.key.as_ref().is_some_and(is_ours));
        }
    }
    read
}

/// One message of a transcript.
struct Row {
    /// `None` when the tool noted no time for it.
    time: Option<DateTime<Utc>>,
    message: ImportedMessageInput,
}

impl Row {
    fn is_new(&self, covered: &Covered) -> bool {
        match (self.time, covered.until) {
            (Some(time), Some(until)) => time > until,
            _ => !covered.keys.contains(&self.message.key),
        }
    }
}

fn rows_of(session: ImportedAgentSession, id: &str) -> Vec<Row> {
    let name = session.source.display_name();
    let times: Vec<_> = session
        .turns
        .iter()
        .map(|turn| turn.timestamp.as_deref().and_then(utc_time))
        .collect();
    // Except for Claude Code, the importer gives a message without a time that of the start.
    let start = times.first().copied().flatten();
    let start = start.filter(|_| session.source != ExternalAgentSource::ClaudeCode);
    let turns = session.turns.into_iter().zip(times).enumerate();
    turns
        .map(|(n, (turn, time))| {
            let time = time.filter(|time| n == 0 || Some(*time) != start);
            let key = turn.key.unwrap_or_else(|| format!("pos:{n}"));
            Row {
                time,
                message: ImportedMessageInput {
                    // A key made of the text alone would also fit another session of the chat.
                    key: match key.starts_with("h:") || key.starts_with("pos:") {
                        true => format!("{id}:{key}"),
                        false => key,
                    },
                    message_id: new_id("m"),
                    role: turn.role,
                    content: turn.content,
                    model_name: turn.model_hint.or_else(|| Some(name.to_string())),
                    created_at: time.map(|time| time.to_rfc3339()),
                },
            }
        })
        .collect()
}

/// Only tool calls, without an answer.
/// What the chat does not have yet.
fn new_messages(rows: &[Row], seen: &Covered) -> Vec<ImportedMessageInput> {
    // Only tool calls so far: the answer that follows takes their place.
    let rows = match rows.split_last() {
        Some((last, before)) if last.message.key.ends_with(":tools") => before,
        _ => rows,
    };
    let new = rows.iter().filter(|row| row.is_new(seen));
    new.map(|row| row.message.clone()).collect()
}

fn messages_of(rows: Vec<Row>) -> Vec<ImportedMessageInput> {
    rows.into_iter().map(|row| row.message).collect()
}

fn keys_without_time(rows: &[Row]) -> impl Iterator<Item = String> + '_ {
    let rows = rows.iter().filter(|row| row.time.is_none());
    rows.map(|row| row.message.key.clone())
}

/// What belongs to the turn in which an earlier Mirk ended: its message, found by the text, and all
/// that follows up to the person's next one.
fn broken_turn(rows: &[Row], covered: &Covered, prompt: &str) -> Vec<usize> {
    let prompt = redact_sensitive_text(prompt);
    let prompt = prompt.trim();
    let is_ours = |row: &Row| {
        row.is_new(covered) && row.message.role == "user" && row.message.content.contains(prompt)
    };
    let Some(first) = rows.iter().position(is_ours).filter(|_| !prompt.is_empty()) else {
        return Vec::new();
    };
    let after = rows[first + 1..].iter();
    let answer = after.take_while(|row| row.message.role != "user").count();
    (first..=first + answer).collect()
}

/// The person's own words in a message that Mirk sent with the conversation in front of it.
fn own_words(text: &str) -> &str {
    let begins = |mark: &str| text.trim_start().starts_with(mark);
    let mark = "[New request]: ";
    match text.rfind(mark) {
        Some(at) if begins(mirk_bridge::session_importer::MIRK_CONTEXT_PROMPT_MARKER) => {
            text[at + mark.len()..].trim()
        }
        _ => text,
    }
}

// ---------------------------------------------------------------------------------------------
// Mirk's own turns

/// A turn of Mirk in a session of the chat. When it is dropped, the tool is done with it.
pub(crate) struct OwnTurns {
    state: AppState,
    thread_id: String,
    kind: AgentKind,
    number: u64,
    sessions: Mutex<Vec<LinkedSession>>,
}

impl OwnTurns {
    pub(crate) fn new(state: &AppState, thread_id: &str, kind: AgentKind) -> Self {
        let last = &state.session_sync.last_number;
        Self {
            state: state.clone(),
            thread_id: thread_id.to_string(),
            kind,
            number: last.fetch_add(1, Ordering::Relaxed),
            sessions: Mutex::default(),
        }
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, Vec<LinkedSession>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The turn runs in this session from now on. Before the session is linked this does nothing,
    /// so it is called again then.
    pub(crate) fn runs_in(&self, id: &str) {
        let session = LinkedSession {
            thread_id: self.thread_id.clone(),
            tool: tool_name(self.kind).to_string(),
            id: id.to_string(),
        };
        let turn = OwnTurn {
            mirk: self.state.session_sync.mirk.clone(),
            number: self.number,
            since: Utc::now(),
        };
        note(&self.state, &session, |covered| covered.turn = Some(turn));
        let mut sessions = self.sessions();
        if !sessions.contains(&session) {
            sessions.push(session);
        }
    }

    /// The tool refused before it got the message.
    pub(crate) fn nothing_was_sent(&self) {
        for session in std::mem::take(&mut *self.sessions()) {
            note(&self.state, &session, |covered| {
                self.state.session_sync.closes(covered, self.number);
            });
        }
    }
}

impl SessionSync {
    fn closes(&self, covered: &mut Covered, number: u64) {
        let own = |turn: &OwnTurn| turn.mirk == self.mirk && turn.number == number;
        if covered.turn.as_ref().is_some_and(own) {
            covered.turn = None;
        }
    }
}

fn note(state: &AppState, session: &LinkedSession, change: impl FnOnce(&mut Covered)) {
    if let Err(err) = state.store.change_covered(session, change) {
        warn!("noting a turn in a session failed: {err}");
    }
}

impl Drop for OwnTurns {
    fn drop(&mut self) {
        let sessions = std::mem::take(&mut *self.sessions());
        if sessions.is_empty() {
            return;
        }
        let (state, number, now) = (self.state.clone(), self.number, Utc::now());
        // The turn stays noted until its messages without a time are known too.
        let end = move || {
            for session in sessions {
                let mut is_known = true;
                if let (Some(computer), Some(kind)) = (&state.computer, kind_of(&session.tool)) {
                    is_known = state.fetch_own_turn(&computer.host, kind, &session.id);
                    // The chat may have been deleted meanwhile.
                    if let Ok(None) = state.store.get_thread(&session.thread_id) {
                        state.forget_copy(&computer.host, kind, &session.id);
                    }
                }
                state.end_own_turn(&session, number, now, is_known);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(end)),
            Err(_) => end(),
        }
    }
}

// ---------------------------------------------------------------------------------------------

impl AppState {
    fn transcript_of(
        &self,
        kind: AgentKind,
        id: &str,
    ) -> Option<(PathBuf, Option<Stamp>, ImportedAgentSession)> {
        let path = self.session_sync.find(kind, &self.discovery.home(), id)?;
        // Before reading: a file that grows meanwhile is read again.
        let stamp = stamp(&path);
        let session = self.session_sync.read(kind, id, &path, stamp)?;
        if session.remote {
            let mark = mirk_store::RemoteMark {
                tool: tool_name(kind).into(),
                id: id.to_string(),
                names: session.remote_ids.clone(),
            };
            agent_sessions::mark_remote(&self.store, &[mark]);
        }
        Some((path, stamp, session))
    }

    /// Until when `rows` tell everything. The clock of another computer is not the one here.
    fn end_time(&self, path: &Path, rows: &[Row], now: DateTime<Utc>) -> DateTime<Utc> {
        let is_copy = path.starts_with(computers::mirrors(&self.discovery.home()));
        let newest = rows.iter().filter_map(|row| row.time).max();
        newest.filter(|_| is_copy).unwrap_or(now)
    }

    /// `is_known`: the transcript has this turn. A copy from another computer may be older.
    fn end_own_turn(
        &self,
        session: &LinkedSession,
        number: u64,
        now: DateTime<Utc>,
        is_known: bool,
    ) {
        self.session_sync
            .alone(&session.id, Reading::Now, true, || {
                self.end_own_turn_alone(session, number, now, is_known)
            });
    }

    fn end_own_turn_alone(
        &self,
        session: &LinkedSession,
        number: u64,
        now: DateTime<Utc>,
        is_known: bool,
    ) {
        let kind = kind_of(&session.tool);
        let read = kind.and_then(|kind| self.transcript_of(kind, &session.id));
        let (file, rows) = match read {
            Some((path, stamp, read)) => (Some((path, stamp)), rows_of(read, &session.id)),
            None => (None, Vec::new()),
        };
        let now = match &file {
            Some((path, _)) if is_known => self.end_time(path, &rows, now),
            _ => now,
        };
        let mut covered = Covered::default();
        note(self, session, |known| {
            known.until = known.until.max(Some(now));
            known.keys.extend(keys_without_time(&rows));
            self.session_sync.closes(known, number);
            covered.clone_from(known);
        });
        if let Some((path, stamp)) = file {
            if covered.turn.is_none() && !rows.iter().any(|row| row.is_new(&covered)) {
                self.session_sync.nothing_left(&session.id, path, stamp);
            }
        }
    }

    /// Whether nobody needs what is new in this transcript yet. A long one gets its turn later.
    fn is_put_off(&self, thread_id: &str, file: Option<Stamp>, reading: Reading) -> bool {
        let is_long = file.is_some_and(|(_, len)| len >= LONG_TRANSCRIPT);
        if !is_long || reading != Reading::InPassing {
            return false;
        }
        self.read_later([LongRead::Chat(thread_id.to_string())]);
        true
    }

    /// Looks at the session again after this time. Several calls are one look, at the earliest time.
    fn look_again(&self, id: &str, thread_id: &str, wait: Duration, reading: Reading) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut look = Look {
            at: Instant::now() + wait.max(Duration::from_millis(100)),
            is_open: reading == Reading::Opened,
        };
        {
            let mut looks = self.session_sync.looks();
            if let Some(planned) = looks.get(id) {
                look.at = look.at.min(planned.at);
                look.is_open |= planned.is_open;
                if look == *planned {
                    return;
                }
            }
            looks.insert(id.to_string(), look);
        }
        let (state, id, thread_id) = (self.clone(), id.to_string(), thread_id.to_string());
        runtime.spawn(async move {
            let mut quits = state.shutdown_tx.subscribe();
            tokio::select! {
                _ = quits.wait_for(|quits| *quits) => return,
                () = tokio::time::sleep_until(look.at.into()) => {}
            }
            {
                // Another plan may have taken the place of this one.
                let mut looks = state.session_sync.looks();
                if looks.get(&id) != Some(&look) {
                    return;
                }
                looks.remove(&id);
            }
            state.look_now(&id, &thread_id, look.is_open).await;
        });
    }

    async fn look_now(&self, id: &str, thread_id: &str, is_open: bool) {
        let Ok(Some(thread)) = self.store.get_thread(thread_id) else {
            return;
        };
        let reading = match is_open {
            true => Reading::Opened,
            false => Reading::Later,
        };
        if self.is_busy(&thread) {
            // The turn may run in the session of another tool. It has read this one before.
            self.look_again(id, thread_id, self.session_sync.pause, reading);
        } else if is_open {
            let _one = self.session_sync.looking.lock().await;
            let (state, stop) = (self.clone(), self.stop_reading(None));
            let work = move || {
                gentle_reading::run(true, stop, || {
                    state.sync_thread_here(&thread, reading);
                });
            };
            let _ = tokio::task::spawn_blocking(work).await;
        } else {
            self.read_later([LongRead::Chat(thread_id.to_string())]);
        }
    }

    /// Call after a reading. What is written from now on needs no other trigger to be found: there
    /// is a last look when the transcript has become quiet. `file`: before the reading.
    pub(crate) fn look_until_quiet(&self, id: &str, thread_id: &str, file: Option<Stamp>) {
        let pause = self.session_sync.pause;
        let is_worked_in = file.is_some_and(|(modified, len)| {
            // A time in the future counts as now.
            let quiet = SystemTime::now().duration_since(modified);
            len > LARGE && quiet.unwrap_or_default() < pause
        });
        if is_worked_in || gentle_reading::is_stopped() {
            self.look_again(id, thread_id, pause, Reading::Later);
        }
    }

    /// Does `work` as the only reader of this session, or comes back when the other one is done.
    fn in_turn(
        &self,
        kind: AgentKind,
        id: &str,
        thread_id: &str,
        reading: Reading,
        work: impl FnOnce() -> Result<usize>,
    ) -> Result<usize> {
        let sync = &self.session_sync;
        // A large one can take minutes.
        let path = sync.find(kind, &self.discovery.home(), id);
        let file = path.and_then(|path| stamp(&path));
        let waits = file.is_none_or(|(_, len)| len <= LARGE);
        let done = sync.alone(id, reading, waits, work);
        done.unwrap_or_else(|| {
            self.look_again(id, thread_id, sync.pause_for(reading), reading);
            Ok(0)
        })
    }

    /// The last messages of a Claude Code transcript, back to one that the chat has: that is all to
    /// read of a long one. A chat always gets a session as a whole, so it has what is before.
    fn news_of(
        &self,
        kind: AgentKind,
        id: &str,
        path: &Path,
        file: Option<Stamp>,
        is_known: impl Fn(&ImportedTurn) -> bool,
    ) -> Option<ImportedAgentSession> {
        let is_short = file.is_none_or(|(_, len)| len < NOT_SHORT);
        let known = &self.history.known;
        // An earlier Mirk may have understood the transcript less well.
        let is_trusted = known.trusts_ends()
            || self.session_sync.last_stamp(id).is_some()
            || known.last_read(path).is_some();
        if kind != AgentKind::Claude || is_short || !is_trusted {
            return None;
        }
        let title = self.store.source_title(id).ok().flatten();
        let end = read_claude_code_news(path, title.as_deref(), is_known);
        let mut end = end.ok().flatten()?;
        end.external_session_id = id.to_string();
        Some(end)
    }

    /// Adds what was written elsewhere to the session's chat. Blocks while it reads.
    fn sync_session(&self, session: &LinkedSession, reading: Reading) -> Result<usize> {
        let Some(kind) = kind_of(&session.tool) else {
            return Ok(0);
        };
        self.in_turn(kind, &session.id, &session.thread_id, reading, || {
            self.sync_session_alone(kind, session, reading)
        })
    }

    fn sync_session_alone(
        &self,
        kind: AgentKind,
        session: &LinkedSession,
        reading: Reading,
    ) -> Result<usize> {
        let (store, sync) = (&self.store, &self.session_sync);
        let mut seen = store.covered(session)?;
        let turn = seen.as_ref().and_then(|seen| seen.turn.clone());
        if turn.as_ref().is_some_and(|turn| turn.mirk == sync.mirk) {
            return Ok(0);
        }
        let Some(path) = sync.find(kind, &self.discovery.home(), &session.id) else {
            return Ok(0);
        };
        // How a turn of an earlier Mirk ended is only in a copy that was fetched after it.
        if turn.is_some() && self.is_old_copy(&path, &session.id) {
            return Ok(0);
        }
        let has_note = seen.as_ref().is_some_and(|seen| seen.until.is_some());
        let file = stamp(&path);
        if has_note && turn.is_none() && sync.is_unchanged(&session.id, file) {
            return Ok(0);
        }
        if let Some(seen) = seen.as_ref().filter(|_| has_note && turn.is_none()) {
            let is_known = |turn: &ImportedTurn| {
                let time = turn.timestamp.as_deref().and_then(utc_time);
                let key = turn.key.as_deref().unwrap_or_default();
                match time.zip(seen.until) {
                    Some((time, until)) if time <= until => true,
                    None if seen.keys.contains(key) => true,
                    _ => store
                        .has_message(&session.thread_id, key)
                        .unwrap_or_default(),
                }
            };
            if let Some(news) = self.news_of(kind, &session.id, &path, file, is_known) {
                let (remote, reason) = (remote_mark_of(&news), imported_from(news.source));
                let rows = rows_of(news, &session.id);
                let new = new_messages(&rows, seen);
                let read = messages_of(rows);
                let added = store.add_session_messages(session, seen, &reason, &read, &new)?;
                if let Some(added) = added {
                    agent_sessions::mark_remote(store, remote.as_slice());
                    sync.nothing_left(&session.id, path, file);
                    self.look_until_quiet(&session.id, &session.thread_id, file);
                    return Ok(added);
                }
            }
        }
        let last = sync.reads().get(&session.id).copied();
        if let Some(wait) = file.and_then(|file| sync.wait_left(file, last, reading)) {
            self.look_again(&session.id, &session.thread_id, wait, reading);
            return Ok(0);
        }
        if self.is_put_off(&session.thread_id, file, reading) {
            return Ok(0);
        }
        // What is written while the transcript is read, which can take minutes, is new.
        let now = Utc::now();
        let before = sync.last_stamp(&session.id);
        let read = self.transcript_of(kind, &session.id);
        self.look_until_quiet(&session.id, &session.thread_id, file);
        let Some((path, stamp, read)) = read else {
            return Ok(0);
        };
        if sync.has_newer(&session.id, before, stamp) {
            return Ok(0);
        }
        let reason = imported_from(read.source);
        let rows = rows_of(read, &session.id);
        let now = self.end_time(&path, &rows, now);
        if !has_note || turn.is_some() {
            let broken = match (&seen, has_note) {
                (Some(seen), true) => {
                    let messages = store.list_messages(&session.thread_id)?;
                    let ours = |m: &&ChatMessageRecord| m.message_id.starts_with("user-");
                    let last = messages.iter().rev().find(ours);
                    // The tool got other words when the person started a plan.
                    let words = last.map_or("", |last| match last.planning {
                        Some(PlanMark::Started { .. }) => APPROVED,
                        _ => &last.content,
                    });
                    broken_turn(&rows, seen, words)
                }
                _ => Vec::new(),
            };
            store.change_covered(session, |known| {
                // A new turn has begun: it covers everything when it ends.
                if known.turn != turn {
                    return;
                }
                known.turn = None;
                if known.until.is_none() {
                    known.until = Some(now);
                    known.keys.extend(keys_without_time(&rows));
                }
                for row in broken.iter().map(|n| &rows[*n]) {
                    known.until = known.until.max(row.time);
                    known.keys.insert(row.message.key.clone());
                }
            })?;
            seen = store.covered(session)?;
        }
        let Some(seen) = seen else { return Ok(0) };
        let new = new_messages(&rows, &seen);
        let read = messages_of(rows);
        let added = store.add_session_messages(session, &seen, &reason, &read, &new)?;
        if added.is_some() {
            sync.nothing_left(&session.id, path, stamp);
        }
        Ok(added.unwrap_or(0))
    }

    /// Reads the sessions with which the tools go on in this chat.
    fn sync_thread_now(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        reading: Reading,
    ) -> Result<usize> {
        // It may say that nothing in the session is new.
        self.load_known();
        let prefs = self.store.provider_preferences()?;
        let mut changed = 0;
        for kind in AgentKind::ALL {
            if !history_source_allowed(source_of(kind).as_str(), &prefs) {
                continue;
            }
            let tool = tool_name(kind);
            let Some(session) = self.store.agent_session(&thread.thread_id, tool)? else {
                continue;
            };
            changed += if session.since.is_some() {
                let session = LinkedSession {
                    thread_id: thread.thread_id.clone(),
                    tool: tool.to_string(),
                    id: session.id,
                };
                self.sync_session(&session, reading)?
            } else {
                self.in_turn(kind, &session.id, &thread.thread_id, reading, || {
                    Ok(self.import_again(kind, &session.id, &thread.thread_id, reading))
                })?
            };
        }
        Ok(changed)
    }

    /// An imported chat in which Mirk has run no turn yet: the usual import, for this session only.
    fn import_again(&self, kind: AgentKind, id: &str, thread_id: &str, reading: Reading) -> usize {
        let linked = self.store.is_external_session_linked(id);
        let Some(path) = self.session_sync.find(kind, &self.discovery.home(), id) else {
            return 0;
        };
        let (file, known) = (stamp(&path), &self.history.known);
        if linked.unwrap_or(true)
            || self.session_sync.is_unchanged(id, file)
            || file.is_some_and(|file| known.is_stored(&path, file))
        {
            return 0;
        }
        let is_known = |turn: &ImportedTurn| {
            let key = turn.key.as_deref().unwrap_or_default();
            self.store.has_message(thread_id, key).unwrap_or_default()
        };
        if let Some(news) = self.news_of(kind, id, &path, file, is_known) {
            let (remote, about) = (remote_mark_of(&news), without_messages(&news));
            let _storing = self.history.storing();
            if !self.takes_from(kind) {
                return 0;
            }
            if let Ok(Some(outcome)) = self.store.add_imported_end(&import_input(news, false)) {
                agent_sessions::mark_remote(&self.store, remote.as_slice());
                if let Some(file) = file {
                    known.end_stored_elsewhere(&path, file, about, outcome.mark);
                }
                self.session_sync.nothing_left(id, path, file);
                self.look_until_quiet(id, thread_id, file);
                return outcome.appended + outcome.updated;
            }
        }
        // The usual import reads this transcript as well.
        let last = self.session_sync.reads().get(id).copied();
        let last = last.max(known.last_read(&path));
        if let Some(wait) = file.and_then(|f| self.session_sync.wait_left(f, last, reading)) {
            self.look_again(id, thread_id, wait, reading);
            return 0;
        }
        if self.is_put_off(thread_id, file, reading) {
            return 0;
        }
        let before = self.session_sync.last_stamp(id);
        let read = self.transcript_of(kind, id);
        self.look_until_quiet(id, thread_id, file);
        let Some((path, stamp, mut read)) = read else {
            return 0;
        };
        if read.working_dir.is_none() || self.session_sync.has_newer(id, before, stamp) {
            return 0;
        }
        read.external_session_id = id.to_string();
        // Codex keeps the names of its chats in another file, which the next scan reads.
        let title = self.store.source_title(id).ok().flatten();
        if let Some(title) = title.filter(|_| kind == AgentKind::Codex) {
            read.title = title;
        }
        let about = without_messages(&read);
        let _storing = self.history.storing();
        // The chat may have been deleted while its session was read.
        if !self.takes_from(kind) || !matches!(self.store.get_thread(thread_id), Ok(Some(_))) {
            return 0;
        }
        let Some(outcome) = persist_imported_session(&self.store, read, false) else {
            return 0;
        };
        let last = self.session_sync.reads().get(id).copied();
        if let (Some(stamp), Some((_, cost))) = (stamp, last) {
            known.stored_elsewhere(&path, stamp, about, outcome.mark, cost);
        }
        self.session_sync.nothing_left(id, path, stamp);
        outcome.appended + outcome.updated
    }

    /// Whether the person wants the chats of this tool.
    fn takes_from(&self, kind: AgentKind) -> bool {
        let prefs = self.store.provider_preferences().unwrap_or_default();
        history_source_allowed(source_of(kind).as_str(), &prefs)
    }

    /// Returns whether it worked.
    fn sync_and_tell(&self, thread: &mirk_store::ChatThreadSummary, reading: Reading) -> bool {
        match self.sync_thread_now(thread, reading) {
            Ok(0) => {}
            Ok(_) => {
                // It has something of its own now, so the list has to show it.
                if thread.part == Some(mirk_store::ChatPart::Same) {
                    match self.store.refresh_chat_parts() {
                        Ok(true) => self.tell_chats_changed(),
                        Ok(false) => {}
                        Err(err) => warn!("sorting the chats failed: {err}"),
                    }
                }
                self.tell_chat_changed(thread);
            }
            Err(err) => {
                warn!("reading the session of a chat failed: {err}");
                return false;
            }
        }
        true
    }

    /// Does nothing while a turn runs in the chat. Blocks. Returns whether it worked.
    pub(crate) fn sync_thread_here(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        reading: Reading,
    ) -> bool {
        self.is_busy(thread) || self.sync_and_tell(thread, reading)
    }

    /// Whether a turn runs in the chat.
    pub(crate) fn is_busy(&self, thread: &mirk_store::ChatThreadSummary) -> bool {
        let session = self.store.get_or_create_session(&thread.session_id);
        session.is_ok_and(|session| session.state.is_locked())
    }

    async fn sync_thread(&self, thread: &mirk_store::ChatThreadSummary, reading: Reading) {
        let (state, thread) = (self.clone(), thread.clone());
        let work = move || state.sync_thread_here(&thread, reading);
        let _ = tokio::task::spawn_blocking(work).await;
    }

    /// Before a turn begins in the chat, and only then, it may already be marked as busy.
    pub(crate) async fn sync_before_turn(&self, thread: &mirk_store::ChatThreadSummary) {
        let (state, thread) = (self.clone(), thread.clone());
        let work = move || {
            state.fetch_sessions_of(&thread, Duration::ZERO);
            state.sync_and_tell(&thread, Reading::Now);
        };
        let _ = tokio::task::spawn_blocking(work).await;
    }

    /// A page opens the chat, so it waits a moment for the news.
    pub(crate) async fn sync_opened_thread(&self, thread_id: &str) {
        let Ok(Some(thread)) = self.store.get_thread(thread_id) else {
            return;
        };
        let state = self.clone();
        let work = tokio::spawn(async move {
            if thread.computer.is_some() && !state.is_busy(&thread) {
                let (state, thread) = (state.clone(), thread.clone());
                let fetch = move || state.fetch_sessions_of(&thread, computers::FETCH_PAUSE);
                let _ = tokio::task::spawn_blocking(fetch).await;
            }
            state.sync_thread(&thread, Reading::Opened).await;
        });
        let _ = tokio::time::timeout(PAGE_WAITS, work).await;
    }

    /// The tool lists a session as changed. Returns once it is read: the caller goes on with the
    /// next one only then, because many long sessions at once would fill the memory.
    pub(crate) async fn sync_changed_session(&self, id: &str) {
        let Ok(Some(thread_id)) = self.store.thread_of_agent_session(id) else {
            return;
        };
        if let Ok(Some(thread)) = self.store.get_thread(&thread_id) {
            self.sync_thread(&thread, Reading::InPassing).await;
        }
    }

    /// After a scan of the tools' history, which leaves the sessions of Mirk's chats out.
    pub(crate) async fn sync_all_threads(&self, reading: Reading) {
        let sessions = self.store.linked_sessions().unwrap_or_default();
        let ids: HashSet<String> = sessions.into_iter().map(|s| s.thread_id).collect();
        for id in ids {
            if let Ok(Some(thread)) = self.store.get_thread(&id) {
                self.sync_thread(&thread, reading).await;
            }
        }
        let state = self.clone();
        let _ = tokio::task::spawn_blocking(move || state.save_known()).await;
    }

    /// Imports one session because the person opens it, also when its chat was deleted before.
    /// `None`: its messages cannot be read.
    pub(crate) fn transcript_path(&self, kind: AgentKind, id: &str) -> Option<PathBuf> {
        self.session_sync.find(kind, &self.discovery.home(), id)
    }

    pub(crate) fn import_opened_session(&self, kind: AgentKind, id: &str) -> Option<String> {
        let work = || self.import_opened_session_alone(kind, id);
        self.session_sync.alone(id, Reading::Now, true, work)?
    }

    fn import_opened_session_alone(&self, kind: AgentKind, id: &str) -> Option<String> {
        let prefs = self.store.provider_preferences().unwrap_or_default();
        if !history_source_allowed(source_of(kind).as_str(), &prefs) {
            return None;
        }
        let (path, _, mut read) = self.transcript_of(kind, id)?;
        let computer = self.computer_of_copy(&path);
        read.external_session_id = id.to_string();
        if computer.is_some() {
            let dir = read.working_dir.as_deref();
            let name = dir
                .filter(|dir| mirk_bridge::ssh::is_path(dir))?
                .rsplit('/');
            read.folder = name.into_iter().find(|part| !part.is_empty())?.to_string();
        }
        let mut ours = false;
        for turn in read.turns.iter_mut().filter(|t| t.role == "user") {
            let words = own_words(&turn.content);
            if words.len() != turn.content.len() {
                ours = true;
                turn.content = words.to_string();
            }
        }
        if ours {
            let first = read.turns.iter().find(|t| t.role == "user")?;
            read.title = first.content.chars().take(80).collect();
        }
        let rows = rows_of(read.clone(), id);
        let is_far = computer.is_some();
        let outcome = persist_session_of(&self.store, read, true, computer)?;
        let thread_id = outcome.thread_id?;
        // The usual import cannot follow a session that began in Mirk, and an Antigravity session
        // has no command by which Mirk finds it again.
        if ours || is_far || kind == AgentKind::Antigravity {
            let tool = tool_name(kind);
            let command = agent_turns::resume_command(kind, id);
            let linked = self
                .store
                .link_agent_session(&thread_id, tool, id, Some(&command), false);
            if let Err(err) = linked {
                warn!("linking an opened session failed: {err}");
            }
            let session = LinkedSession {
                thread_id: thread_id.clone(),
                tool: tool.to_string(),
                id: id.to_string(),
            };
            note(self, &session, |covered| {
                let newest = rows.iter().filter_map(|row| row.time).max();
                covered.until = Some(newest.unwrap_or_else(Utc::now));
                covered.keys.extend(keys_without_time(&rows));
            });
        }
        Some(thread_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "11111111-2222-4333-8444-555555555555";

    fn rows(kind: AgentKind, place: &str, lines: &[serde_json::Value]) -> Vec<Row> {
        let home = std::env::temp_dir().join(new_id("mirk-transcript"));
        let path = home.join(place);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        std::fs::write(&path, lines.join("\n")).unwrap();
        let read = read_transcript(kind, &path).unwrap();
        let rows = rows_of(read, ID);
        std::fs::remove_dir_all(&home).unwrap();
        rows
    }

    fn texts(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.message.content.as_str()).collect()
    }

    const OURS: &str = "[Sent from Mirk]\nIn Mirk";

    #[test]
    fn a_codex_session_that_mirk_began_is_read_as_well() {
        let message = |time: &str, role: &str, text: &str| {
            let kind = if role == "user" {
                "input_text"
            } else {
                "output_text"
            };
            serde_json::json!({"timestamp": time, "type": "response_item", "payload":
                {"type": "message", "role": role, "content": [{"type": kind, "text": text}]}})
        };
        let rows = rows(
            AgentKind::Codex,
            &format!(".codex/sessions/2026/12/20/rollout-2026-12-20T10-00-00-{ID}.jsonl"),
            &[
                serde_json::json!({"timestamp": "2026-12-20T10:00:00Z", "type": "session_meta",
                    "payload": {"id": ID, "cwd": "/w/demo"}}),
                message("2026-12-20T10:00:01Z", "user", OURS),
                message("2026-12-20T10:00:05Z", "assistant", "From Mirk."),
                message("2026-12-20T11:00:00Z", "user", "In the terminal"),
            ],
        );
        assert_eq!(texts(&rows), [OURS, "From Mirk.", "In the terminal"]);
        let covered = Covered {
            until: utc_time("2026-12-20T10:30:00Z"),
            keys: keys_without_time(&rows).collect(),
            turn: None,
        };
        let new: Vec<_> = rows.iter().map(|row| row.is_new(&covered)).collect();
        assert_eq!(new, [false, false, true]);
    }

    #[test]
    fn a_claude_session_that_mirk_began_is_read_as_well() {
        let message = |time: &str, uuid: &str, text: &str| {
            serde_json::json!({"type": "user", "uuid": uuid, "timestamp": time, "sessionId": ID,
                "cwd": "/w/demo", "message": {"role": "user", "content": text}})
        };
        let rows = rows(
            AgentKind::Claude,
            &format!(".claude/projects/demo/{ID}.jsonl"),
            &[
                message("2026-12-20T10:00:01Z", "a", OURS),
                message("2026-12-20T11:00:00Z", "b", "In the terminal"),
            ],
        );
        assert_eq!(texts(&rows).last(), Some(&"In the terminal"));
        assert_eq!(rows.last().unwrap().message.key, "cc:b");
        assert!(rows.iter().all(|row| row.message.content != "-"));
    }

    #[test]
    fn only_what_was_written_in_antigravity_itself_is_new() {
        let step = |n: u32, time: &str, source: &str, kind: &str, text: &str| {
            serde_json::json!({"step_index": n, "source": source, "type": kind,
                "status": "DONE", "created_at": time, "content": text})
        };
        let asks = |n, time, text: &str| {
            let text = format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>");
            step(n, time, "USER_EXPLICIT", "USER_INPUT", &text)
        };
        let says = |n, time, text| step(n, time, "MODEL", "PLANNER_RESPONSE", text);
        // Whoever began the session.
        for first in [OURS, "By hand"] {
            let rows = rows(
                AgentKind::Antigravity,
                &format!(
                    ".gemini/antigravity-cli/brain/{ID}/.system_generated/logs/transcript.jsonl"
                ),
                &[
                    asks(0, "2026-12-20T10:00:01Z", first),
                    step(1, "2026-12-20T10:00:02Z", "MODEL", "GENERIC", "output"),
                    says(2, "2026-12-20T10:00:05Z", "Done."),
                    asks(3, "2026-12-20T11:00:00Z", "In the terminal"),
                    says(4, "2026-12-20T11:00:09Z", "There too."),
                ],
            );
            let expected = [first, "Done.", "In the terminal", "There too."];
            assert_eq!(texts(&rows), expected);
            let covered = Covered {
                until: utc_time("2026-12-20T10:30:00Z"),
                keys: keys_without_time(&rows).collect(),
                turn: None,
            };
            let new: Vec<_> = rows.iter().map(|row| row.is_new(&covered)).collect();
            assert_eq!(new, [false, false, true, true]);
        }
    }

    #[test]
    fn a_transcript_that_cannot_be_read_now_is_tried_again() {
        let home = std::env::temp_dir().join(new_id("mirk-transcript"));
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join(format!("{ID}.jsonl"));
        let sync = SessionSync::default();
        let read = || sync.read(AgentKind::Claude, ID, &path, None);
        assert!(!sync.wants_another_try(ID));
        for tries in 1..=MOST_TRIES {
            assert!(read().is_none());
            assert_eq!(sync.wants_another_try(ID), tries < MOST_TRIES);
        }
        let line = serde_json::json!({"type": "user", "uuid": "a", "sessionId": ID,
            "message": {"role": "user", "content": "In the terminal"}});
        std::fs::write(&path, format!("{line}\n")).unwrap();
        assert!(read().is_some());
        assert!(sync.not_read().is_empty());

        // A reading during which the computer slept.
        let last = Some((SystemTime::now(), Duration::from_secs(8 * 3600)));
        let file = stamp(&path).unwrap();
        let wait = sync.wait_left(file, last, Reading::Opened).unwrap();
        assert!(wait <= LONGEST_SHORT_PAUSE, "{wait:?}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_session_that_is_too_large_is_read_once_until_it_changes() {
        let home = std::env::temp_dir().join(new_id("mirk-transcript"));
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join(format!("{ID}.jsonl"));
        let sync = SessionSync::default();
        let read = || sync.read(AgentKind::Claude, ID, &path, stamp(&path));
        let line = serde_json::json!({"type": "user", "uuid": "a", "sessionId": ID,
            "message": {"role": "user", "content": "In the terminal"}});
        let line = format!("{line}\n");

        // One endless line.
        let size = MAX_TRANSCRIPT_BYTES + 1;
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(size as u64).unwrap();
        drop(file);
        let before = stamp(&path).unwrap();
        assert!(read().is_none());

        // Now it could be read, but nothing shows that it is another file.
        let half = " ".repeat((size - line.len()) / 2);
        let rest = " ".repeat(size - line.len() - half.len() - 1);
        std::fs::write(&path, format!("{line}{half}\n{rest}")).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(before.0).unwrap();
        drop(file);
        assert_eq!(stamp(&path), Some(before));
        assert!(read().is_none());

        std::fs::write(&path, &line).unwrap();
        assert_eq!(read().unwrap().turns.len(), 1);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn only_the_transcript_of_the_session_is_looked_up() {
        let home = std::env::temp_dir().join(new_id("mirk-transcript"));
        assert_eq!(find_transcript(AgentKind::Antigravity, &home, "../x"), None);
        let dir = home.join(".gemini/antigravity-cli/brain").join(ID);
        let file = dir.join(".system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{}").unwrap();
        let find = |id| find_transcript(AgentKind::Antigravity, &home, id);
        assert_eq!(find(ID), Some(file));
        assert_eq!(find("other"), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_large_transcript_is_left_alone_after_it_was_read() {
        let sync = SessionSync::default();
        let now = SystemTime::now();
        let ago = |secs| now - Duration::from_secs(secs);
        let cost = Duration::from_secs;
        let wait = |len, last, reading| {
            let wait = sync.wait_left((now, len), last, reading);
            // The clock went on a little.
            wait.map(|wait| wait.as_secs_f64().round() as u64)
        };
        let large = LARGE + 1;
        let opened = Reading::Opened;
        assert_eq!(wait(large, None, opened), None, "never read");
        assert_eq!(wait(large, Some((ago(10), cost(1))), opened), Some(10));
        assert_eq!(wait(large, Some((ago(10), cost(5))), opened), Some(90));
        assert_eq!(wait(large, Some((ago(21), cost(1))), opened), None);
        assert_eq!(wait(large, Some((ago(1), cost(0))), opened), Some(1));
        let passing = Reading::InPassing;
        assert_eq!(wait(large, Some((ago(10), cost(1))), passing), Some(50));
        assert_eq!(wait(LARGE, Some((ago(10), cost(2))), opened), None);
        assert_eq!(wait(LARGE, Some((ago(1), cost(1))), opened), Some(4));
        let later = now + Duration::from_secs(9_000);
        assert_eq!(wait(large, Some((later, cost(5))), opened), None);
        // A turn needs the messages, and what nobody looks at can wait longer.
        assert_eq!(wait(large, Some((ago(10), cost(5))), Reading::Now), None);
        let costly = Some((ago(10), cost(2)));
        assert_eq!(wait(20 << 20, costly, Reading::InPassing), Some(190));
        // The computer slept for a night while it was read.
        let slept = Some((ago(10), cost(8 * 3600)));
        assert_eq!(wait(large, slept, opened), Some(590));
        assert_eq!(wait(20 << 20, slept, Reading::Later), Some(590));
        assert_eq!(wait(large, Some((ago(601), cost(8 * 3600))), opened), None);
    }

    #[test]
    fn a_session_has_one_reader_who_makes_way_for_an_urgent_one() {
        let sync = SessionSync::default();
        let order = Mutex::new(Vec::new());
        let note = |what: &'static str| order.lock().unwrap().push(what);
        let reads = AtomicU64::new(0);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                sync.alone(ID, Reading::Later, true, || {
                    reads.store(1, Ordering::SeqCst);
                    while !gentle_reading::is_stopped() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    note("slow");
                });
            });
            while reads.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            assert!(sync.alone(ID, Reading::Opened, false, || ()).is_none());
            assert!(sync.alone("other", Reading::Opened, false, || ()).is_some());
            let urgent = sync.alone(ID, Reading::Now, true, || {
                assert!(!gentle_reading::is_stopped());
                note("urgent");
            });
            assert!(urgent.is_some());
        });
        assert_eq!(*order.lock().unwrap(), ["slow", "urgent"]);
        let after = sync.alone(ID, Reading::Opened, false, gentle_reading::is_stopped);
        assert_eq!(after, Some(false));
    }

    /// Mirk in a home of its own, with one long session of Claude Code.
    struct Demo {
        home: PathBuf,
        path: PathBuf,
        state: AppState,
    }

    impl Demo {
        fn new(megabytes: usize, pause: Duration) -> Self {
            let home = std::env::temp_dir().join(new_id("mirk-follow"));
            let path = home.join(format!(".claude/projects/demo/{ID}.jsonl"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let store = MirkStore::open_in_memory().unwrap();
            let state = AppState::new(DaemonMode::Local, store);
            let mut state = state.with_discovery(Default::default(), None, Some(home.clone()));
            state.session_sync = Arc::new(SessionSync {
                pause,
                ..SessionSync::default()
            });
            let demo = Self { home, path, state };
            demo.write("first");
            demo.add(
                &serde_json::json!({"type": "user", "toolUseResult": "x".repeat(megabytes << 20)}),
            );
            demo
        }

        fn add(&self, row: &serde_json::Value) {
            add_line(&self.path, row);
        }

        fn write(&self, text: &str) {
            self.add(&said(text));
        }

        fn touch(&self, time: SystemTime) {
            let file = std::fs::File::options().write(true).open(&self.path);
            file.unwrap().set_modified(time).unwrap();
        }

        fn texts(&self, chat: &str) -> Vec<String> {
            let messages = self.state.store.list_messages(chat).unwrap();
            messages.into_iter().map(|m| m.content).collect()
        }

        /// Nothing asks for the messages here.
        async fn until(&self, chat: &str, count: usize) {
            let waiting = async {
                while self.texts(chat).len() < count {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let done = tokio::time::timeout(Duration::from_secs(30), waiting).await;
            done.unwrap_or_else(|_| panic!("still {:?}", self.texts(chat)));
        }

        fn thread(&self, chat: &str) -> mirk_store::ChatThreadSummary {
            self.state.store.get_thread(chat).unwrap().unwrap()
        }

        /// A chat that Mirk has a session in since then.
        fn linked_chat(&self) -> LinkedSession {
            let store = &self.state.store;
            store.create_thread("t1", "demo", "Chat").unwrap();
            store
                .link_agent_session("t1", "claude", ID, Some("claude --resume x"), true)
                .unwrap();
            LinkedSession {
                thread_id: "t1".into(),
                tool: "claude".into(),
                id: ID.into(),
            }
        }
    }

    impl Drop for Demo {
        fn drop(&mut self) {
            self.state.request_shutdown();
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn add_line(path: &Path, row: &serde_json::Value) {
        use std::io::Write;
        let mut options = std::fs::File::options();
        let mut file = options.create(true).append(true).open(path).unwrap();
        writeln!(file, "{row}").unwrap();
    }

    fn said(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "user", "uuid": new_id("u"), "sessionId": ID, "cwd": "/w/demo",
            "timestamp": Utc::now().to_rfc3339(), "message": {"role": "user", "content": text}})
    }

    fn answered(
        id: &str,
        tool: Option<(&str, serde_json::Value)>,
        text: &str,
    ) -> serde_json::Value {
        let (part, reason) = match tool {
            Some((name, input)) => {
                let part = serde_json::json!({"type": "tool_use", "id": "c", "name": name,
                    "input": input});
                (part, "tool_use")
            }
            None => (
                serde_json::json!({"type": "text", "text": text}),
                "end_turn",
            ),
        };
        serde_json::json!({"type": "assistant", "uuid": new_id("u"), "sessionId": ID,
            "cwd": "/w/demo", "timestamp": Utc::now().to_rfc3339(),
            "message": {"id": id, "role": "assistant", "stop_reason": reason, "content": [part]}})
    }

    /// The chat of a session that goes on elsewhere, from a page that has it open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_open_chat_follows_a_very_long_session_within_moments() {
        let demo = Demo::new(40, PAUSE);
        demo.write("begin");
        let (state, sync) = (&demo.state, &demo.state.session_sync);
        let chat = state.import_opened_session(AgentKind::Claude, ID).unwrap();
        let session = demo.thread(&chat).session_id;
        let reads = || sync.reads()[ID].0;
        let first = reads();

        let mut events = state.events_tx.subscribe();
        let (open, page) = watch::channel(crate::live_chat::OpenChat::default());
        let follower = tokio::spawn(state.clone().follow_open_chat(page));
        open.send_modify(|open| open.session_id = Some(session.clone()));

        // The first look goes through all of it, and the pause after it is as long as that takes
        // on this computer. From then on it is a matter of moments.
        tokio::time::sleep(Duration::from_secs(1)).await;
        demo.write("Please fix it");
        demo.until(&chat, 3).await;

        let list = serde_json::json!({"items": [{"content": "Look", "status": "in_progress"},
            {"content": "Fix", "status": "pending"}]});
        demo.add(&answered(
            "m1",
            Some(("mcp__ccd_turn__update_plan", list)),
            "",
        ));
        let run = serde_json::json!({"command": "npm test"});
        demo.add(&answered("m2", Some(("Bash", run)), ""));
        let (mut plan, mut doing) = (None, None);
        let told = async {
            // The first line may be about the plan, if the session is read between the two.
            while plan.is_none() || doing.as_deref() != Some("Running: npm test") {
                match events.recv().await.unwrap() {
                    ServerWsEvent::PlanUpdated { plan: news, .. } => plan = Some(news),
                    ServerWsEvent::OutsideWork {
                        doing: Some(line), ..
                    } => doing = Some(line),
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), told)
            .await
            .unwrap();
        assert_eq!(plan.unwrap().steps.len(), 2);
        assert_eq!(
            state.store.agent_plan(&chat).unwrap().unwrap().steps[0].title,
            "Look"
        );
        demo.until(&chat, 4).await;
        assert!(demo.texts(&chat)[3].starts_with("Tools run: "));

        // The answer takes the place of the tools.
        demo.add(&answered("m3", None, "All is well."));
        let answer = async {
            while demo.texts(&chat).last().unwrap() != "All is well." {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            while state.live_chats.work_in(&chat).is_working {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), answer)
            .await
            .unwrap();
        assert_eq!(
            demo.texts(&chat),
            ["first", "begin", "Please fix it", "All is well."]
        );
        assert_eq!(reads(), first, "it was never read as a whole again");

        // Nobody can see the page.
        open.send_modify(|open| open.is_hidden = true);
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        demo.write("unseen");
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(demo.texts(&chat).len(), 4);
        open.send_modify(|open| open.is_hidden = false);
        demo.until(&chat, 5).await;
        drop(open);
        tokio::time::timeout(Duration::from_secs(5), follower)
            .await
            .unwrap()
            .unwrap();
    }

    /// A session broke off last week in the middle of a command, and its transcript was copied now.
    #[tokio::test]
    async fn what_a_session_did_long_ago_is_not_shown_as_news() {
        let demo = Demo::new(0, PAUSE);
        let state = &demo.state;
        let chat = state.import_opened_session(AgentKind::Claude, ID).unwrap();
        let session = demo.thread(&chat).session_id;
        let newer = mirk_core::AgentPlan {
            steps: vec![mirk_core::PlanStep {
                id: None,
                title: "Newer".into(),
                status: mirk_core::StepStatus::InProgress,
            }],
            session: "another".into(),
            ..Default::default()
        };
        state.store.save_agent_plan(&chat, &newer).unwrap();
        let list = serde_json::json!({"items": [{"content": "Old", "status": "in_progress"}]});
        let run = serde_json::json!({"command": "npm test"});
        std::fs::write(&demo.path, "").unwrap();
        for (id, tool, input) in [
            ("m1", "mcp__ccd_turn__update_plan", list.clone()),
            ("m2", "Bash", run.clone()),
        ] {
            let mut row = answered(id, Some((tool, input)), "");
            let week = Utc::now() - chrono::Duration::days(7);
            row["timestamp"] = week.to_rfc3339().into();
            demo.add(&row);
        }
        let title = || {
            let plan = state.store.agent_plan(&chat).unwrap().unwrap();
            plan.steps[0].title.clone()
        };
        state.look_at_open_chat(&session);
        assert!(!state.live_chats.work_in(&chat).is_working);
        assert_eq!(title(), "Newer");

        // Now it goes on.
        let list = serde_json::json!({"items": [{"content": "Now", "status": "in_progress"}]});
        let tool = Some(("mcp__ccd_turn__update_plan", list));
        demo.add(&answered("m3", tool, ""));
        demo.add(&answered("m4", Some(("Bash", run)), ""));
        state.look_at_open_chat(&session);
        assert!(state.live_chats.work_in(&chat).is_working);
        assert_eq!(title(), "Now");
    }

    #[tokio::test]
    async fn an_open_chat_gets_the_news_of_a_large_transcript_after_the_pause() {
        let pause = Duration::from_secs(2);
        let demo = Demo::new(9, pause);
        let (state, sync) = (&demo.state, &demo.state.session_sync);
        let begun = Instant::now();
        let chat = state.import_opened_session(AgentKind::Claude, ID).unwrap();
        assert_eq!(demo.texts(&chat), ["first"]);
        let last_read = || sync.reads()[ID].0;
        let first = last_read();

        // Somebody writes in it now, and so much that its end does not reach back to the chat.
        let soon = |secs| SystemTime::now() + Duration::from_secs(secs);
        let much = "x".repeat(17 << 20);
        demo.add(&serde_json::json!({"type": "user", "toolUseResult": much}));
        demo.write("second");
        demo.touch(soon(1_000));
        for _ in 0..3 {
            state.sync_opened_thread(&chat).await;
            state.sync_changed_session(ID).await;
        }
        let (read, texts) = (last_read(), demo.texts(&chat));
        // A busy computer can need longer than the pause for this.
        if begun.elapsed() < pause {
            assert_eq!(read, first, "not read again so soon");
            assert_eq!(texts, ["first"]);
        }
        demo.until(&chat, 2).await;
        demo.write("third");
        demo.touch(soon(2_000));
        demo.until(&chat, 3).await;

        // A turn does not wait.
        demo.write("fourth");
        demo.touch(soon(3_000));
        state.sync_before_turn(&demo.thread(&chat)).await;
        assert_eq!(demo.texts(&chat).len(), 4);

        // The last look comes when it is quiet, and none after that.
        demo.write("fifth");
        demo.touch(SystemTime::now() - Duration::from_secs(3_600));
        demo.until(&chat, 5).await;
        assert_eq!(demo.texts(&chat).last().unwrap(), "fifth");
        let end = async {
            while !sync.looks().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), end)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_followed_session_is_not_read_when_the_chat_has_its_end() {
        let demo = Demo::new(5, PAUSE);
        let session = demo.linked_chat();
        demo.write("covered");
        demo.state
            .store
            .change_covered(&session, |covered| covered.until = Some(Utc::now()))
            .unwrap();
        let sync = &demo.state.session_sync;
        let look = |reading| demo.state.sync_session(&session, reading).unwrap();
        assert_eq!(look(Reading::Opened), 0);
        assert!(sync.reads().is_empty());
        assert!(sync.last_stamp(ID).is_some());

        tokio::time::sleep(Duration::from_millis(5)).await;
        demo.write("new");
        assert_eq!(look(Reading::Opened), 1);
        assert_eq!(demo.texts("t1"), ["new"]);
        assert!(sync.reads().is_empty(), "the end was enough");
        // After an update, with a message that the chat got from the transcript.
        sync.files().clear();
        sync.reads().clear();
        assert_eq!(look(Reading::Opened), 0);
        assert!(sync.reads().is_empty());
        // Another one that it does not have. The end is enough for that.
        demo.write("newer");
        sync.files().clear();
        assert_eq!(look(Reading::Opened), 1);
        assert_eq!(demo.texts("t1"), ["new", "newer"]);
        assert!(sync.reads().is_empty());
    }

    #[test]
    fn what_is_written_during_the_first_reading_is_new() {
        let demo = Demo::new(1, PAUSE);
        let session = demo.linked_chat();
        let (path, written) = (demo.path.clone(), AtomicU64::new(0));
        let stop = move || {
            if written.fetch_add(1, Ordering::SeqCst) == 0 {
                std::thread::sleep(Duration::from_millis(5));
                add_line(&path, &said("meanwhile"));
            }
            false
        };
        let read = || demo.state.sync_session(&session, Reading::Now).unwrap();
        gentle_reading::run(false, Arc::new(stop), read);
        read();
        assert_eq!(demo.texts("t1"), ["meanwhile"]);
    }
}
