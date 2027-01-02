use serde::{Deserialize, Serialize};

use crate::arbiter::ArbiterReport;
use crate::router::{EngineId, RoutingDecision, RoutingMode};
use crate::skills::SkillSelectionReport;
use crate::state_machine::{
    ClientOrigin, DispatchOutcome, PendingCommand, SessionEvent, SessionState, TransitionRecord,
};

/// A chat in which Mirk does not answer any more, and how that ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndedWork {
    pub session_id: String,
    pub state: SessionState,
}

/// Client -> `mirkd` WebSocket messages (shared by CLI, Desktop Studio, Mobile, Web).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientWsRequest {
    Subscribe {
        session_id: String,
        origin: ClientOrigin,
    },
    /// Whether the person can see the page. The chat it shows is followed only then.
    Watch {
        is_visible: bool,
    },
    SubmitTask {
        session_id: String,
        task_id: String,
        prompt: String,
        origin: ClientOrigin,
        mode: RoutingMode,
        requires_approval_on_commit: bool,
    },
    ApplyEvent {
        session_id: String,
        event: SessionEvent,
    },
    DispatchToBridge {
        session_id: String,
        job_id: String,
        engine: EngineId,
        working_dir: String,
        prompt_or_cmd: String,
        verify_cmd: Option<String>,
    },
    Ping,
}

/// `mirkd` -> Client real-time WebSocket broadcasts and acknowledgements.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ServerWsEvent {
    SessionSnapshot {
        session_id: String,
        state: SessionState,
        transition_seq: u64,
        pending_queue: Vec<PendingCommand>,
        last_arbiter_score: Option<f64>,
    },
    DispatchResult {
        session_id: String,
        outcome: DispatchOutcome,
        routing: Option<Box<RoutingDecision>>,
        skills: Option<Box<SkillSelectionReport>>,
    },
    StateTransitioned {
        session_id: String,
        record: TransitionRecord,
        state: SessionState,
        pending_count: usize,
    },
    AgentStreamChunk {
        session_id: String,
        job_id: String,
        stream: StreamChannel,
        line: String,
        /// For the text of an answer: so much of what was told before stays in front of `line`,
        /// counted as a browser does it (UTF-16).
        #[serde(default, skip_serializing_if = "is_zero")]
        from: usize,
    },
    AgentStageActivity {
        session_id: String,
        agent_source: String,
        model_name: String,
        phase: String,
        detail: String,
        subagent_label: Option<String>,
        progress_pct: u8,
    },
    ArbiterEvaluated {
        session_id: String,
        report: ArbiterReport,
    },
    /// A command-line tool is being set up in the background, or that ended.
    ToolSetupUpdated {
        tools: serde_json::Value,
    },
    /// The check of the installed tools ended after a page had got the last known list.
    ProvidersUpdated,
    /// Another computer was connected, looked at or disconnected.
    ComputersUpdated,
    /// A tool asks during a turn: it waits until the person answers, or the turn is stopped.
    AgentApproval {
        session_id: String,
        thread_id: String,
        task_id: String,
        provider_id: String,
        /// `id`, `title`, `detail`, `cwd`, `can_allow_session` and `questions`.
        approval: serde_json::Value,
    },
    /// This question is no longer open: answered, withdrawn, or the turn ended.
    AgentApprovalClosed {
        session_id: String,
        thread_id: String,
        approval_id: String,
    },
    /// The list of the tools' own sessions changed (`GET /api/v1/agent-sessions`).
    AgentSessionsUpdated,
    /// The list of remote sessions changed (`GET /api/v1/remote/sessions`).
    RemoteSessionsChanged,
    /// Chats belong together in another way than before, or some were put away, taken back or renamed.
    ChatsChanged,
    /// The sessions of all chats in which Mirk answers right now. Comes when one begins or ends.
    ChatsWorking {
        session_ids: Vec<String>,
        /// The one that has just come to its end by itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended: Option<EndedWork>,
    },
    /// A chat got messages outside of a turn: written in a terminal, or kept after a Stop.
    ChatChanged {
        session_id: String,
        thread_id: String,
    },
    UsageUpdated {
        usage: serde_json::Value,
        model_status: serde_json::Value,
        now: i64,
    },
    TerminalEvent {
        session_id: String,
        thread_id: String,
        cmd_id: String,
        phase: String,
        source: String,
        shell: String,
        cwd: String,
        command: Option<String>,
        chunk: Option<String>,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
    },
    TasksUpdated {
        session_id: String,
        thread_id: String,
        tasks: Vec<serde_json::Value>,
    },
    /// The agent changed the task list it keeps for itself.
    PlanUpdated {
        session_id: String,
        thread_id: String,
        plan: crate::agent_plan::AgentPlan,
    },
    /// Steps of the running answer have begun, gone on or ended.
    StepsUpdated {
        session_id: String,
        thread_id: String,
        task_id: String,
        /// Only those that changed since the last time.
        steps: Vec<crate::steps::TurnStep>,
        /// The numbers of the whole answer.
        work: crate::steps::AnswerWork,
    },
    /// An agent works in the session of a chat, or no longer does, outside of Mirk.
    OutsideWork {
        session_id: String,
        thread_id: String,
        /// The name of the tool, e.g. "Claude Code".
        tool: String,
        is_working: bool,
        doing: Option<String>,
    },
    /// What a tool has left running in a chat beside its answers, and what has ended there since the
    /// last message.
    BackgroundWork {
        session_id: String,
        thread_id: String,
        tasks: Vec<serde_json::Value>,
    },
    Error {
        code: String,
        message: String,
    },
    Pong,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamChannel {
    Stdout,
    Stderr,
    System,
    AssistantDraft,
}

/// Outbound Bridge Agent (`mirk agent`) -> `mirkd` Hub WebSocket frames.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AgentWsMessage {
    Register {
        agent_id: String,
        os: String,
        arch: String,
        default_shell: String,
        detected_clis: Vec<String>,
    },
    StreamChunk {
        session_id: String,
        job_id: String,
        stream: StreamChannel,
        line: String,
    },
    JobCompleted {
        session_id: String,
        job_id: String,
        exec_exit_code: i32,
        verify_exit_code: i32,
        output_digest: String,
        touched_files: Vec<String>,
    },
    Heartbeat {
        agent_id: String,
    },
}

/// `mirkd` Hub -> Outbound Bridge Agent commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServerToAgentCommand {
    Registered {
        agent_id: String,
    },
    ExecuteJob {
        session_id: String,
        job_id: String,
        engine: EngineId,
        working_dir: String,
        prompt_or_cmd: String,
        verify_cmd: Option<String>,
    },
    Ping,
}
