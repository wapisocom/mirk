//! The Claude sessions of the person's account that run elsewhere, in the cloud or on another
//! computer, and the chats that show them ([`mirk_bridge::agents::claude_cloud`]).
//!
//! Asking Claude takes seconds, so a page always gets the last known list at once and hears
//! `RemoteSessionsChanged` when there is another one. A chat with such a session holds a copy of its
//! messages, which is brought up to date while somebody looks at it. The session itself never
//! depends on Mirk: whatever happens here, it goes on.

use super::*;
use crate::cloud::{show, show_draft, Agent};
use crate::known_providers::KnownTool;
use mirk_bridge::agents::claude_cloud::{self, CloudError, CloudSession, CloudState, Place};
use mirk_bridge::ImportedTurn;
use mirk_store::{
    ChatPart, ChatThreadSummary, CloudThread, NewRemoteChat, RemoteMark, RemoteMerge, CLAUDE_REMOTE,
};

/// A page gets a new list when the known one is older than this.
const PAUSE: Duration = Duration::from_secs(60);
/// The same while something happens in an open chat, whose state then changes soon.
const BUSY_PAUSE: Duration = Duration::from_secs(15);
/// The same while a chat is open and nothing happens: the list tells whether its messages have to be
/// read. A page looks every 30 seconds.
const OPEN_PAUSE: Duration = Duration::from_secs(25);
/// The messages are read again after this time also when the list shows no change.
const READ_PAUSE: Duration = Duration::from_secs(5 * 60);
/// A page asks for news of an open chat at least once a minute, so a chat is open for so long after
/// the last time.
const OPEN_FOR: Duration = Duration::from_secs(2 * 60);
/// The connected computers are asked for sessions that nobody knows at most this often, unless
/// there is a new one.
const UNKNOWN_PAUSE: Duration = Duration::from_secs(15 * 60);
/// Many pages at the slowest pace. The requests have their own, shorter limits.
const LIST_LIMIT: Duration = Duration::from_secs(5 * 60);

const FIRST_MINUTE: Duration = Duration::from_secs(60);
const WAIT_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A session in the cloud needs a while to wake up, and looks idle until then.
const WAKE_LIMIT: Duration = Duration::from_secs(2 * 60);
const QUESTION_LIMIT: Duration = Duration::from_secs(15);
/// How long the messages may be out of reach before Mirk stops waiting.
const TROUBLE_LIMIT: Duration = Duration::from_secs(5 * 60);

const CLAUDE: Agent = Agent {
    source: CLAUDE_REMOTE,
    name: "Claude",
};

/// Claude Code itself says this about a message that comes from a program.
const SENT_TO_COMPUTER: &str =
    "Sent. That session treats a message from Mirk as one from another session, so it may hold or \
     refuse it. To write as yourself, open the session on claude.ai. The answer appears there and \
     on that computer.";
const NO_TEXT: &str =
    "Claude has finished without a written answer. Open the session on claude.ai to see what it did.";
const NEEDS_YOU: &str =
    "Claude waits for you. Open the session on claude.ai to answer it; what Claude does then \
     appears here.";
const TOO_LONG: &str =
    "Claude is still working, so Mirk no longer waits. The answer appears here once it is written.";
const CLOSED: &str =
    "Mirk was closed while Claude was working. The answer appears here once it is written.";
const STOPPED: &str =
    "You stopped waiting. Claude goes on in its own session, and its answer appears here once it \
     is written. To stop Claude itself, open the session on claude.ai.";
pub(crate) const GONE: &str =
    "This session no longer exists. Its messages stay here, and a model on this computer can take \
     over.";
const GONE_NOT_SENT: &str =
    "This session no longer exists, so your message was not sent. The messages stay here, and a \
     model on this computer can take over.";
const NOTHING_HERE: &str =
    "Mirk found no messages of this session on this computer. You can open it on claude.ai.";
const STOPPED_SENDING: &str =
    "You stopped while the message was being sent. It may have arrived, so look at the session on \
     claude.ai before you send it again.";

#[derive(Default)]
pub(crate) struct RemoteSessions {
    known: Mutex<Known>,
    /// Held while Claude is asked for the list.
    fetching: tokio::sync::Mutex<()>,
    /// By session: two clicks must not open or refresh the same one twice at once.
    busy: Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    /// By chat: how the list showed its session just before the messages were read, and when.
    read: Mutex<HashMap<String, (CloudSession, Instant)>>,
    /// By chat: when a page has opened it or asked for its news the last time.
    looked_at: Mutex<HashMap<String, Instant>>,
}

#[derive(Default)]
struct Known {
    /// Newest first.
    sessions: Vec<CloudSession>,
    /// The ones that run on this computer now: name in the list to Claude's own session id.
    here: HashMap<String, String>,
    error: Option<CloudError>,
    checked_at: Option<String>,
    /// Claude has answered with a list at least once.
    listed: bool,
    asked: Option<Instant>,
    /// Somebody waits for the end of this check, also when nothing is new.
    tell: bool,
    /// The sessions that nobody knew when the connected computers were asked last, and when that
    /// was.
    unknown: Option<(Instant, HashSet<String>)>,
}

impl RemoteSessions {
    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn session(&self, id: &str) -> Option<CloudSession> {
        let known = self.known();
        known.sessions.iter().find(|s| s.id == id).cloned()
    }

    fn state_of(&self, id: &str) -> CloudState {
        self.session(id).map_or(CloudState::Idle, |s| s.state)
    }

    fn read(&self) -> std::sync::MutexGuard<'_, HashMap<String, (CloudSession, Instant)>> {
        self.read.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the chat has all messages of the session, as far as the list tells.
    fn is_up_to_date(&self, thread_id: &str, session: Option<&CloudSession>) -> bool {
        let Some(session) = session.filter(|s| s.state != CloudState::Working) else {
            return false;
        };
        let is_same =
            |(seen, at): &(CloudSession, Instant)| seen == session && at.elapsed() < READ_PAUSE;
        self.known().error.is_none() && self.read().get(thread_id).is_some_and(is_same)
    }

    /// `session`: as the list showed it before the messages were read.
    fn note_read(&self, thread_id: &str, session: Option<CloudSession>) {
        let mut read = self.read();
        read.retain(|_, (_, at)| at.elapsed() < READ_PAUSE);
        match session {
            Some(session) => read.insert(thread_id.to_string(), (session, Instant::now())),
            None => read.remove(thread_id),
        };
    }

    fn note_open(&self, thread_id: &str) {
        let mut looked_at = self.looked_at.lock().unwrap_or_else(|e| e.into_inner());
        looked_at.retain(|_, at| at.elapsed() < OPEN_FOR);
        looked_at.insert(thread_id.to_string(), Instant::now());
    }

    fn is_open(&self, thread_id: &str) -> bool {
        let looked_at = self.looked_at.lock().unwrap_or_else(|e| e.into_inner());
        let at = looked_at.get(thread_id);
        at.is_some_and(|at| at.elapsed() < OPEN_FOR)
    }

    fn lock_of(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        busy.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = busy.get(id).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        let lock = Arc::default();
        busy.insert(id.to_string(), Arc::downgrade(&lock));
        lock
    }
}

/// Which session a chat shows, stored as [`CloudThread::reference`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Reference {
    session_id: String,
    /// The title on claude.ai. The chat has the same one until the person changes it.
    title: String,
    /// Messages of this chat that Mirk sent, but has not seen in the session yet. They have no name
    /// there so far.
    sent: Vec<String>,
    /// The last one is on its way, so nobody knows whether it has arrived.
    sending: bool,
    /// Claude said that it has no such session any more. With another account it can have it again.
    gone: bool,
}

impl Reference {
    fn of(record: &CloudThread) -> Option<Self> {
        let reference: Self = serde_json::from_str(&record.reference).ok()?;
        (!reference.session_id.is_empty()).then_some(reference)
    }

    fn json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }
}

pub(crate) fn is_claude(thread: &ChatThreadSummary) -> bool {
    thread.source_agent == CLAUDE_REMOTE
}

/// Whether Claude no longer has the session of this chat, as far as Mirk knows. Then the chat can
/// go on with a model of this computer.
pub(crate) fn is_gone(state: &AppState, thread: &ChatThreadSummary) -> bool {
    let of_chat = || state.remote_reference(&thread.thread_id).ok().flatten();
    is_claude(thread) && of_chat().is_some_and(|(_, reference)| reference.gone)
}

/// The answer when the session of a chat is gone. A page knows it by the `code`.
fn gone(status: &str, why: &str) -> axum::response::Response {
    let body = serde_json::json!({ "status": status, "error": why, "code": "session_gone" });
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}

fn place_word(place: Place) -> &'static str {
    match place {
        Place::Cloud => "cloud",
        Place::Computer => "computer",
    }
}

fn state_word(state: CloudState) -> &'static str {
    match state {
        CloudState::Working => "working",
        CloudState::NeedsYou => "needs_you",
        CloudState::Idle => "idle",
        CloudState::Archived => "archived",
    }
}

fn status_of(error: &CloudError) -> StatusCode {
    match error {
        CloudError::NotInstalled | CloudError::NotSignedIn | CloudError::Unsupported => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        CloudError::Gone => StatusCode::NOT_FOUND,
        CloudError::Failed(_) => StatusCode::BAD_GATEWAY,
    }
}

fn refusal(error: &CloudError) -> axum::response::Response {
    json_error(status_of(error), &error.to_string())
}

/// What keeps a tool from being used, if anything does.
fn missing(tools: &[KnownTool], provider: ProviderId) -> Option<String> {
    let name = provider_jobs::provider_name(provider);
    let tool = tools.iter().find(|tool| tool.provider == provider);
    match tool {
        Some(t) if t.installed && !t.enabled => Some(format!("{name} is switched off in Mirk.")),
        Some(t) if t.installed && t.authenticated => None,
        Some(t) if t.installed => Some(format!("Sign in to {name} first.")),
        _ => Some(format!("{name} is not installed yet.")),
    }
}

/// Claude Code, if it can be asked, or why not.
fn claude_in(tools: &[KnownTool]) -> Result<PathBuf, String> {
    if let Some(why) = missing(tools, ProviderId::ClaudeCode) {
        return Err(why);
    }
    let mut tools = tools.iter();
    tools
        .find(|tool| tool.provider == ProviderId::ClaudeCode)
        .and_then(|tool| tool.program.clone())
        .ok_or_else(|| "Claude Code is still being set up. Try again in a moment.".to_string())
}

// ---------------------------------------------------------------------------------------------
// The list

impl AppState {
    async fn claude_program(&self) -> Result<PathBuf, String> {
        // Often asked, and a tool that was there a moment ago still is.
        if let Some(Ok(program)) = self.known_tools().map(|tools| claude_in(&tools)) {
            return Ok(program);
        }
        self.provider_list_or_wait().await;
        claude_in(&self.known_tools().unwrap_or_default())
    }

    /// Asks Claude for the list in the background, if the last time is longer ago than `pause`.
    /// `for_person`: see [`claude_cloud::list`].
    fn check_remote_sessions(&self, program: PathBuf, pause: Duration, for_person: bool) {
        let remote = &self.remote_sessions;
        let is_old = |at: Instant| at.elapsed() >= pause;
        if remote.fetching.try_lock().is_ok() && remote.known().asked.is_none_or(is_old) {
            let state = self.clone();
            tokio::spawn(async move { state.fetch_remote_sessions(program, for_person).await });
        }
    }

    /// Returns when there is a list, or an error, that was asked for after this call.
    async fn fetch_remote_sessions(&self, program: PathBuf, for_person: bool) {
        let (state, called) = (self.clone(), Instant::now());
        // A task of its own: whoever asked may go away, but others wait for the same list.
        let work = tokio::spawn(async move {
            let _one = state.remote_sessions.fetching.lock().await;
            let asked = state.remote_sessions.known().asked;
            if asked.is_none_or(|at| at < called) {
                state.fetch_remote_sessions_now(program, for_person).await;
            }
        });
        let _ = work.await;
    }

    async fn fetch_remote_sessions_now(&self, program: PathBuf, for_person: bool) {
        self.remote_sessions.known().asked = Some(Instant::now());
        let asking = tokio::spawn(async move { claude_cloud::list(&program, for_person).await });
        let stop = asking.abort_handle();
        let answer = match tokio::time::timeout(LIST_LIMIT, asking).await {
            Ok(Ok(answer)) => answer,
            _ => {
                stop.abort();
                let why = "Claude Code does not answer right now. Try again in a moment.";
                Err(CloudError::Failed(why.into()))
            }
        };
        let state = self.clone();
        let here = tokio::task::spawn_blocking(move || state.sessions_here()).await;
        let here = here.unwrap_or_default();
        if let Ok(sessions) = &answer {
            self.follow_titles(sessions);
        }
        if let Err(err) = self.remove_empty_copies(answer.as_deref().ok()) {
            warn!("removing empty copies of remote chats failed: {err}");
        }
        let changed = {
            let mut known = self.remote_sessions.known();
            let first = known.checked_at.is_none();
            let (sessions, error) = match answer {
                Ok(sessions) => (sessions, None),
                // Maybe another person signs in next.
                Err(e @ (CloudError::NotSignedIn | CloudError::NotInstalled)) => {
                    (Vec::new(), Some(e))
                }
                // The last list is still the best guess.
                Err(e) => (std::mem::take(&mut known.sessions), Some(e)),
            };
            let changed = first
                || std::mem::take(&mut known.tell)
                || known.sessions != sessions
                || known.error != error
                || known.here != here;
            known.checked_at = Some(Utc::now().to_rfc3339());
            known.listed |= error.is_none();
            known.sessions = sessions;
            known.error = error;
            known.here = here;
            changed
        };
        if changed {
            self.tell_remote_sessions_changed();
        }
        if let Err(err) = self.look_for_unknown_sessions() {
            warn!("looking for sessions on other computers failed: {err}");
        }
    }

    /// Until it is asked for its sessions, those of a connected computer look like the ones of any
    /// other computer.
    fn look_for_unknown_sessions(&self) -> Result<()> {
        let chats = self.store.threads_by_remote_name("claude")?;
        let here = self.sessions_without_chat()?;
        let there = self.known_names_there();
        let mut known = self.remote_sessions.known();
        let unknown = known.sessions.iter().filter(|session| {
            let id = &session.id;
            session.place == Place::Computer
                && session.state != CloudState::Archived
                && !(chats.contains_key(id) || here.contains_key(id) || there.contains_key(id))
        });
        let unknown: HashSet<String> = unknown.map(|session| session.id.clone()).collect();
        let is_due = known
            .unknown
            .as_ref()
            .is_none_or(|(at, before)| at.elapsed() >= UNKNOWN_PAUSE || !unknown.is_subset(before));
        if !unknown.is_empty() && is_due {
            known.unknown = Some((Instant::now(), unknown));
            drop(known);
            self.ask_for_sessions_there();
        }
        Ok(())
    }

    pub(crate) fn tell_remote_sessions_changed(&self) {
        let _ = self.events_tx.send(ServerWsEvent::RemoteSessionsChanged);
    }

    /// The sessions that run on this computer and are open to other devices, by their names in the
    /// list. Their chats keep the names. Reads files, so it blocks.
    fn sessions_here(&self) -> HashMap<String, String> {
        let running = mirk_bridge::agents::running_claude_bridges(&self.discovery.home());
        let marks: Vec<_> = running
            .iter()
            .map(|(id, names)| RemoteMark {
                tool: agent_turns::tool_name(AgentKind::Claude).into(),
                id: id.clone(),
                names: names.clone(),
            })
            .collect();
        if agent_sessions::mark_remote(&self.store, &marks) {
            self.tell_chats_changed();
        }
        let running = running.into_iter();
        running
            .flat_map(|(id, names)| names.into_iter().map(move |name| (name, id.clone())))
            .collect()
    }

    /// Runs `work`, which reads the transcripts of this computer. Pages hear about it when a chat is
    /// now known to be one of the listed sessions.
    pub(crate) async fn noting_remote_names<T>(
        &self,
        work: impl std::future::Future<Output = T>,
    ) -> T {
        let names = || self.store.threads_by_remote_name("claude").ok();
        let before = names();
        let done = work.await;
        if names() != before {
            self.tell_remote_sessions_changed();
        }
        done
    }

    /// Gives the chats the titles that their sessions have now. A session that is listed is there.
    fn follow_titles(&self, sessions: &[CloudSession]) {
        let renamed = {
            let _one = self.cloud_records();
            let records = self.store.cloud_threads_of(CLAUDE_REMOTE);
            let records = records.unwrap_or_else(|err| {
                warn!("reading the remote chats failed: {err}");
                Vec::new()
            });
            let mut renamed = Vec::new();
            for record in records {
                let Some(mut reference) = Reference::of(&record) else {
                    continue;
                };
                let session = sessions.iter().find(|s| s.id == reference.session_id);
                let is_news = |s: &&CloudSession| s.title != reference.title || reference.gone;
                let Some(session) = session.filter(is_news) else {
                    continue;
                };
                let (id, title) = (&record.thread_id, &session.title);
                let chat = self.store.get_thread(id).ok().flatten();
                if reference.gone && chat.is_some_and(|chat| chat.handoff_from.is_some()) {
                    // It belongs to a model of this computer now.
                    continue;
                }
                let followed = self.store.follow_title(id, &reference.title, title);
                reference.title.clone_from(title);
                reference.gone = false;
                let saved = self.store.set_cloud_reference(id, &reference.json());
                match followed.and_then(|followed| saved.map(|_| followed)) {
                    Ok(true) => renamed.push(record.thread_id),
                    Ok(false) => {}
                    Err(err) => warn!("renaming a remote chat failed: {err}"),
                }
            }
            renamed
        };
        for id in renamed {
            if let Ok(Some(thread)) = self.store.get_thread(&id) {
                self.tell_chat_changed(&thread);
            }
        }
    }

    /// The sessions of this computer that may have no chat, by their names in the list: those that
    /// run now, those whose chat was deleted, and those in which nothing was written.
    fn sessions_without_chat(&self) -> Result<HashMap<String, String>> {
        let mut own = self.store.remote_names_without_chat("claude")?;
        own.extend(self.remote_sessions.known().here.clone());
        Ok(own)
    }

    /// What Claude's list calls this session, now and before. Names of one that has a chat are not all
    /// here.
    pub(crate) fn names_of_session(&self, name: &str) -> Result<Vec<String>> {
        let there = self.known_names_there();
        let here = self.sessions_without_chat()?;
        // The same one can be listed by two computers, as in `remote_rows`.
        let id_there = there.get(name).map(|(_, id)| id);
        let ids: Vec<&String> = id_there.into_iter().chain(here.get(name)).collect();
        let all = there.iter().map(|(name, (_, id))| (name, id)).chain(&here);
        let same = all.filter(|(_, id)| ids.contains(id));
        let mut names: Vec<String> = same.map(|(name, _)| name.clone()).collect();
        names.push(name.to_string());
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// The chats that have the listed sessions themselves, by their names in the list. The one in
    /// which Claude works now comes first, else the newest.
    fn chats_by_remote_name(&self) -> Result<HashMap<String, Vec<String>>> {
        let mut chats = self.store.threads_by_remote_name("claude")?;
        let running = self.remote_sessions.known().here.clone();
        for (name, id) in running {
            if let Some(chats) = chats.get_mut(&name).filter(|chats| chats.len() > 1) {
                let now = self.store.thread_of_agent_session(&id)?;
                chats.sort_by_key(|chat| Some(chat) != now.as_ref());
            }
        }
        Ok(chats)
    }

    /// The list as pages show it, each session with its chat.
    fn remote_rows(&self) -> Result<Vec<serde_json::Value>> {
        let sessions = self.remote_sessions.known().sessions.clone();
        let local = self.chats_by_remote_name()?;
        let here = self.sessions_without_chat()?;
        let there = self.known_names_there();
        // What has a name: a chat, else a session without one.
        let mut owners: HashMap<String, String> = HashMap::new();
        owners.extend(
            there
                .iter()
                .map(|(name, (_, id))| (name.clone(), id.clone())),
        );
        owners.extend(here.clone());
        owners.extend(
            local
                .iter()
                .map(|(name, chats)| (name.clone(), chats[0].clone())),
        );
        // The pin stays when the session gets another name.
        let pins = self.store.pinned_sessions()?;
        let mut pinned: HashMap<&String, &String> = HashMap::new();
        for (name, at) in &pins {
            let first = pinned.entry(owners.get(name).unwrap_or(name));
            first
                .and_modify(|first| *first = at.min(first))
                .or_insert(at);
        }
        let mut copies = HashMap::new();
        for record in self.store.cloud_threads_of(CLAUDE_REMOTE)? {
            let Some(reference) = Reference::of(&record) else {
                continue;
            };
            if let Some(thread) = self.store.get_thread(&record.thread_id)? {
                copies.insert(reference.session_id, thread);
            }
        }
        // All chats of a session, also those that know it by another of its names.
        let mut chats: HashMap<&String, Vec<&String>> = HashMap::new();
        for (name, of_name) in &local {
            let owner = owners.get(name).unwrap_or(name);
            chats.entry(owner).or_default().extend(of_name);
        }
        for (name, copy) in &copies {
            let owner = owners.get(name).unwrap_or(name);
            chats.entry(owner).or_default().push(&copy.thread_id);
        }
        let rows = one_row_per_session(sessions, &owners);
        let earlier = earlier_names(&rows, &owners);
        Ok(rows
            .into_iter()
            .map(|session| {
                let own = local.get(&session.id).map(|chats| &chats[0]);
                let copy = copies.get(&session.id);
                let owner = owners.get(&session.id).unwrap_or(&session.id);
                let mut others = chats.remove(owner).unwrap_or_default();
                others.sort();
                others.dedup();
                let thread_id = own.or(copy.map(|thread| &thread.thread_id));
                let thread_id = thread_id.or(others.first().copied()).cloned();
                others.retain(|chat| Some(*chat) != thread_id.as_ref());
                let of_thread = own.and_then(|id| self.store.get_thread(id).ok().flatten());
                // No list has a chat whose messages are all in a newer one.
                let copied = of_thread
                    .as_ref()
                    .filter(|t| t.part == Some(ChatPart::Same));
                let same_as = copied.and_then(|thread| thread.main_id.clone());
                let computer = of_thread.and_then(|thread| thread.computer);
                let computer = computer.or_else(|| Some(there.get(&session.id)?.0.clone()));
                let place = if computer.is_some() {
                    "computer"
                } else if own.is_some() || here.contains_key(&session.id) {
                    "this_computer"
                } else {
                    place_word(session.place)
                };
                // The person may have given the chat another name.
                let title = copy.filter(|_| own.is_none()).map(|thread| &thread.title);
                serde_json::json!({
                    "id": session.id,
                    "title": title.unwrap_or(&session.title),
                    "place": place,
                    // The connected computer that has it.
                    "computer": computer,
                    "state": state_word(session.state),
                    "online": session.online,
                    "repository": session.repository,
                    "branch": session.branch,
                    "detail": session.detail,
                    "last_event_at": session.last_event_at,
                    "url": claude_cloud::address(&session.id),
                    "thread_id": thread_id,
                    // More chats with the same session: copies of its messages, or conversations
                    // that were begun in it before.
                    "others": others,
                    "earlier": earlier.contains(&session.id),
                    // The chat that has all of it, and the pin.
                    "same_as": same_as,
                    // Of one without a chat. Else the chat is pinned.
                    "pinned_at": pinned.get(owner),
                    "readable": session.place == Place::Cloud || thread_id.is_some(),
                })
            })
            .collect())
    }
}

/// A session gets a new name whenever it is opened to other devices, and Claude lists all of them.
/// Where Mirk knows whose they are (`owners`, by name), only the one that is still in use stays.
fn one_row_per_session(
    sessions: Vec<CloudSession>,
    owners: &HashMap<String, String>,
) -> Vec<CloudSession> {
    let rank = |s: &CloudSession| (s.state != CloudState::Archived, s.online);
    let mut best: HashMap<&str, (&str, (bool, bool))> = HashMap::new();
    for session in &sessions {
        if let Some(owner) = owners.get(&session.id) {
            let this = (session.id.as_str(), rank(session));
            let best = best.entry(owner).or_insert(this);
            // The newest one comes first.
            if this.1 > best.1 {
                *best = this;
            }
        }
    }
    let kept: HashSet<String> = best.values().map(|(id, _)| id.to_string()).collect();
    let mut rows = sessions;
    rows.retain(|s| kept.contains(&s.id) || !owners.contains_key(&s.id));
    rows
}

/// Of a computer that is not connected nobody can tell which names are one session. An offline one
/// with the title of a connected or a newer one is most likely an earlier name of that. Two sessions
/// can have the same title too, so these are only set apart, not left out. Returns their ids.
fn earlier_names(rows: &[CloudSession], owners: &HashMap<String, String>) -> HashSet<String> {
    let alike = |s: &CloudSession| (s.title.clone(), s.repository.clone(), s.branch.clone());
    let is_unknown = |s: &&CloudSession| {
        s.place == Place::Computer
            && s.state != CloudState::Archived
            && s.title != claude_cloud::UNTITLED
            && !owners.contains_key(&s.id)
    };
    let mut now = HashMap::new();
    for session in rows.iter().filter(is_unknown) {
        // The newest one comes first.
        let best = now.entry(alike(session)).or_insert(session);
        if session.online && !best.online {
            *best = session;
        }
    }
    let unknown = rows.iter().filter(is_unknown);
    unknown
        .filter(|s| !s.online && now[&alike(s)].id != s.id)
        .map(|s| s.id.clone())
        .collect()
}

fn tool_json(
    kind: AgentKind,
    state: &str,
    message: Option<&str>,
    checked_at: Option<&str>,
    sessions: &[serde_json::Value],
) -> serde_json::Value {
    serde_json::json!({
        "kind": kind, "state": state, "message": message, "checked_at": checked_at,
        "sessions": sessions,
    })
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    refresh: Option<String>,
}

pub(crate) async fn list_handler(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> axum::response::Response {
    let Some(known_tools) = state.tools().await else {
        // `ProvidersUpdated` tells the page when the tools are known.
        let tools = AgentKind::ALL.map(|kind| tool_json(kind, "loading", None, None, &[]));
        return Json(serde_json::json!({ "tools": tools })).into_response();
    };
    let claude = match claude_in(&known_tools) {
        Err(why) => {
            // Maybe it is another account the next time.
            *state.remote_sessions.known() = Known::default();
            tool_json(AgentKind::Claude, "setup", Some(&why), None, &[])
        }
        Ok(program) => {
            let forced = query.refresh.is_some_and(|wish| wish != "0");
            if forced {
                state.remote_sessions.known().tell = true;
            }
            let pause = if forced { Duration::ZERO } else { PAUSE };
            state.check_remote_sessions(program, pause, forced);
            let rows = match state.remote_rows() {
                Ok(rows) => rows,
                Err(err) => return internal_error("Reading the remote chats", &err),
            };
            let known = state.remote_sessions.known();
            let word = match &known.error {
                Some(CloudError::NotSignedIn | CloudError::NotInstalled) => "setup",
                Some(_) => "error",
                None if known.listed => "ok",
                None => "loading",
            };
            let why = known.error.as_ref().map(ToString::to_string);
            let checked_at = known.checked_at.as_deref();
            tool_json(AgentKind::Claude, word, why.as_deref(), checked_at, &rows)
        }
    };
    // Neither can be asked for the person's sessions. Chats with them are in the list of threads.
    let codex = match missing(&known_tools, ProviderId::OpenAiCodex) {
        Some(why) => tool_json(AgentKind::Codex, "setup", Some(&why), None, &[]),
        None => {
            let none = "No Codex cloud chats are known here. Add one by its link in Providers.";
            let has_chats = state.store.has_remote_codex_chat().unwrap_or(false);
            let message = (!has_chats).then_some(none);
            tool_json(AgentKind::Codex, "ok", message, None, &[])
        }
    };
    let antigravity = match missing(&known_tools, ProviderId::Antigravity) {
        Some(why) => tool_json(AgentKind::Antigravity, "setup", Some(&why), None, &[]),
        None => {
            let why = "Antigravity shows its cloud chats only in its own app. Chats of this \
                       computer are in Local.";
            tool_json(AgentKind::Antigravity, "ok", Some(why), None, &[])
        }
    };
    Json(serde_json::json!({ "tools": [claude, codex, antigravity] })).into_response()
}

// ---------------------------------------------------------------------------------------------
// The chat of a session

/// The same message, as far as Claude's transcript keeps its form. Secrets are blacked out there.
fn same_text(in_session: &str, written: &str) -> bool {
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (there, here) = (words(in_session), words(&redact_sensitive_text(written)));
    // Claude can add something of its own around it. Short texts are in many others by chance.
    there == here || (here.chars().count() >= 40 && there.contains(&here))
}

/// Gives the messages of the session that Mirk has sent their ids in the chat. Returns the ones that
/// may still arrive.
fn find_sent(
    sent: &[String],
    chat: &[ChatMessageRecord],
    keys: &HashMap<String, String>,
    session: &mut [ImportedMessageInput],
) -> Vec<String> {
    let time = |text: &str| chrono::DateTime::parse_from_rfc3339(text).ok();
    // The last one first: once it is there, one before it that is not there never arrived. It must
    // not take the place of a later message with the same words.
    let (mut end, mut found_later) = (session.len(), false);
    let mut open = Vec::new();
    for id in sent.iter().rev() {
        if let Some((key, _)) = keys.iter().find(|(_, known)| *known == id) {
            end = session[..end]
                .iter()
                .position(|m| m.key == *key)
                .unwrap_or(end);
            found_later = true;
            continue;
        }
        // It may be deleted.
        let Some(own) = chat.iter().find(|m| m.message_id == *id) else {
            continue;
        };
        let distance = |m: &ImportedMessageInput| {
            let there = m.created_at.as_deref().and_then(time);
            let both = there.zip(time(&own.created_at));
            both.map_or(i64::MAX, |(a, b)| (a - b).num_milliseconds().abs())
        };
        let same = session[..end].iter().enumerate().filter(|(_, m)| {
            m.role == "user" && !keys.contains_key(&m.key) && same_text(&m.content, &own.content)
        });
        if let Some((at, _)) = same.min_by_key(|(_, m)| distance(m)) {
            session[at].message_id.clone_from(id);
            (end, found_later) = (at, true);
        } else if !found_later {
            open.push(id.clone());
        }
    }
    open.reverse();
    open
}

impl AppState {
    fn remote_reference(&self, thread_id: &str) -> Result<Option<(CloudThread, Reference)>> {
        let record = self.store.get_cloud_thread(thread_id)?;
        Ok(record.and_then(|record| {
            let reference = Reference::of(&record)?;
            Some((record, reference))
        }))
    }

    /// Changes what is noted of a remote chat. `None`: the chat is gone.
    fn change_remote_record(
        &self,
        thread_id: &str,
        change: impl FnOnce(&mut CloudThread, &mut Reference),
    ) -> Result<Option<()>> {
        let _one = self.cloud_records();
        let Some((mut record, mut reference)) = self.remote_reference(thread_id)? else {
            return Ok(None);
        };
        change(&mut record, &mut reference);
        record.reference = reference.json();
        self.store.save_cloud_thread(&record)?;
        Ok(Some(()))
    }

    /// Brings the chat up to date with the session. `None`: the chat is gone.
    async fn merge_remote(
        &self,
        thread_id: &str,
        turns: Vec<ImportedTurn>,
    ) -> Result<Option<RemoteMerge>> {
        let (state, id) = (self.clone(), thread_id.to_string());
        // A long conversation takes a while.
        tokio::task::spawn_blocking(move || state.merge_remote_now(&id, turns)).await?
    }

    fn merge_remote_now(
        &self,
        thread_id: &str,
        turns: Vec<ImportedTurn>,
    ) -> Result<Option<RemoteMerge>> {
        let _one = self.cloud_records();
        let Some((_, mut reference)) = self.remote_reference(thread_id)? else {
            return Ok(None);
        };
        let mut messages: Vec<_> = turns
            .into_iter()
            .filter_map(|turn| {
                Some(ImportedMessageInput {
                    message_id: new_id("m"),
                    key: turn.key?,
                    role: turn.role,
                    content: turn.content,
                    model_name: turn.model_hint.or_else(|| Some(CLAUDE.name.into())),
                    created_at: turn.timestamp.as_deref().and_then(normalize_timestamp),
                })
            })
            .collect();
        let sent = reference.sent.len();
        if sent > 0 {
            let keys = self.store.message_keys(thread_id)?;
            let chat = self.store.list_messages(thread_id)?;
            reference.sent = find_sent(&reference.sent, &chat, &keys, &mut messages);
        }
        let reason = "Imported from claude.ai";
        let merged = self
            .store
            .merge_remote_messages(thread_id, reason, &messages)?;
        let was_gone = std::mem::take(&mut reference.gone);
        if was_gone || reference.sent.len() != sent {
            self.store
                .set_cloud_reference(thread_id, &reference.json())?;
        }
        Ok(merged)
    }

    /// The chats of a repository belong to its project, if there is one.
    fn folder_of_remote(&self, session: &CloudSession) -> Result<String> {
        let name = session.repository.as_deref().unwrap_or_default();
        let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
        if name.is_empty() {
            return Ok(CLAUDE.name.into());
        }
        let known = self.store.list_project_folders()?.into_iter();
        let mut known = known.map(|folder| folder.folder_name);
        let same = known.find(|known| known.to_lowercase() == name.to_lowercase());
        Ok(same.unwrap_or_else(|| name.to_string()))
    }

    fn note_gone(&self, thread_id: &str) {
        let noted = self.change_remote_record(thread_id, |_, reference| reference.gone = true);
        if let Err(err) = noted {
            warn!("noting that a remote session is gone failed: {err}");
        }
    }

    /// Now that the session itself has a chat, one that never got any of its messages is no use.
    pub(crate) fn remove_empty_copy(&self, id: &str) -> Result<()> {
        if let Some(copy) = self.store.remote_chat_of(id)? {
            self.store.forget_empty_thread(&copy)?;
        }
        Ok(())
    }

    /// The same for all sessions that have got a chat meanwhile, and for those that Claude no longer
    /// has: `sessions` is its list, if there is a new one. A copy that is open stays for now.
    fn remove_empty_copies(&self, sessions: Option<&[CloudSession]>) -> Result<()> {
        let own = self.store.threads_by_remote_name("claude")?;
        let listed: Option<HashSet<&str>> =
            sessions.map(|all| all.iter().map(|s| s.id.as_str()).collect());
        for record in self.store.cloud_threads_of(CLAUDE_REMOTE)? {
            let (Some(reference), Some(copy)) = (
                Reference::of(&record),
                self.store.get_thread(&record.thread_id)?,
            ) else {
                continue;
            };
            let id = reference.session_id.as_str();
            let is_gone = listed.as_ref().is_some_and(|listed| !listed.contains(id));
            if (is_gone || own.contains_key(id))
                && !self.remote_sessions.is_open(&copy.thread_id)
                && self.store.forget_empty_thread(&copy.thread_id)?
            {
                self.tell_chat_changed(&copy);
            }
        }
        Ok(())
    }

    /// The chat of a session that is on this computer, but had none: its transcript is read now.
    async fn import_session_here(&self, id: &str) -> Result<Option<String>> {
        let Some(own_id) = self.sessions_without_chat()?.remove(id) else {
            return Ok(None);
        };
        let state = self.clone();
        let import = move || {
            let thread_id = state.import_opened_session(AgentKind::Claude, &own_id);
            state.sessions_here();
            thread_id
        };
        Ok(tokio::task::spawn_blocking(import).await.ok().flatten())
    }

    async fn open_remote_session(
        &self,
        id: &str,
    ) -> Result<Result<String, axum::response::Response>> {
        // The chat that has the session itself comes before a copy.
        let own = self.chats_by_remote_name()?.remove(id);
        let own = own.and_then(|chats| chats.into_iter().next());
        let own = match own {
            Some(own) => Some(own),
            None => self.import_session_here(id).await?,
        };
        if let Some(thread_id) = own {
            self.remove_empty_copy(id)?;
            return Ok(Ok(thread_id));
        }
        let is_there = self.remote_sessions.session(id);
        if is_there.is_none_or(|session| session.place == Place::Computer) {
            // On a connected computer it goes on in Mirk itself, with all that Mirk does.
            if let Some((host, session)) = self.session_there(id).await {
                return self.open_session_there(&host, &session).await;
            }
        }
        if let Some(thread_id) = self.store.remote_chat_of(id)? {
            return Ok(Ok(thread_id));
        }
        let program = match self.claude_program().await {
            Ok(program) => program,
            Err(why) => return Ok(Err(json_error(StatusCode::SERVICE_UNAVAILABLE, &why))),
        };
        let remote = &self.remote_sessions;
        if remote.session(id).is_none() {
            self.fetch_remote_sessions(program.clone(), true).await;
            // This has also looked at what runs here.
            if let Some(thread_id) = self.import_session_here(id).await? {
                return Ok(Ok(thread_id));
            }
        }
        let Some(session) = remote.session(id) else {
            let error = remote.known().error.clone().unwrap_or(CloudError::Gone);
            return Ok(Err(refusal(&error)));
        };
        if self.sessions_without_chat()?.contains_key(id) {
            // An empty copy would look like a session of another computer.
            return Ok(Err(json_error(StatusCode::CONFLICT, NOTHING_HERE)));
        }
        let turns = match session.place {
            Place::Computer => Vec::new(),
            Place::Cloud => match claude_cloud::messages(&program, id).await {
                Ok(turns) => turns,
                // Without its messages the chat would look like an empty session.
                Err(error) => return Ok(Err(refusal(&error))),
            },
        };
        let reference = Reference {
            session_id: id.to_string(),
            title: session.title.clone(),
            ..Default::default()
        };
        let thread_id = self.store.open_remote_chat(&NewRemoteChat {
            thread_id: &new_id("th"),
            session_id: id,
            folder: &self.folder_of_remote(&session)?,
            title: &session.title,
            reference: &reference.json(),
            url: &claude_cloud::address(id),
        })?;
        self.merge_remote(&thread_id, turns).await?;
        remote.note_read(&thread_id, Some(session));
        Ok(Ok(thread_id))
    }
}

/// How Mirk names a session of the list.
pub(crate) fn session_id_of(name: &str) -> Option<String> {
    let full = format!("session_{name}");
    let id = claude_cloud::bare_id(name).or_else(|| claude_cloud::bare_id(&full));
    id.map(str::to_string)
}

pub(crate) fn not_a_session() -> axum::response::Response {
    json_error(StatusCode::BAD_REQUEST, "This is not a Claude session.")
}

#[derive(Deserialize)]
pub(crate) struct OpenBody {
    id: String,
}

pub(crate) async fn open_handler(
    State(state): State<AppState>,
    Json(body): Json<OpenBody>,
) -> axum::response::Response {
    let Some(id) = session_id_of(&body.id) else {
        return not_a_session();
    };
    // It goes on when the page is closed or reloaded meanwhile.
    let work = tokio::spawn(async move {
        let lock = state.remote_sessions.lock_of(&id);
        let _one = lock.lock().await;
        let opened = state.open_remote_session(&id).await;
        if let Ok(Ok(thread_id)) = &opened {
            state.remote_sessions.note_open(thread_id);
            state.tell_remote_sessions_changed();
        }
        opened
    });
    match work.await {
        Ok(Ok(Ok(thread_id))) => {
            Json(serde_json::json!({ "thread_id": thread_id })).into_response()
        }
        Ok(Ok(Err(refused))) => refused,
        Ok(Err(err)) => internal_error("Opening the remote session", &err),
        Err(err) => internal_error("Opening the remote session", &err),
    }
}

pub(crate) async fn refresh_handler(
    State(state): State<AppState>,
    AxumPath(thread_id): AxumPath<String>,
) -> axum::response::Response {
    let not_found = || json_error(StatusCode::NOT_FOUND, "Thread not found");
    let thread = match state.store.get_thread(&thread_id) {
        Ok(Some(thread)) => thread,
        Ok(None) => return not_found(),
        Err(err) => return internal_error("Reading the chat", &err),
    };
    let id = match state.remote_reference(&thread_id) {
        Ok(Some((_, reference))) if is_claude(&thread) => reference.session_id,
        Ok(_) => {
            let why = "This chat does not belong to a remote session.";
            return json_error(StatusCode::CONFLICT, why);
        }
        Err(err) => return internal_error("Reading the chat", &err),
    };
    let answer = |added: usize| {
        let word = state_word(state.remote_sessions.state_of(&id));
        Json(serde_json::json!({ "added": added, "state": word })).into_response()
    };
    state.remote_sessions.note_open(&thread_id);
    // A model of this computer goes on with the chat.
    if thread.handoff_from.is_some() && is_gone(&state, &thread) {
        return gone("gone", GONE);
    }
    let lock = state.remote_sessions.lock_of(&id);
    // Somebody reads the messages already: another page, or the message that waits for its answer.
    let Ok(_one) = lock.try_lock() else {
        return answer(0);
    };
    let record = state.store.get_cloud_thread(&thread_id);
    if record.is_ok_and(|record| record.is_some_and(|r| r.run_id.is_some())) {
        return answer(0);
    }
    let program = match state.claude_program().await {
        Ok(program) => program,
        Err(why) => return json_error(StatusCode::SERVICE_UNAVAILABLE, &why),
    };
    let remote = &state.remote_sessions;
    let session = remote.session(&id);
    let mut added = 0;
    // Of a session on a computer Claude gives only a recent part or nothing, which would look like
    // the whole conversation.
    let readable = session.as_ref().is_none_or(|s| s.place == Place::Cloud);
    if readable && !remote.is_up_to_date(&thread_id, session.as_ref()) {
        let turns = match claude_cloud::messages(&program, &id).await {
            Ok(turns) => turns,
            Err(CloudError::Gone) => {
                state.note_gone(&thread_id);
                return gone("gone", GONE);
            }
            Err(error) => return refusal(&error),
        };
        added = match state.merge_remote(&thread_id, turns).await {
            Ok(Some(done)) => done.added + done.changed,
            Ok(None) => return not_found(),
            Err(err) => return internal_error("Saving the messages", &err),
        };
        remote.note_read(&thread_id, session);
    }
    if added > 0 {
        state.tell_chat_changed(&thread);
    }
    let busy = added > 0 || remote.state_of(&id) == CloudState::Working;
    let pause = if busy { BUSY_PAUSE } else { OPEN_PAUSE };
    state.check_remote_sessions(program, pause, false);
    answer(added)
}

// ---------------------------------------------------------------------------------------------
// Sending

/// How the wait for an answer ends.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// The text of this message, with its name in the session.
    Answer(String, String),
    Note(String),
    Failed(CloudError),
}

/// What Mirk sees of a session while it waits.
struct Look {
    state: CloudState,
    /// For how long the session has not been working.
    still: Duration,
    /// Its state has changed since the first look, so it is no longer the one from before the
    /// message: the list needs a moment, and a sleeping session even longer.
    woke: bool,
    /// The answer has not grown since the look before.
    same: bool,
}

/// Whether the wait is over. `new`: what the session has got since the message was sent.
fn end_of(new: &[ImportedTurn], prompt: &str, look: &Look) -> Option<End> {
    let Look { state, still, .. } = *look;
    if state == CloudState::Working {
        return None;
    }
    let answer = |turns: &[ImportedTurn]| {
        let last = turns.iter().rev().find(|turn| turn.role == "assistant")?;
        Some(End::Answer(last.key.clone()?, last.content.clone()))
    };
    if look.woke || look.same {
        if let Some(end) = after(new, prompt).and_then(answer) {
            return Some(end);
        }
    }
    // Before it wakes up, the session still shows the question that this message may answer.
    let limit = if look.woke {
        QUESTION_LIMIT
    } else {
        WAKE_LIMIT
    };
    if state == CloudState::NeedsYou && still >= limit {
        return Some(End::Note(NEEDS_YOU.into()));
    }
    // Claude may have the message in another form, so that Mirk does not find it.
    (still >= WAKE_LIMIT).then(|| answer(new).unwrap_or_else(|| End::Note(NO_TEXT.into())))
}

/// What came after the message, if it is there.
fn after<'a>(new: &'a [ImportedTurn], prompt: &str) -> Option<&'a [ImportedTurn]> {
    let is_it = |turn: &ImportedTurn| turn.role == "user" && same_text(&turn.content, prompt);
    let place = new.iter().position(is_it)?;
    Some(&new[place + 1..])
}

fn draft_of(turns: &[ImportedTurn]) -> String {
    let texts = turns.iter().filter(|turn| turn.role == "assistant");
    let texts: Vec<_> = texts.map(|turn| turn.content.trim()).collect();
    texts.join("\n\n")
}

impl AppState {
    /// Waits until Claude has answered. Nothing is written into the chat meanwhile: the answer is
    /// shown while it grows. `known`: the messages that were there before.
    async fn wait_for_remote_answer(
        &self,
        thread: &ChatThreadSummary,
        task_id: &str,
        id: &str,
        prompt: &str,
        known: &HashMap<String, String>,
    ) -> (Vec<ImportedTurn>, End) {
        let started = Instant::now();
        let (mut still, mut trouble): (Option<Instant>, Option<Instant>) = (None, None);
        let (mut turns, mut shown) = (Vec::new(), String::new());
        // When the answer has grown the last time.
        let mut grown = started;
        // When the list was asked for the last time, and what the answer was then.
        let mut listed: Option<(Instant, String)> = None;
        let (mut first, mut woke) = (None, false);
        while started.elapsed() < WAIT_LIMIT {
            let pause = if started.elapsed() < FIRST_MINUTE {
                3
            } else {
                10
            };
            tokio::time::sleep(Duration::from_secs(pause)).await;
            let program = match self.claude_program().await {
                Ok(program) => program,
                Err(why) => {
                    let why = format!("{why} Mirk no longer waits for the answer.");
                    return (turns, End::Note(why));
                }
            };
            // First the state: an answer that is read after it is complete. The list can be long, so
            // it is asked for less often than the messages, but always when there is a new text.
            let is_due =
                |(at, text): &(Instant, String)| at.elapsed() >= BUSY_PAUSE || *text != shown;
            let is_fresh = listed.as_ref().is_none_or(is_due);
            if is_fresh {
                self.fetch_remote_sessions(program.clone(), false).await;
                listed = Some((Instant::now(), shown.clone()));
            }
            let is_known = self.remote_sessions.known().error.is_none();
            turns = match claude_cloud::messages(&program, id).await {
                Ok(turns) => turns,
                Err(error) => {
                    let since = trouble.get_or_insert_with(Instant::now);
                    let passes = matches!(error, CloudError::Failed(_));
                    if passes && since.elapsed() < TROUBLE_LIMIT {
                        continue;
                    }
                    return (turns, End::Failed(error));
                }
            };
            trouble = None;
            let is_new = |turn: &&ImportedTurn| {
                let key = turn.key.as_ref();
                key.is_some_and(|key| !known.contains_key(key))
            };
            let new: Vec<_> = turns.iter().filter(is_new).cloned().collect();
            let draft = after(&new, prompt).map(draft_of).unwrap_or_default();
            let same = draft == shown;
            if !same {
                show_draft(self, thread, &CLAUDE, task_id, &draft);
                shown = draft;
                grown = Instant::now();
            }
            let mut look = Look {
                state: CloudState::Idle,
                still: Duration::ZERO,
                woke,
                same,
            };
            if !is_known {
                still = None;
                // Without the list, an answer that has long not grown is the answer.
                if grown.elapsed() < WAKE_LIMIT {
                    continue;
                }
            } else if is_fresh {
                look.state = self.remote_sessions.state_of(id);
                woke |= look.state == CloudState::Working
                    || look.state != *first.get_or_insert(look.state);
                look.woke = woke;
                if look.state == CloudState::Working {
                    still = None;
                    continue;
                }
                look.still = still.get_or_insert_with(Instant::now).elapsed();
            } else {
                continue;
            }
            if let Some(end) = end_of(&new, prompt, &look) {
                return (turns, end);
            }
        }
        (turns, End::Note(TOO_LONG.into()))
    }

    /// Ends the wait for an answer. `false`: somebody else has ended it.
    fn end_remote_run(&self, thread_id: &str, run_id: &str, not_sent: bool) -> bool {
        let _one = self.cloud_records();
        let Ok(Some((_, mut reference))) = self.remote_reference(thread_id) else {
            return false;
        };
        reference.sending = false;
        if not_sent {
            reference.sent.pop();
        }
        let ended = self
            .store
            .finish_cloud_run(thread_id, run_id, &reference.json());
        ended.unwrap_or(false)
    }
}

/// One message to a session that runs elsewhere. It is already saved in the chat.
pub(crate) async fn run_message(
    state: AppState,
    thread: ChatThreadSummary,
    task_id: String,
    prompt: String,
) -> axum::response::Response {
    let refuse = |status: StatusCode, why: &str| {
        reject_chat_turn(&state, &thread, &task_id, &prompt, status, why)
    };
    let thread_id = &thread.thread_id;
    let refuse_error = |error: &CloudError, gone_text: &str| {
        if *error != CloudError::Gone {
            return refuse(status_of(error), &error.to_string());
        }
        state.note_gone(thread_id);
        let refused = refuse(StatusCode::NOT_FOUND, gone_text);
        match refused.status() {
            StatusCode::NOT_FOUND => gone("failed", gone_text),
            _ => refused,
        }
    };
    let id = match state.remote_reference(thread_id) {
        Ok(Some((_, reference))) => reference.session_id,
        Ok(None) => {
            let why = "This chat no longer knows its session. Open it again from the Remote list.";
            return refuse(StatusCode::NOT_FOUND, why);
        }
        Err(err) => return internal_error("Reading the remote chat", &err),
    };
    let program = match state.claude_program().await {
        Ok(program) => program,
        Err(why) => return refuse(StatusCode::SERVICE_UNAVAILABLE, &why),
    };
    if let Err(err) = cloud::begin(&state, &thread, &task_id, EngineId::ClaudeCode) {
        return internal_error("Starting the message", &err);
    }
    show(&state, &thread, &CLAUDE, "thinking", "Sending to Claude");
    if let Err(err) = state.wait_for_free_chat(thread_id).await {
        return refuse(StatusCode::CONFLICT, &err.to_string());
    }
    let lock = state.remote_sessions.lock_of(&id);
    let one = lock.lock().await;
    if state.remote_sessions.session(&id).is_none() {
        state.fetch_remote_sessions(program.clone(), true).await;
    }
    // Whatever comes from now on has to be read by the next look at the chat.
    state.remote_sessions.note_read(thread_id, None);
    let session = state.remote_sessions.session(&id);
    let on_computer = session.is_some_and(|s| s.place == Place::Computer);
    if !on_computer {
        // What was written elsewhere comes before this message. It also shows which messages are new
        // afterwards.
        let turns = match claude_cloud::messages(&program, &id).await {
            Ok(turns) => turns,
            Err(error) => return refuse_error(&error, GONE_NOT_SENT),
        };
        if let Err(err) = state.merge_remote(thread_id, turns).await {
            return internal_error("Saving the messages", &err);
        }
    }
    let known = match state.store.message_keys(thread_id) {
        Ok(known) => known,
        Err(err) => return internal_error("Reading the chat", &err),
    };
    // Before sending: when Mirk is closed now, it knows afterwards that the message may be there.
    let noted = state.change_remote_record(thread_id, |record, reference| {
        record.run_id = Some(task_id.clone());
        record.task_id = Some(task_id.clone());
        reference.sent.push(format!("user-{task_id}"));
        reference.sending = true;
    });
    match noted {
        Ok(Some(())) => {}
        Ok(None) => return refuse(StatusCode::NOT_FOUND, "This chat was deleted."),
        Err(err) => return internal_error("Noting the message", &err),
    }
    // From here on the chat is only read by the page after the wait.
    drop(one);
    let was_stopped = || refuse(StatusCode::CONFLICT, "This message was stopped.");
    if let Err(error) = claude_cloud::send(&program, &id, &prompt).await {
        if !state.end_remote_run(thread_id, &task_id, error.was_not_sent()) {
            return was_stopped();
        }
        return refuse_error(&error, GONE_NOT_SENT);
    }
    let sent = state.change_remote_record(thread_id, |_, reference| reference.sending = false);
    if let Err(err) = sent {
        warn!("noting a sent message failed: {err}");
    }
    let (turns, end) = if on_computer {
        state.check_remote_sessions(program, Duration::ZERO, false);
        (Vec::new(), End::Note(SENT_TO_COMPUTER.into()))
    } else {
        show(
            &state,
            &thread,
            &CLAUDE,
            "working",
            "Claude has the message",
        );
        let mut closing = state.shutdown_tx.subscribe();
        tokio::select! {
            done = state.wait_for_remote_answer(&thread, &task_id, &id, &prompt, &known) => done,
            // Nobody has to wait for this at the end of Mirk.
            _ = closing.wait_for(|stop| *stop) => (Vec::new(), End::Note(CLOSED.into())),
        }
    };
    if !state.end_remote_run(thread_id, &task_id, false) {
        return was_stopped();
    }
    if let Err(err) = state.merge_remote(thread_id, turns).await {
        return internal_error("Saving the messages", &err);
    }
    let (key, text) = match end {
        End::Answer(key, text) => (Some(key), text),
        End::Note(text) => (None, text),
        End::Failed(error) => {
            if error == CloudError::Gone {
                return refuse_error(&error, GONE);
            }
            let why = format!(
                "{error} Claude has your message, so do not send it again. The answer appears \
                 here once it can be read."
            );
            return refuse(StatusCode::BAD_GATEWAY, &why);
        }
    };
    let text = redact_sensitive_text(&text);
    cloud::finish(&state, &thread, task_id, &prompt, &CLAUDE, text, key)
}

/// Notes in the chat that Mirk no longer waits. Claude itself goes on.
pub(crate) fn stop(state: &AppState, record: &CloudThread, chat_goes_away: bool) {
    let Some(run_id) = &record.run_id else { return };
    let sending = Reference::of(record).is_some_and(|reference| reference.sending);
    if !state.end_remote_run(&record.thread_id, run_id, false) || chat_goes_away {
        return;
    }
    let text = if sending { STOPPED_SENDING } else { STOPPED };
    let note = cloud::reply_message(&record.thread_id, new_id("m"), &CLAUDE, text.into());
    if let Err(err) = state.store.append_message(&note) {
        warn!("saving a note in a remote chat failed: {err}");
    }
}

/// Mirk was closed while it waited. The answer is still in the session, so the next look at the chat
/// brings it; the recovery of the interrupted turn has told the person.
pub(crate) fn settle(state: &AppState, record: &CloudThread) {
    if let Some(run_id) = &record.run_id {
        state.end_remote_run(&record.thread_id, run_id, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(role: &str, key: &str, text: &str) -> ImportedTurn {
        ImportedTurn {
            role: role.into(),
            content: text.into(),
            model_hint: None,
            tool_actions: Vec::new(),
            timestamp: None,
            key: Some(key.into()),
        }
    }

    #[test]
    fn the_wait_ends_with_an_answer_or_a_reason() {
        let answer = |key: &str, text: &str| Some(End::Answer(key.into(), text.into()));
        let look = |state, seconds, woke, same| Look {
            state,
            still: Duration::from_secs(seconds),
            woke,
            same,
        };
        let end = |new: &[ImportedTurn], state, seconds| {
            end_of(new, "Fix it", &look(state, seconds, true, false))
        };
        let other = turn("assistant", "a0", "To the phone");
        let ours = turn("user", "u1", " Fix\nit");
        let first = turn("assistant", "a1", "I look.");
        let last = turn("assistant", "a2", "Done.");
        let all = [other.clone(), ours.clone(), first, last];
        assert_eq!(end(&all, CloudState::Working, 900), None);
        assert_eq!(end(&all, CloudState::Idle, 0), answer("a2", "Done."));
        assert_eq!(end(&all, CloudState::NeedsYou, 0), answer("a2", "Done."));
        // The list may not know yet that the session works, so the text must have stopped growing.
        let asleep = |state, seconds, same| {
            let look = look(state, seconds, false, same);
            end_of(&all[..3], "Fix it", &look)
        };
        assert_eq!(asleep(CloudState::Idle, 3, false), None);
        assert_eq!(asleep(CloudState::Idle, 3, true), answer("a1", "I look."));
        // The answer to somebody else is not ours, and a session needs a while to wake up.
        for new in [&[][..], &all[..1], &all[..2]] {
            assert_eq!(end(new, CloudState::Idle, 100), None);
        }
        let question = Some(End::Note(NEEDS_YOU.into()));
        assert_eq!(end(&all[..2], CloudState::NeedsYou, 0), None);
        assert_eq!(end(&all[..2], CloudState::NeedsYou, 20), question);
        // The question from before the message is no reason, unless nothing happens at all.
        let old = |seconds| {
            let look = look(CloudState::NeedsYou, seconds, false, true);
            end_of(&all[..2], "Fix it", &look)
        };
        assert_eq!((old(20), old(130)), (None, question));
        let silent = Some(End::Note(NO_TEXT.into()));
        assert_eq!(end(&[ours], CloudState::Idle, 130), silent);
        assert_eq!(end(&[], CloudState::Archived, 130), silent);
        // Claude has the message in a form that Mirk does not know.
        let changed = [turn("user", "u1", "<x>Fix it</x>"), other];
        assert_eq!(end(&changed, CloudState::Idle, 0), None);
        assert_eq!(
            end(&changed, CloudState::Idle, 130),
            answer("a0", "To the phone")
        );
    }

    #[test]
    fn the_names_of_one_session_are_one_row_and_likely_ones_are_set_apart() {
        let listed = |id: &str, title: &str, online: bool| CloudSession {
            id: id.into(),
            title: title.into(),
            place: Place::Computer,
            state: CloudState::Idle,
            online,
            repository: Some("me/app".into()),
            branch: None,
            detail: None,
            last_event_at: String::new(),
            updated_at: None,
        };
        let earlier = |rows: &[CloudSession], owners: &[(&str, &str)]| {
            let owners = owners.iter().map(|(a, b)| (a.to_string(), b.to_string()));
            let owners = owners.collect();
            let rows = one_row_per_session(rows.to_vec(), &owners);
            let earlier = earlier_names(&rows, &owners);
            let ids = rows.into_iter().map(|s| s.id);
            let (mut now, mut before): (Vec<_>, Vec<_>) = ids.partition(|id| !earlier.contains(id));
            now.sort();
            before.sort();
            (now.join(" "), before.join(" "))
        };
        let shop = [
            listed("A", "Shop", false),
            listed("B", "Shop", true),
            listed("C", "Shop", false),
        ];
        let is = |now: &str, before: &str| (now.to_string(), before.to_string());
        // Once Mirk knows whose names they are, no other row stays.
        assert_eq!(
            earlier(&shop, &[("A", "s"), ("B", "s"), ("C", "s")]),
            is("B", "")
        );
        assert_eq!(
            earlier(&shop, &[("A", "s"), ("B", "s"), ("C", "t")]),
            is("B C", "")
        );
        assert_eq!(earlier(&shop, &[]), is("B", "A C"));
        assert_eq!(
            earlier(&[shop[0].clone(), shop[2].clone()], &[]),
            is("A", "C")
        );

        // What works now is always a session of its own, and so is one that differs in anything.
        let mut other = [listed("A", "Shop", true), listed("B", "Shop", true)];
        assert_eq!(earlier(&other, &[]), is("A B", ""));
        other[1].online = false;
        other[1].branch = Some("fix".into());
        assert_eq!(earlier(&other, &[]), is("A B", ""));
        let untitled = [
            listed("A", claude_cloud::UNTITLED, true),
            listed("B", claude_cloud::UNTITLED, false),
        ];
        assert_eq!(earlier(&untitled, &[]), is("A B", ""));
        let mut cloud = [listed("A", "Shop", true), listed("B", "Shop", false)];
        cloud[1].place = Place::Cloud;
        assert_eq!(earlier(&cloud, &[]), is("A B", ""));
    }

    #[test]
    fn a_message_that_never_arrived_takes_no_later_one() {
        let own = |id: &str, minute: u32| -> ChatMessageRecord {
            let time = format!("2027-01-01T10:{minute:02}:00+00:00");
            let record = serde_json::json!({"message_id": id, "thread_id": "t", "seq": 0,
                "role": "user", "content": "continue", "needs_approval": false,
                "created_at": time});
            serde_json::from_value(record).unwrap()
        };
        let there = |key: &str, minute: u32| ImportedMessageInput {
            message_id: format!("m-{key}"),
            key: key.into(),
            role: "user".into(),
            content: "continue".into(),
            model_name: None,
            created_at: Some(format!("2027-01-01T10:{minute:02}:01Z")),
        };
        let chat = [own("user-1", 1), own("user-2", 5)];
        let sent = ["user-1".to_string(), "user-2".to_string()];
        let find = |keys: &[(&str, &str)], mut session: Vec<ImportedMessageInput>| {
            let keys = keys.iter().map(|(k, id)| (k.to_string(), id.to_string()));
            let open = find_sent(&sent, &chat, &keys.collect(), &mut session);
            let ids: Vec<_> = session.into_iter().map(|m| m.message_id).collect();
            (ids, open)
        };
        let ids = |ids: &[&str]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(find(&[], vec![]), (ids(&[]), ids(&["user-1", "user-2"])));
        // Both, and one from the phone.
        let all = vec![there("a", 1), there("b", 3), there("c", 5)];
        assert_eq!(
            find(&[], all),
            (ids(&["user-1", "m-b", "user-2"]), ids(&[]))
        );
        // Only the second one was taken. The first one is given up, also later.
        assert_eq!(find(&[], vec![there("c", 5)]), (ids(&["user-2"]), ids(&[])));
        let later = vec![there("c", 5), there("d", 50)];
        let known = [("c", "user-2")];
        assert_eq!(find(&known, later), (ids(&["m-c", "m-d"]), ids(&[])));
    }

    #[test]
    fn messages_are_recognized_with_their_secrets_blacked_out() {
        assert!(same_text("Go on", " Go  on\n"));
        assert!(!same_text("Go on with it", "Go on"));
        let written =
            "Use the token ghp_abcdefghijklmnopqrstuvwxyz0123456789 for this push, please";
        assert!(same_text(&redact_sensitive_text(written), written));
        let long = "Please look at every test and tell me why it fails.";
        assert!(same_text(&format!("<note>x</note> {long}"), long));
    }

    #[test]
    fn records_are_read_only_when_they_name_a_session() {
        let record = |reference: &str| CloudThread {
            thread_id: "t".into(),
            engine: CLAUDE_REMOTE.into(),
            repo: None,
            reference: reference.into(),
            run_id: None,
            task_id: None,
            url: None,
        };
        // Everything but the id may be missing.
        let short = Reference::of(&record(r#"{"session_id":"A"}"#)).unwrap();
        assert!(short.sent.is_empty() && !short.sending);
        for wrong in ["", "{}", "[1]", r#"{"session_id":""}"#] {
            assert!(Reference::of(&record(wrong)).is_none(), "{wrong}");
        }
    }
}
