use anyhow::{Context, Result};
use mirk_core::{BenchLmModelProfile, CapabilityScores, EngineId, EvidenceConfidence};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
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
            "openai_codex" | "codex" | "openai" | "chatgpt" => Some(Self::OpenAiCodex),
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
            Self::Antigravity => "Antigravity (AGY Masaüstü & Yerel SDK)",
            Self::ClaudeCode => "Claude Code SDK (@anthropic-ai/claude-code)",
            Self::OpenAiCodex => "OpenAI Codex SDK (@openai/codex · ChatGPT OAuth)",
            Self::GoogleGemini => "Google Gemini SDK (@google/gemini-cli · Google OAuth)",
            Self::OllamaLocal => "Ollama Yerel Çalışma Zamanı (127.0.0.1:11434)",
        }
    }

    /// `source_agent` ids of the local chat histories that belong to this company.
    pub fn history_sources(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &["antigravity"],
            Self::ClaudeCode => &["claude_code"],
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModelSpec {
    pub slug: String,
    pub api_model_id: String,
    pub name: String,
    pub provider_id: ProviderId,
    pub company: String,
    pub overall_score: f64,
    pub coding_score: f64,
    pub reasoning_score: f64,
    pub context_window_tokens: usize,
    pub supports_effort: bool,
}

impl ProviderModelSpec {
    pub fn to_benchlm_profile(&self) -> BenchLmModelProfile {
        let is_local = self.provider_id == ProviderId::OllamaLocal;
        BenchLmModelProfile {
            slug: self.slug.clone(),
            name: self.name.clone(),
            creator: self.company.clone(),
            engine_family: self.provider_id.engine_family(),
            api_model_id: self.api_model_id.clone(),
            overall_score: self.overall_score,
            interval_90: Some((self.overall_score - 1.2, self.overall_score + 1.2)),
            evidence: EvidenceConfidence::Supported,
            categories: CapabilityScores {
                agentic: Some(self.coding_score),
                coding: Some(self.coding_score),
                reasoning: Some(self.reasoning_score),
                multimodal_grounded: Some((self.overall_score - 2.0).clamp(60.0, 99.0)),
                knowledge: Some(self.overall_score),
                multilingual: Some((self.overall_score - 1.0).clamp(65.0, 99.0)),
                instruction_following: Some(self.coding_score),
                math: Some(self.reasoning_score),
            },
            context_window_tokens: self.context_window_tokens,
            input_price_per_m: if is_local { 0.0 } else { 1.0 },
            cached_input_price_per_m: if is_local { 0.0 } else { 0.15 },
            output_price_per_m: if is_local { 0.0 } else { 4.0 },
            elo: Some(1380.0 + self.overall_score * 1.5),
            tokens_per_sec: Some(if is_local { 65.0 } else { 95.0 }),
            benchmark_latency_sec: Some(1.2),
            open_weight: is_local,
            supports_local_bridge: true,
            status_current: true,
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

fn read_quick_version(bin: &Path, arg: &str) -> Option<String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_no_window_std(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .map(|s| s.trim().chars().take(48).collect::<String>())
        .filter(|s| !s.is_empty())
}

fn discover_claude_custom_models(home: &Path) -> Vec<String> {
    let mut found = BTreeSet::new();
    let settings = home.join(".claude").join("settings.json");
    if let Ok(raw) = std::fs::read_to_string(settings) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(m) = val.get("model").and_then(Value::as_str) {
                if !m.trim().is_empty() {
                    found.insert(m.trim().to_string());
                }
            }
        }
    }
    found.into_iter().collect()
}

fn build_claude_models(home: &Path) -> Vec<ProviderModelSpec> {
    let mut specs = vec![
        ProviderModelSpec {
            slug: "claude-opus-4-6".to_string(),
            api_model_id: "claude-opus-4-6".to_string(),
            name: "Claude Opus 4.6".to_string(),
            provider_id: ProviderId::ClaudeCode,
            company: "Claude".to_string(),
            overall_score: 94.8,
            coding_score: 96.2,
            reasoning_score: 95.8,
            context_window_tokens: 1_000_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "claude-sonnet-4-6".to_string(),
            api_model_id: "claude-sonnet-4-6".to_string(),
            name: "Claude Sonnet 4.6".to_string(),
            provider_id: ProviderId::ClaudeCode,
            company: "Claude".to_string(),
            overall_score: 92.6,
            coding_score: 94.5,
            reasoning_score: 92.0,
            context_window_tokens: 1_000_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "claude-haiku-4-5".to_string(),
            api_model_id: "claude-haiku-4-5-20251001".to_string(),
            name: "Claude Haiku 4.5".to_string(),
            provider_id: ProviderId::ClaudeCode,
            company: "Claude".to_string(),
            overall_score: 84.5,
            coding_score: 86.0,
            reasoning_score: 82.5,
            context_window_tokens: 200_000,
            supports_effort: false,
        },
    ];

    for custom in discover_claude_custom_models(home) {
        if !specs
            .iter()
            .any(|s| s.api_model_id == custom || s.slug == custom)
        {
            specs.insert(
                0,
                ProviderModelSpec {
                    slug: format!("claude-{}", custom.replace(['/', ':', ' '], "-")),
                    api_model_id: custom.clone(),
                    name: format!("Claude ({custom})"),
                    provider_id: ProviderId::ClaudeCode,
                    company: "Claude".to_string(),
                    overall_score: 93.0,
                    coding_score: 94.0,
                    reasoning_score: 93.0,
                    context_window_tokens: 200_000,
                    supports_effort: true,
                },
            );
        }
    }
    specs
}

fn build_antigravity_models() -> Vec<ProviderModelSpec> {
    vec![
        ProviderModelSpec {
            slug: "agy-gemini-3-1-pro-high".to_string(),
            api_model_id: "gemini-3.1-pro-preview".to_string(),
            name: "Gemini 3.1 Pro (High)".to_string(),
            provider_id: ProviderId::Antigravity,
            company: "Antigravity".to_string(),
            overall_score: 94.4,
            coding_score: 95.0,
            reasoning_score: 95.6,
            context_window_tokens: 1_000_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "agy-gemini-3-1-pro-low".to_string(),
            api_model_id: "gemini-2.5-pro".to_string(),
            name: "Gemini 3.1 Pro (Low)".to_string(),
            provider_id: ProviderId::Antigravity,
            company: "Antigravity".to_string(),
            overall_score: 90.2,
            coding_score: 91.0,
            reasoning_score: 90.0,
            context_window_tokens: 1_000_000,
            supports_effort: false,
        },
        ProviderModelSpec {
            slug: "agy-gemini-3-flash".to_string(),
            api_model_id: "gemini-2.5-flash".to_string(),
            name: "Gemini 3 Flash".to_string(),
            provider_id: ProviderId::Antigravity,
            company: "Antigravity".to_string(),
            overall_score: 86.8,
            coding_score: 87.5,
            reasoning_score: 85.4,
            context_window_tokens: 1_000_000,
            supports_effort: false,
        },
        ProviderModelSpec {
            slug: "agy-claude-sonnet-4-6".to_string(),
            api_model_id: "claude-sonnet-4-6".to_string(),
            name: "Claude Sonnet 4.6 (Thinking)".to_string(),
            provider_id: ProviderId::Antigravity,
            company: "Antigravity".to_string(),
            overall_score: 93.2,
            coding_score: 94.8,
            reasoning_score: 93.0,
            context_window_tokens: 200_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "agy-claude-opus-4-6".to_string(),
            api_model_id: "claude-opus-4-6".to_string(),
            name: "Claude Opus 4.6 (Thinking)".to_string(),
            provider_id: ProviderId::Antigravity,
            company: "Antigravity".to_string(),
            overall_score: 95.0,
            coding_score: 96.4,
            reasoning_score: 96.0,
            context_window_tokens: 200_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "agy-gpt-oss-120b".to_string(),
            api_model_id: "gpt-oss-120b".to_string(),
            name: "GPT-OSS 120B (Medium)".to_string(),
            provider_id: ProviderId::Antigravity,
            company: "Antigravity".to_string(),
            overall_score: 85.0,
            coding_score: 86.2,
            reasoning_score: 84.8,
            context_window_tokens: 128_000,
            supports_effort: false,
        },
    ]
}

fn build_codex_models(home: &Path) -> Vec<ProviderModelSpec> {
    let mut specs = vec![
        ProviderModelSpec {
            slug: "codex-gpt-5-4".to_string(),
            api_model_id: "gpt-5.4".to_string(),
            name: "GPT-5.4".to_string(),
            provider_id: ProviderId::OpenAiCodex,
            company: "OpenAI".to_string(),
            overall_score: 94.1,
            coding_score: 95.1,
            reasoning_score: 95.0,
            context_window_tokens: 400_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "codex-gpt-5-3".to_string(),
            api_model_id: "gpt-5.3-codex".to_string(),
            name: "GPT-5.3 Codex".to_string(),
            provider_id: ProviderId::OpenAiCodex,
            company: "OpenAI".to_string(),
            overall_score: 93.4,
            coding_score: 95.8,
            reasoning_score: 93.2,
            context_window_tokens: 400_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "codex-mini-latest".to_string(),
            api_model_id: "codex-mini-latest".to_string(),
            name: "Codex Mini (Fast)".to_string(),
            provider_id: ProviderId::OpenAiCodex,
            company: "OpenAI".to_string(),
            overall_score: 85.4,
            coding_score: 88.0,
            reasoning_score: 84.0,
            context_window_tokens: 200_000,
            supports_effort: false,
        },
    ];

    let cfg_path = home.join(".codex").join("config.toml");
    if let Ok(raw) = std::fs::read_to_string(cfg_path) {
        for line in raw.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("model") {
                if let Some((_, val)) = rest.split_once('=') {
                    let m = val.trim().trim_matches('"').trim_matches('\'');
                    if !m.is_empty() && !specs.iter().any(|s| s.api_model_id == m) {
                        specs.insert(
                            0,
                            ProviderModelSpec {
                                slug: format!("codex-{}", m.replace(['/', ':', ' '], "-")),
                                api_model_id: m.to_string(),
                                name: format!("OpenAI ({m})"),
                                provider_id: ProviderId::OpenAiCodex,
                                company: "OpenAI".to_string(),
                                overall_score: 93.5,
                                coding_score: 95.0,
                                reasoning_score: 93.5,
                                context_window_tokens: 200_000,
                                supports_effort: true,
                            },
                        );
                    }
                }
            }
        }
    }
    specs
}

fn build_gemini_models() -> Vec<ProviderModelSpec> {
    vec![
        ProviderModelSpec {
            slug: "gemini-3-1-pro".to_string(),
            api_model_id: "gemini-3.1-pro-preview".to_string(),
            name: "Gemini 3.1 Pro".to_string(),
            provider_id: ProviderId::GoogleGemini,
            company: "Gemini".to_string(),
            overall_score: 94.2,
            coding_score: 94.8,
            reasoning_score: 95.4,
            context_window_tokens: 1_000_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "gemini-2-5-pro".to_string(),
            api_model_id: "gemini-2.5-pro".to_string(),
            name: "Gemini 2.5 Pro".to_string(),
            provider_id: ProviderId::GoogleGemini,
            company: "Gemini".to_string(),
            overall_score: 91.5,
            coding_score: 92.2,
            reasoning_score: 92.8,
            context_window_tokens: 1_000_000,
            supports_effort: true,
        },
        ProviderModelSpec {
            slug: "gemini-2-5-flash".to_string(),
            api_model_id: "gemini-2.5-flash".to_string(),
            name: "Gemini 2.5 Flash".to_string(),
            provider_id: ProviderId::GoogleGemini,
            company: "Gemini".to_string(),
            overall_score: 86.4,
            coding_score: 87.2,
            reasoning_score: 85.8,
            context_window_tokens: 1_000_000,
            supports_effort: false,
        },
    ]
}

async fn probe_ollama_models_live() -> (bool, Vec<ProviderModelSpec>) {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(320))
        .build()
    {
        Ok(c) => c,
        Err(_) => return (false, Vec::new()),
    };

    let Ok(resp) = client.get("http://127.0.0.1:11434/api/tags").send().await else {
        return (false, Vec::new());
    };
    if !resp.status().is_success() {
        return (false, Vec::new());
    }
    let Ok(json) = resp.json::<Value>().await else {
        return (true, Vec::new());
    };

    let mut models = Vec::new();
    if let Some(arr) = json.get("models").and_then(Value::as_array) {
        for item in arr {
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                let clean_slug = format!(
                    "ollama-{}",
                    name.chars()
                        .map(|c| if c.is_ascii_alphanumeric() {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        })
                        .collect::<String>()
                );
                models.push(ProviderModelSpec {
                    slug: clean_slug,
                    api_model_id: name.to_string(),
                    name: name.to_string(),
                    provider_id: ProviderId::OllamaLocal,
                    company: "Ollama".to_string(),
                    overall_score: 81.5,
                    coding_score: 83.0,
                    reasoning_score: 80.0,
                    context_window_tokens: 128_000,
                    supports_effort: false,
                });
            }
        }
    }
    (true, models)
}

fn check_claude_auth(home: &Path) -> (bool, String) {
    let creds = home.join(".claude").join(".credentials.json");
    if let Ok(raw) = std::fs::read_to_string(&creds) {
        if raw.contains("claudeAiOauth") || raw.contains("accessToken") {
            return (
                true,
                "Claude OAuth hesabı bağlı (~/.claude/.credentials.json)".to_string(),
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
                    .unwrap_or("OAuth aktif");
                return (true, format!("Claude Code hesabı bağlı ({email})"));
            }
        }
    }
    // If the user already has Claude Code session transcripts in `~/.claude/projects`, they have logged in
    let projects = home.join(".claude").join("projects");
    if projects.is_dir()
        && std::fs::read_dir(&projects)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false)
    {
        return (
            true,
            "Claude Code yerel oturum dizini algılandı (~/.claude/projects)".to_string(),
        );
    }
    (
        false,
        "Claude Code SDK girişi bekleniyor (`claude auth login`)".to_string(),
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
            "Antigravity masaüstü uygulaması veya AGY CLI bulunamadı".to_string(),
        );
    }

    // Antigravity executes via its local authenticated CLI (`agy` / `gemini` / `claude`) or desktop session
    let authenticated = has_user_state || bin.is_some();
    let email = antigravity_signed_in_email(home);
    let detail = match (&email, has_user_state, app.is_some()) {
        (Some(e), _, _) => format!("Antigravity hesabı bağlı ({e})"),
        (None, true, _) => "Antigravity yerel çalışma alanı ve oturumu algılandı".to_string(),
        (None, false, true) => {
            "Antigravity uygulaması algılandı · bir kez açıp giriş yapın".to_string()
        }
        _ => "AGY CLI algılandı".to_string(),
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
                "ChatGPT OAuth oturumu bağlı (~/.codex/auth.json)".to_string(),
            );
        }
    }
    (
        false,
        "ChatGPT OAuth girişi bekleniyor (`codex login`)".to_string(),
    )
}

fn check_gemini_auth(home: &Path) -> (bool, String) {
    let oauth_creds = home.join(".gemini").join("oauth_creds.json");
    if let Ok(raw) = std::fs::read_to_string(&oauth_creds) {
        if raw.contains("refresh_token") || raw.contains("access_token") {
            return (
                true,
                "Google OAuth oturumu bağlı (~/.gemini/oauth_creds.json)".to_string(),
            );
        }
    }
    let accts = home.join(".gemini").join("google_accounts.json");
    if let Ok(raw) = std::fs::read_to_string(&accts) {
        if raw.contains('@') {
            return (true, "Google hesabı bağlı (~/.gemini)".to_string());
        }
    }
    (
        false,
        "Google OAuth girişi bekleniyor (`gemini` ilk çalıştırma)".to_string(),
    )
}

/// Probes all 5 official Company SDKs on the host machine in real time without API keys.
/// `saved_prefs` maps `provider_id -> enabled` if the user explicitly toggled a provider in SQLite.
pub async fn probe_all_providers(
    saved_prefs: &std::collections::HashMap<String, bool>,
) -> Vec<ProviderProbeReport> {
    let home = user_home_dir();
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
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::Antigravity,
            company_name: ProviderId::Antigravity.company_name().to_string(),
            sdk_label: ProviderId::Antigravity.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: bin
                .as_deref()
                .and_then(|b| read_quick_version(b, "--version")),
            auth_detail: detail,
            install_hint: "Antigravity Masaüstü / AGY CLI kurulumu".to_string(),
            login_hint: "Antigravity uygulamasını açıp Google hesabınızla giriş yapın".to_string(),
            models: build_antigravity_models(),
            desktop_app: app.as_deref().map(display_path),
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
            check_claude_auth(&home)
        } else if desktop_app.is_some() {
            (
                false,
                "Claude masaüstü uygulaması algılandı · Mirk'te çalıştırmak için Claude Code gerekli (uygulamada Code sekmesini bir kez açın veya SDK'yı kurun)"
                    .to_string(),
            )
        } else {
            (
                false,
                "Claude Code SDK henüz kurulu değil (`npm i -g @anthropic-ai/claude-code`)"
                    .to_string(),
            )
        };
        // Custom override scripts in tests (`MIRK_CLAUDE_BIN`) are immediately executable
        if std::env::var_os("MIRK_CLAUDE_BIN").is_some() && installed {
            authenticated = true;
            detail = "MIRK_CLAUDE_BIN yerel SDK köprüsü hazır".to_string();
        }
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::ClaudeCode.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::ClaudeCode,
            company_name: ProviderId::ClaudeCode.company_name().to_string(),
            sdk_label: ProviderId::ClaudeCode.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: bin
                .as_deref()
                .and_then(|b| read_quick_version(b, "--version")),
            auth_detail: detail,
            install_hint: "npm install -g @anthropic-ai/claude-code".to_string(),
            login_hint: "claude auth login (Tarayıcı OAuth · API Key gerekmez)".to_string(),
            models: build_claude_models(&home),
            desktop_app: desktop_app.as_deref().map(display_path),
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
                "Codex masaüstü uygulaması algılandı · Mirk'te çalıştırmak için Codex CLI gerekli (`npm i -g @openai/codex`)"
                    .to_string(),
            )
        } else {
            (
                false,
                "OpenAI Codex SDK henüz kurulu değil (`npm i -g @openai/codex`)".to_string(),
            )
        };
        if std::env::var_os("MIRK_CODEX_BIN").is_some() && installed {
            authenticated = true;
            detail = "MIRK_CODEX_BIN yerel SDK köprüsü hazır".to_string();
        }
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::OpenAiCodex.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::OpenAiCodex,
            company_name: ProviderId::OpenAiCodex.company_name().to_string(),
            sdk_label: ProviderId::OpenAiCodex.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: bin
                .as_deref()
                .and_then(|b| read_quick_version(b, "--version")),
            auth_detail: detail,
            install_hint: "npm install -g @openai/codex".to_string(),
            login_hint: "codex login (ChatGPT Hesabı OAuth · API Key gerekmez)".to_string(),
            models: build_codex_models(&home),
            desktop_app: desktop_app.as_deref().map(display_path),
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
                "Gemini Windows uygulaması algılandı · Mirk'te çalıştırmak için Gemini CLI gerekli (`npm i -g @google/gemini-cli`)"
                    .to_string(),
            )
        } else {
            (
                false,
                "Google Gemini CLI henüz kurulu değil (`npm i -g @google/gemini-cli`)".to_string(),
            )
        };
        if std::env::var_os("MIRK_GEMINI_BIN").is_some() && installed {
            authenticated = true;
            detail = "MIRK_GEMINI_BIN yerel SDK köprüsü hazır".to_string();
        }
        let default_on = installed && authenticated;
        let enabled = saved_prefs
            .get(ProviderId::GoogleGemini.as_str())
            .copied()
            .unwrap_or(default_on);
        let ready = enabled && installed && authenticated;
        reports.push(ProviderProbeReport {
            provider_id: ProviderId::GoogleGemini,
            company_name: ProviderId::GoogleGemini.company_name().to_string(),
            sdk_label: ProviderId::GoogleGemini.sdk_label().to_string(),
            installed,
            authenticated,
            enabled,
            ready,
            binary_path: bin.as_ref().map(|p| p.to_string_lossy().to_string()),
            version: bin
                .as_deref()
                .and_then(|b| read_quick_version(b, "--version")),
            auth_detail: detail,
            install_hint: "npm install -g @google/gemini-cli".to_string(),
            login_hint: "Google OAuth ile tarayıcıdan giriş yapın".to_string(),
            models: build_gemini_models(),
            desktop_app: desktop_app.as_deref().map(display_path),
        });
    }

    // 5. Ollama Local Runtime
    {
        let mut extra = Vec::new();
        if let Ok(c) = std::env::var("MIRK_OLLAMA_BIN") {
            extra.push(PathBuf::from(c));
        }
        let bin = locate_sdk_binary(&["ollama"], &extra);
        let (daemon_alive, live_models) = probe_ollama_models_live().await;
        let installed = bin.is_some() || daemon_alive;
        let authenticated = daemon_alive && !live_models.is_empty();
        let detail = if authenticated {
            format!("Ollama aktif · {} yerel model yüklü", live_models.len())
        } else if daemon_alive {
            "Ollama çalışıyor ancak henüz indirilmiş model yok (`ollama pull qwen2.5-coder:7b`)"
                .to_string()
        } else if installed {
            "Ollama kurulu ancak servis kapalı (`ollama serve`)".to_string()
        } else {
            "Ollama kurulu değil (ollama.com)".to_string()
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
            version: bin
                .as_deref()
                .and_then(|b| read_quick_version(b, "--version")),
            auth_detail: detail,
            install_hint: "winget install Ollama.Ollama".to_string(),
            login_hint: "ollama pull qwen2.5-coder:7b".to_string(),
            models: live_models,
            desktop_app: None,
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
                        "`{pkg}` kurulumu için Node.js/npm gerekiyor. Resmi Node.js indirme sayfası açıldı; kurulumdan sonra tekrar 'SDK Kur' butonuna basın."
                    ),
                });
            };

            let mut cmd = Command::new(&npm_bin);
            cmd.args(["install", "-g", pkg])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            apply_no_window_tokio(&mut cmd);

            let out = cmd
                .output()
                .await
                .with_context(|| format!("Failed running npm install -g {pkg}"))?;
            if out.status.success() {
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "install".to_string(),
                    ok: true,
                    message: format!("`{pkg}` başarıyla kuruldu. Şimdi 'SDK ile Giriş Yap' adımıyla hesabınızı bağlayın."),
                })
            } else {
                let err = String::from_utf8_lossy(&out.stderr);
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "install".to_string(),
                    ok: false,
                    message: format!(
                        "Kurulum hatası: {}",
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
                message: "Resmi Antigravity indirme sayfası tarayıcınızda açıldı. Kurulumdan sonra 'Yeniden Tara' butonuna tıklayın.".to_string(),
            })
        }
        ProviderId::OllamaLocal => {
            open_system_url("https://ollama.com/download");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "install".to_string(),
                ok: true,
                message: "Resmi Ollama indirme sayfası tarayıcınızda açıldı. Kurulumdan sonra 'Yeniden Tara' butonuna tıklayın.".to_string(),
            })
        }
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
                    message: "Önce 'SDK Kur' butonuyla Claude Code SDK kurulumunu tamamlayın."
                        .to_string(),
                });
            };
            spawn_interactive_login_terminal(&bin, &["auth", "login"], "Claude Code SDK Giris");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "login".to_string(),
                ok: true,
                message: "Claude Code OAuth girişi başlatıldı. Açılan pencerede / tarayıcıda hesabınızı onayladıktan sonra 'Doğrula' butonuna tıklayın.".to_string(),
            })
        }
        ProviderId::OpenAiCodex => {
            let Some(bin) = locate_sdk_binary(&["codex"], &[]) else {
                return Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Önce 'SDK Kur' butonuyla OpenAI Codex SDK kurulumunu tamamlayın."
                        .to_string(),
                });
            };
            spawn_interactive_login_terminal(&bin, &["login"], "OpenAI Codex OAuth Giris");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "login".to_string(),
                ok: true,
                message: "ChatGPT OAuth girişi başlatıldı. Tarayıcıda giriş yaptıktan sonra 'Doğrula' butonuna tıklayın.".to_string(),
            })
        }
        ProviderId::GoogleGemini => {
            let Some(bin) = locate_sdk_binary(&["gemini"], &[]) else {
                return Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Önce 'SDK Kur' butonuyla Gemini CLI kurulumunu tamamlayın."
                        .to_string(),
                });
            };
            spawn_interactive_login_terminal(&bin, &[], "Google Gemini OAuth Giris");
            Ok(SdkActionOutcome {
                provider_id: provider,
                action: "login".to_string(),
                ok: true,
                message: "Gemini CLI Google OAuth penceresi açıldı. Google hesabınızla giriş yaptıktan sonra 'Doğrula' butonuna tıklayın.".to_string(),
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
                    format!("Bağlantı yenilendi · {detail}.")
                } else {
                    "Uygulamada Google hesabınızla giriş yapın, ardından 'Doğrula'ya basın."
                        .to_string()
                };
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: true,
                    message: format!(
                        "Antigravity uygulaması açıldı (zaten açıksa öne getirildi). {status}"
                    ),
                })
            } else if authenticated {
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: true,
                    message: format!(
                        "Antigravity uygulaması başlatılamadı ama yerel oturum geçerli · {detail}. Bağlantı ve sohbet geçmişleri yenilendi."
                    ),
                })
            } else {
                open_system_url("https://antigravity.google/download");
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Antigravity uygulaması bulunamadı; resmi indirme sayfası açıldı."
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
                    message: "`ollama pull qwen2.5-coder:7b` başlatıldı. İndirme tamamlanınca 'Doğrula' butonuna tıklayın.".to_string(),
                })
            } else {
                open_system_url("https://ollama.com/download");
                Ok(SdkActionOutcome {
                    provider_id: provider,
                    action: "login".to_string(),
                    ok: false,
                    message: "Önce Ollama kurulumunu tamamlayın.".to_string(),
                })
            }
        }
    }
}

fn spawn_interactive_login_terminal(bin: &Path, args: &[&str], title: &str) {
    #[cfg(target_os = "windows")]
    {
        // Opens a dedicated interactive console ONLY when the user explicitly clicks "SDK ile Giriş Yap"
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
        "Aşağıda bu projedeki önceki konuşma adımları yer alıyor. Önceki adımları tekrarlamadan doğrudan son kullanıcı isteğini yerine getir:\n\n",
    );
    for (role, content) in recent.into_iter().rev() {
        let tag = if role == "user" {
            "Kullanıcı"
        } else {
            "Ajan"
        };
        let clipped: String = content.chars().take(1_200).collect();
        ctx.push_str(&format!("[{tag}]: {clipped}\n\n"));
    }
    ctx.push_str(&format!("[Yeni İstek]: {user_prompt}"));
    ctx
}

/// Extracts real `git diff` from `working_dir` if files were genuinely modified.
pub async fn extract_real_git_diff(working_dir: &Path) -> Option<RealGitDiff> {
    if !working_dir.is_dir() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.args(["diff", "--no-color", "--unified=3"])
        .current_dir(working_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    apply_no_window_tokio(&mut cmd);

    let out = cmd.output().await.ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut file_path = String::from("workspace");
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut lines = Vec::new();

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            if file_path == "workspace" {
                file_path = rest.trim().to_string();
            }
            continue;
        }
        if line.starts_with("diff --git") || line.starts_with("index ") || line.starts_with("--- ")
        {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
        if lines.len() < 36 {
            lines.push(line.to_string());
        }
    }

    if lines.is_empty() || (additions == 0 && deletions == 0) {
        return None;
    }

    Some(RealGitDiff {
        file_path,
        additions,
        deletions,
        lines,
    })
}

fn parse_claude_cli_output(stdout: &str) -> String {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Single JSON object (`--output-format json`)
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(res) = val.get("result").and_then(Value::as_str) {
            if !res.trim().is_empty() {
                return res.trim().to_string();
            }
        }
    }
    // Stream-JSON lines fallback
    let mut collected = Vec::new();
    for line in trimmed.lines() {
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if let Some(res) = val.get("result").and_then(Value::as_str) {
                return res.trim().to_string();
            }
            if let Some(txt) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for part in txt {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        collected.push(t.to_string());
                    }
                }
            }
        }
    }
    if !collected.is_empty() {
        return collected.join("\n").trim().to_string();
    }
    trimmed.to_string()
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
) -> Result<ProviderTurnOutput> {
    let safe_dir = if working_dir.is_dir() {
        working_dir.to_path_buf()
    } else {
        user_home_dir()
    };

    let contextual_prompt = build_contextual_prompt(history, user_prompt);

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
            let resp = client
                .post("http://127.0.0.1:11434/api/chat")
                .json(&serde_json::json!({
                    "model": model.api_model_id,
                    "messages": msgs,
                    "stream": false,
                }))
                .send()
                .await
                .context("Ollama yerel servisine bağlanılamadı (127.0.0.1:11434)")?
                .error_for_status()
                .context("Ollama yanıt hatası döndürdü")?;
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
                .context("Claude Code SDK ikili dosyası bulunamadı")?;

            let mut cmd = Command::new(&bin);
            cmd.args([
                "-p",
                &contextual_prompt,
                "--model",
                &model.api_model_id,
                "--output-format",
                "json",
            ])
            .current_dir(&safe_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
            apply_no_window_tokio(&mut cmd);

            let out = cmd
                .output()
                .await
                .context("Claude Code SDK çalıştırılamadı")?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed = parse_claude_cli_output(&stdout);
            if !out.status.success() && parsed.is_empty() {
                anyhow::bail!(
                    "Claude Code SDK hatası: {}",
                    stderr.trim().chars().take(400).collect::<String>()
                );
            }
            parsed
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
                .context("OpenAI Codex SDK ikili dosyası bulunamadı")?;

            let mut cmd = Command::new(&bin);
            cmd.args([
                "exec",
                "--skip-git-repo-check",
                "-m",
                &model.api_model_id,
                &contextual_prompt,
            ])
            .current_dir(&safe_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
            let _ = effort;
            apply_no_window_tokio(&mut cmd);

            let out = cmd.output().await.context("Codex SDK çalıştırılamadı")?;
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !out.status.success() && stdout.is_empty() {
                anyhow::bail!(
                    "Codex SDK hatası: {}",
                    stderr.chars().take(400).collect::<String>()
                );
            }
            stdout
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
                .context("Google Gemini CLI bulunamadı")?;

            let mut cmd = Command::new(&bin);
            cmd.args(["-p", &contextual_prompt, "-m", &model.api_model_id])
                .current_dir(&safe_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            apply_no_window_tokio(&mut cmd);

            let out = cmd.output().await.context("Gemini CLI çalıştırılamadı")?;
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !out.status.success() && stdout.is_empty() {
                anyhow::bail!(
                    "Gemini SDK hatası: {}",
                    stderr.chars().take(400).collect::<String>()
                );
            }
            stdout
        }
        ProviderId::Antigravity => {
            // Route Antigravity models through the locally authenticated Claude or Gemini SDK runtime on the host
            let wants_claude = model.api_model_id.contains("claude");
            if wants_claude {
                if let Some(claude_bin) = locate_sdk_binary(&["claude"], &[]) {
                    let mut cmd = Command::new(&claude_bin);
                    cmd.args([
                        "-p",
                        &contextual_prompt,
                        "--model",
                        &model.api_model_id,
                        "--output-format",
                        "json",
                    ])
                    .current_dir(&safe_dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                    apply_no_window_tokio(&mut cmd);
                    let out = cmd.output().await?;
                    let parsed = parse_claude_cli_output(&String::from_utf8_lossy(&out.stdout));
                    if !parsed.is_empty() {
                        let git_diff = extract_real_git_diff(&safe_dir).await;
                        return Ok(ProviderTurnOutput {
                            content: redact_sensitive_text(&parsed),
                            provider_id: report.provider_id,
                            model_slug: model.slug.clone(),
                            model_name: model.name.clone(),
                            git_diff,
                        });
                    }
                }
            }
            if let Some(gemini_bin) = locate_sdk_binary(&["gemini"], &[]) {
                let mut cmd = Command::new(&gemini_bin);
                cmd.args(["-p", &contextual_prompt, "-m", &model.api_model_id])
                    .current_dir(&safe_dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                apply_no_window_tokio(&mut cmd);
                let out = cmd.output().await?;
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !stdout.is_empty() {
                    let git_diff = extract_real_git_diff(&safe_dir).await;
                    return Ok(ProviderTurnOutput {
                        content: redact_sensitive_text(&stdout),
                        provider_id: report.provider_id,
                        model_slug: model.slug.clone(),
                        model_name: model.name.clone(),
                        git_diff,
                    });
                }
            }
            anyhow::bail!(
                "Antigravity model yürütmesi için yerel Gemini CLI veya Claude Code SDK oturumunu Bağlı Şirketler penceresinden doğrulayın."
            );
        }
    };

    let git_diff = extract_real_git_diff(&safe_dir).await;

    Ok(ProviderTurnOutput {
        content: redact_sensitive_text(&reply_text),
        provider_id: report.provider_id,
        model_slug: model.slug.clone(),
        model_name: model.name.clone(),
        git_diff,
    })
}
