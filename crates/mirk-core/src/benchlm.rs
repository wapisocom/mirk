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
    /// No BenchLM entry matched this live-discovered model. Its `overall_score` is only a
    /// neutral, deliberately penalised prior (see [`UNRATED_PRIOR`]), never a measurement.
    Unrated,
}

/// Neutral prior `overall_score` for a model without any BenchLM evidence when no matched model
/// of the same provider exists to derive a median from.
pub const UNRATED_PRIOR: f64 = 60.0;
/// Points subtracted from the provider's matched-model median to form the prior of an unrated model.
pub const UNRATED_PRIOR_DISCOUNT: f64 = 8.0;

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
        if self.evidence == EvidenceConfidence::Unrated {
            return 12.0;
        }
        match (self.interval_90, self.evidence) {
            (Some((low, high)), _) => (high - low).abs() / 3.29,
            (None, EvidenceConfidence::Supported) => 2.6,
            (None, EvidenceConfidence::Estimated) => 5.4,
            (None, EvidenceConfidence::Unrated) => 12.0,
        }
    }

    /// Prior pseudo-count strength $N_0$ for Empirical Bayes Beta fusion.
    pub fn prior_strength(&self) -> f64 {
        match self.evidence {
            EvidenceConfidence::Supported => 12.0,
            EvidenceConfidence::Estimated => 5.0,
            EvidenceConfidence::Unrated => 2.0,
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
    let s = raw.trim().trim_end_matches('+').to_uppercase();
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
        TaskCategory::Algorithms => [0.10, 0.28, 0.30, 0.01, 0.05, 0.02, 0.04, 0.20],
        TaskCategory::ComplexCode => [0.18, 0.36, 0.20, 0.02, 0.06, 0.03, 0.07, 0.08],
        TaskCategory::FastEdit => [0.10, 0.38, 0.10, 0.02, 0.05, 0.05, 0.25, 0.05],
        TaskCategory::Debugging => [0.22, 0.34, 0.24, 0.02, 0.06, 0.02, 0.05, 0.05],
        TaskCategory::LogAnalysis => [0.14, 0.16, 0.28, 0.04, 0.14, 0.04, 0.14, 0.06],
        TaskCategory::SecurityAudit => [0.20, 0.28, 0.24, 0.02, 0.14, 0.02, 0.06, 0.04],
        TaskCategory::Boilerplate => [0.08, 0.35, 0.07, 0.02, 0.05, 0.05, 0.35, 0.03],
        TaskCategory::DevOpsNetwork => [0.26, 0.22, 0.16, 0.02, 0.16, 0.03, 0.12, 0.03],
        TaskCategory::FrontendUi => [0.14, 0.30, 0.12, 0.22, 0.04, 0.04, 0.12, 0.02],
        TaskCategory::GraphicsVisual => [0.10, 0.24, 0.14, 0.36, 0.04, 0.03, 0.07, 0.02],
    };

    let lower = task.raw_prompt.to_lowercase();
    // Boost Multilingual axis when non-ASCII (e.g., Turkish `ş, ğ, ı, ö, ü, ç`) is present
    if !task.raw_prompt.is_ascii() {
        w[5] += 0.10;
    }
    // Boost Math axis when mathematical/algorithmic keywords appear
    if [
        "math",
        "formül",
        "algoritma",
        "bayesian",
        "matrix",
        "knapsack",
        "optimiz",
    ]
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
        let coverage_factor = if measured_axes_count >= 5 { 1.0 } else { 0.96 };
        (weighted_sum / measured_weight) * coverage_factor
    } else {
        model.overall_score
    };

    // Risk-aversion multiplier on 90%-interval uncertainty sigma
    let eta_uncertainty = match (mode, model.evidence) {
        (RoutingMode::CriticalCode, EvidenceConfidence::Supported) => 0.45,
        (RoutingMode::CriticalCode, EvidenceConfidence::Estimated) => 1.00,
        (RoutingMode::CriticalCode, EvidenceConfidence::Unrated) => 1.50,
        (_, EvidenceConfidence::Supported) => 0.15,
        (_, EvidenceConfidence::Estimated) => 0.45,
        (_, EvidenceConfidence::Unrated) => 1.00,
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

/// Provider-independent description of a live-discovered model (the bridge converts its own
/// `ProviderModelSpec` into this). Carries no score: scores only ever come from a BenchLM match.
#[derive(Debug, Clone)]
pub struct LiveModelSpec {
    pub slug: String,
    pub api_model_id: String,
    pub name: String,
    pub creator: String,
    pub engine_family: EngineId,
    /// `None` when neither the provider nor BenchLM knows the window.
    pub context_window_tokens: Option<usize>,
    /// Local (Ollama) models cost nothing; cloud prices of unmatched models are unknown.
    pub is_local: bool,
    pub supports_local_bridge: bool,
}

/// Normalises a model id for exact comparison with BenchLM slugs: lower-case, `models/` prefix
/// removed, trailing date stamps (`-YYYYMMDD`, `-YYYY-MM-DD`) and `-latest` / `-preview` /
/// `-exp[-N]` suffixes removed, and `.` `_` `:` and spaces turned into `-`.
/// Deliberately conservative: an Ollama `:tag` stays part of the id (`llama3:70b` -> `llama3-70b`)
/// so that different sizes never collapse into one BenchLM entry.
pub fn normalize_model_id(id: &str) -> String {
    let mut s = id.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("models/") {
        s = rest.to_string();
    }
    loop {
        let before = s.len();
        for suffix in ["-latest", "-preview", "-exp"] {
            if let Some(rest) = s.strip_suffix(suffix) {
                s = rest.to_string();
            }
        }
        // `-exp-0827` style
        if let Some(pos) = s.rfind("-exp-") {
            if s[pos + 5..].chars().all(|c| c.is_ascii_digit()) && s.len() > pos + 5 {
                s.truncate(pos);
            }
        }
        // `-YYYYMMDD`
        if let Some(pos) = s.rfind('-') {
            let tail = &s[pos + 1..];
            if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) {
                s.truncate(pos);
            }
        }
        // `-YYYY-MM-DD`
        let b = s.as_bytes();
        if b.len() > 11 {
            let t = &s[s.len() - 11..];
            let tb = t.as_bytes();
            let digits = |r: std::ops::Range<usize>| tb[r].iter().all(u8::is_ascii_digit);
            if tb[0] == b'-'
                && digits(1..5)
                && tb[5] == b'-'
                && digits(6..8)
                && tb[8] == b'-'
                && digits(9..11)
            {
                let keep = s.len() - 11;
                s.truncate(keep);
            }
        }
        if s.len() == before {
            break;
        }
    }
    s.chars()
        .map(|c| {
            if matches!(c, '.' | '_' | ':' | ' ') {
                '-'
            } else {
                c
            }
        })
        .collect()
}

/// Finds the BenchLM entry for a live model by EXACT normalised identity only (no fuzzy matching:
/// a false positive would give a model somebody else's score, which is worse than no score):
/// 1. `norm(api_id) == norm(slug)`  2. `norm(api_id) == slugify(name)`
/// 3. `slugify(display_name) == slugify(name)`.
pub fn match_live_model<'a>(
    api_id: &str,
    display_name: &str,
    catalog: &'a [BenchLmModelProfile],
) -> Option<&'a BenchLmModelProfile> {
    let id = normalize_model_id(api_id);
    let disp = slugify_model_name(display_name);
    if id.is_empty() {
        return None;
    }
    catalog
        .iter()
        .find(|m| normalize_model_id(&m.slug) == id)
        .or_else(|| catalog.iter().find(|m| slugify_model_name(&m.name) == id))
        .or_else(|| {
            if disp.is_empty() {
                None
            } else {
                catalog.iter().find(|m| slugify_model_name(&m.name) == disp)
            }
        })
}

/// Parsed structural & generational signature of a model identifier (e.g. `claude-opus-6-2` ->
/// series `Some("opus")`, generation `Some(6.2)`, params `None`; `qwen5-coder:72b` ->
/// series `Some("coder")`, generation `Some(5.0)`, params `Some(72.0)`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelLineageInfo {
    pub vendor_stem: Option<String>,
    pub series_stem: Option<String>,
    pub generation: Option<f64>,
    pub param_billions: Option<f64>,
}

/// Extracts vendor stem, functional series stem, generation number, and parameter size (`Nb`)
/// from any model slug / API ID / display name without relying on a fixed version table.
pub fn parse_model_lineage(slug: &str, api_id: &str, name: &str) -> ModelLineageInfo {
    const VENDORS: &[&str] = &[
        "claude",
        "anthropic",
        "gemini",
        "gemma",
        "google",
        "gpt",
        "openai",
        "deepseek",
        "qwen",
        "llama",
        "mistral",
        "codestral",
        "devstral",
        "pixtral",
        "yi",
        "glm",
        "phi",
        "command",
        "grok",
    ];
    const SERIES: &[&str] = &[
        "fable", "opus", "sonnet", "haiku", "neon", "carbon", "hydrogen", "argon", "astra", "sol",
        "terra", "luna", "codex", "coder", "pro", "flash", "ultra", "max", "titan", "prism",
        "reasoner", "thinking", "qwq", "r1", "r2", "o1", "o3", "o4", "o5",
    ];

    let norm = normalize_model_id(&format!("{api_id} {slug} {name}"));
    let raw_tokens: Vec<&str> = norm.split('-').filter(|t| !t.is_empty()).collect();

    let mut vendor_stem: Option<String> = None;
    let mut series_stem: Option<String> = None;
    let mut param_billions: Option<f64> = None;

    for tok in &raw_tokens {
        for &v in VENDORS {
            if *tok == v {
                if vendor_stem.is_none() {
                    vendor_stem = Some(canonical_vendor(v).to_string());
                }
            } else if let Some(rest) = tok.strip_prefix(v) {
                if !rest.is_empty()
                    && rest.chars().all(|c| c.is_ascii_digit())
                    && vendor_stem.is_none()
                {
                    vendor_stem = Some(canonical_vendor(v).to_string());
                }
            }
        }

        if let Some(b) = parse_param_billions_token(tok) {
            param_billions = Some(param_billions.map_or(b, |prev| prev.max(b)));
            continue;
        }

        if series_stem.is_none() {
            if SERIES.contains(tok) {
                if (tok.starts_with('o') || tok.starts_with('r'))
                    && tok.len() <= 3
                    && tok[1..].chars().all(|c| c.is_ascii_digit())
                {
                    series_stem = Some(tok[..1].to_string());
                } else {
                    series_stem = Some((*tok).to_string());
                }
            } else if (tok.starts_with('o') || tok.starts_with('r'))
                && tok.len() <= 3
                && tok[1..].chars().all(|c| c.is_ascii_digit())
            {
                series_stem = Some(tok[..1].to_string());
            }
        }
    }

    let generation = [api_id, slug, name]
        .into_iter()
        .find_map(|src| extract_generation_from_id(src, VENDORS));

    ModelLineageInfo {
        vendor_stem,
        series_stem,
        generation,
        param_billions,
    }
}

fn parse_param_billions_token(tok: &str) -> Option<f64> {
    let num_str = tok.strip_suffix('b')?;
    if num_str.is_empty()
        || num_str.starts_with('a')
        || !num_str.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let b = num_str.parse::<f64>().ok()?;
    (0.5..=2_500.0).contains(&b).then_some(b)
}

fn extract_major_version_token(tok: &str, vendors: &[&str]) -> Option<f64> {
    if parse_param_billions_token(tok).is_some() {
        return None;
    }
    for &v in vendors {
        if let Some(rest) = tok.strip_prefix(v) {
            if !rest.is_empty() && rest.len() <= 2 && rest.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = rest.parse::<f64>() {
                    if (1.0..=30.0).contains(&n) {
                        return Some(n);
                    }
                }
            }
        }
    }
    if let Some(rest) = tok.strip_prefix('v') {
        if !rest.is_empty() && rest.len() <= 2 && rest.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = rest.parse::<f64>() {
                if (1.0..=30.0).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    if (tok.starts_with('o') || tok.starts_with('r'))
        && (2..=3).contains(&tok.len())
        && tok[1..].chars().all(|c| c.is_ascii_digit())
    {
        if let Ok(n) = tok[1..].parse::<f64>() {
            if (1.0..=30.0).contains(&n) {
                return Some(n);
            }
        }
    }
    if tok.len() <= 2 && tok.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(n) = tok.parse::<f64>() {
            if (1.0..=25.0).contains(&n) {
                return Some(n);
            }
        }
    }
    None
}

fn extract_generation_from_id(raw: &str, vendors: &[&str]) -> Option<f64> {
    let norm = normalize_model_id(raw);
    let toks: Vec<&str> = norm.split('-').filter(|t| !t.is_empty()).collect();
    for (idx, tok) in toks.iter().enumerate() {
        if let Some(major) = extract_major_version_token(tok, vendors) {
            if let Some(next) = toks.get(idx + 1) {
                if next.len() == 1 && next.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(minor) = next.parse::<f64>() {
                        return Some(major + (minor / 10.0));
                    }
                }
            }
            return Some(major);
        }
    }
    None
}

fn canonical_vendor(v: &str) -> &'static str {
    match v {
        "claude" | "anthropic" => "anthropic",
        "gemini" | "gemma" | "google" => "google",
        "gpt" | "openai" => "openai",
        "mistral" | "codestral" | "devstral" | "pixtral" => "mistral",
        "qwen" => "alibaba",
        "deepseek" => "deepseek",
        "llama" => "meta",
        other => {
            if other == "grok" {
                "xai"
            } else {
                "other"
            }
        }
    }
}

/// Infers an internal routing-only 8-axis capability prior for a newly arrived `Unrated` model by
/// locating its closest rated family/series predecessor in `reference_catalog` and applying a
/// bounded logarithmic generational progression $\Delta_{\text{gen}}$.
///
/// Never mutates public `BenchLmModelProfile` scores (unrated models stay `Unrated` in UI/API).
pub fn infer_lineage_capability_prior(
    model: &BenchLmModelProfile,
    reference_catalog: &[BenchLmModelProfile],
) -> Option<(CapabilityScores, f64)> {
    let info = parse_model_lineage(&model.slug, &model.api_model_id, &model.name);
    let series = info.series_stem.as_deref()?;

    let best_ancestor = reference_catalog
        .iter()
        .filter(|cand| cand.evidence != EvidenceConfidence::Unrated && cand.slug != model.slug)
        .filter_map(|cand| {
            let c_info = parse_model_lineage(&cand.slug, &cand.api_model_id, &cand.name);
            if c_info.series_stem.as_deref() != Some(series) {
                return None;
            }
            let same_vendor = match (&info.vendor_stem, &c_info.vendor_stem) {
                (Some(a), Some(b)) => a == b,
                _ => cand.engine_family == model.engine_family,
            };
            if !same_vendor {
                return None;
            }
            let dist = match (info.generation, c_info.generation) {
                (Some(v_new), Some(v_anc)) => (v_new - v_anc).abs(),
                _ => 1.0,
            };
            Some((cand, c_info, dist))
        })
        .min_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal));

    let (anc, anc_info, _) = best_ancestor?;
    let gen_delta = match (info.generation, anc_info.generation) {
        (Some(v_new), Some(v_anc)) if v_new > v_anc => {
            (1.8 * (1.0 + (v_new - v_anc)).ln()).min(3.2)
        }
        (Some(v_new), Some(v_anc)) if v_new < v_anc => {
            (-1.8 * (1.0 + (v_anc - v_new)).ln()).max(-3.8)
        }
        _ => -0.8, // Bare alias (`sonnet`, `opus`) slightly conservative below latest versioned entry
    };

    let shift = |opt: Option<f64>| opt.map(|v| (v + gen_delta).clamp(1.0, 99.0));
    let cats = CapabilityScores {
        agentic: shift(anc.categories.agentic),
        coding: shift(anc.categories.coding),
        reasoning: shift(anc.categories.reasoning),
        multimodal_grounded: shift(anc.categories.multimodal_grounded),
        knowledge: shift(anc.categories.knowledge),
        multilingual: shift(anc.categories.multilingual),
        instruction_following: shift(anc.categories.instruction_following),
        math: shift(anc.categories.math),
    };
    let overall = (anc.overall_score + gen_delta).clamp(1.0, 99.0);
    Some((cats, overall))
}

/// Builds the routing profile for one live model. A BenchLM match copies scores, interval,
/// prices, Elo, tok/s and evidence from the catalog entry; `slug`, `api_model_id`, name,
/// engine and (when known) context window come from the live model. Without a match nothing is
/// invented: categories are empty, evidence is `Unrated`, `overall_score` is `unrated_prior`
/// (a penalised neutral prior, see [`UNRATED_PRIOR`]) and prices are the supplied estimates.
pub fn build_routing_profile(
    spec: &LiveModelSpec,
    catalog: &[BenchLmModelProfile],
    unrated_prior: f64,
    unrated_prices: (f64, f64),
) -> BenchLmModelProfile {
    if let Some(m) = match_live_model(&spec.api_model_id, &spec.name, catalog) {
        let mut p = m.clone();
        p.slug = spec.slug.clone();
        p.api_model_id = spec.api_model_id.clone();
        p.name = spec.name.clone();
        p.engine_family = spec.engine_family;
        if let Some(ctx) = spec.context_window_tokens {
            p.context_window_tokens = ctx;
        }
        p.supports_local_bridge = spec.supports_local_bridge;
        p.status_current = true;
        return p;
    }
    let (inp, out) = if spec.is_local {
        (0.0, 0.0)
    } else {
        unrated_prices
    };
    BenchLmModelProfile {
        slug: spec.slug.clone(),
        name: spec.name.clone(),
        creator: spec.creator.clone(),
        engine_family: spec.engine_family,
        api_model_id: spec.api_model_id.clone(),
        overall_score: unrated_prior,
        interval_90: None,
        evidence: EvidenceConfidence::Unrated,
        categories: CapabilityScores::default(),
        context_window_tokens: spec.context_window_tokens.unwrap_or(128_000),
        input_price_per_m: inp,
        cached_input_price_per_m: inp * 0.1,
        output_price_per_m: out,
        elo: None,
        tokens_per_sec: None,
        benchmark_latency_sec: None,
        open_weight: spec.is_local,
        supports_local_bridge: spec.supports_local_bridge,
        status_current: true,
    }
}

/// Builds profiles for all `specs`, deriving the prior of unrated models per engine family:
/// median `overall_score` of the matched models of that family minus
/// [`UNRATED_PRIOR_DISCOUNT`] (or [`UNRATED_PRIOR`] if none matched), and the median matched
/// prices (or 3.0 / 15.0). Returns the profile and the matched BenchLM slug, if any.
pub fn build_routing_profiles(
    specs: &[LiveModelSpec],
    catalog: &[BenchLmModelProfile],
) -> Vec<(BenchLmModelProfile, Option<String>)> {
    fn median(mut v: Vec<f64>) -> Option<f64> {
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Some(v[v.len() / 2])
    }
    let matched: Vec<Option<&BenchLmModelProfile>> = specs
        .iter()
        .map(|s| match_live_model(&s.api_model_id, &s.name, catalog))
        .collect();
    specs
        .iter()
        .zip(matched.iter())
        .map(|(spec, m)| {
            let same_family = |i: usize| specs[i].engine_family == spec.engine_family;
            let scores: Vec<f64> = matched
                .iter()
                .enumerate()
                .filter(|(i, _)| same_family(*i))
                .filter_map(|(_, x)| x.map(|p| p.overall_score))
                .collect();
            let prior = median(scores)
                .map(|v| (v - UNRATED_PRIOR_DISCOUNT).max(1.0))
                .unwrap_or(UNRATED_PRIOR);
            let ins: Vec<f64> = matched
                .iter()
                .enumerate()
                .filter(|(i, _)| same_family(*i))
                .filter_map(|(_, x)| x.map(|p| p.input_price_per_m))
                .collect();
            let outs: Vec<f64> = matched
                .iter()
                .enumerate()
                .filter(|(i, _)| same_family(*i))
                .filter_map(|(_, x)| x.map(|p| p.output_price_per_m))
                .collect();
            let prices = (median(ins).unwrap_or(3.0), median(outs).unwrap_or(15.0));
            (
                build_routing_profile(spec, catalog, prior, prices),
                m.map(|p| p.slug.clone()),
            )
        })
        .collect()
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
            slug: "gemini-4-carbon".to_string(),
            name: "Gemini 4 Carbon".to_string(),
            creator: "Gemini".to_string(),
            engine_family: EngineId::Gemini,
            api_model_id: "gemini-4-carbon".to_string(),
            overall_score: 88.6,
            interval_90: Some((84.2, 93.0)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(90.0),
                coding: Some(90.0),
                reasoning: Some(93.0),
                multimodal_grounded: Some(86.0),
                knowledge: Some(89.0),
                multilingual: None,
                instruction_following: Some(85.0),
                math: Some(91.0),
            },
            context_window_tokens: 1_048_576,
            input_price_per_m: 4.00,
            cached_input_price_per_m: 0.10,
            output_price_per_m: 20.00,
            elo: Some(1505.40),
            tokens_per_sec: Some(57.0),
            benchmark_latency_sec: Some(75.00),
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

    #[test]
    fn normalize_model_id_cases() {
        assert_eq!(
            normalize_model_id("claude-haiku-4-5-20251001"),
            "claude-haiku-4-5"
        );
        assert_eq!(normalize_model_id("gpt-5-2025-08-07"), "gpt-5");
        assert_eq!(normalize_model_id("models/Gemini-X-Preview"), "gemini-x");
        assert_eq!(normalize_model_id("gemini-2.5-pro"), "gemini-2-5-pro");
        assert_eq!(normalize_model_id("gemini-exp-1206"), "gemini");
        assert_eq!(normalize_model_id("Qwen2.5-Coder:7b"), "qwen2-5-coder-7b");
    }

    #[test]
    fn live_models_match_only_exactly() {
        let cat = embedded_benchlm_catalog();
        let first = &cat[0];
        let m = match_live_model(&format!("models/{}-preview", first.slug), "", &cat).unwrap();
        assert_eq!(m.slug, first.slug);
        let m = match_live_model("whatever", &first.name, &cat).unwrap();
        assert_eq!(m.slug, first.slug);
        // no fuzzy matching: a longer / different id must not match
        assert!(match_live_model(&format!("{}-mini", first.slug), "", &cat).is_none());
        assert!(match_live_model("", "", &cat).is_none());
    }

    #[test]
    fn unmatched_model_is_unrated_with_penalised_prior_and_no_invented_data() {
        let cat = embedded_benchlm_catalog();
        let matched = LiveModelSpec {
            slug: "live-a".into(),
            api_model_id: cat[0].slug.clone(),
            name: "x".into(),
            creator: "c".into(),
            engine_family: cat[0].engine_family,
            context_window_tokens: Some(123_000),
            is_local: false,
            supports_local_bridge: true,
        };
        let other = LiveModelSpec {
            slug: "live-b".into(),
            api_model_id: "totally-unknown".into(),
            name: "totally-unknown".into(),
            creator: "c".into(),
            engine_family: cat[0].engine_family,
            context_window_tokens: None,
            is_local: false,
            supports_local_bridge: true,
        };
        let out = build_routing_profiles(&[matched, other], &cat);
        assert_eq!(out[0].1.as_deref(), Some(cat[0].slug.as_str()));
        assert_eq!(out[0].0.slug, "live-a");
        assert_eq!(out[0].0.context_window_tokens, 123_000);
        assert_eq!(out[0].0.overall_score, cat[0].overall_score);
        let u = &out[1].0;
        assert_eq!(u.evidence, EvidenceConfidence::Unrated);
        assert!((u.overall_score - (cat[0].overall_score - UNRATED_PRIOR_DISCOUNT)).abs() < 1e-9);
        assert!(u.elo.is_none() && u.tokens_per_sec.is_none() && u.interval_90.is_none());
        assert!(u.categories.as_array().iter().all(Option::is_none));
        assert_eq!(u.prior_strength(), 2.0);
        assert_eq!(u.uncertainty_sigma(), 12.0);
        // unrated with no matched peers -> constant prior
        let lone = build_routing_profiles(&[out_spec()], &cat);
        assert_eq!(lone[0].0.overall_score, UNRATED_PRIOR);
    }

    fn out_spec() -> LiveModelSpec {
        LiveModelSpec {
            slug: "ollama-x".into(),
            api_model_id: "x:1b".into(),
            name: "x:1b".into(),
            creator: "Ollama".into(),
            engine_family: EngineId::LocalLlm,
            context_window_tokens: Some(8192),
            is_local: true,
            supports_local_bridge: true,
        }
    }
}
