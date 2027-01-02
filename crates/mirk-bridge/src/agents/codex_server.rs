//! The one long-lived `codex app-server --stdio` that all Codex chats share. It starts with the
//! first use, ends when nobody has used it for a while, and is replaced after a crash.

use super::child::AgentChild;
use super::rpc::{Dialect, Incoming, Rpc, RpcError};
use super::{file_stamp, AgentError, AgentKind, FileStamp};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// An unused server costs memory and keeps an old version or an old sign-in alive.
const IDLE: Duration = Duration::from_secs(5 * 60);
/// The first start after an installation can wait for an antivirus program.
const START_LIMIT: Duration = Duration::from_secs(60);
/// For requests that only read or that have no work to do.
pub(super) const QUICK: Duration = Duration::from_secs(30);
/// Codex asks its service for the limits. The next turn asks again.
const LIMITS_LIMIT: Duration = Duration::from_secs(5);

const TOO_OLD: &str =
    "This version of Codex cannot run chats inside Mirk. Update Codex to use this.";

/// Frequent messages that Mirk does not show. The limits are read as a whole after each turn.
const NOT_NEEDED: [&str; 7] = [
    "item/commandExecution/outputDelta",
    "item/fileChange/patchUpdated",
    "item/reasoning/textDelta",
    "item/reasoning/summaryTextDelta",
    "turn/diff/updated",
    "thread/readState/changed",
    "account/rateLimits/updated",
];

/// One place per program. The lock is held while a server starts, so that two chats never start two.
type Slot = tokio::sync::Mutex<Option<Arc<Server>>>;
static SLOTS: LazyLock<Mutex<HashMap<PathBuf, Arc<Slot>>>> = LazyLock::new(Mutex::default);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whoever holds the [`Arc`] keeps the server running.
pub(super) struct Server {
    pub(super) rpc: Rpc,
    /// The person's sign-in when the server started: it reads that only once.
    sign_in: FileStamp,
    routes: Mutex<Routes>,
    /// How many [`Listing`]s there are.
    listings: AtomicUsize,
    /// See [`Self::has_plan_mode`].
    plan_mode: tokio::sync::OnceCell<bool>,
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

/// Codex keeps the sign-in here, unless it is in the keyring of the system.
#[cfg(not(test))]
fn sign_in_file(program: &Path) -> PathBuf {
    if crate::ssh::is_address(program) {
        // Never exists here.
        return program.with_file_name("auth.json");
    }
    let home = crate::sdk_bin::user_home_dir();
    crate::auth_detect::codex_home_dir(&crate::auth_detect::AuthEnv::real(&home)).join("auth.json")
}

/// Tests never look at the real one.
#[cfg(test)]
fn sign_in_file(program: &Path) -> PathBuf {
    program.with_file_name("auth.json")
}

/// The person's own settings of Codex.
pub(super) fn settings_file(program: &Path) -> PathBuf {
    sign_in_file(program).with_file_name("config.toml")
}

/// The chats of the person, as files.
pub(super) fn chats_folder(program: &Path) -> PathBuf {
    sign_in_file(program).with_file_name("sessions")
}

#[derive(Default)]
struct Routes {
    /// The running turns by their thread.
    turns: HashMap<String, mpsc::UnboundedSender<Incoming>>,
    /// Those of them that were given up and are free again in a moment.
    leaving: HashSet<String>,
    /// Threads of helper agents, with the thread that started them.
    helpers: HashMap<String, String>,
}

impl Routes {
    /// Remembers whose helper a thread is: its approvals belong to the chat of the person.
    fn learn(&mut self, thread: &str, params: &Value) {
        let item = &params["item"];
        let mut helpers: Vec<&str> = item["agentThreadId"].as_str().into_iter().collect();
        let receivers = item["receiverThreadIds"].as_array().into_iter().flatten();
        helpers.extend(receivers.filter_map(Value::as_str));
        for helper in helpers {
            if helper != thread {
                self.helpers.insert(helper.to_string(), thread.to_string());
            }
        }
        if let Some(parent) = params["thread"]["parentThreadId"].as_str() {
            self.helpers.insert(thread.to_string(), parent.to_string());
        }
    }

    /// The turn that messages of `thread` belong to.
    fn turn_of(&self, thread: &str) -> Option<&mpsc::UnboundedSender<Incoming>> {
        let mut thread = thread;
        // Helpers can have helpers; the limit is for a circle that should not exist.
        for _ in 0..16 {
            if let Some(turn) = self.turns.get(thread) {
                return Some(turn);
            }
            thread = self.helpers.get(thread)?;
        }
        None
    }

    fn leave(&mut self, thread: &str) {
        self.turns.remove(thread);
        self.leaving.remove(thread);
        let Self { turns, helpers, .. } = self;
        if turns.is_empty() {
            helpers.clear();
        } else {
            helpers.retain(|_, parent| parent != thread);
        }
    }
}

/// The running server of `program`, or a new one. `true` when it was just started.
pub(super) async fn connect(program: &Path) -> Result<(Arc<Server>, bool), AgentError> {
    connect_with(program, IDLE).await
}

async fn connect_with(program: &Path, idle: Duration) -> Result<(Arc<Server>, bool), AgentError> {
    let slot = lock(&SLOTS)
        .entry(program.to_path_buf())
        .or_default()
        .clone();
    let mut place = slot.lock().await;
    if let Some(server) = place.take().filter(|server| !server.rpc.is_closed()) {
        let new_sign_in = server.sign_in != file_stamp(&sign_in_file(program));
        // Not while it works: Codex also writes the file by itself, when it renews the sign-in.
        if !new_sign_in || server.running_turns() > 0 {
            *place = Some(server.clone());
            return Ok((server, false));
        }
        end_unused(server).await;
    }
    let server = Server::start(program, Arc::downgrade(&slot), idle).await?;
    *place = Some(server.clone());
    Ok((server, true))
}

/// Waits for the end, because the server still holds the sessions it used last.
async fn end_unused(server: Arc<Server>) {
    if Arc::strong_count(&server) > 1 {
        // Somebody still reads a list; it ends after that.
        return;
    }
    server.rpc.stop();
    let ended = async {
        while !server.rpc.is_closed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), ended).await;
}

/// A server that runs with a ChatGPT sign-in.
pub(super) async fn connect_signed_in(program: &Path) -> Result<Arc<Server>, AgentError> {
    let mut tries = 0;
    loop {
        tries += 1;
        let (server, new) = connect(program).await?;
        let params = json!({"refreshToken": false});
        let account = server.rpc.request("account/read", params, Some(QUICK));
        let problem = match account.await {
            Ok(account) => match check_account(&account["account"]) {
                Ok(()) => return Ok(server),
                Err(problem) => problem,
            },
            Err(error) => too_old_or(error).into(),
        };
        // The server reads the sign-in only once, so one that ran before may not know the new one.
        forget(&server).await;
        if new || tries == 3 {
            return Err(problem);
        }
    }
}

/// Mirk never lets a chat run on an API key.
fn check_account(account: &Value) -> Result<(), AgentError> {
    let problem = match account["type"].as_str() {
        Some("chatgpt") => return Ok(()),
        None => "Codex is not signed in. Sign in with your ChatGPT account to use it.",
        Some(_) => {
            "Codex is not signed in with a ChatGPT account. Mirk does not use API keys for it: \
             sign in again and choose ChatGPT."
        }
    };
    Err(AgentError::NotSignedIn(problem.to_string()))
}

/// A server that does not know what Mirk asks for is an old one. Nothing was sent then.
pub(super) enum Refused {
    TooOld,
    Other(RpcError),
}

pub(super) fn too_old_or(error: RpcError) -> Refused {
    match error {
        RpcError::Remote { code: -32601, .. } => Refused::TooOld,
        RpcError::Remote { ref message, .. }
            if message.contains("unknown variant") || message.contains("experimentalApi") =>
        {
            Refused::TooOld
        }
        error => Refused::Other(error),
    }
}

impl From<Refused> for AgentError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::TooOld => Self::TooOld(TOO_OLD.to_string()),
            Refused::Other(error) => error.into(),
        }
    }
}

impl crate::usage::CodexLimits {
    /// What the server of `program` answers about the limits of the account. Without a running server
    /// one starts only when it `may_start`. The question does not count as use, see [`Listing`].
    pub(crate) async fn ask(program: &Path, may_start: bool) -> Option<Value> {
        let server = match may_start {
            true => connect(program).await.ok()?.0,
            false => running(program).await?,
        };
        // It reads the sign-in only once, and this one still works with an earlier one.
        if may_start && server.sign_in != file_stamp(&sign_in_file(program)) {
            return None;
        }
        let server = Listing::new(server);
        let ask = |params| {
            let method = "account/rateLimits/read";
            server.rpc.request(method, params, Some(LIMITS_LIMIT))
        };
        let answer = ask(json!({"excludeResetCreditDetails": true})).await;
        match answer {
            // Older versions allow no parameters here. With these codes a request was not understood.
            Err(RpcError::Remote {
                code: -32600 | -32602,
                message,
                ..
            }) if !message.contains("usageUnavailable") => ask(Value::Null).await.ok(),
            answer => answer.ok(),
        }
    }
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
        // Before the start: a change during it counts as new.
        let sign_in = file_stamp(&sign_in_file(program));
        let args = ["app-server", "--stdio"];
        let child = AgentChild::spawn(AgentKind::Codex, program, &args, None).await?;
        let (rpc, incoming) = Rpc::start(child, Dialect::Codex)?;
        let hello = json!({
            "clientInfo": {
                "name": "mirk",
                "title": "Mirk",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {
                "experimentalApi": true,
                "requestAttestation": false,
                "optOutNotificationMethods": NOT_NEEDED,
            },
        });
        match rpc.request("initialize", hello, Some(START_LIMIT)).await {
            Ok(_) => {}
            // The usual exit code of a program that does not know its arguments.
            Err(RpcError::Closed(why) | RpcError::NotSent(why))
                if why.contains("(exit code: 2)") || why.contains("(exit status: 2)") =>
            {
                return Err(Refused::TooOld.into());
            }
            Err(error) => {
                rpc.stop();
                return Err(too_old_or(error).into());
            }
        }
        rpc.notify("initialized", json!({}));
        let server = Arc::new(Self {
            rpc,
            sign_in,
            routes: Mutex::default(),
            listings: AtomicUsize::new(0),
            plan_mode: tokio::sync::OnceCell::new(),
        });
        tokio::spawn(serve(Arc::downgrade(&server), slot, incoming, idle));
        Ok(server)
    }

    /// Whether this version can work in a mode of its own for plans, and says then what the plan is.
    pub(super) async fn has_plan_mode(&self) -> bool {
        let ask = || async {
            let modes = self
                .rpc
                .request("collaborationMode/list", json!({}), Some(QUICK));
            let modes = modes.await.unwrap_or_default();
            let mut modes = modes["data"].as_array().into_iter().flatten();
            modes.any(|mode| mode["mode"] == "plan")
        };
        *self.plan_mode.get_or_init(ask).await
    }

    /// The thread that started this helper.
    pub(super) fn parent_of(&self, thread: &str) -> Option<String> {
        lock(&self.routes).helpers.get(thread).cloned()
    }

    /// Messages of `thread` and of its helpers from now on; `None` when a turn has them already.
    pub(super) fn follow(&self, thread: &str) -> Option<mpsc::UnboundedReceiver<Incoming>> {
        let mut routes = lock(&self.routes);
        if routes.turns.contains_key(thread) {
            return None;
        }
        let (turn, incoming) = mpsc::unbounded_channel();
        routes.turns.insert(thread.to_string(), turn);
        Some(incoming)
    }

    /// [`Self::follow`] for a thread that is about to be opened. Waits for the end of a turn that
    /// was given up.
    pub(super) async fn follow_when_left(
        &self,
        thread: &str,
    ) -> Option<mpsc::UnboundedReceiver<Incoming>> {
        while lock(&self.routes).leaving.contains(thread) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.follow(thread)
    }

    /// The turn of this thread was given up; [`Self::unfollow`] comes as soon as it can.
    pub(super) fn will_unfollow(&self, thread: &str) {
        lock(&self.routes).leaving.insert(thread.to_string());
    }

    /// For a thread that Codex did not open, so there is nothing to unsubscribe from.
    pub(super) fn not_opened(&self, thread: &str) {
        lock(&self.routes).leave(thread);
    }

    pub(super) fn running_turns(&self) -> usize {
        lock(&self.routes).turns.len()
    }

    /// The end of [`Self::follow`]. The server then closes the thread after about a minute, and the
    /// person's own Codex can open it.
    pub(super) async fn unfollow(&self, thread: &str) {
        let params = json!({"threadId": thread});
        let limit = Some(Duration::from_secs(10));
        let _ = self.rpc.request("thread/unsubscribe", params, limit).await;
        // Only now: a new turn that subscribes earlier would lose its subscription again.
        lock(&self.routes).leave(thread);
    }

    fn deliver(&self, message: Incoming) {
        let mut routes = lock(&self.routes);
        let (Incoming::Notification { params, .. } | Incoming::Request { params, .. }) = &message
        else {
            for turn in routes.turns.values() {
                let _ = turn.send(message.clone());
            }
            return;
        };
        let thread = [&params["threadId"], &params["thread"]["id"]]
            .into_iter()
            .find_map(Value::as_str);
        let turn = thread.and_then(|thread| {
            routes.learn(thread, params);
            routes.turn_of(thread)
        });
        let left = match turn {
            Some(turn) => turn.send(message).err().map(|unsent| unsent.0),
            None => Some(message),
        };
        // Nobody can answer it, and Codex would wait for ever.
        if let Some(Incoming::Request { id, method, .. }) = left {
            self.rpc.refuse(id, &method);
        }
    }
}

/// Hands the messages of a server on, and lets go of it when it was idle for long enough.
async fn serve(
    server: Weak<Server>,
    slot: Weak<Slot>,
    mut incoming: mpsc::UnboundedReceiver<Incoming>,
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
            _ = check.tick() => {
                if is_used(&server) {
                    used_at = Instant::now();
                } else if used_at.elapsed() >= idle {
                    let Some(slot) = slot.upgrade() else { continue };
                    let Ok(mut place) = slot.try_lock() else { continue };
                    let own = place.as_ref().is_some_and(|s| std::ptr::eq(server.as_ptr(), &**s));
                    if own && server.strong_count() == 1 {
                        *place = None;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake_agent::FakeAgent;
    use super::*;

    #[tokio::test]
    async fn an_unused_server_ends_and_a_used_one_stays() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "initialize", "params": {"capabilities": {"experimentalApi": true}}}}),
            json!({"send": {"id": "$last/id", "result": {}}}),
            json!({"expect": {"method": "initialized"}}),
        ]);
        let idle = Duration::from_millis(400);
        let (server, new) = connect_with(&fake.program(), idle).await.unwrap();
        assert!(new);
        tokio::time::sleep(idle * 3).await;
        assert!(!server.rpc.is_closed(), "a chat still uses it");
        drop(server);
        let (server, new) = connect_with(&fake.program(), idle).await.unwrap();
        assert!(!new, "the next chat uses the same one");
        let program = fake.starts()[0].args.clone();
        assert_eq!(program, ["app-server", "--stdio"]);
        drop(server);
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let place = lock(&SLOTS).get(&fake.program()).cloned().unwrap();
            if place.lock().await.is_none() {
                return;
            }
        }
        panic!("the server was kept");
    }

    #[tokio::test]
    async fn a_list_does_not_keep_the_server() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "initialize"}}),
            json!({"send": {"id": "$last/id", "result": {}}}),
        ]);
        let program = fake.program();
        let idle = Duration::from_millis(200);
        let (server, _) = connect_with(&program, idle).await.unwrap();
        let weak = Arc::downgrade(&server);
        assert!(is_used(&weak));
        let list = Listing::new(server);
        assert!(!is_used(&weak));
        tokio::time::sleep(idle * 3).await;
        assert!(running(&program).await.is_some(), "the list is still read");
        drop(list);
        for _ in 0..200 {
            // One look after the other, as a page does.
            drop(running(&program).await.map(Listing::new));
            if weak.strong_count() == 0 {
                assert!(running(&program).await.is_none());
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the server was kept");
    }

    #[tokio::test]
    async fn the_limits_are_read_without_keeping_the_server() {
        let limits = |used: u32| json!({"rateLimits": {"primary": {"usedPercent": used}}});
        let question = |params: Value| {
            let method = "account/rateLimits/read";
            json!({"expect": {"method": method, "params": params}})
        };
        let whole = question(json!({"excludeResetCreditDetails": true}));
        let refused = |code: i64, message: &str| {
            let error = json!({"code": code, "message": message});
            json!({"send": {"id": "$last/id", "error": error}})
        };
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "initialize"}}),
            json!({"send": {"id": "$last/id", "result": {}}}),
            json!({"expect": {"method": "initialized"}}),
            whole.clone(),
            json!({"send": {"id": "$last/id", "result": limits(10)}}),
            whole.clone(),
            refused(-32600, "Invalid request: invalid type: map, expected unit"),
            question(Value::Null),
            json!({"send": {"id": "$last/id", "result": limits(20)}}),
            whole.clone(),
            refused(-32603, "failed to fetch the limits"),
            whole,
            refused(-32600, "usageUnavailable"),
        ]);
        let program = fake.program();
        let ask = |may_start| crate::usage::CodexLimits::ask(&program, may_start);
        assert_eq!(ask(false).await, None);
        assert!(
            fake.starts().is_empty(),
            "nothing runs, and nothing may start"
        );
        let idle = Duration::from_millis(400);
        let (server, _) = connect_with(&program, idle).await.unwrap();
        let weak = Arc::downgrade(&server);
        assert_eq!(ask(false).await, Some(limits(10)));
        assert_eq!(ask(false).await, Some(limits(20)), "an older version");
        assert_eq!(ask(true).await, None);
        assert_eq!(ask(true).await, None);
        assert_eq!(fake.off_script(), Vec::<String>::new());
        assert_eq!(fake.starts().len(), 1);
        drop(server);
        for _ in 0..200 {
            let _ = ask(false).await;
            if weak.strong_count() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the server was kept");
    }

    #[tokio::test]
    async fn a_look_at_the_limits_may_start_the_server() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "initialize"}}),
            json!({"send": {"id": "$last/id", "result": {}}}),
            json!({"expect": {"method": "initialized"}}),
            json!({"expect": {"method": "account/rateLimits/read"}}),
            json!({"send": {"id": "$last/id", "result": {"rateLimits": {}}}}),
        ]);
        let answer = crate::usage::CodexLimits::ask(&fake.program(), true).await;
        assert_eq!(answer, Some(json!({"rateLimits": {}})));
    }

    #[tokio::test]
    async fn two_chats_at_once_start_one_server() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "initialize"}}),
            json!({"wait_ms": 200}),
            json!({"send": {"id": "$last/id", "result": {}}}),
        ]);
        let program = fake.program();
        let (one, two) = tokio::join!(connect(&program), connect(&program));
        let (one, two) = (one.unwrap(), two.unwrap());
        assert!(Arc::ptr_eq(&one.0, &two.0));
        assert_eq!((one.1, two.1), (true, false));
        assert_eq!(fake.starts().len(), 1);
    }

    #[tokio::test]
    async fn an_old_codex_is_recognised() {
        let fake = FakeAgent::new(&[
            json!({"stderr": "error: unexpected argument '--stdio' found\n"}),
            json!({"exit": 2}),
        ]);
        let error = connect(&fake.program()).await.err().unwrap();
        assert!(matches!(error, AgentError::TooOld(_)), "{error:?}");
        let fake = FakeAgent::new(&[
            json!({"stderr": "Error: config.toml: bad value\n"}),
            json!({"exit": 1}),
        ]);
        let error = connect(&fake.program()).await.err().unwrap();
        assert!(matches!(error, AgentError::Failed(_)), "{error:?}");
    }

    #[test]
    fn only_a_chatgpt_sign_in_counts() {
        assert!(check_account(&json!({"type": "chatgpt", "email": "a@b.c"})).is_ok());
        for other in [
            Value::Null,
            json!({"type": "apiKey"}),
            json!({"type": "gcp"}),
        ] {
            let result = check_account(&other);
            assert!(matches!(result, Err(AgentError::NotSignedIn(_))));
        }
    }
}
