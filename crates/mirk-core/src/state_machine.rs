use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use thiserror::Error;

use crate::arbiter::MIN_ARBITER_SCORE;
use crate::router::EngineId;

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
        matches!(self, Self::Completed | Self::Failed | Self::RolledBack)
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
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
}

impl SessionMachine {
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
        }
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
        let task_id = task_id.into();
        let prompt = prompt.into();

        // Auto-reset completed/rolled-back terminal states if no lock is active.
        if self.state.is_terminal_cycle_end() {
            let _ = self.apply_event(SessionEvent::ResetToIdle)?;
        }

        if self.state.is_locked() {
            let seq_no = self.next_queue_seq;
            self.next_queue_seq += 1;
            let cmd = PendingCommand {
                queue_id: format!("q-{}-{}", self.session_id, seq_no),
                seq_no,
                session_id: self.session_id.clone(),
                task_id,
                prompt,
                origin,
                requires_approval_on_commit,
                enqueued_at: Utc::now(),
            };
            self.pending_queue.push_back(cmd.clone());
            return Ok(DispatchOutcome::Queued {
                command: cmd,
                queue_position: self.pending_queue.len(),
                locked_by_state: self.state,
            });
        }

        let record = self.apply_event(SessionEvent::SubmitTask {
            task_id,
            prompt,
            origin,
            requires_approval_on_commit,
        })?;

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
                SessionState::Idle,
                SessionEvent::SubmitTask {
                    task_id,
                    prompt,
                    origin,
                    requires_approval_on_commit,
                },
            ) => {
                self.active_task = Some(ActiveTask {
                    task_id: task_id.clone(),
                    prompt,
                    origin,
                    selected_engine: None,
                    approved_skills: Vec::new(),
                    requires_approval_on_commit,
                    started_at: Utc::now(),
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
                self.last_arbiter_score = Some(arbiter_score);
                // Arbiter hard gate: anything below 95.0/100 CANNOT pass VERIFYING!
                if arbiter_score < MIN_ARBITER_SCORE {
                    (
                        SessionState::Executing,
                        "ArbiterRejectedBelow95",
                        format!(
                            "Arbiter score {arbiter_score:.2}/100 < mandatory {MIN_ARBITER_SCORE:.1}; returning to EXECUTING for remediation"
                        ),
                    )
                } else {
                    let task_needs_approval = self
                        .active_task
                        .as_ref()
                        .map(|t| t.requires_approval_on_commit)
                        .unwrap_or(false);
                    if needs_human_approval || task_needs_approval {
                        (
                            SessionState::WaitingApproval,
                            "VerificationPassedNeedsApproval",
                            format!(
                                "Arbiter {arbiter_score:.2}/100 passed ({summary}); awaiting human approval gate"
                            ),
                        )
                    } else {
                        (
                            SessionState::Completed,
                            "VerificationPassed",
                            format!("Arbiter {arbiter_score:.2}/100 passed: {summary}"),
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

            (SessionState::WaitingApproval, SessionEvent::ApproveAction { approver, origin }) => (
                SessionState::Completed,
                "ApproveAction",
                format!("Approved by {approver} via {origin:?}"),
            ),

            (SessionState::WaitingApproval, SessionEvent::RejectAction { reason, origin }) => (
                SessionState::RolledBack,
                "RejectAction",
                format!("Rejected via {origin:?}: {reason}; workspace rolled back"),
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
                SessionState::Completed | SessionState::Failed | SessionState::RolledBack,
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

    /// If the session has finished a run (`COMPLETED`, `FAILED`, or `ROLLED_BACK`)
    /// and `PENDING_QUEUE` is non-empty, resets to `IDLE` and immediately pops the
    /// oldest queued command (strict FIFO) into `PLANNING`.
    pub fn drain_next_queued_if_ready(
        &mut self,
    ) -> Result<Option<(PendingCommand, TransitionRecord)>, StateMachineError> {
        if self.state.is_terminal_cycle_end() {
            let _ = self.apply_event(SessionEvent::ResetToIdle)?;
        }
        if self.state != SessionState::Idle {
            return Ok(None);
        }
        let Some(next_cmd) = self.pending_queue.pop_front() else {
            return Ok(None);
        };
        let record = self.apply_event(SessionEvent::SubmitTask {
            task_id: next_cmd.task_id.clone(),
            prompt: next_cmd.prompt.clone(),
            origin: next_cmd.origin,
            requires_approval_on_commit: next_cmd.requires_approval_on_commit,
        })?;
        Ok(Some((next_cmd, record)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
