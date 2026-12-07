use crate::model_discovery::{
    credentials_from_env, discoverer_for, discovery_http_client_with, ollama_base_from_host,
    DiscoveredModel, DiscoveryErrorKind, DiscoveryOutcome, ModelDiscovery, ModelSource,
    OllamaDiscovery, ProviderCredentials, RunnableVia,
};
use anyhow::{Context, Result};
use mirk_core::{
    build_routing_profile, build_routing_profiles, embedded_benchlm_catalog, match_live_model,
    BenchLmModelProfile, EffortLevel, EngineId, LiveModelSpec, UNRATED_PRIOR,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::session_importer::redact_sensitive_text;

/// Official AI Company / Agent SDK providers supported by Mirk without API keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    Antigravity,
    ClaudeCode,
    OpenAiCodex,
    GoogleGemini,
    OllamaLocal,
}

impl ProviderId {
    pub const ALL: [Self; 5] = [
        Self::Antigravity,
        Self::ClaudeCode,
        Self::OpenAiCodex,
        Self::GoogleGemini,
        Self::OllamaLocal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude_code",
            Self::OpenAiCodex => "openai_codex",
            Self::GoogleGemini => "google_gemini",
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
            Self::OllamaLocal => "Ollama",
        }
    }

    pub fn sdk_label(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity (AGY Desktop & Local SDK)",
            Self::ClaudeCode => "Claude Code SDK (@anthropic-ai/claude-code)",
            Self::OpenAiCodex => "OpenAI Codex SDK (@openai/codex · ChatGPT OAuth)",
            Self::GoogleGemini => "Google Gemini SDK (@google/gemini-cli · Google OAuth)",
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
            Self::OllamaLocal => &[],
        }
    }

    /// Reverse of [`Self::history_sources`].
    pub fn for_history_source(source_agent: &str) -> Option<Self> {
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
                    level != EffortLevel::Max || self.api_model_id.contains("opus")
                }
                ProviderId::OllamaLocal => is_gpt_oss(&self.api_model_id) && level != EffortLevel::Max,
                ProviderId::GoogleGemini | ProviderId::Antigravity => false,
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
        !self.deprecated && !self.snapshot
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
                ProviderId::ClaudeCode | ProviderId::OpenAiCodex => m.supports_thinking == Some(true),
                ProviderId::OllamaLocal => is_gpt_oss(&m.api_model_id),
                // Gemini's headless CLI exposes no per-turn effort option. Model-level
                // thinking support alone does not make it controllable from this CLI.
                ProviderId::GoogleGemini | ProviderId::Antigravity => false,
            },
            source: m.source,
            runnable_via: m.runnable_via,
            benchlm_match: None,
            deprecated: m.deprecated,
            snapshot: m.snapshot,
            stale: m.stale,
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
    /// An API key for this provider is present in the environment (the key itself is never
    /// exposed).
    #[serde(default)]
    pub has_api_key: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkActionOutcome {
    pub provider_id: ProviderId,
    pub action: String,
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RealGitDiff {
    pub file_path: String,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ProviderTurnOutput {
    pub content: String,
    pub provider_id: ProviderId,
    pub model_slug: String,
    pub model_name: String,
    pub git_diff: Option<RealGitDiff>,
    /// Provider-side conversation id (Claude Code `session_id`) so later turns can resume
    /// the same session and the session can be opened in the Claude desktop app.
    pub provider_session_id: Option<String>,
}

fn user_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn apply_no_window_std(cmd: &mut std::process::Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

fn apply_no_window_tokio(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

/// Finds an executable across `PATH` plus standard Windows (`%APPDATA%\npm`, `%LOCALAPPDATA%\Programs`)
/// and Unix (`~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`) SDK locations.
pub fn locate_sdk_binary(names: &[&str], extra_paths: &[PathBuf]) -> Option<PathBuf> {
    for p in extra_paths {
        if p.is_file() {
            return Some(p.clone());
        }
    }

    let home = user_home_dir();
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_os) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path_os));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        search_dirs.push(PathBuf::from(&appdata).join("npm"));
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(&local_appdata);
        search_dirs.push(base.join("Programs").join("Antigravity").join("bin"));
        search_dirs.push(base.join("Programs").join("Antigravity"));
        search_dirs.push(base.join("Programs").join("Ollama"));
        search_dirs.push(base.join("Programs").join("claude-code"));
        search_dirs.push(
            base.join("Programs")
                .join("OpenAI")
                .join("Codex")
                .join("bin"),
        );
    }
    search_dirs.push(home.join(".local").join("bin"));
    search_dirs.push(home.join(".claude").join("local"));
    search_dirs.push(home.join(".npm-global").join("bin"));
    search_dirs.push(PathBuf::from("/opt/homebrew/bin"));
    search_dirs.push(PathBuf::from("/usr/local/bin"));
    // Claude desktop app ships its own Claude Code build (used by its "Code" tab)
    if names.contains(&"claude") {
        if let Some(dir) = claude_desktop_bundled_cli_dir() {
            search_dirs.push(dir);
        }
    }

    for dir in search_dirs {
        for name in names {
            let direct = dir.join(name);
            if direct.is_file() {
                return Some(direct);
            }
            #[cfg(target_os = "windows")]
            for ext in ["cmd", "exe", "bat"] {
                let with_ext = dir.join(format!("{name}.{ext}"));
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

fn version_key(name: &str) -> Vec<u64> {
    name.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// Directory of the newest Claude Code build bundled inside the Claude desktop app
/// (`%APPDATA%\Claude\claude-code\<version>\claude.exe`,
/// macOS `~/Library/Application Support/Claude/claude-code/<version>/claude`).
fn claude_desktop_bundled_cli_dir() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(appdata).join("Claude").join("claude-code"));
    }
    roots.push(user_home_dir().join("Library/Application Support/Claude/claude-code"));
    for root in roots {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        let best = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("claude.exe").is_file() || p.join("claude").is_file())
            .max_by_key(|p| {
                version_key(
                    &p.file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default(),
                )
            });
        if best.is_some() {
            return best;
        }
    }
    None
}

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
    if let Some(appdata) = std::env::var_os("APPDATA") {
        start_menus.push(PathBuf::from(appdata).join("Microsoft/Windows/Start Menu/Programs"));
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        start_menus.push(PathBuf::from(pd).join("Microsoft/Windows/Start Menu/Programs"));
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
fn launch_desktop_path(p: &Path) -> bool {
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

fn display_path(p: &Path) -> String {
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

fn read_quick_version(bin: &Path, arg: &str) -> Option<String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg(arg);
    apply_no_window_std(&mut cmd);
    let out = probe_output_with_timeout(cmd, Duration::from_secs(4))?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .map(|s| s.trim().chars().take(48).collect::<String>())
        .filter(|s| !s.is_empty())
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
    static CACHE: OnceLock<Mutex<HashMap<ProviderId, (PathBuf, String, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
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
            let mut cmd = std::process::Command::new(path);
            let flag = if provider == ProviderId::ClaudeCode {
                "--effort"
            } else {
                cmd.arg("exec");
                "--config"
            };
            cmd.arg("--help");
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
        discovery_http_client_with(Duration::from_millis(400), Duration::from_millis(1500));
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
    let (found, info) = match discovered.get(&provider) {
        Some(o) => (
            o.models.clone(),
            Some(ProviderDiscoveryInfo::from_outcome(o)),
        ),
        None => {
            let offline = discoverer_for(provider, creds).offline_models(home);
            (offline, None)
        }
    };
    let mut specs = specs_from_discovered(provider, &found);
    apply_benchlm_scores(&mut specs, &embedded_benchlm_catalog());
    (specs, info)
}

/// Positive `claude auth status` results are cached briefly so the frequent provider probes
/// don't spawn the CLI every time (negative results are never cached, so 'Verify' right
/// after signing in sees the new state).
static CLAUDE_AUTH_CACHE: OnceLock<Mutex<Option<(Instant, PathBuf, String)>>> = OnceLock::new();

/// Runs `claude auth status` (JSON, exit code 0 = signed in) with a hard timeout.
/// Returns `None` when the CLI is too old to know the command or does not answer.
fn claude_auth_status_cli(bin: &Path) -> Option<(bool, String)> {
    let cache = CLAUDE_AUTH_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((at, cached_bin, detail)) = guard.as_ref() {
            if cached_bin == bin && at.elapsed() < Duration::from_secs(60) {
                return Some((true, detail.clone()));
            }
        }
    }

    let mut cmd = std::process::Command::new(bin);
    cmd.args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_no_window_std(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(80)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json: Option<Value> = serde_json::from_str(stdout.trim()).ok();
    let Some(val) = json else {
        // Not JSON: an old CLI that doesn't have `auth status`
        return None;
    };
    let method = val
        .get("authMethod")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let logged_in = out.status.success()
        && val.get("loggedIn").and_then(Value::as_bool).unwrap_or(true)
        && method != "none";
    if !logged_in {
        return Some((
            false,
            "Claude Code is installed but not signed in · click 'Sign in with SDK' and approve your Claude account in the browser".to_string(),
        ));
    }
    let who = ["email", "emailAddress", "account"]
        .iter()
        .find_map(|k| val.get(*k).and_then(Value::as_str))
        .map(ToString::to_string);
    let detail = match (who, method.as_str()) {
        (Some(w), _) => format!("Claude account connected ({w})"),
        (None, "claude.ai") => "Claude subscription account connected".to_string(),
        (None, "") => "Claude account connected".to_string(),
        (None, m) => format!("Claude Code signed in ({m})"),
    };
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), bin.to_path_buf(), detail.clone()));
    }
    Some((true, detail))
}

fn check_claude_auth(home: &Path, bin: Option<&Path>) -> (bool, String) {
    let creds = home.join(".claude").join(".credentials.json");
    if let Ok(raw) = std::fs::read_to_string(&creds) {
        if raw.contains("claudeAiOauth") || raw.contains("accessToken") {
            return (
                true,
                "Claude OAuth account connected (~/.claude/.credentials.json)".to_string(),
            );
        }
    }
    let claude_json = home.join(".claude.json");
    if let Ok(raw) = std::fs::read_to_string(&claude_json) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(acct) = val.get("oauthAccount") {
                let email = acct
                    .get("emailAddress")
                    .and_then(Value::as_str)
                    .unwrap_or("OAuth active");
                return (true, format!("Claude Code account connected ({email})"));
            }
        }
    }
    // macOS keeps the login in the keychain: ask the CLI itself
    if let Some(b) = bin {
        if let Some(res) = claude_auth_status_cli(b) {
            return res;
        }
    }
    // Old CLI without `auth status`: existing local transcripts imply an earlier sign-in
    let projects = home.join(".claude").join("projects");
    if bin.is_some()
        && projects.is_dir()
        && std::fs::read_dir(&projects)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false)
    {
        return (
            true,
            "Claude Code local session folder detected (~/.claude/projects)".to_string(),
        );
    }
    (
        false,
        "Waiting for Claude Code SDK sign-in (`claude auth login`)".to_string(),
    )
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

fn extract_first_email(text: &str) -> Option<String> {
    let bytes: Vec<char> = text.chars().collect();
    for (i, c) in bytes.iter().enumerate() {
        if *c != '@' {
            continue;
        }
        let is_part = |ch: char| ch.is_ascii_alphanumeric() || "._%+-".contains(ch);
        let mut s = i;
        while s > 0 && is_part(bytes[s - 1]) {
            s -= 1;
        }
        let mut e = i + 1;
        while e < bytes.len() && (bytes[e].is_ascii_alphanumeric() || ".-".contains(bytes[e])) {
            e += 1;
        }
        let local: String = bytes[s..i].iter().collect();
        let domain: String = bytes[i + 1..e].iter().collect();
        let domain = domain.trim_end_matches('.').to_string();
        if !local.is_empty() && domain.contains('.') {
            return Some(format!("{local}@{domain}"));
        }
    }
    None
}

/// Best-effort, read-only lookup of the signed-in Antigravity account e-mail from the app state DB.
fn antigravity_signed_in_email(home: &Path) -> Option<String> {
    let mut dbs = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dbs.push(PathBuf::from(appdata).join("Antigravity/User/globalStorage/state.vscdb"));
    }
    dbs.push(home.join("Library/Application Support/Antigravity/User/globalStorage/state.vscdb"));
    dbs.push(home.join(".config/Antigravity/User/globalStorage/state.vscdb"));
    for db in dbs.into_iter().filter(|p| p.is_file()) {
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT CAST(value AS TEXT) FROM ItemTable WHERE key LIKE '%authStatus%' OR key LIKE '%antigravityAuth%' LIMIT 8",
        ) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, Option<String>>(0)) else {
            continue;
        };
        for v in rows.flatten().flatten() {
            if let Some(email) = extract_first_email(&v) {
                return Some(email);
            }
        }
    }
    None
}

/// Returns `(installed, cli_bin, desktop_app, authenticated, detail)`.
fn check_antigravity_install_and_auth(
    home: &Path,
) -> (bool, Option<PathBuf>, Option<PathBuf>, bool, String) {
    let mut extra = Vec::new();
    if let Ok(custom) = std::env::var("MIRK_AGY_BIN") {
        extra.push(PathBuf::from(custom));
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local_appdata)
            .join("Programs")
            .join("Antigravity");
        extra.push(base.join("bin").join("agy.cmd"));
        extra.push(base.join("bin").join("antigravity.cmd"));
    }
    extra.push(PathBuf::from(
        "/Applications/Antigravity.app/Contents/Resources/app/bin/agy",
    ));

    let bin = locate_sdk_binary(&["agy", "antigravity"], &extra).filter(|b| {
        // `Antigravity.exe` is the GUI app, not the CLI
        b.file_name()
            .map(|n| !n.to_string_lossy().eq_ignore_ascii_case("antigravity.exe"))
            .unwrap_or(true)
    });
    let app = antigravity_desktop_app();

    // Check real local Antigravity user data directories (skipping cloud VM token mount)
    let is_cloud_devbox = Path::new("/opt/antigravity/tokens").exists();
    let appdata_ag = std::env::var_os("APPDATA")
        .map(|a| PathBuf::from(a).join("Antigravity"))
        .unwrap_or_default();
    let mac_ag = home.join("Library/Application Support/Antigravity");
    let linux_ag = home.join(".config/Antigravity");
    let dot_gemini_ag = home.join(".gemini").join("antigravity");
    let dot_jetski = home.join(".gemini").join("jetski");

    let has_user_state = (!appdata_ag.as_os_str().is_empty() && appdata_ag.is_dir())
        || mac_ag.is_dir()
        || linux_ag.is_dir()
        || dot_gemini_ag.is_dir()
        || (!is_cloud_devbox && dot_jetski.is_dir());

    let installed = bin.is_some() || app.is_some() || has_user_state;
    if !installed {
        return (
            false,
            None,
            None,
            false,
            "Antigravity desktop app or AGY CLI not found".to_string(),
        );
    }

    // Antigravity executes via its local authenticated CLI (`agy` / `gemini` / `claude`) or desktop session
    let authenticated = has_user_state || bin.is_some();
    let email = antigravity_signed_in_email(home);
    let detail = match (&email, has_user_state, app.is_some()) {
        (Some(e), _, _) => format!("Antigravity account connected ({e})"),
        (None, true, _) => "Antigravity local workspace and session detected".to_string(),
        (None, false, true) => "Antigravity app detected · open it once and sign in".to_string(),
        _ => "AGY CLI detected".to_string(),
    };
    (installed, bin, app, authenticated, detail)
}

fn check_codex_auth(home: &Path) -> (bool, String) {
    let auth_json = std::env::var_os("CODEX_HOME")
        .map(|d| PathBuf::from(d).join("auth.json"))
        .unwrap_or_else(|| home.join(".codex").join("auth.json"));
    if let Ok(raw) = std::fs::read_to_string(&auth_json) {
        if raw.contains("tokens") || raw.contains("access_token") || raw.len() > 20 {
            return (
                true,
                "ChatGPT OAuth session connected (~/.codex/auth.json)".to_string(),
            );
        }
    }
    (
        false,
        "Waiting for ChatGPT OAuth sign-in (`codex login`)".to_string(),
    )
}

fn check_gemini_auth(home: &Path) -> (bool, String) {
    let oauth_creds = home.join(".gemini").join("oauth_creds.json");
    if let Ok(raw) = std::fs::read_to_string(&oauth_creds) {
        if raw.contains("refresh_token") || raw.contains("access_token") {
            return (
                true,
                "Google OAuth session connected (~/.gemini/oauth_creds.json)".to_string(),
            );
        }
    }
    let accts = home.join(".gemini").join("google_accounts.json");
    if let Ok(raw) = std::fs::read_to_string(&accts) {
        if raw.contains('@') {
            return (true, "Google account connected (~/.gemini)".to_string());
        }
    }
    (
        false,
        "Waiting for Google OAuth sign-in (first `gemini` run)".to_string(),
    )
}

/// Probes all 5 official Company SDKs on the host machine in real time without API keys.
/// `saved_prefs` maps `provider_id -> enabled` if the user explicitly toggled a provider in SQLite.
pub async fn probe_all_providers(
    saved_prefs: &std::collections::HashMap<String, bool>,
) -> Vec<ProviderProbeReport> {
    probe_all_providers_with_discovery(saved_prefs, &HashMap::new()).await
}

/// Like [`probe_all_providers`], but model lists come from `discovered` (see
/// `model_discovery::DiscoveryService`). A provider missing from the map gets its offline
/// list (CLI cache / aliases / static fallback); Ollama then falls back to a quick local probe.
/// Authentication status is still read from the CLIs' own files; API keys are only checked for
/// presence (`has_api_key`).
pub async fn probe_all_providers_with_discovery(
    saved_prefs: &std::collections::HashMap<String, bool>,
    discovered: &HashMap<ProviderId, DiscoveryOutcome>,
) -> Vec<ProviderProbeReport> {
    let home = user_home_dir();
    let creds = credentials_from_env();
    let mut reports = Vec::with_capacity(5);

    // 1. Antigravity
    {
        let (installed, bin, app, authenticated, detail) =
            check_antigravity_install_and_auth(&home);
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::Antigravity.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        let (ag_models, ag_info) = models_for(ProviderId::Antigravity, discovered, &creds, &home);
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::Antigravity,
            company_name: ProviderId::Antigravity.company_name().to_string(),
            sdk_label: ProviderId::Antigravity.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: quick_version_async(bin.clone()).await,
            auth_detail: detail,
            install_hint: "Install Antigravity Desktop / AGY CLI".to_string(),
            login_hint: "Open the Antigravity app and sign in with your Google account".to_string(),
            models: ag_models,
            desktop_app: app.as_deref().map(display_path),
            discovery: ag_info,
            has_api_key: false,
        });
    }

    // 2. Claude Code SDK
    {
        let mut extra = Vec::new();
        if let Ok(c) = std::env::var("MIRK_CLAUDE_BIN") {
            extra.push(PathBuf::from(c));
        }
        let bin = locate_sdk_binary(&["claude"], &extra);
        let mut app_extra = Vec::new();
        if let Some(la) = std::env::var_os("LOCALAPPDATA") {
            app_extra.push(PathBuf::from(la).join("AnthropicClaude").join("claude.exe"));
        }
        let desktop_app = detect_desktop_app(&["Claude"], &app_extra);
        let installed = bin.is_some();
        let (mut authenticated, mut detail) = if installed {
            let (home_c, bin_c) = (home.clone(), bin.clone());
            tokio::task::spawn_blocking(move || check_claude_auth(&home_c, bin_c.as_deref()))
                .await
                .unwrap_or_else(|_| (false, "Claude Code probe failed".to_string()))
        } else if desktop_app.is_some() {
            (
                false,
                "Claude desktop app detected · click 'Install Claude Code' so Mirk can chat with your Claude account (official installer, no Node.js needed)"
                    .to_string(),
            )
        } else {
            (
                false,
                "Claude Code is not installed yet · click 'Install Claude Code' (official installer, no Node.js needed)"
                    .to_string(),
            )
        };
        // Custom override scripts in tests (`MIRK_CLAUDE_BIN`) are immediately executable
        if std::env::var_os("MIRK_CLAUDE_BIN").is_some() && installed {
            authenticated = true;
            detail = "MIRK_CLAUDE_BIN local SDK bridge ready".to_string();
        }
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::ClaudeCode.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        let (mut cl_models, cl_info) = models_for(ProviderId::ClaudeCode, discovered, &creds, &home);
        let version = quick_version_async(bin.clone()).await;
        if ready {
            detect_effort_flag(ProviderId::ClaudeCode, bin.as_deref(), version.as_deref(), &mut cl_models).await;
        }
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::ClaudeCode,
            company_name: ProviderId::ClaudeCode.company_name().to_string(),
            sdk_label: ProviderId::ClaudeCode.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version,
            auth_detail: detail,
            install_hint: "Official installer: claude.ai/install (no Node.js needed)".to_string(),
            login_hint: "claude auth login (browser OAuth · no API key needed)".to_string(),
            models: cl_models,
            desktop_app: desktop_app.as_deref().map(display_path),
            discovery: cl_info,
            has_api_key: creds.has_api_key(ProviderId::ClaudeCode),
        });
    }

    // 3. OpenAI Codex SDK
    {
        let mut extra = Vec::new();
        if let Ok(c) = std::env::var("MIRK_CODEX_BIN") {
            extra.push(PathBuf::from(c));
        }
        let bin = locate_sdk_binary(&["codex"], &extra);
        let desktop_app = detect_desktop_app(&["Codex", "OpenAI Codex"], &[]);
        let installed = bin.is_some();
        let (mut authenticated, mut detail) = if installed {
            check_codex_auth(&home)
        } else if desktop_app.is_some() {
            (
                false,
                "Codex desktop app detected · Mirk needs the Codex CLI to run it (`npm i -g @openai/codex`)"
                    .to_string(),
            )
        } else {
            (
                false,
                "OpenAI Codex SDK is not installed yet (`npm i -g @openai/codex`)".to_string(),
            )
        };
        if std::env::var_os("MIRK_CODEX_BIN").is_some() && installed {
            authenticated = true;
            detail = "MIRK_CODEX_BIN local SDK bridge ready".to_string();
        }
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::OpenAiCodex.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        let (mut cx_models, cx_info) = models_for(ProviderId::OpenAiCodex, discovered, &creds, &home);
        let version = quick_version_async(bin.clone()).await;
        if ready {
            detect_effort_flag(ProviderId::OpenAiCodex, bin.as_deref(), version.as_deref(), &mut cx_models).await;
        }
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::OpenAiCodex,
            company_name: ProviderId::OpenAiCodex.company_name().to_string(),
            sdk_label: ProviderId::OpenAiCodex.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version,
            auth_detail: detail,
            install_hint: "npm install -g @openai/codex".to_string(),
            login_hint: "codex login (ChatGPT account OAuth · no API key needed)".to_string(),
            models: cx_models,
            desktop_app: desktop_app.as_deref().map(display_path),
            discovery: cx_info,
            has_api_key: creds.has_api_key(ProviderId::OpenAiCodex),
        });
    }

    // 4. Google Gemini SDK
    {
        let mut extra = Vec::new();
        if let Ok(c) = std::env::var("MIRK_GEMINI_BIN") {
            extra.push(PathBuf::from(c));
        }
        let bin = locate_sdk_binary(&["gemini"], &extra);
        let desktop_app = detect_desktop_app(&["Gemini", "Google Gemini"], &[]);
        let installed = bin.is_some();
        let (mut authenticated, mut detail) = if installed {
            check_gemini_auth(&home)
        } else if desktop_app.is_some() {
            (
                false,
                "Gemini Windows app detected · Mirk needs the Gemini CLI to run it (`npm i -g @google/gemini-cli`)"
                    .to_string(),
            )
        } else {
            (
                false,
                "Google Gemini CLI is not installed yet (`npm i -g @google/gemini-cli`)"
                    .to_string(),
            )
        };
        if std::env::var_os("MIRK_GEMINI_BIN").is_some() && installed {
            authenticated = true;
            detail = "MIRK_GEMINI_BIN local SDK bridge ready".to_string();
        }
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::GoogleGemini.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        let (gm_models, gm_info) = models_for(ProviderId::GoogleGemini, discovered, &creds, &home);
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::GoogleGemini,
            company_name: ProviderId::GoogleGemini.company_name().to_string(),
            sdk_label: ProviderId::GoogleGemini.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: quick_version_async(bin.clone()).await,
            auth_detail: detail,
            install_hint: "npm install -g @google/gemini-cli".to_string(),
            login_hint: "Sign in from the browser with Google OAuth".to_string(),
            models: gm_models,
            desktop_app: desktop_app.as_deref().map(display_path),
            discovery: gm_info,
            has_api_key: creds.has_api_key(ProviderId::GoogleGemini),
        });
    }

    // 5. Ollama Local Runtime
    {
        let mut extra = Vec::new();
        if let Ok(c) = std::env::var("MIRK_OLLAMA_BIN") {
            extra.push(PathBuf::from(c));
        }
        let bin = locate_sdk_binary(&["ollama"], &extra);
        let (daemon_alive, live_models, ol_info) = match discovered.get(&ProviderId::OllamaLocal) {
            Some(o) => {
                let (m, info) = models_for(ProviderId::OllamaLocal, discovered, &creds, &home);
                (o.error.is_none(), m, info)
            }
            None => {
                let (alive, m) = probe_ollama_models_quick().await;
                (alive, m, None)
            }
        };
        let installed = bin.is_some() || daemon_alive;
        let authenticated = daemon_alive && !live_models.is_empty();
        let detail = if authenticated {
            format!(
                "Ollama running · {} local models installed",
                live_models.len()
            )
        } else if daemon_alive {
            "Ollama is running but no models are downloaded yet (`ollama pull qwen2.5-coder:7b`)"
                .to_string()
        } else if installed {
            "Ollama is installed but the service is stopped (`ollama serve`)".to_string()
        } else {
            "Ollama is not installed (ollama.com)".to_string()
        };
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::OllamaLocal.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::OllamaLocal,
            company_name: ProviderId::OllamaLocal.company_name().to_string(),
            sdk_label: ProviderId::OllamaLocal.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: quick_version_async(bin.clone()).await,
            auth_detail: detail,
            install_hint: "winget install Ollama.Ollama".to_string(),
            login_hint: "ollama pull qwen2.5-coder:7b".to_string(),
            models: live_models,
            desktop_app: None,
            discovery: ol_info,
            has_api_key: false,
        });
    }

    reports
}

fn open_system_url(url: &str) {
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

/// Installs the official SDK / CLI for a provider (using `npm` or `winget` / official download).
pub async fn install_provider_sdk(provider: ProviderId) -> Result<SdkActionOutcome> {
    match provider {
        ProviderId::ClaudeCode | ProviderId::OpenAiCodex | ProviderId::GoogleGemini => {
            if provider == ProviderId::ClaudeCode {
                let native = install_claude_code_native().await;
                // Fall back to npm only when the native installer failed and Node.js exists
                if native.ok || locate_sdk_binary(&["npm"], &[]).is_none() {
                    return Ok(native);
                }
            }
            let pkg = match provider {
                ProviderId::ClaudeCode => "@anthropic-ai/claude-code",
                ProviderId::OpenAiCodex => "@openai/codex",
                ProviderId::GoogleGemini => "@google/gemini-cli",
                _ => unreachable!(),
            };

            let Some(npm_bin) = locate_sdk_binary(&["npm"], &[]) else {
                open_system_url("https://nodejs.org/en/download");
                return Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "install".to_string(),
                    ok: false,
                    message: format!(
                        "Installing `{pkg}` requires Node.js/npm. The official Node.js download page was opened; press 'Install SDK' again after installing it."
                    ),
                });
            };

            let mut cmd = Command::new(&npm_bin);
            cmd.args(["install", "-g", pkg])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            apply_no_window_tokio(&mut cmd);

            cmd.kill_on_drop(true);
            let out = tokio::time::timeout(Duration::from_secs(600), cmd.output())
                .await
                .map_err(|_| anyhow::anyhow!("npm install -g {pkg} timed out after 600s"))?
                .with_context(|| format!("Failed running npm install -g {pkg}"))?;
            if out.status.success() {
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "install".to_string(),
                    ok: true,
                    message: format!("`{pkg}` installed successfully. Now connect your account with 'Sign in with SDK'."),
                })
            } else {
                let err = String::from_utf8_lossy(&out.stderr);
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "install".to_string(),
                    ok: false,
                    message: format!(
                        "Install error: {}",
                        err.lines().take(3).collect::<Vec<_>>().join(" ")
                    ),
                })
            }
        }
        ProviderId::Antigravity => {
            open_system_url("https://antigravity.google/download");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "install".to_string(),
                ok: true,
                message: "The official Antigravity download page was opened in your browser. Click 'Verify' after installing.".to_string(),
            })
        }
        ProviderId::OllamaLocal => {
            open_system_url("https://ollama.com/download");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "install".to_string(),
                ok: true,
                message: "The official Ollama download page was opened in your browser. Click 'Verify' after installing.".to_string(),
            })
        }
    }
}

/// Runs Anthropic's official native Claude Code installer (`claude.ai/install`), which
/// does not need Node.js. Installs to `~/.local/bin/claude(.exe)`.
async fn install_claude_code_native() -> SdkActionOutcome {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("powershell.exe");
        c.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; irm https://claude.ai/install.ps1 | iex",
        ]);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = Command::new("bash");
        c.args(["-c", "curl -fsSL https://claude.ai/install.sh | bash"]);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_no_window_tokio(&mut cmd);

    let result = tokio::time::timeout(Duration::from_secs(600), cmd.output()).await;
    let outcome = |ok: bool, message: String| SdkActionOutcome {
        provider_id: ProviderId::ClaudeCode,
        action: "install".to_string(),
        ok,
        message,
    };
    if let Some(bin) = locate_sdk_binary(&["claude"], &[]) {
        return outcome(
            true,
            format!(
                "Claude Code installed ({}). Now click 'Sign in with SDK' and approve your Claude account in the browser.",
                display_path(&bin)
            ),
        );
    }
    match result {
        Ok(Ok(out)) => {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            );
            let tail: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            let tail = tail[tail.len().saturating_sub(3)..].join(" ");
            outcome(
                false,
                format!("The Claude Code installer did not finish: {}", tail.chars().take(300).collect::<String>()),
            )
        }
        Ok(Err(e)) => outcome(false, format!("Could not start the Claude Code installer: {e}")),
        Err(_) => outcome(
            false,
            "The Claude Code installer timed out (10 min). Check your internet connection and try again.".to_string(),
        ),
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
        let mut cmd = Command::new(&bin);
        cmd.args(["--desktop", "--resume", session_id])
            .current_dir(&dir)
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
fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Wall-clock limit for one non-interactive CLI chat turn.
const CLI_TURN_TIMEOUT: Duration = Duration::from_secs(600);

/// Model ids come from catalogs / user config and end up as CLI arguments: refuse anything that
/// could be parsed as a flag or split into several arguments.
fn ensure_safe_model_id(model_id: &str) -> Result<()> {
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

/// Runs `cmd` to completion with a hard time limit and an optional stdin payload.
/// The child is `kill_on_drop`, so a timeout (which drops the wait future) kills it.
async fn run_cli_with_timeout(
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
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(res) => res.with_context(|| format!("{what} did not finish")),
        Err(_) => anyhow::bail!(
            "{what} timed out after {}s and was stopped",
            timeout.as_secs()
        ),
    }
}

/// One non-interactive Claude Code turn (`claude -p`). The prompt goes through stdin, so
/// long histories never hit command-line length limits or `.cmd` argument parsing and
/// the text doesn't show up in process listings.
/// Returns `(reply_text, session_id, exit_success, stderr)`.
async fn run_claude_print(
    bin: &Path,
    dir: &Path,
    model_id: &str,
    prompt: &str,
    resume_id: Option<&str>,
    effort: Option<&str>,
) -> Result<(String, Option<String>, bool, String)> {
    ensure_safe_model_id(model_id)?;
    let mut cmd = Command::new(bin);
    cmd.args(["-p", "--model", model_id, "--output-format", "json"]);
    if let Some(level) = effort {
        cmd.args(["--effort", level]);
    }
    if let Some(id) = resume_id.filter(|id| is_safe_session_id(id)) {
        cmd.args(["--resume", id]);
    }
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

/// Launches the official interactive OAuth / SDK login flow for a provider (zero API keys!).
pub async fn launch_provider_sdk_login(provider: ProviderId) -> Result<SdkActionOutcome> {
    match provider {
        ProviderId::ClaudeCode => {
            let Some(bin) = locate_sdk_binary(&["claude"], &[]) else {
                return Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Install Claude Code first with 'Install Claude Code'.".to_string(),
                });
            };
            spawn_interactive_login_terminal(&bin, &["auth", "login"], "Claude Code sign-in");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "login".to_string(),
                ok: true,
                message: "Claude Code OAuth sign-in started. Approve your account in the window / browser that opened, then click 'Verify'.".to_string(),
            })
        }
        ProviderId::OpenAiCodex => {
            let Some(bin) = locate_sdk_binary(&["codex"], &[]) else {
                return Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Install the OpenAI Codex SDK first with 'Install SDK'.".to_string(),
                });
            };
            spawn_interactive_login_terminal(&bin, &["login"], "OpenAI Codex sign-in");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "login".to_string(),
                ok: true,
                message:
                    "ChatGPT OAuth sign-in started. Sign in in the browser, then click 'Verify'."
                        .to_string(),
            })
        }
        ProviderId::GoogleGemini => {
            let Some(bin) = locate_sdk_binary(&["gemini"], &[]) else {
                return Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Install the Gemini CLI first with 'Install SDK'.".to_string(),
                });
            };
            spawn_interactive_login_terminal(&bin, &[], "Google Gemini sign-in");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "login".to_string(),
                ok: true,
                message: "The Gemini CLI Google OAuth window opened. Sign in with your Google account, then click 'Verify'.".to_string(),
            })
        }
        ProviderId::Antigravity => {
            let (_, bin, app, authenticated, detail) =
                check_antigravity_install_and_auth(&user_home_dir());
            let launched_from = match (app.as_deref(), bin.as_deref()) {
                (Some(a), _) if launch_desktop_path(a) => Some(a.to_path_buf()),
                (_, Some(b)) if launch_desktop_path(b) => Some(b.to_path_buf()),
                _ => None,
            };
            if launched_from.is_some() {
                let status = if authenticated {
                    format!("Connection refreshed · {detail}.")
                } else {
                    "Sign in with your Google account in the app, then press 'Verify'.".to_string()
                };
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: true,
                    message: format!(
                        "Antigravity app opened (brought to front if already running). {status}"
                    ),
                })
            } else if authenticated {
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: true,
                    message: format!(
                        "Could not launch the Antigravity app, but the local session is valid · {detail}. Connection and chat history refreshed."
                    ),
                })
            } else {
                open_system_url("https://antigravity.google/download");
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Antigravity app not found; the official download page was opened."
                        .to_string(),
                })
            }
        }
        ProviderId::OllamaLocal => {
            if let Some(bin) = locate_sdk_binary(&["ollama"], &[]) {
                spawn_interactive_login_terminal(
                    &bin,
                    &["pull", "qwen2.5-coder:7b"],
                    "Ollama Model Indir",
                );
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: true,
                    message: "`ollama pull qwen2.5-coder:7b` started. Click 'Verify' when the download finishes.".to_string(),
                })
            } else {
                open_system_url("https://ollama.com/download");
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Install Ollama first.".to_string(),
                })
            }
        }
    }
}

fn spawn_interactive_login_terminal(bin: &Path, args: &[&str], title: &str) {
    #[cfg(target_os = "windows")]
    {
        // Opens a dedicated interactive console ONLY when the user explicitly clicks "Sign in with SDK"
        let bin_str = bin.to_string_lossy().to_string();
        let mut cmd_args = vec!["/C", "start", title, &bin_str];
        cmd_args.extend_from_slice(args);
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(&cmd_args);
        apply_no_window_std(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = title;
        let _ = std::process::Command::new(bin).args(args).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = title;
        let _ = std::process::Command::new(bin).args(args).spawn();
    }
}

/// Compiles multi-turn thread history so multiple connected company SDKs can work together seamlessly
/// on the exact same conversation without losing prior decisions or edits.
fn build_contextual_prompt(history: &[(String, String)], user_prompt: &str) -> String {
    if history.is_empty() {
        return user_prompt.to_string();
    }

    let recent: Vec<&(String, String)> = history.iter().rev().take(8).collect();
    let mut ctx = String::from(
        "Below are the previous conversation turns in this project. Without repeating earlier steps, directly fulfil the latest user request:\n\n",
    );
    for (role, content) in recent.into_iter().rev() {
        let tag = if role == "user" { "User" } else { "Agent" };
        let clipped: String = content.chars().take(1_200).collect();
        ctx.push_str(&format!("[{tag}]: {clipped}\n\n"));
    }
    ctx.push_str(&format!("[New request]: {user_prompt}"));
    ctx
}

/// Extracts real `git diff` from `working_dir` if files were genuinely modified.
///
/// The repository is untrusted input: repo-configured helpers (`core.fsmonitor`, external diff
/// drivers, `textconv`) are disabled, the call is time-limited, and every returned line is run
/// through the secret redactor.
pub async fn extract_real_git_diff(working_dir: &Path) -> Option<RealGitDiff> {
    if !working_dir.is_dir() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "--no-optional-locks",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--unified=3",
    ])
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
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    parse_git_diff_output(&String::from_utf8_lossy(&out.stdout))
}

/// Turns unified `git diff` text into a [`RealGitDiff`]. Hunk bodies are told apart from file
/// headers by position (headers only occur between `diff --git` and the first `@@`), so removed
/// lines such as `-- sql comment` and added `++ x` lines are counted correctly.
fn parse_git_diff_output(raw: &str) -> Option<RealGitDiff> {
    let mut file_path = String::from("workspace");
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut lines = Vec::new();
    let mut in_hunk = false;

    for line in raw.lines() {
        if line.starts_with("diff --git") {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            if line.starts_with("@@") {
                in_hunk = true;
            } else {
                if let Some(rest) = line.strip_prefix("+++ ") {
                    if file_path == "workspace" && rest != "/dev/null" {
                        // `b/<path>`, or the bare path with `diff.noprefix`.
                        let p = rest.trim();
                        file_path = p.strip_prefix("b/").unwrap_or(p).to_string();
                    }
                }
                continue;
            }
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
        if lines.len() < 36 {
            lines.push(redact_sensitive_text(line));
        }
    }

    if lines.is_empty() || (additions == 0 && deletions == 0) {
        return None;
    }

    Some(RealGitDiff {
        file_path: redact_sensitive_text(&file_path),
        additions,
        deletions,
        lines,
    })
}

fn missing_claude_session(detail: &str) -> bool {
    let detail = detail.trim().to_ascii_lowercase();
    let detail = detail.strip_prefix("error: ").unwrap_or(&detail);
    detail.starts_with("no conversation found with session id")
        || detail.starts_with("no session found with id")
        || ["session not found", "conversation not found"].iter().any(|prefix| {
            detail.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || rest == "." || rest.starts_with(':')
            })
        })
}

enum ClaudeOutputError {
    MissingSession(String),
    Failed(String),
}

/// Claude's JSON and stream-JSON formats end a turn with a result record. Earlier
/// assistant text may be followed by a tool call, interruption or terminal error.
fn parse_claude_cli_output(stdout: &str) -> Result<(String, Option<String>), ClaudeOutputError> {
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
                return Err(if !saw_work && (is_result || kind == Some("error")) && missing_claude_session(detail) {
                    ClaudeOutputError::MissingSession(detail.to_owned())
                } else {
                    ClaudeOutputError::Failed(detail.to_owned())
                });
            }
            if is_result {
                reply = record["result"].as_str().map(|s| s.trim().to_owned());
            }
            if !(kind == Some("system") && subtype == Some("init")) {
                saw_work = true;
            }
        }
    }
    let reply = reply
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ClaudeOutputError::Failed("Claude Code returned no completed reply".to_owned()))?;
    Ok((reply, session_id))
}

fn checked_cli_reply(provider: &str, success: bool, reply: String, stderr: &str) -> Result<String> {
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
pub async fn execute_provider_chat_turn(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    effort: &str,
    working_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    claude_resume: Option<(&str, &[(String, String)])>,
) -> Result<ProviderTurnOutput> {
    if !working_dir.is_absolute() || !working_dir.is_dir() {
        anyhow::bail!(
            "The project directory is unavailable: {}",
            working_dir.display()
        );
    }
    let safe_dir = working_dir.to_path_buf();
    let level = if effort.eq_ignore_ascii_case("Provider default") || effort.eq_ignore_ascii_case("auto") {
        None
    } else {
        let requested = EffortLevel::ALL
            .into_iter()
            .find(|level| level.label().eq_ignore_ascii_case(effort))
            .context("Unrecognized chat effort")?;
        model.chat_effort(Some(requested), None)?
    };
    let native_effort = level.map(|level| match level {
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::Max if report.provider_id == ProviderId::OpenAiCodex => "xhigh",
        EffortLevel::Max => "max",
    });

    let contextual_prompt = build_contextual_prompt(history, user_prompt);
    let mut provider_session_id: Option<String> = None;

    let reply_text = match report.provider_id {
        ProviderId::OllamaLocal => {
            let mut msgs = Vec::new();
            for (role, content) in history.iter().rev().take(10).rev() {
                msgs.push(serde_json::json!({
                    "role": if role == "user" { "user" } else { "assistant" },
                    "content": content,
                }));
            }
            msgs.push(serde_json::json!({
                "role": "user",
                "content": user_prompt,
            }));

            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(180))
                .build()?;
            let mut payload = serde_json::json!({
                "model": model.api_model_id, "messages": msgs, "stream": false,
            });
            if let Some(level) = native_effort {
                payload["think"] = Value::from(level);
            }
            let resp = client
                .post(format!(
                    "{}/api/chat",
                    ollama_base_from_host(std::env::var("OLLAMA_HOST").ok().as_deref())
                ))
                .json(&payload)
                .send()
                .await
                .context("Could not connect to the local Ollama service (127.0.0.1:11434)")?
                .error_for_status()
                .context("Ollama returned an error response")?;
            let val: Value = resp.json().await?;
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
                .context("Claude Code SDK binary not found")?;

            // Continue the thread's existing Claude session when there is one: Claude keeps
            // the full context, Mirk only sends the new request (plus turns other agents
            // produced since Claude last answered).
            let mut result = None;
            if let Some((sid, catch_up)) = claude_resume.filter(|(sid, _)| is_safe_session_id(sid))
            {
                let resume_prompt = build_contextual_prompt(catch_up, user_prompt);
                let (text, new_sid, ok, stderr) = run_claude_print(
                    &bin,
                    &safe_dir,
                    &model.api_model_id,
                    &resume_prompt,
                    Some(sid),
                    native_effort,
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
                .context("OpenAI Codex SDK binary not found")?;

            ensure_safe_model_id(&model.api_model_id)?;
            let mut cmd = Command::new(&bin);
            // `-` makes `codex exec` read the prompt from stdin: it stays out of the process
            // list and can never be parsed as a flag.
            cmd.args(["exec", "--skip-git-repo-check", "-m", &model.api_model_id]);
            if let Some(level) = native_effort {
                cmd.arg("-c").arg(format!(r#"model_reasoning_effort="{level}""#));
            }
            cmd.arg("-").current_dir(&safe_dir);

            let out = run_cli_with_timeout(
                cmd,
                Some(&contextual_prompt),
                CLI_TURN_TIMEOUT,
                "the Codex SDK",
            )
            .await?;
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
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
                .context("Google Gemini CLI not found")?;

            ensure_safe_model_id(&model.api_model_id)?;
            let mut cmd = Command::new(&bin);
            // `--prompt=<text>` keeps the text bound to the flag, so a prompt starting with `-`
            // can't inject other options.
            cmd.args([
                format!("--prompt={contextual_prompt}"),
                "-m".to_string(),
                model.api_model_id.clone(),
            ])
            .current_dir(&safe_dir);

            let out = run_cli_with_timeout(cmd, None, CLI_TURN_TIMEOUT, "the Gemini CLI").await?;
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            checked_cli_reply("Gemini", out.status.success(), stdout, &stderr)?
        }
        ProviderId::Antigravity => {
            // Route Antigravity models through the locally authenticated Claude or Gemini SDK runtime on the host
            let claude = if model.api_model_id.contains("claude") {
                locate_sdk_binary(&["claude"], &[])
            } else {
                None
            };
            if let Some(bin) = claude {
                let (text, _, ok, stderr) =
                    run_claude_print(&bin, &safe_dir, &model.api_model_id, &contextual_prompt, None, None)
                        .await?;
                checked_cli_reply("Claude Code", ok, text, &stderr)?
            } else if let Some(gemini_bin) = locate_sdk_binary(&["gemini"], &[]) {
                ensure_safe_model_id(&model.api_model_id)?;
                let mut cmd = Command::new(&gemini_bin);
                cmd.args([
                    format!("--prompt={contextual_prompt}"),
                    "-m".to_string(),
                    model.api_model_id.clone(),
                ])
                .current_dir(&safe_dir);
                let out =
                    run_cli_with_timeout(cmd, None, CLI_TURN_TIMEOUT, "the Gemini CLI").await?;
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                checked_cli_reply(
                    "Gemini",
                    out.status.success(),
                    stdout,
                    &String::from_utf8_lossy(&out.stderr),
                )?
            } else {
                anyhow::bail!(
                    "To run Antigravity models, verify a local Gemini CLI or Claude Code SDK session in Connected Providers."
                );
            }
        }
    };

    if reply_text.trim().is_empty() {
        anyhow::bail!("The provider returned an empty reply");
    }
    let git_diff = extract_real_git_diff(&safe_dir).await;

    Ok(ProviderTurnOutput {
        content: redact_sensitive_text(&reply_text),
        provider_id: report.provider_id,
        model_slug: model.slug.clone(),
        model_name: model.name.clone(),
        git_diff,
        provider_session_id,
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
            ProviderId::ClaudeCode, Some(&bin), Some("old-fixture"), std::slice::from_mut(&mut model),
        ).await;
        assert_eq!(model.chat_effort(None, Some(EffortLevel::High)).unwrap(), None);
        assert!(model.chat_effort(Some(EffortLevel::High), None).is_err());
    }

    #[tokio::test]
    async fn new_turn_sends_prompt_via_stdin_and_returns_session() {
        let dir = temp_dir("new");
        let (rep, model) = report(&mock_claude(&dir));
        let out =
            execute_provider_chat_turn(&rep, &model, "low", &dir, &[], "hello there", None)
                .await
                .unwrap();
        assert_eq!(out.content, "echo: hello there");
        assert!(std::fs::read_to_string(dir.join("claude-args.txt")).unwrap().contains("--effort\nlow\n"));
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
            Some(("live-session", &catch_up)),
        )
        .await
        .unwrap();
        assert_eq!(out.provider_session_id.as_deref(), Some("live-session"));
        assert!(std::fs::read_to_string(dir.join("claude-args.txt")).unwrap().contains("--effort\nhigh\n"));
        assert!(out.content.contains("codex wrote tests"));
        assert!(out.content.contains("next step"));
        assert!(!out.content.contains("old question"));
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
            Some(("dead-session", &[])),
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
        let after_work = format!("{}\n{missing_json}", r#"{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}"#);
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
                &rep, &model, "medium", &dir, &[], "hello", Some(("old", &[])),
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
        let failure = format!("{intermediate}\n{}", r#"{"type":"result","is_error":true,"result":"fixture failure"}"#);
        let success = format!("{intermediate}\n{}", r#"{"type":"result","subtype":"success","result":"final reply"}"#);
        let cases = [
            (r#"{"type":"result","subtype":"success","is_error":false,"session_id":"fixture"}"#, 0, Err("no completed reply")),
            (failure.as_str(), 0, Err("fixture failure")),
            (r#"{"type":"result","subtype":"error_max_turns","is_error":false,"errors":["turn limit"]}"#, 0, Err("turn limit")),
            (intermediate, 0, Err("no completed reply")),
            (success.as_str(), 0, Ok("final reply")),
            (success.as_str(), 1, Err("Claude Code returned an error")),
            ("   \n", 0, Err("empty reply")),
            ("plain text from a local wrapper", 0, Ok("plain text from a local wrapper")),
        ];
        for (stdout, status, expected) in cases {
            std::fs::write(dir.join("output"), stdout).unwrap();
            std::fs::write(dir.join("status"), status.to_string()).unwrap();
            let outcome = execute_provider_chat_turn(&rep, &model, "medium", &dir, &[], "hello", None).await;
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
    fn partial_output_and_limit_notices_do_not_complete_a_failed_turn() {
        let partial = checked_cli_reply("Gemini", false, "partial answer".into(), "connection lost");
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

    #[tokio::test]
    async fn probe_without_discovery_uses_offline_lists_and_reports_no_key_material() {
        let reports = probe_all_providers(&HashMap::new()).await;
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
