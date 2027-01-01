//! The steps of a running answer. They are written in groups, and the open page gets the same groups.

use super::agent_turns::{locked, Purpose};
use super::*;
use axum::response::Response;
use mirk_bridge::agents::{StepNews, StepWhat};
use mirk_core::steps::{AnswerWork, StepKind, StepState, TurnStep, LISTED_STEPS};
use mirk_store::StepRow;
use std::collections::BTreeMap;
use std::time::Instant;

const GROUP: Duration = Duration::from_millis(500);
/// The characters of all outputs of an answer.
const MOST_OUTPUT: usize = 1_000_000;

/// By session of the chat.
#[derive(Default)]
pub(crate) struct StepLogs(Mutex<HashMap<String, Arc<StepLog>>>);

pub(crate) struct StepLog {
    store: MirkStore,
    events_tx: broadcast::Sender<ServerWsEvent>,
    session_id: String,
    thread_id: String,
    task_id: String,
    steps: Mutex<Steps>,
    /// Held while a group is written: groups keep their order, and the end waits for the last one.
    writing: Mutex<()>,
}

#[derive(Default)]
struct Steps {
    is_closed: bool,
    /// The call that runs. News of one that is over come too late.
    call: u32,
    /// "Step 2 of 3 · Write the tests", for the steps of a relay.
    part: String,
    /// By the id that the tool gave them in this call.
    numbers: HashMap<String, u32>,
    last: u32,
    /// Steps that are not over, with their begin.
    open: BTreeMap<u32, (TurnStep, Instant)>,
    /// What is not written yet.
    changed: BTreeMap<u32, StepRow>,
    is_due: bool,
    /// The characters of all outputs so far.
    printed: usize,
    /// The numbers as they were written last.
    work: AnswerWork,
}

/// The steps of one call of a tool.
#[derive(Clone)]
pub(crate) struct CallSteps {
    log: Arc<StepLog>,
    call: u32,
    who: String,
}

impl StepLogs {
    /// The message begins to run. What a first try of it did goes away.
    pub fn begin(
        &self,
        state: &AppState,
        thread: &mirk_store::ChatThreadSummary,
        task_id: &str,
    ) -> Arc<StepLog> {
        if let Err(err) = state.store.begin_steps(&thread.thread_id, task_id) {
            warn!("Could not remove the steps of a first try: {err:#}");
        }
        let log = Arc::new(StepLog {
            store: state.store.clone(),
            events_tx: state.events_tx.clone(),
            session_id: thread.session_id.clone(),
            thread_id: thread.thread_id.clone(),
            task_id: task_id.to_string(),
            steps: Mutex::new(Steps {
                work: AnswerWork::of(task_id),
                ..Steps::default()
            }),
            writing: Mutex::default(),
        });
        locked(&self.0).insert(thread.session_id.clone(), log.clone());
        log
    }

    /// Nothing more is added, and everything is written. `task_id: None`: whichever runs.
    pub fn end(&self, session_id: &str, task_id: Option<&str>) {
        let log = locked(&self.0).get(session_id).cloned();
        let log = log.filter(|log| task_id.is_none_or(|id| log.task_id == id));
        if let Some(log) = log {
            // It stays in the list until it is written, so that a second one who ends it waits too.
            log.close();
            locked(&self.0).retain(|_, other| !Arc::ptr_eq(other, &log));
        }
    }

    /// The numbers of the running answer.
    pub fn live(&self, session_id: &str) -> Option<AnswerWork> {
        let log = locked(&self.0).get(session_id).cloned()?;
        let work = locked(&log.steps).work.clone();
        Some(work)
    }
}

impl StepLog {
    /// Which part of a relay comes next.
    pub fn part(&self, name: &str) {
        let name = mirk_bridge::redact_sensitive_text(name);
        locked(&self.steps).part = name.chars().take(200).collect();
    }

    /// A tool begins to work. The one before it is over.
    pub fn call(self: &Arc<Self>, purpose: Purpose, model: &str) -> CallSteps {
        self.call_ends();
        let steps = locked(&self.steps);
        let who = match purpose {
            Purpose::Step => format!("{} · {model}", steps.part),
            Purpose::Rework => format!("Correction · {model}"),
            Purpose::Answer | Purpose::Review => model.to_string(),
        };
        CallSteps {
            log: self.clone(),
            call: steps.call,
            who,
        }
    }

    pub fn call_ends(self: &Arc<Self>) {
        let mut steps = locked(&self.steps);
        steps.call_ends();
        self.write_soon(&mut steps);
    }

    fn close(&self) {
        let mut steps = locked(&self.steps);
        if !std::mem::replace(&mut steps.is_closed, true) {
            steps.call_ends();
        }
        drop(steps);
        self.write();
    }

    fn write_soon(self: &Arc<Self>, steps: &mut Steps) {
        if steps.changed.is_empty() || std::mem::replace(&mut steps.is_due, true) {
            return;
        }
        let log = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(GROUP).await;
            log.write();
        });
    }

    fn write(&self) {
        let _one_at_a_time = locked(&self.writing);
        let rows: Vec<StepRow> = {
            let mut steps = locked(&self.steps);
            steps.is_due = false;
            std::mem::take(&mut steps.changed).into_values().collect()
        };
        if rows.is_empty() {
            return;
        }
        let work = match self.store.save_steps(&self.thread_id, &self.task_id, &rows) {
            Ok(work) => work,
            Err(err) => {
                warn!("Could not save the steps of an answer: {err:#}");
                // They go with the next group.
                let mut steps = locked(&self.steps);
                for row in rows {
                    steps.changed.entry(row.step.seq).or_insert(row);
                }
                return;
            }
        };
        locked(&self.steps).work = work.clone();
        let listed = rows.into_iter().filter(|row| row.step.seq <= LISTED_STEPS);
        let _ = self.events_tx.send(ServerWsEvent::StepsUpdated {
            session_id: self.session_id.clone(),
            thread_id: self.thread_id.clone(),
            task_id: self.task_id.clone(),
            steps: listed.map(|row| row.step.for_the_list()).collect(),
            work,
        });
    }
}

impl CallSteps {
    pub fn note(&self, news: &StepNews) {
        let mut steps = locked(&self.log.steps);
        if steps.is_closed || steps.call != self.call {
            return;
        }
        steps.note(news, &self.who);
        self.log.write_soon(&mut steps);
    }

    /// For a tool that does not report its steps.
    pub fn tells_nothing(&self) {
        self.note(&StepNews {
            id: String::new(),
            parent: None,
            what: Some(StepWhat::new(StepKind::Unseen, "")),
            state: StepState::Done,
            exit_code: None,
            output: None,
        });
    }
}

impl Steps {
    fn call_ends(&mut self) {
        self.call += 1;
        self.numbers.clear();
        for (seq, (mut step, _)) in std::mem::take(&mut self.open) {
            // A command in the background goes on without its tool, a helper or another tool does not.
            if step.state == StepState::Running || step.kind != StepKind::Command {
                step.state = StepState::Unfinished;
                self.changed.insert(seq, StepRow { step, output: None });
            }
        }
    }

    fn note(&mut self, news: &StepNews, who: &str) {
        let known = self.numbers.get(&news.id).copied();
        let (mut step, began) = match (known, &news.what) {
            (Some(seq), _) => match self.open.remove(&seq) {
                Some((step, began)) => (step, Some(began)),
                // It is over already.
                None => return,
            },
            // The bridge has left it out.
            (None, None) => return,
            (None, Some(what)) => (self.begins(news, what.kind, who), None),
        };
        if let Some(what) = &news.what {
            step.kind = what.kind;
            step.title.clone_from(&what.title);
            step.path.clone_from(&what.path);
        }
        step.state = news.state;
        step.exit_code = news.exit_code;
        if step.seq > LISTED_STEPS {
            // Only counted.
            step = TurnStep {
                parent: None,
                who: String::new(),
                title: String::new(),
                path: None,
                exit_code: None,
                ..step
            };
        }
        if matches!(news.state, StepState::Running | StepState::Background) {
            let began = began.unwrap_or_else(Instant::now);
            self.open.insert(step.seq, (step.clone(), began));
        } else {
            step.ms = began.map(|began| began.elapsed().as_millis() as u64);
        }
        let output = news.output.as_ref().filter(|_| keeps_output(&step));
        let output = output.map(|output| self.within_limit(output));
        self.changed.insert(step.seq, StepRow { step, output });
    }

    fn begins(&mut self, news: &StepNews, kind: StepKind, who: &str) -> TurnStep {
        self.last += 1;
        self.numbers.insert(news.id.clone(), self.last);
        let parent = news.parent.as_ref().and_then(|id| self.numbers.get(id));
        TurnStep {
            seq: self.last,
            parent: parent.copied(),
            who: who.to_string(),
            kind,
            title: String::new(),
            path: None,
            state: news.state,
            exit_code: None,
            ms: None,
        }
    }

    fn within_limit(&mut self, output: &str) -> String {
        let long = output.chars().count();
        if self.printed + long > MOST_OUTPUT {
            return format!(
                "… ({long} characters are left out: the steps of this answer printed too much) …"
            );
        }
        self.printed += long;
        output.to_string()
    }
}

/// What was read from files and pages is not kept. Of a step that failed it is the reason.
fn keeps_output(step: &TurnStep) -> bool {
    let kept = [StepKind::Command, StepKind::Tool, StepKind::Helper];
    step.seq <= LISTED_STEPS && (step.state == StepState::Failed || kept.contains(&step.kind))
}

/// Whether the chat exists; else what to answer.
pub(crate) fn chat_exists(state: &AppState, thread_id: &str) -> Result<(), Box<Response>> {
    match state.store.get_thread(thread_id) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(Box::new(json_error(
            StatusCode::NOT_FOUND,
            "Thread not found",
        ))),
        Err(err) => Err(Box::new(internal_error("Reading the thread", &err))),
    }
}

#[derive(Deserialize)]
pub(crate) struct OfAnswer {
    task: String,
}

pub(crate) async fn list_handler(
    AxumPath(thread_id): AxumPath<String>,
    Query(answer): Query<OfAnswer>,
    State(state): State<AppState>,
) -> Response {
    if let Err(no) = chat_exists(&state, &thread_id) {
        return *no;
    }
    match state.store.steps_of(&thread_id, &answer.task) {
        Ok((count, steps)) => {
            Json(serde_json::json!({ "count": count, "steps": steps })).into_response()
        }
        Err(err) => internal_error("Reading the steps", &err),
    }
}

pub(crate) async fn step_handler(
    AxumPath((thread_id, task_id, seq)): AxumPath<(String, String, u32)>,
    State(state): State<AppState>,
) -> Response {
    if let Err(no) = chat_exists(&state, &thread_id) {
        return *no;
    }
    match state.store.step_text(&thread_id, &task_id, seq) {
        Ok(Some((title, output))) => {
            Json(serde_json::json!({ "title": title, "output": output })).into_response()
        }
        Ok(None) => json_error(StatusCode::NOT_FOUND, "This step is not known."),
        Err(err) => internal_error("Reading the steps", &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StepKind::{Command, Helper, Read, Tool, Unseen};
    use StepState::{Background, Done, Failed, Running, Unfinished};

    fn news(id: &str, state: StepState) -> StepNews {
        StepNews {
            id: id.to_string(),
            parent: None,
            what: None,
            state,
            exit_code: None,
            output: None,
        }
    }

    fn began(kind: StepKind, id: &str, parent: Option<&str>) -> StepNews {
        StepNews {
            parent: parent.map(str::to_string),
            what: Some(StepWhat::new(kind, id)),
            ..news(id, Running)
        }
    }

    fn ended(id: &str, state: StepState, output: &str) -> StepNews {
        StepNews {
            output: (!output.is_empty()).then(|| output.to_string()),
            ..news(id, state)
        }
    }

    struct Chat {
        state: AppState,
        events: broadcast::Receiver<ServerWsEvent>,
        log: Arc<StepLog>,
    }

    impl Chat {
        fn new() -> Self {
            let store = MirkStore::open_in_memory().unwrap();
            let thread = store.create_thread("t", "F", "Chat").unwrap();
            let state = AppState::new(DaemonMode::Local, store);
            let events = state.events_tx.subscribe();
            let log = state.steps.begin(&state, &thread, "k");
            Self { state, events, log }
        }

        fn end(&self) {
            self.state.steps.end("sess-t", Some("k"));
        }

        fn steps(&self) -> Vec<TurnStep> {
            self.state.store.steps_of("t", "k").unwrap().1
        }

        fn output(&self, seq: u32) -> Option<String> {
            let step = self.state.store.step_text("t", "k", seq).unwrap();
            step.unwrap().1
        }

        /// The groups that the page was told of.
        fn groups(&mut self) -> Vec<(Vec<TurnStep>, AnswerWork)> {
            let mut groups = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                if let ServerWsEvent::StepsUpdated { steps, work, .. } = event {
                    groups.push((steps, work));
                }
            }
            groups
        }
    }

    #[tokio::test]
    async fn a_thousand_steps_are_written_in_few_groups() {
        let mut chat = Chat::new();
        let call = chat.log.call(Purpose::Answer, "Opus");
        for id in 0..3_000 {
            let id = id.to_string();
            call.note(&began(Command, &id, None));
            call.note(&ended(&id, Failed, ""));
        }
        tokio::time::sleep(GROUP * 2).await;
        let groups = chat.groups();
        assert_eq!(groups.len(), 1);
        let (listed, work) = &groups[0];
        assert_eq!(listed.len(), LISTED_STEPS as usize);
        assert_eq!((work.steps, work.failed), (3_000, 3_000));
        assert_eq!(chat.state.steps.live("sess-t").as_ref(), Some(work));
    }

    #[tokio::test]
    async fn steps_have_their_order_their_helper_and_their_model() {
        let mut chat = Chat::new();
        chat.log.part("Step 1 of 2 · Do it");
        let one = chat.log.call(Purpose::Step, "A");
        for news in [
            began(Helper, "a", None),
            began(Command, "b", Some("a")),
            // Nobody named it.
            ended("x", Done, ""),
            ended("b", Failed, "boom"),
            // It is over already.
            ended("b", Done, ""),
            began(Read, "c", None),
            ended("c", Done, "secret file"),
            began(Command, "d", None),
            ended("d", Background, ""),
            ended("a", Background, ""),
            began(Command, "e", None),
            began(Tool, "f", None),
            ended("f", Background, ""),
        ] {
            one.note(&news);
        }
        let two = chat.log.call(Purpose::Rework, "B");
        // The call that it belongs to is over.
        one.note(&ended("e", Done, ""));
        // The same name in another call is another step.
        two.note(&began(Tool, "a", None));
        two.tells_nothing();
        chat.state.steps.end("sess-t", Some("other"));
        assert!(chat.state.steps.live("sess-t").is_some());
        chat.end();
        assert!(chat.state.steps.live("sess-t").is_none());

        let steps = chat.steps();
        let seen = steps.iter().map(|step| {
            let who = step.who.as_str();
            (step.seq, step.parent, step.kind, step.state, who)
        });
        let (a, b) = ("Step 1 of 2 · Do it · A", "Correction · B");
        let expected = [
            (1, None, Helper, Unfinished, a),
            (2, Some(1), Command, Failed, a),
            (3, None, Read, Done, a),
            (4, None, Command, Background, a),
            (5, None, Command, Unfinished, a),
            (6, None, Tool, Unfinished, a),
            (7, None, Tool, Unfinished, b),
            (8, None, Unseen, Done, b),
        ];
        assert_eq!(seen.collect::<Vec<_>>(), expected);
        // What was read is not kept.
        assert_eq!(
            (chat.output(2).as_deref(), chat.output(3)),
            (Some("boom"), None)
        );
        let work = chat.groups().pop().unwrap().1;
        assert_eq!((work.steps, work.failed, work.unseen), (7, 1, true));
    }

    #[tokio::test]
    async fn nothing_is_added_after_the_end() {
        let mut chat = Chat::new();
        let call = chat.log.call(Purpose::Answer, "Opus");
        call.note(&began(Command, "a", None));
        chat.end();
        // Whoever ends it second changes nothing.
        chat.end();
        call.note(&ended("a", Done, "late"));
        call.note(&began(Command, "b", None));
        chat.log.call(Purpose::Rework, "Opus").tells_nothing();
        tokio::time::sleep(GROUP * 2).await;
        assert_eq!(chat.groups().len(), 1);
        let states: Vec<_> = chat.steps().iter().map(|step| step.state).collect();
        assert_eq!(states, [Unfinished]);
    }

    #[tokio::test]
    async fn outputs_stop_at_their_limit_and_say_so() {
        let chat = Chat::new();
        let call = chat.log.call(Purpose::Answer, "Opus");
        let long = "o".repeat(8_000);
        let last = (MOST_OUTPUT / 8_000 + 1) as u32;
        for id in 1..=last {
            let id = id.to_string();
            call.note(&began(Command, &id, None));
            call.note(&ended(&id, Done, &long));
        }
        chat.end();
        assert_eq!(chat.output(last - 1), Some(long));
        assert!(chat.output(last).unwrap().contains("printed too much"));
    }

    /// A chat can be deleted while its answer still ends.
    #[tokio::test]
    async fn a_chat_that_is_gone_gets_no_steps() {
        let chat = Chat::new();
        let call = chat.log.call(Purpose::Answer, "Opus");
        chat.state.store.delete_thread("t").unwrap();
        call.note(&began(Command, "a", None));
        chat.end();
        assert!(chat.steps().is_empty());
    }
}
