use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use crate::benchlm::{
    BenchLmModelProfile, RankedModelCandidate, compute_benchlm_capability_score,
    embedded_benchlm_catalog,
};

/// Candidate AI execution engine families $M$.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineId {
    ClaudeCode,
    Gemini,
    Codex,
    LocalLlm,
}

impl EngineId {
    pub const ALL: [Self; 4] = [
        Self::ClaudeCode,
        Self::Gemini,
        Self::Codex,
        Self::LocalLlm,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code (Local Bridge / Anthropic SDK)",
            Self::Gemini => "Gemini Pro/Flash (GenAI SDK)",
            Self::Codex => "OpenAI Codex / Compatible SDK",
            Self::LocalLlm => "Local LLM (Ollama / vLLM Zero-Cost)",
        }
    }
}

/// Task category $c_T$ inferred at zero LLM token cost before routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskCategory {
    Architecture,
    ComplexCode,
    FastEdit,
    Debugging,
    LogAnalysis,
    SecurityAudit,
    Boilerplate,
    DevOpsNetwork,
    FrontendUi,
}

impl TaskCategory {
    pub const ALL: [Self; 9] = [
        Self::Architecture,
        Self::ComplexCode,
        Self::FastEdit,
        Self::Debugging,
        Self::LogAnalysis,
        Self::SecurityAudit,
        Self::Boilerplate,
        Self::DevOpsNetwork,
        Self::FrontendUi,
    ];
}

/// User-selectable Simplex weight presets $(w_1, w_2, w_3, w_4)$ with $\sum w_i = 1$.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RoutingMode {
    CriticalCode,
    Balanced,
    EconomyUltraToken,
    HyperSpeed,
    Custom { w1: f64, w2: f64, w3: f64, w4: f64 },
}

impl RoutingMode {
    pub fn normalized_weights(self) -> (f64, f64, f64, f64) {
        let (w1, w2, w3, w4) = match self {
            Self::CriticalCode => (0.72, 0.20, 0.04, 0.04),
            Self::Balanced => (0.44, 0.24, 0.18, 0.14),
            Self::EconomyUltraToken => (0.25, 0.20, 0.42, 0.13),
            Self::HyperSpeed => (0.25, 0.20, 0.15, 0.40),
            Self::Custom { w1, w2, w3, w4 } => {
                let a = w1.max(0.0);
                let b = w2.max(0.0);
                let c = w3.max(0.0);
                let d = w4.max(0.0);
                let sum = a + b + c + d;
                if sum <= f64::EPSILON {
                    (0.40, 0.25, 0.20, 0.15)
                } else {
                    (a / sum, b / sum, c / sum, d / sum)
                }
            }
        };
        (w1, w2, w3, w4)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubTaskStep {
    pub index: usize,
    pub description: String,
    pub category: TaskCategory,
    pub requires_local_access: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskProfile {
    pub raw_prompt: String,
    pub category: TaskCategory,
    pub complexity: f64,
    pub requires_local_access: bool,
    pub requires_human_approval: bool,
    pub estimated_fresh_input_tokens: usize,
    pub estimated_cached_input_tokens: usize,
    pub estimated_output_tokens: usize,
    pub decomposed_steps: Vec<SubTaskStep>,
}

/// Zero-LLM-token deterministic lexical & structural task analyzer.
pub fn classify_task(prompt: &str, estimated_repo_context_tokens: usize) -> TaskProfile {
    let lower = prompt.to_lowercase();

    let requires_local_access = [
        "edit", "modify", "refactor", "write file", "create file", "terminal", "cargo ", "npm ",
        "pytest", "git ", "build", "compile", "run test", "düzenle", "dosya", "klasör", "çalıştır",
        "kur", "patch", "fix bug in", "local",
    ]
    .iter()
    .any(|kw| lower.contains(kw));

    let requires_human_approval = [
        "git push",
        "rm -rf",
        "drop table",
        "deploy",
        "publish",
        "production",
        "force",
        "canlıya al",
        "sil",
    ]
    .iter()
    .any(|kw| lower.contains(kw));

    let category = if ["mimari", "architecture", "state machine", "design system", "schema", "rfc"]
        .iter()
        .any(|k| lower.contains(k))
    {
        TaskCategory::Architecture
    } else if ["security", "vulnerability", "ssrf", "xss", "sql injection", "auth", "güvenlik"]
        .iter()
        .any(|k| lower.contains(k))
    {
        TaskCategory::SecurityAudit
    } else if ["ui", "css", "landing", "component", "layout", "tasarım", "arayüz", "responsive"]
        .iter()
        .any(|k| lower.contains(k))
    {
        TaskCategory::FrontendUi
    } else if ["dns", "whois", "webhook", "port", "docker", "nginx", "ssl", "header", "ip "]
        .iter()
        .any(|k| lower.contains(k))
    {
        TaskCategory::DevOpsNetwork
    } else if ["log", "stacktrace", "trace", "stdout", "stderr", "crash dump", "log analiz"]
        .iter()
        .any(|k| lower.contains(k))
    {
        TaskCategory::LogAnalysis
    } else if ["bug", "panic", "error", "failing test", "hata", "fix", "debug"]
        .iter()
        .any(|k| lower.contains(k))
    {
        TaskCategory::Debugging
    } else if ["boilerplate", "getter", "setter", "comment", "docstring", "rename", "format"]
        .iter()
        .any(|k| lower.contains(k))
    {
        TaskCategory::Boilerplate
    } else if prompt.split_whitespace().count() <= 14 && !requires_local_access {
        TaskCategory::FastEdit
    } else {
        TaskCategory::ComplexCode
    };

    let word_count = prompt.split_whitespace().count();
    let complexity = ((word_count as f64 / 80.0)
        + if matches!(
            category,
            TaskCategory::Architecture | TaskCategory::ComplexCode | TaskCategory::SecurityAudit
        ) {
            0.45
        } else {
            0.15
        })
    .clamp(0.10, 1.0);

    let clauses: Vec<&str> = prompt
        .split([';', '\n'])
        .flat_map(|s| s.split(" ve sonra "))
        .flat_map(|s| s.split(" and then "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let decomposed_steps = clauses
        .iter()
        .enumerate()
        .map(|(idx, clause)| {
            let sub_lower = clause.to_lowercase();
            let sub_local = requires_local_access
                || ["edit", "test", "git", "cargo", "npm", "dosya"]
                    .iter()
                    .any(|k| sub_lower.contains(k));
            let sub_cat = if ["search", "read", "list", "ara", "incele", "log"]
                .iter()
                .any(|k| sub_lower.contains(k))
            {
                TaskCategory::LogAnalysis
            } else {
                category
            };
            SubTaskStep {
                index: idx + 1,
                description: (*clause).to_string(),
                category: sub_cat,
                requires_local_access: sub_local,
            }
        })
        .collect();

    let estimated_cached_input_tokens = (estimated_repo_context_tokens as f64 * 0.75) as usize;
    let estimated_fresh_input_tokens =
        (estimated_repo_context_tokens.saturating_sub(estimated_cached_input_tokens))
            + (prompt.len() / 4).max(32);
    let estimated_output_tokens = (250.0 + complexity * 1400.0) as usize;

    TaskProfile {
        raw_prompt: prompt.to_string(),
        category,
        complexity,
        requires_local_access,
        requires_human_approval,
        estimated_fresh_input_tokens,
        estimated_cached_input_tokens,
        estimated_output_tokens,
        decomposed_steps,
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BetaPosterior {
    pub alpha: f64,
    pub beta: f64,
}

impl BetaPosterior {
    pub fn mean(self) -> f64 {
        let denom = self.alpha + self.beta;
        if denom <= f64::EPSILON {
            0.5
        } else {
            (self.alpha / denom).clamp(0.0, 1.0)
        }
    }

    pub fn update(&mut self, passed: bool, normalized_arbiter: f64) {
        const DECAY: f64 = 0.98;
        let s = normalized_arbiter.clamp(0.0, 1.0);
        if passed {
            self.alpha = self.alpha * DECAY + s;
            self.beta = self.beta * DECAY + (1.0 - s);
        } else {
            self.alpha *= DECAY;
            self.beta = self.beta * DECAY + 1.0;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateScore {
    pub engine: EngineId,
    pub top_model_slug: String,
    pub top_model_name: String,
    pub feasible: bool,
    pub utility: f64,
    pub q_quality: f64,
    pub f_ctx: f64,
    pub c_cost_norm: f64,
    pub l_latency_norm: f64,
    pub estimated_cost_usd: f64,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub selected_engine: EngineId,
    pub selected_model_slug: String,
    pub selected_model_name: String,
    /// Cheapest feasible model retaining >= 90% of the #1 model's BenchLM 8-axis capability score.
    pub value_champion_slug: Option<String>,
    pub mode: RoutingMode,
    pub task_category: TaskCategory,
    pub requires_local_access: bool,
    pub rankings: Vec<CandidateScore>,
    pub model_rankings: Vec<RankedModelCandidate>,
}

/// Bayesian + BenchLM 8-Axis Tensor Smart Router computing $U(m, T)$ across all tracked models.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartRouter {
    pub benchlm_catalog: Vec<BenchLmModelProfile>,
    /// Live empirical outcome adjustments keyed by `(model_slug, TaskCategory)`.
    pub model_outcomes: HashMap<(String, TaskCategory), (f64, f64)>,
    pub engine_posteriors: HashMap<(EngineId, TaskCategory), BetaPosterior>,
    pub warm_session_engines: HashMap<String, HashSet<EngineId>>,
}

impl Default for SmartRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartRouter {
    pub fn new() -> Self {
        let catalog = embedded_benchlm_catalog();
        let mut engine_posteriors = HashMap::new();
        for engine in EngineId::ALL {
            for cat in TaskCategory::ALL {
                engine_posteriors.insert(
                    (engine, cat),
                    BetaPosterior {
                        alpha: 9.0,
                        beta: 1.0,
                    },
                );
            }
        }
        Self {
            benchlm_catalog: catalog,
            model_outcomes: HashMap::new(),
            engine_posteriors,
            warm_session_engines: HashMap::new(),
        }
    }

    /// Hot-reloads the BenchLM catalog from a fresh `benchlm.ai` sync without losing empirical telemetry.
    pub fn replace_benchlm_catalog(&mut self, models: Vec<BenchLmModelProfile>) {
        if !models.is_empty() {
            self.benchlm_catalog = models;
        }
    }

    pub fn mark_session_warm(&mut self, session_id: &str, engine: EngineId) {
        self.warm_session_engines
            .entry(session_id.to_string())
            .or_default()
            .insert(engine);
    }

    /// Evaluates $U(m, T) = w_1 Q(m, c_T) + w_2 F_{\text{ctx}}(m, T) - w_3 \hat{C}(m, T) - w_4 \hat{L}(m, T)$
    /// across all BenchLM models (applying context-window & local-bridge feasibility gates and 90%-retention Pareto tagging).
    pub fn route(
        &self,
        session_id: &str,
        task: &TaskProfile,
        mode: RoutingMode,
        remaining_session_budget_usd: f64,
        excluded: &HashSet<EngineId>,
    ) -> Option<RoutingDecision> {
        let (w1, w2, w3, w4) = mode.normalized_weights();
        let budget = remaining_session_budget_usd.max(0.01);
        let warm_set = self.warm_session_engines.get(session_id);
        let total_step_tokens = task.estimated_cached_input_tokens
            + task.estimated_fresh_input_tokens
            + task.estimated_output_tokens;

        let mut model_rankings: Vec<RankedModelCandidate> = Vec::with_capacity(self.benchlm_catalog.len());

        // First compute raw BenchLM LCB scores and max feasible step cost for dual-scale normalization
        let mut max_feasible_bench_score = 0.0_f64;
        let mut max_feasible_step_cost = 0.0_f64;
        for model in &self.benchlm_catalog {
            if excluded.contains(&model.engine_family) || !model.status_current {
                continue;
            }
            let fits_ctx = (total_step_tokens as f64) <= (model.context_window_tokens as f64 * 0.85);
            let local_ok = !task.requires_local_access || model.supports_local_bridge;
            if fits_ctx && local_ok {
                let s = compute_benchlm_capability_score(model, task, mode);
                if s > max_feasible_bench_score {
                    max_feasible_bench_score = s;
                }
                let step_cost = (task.estimated_cached_input_tokens as f64 / 1_000_000.0)
                    * model.cached_input_price_per_m
                    + (task.estimated_fresh_input_tokens as f64 / 1_000_000.0)
                        * model.input_price_per_m
                    + (task.estimated_output_tokens as f64 / 1_000_000.0)
                        * model.output_price_per_m;
                if step_cost > max_feasible_step_cost {
                    max_feasible_step_cost = step_cost;
                }
            }
        }

        for model in &self.benchlm_catalog {
            if excluded.contains(&model.engine_family) || !model.status_current {
                continue;
            }

            let fits_ctx = (total_step_tokens as f64) <= (model.context_window_tokens as f64 * 0.85);
            let local_ok = !task.requires_local_access || model.supports_local_bridge;
            let feasible = fits_ctx && local_ok;

            let bench_lcb = compute_benchlm_capability_score(model, task, mode);
            let n0 = model.prior_strength();
            let (emp_succ, emp_fail) = self
                .model_outcomes
                .get(&(model.slug.clone(), task.category))
                .copied()
                .unwrap_or((0.0, 0.0));

            // Empirical Bayes Beta posterior blending BenchLM LCB prior with live session verification telemetry
            let blended_q = ((n0 * bench_lcb) + emp_succ) / (n0 + emp_succ + emp_fail);

            let is_warm = warm_set
                .map(|s| s.contains(&model.engine_family))
                .unwrap_or(false);
            let f_ctx = if task.requires_local_access {
                if model.supports_local_bridge {
                    1.0
                } else {
                    0.0
                }
            } else if is_warm {
                1.0
            } else if model.supports_local_bridge {
                0.50
            } else {
                0.35
            };

            let cost_usd = (task.estimated_cached_input_tokens as f64 / 1_000_000.0)
                * model.cached_input_price_per_m
                + (task.estimated_fresh_input_tokens as f64 / 1_000_000.0) * model.input_price_per_m
                + (task.estimated_output_tokens as f64 / 1_000_000.0) * model.output_price_per_m;

            let c_rate_ratio = if max_feasible_step_cost > 1e-9 {
                cost_usd / max_feasible_step_cost
            } else {
                0.0
            };
            let c_budget_ratio = cost_usd / budget;
            let c_cost_norm = c_rate_ratio.max(c_budget_ratio).clamp(0.0, 1.0);
            let est_latency_ms = model.estimated_step_latency_ms(task.estimated_output_tokens);
            let l_latency_norm = est_latency_ms / (est_latency_ms + 8_000.0);

            let retains_90pct =
                feasible && max_feasible_bench_score > 0.0 && bench_lcb >= 0.90 * max_feasible_bench_score;

            // In Balanced / EconomyUltraToken modes for moderate tasks, reward Pareto 90%-retention models
            let pareto_bonus = if retains_90pct
                && matches!(mode, RoutingMode::Balanced | RoutingMode::EconomyUltraToken)
                && task.complexity < 0.72
                && model.output_price_per_m <= 12.0
            {
                0.035
            } else {
                0.0
            };

            let utility = if feasible {
                w1 * blended_q + w2 * f_ctx - w3 * c_cost_norm - w4 * l_latency_norm + pareto_bonus
            } else {
                f64::NEG_INFINITY
            };

            model_rankings.push(RankedModelCandidate {
                slug: model.slug.clone(),
                name: model.name.clone(),
                creator: model.creator.clone(),
                engine_family: model.engine_family,
                feasible,
                utility,
                benchlm_lcb_score: bench_lcb,
                blended_quality_q: blended_q,
                estimated_cost_usd: cost_usd,
                estimated_latency_ms: est_latency_ms,
                context_window_tokens: model.context_window_tokens,
                value_champion_90pct: retains_90pct,
                evidence: model.evidence,
            });
        }

        // Identify the single cheapest model among those retaining >= 90% of frontier capability
        let value_champion_slug = model_rankings
            .iter()
            .filter(|m| m.value_champion_90pct)
            .min_by(|a, b| {
                a.estimated_cost_usd
                    .partial_cmp(&b.estimated_cost_usd)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|m| m.slug.clone());

        if let Some(ref champ) = value_champion_slug {
            for m in &mut model_rankings {
                m.value_champion_90pct = &m.slug == champ;
            }
        }

        model_rankings.sort_by(|a, b| {
            b.utility
                .partial_cmp(&a.utility)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Collapse per-engine-family best representative for engine-level inspection & failover
        let mut rankings = Vec::with_capacity(EngineId::ALL.len());
        for engine_id in EngineId::ALL {
            if excluded.contains(&engine_id) {
                continue;
            }
            if let Some(best_in_family) = model_rankings
                .iter()
                .find(|m| m.engine_family == engine_id && m.feasible)
                .or_else(|| model_rankings.iter().find(|m| m.engine_family == engine_id))
            {
                let f_ctx = if task.requires_local_access {
                    if best_in_family.feasible { 1.0 } else { 0.0 }
                } else {
                    0.5
                };
                let c_cost_norm = (best_in_family.estimated_cost_usd / budget).clamp(0.0, 1.0);
                let l_latency_norm = best_in_family.estimated_latency_ms
                    / (best_in_family.estimated_latency_ms + 8_000.0);
                let rationale = if !best_in_family.feasible {
                    "Excluded: local bridge or context window requirement unmet".to_string()
                } else {
                    format!(
                        "{} | U={:.4} [BenchLCB={:.1}, Q={:.3}, ${:.5}, {:.0}ms{}]",
                        best_in_family.name,
                        best_in_family.utility,
                        best_in_family.benchlm_lcb_score * 100.0,
                        best_in_family.blended_quality_q,
                        best_in_family.estimated_cost_usd,
                        best_in_family.estimated_latency_ms,
                        if best_in_family.value_champion_90pct {
                            ", 90%-VALUE-PICK"
                        } else {
                            ""
                        }
                    )
                };

                rankings.push(CandidateScore {
                    engine: engine_id,
                    top_model_slug: best_in_family.slug.clone(),
                    top_model_name: best_in_family.name.clone(),
                    feasible: best_in_family.feasible,
                    utility: best_in_family.utility,
                    q_quality: best_in_family.blended_quality_q,
                    f_ctx,
                    c_cost_norm,
                    l_latency_norm,
                    estimated_cost_usd: best_in_family.estimated_cost_usd,
                    rationale,
                });
            }
        }

        rankings.sort_by(|a, b| {
            b.utility
                .partial_cmp(&a.utility)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let top_model = model_rankings.iter().find(|m| m.feasible)?;
        Some(RoutingDecision {
            selected_engine: top_model.engine_family,
            selected_model_slug: top_model.slug.clone(),
            selected_model_name: top_model.name.clone(),
            value_champion_slug,
            mode,
            task_category: task.category,
            requires_local_access: task.requires_local_access,
            rankings,
            model_rankings,
        })
    }

    pub fn record_outcome(
        &mut self,
        engine: EngineId,
        model_slug: Option<&str>,
        category: TaskCategory,
        passed: bool,
        arbiter_score_100: f64,
    ) {
        if let Some(post) = self.engine_posteriors.get_mut(&(engine, category)) {
            post.update(passed, arbiter_score_100 / 100.0);
        }
        if let Some(slug) = model_slug {
            let entry = self
                .model_outcomes
                .entry((slug.to_string(), category))
                .or_insert((0.0, 0.0));
            if passed {
                entry.0 += (arbiter_score_100 / 100.0).clamp(0.0, 1.0);
            } else {
                entry.1 += 1.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_pure_api_models_when_local_bridge_required() {
        let router = SmartRouter::new();
        let task = classify_task("Edit src/main.rs and run cargo test in terminal", 4_000);
        assert!(task.requires_local_access);

        let decision = router
            .route(
                "sess-1",
                &task,
                RoutingMode::CriticalCode,
                2.00,
                &HashSet::new(),
            )
            .unwrap();

        assert_eq!(decision.selected_engine, EngineId::ClaudeCode);
        assert_eq!(decision.selected_model_slug, "claude-fable-5-2");

        let gemini_entry = decision
            .rankings
            .iter()
            .find(|r| r.engine == EngineId::Gemini)
            .unwrap();
        assert!(!gemini_entry.feasible);
        assert!(gemini_entry.utility.is_infinite() && gemini_entry.utility.is_sign_negative());
    }

    #[test]
    fn identifies_90pct_value_champion_and_economy_pick() {
        let router = SmartRouter::new();
        let task = classify_task("Write boilerplate getter docstring comment", 500);
        assert!(!task.requires_local_access);

        let decision = router
            .route(
                "sess-eco",
                &task,
                RoutingMode::EconomyUltraToken,
                0.01,
                &HashSet::new(),
            )
            .unwrap();

        assert!(decision.value_champion_slug.is_some());
        // Under tight $0.01 budget + EconomyUltraToken mode, zero-cost/ultra-low-cost model wins!
        assert!(matches!(
            decision.selected_engine,
            EngineId::LocalLlm | EngineId::Codex
        ));
    }
}
