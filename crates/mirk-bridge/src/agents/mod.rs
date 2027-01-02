//! Chats with Claude, Codex and Antigravity through the long-lived official protocols of their own
//! command-line tools: live text, approvals during a turn, a real Stop, the same session as the
//! tool itself, and the tool's own sign-in instead of an API key.
//!
//! Each tool has its own module with the same two functions; this file holds the types they share
//! and passes calls on by [`AgentKind`]. [`child`] starts the programs, [`rpc`] talks to those that
//! speak JSON-RPC. Tests play the tools with `tests/support/fake_agent.rs`.

mod antigravity;
pub mod child;
mod claude;
pub mod claude_cloud;
mod codex;
mod codex_approvals;
pub mod codex_cloud;
mod codex_server;
mod last_list;
mod remote;
pub mod rpc;
pub mod session_watch;
mod steps;

pub(crate) use claude::usage_of_print as usage_of_claude_print;
pub(crate) use remote::{add_claude_bridges, antigravity_chat_of};
pub use remote::{is_remote_antigravity_transcript, remote_sessions, running_claude_bridges};
pub use steps::{StepNews, StepWhat};

use crate::morse_agent::MorseUsage;
use crate::providers::ProviderId;
use crate::tool_install::Tool;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Claude,
    Codex,
    Antigravity,
}

impl AgentKind {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Antigravity];

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }

    pub fn tool(self) -> Tool {
        match self {
            Self::Claude => Tool::Claude,
            Self::Codex => Tool::Codex,
            Self::Antigravity => Tool::Antigravity,
        }
    }

    pub fn from_provider(provider: ProviderId) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.tool().provider() == provider)
    }
}

/// What the tool may do without asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    ReadOnly,
    /// It only looks around and makes a plan. This belongs to one message and is no
    /// [`mirk_core::PermissionMode`]: what the person chose counts again for the work.
    Plan,
    Ask,
    AutoEdit,
    /// The tool checks by itself which commands need no question.
    Auto,
    FullAuto,
}

impl From<mirk_core::PermissionMode> for Access {
    fn from(mode: mirk_core::PermissionMode) -> Self {
        match mode {
            mirk_core::PermissionMode::Ask => Self::Ask,
            mirk_core::PermissionMode::AutoEdit => Self::AutoEdit,
            mirk_core::PermissionMode::Auto => Self::Auto,
            mirk_core::PermissionMode::FullAuto => Self::FullAuto,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// The tool's program when the caller already knows it; `None` looks it up.
    pub program: Option<PathBuf>,
    pub cwd: PathBuf,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: Access,
    /// The session to continue; `None` starts a new one.
    pub session_id: Option<String>,
    /// Continue as a copy and leave the given session as it is.
    pub fork: bool,
    /// Mirk's task id.
    pub client_id: String,
    pub images: Vec<PathBuf>,
    /// When the tool should sum up the chat by itself, in tokens; `None` leaves it to the tool. A
    /// choice in the tool's own settings on this computer comes first.
    pub context_window: Option<u64>,
}

/// What the person says while the tool works on a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// Mirk's id of this message.
    pub id: String,
    pub text: String,
    pub images: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// Sent as soon as the id is known, so that it can be saved before anything else happens.
    Session {
        id: String,
        forked: bool,
    },
    /// The whole answer so far, not only the new part.
    Text(String),
    /// One short line, e.g. "Running: npm test".
    Activity(String),
    /// A command has ended.
    Command(EndedCommand),
    /// A file was changed. What was tested before may no longer hold.
    Edited,
    /// A step has begun, has more to tell, or is over.
    Step(StepNews),
    /// The tool's own task list has changed.
    Plan(mirk_core::PlanNews),
    Approval(ApprovalRequest),
    /// This approval is no longer open.
    ApprovalGone(String),
    /// The tool has read this message, which it got during the turn; see [`TurnHandle::say`].
    Read(String),
}

/// A whole task list, as Codex and Antigravity send it. `title` is the field with the words.
fn plan_of(steps: &serde_json::Value, title: &str) -> mirk_core::PlanNews {
    let step = |step: &serde_json::Value| {
        Some(mirk_core::PlanStep {
            id: None,
            title: step[title].as_str()?.to_string(),
            status: mirk_core::StepStatus::from_tool(step["status"].as_str().unwrap_or_default())?,
        })
    };
    let steps = steps.as_array().into_iter().flatten();
    mirk_core::PlanNews::All(steps.filter_map(step).collect())
}

/// A command the tool ran, as evidence of what really happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedCommand {
    pub command: String,
    /// `None`: it did not run to its end, or the tool does not tell.
    pub exit_code: Option<i32>,
    /// The last part of what it printed.
    pub output: String,
}

impl EndedCommand {
    pub const MAX_OUTPUT: usize = 6_000;

    pub fn new(command: &str, exit_code: Option<i32>, output: &str) -> Self {
        let cut = output.len().saturating_sub(Self::MAX_OUTPUT);
        let cut = (cut..=output.len()).find(|at| output.is_char_boundary(*at));
        Self {
            command: command.to_string(),
            exit_code,
            output: output[cut.unwrap_or_default()..].to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub cwd: Option<String>,
    pub can_allow_session: bool,
    /// What "allow for this chat" covers beyond this one request, one item per line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_scope: Option<String>,
    /// Empty for a plain approval.
    pub questions: Vec<Question>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub text: String,
    pub options: Vec<String>,
    pub free_text: bool,
    /// Hide what is typed, and never store or log it.
    pub secret: bool,
}

/// As JSON: `"allow"`, `"allow_for_session"`, `"deny"` or `{"answers": {"<question id>": ["…"]}}`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    AllowForSession,
    Deny,
    Answers(BTreeMap<String, Vec<String>>),
}

impl std::fmt::Debug for Decision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Allow => "Allow",
            Self::AllowForSession => "AllowForSession",
            Self::Deny => "Deny",
            // An answer may be a password.
            Self::Answers(_) => "Answers(..)",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Completed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    pub reply: String,
    pub session_id: Option<String>,
    pub status: TurnStatus,
    pub usage: Option<MorseUsage>,
    /// The plan, when this turn was there to make one and the tool has a signal of its own for it.
    /// The reply is the same text then.
    pub plan: Option<mirk_core::planning::Proposal>,
}

#[cfg(test)]
impl TurnOutcome {
    fn plan_text(&self) -> Option<&str> {
        self.plan.as_ref().map(|plan| plan.plan.as_str())
    }
}

/// The texts are complete sentences for the person.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error("This tool is still being set up. Try again in a moment.")]
    NotInstalled,
    #[error("{0}")]
    NotSignedIn(String),
    /// The caller may use the older one-shot way instead: nothing was sent.
    #[error("{0}")]
    TooOld(String),
    /// The session is open in another program: nothing was sent.
    #[error("{0}")]
    Busy(String),
    /// The session to continue no longer exists: nothing was sent. The caller may start a new one
    /// and hand over the conversation.
    #[error("{0}")]
    SessionGone(String),
    /// The message may have arrived. It must not be sent again.
    #[error("{0}")]
    MaybeSent(String),
    /// The other computer cannot be reached, so no other tool there can help: nothing was sent.
    #[error("{0}")]
    Unreachable(String),
    /// The other computer is there but does not let Mirk in: the person has to sign in to it, see
    /// [`crate::ssh_sign_in`]. Nothing was sent.
    #[error("{0}")]
    SignIn(String),
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Working,
    NeedsApproval,
    NeedsInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub kind: AgentKind,
    pub id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub updated_at_ms: Option<i64>,
    pub state: SessionState,
    pub open_elsewhere: bool,
    /// It was opened for another device at some time. Only Codex says so in its list; for the
    /// others see [`remote_sessions`].
    pub remote: bool,
}

/// Steers a running turn. Cheap to clone.
#[derive(Debug, Clone)]
pub struct TurnHandle {
    commands: mpsc::UnboundedSender<TurnCommand>,
}

/// What a turn's task receives from its [`TurnHandle`]s.
#[derive(Debug)]
pub(crate) enum TurnCommand {
    Decide {
        approval_id: String,
        decision: Decision,
        /// Answer once the decision was passed on, or say why not. Dropping it means the approval
        /// is gone.
        done: oneshot::Sender<Result<(), AgentError>>,
    },
    /// Hand the message over as soon as the tool can take it, and answer whether it has it.
    /// Dropping `done` means no. A message is handed over only once.
    Say {
        said: Said,
        done: oneshot::Sender<bool>,
    },
    /// Deny what is open, ask the tool to stop, and end its program if it does not.
    Stop,
}

impl TurnHandle {
    /// The handle, and the commands for the turn's task. The receiver yields `None` once every
    /// handle is gone, which is no reason to stop the turn.
    pub(crate) fn new() -> (Self, mpsc::UnboundedReceiver<TurnCommand>) {
        let (commands, receiver) = mpsc::unbounded_channel();
        (Self { commands }, receiver)
    }

    pub async fn decide(&self, approval_id: &str, decision: Decision) -> Result<(), AgentError> {
        let (done, answer) = oneshot::channel();
        // When the turn is over, `done` is dropped with the command and `answer` fails.
        let _ = self.commands.send(TurnCommand::Decide {
            approval_id: approval_id.to_string(),
            decision,
            done,
        });
        answer.await.unwrap_or_else(|_| {
            Err(AgentError::Failed(
                "This question is no longer open.".to_string(),
            ))
        })
    }

    /// Hands over a further message while the tool works. `true`: the tool has it and reads it after
    /// what it does right now. Only [`AgentEvent::Read`] tells that it did. When the turn ends
    /// without that, nobody has read the message and nobody will: it is still to be sent.
    pub async fn say(&self, said: Said) -> bool {
        let (done, answer) = oneshot::channel();
        let _ = self.commands.send(TurnCommand::Say { said, done });
        answer.await.unwrap_or(false)
    }

    /// Asks the turn to stop; it ends through its `JoinHandle` with [`TurnStatus::Stopped`]. Does
    /// nothing when the turn is already over.
    pub async fn stop(&self) {
        let _ = self.commands.send(TurnCommand::Stop);
    }
}

/// A running turn. The receiver ends with the turn; the task holds the result.
pub type Turn = (
    TurnHandle,
    mpsc::Receiver<AgentEvent>,
    JoinHandle<Result<TurnOutcome, AgentError>>,
);

/// How many events of a turn may wait for the receiver.
pub(crate) const EVENT_BUFFER: usize = 256;

/// Starts one turn. An error here means that nothing was sent, unless it is
/// [`AgentError::MaybeSent`].
pub async fn start_turn(kind: AgentKind, req: TurnRequest) -> Result<Turn, AgentError> {
    match kind {
        AgentKind::Claude => claude::start_turn(req).await,
        AgentKind::Codex => codex::start_turn(req).await,
        AgentKind::Antigravity => antigravity::start_turn(req).await,
    }
}

/// The sessions that run or are known right now, without their messages. `program` as in
/// [`TurnRequest::program`].
pub async fn live_sessions(
    kind: AgentKind,
    program: Option<PathBuf>,
) -> Result<Vec<SessionInfo>, AgentError> {
    match kind {
        AgentKind::Claude => claude::live_sessions(program).await,
        AgentKind::Codex => codex::live_sessions(program).await,
        AgentKind::Antigravity => antigravity::live_sessions(program).await,
    }
}

/// Something that a tool has started and that goes on beside its answers, such as a dev server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundTask {
    pub id: String,
    /// In the words of the tool.
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub since_ms: i64,
    /// `None` while it runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<BackgroundEnd>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundEnd {
    pub how: HowEnded,
    /// What the tool said about it, or why Mirk has ended it.
    pub words: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HowEnded {
    Completed,
    Failed,
    Stopped,
}

/// What goes on beside the answers in a session, and what has ended there since the last message.
/// Only Claude Code tells.
pub fn background_tasks(session_id: &str) -> Vec<BackgroundTask> {
    claude::background::of(session_id)
}

/// The sessions for which there are [`background_tasks`].
pub fn sessions_with_background_tasks() -> Vec<String> {
    claude::background::known()
}

/// The id of a session comes when its [`background_tasks`] have changed.
pub fn background_changes() -> tokio::sync::broadcast::Receiver<String> {
    claude::background::changes()
}

/// Asks the tool to stop such a task, or forgets one that has ended. `false`: there is none.
pub fn stop_background_task(session_id: &str, task_id: &str) -> bool {
    claude::background::stop(session_id, task_id)
}

/// The chat of this session is gone, so nothing may go on in it. A turn has to be stopped first.
pub fn let_go(session_id: &str) {
    claude::let_go(session_id);
}

/// Call this after a sign-in or a sign-out, and before and after an update of `program`. What waits
/// for the next message ends now, what works ends after its turn, and the next chat starts afresh.
pub async fn restart(kind: AgentKind, program: &Path) {
    match kind {
        AgentKind::Claude => {
            tokio::join!(claude::restart(program), claude_cloud::restart(program));
        }
        AgentKind::Codex => codex::restart(program).await,
        AgentKind::Antigravity => antigravity::restart(program).await,
    }
}

/// Time and length of a file, to notice that somebody has written to it. The file is not opened.
pub(crate) type FileStamp = Option<(SystemTime, u64)>;

pub(crate) fn file_stamp(path: &Path) -> FileStamp {
    let file = std::fs::metadata(path).ok()?;
    Some((file.modified().ok()?, file.len()))
}

/// Collects the small pieces a tool streams. [`AgentEvent::Text`] carries the whole answer, so one
/// event per word would copy a long answer thousands of times; this allows one every
/// [`LiveText::PAUSE`].
///
/// In a turn's `select!` loop: send what `push` returns, send `flush()` when `due()` completes, and
/// also before every other event, so that the order stays right.
#[derive(Debug, Default)]
pub(crate) struct LiveText {
    text: String,
    sent_at: Option<Instant>,
    waiting: bool,
}

impl LiveText {
    pub(crate) const PAUSE: Duration = Duration::from_millis(60);

    pub(crate) fn push(&mut self, piece: &str) -> Option<AgentEvent> {
        self.text.push_str(piece);
        self.changed(!piece.is_empty())
    }

    /// Replaces the answer, e.g. with the final text of a message.
    pub(crate) fn set(&mut self, text: String) -> Option<AgentEvent> {
        let changed = self.text != text;
        self.text = text;
        self.changed(changed)
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// What was held back, if anything.
    pub(crate) fn flush(&mut self) -> Option<AgentEvent> {
        if !self.waiting {
            return None;
        }
        self.waiting = false;
        self.sent_at = Some(Instant::now());
        Some(AgentEvent::Text(self.text.clone()))
    }

    /// Completes when held-back text may be sent; never while there is none.
    pub(crate) async fn due(&self) {
        match self.sent_at {
            _ if !self.waiting => std::future::pending().await,
            Some(at) => tokio::time::sleep_until(at + Self::PAUSE).await,
            None => {}
        }
    }

    fn changed(&mut self, changed: bool) -> Option<AgentEvent> {
        self.waiting |= changed;
        let may_send = self.sent_at.is_none_or(|at| at.elapsed() >= Self::PAUSE);
        may_send.then(|| self.flush()).flatten()
    }
}

/// Plays a tool in the unit tests of this folder.
#[cfg(test)]
#[path = "../../tests/support/fake_agent.rs"]
pub(crate) mod fake_agent;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_lists_of_codex_and_antigravity() {
        use mirk_core::{PlanNews, StepStatus::*};
        let codex = serde_json::json!([{"step": "Read", "status": "completed"},
            {"step": "Fix", "status": "inProgress"}, {"status": "pending"}]);
        let agy = serde_json::json!([{"content": "Read", "status": "completed", "priority": "high"},
            {"content": "Fix", "status": "in_progress"}]);
        for (list, field) in [(codex, "step"), (agy, "content")] {
            let PlanNews::All(steps) = plan_of(&list, field) else {
                panic!("a whole list")
            };
            let view: Vec<_> = steps.iter().map(|s| (s.title.as_str(), s.status)).collect();
            assert_eq!(view, [("Read", Completed), ("Fix", InProgress)]);
        }
    }

    #[test]
    fn kinds_match_their_providers() {
        for kind in AgentKind::ALL {
            assert_eq!(AgentKind::from_provider(kind.tool().provider()), Some(kind));
        }
        assert_eq!(AgentKind::from_provider(ProviderId::GoogleGemini), None);
    }

    #[test]
    fn decisions_have_a_plain_json_form_and_hide_answers() {
        let read = |json: &str| serde_json::from_str::<Decision>(json).unwrap();
        assert_eq!(read(r#""allow_for_session""#), Decision::AllowForSession);
        let answers = read(r#"{"answers":{"q1":["hunter2"]}}"#);
        let expected = BTreeMap::from([("q1".to_string(), vec!["hunter2".to_string()])]);
        assert_eq!(answers, Decision::Answers(expected));
        assert!(!format!("{answers:?}").contains("hunter2"));
    }

    #[tokio::test]
    async fn a_handle_reports_whether_the_question_was_still_open() {
        let (handle, mut commands) = TurnHandle::new();
        let turn = tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                match command {
                    TurnCommand::Decide {
                        approval_id, done, ..
                    } if approval_id == "open" => done.send(Ok(())).unwrap(),
                    TurnCommand::Decide { .. } | TurnCommand::Say { .. } => {}
                    TurnCommand::Stop => break,
                }
            }
        });
        handle.decide("open", Decision::Allow).await.unwrap();
        handle.decide("gone", Decision::Allow).await.unwrap_err();
        handle.stop().await;
        turn.await.unwrap();
        handle.decide("open", Decision::Deny).await.unwrap_err();
        handle.stop().await;
    }

    #[tokio::test]
    async fn live_text_is_sent_in_steps_and_never_lost() {
        let text = |t: &str| Some(AgentEvent::Text(t.to_string()));
        let mut live = LiveText::default();
        assert_eq!(live.push("a"), text("a"));
        // As if the last event were just sent, however slow this computer is.
        live.sent_at = Some(Instant::now() + Duration::from_secs(1));
        assert_eq!(live.push("b"), None);
        assert_eq!(live.push("c"), None);
        live.due().await;
        assert_eq!(live.flush(), text("abc"));
        assert_eq!(live.flush(), None);
        assert_eq!(live.set("abc".to_string()), None);
        let nothing = tokio::time::timeout(LiveText::PAUSE * 3, live.due()).await;
        assert!(nothing.is_err(), "nothing is waiting");
        assert_eq!(live.push("d"), text("abcd"));
        assert_eq!(live.text(), "abcd");
    }
}
