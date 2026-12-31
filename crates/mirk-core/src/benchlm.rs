use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use crate::router::{
    EffortLevel, EngineId, ModelArchetype, RoutingMode, TaskCategory, TaskProfile,
};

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

/// BenchLM 90% confidence interval: supports both `[lower, upper]` arrays and `{ lower, upper, ... }`
/// objects returned by BenchAlign v6.0 (`GET https://benchlm.ai/api/data/leaderboard?limit=200`).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(untagged)]
pub enum BenchLmInterval90 {
    Pair([f64; 2]),
    Bounds { lower: f64, upper: f64 },
}

impl BenchLmInterval90 {
    pub fn into_tuple(self) -> (f64, f64) {
        match self {
            Self::Pair([lo, hi]) => (lo, hi),
            Self::Bounds { lower, upper } => (lower, upper),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchLmLeaderboardRow {
    pub rank: Option<usize>,
    pub model: String,
    pub creator: Option<String>,
    pub source_type: Option<String>,
    pub overall_score: f64,
    pub interval90: Option<BenchLmInterval90>,
    #[serde(default)]
    pub category_scores: CapabilityScores,
    pub input_price: Option<f64>,
    pub output_price: Option<f64>,
    pub context_window: Option<String>,
    pub tokens_per_sec: Option<f64>,
    pub elo: Option<f64>,
    #[serde(default, alias = "evidenceStatus")]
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
            interval_90: self.interval90.map(BenchLmInterval90::into_tuple),
            evidence,
            categories: self.category_scores,
            context_window_tokens,
            input_price_per_m: input_price,
            cached_input_price_per_m: 0.0,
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
        .with_cached_price()
    }
}

/// Words (English and Turkish) that raise the weight of the Math axis.
pub(crate) const MATH_AXIS_KEYWORDS: &[&str] = &[
    "math",
    "mathematics",
    "matemati",
    "formula",
    "formül",
    "algorithm",
    "algoritma",
    "bayesian",
    "matrix",
    "matris",
    "determinant",
    "knapsack",
    "optimiz",
    "calculus",
    "integral",
    "derivative",
    "türev",
    "equation",
    "denklem",
    "theorem",
    "teorem",
    "prove",
    "proof",
    "ispat",
    "kanıtla",
    "probability",
    "olasılı",
    "statistics",
    "istatisti",
    "geometry",
    "geometri",
    "algebra",
    "cebir",
    "polynomial",
    "polinom",
    "logarithm",
    "logaritma",
    "trigonometry",
    "trigonometri",
    "factorial",
    "faktöriyel",
    "diferansiyel",
    "permutation",
    "permütasyon",
    "asal sayı",
    "prime number",
];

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

    if task.is_multilingual {
        w[5] += 0.10;
    }
    if task.has_maths {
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
    #[serde(default = "crate::router::default_general_archetype")]
    pub archetype: ModelArchetype,
    /// What the model would be asked with.
    #[serde(default)]
    pub effort: Option<EffortLevel>,
    /// How good it is at this kind of work by its measurements alone, from 1 to 100.
    #[serde(default)]
    pub strength: Option<f64>,
    pub slug: String,
    pub name: String,
    pub creator: String,
    pub engine_family: EngineId,
    pub feasible: bool,
    #[serde(with = "crate::router::score_or_null")]
    pub utility: f64,
    pub benchlm_lcb_score: f64,
    pub blended_quality_q: f64,
    pub estimated_cost_usd: f64,
    pub estimated_latency_ms: f64,
    pub context_window_tokens: usize,
    pub value_champion_90pct: bool,
    pub evidence: EvidenceConfidence,
}

/// What a model charges for text that its provider keeps ready, in USD per million tokens. The price
/// lists of Anthropic, OpenAI and Google name it as a part of the input price (31 December 2026).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CachePrice {
    /// For reading it again.
    pub read: f64,
    /// For reading it for the first time and keeping it. Claude Code keeps it for an hour.
    pub write: f64,
}

impl CachePrice {
    fn of(slug: &str, api_id: &str, name: &str, input_price: f64) -> Self {
        let info = parse_model_lineage(slug, api_id, name);
        let from = |version: f64| info.generation.is_some_and(|own| own > version - 0.01);
        let (read, write) = match (info.vendor_stem.as_deref(), info.series_stem.as_deref()) {
            (Some("anthropic"), Some("fable" | "mythos")) if from(5.1) => (0.025, 2.0),
            (Some("anthropic"), Some("opus" | "sonnet")) if from(5.5) => (0.05, 2.0),
            (Some("anthropic"), _) => (0.1, 2.0),
            (Some("openai"), _) if from(6.1) => (0.05, 1.25),
            (Some("openai"), _) if from(5.6) => (0.1, 1.25),
            (Some("google"), _) if from(4.0) => (0.05, 1.0),
            _ => (0.1, 1.0),
        };
        Self {
            read: read * input_price,
            write: write * input_price,
        }
    }
}

impl BenchLmModelProfile {
    pub fn cache_price(&self) -> CachePrice {
        let input = self.input_price_per_m;
        CachePrice::of(&self.slug, &self.api_model_id, &self.name, input)
    }

    /// The price lists of others give no price for text that is read again, or a wrong one.
    pub fn with_cached_price(mut self) -> Self {
        self.cached_input_price_per_m = self.cache_price().read;
        self
    }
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

/// The normalised names of a catalogue, each with the place of its first entry.
struct CatalogIndex {
    /// Slug, API id and name of every entry: what the index was made from.
    entries: Vec<[String; 3]>,
    by_slug: HashMap<String, usize>,
    by_api_id: HashMap<String, usize>,
    by_name: HashMap<String, usize>,
}

impl CatalogIndex {
    /// The index of `catalog`, made once per catalogue: it takes far longer than a search in it.
    /// Two are kept, for the built-in and the downloaded one.
    fn of(catalog: &[BenchLmModelProfile]) -> Arc<Self> {
        const KEPT: usize = 2;
        static LAST: Mutex<Vec<Arc<CatalogIndex>>> = Mutex::new(Vec::new());
        let last = || LAST.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = last().iter().find(|index| index.is_of(catalog)) {
            return index.clone();
        }
        let index = Arc::new(Self::new(catalog));
        let mut last = last();
        last.insert(0, index.clone());
        last.truncate(KEPT);
        index
    }

    fn new(catalog: &[BenchLmModelProfile]) -> Self {
        let names = |name: fn(&BenchLmModelProfile) -> String| {
            let mut places = HashMap::new();
            for (place, entry) in catalog.iter().enumerate() {
                places.entry(name(entry)).or_insert(place);
            }
            places
        };
        Self {
            entries: catalog
                .iter()
                .map(|m| [m.slug.clone(), m.api_model_id.clone(), m.name.clone()])
                .collect(),
            by_slug: names(|m| normalize_model_id(&m.slug)),
            by_api_id: names(|m| normalize_model_id(&m.api_model_id)),
            by_name: names(|m| slugify_model_name(&m.name)),
        }
    }

    fn is_of(&self, catalog: &[BenchLmModelProfile]) -> bool {
        let same = |([slug, api_id, name], m): (&[String; 3], &BenchLmModelProfile)| {
            *slug == m.slug && *api_id == m.api_model_id && *name == m.name
        };
        self.entries.len() == catalog.len() && self.entries.iter().zip(catalog).all(same)
    }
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
    let tail_id = api_id
        .split_once('/')
        .map(|(_, tail)| normalize_model_id(tail))
        .filter(|t| !t.is_empty());
    let disp = slugify_model_name(display_name);
    if id.is_empty() {
        return None;
    }
    let index = CatalogIndex::of(catalog);
    let slug = |name: &str| index.by_slug.get(name);
    let api_id = |name: &str| index.by_api_id.get(name);
    let name = |name: &str| index.by_name.get(name);
    let place = slug(&id)
        .or_else(|| api_id(&id))
        .or_else(|| {
            let tail = tail_id.as_deref()?;
            // Whichever comes first in the catalogue.
            slug(tail).into_iter().chain(api_id(tail)).min()
        })
        .or_else(|| name(&id))
        .or_else(|| name(tail_id.as_deref()?))
        .or_else(|| name(&disp).filter(|_| !disp.is_empty()))?;
    catalog.get(*place)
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
        "kimi",
        "moonshot",
        "moonshotai",
        "minimax",
        "llama",
        "mistral",
        "codestral",
        "devstral",
        "pixtral",
        "yi",
        "glm",
        "zai",
        "phi",
        "command",
        "grok",
    ];
    const SERIES: &[&str] = &[
        "mythos", "fable", "opus", "sonnet", "haiku", "neon", "carbon", "hydrogen", "argon",
        "astra", "sol", "terra", "luna", "codex", "coder", "pro", "flash", "ultra", "max", "titan",
        "prism", "reasoner", "thinking", "qwq", "r1", "r2", "o1", "o3", "o4", "o5", "k2", "k3",
        "m2", "m3",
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

/// The model of the same series whose version is closest, with that version.
fn closest_relative<'a>(
    info: &ModelLineageInfo,
    engine_family: EngineId,
    others: impl Iterator<Item = &'a BenchLmModelProfile>,
) -> Option<(&'a BenchLmModelProfile, Option<f64>)> {
    let series = info.series_stem.as_deref()?;
    others
        .filter_map(|cand| {
            let c_info = parse_model_lineage(&cand.slug, &cand.api_model_id, &cand.name);
            if c_info.series_stem.as_deref() != Some(series) {
                return None;
            }
            let same_vendor = match (&info.vendor_stem, &c_info.vendor_stem) {
                (Some(a), Some(b)) => a == b,
                _ => cand.engine_family == engine_family,
            };
            if !same_vendor {
                return None;
            }
            let dist = match (info.generation, c_info.generation) {
                (Some(v_new), Some(v_anc)) => (v_new - v_anc).abs(),
                _ => 1.0,
            };
            Some((cand, c_info.generation, dist))
        })
        .min_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(cand, generation, _)| (cand, generation))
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
    let rated = reference_catalog
        .iter()
        .filter(|cand| cand.evidence != EvidenceConfidence::Unrated && cand.slug != model.slug);
    let (anc, anc_generation) = closest_relative(&info, model.engine_family, rated)?;
    let gen_delta = match (info.generation, anc_generation) {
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
    let matched = match_live_model(&spec.api_model_id, &spec.name, catalog);
    routing_profile(spec, matched, unrated_prior, unrated_prices)
}

fn routing_profile(
    spec: &LiveModelSpec,
    matched: Option<&BenchLmModelProfile>,
    unrated_prior: f64,
    unrated_prices: (f64, f64),
) -> BenchLmModelProfile {
    if let Some(m) = matched {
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
        return p.with_cached_price();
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
        cached_input_price_per_m: 0.0,
        output_price_per_m: out,
        elo: None,
        tokens_per_sec: None,
        benchmark_latency_sec: None,
        open_weight: spec.is_local,
        supports_local_bridge: spec.supports_local_bridge,
        status_current: true,
    }
    .with_cached_price()
}

/// Builds profiles for all `specs`, deriving the prior of unrated models per engine family:
/// median `overall_score` of the matched models of that family minus
/// [`UNRATED_PRIOR_DISCOUNT`] (or [`UNRATED_PRIOR`] if none matched). Their prices are those of the
/// version before them, else the median of the matched ones (or 3.0 / 15.0). Returns the profile and
/// the matched BenchLM slug, if any.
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
            let relative = || {
                let info = parse_model_lineage(&spec.slug, &spec.api_model_id, &spec.name);
                closest_relative(&info, spec.engine_family, catalog.iter())
            };
            let prices = match m.is_none().then(relative).flatten() {
                Some((like, _)) => (like.input_price_per_m, like.output_price_per_m),
                None => (median(ins).unwrap_or(3.0), median(outs).unwrap_or(15.0)),
            };
            (
                routing_profile(spec, *m, prior, prices),
                m.map(|p| p.slug.clone()),
            )
        })
        .collect()
}

/// Verified December 2026 BenchLM Leaderboard Catalog (`BenchAlign v6.0`, attributed to BenchLM.ai).
/// Used immediately offline and refreshed via `BenchLmSyncClient` from `https://benchlm.ai/api/data/leaderboard`.
pub fn embedded_benchlm_catalog() -> Vec<BenchLmModelProfile> {
    static CATALOG: std::sync::OnceLock<Vec<BenchLmModelProfile>> = std::sync::OnceLock::new();
    CATALOG.get_or_init(build_embedded_catalog).clone()
}

fn build_embedded_catalog() -> Vec<BenchLmModelProfile> {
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
            cached_input_price_per_m: 0.20,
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
            cached_input_price_per_m: 0.15,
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
            cached_input_price_per_m: 0.20,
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
            cached_input_price_per_m: 0.40,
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
            cached_input_price_per_m: 0.10,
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
            cached_input_price_per_m: 0.20,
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
            cached_input_price_per_m: 0.10,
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
            cached_input_price_per_m: 0.075,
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
            cached_input_price_per_m: 0.05,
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
        // Additional verified BenchAlign v6.0 entries (snapshot 2026-12-06, benchlm.ai)
        verified_bench_row(
            "gpt-6-astra",
            "gpt-6-astra",
            "GPT-6 Astra",
            "OpenAI",
            EngineId::Codex,
            83.7,
            (79.55, 87.79),
            EvidenceConfidence::Supported,
            [
                Some(87.2),
                Some(82.0),
                Some(87.6),
                Some(79.8),
                Some(80.1),
                Some(74.2),
                Some(78.7),
                Some(79.7),
            ],
            272_000,
            (10.0, 50.0),
            false,
        ),
        verified_bench_row(
            "gpt-6-1-sol",
            "gpt-6.1-sol",
            "GPT-6.1 Sol",
            "OpenAI",
            EngineId::Codex,
            80.9,
            (76.80, 85.00),
            EvidenceConfidence::Supported,
            [
                Some(83.9),
                Some(80.4),
                Some(82.5),
                Some(76.8),
                Some(78.7),
                Some(71.6),
                Some(73.9),
                Some(78.1),
            ],
            500_000,
            (2.0, 10.0),
            false,
        ),
        verified_bench_row(
            "gemini-4-argon",
            "gemini-4-argon",
            "Gemini 4 Argon",
            "Google",
            EngineId::Gemini,
            79.4,
            (75.35, 83.39),
            EvidenceConfidence::Supported,
            [
                Some(82.1),
                Some(78.8),
                Some(77.6),
                Some(73.5),
                Some(77.7),
                Some(72.4),
                Some(74.3),
                Some(74.6),
            ],
            1_000_000,
            (4.0, 20.0),
            false,
        ),
        verified_bench_row(
            "claude-fable-5-1",
            "claude-fable-5-1",
            "Claude Fable 5.1",
            "Anthropic",
            EngineId::ClaudeCode,
            78.7,
            (74.64, 82.76),
            EvidenceConfidence::Supported,
            [
                Some(80.6),
                Some(81.4),
                Some(75.0),
                Some(75.9),
                Some(77.3),
                Some(69.1),
                Some(73.4),
                Some(75.3),
            ],
            1_000_000,
            (10.0, 50.0),
            false,
        ),
        verified_bench_row(
            "muse-wonder-full",
            "muse-wonder-full",
            "Muse Wonder Full",
            "Meta",
            EngineId::Codex,
            77.3,
            (68.82, 85.78),
            EvidenceConfidence::Supported,
            [
                Some(78.0),
                Some(81.2),
                None,
                None,
                Some(73.3),
                None,
                None,
                None,
            ],
            256_000,
            (4.0, 20.0),
            false,
        ),
        verified_bench_row(
            "claude-opus-5",
            "claude-opus-5",
            "Claude Opus 5",
            "Anthropic",
            EngineId::ClaudeCode,
            75.1,
            (71.18, 79.10),
            EvidenceConfidence::Supported,
            [
                Some(75.9),
                Some(77.2),
                Some(74.7),
                Some(71.1),
                Some(70.6),
                Some(68.9),
                Some(72.6),
                Some(72.1),
            ],
            1_000_000,
            (5.0, 25.0),
            false,
        ),
        verified_bench_row(
            "claude-fable-5",
            "claude-fable-5",
            "Claude Fable 5",
            "Anthropic",
            EngineId::ClaudeCode,
            74.8,
            (70.74, 78.86),
            EvidenceConfidence::Supported,
            [
                Some(72.1),
                Some(77.9),
                Some(70.9),
                Some(70.1),
                Some(77.0),
                None,
                Some(70.8),
                Some(72.2),
            ],
            1_000_000,
            (10.0, 50.0),
            false,
        ),
        verified_bench_row(
            "gpt-6-sol",
            "gpt-6-sol",
            "GPT-6 Sol",
            "OpenAI",
            EngineId::Codex,
            73.6,
            (69.49, 77.65),
            EvidenceConfidence::Supported,
            [
                Some(76.2),
                Some(74.4),
                Some(73.3),
                Some(72.7),
                Some(72.2),
                Some(68.3),
                Some(68.2),
                Some(73.3),
            ],
            272_000,
            (2.0, 10.0),
            false,
        ),
        verified_bench_row(
            "gpt-5-6-sol",
            "gpt-5.6-sol",
            "GPT-5.6 Sol",
            "OpenAI",
            EngineId::Codex,
            73.3,
            (69.26, 77.28),
            EvidenceConfidence::Supported,
            [
                Some(72.8),
                Some(74.1),
                Some(73.0),
                Some(70.7),
                Some(71.9),
                Some(68.0),
                Some(67.0),
                Some(71.8),
            ],
            272_000,
            (5.0, 30.0),
            false,
        ),
        verified_bench_row(
            "step-5",
            "step-5",
            "Step 5",
            "StepFun",
            EngineId::Codex,
            72.4,
            (59.94, 84.82),
            EvidenceConfidence::Estimated,
            [Some(72.5), Some(76.3), None, None, None, None, None, None],
            256_000,
            (1.0, 2.7),
            false,
        ),
        verified_bench_row(
            "muse-wonder",
            "muse-wonder",
            "Muse Wonder",
            "Meta",
            EngineId::Codex,
            71.2,
            (66.62, 75.80),
            EvidenceConfidence::Supported,
            [
                Some(70.3),
                Some(73.1),
                Some(70.9),
                Some(65.8),
                Some(67.2),
                None,
                Some(68.2),
                None,
            ],
            256_000,
            (4.0, 20.0),
            false,
        ),
        verified_bench_row(
            "gpt-5-5-pro",
            "gpt-5.5-pro",
            "GPT-5.5 Pro",
            "OpenAI",
            EngineId::Codex,
            70.2,
            (60.28, 80.10),
            EvidenceConfidence::Supported,
            [
                Some(68.2),
                None,
                Some(75.1),
                Some(67.3),
                Some(68.7),
                None,
                Some(66.0),
                Some(71.3),
            ],
            272_000,
            (30.0, 180.0),
            false,
        ),
        verified_bench_row(
            "qwen4-max",
            "qwen4-max",
            "Qwen4 Max",
            "Alibaba",
            EngineId::Codex,
            70.0,
            (65.09, 74.97),
            EvidenceConfidence::Supported,
            [
                Some(72.8),
                Some(72.7),
                Some(64.2),
                Some(72.2),
                Some(65.4),
                None,
                Some(67.2),
                Some(66.7),
            ],
            1_000_000,
            (1.5, 4.5),
            false,
        ),
        verified_bench_row(
            "kimi-k3-1-pro",
            "kimi-k3.1-pro",
            "Kimi K3.1 Pro",
            "Moonshot AI",
            EngineId::Codex,
            69.6,
            (64.78, 74.46),
            EvidenceConfidence::Supported,
            [
                Some(71.6),
                Some(73.0),
                Some(66.1),
                Some(70.3),
                Some(66.5),
                None,
                Some(64.0),
                None,
            ],
            256_000,
            (2.0, 10.0),
            true,
        ),
        verified_bench_row(
            "gpt-5-5",
            "gpt-5.5",
            "GPT-5.5",
            "OpenAI",
            EngineId::Codex,
            69.1,
            (65.03, 73.13),
            EvidenceConfidence::Supported,
            [
                Some(67.2),
                Some(64.5),
                Some(72.8),
                Some(66.7),
                Some(68.4),
                None,
                Some(65.8),
                Some(68.8),
            ],
            272_000,
            (5.0, 30.0),
            false,
        ),
        verified_bench_row(
            "hy4",
            "hy4",
            "Hy4",
            "Tencent",
            EngineId::Codex,
            68.4,
            (54.40, 82.40),
            EvidenceConfidence::Estimated,
            [
                Some(72.6),
                None,
                Some(66.4),
                Some(67.8),
                None,
                None,
                Some(67.2),
                None,
            ],
            256_000,
            (0.834, 2.501),
            false,
        ),
        verified_bench_row(
            "gpt-5-4-pro",
            "gpt-5.4-pro",
            "GPT-5.4 Pro",
            "OpenAI",
            EngineId::Codex,
            68.3,
            (58.89, 77.65),
            EvidenceConfidence::Supported,
            [
                Some(68.0),
                None,
                Some(72.8),
                None,
                Some(65.5),
                None,
                None,
                Some(68.4),
            ],
            272_000,
            (30.0, 180.0),
            false,
        ),
        verified_bench_row(
            "gemini-3-8-flash",
            "gemini-3.8-flash",
            "Gemini 3.8 Flash",
            "Google",
            EngineId::Gemini,
            68.0,
            (64.03, 72.01),
            EvidenceConfidence::Supported,
            [
                Some(66.1),
                Some(65.6),
                Some(69.4),
                Some(65.9),
                Some(71.6),
                Some(66.2),
                Some(65.7),
                Some(64.3),
            ],
            1_048_576,
            (0.75, 3.75),
            false,
        ),
        verified_bench_row(
            "minimax-m3-1-flash",
            "minimax-m3.1-flash",
            "MiniMax M3.1 Flash",
            "MiniMax",
            EngineId::Codex,
            67.3,
            (58.45, 76.05),
            EvidenceConfidence::Supported,
            [
                Some(63.6),
                Some(77.7),
                Some(61.5),
                Some(62.4),
                Some(62.1),
                None,
                None,
                None,
            ],
            1_000_000,
            (0.15, 0.60),
            true,
        ),
        verified_bench_row(
            "gemini-3-7-flash",
            "gemini-3.7-flash",
            "Gemini 3.7 Flash",
            "Google",
            EngineId::Gemini,
            66.7,
            (62.75, 70.63),
            EvidenceConfidence::Supported,
            [
                Some(63.6),
                Some(65.3),
                Some(67.1),
                Some(65.6),
                Some(69.7),
                Some(64.8),
                Some(62.5),
                Some(64.1),
            ],
            1_048_576,
            (0.75, 3.75),
            false,
        ),
        verified_bench_row(
            "claude-opus-4-8",
            "claude-opus-4-8",
            "Claude Opus 4.8",
            "Anthropic",
            EngineId::ClaudeCode,
            66.7,
            (62.68, 70.66),
            EvidenceConfidence::Supported,
            [
                Some(65.9),
                Some(69.7),
                Some(66.3),
                Some(60.5),
                Some(60.3),
                Some(64.2),
                Some(64.0),
                Some(65.4),
            ],
            1_000_000,
            (5.0, 25.0),
            false,
        ),
        verified_bench_row(
            "gpt-5-6-terra",
            "gpt-5.6-terra",
            "GPT-5.6 Terra",
            "OpenAI",
            EngineId::Codex,
            66.1,
            (61.99, 70.23),
            EvidenceConfidence::Supported,
            [
                Some(65.8),
                Some(69.1),
                Some(63.4),
                Some(65.5),
                Some(62.3),
                Some(62.0),
                Some(61.2),
                Some(65.5),
            ],
            272_000,
            (2.0, 12.0),
            false,
        ),
        verified_bench_row(
            "grok-4-6",
            "grok-4.6",
            "Grok 4.6",
            "xAI",
            EngineId::Codex,
            65.2,
            (61.30, 69.18),
            EvidenceConfidence::Supported,
            [
                Some(65.9),
                Some(67.3),
                Some(62.9),
                Some(67.5),
                Some(62.9),
                None,
                Some(61.7),
                Some(62.6),
            ],
            256_000,
            (2.0, 6.0),
            false,
        ),
        verified_bench_row(
            "kimi-k3",
            "kimi-k3",
            "Kimi K3",
            "Moonshot AI",
            EngineId::Codex,
            65.2,
            (60.86, 69.48),
            EvidenceConfidence::Supported,
            [
                Some(65.6),
                Some(64.7),
                Some(61.8),
                Some(64.8),
                Some(66.2),
                None,
                Some(63.7),
                Some(59.1),
            ],
            256_000,
            (3.0, 15.0),
            true,
        ),
        verified_bench_row(
            "claude-haiku-5-5",
            "claude-haiku-5-5",
            "Claude Haiku 5.5",
            "Anthropic",
            EngineId::ClaudeCode,
            63.8,
            (59.75, 67.87),
            EvidenceConfidence::Supported,
            [
                Some(68.4),
                Some(68.6),
                Some(62.7),
                Some(64.5),
                Some(50.4),
                Some(56.3),
                Some(58.5),
                Some(62.2),
            ],
            1_000_000,
            (0.10, 0.50),
            false,
        ),
        verified_bench_row(
            "glm-5-4",
            "glm-5.4",
            "GLM-5.4",
            "Z.AI",
            EngineId::Codex,
            63.5,
            (55.68, 71.40),
            EvidenceConfidence::Supported,
            [
                Some(63.0),
                None,
                Some(65.9),
                Some(67.6),
                None,
                None,
                None,
                Some(61.3),
            ],
            200_000,
            (1.4, 4.4),
            false,
        ),
        verified_bench_row(
            "claude-opus-4-7",
            "claude-opus-4-7",
            "Claude Opus 4.7",
            "Anthropic",
            EngineId::ClaudeCode,
            63.2,
            (59.15, 67.29),
            EvidenceConfidence::Supported,
            [
                Some(61.9),
                Some(65.3),
                Some(61.1),
                Some(57.0),
                Some(59.4),
                None,
                Some(61.6),
                Some(61.3),
            ],
            1_000_000,
            (5.0, 25.0),
            false,
        ),
        verified_bench_row(
            "gpt-5-4",
            "gpt-5.4",
            "GPT-5.4",
            "OpenAI",
            EngineId::Codex,
            63.0,
            (58.84, 67.18),
            EvidenceConfidence::Supported,
            [
                Some(62.6),
                Some(60.6),
                Some(65.3),
                Some(59.7),
                Some(59.6),
                None,
                Some(60.3),
                Some(63.1),
            ],
            272_000,
            (2.5, 15.0),
            false,
        ),
        verified_bench_row(
            "deepseek-v4-pro",
            "deepseek-v4-pro",
            "DeepSeek V4 Pro",
            "DeepSeek",
            EngineId::Codex,
            61.7,
            (57.33, 66.15),
            EvidenceConfidence::Supported,
            [
                Some(60.1),
                Some(60.1),
                Some(64.6),
                Some(61.0),
                Some(59.9),
                Some(57.2),
                Some(56.7),
                Some(59.3),
            ],
            1_000_000,
            (1.32, 3.96),
            true,
        ),
        verified_bench_row(
            "claude-sonnet-5",
            "claude-sonnet-5",
            "Claude Sonnet 5",
            "Anthropic",
            EngineId::ClaudeCode,
            61.3,
            (57.17, 65.35),
            EvidenceConfidence::Supported,
            [
                Some(61.1),
                Some(62.7),
                Some(62.5),
                Some(60.3),
                Some(54.0),
                Some(58.7),
                Some(58.1),
                Some(59.1),
            ],
            1_000_000,
            (2.0, 10.0),
            false,
        ),
        verified_bench_row(
            "gpt-6-luna",
            "gpt-6-luna",
            "GPT-6 Luna",
            "OpenAI",
            EngineId::Codex,
            61.2,
            (57.08, 65.38),
            EvidenceConfidence::Supported,
            [
                Some(63.5),
                Some(61.6),
                Some(56.7),
                Some(64.5),
                Some(62.9),
                Some(58.6),
                Some(57.2),
                Some(61.5),
            ],
            272_000,
            (0.10, 0.50),
            false,
        ),
        verified_bench_row(
            "gemini-3-1-pro",
            "gemini-3.1-pro-preview",
            "Gemini 3.1 Pro",
            "Google",
            EngineId::Gemini,
            61.0,
            (56.98, 65.10),
            EvidenceConfidence::Supported,
            [
                Some(57.6),
                Some(55.7),
                Some(62.9),
                Some(62.3),
                Some(69.0),
                None,
                Some(55.9),
                Some(58.2),
            ],
            1_048_576,
            (2.0, 12.0),
            false,
        ),
        verified_bench_row(
            "gpt-5-6-luna",
            "gpt-5.6-luna",
            "GPT-5.6 Luna",
            "OpenAI",
            EngineId::Codex,
            60.6,
            (56.50, 64.64),
            EvidenceConfidence::Supported,
            [
                Some(62.0),
                Some(61.3),
                Some(56.4),
                Some(62.8),
                Some(56.6),
                Some(51.8),
                Some(54.8),
                Some(58.2),
            ],
            272_000,
            (0.20, 1.20),
            false,
        ),
        verified_bench_row(
            "claude-opus-4-6",
            "claude-opus-4-6",
            "Claude Opus 4.6",
            "Anthropic",
            EngineId::ClaudeCode,
            59.9,
            (55.85, 64.01),
            EvidenceConfidence::Supported,
            [
                Some(59.0),
                Some(60.8),
                Some(55.1),
                Some(55.0),
                Some(59.2),
                None,
                Some(56.9),
                Some(57.7),
            ],
            1_000_000,
            (5.0, 25.0),
            false,
        ),
        verified_bench_row(
            "gpt-5-3-codex",
            "gpt-5.3-codex",
            "GPT-5.3 Codex",
            "OpenAI",
            EngineId::Codex,
            57.2,
            (47.22, 67.24),
            EvidenceConfidence::Supported,
            [
                Some(58.7),
                Some(59.7),
                None,
                None,
                None,
                None,
                Some(52.2),
                None,
            ],
            272_000,
            (1.75, 14.0),
            false,
        ),
        verified_bench_row(
            "claude-opus-4-5",
            "claude-opus-4-5",
            "Claude Opus 4.5",
            "Anthropic",
            EngineId::ClaudeCode,
            54.3,
            (50.08, 58.52),
            EvidenceConfidence::Supported,
            [
                Some(56.0),
                Some(52.8),
                Some(49.8),
                Some(52.9),
                Some(57.3),
                Some(57.1),
                Some(51.2),
                Some(49.8),
            ],
            200_000,
            (5.0, 25.0),
            false,
        ),
        verified_bench_row(
            "claude-sonnet-4-6",
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            "Anthropic",
            EngineId::ClaudeCode,
            54.0,
            (49.59, 58.43),
            EvidenceConfidence::Supported,
            [
                Some(53.0),
                Some(52.4),
                Some(52.7),
                Some(49.0),
                Some(52.8),
                None,
                Some(52.5),
                Some(49.8),
            ],
            1_000_000,
            (3.0, 15.0),
            false,
        ),
        verified_bench_row(
            "claude-sonnet-4-5",
            "claude-sonnet-4-5",
            "Claude Sonnet 4.5",
            "Anthropic",
            EngineId::ClaudeCode,
            46.9,
            (42.02, 51.82),
            EvidenceConfidence::Supported,
            [
                Some(48.4),
                Some(46.1),
                Some(45.1),
                Some(42.5),
                Some(45.2),
                None,
                Some(45.7),
                Some(41.4),
            ],
            200_000,
            (3.0, 15.0),
            false,
        ),
        verified_bench_row(
            "gemini-2-5-pro",
            "gemini-2.5-pro",
            "Gemini 2.5 Pro",
            "Google",
            EngineId::Gemini,
            45.1,
            (37.91, 52.29),
            EvidenceConfidence::Supported,
            [
                Some(45.3),
                Some(43.3),
                Some(41.8),
                Some(54.4),
                Some(41.5),
                Some(46.6),
                Some(41.5),
                Some(39.9),
            ],
            1_048_576,
            (1.25, 10.0),
            false,
        ),
        verified_bench_row(
            "claude-4-1-opus",
            "claude-opus-4-1",
            "Claude 4.1 Opus",
            "Anthropic",
            EngineId::ClaudeCode,
            44.2,
            (30.23, 58.09),
            EvidenceConfidence::Estimated,
            [
                Some(45.5),
                None,
                Some(42.1),
                None,
                None,
                None,
                Some(45.3),
                None,
            ],
            200_000,
            (15.0, 75.0),
            false,
        ),
        verified_bench_row(
            "claude-4-sonnet",
            "claude-sonnet-4-0",
            "Claude 4 Sonnet",
            "Anthropic",
            EngineId::ClaudeCode,
            42.2,
            (33.61, 50.83),
            EvidenceConfidence::Supported,
            [
                Some(42.8),
                Some(42.3),
                Some(40.1),
                None,
                None,
                None,
                Some(41.0),
                Some(39.8),
            ],
            200_000,
            (3.0, 15.0),
            false,
        ),
        verified_bench_row(
            "gpt-oss-120b",
            "gpt-oss-120b",
            "GPT-OSS 120B",
            "OpenAI",
            EngineId::Codex,
            36.8,
            (31.50, 42.14),
            EvidenceConfidence::Supported,
            [
                Some(30.4),
                Some(40.1),
                Some(37.9),
                None,
                Some(36.8),
                Some(37.0),
                Some(32.6),
                Some(35.3),
            ],
            128_000,
            (0.0, 0.0),
            true,
        ),
        verified_bench_row(
            "claude-haiku-4-5",
            "claude-haiku-4-5",
            "Claude Haiku 4.5",
            "Anthropic",
            EngineId::ClaudeCode,
            34.4,
            (27.64, 41.14),
            EvidenceConfidence::Supported,
            [
                Some(32.1),
                Some(31.6),
                Some(37.2),
                Some(41.7),
                None,
                None,
                Some(35.4),
                None,
            ],
            200_000,
            (1.0, 5.0),
            false,
        ),
    ]
}

#[allow(clippy::too_many_arguments)]
fn verified_bench_row(
    slug: &str,
    api_id: &str,
    name: &str,
    creator: &str,
    engine_family: EngineId,
    overall_score: f64,
    interval_90: (f64, f64),
    evidence: EvidenceConfidence,
    axes: [Option<f64>; 8],
    context_window_tokens: usize,
    prices: (f64, f64),
    open_weight: bool,
) -> BenchLmModelProfile {
    BenchLmModelProfile {
        slug: slug.to_string(),
        name: name.to_string(),
        creator: creator.to_string(),
        engine_family,
        api_model_id: api_id.to_string(),
        overall_score,
        interval_90: Some(interval_90),
        evidence,
        categories: CapabilityScores {
            agentic: axes[0],
            coding: axes[1],
            reasoning: axes[2],
            multimodal_grounded: axes[3],
            knowledge: axes[4],
            multilingual: axes[5],
            instruction_following: axes[6],
            math: axes[7],
        },
        context_window_tokens,
        input_price_per_m: prices.0,
        cached_input_price_per_m: 0.0,
        output_price_per_m: prices.1,
        elo: None,
        tokens_per_sec: None,
        benchmark_latency_sec: None,
        open_weight,
        supports_local_bridge: matches!(
            engine_family,
            EngineId::ClaudeCode | EngineId::Codex | EngineId::LocalLlm
        ),
        status_current: true,
    }
    .with_cached_price()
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

    #[test]
    fn parse_model_lineage_recognizes_claude_mythos_series() {
        let info = parse_model_lineage(
            "claude-mythos-5-2",
            "claude-mythos-5-2",
            "Claude Mythos 5.2",
        );
        assert_eq!(info.vendor_stem.as_deref(), Some("anthropic"));
        assert_eq!(info.series_stem.as_deref(), Some("mythos"));
        assert_eq!(info.generation, Some(5.2));
    }
}
