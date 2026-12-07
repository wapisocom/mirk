//! Live model discovery for the AI providers Mirk talks to.
//!
//! Order of truth for every provider: official "list models" endpoint (needs an API key from
//! the environment) -> the CLI's own local cache / config / aliases -> a small static fallback
//! that the UI must show as "not live". Nothing here invents scores, prices or Elo values:
//! scores only ever come from an exact BenchLM match done elsewhere.
//!
//! Safety rules enforced in this module:
//! * credentials travel only in request headers (`x-api-key`, `Authorization: Bearer`,
//!   `x-goog-api-key`), never in a URL, a log line, an error string or a serialised outcome;
//! * redirects are disabled (the key must never follow a redirect to another host);
//! * connect timeout 3 s, request timeout 8 s, at most 10 pages / 1000 models per provider;
//! * a failed run (401, 429, 5xx, timeout, bad JSON) never replaces the last good list.
//!
//! Schema notes (unverified fields are parsed defensively and optionally): Anthropic
//! `max_input_tokens` / `max_tokens` / `deprecated`, OpenAI `has_more` / `last_id` / `shutdown_date`,
//! the Codex `models_cache.json` layout and Anthropic capability objects are NOT part of any
//! verified contract; a missing or surprising field simply yields "unknown".

use crate::providers::ProviderId;
use crate::session_importer::redact_sensitive_text;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Maximum pages followed per provider and maximum models kept per provider.
pub const MAX_PAGES: usize = 10;
pub const MAX_MODELS: usize = 1000;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// Total budget for one provider (all pages).
pub const PROVIDER_BUDGET: Duration = Duration::from_secs(15);
/// Local (Ollama) per-request timeout.
pub const LOCAL_REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);
pub const SUCCESS_TTL: Duration = Duration::from_secs(15 * 60);
pub const FAILURE_TTL: Duration = Duration::from_secs(60);
pub const LOCAL_TTL: Duration = Duration::from_secs(30);
/// Forced refreshes of one provider are coalesced to at most one per this interval.
pub const MIN_FORCE_INTERVAL: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const CODEX_CACHE_STALE_AFTER: Duration = Duration::from_secs(24 * 3600);
const OLLAMA_SHOW_CONCURRENCY: usize = 4;

pub const ANTHROPIC_DEFAULT_BASE: &str = "https://api.anthropic.com";
pub const OPENAI_DEFAULT_BASE: &str = "https://api.openai.com/v1";
pub const GEMINI_DEFAULT_BASE: &str = "https://generativelanguage.googleapis.com";
pub const OLLAMA_DEFAULT_BASE: &str = "http://127.0.0.1:11434";
const ANTHROPIC_VERSION: &str = "2023-06-01";

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

/// Where a model entry came from. The UI shows this next to every model.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    /// Returned by the provider's live listing (API or local daemon) in this run.
    Live,
    /// Read from the CLI's own local cache or config file.
    CliCache,
    /// Listed just now by the provider's own CLI (`gemini models list`, `codex debug models`):
    /// the account's real list, no API key needed.
    CliList,
    /// A CLI alias that always resolves to the newest version (`opus`, `sonnet`, ...).
    Alias,
    /// The last successful live list, shown because the current attempt failed.
    LastGood,
    /// Built-in static fallback list: NOT live.
    #[default]
    Fallback,
}

impl ModelSource {
    pub fn is_live(self) -> bool {
        matches!(self, Self::Live | Self::CliList)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::CliCache => "cli_cache",
            Self::CliList => "cli_list",
            Self::Alias => "alias",
            Self::LastGood => "last_good",
            Self::Fallback => "fallback",
        }
    }
}

/// Through which path a chat with this model can actually run.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RunnableVia {
    /// Chat runs through the provider's CLI (`claude -p`, `codex`, `gemini`).
    #[default]
    Cli,
    /// Only listed through the API: a CLI subscription login may not accept this id.
    Api,
    Both,
}

impl RunnableVia {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Api => "api",
            Self::Both => "both",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiscoveredModel {
    pub api_model_id: String,
    pub display_name: String,
    #[serde(default)]
    pub context_window_tokens: Option<usize>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub supports_thinking: Option<bool>,
    #[serde(default)]
    pub deprecated: bool,
    /// Dated snapshot (`...-2025-08-07`) of a model that also has an undated alias.
    #[serde(default)]
    pub snapshot: bool,
    /// Taken from a cache file that is older than its expected refresh interval.
    #[serde(default)]
    pub stale: bool,
    pub source: ModelSource,
    pub runnable_via: RunnableVia,
    /// Stable slug to use instead of the derived one (static lists with duplicate api ids).
    #[serde(default)]
    pub slug_hint: Option<String>,
    /// Effort control, only when the provider itself reported it (`None` = not verified).
    #[serde(default)]
    pub supports_effort: Option<bool>,
    /// Effort levels the provider reported for this model (lowercase), empty when unknown.
    #[serde(default)]
    pub effort_levels: Vec<String>,
    /// One-line description the provider shows for this model.
    #[serde(default)]
    pub description: Option<String>,
}

impl DiscoveredModel {
    pub fn new(id: &str, name: &str, source: ModelSource, via: RunnableVia) -> Self {
        Self {
            api_model_id: id.to_string(),
            display_name: name.to_string(),
            context_window_tokens: None,
            max_output_tokens: None,
            supports_thinking: None,
            deprecated: false,
            snapshot: false,
            stale: false,
            source,
            runnable_via: via,
            slug_hint: None,
            supports_effort: None,
            effort_levels: Vec::new(),
            description: None,
        }
    }

    /// Default of the user's on/off switch for a model seen for the first time.
    pub fn default_enabled(&self) -> bool {
        !self.deprecated && !self.snapshot
    }
}

/// Serialisable, message-free error classification (safe to put in API responses).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryErrorKind {
    NoCredentials,
    Unauthorized,
    RateLimited,
    Network,
    Parse,
    Http,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("no credentials")]
    NoCredentials,
    #[error("unauthorized")]
    Unauthorized,
    #[error("rate limited")]
    RateLimited { retry_after: Option<Duration> },
    /// Already URL-stripped and secret-masked.
    #[error("network: {0}")]
    Network(String),
    #[error("parse: {0}")]
    Parse(String),
    #[error("http {0}")]
    Http(u16),
}

impl DiscoveryError {
    pub fn kind(&self) -> DiscoveryErrorKind {
        match self {
            Self::NoCredentials => DiscoveryErrorKind::NoCredentials,
            Self::Unauthorized => DiscoveryErrorKind::Unauthorized,
            Self::RateLimited { .. } => DiscoveryErrorKind::RateLimited,
            Self::Network(_) => DiscoveryErrorKind::Network,
            Self::Parse(_) => DiscoveryErrorKind::Parse,
            Self::Http(_) => DiscoveryErrorKind::Http,
        }
    }
}

pub trait ModelDiscovery: Send + Sync {
    fn provider(&self) -> ProviderId;
    /// Pure, no network: CLI cache, CLI config, aliases, static fallback.
    fn offline_models(&self, home: &Path) -> Vec<DiscoveredModel>;
    /// Live listing. `Err(NoCredentials)` when no API key / no daemon address applies.
    fn discover_live<'a>(
        &'a self,
        http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>>;
    /// Listing through the provider's own CLI (its sign-in, no API key): `Ok(None)` = not
    /// applicable (CLI missing, too old, no list command); `Err` = tried and failed. Must bound
    /// its own run time.
    fn discover_cli<'a>(
        &'a self,
        _home: &'a Path,
    ) -> BoxFuture<'a, Result<Option<Vec<DiscoveredModel>>, DiscoveryError>> {
        Box::pin(async { Ok(None) })
    }
    /// Whether models listed through the API can also be run by the CLI (it signs in with that
    /// same API key), so they may be selected.
    fn api_models_run_via_cli(&self, _home: &Path) -> bool {
        false
    }
    /// Whether an API key (or equivalent) is present. Never reveals the key.
    fn has_credentials(&self) -> bool {
        false
    }
    /// Non-reversible fingerprint of the credential + endpoint, used to invalidate caches
    /// when the key changes. `0` = no credential.
    fn fingerprint(&self) -> u64 {
        0
    }
}

/// Result of one discovery run for one provider. Contains no credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryOutcome {
    pub models: Vec<DiscoveredModel>,
    /// Dominant source: `Live` only if the live listing succeeded this run.
    pub source: ModelSource,
    /// Models come from an earlier run / file because the current attempt failed.
    pub stale: bool,
    pub error: Option<DiscoveryErrorKind>,
    pub fetched_at: DateTime<Utc>,
}

impl DiscoveryOutcome {
    /// True when this outcome is a successful live listing (safe to remember as "last good").
    pub fn is_live_success(&self) -> bool {
        matches!(self.source, ModelSource::Live | ModelSource::CliList) && self.error.is_none()
    }
}

// ---------------------------------------------------------------------------------------------
// Credentials (from the environment)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct ProviderCredentials {
    pub anthropic_api_key: Option<String>,
    pub openai_api_key: Option<String>,
    pub openai_base_url: Option<String>,
    pub gemini_api_key: Option<String>,
    pub ollama_host: Option<String>,
}

// Manual Debug: never print key material.
impl std::fmt::Debug for ProviderCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderCredentials")
            .field("anthropic_api_key", &self.anthropic_api_key.is_some())
            .field("openai_api_key", &self.openai_api_key.is_some())
            .field("openai_base_url", &self.openai_base_url.is_some())
            .field("gemini_api_key", &self.gemini_api_key.is_some())
            .field("ollama_host", &self.ollama_host.is_some())
            .finish()
    }
}

/// Reads `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` (+ `OPENAI_BASE_URL`), `GEMINI_API_KEY` /
/// `GOOGLE_API_KEY` and `OLLAMA_HOST` from the process environment.
pub fn credentials_from_env() -> ProviderCredentials {
    let mut c = credentials_from_lookup(|k| std::env::var(k).ok());
    if c.gemini_api_key.is_none() {
        // The Gemini CLI also reads its key from `~/.gemini/.env`.
        let home = crate::sdk_bin::user_home_dir();
        c.gemini_api_key =
            crate::auth_detect::gemini_key_from_dotenv(&crate::auth_detect::AuthEnv::real(&home));
    }
    c
}

/// Same as [`credentials_from_env`] with an injectable lookup (tests, no global env races).
pub fn credentials_from_lookup<F: Fn(&str) -> Option<String>>(get: F) -> ProviderCredentials {
    let nonempty = |k: &str| {
        get(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    ProviderCredentials {
        anthropic_api_key: nonempty("ANTHROPIC_API_KEY"),
        openai_api_key: nonempty("OPENAI_API_KEY"),
        openai_base_url: nonempty("OPENAI_BASE_URL"),
        gemini_api_key: nonempty("GEMINI_API_KEY").or_else(|| nonempty("GOOGLE_API_KEY")),
        ollama_host: nonempty("OLLAMA_HOST"),
    }
}

impl ProviderCredentials {
    pub fn has_api_key(&self, provider: ProviderId) -> bool {
        match provider {
            ProviderId::ClaudeCode => self.anthropic_api_key.is_some(),
            ProviderId::OpenAiCodex => self.openai_api_key.is_some(),
            ProviderId::GoogleGemini => self.gemini_api_key.is_some(),
            ProviderId::Antigravity | ProviderId::OllamaLocal => false,
        }
    }
}

/// Non-reversible 64-bit fingerprint (first 8 bytes of SHA-256) of `parts`.
pub fn credential_fingerprint(parts: &[&str]) -> u64 {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    let d = h.finalize();
    let mut b = [0u8; 8];
    b.copy_from_slice(&d[..8]);
    u64::from_be_bytes(b)
}

/// Builds the discovery implementation for `provider` from the given credentials.
pub fn discoverer_for(
    provider: ProviderId,
    creds: &ProviderCredentials,
) -> Box<dyn ModelDiscovery> {
    match provider {
        ProviderId::ClaudeCode => Box::new(AnthropicDiscovery {
            base: ANTHROPIC_DEFAULT_BASE.to_string(),
            api_key: creds.anthropic_api_key.clone(),
        }),
        ProviderId::OpenAiCodex => {
            let base = creds
                .openai_base_url
                .clone()
                .unwrap_or_else(|| OPENAI_DEFAULT_BASE.to_string());
            let first_party = base_is_first_party_openai(&base);
            Box::new(OpenAiDiscovery {
                base,
                api_key: creds.openai_api_key.clone(),
                first_party,
            })
        }
        ProviderId::GoogleGemini => Box::new(GeminiDiscovery {
            base: GEMINI_DEFAULT_BASE.to_string(),
            api_key: creds.gemini_api_key.clone(),
        }),
        ProviderId::OllamaLocal => Box::new(OllamaDiscovery {
            base: ollama_base_from_host(creds.ollama_host.as_deref()),
        }),
        ProviderId::Antigravity => Box::new(AntigravityStatic),
    }
}

fn base_is_first_party_openai(base: &str) -> bool {
    host_of(base).is_some_and(|h| h == "api.openai.com")
}

fn host_of(base: &str) -> Option<String> {
    let rest = base.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = authority.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

/// `https://` only; plain `http://` is accepted for loopback hosts (local gateways, tests).
pub fn validate_base_url(base: &str) -> bool {
    let b = base.trim();
    if b.contains(char::is_whitespace) || b.contains('@') {
        return false;
    }
    if b.starts_with("https://") {
        return host_of(b).is_some();
    }
    if b.starts_with("http://") {
        return matches!(
            host_of(b).as_deref(),
            Some("localhost") | Some("127.0.0.1") | Some("[::1]")
        );
    }
    false
}

/// Normalises an `OLLAMA_HOST` value (`host`, `host:port`, `http://host:port`, `0.0.0.0:11434`)
/// to a base URL. A wildcard bind address becomes loopback.
pub fn ollama_base_from_host(host: Option<&str>) -> String {
    let Some(raw) = host.map(str::trim).filter(|h| !h.is_empty()) else {
        return OLLAMA_DEFAULT_BASE.to_string();
    };
    let (scheme, rest) = match raw.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => ("http".to_string(), raw),
    };
    let rest = rest.trim_end_matches('/');
    let (hostpart, port) = match rest.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
            (h.to_string(), p.to_string())
        }
        _ => (rest.to_string(), "11434".to_string()),
    };
    let hostpart = match hostpart.as_str() {
        "" | "0.0.0.0" | "[::]" | "::" => "127.0.0.1".to_string(),
        other => other.to_string(),
    };
    format!("{scheme}://{hostpart}:{port}")
}

// ---------------------------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------------------------

/// Client for discovery calls: connect 3 s, request 8 s, NO redirects.
pub fn discovery_http_client() -> reqwest::Client {
    discovery_http_client_with(CONNECT_TIMEOUT, REQUEST_TIMEOUT)
}

/// Short-timeout client for the local Ollama daemon.
pub fn discovery_http_client_local() -> reqwest::Client {
    discovery_http_client_with(LOCAL_REQUEST_TIMEOUT, LOCAL_REQUEST_TIMEOUT)
}

pub fn discovery_http_client_with(connect: Duration, request: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(request)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("mirk/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Masks `secret` and secret-looking text, caps the length. Used for every error string.
fn scrub(msg: &str, secret: Option<&str>) -> String {
    let mut out = msg.to_string();
    if let Some(s) = secret.filter(|s| s.len() >= 4) {
        out = out.replace(s, "[redacted]");
    }
    let out = redact_sensitive_text(&out);
    out.chars().take(200).collect()
}

fn network_error(e: reqwest::Error, secret: Option<&str>) -> DiscoveryError {
    let kind = if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connection failed"
    } else if e.is_redirect() {
        "redirect refused"
    } else if e.is_decode() || e.is_body() {
        "bad response body"
    } else {
        "request failed"
    };
    // `without_url` removes the request URL (and with it any host / query) from the text.
    let e = e.without_url();
    DiscoveryError::Network(scrub(&format!("{kind}: {e}"), secret))
}

struct Request<'a> {
    url: &'a str,
    query: Vec<(&'static str, String)>,
    headers: Vec<(&'static str, String)>,
    /// Secret to mask in error text (the API key).
    secret: Option<&'a str>,
}

fn build_headers(headers: &[(&'static str, String)]) -> Result<HeaderMap, DiscoveryError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let mut v = HeaderValue::from_str(value)
            .map_err(|_| DiscoveryError::Network("invalid credential header".to_string()))?;
        v.set_sensitive(true);
        map.insert(HeaderName::from_static(name), v);
    }
    Ok(map)
}

fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| Duration::from_secs(s).min(MAX_RETRY_AFTER))
}

async fn finish_response(
    resp: reqwest::Response,
    secret: Option<&str>,
) -> Result<Value, DiscoveryError> {
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(DiscoveryError::Unauthorized);
    }
    if status.as_u16() == 429 {
        return Err(DiscoveryError::RateLimited {
            retry_after: retry_after(&resp),
        });
    }
    if !status.is_success() {
        // The body is deliberately never read or echoed: error pages may reflect the request.
        return Err(DiscoveryError::Http(status.as_u16()));
    }
    if resp
        .content_length()
        .is_some_and(|l| l as usize > MAX_BODY_BYTES)
    {
        return Err(DiscoveryError::Parse("response too large".to_string()));
    }
    let bytes = resp.bytes().await.map_err(|e| network_error(e, secret))?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(DiscoveryError::Parse("response too large".to_string()));
    }
    serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| DiscoveryError::Parse("response is not valid JSON".to_string()))
}

async fn get_json(http: &reqwest::Client, req: Request<'_>) -> Result<Value, DiscoveryError> {
    let headers = build_headers(&req.headers)?;
    let resp = http
        .get(req.url)
        .headers(headers)
        .query(&req.query)
        .send()
        .await
        .map_err(|e| network_error(e, req.secret))?;
    finish_response(resp, req.secret).await
}

async fn post_json(
    http: &reqwest::Client,
    url: &str,
    body: &Value,
) -> Result<Value, DiscoveryError> {
    let resp = http
        .post(url)
        .json(body)
        .send()
        .await
        .map_err(|e| network_error(e, None))?;
    finish_response(resp, None).await
}

/// Page bookkeeping shared by every paginated listing: at most [`MAX_PAGES`] pages,
/// [`MAX_MODELS`] models, and a repeated cursor ends the loop.
struct Pager {
    pages: usize,
    total: usize,
    seen: HashSet<String>,
}

impl Pager {
    fn new() -> Self {
        Self {
            pages: 0,
            total: 0,
            seen: HashSet::new(),
        }
    }

    /// Registers a fetched page of `count` raw items; returns the cursor of the next page to
    /// fetch, or `None` when listing is complete / must stop.
    fn advance(&mut self, count: usize, next: Option<String>, provider: &str) -> Option<String> {
        self.pages += 1;
        self.total += count;
        let next = next.filter(|c| !c.is_empty())?;
        if self.pages >= MAX_PAGES || self.total >= MAX_MODELS {
            tracing::warn!(
                provider,
                pages = self.pages,
                count = self.total,
                "model listing truncated at the pagination limit"
            );
            return None;
        }
        if !self.seen.insert(next.clone()) {
            tracing::warn!(
                provider,
                "model listing returned a repeated cursor; stopping"
            );
            return None;
        }
        Some(next)
    }
}

// ---------------------------------------------------------------------------------------------
// Validation of untrusted remote values
// ---------------------------------------------------------------------------------------------

/// Cloud model ids: 1..=128 chars of `[A-Za-z0-9._:-]`, no `..`, not starting with `-`.
pub fn validate_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
}

/// Ollama names may also contain `/` (`hf.co/org/model:tag`). The id only ever goes into a CLI
/// argument or JSON field, never into a URL path.
pub fn validate_ollama_name(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with(['-', '/'])
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/'))
}

/// Ids from the CLI's own config (`settings.json` `model`): also permits `[1m]` style suffixes.
fn validate_cli_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && !id.contains("..")
        && id.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '[' | ']' | '/')
        })
}

/// Display names are untrusted: control characters dropped, 96 chars max.
pub fn sanitize_display_name(name: &str, fallback_id: &str) -> String {
    let cleaned: String = name.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    let cleaned: String = cleaned.chars().take(96).collect();
    if cleaned.is_empty() {
        fallback_id.to_string()
    } else {
        cleaned
    }
}

fn opt_usize(v: &Value, key: &str) -> Option<usize> {
    v.get(key)
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .map(|n| n as usize)
}

/// `-YYYY-MM-DD` or `-YYYYMMDD` suffix stripped, when present.
fn strip_date_suffix(id: &str) -> Option<&str> {
    let b = id.as_bytes();
    if b.len() > 11 {
        let t = &b[b.len() - 11..];
        let d = |r: std::ops::Range<usize>| t[r].iter().all(u8::is_ascii_digit);
        if t[0] == b'-' && d(1..5) && t[5] == b'-' && d(6..8) && t[8] == b'-' && d(9..11) {
            return Some(&id[..id.len() - 11]);
        }
    }
    if b.len() > 9 {
        let t = &b[b.len() - 9..];
        if t[0] == b'-' && t[1..].iter().all(u8::is_ascii_digit) {
            return Some(&id[..id.len() - 9]);
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Anthropic
// ---------------------------------------------------------------------------------------------

pub struct AnthropicDiscovery {
    /// e.g. `https://api.anthropic.com` (tests point this at a local mock).
    pub base: String,
    pub api_key: Option<String>,
}

impl AnthropicDiscovery {
    fn parse_item(item: &Value) -> Option<DiscoveredModel> {
        let id = item.get("id")?.as_str()?;
        if !validate_model_id(id) {
            return None;
        }
        // `type` is "model" for every chat model; anything else is skipped when present.
        if item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t != "model")
        {
            return None;
        }
        let name = sanitize_display_name(
            item.get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
            id,
        );
        let mut m = DiscoveredModel::new(id, &name, ModelSource::Live, RunnableVia::Api);
        // Unverified optional fields (see module docs).
        m.context_window_tokens = opt_usize(item, "max_input_tokens");
        m.max_output_tokens = opt_usize(item, "max_tokens");
        m.deprecated = item
            .get("deprecated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        m.supports_thinking = item
            .pointer("/capabilities/thinking/supported")
            .and_then(Value::as_bool);
        Some(m)
    }
}

impl ModelDiscovery for AnthropicDiscovery {
    fn provider(&self) -> ProviderId {
        ProviderId::ClaudeCode
    }

    fn offline_models(&self, home: &Path) -> Vec<DiscoveredModel> {
        claude_offline_models(home)
    }

    fn discover_cli<'a>(
        &'a self,
        home: &'a Path,
    ) -> BoxFuture<'a, Result<Option<Vec<DiscoveredModel>>, DiscoveryError>> {
        Box::pin(claude_cli_aliases(home))
    }

    fn has_credentials(&self) -> bool {
        self.api_key.is_some()
    }

    fn fingerprint(&self) -> u64 {
        cli_fingerprint(
            ProviderId::ClaudeCode,
            self.api_key
                .as_ref()
                .map(|k| credential_fingerprint(&[&self.base, k])),
        )
    }

    fn discover_live<'a>(
        &'a self,
        http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
        Box::pin(async move {
            let key = self
                .api_key
                .as_deref()
                .ok_or(DiscoveryError::NoCredentials)?;
            if !validate_base_url(&self.base) {
                return Err(DiscoveryError::Network("invalid base url".to_string()));
            }
            let url = format!("{}/v1/models", self.base.trim_end_matches('/'));
            let mut out: Vec<DiscoveredModel> = Vec::new();
            let mut after: Option<String> = None;
            let mut pager = Pager::new();
            loop {
                let mut query = vec![("limit", MAX_MODELS.to_string())];
                if let Some(a) = &after {
                    query.push(("after_id", a.clone()));
                }
                let v = get_json(
                    http,
                    Request {
                        url: &url,
                        query,
                        headers: vec![
                            ("x-api-key", key.to_string()),
                            ("anthropic-version", ANTHROPIC_VERSION.to_string()),
                        ],
                        secret: Some(key),
                    },
                )
                .await?;
                let data = v
                    .get("data")
                    .and_then(Value::as_array)
                    .ok_or_else(|| DiscoveryError::Parse("missing `data` array".to_string()))?;
                out.extend(data.iter().filter_map(Self::parse_item));
                let has_more = v.get("has_more").and_then(Value::as_bool).unwrap_or(false);
                let last_id = v
                    .get("last_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        data.last()
                            .and_then(|d| d.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                let next = if has_more { last_id } else { None };
                match pager.advance(data.len(), next, "anthropic") {
                    Some(c) => after = Some(c),
                    None => break,
                }
            }
            dedupe(&mut out);
            out.truncate(MAX_MODELS);
            Ok(out)
        })
    }
}

fn dedupe(models: &mut Vec<DiscoveredModel>) {
    let mut seen = HashSet::new();
    models.retain(|m| seen.insert(m.api_model_id.clone()));
}

/// Claude Code (OAuth / subscription) has no list command: its `--model` aliases always
/// resolve to the newest model, plus whatever the user pinned in `~/.claude/settings.json`.
pub fn claude_offline_models(home: &Path) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    let cfg_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| home.join(".claude"));
    let settings = cfg_dir.join("settings.json");
    if let Ok(raw) = std::fs::read_to_string(settings) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(m) = v.get("model").and_then(Value::as_str).map(str::trim) {
                if validate_cli_model_id(m) && !["opus", "sonnet", "haiku"].contains(&m) {
                    let mut d = DiscoveredModel::new(
                        m,
                        &format!("Claude ({m})"),
                        ModelSource::CliCache,
                        RunnableVia::Cli,
                    );
                    d.supports_thinking = Some(true);
                    out.push(d);
                }
            }
        }
    }
    for (id, name, thinking) in [
        ("opus", "Claude Opus", true),
        ("sonnet", "Claude Sonnet", true),
        ("haiku", "Claude Haiku", false),
    ] {
        let mut d = DiscoveredModel::new(id, name, ModelSource::Alias, RunnableVia::Cli);
        d.supports_thinking = Some(thinking);
        out.push(d);
    }
    out
}

/// Claude with only a CLI login: aliases + settings model, no live listing.
pub struct ClaudeCliAliases;

impl ModelDiscovery for ClaudeCliAliases {
    fn provider(&self) -> ProviderId {
        ProviderId::ClaudeCode
    }
    fn offline_models(&self, home: &Path) -> Vec<DiscoveredModel> {
        claude_offline_models(home)
    }
    fn discover_cli<'a>(
        &'a self,
        home: &'a Path,
    ) -> BoxFuture<'a, Result<Option<Vec<DiscoveredModel>>, DiscoveryError>> {
        Box::pin(claude_cli_aliases(home))
    }
    fn fingerprint(&self) -> u64 {
        cli_fingerprint(ProviderId::ClaudeCode, None)
    }
    fn discover_live<'a>(
        &'a self,
        _http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
        Box::pin(async { Err(DiscoveryError::NoCredentials) })
    }
}

// ---------------------------------------------------------------------------------------------
// OpenAI (+ OpenAI-compatible gateways)
// ---------------------------------------------------------------------------------------------

pub struct OpenAiDiscovery {
    /// Includes the version segment, e.g. `https://api.openai.com/v1` (like `OPENAI_BASE_URL`).
    pub base: String,
    pub api_key: Option<String>,
    /// Only the first-party API gets the chat-model name filter; third-party gateways name
    /// their models freely, so everything they list is shown.
    pub first_party: bool,
}

/// Name filter for the first-party OpenAI model list (the API says nothing about capabilities).
pub fn openai_is_chat_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    const EXCLUDE: [&str; 15] = [
        "embedding",
        "tts",
        "whisper",
        "transcribe",
        "dall-e",
        "gpt-image",
        "image",
        "moderation",
        "realtime",
        "audio",
        "search-preview",
        "davinci",
        "babbage",
        "sora",
        "computer-use",
    ];
    if EXCLUDE.iter().any(|x| id.contains(x)) {
        return false;
    }
    let o_series = id.starts_with('o') && id.chars().nth(1).is_some_and(|c| c.is_ascii_digit());
    id.starts_with("gpt-") || o_series || id.contains("codex") || id.starts_with("chatgpt-")
}

impl ModelDiscovery for OpenAiDiscovery {
    fn provider(&self) -> ProviderId {
        ProviderId::OpenAiCodex
    }

    fn offline_models(&self, home: &Path) -> Vec<DiscoveredModel> {
        codex_offline_models(home)
    }

    fn discover_cli<'a>(
        &'a self,
        home: &'a Path,
    ) -> BoxFuture<'a, Result<Option<Vec<DiscoveredModel>>, DiscoveryError>> {
        Box::pin(codex_cli_models(home))
    }

    fn has_credentials(&self) -> bool {
        self.api_key.is_some()
    }

    fn fingerprint(&self) -> u64 {
        cli_fingerprint(
            ProviderId::OpenAiCodex,
            self.api_key
                .as_ref()
                .map(|k| credential_fingerprint(&[&self.base, k])),
        )
    }

    fn discover_live<'a>(
        &'a self,
        http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
        Box::pin(async move {
            let key = self
                .api_key
                .as_deref()
                .ok_or(DiscoveryError::NoCredentials)?;
            if !validate_base_url(&self.base) {
                return Err(DiscoveryError::Network("invalid base url".to_string()));
            }
            let url = format!("{}/models", self.base.trim_end_matches('/'));
            let mut raw: Vec<(String, Value)> = Vec::new();
            let mut after: Option<String> = None;
            let mut pager = Pager::new();
            loop {
                let mut query = Vec::new();
                if let Some(a) = &after {
                    query.push(("after", a.clone()));
                }
                let v = get_json(
                    http,
                    Request {
                        url: &url,
                        query,
                        headers: vec![("authorization", format!("Bearer {key}"))],
                        secret: Some(key),
                    },
                )
                .await?;
                let data = v
                    .get("data")
                    .and_then(Value::as_array)
                    .ok_or_else(|| DiscoveryError::Parse("missing `data` array".to_string()))?;
                for item in data {
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        if validate_model_id(id) {
                            raw.push((id.to_string(), item.clone()));
                        }
                    }
                }
                // Pagination parameters are not documented for the REST listing (unverified);
                // follow `has_more` / `last_id` only if the server volunteers them.
                let has_more = v.get("has_more").and_then(Value::as_bool).unwrap_or(false);
                let last = v.get("last_id").and_then(Value::as_str).map(str::to_string);
                let next = if has_more { last } else { None };
                match pager.advance(data.len(), next, "openai") {
                    Some(c) => after = Some(c),
                    None => break,
                }
            }

            let ids: HashSet<String> = raw.iter().map(|(i, _)| i.clone()).collect();
            let mut out = Vec::new();
            for (id, item) in &raw {
                if self.first_party && !openai_is_chat_model(id) {
                    continue;
                }
                // Gateways (OpenRouter etc.) may carry `name` / `context_length`: optional.
                let name = sanitize_display_name(
                    item.get("name").and_then(Value::as_str).unwrap_or(""),
                    id,
                );
                let mut m = DiscoveredModel::new(id, &name, ModelSource::Live, RunnableVia::Api);
                m.context_window_tokens =
                    opt_usize(item, "context_length").or_else(|| opt_usize(item, "context_window"));
                m.deprecated = item.get("shutdown_date").is_some_and(|d| !d.is_null());
                m.snapshot = strip_date_suffix(id).is_some_and(|base| ids.contains(base));
                out.push(m);
            }
            dedupe(&mut out);
            out.truncate(MAX_MODELS);
            Ok(out)
        })
    }
}

/// Codex (ChatGPT login): the CLI keeps its own model cache. The file format is NOT an
/// official contract, so everything is parsed defensively and any surprise falls back.
pub fn codex_offline_models(home: &Path) -> Vec<DiscoveredModel> {
    let mut out: Vec<DiscoveredModel> = Vec::new();
    let cache_path = home.join(".codex").join("models_cache.json");
    if let Ok(raw) = std::fs::read_to_string(&cache_path) {
        let age = std::fs::metadata(&cache_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        out = parse_codex_models_cache(&raw, age);
    }
    let cfg = home.join(".codex").join("config.toml");
    if let Ok(raw) = std::fs::read_to_string(cfg) {
        for id in codex_config_models(&raw) {
            if !out.iter().any(|m| m.api_model_id == id) {
                let mut d = DiscoveredModel::new(
                    &id,
                    &format!("OpenAI ({id})"),
                    ModelSource::CliCache,
                    RunnableVia::Cli,
                );
                d.supports_thinking = Some(true);
                out.insert(0, d);
            }
        }
    }
    if out.is_empty() {
        return codex_fallback_models();
    }
    out
}

/// Parses `~/.codex/models_cache.json`. Accepts `{"models":[...]}` or a bare array; per entry
/// the id is `slug` | `id` | `model`, the name `display_name` | `name`. An empty or unreadable
/// result is returned as an empty list so the caller falls back.
pub fn parse_codex_models_cache(raw: &str, age: Option<Duration>) -> Vec<DiscoveredModel> {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let arr = v
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| v.as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };
    let stale = age.is_some_and(|a| a > CODEX_CACHE_STALE_AFTER);
    let mut out = Vec::new();
    for item in arr {
        let id = ["slug", "id", "model"]
            .iter()
            .find_map(|k| item.get(*k).and_then(Value::as_str));
        let Some(id) = id else { continue };
        if !validate_model_id(id) {
            continue;
        }
        // `visibility` of "hide"/"hidden"/"none" marks models Codex itself does not list
        // (unverified semantics: only skip on an explicit negative).
        if item
            .get("visibility")
            .and_then(Value::as_str)
            .is_some_and(|s| matches!(s, "hide" | "hidden" | "none"))
        {
            continue;
        }
        let name = ["display_name", "displayName", "name"]
            .iter()
            .find_map(|k| item.get(*k).and_then(Value::as_str))
            .unwrap_or("");
        let mut m = DiscoveredModel::new(
            id,
            &sanitize_display_name(name, id),
            ModelSource::CliCache,
            RunnableVia::Cli,
        );
        m.context_window_tokens = ["context_window", "max_context_window", "context_length"]
            .iter()
            .find_map(|k| opt_usize(item, k));
        m.supports_thinking = ["supported_reasoning_levels", "reasoning_levels"]
            .iter()
            .find_map(|k| item.get(*k).and_then(Value::as_array))
            .map(|a| !a.is_empty());
        m.stale = stale;
        out.push(m);
    }
    dedupe(&mut out);
    out
}

/// Models named in a Codex `config.toml`: only the exact top-level `model` key and the exact
/// `model` key inside `[profiles.*]` tables. Keys such as `model_reasoning_effort` or
/// `model_provider` are NOT models.
pub fn codex_config_models(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(m) = crate::providers::parse_codex_top_level_model(raw) {
        if validate_cli_model_id(&m) {
            out.push(m);
        }
    }
    let mut in_profile = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_profile = t.trim_start_matches('[').starts_with("profiles.");
            continue;
        }
        if !in_profile {
            continue;
        }
        let Some((key, val)) = t.split_once('=') else {
            continue;
        };
        if key.trim() != "model" {
            continue;
        }
        let val = val.trim();
        let value = if let Some(rest) = val.strip_prefix('"') {
            rest.split('"').next().unwrap_or("")
        } else if let Some(rest) = val.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or("")
        } else {
            val.split('#').next().unwrap_or("").trim()
        };
        if validate_cli_model_id(value) && !out.iter().any(|x| x == value) {
            out.push(value.to_string());
        }
    }
    out
}

/// Codex with only a ChatGPT login: cache file, config, then static fallback.
pub struct CodexCliCache;

impl ModelDiscovery for CodexCliCache {
    fn provider(&self) -> ProviderId {
        ProviderId::OpenAiCodex
    }
    fn offline_models(&self, home: &Path) -> Vec<DiscoveredModel> {
        codex_offline_models(home)
    }
    fn discover_cli<'a>(
        &'a self,
        home: &'a Path,
    ) -> BoxFuture<'a, Result<Option<Vec<DiscoveredModel>>, DiscoveryError>> {
        Box::pin(codex_cli_models(home))
    }
    fn fingerprint(&self) -> u64 {
        cli_fingerprint(ProviderId::OpenAiCodex, None)
    }
    fn discover_live<'a>(
        &'a self,
        _http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
        Box::pin(async { Err(DiscoveryError::NoCredentials) })
    }
}

fn fallback(id: &str, name: &str, ctx: usize, thinking: bool) -> DiscoveredModel {
    let mut m = DiscoveredModel::new(id, name, ModelSource::Fallback, RunnableVia::Cli);
    m.context_window_tokens = Some(ctx);
    m.supports_thinking = Some(thinking);
    m
}

/// Static fallbacks: shown as "not live". They carry no scores. Codex: the `list`-visibility
/// entries of the catalog bundled with codex-cli 0.174.0 (`codex debug models --bundled`).
pub fn codex_fallback_models() -> Vec<DiscoveredModel> {
    vec![
        fallback("gpt-6.2-sol", "GPT-6.2-Sol", 500_000, true),
        fallback("gpt-6.2-astra", "GPT-6.2-Astra", 272_000, true),
        fallback("gpt-6-astra", "GPT-6-Astra", 272_000, true),
        fallback("gpt-6.1-sol", "GPT-6.1-Sol", 500_000, true),
        fallback("gpt-6.1-terra", "GPT-6.1 Terra", 500_000, true),
        fallback("gpt-6-sol", "GPT-6-Sol", 272_000, true),
        fallback("gpt-6-luna", "GPT-6-Luna", 272_000, true),
        fallback("gpt-5.6-sol", "GPT-5.6-Sol", 272_000, true),
        fallback("gpt-5.6-terra", "GPT-5.6-Terra", 272_000, true),
        fallback("gpt-5.6-luna", "GPT-5.6-Luna", 272_000, true),
        fallback("gpt-5.5", "GPT-5.5", 272_000, true),
    ]
}

/// Gemini CLI's own model constants (`packages/core/src/config/models.ts`, identical in the
/// 0.72.0 npm package) plus the `auto` alias. Used for CLIs older than 0.67.0 (no
/// `gemini models list`) and when listing fails.
pub fn gemini_fallback_models() -> Vec<DiscoveredModel> {
    vec![
        fallback("auto", "Auto (Gemini CLI decides)", 1_048_576, true),
        fallback("gemini-2.5-pro", "Gemini 2.5 Pro", 1_048_576, true),
        fallback("gemini-3.5-flash", "Gemini 3.5 Flash", 1_048_576, false),
        fallback(
            "gemini-3.1-flash-lite",
            "Gemini 3.1 Flash-Lite",
            1_048_576,
            false,
        ),
        fallback(
            "gemini-3.1-pro-preview",
            "Gemini 3.1 Pro (Preview)",
            1_048_576,
            true,
        ),
        fallback(
            "gemini-3-flash-preview",
            "Gemini 3 Flash (Preview)",
            1_048_576,
            false,
        ),
    ]
}

pub fn antigravity_fallback_models() -> Vec<DiscoveredModel> {
    // Display names match the model id that is really run (the slugs stay stable).
    let mk = |slug: &str, id: &str, name: &str, ctx: usize, thinking: bool| {
        let mut m = fallback(id, name, ctx, thinking);
        m.slug_hint = Some(slug.to_string());
        m
    };
    vec![
        mk(
            "agy-gemini-3-1-pro-high",
            "gemini-3.1-pro-preview",
            "Gemini 3.1 Pro (Preview)",
            1_000_000,
            true,
        ),
        mk(
            "agy-gemini-3-1-pro-low",
            "gemini-2.5-pro",
            "Gemini 2.5 Pro",
            1_000_000,
            true,
        ),
        mk(
            "agy-gemini-3-flash",
            "gemini-3-flash-preview",
            "Gemini 3 Flash (Preview)",
            1_000_000,
            false,
        ),
        mk(
            "agy-claude-sonnet-4-6",
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6 (Thinking)",
            200_000,
            true,
        ),
        mk(
            "agy-claude-opus-4-6",
            "claude-opus-4-6",
            "Claude Opus 4.6 (Thinking)",
            200_000,
            true,
        ),
        mk(
            "agy-gpt-oss-120b",
            "gpt-oss-120b",
            "GPT-OSS 120B (Medium)",
            128_000,
            false,
        ),
    ]
}

/// Antigravity has no public listing API: static list, always "not live".
pub struct AntigravityStatic;

impl ModelDiscovery for AntigravityStatic {
    fn provider(&self) -> ProviderId {
        ProviderId::Antigravity
    }
    fn offline_models(&self, _home: &Path) -> Vec<DiscoveredModel> {
        antigravity_fallback_models()
    }
    fn discover_live<'a>(
        &'a self,
        _http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
        Box::pin(async { Err(DiscoveryError::NoCredentials) })
    }
}

// ---------------------------------------------------------------------------------------------
// Google Gemini
// ---------------------------------------------------------------------------------------------

pub struct GeminiDiscovery {
    /// e.g. `https://generativelanguage.googleapis.com`.
    pub base: String,
    pub api_key: Option<String>,
}

fn gemini_name_excluded(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    ["embedding", "aqa", "imagen", "veo", "tts", "-image"]
        .iter()
        .any(|x| id.contains(x))
}

impl ModelDiscovery for GeminiDiscovery {
    fn provider(&self) -> ProviderId {
        ProviderId::GoogleGemini
    }

    fn offline_models(&self, _home: &Path) -> Vec<DiscoveredModel> {
        // Static fallback ("not live"): used when the CLI is missing, too old or failed.
        gemini_fallback_models()
    }

    fn discover_cli<'a>(
        &'a self,
        _home: &'a Path,
    ) -> BoxFuture<'a, Result<Option<Vec<DiscoveredModel>>, DiscoveryError>> {
        Box::pin(async move {
            let Some(bin) =
                crate::providers::provider_cli_binary_async(ProviderId::GoogleGemini).await
            else {
                return Ok(None);
            };
            gemini_models_from_cli(&bin, GEMINI_LIST_TIMEOUT).await
        })
    }

    fn api_models_run_via_cli(&self, home: &Path) -> bool {
        crate::auth_detect::gemini_cli_uses_api_key(&crate::auth_detect::AuthEnv::real(home))
    }

    fn has_credentials(&self) -> bool {
        self.api_key.is_some()
    }

    fn fingerprint(&self) -> u64 {
        cli_fingerprint(
            ProviderId::GoogleGemini,
            self.api_key
                .as_ref()
                .map(|k| credential_fingerprint(&[&self.base, k])),
        )
    }

    fn discover_live<'a>(
        &'a self,
        http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
        Box::pin(async move {
            let key = self
                .api_key
                .as_deref()
                .ok_or(DiscoveryError::NoCredentials)?;
            if !validate_base_url(&self.base) {
                return Err(DiscoveryError::Network("invalid base url".to_string()));
            }
            // The key goes in the `x-goog-api-key` header, NEVER in the URL (`?key=`).
            let url = format!("{}/v1beta/models", self.base.trim_end_matches('/'));
            let mut out: Vec<DiscoveredModel> = Vec::new();
            let mut token: Option<String> = None;
            let mut pager = Pager::new();
            loop {
                let mut query = vec![("pageSize", MAX_MODELS.to_string())];
                if let Some(t) = &token {
                    query.push(("pageToken", t.clone()));
                }
                let v = get_json(
                    http,
                    Request {
                        url: &url,
                        query,
                        headers: vec![("x-goog-api-key", key.to_string())],
                        secret: Some(key),
                    },
                )
                .await?;
                let models = v
                    .get("models")
                    .and_then(Value::as_array)
                    .ok_or_else(|| DiscoveryError::Parse("missing `models` array".to_string()))?;
                for item in models {
                    let Some(name) = item.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let id = name.strip_prefix("models/").unwrap_or(name);
                    if !validate_model_id(id) || gemini_name_excluded(id) {
                        continue;
                    }
                    // `generateContent` must be advertised; if the field is absent entirely the
                    // entry is kept (older/other schema) since the name filter already ran.
                    if let Some(methods) = item
                        .get("supportedGenerationMethods")
                        .and_then(Value::as_array)
                    {
                        if !methods
                            .iter()
                            .any(|m| m.as_str() == Some("generateContent"))
                        {
                            continue;
                        }
                    }
                    let display = sanitize_display_name(
                        item.get("displayName")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        id,
                    );
                    let mut m =
                        DiscoveredModel::new(id, &display, ModelSource::Live, RunnableVia::Api);
                    m.context_window_tokens = opt_usize(item, "inputTokenLimit");
                    m.max_output_tokens = opt_usize(item, "outputTokenLimit");
                    m.supports_thinking = item.get("thinking").and_then(Value::as_bool);
                    out.push(m);
                }
                let next = v
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                match pager.advance(models.len(), next, "gemini") {
                    Some(t) => token = Some(t),
                    None => break,
                }
            }
            dedupe(&mut out);
            out.truncate(MAX_MODELS);
            Ok(out)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Ollama
// ---------------------------------------------------------------------------------------------

pub struct OllamaDiscovery {
    /// Already normalised base URL (see [`ollama_base_from_host`]).
    pub base: String,
}

impl OllamaDiscovery {
    pub fn from_host(host: Option<&str>) -> Self {
        Self {
            base: ollama_base_from_host(host),
        }
    }

    async fn show(http: &reqwest::Client, base: &str, name: &str) -> Option<Value> {
        let url = format!("{base}/api/show");
        post_json(http, &url, &serde_json::json!({ "model": name }))
            .await
            .ok()
    }
}

impl ModelDiscovery for OllamaDiscovery {
    fn provider(&self) -> ProviderId {
        ProviderId::OllamaLocal
    }

    fn offline_models(&self, _home: &Path) -> Vec<DiscoveredModel> {
        Vec::new()
    }

    fn has_credentials(&self) -> bool {
        false
    }

    fn fingerprint(&self) -> u64 {
        credential_fingerprint(&[&self.base])
    }

    fn discover_live<'a>(
        &'a self,
        http: &'a reqwest::Client,
    ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
        Box::pin(async move {
            if !validate_base_url(&self.base) {
                return Err(DiscoveryError::Network("invalid base url".to_string()));
            }
            let base = self.base.trim_end_matches('/').to_string();
            let tags = get_json(
                http,
                Request {
                    url: &format!("{base}/api/tags"),
                    query: Vec::new(),
                    headers: Vec::new(),
                    secret: None,
                },
            )
            .await?;
            let arr = tags
                .get("models")
                .and_then(Value::as_array)
                .ok_or_else(|| DiscoveryError::Parse("missing `models` array".to_string()))?;
            let names: Vec<String> = arr
                .iter()
                .filter_map(|m| {
                    m.get("name")
                        .or_else(|| m.get("model"))
                        .and_then(Value::as_str)
                })
                .filter(|n| validate_ollama_name(n))
                .take(MAX_MODELS)
                .map(str::to_string)
                .collect();

            // `/api/show` per model (max 4 in flight): context length + capabilities.
            let details: Vec<Option<Value>> = futures_util::stream::iter(names.iter().cloned())
                .map(|n| {
                    let base = base.clone();
                    async move { Self::show(http, &base, &n).await }
                })
                .buffered(OLLAMA_SHOW_CONCURRENCY)
                .collect()
                .await;

            let mut out = Vec::new();
            for (name, detail) in names.iter().zip(details.iter()) {
                let mut m = DiscoveredModel::new(name, name, ModelSource::Live, RunnableVia::Both);
                if let Some(d) = detail {
                    if let Some(caps) = d.get("capabilities").and_then(Value::as_array) {
                        // Embedding-only models do not advertise `completion`.
                        if !caps.iter().any(|c| c.as_str() == Some("completion")) {
                            continue;
                        }
                        if caps.iter().any(|c| c.as_str() == Some("thinking")) {
                            m.supports_thinking = Some(true);
                        }
                    }
                    if let Some(info) = d.get("model_info").and_then(Value::as_object) {
                        let arch = info
                            .get("general.architecture")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        m.context_window_tokens = info
                            .get(&format!("{arch}.context_length"))
                            .and_then(Value::as_u64)
                            .or_else(|| {
                                info.iter()
                                    .find(|(k, _)| k.ends_with(".context_length"))
                                    .and_then(|(_, v)| v.as_u64())
                            })
                            .filter(|n| *n > 0)
                            .map(|n| n as usize);
                    }
                }
                out.push(m);
            }
            dedupe(&mut out);
            Ok(out)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Listing through the provider CLIs (no API key)
// ---------------------------------------------------------------------------------------------

/// Gemini CLI `models list` exists from this version on.
pub const GEMINI_LIST_MIN_VERSION: (u64, u64, u64) = (0, 67, 0);
/// Budget for `gemini models list -o json`.
pub const GEMINI_LIST_TIMEOUT: Duration = Duration::from_secs(15);
/// Budget for `codex debug models`.
pub const CODEX_LIST_TIMEOUT: Duration = Duration::from_secs(10);
const CLAUDE_HELP_TIMEOUT: Duration = Duration::from_secs(6);
/// Whole CLI-listing step of one provider.
pub const CLI_LIST_BUDGET: Duration = Duration::from_secs(20);

/// First `major.minor.patch` found in `text` (`"0.72.0"`, `"codex-cli 0.174.0"`, `"v22.1.3"`).
pub fn parse_semver(text: &str) -> Option<(u64, u64, u64)> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter_map(|tok| {
            let mut it = tok.trim_matches('.').split('.');
            let a = it.next()?.parse().ok()?;
            let b = it.next()?.parse().ok()?;
            let c = it.next()?.parse().ok()?;
            Some((a, b, c))
        })
        .next()
}

/// Cheap, non-reversible signature of a provider CLI's state (binary + sign-in files), so a
/// cached model list is dropped after an install or a sign-in. Combined with the API-key
/// fingerprint.
fn cli_fingerprint(provider: ProviderId, key_fp: Option<u64>) -> u64 {
    let mtime = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs().to_string())
            .unwrap_or_default()
    };
    let home = crate::sdk_bin::user_home_dir();
    let env = crate::auth_detect::AuthEnv::real(&home);
    let bin = crate::providers::provider_cli_binary_quick(provider);
    let mut parts: Vec<String> = vec![
        // Bumped when the shape of discovered lists changes, so cached lists are rebuilt.
        "discovery-v2".to_string(),
        bin.as_ref()
            .map(|b| b.to_string_lossy().to_string())
            .unwrap_or_default(),
        bin.as_deref().map(mtime).unwrap_or_default(),
    ];
    let files: Vec<std::path::PathBuf> = match provider {
        ProviderId::GoogleGemini => {
            let d = crate::auth_detect::gemini_dir(&env);
            ["settings.json", "oauth_creds.json", ".env"]
                .iter()
                .map(|f| d.join(f))
                .collect()
        }
        ProviderId::OpenAiCodex => {
            vec![crate::auth_detect::codex_home_dir(&env).join("auth.json")]
        }
        ProviderId::ClaudeCode => {
            let d = crate::auth_detect::claude_config_dir(&env);
            vec![d.join(".credentials.json"), d.join("settings.json")]
        }
        _ => Vec::new(),
    };
    parts.extend(files.iter().map(|f| mtime(f)));
    if parts.iter().all(String::is_empty) && key_fp.is_none() {
        return 0;
    }
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    credential_fingerprint(&refs) ^ key_fp.unwrap_or(0)
}

async fn run_cli_discovery(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<crate::sdk_bin::CliRun, DiscoveryError> {
    let bin = bin.to_path_buf();
    let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
    let home = crate::sdk_bin::user_home_dir();
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        crate::sdk_bin::run_blocking_with(
            &bin,
            &refs,
            timeout,
            Some(&home),
            &[("NO_BROWSER", Some("true"))],
        )
    })
    .await
    .map_err(|_| DiscoveryError::Network("cli task failed".to_string()))?
    .map_err(|e| DiscoveryError::Network(e.to_string()))
}

/// Parses the JSON of `gemini models list -o json` (array, or `{"models": [...]}`). Tolerates
/// text around the JSON. Entries without a valid id are skipped; an unreadable result is a
/// parse error.
pub fn parse_gemini_models_list(stdout: &str) -> Result<Vec<DiscoveredModel>, DiscoveryError> {
    let t = stdout.trim();
    let val: Value = serde_json::from_str(t)
        .ok()
        .or_else(|| {
            let (a, b) = (t.find('[')?, t.rfind(']')?);
            serde_json::from_str(t.get(a..=b)?).ok()
        })
        .ok_or_else(|| DiscoveryError::Parse("not JSON".to_string()))?;
    let arr = val
        .as_array()
        .or_else(|| val.get("models").and_then(Value::as_array))
        .ok_or_else(|| DiscoveryError::Parse("no model array".to_string()))?;
    let mut out = Vec::new();
    for item in arr {
        let Some(id) = ["modelId", "id"]
            .iter()
            .find_map(|k| item.get(*k).and_then(Value::as_str))
            .map(str::trim)
        else {
            continue;
        };
        if !validate_cli_model_id(id) {
            continue;
        }
        let name = ["displayName", "name"]
            .iter()
            .find_map(|k| item.get(*k).and_then(Value::as_str))
            .unwrap_or("");
        let mut m = DiscoveredModel::new(
            id,
            &sanitize_display_name(name, id),
            ModelSource::CliList,
            RunnableVia::Cli,
        );
        m.context_window_tokens = item
            .pointer("/contextLimits/inputTokens")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .map(|n| n as usize);
        m.max_output_tokens = item
            .pointer("/contextLimits/outputTokens")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .map(|n| n as usize);
        out.push(m);
    }
    dedupe(&mut out);
    out.truncate(MAX_MODELS);
    Ok(out)
}

/// `gemini models list -o json` (CLI >= 0.67.0): the models the signed-in account can really
/// select. `Ok(None)` for an older CLI (the static list is used and the UI suggests an update);
/// `Err` for a timeout, a crash or unreadable output.
pub async fn gemini_models_from_cli(
    bin: &Path,
    timeout: Duration,
) -> Result<Option<Vec<DiscoveredModel>>, DiscoveryError> {
    let version = run_cli_discovery(bin, &["--version"], timeout.min(Duration::from_secs(5)))
        .await
        .ok()
        .and_then(|r| parse_semver(&r.stdout));
    if version.is_some_and(|v| v < GEMINI_LIST_MIN_VERSION) {
        return Ok(None);
    }
    let run = run_cli_discovery(bin, &["models", "list", "-o", "json"], timeout).await?;
    if run.code != Some(0) {
        return Err(DiscoveryError::Parse(format!(
            "gemini models list exited with {:?}",
            run.code
        )));
    }
    let models = parse_gemini_models_list(&run.stdout)?;
    Ok((!models.is_empty()).then_some(models))
}

/// `codex debug models` (not a stable contract: everything is parsed defensively), then the
/// config-file models. `Ok(None)` makes the caller use the cache file / static list.
pub async fn codex_cli_models(home: &Path) -> Result<Option<Vec<DiscoveredModel>>, DiscoveryError> {
    let Some(bin) = crate::providers::provider_cli_binary_async(ProviderId::OpenAiCodex).await
    else {
        return Ok(None);
    };
    codex_models_from_cli(&bin, home, CODEX_LIST_TIMEOUT).await
}

pub async fn codex_models_from_cli(
    bin: &Path,
    home: &Path,
    timeout: Duration,
) -> Result<Option<Vec<DiscoveredModel>>, DiscoveryError> {
    let parse = |stdout: &str, src: ModelSource| {
        let t = stdout.trim();
        let json = t.find('{').map(|i| &t[i..]).unwrap_or(t);
        let mut v = parse_codex_models_cache(json, None);
        for m in &mut v {
            m.source = src;
        }
        v
    };
    let mut list = match run_cli_discovery(bin, &["debug", "models"], timeout).await {
        Ok(r) if r.code == Some(0) => parse(&r.stdout, ModelSource::CliList),
        _ => Vec::new(),
    };
    if list.is_empty() {
        if home.join(".codex").join("models_cache.json").is_file() {
            return Ok(None); // the cache file is the next source
        }
        if let Ok(r) = run_cli_discovery(bin, &["debug", "models", "--bundled"], timeout).await {
            if r.code == Some(0) {
                list = parse(&r.stdout, ModelSource::CliCache);
            }
        }
    }
    if list.is_empty() {
        return Ok(None);
    }
    if let Ok(raw) = std::fs::read_to_string(home.join(".codex").join("config.toml")) {
        for id in codex_config_models(&raw) {
            if !list.iter().any(|m| m.api_model_id == id) {
                let mut d = DiscoveredModel::new(
                    &id,
                    &format!("OpenAI ({id})"),
                    ModelSource::CliCache,
                    RunnableVia::Cli,
                );
                d.supports_thinking = Some(true);
                list.insert(0, d);
            }
        }
    }
    Ok(Some(list))
}

/// Alias words in the `--model` section of `claude --help`
/// (`... alias for the latest model (e.g. 'fable', 'opus', or 'sonnet') ...`).
pub fn parse_claude_help_aliases(help: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_section = false;
    for line in help.lines() {
        let t = line.trim();
        if t.starts_with("--model ") || t.starts_with("-m, --model") {
            in_section = true;
        } else if in_section && t.starts_with('-') {
            break;
        }
        if !in_section {
            continue;
        }
        let mut rest = t;
        while let Some(i) = rest.find('\'') {
            let after = &rest[i + 1..];
            let Some(j) = after.find('\'') else { break };
            let w = &after[..j];
            if (2..=16).contains(&w.len())
                && w.chars().all(|c| c.is_ascii_lowercase())
                && !out.iter().any(|x| x == w)
            {
                out.push(w.to_string());
            }
            rest = &after[j + 1..];
        }
    }
    out
}

/// Claude aliases the installed CLI itself advertises (plus the settings model), e.g. `fable`
/// on 2.1.337. `Ok(None)` when the help cannot be read: the static alias list applies.
pub async fn claude_cli_aliases(
    home: &Path,
) -> Result<Option<Vec<DiscoveredModel>>, DiscoveryError> {
    let Some(bin) = crate::providers::provider_cli_binary_async(ProviderId::ClaudeCode).await
    else {
        return Ok(None);
    };
    claude_aliases_from_cli(&bin, home).await
}

pub async fn claude_aliases_from_cli(
    bin: &Path,
    home: &Path,
) -> Result<Option<Vec<DiscoveredModel>>, DiscoveryError> {
    // The model menu the CLI itself shows (`/model`), with real names and versions.
    if let Ok(list) = claude_models_from_initialize(bin, home).await {
        if !list.is_empty() {
            return Ok(Some(list));
        }
    }
    let run = run_cli_discovery(bin, &["--help"], CLAUDE_HELP_TIMEOUT).await?;
    let parsed = parse_claude_help_aliases(&format!("{}\n{}", run.stdout, run.stderr));
    if parsed.is_empty() {
        return Ok(None);
    }
    let mut ids: Vec<String> = parsed;
    for base in ["opus", "sonnet", "haiku"] {
        if !ids.iter().any(|i| i == base) {
            ids.push(base.to_string());
        }
    }
    let mut out: Vec<DiscoveredModel> = claude_offline_models(home)
        .into_iter()
        .filter(|m| m.source == ModelSource::CliCache)
        .collect();
    for id in ids {
        let mut cap = id.clone();
        if let Some(c) = cap.get_mut(0..1) {
            c.make_ascii_uppercase();
        }
        let mut d = DiscoveredModel::new(
            &id,
            &format!("Claude {cap}"),
            ModelSource::Alias,
            RunnableVia::Cli,
        );
        d.supports_thinking = Some(id != "haiku");
        out.push(d);
    }
    Ok(Some(out))
}

const CLAUDE_INIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The control request the Agent SDK sends first. The CLI answers with its model menu and exits
/// when stdin closes; no conversation turn is started.
const CLAUDE_INITIALIZE_REQUEST: &str =
    "{\"type\":\"control_request\",\"request_id\":\"mirk-models\",\"request\":{\"subtype\":\"initialize\"}}\n";

/// Asks the installed Claude Code for the same model list its `/model` menu shows.
pub async fn claude_models_from_initialize(
    bin: &Path,
    home: &Path,
) -> Result<Vec<DiscoveredModel>, DiscoveryError> {
    let bin = bin.to_path_buf();
    let cwd = crate::sdk_bin::user_home_dir();
    let run = tokio::task::spawn_blocking(move || {
        crate::sdk_bin::run_blocking_with_input(
            &bin,
            &[
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
            ],
            CLAUDE_INIT_TIMEOUT,
            Some(&cwd),
            &[("NO_BROWSER", Some("true"))],
            Some(CLAUDE_INITIALIZE_REQUEST),
        )
    })
    .await
    .map_err(|_| DiscoveryError::Network("cli task failed".to_string()))?
    .map_err(|e| DiscoveryError::Network(e.to_string()))?;
    let mut list = parse_claude_initialize_models(&run.stdout)?;
    // A model pinned in settings.json that the menu does not list stays selectable.
    for pinned in claude_offline_models(home)
        .into_iter()
        .filter(|m| m.source == ModelSource::CliCache)
    {
        if !list.iter().any(|m| m.api_model_id == pinned.api_model_id) {
            list.push(pinned);
        }
    }
    Ok(list)
}

/// Reads the `models` array of the CLI's `initialize` control response. The entry `default`
/// only points at another listed model and is skipped; aliases resolve to their full model id,
/// so each model appears once under its real name (e.g. "Opus 5.5", `claude-opus-5-5`).
pub fn parse_claude_initialize_models(
    stdout: &str,
) -> Result<Vec<DiscoveredModel>, DiscoveryError> {
    let models = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find(|v| v.get("type").and_then(Value::as_str) == Some("control_response"))
        .and_then(|v| v.pointer("/response/response/models").cloned())
        .and_then(|m| m.as_array().cloned())
        .ok_or_else(|| DiscoveryError::Parse("no model list in the CLI response".to_string()))?;
    let mut out: Vec<DiscoveredModel> = Vec::new();
    for item in &models {
        let value = item
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if value.is_empty() || value == "default" {
            continue;
        }
        let resolved = item
            .get("resolvedModel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| validate_cli_model_id(r));
        let id = match resolved {
            Some(r) => r,
            None if validate_cli_model_id(value) => value,
            None => continue,
        };
        if out.iter().any(|m| m.api_model_id == id) {
            continue;
        }
        let name = item
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty() && n.len() <= 80)
            .map(|n| {
                if n.to_ascii_lowercase().starts_with("claude") {
                    n.to_string()
                } else {
                    format!("Claude {n}")
                }
            })
            .unwrap_or_else(|| id.to_string());
        let mut d = DiscoveredModel::new(id, &name, ModelSource::CliCache, RunnableVia::Cli);
        d.description = item
            .get("description")
            .and_then(Value::as_str)
            .map(|t| t.chars().take(160).collect());
        let effort = item.get("supportsEffort").and_then(Value::as_bool) == Some(true);
        d.supports_effort = Some(effort);
        if effort {
            d.effort_levels = item
                .get("supportedEffortLevels")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter(|l| l.len() <= 12 && l.chars().all(|c| c.is_ascii_lowercase()))
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
        }
        d.supports_thinking = item
            .get("supportsAdaptiveThinking")
            .and_then(Value::as_bool);
        out.push(d);
    }
    if out.is_empty() {
        return Err(DiscoveryError::Parse(
            "the CLI listed no models".to_string(),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Orchestration: one provider, fallback chain
// ---------------------------------------------------------------------------------------------

/// Merges the live API list with CLI-side entries. A live id the CLI can also run becomes
/// `Both` (when `api_runs_via_cli`, i.e. the CLI signs in with the same API key, every live
/// model is runnable). CLI cache / list / alias entries missing from the API list are appended
/// (the CLI can run them); static fallbacks are NOT appended (they may not exist for this key).
fn merge_live_with_offline(
    mut live: Vec<DiscoveredModel>,
    offline: &[DiscoveredModel],
    api_runs_via_cli: bool,
) -> Vec<DiscoveredModel> {
    for l in &mut live {
        if api_runs_via_cli || offline.iter().any(|o| o.api_model_id == l.api_model_id) {
            l.runnable_via = RunnableVia::Both;
        }
    }
    for o in offline {
        if matches!(
            o.source,
            ModelSource::CliCache | ModelSource::Alias | ModelSource::CliList
        ) && !live.iter().any(|l| l.api_model_id == o.api_model_id)
        {
            live.push(o.clone());
        }
    }
    live
}

fn dominant_offline_source(models: &[DiscoveredModel]) -> ModelSource {
    for src in [
        ModelSource::CliList,
        ModelSource::CliCache,
        ModelSource::Alias,
    ] {
        if models.iter().any(|m| m.source == src) {
            return src;
        }
    }
    ModelSource::Fallback
}

/// Runs discovery for one provider. Order: API listing (key) merged with the provider CLI's own
/// list -> (API failure) the CLI list, else the last good list -> CLI cache / aliases -> static
/// fallback. The CLI listing and the API listing run concurrently. Never panics, never logs
/// credentials. A live success with zero models is valid ("the account really has none").
pub async fn discover_provider(
    d: &dyn ModelDiscovery,
    http: &reqwest::Client,
    home: &Path,
    last_good: Option<&[DiscoveredModel]>,
) -> DiscoveryOutcome {
    let started = Instant::now();
    let offline = d.offline_models(home);
    let provider = d.provider().as_str();
    let cli_fut = async {
        match tokio::time::timeout(CLI_LIST_BUDGET, d.discover_cli(home)).await {
            Ok(Ok(Some(v))) if !v.is_empty() => Some(v),
            Ok(Ok(_)) => None,
            Ok(Err(e)) => {
                tracing::debug!(provider, error_kind = ?e.kind(), "cli model listing failed");
                None
            }
            Err(_) => {
                tracing::debug!(provider, "cli model listing timed out");
                None
            }
        }
    };
    let live_fut = async {
        match tokio::time::timeout(PROVIDER_BUDGET, d.discover_live(http)).await {
            Ok(r) => r,
            Err(_) => Err(DiscoveryError::Network(
                "provider time budget exceeded".to_string(),
            )),
        }
    };
    let (cli, live) = tokio::join!(cli_fut, live_fut);
    let fetched_at = Utc::now();
    match live {
        Ok(models) => {
            tracing::debug!(
                provider,
                count = models.len(),
                duration_ms = started.elapsed().as_millis() as u64,
                "model discovery ok"
            );
            let local = cli.as_deref().unwrap_or(&offline);
            DiscoveryOutcome {
                models: merge_live_with_offline(models, local, d.api_models_run_via_cli(home)),
                source: ModelSource::Live,
                stale: false,
                error: None,
                fetched_at,
            }
        }
        Err(DiscoveryError::NoCredentials) => {
            let models = cli.unwrap_or(offline);
            DiscoveryOutcome {
                source: dominant_offline_source(&models),
                models,
                stale: false,
                error: None,
                fetched_at,
            }
        }
        Err(e) => {
            let kind = e.kind();
            tracing::warn!(provider, error_kind = ?kind, duration_ms = started.elapsed().as_millis() as u64, "model discovery failed; using previous list");
            if let Some(models) = cli.filter(|m| m.iter().any(|x| x.source == ModelSource::CliList))
            {
                // The API key failed but the CLI knows the account's models: that list is
                // current, so it is not marked stale.
                return DiscoveryOutcome {
                    source: dominant_offline_source(&models),
                    models,
                    stale: false,
                    error: None,
                    fetched_at,
                };
            }
            match last_good.filter(|g| !g.is_empty()) {
                Some(good) => {
                    let relabelled: Vec<DiscoveredModel> = good
                        .iter()
                        .cloned()
                        .map(|mut m| {
                            if matches!(m.source, ModelSource::Live | ModelSource::CliList) {
                                m.source = ModelSource::LastGood;
                            }
                            m
                        })
                        .collect();
                    DiscoveryOutcome {
                        models: relabelled,
                        source: ModelSource::LastGood,
                        stale: true,
                        error: Some(kind),
                        fetched_at,
                    }
                }
                None => DiscoveryOutcome {
                    source: dominant_offline_source(&offline),
                    models: offline,
                    stale: true,
                    error: Some(kind),
                    fetched_at,
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Cache / single-flight service
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct SlotState {
    fingerprint: u64,
    fetched_at: Option<Instant>,
    ttl: Duration,
    outcome: Option<DiscoveryOutcome>,
    last_good: Option<Vec<DiscoveredModel>>,
    last_forced: Option<Instant>,
}

#[derive(Default)]
struct Slot {
    /// Held while a refresh is running: concurrent callers wait and then reuse its result.
    gate: tokio::sync::Mutex<()>,
    state: Mutex<SlotState>,
}

/// Per-provider TTL cache with single-flight refresh. A failed run never overwrites the last
/// good list; success lives 15 min, failure 60 s, Ollama 30 s; the cache of a provider is
/// dropped when its credential fingerprint changes.
#[derive(Clone)]
pub struct DiscoveryService {
    http: reqwest::Client,
    local_http: reqwest::Client,
    slots: Arc<HashMap<ProviderId, Arc<Slot>>>,
    success_ttl: Duration,
    failure_ttl: Duration,
    local_ttl: Duration,
    min_force_interval: Duration,
}

impl Default for DiscoveryService {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscoveryService {
    pub fn new() -> Self {
        Self::with_clients(discovery_http_client(), discovery_http_client_local())
    }

    pub fn with_clients(http: reqwest::Client, local_http: reqwest::Client) -> Self {
        let slots = ProviderId::ALL
            .into_iter()
            .map(|p| (p, Arc::new(Slot::default())))
            .collect();
        Self {
            http,
            local_http,
            slots: Arc::new(slots),
            success_ttl: SUCCESS_TTL,
            failure_ttl: FAILURE_TTL,
            local_ttl: LOCAL_TTL,
            min_force_interval: MIN_FORCE_INTERVAL,
        }
    }

    pub fn with_ttls(mut self, success: Duration, failure: Duration, local: Duration) -> Self {
        self.success_ttl = success;
        self.failure_ttl = failure;
        self.local_ttl = local;
        self
    }

    pub fn with_min_force_interval(mut self, d: Duration) -> Self {
        self.min_force_interval = d;
        self
    }

    /// Latest outcome (fresh or stale) without any network access or waiting.
    pub fn cached(&self, provider: ProviderId) -> Option<DiscoveryOutcome> {
        let slot = self.slots.get(&provider)?;
        let st = slot.state.lock().unwrap_or_else(|p| p.into_inner());
        st.outcome.clone()
    }

    /// Last successful live list (survives failed refreshes).
    pub fn last_good(&self, provider: ProviderId) -> Option<Vec<DiscoveredModel>> {
        let slot = self.slots.get(&provider)?;
        let st = slot.state.lock().unwrap_or_else(|p| p.into_inner());
        st.last_good.clone()
    }

    /// Seeds the last-good list (e.g. from the store at startup) without touching the TTL.
    pub fn seed_last_good(&self, provider: ProviderId, models: Vec<DiscoveredModel>) {
        if let Some(slot) = self.slots.get(&provider) {
            let mut st = slot.state.lock().unwrap_or_else(|p| p.into_inner());
            if st.last_good.is_none() && !models.is_empty() {
                st.last_good = Some(models);
            }
        }
    }

    fn fresh(&self, st: &SlotState, fp: u64) -> Option<DiscoveryOutcome> {
        let (outcome, at) = (st.outcome.as_ref()?, st.fetched_at?);
        (st.fingerprint == fp && at.elapsed() < st.ttl).then(|| outcome.clone())
    }

    /// Returns the cached outcome while fresh, otherwise refreshes (one refresh at a time per
    /// provider). `force` skips the TTL but is itself rate limited to one run per
    /// `min_force_interval`.
    pub async fn discover(
        &self,
        d: &dyn ModelDiscovery,
        home: &Path,
        force: bool,
    ) -> DiscoveryOutcome {
        let provider = d.provider();
        let Some(slot) = self.slots.get(&provider).cloned() else {
            return discover_provider(d, &self.http, home, None).await;
        };
        let fp = d.fingerprint();
        let force_allowed = |st: &SlotState| {
            force
                && st
                    .last_forced
                    .is_none_or(|t| t.elapsed() >= self.min_force_interval)
        };
        {
            let st = slot.state.lock().unwrap_or_else(|p| p.into_inner());
            if !force_allowed(&st) {
                if let Some(o) = self.fresh(&st, fp) {
                    return o;
                }
            }
        }
        let _gate = slot.gate.lock().await;
        let run_forced;
        let last_good;
        {
            let mut st = slot.state.lock().unwrap_or_else(|p| p.into_inner());
            // Someone else refreshed while we waited for the gate.
            if let Some(o) = self.fresh(&st, fp) {
                let recently_forced = st
                    .last_forced
                    .is_some_and(|t| t.elapsed() < self.min_force_interval);
                if !force || recently_forced {
                    return o;
                }
            }
            run_forced = force_allowed(&st);
            if st.fingerprint != fp {
                // Key / endpoint changed: nothing learned under the old one may be reused.
                st.last_good = None;
                st.outcome = None;
            }
            last_good = st.last_good.clone();
        }
        let client = if provider == ProviderId::OllamaLocal {
            &self.local_http
        } else {
            &self.http
        };
        let outcome = discover_provider(d, client, home, last_good.as_deref()).await;
        let mut st = slot.state.lock().unwrap_or_else(|p| p.into_inner());
        st.fingerprint = fp;
        st.fetched_at = Some(Instant::now());
        st.ttl = if outcome.error.is_some() {
            self.failure_ttl
        } else if provider == ProviderId::OllamaLocal {
            self.local_ttl
        } else {
            self.success_ttl
        };
        if outcome.is_live_success() {
            st.last_good = Some(outcome.models.clone());
        }
        if run_forced {
            st.last_forced = Some(Instant::now());
        }
        st.outcome = Some(outcome.clone());
        outcome
    }

    /// Discovers all five providers in parallel.
    pub async fn discover_all(
        &self,
        creds: &ProviderCredentials,
        home: &Path,
        force: bool,
    ) -> HashMap<ProviderId, DiscoveryOutcome> {
        let futs = ProviderId::ALL.into_iter().map(|p| async move {
            let d = discoverer_for(p, creds);
            (p, self.discover(d.as_ref(), home, force).await)
        });
        futures_util::future::join_all(futs)
            .await
            .into_iter()
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Tests (fake HTTP server on 127.0.0.1; no real network, no real keys)
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap as AxHeaders, StatusCode, Uri};
    use axum::response::IntoResponse;
    use axum::Router;

    const SECRET: &str = "SECRET-KEY-123";

    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        uri: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    type Responder = dyn Fn(&Seen) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync;

    struct Mock {
        seen: Mutex<Vec<Seen>>,
        responder: Box<Responder>,
    }

    impl Mock {
        fn requests(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    async fn handle(
        State(m): State<Arc<Mock>>,
        method: axum::http::Method,
        uri: Uri,
        headers: AxHeaders,
        body: String,
    ) -> impl IntoResponse {
        let seen = Seen {
            method: method.to_string(),
            uri: uri.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                .collect(),
            body,
        };
        let (status, hdrs, body) = (m.responder)(&seen);
        m.seen.lock().unwrap().push(seen);
        let mut resp = (StatusCode::from_u16(status).unwrap(), body).into_response();
        for (k, v) in hdrs {
            resp.headers_mut()
                .insert(k, axum::http::HeaderValue::from_str(&v).unwrap());
        }
        resp
    }

    async fn spawn_mock<F>(responder: F) -> (String, Arc<Mock>)
    where
        F: Fn(&Seen) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync + 'static,
    {
        let mock = Arc::new(Mock {
            seen: Mutex::new(Vec::new()),
            responder: Box::new(responder),
        });
        let app = Router::new().fallback(handle).with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), mock)
    }

    fn json_ok(v: Value) -> (u16, Vec<(&'static str, String)>, String) {
        (
            200,
            vec![("content-type", "application/json".into())],
            v.to_string(),
        )
    }

    fn header<'a>(s: &'a Seen, name: &str) -> Option<&'a str> {
        s.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query(s: &Seen, key: &str) -> Option<String> {
        let q = s.uri.split_once('?')?.1;
        q.split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_string())
    }

    fn client() -> reqwest::Client {
        discovery_http_client()
    }

    fn tmp_home(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mirk-disc-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join(".codex")).unwrap();
        std::fs::create_dir_all(d.join(".claude")).unwrap();
        d
    }

    fn anthropic(base: &str) -> AnthropicDiscovery {
        AnthropicDiscovery {
            base: base.to_string(),
            api_key: Some(SECRET.to_string()),
        }
    }

    // ---- Anthropic ----

    #[tokio::test]
    async fn anthropic_follows_after_id_chain_with_headers() {
        let (base, mock) = spawn_mock(|s| match query(s, "after_id").as_deref() {
            None => json_ok(serde_json::json!({
                "data": [{"id": "claude-a", "display_name": "A", "type": "model"}],
                "has_more": true, "last_id": "claude-a"})),
            Some("claude-a") => json_ok(serde_json::json!({
                "data": [{"id": "claude-b", "display_name": "B", "type": "model", "max_input_tokens": 200000}],
                "has_more": true, "last_id": "claude-b"})),
            _ => json_ok(serde_json::json!({
                "data": [{"id": "claude-c", "display_name": "C", "type": "model"}],
                "has_more": false, "last_id": "claude-c"})),
        })
        .await;
        let models = anthropic(&base).discover_live(&client()).await.unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.api_model_id.as_str()).collect();
        assert_eq!(ids, ["claude-a", "claude-b", "claude-c"]);
        assert_eq!(models[1].context_window_tokens, Some(200_000));
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(query(&reqs[1], "after_id").as_deref(), Some("claude-a"));
        assert_eq!(query(&reqs[0], "limit").as_deref(), Some("1000"));
        for r in &reqs {
            assert_eq!(header(r, "x-api-key"), Some(SECRET));
            assert_eq!(header(r, "anthropic-version"), Some("2023-06-01"));
            assert!(!r.uri.contains(SECRET), "key must never be in the URL");
        }
    }

    #[tokio::test]
    async fn anthropic_repeated_cursor_and_page_cap_terminate() {
        // same last_id forever -> loop must break after the second request
        let (base, mock) = spawn_mock(|_| {
            json_ok(serde_json::json!({
                "data": [{"id": "claude-x", "display_name": "X", "type": "model"}],
                "has_more": true, "last_id": "same"}))
        })
        .await;
        let models = anthropic(&base).discover_live(&client()).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(mock.requests().len(), 2);

        // ever-new cursors -> capped at MAX_PAGES
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = counter.clone();
        let (base, mock) = spawn_mock(move |_| {
            let n = c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            json_ok(serde_json::json!({
                "data": [{"id": format!("m{n}"), "type": "model"}],
                "has_more": true, "last_id": format!("m{n}")}))
        })
        .await;
        let models = anthropic(&base).discover_live(&client()).await.unwrap();
        assert_eq!(mock.requests().len(), MAX_PAGES);
        assert_eq!(models.len(), MAX_PAGES);
    }

    #[tokio::test]
    async fn bad_remote_ids_are_skipped_not_fatal() {
        let long = "x".repeat(300);
        let (base, _m) = spawn_mock(move |_| {
            json_ok(serde_json::json!({"data": [
                {"id": "../x", "type": "model"},
                {"id": "a?b", "type": "model"},
                {"id": long, "type": "model"},
                {"id": "ok-model", "display_name": "Ok\u{0007}\nName", "type": "model"},
            ], "has_more": false}))
        })
        .await;
        let models = anthropic(&base).discover_live(&client()).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].api_model_id, "ok-model");
        assert_eq!(models[0].display_name, "OkName");
    }

    // ---- Gemini ----

    #[tokio::test]
    async fn gemini_pages_filters_and_key_is_header_only() {
        let (base, mock) = spawn_mock(|s| match query(s, "pageToken").as_deref() {
            None => json_ok(serde_json::json!({
                "models": [
                    {"name": "models/gemini-2.5-pro", "displayName": "Gemini 2.5 Pro",
                     "inputTokenLimit": 1048576, "outputTokenLimit": 65536,
                     "supportedGenerationMethods": ["generateContent", "countTokens"], "thinking": true},
                    {"name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"]}],
                "nextPageToken": "tok2"})),
            _ => json_ok(serde_json::json!({
                "models": [
                    {"name": "models/gemini-x-preview", "displayName": "X",
                     "supportedGenerationMethods": ["generateContent"]},
                    {"name": "models/chat-but-embed-only", "supportedGenerationMethods": ["embedContent"]}]})),
        })
        .await;
        let d = GeminiDiscovery {
            base: base.clone(),
            api_key: Some(SECRET.to_string()),
        };
        let models = d.discover_live(&client()).await.unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.api_model_id.as_str()).collect();
        assert_eq!(ids, ["gemini-2.5-pro", "gemini-x-preview"]);
        assert_eq!(models[0].context_window_tokens, Some(1_048_576));
        assert_eq!(models[0].max_output_tokens, Some(65_536));
        assert_eq!(models[0].supports_thinking, Some(true));
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(query(&reqs[1], "pageToken").as_deref(), Some("tok2"));
        for r in &reqs {
            assert_eq!(header(r, "x-goog-api-key"), Some(SECRET));
            assert!(!r.uri.contains(SECRET));
            assert!(!r.uri.contains("key="));
        }
    }

    // ---- OpenAI ----

    #[test]
    fn openai_filter_keeps_chat_models_only() {
        for ok in [
            "gpt-5.4",
            "o4-mini",
            "gpt-5.3-codex",
            "chatgpt-4o-latest",
            "o3",
        ] {
            assert!(openai_is_chat_model(ok), "{ok}");
        }
        for bad in [
            "text-embedding-3-large",
            "tts-1",
            "dall-e-3",
            "whisper-1",
            "gpt-image-1",
            "gpt-4o-realtime-preview",
            "gpt-4o-audio-preview",
            "omni-moderation-latest",
            "davinci-002",
            "gpt-4o-mini-transcribe",
            "computer-use-preview",
        ] {
            assert!(!openai_is_chat_model(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn openai_bearer_filter_and_snapshots() {
        let (base, mock) = spawn_mock(|_| {
            json_ok(serde_json::json!({"object": "list", "data": [
                {"id": "gpt-5.4", "object": "model"},
                {"id": "gpt-5.4-2025-10-01", "object": "model"},
                {"id": "o4-mini", "object": "model"},
                {"id": "text-embedding-3-large", "object": "model"},
                {"id": "tts-1", "object": "model"},
                {"id": "whisper-1", "object": "model"},
                {"id": "dall-e-3", "object": "model"},
                {"id": "gpt-old", "object": "model", "shutdown_date": "2027-01-01"},
            ]}))
        })
        .await;
        let d = OpenAiDiscovery {
            base: format!("{base}/v1"),
            api_key: Some(SECRET.to_string()),
            first_party: true,
        };
        let models = d.discover_live(&client()).await.unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.api_model_id.as_str()).collect();
        assert_eq!(ids, ["gpt-5.4", "gpt-5.4-2025-10-01", "o4-mini", "gpt-old"]);
        assert!(models[1].snapshot && !models[1].default_enabled());
        assert!(models[3].deprecated && !models[3].default_enabled());
        assert!(models[0].default_enabled());
        let r = &mock.requests()[0];
        assert!(r.uri.starts_with("/v1/models"));
        assert_eq!(
            header(r, "authorization"),
            Some(format!("Bearer {SECRET}").as_str())
        );
        assert!(!r.uri.contains(SECRET));

        // third-party gateway: no name filter
        let d = OpenAiDiscovery {
            base: format!("{base}/v1"),
            api_key: Some(SECRET.to_string()),
            first_party: false,
        };
        assert_eq!(d.discover_live(&client()).await.unwrap().len(), 8);
    }

    // ---- error handling ----

    #[tokio::test]
    async fn status_errors_map_to_kinds_without_leaking_the_key() {
        let (base, _m) = spawn_mock(|_| (401, vec![], format!("bad key {SECRET}"))).await;
        let err = anthropic(&base).discover_live(&client()).await.unwrap_err();
        assert!(matches!(err, DiscoveryError::Unauthorized));
        assert!(!format!("{err} {err:?}").contains(SECRET));

        let (base, _m) =
            spawn_mock(|_| (429, vec![("retry-after", "2".to_string())], String::new())).await;
        let err = anthropic(&base).discover_live(&client()).await.unwrap_err();
        match err {
            DiscoveryError::RateLimited { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(2)))
            }
            other => panic!("{other:?}"),
        }
        let (base, _m) = spawn_mock(|_| {
            (
                429,
                vec![("retry-after", "9999".to_string())],
                String::new(),
            )
        })
        .await;
        match anthropic(&base).discover_live(&client()).await.unwrap_err() {
            DiscoveryError::RateLimited { retry_after } => {
                assert_eq!(retry_after, Some(MAX_RETRY_AFTER))
            }
            other => panic!("{other:?}"),
        }

        let (base, _m) = spawn_mock(|_| (500, vec![], "boom".into())).await;
        assert!(matches!(
            anthropic(&base).discover_live(&client()).await.unwrap_err(),
            DiscoveryError::Http(500)
        ));

        // redirects are not followed and are not success
        let (base, mock) = spawn_mock(|_| {
            (
                302,
                vec![("location", "http://127.0.0.1:1/steal".to_string())],
                String::new(),
            )
        })
        .await;
        assert!(matches!(
            anthropic(&base).discover_live(&client()).await.unwrap_err(),
            DiscoveryError::Http(302)
        ));
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn timeout_is_a_network_error_and_secret_free() {
        // an address that never answers: use a listener that accepts and never replies
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        });
        let fast =
            discovery_http_client_with(Duration::from_millis(300), Duration::from_millis(300));
        let err = anthropic(&format!("http://{addr}"))
            .discover_live(&fast)
            .await
            .unwrap_err();
        match &err {
            DiscoveryError::Network(m) => {
                assert!(!m.contains(SECRET));
                assert!(!m.contains("127.0.0.1"), "URL/host must be stripped: {m}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn empty_list_is_valid_and_bad_json_is_a_parse_error() {
        let (base, _m) =
            spawn_mock(|_| json_ok(serde_json::json!({"data": [], "has_more": false}))).await;
        assert!(anthropic(&base)
            .discover_live(&client())
            .await
            .unwrap()
            .is_empty());

        let (base, _m) = spawn_mock(|_| (200, vec![], "{not json".into())).await;
        assert!(matches!(
            anthropic(&base).discover_live(&client()).await.unwrap_err(),
            DiscoveryError::Parse(_)
        ));
        let (base, _m) = spawn_mock(|_| json_ok(serde_json::json!({"unexpected": 1}))).await;
        assert!(matches!(
            anthropic(&base).discover_live(&client()).await.unwrap_err(),
            DiscoveryError::Parse(_)
        ));
    }

    #[tokio::test]
    async fn invalid_base_urls_are_refused_before_any_request() {
        let d = anthropic("http://evil.example.com");
        assert!(matches!(
            d.discover_live(&client()).await.unwrap_err(),
            DiscoveryError::Network(_)
        ));
        assert!(validate_base_url("https://api.openai.com/v1"));
        assert!(validate_base_url("http://localhost:1234/v1"));
        assert!(!validate_base_url("http://example.com"));
        assert!(!validate_base_url("https://user:pw@example.com"));
        assert!(!validate_base_url("ftp://example.com"));
    }

    // ---- fallback chain + cache ----

    #[tokio::test]
    async fn failures_fall_back_to_last_good_then_static_and_never_clobber_the_cache() {
        let home = tmp_home("fallback");
        let flip = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let f2 = flip.clone();
        let (base, mock) = spawn_mock(move |_| {
            match f2.load(std::sync::atomic::Ordering::SeqCst) {
                0 => json_ok(serde_json::json!({"data": [{"id": "claude-live-1", "display_name": "L1", "type": "model"}], "has_more": false})),
                1 => (401, vec![], String::new()),
                2 => (200, vec![], "garbage".into()),
                _ => (429, vec![("retry-after", "2".to_string())], String::new()),
            }
        })
        .await;
        let svc = DiscoveryService::with_clients(client(), client())
            .with_ttls(
                Duration::from_millis(0),
                Duration::from_millis(0),
                Duration::ZERO,
            )
            .with_min_force_interval(Duration::ZERO);
        let d = anthropic(&base);

        // no previous list, 401 -> static/alias fallback, flagged stale with error kind
        flip.store(1, std::sync::atomic::Ordering::SeqCst);
        let o = svc.discover(&d, &home, true).await;
        assert_eq!(o.error, Some(DiscoveryErrorKind::Unauthorized));
        assert!(o.stale && !o.source.is_live());
        assert!(o.models.iter().any(|m| m.api_model_id == "opus"));
        assert!(svc.last_good(ProviderId::ClaudeCode).is_none());

        // success populates last-good (+ aliases the CLI can run)
        flip.store(0, std::sync::atomic::Ordering::SeqCst);
        let o = svc.discover(&d, &home, true).await;
        assert!(o.is_live_success());
        assert!(o
            .models
            .iter()
            .any(|m| m.api_model_id == "claude-live-1" && m.source == ModelSource::Live));
        // Either the bare alias (no CLI here) or the CLI's resolved id (`claude-opus-…`).
        assert!(o.models.iter().any(|m| m.api_model_id.contains("opus")));
        assert_eq!(
            svc.last_good(ProviderId::ClaudeCode).unwrap().len(),
            o.models.len()
        );

        // bad JSON and 429 -> last good served, cache NOT overwritten
        for state in [2u8, 3u8] {
            flip.store(state, std::sync::atomic::Ordering::SeqCst);
            let o = svc.discover(&d, &home, true).await;
            assert_eq!(o.source, ModelSource::LastGood);
            assert!(o.stale && o.error.is_some());
            assert!(o.models.iter().any(|m| m.api_model_id == "claude-live-1"));
            assert!(o.models.iter().all(|m| m.source != ModelSource::Live));
            assert!(svc
                .last_good(ProviderId::ClaudeCode)
                .unwrap()
                .iter()
                .any(|m| m.api_model_id == "claude-live-1" && m.source == ModelSource::Live));
        }
        assert!(mock.requests().len() >= 4);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn ttl_force_rate_limit_and_fingerprint_invalidation() {
        let home = tmp_home("ttl");
        let (base, mock) = spawn_mock(|_| {
            json_ok(serde_json::json!({"data": [{"id": "claude-a", "type": "model"}], "has_more": false}))
        })
        .await;
        let svc = DiscoveryService::with_clients(client(), client());
        let d = anthropic(&base);
        svc.discover(&d, &home, false).await;
        svc.discover(&d, &home, false).await;
        assert_eq!(
            mock.requests().len(),
            1,
            "second call served from the 15-minute cache"
        );
        svc.discover(&d, &home, true).await; // forced -> second request
        assert_eq!(mock.requests().len(), 2);
        svc.discover(&d, &home, true).await; // forced again within 10 s -> coalesced
        assert_eq!(mock.requests().len(), 2);

        // key rotation invalidates the cache and the last-good list
        let d2 = AnthropicDiscovery {
            base: base.clone(),
            api_key: Some("OTHER-KEY-456".to_string()),
        };
        svc.discover(&d2, &home, false).await;
        assert_eq!(mock.requests().len(), 3);

        // key removed: no credentials -> offline models only, nothing stale-live is reused
        let d3 = AnthropicDiscovery {
            base,
            api_key: None,
        };
        let o = svc.discover(&d3, &home, false).await;
        assert!(o.models.iter().all(|m| m.source != ModelSource::Live));
        assert_eq!(mock.requests().len(), 3, "no key -> no request");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn no_credentials_means_no_network_and_static_or_cli_lists() {
        let home = tmp_home("nokey");
        let (base, mock) = spawn_mock(|_| (200, vec![], "{}".into())).await;
        let gem = GeminiDiscovery {
            base: base.clone(),
            api_key: None,
        };
        let o = discover_provider(&gem, &client(), &home, None).await;
        assert_eq!(o.source, ModelSource::Fallback);
        assert!(!o.source.is_live());
        assert!(o.error.is_none());
        assert!(o.models.iter().all(|m| m.source == ModelSource::Fallback));
        assert_eq!(mock.requests().len(), 0);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn outcome_json_and_debug_never_contain_the_key() {
        let home = tmp_home("leak");
        let (base, _m) = spawn_mock(|_| (401, vec![], SECRET.to_string())).await;
        let o = discover_provider(&anthropic(&base), &client(), &home, None).await;
        let json = serde_json::to_string(&o).unwrap();
        assert!(!json.contains(SECRET) && !format!("{o:?}").contains(SECRET));
        let creds =
            credentials_from_lookup(|k| (k == "ANTHROPIC_API_KEY").then(|| SECRET.to_string()));
        assert!(!format!("{creds:?}").contains(SECRET));
        let _ = std::fs::remove_dir_all(&home);
    }

    // ---- Ollama ----

    #[test]
    fn ollama_host_normalisation() {
        assert_eq!(ollama_base_from_host(None), "http://127.0.0.1:11434");
        assert_eq!(ollama_base_from_host(Some("")), "http://127.0.0.1:11434");
        assert_eq!(
            ollama_base_from_host(Some("127.0.0.1:5555")),
            "http://127.0.0.1:5555"
        );
        assert_eq!(
            ollama_base_from_host(Some("0.0.0.0")),
            "http://127.0.0.1:11434"
        );
        assert_eq!(
            ollama_base_from_host(Some("0.0.0.0:9")),
            "http://127.0.0.1:9"
        );
        assert_eq!(
            ollama_base_from_host(Some("http://gpu-box:11434/")),
            "http://gpu-box:11434"
        );
        assert_eq!(
            ollama_base_from_host(Some("https://ollama.lan")),
            "https://ollama.lan:11434"
        );
    }

    #[tokio::test]
    async fn ollama_tags_show_context_capabilities_and_ollama_host() {
        let (base, mock) = spawn_mock(|s| {
            if s.uri.starts_with("/api/tags") {
                json_ok(serde_json::json!({"models": [
                    {"name": "llama3:8b"}, {"name": "nomic-embed-text:latest"},
                    {"name": "hf.co/org/model:q4"}, {"name": "../evil"}]}))
            } else {
                let body: Value = serde_json::from_str(&s.body).unwrap();
                match body["model"].as_str().unwrap() {
                    "llama3:8b" => json_ok(serde_json::json!({
                        "capabilities": ["completion", "tools"],
                        "model_info": {"general.architecture": "llama", "llama.context_length": 8192}})),
                    "nomic-embed-text:latest" => json_ok(serde_json::json!({
                        "capabilities": ["embedding"],
                        "model_info": {"general.architecture": "nomic-bert", "nomic-bert.context_length": 2048}})),
                    _ => (500, vec![], String::new()),
                }
            }
        })
        .await;
        // Resolve the host exactly as the environment would: OLLAMA_HOST=host:port.
        let host = base.trim_start_matches("http://").to_string();
        let creds = credentials_from_lookup(|k| (k == "OLLAMA_HOST").then(|| host.clone()));
        let d = discoverer_for(ProviderId::OllamaLocal, &creds);
        let models = d.discover_live(&client()).await.unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.api_model_id.as_str()).collect();
        assert_eq!(ids, ["llama3:8b", "hf.co/org/model:q4"]);
        assert_eq!(models[0].context_window_tokens, Some(8192));
        assert_eq!(
            models[1].context_window_tokens, None,
            "failed /api/show keeps the model"
        );
        assert!(models.iter().all(|m| m.runnable_via == RunnableVia::Both));
        let reqs = mock.requests();
        assert!(reqs
            .iter()
            .any(|r| r.method == "GET" && r.uri == "/api/tags"));
        assert_eq!(reqs.iter().filter(|r| r.method == "POST").count(), 3);
    }

    // ---- CLI-only sources ----

    #[test]
    fn codex_cache_is_parsed_defensively() {
        let good = r#"{"fetched_at":"x","models":[
            {"slug":"gpt-5.5","display_name":"GPT-5.5","context_window":272000,"supported_reasoning_levels":["low","high"]},
            {"slug":"hidden-one","visibility":"hide"},
            {"id":"bad id with spaces"},
            {"unknown":"shape"}, 42, null]}"#;
        let m = parse_codex_models_cache(good, Some(Duration::from_secs(60)));
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].api_model_id, "gpt-5.5");
        assert_eq!(m[0].context_window_tokens, Some(272_000));
        assert_eq!(m[0].supports_thinking, Some(true));
        assert!(!m[0].stale && m[0].source == ModelSource::CliCache);
        assert!(parse_codex_models_cache(good, Some(Duration::from_secs(90_000)))[0].stale);

        for garbage in [
            "",
            "not json",
            "{}",
            "[]",
            r#"{"models":"nope"}"#,
            r#"{"models":[]}"#,
            "null",
        ] {
            assert!(
                parse_codex_models_cache(garbage, None).is_empty(),
                "{garbage}"
            );
        }
    }

    #[test]
    fn codex_offline_falls_back_and_config_only_yields_exact_model_keys() {
        let home = tmp_home("codex");
        // nothing at all -> static fallback
        let m = codex_offline_models(&home);
        assert!(m.iter().all(|x| x.source == ModelSource::Fallback));
        assert!(m.len() >= 3);

        // corrupt cache -> still the fallback, no panic
        std::fs::write(home.join(".codex/models_cache.json"), "\u{0}\u{1}not json").unwrap();
        assert!(codex_offline_models(&home)
            .iter()
            .all(|x| x.source == ModelSource::Fallback));

        std::fs::write(
            home.join(".codex/config.toml"),
            "model_reasoning_effort = \"high\"\nmodel_provider = \"openai\"\nmodel = \"gpt-5.4\"\n\n[profiles.fast]\nmodel = \"gpt-mini\"\nmodel_reasoning_effort = \"low\"\n",
        )
        .unwrap();
        let m = codex_offline_models(&home);
        let ids: Vec<_> = m.iter().map(|x| x.api_model_id.as_str()).collect();
        assert!(ids.contains(&"gpt-5.4") && ids.contains(&"gpt-mini"));
        assert!(!ids.contains(&"high") && !ids.contains(&"openai") && !ids.contains(&"low"));

        // valid cache wins over the static list
        std::fs::write(
            home.join(".codex/models_cache.json"),
            r#"{"models":[{"slug":"gpt-9","display_name":"GPT-9"}]}"#,
        )
        .unwrap();
        let m = codex_offline_models(&home);
        assert!(m
            .iter()
            .any(|x| x.api_model_id == "gpt-9" && x.source == ModelSource::CliCache));
        assert!(m.iter().all(|x| x.source != ModelSource::Fallback));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_offline_is_aliases_plus_settings_model() {
        let home = tmp_home("claude");
        let m = claude_offline_models(&home);
        let ids: Vec<_> = m.iter().map(|x| x.api_model_id.as_str()).collect();
        assert_eq!(ids, ["opus", "sonnet", "haiku"]);
        assert!(m.iter().all(|x| x.source == ModelSource::Alias));
        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"model":"claude-opus-4-6"}"#,
        )
        .unwrap();
        let m = claude_offline_models(&home);
        assert_eq!(m[0].api_model_id, "claude-opus-4-6");
        assert_eq!(m[0].source, ModelSource::CliCache);
        std::fs::write(home.join(".claude/settings.json"), r#"{"model":"-rf bad"}"#).unwrap();
        assert_eq!(claude_offline_models(&home).len(), 3);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn live_list_merges_with_cli_entries_and_marks_both() {
        let home = tmp_home("merge");
        std::fs::write(
            home.join(".codex/models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.4"},{"slug":"cli-only"}]}"#,
        )
        .unwrap();
        let (base, _m) = spawn_mock(|_| {
            json_ok(serde_json::json!({"data": [{"id": "gpt-5.4"}, {"id": "gpt-api-only"}]}))
        })
        .await;
        let d = OpenAiDiscovery {
            base: format!("{base}/v1"),
            api_key: Some(SECRET.to_string()),
            first_party: true,
        };
        let o = discover_provider(&d, &client(), &home, None).await;
        let by = |id: &str| o.models.iter().find(|m| m.api_model_id == id).unwrap();
        assert_eq!(by("gpt-5.4").runnable_via, RunnableVia::Both);
        assert_eq!(by("gpt-api-only").runnable_via, RunnableVia::Api);
        assert_eq!(by("cli-only").runnable_via, RunnableVia::Cli);
        assert_eq!(by("cli-only").source, ModelSource::CliCache);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn validators() {
        assert!(validate_model_id("claude-opus-4-6"));
        assert!(validate_model_id("gemini-2.5-pro"));
        assert!(!validate_model_id("../x"));
        assert!(!validate_model_id("a?b"));
        assert!(!validate_model_id(&"a".repeat(129)));
        assert!(!validate_model_id("-flag"));
        assert!(!validate_model_id("a\nb"));
        assert!(validate_ollama_name("hf.co/x/y:tag"));
        assert!(!validate_ollama_name("/abs"));
        assert!(!validate_model_id("hf.co/x/y:tag"));
        assert_eq!(sanitize_display_name("  \u{1b}[31mHi  ", "id"), "[31mHi");
        assert_eq!(sanitize_display_name("", "id"), "id");
        assert_eq!(
            sanitize_display_name(&"y".repeat(200), "id")
                .chars()
                .count(),
            96
        );
    }
}

#[cfg(test)]
mod cli_listing_tests {
    use super::*;

    const GEMINI_JSON: &str = r#"[
 {"modelId":"auto","name":"Auto","description":"x","contextLimits":{"inputTokens":1048576,"outputTokens":65536}},
 {"modelId":"gemini-2.5-pro","name":"gemini-2.5-pro","contextLimits":{"inputTokens":1048576,"outputTokens":65536}},
 {"modelId":"gemini-3.5-flash","name":"gemini-3.5-flash"},
 {"modelId":"gemini-3.1-flash-lite","name":"gemini-3.1-flash-lite"},
 {"modelId":"gemini-3.1-pro-preview","name":"gemini-3.1-pro-preview"},
 {"modelId":"gemini-3-flash-preview","name":"gemini-3-flash-preview"},
 {"modelId":"--evil flag"}, {"name":"no id"}
]"#;

    #[test]
    fn semver_and_gemini_list_parsing() {
        assert_eq!(parse_semver("0.72.0\n"), Some((0, 72, 0)));
        assert_eq!(parse_semver("codex-cli 0.174.0"), Some((0, 174, 0)));
        assert_eq!(parse_semver("nope"), None);
        assert!((0, 66, 9) < GEMINI_LIST_MIN_VERSION && (0, 67, 0) >= GEMINI_LIST_MIN_VERSION);
        let m = parse_gemini_models_list(GEMINI_JSON).unwrap();
        assert_eq!(m.len(), 6, "invalid ids are skipped");
        assert!(m
            .iter()
            .all(|x| x.source == ModelSource::CliList && x.runnable_via == RunnableVia::Cli));
        assert_eq!(m[1].context_window_tokens, Some(1_048_576));
        assert_eq!(m[1].max_output_tokens, Some(65_536));
        // Banner text around the JSON is tolerated; garbage is a parse error.
        assert_eq!(
            parse_gemini_models_list(&format!("Loaded cached credentials.\n{GEMINI_JSON}\n"))
                .unwrap()
                .len(),
            6
        );
        assert!(matches!(
            parse_gemini_models_list("<html>"),
            Err(DiscoveryError::Parse(_))
        ));
        assert!(matches!(
            parse_gemini_models_list("{\"a\":1}"),
            Err(DiscoveryError::Parse(_))
        ));
    }

    #[test]
    fn fallbacks_match_the_verified_catalogs() {
        let ids: Vec<_> = gemini_fallback_models()
            .into_iter()
            .map(|m| m.api_model_id)
            .collect();
        for want in [
            "auto",
            "gemini-2.5-pro",
            "gemini-3.5-flash",
            "gemini-3.1-flash-lite",
            "gemini-3.1-pro-preview",
            "gemini-3-flash-preview",
        ] {
            assert!(ids.iter().any(|i| i == want), "{want}");
        }
        assert!(!ids.iter().any(|i| i == "gemini-2.5-flash"));
        assert!(codex_fallback_models()
            .iter()
            .any(|m| m.api_model_id == "gpt-6.2-sol"));
        // Antigravity labels describe the id that really runs.
        for m in antigravity_fallback_models() {
            if m.api_model_id == "gemini-2.5-pro" {
                assert_eq!(m.display_name, "Gemini 2.5 Pro");
            }
        }
    }

    #[test]
    fn claude_initialize_menu_gives_real_names_and_verified_effort() {
        let stdout = concat!(
            "{\"type\":\"active_goal\"}\n",
            "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"mirk-models\",\"response\":{\"models\":[",
            "{\"value\":\"default\",\"resolvedModel\":\"claude-sonnet-5-5\",\"displayName\":\"Default (recommended)\"},",
            "{\"value\":\"opus\",\"resolvedModel\":\"claude-opus-5-5\",\"displayName\":\"Opus 5.5\",\"description\":\"Best for everyday, complex tasks\",\"supportsEffort\":true,\"supportedEffortLevels\":[\"low\",\"medium\",\"high\",\"xhigh\",\"max\"],\"supportsAdaptiveThinking\":true},",
            "{\"value\":\"sonnet\",\"resolvedModel\":\"claude-sonnet-5-5\",\"displayName\":\"Sonnet 5.5\",\"supportsEffort\":true,\"supportedEffortLevels\":[\"low\",\"high\"]},",
            "{\"value\":\"claude-haiku-4-5-20251001\",\"resolvedModel\":\"claude-haiku-4-5-20251001\",\"displayName\":\"Haiku 4.5\",\"overflow\":true},",
            "{\"value\":\"--evil\",\"resolvedModel\":\"--evil\",\"displayName\":\"x\"}",
            "]}}}\n"
        );
        let list = parse_claude_initialize_models(stdout).unwrap();
        let ids: Vec<&str> = list.iter().map(|m| m.api_model_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-haiku-4-5-20251001"
            ]
        );
        assert_eq!(list[0].display_name, "Claude Opus 5.5");
        assert!(list.iter().all(|m| !m.display_name.contains("latest")));
        assert_eq!(list[0].supports_effort, Some(true));
        assert_eq!(list[0].effort_levels.len(), 5);
        assert_eq!(list[1].effort_levels, ["low", "high"]);
        // Not reported by the CLI -> effort stays off.
        assert_eq!(list[2].supports_effort, Some(false));
        assert!(list[2].effort_levels.is_empty());

        let specs = crate::providers::specs_from_discovered(ProviderId::ClaudeCode, &list);
        assert!(specs[0].supports_effort && !specs[2].supports_effort);
        use mirk_core::router::EffortLevel;
        assert!(specs[1]
            .chat_effort(Some(EffortLevel::Medium), None)
            .is_err());
        assert_eq!(
            specs[1].chat_effort(Some(EffortLevel::High), None).unwrap(),
            Some(EffortLevel::High)
        );
        assert!(parse_claude_initialize_models("{\"type\":\"result\"}").is_err());
    }

    #[test]
    fn unverified_claude_aliases_never_enable_effort() {
        let home = std::env::temp_dir().join(format!("mirk-alias-effort-{}", uuid::Uuid::new_v4()));
        let specs = crate::providers::specs_from_discovered(
            ProviderId::ClaudeCode,
            &claude_offline_models(&home),
        );
        assert!(specs.iter().all(|s| !s.supports_effort));
        assert!(specs.iter().all(|s| !s.name.contains("latest")));
    }

    #[test]
    fn claude_help_aliases_are_parsed_from_the_model_section() {
        let help = "  --fallback-model <model>   Models to fall back to ('x')\n  --model <model>                       Model for the current session. Use an\n                                        alias for the latest model (e.g.\n                                        'fable', 'opus', or 'sonnet') or a\n                                        model's full name.\n  --mcp-config <c>   something 'nope'\n";
        assert_eq!(
            parse_claude_help_aliases(help),
            vec!["fable", "opus", "sonnet"]
        );
        assert!(parse_claude_help_aliases("nothing here").is_empty());
    }

    #[test]
    fn api_models_become_runnable_when_the_cli_uses_the_same_key() {
        let live = |id: &str| DiscoveredModel::new(id, id, ModelSource::Live, RunnableVia::Api);
        let cli = vec![DiscoveredModel::new(
            "gemini-2.5-pro",
            "x",
            ModelSource::CliList,
            RunnableVia::Cli,
        )];
        // OAuth CLI: only the intersection is runnable; the CLI-only id is appended.
        let m = merge_live_with_offline(vec![live("gemini-2.5-pro"), live("gemma-4")], &cli, false);
        let via = |id: &str| {
            m.iter()
                .find(|x| x.api_model_id == id)
                .unwrap()
                .runnable_via
        };
        assert_eq!(via("gemini-2.5-pro"), RunnableVia::Both);
        assert_eq!(via("gemma-4"), RunnableVia::Api);
        // API-key CLI: every live model can be selected ("API only - soon" trap gone).
        let m2 = merge_live_with_offline(vec![live("gemini-2.5-pro"), live("gemma-4")], &cli, true);
        assert!(m2.iter().all(|x| x.runnable_via == RunnableVia::Both));
        let m3 = merge_live_with_offline(vec![live("zz")], &cli, false);
        assert!(m3.iter().any(|x| x.api_model_id == "gemini-2.5-pro"));
    }

    /// Test double: a provider whose CLI answer and API answer are injected.
    struct Fake {
        cli: Result<Option<Vec<DiscoveredModel>>, DiscoveryErrorKind>,
        api_via_cli: bool,
        api_key: bool,
    }
    impl ModelDiscovery for Fake {
        fn provider(&self) -> ProviderId {
            ProviderId::GoogleGemini
        }
        fn offline_models(&self, _h: &Path) -> Vec<DiscoveredModel> {
            gemini_fallback_models()
        }
        fn discover_cli<'a>(
            &'a self,
            _h: &'a Path,
        ) -> BoxFuture<'a, Result<Option<Vec<DiscoveredModel>>, DiscoveryError>> {
            let r = self
                .cli
                .clone()
                .map_err(|_| DiscoveryError::Parse("bad".into()));
            Box::pin(async move { r })
        }
        fn api_models_run_via_cli(&self, _h: &Path) -> bool {
            self.api_via_cli
        }
        fn discover_live<'a>(
            &'a self,
            _h: &'a reqwest::Client,
        ) -> BoxFuture<'a, Result<Vec<DiscoveredModel>, DiscoveryError>> {
            let key = self.api_key;
            Box::pin(async move {
                if key {
                    Ok(vec![DiscoveredModel::new(
                        "gemma-4",
                        "Gemma 4",
                        ModelSource::Live,
                        RunnableVia::Api,
                    )])
                } else {
                    Err(DiscoveryError::NoCredentials)
                }
            })
        }
    }

    fn cli_models() -> Vec<DiscoveredModel> {
        parse_gemini_models_list(GEMINI_JSON).unwrap()
    }

    #[tokio::test]
    async fn cli_list_becomes_the_outcome_and_is_runnable_via_cli() {
        let d = Fake {
            cli: Ok(Some(cli_models())),
            api_via_cli: false,
            api_key: false,
        };
        let o = discover_provider(&d, &discovery_http_client(), &std::env::temp_dir(), None).await;
        assert_eq!(o.source, ModelSource::CliList);
        assert!(o.source.is_live() && o.error.is_none() && o.is_live_success());
        assert_eq!(o.models.len(), 6);
        assert!(o.models.iter().all(|m| m.runnable_via == RunnableVia::Cli));
    }

    #[tokio::test]
    async fn failing_cli_falls_back_to_the_static_list_and_old_cli_too() {
        for cli in [Err(DiscoveryErrorKind::Parse), Ok(None)] {
            let d = Fake {
                cli,
                api_via_cli: false,
                api_key: false,
            };
            let o =
                discover_provider(&d, &discovery_http_client(), &std::env::temp_dir(), None).await;
            assert_eq!(o.source, ModelSource::Fallback);
            assert!(o.models.iter().all(|m| m.source == ModelSource::Fallback));
        }
    }

    #[tokio::test]
    async fn key_plus_cli_with_api_key_auth_makes_all_models_selectable() {
        let d = Fake {
            cli: Ok(Some(cli_models())),
            api_via_cli: true,
            api_key: true,
        };
        let o = discover_provider(&d, &discovery_http_client(), &std::env::temp_dir(), None).await;
        assert_eq!(o.source, ModelSource::Live);
        assert!(o.models.iter().all(|m| m.runnable_via != RunnableVia::Api));
        assert!(o.models.iter().any(|m| m.api_model_id == "gemma-4"));
    }

    #[cfg(unix)]
    mod fake_cli {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
            let p = dir.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
        fn dir(tag: &str) -> std::path::PathBuf {
            let d = std::env::temp_dir().join(format!("mirk-cli-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        fn fake_gemini(d: &Path, version: &str, list_body: &str) -> std::path::PathBuf {
            script(
                d,
                "gemini",
                &format!("case \"$1\" in --version) echo {version};; models) {list_body};; esac"),
            )
        }

        #[tokio::test]
        async fn gemini_models_list_runs_the_fake_cli() {
            let d = dir("gm-ok");
            std::fs::write(d.join("list.json"), GEMINI_JSON).unwrap();
            let bin = fake_gemini(
                &d,
                "0.72.0",
                &format!("cat '{}'", d.join("list.json").display()),
            );
            let m = gemini_models_from_cli(&bin, Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(m.len(), 6);
            assert!(m.iter().all(|x| x.runnable_via == RunnableVia::Cli));
        }

        #[tokio::test]
        async fn gemini_old_cli_bad_json_exit41_and_timeout() {
            let d = dir("gm-bad");
            let old = fake_gemini(&d, "0.66.0", "echo should-not-run; exit 9");
            assert!(gemini_models_from_cli(&old, Duration::from_secs(10))
                .await
                .unwrap()
                .is_none());
            let bad = fake_gemini(&d, "0.72.0", "echo '<<not json>>'");
            assert!(matches!(
                gemini_models_from_cli(&bad, Duration::from_secs(10)).await,
                Err(DiscoveryError::Parse(_))
            ));
            let e41 = fake_gemini(&d, "0.72.0", "echo 'auth' >&2; exit 41");
            assert!(gemini_models_from_cli(&e41, Duration::from_secs(10))
                .await
                .is_err());
            let hung = script(
                &d,
                "gemini-hung",
                "case \"$1\" in --version) echo 0.72.0;; *) sleep 20;; esac",
            );
            let started = Instant::now();
            assert!(gemini_models_from_cli(&hung, Duration::from_millis(500))
                .await
                .is_err());
            assert!(started.elapsed() < Duration::from_secs(10));
        }

        #[tokio::test]
        async fn codex_debug_models_then_bundled_then_cache() {
            let d = dir("cx");
            let home = dir("cx-home");
            let json = r#"{"models":[{"slug":"gpt-6.2-sol","display_name":"GPT-6.2-Sol","visibility":"list","context_window":500000,"supported_reasoning_levels":[{"effort":"low"}]},{"slug":"codex-auto-review","display_name":"Auto Review","visibility":"hide"}]}"#;
            let ok = script(
                &d,
                "codex",
                &format!("echo 'WARNING: aliases' >&2; echo '{json}'"),
            );
            let m = codex_models_from_cli(&ok, &home, Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(m.len(), 1, "hidden models are skipped");
            assert_eq!(m[0].api_model_id, "gpt-6.2-sol");
            assert_eq!(m[0].source, ModelSource::CliList);
            assert_eq!(m[0].context_window_tokens, Some(500_000));
            // `debug models` fails, `--bundled` works.
            let bundled = script(
                &d,
                "codex-b",
                &format!("if [ \"$3\" = \"--bundled\" ]; then echo '{json}'; else exit 2; fi"),
            );
            let b = codex_models_from_cli(&bundled, &home, Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(b[0].source, ModelSource::CliCache);
            // Broken output and an existing cache file: defer to the cache (Ok(None)).
            let broken = script(&d, "codex-x", "echo '{broken'");
            std::fs::create_dir_all(home.join(".codex")).unwrap();
            std::fs::write(home.join(".codex/models_cache.json"), "{}").unwrap();
            assert!(
                codex_models_from_cli(&broken, &home, Duration::from_secs(10))
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn claude_help_gives_fable_and_the_base_aliases() {
            let d = dir("cl");
            let home = dir("cl-home");
            std::fs::write(
                d.join("help.txt"),
                "  --model <model>   Use an alias (e.g.\n  'fable', 'opus', or 'sonnet') or a\n  --other x\n",
            )
            .unwrap();
            let bin = script(
                &d,
                "claude",
                &format!("cat '{}'", d.join("help.txt").display()),
            );
            let m = claude_aliases_from_cli(&bin, &home).await.unwrap().unwrap();
            let ids: Vec<_> = m.iter().map(|x| x.api_model_id.as_str()).collect();
            assert!(ids.starts_with(&["fable", "opus", "sonnet"]) && ids.contains(&"haiku"));
            assert!(m.iter().all(|x| x.source == ModelSource::Alias));
            let silent = script(&d, "claude-silent", "exit 0");
            assert!(claude_aliases_from_cli(&silent, &home)
                .await
                .unwrap()
                .is_none());
        }
    }
}
