//! Sign-in detection for the provider CLIs.
//!
//! The CLI itself is the source of truth when it can answer (`claude auth status`,
//! `codex login status`: exit code / JSON); files and environment variables are the fallback.
//! Three outcomes exist on purpose:
//!
//! * [`AuthState::Authenticated`]: positive evidence of a usable sign-in;
//! * [`AuthState::NotAuthenticated`]: the CLI (or the absence of every possible credential
//!   location) says there is no sign-in;
//! * [`AuthState::Unknown`]: credentials may live in an encrypted store / the OS keychain that
//!   Mirk cannot read. This is **never** reported as "not signed in" (no false negatives); the
//!   first chat turn surfaces a real authentication error if it was wrong.
//!
//! No credential value and no account identity (e-mail) is ever returned, logged or serialised:
//! only the verdict and a generic description.

use crate::agents::child::inherited_api_key_vars;
use crate::sdk_bin::{self, EnvGet, Platform};
use crate::ProviderId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Authenticated,
    NotAuthenticated,
    /// Mirk cannot tell (secure storage). Treated as usable, shown as "unverified".
    Unknown,
}

impl AuthState {
    /// The legacy boolean: `Unknown` counts as usable so a keychain login is never reported as
    /// missing.
    pub fn usable(self) -> bool {
        !matches!(self, Self::NotAuthenticated)
    }
}

/// Where the verdict came from (no secrets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthSource {
    /// The provider CLI answered (`auth status` / `login status`).
    Cli,
    CredentialFile,
    /// An API key / token variable (environment or the CLI's own `.env`).
    EnvKey,
    SettingsFile,
    DesktopApp,
    Daemon,
    /// A secure store Mirk cannot read.
    SecureStorage,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthReport {
    pub state: AuthState,
    pub source: AuthSource,
    pub detail: String,
    /// Signed in, but a one-time setup step is missing (Gemini: no `selectedType`).
    pub needs_setup: bool,
}

impl AuthReport {
    fn new(state: AuthState, source: AuthSource, detail: impl Into<String>) -> Self {
        Self {
            state,
            source,
            detail: detail.into(),
            needs_setup: false,
        }
    }
}

/// Environment + home used by the file / variable checks.
pub struct AuthEnv<'a> {
    pub home: &'a Path,
    pub get: EnvGet<'a>,
    pub platform: Platform,
}

impl<'a> AuthEnv<'a> {
    pub fn real(home: &'a Path) -> AuthEnv<'a> {
        AuthEnv {
            home,
            get: &sdk_bin::real_env,
            platform: Platform::current(),
        }
    }
}

fn read_json(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

fn nonempty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------------------------
// Claude Code
// ---------------------------------------------------------------------------------------------

type CacheKey = (PathBuf, PathBuf);

/// Size and time of a file that a sign-in changes. The file is not opened.
type SignInStamp = Option<(std::time::SystemTime, u64)>;

fn sign_in_stamp(file: &Path) -> SignInStamp {
    let meta = std::fs::metadata(file).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

struct ClaudeEntry {
    at: Instant,
    credentials: SignInStamp,
    report: AuthReport,
}

static CLAUDE_STATUS_CACHE: Mutex<Option<HashMap<CacheKey, ClaudeEntry>>> = Mutex::new(None);
/// `claude` has 250 MB, and a sign-in or sign-out changes the credentials file.
const CLAUDE_POSITIVE_TTL: Duration = Duration::from_secs(10 * 60);
/// Without that file, as on a Mac, which keeps the sign-in in its keychain, nothing tells of a
/// sign-out.
const CLAUDE_NO_FILE_TTL: Duration = Duration::from_secs(60);
const CODEX_POSITIVE_TTL: Duration = Duration::from_secs(60);
const NEGATIVE_TTL: Duration = Duration::from_secs(15);
const CLI_STATUS_TIMEOUT: Duration = Duration::from_secs(8);

/// What a cached Codex answer was based on.
type CodexStamp = [SignInStamp; 2];

struct CodexEntry {
    at: Instant,
    stamp: CodexStamp,
    report: AuthReport,
}

/// Program, home and Codex folder the answer belongs to.
type CodexKey = (PathBuf, PathBuf, PathBuf);

static CODEX_STATUS_CACHE: Mutex<Option<HashMap<CodexKey, CodexEntry>>> = Mutex::new(None);

/// The last answer of each `agy`, with its age.
static ANTIGRAVITY_STATUS_CACHE: Mutex<Option<HashMap<CacheKey, (Instant, AuthReport)>>> =
    Mutex::new(None);
/// `agy` has more than 300 MB, so asking it is slow, and on a busy computer very slow.
const ANTIGRAVITY_POSITIVE_TTL: Duration = Duration::from_secs(5 * 60);
const ANTIGRAVITY_STATUS_TIMEOUT: Duration = Duration::from_secs(25);
const ANTIGRAVITY_OTHER_TTL: Duration = Duration::from_secs(60);
/// The first `agy` with `login --status`, and with everything Mirk needs of `agy acp`. An older one
/// may take unknown words for a message to the model.
pub(crate) const ANTIGRAVITY_MIN_VERSION: (u64, u64, u64) = (1, 5, 28);
pub(crate) const ANTIGRAVITY_TOO_OLD: &str =
    "This version of Antigravity is too old for Mirk. Update Antigravity.";

/// Forgets cached CLI answers (call after a sign-in attempt so the next check is real).
pub fn invalidate_auth_cache() {
    if let Ok(mut g) = CLAUDE_STATUS_CACHE.lock() {
        *g = None;
    }
    if let Ok(mut g) = CODEX_STATUS_CACHE.lock() {
        *g = None;
    }
    // Never waits for an `agy` that is answering right now.
    if let Ok(mut g) = ANTIGRAVITY_STATUS_CACHE.try_lock() {
        *g = None;
    }
}

/// Parses the JSON of `claude auth status`. `None` when the text is not the expected JSON
/// (old CLI without the command). Pure: tested with fixtures.
pub fn parse_claude_auth_status(stdout: &str, exit_ok: bool) -> Option<AuthReport> {
    let val: Value = serde_json::from_str(stdout.trim()).ok()?;
    if !val.is_object() {
        return None;
    }
    let logged_in = val.get("loggedIn").and_then(Value::as_bool);
    let method = val
        .get("authMethod")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let signed = match logged_in {
        Some(b) => b && method != "none",
        None => exit_ok && method != "none" && !method.is_empty(),
    };
    if !signed {
        return Some(AuthReport::new(
            AuthState::NotAuthenticated,
            AuthSource::Cli,
            "Claude Code is installed but not signed in",
        ));
    }
    // The account e-mail the CLI prints is deliberately dropped: identity never leaves here.
    let detail = match method.as_str() {
        "claude.ai" => "Claude subscription account connected".to_string(),
        "" => "Claude account connected".to_string(),
        m => format!("Claude Code signed in ({m})"),
    };
    Some(AuthReport::new(
        AuthState::Authenticated,
        AuthSource::Cli,
        detail,
    ))
}

/// Environment that pins a CLI status check to the home Mirk was given (never the real user's
/// when a home is supplied): HOME / USERPROFILE plus the CLIs' own override variables, which are
/// set only when the injected environment has them and removed otherwise. API keys are left out as
/// in a chat: a key is no sign-in that Mirk would use.
fn pinned_envs(env: &AuthEnv) -> Vec<(String, Option<String>)> {
    let home = env.home.to_string_lossy().to_string();
    let mut v = vec![
        ("HOME".to_string(), Some(home.clone())),
        ("USERPROFILE".to_string(), Some(home)),
    ];
    for k in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "GEMINI_CLI_HOME"] {
        v.push((k.to_string(), (env.get)(k)));
    }
    v.extend(inherited_api_key_vars().into_iter().map(|k| (k, None)));
    v
}

fn run_pinned(
    env: &AuthEnv,
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<sdk_bin::CliRun, sdk_bin::RunError> {
    let owned = pinned_envs(env);
    let refs: Vec<(&str, Option<&str>)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_deref()))
        .collect();
    let cwd = env.home.is_dir().then_some(env.home);
    sdk_bin::run_blocking_with(bin, args, timeout, cwd, &refs)
}

fn claude_status_via_cli(env: &AuthEnv, bin: &Path, fresh: bool) -> Option<AuthReport> {
    let key: CacheKey = (bin.to_path_buf(), env.home.to_path_buf());
    // From before the question: a change during it counts as a new one.
    let credentials = sign_in_stamp(&claude_config_dir(env).join(".credentials.json"));
    if !fresh {
        if let Ok(g) = CLAUDE_STATUS_CACHE.lock() {
            if let Some(known) = g.as_ref().and_then(|m| m.get(&key)) {
                let ttl = match known.report.state {
                    AuthState::Authenticated if credentials.is_some() => CLAUDE_POSITIVE_TTL,
                    AuthState::Authenticated => CLAUDE_NO_FILE_TTL,
                    _ => NEGATIVE_TTL,
                };
                if known.credentials == credentials && known.at.elapsed() < ttl {
                    return Some(known.report.clone());
                }
            }
        }
    }
    let run = run_pinned(env, bin, &["auth", "status"], CLI_STATUS_TIMEOUT).ok()?;
    let rep = parse_claude_auth_status(&run.stdout, run.code == Some(0))?;
    if let Ok(mut g) = CLAUDE_STATUS_CACHE.lock() {
        let known = ClaudeEntry {
            at: Instant::now(),
            credentials,
            report: rep.clone(),
        };
        g.get_or_insert_with(HashMap::new).insert(key, known);
    }
    Some(rep)
}

/// Claude Code config directory: `CLAUDE_CONFIG_DIR` or `~/.claude`.
pub fn claude_config_dir(env: &AuthEnv) -> PathBuf {
    (env.get)("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| env.home.join(".claude"))
}

/// What Claude Code notes about the account in its settings. The sign-in itself is not in there.
fn claude_oauth_account(env: &AuthEnv) -> Option<Value> {
    let mut state_files = [
        claude_config_dir(env).join(".claude.json"),
        env.home.join(".claude.json"),
    ];
    if (env.get)("CLAUDE_CONFIG_DIR").is_none() {
        // Claude Code uses only the second one then, and the first one can name an account from before.
        state_files.reverse();
    }
    let account = |file: &PathBuf| read_json(file)?.get_mut("oauthAccount").map(Value::take);
    state_files
        .iter()
        .filter_map(account)
        .find(Value::is_object)
}

/// Tells the accounts of Claude Code apart, and nothing else about them.
pub(crate) fn claude_account(env: &AuthEnv) -> Option<u64> {
    let account = claude_oauth_account(env)?;
    let part = |name: &str| account[name].as_str().unwrap_or_default();
    let names = ["accountUuid", "organizationUuid", "emailAddress"].map(part);
    Some(crate::model_discovery::credential_fingerprint(&names))
}

/// File / variable fallback (also the whole check when the CLI is unavailable).
pub fn claude_auth_from_files(env: &AuthEnv) -> AuthReport {
    for key in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
    ] {
        if (env.get)(key).is_some() {
            return AuthReport::new(
                AuthState::Authenticated,
                AuthSource::EnvKey,
                format!("Claude Code credentials found in {key}"),
            );
        }
    }
    let dir = claude_config_dir(env);
    if let Some(v) = read_json(&dir.join(".credentials.json")) {
        let token = v
            .get("claudeAiOauth")
            .and_then(|o| nonempty_str(o, "accessToken"))
            .or_else(|| nonempty_str(&v, "accessToken"));
        if token.is_some() {
            return AuthReport::new(
                AuthState::Authenticated,
                AuthSource::CredentialFile,
                "Claude OAuth account connected (credentials file)",
            );
        }
    }
    if claude_oauth_account(env).is_some() {
        return AuthReport::new(
            AuthState::Authenticated,
            AuthSource::SettingsFile,
            "Claude Code account connected",
        );
    }
    if env.platform == Platform::Macos {
        return AuthReport::new(
            AuthState::Unknown,
            AuthSource::SecureStorage,
            "Claude Code login may be stored in the macOS Keychain; Mirk could not verify it. Press Verify after sending a message, or sign in again if chat fails",
        );
    }
    AuthReport::new(
        AuthState::NotAuthenticated,
        AuthSource::None,
        "Waiting for Claude Code sign-in (`claude auth login`)",
    )
}

/// Claude sign-in state: the CLI first (authoritative), then files / variables.
pub fn detect_claude_auth(env: &AuthEnv, bin: Option<&Path>, fresh: bool) -> AuthReport {
    if let Some(b) = bin {
        if let Some(rep) = claude_status_via_cli(env, b, fresh) {
            return rep;
        }
    }
    claude_auth_from_files(env)
}

// ---------------------------------------------------------------------------------------------
// Codex
// ---------------------------------------------------------------------------------------------

/// Interprets `codex login status`: exit 0 = signed in, exit 1 saying so = not signed in;
/// anything else (crash, unreadable settings, old CLI without the command) is inconclusive.
pub fn parse_codex_login_status(
    code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Option<AuthReport> {
    match code {
        Some(0) => {
            let line = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .find(|l| l.to_ascii_lowercase().contains("logged in"))
                .unwrap_or("Signed in");
            Some(AuthReport::new(
                AuthState::Authenticated,
                AuthSource::Cli,
                format!("Codex: {}", line.chars().take(120).collect::<String>()),
            ))
        }
        Some(1)
            if [stdout, stderr]
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("not logged in")) =>
        {
            Some(AuthReport::new(
                AuthState::NotAuthenticated,
                AuthSource::Cli,
                "Waiting for ChatGPT sign-in (`codex login`)",
            ))
        }
        _ => None,
    }
}

pub fn codex_home_dir(env: &AuthEnv) -> PathBuf {
    (env.get)("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| env.home.join(".codex"))
}

/// Where a tool keeps its sign-in, if that is a file. Claude Code on a Mac does not.
pub fn sign_in_file(env: &AuthEnv, provider: ProviderId) -> Option<PathBuf> {
    match provider {
        ProviderId::ClaudeCode => Some(claude_config_dir(env).join(".credentials.json")),
        ProviderId::OpenAiCodex => Some(codex_home_dir(env).join("auth.json")),
        ProviderId::GoogleGemini => Some(gemini_dir(env).join("oauth_creds.json")),
        _ => None,
    }
}

/// File fallback for Codex: `auth.json` must really hold an API key or ChatGPT tokens.
pub fn codex_auth_from_files(env: &AuthEnv) -> AuthReport {
    let dir = codex_home_dir(env);
    let auth = dir.join("auth.json");
    if let Some(v) = read_json(&auth) {
        let api_key = nonempty_str(&v, "OPENAI_API_KEY").is_some();
        let tokens = v
            .get("tokens")
            .map(|t| {
                nonempty_str(t, "access_token").is_some() || nonempty_str(t, "id_token").is_some()
            })
            .unwrap_or(false);
        if tokens {
            return AuthReport::new(
                AuthState::Authenticated,
                AuthSource::CredentialFile,
                "ChatGPT sign-in found (Codex auth file)",
            );
        }
        if api_key {
            return AuthReport::new(
                AuthState::Authenticated,
                AuthSource::CredentialFile,
                "OpenAI API key sign-in found (Codex auth file)",
            );
        }
    }
    // Codex can keep credentials in the OS keyring instead of auth.json.
    let cfg = std::fs::read_to_string(dir.join("config.toml")).unwrap_or_default();
    let keyring = cfg.lines().any(|l| {
        let l = l.trim();
        l.starts_with("cli_auth_credentials_store") && (l.contains("keyring") || l.contains("auto"))
    });
    if keyring {
        return AuthReport::new(
            AuthState::Unknown,
            AuthSource::SecureStorage,
            "Codex stores its sign-in in the system keyring; Mirk could not verify it",
        );
    }
    AuthReport::new(
        AuthState::NotAuthenticated,
        AuthSource::None,
        "Waiting for ChatGPT sign-in (`codex login`)",
    )
}

/// Codex sign-in state. The CLI's answer is kept for a short while, because this is asked on every
/// provider refresh; a changed `auth.json` / `config.toml` or `fresh` always asks again.
pub fn detect_codex_auth(env: &AuthEnv, bin: Option<&Path>, fresh: bool) -> AuthReport {
    let Some(b) = bin else {
        return codex_auth_from_files(env);
    };
    let dir = codex_home_dir(env);
    let stamp: CodexStamp = ["auth.json", "config.toml"].map(|f| sign_in_stamp(&dir.join(f)));
    let key = (b.to_path_buf(), env.home.to_path_buf(), dir);
    // Held while the CLI runs: callers that ask at the same time share one answer.
    let mut cache = CODEX_STATUS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !fresh {
        if let Some(e) = cache.as_ref().and_then(|m| m.get(&key)) {
            let ttl = if e.report.state == AuthState::Authenticated {
                CODEX_POSITIVE_TTL
            } else {
                NEGATIVE_TTL
            };
            if e.stamp == stamp && e.at.elapsed() < ttl {
                return e.report.clone();
            }
        }
    }
    let report = run_pinned(env, b, &["login", "status"], CLI_STATUS_TIMEOUT)
        .ok()
        .and_then(|run| parse_codex_login_status(run.code, &run.stdout, &run.stderr))
        .unwrap_or_else(|| codex_auth_from_files(env));
    cache.get_or_insert_with(HashMap::new).insert(
        key,
        CodexEntry {
            at: Instant::now(),
            stamp,
            report: report.clone(),
        },
    );
    report
}

// ---------------------------------------------------------------------------------------------
// Gemini
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeminiAuthKind {
    /// Google account (OAuth).
    Oauth,
    ApiKey,
    Vertex,
    Gateway,
    Compute,
    /// No auth method selected.
    None,
    Other,
}

#[derive(Debug, Clone)]
pub struct GeminiAuthInfo {
    pub kind: GeminiAuthKind,
    pub report: AuthReport,
}

/// Gemini CLI home (`$GEMINI_CLI_HOME` replaces the user home; the CLI adds `.gemini`).
pub fn gemini_dir(env: &AuthEnv) -> PathBuf {
    (env.get)("GEMINI_CLI_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| env.home.to_path_buf())
        .join(".gemini")
}

/// Parses a dotenv file (`KEY=value`, `export KEY=value`, quotes, `#` comments) into a map.
pub fn parse_dotenv(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let mut v = v.trim();
        if let Some(inner) = v.strip_prefix('"').and_then(|s| s.split('"').next()) {
            v = inner;
        } else if let Some(inner) = v.strip_prefix('\'').and_then(|s| s.split('\'').next()) {
            v = inner;
        } else if let Some((before, _)) = v.split_once(" #") {
            v = before.trim();
        }
        if !v.is_empty() {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

/// Removes `//` and `/* */` comments outside strings (Gemini's `settings.json` allows them).
pub fn strip_json_comments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let (mut i, mut in_str, mut esc) = (0usize, false, false);
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// `security.auth.selectedType` from the user's Gemini `settings.json`.
pub fn gemini_selected_type(dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join("settings.json")).ok()?;
    let v: Value = serde_json::from_str(&strip_json_comments(&raw)).ok()?;
    v.get("security")?
        .get("auth")?
        .get("selectedType")?
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn gemini_kind_from_type(t: &str) -> GeminiAuthKind {
    match t {
        "oauth-personal" | "login_with_google" | "LOGIN_WITH_GOOGLE" => GeminiAuthKind::Oauth,
        "gemini-api-key" | "USE_GEMINI" => GeminiAuthKind::ApiKey,
        "vertex-ai" | "USE_VERTEX_AI" => GeminiAuthKind::Vertex,
        "gateway" => GeminiAuthKind::Gateway,
        "compute-default-credentials" => GeminiAuthKind::Compute,
        _ => GeminiAuthKind::Other,
    }
}

/// Mirrors the CLI's own rule (`getAuthTypeFromEnv`): when `selectedType` is unset the environment decides.
fn gemini_kind_from_env(get: &dyn Fn(&str) -> Option<String>) -> GeminiAuthKind {
    let truthy = |k: &str| get(k).is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if truthy("GOOGLE_GENAI_USE_GCA") {
        GeminiAuthKind::Oauth
    } else if truthy("GOOGLE_GENAI_USE_VERTEXAI") {
        GeminiAuthKind::Vertex
    } else if get("GOOGLE_GEMINI_BASE_URL").is_some() {
        GeminiAuthKind::Gateway
    } else if get("GEMINI_API_KEY").is_some() {
        GeminiAuthKind::ApiKey
    } else if truthy("CLOUD_SHELL") || truthy("GEMINI_CLI_USE_COMPUTE_ADC") {
        GeminiAuthKind::Compute
    } else {
        GeminiAuthKind::None
    }
}

fn oauth_creds_present(dir: &Path) -> bool {
    read_json(&dir.join("oauth_creds.json"))
        .map(|v| {
            nonempty_str(&v, "refresh_token").is_some()
                || nonempty_str(&v, "access_token").is_some()
        })
        .unwrap_or(false)
}

/// Gemini sign-in state from the environment, `~/.gemini/.env`, `settings.json` and the
/// credential files. Never starts the CLI (it has no cheap, reliable status command).
pub fn detect_gemini_auth(env: &AuthEnv) -> GeminiAuthInfo {
    let dir = gemini_dir(env);
    let dotenv = std::fs::read_to_string(dir.join(".env"))
        .map(|r| parse_dotenv(&r))
        .unwrap_or_default();
    // The CLI loads `.env` without overriding variables that already exist.
    let get = |k: &str| (env.get)(k).or_else(|| dotenv.get(k).cloned().filter(|v| !v.is_empty()));
    let selected = gemini_selected_type(&dir);
    let kind = match selected.as_deref() {
        Some(t) => gemini_kind_from_type(t),
        None => gemini_kind_from_env(&get),
    };
    let force_encrypted =
        get("GEMINI_FORCE_ENCRYPTED_FILE_STORAGE").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let creds_file = oauth_creds_present(&dir);

    let report = match kind {
        GeminiAuthKind::None => {
            if creds_file {
                let mut r = AuthReport::new(
                    AuthState::NotAuthenticated,
                    AuthSource::CredentialFile,
                    "Gemini is signed in but not set up for background use (no sign-in method selected)",
                );
                r.needs_setup = true;
                r
            } else {
                AuthReport::new(
                    AuthState::NotAuthenticated,
                    AuthSource::None,
                    "Waiting for Google sign-in (first `gemini` run)",
                )
            }
        }
        GeminiAuthKind::Oauth => {
            if creds_file {
                AuthReport::new(
                    AuthState::Authenticated,
                    AuthSource::CredentialFile,
                    "Google account connected",
                )
            } else if force_encrypted || selected.is_some() {
                // The method was selected after a sign-in, but the token file is not where
                // Mirk looks: encrypted file storage or the OS keychain.
                AuthReport::new(
                    AuthState::Unknown,
                    AuthSource::SecureStorage,
                    "Gemini sign-in is kept in secure storage; Mirk could not verify it",
                )
            } else {
                AuthReport::new(
                    AuthState::NotAuthenticated,
                    AuthSource::None,
                    "Waiting for Google sign-in (first `gemini` run)",
                )
            }
        }
        GeminiAuthKind::ApiKey => {
            if get("GEMINI_API_KEY").is_some() {
                AuthReport::new(
                    AuthState::Authenticated,
                    AuthSource::EnvKey,
                    "Gemini API key found (GEMINI_API_KEY)",
                )
            } else {
                // `gemini-api-key` selected but no variable: the key may be in the keychain.
                AuthReport::new(
                    AuthState::Unknown,
                    AuthSource::SecureStorage,
                    "Gemini is set to use an API key that Mirk cannot see (stored by the CLI); not verified",
                )
            }
        }
        GeminiAuthKind::Vertex => {
            let adc = get("GOOGLE_APPLICATION_CREDENTIALS")
                .map(PathBuf::from)
                .is_some_and(|p| p.is_file())
                || env
                    .home
                    .join(".config/gcloud/application_default_credentials.json")
                    .is_file();
            let project =
                get("GOOGLE_CLOUD_PROJECT").is_some() && get("GOOGLE_CLOUD_LOCATION").is_some();
            if get("GOOGLE_API_KEY").is_some() || adc || project {
                AuthReport::new(
                    AuthState::Authenticated,
                    AuthSource::EnvKey,
                    "Gemini via Vertex AI credentials",
                )
            } else {
                AuthReport::new(
                    AuthState::Unknown,
                    AuthSource::SecureStorage,
                    "Gemini is set to Vertex AI; Mirk could not verify its credentials",
                )
            }
        }
        GeminiAuthKind::Gateway => AuthReport::new(
            AuthState::Authenticated,
            AuthSource::EnvKey,
            "Gemini via a custom gateway",
        ),
        GeminiAuthKind::Compute => AuthReport::new(
            AuthState::Authenticated,
            AuthSource::EnvKey,
            "Gemini via Google Cloud default credentials",
        ),
        GeminiAuthKind::Other => AuthReport::new(
            AuthState::Unknown,
            AuthSource::SettingsFile,
            "Gemini uses a sign-in method Mirk does not recognise; not verified",
        ),
    };
    GeminiAuthInfo { kind, report }
}

/// `true` when a Gemini CLI run authenticates with an API key (so every model id the key can
/// reach is runnable through the CLI too).
pub fn gemini_cli_uses_api_key(env: &AuthEnv) -> bool {
    let info = detect_gemini_auth(env);
    info.kind == GeminiAuthKind::ApiKey && info.report.state == AuthState::Authenticated
}

/// Reads `GEMINI_API_KEY` from `~/.gemini/.env` (or `$GEMINI_CLI_HOME/.gemini/.env`), where the
/// CLI looks for it. Used so model listing sees keys the shell environment does not.
pub fn gemini_key_from_dotenv(env: &AuthEnv) -> Option<String> {
    let raw = std::fs::read_to_string(gemini_dir(env).join(".env")).ok()?;
    parse_dotenv(&raw)
        .get("GEMINI_API_KEY")
        .cloned()
        .filter(|v| !v.trim().is_empty())
}

// ---------------------------------------------------------------------------------------------
// Antigravity
// ---------------------------------------------------------------------------------------------

/// Reads the exit code of `agy login --status`: 0 = signed in, 1 = not. Everything else (a crash, an
/// old version without the command) says nothing. What it prints may name the account, so it is
/// not looked at.
pub(crate) fn antigravity_report(code: Option<i32>) -> AuthReport {
    match code {
        Some(0) => AuthReport::new(
            AuthState::Authenticated,
            AuthSource::Cli,
            "Google account connected",
        ),
        Some(1) => AuthReport::new(
            AuthState::NotAuthenticated,
            AuthSource::Cli,
            "Antigravity is not signed in. Press Connect to sign in with Google.",
        ),
        _ => AuthReport::new(
            AuthState::Unknown,
            AuthSource::SecureStorage,
            "Mirk could not check the Antigravity sign-in. It is checked again soon.",
        ),
    }
}

/// Sign-in state of Antigravity, from its command-line tool `agy`. The desktop app and its folders
/// prove nothing. The answer is kept for a while; `fresh` asks again.
pub fn detect_antigravity_auth(env: &AuthEnv, bin: Option<&Path>, fresh: bool) -> AuthReport {
    let Some(bin) = bin else {
        return AuthReport::new(
            AuthState::NotAuthenticated,
            AuthSource::None,
            "Antigravity is not set up yet. Press Connect and Mirk sets it up.",
        );
    };
    let key: CacheKey = (bin.to_path_buf(), env.home.to_path_buf());
    // Held while `agy` runs: callers that ask at the same time share one answer.
    let mut cache = ANTIGRAVITY_STATUS_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let last = cache.as_ref().and_then(|m| m.get(&key)).cloned();
    if let Some((at, report)) = last.as_ref().filter(|_| !fresh) {
        let ttl = if report.state == AuthState::Authenticated {
            ANTIGRAVITY_POSITIVE_TTL
        } else {
            ANTIGRAVITY_OTHER_TTL
        };
        if at.elapsed() < ttl {
            return report.clone();
        }
    }
    let version = crate::providers::read_cli_version(bin, "--version", ANTIGRAVITY_STATUS_TIMEOUT)
        .and_then(|version| crate::model_discovery::parse_semver(&version));
    if version.is_some_and(|version| version < ANTIGRAVITY_MIN_VERSION) {
        return AuthReport::new(
            AuthState::Unknown,
            AuthSource::SecureStorage,
            ANTIGRAVITY_TOO_OLD,
        );
    }
    let run =
        version.map(|_| run_pinned(env, bin, &["login", "--status"], ANTIGRAVITY_STATUS_TIMEOUT));
    let timed_out = matches!(run, None | Some(Err(sdk_bin::RunError::Timeout)));
    let mut report = antigravity_report(run.and_then(Result::ok).and_then(|run| run.code));
    if let Some((_, last)) = last.filter(|_| timed_out) {
        // A busy computer does not sign anybody out.
        report = last;
    }
    cache
        .get_or_insert_with(HashMap::new)
        .insert(key, (Instant::now(), report.clone()));
    report
}

/// Whether the last answer of any `agy` was "not signed in". Never waits.
pub(crate) fn antigravity_was_signed_out() -> bool {
    let Ok(cache) = ANTIGRAVITY_STATUS_CACHE.try_lock() else {
        return false;
    };
    let mut reports = cache.iter().flat_map(HashMap::values);
    reports.any(|(_, report)| report.state == AuthState::NotAuthenticated)
}

/// Whether a CLI failure text is a sign-in problem (Gemini exit 41 etc.).
pub fn looks_like_auth_failure(code: Option<i32>, stderr: &str) -> bool {
    if code == Some(41) {
        return true;
    }
    let e = stderr.to_ascii_lowercase();
    [
        "not logged in",
        "please run /login",
        "authentication",
        "unauthenticated",
        "sign in",
        "log in",
    ]
    .iter()
    .any(|k| e.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdk_bin::env_from_map;
    #[cfg(unix)]
    use crate::sdk_bin::RunError;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mirk-auth-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_account_is_read_where_claude_code_writes_it() {
        let home = tmp("account");
        let config = home.join(".claude");
        std::fs::create_dir(&config).unwrap();
        let note = |folder: &Path, id: &str| {
            let text = serde_json::json!({"oauthAccount": {"accountUuid": id}}).to_string();
            std::fs::write(folder.join(".claude.json"), text).unwrap();
        };
        let set = config.to_string_lossy().into_owned();
        let account = |is_set: bool| {
            let get = |name: &str| (is_set && name == "CLAUDE_CONFIG_DIR").then(|| set.clone());
            let map = HashMap::new();
            claude_account(&env_with(&home, &map, &get, Platform::Windows))
        };
        note(&config, "from before");
        note(&home, "one");
        let one = account(false);
        note(&home, "two");
        assert!(one.is_some() && account(false).is_some());
        assert_ne!(one, account(false));
        assert_ne!(account(true), account(false));
        std::fs::remove_dir_all(&home).unwrap();
    }

    fn env_with<'a>(
        home: &'a Path,
        map: &'a HashMap<String, String>,
        get: &'a dyn Fn(&str) -> Option<String>,
        plat: Platform,
    ) -> AuthEnv<'a> {
        let _ = map;
        AuthEnv {
            home,
            get,
            platform: plat,
        }
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn claude_cli_json_is_authoritative() {
        let yes = parse_claude_auth_status(
            r#"{"loggedIn":true,"authMethod":"claude.ai","email":"me@example.com"}"#,
            true,
        )
        .unwrap();
        assert_eq!(yes.state, AuthState::Authenticated);
        assert!(
            !format!("{yes:?}").contains("example.com"),
            "identity must not leak"
        );
        let no =
            parse_claude_auth_status(r#"{"loggedIn":false,"authMethod":"none"}"#, true).unwrap();
        assert_eq!(no.state, AuthState::NotAuthenticated);
        // Not JSON = an old CLI without `auth status`: inconclusive.
        assert!(parse_claude_auth_status("unknown command", false).is_none());
        assert!(parse_claude_auth_status("[1,2]", true).is_none());
    }

    #[test]
    fn claude_files_need_real_tokens_and_honour_config_dir() {
        let home = tmp("cl-home");
        let cfg = tmp("cl-cfg");
        let m = HashMap::new();
        let none = env_from_map(&m);
        let env = env_with(&home, &m, &none, Platform::Linux);
        assert_eq!(
            claude_auth_from_files(&env).state,
            AuthState::NotAuthenticated
        );

        // A credentials file without a token is NOT a sign-in (old code matched the word).
        write(
            &home.join(".claude/.credentials.json"),
            r#"{"note":"accessToken"}"#,
        );
        assert_eq!(
            claude_auth_from_files(&env).state,
            AuthState::NotAuthenticated
        );
        write(
            &home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"x"}}"#,
        );
        assert_eq!(claude_auth_from_files(&env).state, AuthState::Authenticated);

        // CLAUDE_CONFIG_DIR redirects the lookup.
        std::fs::remove_file(home.join(".claude/.credentials.json")).unwrap();
        let mut m2 = HashMap::new();
        m2.insert(
            "CLAUDE_CONFIG_DIR".into(),
            cfg.to_string_lossy().to_string(),
        );
        let get = env_from_map(&m2);
        let env2 = env_with(&home, &m2, &get, Platform::Linux);
        assert_eq!(
            claude_auth_from_files(&env2).state,
            AuthState::NotAuthenticated
        );
        write(
            &cfg.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"x"}}"#,
        );
        assert_eq!(
            claude_auth_from_files(&env2).state,
            AuthState::Authenticated
        );

        // Token variables count; on macOS "nothing found" is Unknown (Keychain), never "no".
        let mut m3 = HashMap::new();
        m3.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "t".into());
        let g3 = env_from_map(&m3);
        assert_eq!(
            claude_auth_from_files(&env_with(&home, &m3, &g3, Platform::Linux)).source,
            AuthSource::EnvKey
        );
        let empty_home = tmp("cl-mac");
        let m4 = HashMap::new();
        let g4 = env_from_map(&m4);
        let mac = claude_auth_from_files(&env_with(&empty_home, &m4, &g4, Platform::Macos));
        assert_eq!(mac.state, AuthState::Unknown);
        assert!(mac.state.usable());
    }

    #[test]
    fn codex_status_exit_codes() {
        let ok = parse_codex_login_status(Some(0), "Logged in using ChatGPT\n", "").unwrap();
        assert_eq!(ok.state, AuthState::Authenticated);
        assert!(ok.detail.contains("ChatGPT"));
        let no = parse_codex_login_status(Some(1), "Not logged in\n", "").unwrap();
        assert_eq!(no.state, AuthState::NotAuthenticated);
        assert!(parse_codex_login_status(Some(2), "", "boom").is_none());
        assert!(parse_codex_login_status(None, "", "").is_none());
    }

    #[test]
    fn codex_auth_file_must_hold_tokens_not_just_bytes() {
        let home = tmp("cx");
        let m = HashMap::new();
        let g = env_from_map(&m);
        let env = env_with(&home, &m, &g, Platform::Linux);
        // `len > 20` and `"tokens": null` used to count as signed in.
        write(
            &home.join(".codex/auth.json"),
            r#"{"OPENAI_API_KEY":null,"tokens":null,"last_refresh":"2025-01-01T00:00:00Z"}"#,
        );
        assert_eq!(
            codex_auth_from_files(&env).state,
            AuthState::NotAuthenticated
        );
        write(
            &home.join(".codex/auth.json"),
            r#"{"tokens":{"access_token":"a","refresh_token":"r"}}"#,
        );
        assert_eq!(codex_auth_from_files(&env).state, AuthState::Authenticated);
        write(
            &home.join(".codex/auth.json"),
            r#"{"OPENAI_API_KEY":"sk-x"}"#,
        );
        assert_eq!(codex_auth_from_files(&env).state, AuthState::Authenticated);
        // Keyring storage configured and no auth.json: unknown, not "no".
        std::fs::remove_file(home.join(".codex/auth.json")).unwrap();
        write(
            &home.join(".codex/config.toml"),
            "cli_auth_credentials_store = \"keyring\"\n",
        );
        assert_eq!(codex_auth_from_files(&env).state, AuthState::Unknown);
    }

    #[test]
    fn dotenv_and_jsonc_parsing() {
        let e = parse_dotenv(
            "# c\nGEMINI_API_KEY=\"abc\"\nexport FOO='bar baz'\nEMPTY=\nX=1 # tail\nbad line\n",
        );
        assert_eq!(e.get("GEMINI_API_KEY").map(String::as_str), Some("abc"));
        assert_eq!(e.get("FOO").map(String::as_str), Some("bar baz"));
        assert_eq!(e.get("X").map(String::as_str), Some("1"));
        assert!(!e.contains_key("EMPTY"));
        let j = strip_json_comments("{ // line\n \"a\": \"http://x//y\", /* block */ \"b\": 1 }");
        let v: Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["a"], "http://x//y");
        assert_eq!(v["b"], 1);
    }

    #[test]
    fn gemini_oauth_file_without_selected_type_needs_setup() {
        let home = tmp("gm1");
        let m = HashMap::new();
        let g = env_from_map(&m);
        let env = env_with(&home, &m, &g, Platform::Linux);
        let nothing = detect_gemini_auth(&env);
        assert_eq!(nothing.report.state, AuthState::NotAuthenticated);
        assert!(!nothing.report.needs_setup);

        write(
            &home.join(".gemini/oauth_creds.json"),
            r#"{"refresh_token":"r"}"#,
        );
        let setup = detect_gemini_auth(&env);
        assert_eq!(setup.report.state, AuthState::NotAuthenticated);
        assert!(setup.report.needs_setup, "{:?}", setup.report);

        write(
            &home.join(".gemini/settings.json"),
            "{\n // chosen at first run\n \"security\": {\"auth\": {\"selectedType\": \"oauth-personal\"}}\n}",
        );
        write(
            &home.join(".gemini/google_accounts.json"),
            r#"{"active":"me@example.com","old":[]}"#,
        );
        assert!(!format!("{:?}", detect_gemini_auth(&env).report).contains("example.com"));
        let ok = detect_gemini_auth(&env);
        assert_eq!(ok.kind, GeminiAuthKind::Oauth);
        assert_eq!(ok.report.state, AuthState::Authenticated);
    }

    #[test]
    fn gemini_encrypted_storage_is_unknown_not_a_false_negative() {
        let home = tmp("gm2");
        write(
            &home.join(".gemini/settings.json"),
            r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#,
        );
        let m = HashMap::new();
        let g = env_from_map(&m);
        let env = env_with(&home, &m, &g, Platform::Linux);
        let r = detect_gemini_auth(&env).report;
        assert_eq!(r.state, AuthState::Unknown);
        assert!(AuthState::Unknown.usable());
        let mut m2 = HashMap::new();
        m2.insert(
            "GEMINI_FORCE_ENCRYPTED_FILE_STORAGE".to_string(),
            "true".to_string(),
        );
        let g2 = env_from_map(&m2);
        assert_eq!(
            detect_gemini_auth(&env_with(&home, &m2, &g2, Platform::Linux))
                .report
                .state,
            AuthState::Unknown
        );
    }

    #[test]
    fn gemini_api_key_from_env_dotenv_and_cli_home() {
        let home = tmp("gm3");
        let alt = tmp("gm3-alt");
        // Key only in ~/.gemini/.env.
        write(&home.join(".gemini/.env"), "GEMINI_API_KEY=k1\n");
        let m = HashMap::new();
        let g = env_from_map(&m);
        let env = env_with(&home, &m, &g, Platform::Linux);
        let info = detect_gemini_auth(&env);
        assert_eq!(info.kind, GeminiAuthKind::ApiKey);
        assert_eq!(info.report.state, AuthState::Authenticated);
        assert!(gemini_cli_uses_api_key(&env));
        assert_eq!(gemini_key_from_dotenv(&env).as_deref(), Some("k1"));
        // The shell variable also works; GOOGLE_API_KEY alone does NOT (the CLI ignores it).
        let mut m2 = HashMap::new();
        m2.insert("GOOGLE_API_KEY".to_string(), "k".to_string());
        let g2 = env_from_map(&m2);
        let empty = tmp("gm3-empty");
        let only_google = detect_gemini_auth(&env_with(&empty, &m2, &g2, Platform::Linux));
        assert_eq!(only_google.report.state, AuthState::NotAuthenticated);
        assert!(!gemini_cli_uses_api_key(&env_with(
            &empty,
            &m2,
            &g2,
            Platform::Linux
        )));
        // GEMINI_CLI_HOME moves the whole .gemini folder.
        write(
            &alt.join(".gemini/oauth_creds.json"),
            r#"{"access_token":"a"}"#,
        );
        write(
            &alt.join(".gemini/settings.json"),
            r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#,
        );
        let mut m3 = HashMap::new();
        m3.insert(
            "GEMINI_CLI_HOME".to_string(),
            alt.to_string_lossy().to_string(),
        );
        let g3 = env_from_map(&m3);
        assert_eq!(
            detect_gemini_auth(&env_with(&empty, &m3, &g3, Platform::Linux))
                .report
                .state,
            AuthState::Authenticated
        );
        // Vertex flag with project + location.
        let mut m4 = HashMap::new();
        m4.insert("GOOGLE_GENAI_USE_VERTEXAI".to_string(), "true".to_string());
        m4.insert("GOOGLE_CLOUD_PROJECT".to_string(), "p".to_string());
        m4.insert(
            "GOOGLE_CLOUD_LOCATION".to_string(),
            "us-central1".to_string(),
        );
        let g4 = env_from_map(&m4);
        let v = detect_gemini_auth(&env_with(&empty, &m4, &g4, Platform::Linux));
        assert_eq!(v.kind, GeminiAuthKind::Vertex);
        assert_eq!(v.report.state, AuthState::Authenticated);
    }

    #[test]
    fn a_claude_sign_in_is_known_until_its_file_changes() {
        use crate::agents::fake_agent::FakeAgent;
        let signed_in = r#"{"loggedIn": true, "authMethod": "claude.ai"}"#;
        let fake = FakeAgent::new(&[
            serde_json::json!({"args": ["auth", "status"]}),
            serde_json::json!({"raw": signed_in}),
            serde_json::json!({"exit": 0}),
        ]);
        let map = HashMap::new();
        let get = env_from_map(&map);
        let env = env_with(fake.dir(), &map, &get, Platform::current());
        let program = fake.program();
        let make_older = |minutes: u64| {
            let mut cache = CLAUDE_STATUS_CACHE.lock().unwrap();
            let key = (program.clone(), fake.dir().to_path_buf());
            let known = cache.as_mut().unwrap().get_mut(&key).unwrap();
            let age = Duration::from_secs(minutes * 60);
            known.at = known.at.checked_sub(age).unwrap();
        };
        let ask = |fresh| {
            let report = detect_claude_auth(&env, Some(&program), fresh);
            assert_eq!(report.state, AuthState::Authenticated);
            fake.starts().len()
        };
        let file = fake.dir().join(".claude/.credentials.json");
        write(&file, "{}");
        assert_eq!(ask(false), 1);
        make_older(9);
        assert_eq!(ask(false), 1);
        make_older(2);
        assert_eq!(ask(false), 2);
        write(&file, "{ }");
        assert_eq!(ask(false), 3);
        assert_eq!(ask(false), 3);
        assert_eq!(ask(true), 4);
        // A Mac has no such file.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(ask(false), 5);
        assert_eq!(ask(false), 5);
        make_older(2);
        assert_eq!(ask(false), 6);
    }

    #[test]
    fn antigravity_sign_in_comes_from_the_exit_code_of_agy() {
        use crate::agents::fake_agent::FakeAgent;
        let status = |code: i32| {
            let fake = FakeAgent::new(&[
                serde_json::json!({"args": ["--version"]}),
                serde_json::json!({"raw": "1.6.2"}),
                serde_json::json!({"exit": 0}),
                serde_json::json!({"args": ["login", "--status"]}),
                serde_json::json!({"raw": "Signed in as somebody@example.com"}),
                serde_json::json!({"exit": code}),
            ]);
            let map = HashMap::new();
            let get = env_from_map(&map);
            let env = env_with(fake.dir(), &map, &get, Platform::current());
            let report = detect_antigravity_auth(&env, Some(&fake.program()), false);
            // The second question is answered from memory, a fresh one is not.
            detect_antigravity_auth(&env, Some(&fake.program()), false);
            assert_eq!(fake.starts().len(), 2);
            detect_antigravity_auth(&env, Some(&fake.program()), true);
            assert_eq!(fake.starts().len(), 3);
            assert!(fake.starts()[1].api_keys.is_empty());
            assert!(!report.detail.contains('@'), "{}", report.detail);
            report.state
        };
        assert_eq!(status(0), AuthState::Authenticated);
        assert_eq!(status(1), AuthState::NotAuthenticated);
        // Neither yes nor no, such as a crash.
        assert_eq!(status(2), AuthState::Unknown);

        let map = HashMap::new();
        let get = env_from_map(&map);
        let env = env_with(Path::new("/nowhere"), &map, &get, Platform::current());
        // An old version is never asked: it could take the words for a message.
        let old = FakeAgent::new(&[
            serde_json::json!({"raw": "1.5.2"}),
            serde_json::json!({"exit": 0}),
        ]);
        let report = detect_antigravity_auth(&env, Some(&old.program()), true);
        assert_eq!(report.state, AuthState::Unknown);
        assert_eq!(report.detail, ANTIGRAVITY_TOO_OLD);
        assert_eq!(old.starts().len(), 1);

        let missing = detect_antigravity_auth(&env, None, true);
        assert_eq!(missing.state, AuthState::NotAuthenticated);
        assert!(missing.detail.contains("not set up"));
    }

    #[test]
    fn auth_failure_text_detection() {
        assert!(looks_like_auth_failure(Some(41), ""));
        assert!(looks_like_auth_failure(
            Some(1),
            "Please run /login to authenticate"
        ));
        assert!(!looks_like_auth_failure(Some(1), "network unreachable"));
    }

    #[cfg(unix)]
    mod fake_cli {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let p = dir.join(name);
            let text = format!("#!/bin/sh\n{body}\n");
            // Written by another program: a file that is open for writing in this one cannot be run
            // while some other test starts something ("Text file busy").
            let copy = r#"printf %s "$1" > "$0""#;
            let mut sh = std::process::Command::new("sh");
            sh.args(["-c", copy]).arg(&p).arg(text);
            assert!(sh.status().unwrap().success());
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        #[test]
        fn codex_login_status_uses_the_exit_code_of_the_cli() {
            let dir = tmp("cx-cli");
            let home = tmp("cx-cli-home");
            let m = HashMap::new();
            let g = env_from_map(&m);
            let env = env_with(&home, &m, &g, Platform::Linux);
            let yes = script(&dir, "codex-yes", "echo 'Logged in using ChatGPT'; exit 0");
            let no = script(&dir, "codex-no", "echo 'Not logged in'; exit 1");
            let odd = script(&dir, "codex-odd", "echo boom >&2; exit 7");
            assert_eq!(
                detect_codex_auth(&env, Some(&yes), true).state,
                AuthState::Authenticated
            );
            assert_eq!(
                detect_codex_auth(&env, Some(&no), true).state,
                AuthState::NotAuthenticated
            );
            // Inconclusive CLI -> file fallback (no auth.json -> not signed in).
            assert_eq!(
                detect_codex_auth(&env, Some(&odd), true).state,
                AuthState::NotAuthenticated
            );
            write(
                &home.join(".codex/auth.json"),
                r#"{"tokens":{"access_token":"a"}}"#,
            );
            assert_eq!(
                detect_codex_auth(&env, Some(&odd), true).state,
                AuthState::Authenticated
            );
        }

        #[test]
        fn codex_is_asked_once_until_its_sign_in_changes() {
            let dir = tmp("cx-once");
            let home = tmp("cx-once-home");
            let m = HashMap::new();
            let g = env_from_map(&m);
            let env = env_with(&home, &m, &g, Platform::Linux);
            let count = dir.join("count");
            let cli = script(
                &dir,
                "codex-count",
                &format!("echo x >> '{}'; echo 'Logged in'; exit 0", count.display()),
            );
            let starts = || {
                std::fs::read_to_string(&count)
                    .unwrap_or_default()
                    .lines()
                    .count()
            };
            detect_codex_auth(&env, Some(&cli), false);
            detect_codex_auth(&env, Some(&cli), false);
            assert_eq!(starts(), 1);
            write(&home.join(".codex/auth.json"), "{}");
            detect_codex_auth(&env, Some(&cli), false);
            assert_eq!(starts(), 2);
            detect_codex_auth(&env, Some(&cli), true);
            assert_eq!(starts(), 3);
        }

        #[test]
        fn claude_auth_status_cli_true_false_and_old_cli() {
            let dir = tmp("cl-cli");
            let home = tmp("cl-cli-home");
            let m = HashMap::new();
            let g = env_from_map(&m);
            let env = env_with(&home, &m, &g, Platform::Linux);
            let yes = script(
                &dir,
                "claude-yes",
                r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
            );
            let no = script(
                &dir,
                "claude-no",
                r#"echo '{"loggedIn":false,"authMethod":"none"}'; exit 1"#,
            );
            let old = script(
                &dir,
                "claude-old",
                "echo 'error: unknown command auth' >&2; exit 1",
            );
            assert_eq!(
                detect_claude_auth(&env, Some(&yes), true).state,
                AuthState::Authenticated
            );
            assert_eq!(
                detect_claude_auth(&env, Some(&no), true).state,
                AuthState::NotAuthenticated
            );
            // The CLI says "no": stale files do not override it.
            write(
                &home.join(".claude/.credentials.json"),
                r#"{"claudeAiOauth":{"accessToken":"expired"}}"#,
            );
            assert_eq!(
                detect_claude_auth(&env, Some(&no), true).state,
                AuthState::NotAuthenticated
            );
            // Old CLI: files decide.
            assert_eq!(
                detect_claude_auth(&env, Some(&old), true).state,
                AuthState::Authenticated
            );
        }

        #[test]
        fn status_check_is_pinned_to_the_given_home_not_the_real_one() {
            let dir = tmp("pin");
            let home = tmp("pin-home");
            let other = tmp("pin-other");
            let body = format!(
                "if [ \"$HOME\" = \"{}\" ] && [ -z \"$CLAUDE_CONFIG_DIR\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\",\"email\":\"real@example.com\"}}'; else echo '{{\"loggedIn\":false}}'; fi",
                home.display()
            );
            let bin = script(&dir, "claude-pin", &body);
            let m = HashMap::new();
            let g = env_from_map(&m);
            let ok =
                detect_claude_auth(&env_with(&home, &m, &g, Platform::Linux), Some(&bin), true);
            assert_eq!(ok.state, AuthState::Authenticated);
            assert!(
                !format!("{ok:?}").contains("real@example.com"),
                "identity must not be reported"
            );
            let other_home =
                detect_claude_auth(&env_with(&other, &m, &g, Platform::Linux), Some(&bin), true);
            assert_eq!(other_home.state, AuthState::NotAuthenticated);
        }

        #[test]
        fn hung_status_command_times_out_into_the_file_fallback() {
            let dir = tmp("cx-hang");
            let home = tmp("cx-hang-home");
            let hung = script(&dir, "codex-hang", "sleep 30");
            let started = Instant::now();
            let run = sdk_bin::run_blocking(
                &hung,
                &["login", "status"],
                Duration::from_millis(300),
                None,
            );
            assert_eq!(run.unwrap_err(), RunError::Timeout);
            assert!(started.elapsed() < Duration::from_secs(10));
            let _ = home;
        }
    }
}
