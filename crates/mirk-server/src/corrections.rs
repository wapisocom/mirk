//! "Edit" at an earlier message of the person: the corrected message stands in its place, and the chat
//! goes on from there. What came after it stays as an earlier version, which can be used again.
//!
//! Everything that can be refused is refused before a running answer is stopped, as far as Mirk can
//! know it then. Whatever is refused later leaves the chat as it was, and the messages that wait go on
//! waiting. The replacing itself is one step of [`mirk_store`].

use super::*;
use crate::restore::{thread_in, At, Go, Plan, Refused};
use axum::response::Response;
use mirk_bridge::agents;
use mirk_core::planning::PlanMark;
use mirk_core::protocol::EndedWork;
use mirk_store::{ChatThreadSummary, Corrected, Correction, FilesThen, NewTitle};
use std::time::Duration;

/// How long the programs that an agent left running may take to end.
const LEFT_RUNNING_ENDS_IN: Duration = Duration::from_secs(10);

/// The agent reads this with the message.
pub(crate) const FILES_DIFFER: &str = "[Mirk: an earlier try from this point of the chat was set \
    aside. Files that it changed may still be as it left them, so read a file again before you rely \
    on what was said about it above.]\n";

/// Keeps a chat to itself: no answer begins in it, and nothing takes its queue for a forgotten one.
pub(crate) struct ChatHold {
    state: AppState,
    session_id: String,
    mark: String,
    _worker: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for ChatHold {
    fn drop(&mut self) {
        {
            let chats = self.state.in_flight_chats.lock();
            let mut chats = chats.unwrap_or_else(|e| e.into_inner());
            if let Some(works) = chats.get_mut(&self.session_id) {
                works.remove(&self.mark);
                if works.is_empty() {
                    chats.remove(&self.session_id);
                }
            }
        }
        // No answer has ended, so there is no news of one.
        self.state.tell_chats_working(Some(EndedWork {
            session_id: std::mem::take(&mut self.session_id),
            state: mirk_core::SessionState::Idle,
        }));
    }
}

/// An answer that was stopped to make room, or a message that waited for its approval.
pub(crate) struct Stopped {
    task_id: String,
    /// What was written of it. Nobody has saved that yet.
    answer: Option<ChatMessageRecord>,
}

impl Stopped {
    /// With the task that it belongs to.
    fn text(&self) -> Option<(&str, &ChatMessageRecord)> {
        let answer = self.answer.as_ref()?;
        Some((&self.task_id, answer))
    }
}

/// The files that the person wants back too.
#[derive(Debug, Clone, Default, Deserialize)]
struct FilesToo {
    /// Of the list that the person saw. Without it only if no file stays behind.
    stamp: Option<String>,
    #[serde(default)]
    also: HashSet<String>,
}

impl From<FilesToo> for Go {
    fn from(files: FilesToo) -> Self {
        Self {
            only_if_clean: files.stamp.is_none(),
            stamp: files.stamp,
            also: files.also,
        }
    }
}

/// What became of the files, for [`FilesThen`].
#[derive(Default)]
struct FilesBack {
    note: Option<String>,
    is_whole: bool,
    /// There may be more changed files, and the person could not know that: an answer was stopped for it.
    is_unknown: bool,
}

fn files_then(back: &Option<FilesBack>) -> FilesThen<'_> {
    match back {
        None => FilesThen::Stay,
        Some(back) => FilesThen::Back {
            note: back.note.as_deref(),
            is_whole: back.is_whole,
        },
    }
}

/// The task of a session that works or waits for an approval.
fn task_at_work(session: &mirk_core::SessionMachine) -> Option<&str> {
    let task = session.active_task.as_ref();
    let task = task.filter(|_| session.state.is_locked())?;
    Some(&task.task_id)
}

fn working() -> Refused {
    Refused::new(
        "chat_is_working",
        "Mirk is working in this chat. Stop the answer first.",
    )
}

fn moved() -> Refused {
    Refused::new(
        "chat_moved",
        "Something else began in this chat, so nothing was replaced.",
    )
}

/// Chats whose messages are not Mirk's alone.
fn refuse_elsewhere(thread: &ChatThreadSummary) -> Result<(), Refused> {
    if cloud::is_cloud_chat(thread) || remote_sessions::is_claude(thread) {
        return Err(Refused::new(
            "cloud_chat_read_only",
            "This chat began elsewhere, so its messages cannot be edited here.",
        ));
    }
    Ok(())
}

/// Where the message stands, if it can be edited.
fn place_of_message(messages: &[ChatMessageRecord], id: &str) -> Result<usize, Refused> {
    let at = messages.iter().position(|message| message.message_id == id);
    let at = at.filter(|at| messages[*at].role == "user");
    let at = at.ok_or_else(|| Refused::not_found("This message is no longer in the chat."))?;
    let message = &messages[at];
    if message.selection_reason.as_deref() == Some(mirk_store::READ_DURING_ANSWER) {
        return Err(Refused::new(
            "during_answer",
            "The agent read this message while it was answering. Edit the message before it.",
        ));
    }
    if matches!(message.planning, Some(PlanMark::Started { .. })) {
        return Err(Refused::new(
            "starts_plan",
            "This message started a plan. Edit the message before the plan, or write a new one.",
        ));
    }
    let first = messages.first().map(|first| first.message_id.as_str());
    if first.is_some_and(|first| first.starts_with(agent_sessions::EARLIER_MESSAGES)) {
        return Err(Refused::new(
            "earlier_messages_missing",
            "Mirk does not have the beginning of this chat, so the agent would lose it. Write a new \
             message instead.",
        ));
    }
    Ok(at)
}

/// The chat is named after its first message.
fn title_from<'a>(messages: impl IntoIterator<Item = &'a ChatMessageRecord>) -> Option<String> {
    let mut messages = messages.into_iter();
    let first = messages.find(|message| message.role == "user")?;
    Some(mirk_bridge::chat_title(&first.content)).filter(|title| !title.is_empty())
}

fn new_title<'a>(old: &'a Option<String>, new: &'a Option<String>) -> Option<NewTitle<'a>> {
    let (old, new) = (old.as_deref()?, new.as_deref()?);
    Some(NewTitle { old, new })
}

impl AppState {
    /// Waits until nothing of the chat's last answer is left. Who comes meanwhile waits for the end of
    /// this.
    pub(crate) async fn hold_chat(
        &self,
        thread: &ChatThreadSummary,
    ) -> (ChatHold, Result<(), Refused>) {
        let session_id = &thread.session_id;
        let mark = new_id("hold");
        {
            let chats = self.in_flight_chats.lock();
            let mut chats = chats.unwrap_or_else(|e| e.into_inner());
            let works = chats.entry(session_id.clone()).or_default();
            works.insert(mark.clone());
        }
        self.tell_chats_working(None);
        let hold = ChatHold {
            state: self.clone(),
            session_id: session_id.clone(),
            mark,
            _worker: self.chat_worker(session_id).lock_owned().await,
        };
        let free = self.wait_for_free_chat(&thread.thread_id).await;
        let free = free.map_err(|err| Refused::new("still_ending", err.to_string()));
        (hold, free)
    }

    /// The same for a chat in which nothing works, with the chat as it is then.
    pub(crate) async fn hold_idle_chat(
        &self,
        thread: &ChatThreadSummary,
    ) -> Result<(ChatHold, ChatThreadSummary), Refused> {
        let session_id = &thread.session_id;
        self.heal_stranded_chat_session(session_id);
        let session = self.store.get_or_create_session(session_id)?;
        if task_at_work(&session).is_some() || self.has_chat_worker(session_id) {
            return Err(working());
        }
        let (hold, free) = self.hold_chat(thread).await;
        free?;
        let session = self.store.get_or_create_session(session_id)?;
        if task_at_work(&session).is_some() {
            return Err(moved());
        }
        Ok((hold, thread_in(self, &thread.thread_id)?))
    }

    /// The sessions of the chat in which something may still run.
    pub(crate) fn live_sessions(&self, thread_id: &str) -> Vec<String> {
        let mut sessions = self.sessions_with_background_work(thread_id);
        let last = self.store.agent_session_of(thread_id, "claude");
        sessions.extend(last.ok().flatten());
        sessions.sort_unstable();
        sessions.dedup();
        sessions
    }

    /// What an agent has left running in the chat, such as a dev server. It belongs to a session that
    /// the chat gives up, so nobody could stop it any more.
    pub(crate) fn left_running(&self, thread_id: &str) -> Vec<String> {
        let tasks = self.background_work(thread_id).into_iter();
        let tasks = tasks.filter(|task| task.ended.is_none());
        tasks.map(|task| task.title).collect()
    }

    pub(crate) async fn end_left_running(&self, thread_id: &str) {
        for session in self.live_sessions(thread_id) {
            agents::let_go(&session);
        }
        let ends = async {
            while !self.left_running(thread_id).is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        // What does not end holds up the restoring by itself.
        let _ = tokio::time::timeout(LEFT_RUNNING_ENDS_IN, ends).await;
    }

    /// Stops what runs in a chat that is about to be deleted.
    pub(crate) fn stop_for_good(&self, thread: &ChatThreadSummary) -> Option<Stopped> {
        let session = self.store.get_or_create_session(&thread.session_id).ok();
        let task_id = session.and_then(|session| task_at_work(&session).map(str::to_string));
        let answer = self.stop_answer(&thread.session_id, true);
        let task_id = task_id?;
        let answer = answer.filter(|(task, _)| *task == task_id);
        Some(Stopped {
            answer: answer.map(|(_, answer)| answer),
            task_id,
        })
    }

    /// Nothing was replaced, but an answer was stopped for it: it ends like one that the person
    /// stopped, except that no waiting message begins.
    pub(crate) fn give_up(&self, thread: &ChatThreadSummary, stopped: &Option<Stopped>) {
        let Some(stopped) = stopped else { return };
        let session_id = &thread.session_id;
        let session = self.store.get_or_create_session(session_id);
        let is_it = session.is_ok_and(|now| task_at_work(&now) == Some(&stopped.task_id));
        if !is_it {
            return;
        }
        let paused = self
            .store
            .stop_and_pause(session_id, "Stopped by user", stopped.text());
        match paused {
            Ok(machine) => {
                self.forget_approval(session_id);
                self.broadcast_session_snapshot(&machine);
                self.tell_chat_changed(thread);
            }
            Err(err) => warn!("Ending a stopped answer failed: {err:#}"),
        }
    }

    /// Brings the files back that come before `at`. Nothing in the chat has been replaced yet.
    async fn files_back(
        &self,
        thread: &ChatThreadSummary,
        at: &At,
        files: FilesToo,
    ) -> Result<FilesBack, Refused> {
        let go: Go = files.into();
        let was_shown = go.stamp.is_some();
        let not_done =
            |why: Refused| why.after("The files were not restored, so nothing was sent.");
        let may = self.may_restore(thread, at, &go).await;
        may.map_err(not_done)?;
        self.end_left_running(&thread.thread_id).await;
        let done = self.restore_files(thread, at, go).await;
        let done = done.map_err(not_done)?;
        Ok(FilesBack {
            note: done.task,
            is_whole: done.is_whole,
            is_unknown: !done.knows_all && !was_shown,
        })
    }

    /// The chat has changed in its middle.
    fn tell_replaced(&self, thread: &ChatThreadSummary, machine: &mirk_core::SessionMachine) {
        self.forget_approval(&thread.session_id);
        self.broadcast_session_snapshot(machine);
        self.tell_chat_changed(thread);
        if let Err(err) = self.store.take_chat_back(&thread.thread_id) {
            warn!("Taking a chat back into the list failed: {err:#}");
        }
        self.tell_chats_changed();
    }

    /// Returns what became of the files that the person wanted back too.
    async fn correct(
        &self,
        thread: ChatThreadSummary,
        message_id: String,
        mut body: CorrectBody,
        task_id: String,
    ) -> Result<Option<FilesBack>, Refused> {
        let (thread_id, session_id) = (&thread.thread_id, &thread.session_id);
        refuse_elsewhere(&thread)?;
        body.message.handoff = false;
        body.message.starts_plan = None;
        self.accepts(&thread, &body.message)?;
        if body.message.prompt.trim().eq_ignore_ascii_case("/compact") {
            return Err(Refused::bad_request("Write /compact in the message box."));
        }
        self.heal_stranded_chat_session(session_id);
        let mut messages = self.store.list_messages(thread_id)?;
        messages.truncate(place_of_message(&messages, &message_id)?);
        if let Some(why) = self.why_not_corrected(&thread, &body, messages).await {
            return Err(Refused::new("cannot_plan", why));
        }
        let only_looks = body.message.plan_first;
        self.settle_beside(&thread, body.message.beside, only_looks)
            .await?;

        let session = self.store.get_or_create_session(session_id)?;
        let at_work = task_at_work(&session).map(str::to_string);
        let is_working = at_work.is_some() || self.has_chat_worker(session_id);
        if is_working && !body.stop {
            return Err(working());
        }
        let at = At::Message(message_id.clone());
        if is_working && body.files.is_some() {
            let plan = self.plan_restore(&thread, &at).await?;
            if plan.others_work() {
                let words = "Another chat is working in this folder, so the files cannot go back \
                             now.";
                return Err(Refused::new("busy", words).with(plan));
            }
        }

        // Nothing may wait between this and the stop: another answer could begin.
        let now = self.store.get_or_create_session(session_id)?;
        if task_at_work(&now).is_some_and(|task| Some(task) != at_work.as_deref()) {
            return Err(moved());
        }
        let stopped = at_work.map(|task_id| {
            let answer = self.stop_answer(session_id, false);
            let answer = answer.filter(|(task, _)| *task == task_id);
            Stopped {
                task_id,
                answer: answer.map(|(_, answer)| answer),
            }
        });
        // Until it is in its place, also Stop or the end of Mirk must not take it away.
        if let Some((task, answer)) = stopped.as_ref().and_then(Stopped::text) {
            if let Err(err) = self.store.keep_unsaved_answer(session_id, task, answer) {
                warn!("Keeping a stopped answer failed: {err:#}");
            }
        }
        let (hold, free) = self.hold_chat(&thread).await;
        let done = match free {
            Ok(()) => {
                let it = (&*message_id, &*task_id);
                self.replace(&thread, it, &at, body, &stopped).await
            }
            Err(why) => Err(why),
        };
        let files = match done {
            Ok(files) => files,
            Err(why) => {
                self.give_up(&thread, &stopped);
                return Err(why.stopped(stopped.is_some()));
            }
        };
        // It waits until the chat is free.
        drop(self.spawn_chat_turn(session_id.clone(), task_id));
        drop(hold);
        Ok(files)
    }

    /// Why the corrected message could only fail: it asks for a plan, and the chosen model makes none.
    /// An "ok" below a plan starts that one, which every model can do.
    async fn why_not_corrected(
        &self,
        thread: &ChatThreadSummary,
        body: &CorrectBody,
        mut earlier: Vec<ChatMessageRecord>,
    ) -> Option<String> {
        if !body.message.plan_first || thread.computer.is_some() {
            return None;
        }
        MirkStore::tell_plan_states(&mut earlier);
        let mut message = body.message.clone();
        let free = mirk_core::SessionMachine::new(&thread.session_id);
        planning::settle(&mut message, &free, &earlier).ok()?;
        match message.plan_first {
            true => self.why_not_planned(&message).await,
            false => None,
        }
    }

    /// The part of [`Self::correct`] for which the chat is held.
    async fn replace(
        &self,
        thread: &ChatThreadSummary,
        (message_id, task_id): (&str, &str),
        at: &At,
        mut body: CorrectBody,
        stopped: &Option<Stopped>,
    ) -> Result<Option<FilesBack>, Refused> {
        let (thread_id, session_id) = (&thread.thread_id, &thread.session_id);
        let session = self.store.get_or_create_session(session_id)?;
        let at_work = task_at_work(&session);
        let wanted = stopped.as_ref().map(|stopped| stopped.task_id.as_str());
        if at_work.is_some() && at_work != wanted {
            return Err(moved());
        }
        // What was written in a terminal belongs to what is replaced.
        self.sync_before_turn(thread).await;
        let files = match body.files.take() {
            Some(files) => Some(self.files_back(thread, at, files).await?),
            None => None,
        };
        let has_files = files.as_ref().is_some_and(|files| files.note.is_some());
        let but_files = |why: Refused| match has_files {
            true => why.after("The files were restored, but the message was not sent."),
            false => why,
        };

        let messages = self.store.list_messages(thread_id)?;
        let place = place_of_message(&messages, message_id).map_err(but_files)?;
        let mut earlier = messages[..place].to_vec();
        MirkStore::tell_plan_states(&mut earlier);
        let message = &mut body.message;
        // Nothing runs any more when it begins.
        let free = mirk_core::SessionMachine {
            state: SessionState::Idle,
            active_task: None,
            ..session.clone()
        };
        planning::settle(message, &free, &earlier)
            .map_err(|why| but_files(Refused::new(why.code, why.error)))?;
        let is_first = !earlier.iter().any(|message| message.role == "user");
        let old = title_from(&messages).filter(|_| is_first);
        let new = Some(mirk_bridge::chat_title(&message.prompt)).filter(|new| !new.is_empty());

        let sessions = self.live_sessions(thread_id);
        let mode = message.permission_mode;
        let mode = mode.unwrap_or(mirk_core::PermissionMode::Ask);
        let answer = stopped.as_ref().and_then(Stopped::text);
        let corrected = self.store.correct_message(Correction {
            version_id: &new_id("v"),
            thread_id,
            message_id,
            seen: session.transition_seq,
            stopped: answer,
            files: files_then(&files),
            title: new_title(&old, &new),
            task_id,
            prompt: &message.prompt,
            requires_approval_on_commit: mirk_core::requires_approval_for_mode(
                &message.prompt,
                mode,
            ),
            chat: ChatTurn {
                thread_id: thread_id.clone(),
                request: serde_json::to_value(&*message).map_err(anyhow::Error::from)?,
                approval: ExecutionApproval::NotRequested,
                claimed: false,
                needs_resubmission: false,
            },
        })?;
        let (machine, begun) = match corrected {
            Corrected::Done(machine, begun) => (machine, begun),
            Corrected::Gone => {
                let gone = Refused::not_found("This message is no longer in the chat.");
                return Err(but_files(gone));
            }
            Corrected::Moved => return Err(but_files(moved())),
        };
        for session in sessions {
            agents::let_go(&session);
        }
        if let Some(record) = begun {
            let _ = self.events_tx.send(ServerWsEvent::StateTransitioned {
                session_id: session_id.clone(),
                record,
                state: machine.state,
                pending_count: machine.pending_queue.len(),
            });
        }
        self.tell_replaced(thread, &machine);
        Ok(files)
    }

    async fn use_version(
        &self,
        thread: &ChatThreadSummary,
        version_id: &str,
        files: Option<FilesToo>,
    ) -> Result<(), Refused> {
        let (thread_id, session_id) = (&thread.thread_id, &thread.session_id);
        refuse_elsewhere(thread)?;
        let (_hold, _) = self.hold_idle_chat(thread).await?;
        let gone = || Refused::not_found("This version is no longer in the chat.");
        let session = self.store.get_or_create_session(session_id)?;
        self.sync_before_turn(thread).await;
        let versions = self.store.chat_versions(thread_id)?;
        let version = versions.iter().find(|version| version.id == version_id);
        let version = version.ok_or_else(gone)?;
        let files = match files {
            Some(files) => {
                let at = At::Version(version_id.to_string());
                Some(self.files_back(thread, &at, files).await?)
            }
            None => None,
        };
        let has_files = files.as_ref().is_some_and(|files| files.note.is_some());
        let but_files = |why: Refused| match has_files {
            true => why.after("The files were restored, but the version was not used."),
            false => why,
        };
        let now = self.store.list_messages(thread_id)?;
        let earlier = now.iter().take_while(|m| m.message_id != version.at);
        let is_first = !earlier.into_iter().any(|message| message.role == "user");
        let old = title_from(&now).filter(|_| is_first);
        let new = title_from(&self.store.messages_of_version(thread_id, version_id)?);
        let sessions = self.live_sessions(thread_id);
        let used = self.store.use_version(
            thread_id,
            version_id,
            session.transition_seq,
            files_then(&files),
            new_title(&old, &new),
            &new_id("v"),
        )?;
        let machine = match used {
            Corrected::Done(machine, _) => machine,
            Corrected::Gone => return Err(but_files(gone())),
            Corrected::Moved => return Err(but_files(moved())),
        };
        for session in sessions {
            agents::let_go(&session);
        }
        self.tell_replaced(thread, &machine);
        Ok(())
    }
}

#[derive(Deserialize)]
pub(crate) struct CorrectBody {
    /// What takes the place of the old message, with the settings of a new one.
    #[serde(flatten)]
    message: PostThreadMessageBody,
    /// An answer that runs is stopped for it.
    #[serde(default)]
    stop: bool,
    /// `None`: the files stay as they are.
    #[serde(default)]
    files: Option<FilesToo>,
}

/// What the page shows at an open message. `plan`: the files that can go back with it.
#[derive(Serialize)]
pub(crate) struct Opened {
    prompt: String,
    pictures: Vec<String>,
    plan_first: bool,
    /// So many messages below it make way.
    replaces: usize,
    /// The list of files can only be made when the answer has ended.
    is_working: bool,
    ends: Vec<String>,
    plan: Option<Plan>,
    /// Why there is no list.
    no_plan: Option<String>,
}

pub(crate) async fn open_handler(
    AxumPath((thread_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<Opened>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    refuse_elsewhere(&thread)?;
    let messages = state.store.list_messages(&thread_id)?;
    let at = place_of_message(&messages, &message_id)?;
    let message = &messages[at];
    // What Mirk wrote into the project stays in the chat, with its Undo.
    let stays = |message: &&ChatMessageRecord| {
        let work = message.work.as_ref();
        let note = work.and_then(|work| work.by_mirk.as_ref());
        note.is_some_and(|note| !note.is_undone)
    };
    let later = messages[at + 1..].iter().filter(|m| !stays(m));
    let session = state.store.get_or_create_session(&thread.session_id)?;
    let is_working = task_at_work(&session).is_some() || state.has_chat_worker(&thread.session_id);
    let plan = state.plan_restore(&thread, &At::Message(message_id)).await;
    let (plan, no_plan) = match plan {
        Ok(plan) => (Some(plan), None),
        Err(why) => (None, Some(why.words)),
    };
    Ok(Json(Opened {
        prompt: message.content.clone(),
        pictures: message.pictures.clone(),
        plan_first: message.planning == Some(PlanMark::Asked),
        replaces: later.filter(|m| Note::is_talk(&m.message_id)).count(),
        is_working,
        ends: state.left_running(&thread_id),
        plan,
        no_plan,
    }))
}

pub(crate) async fn correct_handler(
    AxumPath((thread_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CorrectBody>,
) -> Result<Response, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let name = repeats::id_of(&headers);
    let is_named = name.is_some();
    let task_id = name.map_or_else(|| new_id("t"), |id| format!("t-{id}"));
    let session_id = thread.session_id.clone();
    let mut files = None;
    if !is_named || !state.store.knows_task(&session_id, &task_id)? {
        let task_id = task_id.clone();
        // A page that is closed meanwhile does not leave it half done.
        let run = async move { state.correct(thread, message_id, body, task_id).await };
        files = tokio::spawn(run).await.map_err(anyhow::Error::from)??;
    }
    let answer = serde_json::json!({
        "status": "started",
        "task_id": task_id,
        "thread_id": thread_id,
        "session_id": session_id,
        "files_unknown": files.as_ref().is_some_and(|files| files.is_unknown),
        "files_back": files.is_some_and(|files| files.note.is_some()),
    });
    Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
}

pub(crate) async fn version_handler(
    AxumPath((thread_id, version_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, Refused> {
    thread_in(&state, &thread_id)?;
    let versions = state.store.chat_versions(&thread_id)?;
    let version = versions
        .into_iter()
        .find(|version| version.id == version_id);
    let gone = || Refused::not_found("This version is no longer in the chat.");
    let version = version.ok_or_else(gone)?;
    let messages = state.store.messages_of_version(&thread_id, &version_id)?;
    Ok(Json(serde_json::json!({
        "version": version,
        "messages": marked(&messages),
        "ends": state.left_running(&thread_id),
    })))
}

#[derive(Default, Deserialize)]
pub(crate) struct UseBody {
    #[serde(default)]
    files: Option<FilesToo>,
}

pub(crate) async fn use_handler(
    AxumPath((thread_id, version_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(body): Json<UseBody>,
) -> Result<Json<serde_json::Value>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let run = async move { state.use_version(&thread, &version_id, body.files).await };
    tokio::spawn(run).await.map_err(anyhow::Error::from)??;
    Ok(Json(serde_json::json!({ "status": "used" })))
}
