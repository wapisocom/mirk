use crate::auth_detect::{self, AuthEnv, AuthReport, AuthSource, AuthState};
use crate::model_discovery::{
    credentials_from_env, discoverer_for, discovery_http_client_with, ollama_base_from_host,
    DiscoveredModel, DiscoveryErrorKind, DiscoveryOutcome, ModelDiscovery, ModelSource,
    OllamaDiscovery, ProviderCredentials, RunnableVia,
};
use anyhow::{Context, Result};
use mirk_core::file_changes::{FileKind, Sight};
use mirk_core::{
    build_routing_profile, build_routing_profiles, embedded_benchlm_catalog, match_live_model,
    BenchLmModelProfile, EffortLevel, EngineId, LiveModelSpec, UNRATED_PRIOR,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::agents::child::{inherited_api_key_vars, use_own_sign_in};
use crate::agents::{
    self, Access, AgentError, AgentEvent, AgentKind, Decision, TurnHandle, TurnOutcome,
    TurnRequest, TurnStatus,
};
use crate::sdk_bin::{cli_command, ProcessTreeGuard};
use crate::session_importer::redact_sensitive_text;
use crate::tool_install::Tool;

/// Official AI Company / Agent SDK & Inference API providers supported by Mirk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    Antigravity,
    ClaudeCode,
    OpenAiCodex,
    GoogleGemini,
    MorseApi,
    OllamaLocal,
}

impl ProviderId {
    pub const ALL: [Self; 6] = [
        Self::Antigravity,
        Self::ClaudeCode,
        Self::OpenAiCodex,
        Self::GoogleGemini,
        Self::MorseApi,
        Self::OllamaLocal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude_code",
            Self::OpenAiCodex => "openai_codex",
            Self::GoogleGemini => "google_gemini",
            Self::MorseApi => "morse_api",
            Self::OllamaLocal => "ollama_local",
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "antigravity" | "agy" => Some(Self::Antigravity),
            "claude_code" | "claude" | "anthropic" => Some(Self::ClaudeCode),
            "openai_codex" | "open_ai_codex" | "codex" | "openai" | "chatgpt" => {
                Some(Self::OpenAiCodex)
            }
            "google_gemini" | "gemini" | "google" => Some(Self::GoogleGemini),
            "morse_api" | "morse" | "trymorse" => Some(Self::MorseApi),
            "ollama_local" | "ollama" | "local" => Some(Self::OllamaLocal),
            _ => None,
        }
    }

    pub fn company_name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::ClaudeCode => "Claude",
            Self::OpenAiCodex => "OpenAI",
            Self::GoogleGemini => "Gemini",
            Self::MorseApi => "Morse",
            Self::OllamaLocal => "Ollama",
        }
    }

    pub fn sdk_label(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity (AGY Desktop & Local SDK)",
            Self::ClaudeCode => "Claude Code SDK (@anthropic-ai/claude-code)",
            Self::OpenAiCodex => "OpenAI Codex SDK (@openai/codex · ChatGPT OAuth)",
            Self::GoogleGemini => "Google Gemini SDK (@google/gemini-cli · Google OAuth)",
            Self::MorseApi => "Morse Private Inference API (inference.trymorse.ai/v1)",
            Self::OllamaLocal => "Ollama Local Runtime (127.0.0.1:11434)",
        }
    }

    /// `source_agent` ids of the local chat histories that belong to this company.
    pub fn history_sources(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &["antigravity"],
            Self::ClaudeCode => &["claude_code", "claude_app"],
            Self::OpenAiCodex => &["codex_cli"],
            Self::GoogleGemini => &["gemini_cli"],
            Self::MorseApi => &[],
            Self::OllamaLocal => &["ollama_app"],
        }
    }

    /// Reverse of [`Self::history_sources`].
    pub fn for_history_source(source_agent: &str) -> Option<Self> {
        if source_agent == "morse_api" {
            return Some(Self::MorseApi);
        }
        Self::ALL
            .into_iter()
            .find(|p| p.history_sources().contains(&source_agent))
    }

    pub fn engine_family(self) -> EngineId {
        match self {
            Self::Antigravity => EngineId::Gemini,
            Self::ClaudeCode => EngineId::ClaudeCode,
            Self::OpenAiCodex => EngineId::Codex,
            Self::GoogleGemini => EngineId::Gemini,
            Self::MorseApi => EngineId::Codex,
            Self::OllamaLocal => EngineId::LocalLlm,
        }
    }
}

/// A model a provider can run. Scores are `None` unless an EXACT BenchLM match supplied them
/// (see [`apply_benchlm_scores`]); nothing here is estimated.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModelSpec {
    pub slug: String,
    pub api_model_id: String,
    pub name: String,
    pub provider_id: ProviderId,
    pub company: String,
    #[serde(default)]
    pub overall_score: Option<f64>,
    #[serde(default)]
    pub coding_score: Option<f64>,
    #[serde(default)]
    pub reasoning_score: Option<f64>,
    pub context_window_tokens: usize,
    pub supports_effort: bool,
    /// Where the entry came from (live / cli_cache / alias / last_good / fallback).
    #[serde(default)]
    pub source: ModelSource,
    /// Through which path a chat with this model can run.
    #[serde(default)]
    pub runnable_via: RunnableVia,
    /// Slug of the exactly matching BenchLM entry, if any.
    #[serde(default)]
    pub benchlm_match: Option<String>,
    #[serde(default)]
    pub deprecated: bool,
    /// Dated snapshot of a model that also has an undated alias (off by default).
    #[serde(default)]
    pub snapshot: bool,
    /// Listed from a cache that is older than its refresh interval.
    #[serde(default)]
    pub stale: bool,
    /// Effort levels the provider itself reported (lowercase); empty when not reported.
    #[serde(default)]
    pub effort_levels: Vec<String>,
    /// One-line description from the provider (e.g. Claude Code's model menu).
    #[serde(default)]
    pub description: Option<String>,
    /// Secondary "More models" drawer tier.
    #[serde(default)]
    pub more_models: bool,
    /// Visible in the catalog, but gated by a restricted verification program on this account.
    #[serde(default)]
    pub restricted: bool,
    /// Human-readable reason shown when `restricted` is true.
    #[serde(default)]
    pub restriction_reason: Option<String>,
    /// Supplemented from the official catalog onto a shorter CLI/API menu.
    #[serde(default)]
    pub supplemental: bool,
}

impl ProviderModelSpec {
    /// The effort that this chat transport can actually request from the model.
    /// An unsupported automatic suggestion leaves the provider's own setting intact.
    pub fn chat_effort(
        &self,
        requested: Option<EffortLevel>,
        suggested: Option<EffortLevel>,
    ) -> Result<Option<EffortLevel>> {
        let Some(level) = requested.or(suggested) else {
            return Ok(None);
        };
        let supported = self.supports_effort
            && match self.provider_id {
                ProviderId::OpenAiCodex => true,
                ProviderId::ClaudeCode => {
                    if self.effort_levels.is_empty() {
                        level != EffortLevel::Max
                            || self.api_model_id.contains("opus")
                            || self.api_model_id.contains("fable")
                            || self.api_model_id.contains("mythos")
                    } else {
                        let want = level.label().to_ascii_lowercase();
                        self.effort_levels.contains(&want)
                    }
                }
                ProviderId::OllamaLocal => {
                    is_gpt_oss(&self.api_model_id) && level != EffortLevel::Max
                }
                ProviderId::MorseApi => {
                    if self.effort_levels.is_empty() {
                        true
                    } else {
                        let want = level.label().to_ascii_lowercase();
                        self.effort_levels.contains(&want)
                            || (level == EffortLevel::Medium
                                && self.effort_levels.iter().any(|e| e == "high"))
                    }
                }
                ProviderId::Antigravity => {
                    let want = level.label().to_ascii_lowercase();
                    self.effort_levels.contains(&want)
                }
                ProviderId::GoogleGemini => false,
            };
        if !supported && requested.is_some() {
            anyhow::bail!(
                "{} does not support requesting {} effort through its {} chat connection. Select Auto to use the provider default.",
                self.name, level.label(), self.provider_id.sdk_label()
            );
        }
        Ok(supported.then_some(level))
    }

    /// `true` when the entry comes from a live listing; fallbacks/aliases are "not live".
    pub fn is_live(&self) -> bool {
        self.source.is_live()
    }

    /// Whether the user's on/off switch should start enabled for a newly seen model.
    pub fn default_enabled(&self) -> bool {
        !self.deprecated && !self.snapshot && !self.restricted && !self.supplemental
    }

    /// Provider-independent description used for BenchLM matching and routing profiles.
    pub fn to_live_spec(&self) -> LiveModelSpec {
        let is_local = self.provider_id == ProviderId::OllamaLocal;
        LiveModelSpec {
            slug: self.slug.clone(),
            api_model_id: self.api_model_id.clone(),
            name: self.name.clone(),
            creator: self.company.clone(),
            engine_family: self.provider_id.engine_family(),
            context_window_tokens: (self.context_window_tokens > 0)
                .then_some(self.context_window_tokens),
            is_local,
            supports_local_bridge: true,
        }
    }

    /// Routing profile for this model using the embedded BenchLM catalog: an exact match
    /// copies the BenchLM evidence, otherwise the model is `Unrated` (penalised prior, no
    /// invented price / Elo / throughput). Prefer [`build_provider_routing_profiles`] with the
    /// freshest catalog when routing several models at once.
    pub fn to_benchlm_profile(&self) -> BenchLmModelProfile {
        build_routing_profile(
            &self.to_live_spec(),
            &embedded_benchlm_catalog(),
            UNRATED_PRIOR,
            (3.0, 15.0),
        )
    }
}

fn is_gpt_oss(model_id: &str) -> bool {
    let name = model_id.rsplit('/').next().unwrap_or(model_id);
    name.split(':').next() == Some("gpt-oss")
}

/// Routing profiles for `models` against `catalog`, with per-provider priors for unrated models.
pub fn build_provider_routing_profiles(
    models: &[ProviderModelSpec],
    catalog: &[BenchLmModelProfile],
) -> Vec<BenchLmModelProfile> {
    let specs: Vec<LiveModelSpec> = models.iter().map(ProviderModelSpec::to_live_spec).collect();
    build_routing_profiles(&specs, catalog)
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

/// Fills `overall/coding/reasoning` and `benchlm_match` from an EXACT BenchLM match; models
/// without a match keep `None` scores. No fuzzy matching.
pub fn apply_benchlm_scores(models: &mut [ProviderModelSpec], catalog: &[BenchLmModelProfile]) {
    for m in models {
        match match_live_model(&m.api_model_id, &m.name, catalog) {
            Some(b) => {
                m.overall_score = Some(b.overall_score);
                m.coding_score = b.categories.coding;
                m.reasoning_score = b.categories.reasoning;
                m.benchlm_match = Some(b.slug.clone());
            }
            None => {
                m.overall_score = None;
                m.coding_score = None;
                m.reasoning_score = None;
                m.benchlm_match = None;
            }
        }
    }
}

fn slug_for(provider: ProviderId, api_id: &str) -> String {
    let body: String = api_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let body = body.trim_matches('-').to_string();
    let prefix = match provider {
        ProviderId::ClaudeCode => "claude-",
        ProviderId::OpenAiCodex => "codex-",
        ProviderId::GoogleGemini => "gemini-",
        ProviderId::MorseApi => "morse-",
        ProviderId::OllamaLocal => "ollama-",
        ProviderId::Antigravity => "agy-",
    };
    if body.starts_with(prefix) {
        body
    } else {
        format!("{prefix}{body}")
    }
}

/// Converts discovery results into model specs (unique slugs, no scores).
pub fn specs_from_discovered(
    provider: ProviderId,
    models: &[DiscoveredModel],
) -> Vec<ProviderModelSpec> {
    let default_ctx = match provider {
        ProviderId::ClaudeCode | ProviderId::OpenAiCodex => 200_000,
        _ => 128_000,
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(models.len());
    for m in models {
        let base = m
            .slug_hint
            .clone()
            .unwrap_or_else(|| slug_for(provider, &m.api_model_id));
        let mut slug = base.clone();
        let mut n = 2;
        while !seen.insert(slug.clone()) {
            slug = format!("{base}-{n}");
            n += 1;
        }
        out.push(ProviderModelSpec {
            slug,
            api_model_id: m.api_model_id.clone(),
            name: m.display_name.clone(),
            provider_id: provider,
            company: provider.company_name().to_string(),
            overall_score: None,
            coding_score: None,
            reasoning_score: None,
            context_window_tokens: m.context_window_tokens.unwrap_or(default_ctx),
            supports_effort: match provider {
                // Only what Claude Code itself reported: an unverified alias never enables it.
                ProviderId::ClaudeCode => m.supports_effort == Some(true),
                ProviderId::OpenAiCodex => m.supports_thinking == Some(true),
                ProviderId::MorseApi => m.supports_effort == Some(true),
                ProviderId::OllamaLocal => is_gpt_oss(&m.api_model_id),
                // Gemini's headless CLI exposes no per-turn effort option. Model-level
                // thinking support alone does not make it controllable from this CLI.
                ProviderId::GoogleGemini => false,
                ProviderId::Antigravity => !m.effort_levels.is_empty(),
            },
            source: m.source,
            runnable_via: m.runnable_via,
            benchlm_match: None,
            deprecated: m.deprecated,
            snapshot: m.snapshot,
            stale: m.stale,
            effort_levels: m.effort_levels.clone(),
            description: m.description.clone(),
            more_models: m.more_models,
            restricted: m.restricted,
            restriction_reason: m.restriction_reason.clone(),
            supplemental: m.supplemental,
        });
    }
    out
}

/// How a provider's model list was obtained (safe to send to the UI: no credentials).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderDiscoveryInfo {
    pub source: ModelSource,
    /// `false` for static fallbacks / aliases: the UI shows "not live".
    pub live: bool,
    pub stale: bool,
    pub error_kind: Option<DiscoveryErrorKind>,
    pub fetched_at: Option<String>,
    pub count: usize,
}

impl ProviderDiscoveryInfo {
    pub fn from_outcome(o: &DiscoveryOutcome) -> Self {
        Self {
            source: o.source,
            live: o.source.is_live() && o.error.is_none(),
            stale: o.stale,
            error_kind: o.error,
            fetched_at: Some(o.fetched_at.to_rfc3339()),
            count: o.models.len(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProbeReport {
    pub provider_id: ProviderId,
    pub company_name: String,
    pub sdk_label: String,
    pub installed: bool,
    pub authenticated: bool,
    pub enabled: bool,
    pub ready: bool,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    pub auth_detail: String,
    pub install_hint: String,
    pub login_hint: String,
    pub models: Vec<ProviderModelSpec>,
    /// Installed desktop (GUI) app of this company, if detected (e.g. Claude for Windows).
    #[serde(default)]
    pub desktop_app: Option<String>,
    /// How `models` was obtained. Never contains credentials.
    #[serde(default)]
    pub discovery: Option<ProviderDiscoveryInfo>,
    /// An API key for this provider is present (the key itself is never exposed).
    #[serde(default)]
    pub has_api_key: bool,
    /// Non-secret display prefix of a configured API key (e.g. `sk_morse_4fQx…`).
    #[serde(default)]
    pub api_key_prefix: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkActionOutcome {
    pub provider_id: ProviderId,
    pub action: String,
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ProviderTurnOutput {
    pub content: String,
    pub provider_id: ProviderId,
    pub model_slug: String,
    pub model_name: String,
    pub git_diff: Option<RealGitDiff>,
    /// How much of the changes is known.
    pub sight: Sight,
    /// Provider-side conversation id (Claude Code `session_id`) so later turns can resume
    /// the same session and the session can be opened in the Claude desktop app.
    pub provider_session_id: Option<String>,
    /// True when the agent exhausted its per-pass tool-round budget and may need a continuation pass.
    pub hit_round_limit: bool,
    /// It ended before it was done, so `content` is only a part.
    pub is_stopped: bool,
    /// Tokens and cost of this turn, when the provider reports them to Mirk (Morse).
    pub usage: Option<crate::morse_agent::MorseUsage>,
}

pub use crate::provider_setup::{install_provider_sdk, launch_provider_sdk_login};
pub use crate::sdk_bin::locate_sdk_binary;
use crate::sdk_bin::{apply_no_window_std, apply_no_window_tokio, user_home_dir};
pub use crate::turn_diff::RealGitDiff;
use crate::turn_diff::{
    files_of, is_same, lines_changed_in, nearest, parse_git_diff_output, sections_of, text_before,
    with_both, FileChange, Texts, CHANGED_UNSEEN, GONE_UNSEEN, NEW_UNSEEN, SAME_LINES,
};

fn scan_start_menu_shortcuts(dir: &Path, names_lower: &[String], depth: usize) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if depth > 0 {
                subdirs.push(p);
            }
            continue;
        }
        let is_lnk = p
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| x.eq_ignore_ascii_case("lnk"))
            .unwrap_or(false);
        if !is_lnk {
            continue;
        }
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().trim().to_lowercase())
            .unwrap_or_default();
        if names_lower.contains(&stem) {
            return Some(p);
        }
    }
    for sd in subdirs {
        if let Some(found) = scan_start_menu_shortcuts(&sd, names_lower, depth - 1) {
            return Some(found);
        }
    }
    None
}

/// Detects an installed desktop (GUI) application by its display name(s), e.g. `["Claude"]`.
/// Windows: Start Menu shortcuts (user + all users), `%LOCALAPPDATA%\Programs\<Name>\<Name>.exe`,
/// `%ProgramFiles%\<Name>\<Name>.exe`, MSIX packages under `%LOCALAPPDATA%\Packages`.
/// macOS: `/Applications/<Name>.app` and `~/Applications/<Name>.app`.
pub fn detect_desktop_app(display_names: &[&str], extra_candidates: &[PathBuf]) -> Option<PathBuf> {
    for c in extra_candidates {
        if c.exists() {
            return Some(c.clone());
        }
    }
    let names_lower: Vec<String> = display_names.iter().map(|n| n.to_lowercase()).collect();

    let mut start_menus = Vec::new();
    // Built component by component so the shown path never mixes `\` and `/` on Windows.
    let start_menu_tail = |root: std::ffi::OsString| {
        ["Microsoft", "Windows", "Start Menu", "Programs"]
            .iter()
            .fold(PathBuf::from(root), |p, part| p.join(part))
    };
    if let Some(appdata) = std::env::var_os("APPDATA") {
        start_menus.push(start_menu_tail(appdata));
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        start_menus.push(start_menu_tail(pd));
    }
    for sm in &start_menus {
        if let Some(found) = scan_start_menu_shortcuts(sm, &names_lower, 3) {
            return Some(found);
        }
    }

    let mut program_roots = Vec::new();
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        program_roots.push(PathBuf::from(la).join("Programs"));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(pf) = std::env::var_os(var) {
            program_roots.push(PathBuf::from(pf));
        }
    }
    for root in &program_roots {
        for name in display_names {
            let exe = root.join(name).join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }

    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        if let Ok(rd) = std::fs::read_dir(PathBuf::from(la).join("Packages")) {
            for entry in rd.flatten() {
                let pkg = entry.file_name().to_string_lossy().to_lowercase();
                let family = pkg.split('_').next().unwrap_or("");
                let last = family.rsplit('.').next().unwrap_or("");
                if names_lower.iter().any(|n| *n == family || *n == last) {
                    return Some(entry.path());
                }
            }
        }
    }

    let home = user_home_dir();
    for name in display_names {
        for base in [PathBuf::from("/Applications"), home.join("Applications")] {
            let app = base.join(format!("{name}.app"));
            if app.is_dir() {
                return Some(app);
            }
        }
    }
    None
}

fn path_is_launchable_app(p: &Path) -> bool {
    let ext = p
        .extension()
        .and_then(|x| x.to_str())
        .map(|x| x.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "exe" | "lnk" | "app" | "cmd" | "bat") || p.is_file()
}

/// Opens a desktop app / shortcut detached from Mirk (no console window).
pub(crate) fn launch_desktop_path(p: &Path) -> bool {
    if !path_is_launchable_app(p) {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.arg("/C").arg("start").arg("").arg(p);
        apply_no_window_std(&mut cmd);
        cmd.spawn().is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(p).spawn().is_ok()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::process::Command::new(p).spawn().is_ok()
    }
}

pub(crate) fn display_path(p: &Path) -> String {
    p.to_string_lossy().to_string()
}

/// Runs a short-lived probe command with a hard wall-clock limit (the child is killed on
/// timeout) so a hung CLI cannot stall provider probing.
fn probe_output_with_timeout(
    mut cmd: std::process::Command,
    timeout: Duration,
) -> Option<std::process::Output> {
    use std::io::Read;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = stdout.as_mut() {
            let _ = o.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                // An npm launcher is `cmd.exe`; ending only that leaves its Node process running.
                crate::sdk_bin::kill_process_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    Some(std::process::Output {
        status,
        stdout: out_thread.join().unwrap_or_default(),
        stderr: err_thread.join().unwrap_or_default(),
    })
}

/// Size and modification time of an executable: changes when the tool is updated.
type FileStamp = (std::time::SystemTime, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// How long a `--version` answer is trusted even when the executable looks unchanged (an npm
/// shim keeps its stamp while the package behind it is replaced).
const VERSION_CACHE_TTL: Duration = Duration::from_secs(600);

/// Remembers `--version` answers. Starting a Node based CLI costs seconds on Windows, the
/// answer only changes when the tool is updated, and the Providers list asks on every load.
#[derive(Default)]
struct VersionCache {
    entries: HashMap<(PathBuf, String), (FileStamp, Instant, String)>,
    /// When a tool last failed to answer, and how long it was given.
    failures: HashMap<(PathBuf, String), (Instant, Duration)>,
}

/// How long a tool that did not answer is left alone. Every message to a model asks for the
/// provider list; without this each of them waits for the same slow tool again.
const VERSION_FAILURE_TTL: Duration = Duration::from_secs(120);

impl VersionCache {
    fn get(&self, bin: &Path, arg: &str, stamp: FileStamp, now: Instant) -> Option<String> {
        let (seen, at, value) = self.entries.get(&(bin.to_path_buf(), arg.to_string()))?;
        (*seen == stamp && now.saturating_duration_since(*at) < VERSION_CACHE_TTL)
            .then(|| value.clone())
    }

    /// The last answer of this very file, however old.
    fn get_stale(&self, bin: &Path, arg: &str, stamp: FileStamp) -> Option<String> {
        let (seen, _, value) = self.entries.get(&(bin.to_path_buf(), arg.to_string()))?;
        (*seen == stamp).then(|| value.clone())
    }

    fn put(&mut self, bin: &Path, arg: &str, stamp: FileStamp, now: Instant, value: String) {
        let key = (bin.to_path_buf(), arg.to_string());
        self.failures.remove(&key);
        self.entries.insert(key, (stamp, now, value));
    }

    fn put_failure(&mut self, bin: &Path, arg: &str, now: Instant, limit: Duration) {
        self.failures
            .insert((bin.to_path_buf(), arg.to_string()), (now, limit));
    }

    /// Whether the tool failed a moment ago although it had at least `limit` to answer.
    fn failed_recently(&self, bin: &Path, arg: &str, now: Instant, limit: Duration) -> bool {
        self.failures
            .get(&(bin.to_path_buf(), arg.to_string()))
            .is_some_and(|(at, had)| {
                *had >= limit && now.saturating_duration_since(*at) < VERSION_FAILURE_TTL
            })
    }
}

fn version_cache() -> &'static std::sync::Mutex<VersionCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<VersionCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(std::sync::Mutex::default)
}

/// The version for the Providers list, which must not hold anything up: a known answer is used at
/// once, and an old one is renewed in the background.
fn read_quick_version(bin: &Path, arg: &str) -> Option<String> {
    const LIMIT: Duration = Duration::from_secs(4);
    if let Some(version) = gemini_package_version(bin) {
        return Some(version);
    }
    let known = file_stamp(bin).and_then(|stamp| {
        let cache = version_cache().lock().ok()?;
        let fresh = cache.get(bin, arg, stamp, Instant::now()).is_some();
        Some((cache.get_stale(bin, arg, stamp)?, fresh))
    });
    let Some((version, fresh)) = known else {
        return read_cli_version(bin, arg, LIMIT);
    };
    if !fresh {
        let (bin, arg) = (bin.to_path_buf(), arg.to_string());
        std::thread::spawn(move || read_cli_version(&bin, &arg, LIMIT));
    }
    Some(version)
}

/// The version of a Gemini CLI that npm installed, from its package file. Starting it only to ask
/// took 13 to 24 seconds on a busy Windows computer.
fn gemini_package_version(bin: &Path) -> Option<String> {
    const PACKAGE: &str = "@google/gemini-cli";
    if !bin.file_stem()?.eq_ignore_ascii_case("gemini") {
        return None;
    }
    // Windows: the launcher lies next to `node_modules`. Elsewhere it is a link into the package.
    let beside = bin.parent()?.join("node_modules").join(PACKAGE);
    let real = bin.canonicalize().ok()?;
    std::iter::once(beside.as_path())
        .chain(real.ancestors().skip(1).take(4))
        .find_map(|dir| {
            let text = std::fs::read(dir.join("package.json")).ok()?;
            let package: serde_json::Value = serde_json::from_slice(&text).ok()?;
            let version = package.get("version")?.as_str()?;
            (package.get("name")?.as_str()? == PACKAGE)
                .then(|| version.trim().chars().take(48).collect::<String>())
                .filter(|v| !v.is_empty())
        })
}

/// `read_quick_version` with an explicit time limit; answers are shared through one cache.
pub(crate) fn read_cli_version(bin: &Path, arg: &str, limit: Duration) -> Option<String> {
    if let Some(version) = gemini_package_version(bin) {
        return Some(version);
    }
    // One lock per tool: the startup refresh and the first page load both ask at once, and
    // the second must wait for the first answer instead of starting the same slow CLI again.
    type Gates = HashMap<(PathBuf, String), std::sync::Arc<std::sync::Mutex<()>>>;
    static IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<Gates>> = std::sync::OnceLock::new();
    let cache = version_cache();
    let failed = || {
        cache
            .lock()
            .is_ok_and(|c| c.failed_recently(bin, arg, Instant::now(), limit))
    };
    let lookup = |stamp: Option<FileStamp>| {
        stamp.and_then(|s| {
            cache
                .lock()
                .ok()
                .and_then(|c| c.get(bin, arg, s, Instant::now()))
        })
    };
    let stamp = file_stamp(bin);
    if let Some(hit) = lookup(stamp) {
        return Some(hit);
    }
    let gate = IN_FLIGHT
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .ok()
        .map(|mut m| {
            m.entry((bin.to_path_buf(), arg.to_string()))
                .or_default()
                .clone()
        });
    if failed() {
        return None;
    }
    // Waiting for somebody else's check may not take longer than an own one.
    let waiting_since = Instant::now();
    let _turn = match gate.as_ref() {
        None => None,
        Some(g) => loop {
            match g.try_lock() {
                Ok(turn) => break Some(turn),
                Err(std::sync::TryLockError::Poisoned(e)) => break Some(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if waiting_since.elapsed() >= limit {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        },
    };
    if let Some(hit) = lookup(stamp) {
        return Some(hit);
    }
    if failed() {
        return None;
    }
    let mut cmd = crate::sdk_bin::cli_std_command(bin, &[arg]).ok()?;
    for name in inherited_api_key_vars() {
        cmd.env_remove(name);
    }
    apply_no_window_std(&mut cmd);
    let version = probe_output_with_timeout(cmd, limit)
        .filter(|out| out.status.success())
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .map(|s| s.trim().chars().take(48).collect::<String>())
                .filter(|s| !s.is_empty())
        });
    let Some(version) = version else {
        if let Ok(mut c) = cache.lock() {
            c.put_failure(bin, arg, Instant::now(), limit);
        }
        return None;
    };
    if let (Some(stamp), Ok(mut c)) = (stamp, cache.lock()) {
        c.put(bin, arg, stamp, Instant::now(), version.clone());
    }
    Some(version)
}

/// `<bin> --version` through the shared answer cache (the Providers list and model discovery
/// both ask for it), on the blocking pool. `None` on a failure or after `limit`.
pub(crate) async fn cached_cli_version(bin: &Path, limit: Duration) -> Option<String> {
    let bin = bin.to_path_buf();
    tokio::task::spawn_blocking(move || read_cli_version(&bin, "--version", limit))
        .await
        .ok()
        .flatten()
}

/// `read_quick_version` on the blocking thread pool, so probing never stalls the async runtime.
async fn quick_version_async(bin: Option<PathBuf>) -> Option<String> {
    let bin = bin?;
    tokio::task::spawn_blocking(move || read_quick_version(&bin, "--version"))
        .await
        .ok()
        .flatten()
}

/// Older CLI builds may run chats while lacking the per-turn setting. Cache their
/// advertised command-line interface by executable and version to keep previews cheap.
async fn detect_effort_flag(
    provider: ProviderId,
    bin: Option<&Path>,
    version: Option<&str>,
    models: &mut [ProviderModelSpec],
) {
    let Some(bin) = bin.filter(|_| models.iter().any(|m| m.supports_effort)) else {
        return;
    };
    type EffortFlagCache = HashMap<ProviderId, (PathBuf, String, bool)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<EffortFlagCache>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(std::sync::Mutex::default);
    let cached = cache.lock().ok().and_then(|map| {
        map.get(&provider)
            .filter(|(path, release, _)| path == bin && Some(release.as_str()) == version)
            .map(|(_, _, supported)| *supported)
    });
    let supported = if let Some(supported) = cached {
        supported
    } else {
        let path = bin.to_owned();
        let detected = tokio::task::spawn_blocking(move || {
            let (args, flag): (&[&str], &str) = if provider == ProviderId::ClaudeCode {
                (&["--help"], "--effort")
            } else {
                (&["exec", "--help"], "--config")
            };
            // Same launcher as real runs, so a Windows `.cmd` shim is probed correctly.
            let mut cmd = crate::sdk_bin::cli_std_command(&path, args).ok()?;
            apply_no_window_std(&mut cmd);
            let output = probe_output_with_timeout(cmd, Duration::from_secs(4))?;
            output.status.success().then(|| {
                String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .any(|word| word.trim_end_matches(',') == flag)
            })
        })
        .await
        .ok()
        .flatten();
        if let (Some(value), Some(release), Ok(mut map)) = (detected, version, cache.lock()) {
            map.insert(provider, (bin.to_owned(), release.to_string(), value));
        }
        detected.unwrap_or(false)
    };
    if !supported {
        for model in models {
            model.supports_effort = false;
        }
    }
}

/// Reads the top-level `model = "..."` key of a Codex `config.toml`. Only an exact `model` key
/// outside any `[table]` counts: `model_reasoning_effort`, `model_provider`, `model_context_window`
/// and keys inside `[profiles.x]` must not be mistaken for the model name.
pub(crate) fn parse_codex_top_level_model(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            // First table header: everything after it is not top level.
            return None;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() != "model" {
            continue;
        }
        let val = val.trim();
        let value = if let Some(rest) = val.strip_prefix('"') {
            rest.split('"').next()?
        } else if let Some(rest) = val.strip_prefix('\'') {
            rest.split('\'').next()?
        } else {
            // bare value: drop a trailing comment
            val.split('#').next()?.trim()
        };
        let value = value.trim();
        if !value.is_empty() && value.len() <= 128 && !value.starts_with('-') {
            return Some(value.to_string());
        }
        return None;
    }
    None
}

/// Quick Ollama liveness + model list for callers that did not pass discovery results
/// (short timeout; honours `OLLAMA_HOST`). Returns `(daemon_alive, models)`.
async fn probe_ollama_models_quick() -> (bool, Vec<ProviderModelSpec>) {
    let creds = credentials_from_env();
    let d = OllamaDiscovery {
        base: ollama_base_from_host(creds.ollama_host.as_deref()),
    };
    let client =
        discovery_http_client_with(Duration::from_millis(1000), Duration::from_millis(4000));
    match d.discover_live(&client).await {
        Ok(models) => (
            true,
            specs_from_discovered(ProviderId::OllamaLocal, &models),
        ),
        Err(_) => (false, Vec::new()),
    }
}

/// Models for one provider: discovery result when supplied, otherwise the offline list
/// (CLI cache / aliases / static fallback, no network). Scores come only from an exact
/// BenchLM match against the embedded catalog.
fn models_for(
    provider: ProviderId,
    discovered: &HashMap<ProviderId, DiscoveryOutcome>,
    creds: &ProviderCredentials,
    home: &Path,
) -> (Vec<ProviderModelSpec>, Option<ProviderDiscoveryInfo>) {
    let (mut found, mut info) = match discovered.get(&provider) {
        Some(o) => (
            o.models.clone(),
            Some(ProviderDiscoveryInfo::from_outcome(o)),
        ),
        None => {
            let offline = discoverer_for(provider, creds).offline_models(home);
            (offline, None)
        }
    };
    if provider == ProviderId::ClaudeCode {
        crate::model_discovery::supplement_claude_catalog(&mut found, home);
        if let Some(ref mut inf) = info {
            inf.count = found.len();
        }
    }
    let mut specs = specs_from_discovered(provider, &found);
    apply_benchlm_scores(&mut specs, &embedded_benchlm_catalog());
    (specs, info)
}

/// Antigravity desktop app (exe / Start Menu shortcut / .app bundle), if installed.
fn antigravity_desktop_app() -> Option<PathBuf> {
    let mut extra = Vec::new();
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        extra.push(
            PathBuf::from(local_appdata)
                .join("Programs")
                .join("Antigravity")
                .join("Antigravity.exe"),
        );
    }
    detect_desktop_app(&["Antigravity", "Google Antigravity"], &extra)
}

/// `MIRK_*_BIN` override + normal lookup for the CLI of `provider`. For Antigravity this is `agy`,
/// never the desktop app.
pub(crate) fn provider_cli_binary(provider: ProviderId) -> Option<PathBuf> {
    provider_cli_binary_with(provider, false)
}

/// Lookup that never starts a child process (file-system checks only): cheap enough for
/// fingerprints and other hot paths.
pub(crate) fn provider_cli_binary_quick(provider: ProviderId) -> Option<PathBuf> {
    provider_cli_binary_with(provider, true)
}

/// Blocking-pool variant for async callers.
pub(crate) async fn provider_cli_binary_async(provider: ProviderId) -> Option<PathBuf> {
    tokio::task::spawn_blocking(move || provider_cli_binary(provider))
        .await
        .ok()
        .flatten()
}

fn provider_cli_binary_with(provider: ProviderId, quick: bool) -> Option<PathBuf> {
    let (var, names): (&str, &[&str]) = match provider {
        ProviderId::ClaudeCode => ("MIRK_CLAUDE_BIN", &["claude"]),
        ProviderId::OpenAiCodex => ("MIRK_CODEX_BIN", &["codex"]),
        ProviderId::GoogleGemini => ("MIRK_GEMINI_BIN", &["gemini"]),
        ProviderId::OllamaLocal => ("MIRK_OLLAMA_BIN", &["ollama"]),
        ProviderId::Antigravity if quick => return Tool::Antigravity.find_quick(),
        ProviderId::Antigravity => return Tool::Antigravity.find(),
        ProviderId::MorseApi => return None,
    };
    let extra: Vec<PathBuf> = std::env::var_os(var)
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if quick {
        crate::sdk_bin::locate_sdk_binary_quick(names, &extra)
    } else {
        locate_sdk_binary(names, &extra)
    }
}

pub(crate) async fn probe_ollama_models_quick_pub() -> (bool, usize) {
    let (alive, models) = probe_ollama_models_quick().await;
    (alive, models.len())
}

/// A probe report plus the extra facts a one-click flow needs. Serialises flat: every field of
/// [`ProviderProbeReport`] stays at the top level. No account identity is included.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProbeDetail {
    #[serde(flatten)]
    pub report: ProviderProbeReport,
    /// `authenticated` / `not_authenticated` / `unknown` (secure storage: usable but unverified).
    pub auth_state: AuthState,
    pub auth_source: AuthSource,
    /// Signed in, but a one-time setup step is missing (Gemini without a selected method).
    #[serde(default)]
    pub needs_setup: bool,
    /// A short hint for the model list ("Update Gemini CLI ...").
    #[serde(default)]
    pub model_hint: Option<String>,
}

struct ProbeParts {
    provider: ProviderId,
    installed: bool,
    auth: AuthReport,
    bin: Option<PathBuf>,
    version: Option<String>,
    desktop_app: Option<PathBuf>,
    install_hint: &'static str,
    login_hint: &'static str,
    models: Vec<ProviderModelSpec>,
    info: Option<ProviderDiscoveryInfo>,
    has_api_key: bool,
    api_key_prefix: Option<String>,
    model_hint: Option<String>,
}

/// The report for a tool on another computer. Only the person can install it or sign in there.
pub(crate) fn report_of_other_computer(
    kind: AgentKind,
    program: Option<PathBuf>,
    version: Option<String>,
    auth: AuthReport,
    mut found: Vec<DiscoveredModel>,
    can_set_effort: bool,
    prefs: &HashMap<String, bool>,
) -> ProviderProbeDetail {
    let provider = kind.tool().provider();
    if program.is_some() && provider == ProviderId::ClaudeCode {
        crate::model_discovery::add_claude_catalog(&mut found, Vec::new());
    }
    let mut models = specs_from_discovered(provider, &found);
    apply_benchlm_scores(&mut models, &embedded_benchlm_catalog());
    for model in &mut models {
        model.supports_effort &= can_set_effort;
    }
    ProbeParts {
        provider,
        installed: program.is_some(),
        auth,
        bin: program,
        version,
        desktop_app: None,
        install_hint: "Install it on that computer",
        login_hint: "Sign in on that computer",
        models,
        info: None,
        has_api_key: false,
        api_key_prefix: None,
        model_hint: None,
    }
    .finish(prefs)
}

impl ProbeParts {
    fn finish(self, prefs: &HashMap<String, bool>) -> ProviderProbeDetail {
        let authenticated = self.installed && self.auth.state.usable();
        let default_on = self.installed && authenticated;
        let enabled = prefs
            .get(self.provider.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && self.installed && authenticated;
        ProviderProbeDetail {
            auth_state: self.auth.state,
            auth_source: self.auth.source,
            needs_setup: self.auth.needs_setup,
            model_hint: self.model_hint,
            report: ProviderProbeReport {
                provider_id: self.provider,
                company_name: self.provider.company_name().to_string(),
                sdk_label: self.provider.sdk_label().to_string(),
                installed: self.installed,
                authenticated,
                enabled,
                ready,
                binary_path: self.bin.as_ref().map(|p| p.to_string_lossy().to_string()),
                version: self.version,
                auth_detail: self.auth.detail,
                install_hint: self.install_hint.to_string(),
                login_hint: self.login_hint.to_string(),
                models: self.models,
                desktop_app: self.desktop_app.as_deref().map(display_path),
                discovery: self.info,
                has_api_key: self.has_api_key,
                api_key_prefix: self.api_key_prefix,
            },
        }
    }
}

fn not_signed_in(detail: &str) -> AuthReport {
    AuthReport {
        state: AuthState::NotAuthenticated,
        source: AuthSource::None,
        detail: detail.to_string(),
        needs_setup: false,
    }
}

/// Probes all official Company SDKs & Inference APIs on the host machine in real time.
/// `saved_prefs` maps `provider_id -> enabled` if the user explicitly toggled a provider in SQLite.
pub async fn probe_all_providers(
    saved_prefs: &std::collections::HashMap<String, bool>,
) -> Vec<ProviderProbeReport> {
    probe_all_providers_with_discovery(saved_prefs, &HashMap::new()).await
}

/// Like [`probe_all_providers`], but model lists come from `discovered` (see
/// `model_discovery::DiscoveryService`). A provider missing from the map gets its offline
/// list (CLI cache / aliases / static fallback); Ollama then falls back to a quick local probe.
pub async fn probe_all_providers_with_discovery(
    saved_prefs: &std::collections::HashMap<String, bool>,
    discovered: &HashMap<ProviderId, DiscoveryOutcome>,
) -> Vec<ProviderProbeReport> {
    probe_all_providers_detailed(saved_prefs, discovered)
        .await
        .into_iter()
        .map(|d| d.report)
        .collect()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

/// Detailed probe (additive): the report plus `auth_state`, `auth_source`, `needs_setup` and
/// `model_hint`.
pub async fn probe_all_providers_detailed(
    saved_prefs: &std::collections::HashMap<String, bool>,
    discovered: &HashMap<ProviderId, DiscoveryOutcome>,
) -> Vec<ProviderProbeDetail> {
    let home = user_home_dir();
    let creds = crate::model_discovery::credentials_from_env_and_home(&home);
    probe_all_providers_detailed_with(saved_prefs, discovered, &creds, &home).await
}

/// Same as [`probe_all_providers_detailed`] with explicit credentials and home directory.
pub async fn probe_all_providers_detailed_with(
    saved_prefs: &std::collections::HashMap<String, bool>,
    discovered: &HashMap<ProviderId, DiscoveryOutcome>,
    creds: &ProviderCredentials,
    home: &Path,
) -> Vec<ProviderProbeDetail> {
    let home = home.to_path_buf();
    let creds = creds.clone();

    let claude = async {
        let bin = provider_cli_binary_async(ProviderId::ClaudeCode).await;
        let mut app_extra = Vec::new();
        if let Some(la) = std::env::var_os("LOCALAPPDATA") {
            app_extra.push(PathBuf::from(la).join("AnthropicClaude").join("claude.exe"));
        }
        let desktop_app = detect_desktop_app(&["Claude"], &app_extra);
        let installed = bin.is_some();
        let auth = if installed {
            let (h, b) = (home.clone(), bin.clone());
            blocking(move || {
                auth_detect::detect_claude_auth(&AuthEnv::real(&h), b.as_deref(), false)
            })
            .await
            .unwrap_or_else(|| not_signed_in("Claude Code probe failed"))
        } else {
            not_signed_in("Claude Code is not set up yet. Press Connect and Mirk sets it up.")
        };
        let (mut models, info) = models_for(ProviderId::ClaudeCode, discovered, &creds, &home);
        let version = quick_version_async(bin.clone()).await;
        if installed && auth.state.usable() {
            detect_effort_flag(
                ProviderId::ClaudeCode,
                bin.as_deref(),
                version.as_deref(),
                &mut models,
            )
            .await;
        }
        ProbeParts {
            provider: ProviderId::ClaudeCode,
            installed,
            auth,
            version,
            bin,
            desktop_app,
            install_hint: "Mirk sets this up by itself",
            login_hint: "claude auth login (browser OAuth · no API key needed)",
            models,
            info,
            has_api_key: creds.has_api_key(ProviderId::ClaudeCode),
            api_key_prefix: creds.masked_prefix(ProviderId::ClaudeCode),
            model_hint: None,
        }
    };

    let codex = async {
        let bin = provider_cli_binary_async(ProviderId::OpenAiCodex).await;
        let desktop_app = detect_desktop_app(&["Codex", "OpenAI Codex"], &[]);
        let installed = bin.is_some();
        let auth = if installed {
            let (h, b) = (home.clone(), bin.clone());
            blocking(move || {
                auth_detect::detect_codex_auth(&AuthEnv::real(&h), b.as_deref(), false)
            })
            .await
            .unwrap_or_else(|| not_signed_in("Codex probe failed"))
        } else {
            not_signed_in("Codex is not set up yet. Press Connect and Mirk sets it up.")
        };
        let (mut models, info) = models_for(ProviderId::OpenAiCodex, discovered, &creds, &home);
        let version = quick_version_async(bin.clone()).await;
        if installed && auth.state.usable() {
            detect_effort_flag(
                ProviderId::OpenAiCodex,
                bin.as_deref(),
                version.as_deref(),
                &mut models,
            )
            .await;
        }
        ProbeParts {
            provider: ProviderId::OpenAiCodex,
            installed,
            auth,
            version,
            bin,
            desktop_app,
            install_hint: "Mirk sets this up by itself",
            login_hint: "codex login (ChatGPT account OAuth · no API key needed)",
            models,
            info,
            has_api_key: creds.has_api_key(ProviderId::OpenAiCodex),
            api_key_prefix: creds.masked_prefix(ProviderId::OpenAiCodex),
            model_hint: None,
        }
    };

    let gemini = async {
        let bin = provider_cli_binary_async(ProviderId::GoogleGemini).await;
        let desktop_app = detect_desktop_app(&["Gemini", "Google Gemini"], &[]);
        let installed = bin.is_some();
        let auth = if installed {
            let h = home.clone();
            blocking(move || auth_detect::detect_gemini_auth(&AuthEnv::real(&h)).report)
                .await
                .unwrap_or_else(|| not_signed_in("Gemini probe failed"))
        } else {
            not_signed_in("Gemini is not set up yet. Press Connect and Mirk sets it up.")
        };
        let version = quick_version_async(bin.clone()).await;
        let model_hint = version
            .as_deref()
            .and_then(crate::model_discovery::parse_semver)
            .filter(|v| *v < crate::model_discovery::GEMINI_LIST_MIN_VERSION)
            .map(|_| "Update Gemini CLI to 0.67 or newer to load your account's model list (showing a built-in list).".to_string());
        let (models, info) = models_for(ProviderId::GoogleGemini, discovered, &creds, &home);
        ProbeParts {
            provider: ProviderId::GoogleGemini,
            installed,
            auth,
            version,
            bin,
            desktop_app,
            install_hint: "Mirk sets this up by itself",
            login_hint: "Sign in from the browser with Google OAuth",
            models,
            info,
            has_api_key: creds.has_api_key(ProviderId::GoogleGemini),
            api_key_prefix: creds.masked_prefix(ProviderId::GoogleGemini),
            model_hint,
        }
    };

    let ollama = async {
        let bin = provider_cli_binary_async(ProviderId::OllamaLocal).await;
        let (daemon_alive, live_models, info) = match discovered.get(&ProviderId::OllamaLocal) {
            Some(o) => {
                let (mut m, info) = models_for(ProviderId::OllamaLocal, discovered, &creds, &home);
                let mut alive = o.error.is_none();
                // One slow answer on a busy computer does not mean that Ollama was closed. Without a
                // program here it can run in a container, and then its models are known from before.
                if !alive && (bin.is_some() || !m.is_empty()) {
                    let (answers, models) = probe_ollama_models_quick().await;
                    alive = answers;
                    if m.is_empty() {
                        m = models;
                    }
                }
                (alive, m, info)
            }
            None => {
                let (alive, m) = probe_ollama_models_quick().await;
                (alive, m, None)
            }
        };
        let installed = bin.is_some() || daemon_alive;
        let signed = daemon_alive && !live_models.is_empty();
        let detail = if signed {
            format!(
                "Ollama running · {} local models installed",
                live_models.len()
            )
        } else if daemon_alive {
            "Ollama is running but has no model yet. Press Connect to download one.".to_string()
        } else if installed {
            "Ollama is installed but not running. Start the Ollama app, then press Verify."
                .to_string()
        } else {
            "Optional: runs models on this computer.".to_string()
        };
        let auth = AuthReport {
            state: if signed {
                AuthState::Authenticated
            } else {
                AuthState::NotAuthenticated
            },
            source: if daemon_alive {
                AuthSource::Daemon
            } else {
                AuthSource::None
            },
            detail,
            needs_setup: false,
        };
        ProbeParts {
            provider: ProviderId::OllamaLocal,
            installed,
            auth,
            version: quick_version_async(bin.clone()).await,
            bin,
            desktop_app: None,
            install_hint: "winget install Ollama.Ollama",
            login_hint: "ollama pull qwen2.5-coder:7b",
            models: live_models,
            info,
            has_api_key: false,
            api_key_prefix: None,
            model_hint: None,
        }
    };

    let morse = {
        let has_key = creds.has_api_key(ProviderId::MorseApi);
        let prefix = creds.masked_prefix(ProviderId::MorseApi);
        let rejected = discovered.get(&ProviderId::MorseApi).and_then(|o| o.error)
            == Some(DiscoveryErrorKind::Unauthorized);
        let auth = if has_key && rejected {
            not_signed_in(
                "Morse rejected the configured API key (401/403). Paste a valid sk_morse_... key.",
            )
        } else if has_key {
            AuthReport {
                state: AuthState::Authenticated,
                source: AuthSource::EnvKey,
                detail: format!(
                    "Morse API key active ({}) · native workspace agent ready",
                    prefix.as_deref().unwrap_or("sk_morse_…")
                ),
                needs_setup: false,
            }
        } else {
            not_signed_in(
                "Paste your Morse API key (sk_morse_...) to unlock 90+ private & uncensored models",
            )
        };
        let (models, info) = models_for(ProviderId::MorseApi, discovered, &creds, &home);
        ProbeParts {
            provider: ProviderId::MorseApi,
            installed: true,
            auth,
            version: Some("Built-in Agent API v1".to_string()),
            bin: None,
            desktop_app: None,
            install_hint: "Built into Mirk Studio (no install required)",
            login_hint: "Create an API key at console.trymorse.ai",
            models,
            info,
            has_api_key: has_key,
            api_key_prefix: prefix,
            model_hint: None,
        }
    };

    // One after the other, because each may start a large program. Ollama is mostly a web request.
    let tools = async { (claude.await, codex.await, gemini.await) };
    let ((claude, codex, gemini), ollama) = tokio::join!(tools, ollama);

    // Antigravity is its command-line tool `agy`; the desktop app is a separate fact.
    let agy = {
        let bin = provider_cli_binary_async(ProviderId::Antigravity).await;
        let (h, b) = (home.clone(), bin.clone());
        let auth = blocking(move || {
            let env = auth_detect::AuthEnv::real(&h);
            auth_detect::detect_antigravity_auth(&env, b.as_deref(), false)
        });
        let app = blocking(antigravity_desktop_app);
        let (auth, app) = tokio::join!(auth, app);
        let auth =
            auth.unwrap_or_else(|| not_signed_in("Mirk could not check the Antigravity sign-in."));
        let (models, info) = models_for(ProviderId::Antigravity, discovered, &creds, &home);
        ProbeParts {
            provider: ProviderId::Antigravity,
            installed: bin.is_some(),
            auth,
            version: quick_version_async(bin.clone()).await,
            bin,
            desktop_app: app.flatten(),
            install_hint: "Mirk sets this up by itself",
            login_hint: "Sign in with your Google account in the browser",
            models,
            info,
            has_api_key: false,
            api_key_prefix: None,
            model_hint: None,
        }
    };

    [agy, claude, codex, gemini, morse, ollama]
        .into_iter()
        .map(|p| p.finish(saved_prefs))
        .collect()
}

pub(crate) fn open_system_url(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        apply_no_window_std(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Opens a Claude Code session in the Claude desktop app (`claude --desktop --resume <id>`,
/// Claude Code v2.1.285+). Falls back to just launching the desktop app.
pub async fn open_claude_session_in_desktop(
    session_id: &str,
    working_dir: Option<&Path>,
) -> SdkActionOutcome {
    let outcome = |ok: bool, message: String| SdkActionOutcome {
        provider_id: ProviderId::ClaudeCode,
        action: "open_desktop".to_string(),
        ok,
        message,
    };
    if !is_safe_session_id(session_id) {
        return outcome(
            false,
            "This chat has no valid Claude session id.".to_string(),
        );
    }
    let dir = match working_dir {
        Some(path) if path.is_absolute() && path.is_dir() => path.to_path_buf(),
        Some(_) => return outcome(false, "The project directory is unavailable.".into()),
        None => user_home_dir(),
    };

    if let Some(bin) = locate_sdk_binary(&["claude"], &[]) {
        let Ok(mut cmd) = cli_command(&bin, &["--desktop", "--resume", session_id]) else {
            return outcome(false, "Could not start the Claude CLI.".to_string());
        };
        cmd.current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_no_window_tokio(&mut cmd);
        if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
            if out.status.success() {
                return outcome(
                    true,
                    "Opened in the Claude desktop app (Code). You can continue there or here; both use the same session.".to_string(),
                );
            }
        }
    }

    let mut app_extra = Vec::new();
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        app_extra.push(PathBuf::from(la).join("AnthropicClaude").join("claude.exe"));
    }
    match detect_desktop_app(&["Claude"], &app_extra) {
        Some(app) if launch_desktop_path(&app) => outcome(
            true,
            format!(
                "Claude app opened. Your Claude Code version can't hand over sessions yet; update it (`claude update`) or continue in a terminal with `claude --resume {session_id}`."
            ),
        ),
        _ => outcome(
            false,
            "Claude desktop app not found. Install it from claude.ai/download.".to_string(),
        ),
    }
}

/// Session ids are passed as process arguments: allow only id-like characters.
pub fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Wall-clock limit for one non-interactive CLI chat turn. These CLIs report nothing until they
/// finish, so this only ends runs that hang; real coding turns can take well over ten minutes, and
/// the user can press Stop at any time.
const CLI_TURN_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How long to go on reading after the CLI itself has ended: a program it left running, such as a
/// dev server, can hold the output open for as long as it lives.
const CLI_OUTPUT_GRACE: Duration = Duration::from_secs(5);

/// Model ids come from catalogs / user config and end up as CLI arguments: refuse anything that
/// could be parsed as a flag or split into several arguments.
pub(crate) fn ensure_safe_model_id(model_id: &str) -> Result<()> {
    let ok = !model_id.is_empty()
        && model_id.len() <= 128
        && !model_id.starts_with('-')
        && !model_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control());
    if ok {
        Ok(())
    } else {
        anyhow::bail!(
            "Refusing unsafe model id `{}`",
            model_id.chars().take(40).collect::<String>()
        )
    }
}

/// Reads `pipe` to its end; what was read so far stays in `buf` when this is given up.
async fn read_into<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<&mut R>,
    buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    if let Some(pipe) = pipe {
        while pipe.read_buf(buf).await? > 0 {}
    }
    Ok(())
}

/// Runs `cmd` to completion with a hard time limit and an optional stdin payload.
/// A timeout, or dropping this future (Stop), ends the CLI and everything it started.
pub(crate) async fn run_cli_with_timeout(
    mut cmd: Command,
    stdin_payload: Option<&str>,
    timeout: Duration,
    what: &str,
) -> Result<std::process::Output> {
    cmd.stdin(if stdin_payload.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    apply_no_window_tokio(&mut cmd);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Could not run {what}"))?;
    if let Some(payload) = stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            let bytes = payload.as_bytes().to_vec();
            // Written from a task so a child that never reads cannot deadlock us.
            tokio::spawn(async move {
                let _ = stdin.write_all(&bytes).await;
                let _ = stdin.shutdown().await;
            });
        }
    }
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut tree = ProcessTreeGuard::new(child.id());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let run = async {
        let readers = async {
            tokio::try_join!(
                read_into(stdout_pipe.as_mut(), &mut stdout),
                read_into(stderr_pipe.as_mut(), &mut stderr),
            )
        };
        tokio::pin!(readers);
        tokio::select! {
            status = child.wait() => {
                // The id is free for other programs from here on.
                tree.disarm();
                if let Ok(read) = tokio::time::timeout(CLI_OUTPUT_GRACE, &mut readers).await {
                    read?;
                }
                status
            }
            read = &mut readers => {
                let status = child.wait().await;
                tree.disarm();
                read?;
                status
            }
        }
    };
    match tokio::time::timeout(timeout, run).await {
        Ok(res) => {
            let status = res.with_context(|| format!("{what} did not finish"))?;
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        }
        Err(_) => anyhow::bail!(
            "{what} timed out after {} and was stopped",
            match timeout.as_secs() {
                s if s >= 120 => format!("{} minutes", s / 60),
                s => format!("{s} seconds"),
            }
        ),
    }
}

/// One non-interactive Claude Code turn (`claude -p`). The prompt goes through stdin, so
/// long histories never hit command-line length limits or `.cmd` argument parsing and
/// the text doesn't show up in process listings.
/// Returns `(reply_text, session_id, exit_success, stderr)`.
pub(crate) fn is_unknown_cli_flag_error(stderr: &str, reply: &str) -> bool {
    let combined = format!("{stderr}\n{reply}").to_ascii_lowercase();
    combined.contains("unknown option")
        || combined.contains("unknown argument")
        || combined.contains("unrecognized option")
        || combined.contains("unexpected argument")
        || combined.contains("cannot be used with root")
}

#[allow(clippy::too_many_arguments)]
async fn run_claude_print_once(
    bin: &Path,
    dir: &Path,
    model_id: &str,
    prompt: &str,
    resume_id: Option<&str>,
    effort: Option<&str>,
    fork: bool,
    claude_perm_flag: Option<&str>,
) -> Result<(String, Option<String>, bool, String)> {
    ensure_safe_model_id(model_id)?;
    let mut args: Vec<&str> = vec!["-p", "--model", model_id, "--output-format", "json"];
    if let Some(pm) = claude_perm_flag {
        args.extend(["--permission-mode", pm]);
    }
    if let Some(level) = effort {
        args.extend(["--effort", level]);
    }
    if let Some(id) = resume_id.filter(|id| is_safe_session_id(id)) {
        args.extend(["--resume", id]);
        if fork {
            args.push("--fork-session");
        }
    }
    let mut cmd = cli_command(bin, &args)?;
    use_own_sign_in(&mut cmd);
    cmd.current_dir(dir);
    let out =
        run_cli_with_timeout(cmd, Some(prompt), CLI_TURN_TIMEOUT, "the Claude Code SDK").await?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    match parse_claude_cli_output(&stdout) {
        Ok((reply, session_id)) => {
            let ok = out.status.success() && !(reply.is_empty() && missing_claude_session(&stderr));
            Ok((reply, session_id, ok, stderr))
        }
        Err(ClaudeOutputError::MissingSession(detail)) => Ok((String::new(), None, false, detail)),
        Err(ClaudeOutputError::Failed(detail)) => Ok((detail, None, false, stderr)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_claude_print(
    bin: &Path,
    dir: &Path,
    model_id: &str,
    prompt: &str,
    resume_id: Option<&str>,
    effort: Option<&str>,
    fork: bool,
    access: Access,
) -> Result<(String, Option<String>, bool, String)> {
    match access {
        Access::ReadOnly | Access::Plan | Access::Ask => {
            run_claude_print_once(bin, dir, model_id, prompt, resume_id, effort, fork, None).await
        }
        Access::AutoEdit | Access::Auto => {
            let res = run_claude_print_once(
                bin,
                dir,
                model_id,
                prompt,
                resume_id,
                effort,
                fork,
                Some("acceptEdits"),
            )
            .await?;
            if !res.2 && is_unknown_cli_flag_error(&res.3, &res.0) {
                run_claude_print_once(bin, dir, model_id, prompt, resume_id, effort, fork, None)
                    .await
            } else {
                Ok(res)
            }
        }
        Access::FullAuto => {
            let res = run_claude_print_once(
                bin,
                dir,
                model_id,
                prompt,
                resume_id,
                effort,
                fork,
                Some("bypassPermissions"),
            )
            .await?;
            if !res.2 && is_unknown_cli_flag_error(&res.3, &res.0) {
                let fallback = run_claude_print_once(
                    bin,
                    dir,
                    model_id,
                    prompt,
                    resume_id,
                    effort,
                    fork,
                    Some("acceptEdits"),
                )
                .await?;
                if !fallback.2 && is_unknown_cli_flag_error(&fallback.3, &fallback.0) {
                    run_claude_print_once(bin, dir, model_id, prompt, resume_id, effort, fork, None)
                        .await
                } else {
                    Ok(fallback)
                }
            } else {
                Ok(res)
            }
        }
    }
}

/// Without a terminal Gemini CLI leaves its plan mode by itself once the plan is done, and carries it
/// out with full access. These rules keep it there, and the plan in the answer.
const GEMINI_PLAN_RULES: &str = r#"# Mirk passes this file to Gemini CLI for a message that only makes a plan.
[[rule]]
toolName = ["exit_plan_mode", "enter_plan_mode", "write_file", "replace", "run_shell_command"]
decision = "deny"
priority = 999
denyMessage = "This message only makes a plan. Write the whole plan in your answer: the person reads it there and starts the work."
"#;

/// A file with [`GEMINI_PLAN_RULES`] for as long as one answer takes.
struct PlanRules {
    /// The person's own rules are there too: a file given to Gemini CLI takes their place otherwise.
    paths: Vec<String>,
}

impl PlanRules {
    fn save() -> Result<Self> {
        let name = format!("mirk-plan-rules-{}.toml", uuid::Uuid::new_v4());
        let file = std::env::temp_dir().join(name);
        let mut new = std::fs::File::create_new(&file)?;
        std::io::Write::write_all(&mut new, GEMINI_PLAN_RULES.as_bytes())?;
        let own = user_home_dir().join(".gemini").join("policies");
        let all = [Some(file), own.is_dir().then_some(own)];
        let all = all.iter().flatten();
        let paths = all.map(|path| path.to_string_lossy().into_owned());
        Ok(Self {
            paths: paths.collect(),
        })
    }
}

impl Drop for PlanRules {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.paths[0]);
    }
}

/// One non-interactive Gemini CLI turn. The prompt goes through **stdin** (never argv): a
/// multi-line prompt cannot be passed to a Windows `.cmd` launcher at all, and long histories
/// would hit command-line limits. `--prompt= ` (one space) only switches the CLI to headless
/// mode; the CLI places the stdin text in front of it. Verified with gemini-cli 0.72.0.
/// `GEMINI_CLI_TRUST_WORKSPACE=true` stops headless runs in a project folder from failing with
/// exit 55 ("not a trusted directory"); the folder was chosen by the user in Mirk.
/// Antigravity chats pass `own_sign_in`: unlike Gemini, they never use an API key.
async fn run_gemini_print(
    bin: &Path,
    dir: &Path,
    model_id: &str,
    prompt: &str,
    access: Access,
    own_sign_in: bool,
) -> Result<String> {
    ensure_safe_model_id(model_id)?;
    let rules = (access == Access::Plan).then(PlanRules::save).transpose();
    let rules = rules.context("The rules for a plan could not be saved")?;
    let paths = rules.iter().flat_map(|rules| &rules.paths);
    // Gemini would take it for two files, and then it would not know the rules.
    if paths.clone().any(|path| path.contains(',')) {
        anyhow::bail!(cannot_plan("Gemini CLI"));
    }
    let mut plan_args = vec!["--prompt= ", "--approval-mode", "plan", "-m", model_id];
    plan_args.extend(paths.flat_map(|path| ["--policy", path.as_str()]));
    let extra_args: &[&str] = match access {
        Access::ReadOnly | Access::Ask => &["--prompt= ", "-m", model_id],
        Access::Plan => &plan_args,
        Access::AutoEdit | Access::Auto => {
            &["--prompt= ", "--approval-mode", "auto_edit", "-m", model_id]
        }
        Access::FullAuto => &["--prompt= ", "-y", "-m", model_id],
    };
    let command = |args: &[&str]| -> Result<Command> {
        let mut cmd = cli_command(bin, args)?;
        if own_sign_in {
            use_own_sign_in(&mut cmd);
        }
        cmd.current_dir(dir)
            .env("GEMINI_CLI_TRUST_WORKSPACE", "true");
        Ok(cmd)
    };
    let cmd = command(extra_args)?;
    let mut out =
        run_cli_with_timeout(cmd, Some(prompt), CLI_TURN_TIMEOUT, "the Gemini CLI").await?;
    let mut stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let mut stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

    let is_unknown = !out.status.success() && is_unknown_cli_flag_error(&stderr, &stdout);
    // An old version names the values that it knows.
    let is_unknown_mode = !out.status.success() && stderr.contains("approval-mode");
    if access == Access::Plan && (is_unknown || is_unknown_mode) {
        anyhow::bail!(cannot_plan("Gemini CLI"));
    }
    if is_unknown && !matches!(access, Access::ReadOnly | Access::Ask) {
        let retry_cmd = command(&["--prompt= ", "-m", model_id])?;
        out = run_cli_with_timeout(retry_cmd, Some(prompt), CLI_TURN_TIMEOUT, "the Gemini CLI")
            .await?;
        stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    }

    if out.status.code() == Some(41) {
        anyhow::bail!("Gemini rejected the sign-in. Press Reconnect to sign in again.");
    }
    checked_cli_reply("Gemini", out.status.success(), stdout, &stderr)
}

/// Stops a turn whose result nobody waits for any more, such as after Stop.
struct StopOnDrop(TurnHandle);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let turn = self.0.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { turn.stop().await });
        }
    }
}

/// One answer of Antigravity through `agy`. Nobody can be asked during it, so what needs an approval
/// is denied. `None` when `agy` is missing or too old; nothing was sent then.
async fn run_agy_turn(request: TurnRequest, limit: Duration) -> Result<Option<TurnOutcome>> {
    let answer = async {
        let started = agents::start_turn(AgentKind::Antigravity, request).await;
        let (turn, mut events, result) = match started {
            Ok(started) => started,
            Err(AgentError::NotInstalled | AgentError::TooOld(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let turn = StopOnDrop(turn);
        while let Some(event) = events.recv().await {
            if let AgentEvent::Approval(approval) = event {
                // It may just have been withdrawn.
                let _ = turn.0.decide(&approval.id, Decision::Deny).await;
            }
        }
        let outcome = result.await.context("The Antigravity chat broke off")??;
        if outcome.status == TurnStatus::Stopped {
            anyhow::bail!("Antigravity stopped before it was done.");
        }
        Ok(Some(outcome))
    };
    tokio::time::timeout(limit, answer)
        .await
        .context("Antigravity did not finish in time")?
}

/// Nothing was sent: this way, or this version, could change files.
fn cannot_plan(tool: &str) -> String {
    format!(
        "This version of {tool} cannot plan first, so nothing was sent. Update it under Providers, \
         or choose another model."
    )
}

/// Arguments of one non-interactive Codex turn; the prompt goes through stdin.
fn codex_exec_args(model_id: &str, effort: Option<&str>, access: Access) -> Vec<String> {
    let mut args = vec!["exec"];
    if !matches!(access, Access::ReadOnly | Access::Plan | Access::Ask) {
        args.extend(["--sandbox", "workspace-write"]);
    }
    args.extend(["--skip-git-repo-check", "-m", model_id]);
    // Single quotes are TOML too, and `codex.cmd` cannot be given a `"`.
    let effort = effort.map(|level| format!("model_reasoning_effort='{level}'"));
    if let Some(setting) = &effort {
        args.extend(["-c", setting]);
    }
    args.push("-");
    args.into_iter().map(str::to_string).collect()
}

/// Line a CLI ends its reply with for each checklist step it finished.
const FINISHED_STEP_MARK: &str = "[finished-step]";

/// Removes the `[finished-step] <number>` lines from a reply and returns the numbers (1-based).
pub fn take_finished_steps(reply: &mut String) -> Vec<usize> {
    if !reply.contains(FINISHED_STEP_MARK) {
        return Vec::new();
    }
    let mut numbers = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    for line in reply.lines() {
        let bare = line
            .trim()
            .trim_matches(|c| matches!(c, '`' | '*' | '-' | ' '));
        match bare.strip_prefix(FINISHED_STEP_MARK) {
            Some(rest) => numbers.extend(
                rest.split(|c: char| !c.is_ascii_digit())
                    .filter_map(|n| n.parse::<usize>().ok()),
            ),
            None => kept.push(line),
        }
    }
    *reply = kept.join("\n").trim_end().to_string();
    numbers
}

/// Most history sent along when a model does not have the conversation itself.
const HISTORY_BUDGET_CHARS: usize = 60_000;
const HISTORY_MESSAGE_CHARS: usize = 8_000;

/// Shortens `text` to about `max` characters, keeping its beginning and its end.
pub(crate) fn clip_middle(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max * 2 / 3).collect();
    let tail: String = text.chars().skip(count - max / 3).collect();
    format!("{head}\n[… {} characters left out …]\n{tail}", count - max)
}

/// The effort in the words of the tool, or `None` for its own default.
pub fn native_effort(model: &ProviderModelSpec, effort: &str) -> Result<Option<&'static str>> {
    if effort.eq_ignore_ascii_case("Provider default") || effort.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    let requested = EffortLevel::ALL
        .into_iter()
        .find(|level| level.label().eq_ignore_ascii_case(effort))
        .context("Unrecognized chat effort")?;
    let level = model.chat_effort(Some(requested), None)?;
    Ok(level.map(|level| match level {
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::Max if model.provider_id == ProviderId::OpenAiCodex => "xhigh",
        EffortLevel::Max => "max",
    }))
}

/// The request with the open checklist and how to report its finished steps, which
/// [`take_finished_steps`] reads again.
pub fn prompt_with_checklist(
    tasks: &[crate::morse_agent::MorseTaskStep],
    user_prompt: &str,
) -> String {
    if tasks.is_empty() {
        return user_prompt.to_string();
    }
    let mut block = String::from("[ACTIVE PROJECT TASK CHECKLIST]\n");
    for (idx, t) in tasks.iter().enumerate() {
        block.push_str(&format!("{}. [{}] {}\n", idx + 1, t.status, t.title));
    }
    block.push_str(&format!(
        "For every step that is really finished, end your reply with its own line `{FINISHED_STEP_MARK} <number>`.\n\n{user_prompt}"
    ));
    block
}

/// Compiles multi-turn thread history so multiple connected company SDKs can work together seamlessly
/// on the exact same conversation without losing prior decisions or edits.
pub fn build_contextual_prompt(history: &[(String, String)], user_prompt: &str) -> String {
    if history.is_empty() {
        return user_prompt.to_string();
    }

    // Newest first until the budget is used. The first entry is always kept: it is the original
    // request, or the summary written by "Compact context".
    let mut budget = HISTORY_BUDGET_CHARS;
    let mut recent: Vec<(&str, String)> = Vec::new();
    for (idx, (role, content)) in history.iter().enumerate().rev() {
        let clipped = clip_middle(content, HISTORY_MESSAGE_CHARS);
        let size = clipped.chars().count();
        if size > budget && idx != 0 {
            continue;
        }
        budget = budget.saturating_sub(size);
        recent.push((role, clipped));
    }
    let mut ctx = String::from(
        "Below are the previous conversation turns in this project. Without repeating earlier steps, directly fulfil the latest user request:\n\n",
    );
    for (role, content) in recent.into_iter().rev() {
        let tag = if role == "user" { "User" } else { "Agent" };
        ctx.push_str(&format!("[{tag}]: {content}\n\n"));
    }
    ctx.push_str(&format!("[New request]: {user_prompt}"));
    ctx
}

/// Extracts real `git diff` from `working_dir` if files were genuinely modified: what is not staged.
///
/// The repository is untrusted input: programs that it names only for a diff (`core.fsmonitor`,
/// external diff drivers, `textconv`) are not started, the call is time-limited, and every returned
/// line is run through the secret redactor. A `clean` filter still runs, as with every `git status`.
pub async fn extract_real_git_diff(working_dir: &Path) -> Option<RealGitDiff> {
    let raw = raw_git_diff(working_dir, None).await?;
    parse_git_diff_output(&raw)
}

/// What a call changed, and how sure that is.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub diff: Option<RealGitDiff>,
    pub sight: Sight,
}

impl Seen {
    fn all_or_partly(diff: Option<RealGitDiff>, is_all: bool) -> Self {
        let sight = if is_all { Sight::All } else { Sight::Partly };
        Self { diff, sight }
    }

    /// The tool may go on, or did something that nobody saw.
    #[must_use]
    pub fn or_more(mut self) -> Self {
        if self.sight == Sight::All {
            self.sight = match self.diff {
                Some(_) => Sight::Partly,
                None => Sight::None,
            };
        }
        self
    }
}

/// What a turn changed in `working_dir`; when the state before is unknown, what is not staged. More
/// may be the person's: in a folder that only got its repository now, all files are new to git.
pub async fn changes_of_turn(before: Option<&WorkingTreeSnapshot>, working_dir: &Path) -> Seen {
    if let Some(before) = before {
        return before.look(working_dir).await;
    }
    let diff = extract_real_git_diff(working_dir).await;
    let sight = match diff {
        Some(_) => Sight::Unsure,
        None => Sight::None,
    };
    Seen { diff, sight }
}

/// What a turn changed in a folder of another computer. An error: Mirk cannot tell.
pub async fn changes_of_turn_there(
    before: Option<&WorkingTreeSnapshot>,
    host: &str,
    folder: &str,
) -> Result<Seen, AgentError> {
    let Some(before) = before else {
        return Ok(Seen::default());
    };
    let now = WorkingTreeSnapshot::look_there(host, folder, Some(before)).await?;
    let Some(mut now) = now else {
        return Ok(Seen::default());
    };
    let new_files = before.compared_there(&now).new;
    let small = new_files.iter().take(MAX_NEW_FILES_SHOWN);
    // More would not come through in one answer.
    let mut room = crate::computers::MOST_TEXT;
    let small = small.filter(|(_, size)| {
        let fits = *size <= MAX_NEW_FILE_BYTES.min(room);
        room -= if fits { *size } else { 0 };
        fits
    });
    let small: Vec<String> = small.map(|(path, _)| path.to_string()).collect();
    let asked = before.maybe_gone(&now);
    let (texts, gone) = crate::computers::read_files(host, folder, &small, &asked).await;
    now.there.gone = gone;
    let files = before.files_until(&now, &texts);
    let is_all = [before, &now].iter().all(|state| {
        let more = &state.there.more;
        let is_cut = state.is_cut || state.there.is_deleted_cut || more.is_cut || more.is_own_cut;
        !is_cut && state.untracked.is_some()
    });
    let seen = Seen::all_or_partly(RealGitDiff::of(files), is_all);
    // Work of others came in, or another branch: what the turn committed cannot be told apart from it there.
    let is_alone = before.commit() == now.commit() && now.there.more.own_in_merge.is_none();
    Ok(if is_alone { seen } else { seen.or_more() })
}

/// Most new files looked at per turn; a folder with more (for example `node_modules` without a
/// `.gitignore`) is not listed at all.
const MAX_UNTRACKED_FILES: usize = 3_000;
/// Most new files of another computer whose content goes into one diff, and the most bytes read from
/// one file here or there.
const MAX_NEW_FILES_SHOWN: usize = 40;
const MAX_NEW_FILE_BYTES: u64 = 1024 * 1024;
/// Most files that were changed before a turn and whose content is kept meanwhile, and the most bytes
/// of all of them.
const MAX_KEPT_FILES: usize = 400;
const MAX_KEPT_BYTES: usize = 16 * 1024 * 1024;

type UntrackedStamp = (u64, Option<std::time::SystemTime>);

/// The uncommitted state of a folder before a turn. `git diff` leaves out files git does not
/// track yet, so new files are remembered separately by size and time.
pub struct WorkingTreeSnapshot {
    /// The commit `tracked` is compared with, and when that was. `None` where that is not known:
    /// then `tracked` holds only what was not staged.
    base: Option<(String, i64)>,
    tracked: String,
    /// `None` when they could not be listed; then no file is called new.
    untracked: Option<HashMap<String, UntrackedStamp>>,
    /// `tracked` was too long: nothing is known of the files behind its last one.
    is_cut: bool,
    kept: KeptFiles,
    there: There,
}

/// What is known only of a folder on another computer.
#[derive(Default)]
struct There {
    /// Where in `tracked` the deleted files begin, and whether not all of them are there.
    deleted_from: usize,
    is_deleted_cut: bool,
    more: crate::computers::More,
    /// Since when the files that git does not know are as they are.
    changed_at: HashMap<String, i64>,
    /// Paths of files that are gone for certain.
    gone: HashSet<String>,
}

/// What stood in the files that were changed already, or that git does not know, when a turn began.
/// Git has only the last commit, so without it a turn would get their earlier changes too.
#[derive(Default)]
struct KeptFiles {
    place: Place,
    /// Name from the folder of the repository -> the text; `None` for a file that was deleted.
    files: BTreeMap<String, Option<String>>,
    /// What git left out, by its path from the working folder. Of a folder that it left out as a whole only
    /// that one, with `/` at its end. `None`: nobody knows.
    ignored: Option<HashSet<String>>,
    /// When the turn began, how long the log of the commits was, and what was being merged.
    since: Option<std::time::SystemTime>,
    log_len: u64,
    merging: Vec<String>,
    rebasing: Vec<String>,
}

/// Where a working folder lies in its repository, and where git writes down what it does there.
#[derive(Default)]
struct Place {
    /// The folder of the repository, and how git names the working folder in it: empty or `app/`.
    root: PathBuf,
    folder: String,
    /// The commits of a merge that is not finished, the last commit of a rebase that is not, and the
    /// log of the commits the folder was at.
    merging: PathBuf,
    rebasing: PathBuf,
    log: PathBuf,
}

/// The commits that git wrote into one of its files. In a repository from somewhere else anything can
/// stand there, and it must not become an option of the next command.
fn commits_in(file: &Path) -> Vec<String> {
    let commits = std::fs::read_to_string(file).unwrap_or_default();
    let commits = commits.lines().filter(|line| is_commit(line));
    commits.map(str::to_string).collect()
}

pub(crate) fn is_commit(name: &str) -> bool {
    name.len() >= 40 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Place {
    async fn of(working_dir: &Path) -> Self {
        let mut args = vec!["rev-parse", "--show-prefix", "--show-cdup"];
        for file in ["MERGE_HEAD", "rebase-merge/orig-head", "logs/HEAD"] {
            args.extend(["--git-path", file]);
        }
        let place = run_git_readonly(working_dir, &args).await;
        let place = place.unwrap_or_default();
        let mut place = place.lines();
        let mut next = || place.next().unwrap_or_default();
        let folder = next().to_string();
        let mut root = working_dir.to_path_buf();
        root.push(next());
        Self {
            root,
            folder,
            merging: working_dir.join(next()),
            rebasing: working_dir.join(next()),
            log: working_dir.join(next()),
        }
    }

    /// The commits that the folder was at since the log had `from` bytes, and how it got there. `None`:
    /// there is no such log.
    fn steps_since(&self, from: u64) -> Option<Vec<(String, Step)>> {
        let log = std::fs::read(&self.log).ok()?;
        let new = log.get(usize::try_from(from).ok()?..)?;
        let new = String::from_utf8_lossy(new);
        // `<old commit> <new commit> <name> <time>\t<what was done>`
        let steps = new.lines().filter_map(|line| {
            let (commits, what) = line.split_once('\t').unwrap_or((line, ""));
            let mut commits = commits.split(' ');
            let old = commits.next()?;
            let new = commits.next().filter(|new| is_commit(new))?;
            // After it stands the name of a branch, or the first line of a commit.
            let is_aborted = ["rebase (abort)", "rebase: aborting"];
            let step = match old != new {
                true if what.starts_with("checkout:") => Step::Switch,
                true if is_aborted.iter().any(|start| what.starts_with(start)) => Step::Switch,
                true if what.starts_with("reset:") => Step::Reset,
                _ => Step::Other,
            };
            Some((new.to_string(), step))
        });
        Some(steps.collect())
    }
}

/// How a folder came to another commit: with `git switch`, with `git reset`, or in a way that takes the
/// work in it along, as a new commit, a merge or a rebase do.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    Switch,
    Reset,
    Other,
}

/// The text of a file, `None` when there is no such file. An error: it cannot be shown.
fn text_of(file: &Path) -> Result<Option<String>, ()> {
    let Ok(meta) = std::fs::symlink_metadata(file) else {
        return Ok(None);
    };
    if meta.is_dir() {
        return Ok(None);
    }
    if !meta.is_file() || meta.len() > MAX_NEW_FILE_BYTES {
        return Err(());
    }
    let text = std::fs::read(file).ok().map(String::from_utf8);
    let text = text.and_then(Result::ok).ok_or(())?;
    if text.contains('\0') {
        return Err(());
    }
    Ok(Some(text))
}

impl KeptFiles {
    fn take(
        place: Place,
        tracked: &str,
        untracked: Option<&HashMap<String, UntrackedStamp>>,
    ) -> Self {
        let mut kept = Self {
            log_len: std::fs::metadata(&place.log).map_or(0, |log| log.len()),
            merging: commits_in(&place.merging),
            rebasing: commits_in(&place.rebasing),
            place,
            ..Self::default()
        };
        let changed = sections_of(tracked).into_iter();
        let changed = changed.filter_map(|(_, body)| {
            let name = name_in(body)?.to_string();
            Some((name, is_deletion(body)))
        });
        let folder = &kept.place.folder;
        let new = untracked.into_iter().flat_map(HashMap::keys);
        let new: Vec<_> = new.map(|path| (format!("{folder}{path}"), false)).collect();
        let mut room = MAX_KEPT_BYTES;
        for (name, is_deleted) in changed.chain(new).take(MAX_KEPT_FILES) {
            let file = kept.place.root.join(&name);
            // One that has no room is not read at all.
            let size = std::fs::symlink_metadata(&file).map_or(0, |meta| meta.len());
            if size > room as u64 {
                continue;
            }
            let Ok(text) = text_of(&file) else {
                continue;
            };
            // Another repository in a folder of this one. Only git can tell what changed there.
            if text.is_none() && !is_deleted {
                continue;
            }
            let size = text.as_ref().map_or(0, String::len);
            if size <= room {
                room -= size;
                kept.files.insert(name, text);
            }
        }
        kept
    }
}

/// The files of `git diff` with one commit: the first line of each and all of it.
type Compared<'a> = HashMap<&'a str, &'a str>;

/// What the turn brought into the folder that others made, or that was made before: everything as
/// `git diff` of the folder with a commit.
#[derive(Default)]
struct Others {
    /// The branch that it changed over to.
    start: Option<String>,
    /// It did so with a `git reset`, which can leave the files as they were.
    may_be_soft: bool,
    /// What was merged in, and the last commit that it shares with the state before, if there is one.
    merged: Vec<(String, Option<String>)>,
    /// The same for the commits of the person that a rebase from before the turn went on with. It may
    /// not have come to all of them.
    replayed: Option<(String, Option<String>)>,
    /// Nobody knows which of the two happened, or a rebase has not come to all commits yet.
    is_unsure: bool,
}

/// A folder after a turn, and what git says about it.
struct FolderAfter<'a> {
    kept: &'a KeptFiles,
    /// Compared with the commit from before the turn, and with what came from others.
    changed: Compared<'a>,
    start: Option<Compared<'a>>,
    may_be_soft: bool,
    merged: Vec<(Compared<'a>, Option<Compared<'a>>)>,
    replayed: Option<(Compared<'a>, Option<Compared<'a>>)>,
    is_unsure: bool,
    /// Files that git does not know, before and after, by their name from the repository.
    untracked_before: HashSet<String>,
    untracked: HashSet<String>,
    /// The names that are there for certain; and all of them in small letters.
    there: HashSet<String>,
    there_in_small: HashSet<String>,
}

impl<'a> FolderAfter<'a> {
    fn new(
        before: &'a WorkingTreeSnapshot,
        now: &'a WorkingTreeSnapshot,
        others: &'a Others,
    ) -> Self {
        let folder = &before.kept.place.folder;
        let names = |state: &WorkingTreeSnapshot| -> HashSet<String> {
            let paths = state.untracked.iter().flat_map(HashMap::keys);
            paths.map(|path| format!("{folder}{path}")).collect()
        };
        let compared = |diff: &'a String| -> Compared { sections_of(diff).into_iter().collect() };
        let changed = compared(&now.tracked);
        let untracked = names(now);
        let there = changed.values().filter(|section| !is_deletion(section));
        let there = there.filter_map(|section| name_in(section).map(str::to_string));
        let there: HashSet<String> = there.chain(untracked.iter().cloned()).collect();
        let with_shared = |(theirs, shared): &'a (String, Option<String>)| {
            (compared(theirs), shared.as_ref().map(compared))
        };
        Self {
            kept: &before.kept,
            changed,
            start: others.start.as_ref().map(compared),
            may_be_soft: others.may_be_soft,
            merged: others.merged.iter().map(with_shared).collect(),
            replayed: others.replayed.as_ref().map(with_shared),
            is_unsure: others.is_unsure,
            untracked_before: names(before),
            untracked,
            there_in_small: there.iter().map(|name| name.to_lowercase()).collect(),
            there,
        }
    }

    /// What stands in a file now.
    fn text(&self, name: &str) -> Result<Option<String>, ()> {
        // Windows and macOS find `Button.tsx` under its old name `button.tsx` too.
        if !self.there.contains(name) && self.there_in_small.contains(&name.to_lowercase()) {
            return Ok(None);
        }
        text_of(&self.kept.place.root.join(name))
    }

    /// What stands in a file in the commit that `compared` belongs to. An error: nobody can tell.
    fn text_in(
        &self,
        compared: &Compared,
        name: &str,
        after: &Option<String>,
    ) -> Result<Option<String>, ()> {
        let header = section_header("", name);
        if let Some(section) = compared.get(header.as_str()) {
            let after = after.as_deref().filter(|_| !is_deletion(section));
            return text_before(section, after).ok_or(());
        }
        let is_known = !self.untracked.contains(name)
            && (!self.untracked_before.contains(name) || self.changed.contains_key(&*header));
        Ok(after.clone().filter(|_| is_known))
    }

    /// Whether all that is different is the work of the turn.
    fn is_alone(&self) -> bool {
        self.start.is_none() && self.merged.is_empty() && self.replayed.is_none()
    }

    /// `before` with what others did to the file meanwhile, so that only the work of the turn lies
    /// between it and `after`.
    fn with_others(
        &self,
        name: &str,
        before: Option<String>,
        after: &Option<String>,
    ) -> Result<Option<String>, ()> {
        if self.is_alone() {
            return Ok(before);
        }
        let committed = self.text_in(&self.changed, name, after)?;
        let mut together = before.clone();
        let mut instead = Vec::new();
        if let Some(start) = &self.start {
            let start = self.text_in(start, name, after)?;
            together = with_both(&committed, &before, &start);
            if self.may_be_soft && self.merged.is_empty() {
                instead.push(before.clone());
            }
        }
        let texts = |(theirs, shared): &(Compared, Option<Compared>)| {
            let shared = shared.as_ref();
            let shared = shared.map(|shared| self.text_in(shared, name, after));
            Ok((
                self.text_in(theirs, name, after)?,
                shared.transpose()?.flatten(),
            ))
        };
        for merged in &self.merged {
            let (theirs, shared) = texts(merged)?;
            // Without a commit that both follow, nobody knows either what is new in theirs.
            if self.is_unsure || merged.1.is_none() {
                instead.push(with_both(&committed, &before, &theirs));
                // A rebase puts their lines first.
                instead.push(with_both(&shared, &theirs, &together));
            }
            together = with_both(&shared, &together, &theirs);
        }
        if let Some(replayed) = &self.replayed {
            let (theirs, shared) = texts(replayed)?;
            instead.push(with_both(&shared, &together, &theirs));
        }
        if instead.is_empty() {
            return Ok(together);
        }
        instead.insert(0, together);
        Ok(nearest(instead, after))
    }

    /// The change of one file for the card. `None`: the turn did not change it.
    fn change(
        &self,
        name: &str,
        before: Option<String>,
        after: Option<String>,
    ) -> Option<FileChange> {
        if before == after {
            return None;
        }
        let shown = shown_name(&self.kept.place.folder, name);
        if is_same(before.as_deref(), after.as_deref()) {
            return self
                .is_alone()
                .then(|| FileChange::noted(&shown, SAME_LINES));
        }
        let own = self.with_others(name, before.clone(), &after);
        let before = own.unwrap_or(before);
        FileChange::of_texts(&shown, Texts { before, after })
    }

    /// The change of a file that stood in the last commit, or stands in the next one.
    fn change_of(&self, header: &str, section: &str) -> Option<FileChange> {
        // Only others changed it.
        let start = match &self.start {
            Some(start) => start.get(header).copied(),
            None => Some(section),
        };
        let is_theirs = |(theirs, shared): &(Compared, Option<Compared>)| {
            let shared = shared.as_ref().map(|shared| shared.get(header).copied());
            !theirs.contains_key(header) && shared == Some(start)
        };
        if start.is_none() && self.merged.is_empty() || self.merged.iter().any(is_theirs) {
            return None;
        }
        if let Some(name) = name_in(section) {
            let after = self.text(name);
            let is_last = self.changed.get(header) == Some(&section);
            if after.is_err() && is_deletion(section) && is_last {
                // Git only no longer knows it. A file that became a link has a second part.
                return None;
            }
            if is_deleted_repository(section) && self.kept.place.root.join(name).is_dir() {
                return None;
            }
            if let Ok(after) = after {
                let known = after.as_deref().filter(|_| !is_deletion(section));
                if let Some(before) = text_before(section, known) {
                    if !is_same(before.as_deref(), after.as_deref()) {
                        return self.change(name, before, after);
                    }
                    if is_deletion(section) {
                        return None;
                    }
                    if lines_changed_in(section) > 0 {
                        // How they ended cannot be seen in what git shows.
                        let shown = shown_name(&self.kept.place.folder, name);
                        let note = FileChange::noted(&shown, SAME_LINES);
                        return self.is_alone().then_some(note);
                    }
                }
            }
        }
        // Only what git says is known. As it is in one of these states, nobody touched it here;
        // otherwise the nearest one counts.
        let states = self.merged.iter().chain(&self.replayed);
        let states = states.map(|(theirs, _)| theirs);
        let states = states.chain(&self.start).map(|state| state.get(header));
        let states: Vec<&str> = states.map(|state| state.copied()).collect::<Option<_>>()?;
        let nearest = states.into_iter().chain([section]);
        let nearest = nearest.min_by_key(|section| lines_changed_in(section))?;
        let mut file = files_of(nearest).pop()?;
        file.path = shown_name(&self.kept.place.folder, &file.path);
        Some(file)
    }
}

fn is_deletion(section: &str) -> bool {
    says_in_head(section, "deleted file")
}

fn is_new_file(section: &str) -> bool {
    says_in_head(section, "new file")
}

/// Git names another repository in the folder like a file.
fn is_deleted_repository(section: &str) -> bool {
    says_in_head(section, "deleted file mode 160000")
}

/// The name of a file without the `/` that another repository has in one list of git and not in the other.
fn bare(path: &str) -> &str {
    path.trim_end_matches('/')
}

/// Git tells of a file that became a link, or the other way round, in two parts.
fn push_part(files: &mut Vec<FileChange>, file: FileChange) {
    let is_second = |first: &&mut FileChange| {
        let has_texts = first.texts.is_some() || file.texts.is_some();
        // Of a file that had changes before, the second part is not called new.
        let is_gone = |file: &FileChange| file.kind == FileKind::Deleted;
        first.path == file.path && !has_texts && is_gone(first) && !is_gone(&file)
    };
    match files.last_mut().filter(is_second) {
        Some(first) => {
            first.kind = FileKind::Changed;
            first.additions += file.additions;
            first.text.push_str(&file.text);
        }
        None => files.push(file),
    }
}

fn says_in_head(section: &str, what: &str) -> bool {
    let mut head = section.lines().take_while(|line| !line.starts_with("@@"));
    head.any(|line| line.starts_with(what))
}

/// Whether one of the files that are gone had this text. A file that the turn moved is as old as it
/// was.
fn was_moved(files: &[FileChange], text: &str) -> bool {
    let texts = files.iter().filter_map(|file| file.texts.as_deref());
    let mut gone = texts.filter(|texts| texts.after.is_none());
    gone.any(|texts| is_same(texts.before.as_deref(), Some(text)))
}

/// Git names a file from the folder of the repository. People and tools know it from the project,
/// which is `folder` in it (empty or `app/`): `src/a.rs`, or `../docs/a.md` beside the project.
fn shown_name(folder: &str, name: &str) -> String {
    let mut folder = folder;
    let mut shown = String::new();
    while !name.starts_with(folder) {
        let above = folder.trim_end_matches('/').rfind('/');
        folder = above.map_or("", |at| &folder[..=at]);
        shown.push_str("../");
    }
    shown + &name[folder.len()..]
}

/// The name of the file in one section of `git diff`. `None` for one that git writes in quotes.
fn name_in(section: &str) -> Option<&str> {
    // The same name twice: moved files are not looked for.
    let names = section.lines().next()?.strip_prefix("diff --git a/")?;
    let (name, other) = names.split_at_checked(names.len().checked_sub(3)? / 2)?;
    (other.strip_prefix(" b/") == Some(name)).then_some(name)
}

impl WorkingTreeSnapshot {
    pub async fn take(working_dir: &Path) -> Option<Self> {
        let since = std::time::SystemTime::now();
        let (head, place) = tokio::join!(head_of(working_dir), Place::of(working_dir));
        let (state, ignored) = tokio::join!(
            Self::take_against(working_dir, head.clone()),
            ignored_files(working_dir)
        );
        // A new project: the first repository in it is work of the turn.
        let is_empty = || std::fs::read_dir(working_dir).is_ok_and(|mut dir| dir.next().is_none());
        let state = state.or_else(|| {
            is_empty().then(|| Self {
                base: head.map(|head| (head, chrono::Utc::now().timestamp())),
                tracked: String::new(),
                untracked: Some(HashMap::new()),
                is_cut: false,
                kept: KeptFiles::default(),
                there: There::default(),
            })
        });
        let mut state = state?;
        state.kept = KeptFiles::take(place, &state.tracked, state.untracked.as_ref());
        state.kept.since = Some(since);
        state.kept.ignored = ignored;
        Some(state)
    }

    async fn take_against(working_dir: &Path, base: Option<String>) -> Option<Self> {
        let (tracked, untracked) = tokio::join!(
            raw_git_diff(working_dir, base.as_deref()),
            untracked_files(working_dir)
        );
        let now = chrono::Utc::now().timestamp();
        Some(Self {
            base: base.map(|base| (base, now)),
            tracked: tracked?,
            untracked,
            is_cut: false,
            kept: KeptFiles::default(),
            there: There::default(),
        })
    }

    /// The same for a folder of another computer; `None` when it is in no repository. Fails when the
    /// computer or the folder cannot be reached.
    pub async fn take_there(host: &str, folder: &str) -> Result<Option<Self>, AgentError> {
        Self::look_there(host, folder, None).await
    }

    /// `since`: how it was when the turn began.
    async fn look_there(
        host: &str,
        folder: &str,
        since: Option<&Self>,
    ) -> Result<Option<Self>, AgentError> {
        let since = since.and_then(|since| {
            let (commit, at) = since.base.clone()?;
            let merging = since.kept.merging.first().cloned().unwrap_or_default();
            Some(crate::computers::Base {
                commit,
                at,
                merging,
            })
        });
        let state =
            crate::computers::folder_state(host, folder, MAX_UNTRACKED_FILES, since.as_ref());
        let Some(mut state) = state.await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            // The texts would have to be sent here before every message.
            kept: KeptFiles {
                place: Place {
                    folder: state.place,
                    ..Place::default()
                },
                merging: Some(state.base.merging)
                    .filter(|commit| is_commit(commit))
                    .into_iter()
                    .collect(),
                ignored: state.more.ignored.take(),
                ..KeptFiles::default()
            },
            base: Some((state.base.commit, state.base.at)),
            untracked: state.untracked.as_ref().map(|files| {
                let files = files.iter();
                files
                    .map(|(path, stamp)| (path.clone(), stamp_there(stamp)))
                    .collect()
            }),
            there: There {
                deleted_from: state.tracked.text.len(),
                is_deleted_cut: state.deleted.is_cut,
                changed_at: state
                    .untracked
                    .into_iter()
                    .flatten()
                    .map(|(path, stamp)| (path, stamp.changed_at))
                    .collect(),
                more: state.more,
                gone: HashSet::new(),
            },
            is_cut: state.tracked.is_cut,
            tracked: state.tracked.text + &state.deleted.text,
        }))
    }

    /// The commit that the folder was at.
    pub fn commit(&self) -> Option<&str> {
        self.base.as_ref().map(|(commit, _)| commit.as_str())
    }

    #[cfg(test)]
    async fn changes_since(&self, working_dir: &Path) -> Option<RealGitDiff> {
        self.look(working_dir).await.diff
    }

    /// What changed in `working_dir` since this snapshot.
    async fn look(&self, working_dir: &Path) -> Seen {
        let head = head_of(working_dir).await;
        let before = self.base.as_ref().map(|(before, _)| before.clone());
        let now = Self::take_against(working_dir, before.or_else(|| head.clone())).await;
        let now = match now {
            Some(now) => now,
            None => {
                let Some(before) = self.commit() else {
                    return Seen::default();
                };
                let is_there = ["cat-file", "-e", before];
                if run_git_readonly(working_dir, &is_there).await.is_some() {
                    // Git took too long, and compared with another commit the card would be wrong.
                    return Seen::default();
                }
                // That commit is gone: it is another repository now.
                match Self::take_against(working_dir, head.clone()).await {
                    Some(now) => now,
                    None => return Seen::default(),
                }
            }
        };
        let others = self.others(working_dir, head.as_deref(), &now).await;
        let after = FolderAfter::new(self, &now, &others);
        let place = &self.kept.place;
        // Memory for later calls of the turn, which are put together with this one.
        let mut room = MAX_KEPT_BYTES;
        let mut fits = |mut file: FileChange| {
            let texts = file.texts.as_deref();
            let sizes = texts.map(|texts| [&texts.before, &texts.after]);
            let sizes = sizes.into_iter().flatten().flatten().map(String::len);
            let size: usize = sizes.sum();
            if size > room {
                (file.texts, file.is_whole) = (None, true);
            } else {
                room -= size;
            }
            file
        };
        let mut files = Vec::new();
        for (name, before) in &self.kept.files {
            let Ok(text) = after.text(name) else { continue };
            let Some(mut file) = after.change(name, before.clone(), text) else {
                continue;
            };
            let texts = file.texts.as_deref();
            file.is_exact = texts.is_some_and(|texts| texts.before == *before);
            files.push(fits(file));
        }
        // A file that lay there before is no new one because it was staged or committed.
        let old = self.untracked.iter().flatten().filter(|(path, stamp)| {
            stamp_of(&working_dir.join(path)).is_some_and(|now| now == **stamp)
        });
        let old: HashSet<String> = old
            .map(|(path, _)| section_header(&place.folder, bare(path)))
            .collect();
        let changed_before: Compared = sections_of(&self.tracked).into_iter().collect();
        // Not all files that git did not know were seen before the turn: none beside the project, none
        // that it left out, and none at all when they were too many.
        let has_other_rules = self.has_other_rules(&now, &after);
        let was_left_out = self.left_out_before(&now, has_other_rules);
        let is_unseen = |name: &str| {
            let path = name.strip_prefix(&*place.folder);
            self.untracked.is_none() || path.is_none_or(&was_left_out)
        };
        let may_be_old = |name: &str| is_unseen(name) && self.is_older(&place.root.join(name));
        let has_lost_text = self.has_lost_text(working_dir, &now);
        let is_as_before = same_as_before(&self.tracked, &now.tracked);
        let mut unsure = Vec::new();
        for (header, section) in sections_of(&now.tracked) {
            let name = name_in(section);
            let is_done = name.is_some_and(|name| self.has_looked_at(&after, name));
            if is_done || old.contains(header) || is_as_before(header, section) {
                continue;
            }
            let Some(mut file) = after.change_of(header, section) else {
                continue;
            };
            // Else its text from before would be known.
            let was_unknown = name.is_some_and(|name| after.untracked_before.contains(name));
            file.has_older = was_unknown || changed_before.contains_key(header);
            if file.has_older && file.kind == FileKind::New {
                file.was_there();
            }
            let is_new = is_new_file(section) && !file.has_older;
            file.is_exact = is_new && !has_lost_text && name.is_some_and(|name| !is_unseen(name));
            if is_new_file(section) && name.is_some_and(may_be_old) {
                unsure.push(file);
            } else {
                push_part(&mut files, fits(file));
            }
        }
        unsure.retain(|file| {
            let texts = file.texts.as_deref();
            let text = texts.and_then(|texts| texts.after.as_deref());
            text.is_some_and(|text| was_moved(&files, text))
        });
        files.extend(unsure.into_iter().map(fits));
        files.extend(self.new_files_shown(working_dir, &now, &after, &files));
        files.extend(self.lost_files(working_dir, &now));
        if self.commit() == now.commit() {
            files.extend(self.taken_back(&now, |name, section| {
                let file = place.root.join(name);
                let is_there = || std::fs::symlink_metadata(&file).is_ok();
                // Git may have been told to leave it out, or to know it again.
                let is_untouched =
                    || is_new_file(section) || is_deletion(section) && self.is_older(&file);
                self.has_looked_at(&after, name) || is_there() && is_untouched()
            }));
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let is_all = self.untracked.is_some() && now.untracked.is_some();
        Seen::all_or_partly(RealGitDiff::of(files), is_all)
    }

    /// Whether the text of this file from before the turn was compared with the one after it.
    fn has_looked_at(&self, after: &FolderAfter, name: &str) -> bool {
        self.kept.files.contains_key(name) && after.text(name).is_ok()
    }

    /// With other rules, git may name files now that it left out before.
    fn has_other_rules(&self, now: &Self, after: &FolderAfter) -> bool {
        let ignored = ".gitignore";
        let mut new_files = self.new_files(now).into_iter();
        after.changed.keys().any(|header| header.ends_with(ignored))
            || new_files.any(|(path, _)| path.ends_with(ignored))
            || self.kept.files.keys().any(|name| name.ends_with(ignored))
    }

    /// Tells of a path whether git may have left it out before the turn: by its rules, or because it lay in
    /// another repository, which git only names as a whole.
    fn left_out_before<'a>(
        &'a self,
        now: &'a Self,
        has_other_rules: bool,
    ) -> impl Fn(&str) -> bool + 'a {
        let links = sections_of(&now.tracked).into_iter();
        let links = links.filter(|(_, section)| is_deleted_repository(section));
        let links = links.filter_map(|(_, section)| {
            let name = name_in(section)?;
            name.strip_prefix(&*self.kept.place.folder)
        });
        let links: HashSet<&str> = links.collect();
        move |path| {
            let folders = || path.match_indices('/').map(|(at, _)| &path[..=at]);
            let is_in_repository = folders().any(|folder| {
                let unknown = self.untracked.as_ref();
                links.contains(bare(folder))
                    || unknown.is_some_and(|files| files.contains_key(folder))
            });
            let is_ignored = self
                .kept
                .ignored
                .as_ref()
                .map_or(has_other_rules, |ignored| {
                    ignored.contains(path) || folders().any(|folder| ignored.contains(folder))
                });
            is_in_repository || is_ignored
        }
    }

    /// Whether a file is gone that git did not know and whose text was not kept. It may have been moved,
    /// and a new file may hold the only copy of it.
    fn has_lost_text(&self, working_dir: &Path, now: &Self) -> bool {
        let folder = &self.kept.place.folder;
        let mut before = self.untracked.iter().flat_map(HashMap::keys);
        before.any(|path| {
            let is_there = || {
                let files = now.untracked.as_ref();
                files.is_some_and(|files| files.contains_key(path))
                    || std::fs::symlink_metadata(working_dir.join(path)).is_ok()
            };
            let name = format!("{folder}{path}");
            !self.kept.files.contains_key(&name) && !is_there()
        })
    }

    /// Whether a file is older than the turn.
    fn is_older(&self, file: &Path) -> bool {
        let meta = std::fs::symlink_metadata(file).ok();
        let times = meta.map(|meta| [meta.modified(), meta.created()]);
        let mut times = times.into_iter().flatten().flatten();
        let since = self.kept.since;
        since.is_some_and(|since| times.all(|time| time < since))
    }

    /// The new files that git does not know.
    fn new_files_shown(
        &self,
        working_dir: &Path,
        now: &Self,
        after: &FolderAfter,
        others: &[FileChange],
    ) -> Vec<FileChange> {
        let folder = &self.kept.place.folder;
        let new_files = self.new_files(now);
        let has_other_rules = self.has_other_rules(now, after);
        let was_left_out = self.left_out_before(now, has_other_rules);
        let changed_before: Compared = sections_of(&self.tracked).into_iter().collect();
        let has_lost_text = self.has_lost_text(working_dir, now);
        let mut room = MAX_KEPT_BYTES as u64;
        let mut files = Vec::new();
        for (path, size) in new_files {
            let name = format!("{folder}{path}");
            let was_there = after.untracked_before.contains(&name);
            let header = section_header("", bare(&name));
            let was_known = after.changed.contains_key(&*header)
                // Git only no longer knows this repository.
                || path.ends_with('/') && changed_before.contains_key(&*header);
            if was_known || self.has_looked_at(after, &name) {
                continue;
            }
            let text = match size <= room {
                true => text_of(&working_dir.join(path)),
                false => Err(()),
            };
            let is_unseen = !was_there && was_left_out(path);
            if is_unseen && self.is_older(&working_dir.join(path)) {
                let text = text.as_ref().ok().and_then(Option::as_deref);
                if !text.is_some_and(|text| was_moved(others, text)) {
                    continue;
                }
            }
            let file = match text {
                Ok(None) if path.ends_with('/') => Some(FileChange::noted(path, NEW_UNSEEN)),
                Ok(None) => None,
                Ok(after) => {
                    room -= size.min(room);
                    let texts = Texts {
                        before: None,
                        after,
                    };
                    FileChange::of_texts(path, texts)
                }
                Err(()) if was_there => Some(FileChange::noted(path, CHANGED_UNSEEN)),
                Err(()) => Some(FileChange::noted(path, NEW_UNSEEN)),
            };
            let Some(mut file) = file else { continue };
            if was_there {
                file.was_there();
            }
            // One that git left out before may be older than the answer.
            file.is_exact = !was_there && !is_unseen && !has_lost_text;
            files.push(file);
        }
        files
    }

    /// Files that the person had changed and that are as in the last commit now: only git knew these changes.
    /// `is_known`: what stood in the file is known, and so it was compared already, or it is there.
    fn taken_back(&self, now: &Self, is_known: impl Fn(&str, &str) -> bool) -> Vec<FileChange> {
        let folder = &self.kept.place.folder;
        let still: HashSet<&str> = sections_of(&now.tracked)
            .into_iter()
            .map(|(header, _)| header)
            .collect();
        let unknown: HashSet<String> = now
            .untracked
            .iter()
            .flat_map(HashMap::keys)
            .map(|path| section_header(folder, bare(path)))
            .collect();
        let gone = sections_of(&self.tracked).into_iter();
        let gone = gone.filter(|(header, section)| {
            !still.contains(header)
                && !unknown.contains(*header)
                && !name_in(section).is_some_and(|name| is_known(name, section))
        });
        let files = gone.filter_map(|(_, section)| {
            let note = match is_new_file(section) {
                true => GONE_UNSEEN,
                false => CHANGED_UNSEEN,
            };
            let path = files_of(section).pop()?.path;
            let mut file = FileChange::noted(&shown_name(folder, &path), note);
            (file.has_older, file.is_taken_back) = (true, true);
            Some(file)
        });
        files.collect()
    }

    /// Files that git did not know, whose text was not kept, and that are gone.
    fn lost_files(&self, working_dir: &Path, now: &Self) -> Vec<FileChange> {
        let stamps = self.new_stamps(now);
        let folder = &self.kept.place.folder;
        let lost = self.untracked.iter().flatten().filter(|(path, stamp)| {
            !self.kept.files.contains_key(&format!("{folder}{path}"))
                && std::fs::symlink_metadata(working_dir.join(path)).is_err()
                // One like it is where the turn moved it to.
                && !stamps.contains(stamp)
        });
        let lost = lost.map(|(path, _)| FileChange::noted(path, GONE_UNSEEN));
        lost.collect()
    }

    /// What the turn brought into the folder that others made: with a pull, a merge that may not be
    /// finished yet, a rebase or a change of the branch.
    async fn others(&self, working_dir: &Path, head: Option<&str>, now: &Self) -> Others {
        let mut others = Others::default();
        let (Some((before, at)), Some(head)) = (&self.base, head) else {
            return others;
        };
        let kept = &self.kept;
        let mut heads = vec![head.to_string()];
        heads.extend(commits_in(&kept.place.merging));
        let steps = kept.place.steps_since(kept.log_len);
        others.is_unsure = steps.is_none() || kept.place.rebasing.exists();
        if steps.as_ref().is_none_or(Vec::is_empty) && heads.iter().all(|head| head == before) {
            return others;
        }
        let had_commit = empty_tree(working_dir).await.as_ref() != Some(before);
        let bases_of = |heads: Vec<String>| async move {
            bases_of(working_dir, (before, *at), had_commit, &heads).await
        };
        let shared_by = |one: String, other: String| async move {
            let args = ["merge-base", &one, &other];
            let shared = run_git_readonly(working_dir, &args).await?;
            Some(shared.trim().to_string())
        };
        // The branch that the work stands on, for each commit that the folder was at. `None`: still the
        // one from before the turn.
        let mut start: Option<String> = None;
        let mut start_of = HashMap::from([(before.clone(), None)]);
        let mut steps = steps.into_iter().flatten().peekable();
        while let Some((commit, step)) = steps.next() {
            let next = steps.peek().map(|(_, step)| *step);
            if step == Step::Switch && next == Some(Step::Switch) {
                // Nothing happened there. A search through the history does this very often.
                continue;
            }
            if step != Step::Other {
                let had_start = start.is_some();
                if let Some(known) = start_of.get(&commit) {
                    start = known.clone();
                } else {
                    let old = bases_of(vec![commit.clone()]).await.into_iter().next();
                    let shared = match &old {
                        Some(old) => shared_by(before.clone(), old.clone()).await,
                        None => None,
                    };
                    // Commits that were taken back leave their files, or that is the work of the turn.
                    if step == Step::Switch || shared != old {
                        start = old.filter(|old| old != before);
                    }
                }
                others.may_be_soft =
                    step == Step::Reset && start.is_some() && (!had_start || others.may_be_soft);
            }
            start_of.insert(commit, start.clone());
        }
        if let Some(start) = &start {
            others.start = raw_git_diff(working_dir, Some(start)).await;
        }
        let from = start.filter(|_| others.start.is_some());
        let from = from.unwrap_or_else(|| before.clone());
        let mut bases = bases_of(heads).await;
        // The person was in the middle of this merge.
        bases.retain(|commit| commit != &from && !kept.merging.contains(commit));
        let rebased = kept.rebasing.iter().filter(|_| from == *before);
        for commit in bases.iter().chain(rebased) {
            let shared = shared_by(from.clone(), commit.clone()).await;
            // An older state of the same work: commits were taken back or made anew.
            if shared.as_ref() == Some(commit) && !others.is_unsure {
                continue;
            }
            let theirs = match commit == before {
                true => Some(now.tracked.clone()),
                false => raw_git_diff(working_dir, Some(commit)).await,
            };
            let Some(theirs) = theirs else { continue };
            let shared = match shared {
                Some(shared) if shared == *before => Some(now.tracked.clone()),
                Some(shared) if shared == *commit => Some(theirs.clone()),
                Some(shared) => {
                    let changed = sections_of(&now.tracked).into_iter();
                    let changed = changed.filter_map(|(_, section)| name_in(section));
                    let names = changed.chain(kept.files.keys().map(String::as_str));
                    let names: BTreeSet<&str> = names.collect();
                    git_diff_of(working_dir, &shared, &names).await
                }
                None => None,
            };
            if kept.rebasing.contains(commit) {
                others.replayed = Some((theirs, shared));
            } else {
                others.merged.push((theirs, shared));
            }
        }
        others
    }

    /// Files that are new or different and that git does not track, with their size.
    fn new_files<'a>(&self, now: &'a Self) -> Vec<(&'a str, u64)> {
        let mut new_files: Vec<(&str, u64)> = match (&self.untracked, &now.untracked) {
            (Some(before), Some(after)) => after
                .iter()
                .filter(|(path, stamp)| before.get(*path) != Some(stamp))
                .map(|(path, stamp)| (path.as_str(), stamp.0))
                .collect(),
            _ => Vec::new(),
        };
        new_files.sort_unstable();
        new_files
    }

    /// The sizes and times of files that are new or different. Folders all have the same.
    fn new_stamps<'a>(&self, now: &'a Self) -> HashSet<&'a UntrackedStamp> {
        let before = self.untracked.as_ref();
        let files = now.untracked.iter().flatten();
        let new = files.filter(|(path, stamp)| {
            let is_folder = path.ends_with('/');
            !is_folder && before.and_then(|files| files.get(*path)) != Some(*stamp)
        });
        new.map(|(_, stamp)| stamp).collect()
    }

    /// Tells what the turn did in a folder of another computer from what lay there before.
    fn compared_there<'a>(&self, now: &'a Self) -> ComparedThere<'a> {
        let folder = &self.kept.place.folder;
        let more = &now.there.more;
        // What is deleted is a list of its own, and each ends where it was cut.
        let before = self.tracked.split_at(self.there.deleted_from);
        let after = now.tracked.split_at(now.there.deleted_from);
        let mut changed = changed_since(before.0, after.0, self.is_cut);
        changed.extend(changed_since(before.1, after.1, self.there.is_deleted_cut));
        let changed_before: HashSet<&str> = sections_of(&self.tracked)
            .into_iter()
            .map(|(header, _)| header)
            .collect();
        changed.retain(|(header, section)| {
            let Some(name) = name_in(section) else {
                return true;
            };
            let is_as =
                |own: &Option<HashSet<String>>| own.as_ref().is_some_and(|own| !own.contains(name));
            // As in the branch that is being merged, or as in the commit from before the turn.
            let is_untouched = is_as(&more.own_since) && !changed_before.contains(header);
            !is_as(&more.own_in_merge) && !is_untouched
        });
        let new = self.new_files(now);
        // With other rules, git names files that lay there before and that it had left out.
        let ignored = ".gitignore";
        let has_other_rules = changed.iter().any(|(header, _)| header.ends_with(ignored))
            || new.iter().any(|(path, _)| path.ends_with(ignored));
        // On a Mac a file is found under its old name when only capital letters are different.
        let new_names: HashSet<String> =
            more.added.keys().map(|name| name.to_lowercase()).collect();
        // Git only no longer knows these.
        let is_forgotten = |section: &str| {
            let is_there = |name: &str| {
                more.still_there.contains(name) && !new_names.contains(&name.to_lowercase())
                    || is_deleted_repository(section)
                        && more.still_there.contains(&format!("{name}/"))
            };
            is_deletion(section) && (more.is_cut || name_in(section).is_some_and(is_there))
        };
        let (forgotten, mut sections): (Vec<_>, Vec<_>) = changed
            .into_iter()
            .partition(|(_, section)| is_forgotten(section));
        let forgotten: HashMap<&str, &str> = forgotten
            .into_iter()
            .filter_map(|(_, section)| Some((name_in(section)?, section)))
            .collect();
        // The files of a folder that was moved are as old as they were.
        let last_name = |path: &str| {
            bare(path)
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string()
        };
        let deleted = sections.iter().filter(|(_, section)| is_deletion(section));
        let deleted = deleted.filter_map(|(_, section)| name_in(section).map(last_name));
        let maybe_gone = self.maybe_gone(now);
        let maybe_gone = maybe_gone.iter().map(|path| last_name(path));
        let lost: HashSet<String> = deleted.chain(maybe_gone).collect();
        let is_old = |name: &str, changed_at: Option<&i64>| {
            let since = self.base.as_ref().map(|(_, at)| at);
            let is_older = changed_at.zip(since).is_some_and(|(at, since)| at < since);
            is_older && !lost.contains(&last_name(name))
        };
        let was_left_out = self.left_out_before(now, has_other_rules);
        let unknown = |path: &str| self.untracked.as_ref()?.get(path);
        sections.retain(|(_, section)| {
            let Some(name) = name_in(section) else {
                return true;
            };
            if !is_new_file(section) {
                return true;
            }
            let path = name.strip_prefix(folder.as_str());
            let before = path.and_then(|path| unknown(path).or(unknown(&format!("{path}/"))));
            let added = more.added.get(name);
            if let Some(before) = before {
                return added.map_or(!more.is_cut, |added| stamp_there(added) != *before);
            }
            let is_unseen = self.untracked.is_none() || path.is_none_or(&was_left_out);
            let was_there = match added {
                Some(added) => is_old(name, Some(&added.changed_at)),
                None => more.is_cut,
            };
            !(is_unseen && was_there)
        });
        let new = new.into_iter().filter(|(path, _)| {
            let name = format!("{folder}{path}");
            let is_old = || is_old(&name, now.there.changed_at.get(*path));
            match forgotten.contains_key(bare(&name)) {
                true => !path.ends_with('/') && !is_old(),
                false => unknown(path).is_some() || !was_left_out(path) || !is_old(),
            }
        });
        ComparedThere {
            new: new.collect(),
            sections,
            forgotten,
        }
    }

    /// What a turn changed in a folder of another computer, from what is known here of both states.
    /// `texts`: what stands in its new files.
    fn files_until(&self, now: &Self, texts: &HashMap<String, String>) -> Vec<FileChange> {
        let folder = &self.kept.place.folder;
        let compared = self.compared_there(now);
        // What was changed before the turn already is not told apart there.
        let changed = sections_of(&self.tracked).into_iter();
        let changed = changed.map(|(header, _)| header.to_string());
        let unknown = self.untracked.iter().flat_map(HashMap::keys);
        let unknown = unknown.map(|path| section_header(folder, bare(path)));
        let older: HashSet<String> = changed.chain(unknown).collect();
        let told = |mut file: FileChange, header: &str| {
            file.has_older = older.contains(header);
            if file.has_older && file.kind == FileKind::New {
                file.was_there();
            }
            // Then it also holds what an earlier call of the turn did. Else that call committed its part.
            file.is_whole = file.has_older;
            file
        };
        let mut files = Vec::new();
        for (header, section) in compared.sections {
            for mut file in files_of(section) {
                file.path = shown_name(folder, &file.path);
                push_part(&mut files, told(file, header));
            }
        }
        for (path, _) in compared.new {
            let name = format!("{folder}{path}");
            let text = texts.get(path);
            let file = match compared.forgotten.get(&*name) {
                Some(section) => {
                    let before = text.and_then(|_| text_before(section, None));
                    match before {
                        Some(before) => {
                            let after = text.map(String::as_str);
                            FileChange::lines_alone(path, before.as_deref(), after)
                        }
                        None => Some(FileChange::noted(path, CHANGED_UNSEEN)),
                    }
                }
                None => {
                    let section = text.and_then(|text| new_file_text(path, text));
                    let file = section.and_then(|section| files_of(&section).pop());
                    Some(file.unwrap_or_else(|| FileChange::noted(path, NEW_UNSEEN)))
                }
            };
            files.extend(file.map(|file| told(file, &section_header("", bare(&name)))));
        }
        if self.commit() == now.commit() && !now.is_cut && !now.there.is_deleted_cut {
            files.extend(self.taken_back(now, |name, section| {
                // Whether a new one is gone was asked there. And some were there all the time.
                is_new_file(section) || self.there.more.still_there.contains(name)
            }));
        }
        files.extend(self.gone_there(now));
        files
    }

    /// Paths of files that git did not know there, or that were only staged, and that it does not name any
    /// more. They can be gone, but also be left out by new rules, or lie in another repository now.
    fn maybe_gone(&self, now: &Self) -> Vec<String> {
        let folder = &self.kept.place.folder;
        let known = sections_of(&now.tracked).into_iter();
        let known: HashSet<&str> = known.map(|(header, _)| header).collect();
        let is_named = |path: &str| {
            let files = now.untracked.as_ref();
            files.is_some_and(|files| files.contains_key(path))
                || known.contains(&*section_header(folder, bare(path)))
        };
        let unknown = self.untracked.iter().flat_map(HashMap::keys);
        let unknown = unknown.filter(|path| !is_named(path)).cloned();
        let staged = sections_of(&self.tracked).into_iter();
        let staged = staged.filter(|(header, section)| {
            is_new_file(section)
                && !says_in_head(section, "new file mode 160000")
                && !known.contains(header)
        });
        let staged = staged.filter_map(|(_, section)| Some(shown_name(folder, name_in(section)?)));
        let staged = staged.filter(|path| !is_named(path));
        // Under a name that could not be read nothing is found.
        let is_clear = |path: &String| {
            !path.contains(|c: char| c.is_control() || c == char::REPLACEMENT_CHARACTER)
        };
        unknown.chain(staged).filter(is_clear).collect()
    }

    /// The files of these that are gone. One like it is where the turn moved it to.
    fn gone_there(&self, now: &Self) -> Vec<FileChange> {
        let folder = &self.kept.place.folder;
        let mut stamps: HashSet<UntrackedStamp> =
            self.new_stamps(now).into_iter().copied().collect();
        let (before, after): (Compared, Compared) = (
            sections_of(&self.tracked).into_iter().collect(),
            sections_of(&now.tracked).into_iter().collect(),
        );
        // Not those of files that lay there before, staged or not.
        let added = now.there.more.added.iter().filter(|(name, stamp)| {
            let path = name.strip_prefix(folder.as_str());
            let unknown = path.and_then(|path| self.untracked.as_ref()?.get(path));
            let header = section_header("", name);
            let staged = before.get(&*header);
            unknown != Some(&stamp_there(stamp))
                && (staged.is_none() || staged != after.get(&*header))
        });
        stamps.extend(added.map(|(_, stamp)| stamp_there(stamp)));
        let was_moved = |path: &String| {
            let stamp = self.untracked.as_ref().and_then(|files| files.get(path));
            stamp
                .is_some_and(|stamp| stamp.0 != crate::computers::NO_FILE && stamps.contains(stamp))
        };
        let mut gone = self.maybe_gone(now);
        gone.retain(|path| now.there.gone.contains(path) && !was_moved(path));
        gone.sort_unstable();
        gone.iter()
            .map(|path| FileChange::noted(path, GONE_UNSEEN))
            .collect()
    }
}

/// What git says after a turn about a folder of another computer, without what lay there before.
struct ComparedThere<'a> {
    /// The first line of each part of `git diff` and all of it.
    sections: Vec<(&'a str, &'a str)>,
    /// The parts of files that git calls deleted only because it no longer knows them, by their name.
    forgotten: HashMap<&'a str, &'a str>,
    /// The path and size of files that git does not know.
    new: Vec<(&'a str, u64)>,
}

fn stamp_there(stamp: &crate::computers::Stamp) -> UntrackedStamp {
    let time = u64::try_from(stamp.time).ok().map(Duration::from_secs);
    let time = time.and_then(|time| std::time::UNIX_EPOCH.checked_add(time));
    (stamp.size, time)
}

/// Files in `working_dir` that git neither tracks nor ignores.
async fn untracked_files(working_dir: &Path) -> Option<HashMap<String, UntrackedStamp>> {
    let raw = run_git_readonly(
        working_dir,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )
    .await?;
    let paths: Vec<&str> = raw.split('\0').filter(|p| !p.is_empty()).collect();
    if paths.len() > MAX_UNTRACKED_FILES {
        return None;
    }
    Some(
        paths
            .into_iter()
            .filter_map(|path| {
                let stamp = stamp_of(&working_dir.join(path))?;
                Some((path.to_string(), stamp))
            })
            .collect(),
    )
}

/// What git leaves out in `working_dir`. Of a folder that it leaves out as a whole only that one.
async fn ignored_files(working_dir: &Path) -> Option<HashSet<String>> {
    let args = [
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "-z",
    ];
    let raw = run_git_readonly(working_dir, &args).await?;
    Some(crate::computers::left_out(raw.split('\0')))
}

/// Of a folder, which is then another repository, only that it is there.
fn stamp_of(file: &Path) -> Option<UntrackedStamp> {
    let meta = std::fs::symlink_metadata(file).ok()?;
    match meta.is_dir() {
        true => Some((0, None)),
        false => Some((meta.len(), meta.modified().ok())),
    }
}

fn section_header(folder: &str, path: &str) -> String {
    format!("diff --git a/{folder}{path} b/{folder}{path}")
}

/// The commits on which the work of a turn stands that began at the commit `before`, at the second
/// `at`, and ended at the commits `heads`. Commits made meanwhile are its work. Older ones came with a
/// pull, or belong to a branch that it changed to. Without `had_commit`, `before` is the empty tree.
async fn bases_of(
    working_dir: &Path,
    (before, at): (&str, i64),
    had_commit: bool,
    heads: &[String],
) -> Vec<String> {
    const MOST: usize = 5;
    if heads.iter().all(|head| head == before) {
        return vec![before.to_string()];
    }
    let not_before = format!("^{before}");
    let mut args = vec!["rev-list", "--timestamp", "--parents", "--max-count=500"];
    args.extend(heads.iter().map(String::as_str));
    if had_commit {
        args.push(&not_before);
    }
    args.push("--");
    let listed = run_git_readonly(working_dir, &args).await;
    let listed = listed.unwrap_or_default();
    // What each commit of the turn follows.
    let made: HashMap<&str, Vec<&str>> = listed
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let time: i64 = words.next()?.parse().ok()?;
            let commit = words.next()?;
            (time >= at).then(|| (commit, words.collect()))
        })
        .collect();
    let mut bases = Vec::new();
    let mut seen = HashSet::new();
    let mut next: Vec<&str> = heads.iter().map(String::as_str).collect();
    while let Some(commit) = next.pop() {
        if !seen.insert(commit) {
            continue;
        }
        match made.get(commit) {
            Some(follows) => next.extend(follows),
            None => bases.push(commit.to_string()),
        }
    }
    bases.truncate(MOST);
    bases
}

fn new_file_text(path: &str, text: &str) -> Option<String> {
    if text.contains('\0') {
        return None;
    }
    if text.is_empty() {
        return Some(format!("diff --git a/{path} b/{path}\nnew file\n"));
    }
    let mut section = format!(
        "diff --git a/{path} b/{path}\nnew file\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
        text.lines().count()
    );
    for line in text.lines() {
        section.push('+');
        section.push_str(line);
        section.push('\n');
    }
    Some(section)
}

/// Keeps only the per-file sections of `after` that are new or different from `before`, so
/// changes that were already uncommitted before a turn are not shown as the agent's work.
/// `is_cut`: `before` has not all files, only the first ones in the order of git.
fn changed_since<'a>(before: &str, after: &'a str, is_cut: bool) -> Vec<(&'a str, &'a str)> {
    let old = sections_of(before);
    let last = old.last().map(|(header, _)| *header).filter(|_| is_cut);
    let is_as_before = same_as_before(before, after);
    sections_of(after)
        .into_iter()
        .filter(|(header, _)| last.is_none_or(|last| *header <= last))
        .filter(|(header, section)| !is_as_before(header, section))
        .collect()
}

/// Whether a part of `after` was there before. A file that became a link has two parts with one first line:
/// its last one counts, as the first one alone says that the file is gone.
fn same_as_before<'a>(before: &'a str, after: &'a str) -> impl Fn(&str, &str) -> bool + 'a {
    let old = sections_of(before);
    let all_old: HashSet<&str> = old.iter().map(|(_, section)| *section).collect();
    let last_old: HashMap<&str, &str> = old.into_iter().collect();
    let last: HashMap<&str, &str> = sections_of(after).into_iter().collect();
    move |header, section| match last.get(header) == Some(&section) {
        true => last_old.get(header) == Some(&section),
        false => all_old.contains(section),
    }
}

/// The commit `working_dir` is at; before the first one, and outside a repository, the empty tree.
async fn head_of(working_dir: &Path) -> Option<String> {
    let args = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
    match run_git_readonly(working_dir, &args).await {
        Some(head) => Some(head.trim().to_string()).filter(|head| !head.is_empty()),
        None => empty_tree(working_dir).await,
    }
}

/// What git calls a folder without any file. All files are new, compared with it.
async fn empty_tree(working_dir: &Path) -> Option<String> {
    let args = ["hash-object", "-t", "tree", "--stdin"];
    let tree = run_git_readonly(working_dir, &args).await?;
    Some(tree.trim().to_string()).filter(|tree| !tree.is_empty())
}

/// Hardened `git diff` of `working_dir` as raw text (`Some("")` when there are no changes): all that
/// is different from the commit `base`, staged or not. Without `base`, what is not staged.
async fn raw_git_diff(working_dir: &Path, base: Option<&str>) -> Option<String> {
    git_diff(working_dir, base, &[]).await
}

/// The same for some files, given by their names from the repository.
async fn git_diff_of(working_dir: &Path, base: &str, names: &BTreeSet<&str>) -> Option<String> {
    /// A command must not become too long for Windows.
    const MOST_CHARS: usize = 20_000;
    if names.is_empty() {
        return Some(String::new());
    }
    let paths = names.iter().map(|name| format!(":(top,literal){name}"));
    let mut paths: Vec<String> = paths.collect();
    if paths.iter().map(|path| path.len() + 3).sum::<usize>() > MOST_CHARS {
        paths.clear();
    }
    git_diff(working_dir, Some(base), &paths).await
}

async fn git_diff(working_dir: &Path, base: Option<&str>, paths: &[String]) -> Option<String> {
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        // A moved file has the same name on both sides this way: that of the old or the new place.
        "--no-renames",
        "--unified=3",
        // The settings of the person can change how files are named, and what stands for a submodule.
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--submodule=short",
    ];
    args.extend(base);
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    run_git_readonly(working_dir, &args).await
}

/// Runs a git command that only reads, without repo-configured helpers and with a time limit.
async fn run_git_readonly(working_dir: &Path, args: &[&str]) -> Option<String> {
    if !working_dir.is_dir() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotePath=false",
        "-c",
        "diff.relative=false",
        "--no-optional-locks",
    ])
    .args(args)
    .current_dir(working_dir)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    apply_no_window_tokio(&mut cmd);

    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn missing_claude_session(detail: &str) -> bool {
    let detail = detail.trim().to_ascii_lowercase();
    let detail = detail.strip_prefix("error: ").unwrap_or(&detail);
    detail.starts_with("no conversation found with session id")
        || detail.starts_with("no session found with id")
        || ["session not found", "conversation not found"]
            .iter()
            .any(|prefix| {
                detail
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.is_empty() || rest == "." || rest.starts_with(':'))
            })
}

pub(crate) enum ClaudeOutputError {
    MissingSession(String),
    Failed(String),
}

/// Claude's JSON and stream-JSON formats end a turn with a result record. Earlier
/// assistant text may be followed by a tool call, interruption or terminal error.
pub(crate) fn parse_claude_cli_output(
    stdout: &str,
) -> Result<(String, Option<String>), ClaudeOutputError> {
    let trimmed = stdout.trim();
    let is_record_array = trimmed.strip_prefix('[').is_some_and(|rest| {
        rest.trim_start().starts_with('{') || rest.trim_start().starts_with(']')
    });
    if !trimmed.starts_with('{') && !is_record_array {
        // Local CLI wrappers can return an ordinary text response.
        return Ok((trimmed.to_owned(), None));
    }

    let mut session_id = None;
    let mut reply = None;
    let mut saw_work = false;
    for value in serde_json::Deserializer::from_str(trimmed).into_iter::<Value>() {
        let value = value.map_err(|_| {
            ClaudeOutputError::Failed("Claude Code returned malformed JSON output".to_owned())
        })?;
        let records = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(&value));
        for record in records {
            if let Some(id) = record["session_id"]
                .as_str()
                .filter(|s| is_safe_session_id(s))
            {
                session_id = Some(id.to_owned());
            }
            let kind = record["type"].as_str();
            let subtype = record["subtype"].as_str();
            let is_result =
                kind == Some("result") || (kind.is_none() && record.get("result").is_some());
            if record["is_error"].as_bool() == Some(true)
                || kind == Some("error")
                || (is_result && subtype.is_some_and(|s| s != "success"))
            {
                let detail = record["result"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| record["errors"].as_array()?.iter().find_map(Value::as_str))
                    .or_else(|| record["error"]["message"].as_str())
                    .or_else(|| record["error"].as_str())
                    .or(subtype)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Claude Code reported an unsuccessful turn");
                // Only a rejected resume may be retried from scratch. A later error
                // must not replay any work the provider has already attempted.
                return Err(
                    if !saw_work
                        && (is_result || kind == Some("error"))
                        && missing_claude_session(detail)
                    {
                        ClaudeOutputError::MissingSession(detail.to_owned())
                    } else {
                        ClaudeOutputError::Failed(detail.to_owned())
                    },
                );
            }
            if is_result {
                reply = record["result"].as_str().map(|s| s.trim().to_owned());
            }
            if !(kind == Some("system") && subtype == Some("init")) {
                saw_work = true;
            }
        }
    }
    let reply = reply.filter(|s| !s.is_empty()).ok_or_else(|| {
        ClaudeOutputError::Failed("Claude Code returned no completed reply".to_owned())
    })?;
    Ok((reply, session_id))
}

pub(crate) fn checked_cli_reply(
    provider: &str,
    success: bool,
    reply: String,
    stderr: &str,
) -> Result<String> {
    if provider == "Claude Code"
        && reply
            .trim()
            .strip_prefix("Claude AI usage limit reached|")
            .is_some_and(|timestamp| timestamp.parse::<u64>().is_ok())
    {
        anyhow::bail!("{}", reply.trim());
    }
    if !success {
        let detail = if stderr.trim().is_empty() {
            reply.as_str()
        } else {
            stderr
        };
        let detail: String = redact_sensitive_text(detail.trim())
            .chars()
            .take(400)
            .collect();
        anyhow::bail!("{provider} returned an error: {detail}");
    }
    if reply.trim().is_empty() {
        anyhow::bail!("{provider} returned an empty reply");
    }
    Ok(reply)
}

/// Executes a 100% REAL turn against the selected Company SDK / CLI in `working_dir`.
/// Never fabricates template responses.
/// Continuing an existing Claude Code session from Mirk.
#[derive(Debug, Clone, Copy)]
pub struct ClaudeResume<'a> {
    pub session_id: &'a str,
    /// Turns other agents produced since Claude last answered.
    pub catch_up: &'a [(String, String)],
    /// The session was started outside Mirk (e.g. in a terminal): continue in a forked copy so
    /// the original transcript, possibly still open in that terminal, is never written to.
    pub fork: bool,
}

pub async fn execute_provider_chat_turn(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    effort: &str,
    working_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    claude_resume: Option<ClaudeResume<'_>>,
) -> Result<ProviderTurnOutput> {
    let creds = credentials_from_env();
    execute_provider_chat_turn_with_creds(
        report,
        model,
        effort,
        working_dir,
        history,
        user_prompt,
        claude_resume,
        &creds,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_provider_chat_turn_with_creds(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    effort: &str,
    working_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    claude_resume: Option<ClaudeResume<'_>>,
    creds: &ProviderCredentials,
) -> Result<ProviderTurnOutput> {
    execute_provider_chat_turn_streaming(
        report,
        model,
        effort,
        working_dir,
        history,
        user_prompt,
        claude_resume,
        creds,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_provider_chat_turn_streaming(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    effort: &str,
    working_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    claude_resume: Option<ClaudeResume<'_>>,
    creds: &ProviderCredentials,
    on_morse_progress: Option<crate::morse_agent::MorseProgressCallback<'_>>,
) -> Result<ProviderTurnOutput> {
    execute_provider_chat_turn_streaming_with_tasks(
        report,
        model,
        effort,
        working_dir,
        history,
        user_prompt,
        claude_resume,
        creds,
        &[],
        false,
        on_morse_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_provider_chat_turn_streaming_with_tasks(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    effort: &str,
    working_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    claude_resume: Option<ClaudeResume<'_>>,
    creds: &ProviderCredentials,
    initial_tasks: &[crate::morse_agent::MorseTaskStep],
    auto_finish: bool,
    on_morse_progress: Option<crate::morse_agent::MorseProgressCallback<'_>>,
) -> Result<ProviderTurnOutput> {
    let before = WorkingTreeSnapshot::take(working_dir).await;
    execute_provider_chat_turn_streaming_with_perms(
        report,
        model,
        effort,
        working_dir,
        before.as_ref(),
        history,
        user_prompt,
        claude_resume,
        creds,
        initial_tasks,
        auto_finish,
        Access::Ask,
        on_morse_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_provider_chat_turn_streaming_with_perms(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    effort: &str,
    working_dir: &Path,
    // What was already uncommitted before the turn is not the agent's work: with this the reply only
    // shows the files the turn itself changed.
    before: Option<&WorkingTreeSnapshot>,
    history: &[(String, String)],
    user_prompt: &str,
    claude_resume: Option<ClaudeResume<'_>>,
    creds: &ProviderCredentials,
    initial_tasks: &[crate::morse_agent::MorseTaskStep],
    auto_finish: bool,
    access: Access,
    on_morse_progress: Option<crate::morse_agent::MorseProgressCallback<'_>>,
) -> Result<ProviderTurnOutput> {
    if !working_dir.is_absolute() || !working_dir.is_dir() {
        anyhow::bail!(
            "The project directory is unavailable: {}",
            working_dir.display()
        );
    }
    // The others could only be told not to change anything.
    let plans = [ProviderId::GoogleGemini, ProviderId::MorseApi];
    if access == Access::Plan && !plans.contains(&report.provider_id) {
        let kind = AgentKind::from_provider(report.provider_id);
        anyhow::bail!(cannot_plan(kind.map_or("this tool", AgentKind::name)));
    }
    let safe_dir = working_dir.to_path_buf();
    let native_effort = native_effort(model, effort)?;
    let prompt_with_checklist = if report.provider_id == ProviderId::MorseApi {
        user_prompt.to_string()
    } else {
        prompt_with_checklist(initial_tasks, user_prompt)
    };

    let mut contextual_prompt = build_contextual_prompt(history, &prompt_with_checklist);
    if history.is_empty()
        && matches!(
            report.provider_id,
            ProviderId::OpenAiCodex | ProviderId::GoogleGemini | ProviderId::Antigravity
        )
    {
        // These CLIs record every run as a session of their own; the importer leaves out the ones
        // that belong to a Mirk chat.
        contextual_prompt = format!(
            "{}\n{contextual_prompt}",
            crate::session_importer::MIRK_PROMPT_TAG
        );
    }
    let mut provider_session_id: Option<String> = None;
    let mut verified_turn_diff: Option<Seen> = None;
    let mut hit_round_limit = false;
    let mut usage = None;

    let reply_text = match report.provider_id {
        ProviderId::OllamaLocal => {
            // It only writes a text.
            verified_turn_diff = Some(Seen::all_or_partly(None, true));
            let mut msgs = Vec::new();
            for (role, content) in history.iter().rev().take(10).rev() {
                msgs.push(serde_json::json!({
                    "role": if role == "user" { "user" } else { "assistant" },
                    "content": content,
                }));
            }
            msgs.push(serde_json::json!({
                "role": "user",
                "content": prompt_with_checklist,
            }));

            // A local model on the CPU can take many minutes, and loading it alone takes a while.
            let base = ollama_base_from_host(std::env::var("OLLAMA_HOST").ok().as_deref());
            let client = ollama_client(&base, CLI_TURN_TIMEOUT)?;
            let mut payload = serde_json::json!({
                "model": model.api_model_id, "messages": msgs, "stream": false,
            });
            let chars: usize = msgs
                .iter()
                .filter_map(|m| m["content"].as_str())
                .map(|c| c.chars().count())
                .sum();
            let configured = configured_ollama_context(&client, &base, &model.api_model_id).await;
            if let Some(num_ctx) =
                ollama_context_size(chars, model.context_window_tokens, configured)
            {
                payload["options"] = serde_json::json!({ "num_ctx": num_ctx });
            }
            if let Some(level) = native_effort {
                payload["think"] = Value::from(level);
            }
            let val = ask_ollama(client.post(format!("{base}/api/chat")).json(&payload)).await?;
            val.get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        }
        ProviderId::ClaudeCode => {
            let mut extra = Vec::new();
            if let Ok(c) = std::env::var("MIRK_CLAUDE_BIN") {
                extra.push(PathBuf::from(c));
            }
            let bin = report
                .binary_path
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| locate_sdk_binary(&["claude"], &extra))
                .context("Claude Code is still being set up. Try again in a moment.")?;

            // Continue the thread's existing Claude session when there is one: Claude keeps
            // the full context, Mirk only sends the new request (plus turns other agents
            // produced since Claude last answered).
            let mut result = None;
            if let Some(r) = claude_resume.filter(|r| is_safe_session_id(r.session_id)) {
                let sid = r.session_id;
                let resume_prompt = build_contextual_prompt(r.catch_up, &prompt_with_checklist);
                let (text, new_sid, ok, stderr) = run_claude_print(
                    &bin,
                    &safe_dir,
                    &model.api_model_id,
                    &resume_prompt,
                    Some(sid),
                    native_effort,
                    r.fork,
                    access,
                )
                .await?;
                let lost_session = !ok && text.is_empty() && missing_claude_session(&stderr);
                if !lost_session {
                    result = Some((text, new_sid.or_else(|| Some(sid.to_string())), ok, stderr));
                }
            }
            let (text, sid, ok, stderr) = match result {
                Some(r) => r,
                None => {
                    run_claude_print(
                        &bin,
                        &safe_dir,
                        &model.api_model_id,
                        &contextual_prompt,
                        None,
                        native_effort,
                        false,
                        access,
                    )
                    .await?
                }
            };
            provider_session_id = sid;
            checked_cli_reply("Claude Code", ok, text, &stderr)?
        }
        ProviderId::OpenAiCodex => {
            let mut extra = Vec::new();
            if let Ok(c) = std::env::var("MIRK_CODEX_BIN") {
                extra.push(PathBuf::from(c));
            }
            let bin = report
                .binary_path
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| locate_sdk_binary(&["codex"], &extra))
                .context("Codex is still being set up. Try again in a moment.")?;

            ensure_safe_model_id(&model.api_model_id)?;
            let args = codex_exec_args(&model.api_model_id, native_effort, access);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut cmd = cli_command(&bin, &args)?;
            use_own_sign_in(&mut cmd);
            cmd.current_dir(&safe_dir);

            let out = run_cli_with_timeout(
                cmd,
                Some(&contextual_prompt),
                CLI_TURN_TIMEOUT,
                "the Codex SDK",
            )
            .await?;
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            // Without the flag the turn would run, but not with the access the person chose.
            if !out.status.success()
                && stderr.contains("--sandbox")
                && is_unknown_cli_flag_error(&stderr, "")
            {
                anyhow::bail!(
                    "This version of Codex cannot be given permission to edit files. Update Codex, or choose Ask."
                );
            }
            checked_cli_reply("Codex", out.status.success(), stdout, &stderr)?
        }
        ProviderId::GoogleGemini => {
            let mut extra = Vec::new();
            if let Ok(c) = std::env::var("MIRK_GEMINI_BIN") {
                extra.push(PathBuf::from(c));
            }
            let bin = report
                .binary_path
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| locate_sdk_binary(&["gemini"], &extra))
                .context("Gemini is still being set up. Try again in a moment.")?;

            run_gemini_print(
                &bin,
                &safe_dir,
                &model.api_model_id,
                &contextual_prompt,
                access,
                false,
            )
            .await?
        }
        ProviderId::MorseApi => {
            let api_key = creds.morse_api_key.as_deref().context(
                "Morse API key is not configured. Paste your sk_morse_... key in Providers.",
            )?;
            let base =
                crate::morse_agent::normalize_morse_base_url(creds.morse_base_url.as_deref());
            let outcome = crate::morse_agent::execute_morse_agent_turn_streaming_with_tasks(
                &base,
                api_key,
                model,
                effort,
                &safe_dir,
                history,
                user_prompt,
                initial_tasks,
                auto_finish,
                access,
                on_morse_progress,
            )
            .await?;
            // It has only the tools of Mirk, so without a command nothing else can be different.
            let is_all = !outcome.ran_command;
            if is_all || outcome.verified_diff.is_some() {
                verified_turn_diff = Some(Seen::all_or_partly(outcome.verified_diff, is_all));
            }
            hit_round_limit = outcome.hit_round_limit;
            usage = Some(outcome.usage);
            outcome.content
        }
        ProviderId::Antigravity => {
            let request = TurnRequest {
                program: None,
                cwd: safe_dir.clone(),
                prompt: contextual_prompt.clone(),
                model: Some(model.api_model_id.clone()),
                effort: native_effort.map(str::to_string),
                access,
                session_id: None,
                fork: false,
                client_id: String::new(),
                images: Vec::new(),
                context_window: None,
            };
            // Only when `agy` is missing or too old, the program of the model's family answers. A
            // Claude model id is never sent to the `gemini` CLI (and vice versa).
            if let Some(turn) = run_agy_turn(request, CLI_TURN_TIMEOUT).await? {
                provider_session_id = turn.session_id;
                usage = turn.usage;
                turn.reply
            } else if model.api_model_id.contains("claude") {
                let mut extra = Vec::new();
                if let Ok(c) = std::env::var("MIRK_CLAUDE_BIN") {
                    extra.push(PathBuf::from(c));
                }
                let bin = locate_sdk_binary(&["claude"], &extra)
                    .context("Claude Code CLI is required to run Antigravity Claude models")?;
                let (text, _, ok, stderr) = run_claude_print(
                    &bin,
                    &safe_dir,
                    &model.api_model_id,
                    &contextual_prompt,
                    None,
                    None,
                    false,
                    access,
                )
                .await?;
                checked_cli_reply("Claude Code", ok, text, &stderr)?
            } else {
                let mut extra = Vec::new();
                if let Ok(c) = std::env::var("MIRK_GEMINI_BIN") {
                    extra.push(PathBuf::from(c));
                }
                let gemini_bin = locate_sdk_binary(&["gemini"], &extra)
                    .context("Gemini CLI is required to run Antigravity Gemini models")?;
                run_gemini_print(
                    &gemini_bin,
                    &safe_dir,
                    &model.api_model_id,
                    &contextual_prompt,
                    access,
                    true,
                )
                .await?
            }
        }
    };

    if reply_text.trim().is_empty() {
        anyhow::bail!("The provider returned an empty reply");
    }
    let seen = match verified_turn_diff {
        Some(seen) => seen,
        None => changes_of_turn(before, &safe_dir).await,
    };

    Ok(ProviderTurnOutput {
        content: redact_sensitive_text(&reply_text),
        provider_id: report.provider_id,
        model_slug: model.slug.clone(),
        model_name: model.name.clone(),
        git_diff: seen.diff,
        sight: seen.sight,
        provider_session_id,
        hit_round_limit,
        is_stopped: false,
        usage,
    })
}

/// Context to ask Ollama for. Its default is small and it silently drops the start of a longer
/// conversation; a larger one costs memory, so it is only requested when the text needs it.
/// `configured` is what the user already set; it is never made smaller.
pub(crate) fn ollama_context_size(
    prompt_chars: usize,
    model_max: usize,
    configured: usize,
) -> Option<usize> {
    const ROOM_FOR_REPLY: usize = 2_048;
    // Turkish text and code need more tokens per character than English.
    let needed = prompt_chars / 2 + ROOM_FOR_REPLY;
    if needed <= configured.max(4_096) || (model_max > 0 && configured >= model_max) {
        return None;
    }
    let size = needed.next_power_of_two();
    Some(if model_max > 0 {
        size.min(model_max)
    } else {
        size
    })
}

/// How long a connection to Ollama may take. Within the computer it is there at once or never, so
/// waiting longer would only hold up the answer.
fn ollama_connect_limit(base: &str) -> Duration {
    let is_here = reqwest::Url::parse(base)
        .is_ok_and(|url| url.host_str().is_some_and(crate::tunnel::is_loopback_host));
    Duration::from_secs(if is_here { 1 } else { 10 })
}

pub(crate) fn ollama_client(base: &str, limit: Duration) -> Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .connect_timeout(ollama_connect_limit(base))
        .timeout(limit);
    Ok(client.build()?)
}

/// One answer of a local model. A connection within the computer that breaks is tried again: asking
/// twice costs nothing but time, and changes nothing. A model that is too slow is not asked again.
pub(crate) async fn ask_ollama(request: reqwest::RequestBuilder) -> Result<Value> {
    let ask = || async {
        let request = request.try_clone().expect("the body is no stream");
        request.send().await?.error_for_status()?.json().await
    };
    let (mut unreached, mut broken) = (0, 0);
    loop {
        let err: reqwest::Error = match ask().await {
            Ok(answer) => return Ok(answer),
            Err(err) => err,
        };
        if err.is_status() {
            return Err(err).context("Ollama returned an error response");
        }
        let tries = if err.is_connect() {
            unreached += 1;
            unreached < 4
        } else {
            broken += 1;
            broken < 2
        };
        // A connection that is not made in time has not asked for anything yet.
        if (err.is_timeout() && !err.is_connect()) || !tries {
            return Err(err)
                .context("Could not connect to the local Ollama service (127.0.0.1:11434)");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// The context the user set for this model: in the model itself, else in Ollama's environment.
pub(crate) async fn configured_ollama_context(
    client: &reqwest::Client,
    base: &str,
    model_id: &str,
) -> usize {
    let show = client
        .post(format!("{base}/api/show"))
        .timeout(Duration::from_secs(5))
        .json(&serde_json::json!({ "model": model_id }));
    let from_model = ask_ollama(show)
        .await
        .ok()
        .and_then(|v| num_ctx_parameter(v["parameters"].as_str()?));
    let from_env = std::env::var("OLLAMA_CONTEXT_LENGTH").ok();
    effective_ollama_context(from_model, from_env.as_deref())
}

/// The model's own `num_ctx` wins over the environment, also when it is the smaller one.
fn effective_ollama_context(from_model: Option<usize>, from_env: Option<&str>) -> usize {
    from_model
        .or_else(|| from_env?.trim().parse().ok())
        .unwrap_or(0)
}

/// `num_ctx` from the `parameters` text of `/api/show`, which has one `name value` per line.
fn num_ctx_parameter(parameters: &str) -> Option<usize> {
    parameters.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next()? == "num_ctx").then(|| parts.next()?.parse().ok())?
    })
}

#[cfg(all(test, unix))]
mod claude_turn_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Mock `claude` CLI: reads the prompt from stdin, fails on `--resume dead-session`,
    /// otherwise answers with the prompt and a session id derived from the arguments.
    fn mock_claude(dir: &Path) -> PathBuf {
        let path = dir.join("claude");
        std::fs::write(
            &path,
            r#"#!/bin/sh
printf '%s\n' "$@" > claude-args.txt
prompt=$(cat)
resume=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--resume" ]; then resume="$2"; fi
  shift
done
if [ "$resume" = "dead-session" ]; then
  echo "No conversation found with session ID: dead-session" >&2
  exit 1
fi
sid="fresh-session"
if [ -n "$resume" ]; then sid="$resume"; fi
printf '{"type":"result","is_error":false,"result":"echo: %s","session_id":"%s"}' "$(printf '%s' "$prompt" | tr '\n"' '  ')" "$sid"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn report(bin: &Path) -> (ProviderProbeReport, ProviderModelSpec) {
        let model = ProviderModelSpec {
            slug: "claude-test".to_string(),
            api_model_id: "sonnet".to_string(),
            name: "Claude Test".to_string(),
            provider_id: ProviderId::ClaudeCode,
            company: "Anthropic".to_string(),
            overall_score: None,
            coding_score: None,
            reasoning_score: None,
            context_window_tokens: 200_000,
            supports_effort: true,
            source: ModelSource::Alias,
            runnable_via: RunnableVia::Cli,
            benchlm_match: None,
            deprecated: false,
            snapshot: false,
            stale: false,
            effort_levels: Vec::new(),
            description: None,
            more_models: false,
            restricted: false,
            restriction_reason: None,
            supplemental: false,
        };
        let rep = ProviderProbeReport {
            provider_id: ProviderId::ClaudeCode,
            company_name: "Anthropic".to_string(),
            sdk_label: "Claude Code".to_string(),
            installed: true,
            authenticated: true,
            enabled: true,
            ready: true,
            binary_path: Some(bin.to_string_lossy().to_string()),
            version: None,
            auth_detail: String::new(),
            install_hint: String::new(),
            login_hint: String::new(),
            models: vec![model.clone()],
            desktop_app: None,
            discovery: None,
            has_api_key: false,
            api_key_prefix: None,
        };
        (rep, model)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mirk-claude-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn cli_without_per_turn_effort_keeps_auto_and_rejects_an_override() {
        let dir = temp_dir("no-effort");
        let bin = mock_claude(&dir);
        std::fs::write(&bin, "#!/bin/sh\necho 'Usage: claude --model MODEL'\n").unwrap();
        let (_, mut model) = report(&bin);
        detect_effort_flag(
            ProviderId::ClaudeCode,
            Some(&bin),
            Some("old-fixture"),
            std::slice::from_mut(&mut model),
        )
        .await;
        assert_eq!(
            model.chat_effort(None, Some(EffortLevel::High)).unwrap(),
            None
        );
        assert!(model.chat_effort(Some(EffortLevel::High), None).is_err());
    }

    #[tokio::test]
    async fn new_turn_sends_prompt_via_stdin_and_returns_session() {
        let dir = temp_dir("new");
        let (rep, model) = report(&mock_claude(&dir));
        let out = execute_provider_chat_turn(&rep, &model, "low", &dir, &[], "hello there", None)
            .await
            .unwrap();
        assert_eq!(out.content, "echo: hello there");
        assert!(std::fs::read_to_string(dir.join("claude-args.txt"))
            .unwrap()
            .contains("--effort\nlow\n"));
        assert_eq!(out.provider_session_id.as_deref(), Some("fresh-session"));
    }

    #[tokio::test]
    async fn resumed_turn_only_sends_new_request_and_catch_up() {
        let dir = temp_dir("resume");
        let (rep, model) = report(&mock_claude(&dir));
        let history = vec![
            ("user".to_string(), "old question".to_string()),
            ("assistant".to_string(), "old answer".to_string()),
        ];
        let catch_up = vec![("assistant".to_string(), "codex wrote tests".to_string())];
        let out = execute_provider_chat_turn(
            &rep,
            &model,
            "high",
            &dir,
            &history,
            "next step",
            Some(ClaudeResume {
                session_id: "live-session",
                catch_up: &catch_up,
                fork: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(out.provider_session_id.as_deref(), Some("live-session"));
        assert!(std::fs::read_to_string(dir.join("claude-args.txt"))
            .unwrap()
            .contains("--effort\nhigh\n"));
        assert!(out.content.contains("codex wrote tests"));
        assert!(out.content.contains("next step"));
        assert!(!out.content.contains("old question"));
        assert!(!std::fs::read_to_string(dir.join("claude-args.txt"))
            .unwrap()
            .contains("--fork-session"));
    }

    #[tokio::test]
    async fn imported_session_is_forked_not_appended() {
        let dir = temp_dir("fork");
        let (rep, model) = report(&mock_claude(&dir));
        execute_provider_chat_turn(
            &rep,
            &model,
            "low",
            &dir,
            &[],
            "continue",
            Some(ClaudeResume {
                session_id: "terminal-session",
                catch_up: &[],
                fork: true,
            }),
        )
        .await
        .unwrap();
        let args = std::fs::read_to_string(dir.join("claude-args.txt")).unwrap();
        assert!(args.contains("--resume\nterminal-session\n--fork-session\n"));
    }

    #[tokio::test]
    async fn lost_session_falls_back_to_full_history() {
        let dir = temp_dir("lost");
        let (rep, model) = report(&mock_claude(&dir));
        let history = vec![("user".to_string(), "old question".to_string())];
        let out = execute_provider_chat_turn(
            &rep,
            &model,
            "medium",
            &dir,
            &history,
            "next step",
            Some(ClaudeResume {
                session_id: "dead-session",
                catch_up: &[],
                fork: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(out.provider_session_id.as_deref(), Some("fresh-session"));
        assert!(out.content.contains("old question"));
    }

    #[tokio::test]
    async fn retries_only_an_explicitly_missing_resume_before_any_work() {
        let dir = temp_dir("resume-outcomes");
        let cli = dir.join("claude");
        std::fs::write(
            &cli,
            r#"#!/bin/sh
cat >/dev/null
echo call >>calls
for arg do
    if [ "$arg" = "--resume" ]; then
        cat resume-output
        cat resume-error >&2
        exit 1
    fi
done
echo '{"type":"result","result":"fresh reply"}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (rep, model) = report(&cli);
        let missing = "No conversation found with session ID: old";
        let missing_json = r#"{"type":"result","subtype":"error_during_execution","errors":["No conversation found with session ID: old"]}"#;
        let after_work = format!(
            "{}\n{missing_json}",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}"#
        );
        for (stdout, stderr, should_retry) in [
            ("", missing, true),
            (missing_json, "", true),
            ("", "Failed to write the session file", false),
            ("partial output", missing, false),
            (after_work.as_str(), missing, false),
        ] {
            std::fs::write(dir.join("calls"), "").unwrap();
            std::fs::write(dir.join("resume-output"), stdout).unwrap();
            std::fs::write(dir.join("resume-error"), stderr).unwrap();
            let outcome = execute_provider_chat_turn(
                &rep,
                &model,
                "medium",
                &dir,
                &[],
                "hello",
                Some(ClaudeResume {
                    session_id: "old",
                    catch_up: &[],
                    fork: false,
                }),
            )
            .await;
            let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
            if should_retry {
                assert_eq!(outcome.unwrap().content, "fresh reply");
                assert_eq!(calls.lines().count(), 2);
            } else {
                assert!(outcome.is_err());
                assert_eq!(calls.lines().count(), 1);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn claude_process_requires_a_completed_reply_and_successful_exit() {
        let dir = temp_dir("outcome");
        let cli = dir.join("claude");
        std::fs::write(
            &cli,
            "#!/bin/sh\ncat >/dev/null\ncat output\nexit \"$(cat status)\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (rep, model) = report(&cli);
        let intermediate = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"partial reply"}]}}"#;
        let failure = format!(
            "{intermediate}\n{}",
            r#"{"type":"result","is_error":true,"result":"fixture failure"}"#
        );
        let success = format!(
            "{intermediate}\n{}",
            r#"{"type":"result","subtype":"success","result":"final reply"}"#
        );
        let cases = [
            (
                r#"{"type":"result","subtype":"success","is_error":false,"session_id":"fixture"}"#,
                0,
                Err("no completed reply"),
            ),
            (failure.as_str(), 0, Err("fixture failure")),
            (
                r#"{"type":"result","subtype":"error_max_turns","is_error":false,"errors":["turn limit"]}"#,
                0,
                Err("turn limit"),
            ),
            (intermediate, 0, Err("no completed reply")),
            (success.as_str(), 0, Ok("final reply")),
            (success.as_str(), 1, Err("Claude Code returned an error")),
            ("   \n", 0, Err("empty reply")),
            (
                "plain text from a local wrapper",
                0,
                Ok("plain text from a local wrapper"),
            ),
        ];
        for (stdout, status, expected) in cases {
            std::fs::write(dir.join("output"), stdout).unwrap();
            std::fs::write(dir.join("status"), status.to_string()).unwrap();
            let outcome =
                execute_provider_chat_turn(&rep, &model, "medium", &dir, &[], "hello", None).await;
            match expected {
                Ok(text) => assert_eq!(outcome.unwrap().content, text),
                Err(detail) => {
                    let error = outcome.unwrap_err().to_string();
                    assert!(error.contains(detail), "expected {detail:?}, got {error:?}");
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_unsafe_session_ids() {
        assert!(is_safe_session_id("4f1c-aa_09"));
        assert!(!is_safe_session_id(""));
        assert!(!is_safe_session_id("a b"));
        assert!(!is_safe_session_id("--dangerously-skip-permissions x"));
        assert!(!is_safe_session_id("id;rm"));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn the_gemini_version_is_read_without_starting_it() {
        let dir = std::env::temp_dir().join(format!("mirk-gem-ver-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("gemini.cmd");
        std::fs::write(&bin, "not a program").unwrap();
        assert_eq!(gemini_package_version(&bin), None);

        let package = dir.join("node_modules/@google/gemini-cli");
        std::fs::create_dir_all(&package).unwrap();
        let write = |text: &str| std::fs::write(package.join("package.json"), text).unwrap();
        write(r#"{"name":"@google/gemini-cli","version":"0.72.1"}"#);
        assert_eq!(
            read_quick_version(&bin, "--version").as_deref(),
            Some("0.72.1")
        );
        // An update changes only the package, not the launcher.
        write(r#"{"name":"@google/gemini-cli","version":"0.73.0"}"#);
        assert_eq!(
            read_quick_version(&bin, "--version").as_deref(),
            Some("0.73.0")
        );
        write(r#"{"name":"something-else","version":"9.9.9"}"#);
        assert_eq!(gemini_package_version(&bin), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_cache_serves_an_unchanged_tool_until_it_changes_or_expires() {
        let bin = Path::new("gemini.cmd");
        let t0 = Instant::now();
        let old: FileStamp = (std::time::UNIX_EPOCH + Duration::from_secs(100), 10);
        let updated: FileStamp = (std::time::UNIX_EPOCH + Duration::from_secs(200), 10);
        let mut cache = VersionCache::default();
        assert_eq!(cache.get(bin, "--version", old, t0), None, "starts empty");
        cache.put(bin, "--version", old, t0, "0.70.1".into());
        let soon = t0 + Duration::from_secs(30);
        assert_eq!(
            cache.get(bin, "--version", old, soon).as_deref(),
            Some("0.70.1")
        );
        assert_eq!(
            cache.get(bin, "--version", updated, soon),
            None,
            "a replaced executable is asked again"
        );
        assert_eq!(
            cache.get(bin, "-v", old, soon),
            None,
            "the argument is part of the key"
        );
        assert_eq!(
            cache.get(bin, "--version", old, t0 + VERSION_CACHE_TTL),
            None,
            "the answer expires"
        );
    }

    #[test]
    fn a_tool_that_did_not_answer_is_left_alone_for_a_while() {
        let bin = Path::new("gemini.cmd");
        let t0 = Instant::now();
        let (short, long) = (Duration::from_secs(4), Duration::from_secs(12));
        let stamp: FileStamp = (std::time::UNIX_EPOCH + Duration::from_secs(100), 10);
        let mut cache = VersionCache::default();
        assert!(!cache.failed_recently(bin, "--version", t0, short));
        cache.put_failure(bin, "--version", t0, short);
        assert!(cache.failed_recently(bin, "--version", t0, short));
        assert!(
            !cache.failed_recently(bin, "--version", t0, long),
            "a caller with more patience may still ask"
        );
        assert!(!cache.failed_recently(bin, "--version", t0 + VERSION_FAILURE_TTL, short));
        cache.put(bin, "--version", stamp, t0, "0.70.1".into());
        assert!(!cache.failed_recently(bin, "--version", t0, short));
        assert_eq!(
            cache.get_stale(bin, "--version", stamp).as_deref(),
            Some("0.70.1")
        );
    }

    #[test]
    fn partial_output_and_limit_notices_do_not_complete_a_failed_turn() {
        let partial =
            checked_cli_reply("Gemini", false, "partial answer".into(), "connection lost");
        assert!(partial.is_err());
        assert!(checked_cli_reply("Codex", true, "  ".into(), "").is_err());
        let notice = "Claude AI usage limit reached|1900007200";
        assert!(checked_cli_reply("Claude Code", true, notice.into(), "").is_err());
        let explanation = "HTTP 429 means too many requests";
        assert!(checked_cli_reply("Claude Code", true, explanation.into(), "").is_ok());
    }

    #[test]
    fn codex_config_only_yields_the_top_level_model_key() {
        let raw = r#"
model_reasoning_effort = "high"
model_provider = "openai"
model_context_window = 200000
model = "gpt-5-codex"   # comment

[profiles.fast]
model = "gpt-mini"
"#;
        assert_eq!(
            parse_codex_top_level_model(raw).as_deref(),
            Some("gpt-5-codex")
        );

        // The old parser turned this into a bogus `OpenAI (high)` model.
        let only_effort = "model_reasoning_effort = \"high\"\nmodel_provider = \"openai\"\n";
        assert_eq!(parse_codex_top_level_model(only_effort), None);

        // `model` only inside a table is not a top-level model.
        assert_eq!(
            parse_codex_top_level_model("[profiles.x]\nmodel = \"y\"\n"),
            None
        );
        assert_eq!(parse_codex_top_level_model("model = '--oops'\n"), None);
        assert_eq!(
            parse_codex_top_level_model("model = 'single'\n").as_deref(),
            Some("single")
        );
    }

    #[test]
    fn codex_models_list_has_no_bogus_entries_from_config() {
        let home = std::env::temp_dir().join(format!("mirk-codex-home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex").join("config.toml"),
            "model_reasoning_effort = \"high\"\nmodel_provider = \"openai\"\n",
        )
        .unwrap();
        let specs = specs_from_discovered(
            ProviderId::OpenAiCodex,
            &crate::model_discovery::codex_offline_models(&home),
        );
        assert!(specs
            .iter()
            .all(|s| s.api_model_id != "high" && s.api_model_id != "openai"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn git_diff_counts_dash_dash_lines_and_redacts_secrets() {
        let diff = "diff --git a/q.sql b/q.sql\nindex 1..2 100644\n--- a/q.sql\n+++ b/q.sql\n@@ -1,3 +1,3 @@\n--- removed sql comment\n+++ added plus plus\n keep\n+API_KEY=sk-abcdefghijklmnopqrstuvwxyz012345\n";
        let d = parse_git_diff_output(diff).unwrap();
        assert_eq!(d.file_path, "q.sql");
        // "--- removed ..." and "+++ added ..." are body lines inside the hunk.
        assert_eq!(d.deletions, 1);
        assert_eq!(d.additions, 2);
        let joined = d.lines.join("\n");
        assert!(
            !joined.contains("sk-abcdefghijklmnopqrstuvwxyz012345"),
            "{joined}"
        );

        // `diff.noprefix` output.
        let noprefix = "diff --git x/y.rs x/y.rs\n--- x/y.rs\n+++ x/y.rs\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(parse_git_diff_output(noprefix).unwrap().file_path, "x/y.rs");
        assert!(parse_git_diff_output("").is_none());
    }

    fn diff_changed_since(before: &str, after: &str, is_cut: bool) -> String {
        let changed = changed_since(before, after, is_cut).into_iter();
        changed.map(|(_, section)| section).collect()
    }

    #[test]
    fn turn_diff_leaves_out_changes_that_were_there_before_the_turn() {
        let a = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-x\n+y\n";
        let b_old = "diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -1 +1 @@\n-1\n+2\n";
        let b_new = "diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -1 +1 @@\n-1\n+3\n";
        let c = "diff --git a/c.rs b/c.rs\n--- a/c.rs\n+++ b/c.rs\n@@ -1 +1 @@\n-p\n+q\n";

        // Nothing changed during the turn: no diff to show.
        let before = format!("{a}{b_old}");
        assert_eq!(diff_changed_since(&before, &before, false), "");
        assert!(parse_git_diff_output(&diff_changed_since(&before, &before, false)).is_none());

        // a.rs untouched, b.rs edited again, c.rs new: only b.rs and c.rs belong to the turn.
        let after = format!("{a}{b_new}{c}");
        let turn = diff_changed_since(&before, &after, false);
        assert_eq!(turn, format!("{b_new}{c}"));
        let d = parse_git_diff_output(&turn).unwrap();
        assert_eq!(d.file_path, "b.rs, c.rs");
        assert_eq!((d.additions, d.deletions), (2, 2));

        // A clean tree before the turn keeps the whole diff.
        assert_eq!(diff_changed_since("", &after, false), after);
        // Files behind the last known one may have been changed before the turn.
        let known = "diff --git a/a b/a\n+1\n";
        let now = "diff --git a/a b/a\n+2\ndiff --git a/b b/b\n+3\n";
        let sure = "diff --git a/a b/a\n+2\n";
        assert_eq!(diff_changed_since(known, now, true), sure);
        assert_eq!(diff_changed_since(known, now, false), now);
    }

    #[test]
    fn model_ids_that_look_like_flags_are_rejected() {
        assert!(ensure_safe_model_id("gpt-5-codex").is_ok());
        assert!(ensure_safe_model_id("claude-sonnet-4-5").is_ok());
        assert!(ensure_safe_model_id("--dangerously-bypass-approvals-and-sandbox").is_err());
        assert!(ensure_safe_model_id("a b").is_err());
        assert!(ensure_safe_model_id("").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gemini_prompt_goes_through_stdin_in_one_piece() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mirk-gem-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("gemini");
        std::fs::write(
            &bin,
            "#!/bin/sh\nin=$(cat)\necho \"args=$*\"\necho \"stdin_lines=$(printf '%s\\n' \"$in\" | wc -l)\"\necho \"trust=$GEMINI_CLI_TRUST_WORKSPACE\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let model = ProviderModelSpec {
            slug: "g".into(),
            api_model_id: "gemini-2.5-pro".into(),
            name: "G".into(),
            provider_id: ProviderId::GoogleGemini,
            company: "Google".into(),
            overall_score: None,
            coding_score: None,
            reasoning_score: None,
            context_window_tokens: 1,
            supports_effort: false,
            source: ModelSource::Fallback,
            runnable_via: RunnableVia::Cli,
            benchlm_match: None,
            deprecated: false,
            snapshot: false,
            stale: false,
            effort_levels: Vec::new(),
            description: None,
            more_models: false,
            restricted: false,
            restriction_reason: None,
            supplemental: false,
        };
        let rep = ProviderProbeReport {
            provider_id: ProviderId::GoogleGemini,
            company_name: "Google".into(),
            sdk_label: "Gemini".into(),
            installed: true,
            authenticated: true,
            enabled: true,
            ready: true,
            binary_path: Some(bin.to_string_lossy().to_string()),
            version: None,
            auth_detail: String::new(),
            install_hint: String::new(),
            login_hint: String::new(),
            models: vec![],
            desktop_app: None,
            discovery: None,
            has_api_key: false,
            api_key_prefix: None,
        };
        let history = vec![
            ("user".to_string(), "first\nsecond".to_string()),
            ("assistant".to_string(), "answer".to_string()),
        ];
        let out =
            execute_provider_chat_turn(&rep, &model, "auto", &dir, &history, "new\nquestion", None)
                .await
                .unwrap();
        // No line break ever reaches argv (a Windows .cmd launcher would refuse it) ...
        assert!(
            out.content.contains("args=--prompt=  -m gemini-2.5-pro"),
            "{}",
            out.content
        );
        // ... the multi-line prompt arrives whole on stdin ...
        let lines: usize = out
            .content
            .lines()
            .find_map(|l| l.strip_prefix("stdin_lines="))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(lines >= 6, "{}", out.content);
        // ... and the headless run is not blocked by the folder-trust gate.
        assert!(out.content.contains("trust=true"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_cli_is_stopped_after_the_time_limit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let started = Instant::now();
        let err = run_cli_with_timeout(cmd, None, Duration::from_millis(300), "the test CLI")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_reaches_the_cli_on_stdin_not_argv() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "cat; echo \"argc=$#\""]);
        let out = run_cli_with_timeout(
            cmd,
            Some("--dangerously-bypass-approvals-and-sandbox"),
            Duration::from_secs(10),
            "the test CLI",
        )
        .await
        .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("--dangerously-bypass-approvals-and-sandbox"));
        assert!(text.contains("argc=0"));
    }

    #[cfg(unix)]
    #[test]
    fn version_probe_gives_up_on_a_hung_binary() {
        let dir = std::env::temp_dir().join(format!("mirk-ver-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hung.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cmd = std::process::Command::new(&script);
        cmd.arg("--version");
        let started = Instant::now();
        assert!(probe_output_with_timeout(cmd, Duration::from_millis(300)).is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod discovery_integration_tests {
    use super::*;
    use crate::model_discovery::{antigravity_fallback_models, gemini_fallback_models};
    use mirk_core::EvidenceConfidence;

    #[test]
    fn fallback_specs_carry_no_invented_scores_and_are_flagged_not_live() {
        for (p, list) in [
            (ProviderId::GoogleGemini, gemini_fallback_models()),
            (ProviderId::Antigravity, antigravity_fallback_models()),
        ] {
            let specs = specs_from_discovered(p, &list);
            assert!(!specs.is_empty());
            let slugs: HashSet<_> = specs.iter().map(|s| s.slug.clone()).collect();
            assert_eq!(slugs.len(), specs.len(), "slugs must be unique");
            for s in &specs {
                assert!(
                    s.overall_score.is_none()
                        && s.coding_score.is_none()
                        && s.reasoning_score.is_none()
                );
                assert!(!s.is_live());
            }
        }
    }

    #[test]
    fn unmatched_models_become_unrated_profiles_without_invented_numbers() {
        let specs = specs_from_discovered(
            ProviderId::OllamaLocal,
            &[DiscoveredModel::new(
                "qwen2.5-coder:7b",
                "qwen2.5-coder:7b",
                ModelSource::Live,
                RunnableVia::Both,
            )],
        );
        let p = specs[0].to_benchlm_profile();
        assert_eq!(p.evidence, EvidenceConfidence::Unrated);
        assert!(p.elo.is_none() && p.tokens_per_sec.is_none() && p.interval_90.is_none());
        assert_eq!(p.input_price_per_m, 0.0);
        assert_eq!(p.slug, "ollama-qwen2-5-coder-7b");
    }

    #[test]
    fn exact_benchlm_match_supplies_scores_and_nothing_else_does() {
        let cat = embedded_benchlm_catalog();
        let first = &cat[0];
        let mut specs = specs_from_discovered(
            ProviderId::ClaudeCode,
            &[
                DiscoveredModel::new(&first.slug, "x", ModelSource::Live, RunnableVia::Api),
                DiscoveredModel::new(
                    &format!("{}-zz", first.slug),
                    "y",
                    ModelSource::Live,
                    RunnableVia::Api,
                ),
            ],
        );
        apply_benchlm_scores(&mut specs, &cat);
        assert_eq!(specs[0].overall_score, Some(first.overall_score));
        assert_eq!(specs[0].benchlm_match.as_deref(), Some(first.slug.as_str()));
        assert!(specs[1].overall_score.is_none() && specs[1].benchlm_match.is_none());
        let profiles = build_provider_routing_profiles(&specs, &cat);
        assert_eq!(profiles[0].evidence, first.evidence);
        assert_eq!(profiles[1].evidence, EvidenceConfidence::Unrated);
    }

    /// How the match was made before there was an index: entry by entry, one rule after the other.
    fn match_by_search<'a>(
        api_id: &str,
        name: &str,
        catalog: &'a [BenchLmModelProfile],
    ) -> Option<&'a BenchLmModelProfile> {
        use mirk_core::{benchlm::slugify_model_name, normalize_model_id};
        let id = normalize_model_id(api_id);
        if id.is_empty() {
            return None;
        }
        let tail = api_id.split_once('/').map(|(_, t)| normalize_model_id(t));
        let tail = tail.filter(|t| !t.is_empty());
        let shown = Some(slugify_model_name(name)).filter(|n| !n.is_empty());
        let slug = |m: &BenchLmModelProfile| normalize_model_id(&m.slug);
        let own_id = |m: &BenchLmModelProfile| normalize_model_id(&m.api_model_id);
        let title = |m: &BenchLmModelProfile| slugify_model_name(&m.name);
        let first = |is: &dyn Fn(&BenchLmModelProfile) -> bool| catalog.iter().find(|m| is(m));
        first(&|m| slug(m) == id)
            .or_else(|| first(&|m| own_id(m) == id))
            .or_else(|| {
                first(&|m| {
                    tail.as_ref()
                        .is_some_and(|t| slug(m) == *t || own_id(m) == *t)
                })
            })
            .or_else(|| first(&|m| title(m) == id))
            .or_else(|| first(&|m| tail.as_ref().is_some_and(|t| title(m) == *t)))
            .or_else(|| first(&|m| shown.as_ref().is_some_and(|n| title(m) == *n)))
    }

    #[test]
    fn the_index_of_scores_finds_what_a_search_finds() {
        use crate::model_discovery as lists;
        let catalog = embedded_benchlm_catalog();
        let mut known: Vec<(String, String)> = [
            lists::claude_known_catalog_models(),
            lists::codex_fallback_models(),
            lists::gemini_fallback_models(),
            lists::antigravity_fallback_models(),
            lists::morse_fallback_models(),
        ]
        .concat()
        .into_iter()
        .map(|m| (m.api_model_id, m.display_name))
        .collect();
        for m in &catalog {
            known.push((m.slug.clone(), String::new()));
            known.push((m.api_model_id.clone(), m.name.clone()));
            known.push((m.name.clone(), "x".to_string()));
            known.push(("unknown".to_string(), m.name.clone()));
        }
        for (id, _) in known.clone() {
            for id in [
                format!("models/{id}"),
                format!("vendor/{id}"),
                format!("{id}-20261224"),
                format!("{id}-latest"),
                format!("{id}-mini"),
            ] {
                known.push((id, String::new()));
            }
        }
        for id in ["", "/", "a/", "/a"] {
            known.push((id.to_string(), String::new()));
        }
        // The same names twice, and in other places: the first entry of the first rule counts.
        let mut mixed = catalog.clone();
        mixed.reverse();
        mixed.extend(catalog.clone());
        for (i, m) in mixed.iter_mut().enumerate() {
            m.overall_score = i as f64;
            if i % 3 == 0 {
                m.api_model_id = catalog[i % catalog.len()].slug.clone();
            }
            if i % 5 == 0 {
                m.slug = format!("other-{i}");
            }
        }
        for catalog in [&catalog, &mixed, &Vec::new()] {
            let mut found = 0;
            for (id, name) in &known {
                let place = |m: Option<&BenchLmModelProfile>| m.map(std::ptr::from_ref);
                let now = match_live_model(id, name, catalog);
                let before = match_by_search(id, name, catalog);
                assert_eq!(place(now), place(before), "{id} / {name}");
                found += usize::from(now.is_some());
            }
            assert_eq!(found > known.len() / 3, !catalog.is_empty(), "{found}");
        }
    }

    #[tokio::test]
    async fn probe_without_discovery_uses_offline_lists_and_reports_no_key_material() {
        // Not the person's own: the real `agy` would find their sign-in in the system's key store.
        let agy = crate::agents::fake_agent::FakeAgent::new(&[
            serde_json::json!({"args": ["--version"]}),
            serde_json::json!({"raw": "1.6.2"}),
            serde_json::json!({"exit": 0}),
            serde_json::json!({"args": ["login", "--status"]}),
            serde_json::json!({"exit": 1}),
        ]);
        std::env::set_var("MIRK_AGY_BIN", agy.program());
        let details = probe_all_providers_detailed_with(
            &HashMap::new(),
            &HashMap::new(),
            &ProviderCredentials::default(),
            agy.dir(),
        )
        .await;
        std::env::remove_var("MIRK_AGY_BIN");
        let reports: Vec<ProviderProbeReport> = details.into_iter().map(|d| d.report).collect();
        let antigravity = reports
            .iter()
            .find(|r| r.provider_id == ProviderId::Antigravity)
            .unwrap();
        assert_eq!(antigravity.binary_path.as_deref(), agy.program().to_str());
        assert!(antigravity.installed && !antigravity.authenticated);
        assert_eq!(antigravity.models[0].api_model_id, "auto");
        for r in &reports {
            assert!(r
                .models
                .iter()
                .all(|m| m.overall_score.is_none() || m.benchlm_match.is_some()));
            let json = serde_json::to_string(r).unwrap();
            assert!(!json.to_lowercase().contains("api_key\":\""));
        }
        let gemini = reports
            .iter()
            .find(|r| r.provider_id == ProviderId::GoogleGemini)
            .unwrap();
        assert!(gemini.models.iter().all(|m| !m.is_live()));
    }
}

#[cfg(test)]
pub(crate) mod arbiter_review_tests {
    use super::*;
    use crate::agents::Access;
    use crate::judge::tests::judge_spec;

    #[tokio::test]
    async fn new_files_show_up_as_the_turns_work() {
        let dir = std::env::temp_dir().join(format!("mirk-newfile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status();
        if !git.is_ok_and(|s| s.success()) {
            return;
        }
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.join("old.txt"), "mine\n").unwrap();
        let before = WorkingTreeSnapshot::take(&dir).await.unwrap();
        assert!(before.changes_since(&dir).await.is_none());

        std::fs::write(dir.join("src/yeni şey.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        std::fs::write(dir.join("ignored.txt"), "x\n").unwrap();
        std::fs::write(dir.join("image.bin"), [0u8, 159, 146, 150]).unwrap();
        let diff = before.changes_since(&dir).await.unwrap();
        // The Judge has to know of every new file, also of one that cannot be shown.
        assert_eq!(diff.file_path, "image.bin, src/yeni şey.rs");
        assert_eq!((diff.additions, diff.deletions), (2, 0));
        assert!(!diff.file_path.contains("ignored.txt"));

        std::fs::write(dir.join("old.txt"), "mine\nand more\n").unwrap();
        let diff = before.changes_since(&dir).await.unwrap();
        assert_eq!(diff.file_path, "image.bin, old.txt, src/yeni şey.rs");

        // Without a list from before the turn, nobody can say which files are new.
        let unknown = WorkingTreeSnapshot {
            base: None,
            tracked: before.tracked,
            untracked: None,
            is_cut: false,
            kept: KeptFiles::default(),
            there: There::default(),
        };
        assert!(unknown.changes_since(&dir).await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs git in `dir`; a commit gets the time `date`.
    fn git_at(dir: &Path, args: &[&str], date: Option<&str>) -> bool {
        let mut git = std::process::Command::new("git");
        let who = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        let plain = ["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"];
        git.args(who).args(plain).args(args).current_dir(dir);
        if let Some(date) = date {
            git.env("GIT_COMMITTER_DATE", date);
        }
        let Ok(out) = git.output() else {
            return false;
        };
        if !out.status.success() {
            println!("{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        out.status.success()
    }

    #[tokio::test]
    async fn work_that_was_staged_or_committed_is_still_the_work_of_the_turn() {
        let dir = std::env::temp_dir().join(format!("mirk-commit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let git_at = |args: &[&str], date: Option<&str>| git_at(&dir, args, date);
        let git = |args: &[&str]| git_at(args, None);
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        if !git(&["init", "-q"]) {
            return;
        }
        let old = Some("2020-01-01T00:00:00Z");
        write("a.rs", "one\n");
        write("dirty.rs", "one\n");
        assert!(git(&["add", "."]) && git_at(&["commit", "-qm", "first"], old));
        write("dirty.rs", "one\ntwo, by the person\n");
        write("notes.txt", "by the person\n");
        let before = WorkingTreeSnapshot::take(&dir).await.unwrap();

        write("a.rs", "one\ntwo\n");
        write("new.rs", "new\n");
        assert!(git(&["add", "a.rs", "new.rs"]));
        let staged = before.changes_since(&dir).await.unwrap();
        assert_eq!(staged.file_path, "a.rs, new.rs");
        assert_eq!((staged.additions, staged.deletions), (2, 0));

        assert!(git(&["add", "."]) && git(&["commit", "-qm", "work"]));
        write("a.rs", "one\ntwo\nthree\n");
        let committed = before.changes_since(&dir).await.unwrap();
        assert_eq!(
            committed.file_path, "a.rs, new.rs",
            "not what the person did"
        );
        assert_eq!((committed.additions, committed.deletions), (3, 0));

        // The work of others, which only arrived now.
        assert!(git(&["commit", "-qam", "more"]));
        let before = WorkingTreeSnapshot::take(&dir).await.unwrap();
        write("pulled.rs", "by others\n");
        assert!(git(&["add", "."]) && git_at(&["commit", "-qm", "pulled"], old));
        assert!(before.changes_since(&dir).await.is_none());
        write("a.rs", "mine\n");
        let after_pull = before.changes_since(&dir).await.unwrap();
        assert_eq!(after_pull.file_path, "a.rs");
        assert!(git(&["commit", "-qam", "mine"]));
        let after_pull = before.changes_since(&dir).await.unwrap();
        assert_eq!(after_pull.file_path, "a.rs", "committed after the pull");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn seen(diff: &RealGitDiff) -> Vec<(String, usize, usize)> {
        let files = diff.files.iter();
        files
            .map(|f| (f.path.clone(), f.additions, f.deletions))
            .collect()
    }

    /// A folder of its own for a test, which goes away with it.
    pub(crate) struct Repo(pub(crate) PathBuf);

    impl Repo {
        const OLD: Option<&'static str> = Some("2020-01-01T00:00:00Z");

        /// `None` without git.
        pub(crate) fn new() -> Option<Self> {
            let repo = Self(std::env::temp_dir().join(format!("mirk-r-{}", uuid::Uuid::new_v4())));
            std::fs::create_dir_all(&repo.0).unwrap();
            git_at(&repo.0, &["init", "-q", "-b", "main"], None).then_some(repo)
        }

        pub(crate) fn git(&self, args: &[&str]) {
            // On Windows a virus scanner can hold a new object, and Git does not try again.
            let is_done = (0..4).any(|_| git_at(&self.0, args, None));
            assert!(is_done, "{args:?}");
        }

        pub(crate) fn write(&self, name: &str, text: &str) {
            std::fs::create_dir_all(self.0.join(name).parent().unwrap()).unwrap();
            std::fs::write(self.0.join(name), text).unwrap();
        }

        /// A commit made long ago, with `text` in the file `name`.
        pub(crate) fn old_commit(&self, name: &str, text: &str) {
            self.write(name, text);
            self.git(&["add", "-A"]);
            assert!(git_at(&self.0, &["commit", "-qm", name], Self::OLD));
        }

        async fn snapshot(&self) -> WorkingTreeSnapshot {
            WorkingTreeSnapshot::take(&self.0).await.unwrap()
        }

        async fn work_since(&self, before: &WorkingTreeSnapshot) -> Vec<(String, usize, usize)> {
            let work = before.changes_since(&self.0).await;
            work.as_ref().map(seen).unwrap_or_default()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn numbered(lines: usize) -> String {
        (0..lines).map(|n| format!("line {n}\n")).collect()
    }

    #[tokio::test]
    async fn a_merge_or_rebase_brings_no_work_of_others_onto_the_card() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(20));
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.old_commit("theirs.txt", "by others\n");
        repo.git(&["checkout", "-q", "main"]);
        // The person's own commit, which is on no other branch.
        repo.old_commit("own.txt", "by the person\n");
        let more = numbered(20) + "by the agent\n";
        for pull in [&["merge", "-q", "--no-edit"][..], &["rebase", "-q"]] {
            repo.git(&["branch", "-qf", "start"]);
            let before = repo.snapshot().await;
            repo.write("a.txt", &more);
            repo.git(&["commit", "-qam", "work"]);
            let expected = [("a.txt".to_string(), 1, 0)];
            assert_eq!(repo.work_since(&before).await, expected, "before {pull:?}");
            repo.git(&[pull, &["theirs"]].concat());
            assert!(repo.0.join("theirs.txt").exists());
            assert_eq!(repo.work_since(&before).await, expected, "after {pull:?}");
            // The same file, changed by both.
            repo.write("theirs.txt", "by others\nby the agent\n");
            let both = [expected[0].clone(), ("theirs.txt".to_string(), 1, 0)];
            assert_eq!(repo.work_since(&before).await, both, "after {pull:?}");
            repo.git(&["reset", "-q", "--hard", "start"]);
            assert!(repo.work_since(&before).await.is_empty());
        }
        // The person's commit is made again on top of the others.
        let before = repo.snapshot().await;
        repo.git(&["rebase", "-q", "theirs"]);
        assert!(repo.work_since(&before).await.is_empty());
        // Taken back without touching a file, and another branch.
        let before = repo.snapshot().await;
        repo.git(&["reset", "-q", "--soft", "HEAD~1"]);
        assert!(repo.work_since(&before).await.is_empty());
        repo.git(&["checkout", "-qf", "start"]);
        repo.git(&["checkout", "-q", "--detach", "HEAD~1"]);
        assert!(repo.work_since(&before).await.is_empty());
        repo.write("a.txt", &more);
        repo.git(&["commit", "-qam", "on another branch"]);
        let expected = [("a.txt".to_string(), 1, 0)];
        assert_eq!(repo.work_since(&before).await, expected);
    }

    fn names(files: &[(&str, usize, usize)]) -> Vec<(String, usize, usize)> {
        let files = files.iter();
        files
            .map(|(name, more, less)| (name.to_string(), *more, *less))
            .collect()
    }

    #[tokio::test]
    async fn the_branch_that_the_work_stands_on_is_not_the_work() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(20));
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.write("theirs.txt", "by others\n");
        let their = numbered(20).replace("line 5\n", "by others\n");
        repo.old_commit("a.txt", &their);
        repo.git(&["checkout", "-q", "main"]);
        repo.old_commit("own.txt", "by the person\n");
        repo.git(&["branch", "-q", "start"]);
        for to in [
            &["checkout", "-q", "theirs"][..],
            &["checkout", "-qb", "fix", "theirs"],
            &["reset", "-q", "--hard", "theirs"],
        ] {
            let before = repo.snapshot().await;
            repo.git(to);
            assert!(repo.work_since(&before).await.is_empty(), "{to:?}");
            repo.write("a.txt", &(their.clone() + "by the agent\n"));
            repo.git(&["commit", "-qam", "work"]);
            let work = names(&[("a.txt", 1, 0)]);
            assert_eq!(repo.work_since(&before).await, work, "{to:?}");
            repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
            assert!(repo.work_since(&before).await.is_empty(), "{to:?}");
            repo.git(&["checkout", "-q", "main"]);
            repo.git(&["reset", "-q", "--hard", "start"]);
            assert!(repo.work_since(&before).await.is_empty(), "{to:?}");
        }
    }

    #[tokio::test]
    async fn a_merge_after_a_change_of_the_branch_brings_no_work_of_others() {
        let Some(repo) = Repo::new() else { return };
        let text = numbered(40);
        repo.old_commit("a.txt", &text);
        repo.git(&["branch", "-q", "base"]);
        repo.git(&["checkout", "-qb", "feature"]);
        repo.old_commit("a.txt", &text.replace("line 5\n", "feature\n"));
        repo.git(&["checkout", "-q", "main"]);
        repo.old_commit("a.txt", &text.replace("line 30\n", "main\n"));
        let merge = |branch: &'static str| vec!["merge", "-q", "--no-edit", branch];
        for (from, to, join) in [
            ("feature", "main", merge("feature")),
            ("main", "feature", merge("main")),
            ("main", "feature", vec!["rebase", "-q", "main"]),
            (
                "feature",
                "base",
                vec!["merge", "-q", "--ff-only", "feature"],
            ),
        ] {
            let ends = ["main", "feature", "base"].map(|name| (name, format!("{name}-end")));
            for (name, end) in &ends {
                repo.git(&["branch", "-qf", end, name]);
            }
            repo.git(&["checkout", "-q", from]);
            let before = repo.snapshot().await;
            repo.git(&["checkout", "-q", to]);
            repo.git(&join);
            assert!(
                repo.work_since(&before).await.is_empty(),
                "{from}: {join:?}"
            );
            let now = std::fs::read_to_string(repo.0.join("a.txt")).unwrap();
            repo.write("a.txt", &now.replace("line 20\n", "by the agent\n"));
            let work = names(&[("a.txt", 1, 1)]);
            assert_eq!(repo.work_since(&before).await, work, "{from}: {join:?}");
            repo.git(&["commit", "-qam", "work"]);
            assert_eq!(repo.work_since(&before).await, work, "{from}: {join:?}");
            repo.git(&["checkout", "-q", "--detach"]);
            for (name, end) in &ends {
                repo.git(&["branch", "-qf", name, end]);
            }
        }
    }

    #[tokio::test]
    async fn commits_of_the_person_can_be_named_like_steps_of_git() {
        let Some(repo) = Repo::new() else { return };
        let text = numbered(40);
        repo.old_commit("a.txt", &text);
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.old_commit("a.txt", &text.replace("line 30\n", "by others\n"));
        repo.git(&["checkout", "-q", "main"]);
        repo.write("a.txt", &text.replace("line 5\n", "by the person\n"));
        let message = ["commit", "-qam", "Handle aborted requests"];
        assert!(git_at(&repo.0, &message, Repo::OLD));
        let before = repo.snapshot().await;
        repo.git(&["rebase", "-q", "theirs"]);
        assert!(repo.work_since(&before).await.is_empty());
    }

    #[tokio::test]
    async fn a_first_commit_that_was_made_anew_brings_no_work_of_others() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(20));
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.old_commit("a.txt", &numbered(20).replace("line 5\n", "by others\n"));
        repo.git(&["checkout", "-q", "main"]);
        // The two branches have no commit in common now.
        repo.git(&["commit", "-q", "--amend", "-m", "again"]);
        let before = repo.snapshot().await;
        repo.write("new.txt", "by the agent\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "work"]);
        repo.git(&["rebase", "-q", "theirs"]);
        let work = names(&[("new.txt", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, work);
    }

    #[tokio::test]
    async fn commits_put_together_on_another_branch_are_not_new_work() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(40));
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.old_commit("a.txt", &numbered(40).replace("line 5\n", "by others\n"));
        repo.git(&["checkout", "-q", "main"]);
        repo.old_commit(
            "a.txt",
            &numbered(40).replace("line 30\n", "by the person\n"),
        );
        let before = repo.snapshot().await;
        // The files stay as they are.
        repo.git(&["reset", "-q", "--soft", "theirs"]);
        assert!(repo.work_since(&before).await.is_empty());
        let now = std::fs::read_to_string(repo.0.join("a.txt")).unwrap();
        repo.write("a.txt", &(now + "by the agent\n"));
        repo.git(&["commit", "-qam", "all in one"]);
        let work = names(&[("a.txt", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, work);
        // This time they do not.
        repo.git(&["reset", "-q", "--hard", "theirs"]);
        assert!(repo.work_since(&before).await.is_empty());
    }

    #[tokio::test]
    async fn old_files_that_the_turn_only_gave_to_git_are_not_new() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("app/.gitignore", "dist/\n");
        repo.write("notes.txt", "by the person\n");
        repo.write("app/dist/out.js", "old\n");
        repo.write("app/own.txt", "by the person\n");
        tokio::time::sleep(Duration::from_millis(30)).await;
        let app = repo.0.join("app");
        let mut before = WorkingTreeSnapshot::take(&app).await.unwrap();
        repo.write("app/new.txt", "by the agent\n");
        assert!(git_at(&app, &["add", "-A"], None));
        let work = before.changes_since(&app).await.unwrap();
        assert_eq!(seen(&work), names(&[("new.txt", 1, 0)]));
        // They were too many to be looked at.
        before.untracked = None;
        before.kept.files.clear();
        let work = before.changes_since(&app).await.unwrap();
        assert_eq!(seen(&work), names(&[("new.txt", 1, 0)]));
        repo.git(&["commit", "-qm", "all"]);

        let before = WorkingTreeSnapshot::take(&app).await.unwrap();
        repo.write("app/.gitignore", "*.log\n");
        assert!(git_at(&app, &["add", "-A"], None));
        std::fs::rename(app.join("own.txt"), app.join("moved.txt")).unwrap();
        assert!(git_at(&app, &["add", "-A"], None));
        let work = before.changes_since(&app).await.unwrap();
        let expected = [(".gitignore", 1, 1), ("moved.txt", 1, 0), ("own.txt", 0, 1)];
        assert_eq!(seen(&work), names(&expected));
    }

    #[tokio::test]
    async fn a_repository_in_the_project_is_on_the_card_when_it_moves_on() {
        let Some(repo) = Repo::new() else { return };
        let lib = Repo(repo.0.join("lib"));
        std::fs::create_dir_all(&lib.0).unwrap();
        lib.git(&["init", "-q", "-b", "main"]);
        for text in ["one\n", "two\n", "three\n"] {
            lib.old_commit("lib.txt", text);
        }
        repo.old_commit("a.txt", "a\n");
        lib.git(&["checkout", "-q", "HEAD~1"]);
        let before = repo.snapshot().await;
        assert!(repo.work_since(&before).await.is_empty());
        lib.git(&["checkout", "-q", "HEAD~1"]);
        repo.git(&["commit", "-qam", "older"]);
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(seen(&work), names(&[("lib", 1, 1)]));
        assert!(work.lines.iter().any(|line| line.contains("Subproject")));
    }

    #[tokio::test]
    async fn what_stands_in_a_repository_is_no_option_for_git() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "a\n");
        let before = repo.snapshot().await;
        let victim = repo.0.join("victim.txt");
        repo.write("victim.txt", "still there\n");
        let option = format!("--output={}\n", victim.display());
        let log = format!("{0} {option}\tcheckout: x\n", "0".repeat(40));
        repo.write(".git/MERGE_HEAD", &option);
        repo.write(".git/rebase-merge/orig-head", &option);
        assert_eq!(
            commits_in(&repo.0.join(".git/MERGE_HEAD")),
            Vec::<String>::new()
        );
        let old = std::fs::read_to_string(repo.0.join(".git/logs/HEAD")).unwrap();
        repo.write(".git/logs/HEAD", &(old + &log));
        repo.write("a.txt", "b\n");
        let work = [("a.txt", 1, 1), ("victim.txt", 1, 0)];
        assert_eq!(repo.work_since(&before).await, names(&work));
        let text = std::fs::read_to_string(&victim).unwrap();
        assert_eq!(text, "still there\n");
    }

    #[tokio::test]
    async fn a_file_that_was_moved_after_a_commit_is_still_on_the_card() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("own.txt", &numbered(20));
        let before = repo.snapshot().await;
        repo.write("work.txt", "one\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "work"]);
        // It keeps the time of its last change.
        std::fs::rename(repo.0.join("own.txt"), repo.0.join("moved.txt")).unwrap();
        let mut work = names(&[("moved.txt", 20, 0), ("own.txt", 0, 20), ("work.txt", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, work);
        repo.write(".gitignore", "*.log\n");
        work.insert(0, (".gitignore".to_string(), 1, 0));
        assert_eq!(repo.work_since(&before).await, work);
    }

    #[tokio::test]
    async fn a_merge_that_stops_at_a_conflict_shows_only_the_work_on_it() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(20));
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.write("theirs.txt", &numbered(30));
        repo.old_commit("a.txt", &numbered(20).replace("line 5\n", "theirs\n"));
        repo.git(&["checkout", "-q", "main"]);
        let own = numbered(20).replace("line 5\n", "own\n");
        repo.old_commit("a.txt", &own);
        let before = repo.snapshot().await;
        assert!(!git_at(&repo.0, &["merge", "-q", "theirs"], None));
        // Only the marks of git are new.
        assert_eq!(repo.work_since(&before).await, names(&[("a.txt", 3, 0)]));
        // The next call starts in the middle of this merge, and ends it.
        let in_the_middle = repo.snapshot().await;
        repo.write("a.txt", &own.replace("own\n", "both\n"));
        let solved = names(&[("a.txt", 1, 2)]);
        assert_eq!(repo.work_since(&before).await, solved);
        repo.git(&["commit", "-qam", "merge"]);
        assert_eq!(repo.work_since(&before).await, solved);
        let expected = names(&[("a.txt", 1, 5)]);
        assert_eq!(repo.work_since(&in_the_middle).await, expected);
    }

    #[tokio::test]
    async fn a_rebase_that_goes_on_brings_the_persons_commits_and_not_new_work() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(20));
        repo.old_commit("b.txt", &numbered(20));
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.write("c.txt", "theirs\n");
        let their = numbered(20).replace("line 5\n", "theirs\n");
        repo.old_commit("a.txt", &their);
        repo.git(&["checkout", "-q", "main"]);
        let own = numbered(20).replace("line 5\n", "own\n");
        repo.old_commit("a.txt", &own);
        let own_b = numbered(20).replace("line 9\n", "own\n");
        repo.old_commit("b.txt", &own_b);
        let first = repo.snapshot().await;
        assert!(!git_at(&repo.0, &["rebase", "-q", "theirs"], None));
        assert_eq!(repo.work_since(&first).await, names(&[("a.txt", 3, 0)]));
        let mut turn = first.changes_since(&repo.0).await;
        // The next call ends it.
        let second = repo.snapshot().await;
        repo.write("a.txt", &own.replace("own\n", "both\n"));
        repo.git(&["add", "-A"]);
        assert_eq!(repo.work_since(&second).await, names(&[("a.txt", 1, 5)]));
        repo.git(&["-c", "core.editor=true", "rebase", "--continue"]);
        let now = std::fs::read_to_string(repo.0.join("b.txt")).unwrap();
        assert!(now.contains("own"));
        assert_eq!(repo.work_since(&second).await, names(&[("a.txt", 1, 5)]));
        assert_eq!(repo.work_since(&first).await, names(&[("a.txt", 1, 2)]));
        RealGitDiff::merge(&mut turn, second.changes_since(&repo.0).await);
        assert_eq!(seen(&turn.unwrap()), names(&[("a.txt", 1, 2)]));
        // Or it gives up, and everything is as it was.
        repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
        repo.old_commit("a.txt", "something else\n");
        assert!(!git_at(
            &repo.0,
            &["rebase", "-q", "HEAD~1", "--onto", "main~3"],
            None
        ));
        let before = repo.snapshot().await;
        repo.git(&["rebase", "--abort"]);
        repo.write("b.txt", &(numbered(20) + "agent\n"));
        let work = repo.work_since(&before).await;
        assert!(work.contains(&("b.txt".to_string(), 1, 0)), "{work:?}");
    }

    #[tokio::test]
    async fn a_file_that_both_sides_changed_shows_nothing_of_either() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("list.txt", &numbered(40));
        repo.git(&["checkout", "-qb", "theirs"]);
        let their = numbered(40).replace("line 30\n", "theirs 1\ntheirs 2\n");
        repo.old_commit("list.txt", &their);
        repo.git(&["checkout", "-q", "main"]);
        repo.old_commit("list.txt", &numbered(40).replace("line 2\n", "own\n"));
        repo.git(&["branch", "start"]);
        for pull in [&["merge", "-q", "--no-edit"][..], &["rebase", "-q"]] {
            let before = repo.snapshot().await;
            repo.git(&[pull, &["theirs"]].concat());
            assert!(repo.work_since(&before).await.is_empty(), "{pull:?}");
            let now = std::fs::read_to_string(repo.0.join("list.txt")).unwrap();
            repo.write("list.txt", &now.replace("line 15\n", "agent\n"));
            let expected = names(&[("list.txt", 1, 1)]);
            assert_eq!(repo.work_since(&before).await, expected, "{pull:?}");
            repo.git(&["reset", "-q", "--hard", "start"]);
        }
        // In one call the agent works, in the next it pulls and works on the same file.
        let before = repo.snapshot().await;
        let own = std::fs::read_to_string(repo.0.join("list.txt")).unwrap();
        repo.write("list.txt", &own.replace("line 10\n", "first\n"));
        repo.git(&["commit", "-qam", "first"]);
        let mut turn = before.changes_since(&repo.0).await;
        let before = repo.snapshot().await;
        repo.git(&["merge", "-q", "--no-edit", "theirs"]);
        let now = std::fs::read_to_string(repo.0.join("list.txt")).unwrap();
        repo.write("list.txt", &now.replace("line 20\n", "second\n"));
        RealGitDiff::merge(&mut turn, before.changes_since(&repo.0).await);
        assert_eq!(seen(turn.as_ref().unwrap()), names(&[("list.txt", 2, 2)]));
        assert!(!turn.unwrap().for_judge().contains("theirs"));
    }

    #[tokio::test]
    async fn commits_that_are_made_anew_or_taken_back_show_what_changed_in_the_files() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(20));
        repo.write("debug.log", &numbered(20));
        repo.old_commit("a.txt", &(numbered(20) + "debug\n"));
        repo.git(&["branch", "start"]);
        // What does not belong there is taken out of the last commit.
        let before = repo.snapshot().await;
        repo.write("a.txt", &numbered(20));
        repo.git(&["rm", "-qf", "debug.log"]);
        let expected = names(&[("a.txt", 0, 1), ("debug.log", 0, 20)]);
        assert_eq!(repo.work_since(&before).await, expected);
        let again = ["commit", "-qa", "--amend", "--allow-empty", "-m", "again"];
        repo.git(&again);
        assert_eq!(repo.work_since(&before).await, expected);
        repo.git(&["reset", "-q", "--hard", "start"]);

        // The last commit is undone, and its files stay.
        let before = repo.snapshot().await;
        repo.git(&["reset", "-q", "HEAD~1"]);
        assert!(repo.work_since(&before).await.is_empty());
        repo.write("debug.log", &(numbered(20) + "more\n"));
        let expected = names(&[("debug.log", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, expected);
        repo.git(&["reset", "-q", "--hard", "start"]);

        // Git no longer knows a file that stays where it is.
        let before = repo.snapshot().await;
        repo.git(&["rm", "-q", "--cached", "debug.log"]);
        assert!(repo.work_since(&before).await.is_empty());
        repo.write(".gitignore", "debug.log\n");
        let expected = names(&[(".gitignore", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, expected);
        repo.git(&["reset", "-q", "--hard", "start"]);
        std::fs::remove_file(repo.0.join(".gitignore")).unwrap();

        // Another branch, which has less than this one, and new work there.
        repo.git(&["branch", "older", "HEAD~1"]);
        let before = repo.snapshot().await;
        repo.git(&["checkout", "-q", "older"]);
        assert!(repo.work_since(&before).await.is_empty());
        repo.git(&["checkout", "-qb", "fix"]);
        repo.write("fix.txt", "fixed\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "fix"]);
        let expected = names(&[("fix.txt", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, expected);
    }

    #[tokio::test]
    async fn a_name_that_differs_only_in_capital_letters_is_one_moved_file() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("src/button.tsx", &numbered(30));
        let before = repo.snapshot().await;
        repo.git(&["mv", "src/button.tsx", "src/Button.tsx"]);
        let moved = names(&[("src/button.tsx", 0, 30), ("src/Button.tsx", 30, 0)]);
        for commit in ["one", "two"] {
            let work = before.changes_since(&repo.0).await.unwrap();
            let mut files = seen(&work);
            files.sort_by_key(|file| file.1);
            assert_eq!(files, moved);
            assert_eq!(work.file_path, "src/button.tsx → src/Button.tsx");
            assert_eq!((work.additions, work.deletions), (0, 0));
            repo.git(&["commit", "-q", "--allow-empty", "-m", commit]);
        }
    }

    #[tokio::test]
    async fn files_that_git_left_out_before_are_not_new_with_other_rules() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit(".gitignore", "*.log\nlocal.env\n");
        repo.write("debug.log", &numbered(50));
        repo.write("local.env", "NAME=value\n");
        tokio::time::sleep(Duration::from_millis(30)).await;
        let before = repo.snapshot().await;
        repo.write(".gitignore", "node_modules/\n");
        repo.write("new.log", "new\n");
        let expected = names(&[(".gitignore", 1, 2), ("new.log", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, expected);
    }

    #[tokio::test]
    async fn files_without_text_and_many_new_ones_are_all_on_the_card() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(3));
        repo.write("own.db", "\0 of the person");
        let before = repo.snapshot().await;
        assert!(before.changes_since(&repo.0).await.is_none());
        // Only a picture.
        repo.write("logo.png", "\0 picture");
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(work.file_path, "logo.png");
        assert_eq!(work.lines, [NEW_UNSEEN]);
        std::fs::remove_file(repo.0.join("logo.png")).unwrap();
        // Nobody could get this one back.
        std::fs::remove_file(repo.0.join("own.db")).unwrap();
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(
            (work.file_path.as_str(), &*work.lines[0]),
            ("own.db", GONE_UNSEEN)
        );
        repo.write("own.db", "\0 of the person");

        let before = repo.snapshot().await;
        for n in 0..60 {
            repo.write(&format!("src/f{n:02}.ts"), &numbered(10));
        }
        repo.write("src/empty.py", "");
        let mut turn = before.changes_since(&repo.0).await;
        assert_eq!(turn.as_ref().unwrap().additions, 600);
        let judged = turn.as_ref().unwrap().for_judge();
        assert!(judged.contains("empty]") && !judged.contains("not shown]"));
        let before = repo.snapshot().await;
        repo.write("src/f55.ts", &(numbered(10) + "one more\n"));
        RealGitDiff::merge(&mut turn, before.changes_since(&repo.0).await);
        let turn = turn.unwrap();
        assert_eq!((turn.additions, turn.files.len()), (601, 61));
    }

    #[tokio::test]
    async fn a_moved_folder_with_other_line_ends_is_still_only_moved() {
        let Some(repo) = Repo::new() else { return };
        repo.git(&["config", "core.autocrlf", "true"]);
        for n in 0..25 {
            let text = format!("file {n}\n{}", numbered(9)).replace('\n', "\r\n");
            // Without the end of the last line in some of them.
            let text = text.trim_end_matches(if n % 2 == 0 { "\r\n" } else { "" });
            repo.write(&format!("lib/f{n}.txt"), text);
        }
        repo.old_commit("a.txt", "a\n");
        let before = repo.snapshot().await;
        std::fs::rename(repo.0.join("lib"), repo.0.join("src")).unwrap();
        for _ in 0..2 {
            let work = before.changes_since(&repo.0).await.unwrap();
            assert_eq!(
                (work.additions, work.deletions),
                (0, 0),
                "{}",
                work.file_path
            );
            assert_eq!(work.for_judge().matches("nothing else changed").count(), 25);
            repo.git(&["add", "-A"]);
        }
    }

    #[tokio::test]
    async fn a_private_key_never_stands_on_the_card() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "a\n");
        let before = repo.snapshot().await;
        let data = |mark: char| -> String {
            let line = |n: usize| format!("{}{}\n", mark.to_string().repeat(62), n + 10);
            (0..20).map(line).collect()
        };
        let label = ["PRIVATE", "KEY"].join(" ");
        let key = |mark: char| {
            format!(
                "-----BEGIN RSA {label}-----\n{}-----END RSA {label}-----\n",
                data(mark)
            )
        };
        repo.write("key.pem", &key('Q'));
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!((work.additions, work.deletions), (22, 0));
        let is_clean = |work: &RealGitDiff| {
            let all = work.for_judge() + &work.lines.join("\n");
            !all.contains("QQQQ") && !all.contains("WWWW") && all.contains("[REDACTED_PRIVATE_KEY]")
        };
        assert!(is_clean(&work), "{}", work.for_judge());
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "key"]);
        assert!(is_clean(&before.changes_since(&repo.0).await.unwrap()));
        // Another key in its place, and one line in the middle of it.
        let before = repo.snapshot().await;
        repo.write("key.pem", &key('W'));
        assert!(is_clean(&before.changes_since(&repo.0).await.unwrap()));
        assert!(is_clean(&extract_real_git_diff(&repo.0).await.unwrap()));
        repo.write("key.pem", &key('Q').replacen("QQ19", "QW19", 1));
        assert!(is_clean(&before.changes_since(&repo.0).await.unwrap()));
    }

    #[tokio::test]
    async fn a_commit_between_two_calls_of_a_turn_loses_and_doubles_nothing() {
        let Some(repo) = Repo::new() else { return };
        let text = numbered(5);
        repo.old_commit("a.txt", &text);
        repo.old_commit("own.txt", &text);
        repo.write("own.txt", &format!("{text}by the person\n"));
        let mut turn = None;
        let first = repo.snapshot().await;
        repo.write("a.txt", &format!("{text}x\ny\nz\n"));
        repo.write("new.txt", &numbered(30));
        repo.write("own.txt", &format!("{text}by the person\nx\ny\n"));
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "work"]);
        RealGitDiff::merge(&mut turn, first.changes_since(&repo.0).await);
        let expected = |a, new, own| {
            [("a.txt", a), ("new.txt", new), ("own.txt", own)]
                .map(|(path, more)| (path.to_string(), more, 0))
        };
        assert_eq!(seen(turn.as_ref().unwrap()), expected(3, 30, 2));

        let second = repo.snapshot().await;
        repo.write("a.txt", &format!("{text}x\nother\nz\n"));
        repo.write("new.txt", &numbered(31));
        repo.write("own.txt", &format!("{text}by the person\nx\nother\n"));
        RealGitDiff::merge(&mut turn, second.changes_since(&repo.0).await);
        assert_eq!(seen(turn.as_ref().unwrap()), expected(3, 31, 2));
        assert!(!turn.unwrap().for_judge().contains("+by the person"));
    }

    #[tokio::test]
    async fn what_the_person_moved_is_not_the_work_of_the_turn() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(30));
        repo.old_commit("src/b.txt", &numbered(30));
        // One with git and one without, and a line changed in both.
        repo.git(&["mv", "a.txt", "moved.txt"]);
        repo.write("moved.txt", &(numbered(30) + "by the person\n"));
        std::fs::remove_file(repo.0.join("src/b.txt")).unwrap();
        repo.write("lib/b.txt", &(numbered(30) + "by the person\n"));
        let before = repo.snapshot().await;
        assert!(repo.work_since(&before).await.is_empty());

        repo.write(
            "moved.txt",
            &(numbered(30) + "by the person\nand the agent\n"),
        );
        let expected = [("moved.txt".to_string(), 1, 0)];
        assert_eq!(repo.work_since(&before).await, expected);
        repo.git(&["add", "-A"]);
        assert_eq!(repo.work_since(&before).await, expected, "staged");
        repo.git(&["commit", "-qm", "work"]);
        assert_eq!(repo.work_since(&before).await, expected, "committed");

        // The agent moves a file that the person had changed.
        repo.write("moved.txt", &(numbered(30) + "again by the person\n"));
        let before = repo.snapshot().await;
        repo.git(&["mv", "moved.txt", "docs.txt"]);
        let card = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(card.file_path, "moved.txt → docs.txt");
        assert_eq!((card.additions, card.deletions), (0, 0));
    }

    #[tokio::test]
    async fn a_folder_that_only_now_gets_a_repository_shows_none_of_its_files_as_new() {
        let Some(repo) = Repo::new() else { return };
        std::fs::remove_dir_all(repo.0.join(".git")).unwrap();
        repo.write("mine.txt", &numbered(30));
        let before = WorkingTreeSnapshot::take(&repo.0).await;
        assert!(before.is_none());
        repo.git(&["init", "-q"]);
        repo.git(&["add", "."]);
        let seen = changes_of_turn(before.as_ref(), &repo.0).await;
        assert!(seen.diff.is_none());
    }

    #[tokio::test]
    async fn the_same_file_has_one_name_in_all_calls_of_a_turn() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("app/a.txt", "one\n");
        let app = repo.0.join("app");
        let mut turn = None;
        for (step, text) in ["new\n", "new\nmore\n", "other\nmore\n"].iter().enumerate() {
            let before = WorkingTreeSnapshot::take(&app).await.unwrap();
            repo.write("app/new.txt", text);
            if step == 1 {
                repo.git(&["add", "-A"]);
            }
            RealGitDiff::merge(&mut turn, before.changes_since(&app).await);
        }
        assert_eq!(seen(&turn.unwrap()), [("new.txt".to_string(), 2, 0)]);
        for (folder, name, shown) in [
            ("", "src/a", "src/a"),
            ("app/", "app/src/a", "src/a"),
            ("app/web/", "app/a", "../a"),
            ("app/web/", "docs/a", "../../docs/a"),
            ("app/", "apple/a", "../apple/a"),
        ] {
            assert_eq!(shown_name(folder, name), shown);
        }
    }

    #[tokio::test]
    async fn a_file_that_was_changed_before_shows_only_what_the_turn_did() {
        let root = std::env::temp_dir().join(format!("mirk-kept-{}", uuid::Uuid::new_v4()));
        let dir = root.join("my app");
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| git_at(&dir, args, None);
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        if !git(&["init", "-q", ".."]) {
            return;
        }
        for name in ["list.txt", "back.txt", "gone.txt", "with space.txt"] {
            write(name, "one\ntwo\nthree\n");
        }
        assert!(git(&["add", "."]) && git(&["commit", "-qm", "first"]));
        write("list.txt", "one\ntwo\nthree\nby the person\n");
        write("back.txt", "one\ntwo\nthree\nnot saved anywhere\n");
        write("with space.txt", "one\ntwo\nthree\nby the person\n");
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        write("new.txt", "new\n");
        write("draft.txt", "a\nb\n");
        let before = WorkingTreeSnapshot::take(&dir).await.unwrap();
        assert!(before.changes_since(&dir).await.is_none());

        write("list.txt", "one\ntwo\nthree\nby the person\nby the agent\n");
        write("back.txt", "one\ntwo\nthree\n");
        write("gone.txt", "again\n");
        write("new.txt", "new\nmore\n");
        std::fs::remove_file(dir.join("draft.txt")).unwrap();
        let expected = [
            ("back.txt", 0, 1),
            ("draft.txt", 0, 2),
            ("gone.txt", 1, 0),
            ("list.txt", 1, 0),
            ("new.txt", 1, 0),
        ];
        let work = before.changes_since(&dir).await.unwrap();
        let expected = expected.map(|(path, more, less)| (path.to_string(), more, less));
        assert_eq!(seen(&work), expected);
        assert_eq!(
            work.files[3].text,
            "@@ -2,3 +2,4 @@\n two\n three\n by the person\n+by the agent\n"
        );
        assert!(work.for_judge().contains("-not saved anywhere"));

        // Staged or committed, it is still the same work.
        assert!(git(&["add", "-A", ".."]));
        let staged = before.changes_since(&dir).await.unwrap();
        assert_eq!(seen(&staged), expected);
        assert!(git(&["commit", "-qm", "work"]));
        let committed = before.changes_since(&dir).await.unwrap();
        assert_eq!(seen(&committed), expected);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_calls_of_one_turn_make_one_card() {
        let dir = std::env::temp_dir().join(format!("mirk-calls-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| git_at(&dir, args, None);
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        if !git(&["init", "-q"]) {
            return;
        }
        write("clean.rs", "one\n");
        write("dirty.rs", "one\n");
        assert!(git(&["add", "."]) && git(&["commit", "-qm", "first"]));
        write("dirty.rs", "one\nby the person\n");
        let mut turn = None;
        for text in ["first try\n", "second try\n"] {
            let before = WorkingTreeSnapshot::take(&dir).await.unwrap();
            write("clean.rs", &format!("one\n{text}"));
            write("dirty.rs", &format!("one\nby the person\n{text}"));
            write("new.rs", text);
            RealGitDiff::merge(&mut turn, before.changes_since(&dir).await);
        }
        let card = turn.clone().unwrap();
        assert_eq!((card.additions, card.deletions), (3, 0));
        assert_eq!(card.file_path, "clean.rs, dirty.rs, new.rs");
        assert!(!card.for_judge().contains("first try"));
        assert!(!card.for_judge().contains("+by the person"));

        // The last call takes it all back.
        let before = WorkingTreeSnapshot::take(&dir).await.unwrap();
        write("clean.rs", "one\n");
        write("dirty.rs", "one\nby the person\n");
        std::fs::remove_file(dir.join("new.rs")).unwrap();
        RealGitDiff::merge(&mut turn, before.changes_since(&dir).await);
        assert!(turn.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_first_commit_of_a_project_is_the_work_of_the_turn() {
        let dir = std::env::temp_dir().join(format!("mirk-first-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| git_at(&dir, args, None);
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        let no_repository = WorkingTreeSnapshot::take(&dir).await.unwrap();
        if !git(&["init", "-q"]) {
            return;
        }
        write("notes.txt", "by the person\n");
        let no_commit = WorkingTreeSnapshot::take(&dir).await.unwrap();
        write("main.rs", "one\n");
        for step in [&["add", "."][..], &["commit", "-qm", "first"]] {
            assert!(git(step));
            let change = no_commit.changes_since(&dir).await.unwrap();
            assert_eq!(change.file_path, "main.rs", "{step:?}");
            let change = no_repository.changes_since(&dir).await.unwrap();
            assert_eq!(change.file_path, "main.rs, notes.txt", "{step:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_persons_files_are_known_in_a_subfolder_and_with_other_git_settings() {
        let root = std::env::temp_dir().join(format!("mirk-sub-{}", uuid::Uuid::new_v4()));
        let app = root.join("app");
        std::fs::create_dir_all(&app).unwrap();
        let git = |args: &[&str]| git_at(&app, args, None);
        let write = |name: &str, text: &str| std::fs::write(app.join(name), text).unwrap();
        if !git_at(&root, &["init", "-q"], None) {
            return;
        }
        write("a.txt", "one\n");
        write("../README.md", "one\n");
        assert!(git(&["add", "-A", ".."]) && git(&["commit", "-qm", "first"]));
        for setting in ["diff.relative", "diff.noprefix", "diff.mnemonicPrefix"] {
            assert!(git(&["config", setting, "true"]));
            write("README.md", &format!("by the person, {setting}\n"));
            let before = WorkingTreeSnapshot::take(&app).await.unwrap();
            write("a.txt", &format!("{setting}\n"));
            write("../README.md", &format!("{setting}\n"));
            assert!(git(&["add", "-A", ".."]) && git(&["commit", "-qm", "work"]));
            let change = before.changes_since(&app).await.unwrap();
            assert_eq!(change.file_path, "../README.md, a.txt", "{setting}");
            assert!(git(&["rm", "-q", "README.md"]) && git(&["commit", "-qm", "again"]));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn long_chats_keep_their_beginning_and_newest_messages() {
        let mut history = vec![("user".to_string(), "FIRST REQUEST".to_string())];
        for i in 0..40 {
            history.push((
                "assistant".to_string(),
                format!("reply {i} {}", "x".repeat(3_000)),
            ));
        }
        let prompt = build_contextual_prompt(&history, "go on");
        assert!(prompt.contains("FIRST REQUEST"));
        assert!(prompt.contains("reply 39 ") && prompt.contains("reply 25 "));
        assert!(!prompt.contains("reply 3 "));
        assert!(prompt.chars().count() < HISTORY_BUDGET_CHARS + 2_000);
        assert!(prompt.find("reply 38 ") < prompt.find("reply 39 "));
        let clipped = clip_middle(&format!("start{}end", "ş".repeat(20_000)), 900);
        assert!(clipped.starts_with("start") && clipped.ends_with("end"));
    }

    #[test]
    fn only_steps_the_model_reports_are_finished() {
        let mut reply = "Done.\n[finished-step] 1\n- `[finished-step] 3`".to_string();
        assert_eq!(take_finished_steps(&mut reply), [1, 3]);
        assert_eq!(reply, "Done.");
        let mut plain = "Step 1 is done\n".to_string();
        assert!(take_finished_steps(&mut plain).is_empty());
        assert_eq!(plain, "Step 1 is done\n");
    }

    #[test]
    fn a_model_of_this_computer_is_not_waited_for_when_its_connection_hangs() {
        for (host, seconds) in [
            (None, 1),
            (Some("localhost:11434"), 1),
            (Some("[::1]:11434"), 1),
            (Some("192.168.1.20"), 10),
            (Some("https://models.example"), 10),
        ] {
            let limit = ollama_connect_limit(&ollama_base_from_host(host));
            assert_eq!(limit, Duration::from_secs(seconds), "{host:?}");
        }
    }

    #[test]
    fn ollama_gets_a_larger_context_only_when_needed() {
        assert_eq!(ollama_context_size(2_000, 32_768, 0), None);
        assert_eq!(ollama_context_size(30_000, 131_072, 0), Some(32_768));
        assert_eq!(ollama_context_size(300_000, 32_768, 0), Some(32_768));
        // A context the user set is only ever made larger.
        assert_eq!(ollama_context_size(30_000, 131_072, 65_536), None);
        assert_eq!(ollama_context_size(300_000, 32_768, 32_768), None);
        assert_eq!(ollama_context_size(300_000, 262_144, 65_536), Some(262_144));
        let shown = "stop    \"<|end|>\"\nnum_ctx    16384\ntemperature 0.7";
        assert_eq!(num_ctx_parameter(shown), Some(16_384));
        assert_eq!(num_ctx_parameter("temperature 0.7\n\n"), None);
        assert_eq!(effective_ollama_context(Some(4_096), Some("32768")), 4_096);
        assert_eq!(effective_ollama_context(None, Some("32768")), 32_768);
        assert_eq!(effective_ollama_context(None, Some("auto")), 0);
    }

    #[test]
    fn codex_gets_write_access_only_when_the_person_chose_it() {
        use Access::{Ask, AutoEdit, FullAuto, Plan};
        let args = |mode| codex_exec_args("gpt-5", Some("high"), mode);
        for mode in [AutoEdit, FullAuto] {
            assert_eq!(args(mode)[..3], ["exec", "--sandbox", "workspace-write"]);
        }
        for mode in [Ask, Plan] {
            assert!(!args(mode).contains(&"--sandbox".to_string()));
        }
        let effort = "model_reasoning_effort='high'";
        assert_eq!(args(Ask)[4..], ["-c", effort, "-"]);
        crate::sdk_bin::check_launch_args(
            Path::new("codex.cmd"),
            &args(FullAuto)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            crate::sdk_bin::Platform::Windows,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn antigravity_answers_through_agy_unless_it_is_too_old() {
        use crate::agents::fake_agent::FakeAgent;
        use serde_json::json;
        let request = |fake: &FakeAgent| TurnRequest {
            program: Some(fake.program()),
            cwd: fake.dir().to_path_buf(),
            prompt: "hello".to_string(),
            model: Some("auto".to_string()),
            effort: None,
            access: Access::Ask,
            session_id: None,
            fork: false,
            client_id: String::new(),
            images: Vec::new(),
            context_window: None,
        };
        let answer =
            |result: serde_json::Value| json!({"send": {"id": "$last/id", "result": result}});
        let hello = |version: &str| {
            [
                json!({"expect": {"method": "initialize"}}),
                answer(json!({"agentInfo": {"version": version}})),
            ]
        };
        let limit = Duration::from_secs(60);
        let old = FakeAgent::new(&hello("1.5.2"));
        assert!(run_agy_turn(request(&old), limit).await.unwrap().is_none());

        let mut steps = hello("1.6.2").to_vec();
        steps.extend([
            json!({"expect": {"method": "session/new"}}),
            answer(json!({"sessionId": "s1"})),
            json!({"expect": {"method": "session/set_mode"}}),
            answer(json!({})),
            json!({"expect": {"method": "session/prompt"}, "as": "prompt"}),
            json!({"send": {"id": 901, "method": "session/request_permission", "params": {
                "sessionId": "s1", "toolCall": {"toolCallId": "c1"},
                "options": [{"optionId": "no", "name": "Deny", "kind": "reject_once"}]}}}),
            // Nobody sees the question, so it must not wait for ever.
            json!({"expect": {"id": 901, "result": {"outcome": {"optionId": "no"}}}}),
            json!({"send": {"method": "session/update", "params": {"sessionId": "s1", "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}}}}),
            json!({"send": {"id": "$prompt/id", "result": {"stopReason": "end_turn"}}}),
        ]);
        let fake = FakeAgent::new(&steps);
        let turn = run_agy_turn(request(&fake), limit).await.unwrap().unwrap();
        assert_eq!(turn.reply, "hi");
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    /// One message to a program that Mirk only starts.
    async fn one_shot(
        fake: &crate::agents::fake_agent::FakeAgent,
        provider_id: ProviderId,
        access: Access,
    ) -> Result<String> {
        let report = ProviderProbeReport {
            provider_id,
            company_name: String::new(),
            sdk_label: String::new(),
            installed: true,
            authenticated: true,
            enabled: true,
            ready: true,
            binary_path: Some(fake.program().to_string_lossy().into_owned()),
            version: None,
            auth_detail: String::new(),
            install_hint: String::new(),
            login_hint: String::new(),
            models: vec![],
            desktop_app: None,
            discovery: None,
            has_api_key: false,
            api_key_prefix: None,
        };
        let out = execute_provider_chat_turn_streaming_with_perms(
            &report,
            &judge_spec(),
            "auto",
            fake.dir(),
            None,
            &[],
            "hello",
            None,
            &ProviderCredentials::default(),
            &[],
            false,
            access,
            None,
        )
        .await?;
        Ok(out.content)
    }

    /// An old Codex must not run without the access the person chose.
    #[tokio::test]
    async fn codex_is_not_started_again_without_write_access() {
        let fake = crate::agents::fake_agent::FakeAgent::new(&[
            serde_json::json!({"stderr": "error: unexpected argument '--sandbox' found\n"}),
            serde_json::json!({"exit": 2}),
        ]);
        let error = one_shot(&fake, ProviderId::OpenAiCodex, Access::AutoEdit).await;
        let error = error.unwrap_err();
        assert!(error.to_string().contains("Update Codex"), "{error:#}");
        assert_eq!(fake.starts().len(), 1);
    }

    #[tokio::test]
    async fn only_a_tool_that_cannot_change_files_makes_a_plan() {
        use crate::agents::fake_agent::FakeAgent;
        use serde_json::json;
        for provider in [ProviderId::OpenAiCodex, ProviderId::ClaudeCode] {
            let fake = FakeAgent::new(&[]);
            let error = one_shot(&fake, provider, Access::Plan).await.unwrap_err();
            assert!(error.to_string().contains("cannot plan first"), "{error:#}");
            assert!(fake.starts().is_empty());
        }
        let gemini = |steps: &[Value]| {
            let mut all = vec![json!({"read_text": true})];
            all.extend(steps.iter().cloned());
            FakeAgent::new(&all)
        };
        let fake = gemini(&[json!({"raw": "1. A"}), json!({"exit": 0})]);
        let reply = one_shot(&fake, ProviderId::GoogleGemini, Access::Plan).await;
        assert_eq!(reply.unwrap(), "1. A");
        let args = fake.starts()[0].args.join(" ");
        assert!(args.contains("--approval-mode plan"), "{args}");
        // Without these it would leave the plan mode by itself and do the work.
        let rules = args.split("--policy ").nth(1).unwrap().trim();
        assert!(rules.ends_with(".toml"), "{args}");
        assert!(!Path::new(rules).exists(), "it is gone with the answer");
        let saved = PlanRules::save().unwrap();
        let rules = std::fs::read_to_string(&saved.paths[0]).unwrap();
        assert_eq!(rules, GEMINI_PLAN_RULES);
        for old in [
            "Unknown argument: approval-mode",
            "Unknown argument: policy",
            "Invalid values:\n  Argument: approval-mode, Given: \"plan\"",
        ] {
            let fake = gemini(&[json!({"stderr": old}), json!({"exit": 1})]);
            let error = one_shot(&fake, ProviderId::GoogleGemini, Access::Plan).await;
            let error = error.unwrap_err();
            assert!(error.to_string().contains("cannot plan first"), "{error:#}");
            assert_eq!(fake.starts().len(), 1, "not without the flag");
        }
    }

    /// A dev server the agent left running must not hold back the answer, or lose it.
    #[tokio::test]
    async fn without_git_nobody_says_that_nothing_changed() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "one\n");
        let before = repo.snapshot().await;
        let nothing = changes_of_turn(Some(&before), &repo.0).await;
        assert_eq!((nothing.sight, nothing.diff.is_none()), (Sight::All, true));
        assert_eq!(nothing.or_more().sight, Sight::None);
        // Without a state before, it can be older.
        assert_eq!(changes_of_turn(None, &repo.0).await.sight, Sight::None);
        repo.write("a.txt", "two\n");
        assert_eq!(changes_of_turn(None, &repo.0).await.sight, Sight::Unsure);
        let seen = changes_of_turn(Some(&before), &repo.0).await;
        assert_eq!(seen.or_more().sight, Sight::Partly);

        let plain = std::env::temp_dir().join(format!("mirk-r-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("a.txt"), "one\n").unwrap();
        let before = WorkingTreeSnapshot::take(&plain).await;
        std::fs::write(plain.join("a.txt"), "two\n").unwrap();
        let seen = changes_of_turn(before.as_ref(), &plain).await;
        let _ = std::fs::remove_dir_all(&plain);
        assert_eq!((seen.sight, seen.diff.is_none()), (Sight::None, true));
    }

    #[tokio::test]
    async fn with_too_many_unknown_files_there_may_be_more() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "one\n");
        let before = repo.snapshot().await;
        repo.write("a.txt", "two\n");
        std::fs::create_dir(repo.0.join("many")).unwrap();
        for file in 0..=MAX_UNTRACKED_FILES {
            std::fs::write(repo.0.join("many").join(file.to_string()), "").unwrap();
        }
        let work = before.look(&repo.0).await;
        assert_eq!(work.sight, Sight::Partly);
        assert_eq!(seen(&work.diff.unwrap()), names(&[("a.txt", 1, 1)]));
    }

    #[tokio::test]
    async fn a_file_of_half_a_megabyte_is_seen() {
        let Some(repo) = Repo::new() else { return };
        let text = numbered(50_000);
        assert!(text.len() > 512 * 1024);
        repo.old_commit("large.txt", "small\n");
        repo.write("large.txt", &text);
        let before = repo.snapshot().await;
        repo.write("large.txt", &(text.clone() + "by the agent\n"));
        repo.write("new.txt", &text);
        let expected = names(&[("large.txt", 1, 0), ("new.txt", 50_000, 0)]);
        assert_eq!(repo.work_since(&before).await, expected);
    }

    #[tokio::test]
    async fn what_does_not_fit_is_not_kept() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "one\n");
        let large = "x".repeat(1024 * 1024 - 1) + "\n";
        for file in 0..20 {
            repo.write(&format!("large-{file:02}.txt"), &large);
        }
        let before = repo.snapshot().await;
        assert_eq!(before.kept.files.len(), 16);
        let kept = before.kept.files.values().flatten();
        assert!(kept.map(String::len).sum::<usize>() <= MAX_KEPT_BYTES);
    }

    #[tokio::test]
    async fn changes_from_before_the_answer_are_marked() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", &numbered(20));
        repo.old_commit("clean.txt", &numbered(20));
        repo.write("a.txt", &(numbered(20) + "by the person\n"));
        repo.write("own.txt", "by the person\n");
        let mut before = repo.snapshot().await;
        repo.write("a.txt", &(numbered(20) + "by the person\nby the agent\n"));
        repo.write("own.txt", "by the person\nby the agent\n");
        repo.write("clean.txt", &(numbered(20) + "by the agent\n"));
        let older = |work: &RealGitDiff| -> Vec<bool> {
            work.files.iter().map(|file| file.has_older).collect()
        };
        let work = before.changes_since(&repo.0).await.unwrap();
        let expected = names(&[("a.txt", 1, 0), ("clean.txt", 1, 0), ("own.txt", 1, 0)]);
        assert_eq!((seen(&work), older(&work)), (expected, vec![false; 3]));
        // They had no room.
        before.kept.files.clear();
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(older(&work), [true, false, true]);
        assert_eq!(work.files[2].kind, FileKind::Changed);
        // As on another computer, where only git was asked.
        before.base = None;
        let mut now = WorkingTreeSnapshot::take_against(&repo.0, None)
            .await
            .unwrap();
        let expected = [
            ("a.txt", FileKind::Changed, true),
            ("clean.txt", FileKind::Changed, false),
            ("own.txt", FileKind::Changed, true),
        ];
        assert_eq!(told_there(&repo, &before, &mut now), expected);
    }

    /// What is said of a folder on another computer, with this one in its place.
    fn told_there(
        repo: &Repo,
        before: &WorkingTreeSnapshot,
        now: &mut WorkingTreeSnapshot,
    ) -> Vec<(&'static str, FileKind, bool)> {
        let folder = repo.0.join(&before.kept.place.folder);
        let new = before.compared_there(now).new.into_iter();
        let texts = new.map(|(path, _)| {
            let text = std::fs::read_to_string(folder.join(path)).unwrap();
            (path.to_string(), text)
        });
        let texts = texts.collect();
        now.there.gone = before.maybe_gone(now).into_iter().collect();
        now.there.gone.retain(|path| !folder.join(path).exists());
        let files = before.files_until(now, &texts);
        let files = files.into_iter();
        let files = files.map(|file| (&*file.path.leak(), file.kind, file.has_older));
        files.collect()
    }

    #[tokio::test]
    async fn work_that_was_thrown_away_is_named() {
        let Some(repo) = Repo::new() else { return };
        std::fs::write(repo.0.join("p.png"), b"\0one").unwrap();
        repo.old_commit("a.txt", "one\n");
        repo.write("a.txt", "one\nby the person\n");
        std::fs::write(repo.0.join("p.png"), b"\0by the person").unwrap();
        repo.write("own.txt", "by the person\n");
        let mut before = repo.snapshot().await;
        repo.git(&["checkout", "--", "."]);
        std::fs::remove_file(repo.0.join("own.txt")).unwrap();
        let work = before.changes_since(&repo.0).await.unwrap();
        let expected = names(&[("a.txt", 0, 1), ("own.txt", 0, 1), ("p.png", 0, 0)]);
        assert_eq!(seen(&work), expected);
        let picture = &work.files[2];
        assert_eq!(
            (picture.text.trim_end(), picture.has_older),
            (CHANGED_UNSEEN, true)
        );
        before.kept.files.clear();
        let mut now = repo.snapshot().await;
        let expected = [
            ("a.txt", FileKind::Changed, true),
            ("p.png", FileKind::Changed, true),
            ("own.txt", FileKind::Deleted, false),
        ];
        assert_eq!(told_there(&repo, &before, &mut now), expected);
    }

    #[tokio::test]
    async fn files_there_are_named_from_the_project() {
        let Some(repo) = Repo::new() else { return };
        repo.write("docs/a.md", "one\n");
        repo.write("app/.gitignore", "x\n");
        repo.write("app/.env", "by the person\n");
        repo.write("app/own.txt", "by the person\n");
        repo.old_commit("app/a.rs", "one\n");
        repo.git(&["rm", "-q", "--cached", "app/own.txt", "app/.env"]);
        repo.write("app/.gitignore", ".env\n");
        assert!(git_at(&repo.0, &["commit", "-qam", "x"], Repo::OLD));
        let app = repo.0.join("app");
        let before = WorkingTreeSnapshot::take(&app).await.unwrap();
        repo.write("docs/a.md", "two\n");
        repo.write("app/a.rs", "two\n");
        repo.write("app/new.rs", "new\n");
        repo.write("app/own.txt", "by the agent\n");
        let mut now = WorkingTreeSnapshot::take(&app).await.unwrap();
        let mut expected = vec![
            ("a.rs", FileKind::Changed, false),
            ("../docs/a.md", FileKind::Changed, false),
            ("new.rs", FileKind::New, false),
            ("own.txt", FileKind::Changed, true),
        ];
        assert_eq!(told_there(&repo, &before, &mut now), expected);
        // With other rules, git names what it left out before. That is no work of the turn.
        repo.write("app/.gitignore", "y\n");
        let mut now = WorkingTreeSnapshot::take(&app).await.unwrap();
        now.there.changed_at = HashMap::from([(".env".to_string(), 0)]);
        expected.insert(0, (".gitignore", FileKind::Changed, false));
        assert_eq!(told_there(&repo, &before, &mut now), expected);
    }

    #[tokio::test]
    async fn other_line_ends_are_named() {
        let Some(repo) = Repo::new() else { return };
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.old_commit("dos.txt", "one\r\ntwo\r\n");
        repo.old_commit("open.txt", "one\ntwo");
        let before = repo.snapshot().await;
        repo.write("dos.txt", "one\ntwo\n");
        repo.write("open.txt", "one\ntwo\n");
        let work = before.changes_since(&repo.0).await.unwrap();
        let notes: Vec<_> = work.files.iter().map(|file| file.text.trim_end()).collect();
        assert_eq!(notes, [SAME_LINES; 2]);
    }

    #[tokio::test]
    async fn what_lay_there_is_not_new_because_it_is_committed() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "one\n");
        std::fs::write(repo.0.join("p.png"), b"\0one").unwrap();
        repo.git(&["add", "p.png"]);
        repo.write("own.txt", "by the person\n");
        let mut before = repo.snapshot().await;
        before.kept.files.clear();
        std::fs::write(repo.0.join("p.png"), b"\0by the agent").unwrap();
        repo.write("own.txt", "by the person\nby the agent\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "all"]);
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(work.file_path, "own.txt, p.png");
        for file in &work.files {
            assert_eq!((file.kind, file.has_older), (FileKind::Changed, true));
            assert!(file.texts.is_none());
        }
        assert_eq!(work.files[1].text.trim_end(), CHANGED_UNSEEN);
    }

    #[tokio::test]
    async fn what_git_only_forgets_is_not_called_deleted() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "one\n");
        let lib = Repo(repo.0.join("lib"));
        std::fs::create_dir_all(&lib.0).unwrap();
        lib.git(&["init", "-q", "-b", "main"]);
        lib.old_commit("lib.txt", "one\n");
        repo.old_commit("b.txt", "one\n");
        // Staged, and its bytes are not kept.
        std::fs::write(repo.0.join("p.png"), b"\0one").unwrap();
        repo.git(&["add", "p.png"]);
        let before = repo.snapshot().await;
        repo.write(".gitignore", "p.png\n");
        repo.git(&["rm", "-q", "--cached", "p.png", "a.txt", "lib"]);
        let work = names(&[(".gitignore", 1, 0)]);
        assert_eq!(repo.work_since(&before).await, work);
        // And one that it knows again is not changed.
        repo.git(&["commit", "-qm", "rules"]);
        std::fs::write(repo.0.join("q.png"), b"\0one").unwrap();
        repo.git(&["add", "q.png"]);
        repo.git(&["commit", "-qm", "picture"]);
        repo.git(&["rm", "-q", "--cached", "q.png"]);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let before = repo.snapshot().await;
        repo.git(&["reset", "-q"]);
        assert_eq!(repo.work_since(&before).await, names(&[]));
        std::fs::write(repo.0.join("q.png"), b"\0two").unwrap();
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(work.file_path, "q.png");
    }

    #[tokio::test]
    async fn an_older_folder_that_is_moved_here_is_new() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit(".gitignore", "*.log\n");
        repo.write("debug.log", "of the person\n");
        let old = Repo::new().unwrap();
        old.write(".gitignore", "dist/\n");
        old.write("src/main.js", "one\n");
        tokio::time::sleep(Duration::from_millis(30)).await;
        let before = repo.snapshot().await;
        for name in [".gitignore", "src"] {
            let here = repo.0.join("app").join(name);
            std::fs::create_dir_all(here.parent().unwrap()).unwrap();
            std::fs::rename(old.0.join(name), here).unwrap();
        }
        repo.write(".gitignore", "*.tmp\n");
        let moved = [("app/.gitignore", 1, 0), ("app/src/main.js", 1, 0)];
        let expected = [&[(".gitignore", 1, 1)][..], &moved].concat();
        assert_eq!(repo.work_since(&before).await, names(&expected));
        repo.git(&["add", "-A"]);
        assert_eq!(repo.work_since(&before).await, names(&expected));
    }

    #[tokio::test]
    async fn a_picture_that_is_moved_beside_ignored_files_is_new() {
        let Some(repo) = Repo::new() else { return };
        repo.write(".gitignore", "*.log\n");
        std::fs::write(repo.0.join("p.png"), b"\0one").unwrap();
        repo.old_commit("a.txt", "one\n");
        repo.write("docs/x.log", "of the person\n");
        tokio::time::sleep(Duration::from_millis(30)).await;
        let before = repo.snapshot().await;
        std::fs::rename(repo.0.join("p.png"), repo.0.join("docs/p.png")).unwrap();
        let expected = names(&[("docs/p.png", 0, 0), ("p.png", 0, 0)]);
        assert_eq!(repo.work_since(&before).await, expected);
        repo.git(&["add", "-A"]);
        assert_eq!(repo.work_since(&before).await, expected);
    }

    #[tokio::test]
    async fn the_files_of_a_repository_that_is_taken_in_are_not_new() {
        for is_known in [false, true] {
            let Some(repo) = Repo::new() else { return };
            repo.old_commit("a.txt", "one\n");
            let web = Repo(repo.0.join("web"));
            std::fs::create_dir_all(&web.0).unwrap();
            web.git(&["init", "-q", "-b", "main"]);
            web.old_commit("old.js", "one\n");
            if is_known {
                repo.old_commit("b.txt", "one\n");
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            let before = repo.snapshot().await;
            std::fs::rename(web.0.join(".git"), repo.0.join(".git/web")).unwrap();
            if is_known {
                repo.git(&["rm", "-q", "--cached", "web"]);
            }
            repo.write("web/new.js", "one\n");
            let expected = names(&[("web/new.js", 1, 0)]);
            assert_eq!(repo.work_since(&before).await, expected, "{is_known}");
            repo.git(&["add", "-A"]);
            assert_eq!(repo.work_since(&before).await, expected, "{is_known}");
        }
    }

    #[tokio::test]
    async fn a_link_from_an_earlier_answer_is_not_told_again() {
        let Some(repo) = Repo::new() else { return };
        // So a plain file counts as a link, also where there are none.
        repo.git(&["config", "core.symlinks", "false"]);
        repo.old_commit("a.txt", "one\ntwo\n");
        let before = repo.snapshot().await;
        std::fs::write(repo.0.join("a.txt"), b"\0b.txt").unwrap();
        let link = std::process::Command::new("git")
            .args(["hash-object", "-w", "a.txt"])
            .current_dir(&repo.0)
            .output()
            .unwrap();
        let link = String::from_utf8(link.stdout).unwrap();
        let link = format!("120000,{},a.txt", link.trim());
        repo.git(&["update-index", "--cacheinfo", &link]);
        let work = before.changes_since(&repo.0).await.unwrap();
        let kinds = |work: &RealGitDiff| -> Vec<FileKind> {
            work.files.iter().map(|file| file.kind).collect()
        };
        assert_eq!(kinds(&work), [FileKind::Changed]);

        let before = repo.snapshot().await;
        assert_eq!(sections_of(&before.tracked).len(), 2, "{}", before.tracked);
        assert!(before.changes_since(&repo.0).await.is_none());
        let now = repo.snapshot().await;
        assert!(before.compared_there(&now).sections.is_empty());
        std::fs::remove_file(repo.0.join("a.txt")).unwrap();
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(kinds(&work), [FileKind::Deleted]);
    }

    #[test]
    fn a_file_that_became_a_link_is_one_change() {
        let part = |kind, text: &str| {
            let mut file = FileChange::new("a.txt", false);
            (file.kind, file.text) = (kind, text.to_string());
            match kind {
                FileKind::New => file.additions = 1,
                _ => file.deletions = 2,
            }
            file
        };
        let mut files = Vec::new();
        push_part(&mut files, part(FileKind::Deleted, "-one\n-two\n"));
        push_part(&mut files, part(FileKind::New, "+b.txt\n"));
        assert_eq!(files.len(), 1);
        let file = &files[0];
        assert_eq!(
            (file.kind, file.additions, file.deletions),
            (FileKind::Changed, 1, 2)
        );
        assert_eq!(file.text, "-one\n-two\n+b.txt\n");
        let mut files = Vec::new();
        push_part(&mut files, part(FileKind::Deleted, "-one\n-two\n"));
        let mut link = part(FileKind::New, "+b.txt\n");
        link.was_there();
        push_part(&mut files, link);
        assert_eq!(files.len(), 1, "with changes from before the turn");
    }

    #[tokio::test]
    async fn a_new_repository_in_the_folder_is_named() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.txt", "one\n");
        let inner = |name: &str| {
            let folder = repo.0.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            assert!(git_at(&folder, &["init", "-q"], None));
            std::fs::write(folder.join("b.txt"), "one\n").unwrap();
        };
        inner("old");
        let before = repo.snapshot().await;
        inner("new");
        std::fs::write(repo.0.join("old/c.txt"), "two\n").unwrap();
        let work = before.changes_since(&repo.0).await.unwrap();
        assert_eq!(work.file_path, "new/");
        assert_eq!(work.files[0].text.trim_end(), NEW_UNSEEN);
        assert_eq!(repo.work_since(&repo.snapshot().await).await, names(&[]));
    }

    #[tokio::test]
    async fn what_was_there_is_known_byte_for_byte() {
        let Some(repo) = Repo::new() else { return };
        let old = "one\r\ntwo\r\n";
        repo.old_commit("a.txt", "one\n");
        repo.git(&["checkout", "-qb", "theirs"]);
        repo.old_commit("a.txt", "zero\none\n");
        repo.git(&["checkout", "-q", "main"]);
        repo.write("dirty.txt", old);
        let before = repo.snapshot().await;
        repo.write("dirty.txt", "one\r\n2\r\n");
        repo.write("new.txt", "new\r\n");
        let work = before.changes_since(&repo.0).await.unwrap();
        let file = |work: &RealGitDiff, path: &str| {
            let file = work.files.iter().find(|file| file.path == path).unwrap();
            let texts = file.texts.as_deref().unwrap();
            (file.is_exact, texts.before.clone(), texts.after.clone())
        };
        let text = |text: &str| Some(text.to_string());
        assert_eq!(
            file(&work, "dirty.txt"),
            (true, text(old), text("one\r\n2\r\n"))
        );
        assert_eq!(file(&work, "new.txt"), (true, None, text("new\r\n")));

        // What others did to it meanwhile is not in the text from before.
        repo.write("a.txt", "one\nby the person\n");
        let before = repo.snapshot().await;
        repo.git(&["commit", "-qam", "own"]);
        repo.git(&["merge", "-q", "--no-edit", "theirs"]);
        repo.write("a.txt", "zero\none\nby the person\nby the agent\n");
        let work = before.changes_since(&repo.0).await.unwrap();
        let a = file(&work, "a.txt");
        assert_eq!((a.0, a.1), (false, text("zero\none\nby the person\n")));
    }

    #[tokio::test]
    async fn a_file_that_git_left_out_before_may_be_older() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit(".gitignore", "local.env\n");
        repo.write("local.env", "NAME=value\n");
        let before = repo.snapshot().await;
        repo.write(".gitignore", "*.log\n");
        repo.write("local.env", "NAME=other\n");
        repo.write("new.txt", "new\n");
        let work = before.changes_since(&repo.0).await.unwrap();
        let is_exact = |path: &str| {
            work.files
                .iter()
                .find(|file| file.path == path)
                .unwrap()
                .is_exact
        };
        assert_eq!(["local.env", "new.txt"].map(is_exact), [false, true]);
    }

    #[tokio::test]
    async fn a_new_file_is_called_new_only_when_it_cannot_be_older() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("app/a.txt", "a\n");
        repo.write("docs/notes.md", "by the person\n");
        let app = repo.0.join("app");
        let before = WorkingTreeSnapshot::take(&app).await.unwrap();
        repo.write("app/new.txt", "new\n");
        repo.write("docs/notes.md", "by the agent\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "all"]);
        let work = before.changes_since(&app).await.unwrap();
        let exact = |work: &RealGitDiff| -> Vec<(String, bool)> {
            let files = work.files.iter();
            files
                .map(|file| (file.path.clone(), file.is_exact))
                .collect()
        };
        let named = |name: &str, is_exact| (name.to_string(), is_exact);
        let expected = [named("../docs/notes.md", false), named("new.txt", true)];
        assert_eq!(exact(&work), expected);

        // A text that was not kept may have gone into one of the new files.
        repo.write("app/own.md", "by the person\n");
        let mut before = WorkingTreeSnapshot::take(&app).await.unwrap();
        before.kept.files.clear();
        std::fs::rename(app.join("own.md"), app.join("moved.md")).unwrap();
        let work = before.changes_since(&app).await.unwrap();
        assert!(exact(&work).contains(&named("moved.md", false)), "{work:?}");
    }

    #[tokio::test]
    async fn a_program_left_running_does_not_hold_back_the_answer() {
        let mut cmd;
        if cfg!(windows) {
            cmd = Command::new("cmd");
            cmd.args(["/d", "/c", "echo answer& start /b ping -n 25 127.0.0.1"]);
        } else {
            cmd = Command::new("sh");
            cmd.args(["-c", "echo answer; sleep 25 &"]);
        }
        let started = Instant::now();
        let out = run_cli_with_timeout(cmd, None, Duration::from_secs(60), "the test CLI")
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("answer"));
        let took = started.elapsed();
        assert!(
            took >= CLI_OUTPUT_GRACE,
            "the output was not held open: {took:?}"
        );
        assert!(took < Duration::from_secs(18), "{took:?}");
    }

    /// Stop must end the real agent, not only the `.cmd` launcher in front of it.
    #[cfg(windows)]
    #[tokio::test]
    async fn stopping_a_turn_ends_what_the_launcher_started() {
        let dir = std::env::temp_dir().join(format!("mirk-tree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("agent.cmd");
        // The launcher waits for one program and then starts a second one, which writes a file
        // after about thirty seconds. Stopping the first must not let the second one through.
        std::fs::write(
            &script,
            "@echo off\r\necho x > started.txt\r\nping -n 30 127.0.0.1 >nul\r\ncmd /c \"ping -n 31 127.0.0.1 >nul & echo x > survived.txt\"\r\n",
        )
        .unwrap();
        let mut cmd = cli_command(&script, &[]).unwrap();
        cmd.current_dir(&dir);
        let turn = tokio::spawn(run_cli_with_timeout(
            cmd,
            None,
            Duration::from_secs(60),
            "test agent",
        ));
        for _ in 0..200 {
            if dir.join("started.txt").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(dir.join("started.txt").exists());
        tokio::time::sleep(Duration::from_millis(400)).await;
        turn.abort();
        let _ = turn.await;
        tokio::time::sleep(Duration::from_secs(36)).await;
        assert!(!dir.join("survived.txt").exists(), "the agent kept running");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
