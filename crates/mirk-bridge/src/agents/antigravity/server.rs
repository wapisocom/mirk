//! The one long-lived `agy acp` that all Antigravity chats share: its start takes many seconds. It
//! starts with the first use, ends when nobody has used it for a while, and is replaced after a
//! crash.

use super::super::child::AgentChild;
use super::super::rpc::{Dialect, Incoming, Rpc, RpcError};
use super::super::{AgentError, AgentKind};
use super::approvals;
use crate::auth_detect::ANTIGRAVITY_MIN_VERSION;
use crate::model_discovery::parse_semver;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// An unused server costs memory and keeps an old version or an old sign-in alive.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// The program has more than 300 MB, which an antivirus program may read before it starts.
const START_LIMIT: Duration = Duration::from_secs(120);
const CLOSE_LIMIT: Duration = Duration::from_secs(10);

/// One place per program. The lock is held while a server starts, so that two chats never start two.
type Slot = tokio::sync::Mutex<Option<Arc<Server>>>;
static SLOTS: LazyLock<Mutex<HashMap<PathBuf, Arc<Slot>>>> = LazyLock::new(Mutex::default);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn too_old() -> AgentError {
    AgentError::TooOld(
        "This version of Antigravity is too old to run chats inside Mirk. Update Antigravity to use this."
            .to_string(),
    )
}

/// What a turn receives.
#[derive(Debug)]
pub(super) enum Message {
    Agent(Incoming),
    /// Everything that agy had sent before [`Session::mark`] is through.
    Mark,
}

struct Turn {
    messages: mpsc::UnboundedSender<Message>,
    /// The turn is over; the session is just being closed.
    leaving: bool,
}

/// Whoever holds the [`Arc`] keeps the server running.
pub(super) struct Server {
    pub(super) rpc: Rpc,
    pub(super) takes_images: bool,
    /// The running turns by their session.
    turns: Mutex<HashMap<String, Turn>>,
    marks: mpsc::UnboundedSender<String>,
    /// How many [`Listing`]s there are.
    listings: AtomicUsize,
}

/// A user of the server that only reads its list of sessions. That does not count as use: a page
/// that shows the list for hours must not keep the program in memory.
pub(super) struct Listing(Arc<Server>);

impl Listing {
    pub(super) fn new(server: Arc<Server>) -> Self {
        server.listings.fetch_add(1, Ordering::SeqCst);
        Self(server)
    }
}

impl std::ops::Deref for Listing {
    type Target = Server;

    fn deref(&self) -> &Server {
        &self.0
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        self.0.listings.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Besides the slot, only a user of the server holds on to it.
fn is_used(server: &Weak<Server>) -> bool {
    server.upgrade().is_some_and(|server| {
        let idle = 2 + server.listings.load(Ordering::SeqCst);
        Arc::strong_count(&server) > idle
    })
}

/// The server of `program`, if it runs already.
pub(super) async fn running(program: &Path) -> Option<Arc<Server>> {
    let slot = lock(&SLOTS).get(program).cloned()?;
    let place = slot.lock().await;
    let server = place.as_ref().filter(|server| !server.rpc.is_closed());
    server.cloned()
}

/// The chats of the command line, as files.
#[cfg(not(test))]
pub(super) fn chats_folder(program: &Path) -> PathBuf {
    if crate::ssh::is_address(program) {
        // Never exists here.
        return program.with_file_name("conversations");
    }
    crate::sdk_bin::user_home_dir().join(".gemini/antigravity-cli/conversations")
}

/// Tests never look at the real ones.
#[cfg(test)]
pub(super) fn chats_folder(program: &Path) -> PathBuf {
    program.with_file_name("conversations")
}

/// The running server of `program`, or a new one. `true` when it was just started.
pub(super) async fn connect(program: &Path) -> Result<(Arc<Server>, bool), AgentError> {
    connect_with(program, IDLE).await
}

pub(super) async fn connect_with(
    program: &Path,
    idle: Duration,
) -> Result<(Arc<Server>, bool), AgentError> {
    let slot = lock(&SLOTS)
        .entry(program.to_path_buf())
        .or_default()
        .clone();
    let mut place = slot.lock().await;
    if let Some(server) = place.as_ref().filter(|server| !server.rpc.is_closed()) {
        return Ok((server.clone(), false));
    }
    *place = None;
    let server = Server::start(program, Arc::downgrade(&slot), idle).await?;
    *place = Some(server.clone());
    Ok((server, true))
}

/// New chats get a new server; turns that still run on this one end normally.
pub(super) async fn forget(server: &Arc<Server>) {
    let slots: Vec<Arc<Slot>> = lock(&SLOTS).values().cloned().collect();
    for slot in slots {
        let mut place = slot.lock().await;
        if place.as_ref().is_some_and(|own| Arc::ptr_eq(own, server)) {
            *place = None;
        }
    }
}

/// As [`forget`], for the server of `program`.
pub(super) async fn forget_program(program: &Path) {
    let slot = lock(&SLOTS).get(program).cloned();
    if let Some(slot) = slot {
        *slot.lock().await = None;
    }
}

impl Server {
    async fn start(
        program: &Path,
        slot: Weak<Slot>,
        idle: Duration,
    ) -> Result<Arc<Self>, AgentError> {
        let child = AgentChild::spawn(AgentKind::Antigravity, program, &["acp"], None).await?;
        let (rpc, incoming) = Rpc::start(child, Dialect::Acp)?;
        let hello = json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
                "elicitation": {"form": {}},
            },
            "clientInfo": {
                "name": "mirk",
                "title": "Mirk",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let answer = match rpc.request("initialize", hello, Some(START_LIMIT)).await {
            Ok(answer) => answer,
            // Programs end with this code when they do not know their arguments.
            Err(RpcError::Closed(why) | RpcError::NotSent(why))
                if why.contains("(exit code: 2)") || why.contains("(exit status: 2)") =>
            {
                return Err(too_old());
            }
            Err(RpcError::Remote { code: -32601, .. }) => return Err(too_old()),
            Err(error) => {
                rpc.stop();
                return Err(error.into());
            }
        };
        let version = answer["agentInfo"]["version"].as_str();
        if version
            .and_then(parse_semver)
            .is_some_and(|version| version < ANTIGRAVITY_MIN_VERSION)
        {
            return Err(too_old());
        }
        let (marks, to_mark) = mpsc::unbounded_channel();
        let server = Arc::new(Self {
            takes_images: answer["agentCapabilities"]["promptCapabilities"]["image"] == true,
            rpc,
            turns: Mutex::default(),
            marks,
            listings: AtomicUsize::new(0),
        });
        tokio::spawn(serve(
            Arc::downgrade(&server),
            slot,
            incoming,
            to_mark,
            idle,
        ));
        Ok(server)
    }

    /// Whether anybody besides the turn of `session` still needs this forgotten server: another
    /// chat, also one that is just opening. The turn itself holds on to it twice.
    pub(super) fn has_other_users(self: &Arc<Self>, session: &Session) -> bool {
        debug_assert!(Arc::ptr_eq(self, &session.server));
        Arc::strong_count(self) > 2
    }

    pub(super) fn is_working(&self, session: &str) -> bool {
        lock(&self.turns).get(session).is_some_and(|t| !t.leaving)
    }

    /// Takes a session for one turn; `None` when another turn has it. The messages of the session
    /// come to this turn from now on.
    pub(super) async fn take(self: &Arc<Self>, id: &str) -> Option<Session> {
        loop {
            {
                let mut turns = lock(&self.turns);
                match turns.get(id) {
                    Some(turn) if !turn.leaving => return None,
                    // The end of the last turn is only a moment away, see `CLOSE_LIMIT`.
                    Some(_) => {}
                    None => {
                        let (messages, receiver) = mpsc::unbounded_channel();
                        let turn = Turn {
                            messages,
                            leaving: false,
                        };
                        turns.insert(id.to_string(), turn);
                        return Some(Session {
                            server: self.clone(),
                            id: id.to_string(),
                            messages: receiver,
                        });
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn deliver(&self, message: Incoming) {
        let turns = lock(&self.turns);
        let session = match &message {
            Incoming::Notification { method, params } if method != "$/cancel_request" => {
                params["sessionId"].as_str()
            }
            Incoming::Request { params, .. } => params["sessionId"].as_str(),
            // The end, and the notice about a request, whose session is not named.
            _ => {
                for turn in turns.values() {
                    let _ = turn.messages.send(Message::Agent(message.clone()));
                }
                return;
            }
        };
        let turn = session
            .and_then(|id| turns.get(id))
            .filter(|turn| !turn.leaving);
        let left = match turn {
            Some(turn) => match turn.messages.send(Message::Agent(message)) {
                Err(mpsc::error::SendError(Message::Agent(message))) => message,
                _ => return,
            },
            None => message,
        };
        // Nobody can answer it any more, and agy would wait for ever.
        if let Incoming::Request { id, method, .. } = left {
            approvals::turn_away(&self.rpc, id, &method);
        }
    }
}

/// A session during one turn. Dropping it closes the session in this server, which ends what still
/// runs in it and leaves it free for the person's own Antigravity.
pub(super) struct Session {
    pub(super) server: Arc<Server>,
    pub(super) id: String,
    pub(super) messages: mpsc::UnboundedReceiver<Message>,
}

impl Session {
    /// [`Message::Mark`] follows once everything that agy sent before the last answer is through:
    /// answers overtake the other messages. `false` when the server is gone.
    pub(super) fn mark(&self) -> bool {
        self.server.marks.send(self.id.clone()).is_ok()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let (server, id) = (self.server.clone(), std::mem::take(&mut self.id));
        let mut turns = lock(&self.server.turns);
        let runtime = tokio::runtime::Handle::try_current();
        let (Some(turn), Ok(runtime), false) =
            (turns.get_mut(&id), runtime, server.rpc.is_closed())
        else {
            turns.remove(&id);
            return;
        };
        turn.leaving = true;
        runtime.spawn(async move {
            let params = json!({"sessionId": &id});
            let closed = server
                .rpc
                .request("session/close", params, Some(CLOSE_LIMIT));
            if let Err(error) = closed.await {
                tracing::debug!(%error, "Antigravity did not close a session");
            }
            // Only now: closing must not hit the next turn of this session.
            lock(&server.turns).remove(&id);
        });
    }
}

/// Hands the messages of a server on, and lets go of it when it was idle for long enough.
async fn serve(
    server: Weak<Server>,
    slot: Weak<Slot>,
    mut incoming: mpsc::UnboundedReceiver<Incoming>,
    mut marks: mpsc::UnboundedReceiver<String>,
    idle: Duration,
) {
    let mut used_at = Instant::now();
    let mut check = tokio::time::interval(idle / 4);
    loop {
        tokio::select! {
            message = incoming.recv() => {
                let Some(message) = message else { return };
                if let Some(server) = server.upgrade() {
                    server.deliver(message);
                }
            }
            Some(session) = marks.recv() => {
                let Some(server) = server.upgrade() else { continue };
                while let Ok(message) = incoming.try_recv() {
                    server.deliver(message);
                }
                let turns = lock(&server.turns);
                if let Some(turn) = turns.get(&session) {
                    let _ = turn.messages.send(Message::Mark);
                }
            }
            _ = check.tick() => {
                if is_used(&server) {
                    used_at = Instant::now();
                } else if used_at.elapsed() >= idle {
                    let Some(slot) = slot.upgrade() else { continue };
                    let Ok(mut place) = slot.try_lock() else { continue };
                    let own = place
                        .as_ref()
                        .is_some_and(|own| std::ptr::eq(server.as_ptr(), Arc::as_ptr(own)));
                    if own && server.strong_count() == 1 {
                        *place = None;
                    }
                }
            }
        }
    }
}

/// The error for the person. For every request except the one that carries the message.
pub(super) fn plain_error(error: RpcError) -> AgentError {
    match error {
        RpcError::Remote {
            code: -32000 | 401, ..
        } => AgentError::NotSignedIn(
            "Antigravity is not signed in. Sign in with your Google account to use it.".to_string(),
        ),
        RpcError::Remote { code: -32601, .. } => too_old(),
        RpcError::Remote { code: -32002, .. } => AgentError::Failed(
            "Antigravity no longer has this chat, or it belongs to the Antigravity app."
                .to_string(),
        ),
        RpcError::Remote { message, data, .. } => {
            let more = data.as_str().or_else(|| data["details"].as_str());
            let text = [Some(message.as_str()), more]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            AgentError::Failed(format!(
                "Antigravity reported a problem: {}",
                approvals::clean(&text, 600)
            ))
        }
        error => error.into(),
    }
}

/// `D:\x` for the `/D:/x` that some versions report on Windows.
pub(super) fn normal_folder(cwd: &str) -> String {
    let drive = cwd.strip_prefix('/').unwrap_or(cwd);
    let is_drive = matches!(drive.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    if is_drive {
        drive.replace('/', "\\")
    } else {
        cwd.to_string()
    }
}

/// All pages of `session/list`.
pub(super) async fn list_sessions(server: &Server) -> Result<Vec<Value>, AgentError> {
    const MAX_PAGES: usize = 20;
    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let params = match &cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        let limit = Some(Duration::from_secs(60));
        let mut page = server
            .rpc
            .request("session/list", params, limit)
            .await
            .map_err(plain_error)?;
        if let Value::Array(found) = page["sessions"].take() {
            sessions.extend(found);
        }
        let next = page["nextCursor"].as_str().map(str::to_string);
        if next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(sessions)
}
