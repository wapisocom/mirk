//! What a running answer has shown so far. Stop, an error or the end of Mirk must not take away what
//! the person has already read.

use super::*;
use mirk_store::PipelineStepSummary;

const STOPPED: &str = "You stopped this answer. Files may already have been changed.";
const CLOSED: &str =
    "Mirk was closed before this answer was done. Files may already have been changed.";

/// By session of the chat.
#[derive(Default)]
pub(crate) struct Drafts(Mutex<HashMap<String, Draft>>);

#[derive(Clone, Default)]
pub(crate) struct Draft {
    task_id: String,
    thread_id: String,
    model_slug: String,
    model_name: String,
    effort: String,
    /// Passes or relay steps that are done, or the whole answer while a Judge reads it.
    finished: String,
    /// Finished steps of a relay, and the one that runs now.
    steps: Vec<PipelineStepSummary>,
    running_step: Option<PipelineStepSummary>,
    /// Why the chat's session at the tool ends with another text, see [`Draft::is_reworked`].
    reworked: Option<&'static str>,
    text: String,
    /// The tool showed that it has the message: it wrote, did something or asked.
    worked: bool,
}

impl Drafts {
    fn all(&self) -> std::sync::MutexGuard<'_, HashMap<String, Draft>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn begin(&self, session_id: &str, task_id: &str, thread_id: &str) {
        let draft = Draft {
            task_id: task_id.to_string(),
            thread_id: thread_id.to_string(),
            ..Default::default()
        };
        self.all().insert(session_id.to_string(), draft);
    }

    /// A late sign of a stopped task must not touch the draft of the next one.
    pub(crate) fn change(&self, session_id: &str, task_id: &str, change: impl FnOnce(&mut Draft)) {
        let mut all = self.all();
        if let Some(draft) = all.get_mut(session_id).filter(|d| d.task_id == task_id) {
            change(draft);
        }
    }

    pub(crate) fn get(&self, session_id: &str) -> Option<Draft> {
        self.all().get(session_id).cloned()
    }

    /// Notes the text of the unfinished part. Returns the answer up to now, or nothing when the task
    /// is over.
    pub(crate) fn shows(&self, session_id: &str, task_id: &str, text: String) -> Option<String> {
        let mut whole = None;
        self.change(session_id, task_id, |draft| {
            whole = Some(draft.whole(&text));
            draft.shows(text);
        });
        whole
    }

    pub(crate) fn remove(&self, session_id: &str, task_id: &str) -> Option<Draft> {
        let mut all = self.all();
        all.get(session_id).filter(|d| d.task_id == task_id)?;
        all.remove(session_id)
    }
}

impl AppState {
    /// Changes the draft of a turn and keeps it on disk too: a crash must not take it away. The pages hear
    /// of it, because a correction or the end of a pass has no text of its own that is told.
    pub(crate) fn keep_draft(
        &self,
        session_id: &str,
        task_id: &str,
        change: impl FnOnce(&mut Draft),
    ) {
        self.drafts.change(session_id, task_id, change);
        let draft = self.drafts.get(session_id);
        if let Some(draft) = draft.filter(|d| d.task_id == task_id) {
            self.tell_changed_text(session_id, task_id, draft.shown());
            self.save_draft(session_id, draft);
        }
    }

    /// For the next start of Mirk, which writes it into the chat.
    pub(crate) fn save_draft(&self, session_id: &str, draft: Draft) {
        let task_id = draft.task_id.clone();
        let Some(answer) = draft.closed() else { return };
        if let Err(err) = self
            .store
            .keep_unsaved_answer(session_id, &task_id, &answer)
        {
            warn!("Could not keep an unfinished answer: {err:#}");
        }
    }
}

impl Draft {
    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    pub(crate) fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// A provider call begins.
    pub(crate) fn runs(&mut self, spec: &ProviderModelSpec, effort: &str) {
        self.model_slug.clone_from(&spec.slug);
        self.model_name.clone_from(&spec.name);
        self.effort = effort.to_string();
        self.text.clear();
        if let Some(step) = &mut self.running_step {
            step.model_slug.clone_from(&spec.slug);
            step.model_name.clone_from(&spec.name);
            step.effort = effort.to_string();
        }
    }

    pub(crate) fn runs_step(&mut self, step: PipelineStepSummary) {
        self.running_step = Some(step);
    }

    /// The session of the tool gets another text for the finished answer.
    pub(crate) fn is_reworked(&mut self) {
        self.reworked = Some("The corrections were stopped before they were done.");
    }

    /// The corrected answer takes the place of the first one. `is_apart`: the chat's session at the
    /// tool ends with another text.
    pub(crate) fn was_corrected(&mut self, whole: String, is_apart: bool) {
        self.finishes(whole, &[]);
        let why = "This answer was stopped before the Judge had read it.";
        self.reworked = is_apart.then_some(why);
    }

    pub(crate) fn works(&mut self) {
        self.worked = true;
    }

    pub(crate) fn shows(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.worked |= !self.text.trim().is_empty();
    }

    /// A pass, a relay step or the answer is done. `whole`: the answer up to here.
    pub(crate) fn finishes(&mut self, whole: String, steps: &[PipelineStepSummary]) {
        self.worked = true;
        self.finished = redact_sensitive_text(&whole);
        self.text.clear();
        self.steps = steps.to_vec();
        self.running_step = None;
    }

    /// All that the person has to see of the answer now, with `text` as its unfinished part.
    fn whole(&self, text: &str) -> String {
        let parts = [self.finished.trim(), text].into_iter();
        let parts: Vec<&str> = parts.filter(|p| !p.trim().is_empty()).collect();
        parts.join("\n\n")
    }

    fn shown(&self) -> String {
        self.whole(&redact_sensitive_text(&self.text))
    }

    /// For a page that opens the chat while the answer is being written. `hears`: the task whose text
    /// it gets from the events.
    pub(crate) fn live(&self, hears: Option<&str>) -> serde_json::Value {
        if hears == Some(&self.task_id) {
            return serde_json::json!({ "is_heard": true, "model_name": self.model_name });
        }
        serde_json::json!({ "text": self.shown(), "model_name": self.model_name })
    }

    /// What `slug` had written of the part that is not finished; empty when there is nothing.
    pub(crate) fn unfinished(&self, slug: &str) -> String {
        let mut text = self.text.clone();
        mirk_bridge::take_finished_steps(&mut text);
        if self.model_slug != slug || text.trim().is_empty() {
            return String::new();
        }
        redact_sensitive_text(text.trim())
    }

    /// The answer up to now: the finished passes and the one that is being written.
    pub(crate) fn visible_text(&self) -> String {
        self.whole(&self.unfinished(&self.model_slug))
    }

    /// The message that stays in the chat after Stop. `None`: the tool never showed that it has the
    /// message, so there is nothing to keep.
    pub(crate) fn stopped(self) -> Option<ChatMessageRecord> {
        self.ended(STOPPED)
    }

    /// The same for an answer that ended together with Mirk.
    pub(crate) fn closed(self) -> Option<ChatMessageRecord> {
        self.ended(CLOSED)
    }

    /// The same for a turn that Mirk could not end.
    pub(crate) fn broken_by(self, why: &str) -> Option<ChatMessageRecord> {
        self.ended(why)
    }

    fn ended(self, why: &str) -> Option<ChatMessageRecord> {
        if !self.worked {
            return None;
        }
        let mut content = self.visible_text();
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(&format!("> {why}"));
        let mut steps = self.steps;
        steps.extend(self.running_step);
        let mut names: Vec<&str> = steps.iter().map(|s| s.model_name.as_str()).collect();
        if names.is_empty() {
            names.push(&self.model_name);
        }
        Some(ChatMessageRecord {
            message_id: new_id("m"),
            thread_id: self.thread_id,
            seq: 0,
            role: "assistant".to_string(),
            content,
            model_name: Some(names.join(" → ")),
            model_slug: Some(self.model_slug),
            effort: Some(self.effort),
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: (self.reworked.is_some() || !steps.is_empty())
                .then(|| stopped_verdict(steps, self.reworked)),
            pictures: Vec::new(),
            work: Some(AnswerWork::of(&self.task_id)),
            planning: None,
            plan_state: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        })
    }
}

/// For a stopped relay or rework. It also tells that no session of the chat holds this answer.
fn stopped_verdict(
    pipeline_steps: Vec<PipelineStepSummary>,
    reworked: Option<&str>,
) -> ArbiterVerdictData {
    ArbiterVerdictData {
        judge_model_slug: "mirk-internal-arbiter".to_string(),
        judge_model_name: "Mirk Arbiter".to_string(),
        verdict: "unverified".to_string(),
        score: 0.0,
        min_required: MIN_ARBITER_SCORE,
        summary: reworked
            .unwrap_or("This relay was stopped before it was done.")
            .to_string(),
        issues: Vec::new(),
        role_reason: String::new(),
        execution_score: None,
        routing_score: None,
        data_flow_score: None,
        refinement_applied: false,
        refined_in_session: reworked.is_some(),
        pipeline_steps,
        criteria: Vec::new(),
        judge_unscored: true,
        findings: Vec::new(),
        initial_score: None,
        tests: None,
        only_tests_failed: false,
        course: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "sess-end";

    /// A chat in which "Write it" is being answered and "And then" waits in the queue. The guard is
    /// what the task of the running turn holds.
    fn answering() -> (AppState, ChatTurnExecutionGuard) {
        let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap());
        state.store.create_thread("end", "demo", "End").unwrap();
        for (task_id, prompt) in [("t1", "Write it"), ("t2", "And then")] {
            let chat = ChatTurn {
                thread_id: "end".to_string(),
                request: serde_json::json!({ "prompt": prompt }),
                approval: ExecutionApproval::NotRequested,
                claimed: false,
                needs_resubmission: false,
            };
            let from = ClientOrigin::DesktopStudio;
            state
                .store
                .submit_with_chat(SESSION, task_id, prompt, from, false, Some(chat))
                .unwrap();
        }
        state.store.claim_chat_turn(SESSION, "t1").unwrap().unwrap();
        let ready = SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        };
        state.store.apply_event(SESSION, ready).unwrap();
        let running = HashSet::from(["t1".to_string()]);
        let mut chats = state.in_flight_chats.lock().unwrap();
        chats.insert(SESSION.to_string(), running);
        drop(chats);
        state.drafts.begin(SESSION, "t1", "end");
        let guard = ChatTurnExecutionGuard {
            state: state.clone(),
            session_id: SESSION.to_string(),
            task_id: "t1".to_string(),
            finished_cleanly: false,
        };
        (state, guard)
    }

    /// The texts of the chat after the next start of Mirk.
    fn after_a_start(state: &AppState) -> Vec<String> {
        state.store.recover_interrupted_sessions_on_boot().unwrap();
        let session = state.store.get_or_create_session(SESSION).unwrap();
        assert_eq!(session.state, SessionState::Idle);
        assert!(session.pending_queue.is_empty());
        let messages = state.store.list_messages("end").unwrap();
        messages.into_iter().map(|m| m.content).collect()
    }

    #[test]
    fn the_visible_text_is_all_that_was_written_so_far() {
        let mut draft = Draft::default();
        assert_eq!(draft.visible_text(), "");
        draft.shows("The first pass.\n");
        assert_eq!(draft.visible_text(), "The first pass.");
        draft.finishes("The first pass.".to_string(), &[]);
        assert_eq!(draft.visible_text(), "The first pass.");
        draft.shows("The key is sk-ant-1234567890abcdef");
        let text = draft.visible_text();
        assert!(text.starts_with("The first pass.\n\nThe key is"), "{text}");
        assert!(!text.contains("1234567890abcdef"), "{text}");
        assert!(!text.contains(STOPPED), "{text}");
    }

    #[tokio::test]
    async fn closing_keeps_the_answer_and_starts_nothing_from_the_queue() {
        let (state, guard) = answering();
        state.drafts.change(SESSION, "t1", |d| {
            d.finishes("One.".to_string(), &[]);
            d.shows("Two, and");
        });
        state.request_shutdown();
        // The end of the runtime drops the task.
        drop(guard);
        let session = state.store.get_or_create_session(SESSION).unwrap();
        assert_eq!(
            session.pending_queue.len(),
            1,
            "it waits for the next start"
        );
        let texts = after_a_start(&state);
        let kept = format!("One.\n\nTwo, and\n\n> {CLOSED}");
        assert_eq!(texts[..3], ["Write it", &kept, "And then"]);
        assert!(texts[3].contains("so it did not run"), "{texts:?}");
        assert_eq!(texts.len(), 4);
    }

    #[tokio::test]
    async fn a_crash_keeps_the_passes_that_were_done() {
        let (state, _guard) = answering();
        state.keep_draft(SESSION, "t1", |d| d.finishes("One.".to_string(), &[]));
        state.drafts.change(SESSION, "t1", |d| d.shows("Two, and"));
        let kept = format!("One.\n\n> {CLOSED}");
        assert_eq!(after_a_start(&state)[..2], ["Write it", &kept]);
    }

    #[tokio::test]
    async fn a_closing_mirk_begins_no_message_and_no_review() {
        let (state, mut guard) = answering();
        guard.finished_cleanly = true;
        state.request_shutdown();
        let reason = "broken off".to_string();
        let failed = SessionEvent::TaskFailed { reason };
        // The turn ends by itself while Mirk closes, and the next message leaves the queue.
        state.handle_apply_event(SESSION, failed).unwrap();
        let begun = state.spawn_chat_turn(SESSION.to_string(), "t2".to_string());
        let answer = begun.await.unwrap();
        assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
        let session = state.store.get_or_create_session(SESSION).unwrap();
        let next = session.active_task.unwrap();
        assert_eq!(next.task_id, "t2");
        assert!(!next.chat.unwrap().claimed);
        let texts = after_a_start(&state);
        assert_eq!(texts[0], "And then");
        assert!(texts[1].contains("so it did not run"), "{texts:?}");

        let review = async { panic!("it must not begin") };
        let review: Result<()> = state.unless_closing(review).await;
        assert!(review.is_err());
    }

    #[tokio::test]
    async fn a_command_of_the_model_ends_with_its_turn() {
        let (state, guard) = answering();
        let root = std::env::temp_dir();
        let command = mirk_bridge::MorseLiveProgress::TerminalCommand {
            cmd_id: "c1".to_string(),
            phase: "started".to_string(),
            cwd: ".".to_string(),
            command: "npm run dev".to_string(),
            chunk: None,
            exit_code: None,
            duration_ms: None,
        };
        let (hub, events) = (&state.terminals, &state.events_tx);
        hub.record_ai_progress("end", SESSION, &root, &command, events);
        let mut news = events.subscribe();
        // As Stop does it.
        state.stop_running_turn(SESSION, false);
        drop(guard);
        let entry = hub.snapshot("end", &root).entries.pop().unwrap();
        assert_eq!((entry.running, entry.exit_code), (false, Some(130)));
        let told = std::iter::from_fn(|| news.try_recv().ok()).any(|event| {
            matches!(event, ServerWsEvent::TerminalEvent { phase, cmd_id, .. }
                if phase == "exited" && cmd_id == "c1")
        });
        assert!(told, "the page learns it too");
        let capsule = hub.build_ai_context_capsule("end", &root, None).unwrap();
        assert!(!capsule.contains("RUNNING"), "{capsule}");
    }
}
