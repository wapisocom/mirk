//! What the person writes in a terminal, in the session of a Mirk chat, appears in that chat too.
//!
//! The tool's transcript also holds Mirk's own turns. [`OwnTurns`] notes in the store that such a
//! turn runs; when the tool is done, everything up to that moment counts as known to the chat, and
//! only what is written later is added. A session without a note, from an older version, first gets
//! one: nobody can tell which of its old messages the chat already has.

use super::*;
use crate::agent_turns::tool_name;
use anyhow::Context;
use chrono::DateTime;
use mirk_bridge::agents::is_remote_antigravity_transcript;
use mirk_bridge::session_importer::MAX_TRANSCRIPT_BYTES;
use mirk_bridge::{
    parse_generic_agent_jsonl_file, parse_raw_transcript_payload, read_claude_code_jsonl_file,
    TooLarge,
};
use mirk_store::{Covered, LinkedSession, OwnTurn};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// How long a page waits for the transcript of the chat it opens. Later news reach it as an event.
const PAGE_WAITS: Duration = Duration::from_millis(400);

pub(crate) struct SessionSync {
    /// Tells this run of Mirk from one that broke off in the middle of a turn.
    mirk: String,
    last_number: AtomicU64,
    /// Transcripts by session, with their state when nothing in them was left to add.
    files: Mutex<HashMap<String, (PathBuf, Option<Stamp>)>>,
    /// Sessions with more conversation than Mirk reads, with the state of their transcript then.
    too_large: Mutex<HashMap<String, Stamp>>,
}

type Stamp = (SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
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

    fn find(&self, kind: AgentKind, home: &Path, id: &str) -> Option<PathBuf> {
        let known = self.files().get(id).map(|(path, _)| path.clone());
        let path = known
            .filter(|path| path.is_file())
            .or_else(|| find_transcript(kind, home, id))?;
        self.files()
            .entry(id.to_string())
            .and_modify(|(at, _)| at.clone_from(&path))
            .or_insert_with(|| (path.clone(), None));
        Some(path)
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
        let read = read_transcript(kind, path);
        match (&read, stamp) {
            (Err(err), Some(stamp)) if err.is::<TooLarge>() => {
                too_large().insert(id.to_string(), stamp)
            }
            _ => too_large().remove(id),
        };
        read.ok()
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
    if read.is_none() {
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
                state.end_own_turn(&session, number, now);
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

    fn end_own_turn(&self, session: &LinkedSession, number: u64, now: DateTime<Utc>) {
        let kind = kind_of(&session.tool);
        let read = kind.and_then(|kind| self.transcript_of(kind, &session.id));
        let (file, rows) = match read {
            Some((path, stamp, read)) => (Some((path, stamp)), rows_of(read, &session.id)),
            None => (None, Vec::new()),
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

    /// Adds what was written elsewhere to the session's chat. Blocks while it reads.
    fn sync_session(&self, session: &LinkedSession) -> Result<usize> {
        let (store, sync) = (&self.store, &self.session_sync);
        let Some(kind) = kind_of(&session.tool) else {
            return Ok(0);
        };
        let mut seen = store.covered(session)?;
        let turn = seen.as_ref().and_then(|seen| seen.turn.clone());
        if turn.as_ref().is_some_and(|turn| turn.mirk == sync.mirk) {
            return Ok(0);
        }
        let Some(path) = sync.find(kind, &self.discovery.home(), &session.id) else {
            return Ok(0);
        };
        let has_note = seen.as_ref().is_some_and(|seen| seen.until.is_some());
        if has_note && turn.is_none() && sync.is_unchanged(&session.id, stamp(&path)) {
            return Ok(0);
        }
        let Some((path, stamp, read)) = self.transcript_of(kind, &session.id) else {
            return Ok(0);
        };
        let reason = imported_from(read.source);
        let rows = rows_of(read, &session.id);
        if !has_note || turn.is_some() {
            let now = Utc::now();
            let broken = match (&seen, has_note) {
                (Some(seen), true) => {
                    let messages = store.list_messages(&session.thread_id)?;
                    let ours = |m: &&ChatMessageRecord| m.message_id.starts_with("user-");
                    let last = messages.iter().rev().find(ours);
                    broken_turn(&rows, seen, last.map_or("", |m| m.content.as_str()))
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
        let last = rows.len().saturating_sub(1);
        let new: Vec<_> = rows
            .into_iter()
            .enumerate()
            // Only tool calls so far: the answer that follows takes their place.
            .filter(|(n, row)| !(*n == last && row.message.key.ends_with(":tools")))
            .filter(|(_, row)| row.is_new(&seen))
            .map(|(_, row)| row.message)
            .collect();
        let added = store.add_session_messages(session, &seen, &reason, &new)?;
        if added.is_some() {
            sync.nothing_left(&session.id, path, stamp);
        }
        Ok(added.unwrap_or(0))
    }

    /// Reads the sessions with which the tools go on in this chat.
    fn sync_thread_now(&self, thread: &mirk_store::ChatThreadSummary) -> Result<usize> {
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
                self.sync_session(&LinkedSession {
                    thread_id: thread.thread_id.clone(),
                    tool: tool.to_string(),
                    id: session.id,
                })?
            } else {
                self.import_again(kind, &session.id)
            };
        }
        Ok(changed)
    }

    /// An imported chat in which Mirk has run no turn yet: the usual import, for this session only.
    fn import_again(&self, kind: AgentKind, id: &str) -> usize {
        let linked = self.store.is_external_session_linked(id);
        let Some(path) = self.session_sync.find(kind, &self.discovery.home(), id) else {
            return 0;
        };
        if linked.unwrap_or(true) || self.session_sync.is_unchanged(id, stamp(&path)) {
            return 0;
        }
        let Some((path, stamp, mut read)) = self.transcript_of(kind, id) else {
            return 0;
        };
        if read.working_dir.is_none() {
            return 0;
        }
        read.external_session_id = id.to_string();
        let Some(outcome) = persist_imported_session(&self.store, read, false) else {
            return 0;
        };
        self.session_sync.nothing_left(id, path, stamp);
        outcome.appended + outcome.updated
    }

    /// Before a turn begins in the chat, and only then, it may already be marked as busy.
    async fn sync_thread(&self, thread: &mirk_store::ChatThreadSummary, before_turn: bool) {
        if !before_turn {
            let session = self.store.get_or_create_session(&thread.session_id);
            if session.is_ok_and(|session| session.state.is_locked()) {
                return;
            }
        }
        let (state, thread) = (self.clone(), thread.clone());
        let work = tokio::task::spawn_blocking(move || match state.sync_thread_now(&thread) {
            Ok(0) => {}
            Ok(_) => state.tell_chat_changed(&thread),
            Err(err) => warn!("reading the session of a chat failed: {err}"),
        });
        let _ = work.await;
    }

    pub(crate) async fn sync_before_turn(&self, thread: &mirk_store::ChatThreadSummary) {
        self.sync_thread(thread, true).await;
    }

    /// A page opens the chat, so it waits a moment for the news.
    pub(crate) async fn sync_opened_thread(&self, thread_id: &str) {
        let Ok(Some(thread)) = self.store.get_thread(thread_id) else {
            return;
        };
        let state = self.clone();
        let work = tokio::spawn(async move { state.sync_thread(&thread, false).await });
        let _ = tokio::time::timeout(PAGE_WAITS, work).await;
    }

    /// The tool lists a session as changed. Returns once it is read: the caller goes on with the
    /// next one only then, because many long sessions at once would fill the memory.
    pub(crate) async fn sync_changed_session(&self, id: &str) {
        let Ok(Some(thread_id)) = self.store.thread_of_agent_session(id) else {
            return;
        };
        if let Ok(Some(thread)) = self.store.get_thread(&thread_id) {
            self.sync_thread(&thread, false).await;
        }
    }

    /// After a scan of the tools' history, which leaves the sessions of Mirk's chats out.
    pub(crate) async fn sync_all_threads(&self) {
        let sessions = self.store.linked_sessions().unwrap_or_default();
        let ids: HashSet<String> = sessions.into_iter().map(|s| s.thread_id).collect();
        for id in ids {
            if let Ok(Some(thread)) = self.store.get_thread(&id) {
                self.sync_thread(&thread, false).await;
            }
        }
    }

    /// Imports one session because the person opens it, also when its chat was deleted before.
    /// `None`: its messages cannot be read.
    pub(crate) fn import_opened_session(&self, kind: AgentKind, id: &str) -> Option<String> {
        let prefs = self.store.provider_preferences().unwrap_or_default();
        if !history_source_allowed(source_of(kind).as_str(), &prefs) {
            return None;
        }
        let (_, _, mut read) = self.transcript_of(kind, id)?;
        read.external_session_id = id.to_string();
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
        let outcome = persist_imported_session(&self.store, read, true)?;
        let thread_id = outcome.thread_id?;
        // The usual import cannot follow a session that began in Mirk, and an Antigravity session
        // has no command by which Mirk finds it again.
        if ours || kind == AgentKind::Antigravity {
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
}
