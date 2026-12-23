//! Which Claude sessions Mirk has open. A session has one owner at a time, because two programs
//! that write to it lose messages. After a turn its program stays for a while, so that the next
//! message is answered without a new start.

use super::process::Process;
use super::transcript::Transcript;
use super::Launch;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{oneshot, watch, Notify};
use tokio::time::Instant;

/// After its answer Claude still writes to the session's file for a moment. Nobody can have gone on
/// with the session in another window that soon.
const LAST_WRITES: Duration = Duration::from_secs(2);

type Taker = oneshot::Sender<Kept>;

/// A program that is waiting for the next message and can be taken.
struct Idle {
    program: PathBuf,
    taker: oneshot::Sender<Taker>,
    /// Closed once the program has ended or somebody has taken it.
    over: watch::Receiver<()>,
}

type Shared<T> = LazyLock<Mutex<HashMap<String, T>>>;

/// Sessions by id.
static HELD: Shared<Option<Idle>> = LazyLock::new(Mutex::default);
/// The files of the sessions as Mirk's last program has left them.
static LEFT: Shared<Transcript> = LazyLock::new(Mutex::default);
/// Since when Mirk has no program for a session any more. A list from before may still have it.
static FREE_SINCE: Shared<Instant> = LazyLock::new(Mutex::default);
/// How often each program was told to start afresh.
static RESTARTS: LazyLock<Mutex<HashMap<PathBuf, u64>>> = LazyLock::new(Mutex::default);
/// Wakes the programs that wait after a change of [`RESTARTS`].
static RESTARTED: Notify = Notify::const_new();

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn held() -> MutexGuard<'static, HashMap<String, Option<Idle>>> {
    lock(&HELD)
}

/// Part of [`Launch`], so that a program from before a restart is not used again.
pub(super) fn restarts(program: &Path) -> u64 {
    lock(&RESTARTS).get(program).copied().unwrap_or(0)
}

/// Ends the programs that wait, and returns once they are gone. Those that work end after their
/// turn.
pub(super) async fn restart(program: &Path) {
    *lock(&RESTARTS).entry(program.to_path_buf()).or_default() += 1;
    let waiting: Vec<_> = held()
        .values()
        .flatten()
        .filter(|idle| idle.program == program)
        .map(|idle| idle.over.clone())
        .collect();
    // Each one ends by itself. It is not taken for that: whoever wants its session meanwhile waits,
    // instead of hearing that a turn is running.
    RESTARTED.notify_waiters();
    for mut over in waiting {
        while over.changed().await.is_ok() {}
    }
}

pub(super) fn free_since(id: &str) -> Option<Instant> {
    lock(&FREE_SINCE).get(id).copied()
}

/// The session's file as Mirk has left it, if that is known. Forgotten with this call: what comes
/// next in the session writes to it.
pub(super) fn left(id: &str) -> Option<Transcript> {
    lock(&LEFT).remove(id)
}

/// For the next try, when this one has not come to a turn.
pub(super) fn remember(id: &str, transcript: Option<Transcript>) {
    if let Some(transcript) = transcript {
        lock(&LEFT).insert(id.to_string(), transcript);
    }
}

/// Mirk's claim on a session, given up when dropped.
#[derive(Debug)]
pub(super) struct Hold(String);

impl Hold {
    /// `None` when the session is already held.
    pub(super) fn new(id: &str) -> Option<Self> {
        let mut held = held();
        if held.contains_key(id) {
            return None;
        }
        held.insert(id.to_string(), None);
        Some(Self(id.to_string()))
    }

    pub(super) fn id(&self) -> &str {
        &self.0
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut held = held();
        lock(&FREE_SINCE).insert(self.0.clone(), Instant::now());
        held.remove(&self.0);
    }
}

pub(super) fn is_held(id: &str) -> bool {
    held().contains_key(id)
}

/// A program between two turns.
pub(super) struct Kept {
    pub(super) process: Process,
    pub(super) launch: Launch,
    pub(super) hold: Hold,
    /// The session's file after the last turn; `None` before [`LAST_WRITES`] is over.
    pub(super) transcript: Option<Transcript>,
}

impl Kept {
    pub(super) fn is_outdated(&self) -> bool {
        self.launch.restarts != restarts(&self.launch.program)
    }

    /// Whether the session went on in another program, which this one does not know about.
    pub(super) fn went_on_elsewhere(&self) -> bool {
        self.transcript
            .as_ref()
            .is_some_and(Transcript::has_changed)
    }

    /// Ends the program, and with it the claim on the session.
    pub(super) async fn end(self) {
        let elsewhere = self.went_on_elsewhere();
        let (id, launch) = (self.hold.id(), &self.launch);
        self.process.close().await;
        // It also writes at its end.
        let transcript = if elsewhere {
            self.transcript
        } else {
            Transcript::find(&launch.config, id).await
        };
        remember(id, transcript);
    }
}

pub(super) enum Taken {
    /// Mirk did not have the session open.
    Free(Hold),
    Idle(Box<Kept>),
    /// A turn is running in it.
    Working,
}

pub(super) async fn take(id: &str) -> Taken {
    loop {
        if let Some(hold) = Hold::new(id) {
            return Taken::Free(hold);
        }
        let waiting = held().get_mut(id).and_then(Option::take);
        let Some(Idle { taker: waiting, .. }) = waiting else {
            return if is_held(id) {
                Taken::Working
            } else {
                continue;
            };
        };
        let (taker, taken) = oneshot::channel();
        // Fails when the program is just being ended; the session is free once that is done.
        if waiting.send(taker).is_ok() {
            if let Ok(kept) = taken.await {
                return Taken::Idle(Box::new(kept));
            }
        }
    }
}

/// Keeps the program for `time`, then ends it. With no time it is ended right away, and whoever
/// wants the session waits until that is done.
pub(super) fn keep(kept: Kept, time: Duration) {
    let (taker, mut asked) = oneshot::channel::<Taker>();
    let (is_over, over) = watch::channel(());
    let idle = Idle {
        program: kept.launch.program.clone(),
        taker,
        over,
    };
    held().insert(kept.hold.id().to_string(), Some(idle));
    tokio::spawn(async move {
        let _is_over = is_over;
        let mut kept = kept;
        kept.transcript = None;
        let written = Instant::now() + LAST_WRITES;
        let until = Instant::now() + time;
        let mut looked = false;
        loop {
            // Before the look at the number of restarts, so that none is missed in between.
            let restarted = RESTARTED.notified();
            if time.is_zero() || kept.is_outdated() {
                break;
            }
            tokio::select! {
                () = restarted => {}
                taker = &mut asked => {
                    let Ok(taker) = taker else { break };
                    match taker.send(kept) {
                        Ok(()) => return,
                        // Whoever asked has given up.
                        Err(back) => kept = back,
                    }
                    break;
                }
                message = kept.process.next() => match message {
                    None => break,
                    // Claude may go on by itself, e.g. when a background command ends. Nobody would
                    // see that work, so it is stopped; the next message finds the news.
                    Some(message) if begins_turn(&message) => {
                        kept.process.request(super::interrupt());
                        kept.transcript = None;
                        break;
                    }
                    Some(message) => kept.process.refuse_request(&message),
                },
                () = tokio::time::sleep_until(written), if !looked => {
                    looked = true;
                    kept.transcript =
                        Transcript::find(&kept.launch.config, kept.hold.id()).await;
                }
                () = tokio::time::sleep_until(until) => break,
            }
        }
        kept.end().await;
        // Only now: `take` waits for this and then looks again.
        drop(asked);
    });
}

fn begins_turn(message: &Value) -> bool {
    match message["type"].as_str() {
        Some("system") => message["subtype"] == "init",
        kind => matches!(kind, Some("assistant" | "stream_event")),
    }
}
