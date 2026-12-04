use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Candidate AI execution engines $M$.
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
            Self::Codex => "OpenAI Codex / o-Series SDK",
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
            Self::CriticalCode => (0.62, 0.23, 0.08, 0.07),
            Self::Balanced => (0.40, 0.25, 0.20, 0.15),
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

    // Split multi-clause prompts into sub-tasks so simple discovery steps can run ultra-cheaply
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

    // Assume canonical prefix pinning caches ~75% of static repo/system context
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
pub struct EngineSpec {
    pub id: EngineId,
    pub supports_local_bridge: bool,
    pub available: bool,
    /// USD per 1M fresh input tokens
    pub price_fresh_per_m: f64,
    /// USD per 1M cached prefix tokens
    pub price_cached_per_m: f64,
    /// USD per 1M output tokens
    pub price_output_per_m: f64,
    /// EWMA latency in milliseconds
    pub ewma_latency_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateScore {
    pub engine: EngineId,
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
    pub mode: RoutingMode,
    pub task_category: TaskCategory,
    pub requires_local_access: bool,
    pub rankings: Vec<CandidateScore>,
}

/// Bayesian Smart Router computing $U(m, T)$ across candidate AI engines.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartRouter {
    pub engines: HashMap<EngineId, EngineSpec>,
    pub posteriors: HashMap<(EngineId, TaskCategory), BetaPosterior>,
    pub warm_session_engines: HashMap<String, HashSet<EngineId>>,
}

impl Default for SmartRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl SmartRouter {
    pub fn new() -> Self {
        let mut engines = HashMap::new();
        engines.insert(
            EngineId::ClaudeCode,
            EngineSpec {
                id: EngineId::ClaudeCode,
                supports_local_bridge: true,
                available: true,
                price_fresh_per_m: 3.00,
                price_cached_per_m: 0.30,
                price_output_per_m: 15.00,
                ewma_latency_ms: 1450.0,
            },
        );
        engines.insert(
            EngineId::Gemini,
            EngineSpec {
                id: EngineId::Gemini,
                supports_local_bridge: false,
                available: true,
                price_fresh_per_m: 1.25,
                price_cached_per_m: 0.31,
                price_output_per_m: 5.00,
                ewma_latency_ms: 950.0,
            },
        );
        engines.insert(
            EngineId::Codex,
            EngineSpec {
                id: EngineId::Codex,
                supports_local_bridge: true,
                available: true,
                price_fresh_per_m: 2.00,
                price_cached_per_m: 0.50,
                price_output_per_m: 8.00,
                ewma_latency_ms: 1300.0,
            },
        );
        engines.insert(
            EngineId::LocalLlm,
            EngineSpec {
                id: EngineId::LocalLlm,
                supports_local_bridge: true,
                available: true,
                price_fresh_per_m: 0.0,
                price_cached_per_m: 0.0,
                price_output_per_m: 0.0,
                ewma_latency_ms: 420.0,
            },
        );

        let mut posteriors = HashMap::new();
        for engine in EngineId::ALL {
            for cat in TaskCategory::ALL {
                let prior_mean = Self::calibrated_prior(engine, cat);
                let strength = 10.0;
                posteriors.insert(
                    (engine, cat),
                    BetaPosterior {
                        alpha: prior_mean * strength,
                        beta: (1.0 - prior_mean) * strength,
                    },
                );
            }
        }

        Self {
            engines,
            posteriors,
            warm_session_engines: HashMap::new(),
        }
    }

    fn calibrated_prior(engine: EngineId, cat: TaskCategory) -> f64 {
        match (engine, cat) {
            (EngineId::ClaudeCode, TaskCategory::Architecture) => 0.96,
            (EngineId::ClaudeCode, TaskCategory::ComplexCode) => 0.96,
            (EngineId::ClaudeCode, TaskCategory::Debugging) => 0.95,
            (EngineId::ClaudeCode, TaskCategory::SecurityAudit) => 0.95,
            (EngineId::ClaudeCode, TaskCategory::FrontendUi) => 0.94,
            (EngineId::ClaudeCode, _) => 0.91,

            (EngineId::Gemini, TaskCategory::LogAnalysis) => 0.96,
            (EngineId::Gemini, TaskCategory::Architecture) => 0.94,
            (EngineId::Gemini, TaskCategory::FrontendUi) => 0.95,
            (EngineId::Gemini, TaskCategory::DevOpsNetwork) => 0.93,
            (EngineId::Gemini, _) => 0.90,

            (EngineId::Codex, TaskCategory::ComplexCode) => 0.94,
            (EngineId::Codex, TaskCategory::Debugging) => 0.94,
            (EngineId::Codex, TaskCategory::SecurityAudit) => 0.93,
            (EngineId::Codex, _) => 0.89,

            (EngineId::LocalLlm, TaskCategory::Boilerplate) => 0.89,
            (EngineId::LocalLlm, TaskCategory::FastEdit) => 0.87,
            (EngineId::LocalLlm, TaskCategory::LogAnalysis) => 0.83,
            (EngineId::LocalLlm, _) => 0.64,
        }
    }

    pub fn mark_session_warm(&mut self, session_id: &str, engine: EngineId) {
        self.warm_session_engines
            .entry(session_id.to_string())
            .or_default()
            .insert(engine);
    }

    /// Evaluates $U(m, T) = w_1 Q(m, c_T) + w_2 F_{\text{ctx}}(m, T) - w_3 \hat{C}(m, T) - w_4 \hat{L}(m)$
    /// across all engines, excluding any engines in `excluded`.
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

        let mut rankings = Vec::with_capacity(EngineId::ALL.len());

        for engine_id in EngineId::ALL {
            if excluded.contains(&engine_id) {
                continue;
            }
            let Some(spec) = self.engines.get(&engine_id) else {
                continue;
            };
            if !spec.available {
                continue;
            }

            let feasible = !task.requires_local_access || spec.supports_local_bridge;

            let q_quality = self
                .posteriors
                .get(&(engine_id, task.category))
                .map(|p| p.mean())
                .unwrap_or(0.5);

            // F_ctx(m, T): exact spec behavior when local access is needed (1.0 for local bridge, 0.0 for pure API),
            // plus KV-cache warmth affinity when no local bridge is strictly required.
            let is_warm = warm_set.map(|s| s.contains(&engine_id)).unwrap_or(false);
            let f_ctx = if task.requires_local_access {
                if spec.supports_local_bridge {
                    1.0
                } else {
                    0.0
                }
            } else if is_warm {
                1.0
            } else if spec.supports_local_bridge {
                0.5
            } else {
                0.35
            };

            let cost_usd = (task.estimated_cached_input_tokens as f64 / 1_000_000.0)
                * spec.price_cached_per_m
                + (task.estimated_fresh_input_tokens as f64 / 1_000_000.0) * spec.price_fresh_per_m
                + (task.estimated_output_tokens as f64 / 1_000_000.0) * spec.price_output_per_m;

            let c_cost_norm = (cost_usd / budget).clamp(0.0, 1.0);
            let l_latency_norm = spec.ewma_latency_ms / (spec.ewma_latency_ms + 2500.0);

            let utility = if feasible {
                w1 * q_quality + w2 * f_ctx - w3 * c_cost_norm - w4 * l_latency_norm
            } else {
                f64::NEG_INFINITY
            };

            let rationale = if !feasible {
                "Excluded: task requires local file/terminal bridge capability (F_ctx = 0)"
                    .to_string()
            } else {
                format!(
                    "U={utility:.4} [Q={q_quality:.3}, F_ctx={f_ctx:.2}, C_hat={c_cost_norm:.4} (${cost_usd:.5}), L_hat={l_latency_norm:.3}]"
                )
            };

            rankings.push(CandidateScore {
                engine: engine_id,
                feasible,
                utility,
                q_quality,
                f_ctx,
                c_cost_norm,
                l_latency_norm,
                estimated_cost_usd: cost_usd,
                rationale,
            });
        }

        rankings.sort_by(|a, b| {
            b.utility
                .partial_cmp(&a.utility)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let best = rankings.iter().find(|c| c.feasible)?;
        Some(RoutingDecision {
            selected_engine: best.engine,
            mode,
            task_category: task.category,
            requires_local_access: task.requires_local_access,
            rankings,
        })
    }

    pub fn record_outcome(
        &mut self,
        engine: EngineId,
        category: TaskCategory,
        passed: bool,
        arbiter_score_100: f64,
        observed_latency_ms: Option<f64>,
    ) {
        if let Some(post) = self.posteriors.get_mut(&(engine, category)) {
            post.update(passed, arbiter_score_100 / 100.0);
        }
        if let (Some(lat), Some(spec)) = (observed_latency_ms, self.engines.get_mut(&engine)) {
            spec.ewma_latency_ms = 0.80 * spec.ewma_latency_ms + 0.20 * lat.max(10.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_pure_api_models_when_local_bridge_required() {
        let router = SmartRouter::new();
        let task = classify_task(
            "Edit src/main.rs and run cargo test in terminal",
            4_000,
        );
        assert!(task.requires_local_access);

        let decision = router
            .route(
                "sess-1",
                &task,
                RoutingMode::CriticalCode,
                1.00,
                &HashSet::new(),
            )
            .unwrap();

        assert_eq!(decision.selected_engine, EngineId::ClaudeCode);
        let gemini_entry = decision
            .rankings
            .iter()
            .find(|r| r.engine == EngineId::Gemini)
            .unwrap();
        assert!(!gemini_entry.feasible);
        assert!(gemini_entry.utility.is_infinite() && gemini_entry.utility.is_sign_negative());
    }

    #[test]
    fn prefers_economy_or_local_model_for_boilerplate_under_tight_budget() {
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

        assert_eq!(decision.selected_engine, EngineId::LocalLlm);
    }
}
