use anyhow::Result;
use mirk_core::{
    classify_task, pack_context_within_budget, ArbiterInput, ArbiterReport, BreakerDecision,
    CircuitBreaker, ClientOrigin, ContextFileInput, EngineId, MirkArbiter, RoutingDecision,
    RoutingMode, SessionEvent, SessionState, SkillEngine, SmartRouter, StateCapsule, StepTokenPlan,
};
use mirk_store::MirkStore;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::devsly_mcp::{build_dynamic_schemas_for_selection, DynamicMcpToolSchema};

#[derive(Debug, Clone)]
pub struct ExecutionAttemptOutput {
    pub exec_exit_code: i32,
    pub verify_exit_code: i32,
    pub linter_warnings: usize,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub output_digest: String,
    pub touched_files: Vec<String>,
}

/// Pluggable execution + verification step runner so the Phase 4 closed-loop orchestrator
/// works identically across Local Bridge CLIs, Cloud SDKs, and deterministic unit/E2E tests.
pub trait StepExecutor: Send + Sync {
    fn run_attempt(
        &self,
        attempt_no: u32,
        engine: EngineId,
        model_slug: &str,
        effective_prompt: &str,
        loaded_tools: &[DynamicMcpToolSchema],
    ) -> Result<ExecutionAttemptOutput>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrationSummary {
    pub session_id: String,
    pub final_state: SessionState,
    pub initial_routing: RoutingDecision,
    pub final_engine: EngineId,
    pub final_model_slug: String,
    pub attempts_executed: u32,
    pub failover_triggered: bool,
    pub token_plan: StepTokenPlan,
    pub final_arbiter: ArbiterReport,
}

/// Phase 4 Closed-Loop Orchestrator:
/// 1. Classifies task + computes BenchLM 8-axis `SmartRouter` ranking + prunes Top-$k$ Devsly MCP schemas.
/// 2. Packs repository context strictly inside $B_{\text{step}}$.
/// 3. Drives `IDLE -> PLANNING -> EXECUTING -> VERIFYING` (never bypassing `VERIFYING`).
/// 4. Enforces `MirkArbiter >= 95.0` and `CircuitBreaker` ($R_{\max} = 2$ + SHA-256 duplicate error check):
///    auto-retrying once with delta error feedback, failing over to a backup engine with a compact
///    `StateCapsule`, or halting safely into `WAITING_APPROVAL`.
pub struct StepOrchestrator {
    pub store: MirkStore,
    pub router: SmartRouter,
    pub skills: SkillEngine,
    pub r_max: u32,
}

#[derive(Debug, Clone)]
pub struct OrchestratorJobRequest {
    pub session_id: String,
    pub task_id: String,
    pub prompt: String,
    pub origin: ClientOrigin,
    pub mode: RoutingMode,
    pub step_token_budget: usize,
    pub context_files: Vec<ContextFileInput>,
}

impl StepOrchestrator {
    pub fn new(store: MirkStore) -> Self {
        Self {
            store,
            router: SmartRouter::new(),
            skills: SkillEngine::with_devsly_catalog(),
            r_max: 2,
        }
    }

    pub fn execute_verified_task(
        &mut self,
        job: OrchestratorJobRequest,
        executor: &dyn StepExecutor,
    ) -> Result<OrchestrationSummary> {
        let session_id = job.session_id.as_str();
        let task_id = job.task_id.as_str();
        let prompt = job.prompt.as_str();
        let origin = job.origin;
        let mode = job.mode;
        let step_token_budget = job.step_token_budget;
        let context_files = job.context_files;

        let profile = classify_task(prompt, step_token_budget);
        let initial_routing = self
            .router
            .route(session_id, &profile, mode, 5.0, &HashSet::new())
            .ok_or_else(|| anyhow::anyhow!("No feasible engine for task"))?;

        let skill_selection = self.skills.recommend(prompt, profile.category);
        let dynamic_tools = build_dynamic_schemas_for_selection(&skill_selection);

        let token_plan = pack_context_within_budget(
            "Mirk Canonical System Prefix v1",
            skill_selection.selected_schema_tokens,
            profile.estimated_output_tokens.min(step_token_budget / 3),
            step_token_budget,
            context_files,
        );

        // 1. IDLE -> PLANNING
        let _ = self.store.submit_command(
            session_id,
            task_id,
            prompt,
            origin,
            profile.requires_human_approval,
        )?;

        // 2. PLANNING -> WAITING_SKILL_CONFIRM or EXECUTING
        let rec_ids: Vec<String> = skill_selection
            .recommended
            .iter()
            .map(|s| s.id.clone())
            .collect();
        let (machine, _) = self.store.apply_event(
            session_id,
            SessionEvent::PlanReady {
                selected_engine: initial_routing.selected_engine,
                recommended_skills: rec_ids.clone(),
                skills_need_confirm: skill_selection.requires_skill_confirm_state,
            },
        )?;

        if machine.state == SessionState::WaitingSkillConfirm {
            // If confirmation is needed before running destructive MCP tools, stop at gate cleanly
            let pending_arbiter = MirkArbiter::evaluate(&ArbiterInput {
                state_invariants_intact: true,
                step_budget_satisfied: token_plan.budget_satisfied,
                loaded_skill_schemas: dynamic_tools.len(),
                token_compression_ratio: token_plan.compression_ratio_pct / 100.0,
                verification_exit_code: 0,
                linter_warnings: 0,
                router_feasible_and_optimal: true,
                safety_and_path_hygiene_ok: true,
            });
            return Ok(OrchestrationSummary {
                session_id: session_id.to_string(),
                final_state: SessionState::WaitingSkillConfirm,
                final_engine: initial_routing.selected_engine,
                final_model_slug: initial_routing.selected_model_slug.clone(),
                initial_routing,
                attempts_executed: 0,
                failover_triggered: false,
                token_plan,
                final_arbiter: pending_arbiter,
            });
        }

        let ordered_fallbacks: Vec<EngineId> = initial_routing
            .rankings
            .iter()
            .filter(|r| r.feasible && r.engine != initial_routing.selected_engine)
            .map(|r| r.engine)
            .collect();

        let mut breaker = CircuitBreaker::new(self.r_max);
        let mut current_engine = initial_routing.selected_engine;
        let mut current_model_slug = initial_routing.selected_model_slug.clone();
        let mut effective_prompt = prompt.to_string();
        let mut attempts_executed = 0u32;
        let mut failover_triggered = false;

        loop {
            attempts_executed += 1;
            let out = executor.run_attempt(
                attempts_executed,
                current_engine,
                &current_model_slug,
                &effective_prompt,
                &dynamic_tools,
            )?;

            // Mandatory transition: EXECUTING -> VERIFYING
            let _ = self.store.apply_event(
                session_id,
                SessionEvent::ExecutionFinished {
                    exit_code: out.exec_exit_code,
                    output_digest: out.output_digest.clone(),
                    touched_files: out.touched_files.clone(),
                },
            )?;

            let combined_exit = if out.exec_exit_code != 0 {
                out.exec_exit_code
            } else {
                out.verify_exit_code
            };

            let arbiter = MirkArbiter::evaluate(&ArbiterInput {
                state_invariants_intact: true,
                step_budget_satisfied: token_plan.budget_satisfied,
                loaded_skill_schemas: dynamic_tools.len(),
                token_compression_ratio: token_plan.compression_ratio_pct / 100.0,
                verification_exit_code: combined_exit,
                linter_warnings: out.linter_warnings,
                router_feasible_and_optimal: true,
                safety_and_path_hygiene_ok: true,
            });
            self.store.record_arbiter_audit(session_id, &arbiter)?;

            if arbiter.passed {
                breaker.record_success();
                self.router.record_outcome(
                    current_engine,
                    Some(&current_model_slug),
                    profile.category,
                    true,
                    arbiter.total_score,
                );
                for sid in &rec_ids {
                    let _ = self
                        .store
                        .record_skill_telemetry(sid, profile.category, true);
                }

                let (done_machine, _) = self.store.apply_event(
                    session_id,
                    SessionEvent::VerificationPassed {
                        arbiter_score: arbiter.total_score,
                        needs_human_approval: profile.requires_human_approval,
                        summary: format!(
                            "Verified on attempt {attempts_executed} via {current_model_slug} ({:.1}/100)",
                            arbiter.total_score
                        ),
                    },
                )?;

                return Ok(OrchestrationSummary {
                    session_id: session_id.to_string(),
                    final_state: done_machine.state,
                    initial_routing,
                    final_engine: current_engine,
                    final_model_slug: current_model_slug,
                    attempts_executed,
                    failover_triggered,
                    token_plan,
                    final_arbiter: arbiter,
                });
            }

            // Verification failed or Arbiter < 95.0: consult deterministic CircuitBreaker!
            self.router.record_outcome(
                current_engine,
                Some(&current_model_slug),
                profile.category,
                false,
                arbiter.total_score,
            );

            let err_code = out
                .error_code
                .unwrap_or_else(|| format!("EXIT_{combined_exit}"));
            let err_msg = out
                .error_message
                .unwrap_or_else(|| arbiter.findings.join("; "));

            match breaker.record_failure(current_engine, &err_code, &err_msg, &ordered_fallbacks) {
                BreakerDecision::RetryCurrentEngine { attempt } => {
                    let _ = self.store.apply_event(
                        session_id,
                        SessionEvent::VerificationFailed {
                            error_code: err_code.clone(),
                            error_message: err_msg.clone(),
                            circuit_tripped: false,
                            escalate_to_approval: false,
                        },
                    )?;
                    // Surgical delta remediation prompt (zero full-history bloat)
                    effective_prompt = format!(
                        "[MIRK_RETRY attempt={attempt}] Fix verification failure `{err_code}`: {err_msg}\nOriginal goal: {prompt}"
                    );
                }
                BreakerDecision::FailoverToEngine {
                    fallback_engine,
                    reason,
                    ..
                } => {
                    failover_triggered = true;
                    let _ = self.store.apply_event(
                        session_id,
                        SessionEvent::VerificationFailed {
                            error_code: err_code.clone(),
                            error_message: format!("Failover -> {fallback_engine:?} ({reason})"),
                            circuit_tripped: false,
                            escalate_to_approval: false,
                        },
                    )?;

                    current_engine = fallback_engine;
                    current_model_slug = initial_routing
                        .rankings
                        .iter()
                        .find(|r| r.engine == fallback_engine)
                        .map(|r| r.top_model_slug.clone())
                        .unwrap_or_else(|| "fallback-model".to_string());

                    // Compact cross-engine StateCapsule (< 350 tokens instead of raw transcript!)
                    let capsule = StateCapsule {
                        session_id: session_id.to_string(),
                        goal: prompt.to_string(),
                        locked_decisions: vec!["Preserve public signatures".to_string()],
                        touched_files: out.touched_files,
                        last_verification_note: Some(format!("{err_code}: {err_msg}")),
                    };
                    effective_prompt = capsule.render_compact();
                }
                BreakerDecision::HaltAndAwaitApproval { reason, .. } => {
                    let (halted_machine, _) = self.store.apply_event(
                        session_id,
                        SessionEvent::VerificationFailed {
                            error_code: err_code,
                            error_message: reason,
                            circuit_tripped: true,
                            escalate_to_approval: true,
                        },
                    )?;
                    return Ok(OrchestrationSummary {
                        session_id: session_id.to_string(),
                        final_state: halted_machine.state,
                        initial_routing,
                        final_engine: current_engine,
                        final_model_slug: current_model_slug,
                        attempts_executed,
                        failover_triggered,
                        token_plan,
                        final_arbiter: arbiter,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SelfHealingMockExecutor;
    impl StepExecutor for SelfHealingMockExecutor {
        fn run_attempt(
            &self,
            attempt_no: u32,
            _engine: EngineId,
            _model_slug: &str,
            _effective_prompt: &str,
            _loaded_tools: &[DynamicMcpToolSchema],
        ) -> Result<ExecutionAttemptOutput> {
            if attempt_no == 1 {
                Ok(ExecutionAttemptOutput {
                    exec_exit_code: 0,
                    verify_exit_code: 101,
                    linter_warnings: 0,
                    error_code: Some("E0308".to_string()),
                    error_message: Some("mismatched types at src/handler.rs:19".to_string()),
                    output_digest: "sha256:fail1".to_string(),
                    touched_files: vec!["src/handler.rs".to_string()],
                })
            } else {
                Ok(ExecutionAttemptOutput {
                    exec_exit_code: 0,
                    verify_exit_code: 0,
                    linter_warnings: 0,
                    error_code: None,
                    error_message: None,
                    output_digest: "sha256:healed".to_string(),
                    touched_files: vec!["src/handler.rs".to_string()],
                })
            }
        }
    }

    struct PersistentDuplicateErrorExecutor;
    impl StepExecutor for PersistentDuplicateErrorExecutor {
        fn run_attempt(
            &self,
            _attempt_no: u32,
            _engine: EngineId,
            _model_slug: &str,
            _effective_prompt: &str,
            _loaded_tools: &[DynamicMcpToolSchema],
        ) -> Result<ExecutionAttemptOutput> {
            Ok(ExecutionAttemptOutput {
                exec_exit_code: 0,
                verify_exit_code: 1,
                linter_warnings: 0,
                error_code: Some("TEST_FAIL_AUTH".to_string()),
                error_message: Some("assertion `token.is_valid()` failed".to_string()),
                output_digest: "sha256:dup".to_string(),
                touched_files: vec!["src/auth.rs".to_string()],
            })
        }
    }

    #[test]
    fn phase4_catches_failing_test_and_self_heals_within_2_attempts() {
        let store = MirkStore::open_in_memory().unwrap();
        let mut orch = StepOrchestrator::new(store);

        let summary = orch
            .execute_verified_task(
                OrchestratorJobRequest {
                    session_id: "sess-heal".to_string(),
                    task_id: "t-heal".to_string(),
                    prompt: "Edit src/handler.rs to fix type mismatch".to_string(),
                    origin: ClientOrigin::Cli,
                    mode: RoutingMode::CriticalCode,
                    step_token_budget: 1800,
                    context_files: vec![],
                },
                &SelfHealingMockExecutor,
            )
            .unwrap();

        assert_eq!(summary.attempts_executed, 2);
        assert_eq!(summary.final_state, SessionState::Completed);
        assert!(summary.final_arbiter.total_score >= 95.0);
    }

    #[test]
    fn phase4_circuit_breaker_fails_over_and_halts_on_repeated_error() {
        let store = MirkStore::open_in_memory().unwrap();
        let mut orch = StepOrchestrator::new(store);

        let summary = orch
            .execute_verified_task(
                OrchestratorJobRequest {
                    session_id: "sess-trip".to_string(),
                    task_id: "t-trip".to_string(),
                    prompt: "Edit src/auth.rs token validation".to_string(),
                    origin: ClientOrigin::DesktopStudio,
                    mode: RoutingMode::CriticalCode,
                    step_token_budget: 1800,
                    context_files: vec![],
                },
                &PersistentDuplicateErrorExecutor,
            )
            .unwrap();

        assert_eq!(summary.attempts_executed, 3);
        assert!(summary.failover_triggered);
        assert_eq!(summary.final_engine, EngineId::Codex);
        assert_eq!(summary.final_state, SessionState::WaitingApproval);
    }
}
