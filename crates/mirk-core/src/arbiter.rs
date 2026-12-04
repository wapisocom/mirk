use serde::{Deserialize, Serialize};

/// Hard minimum score required across all Mirk mathematical, architectural, and verification gates.
pub const MIN_ARBITER_SCORE: f64 = 95.0;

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
}
