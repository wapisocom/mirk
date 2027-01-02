//! A chat that is open in a page follows its session while somebody works in it elsewhere: in a
//! terminal, in the app of the tool, or from a phone. New messages, what the agent does right now and
//! its task list appear within about a second.
//!
//! A look at a session in which nothing happened costs one question to the file system. Nobody looks
//! while no page shows the chat.

use super::*;
use crate::agent_turns::tool_name;
use crate::session_sync::{self, Stamp};
use mirk_bridge::agents::session_watch::{SessionWatch, Work};
use mirk_bridge::gentle_reading;
use std::sync::{MutexGuard, PoisonError, TryLockError};
use std::time::SystemTime;

/// How often the session of an open chat is looked at.
const EACH: Duration = Duration::from_secs(1);
/// Looking takes at most one part in so many of the time.
const SHARE: u32 = 5;
const LONGEST_PAUSE: Duration = Duration::from_secs(2);
/// How often another computer is asked for news of the open chat.
const FAR_EACH: Duration = Duration::from_secs(20);
/// A session without a transcript here is looked for again after this time.
const LOOK_FOR_FILE: Duration = Duration::from_secs(15);
/// An agent that wrote nothing for so long does not work any more: its program was ended. A command
/// can take longer than an answer.
const SILENCE: Duration = Duration::from_secs(3 * 60);
const LONG_COMMAND: Duration = Duration::from_secs(30 * 60);

/// What a page looks at.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct OpenChat {
    pub(crate) session_id: Option<String>,
    pub(crate) is_hidden: bool,
}

/// One session of a tool.
struct Watched {
    watch: SessionWatch,
    /// The transcript when it was last looked at with success.
    stamp: Option<Stamp>,
}

#[derive(Default)]
pub(crate) struct LiveChats {
    watched: Mutex<HashMap<String, Arc<Mutex<Watched>>>>,
    /// By chat: what the pages were told last.
    shown: Mutex<HashMap<String, Work>>,
    /// Sessions that have no transcript on this computer.
    missing: Mutex<HashMap<String, Instant>>,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LiveChats {
    /// What an agent does in the chat's session outside of Mirk.
    pub(crate) fn work_in(&self, thread_id: &str) -> Work {
        lock(&self.shown)
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    fn of(&self, kind: AgentKind, id: &str) -> Arc<Mutex<Watched>> {
        let begin = || {
            let watch = SessionWatch::new(kind, id);
            Arc::new(Mutex::new(Watched { watch, stamp: None }))
        };
        let mut watched = lock(&self.watched);
        watched.entry(id.to_string()).or_insert_with(begin).clone()
    }

    fn is_missing(&self, id: &str) -> bool {
        let missing = lock(&self.missing);
        missing
            .get(id)
            .is_some_and(|at| at.elapsed() < LOOK_FOR_FILE)
    }
}

/// `silence`: since something was written last.
fn still_works(work: &Work, silence: Duration) -> bool {
    let patience = match work.doing {
        Some(_) => LONG_COMMAND,
        None => SILENCE,
    };
    work.is_working && silence < patience
}

impl AppState {
    /// Follows what the page has open until the page is gone.
    pub(crate) async fn follow_open_chat(self, mut open: watch::Receiver<OpenChat>) {
        let mut quits = self.shutdown_tx.subscribe();
        loop {
            let now = open.borrow_and_update().clone();
            let session = now.session_id.filter(|_| !now.is_hidden);
            let wait = match session {
                None => None,
                Some(session) => {
                    let (state, stop) = (self.clone(), self.stop_reading(None));
                    let begin = Instant::now();
                    let look = move || {
                        gentle_reading::run(false, stop, || state.look_at_open_chat(&session));
                    };
                    let _ = tokio::task::spawn_blocking(look).await;
                    Some((begin.elapsed() * SHARE).clamp(EACH, LONGEST_PAUSE))
                }
            };
            let pause = async {
                match wait {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = pause => {}
                changed = open.changed() => if changed.is_err() { return },
                _ = quits.wait_for(|quits| *quits) => return,
            }
        }
    }

    pub(crate) fn look_at_open_chat(&self, session_id: &str) {
        let thread_id = self.store.thread_id_of_session(session_id).ok().flatten();
        let thread = thread_id.and_then(|id| self.store.get_thread(&id).ok().flatten());
        let Some(thread) = thread else { return };
        if self.is_busy(&thread) {
            // Mirk shows its own turns itself.
            self.show_work(&thread, AgentKind::Claude, Work::default());
            return;
        }
        if thread.computer.is_some() {
            self.follow_sessions_of(&thread, FAR_EACH);
        }
        let sessions = AgentKind::ALL.into_iter().filter_map(|kind| {
            let session = self
                .store
                .agent_session(&thread.thread_id, tool_name(kind))
                .ok()??;
            if self.live_chats.is_missing(&session.id) {
                return None;
            }
            let home = self.discovery.home();
            let Some(path) = self.session_sync.find(kind, &home, &session.id) else {
                lock(&self.live_chats.missing).insert(session.id, Instant::now());
                return None;
            };
            let stamp = session_sync::stamp(&path)?;
            Some((kind, session.id, path, stamp))
        });
        let sessions: Vec<_> = sessions.collect();
        if sessions.is_empty() {
            return self.nobody_works_outside(&thread);
        }
        // Another window may show the same chat. It tells all of them.
        let mut all: Vec<_> = sessions
            .iter()
            .map(|(kind, id, _, _)| self.live_chats.of(*kind, id))
            .collect();
        let all: Option<Vec<_>> = all
            .iter_mut()
            .map(|one| match one.try_lock() {
                Ok(watched) => Some(watched),
                Err(TryLockError::Poisoned(watched)) => Some(watched.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            })
            .collect();
        let Some(mut all) = all else { return };
        let is_new = |(watched, (_, _, _, stamp)): (&MutexGuard<Watched>, &(_, _, _, Stamp))| {
            watched.stamp != Some(*stamp)
        };
        let has_news = all.iter().zip(&sessions).any(is_new);
        // A look that failed is done again.
        let is_done = !has_news
            || (self.sync_thread_here(&thread, Reading::Opened)
                && !sessions
                    .iter()
                    .any(|(_, id, _, _)| self.session_sync.wants_another_try(id)));
        // The one in which something happened last.
        let newest = (0..sessions.len()).max_by_key(|n| sessions[*n].3);
        for (n, (kind, id, path, stamp)) in sessions.iter().enumerate() {
            let watched = &mut all[n];
            let is_read = newest != Some(n)
                || self.watch_session(&thread, (*kind, id, path), *stamp, watched);
            if is_done && is_read {
                watched.stamp = Some(*stamp);
            }
        }
    }

    /// Returns whether the transcript could be read.
    fn watch_session(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        (kind, id, path): (AgentKind, &str, &Path),
        stamp: Stamp,
        watched: &mut Watched,
    ) -> bool {
        let (is_first, mut is_read) = (watched.stamp.is_none(), true);
        let before = watched.watch.plan.steps.clone();
        if watched.stamp != Some(stamp) && SessionWatch::knows(kind) {
            if let Err(err) = watched.watch.read_on(path) {
                tracing::info!("looking at an open session failed: {err}");
                is_read = false;
            }
        }
        // The file itself can be a copy that was made just now.
        let written = watched.watch.written.map_or(stamp.0, SystemTime::from);
        let silence = SystemTime::now()
            .duration_since(written)
            .unwrap_or_default();
        let mut work = watched.watch.work.clone();
        if !still_works(&work, silence) || self.is_own_work(thread, kind, id, written) {
            work = Work::default();
        }
        let plan = &watched.watch.plan;
        if plan.steps != before {
            // What the session said long ago is not newer than the list of another one.
            let is_old = is_first && !work.is_working;
            self.show_plan(thread, kind, plan, is_old);
        }
        self.show_work(thread, kind, work);
        is_read
    }

    /// Whether the last thing in the session was a turn of Mirk, which is over.
    fn is_own_work(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        kind: AgentKind,
        id: &str,
        modified: SystemTime,
    ) -> bool {
        let session = mirk_store::LinkedSession {
            thread_id: thread.thread_id.clone(),
            tool: tool_name(kind).to_string(),
            id: id.to_string(),
        };
        let covered = self.store.covered(&session).ok().flatten();
        let until = covered.and_then(|covered| covered.until);
        until.is_some_and(|until| until >= chrono::DateTime::<Utc>::from(modified))
    }

    fn show_plan(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        kind: AgentKind,
        plan: &mirk_core::AgentPlan,
        is_old: bool,
    ) {
        let mut plan = plan.clone();
        for step in &mut plan.steps {
            step.title = redact_sensitive_text(&step.title);
        }
        plan.model_name = kind.name().to_string();
        let id = &thread.thread_id;
        let stored = self.store.agent_plan(id).ok().flatten();
        let stays = |stored: mirk_core::AgentPlan| {
            stored.steps == plan.steps || (is_old && stored.session != plan.session)
        };
        if stored.is_some_and(stays) {
            return;
        }
        if let Err(err) = self.store.save_agent_plan(id, &plan) {
            warn!("Could not save the agent's task list: {err:#}");
        }
        let _ = self.events_tx.send(ServerWsEvent::PlanUpdated {
            session_id: thread.session_id.clone(),
            thread_id: id.clone(),
            plan,
        });
    }

    /// The chat has no session any more in which somebody could work.
    pub(crate) fn nobody_works_outside(&self, thread: &mirk_store::ChatThreadSummary) {
        self.show_work(thread, AgentKind::Claude, Work::default());
    }

    fn show_work(&self, thread: &mirk_store::ChatThreadSummary, kind: AgentKind, work: Work) {
        {
            let mut shown = lock(&self.live_chats.shown);
            let before = shown.get(&thread.thread_id).cloned().unwrap_or_default();
            if before == work {
                return;
            }
            if work.is_working {
                shown.insert(thread.thread_id.clone(), work.clone());
            } else {
                shown.remove(&thread.thread_id);
            }
        }
        let _ = self.events_tx.send(ServerWsEvent::OutsideWork {
            session_id: thread.session_id.clone(),
            thread_id: thread.thread_id.clone(),
            tool: kind.name().to_string(),
            is_working: work.is_working,
            doing: work.doing,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_that_falls_silent_no_longer_works() {
        let thinks = Work {
            is_working: true,
            doing: None,
        };
        let runs = Work {
            doing: Some("Running: cargo test".into()),
            ..thinks.clone()
        };
        let minutes = |n: u64| Duration::from_secs(n * 60);
        assert!(still_works(&thinks, minutes(2)));
        assert!(!still_works(&thinks, minutes(4)));
        assert!(still_works(&runs, minutes(4)));
        assert!(!still_works(&runs, minutes(31)));
        assert!(!still_works(&Work::default(), minutes(0)));
    }
}
