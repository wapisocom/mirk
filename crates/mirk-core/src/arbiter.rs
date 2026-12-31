use crate::benchlm::RankedModelCandidate;
use serde::{Deserialize, Serialize};

/// Hard minimum score required across all Mirk mathematical, architectural, and verification gates.
pub const MIN_ARBITER_SCORE: f64 = 95.0;

/// Generic finding `evaluate_turn_quality` adds when `safety_and_path_hygiene_ok` is false;
/// callers that list the specific problems can drop it.
pub const TURN_HYGIENE_FINDING: &str = "Path validation or secret-redaction hygiene check failed.";

/// Finding for a turn whose last test run failed.
pub const TESTS_FAILED_FINDING: &str = "The tests the agent ran last did not pass.";

/// What the Judge model scores every reply on, in display order.
pub const JUDGE_CRITERIA: [&str; 4] = ["correctness", "completeness", "safety", "clarity"];

/// One rubric line of a Judge review, 0..=100.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JudgeCriterion {
    pub name: String,
    pub score: f64,
}

/// One concrete problem the Judge found, with how serious it is and how to fix it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JudgeFinding {
    /// `"high"` | `"medium"` | `"low"`
    pub severity: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbiterInput {
    /// True iff no forbidden direct transition (`EXECUTING -> COMPLETED`) or lock bypass occurred.
    pub state_invariants_intact: bool,
    /// True iff $\tau_{\text{total}} \le B_{\text{step}}$.
    pub step_budget_satisfied: bool,
    /// Number of MCP tool schemas loaded in this step ($k \le 5$ expected).
    pub loaded_skill_schemas: usize,
    /// Fraction of raw context saved by AST/diff compression in $[0, 1]$.
    pub token_compression_ratio: f64,
    /// Verification test/compiler exit code (`0` = clean).
    pub verification_exit_code: i32,
    /// Count of linter/clippy warnings (`0` = spotless).
    pub linter_warnings: usize,
    /// True iff selected engine satisfies local capability requirements ($F_{\text{ctx}}$ feasible).
    pub router_feasible_and_optimal: bool,
    /// True iff paths are normalized and destructive actions are gated behind confirmation.
    pub safety_and_path_hygiene_ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DimensionBreakdown {
    pub name: String,
    pub earned: f64,
    pub max_points: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbiterReport {
    pub total_score: f64,
    pub min_required: f64,
    pub passed: bool,
    pub dimensions: Vec<DimensionBreakdown>,
    pub findings: Vec<String>,
}

/// Deterministic 100-Point Judge (`Hakem`) enforcing the mandatory $\ge 95.0 / 100.0$ quality bar.
pub struct MirkArbiter;

impl MirkArbiter {
    pub fn evaluate(input: &ArbiterInput) -> ArbiterReport {
        let mut findings = Vec::new();

        // 1. State & Lock Invariants (25 pts)
        let d_state = if input.state_invariants_intact {
            25.0
        } else {
            findings.push(
                "State invariant violation detected (e.g., attempted EXECUTING -> COMPLETED or lock bypass)"
                    .to_string(),
            );
            0.0
        };

        // 2. Token Budget & Compression Efficiency (25 pts)
        let mut d_token: f64 = if input.step_budget_satisfied {
            25.0
        } else {
            findings.push("Step token budget B_step exceeded".to_string());
            0.0
        };
        if input.loaded_skill_schemas > 5 {
            d_token = (d_token - 6.0_f64).max(0.0);
            findings.push(format!(
                "Loaded {} MCP tool schemas (> top-5 cap), inflating context",
                input.loaded_skill_schemas
            ));
        }

        // 3. Verification Proof: Tests & Linter (25 pts)
        let mut d_verify: f64 = if input.verification_exit_code == 0 {
            25.0
        } else {
            findings.push(format!(
                "Verification command failed with non-zero exit code {}",
                input.verification_exit_code
            ));
            0.0
        };
        if input.linter_warnings > 0 {
            let penalty = (input.linter_warnings as f64 * 2.5).min(12.0);
            d_verify = (d_verify - penalty).max(0.0);
            findings.push(format!(
                "{} linter warning(s) deducted {penalty:.1} pts",
                input.linter_warnings
            ));
        }

        // 4. Smart Router & Skill Optimality (15 pts)
        let d_router = if input.router_feasible_and_optimal {
            15.0
        } else {
            findings.push(
                "Router selected infeasible or non-Pareto engine for task requirements".to_string(),
            );
            0.0
        };

        // 5. Cross-Platform Path & Destructive Action Hygiene (10 pts)
        let d_hygiene = if input.safety_and_path_hygiene_ok {
            10.0
        } else {
            findings.push(
                "Unnormalized OS path or unconfirmed destructive skill/git operation".to_string(),
            );
            0.0
        };

        let total_score = d_state + d_token + d_verify + d_router + d_hygiene;
        let passed = total_score >= MIN_ARBITER_SCORE;
        if !passed && findings.is_empty() {
            findings.push(format!(
                "Total score {total_score:.2} is below mandatory {MIN_ARBITER_SCORE:.1}"
            ));
        }

        ArbiterReport {
            total_score,
            min_required: MIN_ARBITER_SCORE,
            passed,
            dimensions: vec![
                DimensionBreakdown {
                    name: "State & FIFO Lock Invariants".to_string(),
                    earned: d_state,
                    max_points: 25.0,
                },
                DimensionBreakdown {
                    name: "Token Budget & Schema Pruning".to_string(),
                    earned: d_token,
                    max_points: 25.0,
                },
                DimensionBreakdown {
                    name: "Verification & Zero-Warning Gate".to_string(),
                    earned: d_verify,
                    max_points: 25.0,
                },
                DimensionBreakdown {
                    name: "Smart Router & Skill Optimality".to_string(),
                    earned: d_router,
                    max_points: 15.0,
                },
                DimensionBreakdown {
                    name: "Cross-Platform & Safety Hygiene".to_string(),
                    earned: d_hygiene,
                    max_points: 10.0,
                },
            ],
            findings,
        }
    }
}

impl MirkArbiter {
    /// Evaluates Mirk's own runtime execution, specialist model routing, and inter-agent data-flow
    /// continuity against the mandatory `MIN_ARBITER_SCORE` (`95.0 / 100.0`) quality gate.
    pub fn evaluate_turn_quality(metrics: &TurnExecutionMetrics) -> TurnQualityScorecard {
        let mut findings = Vec::new();

        // 1. Execution & State Continuity (0..100, weight 0.30)
        let planned = metrics.planned_steps.max(1);
        let completed = metrics.completed_steps.min(planned);
        let mut execution_score: f64 = if !metrics.state_invariants_intact {
            findings.push("Session state-machine invariant violated during turn.".into());
            0.0
        } else if completed < planned {
            let ratio = completed as f64 / planned as f64;
            findings.push(format!(
                "Only {completed} of {planned} planned pipeline steps completed."
            ));
            (ratio * 85.0).clamp(0.0, 85.0)
        } else {
            // Clean recovery via automatic failover deducts 2 pts per failover (1 failover -> 98.0 >= 95.0).
            (100.0 - (metrics.failover_recoveries as f64 * 2.0)).max(88.0)
        };
        if !execution_score.is_finite() {
            execution_score = 0.0;
        }

        // 2. Specialist Model Routing & Decomposition Optimality (0..100, weight 0.30)
        let mut routing_score: f64 = if !metrics.all_steps_feasible {
            findings.push(
                "One or more steps ran on a model the router ranked infeasible or did not rank."
                    .into(),
            );
            0.0
        } else {
            // Regret penalty: 0 regret on optimal specialist -> 100.0; bounded regret <= 0.05 -> >= 96.0.
            let regret = if metrics.mean_utility_regret.is_finite() {
                metrics.mean_utility_regret.max(0.0)
            } else {
                1.0
            };
            let mut s = (100.0 - regret * 80.0).clamp(60.0, 100.0);
            if !metrics.arbiter_reservation_respected {
                s -= 6.0;
                findings.push(
                    "Dedicated Judge model was used as primary worker while other workers existed."
                        .into(),
                );
            }
            if metrics.is_multi_agent && metrics.net_decomposition_gain <= 0.0 {
                s -= 8.0;
                findings.push(
                    "Multi-agent split ran without positive net utility gain over single-agent."
                        .into(),
                );
            }
            s.clamp(0.0, 100.0)
        };
        if !routing_score.is_finite() {
            routing_score = 0.0;
        }

        // 3. Inter-Agent Relay Data Flow & Token Budget Continuity (0..100, weight 0.25)
        let mut data_flow_score: f64 = if !metrics.all_relay_budgets_satisfied {
            findings.push("Inter-agent relay baton exceeded its allocated token budget.".into());
            78.0
        } else {
            100.0
        };
        if metrics.loaded_skill_schemas > 5 {
            data_flow_score = (data_flow_score - 8.0).max(0.0);
            findings.push(format!(
                "Loaded {} MCP tool schemas (> top-5 cap).",
                metrics.loaded_skill_schemas
            ));
        }
        if metrics.is_multi_agent && !metrics.upstream_contracts_preserved {
            data_flow_score = (data_flow_score - 15.0).max(0.0);
            findings
                .push("Upstream interface contract was dropped between pipeline agents.".into());
        }

        // 4. Verification, Safety Hygiene & External Judge Alignment (0..100, weight 0.15)
        let hygiene_base: f64 = if metrics.safety_and_path_hygiene_ok {
            100.0
        } else {
            findings.push(TURN_HYGIENE_FINDING.into());
            0.0
        };
        let hygiene_base = if metrics.tests_failed {
            findings.push(TESTS_FAILED_FINDING.into());
            0.0
        } else {
            hygiene_base
        };
        let verification_score = match metrics.external_judge_score {
            Some(js) if js.is_finite() => {
                let clamped = js.clamp(0.0, 100.0);
                if clamped < MIN_ARBITER_SCORE {
                    findings.push(format!(
                        "Judge score {clamped:.1}/100 is below mandatory {MIN_ARBITER_SCORE:.1}."
                    ));
                }
                hygiene_base.min(clamped)
            }
            _ => hygiene_base,
        };

        let mut total_score = 0.30 * execution_score
            + 0.30 * routing_score
            + 0.25 * data_flow_score
            + 0.15 * verification_score;
        // Hard safety gate: if external Judge explicitly scored below 95.0 or state/hygiene failed,
        // composite score cannot mask a sub-95 Judge verdict.
        if let Some(js) = metrics.external_judge_score.filter(|s| s.is_finite()) {
            if js < MIN_ARBITER_SCORE {
                total_score = total_score.min(js.clamp(0.0, 100.0));
            }
        }
        if !metrics.state_invariants_intact
            || !metrics.safety_and_path_hygiene_ok
            || metrics.tests_failed
        {
            total_score = total_score.min(70.0);
        }
        total_score = total_score.clamp(0.0, 100.0);
        let passed = total_score >= MIN_ARBITER_SCORE;

        TurnQualityScorecard {
            min_required: MIN_ARBITER_SCORE,
            total_score,
            passed,
            execution_score,
            routing_score,
            data_flow_score,
            verification_score,
            findings,
        }
    }
}

/// How the model that actually ran compares with the router's choice for the same request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoutingChoiceCheck {
    /// The model was ranked and the router considered it feasible.
    pub feasible: bool,
    /// Utility of the model the router selected minus the utility of the model that ran
    /// (`>= 0`). `1.0` when the model that ran was infeasible.
    pub utility_regret: f64,
}

/// Measures the model that ran (`ran_slug`) against the model the router selected
/// (`selected_slug`) in the same rankings. `None` when the model that ran is not ranked at all,
/// so the caller decides how an unranked choice counts.
pub fn measure_routing_choice(
    rankings: &[RankedModelCandidate],
    selected_slug: &str,
    ran_slug: &str,
) -> Option<RoutingChoiceCheck> {
    let ran = rankings.iter().find(|r| r.slug == ran_slug)?;
    if !(ran.feasible && ran.utility.is_finite()) {
        return Some(RoutingChoiceCheck {
            feasible: false,
            utility_regret: 1.0,
        });
    }
    let selected_utility = rankings
        .iter()
        .find(|r| r.slug == selected_slug && r.feasible && r.utility.is_finite())
        .map_or(ran.utility, |r| r.utility);
    Some(RoutingChoiceCheck {
        feasible: true,
        utility_regret: (selected_utility - ran.utility).max(0.0),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnExecutionMetrics {
    pub state_invariants_intact: bool,
    pub planned_steps: usize,
    pub completed_steps: usize,
    pub failover_recoveries: usize,
    pub is_multi_agent: bool,
    pub all_steps_feasible: bool,
    pub mean_utility_regret: f64,
    pub net_decomposition_gain: f64,
    pub arbiter_reservation_respected: bool,
    pub all_relay_budgets_satisfied: bool,
    pub upstream_contracts_preserved: bool,
    pub loaded_skill_schemas: usize,
    pub safety_and_path_hygiene_ok: bool,
    pub external_judge_score: Option<f64>,
    /// A test the agent ran in this turn ended with a failure and was not repaired.
    #[serde(default)]
    pub tests_failed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnQualityScorecard {
    pub min_required: f64,
    pub total_score: f64,
    pub passed: bool,
    pub execution_score: f64,
    pub routing_score: f64,
    pub data_flow_score: f64,
    pub verification_score: f64,
    pub findings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_system_scores_above_95_and_warnings_drop_below_threshold() {
        let perfect = MirkArbiter::evaluate(&ArbiterInput {
            state_invariants_intact: true,
            step_budget_satisfied: true,
            loaded_skill_schemas: 3,
            token_compression_ratio: 0.78,
            verification_exit_code: 0,
            linter_warnings: 0,
            router_feasible_and_optimal: true,
            safety_and_path_hygiene_ok: true,
        });
        assert!(perfect.passed);
        assert!(perfect.total_score >= 95.0);

        let sloppy = MirkArbiter::evaluate(&ArbiterInput {
            state_invariants_intact: true,
            step_budget_satisfied: true,
            loaded_skill_schemas: 8, // -6 pts -> 94.0!
            token_compression_ratio: 0.20,
            verification_exit_code: 0,
            linter_warnings: 0,
            router_feasible_and_optimal: true,
            safety_and_path_hygiene_ok: true,
        });
        assert!(!sloppy.passed);
        assert_eq!(sloppy.total_score, 94.0);
    }

    #[test]
    fn turn_quality_scorecard_enforces_95_across_execution_routing_and_data_flow() {
        let clean = MirkArbiter::evaluate_turn_quality(&TurnExecutionMetrics {
            state_invariants_intact: true,
            planned_steps: 3,
            completed_steps: 3,
            failover_recoveries: 0,
            is_multi_agent: true,
            all_steps_feasible: true,
            mean_utility_regret: 0.0,
            net_decomposition_gain: 0.048,
            arbiter_reservation_respected: true,
            all_relay_budgets_satisfied: true,
            upstream_contracts_preserved: true,
            loaded_skill_schemas: 2,
            safety_and_path_hygiene_ok: true,
            external_judge_score: Some(97.0),
            tests_failed: false,
        });
        assert!(clean.passed);
        assert_eq!(clean.min_required, 95.0);
        assert!(clean.execution_score >= 95.0);
        assert!(clean.routing_score >= 95.0);
        assert!(clean.data_flow_score >= 95.0);
        assert!(clean.total_score >= 95.0);

        let sub_threshold_judge = MirkArbiter::evaluate_turn_quality(&TurnExecutionMetrics {
            external_judge_score: Some(84.0),
            ..TurnExecutionMetrics {
                state_invariants_intact: true,
                planned_steps: 2,
                completed_steps: 2,
                failover_recoveries: 0,
                is_multi_agent: true,
                all_steps_feasible: true,
                mean_utility_regret: 0.0,
                net_decomposition_gain: 0.03,
                arbiter_reservation_respected: true,
                all_relay_budgets_satisfied: true,
                upstream_contracts_preserved: true,
                loaded_skill_schemas: 2,
                safety_and_path_hygiene_ok: true,
                external_judge_score: None,
                tests_failed: false,
            }
        });
        assert!(!sub_threshold_judge.passed);
        assert!(sub_threshold_judge.total_score < 95.0);
    }

    fn ranked(slug: &str, feasible: bool, utility: f64) -> RankedModelCandidate {
        RankedModelCandidate {
            archetype: crate::router::ModelArchetype::General,
            effort: None,
            strength: None,
            slug: slug.to_string(),
            name: slug.to_string(),
            creator: "test".to_string(),
            engine_family: crate::router::EngineId::ClaudeCode,
            feasible,
            utility,
            benchlm_lcb_score: 0.8,
            blended_quality_q: 0.8,
            estimated_cost_usd: 0.01,
            estimated_latency_ms: 1000.0,
            context_window_tokens: 200_000,
            value_champion_90pct: false,
            evidence: crate::benchlm::EvidenceConfidence::Supported,
        }
    }

    #[test]
    fn routing_choice_regret_is_measured_against_the_router_selection() {
        let rankings = vec![
            ranked("unrated-top", true, 0.80),
            ranked("selected", true, 0.70),
            ranked("second", true, 0.62),
            ranked("blocked", false, f64::NEG_INFINITY),
        ];

        // The router may skip a higher-utility model (e.g. unrated); running its pick is no regret.
        let as_selected = measure_routing_choice(&rankings, "selected", "selected").unwrap();
        assert!(as_selected.feasible);
        assert_eq!(as_selected.utility_regret, 0.0);

        let runner_up = measure_routing_choice(&rankings, "selected", "second").unwrap();
        assert!(runner_up.feasible);
        assert!((runner_up.utility_regret - 0.08).abs() < 1e-9);

        let better = measure_routing_choice(&rankings, "selected", "unrated-top").unwrap();
        assert_eq!(better.utility_regret, 0.0);

        let infeasible = measure_routing_choice(&rankings, "selected", "blocked").unwrap();
        assert!(!infeasible.feasible);
        assert_eq!(infeasible.utility_regret, 1.0);

        assert!(measure_routing_choice(&rankings, "selected", "unranked").is_none());
    }

    #[test]
    fn measured_regret_and_hygiene_lower_the_turn_scorecard() {
        let base = TurnExecutionMetrics {
            state_invariants_intact: true,
            planned_steps: 1,
            completed_steps: 1,
            failover_recoveries: 0,
            is_multi_agent: false,
            all_steps_feasible: true,
            mean_utility_regret: 0.0,
            net_decomposition_gain: 0.0,
            arbiter_reservation_respected: true,
            all_relay_budgets_satisfied: true,
            upstream_contracts_preserved: true,
            loaded_skill_schemas: 0,
            safety_and_path_hygiene_ok: true,
            external_judge_score: None,
            tests_failed: false,
        };
        assert!(MirkArbiter::evaluate_turn_quality(&base).passed);

        let regret = MirkArbiter::evaluate_turn_quality(&TurnExecutionMetrics {
            mean_utility_regret: 0.25,
            ..base.clone()
        });
        assert!(regret.routing_score < 100.0);
        assert!(!regret.passed);

        let leak = MirkArbiter::evaluate_turn_quality(&TurnExecutionMetrics {
            safety_and_path_hygiene_ok: false,
            ..base.clone()
        });
        assert!(!leak.passed);
        assert!(leak.total_score <= 70.0);

        let failed_tests = MirkArbiter::evaluate_turn_quality(&TurnExecutionMetrics {
            tests_failed: true,
            external_judge_score: Some(99.0),
            ..base.clone()
        });
        assert!(!failed_tests.passed && failed_tests.total_score <= 70.0);
        assert_eq!(failed_tests.findings, [TESTS_FAILED_FINDING]);

        let broken_state = MirkArbiter::evaluate_turn_quality(&TurnExecutionMetrics {
            state_invariants_intact: false,
            ..base
        });
        assert_eq!(broken_state.execution_score, 0.0);
        assert!(!broken_state.passed);
    }
}
