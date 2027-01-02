use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use thiserror::Error;

use crate::arbiter::MIN_ARBITER_SCORE;
use crate::router::EngineId;

/// Number of consecutive sub-threshold Arbiter verdicts after which the machine itself trips
/// the circuit breaker and escalates to `WAITING_APPROVAL` instead of looping forever.
pub const MAX_ARBITER_RETRIES: u32 = 2;

/// Authoritative states of a Mirk session state machine $S_i$.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SessionState {
    Idle,
    Planning,
    WaitingSkillConfirm,
    Executing,
    Verifying,
    WaitingApproval,
    Completed,
    /// The answer is saved, but the work is not accepted: a test failed or the Judge asked for
    /// changes. The next message may follow at once.
    NeedsChanges,
    Failed,
    RolledBack,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Planning => "PLANNING",
            Self::WaitingSkillConfirm => "WAITING_SKILL_CONFIRM",
            Self::Executing => "EXECUTING",
            Self::Verifying => "VERIFYING",
            Self::WaitingApproval => "WAITING_APPROVAL",
            Self::Completed => "COMPLETED",
            Self::NeedsChanges => "NEEDS_CHANGES",
            Self::Failed => "FAILED",
            Self::RolledBack => "ROLLED_BACK",
        }
    }

    /// Critical section lock: commands arriving during active execution/verification
    /// or non-idle workflow phases are strictly queued in FIFO `PENDING_QUEUE`.
    pub fn is_locked(self) -> bool {
        matches!(
            self,
            Self::Planning
                | Self::WaitingSkillConfirm
                | Self::Executing
                | Self::Verifying
                | Self::WaitingApproval
        )
    }

    /// Strict execution/verification lock explicitly highlighted in Phase 1 spec.
    pub fn is_execution_or_verification_active(self) -> bool {
        matches!(self, Self::Executing | Self::Verifying)
    }

    pub fn is_terminal_cycle_end(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::NeedsChanges | Self::Failed | Self::RolledBack
        )
    }
}

impl std::str::FromStr for SessionState {
    type Err = StateMachineError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "IDLE" => Ok(Self::Idle),
            "PLANNING" => Ok(Self::Planning),
            "WAITING_SKILL_CONFIRM" => Ok(Self::WaitingSkillConfirm),
            "EXECUTING" => Ok(Self::Executing),
            "VERIFYING" => Ok(Self::Verifying),
            "WAITING_APPROVAL" => Ok(Self::WaitingApproval),
            "COMPLETED" => Ok(Self::Completed),
            "NEEDS_CHANGES" => Ok(Self::NeedsChanges),
            "FAILED" => Ok(Self::Failed),
            "ROLLED_BACK" => Ok(Self::RolledBack),
            other => Err(StateMachineError::UnknownState(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientOrigin {
    Cli,
    DesktopStudio,
    Mobile,
    Web,
    VoiceGate,
    AgentBridge,
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveTask {
    pub task_id: String,
    pub prompt: String,
    pub origin: ClientOrigin,
    pub selected_engine: Option<EngineId>,
    pub approved_skills: Vec<String>,
    pub requires_approval_on_commit: bool,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatTurn>,
    /// What the answer had shown so far, as a chat message. Only read when Mirk ended before the
    /// answer was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsaved_answer: Option<serde_json::Value>,
}

/// Durable input for a Studio turn. Other session commands have their own executors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatTurn {
    pub thread_id: String,
    pub request: serde_json::Value,
    #[serde(default)]
    pub approval: ExecutionApproval,
    /// An interrupted provider invocation must never be automatically replayed.
    #[serde(default)]
    pub claimed: bool,
    /// Older releases saved queued chat prompts without the original model or options.
    #[serde(default)]
    pub needs_resubmission: bool,
}

impl ChatTurn {
    /// The names of the pictures that go with the message.
    pub fn pictures(&self) -> Vec<String> {
        let names = self.request["pictures"].as_array().into_iter().flatten();
        names
            .filter_map(|name| name.as_str().map(str::to_string))
            .collect()
    }

    /// Whether the message only asks for a plan, see [`crate::planning`].
    pub fn plans(&self) -> bool {
        self.request["plan_first"] == true
    }

    /// Whether it starts a plan.
    pub fn starts_plan(&self) -> bool {
        self.request["starts_plan"].is_string()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionApproval {
    #[default]
    NotRequested,
    Awaiting,
    Granted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingCommand {
    pub queue_id: String,
    pub seq_no: u64,
    pub session_id: String,
    pub task_id: String,
    pub prompt: String,
    pub origin: ClientOrigin,
    pub requires_approval_on_commit: bool,
    pub enqueued_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatTurn>,
    /// The tool that works on the message before it has this one, but has not read it yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handed: bool,
    /// It begins only when the person says so: it is work behind a plan that they have not started,
    /// or they stopped an answer to change an earlier message. Later messages go ahead of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// It is held only because an answer was stopped, and not because of a plan.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    paused: bool,
}

impl PendingCommand {
    fn is_work(&self) -> bool {
        let chat = self.chat.as_ref();
        !chat.is_some_and(|chat| chat.plans() || chat.starts_plan())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    RequestExecutionApproval,
    SubmitTask {
        task_id: String,
        prompt: String,
        origin: ClientOrigin,
        requires_approval_on_commit: bool,
    },
    PlanReady {
        selected_engine: EngineId,
        recommended_skills: Vec<String>,
        skills_need_confirm: bool,
    },
    ConfirmSkills {
        approved_skills: Vec<String>,
    },
    RejectSkills,
    TaskFailed {
        reason: String,
    },
    ExecutionFinished {
        exit_code: i32,
        output_digest: String,
        touched_files: Vec<String>,
    },
    /// Explicit guard probe: attempting to complete directly from `EXECUTING`
    /// without passing `VERIFYING` is strictly forbidden.
    AttemptDirectComplete,
    VerificationPassed {
        arbiter_score: f64,
        needs_human_approval: bool,
        summary: String,
    },
    VerificationFailed {
        error_code: String,
        error_message: String,
        circuit_tripped: bool,
        escalate_to_approval: bool,
    },
    /// Verification ran and did not accept the work. There is nothing to retry or to approve: the
    /// answer stays, and the person decides what comes next.
    ChangesNeeded {
        reason: String,
    },
    ApproveAction {
        approver: String,
        origin: ClientOrigin,
    },
    RejectAction {
        reason: String,
        origin: ClientOrigin,
    },
    TriggerRollback {
        reason: String,
    },
    ResetToIdle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionRecord {
    pub seq: u64,
    pub from: SessionState,
    pub to: SessionState,
    pub event_name: String,
    pub note: String,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DispatchOutcome {
    Transitioned {
        record: TransitionRecord,
        state: SessionState,
    },
    Queued {
        command: PendingCommand,
        queue_position: usize,
        locked_by_state: SessionState,
    },
}

#[derive(Debug, Error, PartialEq)]
pub enum StateMachineError {
    #[error(
        "CRITICAL INVARIANT VIOLATION: Direct transition EXECUTING -> COMPLETED is strictly forbidden; session must pass VERIFYING"
    )]
    ForbiddenDirectCompletion,

    #[error("Invalid transition from {from:?} on event {event}")]
    InvalidTransition { from: SessionState, event: String },

    #[error("Unknown session state string: {0}")]
    UnknownState(String),

    #[error("Invalid arbiter score {score}: must be a finite number within 0.0..=100.0")]
    InvalidArbiterScore { score: f64 },
}

/// Authoritative in-memory state machine $S_{t+1} = \delta(S_t, E_t)$ for a single `session_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMachine {
    pub session_id: String,
    pub state: SessionState,
    pub transition_seq: u64,
    pub next_queue_seq: u64,
    pub active_task: Option<ActiveTask>,
    pub pending_queue: VecDeque<PendingCommand>,
    pub last_arbiter_score: Option<f64>,
    pub history: Vec<TransitionRecord>,
    /// Consecutive sub-threshold Arbiter verdicts for the active task.
    #[serde(default)]
    pub verification_attempts: u32,
    /// `true` while the session sits in `WAITING_APPROVAL` because verification did NOT pass
    /// (circuit breaker escalation), as opposed to a normal post-verification approval gate.
    #[serde(default)]
    pub unverified_escalation: bool,
    /// `true` when a human approved a task whose verification never passed.
    /// Such a task ends `COMPLETED` but is explicitly marked as an override.
    #[serde(default)]
    pub verification_overridden: bool,
}

/// So many of the last changes of a session are shown.
const SHOWN_CHANGES: usize = 20;
/// So many characters of the running message are shown.
const SHOWN_PROMPT: usize = 2_000;

impl SessionMachine {
    /// To look at. A page asks for it every few seconds, so what can be long stays away: the saved part
    /// of the answer, the whole message, and all that happened long ago.
    pub fn for_page(mut self) -> Self {
        let old = self.history.len().saturating_sub(SHOWN_CHANGES);
        self.history.drain(..old);
        if let Some(task) = &mut self.active_task {
            task.unsaved_answer = None;
            task.chat = None;
            if let Some((end, _)) = task.prompt.char_indices().nth(SHOWN_PROMPT) {
                task.prompt.truncate(end);
                task.prompt.push('…');
            }
        }
        self
    }

    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            state: SessionState::Idle,
            transition_seq: 0,
            next_queue_seq: 1,
            active_task: None,
            pending_queue: VecDeque::new(),
            last_arbiter_score: None,
            history: Vec::new(),
            verification_attempts: 0,
            unverified_escalation: false,
            verification_overridden: false,
        }
    }

    /// Whether the turn at hand, or the one that just ended, is there to make a plan.
    pub fn plans(&self) -> bool {
        let chat = self
            .active_task
            .as_ref()
            .and_then(|task| task.chat.as_ref());
        chat.is_some_and(ChatTurn::plans)
    }

    /// Whether something waits that begins by itself.
    pub fn has_next(&self) -> bool {
        self.pending_queue.iter().any(|next| !next.held)
    }

    /// Nothing of what waits begins before the person says so.
    pub fn hold_queue(&mut self) {
        for next in &mut self.pending_queue {
            next.paused |= !next.held;
            next.held = true;
        }
    }

    /// What waits goes on by itself again.
    pub fn release_queue(&mut self) {
        for next in &mut self.pending_queue {
            (next.held, next.paused) = (false, false);
        }
    }

    /// A turn of this kind begins. Work never begins right after a plan: the person decides first.
    fn begins(&mut self, chat: Option<ChatTurn>) {
        if chat.as_ref().is_some_and(ChatTurn::starts_plan) {
            self.release_queue();
        } else if chat.as_ref().is_some_and(ChatTurn::plans) {
            for next in self.pending_queue.iter_mut().filter(|next| next.is_work()) {
                (next.held, next.paused) = (true, false);
            }
        }
        if let Some(task) = &mut self.active_task {
            task.chat = chat;
        }
    }

    /// Begins this task ahead of those that wait: it stands in the place of an older one. Only while
    /// nothing runs.
    pub fn submit_first(
        &mut self,
        task_id: impl Into<String>,
        prompt: impl Into<String>,
        origin: ClientOrigin,
        requires_approval_on_commit: bool,
        chat: ChatTurn,
    ) -> Result<TransitionRecord, StateMachineError> {
        if self.state.is_terminal_cycle_end() {
            let _ = self.apply_event(SessionEvent::ResetToIdle)?;
        }
        let record = self.apply_event(SessionEvent::SubmitTask {
            task_id: task_id.into(),
            prompt: prompt.into(),
            origin,
            requires_approval_on_commit,
        })?;
        // Not what waits for a plan: that the person has not agreed to yet.
        for next in self.pending_queue.iter_mut().filter(|next| next.paused) {
            (next.held, next.paused) = (false, false);
        }
        self.begins(Some(chat));
        Ok(record)
    }

    /// Submits a task from any client (CLI, Desktop, Mobile, Web).
    /// If the session is locked (`EXECUTING`, `VERIFYING`, etc.), appends deterministically
    /// to `PENDING_QUEUE` in strict FIFO order.
    pub fn submit_command(
        &mut self,
        task_id: impl Into<String>,
        prompt: impl Into<String>,
        origin: ClientOrigin,
        requires_approval_on_commit: bool,
    ) -> Result<DispatchOutcome, StateMachineError> {
        self.submit_with_chat(task_id, prompt, origin, requires_approval_on_commit, None)
    }

    pub fn submit_with_chat(
        &mut self,
        task_id: impl Into<String>,
        prompt: impl Into<String>,
        origin: ClientOrigin,
        requires_approval_on_commit: bool,
        chat: Option<ChatTurn>,
    ) -> Result<DispatchOutcome, StateMachineError> {
        let task_id = task_id.into();
        let prompt = prompt.into();

        // Auto-reset completed/failed/rolled-back terminal states if no lock is active.
        if self.state.is_terminal_cycle_end() {
            let _ = self.apply_event(SessionEvent::ResetToIdle)?;
        }

        // Strict FIFO: a fresh command must never overtake commands that are already queued.
        let must_queue =
            self.state.is_locked() || (self.state == SessionState::Idle && self.has_next());
        if must_queue {
            let seq_no = self.next_queue_seq;
            self.next_queue_seq += 1;
            let mut cmd = PendingCommand {
                queue_id: format!("q-{}-{}", self.session_id, seq_no),
                seq_no,
                session_id: self.session_id.clone(),
                task_id,
                prompt,
                origin,
                requires_approval_on_commit,
                enqueued_at: Utc::now(),
                chat,
                handed: false,
                held: false,
                paused: false,
            };
            cmd.held = self.state.is_locked() && self.plans() && cmd.is_work();
            self.pending_queue.push_back(cmd.clone());
            // The session is idle but had a backlog (e.g. after FAILED): start the oldest item now.
            if self.state == SessionState::Idle {
                self.drain_next_queued_if_ready()?;
            }
            let queue_position = self
                .pending_queue
                .iter()
                .position(|c| c.queue_id == cmd.queue_id)
                .map_or(self.pending_queue.len(), |i| i + 1);
            let locked_by_state = self.state;
            return Ok(DispatchOutcome::Queued {
                command: cmd,
                queue_position,
                locked_by_state,
            });
        }

        let record = self.apply_event(SessionEvent::SubmitTask {
            task_id,
            prompt,
            origin,
            requires_approval_on_commit,
        })?;
        self.begins(chat);

        Ok(DispatchOutcome::Transitioned {
            record,
            state: self.state,
        })
    }

    /// Applies $S_{t+1} = \delta(S_t, E_t)$ with hard mathematical invariants.
    pub fn apply_event(
        &mut self,
        event: SessionEvent,
    ) -> Result<TransitionRecord, StateMachineError> {
        let from = self.state;
        let (to, event_name, note) = match (&from, event) {
            // Hard invariant: EXECUTING -> COMPLETED is strictly forbidden under all inputs.
            (SessionState::Executing, SessionEvent::AttemptDirectComplete) => {
                return Err(StateMachineError::ForbiddenDirectCompletion);
            }

            (
                SessionState::Planning | SessionState::Executing | SessionState::Verifying,
                SessionEvent::TaskFailed { reason },
            ) => (SessionState::Failed, "TaskFailed", reason),

            (
                SessionState::Idle,
                SessionEvent::SubmitTask {
                    task_id,
                    prompt,
                    origin,
                    requires_approval_on_commit,
                },
            ) => {
                self.verification_attempts = 0;
                self.unverified_escalation = false;
                self.verification_overridden = false;
                self.last_arbiter_score = None;
                self.active_task = Some(ActiveTask {
                    task_id: task_id.clone(),
                    prompt,
                    origin,
                    selected_engine: None,
                    approved_skills: Vec::new(),
                    requires_approval_on_commit,
                    started_at: Utc::now(),
                    chat: None,
                    unsaved_answer: None,
                });
                (
                    SessionState::Planning,
                    "SubmitTask",
                    format!("Task {task_id} accepted from {origin:?}"),
                )
            }

            (
                SessionState::Planning,
                SessionEvent::PlanReady {
                    selected_engine,
                    recommended_skills,
                    skills_need_confirm,
                },
            ) => {
                if let Some(task) = self.active_task.as_mut() {
                    task.selected_engine = Some(selected_engine);
                    if !skills_need_confirm {
                        task.approved_skills = recommended_skills.clone();
                    }
                }
                if skills_need_confirm {
                    (
                        SessionState::WaitingSkillConfirm,
                        "PlanReady",
                        format!(
                            "Engine {selected_engine:?} selected; awaiting skill confirmation for {:?}",
                            recommended_skills
                        ),
                    )
                } else {
                    (
                        SessionState::Executing,
                        "PlanReady",
                        format!("Engine {selected_engine:?} executing with verified read-only skills"),
                    )
                }
            }

            (
                SessionState::WaitingSkillConfirm,
                SessionEvent::ConfirmSkills { approved_skills },
            ) => {
                if let Some(task) = self.active_task.as_mut() {
                    task.approved_skills = approved_skills.clone();
                }
                (
                    SessionState::Executing,
                    "ConfirmSkills",
                    format!("Skills confirmed: {:?}", approved_skills),
                )
            }

            (SessionState::WaitingSkillConfirm, SessionEvent::RejectSkills) => {
                if let Some(task) = self.active_task.as_mut() {
                    task.approved_skills.clear();
                }
                (
                    SessionState::Executing,
                    "RejectSkills",
                    "External skills declined; continuing execution without write skills".to_string(),
                )
            }

            (
                SessionState::Executing,
                SessionEvent::ExecutionFinished {
                    exit_code,
                    output_digest,
                    touched_files,
                },
            ) => (
                SessionState::Verifying,
                "ExecutionFinished",
                format!(
                    "Execution exit={exit_code}, files={}, digest={output_digest}; entering mandatory VERIFYING gate",
                    touched_files.len()
                ),
            ),

            (
                SessionState::Verifying,
                SessionEvent::VerificationPassed {
                    arbiter_score,
                    needs_human_approval,
                    summary,
                },
            ) => {
                // Reject NaN / infinities / out-of-range scores outright: they are not verdicts.
                // (`NaN < 95.0` is false, so without this guard NaN would pass the hard gate.)
                if !arbiter_score.is_finite() || !(0.0..=100.0).contains(&arbiter_score) {
                    return Err(StateMachineError::InvalidArbiterScore { score: arbiter_score });
                }
                self.last_arbiter_score = Some(arbiter_score);
                // Arbiter hard gate: anything below 95.0/100 CANNOT pass VERIFYING!
                if arbiter_score < MIN_ARBITER_SCORE {
                    // Sub-threshold verdict == failed verification: it feeds the circuit breaker
                    // so that remediation can never loop forever.
                    self.verification_attempts += 1;
                    if self.verification_attempts >= MAX_ARBITER_RETRIES {
                        self.unverified_escalation = true;
                        (
                            SessionState::WaitingApproval,
                            "CircuitBreakerEscalated",
                            format!(
                                "Review score {arbiter_score:.2}/100 < mandatory {MIN_ARBITER_SCORE:.1} for {} consecutive attempts; circuit breaker tripped, awaiting user decision",
                                self.verification_attempts
                            ),
                        )
                    } else {
                        (
                            SessionState::Executing,
                            "ArbiterRejectedBelow95",
                            format!(
                                "Review score {arbiter_score:.2}/100 < mandatory {MIN_ARBITER_SCORE:.1}; returning to EXECUTING for remediation (attempt {}/{})",
                                self.verification_attempts, MAX_ARBITER_RETRIES
                            ),
                        )
                    }
                } else {
                    self.verification_attempts = 0;
                    let task_needs_approval = self
                        .active_task
                        .as_ref()
                        .map(|t| t.requires_approval_on_commit)
                        .unwrap_or(false);
                    if needs_human_approval || task_needs_approval {
                        self.unverified_escalation = false;
                        (
                            SessionState::WaitingApproval,
                            "VerificationPassedNeedsApproval",
                            format!(
                                "Review score {arbiter_score:.2}/100 passed ({summary}); awaiting human approval gate"
                            ),
                        )
                    } else {
                        (
                            SessionState::Completed,
                            "VerificationPassed",
                            format!("Review score {arbiter_score:.2}/100 passed: {summary}"),
                        )
                    }
                }
            }

            (
                SessionState::Verifying,
                SessionEvent::VerificationFailed {
                    error_code,
                    error_message,
                    circuit_tripped,
                    escalate_to_approval,
                },
            ) => {
                if !circuit_tripped {
                    (
                        SessionState::Executing,
                        "VerificationRetry",
                        format!("Verification failed ({error_code}: {error_message}); retrying"),
                    )
                } else if escalate_to_approval {
                    self.unverified_escalation = true;
                    (
                        SessionState::WaitingApproval,
                        "CircuitBreakerEscalated",
                        format!(
                            "Circuit breaker tripped on {error_code}: {error_message}; awaiting user decision"
                        ),
                    )
                } else {
                    (
                        SessionState::Failed,
                        "CircuitBreakerHalted",
                        format!("Circuit breaker halted execution ({error_code}: {error_message})"),
                    )
                }
            }

            (SessionState::Verifying, SessionEvent::ChangesNeeded { reason }) => (
                SessionState::NeedsChanges,
                "ChangesNeeded",
                format!("The answer is saved, but the task stays open: {reason}"),
            ),

            (SessionState::Planning, SessionEvent::RequestExecutionApproval)
                if self.active_task.as_ref().and_then(|t| t.chat.as_ref()).is_some() =>
            {
                if let Some(chat) = self.active_task.as_mut().and_then(|t| t.chat.as_mut()) {
                    chat.approval = ExecutionApproval::Awaiting;
                }
                (
                    SessionState::WaitingApproval,
                    "RequestExecutionApproval",
                    "Awaiting operator approval before starting the provider".to_string(),
                )
            }
            (SessionState::WaitingApproval, SessionEvent::ApproveAction { approver, origin })
                if self.active_task.as_ref().and_then(|t| t.chat.as_ref())
                    .is_some_and(|chat| chat.approval == ExecutionApproval::Awaiting) =>
            {
                if let Some(task) = self.active_task.as_mut() {
                    task.requires_approval_on_commit = false;
                    if let Some(chat) = &mut task.chat {
                        chat.approval = ExecutionApproval::Granted;
                        chat.claimed = false;
                    }
                }
                (
                    SessionState::Planning,
                    "ApproveExecution",
                    format!("Execution authorised by {approver} via {origin:?}"),
                )
            }
            (SessionState::WaitingApproval, SessionEvent::ApproveAction { .. })
                if self.active_task.as_ref().is_some_and(|task| task.chat.is_none())
                    && self.history.iter().rev().nth(1).is_some_and(|rec| {
                        rec.event_name == "ExecutionFinished"
                            && rec.note.contains("digest=sha256:awaiting_approval;")
                    }) =>
            {
                self.last_arbiter_score = None;
                (
                    SessionState::Failed,
                    "LegacyChatNeedsResubmission",
                    "This approval was saved by an older version without its execution settings. Send the request again to run it.".to_string(),
                )
            }
            (SessionState::WaitingApproval, SessionEvent::ApproveAction { approver, origin }) => {
                if self.unverified_escalation {
                    // Verification never passed: approval is an explicit, auditable override.
                    self.verification_overridden = true;
                    self.unverified_escalation = false;
                    (
                        SessionState::Completed,
                        "ApproveActionOverride",
                        format!(
                            "VERIFICATION OVERRIDDEN: approved by {approver} via {origin:?} although verification did not pass (last arbiter score: {})",
                            self.last_arbiter_score
                                .map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}"))
                        ),
                    )
                } else {
                    (
                        SessionState::Completed,
                        "ApproveAction",
                        format!("Approved by {approver} via {origin:?}"),
                    )
                }
            }

            (SessionState::WaitingApproval, SessionEvent::RejectAction { reason, origin }) => (
                SessionState::RolledBack,
                "RejectAction",
                format!("Rejected via {origin:?}: {reason}; workspace rolled back"),
            ),

            (
                SessionState::Planning | SessionState::Verifying,
                SessionEvent::TriggerRollback { reason },
            ) if self.active_task.as_ref().is_some_and(|task| task.chat.is_some()) => (
                SessionState::RolledBack,
                "TriggerRollback",
                format!("Interrupted chat turn cancelled: {reason}"),
            ),
            (
                SessionState::Failed | SessionState::WaitingApproval | SessionState::Executing,
                SessionEvent::TriggerRollback { reason },
            ) => (
                SessionState::RolledBack,
                "TriggerRollback",
                format!("Rolled back: {reason}"),
            ),

            (
                SessionState::Completed
                | SessionState::NeedsChanges
                | SessionState::Failed
                | SessionState::RolledBack,
                SessionEvent::ResetToIdle,
            ) => {
                self.active_task = None;
                (
                    SessionState::Idle,
                    "ResetToIdle",
                    "Session returned to IDLE".to_string(),
                )
            }

            (current, invalid_event) => {
                return Err(StateMachineError::InvalidTransition {
                    from: *current,
                    event: format!("{invalid_event:?}"),
                });
            }
        };

        // Double defense-in-depth assertion: EXECUTING -> COMPLETED can never happen.
        if from == SessionState::Executing && to == SessionState::Completed {
            return Err(StateMachineError::ForbiddenDirectCompletion);
        }

        self.transition_seq += 1;
        self.state = to;
        let record = TransitionRecord {
            seq: self.transition_seq,
            from,
            to,
            event_name: event_name.to_string(),
            note,
            timestamp: Utc::now(),
        };
        self.history.push(record.clone());
        Ok(record)
    }

    /// Atomic settle: terminal state -> `IDLE` -> pop oldest queued command -> `PLANNING`.
    /// Alias of [`Self::drain_next_queued_if_ready`] that is safe to call after every terminal state.
    pub fn settle(
        &mut self,
    ) -> Result<Option<(PendingCommand, TransitionRecord)>, StateMachineError> {
        self.drain_next_queued_if_ready()
    }

    /// If the session has finished a run (`COMPLETED`, `NEEDS_CHANGES`, `FAILED`, or `ROLLED_BACK`)
    /// and `PENDING_QUEUE` is non-empty, resets to `IDLE` and immediately pops the
    /// oldest queued command (strict FIFO) into `PLANNING`.
    pub fn drain_next_queued_if_ready(
        &mut self,
    ) -> Result<Option<(PendingCommand, TransitionRecord)>, StateMachineError> {
        let Some(at) = self.pending_queue.iter().position(|next| !next.held) else {
            return Ok(None);
        };
        if self.state.is_terminal_cycle_end() {
            let _ = self.apply_event(SessionEvent::ResetToIdle)?;
        }
        if self.state != SessionState::Idle {
            return Ok(None);
        }
        let Some(next_cmd) = self.pending_queue.remove(at) else {
            return Ok(None);
        };
        let record = self.apply_event(SessionEvent::SubmitTask {
            task_id: next_cmd.task_id.clone(),
            prompt: next_cmd.prompt.clone(),
            origin: next_cmd.origin,
            requires_approval_on_commit: next_cmd.requires_approval_on_commit,
        })?;
        self.begins(next_cmd.chat.clone());
        Ok(Some((next_cmd, record)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_shown_of_a_session_stays_small() {
        let mut machine = SessionMachine::new("s");
        let long = "çok uzun ".repeat(30_000);
        let begin = |machine: &mut SessionMachine, id: &str| {
            let chat = ChatTurn {
                thread_id: "t".to_string(),
                request: serde_json::json!({ "prompt": long }),
                approval: ExecutionApproval::NotRequested,
                claimed: false,
                needs_resubmission: false,
            };
            let origin = ClientOrigin::DesktopStudio;
            let begun = machine.submit_with_chat(id, &long, origin, false, Some(chat));
            assert!(matches!(begun, Ok(DispatchOutcome::Transitioned { .. })));
        };
        for n in 0..50 {
            begin(&mut machine, &format!("t{n}"));
            let done = SessionEvent::TaskFailed {
                reason: "It broke off.".to_string(),
            };
            machine.apply_event(done).unwrap();
            machine.apply_event(SessionEvent::ResetToIdle).unwrap();
        }
        begin(&mut machine, "last");
        let task = machine.active_task.as_mut().unwrap();
        task.unsaved_answer = Some(long.clone().into());
        let (state, seq) = (machine.state, machine.transition_seq);
        let shown = machine.for_page();
        assert_eq!((shown.state, shown.transition_seq), (state, seq));
        let size = serde_json::to_string(&shown).unwrap().len();
        assert!(size < 12_000, "{size}");
        let task = shown.active_task.unwrap();
        assert_eq!(task.task_id, "last");
        assert!(task.prompt.starts_with("çok uzun") && task.prompt.ends_with('…'));
        assert_eq!(task.prompt.chars().count(), SHOWN_PROMPT + 1);
    }

    /// A chat message; one that begins with "plan" asks for a plan, and "start" starts one.
    fn send(machine: &mut SessionMachine, prompt: &str) -> bool {
        let mut request = serde_json::json!({ "plan_first": prompt.starts_with("plan") });
        if prompt == "start" {
            request["starts_plan"] = "m-1".into();
        }
        let chat = ChatTurn {
            thread_id: "t".to_string(),
            request,
            approval: ExecutionApproval::NotRequested,
            claimed: false,
            needs_resubmission: false,
        };
        let origin = ClientOrigin::DesktopStudio;
        let sent = machine.submit_with_chat(prompt, prompt, origin, false, Some(chat));
        matches!(sent.unwrap(), DispatchOutcome::Transitioned { .. })
    }

    fn end(machine: &mut SessionMachine, state: SessionState) -> Option<String> {
        machine.state = state;
        let next = machine.settle().unwrap();
        next.map(|(next, _)| next.prompt)
    }

    #[test]
    fn work_that_waits_does_not_begin_right_after_a_plan() {
        for how in [SessionState::Completed, SessionState::Failed] {
            let mut sm = SessionMachine::new("s");
            assert!(send(&mut sm, "plan it"));
            assert!(!send(&mut sm, "then test"));
            assert_eq!(end(&mut sm, how), None, "{how:?}");
            // It is still so after a restart.
            let saved = serde_json::to_string(&sm).unwrap();
            let mut sm: SessionMachine = serde_json::from_str(&saved).unwrap();
            assert!(!sm.has_next());
            assert!(send(&mut sm, "plan it otherwise"), "a change goes ahead");
            assert!(!send(&mut sm, "and push"));
            assert_eq!(end(&mut sm, how), None);
            // A question is no yes, and what was said after it does not wait for the plan.
            assert!(send(&mut sm, "what is step 2?"), "a question goes ahead");
            assert!(!send(&mut sm, "and step 3?"));
            assert_eq!(end(&mut sm, how).as_deref(), Some("and step 3?"));
            assert_eq!(end(&mut sm, how), None);
            assert!(send(&mut sm, "start"), "and so does the start");
            assert_eq!(end(&mut sm, how).as_deref(), Some("then test"));
            assert_eq!(end(&mut sm, how).as_deref(), Some("and push"));
        }
        // A corrected message lets go what waited because of a stop, and nothing that waits for a plan.
        let chat = || ChatTurn {
            thread_id: "t".to_string(),
            request: serde_json::json!({}),
            approval: ExecutionApproval::NotRequested,
            claimed: false,
            needs_resubmission: false,
        };
        let correct = |sm: &mut SessionMachine| {
            let origin = ClientOrigin::DesktopStudio;
            sm.submit_first("new", "new", origin, false, chat())
                .unwrap();
        };
        let mut sm = SessionMachine::new("s");
        send(&mut sm, "plan it");
        send(&mut sm, "then push");
        assert_eq!(end(&mut sm, SessionState::Completed), None);
        send(&mut sm, "what is step 2?");
        send(&mut sm, "and step 3?");
        sm.hold_queue();
        sm.state = SessionState::Idle;
        assert!(!sm.has_next());
        correct(&mut sm);
        let next = end(&mut sm, SessionState::Completed);
        assert_eq!(next.as_deref(), Some("and step 3?"));
        assert_eq!(end(&mut sm, SessionState::Completed), None);

        let mut sm = SessionMachine::new("s");
        send(&mut sm, "plan it");
        send(&mut sm, "plan more");
        send(&mut sm, "then test");
        let next = end(&mut sm, SessionState::Completed);
        assert_eq!(next.as_deref(), Some("plan more"));
        assert_eq!(end(&mut sm, SessionState::Completed), None);
        // A plan holds the work that waited before it began, and waits for none itself.
        let mut sm = SessionMachine::new("s");
        for prompt in ["work", "then test", "plan it"] {
            send(&mut sm, prompt);
        }
        let next = end(&mut sm, SessionState::Completed);
        assert_eq!(next.as_deref(), Some("then test"));
        send(&mut sm, "and push");
        let next = end(&mut sm, SessionState::Completed);
        assert_eq!(next.as_deref(), Some("plan it"));
        assert!(!send(&mut sm, "plan more"));
        let next = end(&mut sm, SessionState::Completed);
        assert_eq!(
            next.as_deref(),
            Some("plan more"),
            "it goes ahead of the push"
        );
        assert_eq!(end(&mut sm, SessionState::Completed), None);
        sm.release_queue();
        let (next, _) = sm.drain_next_queued_if_ready().unwrap().unwrap();
        assert_eq!(next.prompt, "and push");
        // Without a plan everything goes on by itself.
        let mut sm = SessionMachine::new("s");
        send(&mut sm, "work");
        send(&mut sm, "then test");
        let next = end(&mut sm, SessionState::Completed);
        assert_eq!(next.as_deref(), Some("then test"));
    }

    #[test]
    fn old_pre_execution_gate_requires_the_request_to_be_resubmitted() {
        let mut sm = SessionMachine::new("legacy-chat");
        sm.submit_command("t-old", "publish", ClientOrigin::DesktopStudio, true)
            .unwrap();
        sm.apply_event(SessionEvent::PlanReady {
            selected_engine: EngineId::Gemini,
            recommended_skills: vec![],
            skills_need_confirm: false,
        })
        .unwrap();
        sm.apply_event(SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "sha256:awaiting_approval".into(),
            touched_files: vec![],
        })
        .unwrap();
        sm.apply_event(SessionEvent::VerificationPassed {
            arbiter_score: 98.0,
            needs_human_approval: true,
            summary: "waiting".into(),
        })
        .unwrap();
        let rec = sm
            .apply_event(SessionEvent::ApproveAction {
                approver: "operator".into(),
                origin: ClientOrigin::Cli,
            })
            .unwrap();
        assert_eq!(rec.to, SessionState::Failed);
        assert_eq!(rec.event_name, "LegacyChatNeedsResubmission");
        assert_eq!(sm.last_arbiter_score, None);
    }

    #[test]
    fn work_that_is_not_accepted_stays_open_and_does_not_block_the_next_message() {
        let mut sm = SessionMachine::new("s");
        sm.submit_command("t-1", "fix it", ClientOrigin::Cli, false)
            .unwrap();
        sm.apply_event(SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        })
        .unwrap();
        let unmet = || SessionEvent::ChangesNeeded {
            reason: "npm test failed".into(),
        };
        // Only a finished execution can be judged.
        assert!(sm.apply_event(unmet()).is_err());
        sm.apply_event(SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "d".into(),
            touched_files: vec![],
        })
        .unwrap();
        sm.apply_event(unmet()).unwrap();
        assert_eq!(sm.state, SessionState::NeedsChanges);
        assert_eq!("NEEDS_CHANGES".parse(), Ok(SessionState::NeedsChanges));
        assert!(!sm.state.is_locked());
        let next = sm
            .submit_command("t-2", "try again", ClientOrigin::Cli, false)
            .unwrap();
        assert!(matches!(next, DispatchOutcome::Transitioned { .. }));
        assert_eq!(sm.state, SessionState::Planning);
    }

    #[test]
    fn forbids_direct_executing_to_completed_transition() {
        let mut sm = SessionMachine::new("sess-1");
        sm.submit_command("t-1", "Refactor auth module", ClientOrigin::Cli, false)
            .unwrap();
        sm.apply_event(SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        })
        .unwrap();
        assert_eq!(sm.state, SessionState::Executing);

        let err = sm
            .apply_event(SessionEvent::AttemptDirectComplete)
            .expect_err("EXECUTING -> COMPLETED must fail");
        assert_eq!(err, StateMachineError::ForbiddenDirectCompletion);
        assert_eq!(sm.state, SessionState::Executing);
    }

    #[test]
    fn enforces_fifo_queue_lock_during_executing_and_verifying() {
        let mut sm = SessionMachine::new("sess-fifo");
        let first = sm
            .submit_command("t-1", "Build DB layer", ClientOrigin::DesktopStudio, false)
            .unwrap();
        assert!(matches!(first, DispatchOutcome::Transitioned { .. }));

        sm.apply_event(SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        })
        .unwrap();
        assert!(sm.state.is_execution_or_verification_active());

        // Mobile and CLI send commands simultaneously while EXECUTING is active
        let q1 = sm
            .submit_command("t-2", "Add unit tests", ClientOrigin::Mobile, false)
            .unwrap();
        let q2 = sm
            .submit_command("t-3", "git push origin main", ClientOrigin::Cli, true)
            .unwrap();

        match q1 {
            DispatchOutcome::Queued {
                command,
                queue_position,
                locked_by_state,
            } => {
                assert_eq!(command.seq_no, 1);
                assert_eq!(queue_position, 1);
                assert_eq!(locked_by_state, SessionState::Executing);
            }
            _ => panic!("Expected Queued outcome"),
        }

        match q2 {
            DispatchOutcome::Queued {
                command,
                queue_position,
                ..
            } => {
                assert_eq!(command.seq_no, 2);
                assert_eq!(queue_position, 2);
            }
            _ => panic!("Expected Queued outcome"),
        }

        // Move EXECUTING -> VERIFYING -> COMPLETED (with >= 95.0 Arbiter score)
        sm.apply_event(SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "sha256:abc".to_string(),
            touched_files: vec!["src/db.rs".to_string()],
        })
        .unwrap();
        assert_eq!(sm.state, SessionState::Verifying);

        sm.apply_event(SessionEvent::VerificationPassed {
            arbiter_score: 97.5,
            needs_human_approval: false,
            summary: "All 14 tests green".to_string(),
        })
        .unwrap();
        assert_eq!(sm.state, SessionState::Completed);

        // Drain next in strict FIFO order: t-2 MUST come before t-3!
        let (popped_1, _) = sm.drain_next_queued_if_ready().unwrap().unwrap();
        assert_eq!(popped_1.task_id, "t-2");
        assert_eq!(sm.state, SessionState::Planning);
        assert_eq!(sm.pending_queue.len(), 1);
        assert_eq!(sm.pending_queue.front().unwrap().task_id, "t-3");
    }

    #[test]
    fn rejects_verification_when_arbiter_below_95() {
        let mut sm = SessionMachine::new("sess-arb");
        sm.submit_command("t-1", "Optimize router", ClientOrigin::Cli, false)
            .unwrap();
        sm.apply_event(SessionEvent::PlanReady {
            selected_engine: EngineId::Gemini,
            recommended_skills: vec![],
            skills_need_confirm: false,
        })
        .unwrap();
        sm.apply_event(SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "sha256:def".to_string(),
            touched_files: vec![],
        })
        .unwrap();
        // Score 94.0 < 95.0 must NOT complete!
        sm.apply_event(SessionEvent::VerificationPassed {
            arbiter_score: 94.0,
            needs_human_approval: false,
            summary: "Borderline".to_string(),
        })
        .unwrap();
        assert_eq!(sm.state, SessionState::Executing);
    }

    fn machine_in_verifying(id: &str, approval: bool) -> SessionMachine {
        let mut sm = SessionMachine::new(id);
        sm.submit_command("t-1", "work", ClientOrigin::Cli, approval)
            .unwrap();
        sm.apply_event(SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        })
        .unwrap();
        sm.apply_event(SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "d".into(),
            touched_files: vec![],
        })
        .unwrap();
        sm
    }

    fn verdict(score: f64) -> SessionEvent {
        SessionEvent::VerificationPassed {
            arbiter_score: score,
            needs_human_approval: false,
            summary: "s".into(),
        }
    }

    #[test]
    fn rejects_nan_and_out_of_range_arbiter_scores() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 100.5, 1e9] {
            let mut sm = machine_in_verifying("s-bad", false);
            let err = sm.apply_event(verdict(bad)).expect_err("must reject");
            assert!(matches!(err, StateMachineError::InvalidArbiterScore { .. }));
            assert_eq!(sm.state, SessionState::Verifying);
            assert!(sm.last_arbiter_score.is_none());
        }
        let mut ok = machine_in_verifying("s-ok", false);
        ok.apply_event(verdict(100.0)).unwrap();
        assert_eq!(ok.state, SessionState::Completed);
    }

    #[test]
    fn sub_threshold_scores_trip_circuit_breaker_instead_of_looping() {
        let mut sm = machine_in_verifying("s-loop", false);
        sm.apply_event(verdict(80.0)).unwrap();
        assert_eq!(sm.state, SessionState::Executing);
        sm.apply_event(SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "d".into(),
            touched_files: vec![],
        })
        .unwrap();
        let rec = sm.apply_event(verdict(80.0)).unwrap();
        assert_eq!(sm.state, SessionState::WaitingApproval);
        assert_eq!(rec.event_name, "CircuitBreakerEscalated");
        assert!(sm.unverified_escalation);
    }

    #[test]
    fn approving_unverified_work_is_marked_as_override() {
        let mut sm = machine_in_verifying("s-ovr", false);
        sm.apply_event(SessionEvent::VerificationFailed {
            error_code: "E1".into(),
            error_message: "boom".into(),
            circuit_tripped: true,
            escalate_to_approval: true,
        })
        .unwrap();
        assert_eq!(sm.state, SessionState::WaitingApproval);
        let rec = sm
            .apply_event(SessionEvent::ApproveAction {
                approver: "me".into(),
                origin: ClientOrigin::Cli,
            })
            .unwrap();
        assert_eq!(sm.state, SessionState::Completed);
        assert_eq!(rec.event_name, "ApproveActionOverride");
        assert!(rec.note.contains("OVERRIDDEN"));
        assert!(sm.verification_overridden);
    }

    #[test]
    fn approving_verified_work_is_not_an_override() {
        let mut sm = machine_in_verifying("s-nov", true);
        sm.apply_event(verdict(99.0)).unwrap();
        assert_eq!(sm.state, SessionState::WaitingApproval);
        let rec = sm
            .apply_event(SessionEvent::ApproveAction {
                approver: "me".into(),
                origin: ClientOrigin::Cli,
            })
            .unwrap();
        assert_eq!(rec.event_name, "ApproveAction");
        assert!(!sm.verification_overridden);
    }

    #[test]
    fn new_command_after_failed_does_not_jump_the_queue() {
        let mut sm = machine_in_verifying("s-q", false);
        sm.submit_command("t-2", "second", ClientOrigin::Cli, false)
            .unwrap();
        sm.apply_event(SessionEvent::VerificationFailed {
            error_code: "E".into(),
            error_message: "m".into(),
            circuit_tripped: true,
            escalate_to_approval: false,
        })
        .unwrap();
        assert_eq!(sm.state, SessionState::Failed);

        let out = sm
            .submit_command("t-3", "third", ClientOrigin::Cli, false)
            .unwrap();
        assert!(matches!(out, DispatchOutcome::Queued { .. }));
        // Oldest queued command (t-2) is the one now planning; t-3 waits behind it.
        assert_eq!(sm.active_task.as_ref().unwrap().task_id, "t-2");
        assert_eq!(sm.state, SessionState::Planning);
        assert_eq!(sm.pending_queue.len(), 1);
        assert_eq!(sm.pending_queue.front().unwrap().task_id, "t-3");
    }

    #[test]
    fn settle_drains_after_failed() {
        let mut sm = machine_in_verifying("s-settle", false);
        sm.submit_command("t-2", "second", ClientOrigin::Cli, false)
            .unwrap();
        sm.apply_event(SessionEvent::VerificationFailed {
            error_code: "E".into(),
            error_message: "m".into(),
            circuit_tripped: true,
            escalate_to_approval: false,
        })
        .unwrap();
        let (cmd, _) = sm.settle().unwrap().unwrap();
        assert_eq!(cmd.task_id, "t-2");
        assert_eq!(sm.state, SessionState::Planning);
    }
}
