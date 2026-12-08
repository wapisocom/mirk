//! Honest arbiter ("Hakem") inputs.
//!
//! The 100-point rubric has dimensions that Mirk cannot measure for an arbitrary
//! job (linter output, router optimality, token budget of the remote run, ...).
//! Instead of feeding the arbiter constant `true` values, every input is an
//! `Option`: `None` means "not measured". Unmeasured dimensions are reported as
//! such and are excluded from the score, which is then normalised over the
//! measured dimensions only.

use mirk_core::{
    arbiter::{ArbiterInput, MirkArbiter, MIN_ARBITER_SCORE},
    classify_task, pack_context_within_budget,
    state_machine::SessionMachine,
    ArbiterReport, ClientOrigin, ContextFileInput, EngineId, RoutingMode, SessionEvent,
    SessionState, SkillEngine, SmartRouter,
};
use std::collections::HashSet;

#[derive(Debug, Clone, Default)]
pub struct MeasuredInputs {
    pub state_invariants_intact: Option<bool>,
    pub step_budget_satisfied: Option<bool>,
    pub loaded_skill_schemas: Option<usize>,
    pub verification_exit_code: Option<i32>,
    pub linter_warnings: Option<usize>,
    pub router_feasible_and_optimal: Option<bool>,
    pub safety_and_path_hygiene_ok: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct MeasuredReport {
    /// Score normalised over measured dimensions (0 when nothing was measured).
    pub report: ArbiterReport,
    pub measured: Vec<String>,
    pub unmeasured: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dim {
    State,
    Token,
    Verification,
    Router,
    Hygiene,
    Unknown,
}

fn classify_dimension(name: &str) -> Dim {
    let n = name.to_ascii_lowercase();
    if n.contains("state") {
        Dim::State
    } else if n.contains("token") {
        Dim::Token
    } else if n.contains("verification") {
        Dim::Verification
    } else if n.contains("router") {
        Dim::Router
    } else if n.contains("safety") || n.contains("hygiene") || n.contains("cross-platform") {
        Dim::Hygiene
    } else {
        Dim::Unknown
    }
}

/// Runs the core rubric with the measured values and neutralises the rest.
pub fn evaluate_measured(inputs: &MeasuredInputs) -> MeasuredReport {
    // Unmeasured fields get the value that cannot cost points; the dimension is then
    // removed from the score below, so the placeholder never counts as evidence.
    let report = MirkArbiter::evaluate(&ArbiterInput {
        state_invariants_intact: inputs.state_invariants_intact.unwrap_or(true),
        step_budget_satisfied: inputs.step_budget_satisfied.unwrap_or(true),
        loaded_skill_schemas: inputs.loaded_skill_schemas.unwrap_or(0),
        token_compression_ratio: 0.0,
        verification_exit_code: inputs.verification_exit_code.unwrap_or(0),
        linter_warnings: inputs.linter_warnings.unwrap_or(0),
        router_feasible_and_optimal: inputs.router_feasible_and_optimal.unwrap_or(true),
        safety_and_path_hygiene_ok: inputs.safety_and_path_hygiene_ok.unwrap_or(true),
    });

    let is_measured = |d: Dim| match d {
        Dim::State => inputs.state_invariants_intact.is_some(),
        Dim::Token => inputs.step_budget_satisfied.is_some(),
        Dim::Verification => inputs.verification_exit_code.is_some(),
        Dim::Router => inputs.router_feasible_and_optimal.is_some(),
        Dim::Hygiene => inputs.safety_and_path_hygiene_ok.is_some(),
        Dim::Unknown => true,
    };

    let mut earned = 0.0;
    let mut max = 0.0;
    let mut measured = Vec::new();
    let mut unmeasured = Vec::new();
    let mut dimensions = Vec::new();
    for mut d in report.dimensions.clone() {
        if is_measured(classify_dimension(&d.name)) {
            earned += d.earned;
            max += d.max_points;
            measured.push(d.name.clone());
        } else {
            unmeasured.push(d.name.clone());
            d.name = format!("{} [NOT MEASURED]", d.name);
            d.earned = 0.0;
        }
        dimensions.push(d);
    }

    let total = if max > 0.0 {
        (earned / max * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let passed = max > 0.0 && total >= MIN_ARBITER_SCORE;

    // Findings of unmeasured dimensions cannot be real (inputs were placeholders).
    let mut findings: Vec<String> = report
        .findings
        .iter()
        .filter(|f| !f.contains("below mandatory"))
        .cloned()
        .collect();
    if !unmeasured.is_empty() {
        findings.push(format!(
            "Not measured (excluded from the score): {}",
            unmeasured.join(", ")
        ));
    }
    if max <= 0.0 {
        findings.push("Nothing could be measured; the verdict is REJECTED by default".into());
    } else if !passed && report.passed {
        findings.push(format!(
            "Normalised score {total:.2} is below mandatory {MIN_ARBITER_SCORE:.1}"
        ));
    }

    MeasuredReport {
        report: ArbiterReport {
            total_score: total,
            min_required: MIN_ARBITER_SCORE,
            passed,
            dimensions,
            findings,
        },
        measured,
        unmeasured,
    }
}

/// Real self-test of the invariants Mirk itself enforces. These are *measurements*,
/// not claims: each one actually exercises the component.
pub fn self_check_inputs() -> MeasuredInputs {
    // 1. state machine: the hard invariants hold under hostile input
    let mut m = SessionMachine::new("self-check");
    let mut state_ok = m
        .submit_command("t1", "self check", ClientOrigin::System, false)
        .is_ok()
        && m.state == SessionState::Planning;
    state_ok &= m
        .apply_event(SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: Vec::new(),
            skills_need_confirm: false,
        })
        .is_ok();
    // EXECUTING -> COMPLETED must be impossible
    state_ok &= m.apply_event(SessionEvent::AttemptDirectComplete).is_err();
    state_ok &= m
        .apply_event(SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "self-check".into(),
            touched_files: Vec::new(),
        })
        .is_ok();
    // a sub-threshold or NaN score must never complete the task
    state_ok &= m
        .apply_event(SessionEvent::VerificationPassed {
            arbiter_score: f64::NAN,
            needs_human_approval: false,
            summary: "nan".into(),
        })
        .is_err();
    let _ = m.apply_event(SessionEvent::VerificationPassed {
        arbiter_score: 10.0,
        needs_human_approval: false,
        summary: "low".into(),
    });
    state_ok &= m.state != SessionState::Completed;

    // 2. router & multi-agent decomposer produce feasible specialist selections while reserving Fable as Judge
    let router = SmartRouter::new();
    let multi_plan = mirk_core::decompose_and_plan(
        &router,
        "self-check",
        "1. Implement Dijkstra shortest path algorithm\n2. Draw an interactive SVG canvas visualization\n3. Scan for SQL injection vulnerabilities",
        4_000,
        RoutingMode::Balanced,
        5.0,
        &HashSet::new(),
        None,
        None,
    );
    let router_ok = router
        .route(
            "self-check",
            &classify_task("refactor a small module", 4_000),
            RoutingMode::Balanced,
            5.0,
            &HashSet::new(),
        )
        .is_some()
        && multi_plan.as_ref().is_some_and(|mp| {
            mp.is_multi_agent
                && mp.distinct_model_count >= 2
                && mp
                    .steps
                    .iter()
                    .all(|s| s.routing.selected_model_slug != "claude-fable-5-2")
        });

    // 3. token budget packing & inter-agent relay baton respect strict budgets; skill schema cap holds
    let relay_budget_ok = multi_plan.as_ref().is_some_and(|mp| {
        if mp.steps.len() < 2 {
            return false;
        }
        let r1 = mirk_core::extract_completed_step_relay(
            1,
            mp.steps.len(),
            &mp.steps[0].subtask.title,
            mp.steps[0].subtask.profile.category,
            &mp.steps[0].routing.selected_model_slug,
            &mp.steps[0].routing.selected_model_name,
            "High",
            "```rust\npub fn shortest_path(n: usize) -> Vec<usize> { vec![0; n] }\n```",
            Some("src/graph.rs"),
            None,
            None,
        );
        let baton = mirk_core::compile_relay_baton(
            "Implement shortest path and SVG chart",
            &mp.steps[1],
            mp.steps.len(),
            &[r1],
            &[],
        );
        baton.budget_satisfied && baton.contracts_preserved
    });
    let plan = pack_context_within_budget(
        "Mirk Canonical System Prefix v1",
        210,
        400,
        1_600,
        vec![ContextFileInput {
            path: "probe.rs".into(),
            full_content: "fn main() {\n    println!(\"hello\");\n}\n".repeat(200),
            git_diff: None,
            relevance: 1.0,
        }],
    );
    let skills = SkillEngine::with_devsly_catalog().recommend(
        "audit http security headers",
        classify_task("x", 100).category,
    );
    let schemas = skills.recommended.len();

    // 4. path hygiene: traversal must be refused
    let hygiene_ok = !crate::paths::check_path_lexically("/home/u/../../etc").is_ok()
        && !mirk_bridge::is_path_hygienic("../../etc/passwd");

    MeasuredInputs {
        state_invariants_intact: Some(state_ok),
        step_budget_satisfied: Some(plan.budget_satisfied && relay_budget_ok),
        loaded_skill_schemas: Some(schemas),
        verification_exit_code: None,
        linter_warnings: None,
        router_feasible_and_optimal: Some(router_ok),
        safety_and_path_hygiene_ok: Some(hygiene_ok),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_measured_is_rejected() {
        let r = evaluate_measured(&MeasuredInputs::default());
        assert!(!r.report.passed);
        assert_eq!(r.report.total_score, 0.0);
        assert_eq!(r.unmeasured.len(), 5);
    }

    #[test]
    fn unmeasured_dimensions_do_not_inflate_the_score() {
        // only a failed verification measured -> 0, not 75
        let r = evaluate_measured(&MeasuredInputs {
            verification_exit_code: Some(2),
            ..Default::default()
        });
        assert!(!r.report.passed);
        assert_eq!(r.report.total_score, 0.0);
        assert!(r
            .report
            .dimensions
            .iter()
            .any(|d| d.name.contains("[NOT MEASURED]")));
    }

    #[test]
    fn measured_success_is_normalised_and_labelled() {
        let r = evaluate_measured(&MeasuredInputs {
            state_invariants_intact: Some(true),
            verification_exit_code: Some(0),
            safety_and_path_hygiene_ok: Some(true),
            ..Default::default()
        });
        assert!(r.report.passed);
        assert!((r.report.total_score - 100.0).abs() < 1e-9);
        assert_eq!(r.measured.len(), 3);
        assert!(r.report.findings.iter().any(|f| f.contains("Not measured")));
    }

    #[test]
    fn one_measured_failure_fails_the_verdict() {
        let r = evaluate_measured(&MeasuredInputs {
            state_invariants_intact: Some(true),
            verification_exit_code: Some(0),
            safety_and_path_hygiene_ok: Some(false),
            ..Default::default()
        });
        assert!(!r.report.passed);
        assert!(r.report.total_score < MIN_ARBITER_SCORE);
    }

    #[test]
    fn self_check_measures_real_invariants() {
        let inputs = self_check_inputs();
        assert_eq!(inputs.state_invariants_intact, Some(true));
        assert_eq!(inputs.safety_and_path_hygiene_ok, Some(true));
        assert!(inputs.verification_exit_code.is_none());
        assert!(inputs.linter_warnings.is_none());
        let r = evaluate_measured(&inputs);
        assert!(r.unmeasured.iter().any(|d| d.contains("Verification")));
    }
}
