use serde::{Deserialize, Serialize};

use crate::router::{EngineId, RoutingMode, TaskCategory, TaskProfile};

/// Eight canonical capability dimensions published by BenchLM (`categoryScores`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityScores {
    pub agentic: Option<f64>,
    pub coding: Option<f64>,
    pub reasoning: Option<f64>,
    pub multimodal_grounded: Option<f64>,
    pub knowledge: Option<f64>,
    pub multilingual: Option<f64>,
    pub instruction_following: Option<f64>,
    pub math: Option<f64>,
}

impl CapabilityScores {
    pub fn as_array(self) -> [Option<f64>; 8] {
        [
            self.agentic,
            self.coding,
            self.reasoning,
            self.multimodal_grounded,
            self.knowledge,
            self.multilingual,
            self.instruction_following,
            self.math,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceConfidence {
    /// Independent multi-source benchmark evidence (`Supported` on BenchLM).
    Supported,
    /// Estimated from partial signals/lineage with wider uncertainty (`Estimated` on BenchLM).
    Estimated,
}

/// Complete model profile combining BenchLM capability scores, 90% confidence intervals,
/// API token pricing, context window, Arena Elo, and runtime throughput (`tok/s`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchLmModelProfile {
    pub slug: String,
    pub name: String,
    pub creator: String,
    pub engine_family: EngineId,
    pub api_model_id: String,
    pub overall_score: f64,
    pub interval_90: Option<(f64, f64)>,
    pub evidence: EvidenceConfidence,
    pub categories: CapabilityScores,
    pub context_window_tokens: usize,
    pub input_price_per_m: f64,
    pub cached_input_price_per_m: f64,
    pub output_price_per_m: f64,
    pub elo: Option<f64>,
    pub tokens_per_sec: Option<f64>,
    pub benchmark_latency_sec: Option<f64>,
    pub open_weight: bool,
    pub supports_local_bridge: bool,
    pub status_current: bool,
}

impl BenchLmModelProfile {
    /// Implied standard error $\sigma_{90} = \frac{U_{90} - L_{90}}{2 \times 1.645}$ from BenchLM's 90% interval.
    pub fn uncertainty_sigma(&self) -> f64 {
        match (self.interval_90, self.evidence) {
            (Some((low, high)), _) => (high - low).abs() / 3.29,
            (None, EvidenceConfidence::Supported) => 2.6,
            (None, EvidenceConfidence::Estimated) => 5.4,
        }
    }

    /// Prior pseudo-count strength $N_0$ for Empirical Bayes Beta fusion.
    pub fn prior_strength(&self) -> f64 {
        match self.evidence {
            EvidenceConfidence::Supported => 12.0,
            EvidenceConfidence::Estimated => 5.0,
        }
    }

    /// Estimates step response latency in milliseconds combining TTFT baseline and `tokens_per_sec`.
    pub fn estimated_step_latency_ms(&self, estimated_output_tokens: usize) -> f64 {
        let tps = self.tokens_per_sec.unwrap_or(75.0).max(10.0);
        let ttft_ms = if self.open_weight && self.input_price_per_m == 0.0 {
            220.0
        } else {
            580.0
        };
        ttft_ms + (estimated_output_tokens as f64 / tps) * 1000.0
    }
}

/// Raw JSON schema returned by `GET https://benchlm.ai/api/data/leaderboard`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchLmLeaderboardPayload {
    pub last_updated: Option<String>,
    pub models: Vec<BenchLmLeaderboardRow>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchLmLeaderboardRow {
    pub rank: Option<usize>,
    pub model: String,
    pub creator: Option<String>,
    pub source_type: Option<String>,
    pub overall_score: f64,
    pub interval90: Option<[f64; 2]>,
    #[serde(default)]
    pub category_scores: CapabilityScores,
    pub input_price: Option<f64>,
    pub output_price: Option<f64>,
    pub context_window: Option<String>,
    pub tokens_per_sec: Option<f64>,
    pub elo: Option<f64>,
    pub evidence: Option<String>,
}

/// Parses human-readable context strings (`"1M"`, `"1.05M"`, `"200K"`, `"128K"`) into exact token counts.
pub fn parse_context_window(raw: &str) -> usize {
    let s = raw
        .trim()
        .trim_end_matches('+')
        .to_uppercase();
    if let Some(num) = s.strip_suffix('M') {
        if let Ok(v) = num.trim().parse::<f64>() {
            return (v * 1_000_000.0) as usize;
        }
    }
    if let Some(num) = s.strip_suffix('K') {
        if let Ok(v) = num.trim().parse::<f64>() {
            return (v * 1_000.0) as usize;
        }
    }
    s.parse::<usize>().unwrap_or(200_000)
}

pub fn slugify_model_name(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug.trim_end_matches('-').to_string()
}

pub fn infer_engine_family(creator: &str, model_name: &str, open_weight: bool) -> EngineId {
    let c = creator.to_lowercase();
    let m = model_name.to_lowercase();
    if c.contains("anthropic") || m.contains("claude") {
        EngineId::ClaudeCode
    } else if c.contains("google") || m.contains("gemini") || m.contains("gemma") {
        EngineId::Gemini
    } else if open_weight && (m.contains("local") || m.contains("ollama") || m.contains("a3b")) {
        EngineId::LocalLlm
    } else {
        EngineId::Codex
    }
}

impl BenchLmLeaderboardRow {
    pub fn into_profile(self) -> BenchLmModelProfile {
        let creator = self.creator.unwrap_or_else(|| "Unknown".to_string());
        let open_weight = self
            .source_type
            .as_deref()
            .map(|s| s.to_lowercase().contains("open"))
            .unwrap_or(false);
        let engine_family = infer_engine_family(&creator, &self.model, open_weight);
        let slug = slugify_model_name(&self.model);
        let input_price = self.input_price.unwrap_or(2.0);
        let output_price = self.output_price.unwrap_or(10.0);
        let evidence = match self.evidence.as_deref() {
            Some(e) if e.eq_ignore_ascii_case("estimated") => EvidenceConfidence::Estimated,
            _ => EvidenceConfidence::Supported,
        };
        let context_window_tokens = self
            .context_window
            .as_deref()
            .map(parse_context_window)
            .unwrap_or(1_000_000);

        BenchLmModelProfile {
            api_model_id: slug.clone(),
            slug,
            name: self.model,
            creator,
            engine_family,
            overall_score: self.overall_score,
            interval_90: self.interval90.map(|arr| (arr[0], arr[1])),
            evidence,
            categories: self.category_scores,
            context_window_tokens,
            input_price_per_m: input_price,
            cached_input_price_per_m: (input_price * 0.15).max(0.0),
            output_price_per_m: output_price,
            elo: self.elo,
            tokens_per_sec: self.tokens_per_sec,
            benchmark_latency_sec: None,
            open_weight,
            supports_local_bridge: matches!(
                engine_family,
                EngineId::ClaudeCode | EngineId::Codex | EngineId::LocalLlm
            ),
            status_current: true,
        }
    }
}

/// Projects a `TaskProfile` onto the 8 BenchLM capability axes:
/// `[Agentic, Coding, Reasoning, Multimodal, Knowledge, Multilingual, InstructionFollowing, Math]`
/// such that $\sum_{d=1}^8 \phi_d(T) = 1.0$.
pub fn project_task_to_benchlm_axes(task: &TaskProfile) -> [f64; 8] {
    // Base weights per TaskCategory
    let mut w = match task.category {
        TaskCategory::Architecture => [0.16, 0.24, 0.28, 0.02, 0.10, 0.04, 0.06, 0.10],
        TaskCategory::ComplexCode => [0.18, 0.36, 0.20, 0.02, 0.06, 0.03, 0.07, 0.08],
        TaskCategory::FastEdit => [0.10, 0.38, 0.10, 0.02, 0.05, 0.05, 0.25, 0.05],
        TaskCategory::Debugging => [0.22, 0.34, 0.24, 0.02, 0.06, 0.02, 0.05, 0.05],
        TaskCategory::LogAnalysis => [0.14, 0.16, 0.28, 0.04, 0.14, 0.04, 0.14, 0.06],
        TaskCategory::SecurityAudit => [0.20, 0.28, 0.24, 0.02, 0.14, 0.02, 0.06, 0.04],
        TaskCategory::Boilerplate => [0.08, 0.35, 0.07, 0.02, 0.05, 0.05, 0.35, 0.03],
        TaskCategory::DevOpsNetwork => [0.26, 0.22, 0.16, 0.02, 0.16, 0.03, 0.12, 0.03],
        TaskCategory::FrontendUi => [0.14, 0.30, 0.12, 0.22, 0.04, 0.04, 0.12, 0.02],
    };

    let lower = task.raw_prompt.to_lowercase();
    // Boost Multilingual axis when non-ASCII (e.g., Turkish `ş, ğ, ı, ö, ü, ç`) is present
    if !task.raw_prompt.is_ascii() {
        w[5] += 0.10;
    }
    // Boost Math axis when mathematical/algorithmic keywords appear
    if ["math", "formül", "algoritma", "bayesian", "matrix", "knapsack", "optimiz"]
        .iter()
        .any(|k| lower.contains(k))
    {
        w[7] += 0.14;
    }
    // Boost Agentic axis when multi-step decomposition or local tool execution is needed
    if task.requires_local_access || task.decomposed_steps.len() >= 2 {
        w[0] += 0.10;
    }

    let sum: f64 = w.iter().sum();
    if sum > f64::EPSILON {
        for x in &mut w {
            *x /= sum;
        }
    }
    w
}

/// Computes the Evidence-Aware Lower Confidence Bound (LCB) capability score in $[0, 1]$
/// for `model` on `task` under `mode`.
pub fn compute_benchlm_capability_score(
    model: &BenchLmModelProfile,
    task: &TaskProfile,
    mode: RoutingMode,
) -> f64 {
    let weights = project_task_to_benchlm_axes(task);
    let axes = model.categories.as_array();

    let mut weighted_sum = 0.0;
    let mut measured_weight = 0.0;
    let mut measured_axes_count = 0usize;

    for (phi, maybe_score) in weights.iter().zip(axes.iter()) {
        if let Some(score) = maybe_score {
            weighted_sum += phi * score;
            measured_weight += phi;
            measured_axes_count += 1;
        }
    }

    let raw_100 = if measured_weight > 0.15 {
        let coverage_factor = if measured_axes_count >= 5 {
            1.0
        } else {
            0.96
        };
        (weighted_sum / measured_weight) * coverage_factor
    } else {
        model.overall_score
    };

    // Risk-aversion multiplier on 90%-interval uncertainty sigma
    let eta_uncertainty = match (mode, model.evidence) {
        (RoutingMode::CriticalCode, EvidenceConfidence::Supported) => 0.45,
        (RoutingMode::CriticalCode, EvidenceConfidence::Estimated) => 1.00,
        (_, EvidenceConfidence::Supported) => 0.15,
        (_, EvidenceConfidence::Estimated) => 0.45,
    };

    let lcb_100 = (raw_100 - eta_uncertainty * model.uncertainty_sigma()).clamp(1.0, 100.0);
    lcb_100 / 100.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedModelCandidate {
    pub slug: String,
    pub name: String,
    pub creator: String,
    pub engine_family: EngineId,
    pub feasible: bool,
    pub utility: f64,
    pub benchlm_lcb_score: f64,
    pub blended_quality_q: f64,
    pub estimated_cost_usd: f64,
    pub estimated_latency_ms: f64,
    pub context_window_tokens: usize,
    pub value_champion_90pct: bool,
    pub evidence: EvidenceConfidence,
}

/// Verified December 2026 BenchLM Leaderboard Catalog (`BenchAlign v6.0`, attributed to BenchLM.ai).
/// Used immediately offline and refreshed via `BenchLmSyncClient` from `https://benchlm.ai/api/data/leaderboard`.
pub fn embedded_benchlm_catalog() -> Vec<BenchLmModelProfile> {
    vec![
        BenchLmModelProfile {
            slug: "claude-fable-5-2".to_string(),
            name: "Claude Fable 5.2".to_string(),
            creator: "Anthropic".to_string(),
            engine_family: EngineId::ClaudeCode,
            api_model_id: "claude-fable-5-2".to_string(),
            overall_score: 93.2,
            interval_90: Some((88.5, 98.0)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(93.0),
                coding: Some(92.0),
                reasoning: Some(94.0),
                multimodal_grounded: Some(87.0),
                knowledge: Some(92.0),
                multilingual: Some(88.0),
                instruction_following: Some(88.0),
                math: Some(87.0),
            },
            context_window_tokens: 1_000_000,
            input_price_per_m: 8.00,
            cached_input_price_per_m: 0.80,
            output_price_per_m: 40.00,
            elo: Some(1502.18),
            tokens_per_sec: Some(110.0),
            benchmark_latency_sec: Some(213.93),
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "gemini-4-neon".to_string(),
            name: "Gemini 4 Neon".to_string(),
            creator: "Gemini".to_string(),
            engine_family: EngineId::Gemini,
            api_model_id: "gemini-4-neon".to_string(),
            overall_score: 92.3,
            interval_90: Some((87.7, 97.0)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(92.0),
                coding: Some(92.0),
                reasoning: Some(94.0),
                multimodal_grounded: Some(81.0),
                knowledge: Some(88.0),
                multilingual: None,
                instruction_following: Some(88.0),
                math: Some(85.0),
            },
            context_window_tokens: 1_000_000,
            input_price_per_m: 3.00,
            cached_input_price_per_m: 0.45,
            output_price_per_m: 15.00,
            elo: Some(1512.23),
            tokens_per_sec: Some(97.0),
            benchmark_latency_sec: Some(64.38),
            open_weight: false,
            supports_local_bridge: false,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "gpt-6-2-astra".to_string(),
            name: "GPT-6.2 Astra".to_string(),
            creator: "OpenAI".to_string(),
            engine_family: EngineId::Codex,
            api_model_id: "gpt-6.2-astra".to_string(),
            overall_score: 91.4,
            interval_90: Some((86.9, 95.9)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(93.0),
                coding: Some(89.0),
                reasoning: Some(93.0),
                multimodal_grounded: Some(91.0),
                knowledge: Some(89.0),
                multilingual: None,
                instruction_following: Some(83.0),
                math: Some(84.0),
            },
            context_window_tokens: 1_050_000,
            input_price_per_m: 8.00,
            cached_input_price_per_m: 1.20,
            output_price_per_m: 40.00,
            elo: Some(1466.66),
            tokens_per_sec: Some(90.0),
            benchmark_latency_sec: None,
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "gpt-6-2-sol".to_string(),
            name: "GPT-6.2 Sol".to_string(),
            creator: "OpenAI".to_string(),
            engine_family: EngineId::Codex,
            api_model_id: "gpt-6.2-sol".to_string(),
            overall_score: 85.0,
            interval_90: Some((81.0, 89.0)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(87.0),
                coding: Some(81.0),
                reasoning: Some(89.0),
                multimodal_grounded: Some(86.0),
                knowledge: Some(82.0),
                multilingual: None,
                instruction_following: Some(76.0),
                math: Some(79.0),
            },
            context_window_tokens: 1_050_000,
            input_price_per_m: 2.00,
            cached_input_price_per_m: 0.30,
            output_price_per_m: 10.00,
            elo: Some(1463.68),
            tokens_per_sec: Some(125.0),
            benchmark_latency_sec: None,
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "claude-opus-5-5".to_string(),
            name: "Claude Opus 5.5".to_string(),
            creator: "Anthropic".to_string(),
            engine_family: EngineId::ClaudeCode,
            api_model_id: "claude-opus-5-5".to_string(),
            overall_score: 82.6,
            interval_90: Some((78.5, 86.7)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(87.0),
                coding: Some(88.0),
                reasoning: Some(81.0),
                multimodal_grounded: Some(81.0),
                knowledge: Some(72.0),
                multilingual: Some(74.0),
                instruction_following: Some(76.0),
                math: Some(77.0),
            },
            context_window_tokens: 1_000_000,
            input_price_per_m: 4.00,
            cached_input_price_per_m: 0.40,
            output_price_per_m: 20.00,
            elo: Some(1507.03),
            tokens_per_sec: Some(114.0),
            benchmark_latency_sec: Some(333.17),
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "claude-sonnet-5-5".to_string(),
            name: "Claude Sonnet 5.5".to_string(),
            creator: "Anthropic".to_string(),
            engine_family: EngineId::ClaudeCode,
            api_model_id: "claude-sonnet-5-5".to_string(),
            overall_score: 77.6,
            interval_90: Some((73.8, 81.4)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(82.0),
                coding: Some(86.0),
                reasoning: Some(75.0),
                multimodal_grounded: Some(73.0),
                knowledge: Some(63.0),
                multilingual: Some(70.0),
                instruction_following: Some(70.0),
                math: Some(74.0),
            },
            context_window_tokens: 1_000_000,
            input_price_per_m: 2.00,
            cached_input_price_per_m: 0.20,
            output_price_per_m: 10.00,
            elo: Some(1472.97),
            tokens_per_sec: Some(152.0),
            benchmark_latency_sec: Some(245.18),
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "gemini-4-hydrogen".to_string(),
            name: "Gemini 4 Hydrogen".to_string(),
            creator: "Gemini".to_string(),
            engine_family: EngineId::Gemini,
            api_model_id: "gemini-4-hydrogen".to_string(),
            overall_score: 79.0,
            interval_90: Some((75.0, 83.0)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(82.0),
                coding: Some(78.0),
                reasoning: Some(77.0),
                multimodal_grounded: Some(73.0),
                knowledge: Some(78.0),
                multilingual: None,
                instruction_following: Some(74.0),
                math: Some(74.0),
            },
            context_window_tokens: 1_000_000,
            input_price_per_m: 1.50,
            cached_input_price_per_m: 0.22,
            output_price_per_m: 7.50,
            elo: Some(1490.14),
            tokens_per_sec: Some(164.0),
            benchmark_latency_sec: Some(44.04),
            open_weight: false,
            supports_local_bridge: false,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "gpt-6-1-terra".to_string(),
            name: "GPT-6.1 Terra".to_string(),
            creator: "OpenAI".to_string(),
            engine_family: EngineId::Codex,
            api_model_id: "gpt-6.1-terra".to_string(),
            overall_score: 80.6,
            interval_90: Some((76.8, 84.4)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(83.0),
                coding: Some(80.0),
                reasoning: Some(80.0),
                multimodal_grounded: Some(74.0),
                knowledge: Some(76.0),
                multilingual: None,
                instruction_following: Some(73.0),
                math: Some(76.0),
            },
            context_window_tokens: 1_050_000,
            input_price_per_m: 1.00,
            cached_input_price_per_m: 0.15,
            output_price_per_m: 5.00,
            elo: Some(1473.86),
            tokens_per_sec: Some(145.0),
            benchmark_latency_sec: None,
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "deepseek-v4-1-flash-1017".to_string(),
            name: "DeepSeek V4.1 Flash 1017".to_string(),
            creator: "DeepSeek".to_string(),
            engine_family: EngineId::Codex,
            api_model_id: "deepseek-v4.1-flash".to_string(),
            overall_score: 70.3,
            interval_90: Some((66.5, 74.1)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(68.0),
                coding: Some(78.0),
                reasoning: Some(68.0),
                multimodal_grounded: Some(69.0),
                knowledge: Some(64.0),
                multilingual: None,
                instruction_following: Some(65.0),
                math: Some(65.0),
            },
            context_window_tokens: 1_000_000,
            input_price_per_m: 0.30,
            cached_input_price_per_m: 0.04,
            output_price_per_m: 1.20,
            elo: Some(1474.54),
            tokens_per_sec: Some(163.0),
            benchmark_latency_sec: Some(41.77),
            open_weight: true,
            supports_local_bridge: true,
            status_current: true,
        },
        BenchLmModelProfile {
            slug: "qwen4-35b-a3b-local".to_string(),
            name: "Qwen4-35B-A3B (Ollama Local)".to_string(),
            creator: "Alibaba".to_string(),
            engine_family: EngineId::LocalLlm,
            api_model_id: "qwen4:35b-a3b".to_string(),
            overall_score: 68.5,
            interval_90: Some((63.0, 74.0)),
            evidence: EvidenceConfidence::Estimated,
            categories: CapabilityScores {
                agentic: Some(67.0),
                coding: Some(75.0),
                reasoning: Some(66.0),
                multimodal_grounded: None,
                knowledge: Some(62.0),
                multilingual: Some(71.0),
                instruction_following: Some(72.0),
                math: Some(68.0),
            },
            context_window_tokens: 128_000,
            input_price_per_m: 0.0,
            cached_input_price_per_m: 0.0,
            output_price_per_m: 0.0,
            elo: None,
            tokens_per_sec: Some(95.0),
            benchmark_latency_sec: None,
            open_weight: true,
            supports_local_bridge: true,
            status_current: true,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::classify_task;

    #[test]
    fn parses_context_windows_and_computes_8_axis_lcb() {
        assert_eq!(parse_context_window("1M"), 1_000_000);
        assert_eq!(parse_context_window("1.05M"), 1_050_000);
        assert_eq!(parse_context_window("128K"), 128_000);

        let catalog = embedded_benchlm_catalog();
        let fable = &catalog[0];
        let task = classify_task(
            "Oturum durum makinesi mimarisini ve Bayesyen router algoritmasını tasarla",
            4_000,
        );
        let lcb = compute_benchlm_capability_score(fable, &task, RoutingMode::CriticalCode);
        assert!(lcb > 0.85 && lcb < 0.96);
    }
}
