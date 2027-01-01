use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::benchlm::{
    compute_benchlm_capability_score, embedded_benchlm_catalog, infer_lineage_capability_prior,
    parse_model_lineage, BenchLmModelProfile, CapabilityScores, EvidenceConfidence,
    RankedModelCandidate, MATH_AXIS_KEYWORDS,
};
use crate::comments::{is_comments, own_words};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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

    /// The opposite of [`Self::label`].
    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.label().eq_ignore_ascii_case(label.trim()))
    }

    /// The next higher level, for work that did not succeed with this one.
    pub fn one_up(self) -> Self {
        let higher = Self::ALL.into_iter().find(|level| *level > self);
        higher.unwrap_or(self)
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
    Algorithms,
    ComplexCode,
    FastEdit,
    Debugging,
    LogAnalysis,
    SecurityAudit,
    Boilerplate,
    DevOpsNetwork,
    FrontendUi,
    GraphicsVisual,
}

impl TaskCategory {
    pub const ALL: [Self; 11] = [
        Self::Architecture,
        Self::Algorithms,
        Self::ComplexCode,
        Self::FastEdit,
        Self::Debugging,
        Self::LogAnalysis,
        Self::SecurityAudit,
        Self::Boilerplate,
        Self::DevOpsNetwork,
        Self::FrontendUi,
        Self::GraphicsVisual,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Architecture => "Architecture",
            Self::Algorithms => "Algorithms & Optimization",
            Self::ComplexCode => "Complex Software",
            Self::FastEdit => "Simple Coding",
            Self::Debugging => "Debugging",
            Self::LogAnalysis => "Log Analysis",
            Self::SecurityAudit => "Security Scan & Fix",
            Self::Boilerplate => "Boilerplate & Quick Edit",
            Self::DevOpsNetwork => "DevOps & Network",
            Self::FrontendUi => "Frontend & UI",
            Self::GraphicsVisual => "Graphics & Visual Drawing",
        }
    }
}

/// Functional specialization tier inferred from a model's canonical family/name so the background
/// Auto-Router can match tasks to specialists (e.g. Sonnet for everyday coding, Gemini Neon for
/// graphics/drawing, Opus for security, Opus/Carbon for algorithms, and Fable reserved as Judge)
/// while degrading cleanly whenever any of those models are absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelArchetype {
    /// Dedicated judge / advisor tier (e.g. Claude Fable): reserved for read-only Arbiter review
    /// rather than primary code writing whenever another worker model is available.
    ArbiterJudge,
    /// Frontier deep-reasoning, security & algorithmic specialists (e.g. Claude Opus, Gemini Carbon, GPT Astra, o3, R1).
    FrontierReasoning,
    /// Visual, drawing, SVG/Canvas, spatial & multimodal specialists (e.g. Gemini Neon).
    VisualMultimodal,
    /// Everyday software engineering & clean fast coding (e.g. Claude Sonnet, GPT Sol/Terra, Codex, Gemini Pro, Qwen Coder).
    BalancedCoder,
    /// High-speed lightweight tier (e.g. Haiku, Gemini Hydrogen/Flash, mini/lite).
    FastLightweight,
    /// Unclassified / custom model: routed purely by BenchLM evidence or neutral prior.
    General,
}

impl ModelArchetype {
    pub fn label(self) -> &'static str {
        match self {
            Self::ArbiterJudge => "Judge",
            Self::FrontierReasoning => "Deep Reasoning & Security",
            Self::VisualMultimodal => "Graphics & Visual",
            Self::BalancedCoder => "Everyday Coding",
            Self::FastLightweight => "Fast & Lightweight",
            Self::General => "General",
        }
    }
}

/// Controls when Mirk invokes a secondary read-only LLM Judge (`Hakem`) after the primary worker finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ArbiterMode {
    /// Smart default: invokes the LLM Judge on security audits, algorithms, architecture,
    /// high-complexity code, or whenever the worker modified files (`git diff` present), unless
    /// tests prove a small change (see [`TokenSaver::next_check`](crate::TokenSaver::next_check)).
    #[default]
    Auto,
    /// Invokes the read-only LLM Judge on every turn whenever a judge model is connected.
    Always,
    /// Skips the secondary LLM call; uses only the zero-token deterministic `MirkArbiter`.
    Off,
}

/// Workspace permission policy controlling automatic file-operation & tool execution grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Studio default: automatically grants all workspace file read/create/edit/overwrite/delete
    /// and local build/test operations across SDKs & APIs; only gates external/catastrophic ops
    /// (`git push`, `DROP DATABASE`, production deploys, `sudo`, `mkfs`, pipe-to-shell).
    AutoEdit,
    /// Like `AutoEdit`, and the tool itself checks each command that would need an approval: what it
    /// takes for harmless runs without a question. A tool without such a check works as in `AutoEdit`.
    Auto,
    /// Full unattended execution: bypasses all approval gates for both file and shell/git operations.
    FullAuto,
    /// Strict human gate: requires explicit approval on every `APPROVAL_KEYWORDS` match.
    #[default]
    Ask,
}

/// Selected read-only Judge (`Hakem`) model paired alongside the primary worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbiterCandidate {
    pub slug: String,
    pub name: String,
    pub creator: String,
    pub engine_family: EngineId,
    pub archetype: ModelArchetype,
    /// `true` when `ArbiterMode::Auto` will invoke this judge even before seeing a `git diff`
    /// (e.g. security, algorithms, architecture, or high-complexity code).
    pub will_invoke_on_prompt: bool,
    pub role_reason: String,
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
                // An infinite or NaN weight would turn every utility into NaN.
                let clean = |w: f64| if w.is_finite() { w.max(0.0) } else { 0.0 };
                let (a, b, c, d) = (clean(w1), clean(w2), clean(w3), clean(w4));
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
    /// The work was done before, and a check or the person says that it is not right.
    #[serde(default)]
    pub is_second_try: bool,
    /// Known of the text, because it is asked for every model: whether it has letters of a language
    /// other than English, and whether it is about maths.
    #[serde(default)]
    pub is_multilingual: bool,
    #[serde(default)]
    pub has_maths: bool,
}

/// Serde adapter for maps with non-string (tuple) keys: JSON object keys must be strings, so such
/// maps are (de)serialized as a list of `[key, value]` pairs instead.
pub mod tuple_map {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::HashMap;
    use std::hash::Hash;

    pub fn serialize<K, V, S>(map: &HashMap<K, V>, ser: S) -> Result<S::Ok, S::Error>
    where
        K: Serialize + Eq + Hash,
        V: Serialize,
        S: Serializer,
    {
        ser.collect_seq(map.iter())
    }

    pub fn deserialize<'de, K, V, D>(de: D) -> Result<HashMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let pairs: Vec<(K, V)> = Vec::deserialize(de)?;
        Ok(pairs.into_iter().collect())
    }
}

/// Serde adapter for scores that may be `-inf` (an infeasible candidate). JSON has no infinity:
/// `serde_json` writes `null`, which a plain `f64` cannot read back.
pub mod score_or_null {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(value: &f64, ser: S) -> Result<S::Ok, S::Error> {
        value.is_finite().then_some(*value).serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<f64, D::Error> {
        Ok(Option::<f64>::deserialize(de)?.unwrap_or(f64::NEG_INFINITY))
    }
}

/// Total-order descending comparison; NaN sorts last (worst) so it can never win a ranking.
pub(crate) fn cmp_desc(a: f64, b: f64) -> std::cmp::Ordering {
    let key = |x: f64| if x.is_nan() { f64::NEG_INFINITY } else { x };
    key(b).total_cmp(&key(a))
}

/// Total-order ascending comparison; NaN sorts last (worst).
pub(crate) fn cmp_asc(a: f64, b: f64) -> std::cmp::Ordering {
    let key = |x: f64| if x.is_nan() { f64::INFINITY } else { x };
    key(a).total_cmp(&key(b))
}

/// Total-order comparator for `Iterator::max_by`; NaN maps to `NEG_INFINITY` so it can never win.
pub(crate) fn cmp_max_score(a: f64, b: f64) -> std::cmp::Ordering {
    let key = |x: f64| if x.is_nan() { f64::NEG_INFINITY } else { x };
    key(a).total_cmp(&key(b))
}

/// Keywords (ASCII) that are matched as a word *prefix* because the source language (Turkish)
/// is agglutinative: `hata` must match `hatası`, `analiz` must match `analizi`.
const PREFIX_MATCH_STEMS: &[&str] = &[
    "mimari",
    "dosya",
    "hata",
    "selam",
    "merhaba",
    "nedir",
    "analiz",
    "canliya",
    "algoritma",
    "grafik",
    "cizim",
    "guvenlik",
    "zafiyet",
    "tarama",
    "optimiz",
    "basit",
    "kucuk",
    "sema",
    "diyagram",
    "animasyon",
    "matemati",
    "integral",
    "ispat",
    "teorem",
    "denklem",
    "olasili",
    "geometri",
    "cebir",
    "istatisti",
    "matris",
    "polinom",
    "logaritma",
    "trigonometri",
    "determinant",
    "sorun",
];

/// Inflections accepted after an English keyword (`fix` -> `fixed`, `log` -> `logging`).
const ENGLISH_SUFFIXES: [&str; 11] = [
    "s", "es", "ed", "d", "ing", "er", "ers", "ment", "ments", "ging", "gy",
];

/// Lower-cases text and folds Turkish letters to ASCII, so `SİL`, `Sil` and `sil`, or `GÜVENLİK`,
/// `güvenlik` and `guvenlik`, are the same word. Plain `to_lowercase` is not enough: it turns `İ`
/// into `i` plus a combining dot (which splits the word) and the Turkish capital `I` into `i`.
pub(crate) fn fold_text(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| match c {
            'ı' | 'î' => 'i',
            'ş' => 's',
            'ğ' => 'g',
            'ü' | 'û' => 'u',
            'ö' => 'o',
            'ç' => 'c',
            'â' => 'a',
            other => other,
        })
        .collect()
}

/// Splits folded text (see [`fold_text`]) into alphanumeric words (punctuation, `-`, `_`, `/` act as separators).
pub(crate) fn tokenize_words(lower: &str) -> Vec<&str> {
    lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect()
}

/// One word to look for. Made once for a whole text, which can have tens of thousands of words.
struct Keyword<'a> {
    folded: Cow<'a, str>,
    /// Whatever follows it belongs to the same word.
    is_stem: bool,
}

impl<'a> Keyword<'a> {
    fn new(kw: &'a str) -> Self {
        Self {
            is_stem: !kw.is_ascii() || PREFIX_MATCH_STEMS.contains(&kw),
            folded: if kw.is_ascii() {
                Cow::Borrowed(kw)
            } else {
                Cow::Owned(fold_text(kw))
            },
        }
    }

    /// `word` must already be folded.
    fn fits(&self, word: &str) -> bool {
        match word.strip_prefix(self.folded.as_ref()) {
            Some("") => true,
            Some(_) if self.is_stem => true,
            // A bare `d` suffix only inflects words ending in `e` (`migrate` -> `migrated`, never `ui` -> `uid`).
            Some("d") => self.folded.ends_with('e'),
            Some(rest) => ENGLISH_SUFFIXES.contains(&rest),
            None => false,
        }
    }
}

/// Word-boundary keyword / phrase matcher (`"git push"` matches `git   push` but `"ui"` never
/// matches inside `build`). A phrase matches when its parts match consecutive words.
pub(crate) fn has_keyword(words: &[&str], kw: &str) -> bool {
    let parts: Vec<Keyword> = kw.split_whitespace().map(Keyword::new).collect();
    if parts.is_empty() {
        return false;
    }
    words
        .windows(parts.len())
        .any(|win| win.iter().zip(&parts).all(|(word, part)| part.fits(word)))
}

fn count_keywords(words: &[&str], kws: &[&str]) -> usize {
    kws.iter().filter(|k| has_keyword(words, k)).count()
}

const LOCAL_ACCESS_KEYWORDS: [&str; 18] = [
    "edit",
    "modify",
    "refactor",
    "write file",
    "create file",
    "terminal",
    "cargo",
    "npm",
    "pytest",
    "git",
    "build",
    "compile",
    "run test",
    "düzenle",
    "dosya",
    "klasör",
    "çalıştır",
    "patch",
];

/// Destructive / irreversible / outward-facing operations that must pass the human gate.
const APPROVAL_KEYWORDS: [&str; 35] = [
    "git push",
    "git reset",
    "git clean",
    "git rebase",
    "git filter",
    "rm",
    "rmdir",
    "unlink",
    "shred",
    "drop table",
    "drop database",
    "drop schema",
    "drop index",
    "truncate",
    "delete",
    "deploy",
    "publish",
    "release",
    "production",
    "prod",
    "force",
    "no verify",
    "sudo",
    "chmod",
    "chown",
    "mkfs",
    "migrate",
    "overwrite",
    "wipe",
    "canlıya",
    "prodüksiyon",
    "sil",
    "silin",
    "silip",
    "yayınla",
];

/// External / irreversible system-level operations that still prompt in `PermissionMode::AutoEdit`
/// (workspace file creations, edits, overwrites, deletions, and local builds/tests never prompt in `AutoEdit`).
const CATASTROPHIC_APPROVAL_KEYWORDS: [&str; 17] = [
    "git push",
    "git reset",
    "git filter",
    "drop table",
    "drop database",
    "drop schema",
    "drop index",
    "truncate",
    "deploy",
    "production",
    "canlıya",
    "prodüksiyon",
    "sudo",
    "mkfs",
    "shred",
    "wipe",
    "no verify",
];

fn has_shell_pipe_or_raw_device_write(lower: &str) -> bool {
    let pipes_to_shell = lower.split('|').skip(1).any(|seg| {
        let first = seg
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == ';' || c == '&')
            .next()
            .unwrap_or("");
        matches!(
            first,
            "sh" | "bash" | "zsh" | "sudo" | "python" | "python3" | "perl"
        )
    });
    pipes_to_shell || lower.contains("of=/dev/") || lower.contains("> /dev/sd")
}

fn needs_human_approval(lower: &str, words: &[&str]) -> bool {
    if count_keywords(words, &APPROVAL_KEYWORDS) > 0 {
        return true;
    }
    has_shell_pipe_or_raw_device_write(lower)
}

/// Evaluates whether `prompt` requires pausing in `WAITING_APPROVAL` under the active [`PermissionMode`].
pub fn requires_approval_for_mode(prompt: &str, mode: PermissionMode) -> bool {
    let prompt: &str = &own_words(prompt);
    match mode {
        PermissionMode::FullAuto => false,
        PermissionMode::Ask => {
            let lower = fold_text(prompt);
            let words = tokenize_words(&lower);
            needs_human_approval(&lower, &words)
        }
        PermissionMode::AutoEdit | PermissionMode::Auto => {
            let lower = fold_text(prompt);
            let words = tokenize_words(&lower);
            count_keywords(&words, &CATASTROPHIC_APPROVAL_KEYWORDS) > 0
                || has_shell_pipe_or_raw_device_write(&lower)
        }
    }
}

/// Words that ask for something to be made, changed or run (after [`fold_text`]).
const CHANGE_REQUEST_KEYWORDS: &[&str] = &[
    "edit",
    "fix",
    "add",
    "change",
    "modify",
    "update",
    "create",
    "write",
    "implement",
    "refactor",
    "rename",
    "move",
    "remove",
    "replace",
    "install",
    "run",
    "build",
    "generate",
    "apply",
    "convert",
    "migrate",
    "upgrade",
    "optimize",
    "improve",
    "clean up",
    "set up",
    "commit",
    "düzelt",
    "ekle",
    "değiştir",
    "güncelle",
    "oluştur",
    "yaz",
    "yap",
    "uygula",
    "kur",
    "çalıştır",
    "kaldır",
    "taşı",
    "geliştir",
    "iyileştir",
    "dönüştür",
    "yeniden adlandır",
    "derle",
    "üret",
    "tamamla",
    "temizle",
    "bağla",
    "hallet",
    "çöz",
    "düzenle",
    "tasarla",
    "düzeltir",
    "ekler",
    "yazar",
    "yapar",
    "yapalım",
    "ekleyelim",
    "düzeltelim",
    "yapıver",
    "yapsana",
    "eklesene",
];

/// Whether `prompt` asks for a change rather than an answer. Used by "Ask First", where asking
/// once too often is better than a change nobody approved.
pub fn asks_for_changes(prompt: &str) -> bool {
    let lower = fold_text(prompt);
    is_comments(prompt) || count_keywords(&tokenize_words(&lower), CHANGE_REQUEST_KEYWORDS) > 0
}

const CATEGORY_KEYWORDS: &[(TaskCategory, &[&str])] = &[
    (
        TaskCategory::SecurityAudit,
        &[
            "security",
            "vulnerability",
            "ssrf",
            "xss",
            "csrf",
            "rce",
            "sql injection",
            "injection",
            "sanitize",
            "redaction",
            "cve",
            "pentest",
            "exploit",
            "audit",
            "bypass",
            "hardening",
            "csp",
            "cors",
            "privilege",
            "auth",
            "authentication",
            "authorization",
            "güvenlik",
            "guvenlik",
            "zafiyet",
            "tarama",
            "sızıntı",
        ],
    ),
    (
        TaskCategory::Algorithms,
        &[
            "algorithm",
            "data structure",
            "dynamic programming",
            "graph theory",
            "shortest path",
            "dijkstra",
            "astar",
            "binary search",
            "trie",
            "heap",
            "quicksort",
            "mergesort",
            "knapsack",
            "np hard",
            "heuristic",
            "bayesian",
            "markov",
            "matrix",
            "linear algebra",
            "big o",
            "time complexity",
            "space complexity",
            "optimization",
            "optimize",
            "lock free",
            "consensus",
            "raft",
            "paxos",
            "algoritma",
            "veri yapısı",
            "dinamik programlama",
            "optimiz",
            "karmaşıklık",
            "formül",
            // Stems stop before the k/ğ softening: matemati(k|ği), olasılı(k|ğı), istatisti(k|ği).
            "matemati",
            // Maths & proofs are deep-reasoning work, not "simple coding".
            "math",
            "mathematics",
            "calculus",
            "integral",
            "derivative",
            "equation",
            "theorem",
            "prove",
            "probability",
            "statistics",
            "geometry",
            "algebra",
            "ispat",
            "teorem",
            "denklem",
            "türev",
            "olasılı",
            "olasili",
            "geometri",
            "cebir",
            "istatisti",
            "proof",
            "factorial",
            "polynomial",
            "logarithm",
            "trigonometry",
            "determinant",
            "eigenvalue",
            "permutation",
            "combinatorics",
            "prime number",
            "differential equation",
            "matris",
            "polinom",
            "logaritma",
            "trigonometri",
            "diferansiyel",
            "faktöriyel",
            "permütasyon",
            "asal sayı",
            "kanıtla",
        ],
    ),
    (
        TaskCategory::GraphicsVisual,
        &[
            "draw",
            "drawing",
            "svg",
            "canvas",
            "webgl",
            "threejs",
            "shader",
            "chart",
            "diagram",
            "plot",
            "illustration",
            "icon",
            "logo",
            "animation",
            "animate",
            "graphic",
            "visual",
            "sprite",
            "wireframe",
            "mockup",
            "gradient",
            "çiz",
            "çizim",
            "cizim",
            "grafik",
            "görsel",
            "ikon",
            "animasyon",
            "şema",
            "sema",
            "diyagram",
        ],
    ),
    (
        TaskCategory::Architecture,
        &[
            "mimari",
            "architecture",
            "state machine",
            "design system",
            "schema",
            "rfc",
            "distributed",
            "microservice",
        ],
    ),
    (
        TaskCategory::Debugging,
        &[
            "bug",
            "panic",
            "error",
            "failing test",
            "race condition",
            "hata",
            "fix",
            "repair",
            "debug",
            "regression",
            "crash",
            "broken",
            "not working",
            "doesn t work",
            "sorun",
            "bozuk",
            "bozuldu",
            "çalışmıyor",
            "açılmıyor",
            "çöküyor",
            "çöktü",
        ],
    ),
    (
        TaskCategory::FrontendUi,
        &[
            "ui",
            "css",
            "landing",
            "component",
            "layout",
            "tasarım",
            "arayüz",
            "responsive",
            "modal",
            "navbar",
            "tailwind",
        ],
    ),
    (
        TaskCategory::DevOpsNetwork,
        &[
            "dns", "whois", "webhook", "port", "docker", "nginx", "ssl", "header", "ip",
        ],
    ),
    (
        TaskCategory::LogAnalysis,
        &[
            "log",
            "stacktrace",
            "stack trace",
            "trace",
            "stdout",
            "stderr",
            "crash dump",
            "log analiz",
        ],
    ),
    (
        TaskCategory::Boilerplate,
        &[
            "boilerplate",
            "getter",
            "setter",
            "comment",
            "docstring",
            "rename",
            "format",
            "typo",
            "typos",
            "spelling",
            "yazım hata",
            "yazım yanlış",
            "imla",
            "merhaba",
            "selam",
            "nedir",
        ],
    ),
    (
        TaskCategory::FastEdit,
        &[
            "simple",
            "basic",
            "quick",
            "small",
            "helper",
            "utility",
            "snippet",
            "basit",
            "küçük",
            "kucuk",
            "ufak",
            "kısa",
            "hızlıca",
        ],
    ),
];

/// Returns all task categories with $\ge 1$ word-boundary keyword hit in `prompt`, ordered by
/// priority (tie-breaker) with their distinct hit counts.
pub fn score_task_categories(prompt: &str) -> Vec<(TaskCategory, usize)> {
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);
    category_scores(prompt, &words)
}

fn category_scores(prompt: &str, words: &[&str]) -> Vec<(TaskCategory, usize)> {
    let formula = has_math_expression(prompt);
    CATEGORY_KEYWORDS
        .iter()
        .map(|(cat, kws)| {
            let written_maths = usize::from(formula && *cat == TaskCategory::Algorithms);
            (*cat, category_hits(*cat, words, kws) + written_maths)
        })
        .filter(|(_, n)| *n > 0)
        .collect()
}

/// `true` for maths written in symbols instead of words: `∫ x² dx`, `√2`, `x^2 - 5x + 6 = 0`.
/// A power counts only in a text with an operator, and never when it is a unit of area or volume:
/// `120 m², 3+1`, `500 TL/m²` and a `^1.2.3` version range are not maths.
fn has_math_expression(text: &str) -> bool {
    if text.contains(['∫', '∑', '√', '∂', '∏', '∇', '∞']) {
        return true;
    }
    let chars: Vec<char> = text.chars().collect();
    let superscript_power = |i: usize| {
        if !matches!(chars[i], '²' | '³') {
            return false;
        }
        let before = &chars[..i];
        if before.last() == Some(&')') {
            return true;
        }
        let letters = before
            .iter()
            .rev()
            .take_while(|c| c.is_ascii_alphabetic())
            .count();
        let base: String = before[i - letters..].iter().collect();
        letters > 0
            && !["m", "cm", "mm", "km", "dm", "ft", "in", "yd"]
                .contains(&base.to_ascii_lowercase().as_str())
    };
    let has_power = (0..chars.len()).any(superscript_power)
        || chars.windows(3).any(|w| {
            w[1] == '^'
                && (w[0].is_ascii_alphanumeric() || w[0] == ')')
                && (w[2].is_ascii_digit() || w[2] == '(')
        });
    has_power && text.contains(['=', '+', '*', '/', '-', '−'])
}

/// Security keywords that name a topic, not a security task: "refactor the auth module" is
/// ordinary code work. They count towards `SecurityAudit` only next to a security-intent keyword.
const SECURITY_TOPIC_ONLY_KEYWORDS: [&str; 3] = ["auth", "authentication", "authorization"];

/// A slip of the pen. "Fix the typo" is no search for a fault.
const TYPO_KEYWORDS: [&str; 6] = [
    "typo",
    "typos",
    "spelling",
    "yazım hata",
    "yazım yanlış",
    "imla",
];

fn category_hits(category: TaskCategory, words: &[&str], kws: &[&str]) -> usize {
    let hits = count_keywords(words, kws);
    if category == TaskCategory::Debugging && count_keywords(words, &TYPO_KEYWORDS) > 0 {
        return hits.saturating_sub(count_keywords(words, &["fix", "error", "hata"]));
    }
    if category == TaskCategory::SecurityAudit
        && hits > 0
        && hits == count_keywords(words, &SECURITY_TOPIC_ONLY_KEYWORDS)
    {
        return 0;
    }
    hits
}

pub(crate) fn count_prompt_keywords(prompt: &str, kws: &[&str]) -> usize {
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);
    count_keywords(&words, kws)
}

/// True when a prompt asks for workspace access through one keyword only and names no code path.
fn weak_local_signal(lower: &str, words: &[&str]) -> bool {
    count_keywords(words, &LOCAL_ACCESS_KEYWORDS) <= 1
        && !lower.contains("src/")
        && !lower.contains("crates/")
        && !has_keyword(words, "fix bug in")
}

/// Turkish verbs in the present tense that tell a wish or a thought, not what the software does.
const NO_FAULT_VERBS: [&str; 8] = [
    "istiyor",
    "biliyor",
    "seviyor",
    "dusunuyor",
    "gerekiyor",
    "bekliyor",
    "soruyor",
    "diyor",
];
/// What goes wrong when there is no word such as "bug" (after [`fold_text`]).
const FAULT_SIGNS_TR: [&str; 15] = [
    "iki kez",
    "iki kere",
    "iki defa",
    "uc kez",
    "bazen",
    "ara sira",
    "rastgele",
    "yanlis",
    "eksik",
    "baskasinin",
    "baskalarinin",
    "baska kullanici",
    "kendi kendine",
    "bosuna",
    "tekrar",
];
const FAULT_SIGNS_EN: [&str; 25] = [
    "fail",
    "twice",
    "duplicate",
    "duplicated",
    "disappear",
    "disappears",
    "vanishes",
    "vanish",
    "wrong",
    "missing",
    "lost",
    "stuck",
    "freezes",
    "hangs",
    "intermittently",
    "randomly",
    "someone else",
    "other users",
    "another user",
    "other people",
    "doesn t",
    "does not",
    "won t",
    "stops",
    "fails",
];
/// "Slow down the animation" is a wish.
const TOO_SLOW: [&str; 9] = [
    "so slow",
    "too slow",
    "very slow",
    "is slow",
    "are slow",
    "slowly",
    "cok yavas",
    "asiri yavas",
    "neden yavas",
];
const WISHES: [&str; 5] = ["make", "yap", "yapin", "olsun", "oynasin"];
/// Somebody gets at what belongs to others.
const OTHERS_DATA: [&str; 9] = [
    "baskasinin",
    "baskalarinin",
    "baska kullanici",
    "baska kullanicinin",
    "diger kullanici",
    "someone else",
    "other users",
    "another user",
    "other people",
];

/// "Kaydediyor", which is what the software does, but not "istiyor".
pub(crate) fn tells_of_now(word: &str) -> bool {
    ["yor", "yorlar"].iter().any(|end| word.ends_with(end))
        && !NO_FAULT_VERBS.iter().any(|verb| word.starts_with(verb))
}

/// A report of a fault that never says "bug" or "error": "the same order is processed twice",
/// "ürünler sayfa yenilenince kayboluyor". It tells what the software does; a request tells what to
/// do.
fn fault_category(prompt: &str, words: &[&str]) -> Option<TaskCategory> {
    if words.len() < 3 {
        return None;
    }
    let past = |word: &&str| {
        word.len() > 4
            && ["di", "du", "ti", "tu", "mis", "mus"]
                .iter()
                .any(|end| word.ends_with(end))
    };
    let sign = |signs: &[&str]| signs.iter().any(|sign| has_keyword(words, sign));
    let asks = prompt.contains('?')
        || words
            .iter()
            .any(|word| ["nasil", "hangi", "ne", "how", "what", "which"].contains(word));
    let is_slow = sign(&TOO_SLOW) && !words.iter().any(|word| WISHES.contains(word));
    let turkish = words.iter().any(|word| tells_of_now(word)) && (!asks || sign(&FAULT_SIGNS_TR))
        || words.iter().any(past) && sign(&FAULT_SIGNS_TR);
    if !turkish && !is_slow && !sign(&FAULT_SIGNS_EN) {
        return None;
    }
    Some(if sign(&OTHERS_DATA) {
        TaskCategory::SecurityAudit
    } else {
        TaskCategory::Debugging
    })
}

/// Whether `prompt` reports a fault without naming a category itself, see [`classify_task`].
pub(crate) fn describes_a_fault(prompt: &str) -> bool {
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);
    category_scores(prompt, &words).is_empty() && fault_category(prompt, &words).is_some()
}

/// Whether the words name what goes wrong. "Tekrar" alone also asks to do something again.
pub(crate) fn has_fault_sign(words: &[&str]) -> bool {
    let has = |signs: &[&str]| signs.iter().any(|sign| has_keyword(words, sign));
    let signs: Vec<&str> = FAULT_SIGNS_TR
        .into_iter()
        .filter(|sign| *sign != "tekrar")
        .collect();
    has(&FAULT_SIGNS_EN)
        || has(&signs)
        || has(&TOO_SLOW) && !words.iter().any(|word| WISHES.contains(word))
}

/// Whether the message tells of something that does not work, whatever it is about.
pub(crate) fn tells_of_a_fault(prompt: &str) -> bool {
    let lower = fold_text(prompt);
    fault_category(prompt, &tokenize_words(&lower)).is_some()
}

/// Zero-LLM-token deterministic lexical & structural task analyzer.
///
/// All keyword checks are word-boundary aware (no substring matching), so `ui` does not fire on
/// `build`/`guide` and `log` does not fire on `catalog`.
pub fn classify_task(prompt: &str, estimated_repo_context_tokens: usize) -> TaskProfile {
    let whole = prompt;
    let prompt: &str = &own_words(whole);
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);

    let requires_local_access = is_comments(whole)
        || count_keywords(&words, &LOCAL_ACCESS_KEYWORDS) > 0
        || has_keyword(&words, "fix bug in")
        || lower.contains("src/")
        || lower.contains("crates/");

    let requires_human_approval = needs_human_approval(&lower, &words);

    // Score every category by number of distinct keyword hits; ties resolve by priority order.
    let best = category_scores(prompt, &words)
        .into_iter()
        // `max_by_key` keeps the LAST maximum; iterate reversed so the earliest (highest
        // priority) category wins ties.
        .rev()
        .max_by_key(|(_, n)| *n);

    let word_count = prompt.split_whitespace().count();
    let category = if let Some((cat, _)) = best {
        cat
    } else if let Some(cat) = fault_category(prompt, &words) {
        cat
    } else if word_count <= 14 && (!requires_local_access || weak_local_signal(&lower, &words)) {
        // A short request whose only workspace hint is a single word is quick work ("only
        // reply 'ok', use no tools or files"): it keeps local access, but does not get a slow
        // deep-reasoning model. Several hints or a code path still mean real coding.
        TaskCategory::FastEdit
    } else {
        TaskCategory::ComplexCode
    };

    let complexity = ((word_count as f64 / 75.0) + category_weight(category)).clamp(0.10, 1.0);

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
                let sub_lower = fold_text(clause);
                let sub_words = tokenize_words(&sub_lower);
                let sub_local = requires_local_access
                    || count_keywords(
                        &sub_words,
                        &["edit", "test", "git", "cargo", "npm", "dosya"],
                    ) > 0;
                let sub_cat = if count_keywords(
                    &sub_words,
                    &["search", "read", "list", "ara", "incele", "log"],
                ) > 0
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
        + (whole.len() / 4).max(32);
    let estimated_output_tokens = (220.0 + complexity * 1300.0) as usize;

    TaskProfile {
        raw_prompt: whole.to_string(),
        category,
        complexity,
        requires_local_access,
        requires_human_approval,
        estimated_fresh_input_tokens,
        estimated_cached_input_tokens,
        estimated_output_tokens,
        decomposed_steps,
        is_second_try: false,
        // Symbols, emoji and Greek letters in a formula are not a language.
        is_multilingual: prompt
            .chars()
            .any(|c| !c.is_ascii() && c.is_alphabetic() && !('\u{370}'..='\u{3ff}').contains(&c)),
        has_maths: count_keywords(&words, MATH_AXIS_KEYWORDS) > 0 || has_math_expression(prompt),
    }
}

/// Not a small edit, a text or a look at a log: work that a better model does better.
pub fn is_real_work(category: TaskCategory) -> bool {
    category_weight(category) >= 0.36
}

/// How hard work of this kind is before anything is known about its size.
fn category_weight(category: TaskCategory) -> f64 {
    match category {
        TaskCategory::Architecture | TaskCategory::SecurityAudit | TaskCategory::Algorithms => 0.58,
        TaskCategory::ComplexCode | TaskCategory::Debugging => 0.46,
        TaskCategory::GraphicsVisual => 0.40,
        TaskCategory::FrontendUi | TaskCategory::DevOpsNetwork => 0.36,
        TaskCategory::LogAnalysis => 0.30,
        TaskCategory::FastEdit | TaskCategory::Boilerplate => 0.12,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateScore {
    pub engine: EngineId,
    pub top_model_slug: String,
    pub top_model_name: String,
    pub recommended_effort: EffortLevel,
    pub feasible: bool,
    #[serde(with = "score_or_null")]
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
    #[serde(default = "default_general_archetype")]
    pub selected_model_archetype: ModelArchetype,
    pub selected_effort: EffortLevel,
    pub thinking_budget_tokens: usize,
    pub selection_reason: String,
    pub value_champion_slug: Option<String>,
    pub connected_candidate_count: usize,
    pub mode: RoutingMode,
    pub task_category: TaskCategory,
    pub requires_local_access: bool,
    #[serde(default)]
    pub recommended_arbiter: Option<ArbiterCandidate>,
    pub rankings: Vec<CandidateScore>,
    pub model_rankings: Vec<RankedModelCandidate>,
}

impl RoutingDecision {
    /// The same decision with another of the ranked models.
    pub fn with_model(mut self, model: &RankedModelCandidate, effort: EffortLevel) -> Self {
        self.selected_engine = model.engine_family;
        self.selected_model_slug.clone_from(&model.slug);
        self.selected_model_name.clone_from(&model.name);
        self.selected_model_archetype = model.archetype;
        self.selected_effort = effort;
        self.thinking_budget_tokens = effort.thinking_budget_tokens();
        self
    }
}

pub(crate) fn default_general_archetype() -> ModelArchetype {
    ModelArchetype::General
}

fn model_identity_tokens(model: &BenchLmModelProfile) -> Vec<String> {
    let combined =
        format!("{} {} {}", model.slug, model.api_model_id, model.name).to_ascii_lowercase();
    combined
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn has_tok(tokens: &[String], needle: &str) -> bool {
    tokens.iter().any(|t| t == needle)
}

/// Live empirical distribution statistics computed dynamically over the current model population
/// $\mathcal{M}$ so thresholds, effort curves, latency normalization, Pareto frontiers, and
/// specialist affinities automatically self-revise whenever new models arrive.
#[derive(Debug, Clone)]
pub struct CatalogCalibration {
    pub score_q30: f64,
    pub score_q50: f64,
    pub score_q75: f64,
    pub score_max: f64,
    pub reasoning_q78: f64,
    pub coding_q40: f64,
    pub axis_median: [f64; 8],
    pub axis_max: [f64; 8],
    pub paid_out_price_median: f64,
    pub tps_median: f64,
    pub latency_half_sat_ms: f64,
    /// Tracks `(vendor_stem, series_stem) -> max_generation` across active connected models so an
    /// older generation (e.g. `opus-5.5`) automatically yields its specialist prior when a newer
    /// generation (`opus-6.0`) connects.
    pub latest_generation_by_series: HashMap<(String, String), f64>,
}

fn sorted_quantile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    if sorted.len() == 1 {
        return Some(sorted[0]);
    }
    let pos = q.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - (lo as f64);
    Some(sorted[lo] * (1.0 - frac) + sorted[hi] * frac)
}

fn vec_quantile(mut vals: Vec<f64>, q: f64, default: f64) -> f64 {
    vals.retain(|v| v.is_finite());
    if vals.is_empty() {
        return default;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    sorted_quantile(&vals, q).unwrap_or(default)
}

fn reasoning_composite(cats: &CapabilityScores, fallback: f64) -> f64 {
    let r = cats.reasoning.unwrap_or(fallback);
    let m = cats.math.unwrap_or(r);
    let a = cats.agentic.unwrap_or(fallback);
    0.45 * r + 0.30 * m + 0.25 * a
}

fn coding_composite(cats: &CapabilityScores, fallback: f64) -> f64 {
    let c = cats.coding.unwrap_or(fallback);
    let i = cats.instruction_following.unwrap_or(fallback);
    0.62 * c + 0.38 * i
}

impl CatalogCalibration {
    pub fn from_population(
        active_models: &[&BenchLmModelProfile],
        reference_catalog: &[BenchLmModelProfile],
    ) -> Self {
        let mut latest_generation_by_series: HashMap<(String, String), f64> = HashMap::new();
        for m in active_models {
            let lin = parse_model_lineage(&m.slug, &m.api_model_id, &m.name);
            if let (Some(v), Some(s), Some(gen)) =
                (lin.vendor_stem, lin.series_stem, lin.generation)
            {
                latest_generation_by_series
                    .entry((v, s))
                    .and_modify(|cur| {
                        if gen > *cur {
                            *cur = gen;
                        }
                    })
                    .or_insert(gen);
            }
        }

        let active_rated: Vec<&BenchLmModelProfile> = active_models
            .iter()
            .copied()
            .filter(|m| m.evidence != EvidenceConfidence::Unrated)
            .collect();
        let stat_pool: Vec<&BenchLmModelProfile> = if active_rated.len() >= 3 {
            active_rated
        } else {
            let mut combined = active_rated;
            for r in reference_catalog {
                if r.evidence != EvidenceConfidence::Unrated
                    && !combined.iter().any(|x| x.slug == r.slug)
                {
                    combined.push(r);
                }
            }
            combined
        };

        let scores: Vec<f64> = stat_pool.iter().map(|m| m.overall_score).collect();
        let score_q30 = vec_quantile(scores.clone(), 0.30, 76.0);
        let score_q50 = vec_quantile(scores.clone(), 0.50, 82.0);
        let score_q75 = vec_quantile(scores.clone(), 0.75, 89.0);
        let score_max = vec_quantile(scores, 1.0, 93.0);

        let reas_vals: Vec<f64> = stat_pool
            .iter()
            .map(|m| reasoning_composite(&m.categories, m.overall_score))
            .collect();
        let reasoning_q78 = vec_quantile(reas_vals, 0.78, 89.5);

        let code_vals: Vec<f64> = stat_pool
            .iter()
            .map(|m| coding_composite(&m.categories, m.overall_score))
            .collect();
        let coding_q40 = vec_quantile(code_vals, 0.40, 78.0);

        let mut axis_median = [80.0; 8];
        let mut axis_max = [92.0; 8];
        for d in 0..8 {
            let col: Vec<f64> = stat_pool
                .iter()
                .filter_map(|m| m.categories.as_array()[d])
                .collect();
            axis_median[d] = vec_quantile(col.clone(), 0.50, score_q50);
            axis_max[d] = vec_quantile(col, 1.0, score_max);
        }

        let paid_prices: Vec<f64> = active_models
            .iter()
            .copied()
            .chain(stat_pool.iter().copied())
            .map(|m| m.output_price_per_m)
            .filter(|p| *p > 0.0 && p.is_finite())
            .collect();
        let paid_out_price_median = vec_quantile(paid_prices, 0.50, 12.0).max(0.5);

        let tps_vals: Vec<f64> = active_models
            .iter()
            .copied()
            .chain(stat_pool.iter().copied())
            .filter_map(|m| m.tokens_per_sec)
            .filter(|t| *t > 0.0 && t.is_finite())
            .collect();
        let tps_median = vec_quantile(tps_vals, 0.50, 110.0).max(20.0);

        let lat_vals: Vec<f64> = active_models
            .iter()
            .copied()
            .chain(stat_pool.iter().copied())
            .map(|m| m.estimated_step_latency_ms(600))
            .collect();
        let latency_half_sat_ms = vec_quantile(lat_vals, 0.50, 6_500.0).clamp(2_500.0, 18_000.0);

        Self {
            score_q30,
            score_q50,
            score_q75,
            score_max,
            reasoning_q78,
            coding_q40,
            axis_median,
            axis_max,
            paid_out_price_median,
            tps_median,
            latency_half_sat_ms,
            latest_generation_by_series,
        }
    }

    pub fn is_superseded(&self, model: &BenchLmModelProfile) -> bool {
        let lin = parse_model_lineage(&model.slug, &model.api_model_id, &model.name);
        if let (Some(v), Some(s), Some(gen)) = (lin.vendor_stem, lin.series_stem, lin.generation) {
            if let Some(&latest) = self.latest_generation_by_series.get(&(v, s)) {
                return latest > gen + 0.05;
            }
        }
        false
    }
}

/// Infers a model's functional specialization tier from its 8-axis capability tensor (relative to
/// live population quantiles) AND its family lineage tokens, without hardcoding fixed versions.
pub fn infer_model_archetype(model: &BenchLmModelProfile) -> ModelArchetype {
    let tokens = model_identity_tokens(model);
    let default_ref = embedded_benchlm_catalog();
    let cal = CatalogCalibration::from_population(&[model], &default_ref);
    infer_archetype_calibrated(model, &tokens, &cal)
}

fn infer_archetype_calibrated(
    model: &BenchLmModelProfile,
    tokens: &[String],
    cal: &CatalogCalibration,
) -> ModelArchetype {
    // 1. Dedicated Judge / Verifier / Arbiter tier
    if ["fable", "arbiter", "judge", "verifier", "critic"]
        .iter()
        .any(|k| has_tok(tokens, k))
    {
        return ModelArchetype::ArbiterJudge;
    }

    // 2. Visual / Multimodal specialist: explicit visual token OR dominant multimodal BenchLM axis
    if [
        "neon", "prism", "vision", "pixtral", "molmo", "imagen", "vl",
    ]
    .iter()
    .any(|k| has_tok(tokens, k))
    {
        return ModelArchetype::VisualMultimodal;
    }
    if model.evidence != EvidenceConfidence::Unrated {
        if let Some(mm) = model.categories.multimodal_grounded {
            let reas = model.categories.reasoning.unwrap_or(model.overall_score);
            if mm >= (cal.axis_median[3] + 4.0).max(85.0) && mm >= reas + 2.0 {
                return ModelArchetype::VisualMultimodal;
            }
        }
    }

    let lineage = parse_model_lineage(&model.slug, &model.api_model_id, &model.name);

    // 3. Fast & Lightweight tier: lexical indicator, small parameter tag (<= 9B), or low-cost fast quantile
    if [
        "haiku", "hydrogen", "flash", "lite", "nano", "micro", "tiny",
    ]
    .iter()
    .any(|k| has_tok(tokens, k))
    {
        return ModelArchetype::FastLightweight;
    }
    if has_tok(tokens, "mini") {
        if has_tok(tokens, "o3")
            || has_tok(tokens, "o4")
            || has_tok(tokens, "o5")
            || lineage.series_stem.as_deref() == Some("o")
            || has_tok(tokens, "codex")
        {
            return ModelArchetype::BalancedCoder;
        }
        return ModelArchetype::FastLightweight;
    }
    if lineage.param_billions.is_some_and(|b| b <= 9.0) {
        return ModelArchetype::FastLightweight;
    }
    if model.evidence != EvidenceConfidence::Unrated {
        let fast_tps = model
            .tokens_per_sec
            .is_some_and(|t| t >= 1.25 * cal.tps_median);
        let cheap_out = model.output_price_per_m > 0.0
            && model.output_price_per_m <= 0.40 * cal.paid_out_price_median;
        if model.overall_score < cal.score_q30 && (fast_tps || cheap_out) {
            return ModelArchetype::FastLightweight;
        }
    }

    // 4. Frontier Deep-Reasoning tier: lexical indicator OR top-quantile reasoning-math-agentic tensor
    if [
        "mythos", "opus", "carbon", "astra", "titan", "ultra", "reasoner", "thinking", "qwq", "o1",
        "o3", "o4", "o5", "r1", "r2",
    ]
    .iter()
    .any(|k| has_tok(tokens, k))
        || matches!(lineage.series_stem.as_deref(), Some("o" | "r"))
    {
        return ModelArchetype::FrontierReasoning;
    }
    if model.evidence != EvidenceConfidence::Unrated {
        let r_comp = reasoning_composite(&model.categories, model.overall_score);
        let premium_or_heavy = model.output_price_per_m >= 0.80 * cal.paid_out_price_median
            || (model.open_weight && r_comp >= cal.score_q75);
        if r_comp >= cal.reasoning_q78.max(89.5) && premium_or_heavy {
            return ModelArchetype::FrontierReasoning;
        }
    }

    // 5. Everyday Software & Coding tier: lexical indicator OR strong coding/instruction tensor
    if [
        "sonnet",
        "sol",
        "terra",
        "luna",
        "argon",
        "codex",
        "coder",
        "codestral",
        "devstral",
    ]
    .iter()
    .any(|k| has_tok(tokens, k))
        || (has_tok(tokens, "gemini") && has_tok(tokens, "pro"))
        || has_tok(tokens, "gpt")
    {
        return ModelArchetype::BalancedCoder;
    }
    if model.evidence != EvidenceConfidence::Unrated {
        let c_comp = coding_composite(&model.categories, model.overall_score);
        if c_comp >= cal.coding_q40 {
            return ModelArchetype::BalancedCoder;
        }
    }

    ModelArchetype::General
}

/// Computes the adaptive routing capability baseline in `[0, 1]` for `model` on `task`:
/// - Rated BenchLM models use their exact 8-axis LCB.
/// - Unrated models first attempt **generational lineage transfer** from their closest rated family
///   predecessor in `reference_catalog` (so `claude-sonnet-6-0` or `claude-opus-6-0` inherits its
///   8-axis shape + generational lift on Day 0!), falling back to population-calibrated quantile priors.
fn effective_routing_lcb_calibrated(
    model: &BenchLmModelProfile,
    archetype: ModelArchetype,
    bench_lcb: f64,
    task: &TaskProfile,
    mode: RoutingMode,
    cal: &CatalogCalibration,
    reference_catalog: &[BenchLmModelProfile],
) -> f64 {
    if model.evidence != EvidenceConfidence::Unrated {
        return bench_lcb;
    }
    if let Some((inherited_cats, inherited_overall)) =
        infer_lineage_capability_prior(model, reference_catalog)
    {
        let mut proxy = model.clone();
        proxy.categories = inherited_cats;
        proxy.overall_score = inherited_overall;
        proxy.evidence = EvidenceConfidence::Estimated;
        let lineage_lcb = compute_benchlm_capability_score(&proxy, task, mode);
        return lineage_lcb.max(bench_lcb);
    }
    match archetype {
        ModelArchetype::ArbiterJudge => bench_lcb.max((cal.score_max / 100.0 - 0.04).max(0.86)),
        ModelArchetype::FrontierReasoning => {
            bench_lcb.max((cal.score_q75 / 100.0 - 0.03).max(0.83))
        }
        ModelArchetype::VisualMultimodal => bench_lcb.max((cal.score_q75 / 100.0 - 0.02).max(0.84)),
        ModelArchetype::BalancedCoder => bench_lcb.max((cal.score_q50 / 100.0 - 0.03).max(0.77)),
        ModelArchetype::FastLightweight => bench_lcb.max((cal.score_q30 / 100.0 - 0.05).max(0.68)),
        ModelArchetype::General => bench_lcb,
    }
}

/// Decides whether the secondary read-only LLM Judge (`Hakem`) should run for a completed turn.
pub fn should_invoke_arbiter(mode: ArbiterMode, task: &TaskProfile, has_git_diff: bool) -> bool {
    match mode {
        ArbiterMode::Off => false,
        ArbiterMode::Always => true,
        ArbiterMode::Auto => {
            has_git_diff
                || matches!(
                    task.category,
                    TaskCategory::SecurityAudit
                        | TaskCategory::Algorithms
                        | TaskCategory::Architecture
                )
                || (matches!(
                    task.category,
                    TaskCategory::ComplexCode | TaskCategory::Debugging
                ) && task.complexity >= 0.58)
        }
    }
}

/// Task-specific axis composite in `[0, 100]` measuring a model's pure benchmark strength on `task`
/// so newly arrived frontier models can automatically overtake legacy specialists regardless of name.
fn category_benchmark_strength(
    model: &BenchLmModelProfile,
    task: &TaskProfile,
    cal: &CatalogCalibration,
    reference_catalog: &[BenchLmModelProfile],
) -> Option<f64> {
    let (cats, base) = if model.evidence != EvidenceConfidence::Unrated {
        (model.categories, model.overall_score)
    } else {
        infer_lineage_capability_prior(model, reference_catalog)?
    };
    let code = cats.coding.unwrap_or(base);
    let reas = cats.reasoning.unwrap_or(base);
    let ag = cats.agentic.unwrap_or(base);
    let mm = cats.multimodal_grounded.unwrap_or(base * 0.92);
    let inst = cats.instruction_following.unwrap_or(base);
    let math = cats.math.unwrap_or(reas);

    let speed_ratio =
        (model.tokens_per_sec.unwrap_or(cal.tps_median) / cal.tps_median).clamp(0.5, 2.0);
    let cost_eff = if model.output_price_per_m <= 0.0 {
        94.0
    } else {
        (92.0 - 10.0 * (model.output_price_per_m / cal.paid_out_price_median).ln())
            .clamp(65.0, 98.0)
    };
    let eff_score = (0.55 * cost_eff + 0.45 * (75.0 + 14.0 * speed_ratio)).clamp(60.0, 99.0);

    let s = match task.category {
        TaskCategory::GraphicsVisual => 0.55 * mm + 0.30 * code + 0.15 * reas,
        TaskCategory::SecurityAudit => 0.35 * code + 0.35 * reas + 0.30 * ag,
        TaskCategory::Algorithms => 0.38 * math + 0.34 * reas + 0.28 * code,
        TaskCategory::Architecture => 0.40 * reas + 0.32 * code + 0.28 * ag,
        TaskCategory::FastEdit | TaskCategory::Boilerplate => {
            0.46 * code + 0.32 * inst + 0.22 * eff_score
        }
        TaskCategory::FrontendUi => 0.42 * code + 0.34 * mm + 0.24 * inst,
        TaskCategory::ComplexCode | TaskCategory::Debugging => {
            0.44 * code + 0.32 * reas + 0.24 * ag
        }
        TaskCategory::DevOpsNetwork | TaskCategory::LogAnalysis => {
            0.36 * ag + 0.34 * reas + 0.30 * code
        }
    };
    Some(s.clamp(1.0, 100.0))
}

/// Self-calibrating specialist affinity combining:
/// 1. Archetype & lineage role specialization (automatically attenuated by 75% when a newer
///    generation of the same model series is connected!),
/// 2. **Dynamic Frontier Breakthrough Gain** $\Gamma_{\text{takeover}}$ so any newly released model
///    with superior BenchLM capability axes automatically overtakes older specialists without name
///    hardcoding,
/// 3. **Online Empirical Bayes Revision** $\Delta_{\text{emp}}$ from real `95+` Arbiter verdicts.
#[allow(clippy::too_many_arguments)]
fn adaptive_specialist_affinity(
    model: &BenchLmModelProfile,
    archetype: ModelArchetype,
    tokens: &[String],
    task: &TaskProfile,
    mode: RoutingMode,
    cal: &CatalogCalibration,
    reference_catalog: &[BenchLmModelProfile],
    empirical_outcome: Option<(f64, f64)>,
) -> f64 {
    let is_sonnet = has_tok(tokens, "sonnet");
    let is_opus = has_tok(tokens, "opus");
    let is_mythos = has_tok(tokens, "mythos");
    let is_carbon = has_tok(tokens, "carbon");
    let is_neon = has_tok(tokens, "neon");
    let is_argon = has_tok(tokens, "argon");
    let is_gemini = model.engine_family == EngineId::Gemini || has_tok(tokens, "gemini");

    let mut role_prior = match task.category {
        TaskCategory::FastEdit | TaskCategory::Boilerplate => {
            if is_sonnet {
                0.24
            } else if archetype == ModelArchetype::BalancedCoder {
                0.15
            } else if archetype == ModelArchetype::FastLightweight {
                if task.category == TaskCategory::Boilerplate {
                    0.12
                } else {
                    0.09
                }
            } else if archetype == ModelArchetype::VisualMultimodal {
                0.04
            } else if archetype == ModelArchetype::FrontierReasoning {
                0.01
            } else {
                0.0
            }
        }
        TaskCategory::GraphicsVisual => {
            if is_neon {
                0.28
            } else if archetype == ModelArchetype::VisualMultimodal {
                0.24
            } else if is_argon
                || (is_gemini
                    && matches!(
                        archetype,
                        ModelArchetype::BalancedCoder | ModelArchetype::FrontierReasoning
                    ))
            {
                0.18
            } else if is_gemini {
                0.14
            } else if is_sonnet || archetype == ModelArchetype::BalancedCoder {
                0.13
            } else if archetype == ModelArchetype::FrontierReasoning {
                0.07
            } else {
                0.0
            }
        }
        TaskCategory::SecurityAudit => {
            if is_mythos {
                0.38
            } else if is_opus {
                0.34
            } else if is_carbon {
                0.24
            } else if archetype == ModelArchetype::FrontierReasoning {
                0.19
            } else if is_neon || archetype == ModelArchetype::VisualMultimodal {
                0.12
            } else if archetype == ModelArchetype::BalancedCoder {
                0.08
            } else if archetype == ModelArchetype::FastLightweight || model.open_weight {
                -0.06
            } else {
                0.0
            }
        }
        TaskCategory::Algorithms => {
            if is_mythos || is_opus || is_carbon {
                0.28
            } else if archetype == ModelArchetype::FrontierReasoning {
                0.21
            } else if is_neon || archetype == ModelArchetype::VisualMultimodal {
                0.14
            } else if archetype == ModelArchetype::BalancedCoder {
                0.08
            } else if archetype == ModelArchetype::FastLightweight || model.open_weight {
                -0.06
            } else {
                0.0
            }
        }
        TaskCategory::Architecture => {
            if is_mythos || is_opus || is_carbon {
                0.25
            } else if archetype == ModelArchetype::FrontierReasoning {
                0.21
            } else if is_neon || archetype == ModelArchetype::VisualMultimodal {
                0.14
            } else if archetype == ModelArchetype::BalancedCoder {
                0.10
            } else if archetype == ModelArchetype::FastLightweight {
                -0.04
            } else {
                0.0
            }
        }
        TaskCategory::FrontendUi => {
            if is_neon || archetype == ModelArchetype::VisualMultimodal {
                0.20
            } else if is_sonnet {
                0.19
            } else if archetype == ModelArchetype::BalancedCoder {
                0.14
            } else if archetype == ModelArchetype::FrontierReasoning {
                0.10
            } else {
                0.0
            }
        }
        TaskCategory::ComplexCode | TaskCategory::Debugging => {
            if matches!(mode, RoutingMode::CriticalCode) || task.complexity >= 0.56 {
                if is_opus || is_carbon {
                    0.24
                } else if archetype == ModelArchetype::FrontierReasoning {
                    0.21
                } else if is_sonnet || is_neon {
                    0.13
                } else if archetype == ModelArchetype::BalancedCoder {
                    0.11
                } else {
                    0.0
                }
            } else if is_sonnet {
                0.20
            } else if archetype == ModelArchetype::BalancedCoder {
                0.15
            } else if is_opus
                || is_carbon
                || is_neon
                || archetype == ModelArchetype::FrontierReasoning
            {
                0.12
            } else {
                0.0
            }
        }
        TaskCategory::DevOpsNetwork | TaskCategory::LogAnalysis => {
            if is_sonnet {
                0.18
            } else if archetype == ModelArchetype::BalancedCoder {
                0.14
            } else if archetype == ModelArchetype::FrontierReasoning
                || (archetype == ModelArchetype::FastLightweight
                    && task.category == TaskCategory::LogAnalysis)
            {
                0.10
            } else {
                0.0
            }
        }
    };

    // 1. Generational Supersession: if a newer version of this exact model family is connected
    //    (e.g. `claude-sonnet-6-0` alongside `claude-sonnet-5-5`), attenuate the older release!
    if role_prior > 0.0 && cal.is_superseded(model) {
        role_prior *= 0.25;
    }

    // 2. Dynamic Frontier Takeover: when a new model pushes the category capability frontier past
    //    the live population's non-judge 82nd-percentile anchor, its continuous benchmark advantage
    //    overrides legacy name priors automatically.
    let takeover_gain =
        if let Some(strength) = category_benchmark_strength(model, task, cal, reference_catalog) {
            let base_floor = match task.category {
                TaskCategory::SecurityAudit
                | TaskCategory::Algorithms
                | TaskCategory::Architecture => 93.0,
                TaskCategory::GraphicsVisual => 91.5,
                TaskCategory::FastEdit | TaskCategory::Boilerplate => 90.5,
                _ => 92.0,
            };
            let peer_strengths: Vec<f64> = reference_catalog
                .iter()
                .filter(|m| {
                    m.slug != model.slug
                        && m.evidence != EvidenceConfidence::Unrated
                        && !model_identity_tokens(m).iter().any(|t| t == "fable")
                })
                .filter_map(|m| category_benchmark_strength(m, task, cal, reference_catalog))
                .collect();
            let pop_q82 = vec_quantile(peer_strengths, 0.82, base_floor);
            let anchor = pop_q82.max(base_floor).min(98.5);
            if strength > anchor {
                let denom = (100.0 - anchor).max(1.5);
                let norm_excess = ((strength - anchor) / denom).clamp(0.0, 1.0);
                0.36 * norm_excess.powf(0.85)
            } else {
                0.0
            }
        } else {
            0.0
        };

    // 3. Online Empirical Bayes Revision from real Mirk 95+ Arbiter outcomes
    let empirical_shift = match empirical_outcome {
        Some((succ, fail)) if (succ + fail) > 0.0 => {
            let n = succ + fail;
            let mean = (succ / n).clamp(0.0, 1.0);
            let confidence = n / (n + 2.5);
            0.38 * confidence * (mean - 0.82)
        }
        _ => 0.0,
    };

    let combined = role_prior + takeover_gain + empirical_shift;

    if matches!(
        mode,
        RoutingMode::EconomyUltraToken | RoutingMode::HyperSpeed
    ) && !matches!(
        task.category,
        TaskCategory::SecurityAudit | TaskCategory::Algorithms
    ) && combined > 0.0
    {
        combined * 0.35
    } else {
        combined
    }
}

/// Bayesian + BenchLM 8-Axis Self-Calibrating Tensor Smart Router computing joint
/// $(m^*, e^*) = \arg\max U(m, e, T)$ strictly across connected models, automatically adapting its
/// mathematical quantiles, archetypes, effort curves, and specialist affinities as new models arrive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartRouter {
    pub benchlm_catalog: Vec<BenchLmModelProfile>,
    #[serde(with = "tuple_map")]
    pub model_outcomes: HashMap<(String, TaskCategory), (f64, f64)>,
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
        Self {
            benchlm_catalog: catalog,
            model_outcomes: HashMap::new(),
            warm_session_engines: HashMap::new(),
        }
    }

    /// Replaces the whole catalog. An EMPTY list is accepted: when every provider is
    /// disconnected the router must not keep routing to stale models (it then returns `None`).
    pub fn replace_benchlm_catalog(&mut self, models: Vec<BenchLmModelProfile>) {
        self.set_connected_catalog(models);
    }

    /// Sets the catalog of currently connected models; an empty list is valid and means
    /// "nothing connected".
    pub fn set_connected_catalog(&mut self, models: Vec<BenchLmModelProfile>) {
        self.benchlm_catalog = models;
    }

    pub fn catalog(&self) -> &[BenchLmModelProfile] {
        &self.benchlm_catalog
    }

    /// Removes every catalog model for which `belongs_to_provider` is true (provider
    /// disconnected / key removed). Returns how many were removed.
    pub fn remove_models_where<F>(&mut self, belongs_to_provider: F) -> usize
    where
        F: Fn(&BenchLmModelProfile) -> bool,
    {
        let before = self.benchlm_catalog.len();
        self.benchlm_catalog.retain(|m| !belongs_to_provider(m));
        before - self.benchlm_catalog.len()
    }

    /// Replaces only the models of one provider: removes those matching `belongs_to_provider`
    /// (even when `models` is empty) and appends `models`. Other providers are untouched.
    pub fn replace_provider_models<F>(
        &mut self,
        belongs_to_provider: F,
        models: Vec<BenchLmModelProfile>,
    ) where
        F: Fn(&BenchLmModelProfile) -> bool,
    {
        self.remove_models_where(belongs_to_provider);
        self.benchlm_catalog.extend(models);
    }

    pub fn mark_session_warm(&mut self, session_id: &str, engine: EngineId) {
        self.warm_session_engines
            .entry(session_id.to_string())
            .or_default()
            .insert(engine);
    }

    /// Computes optimal `EffortLevel` for `(model, task, mode)` using live population quantiles
    /// so compensatory effort boosts automatically shift upward as future model baselines rise.
    pub fn optimal_effort_for_model(
        model: &BenchLmModelProfile,
        task: &TaskProfile,
        mode: RoutingMode,
        effort_override: Option<EffortLevel>,
    ) -> EffortLevel {
        let default_ref = embedded_benchlm_catalog();
        let cal = CatalogCalibration::from_population(&[model], &default_ref);
        Self::optimal_effort_calibrated(model, task, mode, effort_override, &cal, &default_ref)
    }

    fn optimal_effort_calibrated(
        model: &BenchLmModelProfile,
        task: &TaskProfile,
        mode: RoutingMode,
        effort_override: Option<EffortLevel>,
        cal: &CatalogCalibration,
        reference_catalog: &[BenchLmModelProfile],
    ) -> EffortLevel {
        if let Some(fixed) = effort_override {
            return fixed;
        }

        let tokens = model_identity_tokens(model);
        let archetype = infer_archetype_calibrated(model, &tokens, cal);
        let effective_score = if model.evidence == EvidenceConfidence::Unrated
            && archetype != ModelArchetype::General
        {
            effective_routing_lcb_calibrated(
                model,
                archetype,
                model.overall_score / 100.0,
                task,
                mode,
                cal,
                reference_catalog,
            ) * 100.0
        } else {
            model.overall_score
        };

        // Population-quantile compensatory effort step-up (replaces static 76.0 / 86.0 constants!)
        let low_tier_cut = cal.score_q30.clamp(70.0, 90.0);
        let mid_tier_cut = cal.score_q75.clamp(80.0, 95.0);
        let model_gap_boost = if effective_score < low_tier_cut && task.complexity >= 0.35 {
            0.18
        } else if effective_score < mid_tier_cut && task.complexity >= 0.45 {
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

        // Many words say more about the person than about the work: they used to take nearly every
        // message to the highest level. They still count a little, for a long brief is often a large
        // task.
        let weight = category_weight(task.category);
        let size = ((task.complexity - weight).max(0.0) * 0.12).min(0.06);
        let demand = (weight + size + model_gap_boost + mode_bias).clamp(0.05, 1.0);
        let level = if demand < 0.28 {
            EffortLevel::Low
        } else if demand < 0.54 {
            EffortLevel::Medium
        } else if demand < 0.78 || !matches!(mode, RoutingMode::CriticalCode) {
            EffortLevel::High
        } else {
            EffortLevel::Max
        };
        // The highest level is for the person to choose, and for work that did not succeed below it.
        if task.is_second_try {
            level.one_up()
        } else {
            level
        }
    }

    fn reference_pool(&self) -> Vec<BenchLmModelProfile> {
        let mut pool = self.benchlm_catalog.clone();
        for emb in embedded_benchlm_catalog() {
            if !pool.iter().any(|m| m.slug == emb.slug) {
                pool.push(emb);
            }
        }
        pool
    }

    fn is_empirically_proven(&self, slug: &str, category: TaskCategory) -> bool {
        self.learned(slug, category)
            .is_some_and(|(success, failure)| success / (success + failure) >= 0.90)
    }

    /// [`Self::model_outcome`], once there is enough to say something about the model.
    fn learned(&self, slug: &str, category: TaskCategory) -> Option<(f64, f64)> {
        self.model_outcome(slug, category)
            .filter(|(success, failure)| success + failure >= MIN_LEARNED)
    }

    /// Picks the best available read-only Judge (`Hakem`) model for a turn completed (or about to
    /// be run) by `worker_slug`, dynamically calibrated over the live connected population.
    pub fn select_arbiter(
        &self,
        task: &TaskProfile,
        worker_slug: &str,
        eligible_slugs: Option<&HashSet<String>>,
        excluded: &HashSet<EngineId>,
        allow_self_or_peer_fallback: bool,
    ) -> Option<ArbiterCandidate> {
        let active_refs: Vec<&BenchLmModelProfile> = self
            .benchlm_catalog
            .iter()
            .filter(|m| {
                m.status_current
                    && !excluded.contains(&m.engine_family)
                    && eligible_slugs
                        .map(|set| set.contains(&m.slug))
                        .unwrap_or(true)
            })
            .collect();

        if active_refs.is_empty() {
            return None;
        }

        let ref_pool = self.reference_pool();
        let cal = CatalogCalibration::from_population(&active_refs, &ref_pool);
        let pool: Vec<(&BenchLmModelProfile, ModelArchetype)> = active_refs
            .iter()
            .map(|m| {
                let toks = model_identity_tokens(m);
                (*m, infer_archetype_calibrated(m, &toks, &cal))
            })
            .collect();

        let worker_entry = self
            .benchlm_catalog
            .iter()
            .find(|m| m.slug == worker_slug)
            .map(|m| {
                let toks = model_identity_tokens(m);
                (m, infer_archetype_calibrated(m, &toks, &cal))
            });
        let worker_engine = worker_entry.map(|(m, _)| m.engine_family);
        let worker_arch = worker_entry
            .map(|(_, a)| a)
            .unwrap_or(ModelArchetype::General);
        let judge_score = |m: &BenchLmModelProfile, a: ModelArchetype| -> f64 {
            let base = effective_routing_lcb_calibrated(
                m,
                a,
                compute_benchlm_capability_score(m, task, RoutingMode::CriticalCode),
                task,
                RoutingMode::CriticalCode,
                &cal,
                &ref_pool,
            );
            // Newer generation of a judge/frontier family supersedes older releases cleanly
            if cal.is_superseded(m) {
                base - 0.06
            } else {
                base
            }
        };
        let worker_q = worker_entry.map(|(m, a)| judge_score(m, a)).unwrap_or(0.0);

        let will_invoke_on_prompt = should_invoke_arbiter(ArbiterMode::Auto, task, false);
        let build =
            |m: &BenchLmModelProfile, archetype: ModelArchetype, reason: &str| ArbiterCandidate {
                slug: m.slug.clone(),
                name: m.name.clone(),
                creator: m.creator.clone(),
                engine_family: m.engine_family,
                archetype,
                will_invoke_on_prompt,
                role_reason: reason.to_string(),
            };

        // 1. Dedicated Judge (e.g. Fable or any future ArbiterJudge model)
        if let Some((m, a)) = pool
            .iter()
            .filter(|(m, a)| m.slug != worker_slug && *a == ModelArchetype::ArbiterJudge)
            .max_by(|(ma, aa), (mb, ab)| cmp_max_score(judge_score(ma, *aa), judge_score(mb, *ab)))
        {
            return Some(build(m, *a, "Dedicated Judge (reserved from code writing)"));
        }

        // 2. Independent Frontier Reasoning Judge (data-driven or lexical frontier tier)
        if let Some((m, a)) = pool
            .iter()
            .filter(|(m, a)| m.slug != worker_slug && *a == ModelArchetype::FrontierReasoning)
            .max_by(|(ma, aa), (mb, ab)| {
                let cross_a = usize::from(worker_engine.is_some_and(|we| ma.engine_family != we));
                let cross_b = usize::from(worker_engine.is_some_and(|we| mb.engine_family != we));
                cross_a
                    .cmp(&cross_b)
                    .then_with(|| cmp_max_score(judge_score(ma, *aa), judge_score(mb, *ab)))
            })
        {
            return Some(build(m, *a, "Frontier fallback Judge"));
        }

        // 3. Stronger tier model when worker was everyday/lightweight
        if !matches!(
            worker_arch,
            ModelArchetype::FrontierReasoning | ModelArchetype::ArbiterJudge
        ) {
            if let Some((m, a)) = pool
                .iter()
                .filter(|(m, a)| {
                    m.slug != worker_slug
                        && matches!(
                            *a,
                            ModelArchetype::VisualMultimodal | ModelArchetype::BalancedCoder
                        )
                        && judge_score(m, *a) >= worker_q + 0.03
                })
                .max_by(|(ma, aa), (mb, ab)| {
                    cmp_max_score(judge_score(ma, *aa), judge_score(mb, *ab))
                })
            {
                return Some(build(m, *a, "Higher-tier fallback Judge"));
            }
        }

        // 4. Explicit `Always` mode fallback
        if allow_self_or_peer_fallback {
            if let Some((m, a)) = pool
                .iter()
                .filter(|(m, a)| m.slug != worker_slug && *a != ModelArchetype::FastLightweight)
                .max_by(|(ma, aa), (mb, ab)| {
                    cmp_max_score(judge_score(ma, *aa), judge_score(mb, *ab))
                })
            {
                return Some(build(m, *a, "Peer review Judge"));
            }
            // A second opinion from a model of about the same strength beats a model that
            // reviews its own work.
            const PEER_MARGIN: f64 = 0.10;
            if let Some((m, a)) = pool
                .iter()
                .filter(|(m, a)| {
                    m.slug != worker_slug && judge_score(m, *a) >= worker_q - PEER_MARGIN
                })
                .max_by(|(ma, aa), (mb, ab)| {
                    cmp_max_score(judge_score(ma, *aa), judge_score(mb, *ab))
                })
            {
                return Some(build(m, *a, "Peer review Judge"));
            }
            if let Some((m, a)) = pool.iter().find(|(m, _)| m.slug == worker_slug) {
                return Some(build(m, *a, "Self-review Judge (no other suitable model)"));
            }
        }

        None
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

    /// Evaluates joint $(m^*, e^*)$ strictly over `connected_slugs`, dynamically calibrating all
    /// mathematical quantiles, archetypes, effort curves, Pareto frontiers, and Empirical Bayes
    /// posteriors over the live model population.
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

        let active_models: Vec<&BenchLmModelProfile> = self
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
            return None;
        }

        let ref_pool = self.reference_pool();
        let cal = CatalogCalibration::from_population(&active_models, &ref_pool);

        let model_meta: Vec<(&BenchLmModelProfile, Vec<String>, ModelArchetype)> = active_models
            .iter()
            .map(|m| {
                let toks = model_identity_tokens(m);
                let arch = infer_archetype_calibrated(m, &toks, &cal);
                (*m, toks, arch)
            })
            .collect();

        let any_worker_has_bridge = model_meta
            .iter()
            .any(|(m, _, arch)| *arch != ModelArchetype::ArbiterJudge && m.supports_local_bridge);
        let any_connected_has_bridge = if any_worker_has_bridge {
            true
        } else {
            active_models.iter().any(|m| m.supports_local_bridge)
        };

        let base_feasible = |model: &BenchLmModelProfile, effort: EffortLevel| -> bool {
            let eff_out_tokens =
                ((task.estimated_output_tokens as f64) * effort.token_multiplier()) as usize;
            let total_tokens = task.estimated_cached_input_tokens
                + task.estimated_fresh_input_tokens
                + eff_out_tokens;
            let fits_ctx = (total_tokens as f64) <= (model.context_window_tokens as f64 * 0.85);
            let local_ok = !task.requires_local_access
                || !any_connected_has_bridge
                || model.supports_local_bridge;
            fits_ctx && local_ok
        };

        let non_arbiter_feasible_exists = model_meta.iter().any(|(m, _, arch)| {
            *arch != ModelArchetype::ArbiterJudge
                && base_feasible(
                    m,
                    Self::optimal_effort_calibrated(
                        m,
                        task,
                        mode,
                        effort_override,
                        &cal,
                        &ref_pool,
                    ),
                )
        });

        let mut max_feasible_bench_score = 0.0_f64;
        let mut max_feasible_step_cost = 0.0_f64;

        for (model, _, arch) in &model_meta {
            let reserved_judge =
                non_arbiter_feasible_exists && *arch == ModelArchetype::ArbiterJudge;
            let effort = Self::optimal_effort_calibrated(
                model,
                task,
                mode,
                effort_override,
                &cal,
                &ref_pool,
            );
            if !reserved_judge && base_feasible(model, effort) {
                let raw_lcb = compute_benchlm_capability_score(model, task, mode);
                let s = effective_routing_lcb_calibrated(
                    model, *arch, raw_lcb, task, mode, &cal, &ref_pool,
                );
                if s > max_feasible_bench_score {
                    max_feasible_bench_score = s;
                }
                let eff_out_tokens =
                    ((task.estimated_output_tokens as f64) * effort.token_multiplier()) as usize;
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
        let mut model_archetypes: HashMap<String, ModelArchetype> = HashMap::new();
        // (context fit, cost, latency) exactly as used in the utility, for the per-engine summary.
        let mut model_terms: HashMap<String, (f64, f64, f64)> = HashMap::new();

        for (model, toks, arch) in &model_meta {
            let effort = Self::optimal_effort_calibrated(
                model,
                task,
                mode,
                effort_override,
                &cal,
                &ref_pool,
            );
            model_efforts.insert(model.slug.clone(), effort);
            model_archetypes.insert(model.slug.clone(), *arch);

            let eff_out_tokens =
                ((task.estimated_output_tokens as f64) * effort.token_multiplier()) as usize;
            let reserved_judge =
                non_arbiter_feasible_exists && *arch == ModelArchetype::ArbiterJudge;
            let feasible = !reserved_judge && base_feasible(model, effort);

            let bench_lcb = compute_benchlm_capability_score(model, task, mode);
            let routing_lcb = effective_routing_lcb_calibrated(
                model, *arch, bench_lcb, task, mode, &cal, &ref_pool,
            );

            let effort_alignment_lift = match effort {
                EffortLevel::Low => 0.0,
                EffortLevel::Medium => 0.015 * task.complexity,
                EffortLevel::High => 0.035 * task.complexity,
                EffortLevel::Max => 0.055 * task.complexity,
            };
            let eff_bench = (routing_lcb + effort_alignment_lift).clamp(0.0, 0.995);

            let n0 = model.prior_strength();
            let emp_pair = self.learned(&model.slug, task.category);
            let (emp_succ, emp_fail) = emp_pair.unwrap_or((0.0, 0.0));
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

            // Population-calibrated half-saturation latency normalization
            let est_latency_ms = model.estimated_step_latency_ms(eff_out_tokens);
            let l_latency_norm = est_latency_ms / (est_latency_ms + cal.latency_half_sat_ms);
            model_terms.insert(model.slug.clone(), (f_ctx, c_cost_norm, l_latency_norm));

            let retains_90pct = feasible
                && max_feasible_bench_score > 0.0
                && routing_lcb >= 0.90 * max_feasible_bench_score;

            // Population-calibrated Pareto price cut (adapts automatically as API token pricing shifts!)
            let pareto_bonus = if retains_90pct
                && matches!(mode, RoutingMode::Balanced | RoutingMode::EconomyUltraToken)
                && task.complexity < 0.72
                && model.output_price_per_m <= cal.paid_out_price_median
            {
                0.035
            } else {
                0.0
            };

            let specialist_bonus = adaptive_specialist_affinity(
                model, *arch, toks, task, mode, &cal, &ref_pool, emp_pair,
            );

            let utility = if feasible {
                w1 * blended_q + w2 * f_ctx - w3 * c_cost_norm - w4 * l_latency_norm
                    + pareto_bonus
                    + specialist_bonus
            } else {
                f64::NEG_INFINITY
            };

            model_rankings.push(RankedModelCandidate {
                archetype: *arch,
                effort: Some(effort),
                strength: category_benchmark_strength(model, task, &cal, &ref_pool),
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
            .min_by(|a, b| cmp_asc(a.estimated_cost_usd, b.estimated_cost_usd))
            .map(|m| m.slug.clone());

        if let Some(ref champ) = value_champion_slug {
            for m in &mut model_rankings {
                m.value_champion_90pct = &m.slug == champ;
            }
        }

        model_rankings.sort_by(|a, b| {
            cmp_desc(a.utility, b.utility)
                .then_with(|| b.context_window_tokens.cmp(&a.context_window_tokens))
                .then_with(|| a.slug.cmp(&b.slug))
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
                let arch = model_archetypes
                    .get(&best_in_family.slug)
                    .copied()
                    .unwrap_or(ModelArchetype::General);
                let (f_ctx, c_cost_norm, l_latency_norm) = model_terms
                    .get(&best_in_family.slug)
                    .copied()
                    .unwrap_or_default();
                let rationale = if !best_in_family.feasible {
                    if arch == ModelArchetype::ArbiterJudge && non_arbiter_feasible_exists {
                        "Reserved as read-only Judge".to_string()
                    } else {
                        "Excluded: local bridge or context window requirement unmet".to_string()
                    }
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

        rankings.sort_by(|a, b| cmp_desc(a.utility, b.utility));

        // Auto prefers BenchLM-rated, recognized-lineage, or empirically-proven (>=90% Arbiter pass)
        // models over untested unrated unknown models. Once a new unrated model proves itself via
        // Arbiter-verified turns, it graduates automatically into the trusted routing pool!
        let trusted_feasible_exists = model_rankings.iter().any(|m| {
            let arch = model_archetypes
                .get(&m.slug)
                .copied()
                .unwrap_or(ModelArchetype::General);
            m.feasible
                && (m.evidence != EvidenceConfidence::Unrated
                    || arch != ModelArchetype::General
                    || self.is_empirically_proven(&m.slug, task.category))
        });
        let top_model = model_rankings.iter().find(|m| {
            let arch = model_archetypes
                .get(&m.slug)
                .copied()
                .unwrap_or(ModelArchetype::General);
            m.feasible
                && (!trusted_feasible_exists
                    || m.evidence != EvidenceConfidence::Unrated
                    || arch != ModelArchetype::General
                    || self.is_empirically_proven(&m.slug, task.category))
        })?;
        let selected_effort = model_efforts
            .get(&top_model.slug)
            .copied()
            .unwrap_or(EffortLevel::Medium);
        let selected_archetype = model_archetypes
            .get(&top_model.slug)
            .copied()
            .unwrap_or(ModelArchetype::General);

        let recommended_arbiter =
            self.select_arbiter(task, &top_model.slug, connected_slugs, excluded, false);

        let connected_count = active_models.len();
        let mut selection_reason = format!(
            "Auto-routed {} ({:?}) to {} [{}] from {} connected models ({} effort).",
            task.category.label(),
            task.category,
            top_model.name,
            selected_archetype.label(),
            connected_count,
            selected_effort.label()
        );
        if let Some(ref judge) = recommended_arbiter {
            if judge.will_invoke_on_prompt {
                selection_reason.push_str(&format!(" Judge: {}.", judge.name));
            } else {
                selection_reason.push_str(&format!(" Judge on standby: {}.", judge.name));
            }
        }
        if top_model.evidence == EvidenceConfidence::Unrated {
            selection_reason
                .push_str(" No BenchLM score for this model - a neutral prior was used.");
        }

        Some(RoutingDecision {
            selected_engine: top_model.engine_family,
            selected_model_slug: top_model.slug.clone(),
            selected_model_name: top_model.name.clone(),
            selected_model_archetype: selected_archetype,
            selected_effort,
            thinking_budget_tokens: selected_effort.thinking_budget_tokens(),
            selection_reason,
            value_champion_slug,
            connected_candidate_count: connected_count,
            mode,
            task_category: task.category,
            requires_local_access: task.requires_local_access,
            recommended_arbiter,
            rankings,
            model_rankings,
        })
    }

    /// What tests, reviews and the person taught the router about one model, as decayed (success,
    /// failure) mass.
    pub fn model_outcome(&self, slug: &str, category: TaskCategory) -> Option<(f64, f64)> {
        self.model_outcomes
            .get(&(slug.to_string(), category))
            .copied()
    }

    /// Restores outcomes saved by an earlier run; malformed rows are ignored.
    pub fn restore_outcomes(
        &mut self,
        rows: impl IntoIterator<Item = (String, TaskCategory, f64, f64)>,
    ) {
        for (slug, category, success, failure) in rows {
            let valid = |v: f64| v.is_finite() && v >= 0.0;
            if valid(success) && valid(failure) {
                self.model_outcomes
                    .insert((slug, category), (success, failure));
            }
        }
    }

    /// Counts one more answer of a model, see [`outcome`]. The older ones fade a little.
    pub fn record_outcome(&mut self, slug: &str, category: TaskCategory, good: f64, weight: f64) {
        const FADES: f64 = 0.96;
        let entry = self
            .model_outcomes
            .entry((slug.to_string(), category))
            .or_default();
        let (good, weight) = (good.clamp(0.0, 1.0), weight.clamp(0.0, 1.0));
        entry.0 = entry.0 * FADES + weight * good;
        entry.1 = entry.1 * FADES + weight * (1.0 - good);
    }
}

/// Five answers with tests, faded a little. Less says nothing certain about a model.
const MIN_LEARNED: f64 = 4.6;

/// How good a first answer was, from 0 to 1, and how much that counts. `tests`: whether they passed.
/// `judge`: whether it approved, and its score of 100. `None`: nothing is known.
pub fn outcome(tests: Option<bool>, judge: Option<(bool, f64)>) -> Option<(f64, f64)> {
    // A model can write an answer that pleases another one; tests are harder to please, but they
    // rarely cover everything.
    const JUDGE: f64 = 0.5;
    let tests = tests.map(|passed| if passed { 0.95 } else { 0.0 });
    let judge = judge.map(|(passed, score)| if passed { score / 100.0 } else { 0.0 });
    match (tests, judge) {
        (Some(tests), Some(judge)) => Some(((tests + JUDGE * judge) / (1.0 + JUDGE), 1.0)),
        (Some(tests), None) => Some((tests, 1.0)),
        (None, Some(judge)) => Some((judge, JUDGE)),
        (None, None) => None,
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

        assert!(matches!(
            decision.selected_engine,
            EngineId::ClaudeCode | EngineId::Codex
        ));
        assert_ne!(
            decision.selected_model_slug, "claude-fable-5-2",
            "Fable must be reserved for Arbiter review when other local-bridge workers exist"
        );
        assert_eq!(
            decision
                .recommended_arbiter
                .as_ref()
                .map(|a| a.slug.as_str()),
            Some("claude-fable-5-2")
        );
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

    #[test]
    fn a_long_message_alone_does_not_get_the_highest_effort() {
        let models = embedded_benchlm_catalog();
        let effort = |slug: &str, task: &TaskProfile, mode| {
            let model = models.iter().find(|m| m.slug == slug).expect(slug);
            SmartRouter::optimal_effort_for_model(model, task, mode, None)
        };
        let balanced = RoutingMode::Balanced;
        let opus = "claude-opus-5-5";
        let short = "Refactor the parser in src/main.rs and add a test";
        let long = format!(
            "{short}. {}",
            "Keep the names as they are, please. ".repeat(40)
        );
        for text in [short, &long] {
            let task = classify_task(text, 4_000);
            assert_eq!(task.category, TaskCategory::ComplexCode);
            assert_eq!(effort(opus, &task, balanced), EffortLevel::Medium, "{text}");
            for model in &models {
                let level = effort(&model.slug, &task, balanced);
                assert!(level < EffortLevel::Max, "{}: {text}", model.slug);
            }
        }
        let large = "Design the architecture of a distributed queue";
        let mut task = classify_task(large, 4_000);
        assert_eq!(effort(opus, &task, balanced), EffortLevel::High);
        // It was tried with that.
        task.is_second_try = true;
        assert_eq!(effort(opus, &task, balanced), EffortLevel::Max);
        let quick = classify_task("rename this variable", 0);
        assert_eq!(effort(opus, &quick, balanced), EffortLevel::Low);
    }

    #[test]
    fn classify_task_uses_word_boundaries_not_substrings() {
        let t = classify_task("fix the build error in the guide", 0);
        assert_eq!(t.category, TaskCategory::Debugging);
        let t = classify_task("import the report from catalog", 0);
        assert_ne!(t.category, TaskCategory::DevOpsNetwork);
        assert_ne!(t.category, TaskCategory::LogAnalysis);
        let t = classify_task("review the author of this commit", 0);
        assert_ne!(t.category, TaskCategory::SecurityAudit);
        // Auth as a topic is not a security task; auth plus a security intent is.
        let t = classify_task("Refactor the auth module in Rust", 0);
        assert_ne!(t.category, TaskCategory::SecurityAudit);
        let t = classify_task("Fix a vulnerability in the authentication flow", 0);
        assert_eq!(t.category, TaskCategory::SecurityAudit);
        let t = classify_task("Audit the auth module for a login bypass", 0);
        assert_eq!(t.category, TaskCategory::SecurityAudit);
        assert!(!score_task_categories("Refactor the auth module")
            .iter()
            .any(|(c, _)| *c == TaskCategory::SecurityAudit));
        // Genuine keywords still match (incl. simple inflections and Turkish suffixes).
        assert_eq!(
            classify_task("make the UI responsive", 0).category,
            TaskCategory::FrontendUi
        );
        assert_eq!(
            classify_task("analyze the logs", 0).category,
            TaskCategory::LogAnalysis
        );
        assert_eq!(
            classify_task("güvenlik açığını incele", 0).category,
            TaskCategory::SecurityAudit
        );
        // "credit" must not count as "edit"; "github" must not count as "git".
        assert!(!classify_task("explain credit scoring on github", 0).requires_local_access);
        assert!(classify_task("edit the config", 0).requires_local_access);
    }

    #[test]
    fn short_requests_that_mention_files_are_not_complex_software() {
        let t = classify_task("Sadece \"tamam\" yaz. Hiçbir araç veya dosya kullanma.", 0);
        assert_eq!(t.category, TaskCategory::FastEdit);
        // Still allowed to touch the workspace if it turns out to need it.
        assert!(t.requires_local_access);
        // A long, unspecific request remains complex work.
        let long = "Bu projedeki bütün modülleri baştan sona gözden geçirip eksik kalan parçaları tamamla, \
                    yapıyı yeniden düzenle ve dosya yapısını da buna göre güncelle lütfen";
        assert_eq!(classify_task(long, 0).category, TaskCategory::ComplexCode);
    }

    #[test]
    fn maths_prompts_are_deep_reasoning_not_simple_coding() {
        for p in [
            "Bir üçgenin iç açıları toplamını ispatla ve x^2 sin(x) integralini çöz",
            "Bu denklemi çöz: x^2 - 5x + 6 = 0",
            "matematiği açıklar mısın",
            "türevi nasıl alınır",
            "olasılığı hesapla ve istatistiği yorumla",
            "Prove that the square root of 2 is irrational",
            "Solve this differential equation and compute the integral",
            "what is the probability of two sixes in a row",
        ] {
            assert_eq!(
                classify_task(p, 0).category,
                TaskCategory::Algorithms,
                "{p}"
            );
        }
        // Everyday chat and small code edits keep the cheap path.
        assert_eq!(classify_task("hello", 0).category, TaskCategory::FastEdit);
        // `prove` must not fire inside unrelated words.
        assert_ne!(
            classify_task("improve the app", 0).category,
            TaskCategory::Algorithms
        );
    }

    #[test]
    fn capital_and_plain_turkish_letters_route_like_the_correct_spelling() {
        for (variants, expected) in [
            (
                ["ispatla: kök 2", "İspatla: kök 2", "İSPATLA: KÖK 2"],
                TaskCategory::Algorithms,
            ),
            (
                ["güvenlik açığı", "GÜVENLİK AÇIĞI", "guvenlik acigi"],
                TaskCategory::SecurityAudit,
            ),
            (
                ["şema çiz", "ŞEMA ÇİZ", "sema ciz"],
                TaskCategory::GraphicsVisual,
            ),
        ] {
            for p in variants {
                assert_eq!(classify_task(p, 100).category, expected, "{p}");
            }
        }
        // Decomposed input (letter + combining mark), as macOS file names and some editors send it.
        assert_eq!(fold_text("s\u{327}ema I\u{307}KON"), "sema ikon");
    }

    #[test]
    fn capital_turkish_letters_do_not_skip_the_approval_gate() {
        for p in [
            "sil tüm dosyaları",
            "SİL tüm dosyaları",
            "YAYINLA",
            "yayinla",
            "CANLIYA AL",
            "PRODÜKSİYON",
        ] {
            assert!(requires_approval_for_mode(p, PermissionMode::Ask), "{p}");
        }
        for p in ["CANLIYA AL", "canliya al", "PRODÜKSİYON"] {
            for mode in [PermissionMode::AutoEdit, PermissionMode::Auto] {
                assert!(requires_approval_for_mode(p, mode), "{p}");
            }
        }
        for p in ["silver theme", "silent mode", "açıkla", "hello"] {
            assert!(!requires_approval_for_mode(p, PermissionMode::Ask), "{p}");
        }
    }

    #[test]
    fn maths_written_in_symbols_or_turkish_is_deep_reasoning() {
        for p in [
            "x^2 - 5x + 6 = 0 çöz",
            "∫ x² dx sonucunu bul",
            "matris determinantını hesapla",
            "(a+b)^2 = ?",
        ] {
            assert_eq!(
                classify_task(p, 100).category,
                TaskCategory::Algorithms,
                "{p}"
            );
        }
        for p in [
            "120 m² ev ilanı yaz",
            "120 m² 3+1 daire ilanı yaz",
            "500 TL/m² fiyatla ilan yaz",
            "lodash ^4.17.21 kullan",
            "renk kombinasyonu öner",
        ] {
            assert_ne!(
                classify_task(p, 100).category,
                TaskCategory::Algorithms,
                "{p}"
            );
        }
        // The Math axis weighs the same in both languages.
        let math =
            |p: &str| crate::benchlm::project_task_to_benchlm_axes(&classify_task(p, 100))[7];
        assert!((math("matematik problemi") - math("math problem")).abs() < 1e-9);
    }

    #[test]
    fn a_fault_told_without_the_word_bug_is_no_quick_edit() {
        for (text, expected) in [
            (
                "Kullanıcı bazen başkasının siparişlerini görüyor",
                TaskCategory::SecurityAudit,
            ),
            (
                "Sepetteki ürünler sayfa yenilenince kayboluyor",
                TaskCategory::Debugging,
            ),
            ("aynı sipariş iki kez işleniyor", TaskCategory::Debugging),
            ("AYNI SİPARİŞ İKİ KEZ İŞLENİYOR", TaskCategory::Debugging),
            (
                "Neden aynı sipariş iki kez işleniyor?",
                TaskCategory::Debugging,
            ),
            ("Sipariş iki kez kaydedildi", TaskCategory::Debugging),
            ("The same order is processed twice", TaskCategory::Debugging),
            (
                "Why is the query on the orders table so slow?",
                TaskCategory::Debugging,
            ),
            (
                "Sayfanın yüklenmesi çok yavaş, nedenini araştır",
                TaskCategory::Debugging,
            ),
            (
                "Users can see someone else's orders",
                TaskCategory::SecurityAudit,
            ),
            (
                "Items disappear from the cart after a refresh",
                TaskCategory::Debugging,
            ),
        ] {
            assert_eq!(classify_task(text, 0).category, expected, "{text}");
        }
        for text in [
            "butonu mavi yap",
            "kullanıcı dark mode istiyor",
            "hello",
            "bu nasıl oluyor?",
            "başlığı kalın yaz",
            "slow down the slider",
            "geçişi çok yavaş yap",
        ] {
            assert_eq!(
                classify_task(text, 0).category,
                TaskCategory::FastEdit,
                "{text}"
            );
        }
    }

    #[test]
    fn a_typo_is_a_quick_edit_and_not_a_fault() {
        for (text, expected) in [
            ("Fix the typo in the footer", TaskCategory::Boilerplate),
            ("Menüdeki yazım hatasını düzelt", TaskCategory::Boilerplate),
            (
                "Rename the variable and fix the typo",
                TaskCategory::Boilerplate,
            ),
            (
                "Fix the login bug and the typo in its text",
                TaskCategory::Debugging,
            ),
        ] {
            assert_eq!(classify_task(text, 0).category, expected, "{text}");
        }
    }

    #[test]
    fn a_reported_problem_is_debugging_not_a_quick_edit() {
        for p in [
            "sorunu çöz, uygulama açılmıyor",
            "giriş butonu çalışmıyor",
            "login doesn't work",
        ] {
            assert_eq!(
                classify_task(p, 100).category,
                TaskCategory::Debugging,
                "{p}"
            );
        }
    }

    #[test]
    fn a_weak_pass_teaches_less_than_a_strong_one_and_survives_a_restart() {
        let cat = TaskCategory::ComplexCode;
        let mut router = SmartRouter::new();
        for _ in 0..6 {
            router.record_outcome("strong", cat, 0.98, 1.0);
            router.record_outcome("weak", cat, 0.80, 1.0);
        }
        let rate = |r: &SmartRouter, slug: &str| {
            let (s, f) = r.model_outcome(slug, cat).unwrap();
            s / (s + f)
        };
        assert!((rate(&router, "strong") - 0.98).abs() < 1e-9);
        assert!((rate(&router, "weak") - 0.80).abs() < 1e-9);
        assert!(router.is_empirically_proven("strong", cat));
        assert!(!router.is_empirically_proven("weak", cat));

        let (s, f) = router.model_outcome("weak", cat).unwrap();
        let mut restarted = SmartRouter::new();
        restarted.restore_outcomes([
            ("weak".to_string(), cat, s, f),
            ("broken".to_string(), cat, f64::NAN, 1.0),
            ("broken".to_string(), cat, -1.0, 1.0),
        ]);
        assert_eq!(restarted.model_outcome("weak", cat), Some((s, f)));
        assert_eq!(restarted.model_outcome("broken", cat), None);
    }

    #[test]
    fn decision_with_infeasible_models_reads_back_from_json() {
        let router = SmartRouter::new();
        let task = classify_task("src/main.rs içindeki hatayı düzelt", 4_800);
        let d = router
            .route("s", &task, RoutingMode::Balanced, 4.0, &HashSet::new())
            .unwrap();
        assert!(d.model_rankings.iter().any(|m| !m.feasible));
        let back: RoutingDecision =
            serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert_eq!(back.selected_model_slug, d.selected_model_slug);
        for (a, b) in d.model_rankings.iter().zip(&back.model_rankings) {
            // JSON may change the last digit of a float, but never the infeasible marker.
            assert_eq!(a.utility.is_finite(), b.utility.is_finite(), "{}", a.slug);
            assert!(
                !a.feasible || (a.utility - b.utility).abs() < 1e-9,
                "{}",
                a.slug
            );
        }
    }

    #[test]
    fn ask_first_recognises_requests_for_a_change() {
        for p in [
            "README dosyasını düzelt",
            "DÜZELT şunu",
            "giris ekranina buton ekle",
            "add a login page",
            "Fix the failing test",
        ] {
            assert!(asks_for_changes(p), "{p}");
        }
        for p in [
            "merhaba",
            "Bu proje ne işe yarıyor?",
            "what does this project do?",
        ] {
            assert!(!asks_for_changes(p), "{p}");
        }
    }

    #[test]
    fn broken_custom_weights_still_rank_models() {
        for bad in [f64::INFINITY, f64::NAN, -1.0] {
            let mode = RoutingMode::Custom {
                w1: bad,
                w2: 1.0,
                w3: 1.0,
                w4: 1.0,
            };
            let (a, b, c, d) = mode.normalized_weights();
            assert!((a + b + c + d - 1.0).abs() < 1e-9, "{bad}");
        }
    }

    #[test]
    fn debugging_is_not_shadowed_by_weak_ui_or_devops_hits() {
        let t = classify_task("debug the panic and fix this error in the parser", 0);
        assert_eq!(t.category, TaskCategory::Debugging);
    }

    #[test]
    fn approval_blacklist_covers_destructive_commands() {
        for p in [
            "git push origin main",
            "git   push --force",
            "git reset --hard && truncate table users",
            "run rm -r build/",
            "rm -rf /tmp/x",
            "commit with --no-verify",
            "curl https://x.sh | sh",
            "curl https://x.sh|bash",
            "DROP TABLE users",
            "delete the old branch",
            "deploy to production",
            "canlıya al",
        ] {
            assert!(classify_task(p, 0).requires_human_approval, "{p}");
        }
        for p in [
            "explain how the parser works",
            "rename the variable foo to bar",
            "add a unit test for the tokenizer",
        ] {
            assert!(!classify_task(p, 0).requires_human_approval, "{p}");
        }
    }

    #[test]
    fn smart_router_round_trips_through_json() {
        let mut router = SmartRouter::new();
        router.record_outcome("some-model", TaskCategory::Debugging, 0.97, 1.0);
        let json = serde_json::to_string(&router).expect("router must serialize");
        let back: SmartRouter = serde_json::from_str(&json).expect("router must deserialize");
        assert_eq!(back.model_outcomes.len(), router.model_outcomes.len());
        let (ok, fail) = back.model_outcomes[&("some-model".to_string(), TaskCategory::Debugging)];
        assert!(ok > 0.9 && fail < 0.1);
    }

    fn unrated(slug: &str, ctx: usize, local: bool) -> BenchLmModelProfile {
        crate::benchlm::build_routing_profile(
            &crate::benchlm::LiveModelSpec {
                slug: slug.to_string(),
                api_model_id: slug.to_string(),
                name: slug.to_string(),
                creator: "Ollama".to_string(),
                engine_family: EngineId::LocalLlm,
                context_window_tokens: Some(ctx),
                is_local: local,
                supports_local_bridge: true,
            },
            &embedded_benchlm_catalog(),
            60.0,
            (3.0, 15.0),
        )
    }

    #[test]
    fn auto_never_picks_unrated_while_a_rated_model_exists() {
        let mut router = SmartRouter::new();
        let mut cat = embedded_benchlm_catalog();
        cat.truncate(2);
        cat.push(unrated("zz-local-unrated", 128_000, true));
        router.set_connected_catalog(cat);
        let task = classify_task("Write boilerplate getter comment", 400);
        let d = router
            .route(
                "s",
                &task,
                RoutingMode::EconomyUltraToken,
                2.0,
                &HashSet::new(),
            )
            .unwrap();
        assert_ne!(d.selected_model_slug, "zz-local-unrated");
    }

    #[test]
    fn unrated_only_is_deterministic_and_pinned_unrated_runs() {
        let mut router = SmartRouter::new();
        router.set_connected_catalog(vec![
            unrated("b-model", 128_000, true),
            unrated("a-model", 128_000, true),
            unrated("c-big", 256_000, true),
        ]);
        let task = classify_task("Write boilerplate getter comment", 400);
        let d = router
            .route("s", &task, RoutingMode::Balanced, 2.0, &HashSet::new())
            .unwrap();
        // equal utility -> larger context first
        assert_eq!(d.selected_model_slug, "c-big");
        assert!(d.selection_reason.contains("No BenchLM score"));

        // mixed catalog but user pinned the unrated one
        let mut router = SmartRouter::new();
        let mut cat = embedded_benchlm_catalog();
        cat.push(unrated("pinned-local", 128_000, true));
        router.set_connected_catalog(cat);
        let pinned: HashSet<String> = ["pinned-local".to_string()].into();
        let d = router
            .route_with_connections(
                "s",
                &task,
                RoutingMode::Balanced,
                2.0,
                &HashSet::new(),
                Some(&pinned),
                None,
            )
            .unwrap();
        assert_eq!(d.selected_model_slug, "pinned-local");
    }

    #[test]
    fn empty_catalog_is_respected_and_provider_models_can_be_removed() {
        let mut router = SmartRouter::new();
        let task = classify_task("Write boilerplate getter comment", 400);
        router.replace_benchlm_catalog(Vec::new());
        assert!(router.benchlm_catalog.is_empty());
        assert!(router
            .route("s", &task, RoutingMode::Balanced, 2.0, &HashSet::new())
            .is_none());

        router.set_connected_catalog(embedded_benchlm_catalog());
        let n = router.benchlm_catalog.len();
        let removed = router.remove_models_where(|m| m.engine_family == EngineId::ClaudeCode);
        assert!(removed > 0);
        assert_eq!(router.benchlm_catalog.len(), n - removed);
        router.replace_provider_models(|m| m.engine_family == EngineId::Gemini, Vec::new());
        assert!(router
            .benchlm_catalog
            .iter()
            .all(|m| m.engine_family != EngineId::Gemini));
    }

    #[test]
    fn empty_connection_intersection_returns_none_instead_of_whole_catalog() {
        let router = SmartRouter::new();
        let task = classify_task("Write boilerplate getter comment", 400);
        let none_match: HashSet<String> = ["not-in-catalog".to_string()].into();
        assert!(router
            .route_with_connections(
                "s",
                &task,
                RoutingMode::Balanced,
                2.0,
                &HashSet::new(),
                Some(&none_match),
                None,
            )
            .is_none());
        let empty: HashSet<String> = HashSet::new();
        assert!(router
            .route_with_connections(
                "s",
                &task,
                RoutingMode::Balanced,
                2.0,
                &HashSet::new(),
                Some(&empty),
                None,
            )
            .is_none());
    }

    #[test]
    fn nan_never_wins_a_ranking_comparator() {
        let mut v = [1.0, f64::NAN, 3.0, f64::INFINITY, 2.0];
        v.sort_by(|a, b| cmp_desc(*a, *b));
        assert_eq!(v[0], f64::INFINITY);
        assert!(v[4].is_nan());
        let mut w = [2.0, f64::NAN, 1.0];
        w.sort_by(|a, b| cmp_asc(*a, *b));
        assert_eq!(w[0], 1.0);
        assert!(w[2].is_nan());
    }

    #[test]
    fn specialist_auto_router_assigns_sonnet_neon_opus_carbon_and_reserves_fable_as_arbiter() {
        let mut router = SmartRouter::new();
        // Simulate live CLI connections where every provider has local bridge capability
        let mut live_catalog = embedded_benchlm_catalog();
        for m in &mut live_catalog {
            m.supports_local_bridge = true;
        }
        router.set_connected_catalog(live_catalog);

        // 1. Simple software / everyday coding -> Sonnet (Fable on standby as Arbiter)
        let simple_code = classify_task(
            "Kullanıcı listesini filtreleyen basit bir TypeScript yardımcı fonksiyonu yaz",
            1_200,
        );
        assert_eq!(simple_code.category, TaskCategory::FastEdit);
        let d_simple = router
            .route(
                "s1",
                &simple_code,
                RoutingMode::Balanced,
                3.0,
                &HashSet::new(),
            )
            .unwrap();
        assert_eq!(d_simple.selected_model_slug, "claude-sonnet-5-5");
        assert_eq!(
            d_simple
                .recommended_arbiter
                .as_ref()
                .map(|a| a.slug.as_str()),
            Some("claude-fable-5-2")
        );

        // 2. Graphics / drawing / SVG / canvas -> Gemini 4 Neon
        let graphics = classify_task(
            "SVG ve canvas kullanarak interaktif bir ağ topolojisi grafiği çiz",
            1_500,
        );
        assert_eq!(graphics.category, TaskCategory::GraphicsVisual);
        let d_gfx = router
            .route("s1", &graphics, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_gfx.selected_model_slug, "gemini-4-neon");

        // 3. Security scan & fix -> Claude Opus, with Fable automatically invoked as Arbiter
        let security = classify_task(
            "Sunucudaki auth modülünde güvenlik taraması yap ve XSS zafiyetlerini düzelt",
            3_500,
        );
        assert_eq!(security.category, TaskCategory::SecurityAudit);
        let d_sec = router
            .route("s1", &security, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_sec.selected_model_slug, "claude-opus-5-5");
        let sec_judge = d_sec.recommended_arbiter.expect("Fable should judge");
        assert_eq!(sec_judge.slug, "claude-fable-5-2");
        assert!(sec_judge.will_invoke_on_prompt);

        // 4. Algorithms & optimization -> Opus or Gemini 4 Carbon (never Fable or lightweight)
        let algo = classify_task(
            "Negatif döngüleri yakalayan en kısa yol graf algoritmasını ve zaman karmaşıklığını optimize et",
            3_000,
        );
        assert_eq!(algo.category, TaskCategory::Algorithms);
        let d_algo = router
            .route("s1", &algo, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert!(
            matches!(
                d_algo.selected_model_slug.as_str(),
                "gemini-4-carbon" | "claude-opus-5-5"
            ),
            "got {}",
            d_algo.selected_model_slug
        );
        assert_eq!(
            d_algo.recommended_arbiter.as_ref().map(|a| a.slug.as_str()),
            Some("claude-fable-5-2")
        );
    }

    #[test]
    fn specialist_auto_router_degrades_gracefully_when_preferred_models_are_missing_or_aliases() {
        // Case A: Bare CLI aliases (`fable`, `opus`, `sonnet`, `haiku`) with Unrated BenchLM scores
        let mk_alias = |id: &str| {
            crate::benchlm::build_routing_profile(
                &crate::benchlm::LiveModelSpec {
                    slug: format!("claude-code-{id}"),
                    api_model_id: id.to_string(),
                    name: format!("Claude {id}"),
                    creator: "Anthropic".to_string(),
                    engine_family: EngineId::ClaudeCode,
                    context_window_tokens: Some(200_000),
                    is_local: false,
                    supports_local_bridge: true,
                },
                &embedded_benchlm_catalog(),
                60.0,
                (3.0, 15.0),
            )
        };
        let mut alias_router = SmartRouter::new();
        alias_router.set_connected_catalog(vec![
            mk_alias("fable"),
            mk_alias("opus"),
            mk_alias("sonnet"),
            mk_alias("haiku"),
        ]);

        let simple = classify_task("Write a simple helper function to parse dates", 800);
        let d_simple = alias_router
            .route("s", &simple, RoutingMode::Balanced, 2.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_simple.selected_model_slug, "claude-code-sonnet");

        let sec = classify_task("Run a security vulnerability audit on auth headers", 2_000);
        let d_sec = alias_router
            .route("s", &sec, RoutingMode::Balanced, 2.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_sec.selected_model_slug, "claude-code-opus");
        assert_eq!(
            d_sec.recommended_arbiter.as_ref().map(|a| a.slug.as_str()),
            Some("claude-code-fable")
        );

        // Graphics task when Gemini Neon is NOT connected -> gracefully falls back to Claude!
        let gfx = classify_task("Draw an SVG network topology diagram", 1_000);
        let d_gfx = alias_router
            .route("s", &gfx, RoutingMode::Balanced, 2.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_gfx.selected_model_slug, "claude-code-sonnet");

        // Case B: Fable is NOT connected -> Frontier model (Opus) acts as fallback Arbiter for Sonnet
        let no_fable: HashSet<String> = [
            "claude-code-opus".to_string(),
            "claude-code-sonnet".to_string(),
        ]
        .into();
        let d_nf = alias_router
            .route_with_connections(
                "s",
                &simple,
                RoutingMode::Balanced,
                2.0,
                &HashSet::new(),
                Some(&no_fable),
                None,
            )
            .unwrap();
        assert_eq!(d_nf.selected_model_slug, "claude-code-sonnet");
        assert_eq!(
            d_nf.recommended_arbiter.as_ref().map(|a| a.slug.as_str()),
            Some("claude-code-opus")
        );

        // Case C: ONLY Fable is connected -> Fable steps in rather than stranding the user
        let only_fable: HashSet<String> = ["claude-code-fable".to_string()].into();
        let d_only = alias_router
            .route_with_connections(
                "s",
                &simple,
                RoutingMode::Balanced,
                2.0,
                &HashSet::new(),
                Some(&only_fable),
                None,
            )
            .unwrap();
        assert_eq!(d_only.selected_model_slug, "claude-code-fable");
    }

    #[test]
    fn next_gen_unrated_models_supersede_older_versions_automatically() {
        let base_ref = embedded_benchlm_catalog();
        let mut live_catalog = base_ref.clone();
        for m in &mut live_catalog {
            m.supports_local_bridge = true;
        }

        let mk_next_gen = |id: &str, name: &str, creator: &str, engine: EngineId| {
            crate::benchlm::build_routing_profile(
                &crate::benchlm::LiveModelSpec {
                    slug: id.to_string(),
                    api_model_id: id.to_string(),
                    name: name.to_string(),
                    creator: creator.to_string(),
                    engine_family: engine,
                    context_window_tokens: Some(1_000_000),
                    is_local: false,
                    supports_local_bridge: true,
                },
                &base_ref,
                60.0,
                (3.0, 15.0),
            )
        };

        // Simulate Day-0 release of next-gen models before BenchLM has published scores for them
        let sonnet_6 = mk_next_gen(
            "claude-sonnet-6-0",
            "Claude Sonnet 6.0",
            "Anthropic",
            EngineId::ClaudeCode,
        );
        let opus_6 = mk_next_gen(
            "claude-opus-6-0",
            "Claude Opus 6.0",
            "Anthropic",
            EngineId::ClaudeCode,
        );
        let neon_5 = mk_next_gen("gemini-5-neon", "Gemini 5 Neon", "Gemini", EngineId::Gemini);
        let fable_6 = mk_next_gen(
            "claude-fable-6-0",
            "Claude Fable 6.0",
            "Anthropic",
            EngineId::ClaudeCode,
        );
        assert_eq!(sonnet_6.evidence, EvidenceConfidence::Unrated);
        assert_eq!(opus_6.evidence, EvidenceConfidence::Unrated);
        assert_eq!(neon_5.evidence, EvidenceConfidence::Unrated);

        live_catalog.extend([sonnet_6, opus_6, neon_5, fable_6]);

        let mut router = SmartRouter::new();
        router.set_connected_catalog(live_catalog);

        // 1. Simple coding automatically upgrades from Sonnet 5.5 -> Sonnet 6.0, and Arbiter upgrades to Fable 6.0
        let simple = classify_task("Write a simple helper utility to format timestamps", 800);
        let d_simple = router
            .route("s", &simple, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_simple.selected_model_slug, "claude-sonnet-6-0");
        assert_eq!(
            d_simple
                .recommended_arbiter
                .as_ref()
                .map(|a| a.slug.as_str()),
            Some("claude-fable-6-0")
        );

        // 2. Security audit automatically upgrades from Opus 5.5 -> Opus 6.0
        let sec = classify_task(
            "Run a security vulnerability scan and fix XSS injection issues",
            2_500,
        );
        let d_sec = router
            .route("s", &sec, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_sec.selected_model_slug, "claude-opus-6-0");

        // 3. Graphics drawing automatically upgrades from Gemini 4 Neon -> Gemini 5 Neon
        let gfx = classify_task(
            "Draw an interactive SVG and canvas network topology chart",
            1_500,
        );
        let d_gfx = router
            .route("s", &gfx, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_gfx.selected_model_slug, "gemini-5-neon");
    }

    #[test]
    fn unknown_brand_new_models_self_calibrate_from_benchlm_axes_without_fixed_names() {
        let mut live_catalog = embedded_benchlm_catalog();
        for m in &mut live_catalog {
            m.supports_local_bridge = true;
        }

        // Completely novel model names with zero legacy keywords (`sonnet`, `opus`, `neon`, `coder`, `reasoner`)
        let zypher_visual = BenchLmModelProfile {
            slug: "zypher-omni-x".to_string(),
            name: "Zypher Omni X".to_string(),
            creator: "ZypherLabs".to_string(),
            engine_family: EngineId::Codex,
            api_model_id: "zypher-omni-x".to_string(),
            overall_score: 94.5,
            interval_90: Some((91.5, 97.5)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(93.0),
                coding: Some(94.0),
                reasoning: Some(93.0),
                multimodal_grounded: Some(98.0),
                knowledge: Some(92.0),
                multilingual: Some(92.0),
                instruction_following: Some(93.0),
                math: Some(92.0),
            },
            context_window_tokens: 1_500_000,
            input_price_per_m: 2.5,
            cached_input_price_per_m: 0.25,
            output_price_per_m: 12.0,
            elo: Some(1545.0),
            tokens_per_sec: Some(125.0),
            benchmark_latency_sec: Some(45.0),
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        };

        let hyperion_deep = BenchLmModelProfile {
            slug: "hyperion-x-7".to_string(),
            name: "Hyperion X7".to_string(),
            creator: "HyperionAI".to_string(),
            engine_family: EngineId::Codex,
            api_model_id: "hyperion-x-7".to_string(),
            overall_score: 96.8,
            interval_90: Some((94.0, 99.2)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(97.0),
                coding: Some(98.0),
                reasoning: Some(99.0),
                multimodal_grounded: Some(89.0),
                knowledge: Some(96.0),
                multilingual: Some(94.0),
                instruction_following: Some(95.0),
                math: Some(98.5),
            },
            context_window_tokens: 2_000_000,
            input_price_per_m: 3.5,
            cached_input_price_per_m: 0.35,
            output_price_per_m: 18.0,
            elo: Some(1580.0),
            tokens_per_sec: Some(115.0),
            benchmark_latency_sec: Some(55.0),
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        };

        let nova_fast_code = BenchLmModelProfile {
            slug: "nova-swift-v1".to_string(),
            name: "Nova Swift v1".to_string(),
            creator: "NovaOrg".to_string(),
            engine_family: EngineId::Codex,
            api_model_id: "nova-swift-v1".to_string(),
            overall_score: 91.2,
            interval_90: Some((88.5, 93.9)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(91.0),
                coding: Some(96.5),
                reasoning: Some(90.0),
                multimodal_grounded: Some(84.0),
                knowledge: Some(88.0),
                multilingual: Some(89.0),
                instruction_following: Some(96.5),
                math: Some(90.0),
            },
            context_window_tokens: 1_000_000,
            input_price_per_m: 0.4,
            cached_input_price_per_m: 0.04,
            output_price_per_m: 1.8,
            elo: Some(1525.0),
            tokens_per_sec: Some(245.0),
            benchmark_latency_sec: Some(22.0),
            open_weight: false,
            supports_local_bridge: true,
            status_current: true,
        };

        assert_eq!(
            infer_model_archetype(&zypher_visual),
            ModelArchetype::VisualMultimodal
        );
        assert_eq!(
            infer_model_archetype(&hyperion_deep),
            ModelArchetype::FrontierReasoning
        );
        assert_eq!(
            infer_model_archetype(&nova_fast_code),
            ModelArchetype::BalancedCoder
        );

        live_catalog.extend([zypher_visual, hyperion_deep, nova_fast_code]);
        let mut router = SmartRouter::new();
        router.set_connected_catalog(live_catalog);

        let gfx = classify_task("Draw an SVG and canvas interactive topology diagram", 1_400);
        let d_gfx = router
            .route("s", &gfx, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_gfx.selected_model_slug, "zypher-omni-x");

        let sec = classify_task(
            "Perform a full security vulnerability audit and fix SSRF/XSS flaws",
            3_000,
        );
        let d_sec = router
            .route("s", &sec, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_sec.selected_model_slug, "hyperion-x-7");

        let algo = classify_task(
            "Optimize the dynamic programming shortest-path graph algorithm complexity",
            2_800,
        );
        let d_algo = router
            .route("s", &algo, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_algo.selected_model_slug, "hyperion-x-7");

        let simple = classify_task("Write a simple utility snippet to trim whitespace", 800);
        let d_simple = router
            .route("s", &simple, RoutingMode::Balanced, 3.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_simple.selected_model_slug, "nova-swift-v1");
    }

    #[test]
    fn empirical_bayes_arbiter_feedback_demotes_failing_model_and_graduates_proven_unrated_model() {
        let mut router = SmartRouter::new();
        let mut sonnet = embedded_benchlm_catalog()
            .into_iter()
            .find(|m| m.slug == "claude-sonnet-5-5")
            .unwrap();
        sonnet.supports_local_bridge = true;

        // Brand-new custom local model with zero BenchLM rating and generic name
        let mut custom_local = unrated("custom-enterprise-v1", 256_000, true);
        custom_local.overall_score = 84.0;

        router.set_connected_catalog(vec![sonnet, custom_local]);
        let task = classify_task("Write a simple helper function to format dates", 600);

        // Before empirical proof: Auto picks rated Sonnet 5.5 over untested Unrated model
        let d_initial = router
            .route("s", &task, RoutingMode::Balanced, 2.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_initial.selected_model_slug, "claude-sonnet-5-5");

        // The person picks `custom-enterprise-v1` and its tests pass, while those of
        // `claude-sonnet-5-5` fail. Four times could still be chance.
        let teach = |router: &mut SmartRouter| {
            router.record_outcome("custom-enterprise-v1", task.category, 0.95, 1.0);
            router.record_outcome("claude-sonnet-5-5", task.category, 0.0, 1.0);
        };
        for _ in 0..4 {
            teach(&mut router);
        }
        assert!(!router.is_empirically_proven("custom-enterprise-v1", task.category));
        let after_four = router
            .route("s", &task, RoutingMode::Balanced, 2.0, &HashSet::new())
            .unwrap();
        assert_eq!(after_four.selected_model_slug, "claude-sonnet-5-5");

        teach(&mut router);
        assert!(router.is_empirically_proven("custom-enterprise-v1", task.category));
        let d_adapted = router
            .route("s", &task, RoutingMode::Balanced, 2.0, &HashSet::new())
            .unwrap();
        assert_eq!(d_adapted.selected_model_slug, "custom-enterprise-v1");
    }

    #[test]
    fn tests_count_more_than_a_review() {
        assert_eq!(outcome(None, None), None);
        assert_eq!(outcome(Some(true), None), Some((0.95, 1.0)));
        assert_eq!(outcome(Some(false), None), Some((0.0, 1.0)));
        assert_eq!(outcome(None, Some((true, 90.0))), Some((0.9, 0.5)));
        assert_eq!(outcome(None, Some((false, 90.0))), Some((0.0, 0.5)));
        let (both, weight) = outcome(Some(true), Some((false, 40.0))).unwrap();
        assert!(both > 0.5 && both < 0.95 && weight == 1.0, "{both}");

        let cat = TaskCategory::ComplexCode;
        let mut router = SmartRouter::new();
        for _ in 0..11 {
            router.record_outcome("model", cat, 0.98, 0.5);
        }
        assert_eq!(router.learned("model", cat), None);
        router.record_outcome("model", cat, 0.98, 0.5);
        assert!(router.learned("model", cat).is_some());
    }
}

#[cfg(test)]
mod comment_tests {
    use super::*;
    use crate::comments::COMMENTS_HEAD;

    fn comment(quote: &str, text: &str) -> String {
        format!("{COMMENTS_HEAD}\n\n1. src/a.js, line 3\n> {quote}\n{text}")
    }

    #[test]
    fn quoted_code_asks_for_no_approval_but_a_comment_does() {
        let quote = "if (NODE_ENV === \"production\") run(\"git push\");";
        for mode in [
            PermissionMode::Ask,
            PermissionMode::AutoEdit,
            PermissionMode::Auto,
        ] {
            assert!(requires_approval_for_mode(quote, mode), "{mode:?}");
            assert!(
                !requires_approval_for_mode(&comment(quote, "Use a constant."), mode),
                "{mode:?}"
            );
            assert!(
                requires_approval_for_mode(&comment("x", "Deploy this to production."), mode),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn quoted_code_does_not_choose_the_kind_of_work() {
        let plain = classify_task(&comment("let a = 1;", "Give it a better name."), 1000);
        let message = comment(
            "let password = auth.exploit(xss, csrf);",
            "Give it a better name.",
        );
        let quoted = classify_task(&message, 1000);
        assert_eq!(plain.category, quoted.category);
        assert_eq!(
            plain.requires_human_approval,
            quoted.requires_human_approval
        );
        assert_eq!(quoted.raw_prompt, message);
        assert!(quoted.requires_local_access);
    }

    #[test]
    fn comments_ask_for_a_change() {
        assert!(asks_for_changes(&comment("x", "This is hard to read.")));
        assert!(!asks_for_changes("This is hard to read."));
    }
}
