use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use crate::benchlm::{
    compute_benchlm_capability_score, embedded_benchlm_catalog, BenchLmModelProfile,
    RankedModelCandidate,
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
    pub const ALL: [Self; 4] = [Self::ClaudeCode, Self::Gemini, Self::Codex, Self::LocalLlm];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code (Local Bridge / Anthropic SDK)",
            Self::Gemini => "Gemini Pro/Flash (GenAI SDK)",
            Self::Codex => "OpenAI Codex / Compatible SDK",
            Self::LocalLlm => "Local LLM (Ollama / vLLM Zero-Cost)",
        }
    }
}

/// Reasoning & token effort tier automatically selected alongside the model $(m^*, e^*)$.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    Low,
    Medium,
    High,
    Max,
}

impl EffortLevel {
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::Max];

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Max => "Max",
        }
    }

    /// Output/thinking token multiplier $\rho(e)$.
    pub fn token_multiplier(self) -> f64 {
        match self {
            Self::Low => 0.35,
            Self::Medium => 0.70,
            Self::High => 1.15,
            Self::Max => 1.75,
        }
    }

    /// Thinking token budget allocated for extended reasoning models.
    pub fn thinking_budget_tokens(self) -> usize {
        match self {
            Self::Low => 0,
            Self::Medium => 2_048,
            Self::High => 8_192,
            Self::Max => 16_384,
        }
    }

    /// Capability intensity index in $[0, 1]$ matched against task complexity $\kappa_T$.
    pub fn intensity(self) -> f64 {
        match self {
            Self::Low => 0.22,
            Self::Medium => 0.48,
            Self::High => 0.76,
            Self::Max => 0.98,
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
                    (0.44, 0.24, 0.18, 0.14)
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
        "edit",
        "modify",
        "refactor",
        "write file",
        "create file",
        "terminal",
        "cargo ",
        "npm ",
        "pytest",
        "git ",
        "build",
        "compile",
        "run test",
        "düzenle",
        "dosya",
        "klasör",
        "çalıştır",
        "patch",
        "fix bug in",
        "src/",
        "crates/",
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
    ]
    .iter()
    .any(|kw| lower.contains(kw));

    let category = if [
        "mimari",
        "architecture",
        "state machine",
        "design system",
        "schema",
        "rfc",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        TaskCategory::Architecture
    } else if [
        "security",
        "vulnerability",
        "ssrf",
        "xss",
        "sql injection",
        "auth",
        "güvenlik",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        TaskCategory::SecurityAudit
    } else if [
        "ui",
        "css",
        "landing",
        "component",
        "layout",
        "tasarım",
        "arayüz",
        "responsive",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        TaskCategory::FrontendUi
    } else if [
        "dns", "whois", "webhook", "port", "docker", "nginx", "ssl", "header", "ip ",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        TaskCategory::DevOpsNetwork
    } else if [
        "log",
        "stacktrace",
        "trace",
        "stdout",
        "stderr",
        "crash dump",
        "log analiz",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        TaskCategory::LogAnalysis
    } else if [
        "bug",
        "panic",
        "error",
        "failing test",
        "hata",
        "fix",
        "debug",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        TaskCategory::Debugging
    } else if [
        "boilerplate",
        "getter",
        "setter",
        "comment",
        "docstring",
        "rename",
        "format",
        "merhaba",
        "selam",
        "nedir",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        TaskCategory::Boilerplate
    } else if prompt.split_whitespace().count() <= 10 && !requires_local_access {
        TaskCategory::FastEdit
    } else {
        TaskCategory::ComplexCode
    };

    let word_count = prompt.split_whitespace().count();
    let base_cat_weight = match category {
        TaskCategory::Architecture | TaskCategory::SecurityAudit => 0.58,
        TaskCategory::ComplexCode | TaskCategory::Debugging => 0.46,
        TaskCategory::FrontendUi | TaskCategory::DevOpsNetwork => 0.36,
        TaskCategory::LogAnalysis => 0.30,
        TaskCategory::FastEdit | TaskCategory::Boilerplate => 0.12,
    };
    let complexity = ((word_count as f64 / 75.0) + base_cat_weight).clamp(0.10, 1.0);

    let clauses: Vec<&str> = prompt
        .split([';', '\n'])
        .flat_map(|s| s.split(" ve sonra "))
        .flat_map(|s| s.split(" ve "))
        .flat_map(|s| s.split(" and then "))
        .map(str::trim)
        .filter(|s| s.len() >= 4)
        .collect();

    let decomposed_steps = if clauses.is_empty() {
        vec![SubTaskStep {
            index: 1,
            description: prompt.trim().to_string(),
            category,
            requires_local_access,
        }]
    } else {
        clauses
            .iter()
            .take(5)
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
            .collect()
    };

    let estimated_cached_input_tokens = (estimated_repo_context_tokens as f64 * 0.75) as usize;
    let estimated_fresh_input_tokens = (estimated_repo_context_tokens
        .saturating_sub(estimated_cached_input_tokens))
        + (prompt.len() / 4).max(32);
    let estimated_output_tokens = (220.0 + complexity * 1300.0) as usize;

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
    pub recommended_effort: EffortLevel,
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
    pub selected_effort: EffortLevel,
    pub thinking_budget_tokens: usize,
    pub selection_reason: String,
    pub value_champion_slug: Option<String>,
    pub connected_candidate_count: usize,
    pub mode: RoutingMode,
    pub task_category: TaskCategory,
    pub requires_local_access: bool,
    pub rankings: Vec<CandidateScore>,
    pub model_rankings: Vec<RankedModelCandidate>,
}

/// Bayesian + BenchLM 8-Axis Tensor Smart Router computing joint $(m^*, e^*) = \arg\max U(m, e, T)$
/// strictly across the models connected by the user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartRouter {
    pub benchlm_catalog: Vec<BenchLmModelProfile>,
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

    /// Computes optimal `EffortLevel` for `(model, task, mode)`:
    /// - Simple/fast tasks automatically use `Low` or `Medium` to avoid burning thinking tokens.
    /// - High-complexity tasks use `High` or `Max`—and if the connected model has a lower raw
    ///   capability score (< 84), Effort automatically steps up to compensate and maintain quality!
    pub fn optimal_effort_for_model(
        model: &BenchLmModelProfile,
        task: &TaskProfile,
        mode: RoutingMode,
        effort_override: Option<EffortLevel>,
    ) -> EffortLevel {
        if let Some(fixed) = effort_override {
            return fixed;
        }

        // Compensatory boost when routing onto a smaller/cheaper connected model
        let model_gap_boost = if model.overall_score < 76.0 && task.complexity >= 0.35 {
            0.18
        } else if model.overall_score < 86.0 && task.complexity >= 0.45 {
            0.10
        } else {
            0.0
        };

        let mode_bias = match mode {
            RoutingMode::CriticalCode => 0.14,
            RoutingMode::Balanced => 0.0,
            RoutingMode::EconomyUltraToken => -0.16,
            RoutingMode::HyperSpeed => -0.22,
            RoutingMode::Custom { w1, w3, w4, .. } => (w1 - w3 - w4) * 0.15,
        };

        let demand = (task.complexity + model_gap_boost + mode_bias).clamp(0.05, 1.0);
        if demand < 0.28 {
            EffortLevel::Low
        } else if demand < 0.54 {
            EffortLevel::Medium
        } else if demand < 0.78 {
            EffortLevel::High
        } else {
            EffortLevel::Max
        }
    }

    pub fn route(
        &self,
        session_id: &str,
        task: &TaskProfile,
        mode: RoutingMode,
        remaining_session_budget_usd: f64,
        excluded: &HashSet<EngineId>,
    ) -> Option<RoutingDecision> {
        self.route_with_connections(
            session_id,
            task,
            mode,
            remaining_session_budget_usd,
            excluded,
            None,
            None,
        )
    }

    /// Evaluates joint $(m^*, e^*)$ strictly over `connected_slugs` (if `Some`, only user-connected
    /// models are eligible!).
    #[allow(clippy::too_many_arguments)]
    pub fn route_with_connections(
        &self,
        session_id: &str,
        task: &TaskProfile,
        mode: RoutingMode,
        remaining_session_budget_usd: f64,
        excluded: &HashSet<EngineId>,
        connected_slugs: Option<&HashSet<String>>,
        effort_override: Option<EffortLevel>,
    ) -> Option<RoutingDecision> {
        let (w1, w2, w3, w4) = mode.normalized_weights();
        let budget = remaining_session_budget_usd.max(0.01);
        let warm_set = self.warm_session_engines.get(session_id);

        let mut active_models: Vec<&BenchLmModelProfile> = self
            .benchlm_catalog
            .iter()
            .filter(|m| {
                m.status_current
                    && !excluded.contains(&m.engine_family)
                    && connected_slugs
                        .map(|set| set.contains(&m.slug))
                        .unwrap_or(true)
            })
            .collect();

        if active_models.is_empty() {
            active_models = self
                .benchlm_catalog
                .iter()
                .filter(|m| m.status_current && !excluded.contains(&m.engine_family))
                .collect();
        }

        if active_models.is_empty() {
            return None;
        }

        // Check whether ANY connected model supports local bridge if local access is needed;
        // if user only connected API models, degrade gracefully instead of returning empty!
        let any_connected_has_bridge = active_models.iter().any(|m| m.supports_local_bridge);

        let mut max_feasible_bench_score = 0.0_f64;
        let mut max_feasible_step_cost = 0.0_f64;

        for model in &active_models {
            let effort = Self::optimal_effort_for_model(model, task, mode, effort_override);
            let eff_out_tokens =
                ((task.estimated_output_tokens as f64) * effort.token_multiplier()) as usize;
            let total_tokens = task.estimated_cached_input_tokens
                + task.estimated_fresh_input_tokens
                + eff_out_tokens;

            let fits_ctx = (total_tokens as f64) <= (model.context_window_tokens as f64 * 0.85);
            let local_ok = !task.requires_local_access
                || !any_connected_has_bridge
                || model.supports_local_bridge;

            if fits_ctx && local_ok {
                let s = compute_benchlm_capability_score(model, task, mode);
                if s > max_feasible_bench_score {
                    max_feasible_bench_score = s;
                }
                let step_cost = (task.estimated_cached_input_tokens as f64 / 1_000_000.0)
                    * model.cached_input_price_per_m
                    + (task.estimated_fresh_input_tokens as f64 / 1_000_000.0)
                        * model.input_price_per_m
                    + (eff_out_tokens as f64 / 1_000_000.0) * model.output_price_per_m;
                if step_cost > max_feasible_step_cost {
                    max_feasible_step_cost = step_cost;
                }
            }
        }

        let mut model_rankings: Vec<RankedModelCandidate> = Vec::with_capacity(active_models.len());
        let mut model_efforts: HashMap<String, EffortLevel> = HashMap::new();

        for model in &active_models {
            let effort = Self::optimal_effort_for_model(model, task, mode, effort_override);
            model_efforts.insert(model.slug.clone(), effort);

            let eff_out_tokens =
                ((task.estimated_output_tokens as f64) * effort.token_multiplier()) as usize;
            let total_tokens = task.estimated_cached_input_tokens
                + task.estimated_fresh_input_tokens
                + eff_out_tokens;

            let fits_ctx = (total_tokens as f64) <= (model.context_window_tokens as f64 * 0.85);
            let local_ok = !task.requires_local_access
                || !any_connected_has_bridge
                || model.supports_local_bridge;
            let feasible = fits_ctx && local_ok;

            let bench_lcb = compute_benchlm_capability_score(model, task, mode);

            // Effort-adjusted effective quality: matching effort to task complexity lifts reasoning quality
            let effort_alignment_lift = match effort {
                EffortLevel::Low => 0.0,
                EffortLevel::Medium => 0.015 * task.complexity,
                EffortLevel::High => 0.035 * task.complexity,
                EffortLevel::Max => 0.055 * task.complexity,
            };
            let eff_bench = (bench_lcb + effort_alignment_lift).clamp(0.0, 0.995);

            let n0 = model.prior_strength();
            let (emp_succ, emp_fail) = self
                .model_outcomes
                .get(&(model.slug.clone(), task.category))
                .copied()
                .unwrap_or((0.0, 0.0));
            let blended_q = ((n0 * eff_bench) + emp_succ) / (n0 + emp_succ + emp_fail);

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
                + (task.estimated_fresh_input_tokens as f64 / 1_000_000.0)
                    * model.input_price_per_m
                + (eff_out_tokens as f64 / 1_000_000.0) * model.output_price_per_m;

            let c_rate_ratio = if max_feasible_step_cost > 1e-9 {
                cost_usd / max_feasible_step_cost
            } else {
                0.0
            };
            let c_budget_ratio = cost_usd / budget;
            let c_cost_norm = c_rate_ratio.max(c_budget_ratio).clamp(0.0, 1.0);

            let est_latency_ms = model.estimated_step_latency_ms(eff_out_tokens);
            let l_latency_norm = est_latency_ms / (est_latency_ms + 8_000.0);

            let retains_90pct = feasible
                && max_feasible_bench_score > 0.0
                && bench_lcb >= 0.90 * max_feasible_bench_score;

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
                let eff = model_efforts
                    .get(&best_in_family.slug)
                    .copied()
                    .unwrap_or(EffortLevel::Medium);
                let f_ctx = if task.requires_local_access {
                    if best_in_family.feasible {
                        1.0
                    } else {
                        0.0
                    }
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
                        "{} (Effort: {}) | U={:.4} [LCB={:.1}, ${:.5}]",
                        best_in_family.name,
                        eff.label(),
                        best_in_family.utility,
                        best_in_family.benchlm_lcb_score * 100.0,
                        best_in_family.estimated_cost_usd,
                    )
                };

                rankings.push(CandidateScore {
                    engine: engine_id,
                    top_model_slug: best_in_family.slug.clone(),
                    top_model_name: best_in_family.name.clone(),
                    recommended_effort: eff,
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
        let selected_effort = model_efforts
            .get(&top_model.slug)
            .copied()
            .unwrap_or(EffortLevel::Medium);

        let connected_count = active_models.len();
        let selection_reason = format!(
            "Picked {} for the {:?} task from {} connected models (score {:.1}, ${:.4}) with {} effort.",
            top_model.name,
            task.category,
            connected_count,
            top_model.benchlm_lcb_score * 100.0,
            top_model.estimated_cost_usd,
            selected_effort.label()
        );

        Some(RoutingDecision {
            selected_engine: top_model.engine_family,
            selected_model_slug: top_model.slug.clone(),
            selected_model_name: top_model.name.clone(),
            selected_effort,
            thinking_budget_tokens: selected_effort.thinking_budget_tokens(),
            selection_reason,
            value_champion_slug,
            connected_candidate_count: connected_count,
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
        assert!(matches!(
            decision.selected_effort,
            EffortLevel::High | EffortLevel::Max
        ));
    }

    #[test]
    fn routes_strictly_within_user_connected_models_and_auto_scales_effort() {
        let router = SmartRouter::new();
        let mut connected = HashSet::new();
        connected.insert("claude-sonnet-5-5".to_string());
        connected.insert("qwen4-35b-a3b-local".to_string());

        // 1. Simple boilerplate task -> picks connected Qwen4 Local + Low Effort!
        let simple = classify_task("Write boilerplate getter comment", 400);
        let d_simple = router
            .route_with_connections(
                "sess-c",
                &simple,
                RoutingMode::Balanced,
                2.0,
                &HashSet::new(),
                Some(&connected),
                None,
            )
            .unwrap();
        assert_eq!(d_simple.connected_candidate_count, 2);
        assert_eq!(d_simple.selected_effort, EffortLevel::Low);

        // 2. Hard architecture task -> picks connected Claude Sonnet 5.5 and bumps Effort to High/Max!
        let hard = classify_task(
            "Design state machine architecture and security audit for src/auth.rs",
            4_000,
        );
        let d_hard = router
            .route_with_connections(
                "sess-c",
                &hard,
                RoutingMode::CriticalCode,
                2.0,
                &HashSet::new(),
                Some(&connected),
                None,
            )
            .unwrap();
        assert_eq!(d_hard.selected_model_slug, "claude-sonnet-5-5");
        assert!(matches!(
            d_hard.selected_effort,
            EffortLevel::High | EffortLevel::Max
        ));
    }
}
