//! Chat turns that Claude Code, Codex or Antigravity answer through their long-lived protocols
//! ([`mirk_bridge::agents`]): the chat goes on in the tool's own session, the text appears while it
//! is written, and the tool can ask the person during the turn.
//!
//! [`TurnScope::run`] is the one door for every provider call of a chat message. Providers without
//! such a protocol, and tools that are too old for it, take the one-shot way behind the same door.

use super::*;
use crate::changes::Keeper;
use crate::session_sync::OwnTurns;
use crate::step_log::StepLog;
use mirk_bridge::agents::{
    self, Access, AgentError, AgentEvent, AgentKind, ApprovalRequest, Decision, EndedCommand, Said,
    Turn, TurnHandle, TurnOutcome, TurnRequest, TurnStatus,
};
use mirk_bridge::morse_agent::{MorseProgressCallback, MorseTaskStep};
use mirk_bridge::providers::{self, ClaudeResume, Seen, WorkingTreeSnapshot};
use mirk_bridge::{MorseLiveProgress, ProviderTurnOutput};
use mirk_core::file_changes::Sight;
use mirk_core::planning::{plan_in, PlanMark, Proposal, BETWEEN_LINES};
use mirk_core::state_machine::PendingCommand;
use mirk_core::{PlanNews, TestReport, TestRuns, TestStatus};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::SystemTime;
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant as Clock;

/// A turn that shows no sign of life for this long hangs. Waiting for the person does not count.
const SILENCE_LIMIT: Duration = Duration::from_secs(60 * 60);
/// How long a new message waits for the chat's stopped turn. Ending a program tree takes a while.
const ENDING_LIMIT: Duration = Duration::from_secs(60);
/// How long a closing Mirk waits until the tools have stopped.
const CLOSING_LIMIT: Duration = Duration::from_secs(3);
/// How long Mirk looks at what a stopped turn has changed: the next message waits for it.
const LOOKING_LIMIT: Duration = Duration::from_secs(20);

/// The running turns of this Mirk and what they ask the person.
#[derive(Default)]
pub(crate) struct AgentTurns {
    running: Mutex<Vec<Running>>,
    ended: Notify,
    open: Mutex<Vec<OpenApproval>>,
    /// A message waits now in one of the chats, or it may be handed over now.
    pub(crate) queue_changed: Notify,
    /// Programs without the protocol, by path and version: an update gets a new chance.
    too_old: Mutex<HashSet<String>>,
    last_number: std::sync::atomic::AtomicU64,
}

struct Running {
    number: u64,
    thread_id: String,
    turn: TurnHandle,
}

struct OpenApproval {
    number: u64,
    session_id: String,
    thread_id: String,
    task_id: String,
    provider_id: String,
    approval: ApprovalRequest,
    turn: TurnHandle,
}

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Tells one installed program from another.
fn stamp(report: &ProviderProbeReport) -> String {
    let (path, version) = (&report.binary_path, &report.version);
    format!("{} {path:?} {version:?}", report.provider_id.as_str())
}

impl AgentTurns {
    /// Whether an answer in this chat waits for the person.
    pub(crate) fn asks_in(&self, thread_id: &str) -> bool {
        let open = locked(&self.open);
        open.iter().any(|ask| ask.thread_id == thread_id)
    }

    /// Whether this provider can ask the person during a turn.
    pub(crate) fn can_ask(&self, report: &ProviderProbeReport) -> bool {
        AgentKind::from_provider(report.provider_id).is_some()
            && !locked(&self.too_old).contains(&stamp(report))
    }

    async fn all_ended(&self, still: impl Fn(&Running) -> bool) {
        loop {
            let ended = self.ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if !locked(&self.running).iter().any(&still) {
                return;
            }
            ended.await;
        }
    }

    /// Asks every tool to stop, which also answers open questions with "deny", and waits shortly.
    pub(crate) async fn stop_all(&self) {
        let turns: Vec<TurnHandle> = locked(&self.running)
            .iter()
            .map(|r| r.turn.clone())
            .collect();
        for turn in turns {
            turn.stop().await;
        }
        let _ = tokio::time::timeout(CLOSING_LIMIT, self.all_ended(|_| true)).await;
    }
}

/// What the turn's session is for.
#[derive(Clone, Copy)]
pub(crate) enum Place<'a> {
    /// The chat itself: `Some` continues its session with this tool, `None` starts a new one.
    Chat(Option<Resume<'a>>),
    /// A side turn, such as one step of a relay, with a session of its own.
    Aside,
}

#[derive(Clone, Copy)]
pub(crate) struct Resume<'a> {
    pub session_id: &'a str,
    /// What was said since this tool last answered.
    pub catch_up: &'a [(String, String)],
    /// The prompt without what the session knows; `None`: the same as for a new session.
    pub news: Option<&'a str>,
}

impl<'a> From<&'a (String, Vec<(String, String)>)> for Resume<'a> {
    fn from((session_id, catch_up): &'a (String, Vec<(String, String)>)) -> Self {
        Self {
            session_id,
            catch_up,
            news: None,
        }
    }
}

/// What a call to a model is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Answer,
    Step,
    Review,
    Rework,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Answer => "answer",
            Self::Step => "step",
            Self::Review => "review",
            Self::Rework => "rework",
        }
    }
}

/// One provider call.
#[derive(Clone, Copy)]
pub(crate) struct Call<'a> {
    pub purpose: Purpose,
    pub report: &'a ProviderProbeReport,
    pub spec: &'a ProviderModelSpec,
    pub effort: &'a str,
    pub history: &'a [(String, String)],
    pub prompt: &'a str,
    pub tasks: &'a [MorseTaskStep],
    pub auto_finish: bool,
    pub place: Place<'a>,
    pub progress: Option<MorseProgressCallback<'a>>,
}

impl Call<'_> {
    fn show(&self, phase: &str, detail: String) {
        if let Some(progress) = self.progress {
            let phase = phase.to_string();
            progress(MorseLiveProgress::Stage { phase, detail });
        }
    }
}

/// What all provider calls of one chat message share.
pub(crate) struct TurnScope<'a> {
    pub state: &'a AppState,
    pub thread: &'a mirk_store::ChatThreadSummary,
    pub task_id: &'a str,
    pub working_dir: &'a std::path::Path,
    pub permission: mirk_core::PermissionMode,
    /// The person wants to be asked before changes and was not asked yet, because the tool does it
    /// during the turn. Nothing else may take over then.
    pub ask_during_turn: bool,
    /// Only a plan is wanted, and nothing may be changed.
    pub plans: bool,
    /// The answer is one: its mark.
    pub found_plan: Mutex<Option<PlanMark>>,
    pub saver: mirk_core::TokenSaver,
    /// Said once to the person, above the answer.
    pub note: Mutex<Option<String>>,
    /// The tests that ran during the message, whoever started them.
    pub checks: Mutex<TestRuns>,
    /// What the person wrote during the answer, as far as the tool has read it.
    pub said: Mutex<Vec<String>>,
    /// The pictures that go with the message.
    pub pictures: Vec<PathBuf>,
    /// Those that came with the request for the plan which is carried out now. Only a session that
    /// has not seen them gets them.
    pub plan_pictures: Vec<PathBuf>,
    /// Whoever made the plan has heard nothing since.
    pub is_plan_fresh: bool,
    /// The session that has them already.
    pub pictures_in: Mutex<Option<String>>,
    /// What the last call changed, also one that ended with an error. `None`: it never started, or
    /// nobody waited for its end.
    pub left_behind: Mutex<Option<Seen>>,
    pub times: Mutex<TurnTimes>,
    pub steps: Arc<StepLog>,
    /// What all of them changed.
    pub changes: Keeper,
}

/// When the last test of a call ended. `None`: none ran.
type Tested = Mutex<Option<SystemTime>>;

/// When a tool gave its signs of life for a message.
#[derive(Clone, Copy, Default)]
pub(crate) struct TurnTimes {
    started: Option<Clock>,
    /// Stays empty for a tool that does not tell.
    ready: Option<Clock>,
    first: Option<Clock>,
    /// The person had to answer a question, and that took a part of the time.
    pub asked: bool,
}

impl TurnTimes {
    /// An attempt that has shown nothing gives its place to the next one.
    fn started(&mut self) {
        if self.first.is_none() {
            (self.started, self.ready) = (Some(Clock::now()), None);
        }
    }

    fn is_ready(&mut self) {
        if self.first.is_none() {
            self.ready = Some(Clock::now());
        }
    }

    fn worked(&mut self) {
        self.first.get_or_insert_with(Clock::now);
    }

    /// Milliseconds from `began` until the tool was started, was ready and gave its first sign.
    pub(crate) fn since(&self, began: Clock) -> [Option<u64>; 3] {
        [self.started, self.ready, self.first].map(|at| Some(millis(at? - began)))
    }
}

pub(crate) fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// Keeps the agent's own task list of a chat and shows it.
pub(crate) fn note_plan(
    state: &AppState,
    thread: &mirk_store::ChatThreadSummary,
    task_id: &str,
    model_name: &str,
    session: &str,
    mut news: PlanNews,
) {
    let clean = |title: &mut String| *title = redact_sensitive_text(title);
    match &mut news {
        PlanNews::All(steps) => steps.iter_mut().for_each(|step| clean(&mut step.title)),
        PlanNews::Added(step) => clean(&mut step.title),
        PlanNews::Changed { title, .. } => title.iter_mut().for_each(clean),
        PlanNews::Next | PlanNews::Marked { .. } | PlanNews::Over => {}
    }
    let (store, id) = (&state.store, &thread.thread_id);
    let mut plan = store.agent_plan(id).ok().flatten().unwrap_or_default();
    if !plan.apply(session, news) && plan.task_id == task_id {
        return;
    }
    plan.model_name = model_name.to_string();
    plan.task_id = task_id.to_string();
    if let Err(err) = store.save_agent_plan(id, &plan) {
        warn!("Could not save the agent's task list: {err:#}");
    }
    let _ = state.events_tx.send(ServerWsEvent::PlanUpdated {
        session_id: thread.session_id.clone(),
        thread_id: id.clone(),
        plan,
    });
}

/// No other model may get this message: one may have worked on it already, the chat is only busy, or
/// the computer that has all the models of this chat cannot be reached.
pub(crate) fn must_stay_here(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<AgentError>(),
        Some(
            AgentError::MaybeSent(_)
                | AgentError::Busy(_)
                | AgentError::Unreachable(_)
                | AgentError::SignIn(_)
        )
    )
}

impl TurnScope<'_> {
    fn access(&self) -> Access {
        match self.plans {
            true => Access::Plan,
            false => Access::from(self.permission),
        }
    }

    pub(crate) fn found_plan(&self) -> Option<PlanMark> {
        locked(&self.found_plan).clone()
    }

    fn keep_plan(&self, plan: Option<&Proposal>) {
        let mark = plan.map(|plan| PlanMark::Proposed {
            said: plan.said.as_deref().map(redact_sensitive_text),
        });
        *locked(&self.found_plan) = mark;
    }

    /// `prompt` with what the tool has to know for a plan.
    fn for_a_plan(&self, prompt: String, has_signal: bool) -> String {
        match (self.plans, has_signal) {
            (false, _) => prompt,
            (true, true) => format!("{prompt}\n\n{}", planning::ONLY_PLAN),
            (true, false) => format!("{prompt}\n\n{}\n{BETWEEN_LINES}", planning::ONLY_PLAN),
        }
    }

    pub(crate) async fn run(&self, call: Call<'_>) -> Result<ProviderTurnOutput> {
        // Also the next pass or step of an answer. No other model may take over either.
        if self.state.is_closing() {
            let why = "Mirk was closed before this could run.".to_string();
            return Err(AgentError::Busy(why).into());
        }
        let tested = Tested::default();
        *locked(&self.left_behind) = None;
        let out = self.run_call(call, &tested).await;
        self.steps.call_ends();
        if let Ok(out) = &out {
            let mut usage = out.usage.clone();
            // A side turn says nothing about how much the chat's own session holds.
            if let (Some(usage), Place::Aside) = (&mut usage, &call.place) {
                usage.context_tokens = 0;
            }
            self.note_use(call.purpose, call.spec, usage.as_ref());
        }
        let left_behind = locked(&self.left_behind);
        // A call that failed may have changed files as well. `None`: nobody could look yet.
        let (has_changed, diff) = match (&out, &*left_behind) {
            (Ok(out), _) => (out.git_diff.is_some(), out.git_diff.as_ref()),
            (Err(_), Some(seen)) => {
                let is_unknown = seen.sight == Sight::None;
                (seen.diff.is_some() || is_unknown, seen.diff.as_ref())
            }
            (Err(_), None) => (true, None),
        };
        let tested_at = *locked(&tested);
        let is_stale = tested_at.is_none_or(|at| diff.is_some_and(|diff| self.is_newer(diff, at)));
        if has_changed {
            let mut checks = locked(&self.checks);
            if tested_at.is_some() {
                checks.first_change_unseen();
            }
            if is_stale {
                checks.files_changed();
            }
        }
        drop(left_behind);
        out
    }

    /// Whether one of the files was written after `tested_at`. A command can do that, and no tool
    /// tells of it.
    fn is_newer(&self, diff: &RealGitDiff, tested_at: SystemTime) -> bool {
        // The files of another computer do not lie here.
        self.state.computer.is_none()
            && diff.files.iter().any(|file| {
                let meta = std::fs::metadata(self.working_dir.join(&file.path));
                meta.and_then(|meta| meta.modified())
                    .is_ok_and(|time| time > tested_at)
            })
    }

    /// Only the answer itself has these times, not what is done with it afterwards.
    fn time(&self, call: Call<'_>, note: impl FnOnce(&mut TurnTimes)) {
        if matches!(call.purpose, Purpose::Answer | Purpose::Step) {
            note(&mut locked(&self.times));
        }
    }

    /// Remembers what a call used, when the tool tells.
    pub(crate) fn note_use(
        &self,
        purpose: Purpose,
        model: &ProviderModelSpec,
        usage: Option<&mirk_bridge::MorseUsage>,
    ) {
        let Some(usage) = usage.filter(|u| u.prompt_tokens + u.completion_tokens > 0) else {
            return;
        };
        let cached = usage.cached_tokens.min(usage.prompt_tokens);
        let item = mirk_store::TokenUse {
            thread_id: self.thread.thread_id.clone(),
            task_id: self.task_id.to_string(),
            purpose: purpose.name().to_string(),
            provider: model.provider_id.as_str().to_string(),
            model: model.name.clone(),
            sums: mirk_store::TokenSums {
                calls: 1,
                fresh: usage.prompt_tokens - cached,
                cached,
                output: usage.completion_tokens,
            },
            context: usage.context_tokens,
        };
        if let Err(err) = self.state.store.add_token_use(&item) {
            warn!("Could not note the tokens of a call: {err:#}");
        }
    }

    /// What is known of the tests. `None`: nothing was changed and nothing was tested.
    pub(crate) fn seen_tests(&self, has_changed: bool) -> Option<TestReport> {
        let checks = locked(&self.checks);
        (has_changed || !checks.is_empty()).then(|| checks.report())
    }

    pub(crate) fn tests_passed(&self) -> bool {
        locked(&self.checks).report().status == TestStatus::Passed
    }

    /// See [`TestRuns::covers_change`]. Of another computer nobody can tell here.
    pub(crate) fn is_proven(&self, changed: &[mirk_core::ChangedFile<'_>]) -> bool {
        let folder = self.working_dir.to_string_lossy();
        self.state.computer.is_none() && locked(&self.checks).covers_change(changed, &folder)
    }

    /// Whether a test failed after the last change of a file.
    pub(crate) fn tests_still_fail(&self) -> bool {
        locked(&self.checks).still_fail()
    }

    pub(crate) fn have_passed(&self, earlier: &mirk_core::TestRunSummary) -> bool {
        locked(&self.checks).have_passed(earlier)
    }

    pub(crate) fn tests_exit_code(&self) -> Option<i32> {
        let report = locked(&self.checks).report();
        match report.status {
            TestStatus::Passed => Some(0),
            TestStatus::Failed => report.failed().map(|run| run.exit_code.unwrap_or(1)),
            TestStatus::Unverified => None,
        }
    }

    /// Remembers how a command has ended, if it was a test.
    fn note_command(&self, tested: &Tested, folder: &str, ended: &EndedCommand) {
        let (command, output) = (&ended.command, &ended.output);
        if locked(&self.checks).note(command, ended.exit_code, output, folder) {
            *locked(tested) = Some(SystemTime::now());
        }
    }

    async fn run_call(&self, call: Call<'_>, tested: &Tested) -> Result<ProviderTurnOutput> {
        // Until then a stopped answer can change files, and those are not the work of this one.
        self.state
            .wait_for_free_chat(&self.thread.thread_id)
            .await?;
        let turns = &self.state.agent_turns;
        let Some(kind) = AgentKind::from_provider(call.report.provider_id) else {
            return self.run_once(call, tested).await;
        };
        if turns.can_ask(call.report) {
            match self.run_agent(kind, call, tested).await {
                Err(err) if self.may_run_once(kind, &err) => {
                    info!("{} takes the one-shot way: {err}", kind.name());
                    locked(&turns.too_old).insert(stamp(call.report));
                    *locked(&self.left_behind) = None;
                }
                done => return done,
            }
        }
        if let Some(computer) = &self.state.computer {
            anyhow::bail!(
                "{} on {} is too old for Mirk or cannot be used there. Update it on {2}, then \
                 check the computer again under Providers.",
                kind.name(),
                computer.host,
                computer.host
            );
        }
        if self.ask_during_turn {
            anyhow::bail!(
                "This version of {} cannot ask you while it works, so nothing was started. \
                 Update it, or send the message again: Mirk then asks you before it starts.",
                kind.name()
            );
        }
        self.run_once(call, tested).await
    }

    fn may_run_once(&self, kind: AgentKind, err: &anyhow::Error) -> bool {
        match err.downcast_ref::<AgentError>() {
            // The other ways only start programs of this computer.
            _ if self.state.computer.is_some() => false,
            Some(AgentError::TooOld(_)) => true,
            // Other programs can answer for it.
            Some(AgentError::NotInstalled) => kind == AgentKind::Antigravity,
            _ => false,
        }
    }

    async fn run_once(&self, call: Call<'_>, tested: &Tested) -> Result<ProviderTurnOutput> {
        anyhow::ensure!(
            self.pictures.is_empty() || call.purpose == Purpose::Review,
            "{} cannot look at pictures here, so nothing was sent to it.",
            call.spec.name
        );
        // The programs that Mirk only starts tell nothing about their commands.
        let printed: Mutex<HashMap<String, String>> = Mutex::default();
        let steps = self.steps.call(call.purpose, &call.spec.name);
        let watch = |news: MorseLiveProgress| {
            if let MorseLiveProgress::Step(step) = &news {
                return steps.note(step);
            }
            // A stage can be Mirk's own, from before the model was asked.
            if !matches!(news, MorseLiveProgress::Stage { .. }) {
                self.time(call, TurnTimes::worked);
            }
            if matches!(news, MorseLiveProgress::Edited) {
                return locked(&self.checks).files_changed();
            }
            if let MorseLiveProgress::TerminalCommand {
                cmd_id,
                phase,
                cwd,
                command,
                chunk,
                exit_code,
                ..
            } = &news
            {
                let mut printed = locked(&printed);
                if phase == "exited" {
                    let output = printed.remove(cmd_id).unwrap_or_default();
                    // -1: it did not start or was ended.
                    let code = exit_code.filter(|code| *code != -1);
                    self.note_command(tested, cwd, &EndedCommand::new(command, code, &output));
                } else if let Some(piece) = chunk {
                    let output = printed.entry(cmd_id.clone()).or_default();
                    output.push_str(piece);
                    if output.len() > 4 * EndedCommand::MAX_OUTPUT {
                        *output = EndedCommand::new("", None, output).output;
                    }
                }
            }
            if let Some(progress) = call.progress {
                progress(news);
            }
        };
        let claude = call.report.provider_id == ProviderId::ClaudeCode;
        let store = &self.state.store;
        let resume = match call.place {
            Place::Chat(Some(resume)) if claude => Some(ClaudeResume {
                session_id: resume.session_id,
                catch_up: resume.catch_up,
                fork: !store.is_external_session_linked(resume.session_id)?,
            }),
            _ => None,
        };
        // Its transcript will hold this turn too.
        let own = (claude && matches!(call.place, Place::Chat(_)))
            .then(|| OwnTurns::new(self.state, &self.thread.thread_id, AgentKind::Claude));
        if let (Some(own), Some(resume)) = (&own, resume) {
            own.runs_in(resume.session_id);
        }
        let tells_steps = [ProviderId::MorseApi, ProviderId::OllamaLocal];
        if !tells_steps.contains(&call.report.provider_id) {
            steps.tells_nothing();
        }
        self.time(call, TurnTimes::started);
        let prompt = self.for_a_plan(call.prompt.to_string(), false);
        let before = WorkingTreeSnapshot::take(self.working_dir).await;
        self.changes
            .begins(before.as_ref().and_then(WorkingTreeSnapshot::commit));
        let out = mirk_bridge::execute_provider_chat_turn_streaming_with_perms(
            call.report,
            call.spec,
            call.effort,
            self.working_dir,
            before.as_ref(),
            call.history,
            &prompt,
            resume,
            &self.state.discovery.creds(),
            call.tasks,
            call.auto_finish,
            self.access(),
            Some(&watch),
        )
        .await;
        let seen = match &out {
            Ok(out) => Seen {
                diff: out.git_diff.clone(),
                sight: out.sight,
            },
            Err(_) => providers::changes_of_turn(before.as_ref(), self.working_dir).await,
        };
        self.changes.add(seen.clone()).await;
        *locked(&self.left_behind) = Some(seen);
        let mut out = out?;
        let plan = self.plans.then(|| plan_below(&out.content)).flatten();
        self.keep_plan(plan.as_ref());
        if let Some(plan) = plan {
            out.content = plan.plan;
        }
        if let (true, Some(id)) = (claude, &out.provider_session_id) {
            let new = resume.is_none_or(|r| r.session_id != id);
            self.link(AgentKind::Claude, call.place).save(id, new);
            if let Some(own) = &own {
                own.runs_in(id);
            }
        }
        Ok(out)
    }

    fn link(&self, kind: AgentKind, place: Place<'_>) -> SessionLink {
        SessionLink {
            store: self.state.store.clone(),
            thread_id: self.thread.thread_id.clone(),
            kind,
            of_the_chat: matches!(place, Place::Chat(_)),
        }
    }

    async fn run_agent(
        &self,
        kind: AgentKind,
        call: Call<'_>,
        tested: &Tested,
    ) -> Result<ProviderTurnOutput> {
        let dir = self.working_dir;
        let there = self.state.computer.as_deref();
        let place = match there {
            Some(computer) => Folder::There {
                host: computer.host.clone(),
                folder: dir.to_string_lossy().into_owned(),
            },
            None => Folder::Here(dir.to_path_buf()),
        };
        let effort = providers::native_effort(call.spec, call.effort)?;
        let before = match &place {
            // This also tells whether the computer and the folder can be reached.
            Folder::There { host, folder } => WorkingTreeSnapshot::take_there(host, folder).await?,
            Folder::Here(dir) => {
                anyhow::ensure!(
                    dir.is_absolute() && dir.is_dir(),
                    "The project directory is unavailable: {}",
                    dir.display()
                );
                WorkingTreeSnapshot::take(dir).await
            }
        };
        let before = before.map(Arc::new);
        let mut request = TurnRequest {
            program: call.report.binary_path.as_ref().map(PathBuf::from),
            cwd: dir.to_path_buf(),
            prompt: String::new(),
            model: Some(call.spec.api_model_id.clone()),
            effort: effort.map(str::to_string),
            access: self.access(),
            session_id: None,
            fork: false,
            client_id: self.task_id.to_string(),
            images: Vec::new(),
            context_window: self.saver.context_window(),
        };
        let mut resume = match call.place {
            Place::Chat(resume) => resume,
            Place::Aside => None,
        };
        let outcome = loop {
            let known = resume.map_or(call.history, |r| r.catch_up);
            let prompt = providers::prompt_with_checklist(
                call.tasks,
                resume.and_then(|r| r.news).unwrap_or(call.prompt),
            );
            // Codex gets the rest in the bridge, when it has no mode for it.
            let prompt = self.for_a_plan(prompt, kind != AgentKind::Antigravity);
            request.prompt = providers::build_contextual_prompt(known, &prompt);
            request.session_id = resume.map(|r| r.session_id.to_string());
            let has_pictures =
                request.session_id.is_some() && *locked(&self.pictures_in) == request.session_id;
            request.images = match has_pictures {
                true => Vec::new(),
                false => self.pictures.clone(),
            };
            let made_the_plan = self.is_plan_fresh && resume.is_some_and(|r| r.news.is_some());
            if !has_pictures && !made_the_plan {
                request.images.extend(self.plan_pictures.iter().cloned());
            }
            let look = Look {
                keeper: self.changes.clone(),
                before: before.clone(),
                place: place.clone(),
            };
            match self.play(kind, call, request.clone(), look, tested).await {
                // The session is new to the tool, so it gets the whole conversation.
                Err(err) if resume.is_some() && is_gone(&err) => {
                    resume = None;
                    request.fork = false;
                    call.show("thinking", format!("Starting a new {} chat", kind.name()));
                }
                Err(AgentError::Busy(why)) if is_open_elsewhere(&why) && !request.fork => {
                    if resume.is_none() {
                        return Err(AgentError::Busy(why).into());
                    }
                    request.fork = true;
                    let note = format!(
                        "This chat is open in another {} window, so it goes on here as a copy.",
                        kind.name()
                    );
                    call.show("thinking", note.clone());
                    *locked(&self.note) = Some(note);
                }
                done => break done.map_err(anyhow::Error::from),
            }
        };
        let outcome = outcome.and_then(|outcome| finished(kind, outcome))?;
        self.keep_plan(outcome.plan.as_ref());
        if matches!(call.place, Place::Chat(_)) {
            locked(&self.pictures_in).clone_from(&outcome.session_id);
        }
        let seen = locked(&self.left_behind).clone().unwrap_or_default();
        Ok(ProviderTurnOutput {
            content: outcome.reply,
            provider_id: call.report.provider_id,
            model_slug: call.spec.slug.clone(),
            model_name: call.spec.name.clone(),
            git_diff: seen.diff,
            sight: seen.sight,
            provider_session_id: outcome.session_id,
            hit_round_limit: false,
            is_stopped: outcome.status == TurnStatus::Stopped,
            usage: outcome.usage,
        })
    }

    /// Remembers what a call changed. An error: the other computer could not be asked.
    fn seen(&self, call: Call<'_>, seen: Result<Seen, AgentError>) {
        let seen = seen.unwrap_or_else(|why| {
            // Files may have changed since the last test.
            locked(&self.checks).files_changed();
            let computer = self.state.computer.as_deref();
            let host = computer.map_or("this computer", |computer| computer.host.as_str());
            let note = format!("Mirk could not look at what changed on {host}: {why}");
            call.show("thinking", note.clone());
            *locked(&self.note) = Some(note);
            Seen::default()
        });
        *locked(&self.left_behind) = Some(seen);
    }

    /// `request` with what the person added while the tool worked on it.
    pub(crate) fn with_said(&self, request: &str) -> String {
        let said = locked(&self.said);
        let said = said.iter().map(|text| {
            format!("\n\n[Added by the person while the answer was being written]\n{text}")
        });
        std::iter::once(request.to_string()).chain(said).collect()
    }

    /// Hands the messages that wait in this chat over to the running turn, one after the other, as
    /// long as they may be part of it. Each stays in the queue until the tool has read it: if the
    /// turn ends before that, it simply runs next.
    async fn hand_over(
        &self,
        kind: AgentKind,
        call: Call<'_>,
        turn: TurnHandle,
        handed: &Mutex<BTreeMap<String, String>>,
    ) -> Infallible {
        let takes_messages = matches!(kind, AgentKind::Claude | AgentKind::Codex)
            && call.purpose == Purpose::Answer
            && matches!(call.place, Place::Chat(_));
        if !takes_messages {
            return std::future::pending().await;
        }
        let mut told = None;
        loop {
            let changed = self.state.agent_turns.queue_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            while let Some(said) = self.next_to_hand_over(call, handed, &mut told) {
                let id = said.id.clone();
                if !self.note_handed(&id, true) {
                    // Taken out just now.
                    continue;
                }
                if !turn.say(said).await {
                    // It takes none, or none any more.
                    self.note_handed(&id, false);
                    return std::future::pending().await;
                }
            }
            changed.await;
        }
    }

    fn note_handed(&self, task_id: &str, handed: bool) -> bool {
        let session_id = &self.thread.session_id;
        match self.state.store.set_handed(session_id, task_id, handed) {
            Ok(Some(machine)) => {
                self.state.broadcast_session_snapshot(&machine);
                true
            }
            Ok(None) => false,
            Err(err) => {
                warn!("noting that a message was handed over failed: {err:#}");
                false
            }
        }
    }

    /// The first message for the working tool that it does not have, if it may be part of this turn.
    /// `told`: until when it knows the terminal from the messages before.
    fn next_to_hand_over(
        &self,
        call: Call<'_>,
        handed: &Mutex<BTreeMap<String, String>>,
        told: &mut Option<chrono::DateTime<Utc>>,
    ) -> Option<Said> {
        let session = self
            .state
            .store
            .get_or_create_session(&self.thread.session_id);
        let queue = session.ok()?.pending_queue;
        let next = queue.into_iter().find(|next| {
            // The others wait for the end of the answer, and hold up nothing.
            let chat = next.chat.as_ref();
            let is_for_now = chat.is_some_and(|chat| chat.request["now"] == true);
            is_for_now && !next.held && !locked(handed).contains_key(&next.task_id)
        })?;
        let pictures = next.chat.as_ref().map(|chat| chat.pictures());
        let pictures = pictures.unwrap_or_default();
        // One without its pictures begins a turn of its own, which tells what is missing.
        let images = self.state.picture_files(&self.thread.thread_id, &pictures);
        let images = images.ok()?;
        if !self.may_join(call, &next) {
            return None;
        }
        locked(handed).insert(next.task_id.clone(), next.prompt.clone());
        let now = Utc::now();
        let text = match self.news_of_the_terminal(told.replace(now)) {
            Some(news) => format!("{news}\n[USER REQUEST]\n{}", next.prompt),
            None => next.prompt,
        };
        Some(Said {
            id: next.task_id,
            text,
            images,
        })
    }

    /// What the person ran in the terminal since then, or since the message that began the turn.
    fn news_of_the_terminal(&self, since: Option<chrono::DateTime<Utc>>) -> Option<String> {
        if self.thread.computer.is_some() {
            return None;
        }
        let since = since.or_else(|| {
            let messages = self.state.store.list_messages(&self.thread.thread_id);
            crate::terminal::last_of("user", &messages.ok()?)
        })?;
        let terminals = &self.state.terminals;
        terminals.news_of_the_person(&self.thread.thread_id, since)
    }

    /// Whether a waiting message wants nothing that this turn does not have.
    fn may_join(&self, call: Call<'_>, next: &PendingCommand) -> bool {
        let Some(chat) = next.chat.as_ref() else {
            return false;
        };
        let body = serde_json::from_value::<PostThreadMessageBody>(chat.request.clone());
        let Ok(body) = body else {
            return false;
        };
        // Work must not slip into a plan, and no plan into work.
        if body.plan_first != self.plans || body.starts_plan.is_some() {
            return false;
        }
        let same_model = match body.model_override.as_deref() {
            None | Some("" | "auto") => true,
            Some(slug) => slug == call.spec.slug,
        };
        let same_effort = body
            .effort_override
            .is_none_or(|effort| effort.label() == call.effort);
        // In "Ask First" the tool asks during the turn. In the others a dangerous message waits for
        // an approval before it begins.
        let is_allowed = self.plans
            || exec_permission(body.permission_mode, ExecutionApproval::NotRequested)
                == self.permission
                && (body.permission_mode == Some(mirk_core::PermissionMode::Ask)
                    || !next.requires_approval_on_commit && !needs_approval(&next.prompt, &body));
        let has_skills = body
            .attached_skills
            .is_some_and(|skills| !skills.is_empty());
        // What Mirk looks up for a message only goes with one that begins a turn.
        let has_lookups = || {
            let wanted = mirk_bridge::devsly::detect_network_lookups(&next.prompt);
            !wanted.is_empty() && self.state.devsly.api_key().is_some()
        };
        body.now
            && !body.handoff
            && chat.thread_id == self.thread.thread_id
            // A command of the tool cannot be read during a turn.
            && !next.prompt.trim_start().starts_with('/')
            && same_model
            && same_effort
            && is_allowed
            && !has_skills
            && !has_lookups()
    }

    /// One attempt, from the start of the turn to its end.
    async fn play(
        &self,
        kind: AgentKind,
        call: Call<'_>,
        request: TurnRequest,
        look: Look,
        tested: &Tested,
    ) -> Result<TurnOutcome, AgentError> {
        self.state
            .wait_for_free_chat(&self.thread.thread_id)
            .await?;
        let new = request.session_id.is_none() || request.fork;
        let goes_on = request.session_id.clone().filter(|_| !new);
        let mut session = goes_on.unwrap_or_default();
        let own = matches!(call.place, Place::Chat(_))
            .then(|| OwnTurns::new(self.state, &self.thread.thread_id, kind));
        if let (Some(own), Some(id), false) = (&own, &request.session_id, request.fork) {
            own.runs_in(id);
        }
        self.time(call, TurnTimes::started);
        let turn = match agents::start_turn(kind, request).await {
            Ok(turn) => turn,
            Err(err) => {
                if matches!(err, AgentError::MaybeSent(_)) {
                    look.begins();
                    self.seen(call, look.now(false).await);
                } else if let Some(own) = &own {
                    own.nothing_was_sent();
                }
                return Err(err);
            }
        };
        look.begins();
        self.time(call, TurnTimes::is_ready);
        let link = self.link(kind, call.place);
        let steps = self.steps.call(call.purpose, &call.spec.name);
        let save = move |event: &AgentEvent| {
            if let AgentEvent::Step(step) = event {
                return steps.note(step);
            }
            if let AgentEvent::Session { id, forked } = event {
                link.save(id, new || *forked);
                if let Some(own) = &own {
                    own.runs_in(id);
                }
            }
        };
        // The steps of a relay have lists of their own; the chat shows the relay's.
        let aside = matches!(call.place, Place::Aside);
        let provider = call.report.provider_id;
        let mut live = LiveTurn::new(self.state, self.thread, self.task_id, provider, turn, save);
        live.looks(look);
        let mut draft = Draft::default();
        let mut silent_until = Clock::now() + SILENCE_LIMIT;
        let mut worked = false;
        // What the person wrote in each of them, without what Mirk adds for the tool.
        let handed = Mutex::default();
        let handing = self.hand_over(kind, call, live.handle(), &handed);
        tokio::pin!(handing);
        loop {
            let event = tokio::select! {
                event = live.events.recv() => match event {
                    Some(event) => event,
                    None => break,
                },
                text = draft.due() => {
                    show_draft(call, &text);
                    continue;
                }
                never = &mut handing => match never {},
                () = tokio::time::sleep_until(silent_until) => {
                    if live.asks() {
                        silent_until = Clock::now() + SILENCE_LIMIT;
                        continue;
                    }
                    // Leaving stops the turn.
                    return Err(AgentError::MaybeSent(format!(
                        "{} timed out after {} minutes without a sign of life and was stopped.",
                        kind.name(),
                        SILENCE_LIMIT.as_secs() / 60
                    )));
                }
            };
            silent_until = Clock::now() + SILENCE_LIMIT;
            live.note(&event);
            if shows_work(&event) {
                worked = true;
                self.time(call, TurnTimes::worked);
            }
            match event {
                AgentEvent::Text(text) => draft.set(text),
                AgentEvent::Command(ended) => {
                    let folder = self.working_dir.to_string_lossy();
                    self.note_command(tested, &folder, &ended);
                }
                AgentEvent::Edited => locked(&self.checks).files_changed(),
                // Noted above. A text that waits can go on waiting.
                AgentEvent::Step(_) => {}
                AgentEvent::Read(id) => {
                    locked(&self.said).extend(locked(&handed).get(&id).cloned());
                }
                AgentEvent::Plan(news) if !aside => {
                    let name = &call.spec.name;
                    note_plan(self.state, self.thread, self.task_id, name, &session, news);
                }
                event => {
                    if let AgentEvent::Session { id, .. } = &event {
                        session.clone_from(id);
                    }
                    if let Some(text) = draft.take() {
                        show_draft(call, &text);
                    }
                    match event {
                        AgentEvent::Activity(line) => call.show("working", line),
                        AgentEvent::Approval(ask) => {
                            locked(&self.times).asked = true;
                            call.show("approval", ask.title);
                        }
                        AgentEvent::ApprovalGone(_) => {
                            call.show("working", format!("{} goes on", kind.name()));
                        }
                        AgentEvent::Session { .. }
                        | AgentEvent::Text(_)
                        | AgentEvent::Command(_)
                        | AgentEvent::Edited
                        | AgentEvent::Read(_)
                        | AgentEvent::Step(_)
                        | AgentEvent::Plan(_) => {}
                    }
                }
            }
        }
        if let Some(text) = draft.take() {
            show_draft(call, &text);
        }
        let (outcome, seen) = live.outcome().await;
        if let Some(seen) = seen {
            self.seen(call, seen);
        }
        outcome.map_err(|err| match err {
            // The same text, so that a usage limit in it is still recognized.
            AgentError::Failed(why) | AgentError::NotSignedIn(why) if worked => {
                AgentError::MaybeSent(why)
            }
            err => err,
        })
    }
}

/// Lines about the connection to the vendor. The tool did nothing for the message yet.
const NO_WORK: [&str; 4] = [
    "Codex lost its connection",
    "Claude does not answer",
    "Waiting for your Claude usage limit",
    "Summarizing the chat so far",
];

/// Whether the tool has begun to work on the message, so that nobody else may get it.
/// The plan in an answer of a tool that has no word for it. Morse puts its steps and thoughts above the
/// answer, and they are no part of a plan.
fn plan_below(answer: &str) -> Option<Proposal> {
    plan_in(&split_thought_and_prose(answer).1)
}

fn shows_work(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::Text(text) => !text.trim().is_empty(),
        AgentEvent::Activity(line) => !NO_WORK.iter().any(|start| line.starts_with(start)),
        AgentEvent::Approval(_)
        | AgentEvent::Command(_)
        | AgentEvent::Edited
        | AgentEvent::Read(_)
        | AgentEvent::Step(_)
        | AgentEvent::Plan(_) => true,
        AgentEvent::Session { .. } | AgentEvent::ApprovalGone(_) => false,
    }
}

/// `outcome` with a text for the chat. An error: the turn is over, and nobody knows what it did.
fn finished(kind: AgentKind, mut outcome: TurnOutcome) -> Result<TurnOutcome> {
    let mut reply = redact_sensitive_text(&outcome.reply);
    let mut why = "The provider returned an empty reply".to_string();
    if outcome.status == TurnStatus::Stopped {
        // The person's own Stop ends the whole chat turn, so this one came from elsewhere.
        why = format!(
            "{} was stopped before it was done. It may already have changed files.",
            kind.name()
        );
        if !reply.trim().is_empty() {
            reply = format!("{}\n\n> {why}", reply.trim_end());
        }
    }
    if reply.trim().is_empty() {
        return Err(AgentError::MaybeSent(why).into());
    }
    outcome.reply = reply;
    Ok(outcome)
}

/// The tools say it in different ways.
fn is_gone(err: &AgentError) -> bool {
    match err {
        AgentError::SessionGone(_) => true,
        AgentError::Failed(why) => why.contains("no longer has this chat"),
        _ => false,
    }
}

/// Otherwise it is Mirk's own turn that has not ended, and a copy would split the chat.
fn is_open_elsewhere(why: &str) -> bool {
    why.contains("open in another")
}

fn show_draft(call: Call<'_>, text: &str) {
    if let Some(progress) = call.progress {
        progress(MorseLiveProgress::Draft {
            draft_markdown: redact_sensitive_text(text),
            detail: "Writing the answer".to_string(),
        });
    }
}

/// Every draft carries the whole answer, so a long one is shown less often than a short one.
#[derive(Default)]
struct Draft {
    waiting: Option<String>,
    not_before: Option<Clock>,
}

impl Draft {
    fn set(&mut self, text: String) {
        self.waiting = Some(text);
    }

    fn take(&mut self) -> Option<String> {
        let text = self.waiting.take()?;
        let pause = Duration::from_millis(80 + text.len() as u64 / 500);
        self.not_before = Some(Clock::now() + pause);
        Some(text)
    }

    /// The next text to show, as soon as it may be shown. Never while there is none.
    async fn due(&mut self) -> String {
        if self.waiting.is_none() {
            std::future::pending::<()>().await;
        }
        if let Some(at) = self.not_before {
            tokio::time::sleep_until(at).await;
        }
        self.take().unwrap_or_default()
    }
}

/// Saves which session of a tool belongs to a chat.
pub(crate) struct SessionLink {
    store: MirkStore,
    thread_id: String,
    kind: AgentKind,
    of_the_chat: bool,
}

/// The name of the tool in the store and in terminal commands.
pub(crate) fn tool_name(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Antigravity => "antigravity",
    }
}

/// What continues the session in a terminal; empty when there is nothing for it.
/// Empty when there is none. The person copies it into a terminal, so the id must be only a name.
pub(crate) fn resume_command(kind: AgentKind, id: &str) -> String {
    match kind {
        _ if !mirk_bridge::is_safe_session_id(id) => String::new(),
        AgentKind::Claude => format!("claude --resume {id}"),
        AgentKind::Codex => format!("codex resume {id}"),
        AgentKind::Antigravity => String::new(),
    }
}

impl SessionLink {
    fn save(&self, id: &str, new: bool) {
        let command = resume_command(self.kind, id);
        let command = self.of_the_chat.then_some(command.as_str());
        let tool = tool_name(self.kind);
        let saved = self
            .store
            .link_agent_session(&self.thread_id, tool, id, command, new);
        if let Err(err) = saved {
            warn!("linking a {tool} session to its chat failed: {err}");
        }
    }
}

/// Looks at the folder once the tool is done, and saves what it changed.
struct Look {
    keeper: Keeper,
    before: Option<Arc<WorkingTreeSnapshot>>,
    place: Folder,
}

#[derive(Clone)]
enum Folder {
    Here(PathBuf),
    There { host: String, folder: String },
}

impl Look {
    fn begins(&self) {
        let before = self.before.as_deref();
        self.keeper
            .begins(before.and_then(WorkingTreeSnapshot::commit));
    }

    /// `has_ended`: the tool is really done. Otherwise it may change more.
    async fn now(&self, has_ended: bool) -> Result<Seen, AgentError> {
        let before = self.before.as_deref();
        let seen = match &self.place {
            Folder::Here(dir) => Ok(providers::changes_of_turn(before, dir).await),
            Folder::There { host, folder } => {
                providers::changes_of_turn_there(before, host, folder).await
            }
        };
        let seen = seen.map(|seen| if has_ended { seen } else { seen.or_more() });
        let known = seen.as_ref().cloned().unwrap_or_default();
        self.keeper.add(known).await;
        seen
    }
}

fn has_ended(outcome: &Result<TurnOutcome, AgentError>) -> bool {
    !matches!(outcome, Err(AgentError::MaybeSent(_)))
}

/// A running turn. However it is left, the tool is told to stop, its session stays linked, its
/// questions disappear, and the chat is free again only when the tool is really done.
pub(crate) struct LiveTurn {
    pub events: mpsc::Receiver<AgentEvent>,
    rest: Option<Rest>,
}

struct Rest {
    state: AppState,
    number: u64,
    session_id: String,
    thread_id: String,
    task_id: String,
    provider_id: &'static str,
    handle: TurnHandle,
    result: Option<tokio::task::JoinHandle<Result<TurnOutcome, AgentError>>>,
    save: Box<dyn Fn(&AgentEvent) + Send + Sync>,
    look: Option<Look>,
}

impl LiveTurn {
    /// Takes a started turn into the list of running ones. `save` sees every event but questions,
    /// also those that arrive after a Stop.
    pub(crate) fn new(
        state: &AppState,
        thread: &mirk_store::ChatThreadSummary,
        task_id: &str,
        provider: ProviderId,
        (handle, events, result): Turn,
        save: impl Fn(&AgentEvent) + Send + Sync + 'static,
    ) -> Self {
        let turns = &state.agent_turns;
        let number = turns
            .last_number
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        locked(&turns.running).push(Running {
            number,
            thread_id: thread.thread_id.clone(),
            turn: handle.clone(),
        });
        Self {
            events,
            rest: Some(Rest {
                state: state.clone(),
                number,
                session_id: thread.session_id.clone(),
                thread_id: thread.thread_id.clone(),
                task_id: task_id.to_string(),
                provider_id: provider.as_str(),
                handle,
                result: Some(result),
                save: Box::new(save),
                look: None,
            }),
        }
    }

    /// The turn works in a folder, and `look` sees what it has changed there at its end.
    fn looks(&mut self, look: Look) {
        if let Some(rest) = &mut self.rest {
            rest.look = Some(look);
        }
    }

    fn handle(&self) -> TurnHandle {
        let rest = self.rest.as_ref().expect("the turn runs");
        rest.handle.clone()
    }

    /// Whether the person has a question to answer.
    fn asks(&self) -> bool {
        self.rest.as_ref().is_some_and(|rest| {
            let open = locked(&rest.state.agent_turns.open);
            let asks = open.iter().any(|ask| ask.number == rest.number);
            asks
        })
    }

    /// Every event has to pass here first: it is saved, and questions reach the person.
    pub(crate) fn note(&self, event: &AgentEvent) {
        if let Some(rest) = &self.rest {
            rest.note(event);
        }
    }

    /// How the turn ended, and what it changed if somebody looks.
    pub(crate) async fn outcome(
        mut self,
    ) -> (
        Result<TurnOutcome, AgentError>,
        Option<Result<Seen, AgentError>>,
    ) {
        let Some(result) = self.rest.as_mut().and_then(|r| r.result.as_mut()) else {
            let over = AgentError::Failed("The turn is over.".to_string());
            return (Err(over), None);
        };
        let outcome = result.await.unwrap_or_else(|err| {
            warn!("a turn broke off: {err}");
            Err(AgentError::MaybeSent(
                "The answer broke off. Your message may have arrived, so Mirk does not send it \
                 again."
                    .to_string(),
            ))
        });
        // Nothing is left to stop. The look goes on when nobody waits for it any more.
        let Some(rest) = self.rest.take() else {
            return (outcome, None);
        };
        let seen = tokio::spawn(rest.finish(has_ended(&outcome))).await;
        (outcome, seen.ok().flatten())
    }
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        let Some(mut rest) = self.rest.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            rest.let_go();
            return;
        };
        let (_, nothing) = mpsc::channel(1);
        let mut events = std::mem::replace(&mut self.events, nothing);
        runtime.spawn(async move {
            rest.handle.stop().await;
            // The turn waits for a reader before it can end.
            while let Some(event) = events.recv().await {
                if !matches!(event, AgentEvent::Approval(_)) {
                    rest.note(&event);
                }
            }
            let ended = match rest.result.take() {
                Some(result) => result.await.is_ok_and(|outcome| has_ended(&outcome)),
                None => false,
            };
            // Out of time, the answer goes on saying that nobody knows.
            let _ = tokio::time::timeout(LOOKING_LIMIT, rest.finish(ended)).await;
        });
    }
}

impl Rest {
    fn note(&self, event: &AgentEvent) {
        match event {
            AgentEvent::Approval(approval) => {
                let ask = OpenApproval {
                    number: self.number,
                    session_id: self.session_id.clone(),
                    thread_id: self.thread_id.clone(),
                    task_id: self.task_id.clone(),
                    provider_id: self.provider_id.to_string(),
                    approval: approval.clone(),
                    turn: self.handle.clone(),
                };
                let event = ServerWsEvent::AgentApproval {
                    session_id: ask.session_id.clone(),
                    thread_id: ask.thread_id.clone(),
                    task_id: ask.task_id.clone(),
                    provider_id: ask.provider_id.clone(),
                    approval: serde_json::json!(ask.approval),
                };
                locked(&self.state.agent_turns.open).push(ask);
                let _ = self.state.events_tx.send(event);
            }
            AgentEvent::ApprovalGone(id) => self.state.close_approvals(self.number, Some(id)),
            AgentEvent::Read(id) => self.message_was_read(id),
            other => (self.save)(other),
        }
    }

    /// Counts also when the turn is being stopped: the message must not run once more.
    fn message_was_read(&self, task_id: &str) {
        let store = &self.state.store;
        match store.waiting_message_was_read(&self.session_id, task_id) {
            // The page reads the chat and the queue together, so it stands in one of them.
            Ok(Some(_)) => {
                let _ = self.state.events_tx.send(ServerWsEvent::ChatChanged {
                    session_id: self.session_id.clone(),
                    thread_id: self.thread_id.clone(),
                });
            }
            Ok(None) => {}
            Err(err) => warn!("saving a message that the tool has read failed: {err:#}"),
        }
    }

    /// The turn is over. Here the chat becomes free, once somebody has looked at the folder.
    async fn finish(mut self, has_ended: bool) -> Option<Result<Seen, AgentError>> {
        self.let_go();
        match self.look.take() {
            Some(look) => Some(look.now(has_ended).await),
            None => None,
        }
    }

    /// Takes its questions off the screen, and messages back that it has not read.
    fn let_go(&self) {
        self.state.close_approvals(self.number, None);
        match self.state.store.take_back_handed(&self.session_id) {
            Ok(Some(machine)) => self.state.broadcast_session_snapshot(&machine),
            Ok(None) => {}
            Err(err) => warn!("taking back messages that were not read failed: {err:#}"),
        }
    }
}

/// However a turn is left, also by an error in Mirk itself, the chat becomes free.
impl Drop for Rest {
    fn drop(&mut self) {
        let turns = &self.state.agent_turns;
        locked(&turns.running).retain(|r| r.number != self.number);
        turns.ended.notify_waiters();
    }
}

impl AppState {
    /// Mirk's own last turn in this chat may still be ending after a Stop.
    pub(crate) async fn wait_for_free_chat(&self, thread_id: &str) -> Result<(), AgentError> {
        let free = self.agent_turns.all_ended(|r| r.thread_id == thread_id);
        if tokio::time::timeout(ENDING_LIMIT, free).await.is_err() {
            return Err(AgentError::Busy(
                "The stopped answer in this chat is still ending. Try again in a moment."
                    .to_string(),
            ));
        }
        if self.is_closing() {
            return Err(AgentError::Failed(
                "Mirk is closing, so this message did not run. Send it again.".to_string(),
            ));
        }
        Ok(())
    }

    /// Takes the questions of a turn off the screen: one, or all of them.
    fn close_approvals(&self, number: u64, only: Option<&str>) {
        let mut closed = Vec::new();
        locked(&self.agent_turns.open).retain(|ask| {
            let gone = ask.number == number && only.is_none_or(|id| id == ask.approval.id);
            if gone {
                closed.push(ServerWsEvent::AgentApprovalClosed {
                    session_id: ask.session_id.clone(),
                    thread_id: ask.thread_id.clone(),
                    approval_id: ask.approval.id.clone(),
                });
            }
            !gone
        });
        for event in closed {
            let _ = self.events_tx.send(event);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP

/// The open questions of a chat, for a page that was just loaded.
pub(crate) async fn list_approvals_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> axum::response::Response {
    let approvals = open_approvals(&state, |ask| ask.thread_id == thread_id);
    Json(serde_json::json!({ "approvals": approvals })).into_response()
}

/// The open questions of every chat, and in `gates` the chats that wait for approval before their
/// turn starts.
pub(crate) async fn all_approvals_handler(
    State(state): State<AppState>,
) -> axum::response::Response {
    let gates = match state.store.chats_waiting_for_approval() {
        Ok(gates) => gates,
        Err(err) => return internal_error("Reading what waits for approval", &err),
    };
    let approvals = open_approvals(&state, |_| true);
    Json(serde_json::json!({ "approvals": approvals, "gates": gates })).into_response()
}

fn open_approvals(
    state: &AppState,
    wanted: impl Fn(&OpenApproval) -> bool,
) -> Vec<serde_json::Value> {
    locked(&state.agent_turns.open)
        .iter()
        .filter(|ask| wanted(ask))
        .map(|ask| {
            serde_json::json!({
                "thread_id": ask.thread_id,
                "task_id": ask.task_id,
                "provider_id": ask.provider_id,
                "approval": ask.approval,
            })
        })
        .collect()
}

#[derive(Deserialize)]
pub(crate) struct DecisionBody {
    decision: Decision,
}

/// The person's answer. 409: the question is not open any more, or the tool did not take it.
pub(crate) async fn decide_approval_handler(
    AxumPath((thread_id, approval_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(body): Json<DecisionBody>,
) -> axum::response::Response {
    let found = locked(&state.agent_turns.open)
        .iter()
        .find(|ask| ask.thread_id == thread_id && ask.approval.id == approval_id)
        .map(|ask| (ask.number, ask.turn.clone()));
    let Some((number, turn)) = found else {
        return json_error(StatusCode::CONFLICT, "This question is no longer open.");
    };
    match turn.decide(&approval_id, body.decision).await {
        Ok(()) => {
            state.close_approvals(number, Some(&approval_id));
            Json(serde_json::json!({ "status": "answered" })).into_response()
        }
        Err(err) => json_error(StatusCode::CONFLICT, &err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_steps_above_an_answer_are_no_plan() {
        let steps = "<think>\n• Read cart.js\n• Searched for sum\n1. Look\n2. Write</think>\n\n";
        let question = plan_below(&format!("{steps}Should it round?"));
        assert_eq!(question, None);
        let plan = plan_below(&format!(
            "{steps}1. Round it in cart.js\n2. Test it\n3. Say so"
        ))
        .unwrap();
        assert_eq!(plan.plan, "1. Round it in cart.js\n2. Test it\n3. Say so");
        let draft = "<think><plan>1. Drop it\n2. Done</plan></think>It is not clear which one.";
        assert_eq!(plan_below(draft), None);
    }

    #[test]
    fn the_times_are_those_of_the_first_attempt_that_showed_something() {
        let began = Clock::now();
        let pause = || std::thread::sleep(Duration::from_millis(20));
        let mut times = TurnTimes::default();
        assert_eq!(times.since(began), [None; 3]);
        times.started();
        times.is_ready();
        let failed = times.since(began);

        pause();
        times.started();
        assert_eq!(times.since(began)[1], None, "the next one is not ready yet");
        times.is_ready();
        pause();
        times.worked();
        let shown = times.since(began);
        assert!(shown[0] > failed[0] && shown[2] > shown[1], "{shown:?}");

        // The answer goes on with another turn of the tool.
        pause();
        times.started();
        times.is_ready();
        times.worked();
        assert_eq!(times.since(began), shown);
    }
}
