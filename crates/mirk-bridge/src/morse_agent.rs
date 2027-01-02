//! Native Morse Private Inference (`https://inference.trymorse.ai/v1`) API key vault,
//! live key/balance verifier, and workspace-sandboxed Agentic Tool Runtime for Mirk.
//!
//! Lets any Morse chat model (such as `deepseek/deepseek-v4.1-flash-1017-abliterated`,
//! `moonshotai/kimi-k3.1-pro`, `z-ai/glm-5.3`, `qwen/qwen3.5-397b-a17b`, `minimax/minimax-m3`,
//! `openai/gpt-oss-120b`) operate inside Mirk identically to a full coding agent: answering
//! direct questions AND reading, searching, creating, editing files, and running commands inside
//! the active project workspace without needing any external CLI or Python setup.

use crate::agents::{Access, StepNews, StepWhat};
use crate::providers::{ProviderId, ProviderModelSpec, RealGitDiff};
use crate::sdk_bin::apply_no_window_tokio;
use crate::session_importer::{
    redact_sensitive_text, ExternalAgentSource, ImportedAgentSession, ImportedTurn,
};
use crate::turn_diff::{FileChange, Texts, CHANGED_UNSEEN, GONE_UNSEEN};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use mirk_core::steps::{StepKind, StepState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub const MORSE_DEFAULT_BASE: &str = "https://inference.trymorse.ai/v1";
/// Covers a whole streamed answer; a stalled stream ends much sooner (idle limit below).
const MORSE_TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MORSE_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(50);
/// Thinking models can be silent for a while between two pieces of an answer.
const MORSE_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Builds and test suites need minutes; Stop ends a command at any time.
const MORSE_TOOL_CMD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long output is still read after a command ended while something it started keeps running.
const MORSE_CMD_OUTPUT_GRACE: Duration = Duration::from_secs(2);
const MAX_AGENT_TOOL_ROUNDS: usize = 24;
const MAX_FILE_READ_BYTES: usize = 28_672;
const MAX_SEARCH_HITS: usize = 50;
/// What the model gets of a command's output, per stream: the start says what ran, the end holds
/// the errors and the totals.
const CMD_OUTPUT_HEAD_CHARS: usize = 3_000;
const CMD_OUTPUT_TAIL_CHARS: usize = 9_000;
const MAX_CMD_LIVE_BYTES: usize = 32_768;
/// Last resort for a single tool result. A full `read_file` fits even with every byte escaped.
const MAX_TOOL_RESULT_CHARS: usize = 60_000;

// Morse bills the beginning of a request at a fraction of the price (about 1/5 to 1/20) as long
// as it is identical to an earlier request, so everything here only appends. Repeated text is
// still not free, and every tool call repeats all of it. That is why the limits are modest: old
// messages are dropped rarely and many at once, not a few in every turn.
/// Chat history longer than this is cut ...
const HISTORY_HIGH_WATER: usize = 24_000;
/// ... down to this, and then left alone until it has grown to the upper mark again.
const HISTORY_LOW_WATER: usize = 8_000;
const HISTORY_MESSAGE_CAP: usize = 12_000;
const HISTORY_SUMMARY_CHARS: usize = 4_000;
/// `/compact` keeps nothing but the summary, so that one says more.
const FULL_SUMMARY_CHARS: usize = 8_000;
const MEMORY_MARK: &str = "[Compacted Conversation Memory";
/// Tool rounds of one turn are only shortened above this size. From about here on, repeating
/// everything in each further round costs more than sending a shortened version once.
const TURN_COMPACT_CHARS: usize = 120_000;

/// How much text a request repeats before the oldest part is shortened.
#[derive(Debug, Clone, Copy)]
struct RepeatLimits {
    history_high: usize,
    history_low: usize,
    turn: usize,
}

const CACHED_REPEATS: RepeatLimits = RepeatLimits {
    history_high: HISTORY_HIGH_WATER,
    history_low: HISTORY_LOW_WATER,
    turn: TURN_COMPACT_CHARS,
};
/// Some models bill cached input like any other input: there every repetition costs the full
/// price, so little is repeated.
const FULL_PRICE_REPEATS: RepeatLimits = RepeatLimits {
    history_high: 9_000,
    history_low: 5_000,
    turn: 24_000,
};

/// Whether each model of the price list gives a discount on cached input.
static CACHE_DISCOUNTS: RwLock<Option<HashMap<String, bool>>> = RwLock::new(None);

/// Remembers from an entry of Morse's model list whether repeated input is cheaper.
pub(crate) fn note_cache_discount(model: &str, item: &Value) {
    let tiers = item.get("tiers").and_then(Value::as_array);
    let prices = tiers.into_iter().flatten().filter_map(|t| {
        let price = |key: &str| t["price"][key].as_u64();
        price("prompt_micros_per_mtok").zip(price("cached_prompt_micros_per_mtok"))
    });
    // Which tier answers is not known in advance, so all of them have to be at least halved.
    let halved: Vec<bool> = prices.map(|(full, cached)| cached * 2 <= full).collect();
    if !halved.is_empty() {
        CACHE_DISCOUNTS
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(model.to_string(), halved.iter().all(|h| *h));
    }
}

fn repeat_limits(model: &str) -> RepeatLimits {
    let known = CACHE_DISCOUNTS.read().unwrap_or_else(|e| e.into_inner());
    match known.as_ref().and_then(|m| m.get(model)) {
        Some(false) => FULL_PRICE_REPEATS,
        _ => CACHED_REPEATS,
    }
}

fn morse_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .tcp_keepalive(Duration::from_secs(25))
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(MORSE_TURN_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

#[derive(Clone, Copy, Debug)]
struct MorseModelWireCaps {
    allow_tools: bool,
    allow_effort: bool,
    flatten_tools: bool,
    /// `stream_options: {"include_usage": true}`
    stream_usage: bool,
}

impl Default for MorseModelWireCaps {
    fn default() -> Self {
        Self {
            allow_tools: true,
            allow_effort: true,
            flatten_tools: false,
            stream_usage: true,
        }
    }
}

fn morse_caps_cache() -> &'static Mutex<HashMap<String, MorseModelWireCaps>> {
    static CAPS: OnceLock<Mutex<HashMap<String, MorseModelWireCaps>>> = OnceLock::new();
    CAPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_model_wire_caps(base: &str, model_id: &str) -> MorseModelWireCaps {
    let key = format!("{base}::{model_id}");
    morse_caps_cache()
        .lock()
        .ok()
        .and_then(|m| m.get(&key).copied())
        .unwrap_or_default()
}

fn save_model_wire_caps(base: &str, model_id: &str, caps: MorseModelWireCaps) {
    let key = format!("{base}::{model_id}");
    if let Ok(mut m) = morse_caps_cache().lock() {
        m.insert(key, caps);
    }
}

/// Local user-entered API keys persisted in `~/.mirk/credentials.json` (`0600` on Unix).
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct StoredApiCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub morse_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub morse_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_api_key: Option<String>,
    /// DevSly network-lookup key (see [`crate::devsly`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devsly_api_key: Option<String>,
    /// Keys of the cloud chats that earlier versions had. Nothing uses them any more; they are only
    /// kept in the file when another key in it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jules_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_gemini_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_anthropic_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_claude_agent: Option<(String, String)>,
}

impl std::fmt::Debug for StoredApiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredApiCredentials")
            .field("morse_api_key", &self.morse_api_key.is_some())
            .field("morse_base_url", &self.morse_base_url.is_some())
            .field("anthropic_api_key", &self.anthropic_api_key.is_some())
            .field("openai_api_key", &self.openai_api_key.is_some())
            .field("gemini_api_key", &self.gemini_api_key.is_some())
            .field("devsly_api_key", &self.devsly_api_key.is_some())
            .field("jules_api_key", &self.jules_api_key.is_some())
            .field("cloud_gemini_api_key", &self.cloud_gemini_api_key.is_some())
            .field(
                "cloud_anthropic_api_key",
                &self.cloud_anthropic_api_key.is_some(),
            )
            .finish()
    }
}

pub fn credentials_vault_path(home: &Path) -> PathBuf {
    home.join(".mirk").join("credentials.json")
}

fn clean_opt(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn load_stored_credentials(home: &Path) -> StoredApiCredentials {
    let path = credentials_vault_path(home);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return StoredApiCredentials::default();
    };
    // Editors on Windows like to put a byte order mark in front.
    let raw = raw.trim_start_matches('\u{feff}');
    let mut parsed: StoredApiCredentials = serde_json::from_str(raw).unwrap_or_default();
    parsed.morse_api_key = clean_opt(parsed.morse_api_key);
    parsed.morse_base_url = clean_opt(parsed.morse_base_url);
    parsed.anthropic_api_key = clean_opt(parsed.anthropic_api_key);
    parsed.openai_api_key = clean_opt(parsed.openai_api_key);
    parsed.openai_base_url = clean_opt(parsed.openai_base_url);
    parsed.gemini_api_key = clean_opt(parsed.gemini_api_key);
    parsed.devsly_api_key = clean_opt(parsed.devsly_api_key);
    parsed.jules_api_key = clean_opt(parsed.jules_api_key);
    parsed.cloud_gemini_api_key = clean_opt(parsed.cloud_gemini_api_key);
    parsed.cloud_anthropic_api_key = clean_opt(parsed.cloud_anthropic_api_key);
    parsed
}

/// The saved keys, to change one and write the file again. A file that exists but cannot be read
/// is an error: treating it as empty would erase every other key in it.
pub(crate) fn credentials_to_change(home: &Path) -> Result<StoredApiCredentials> {
    let path = credentials_vault_path(home);
    if path.exists() {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("Cannot read {}", path.display()))?;
        let raw = raw.trim_start_matches('\u{feff}').trim();
        if !raw.is_empty() {
            serde_json::from_str::<StoredApiCredentials>(raw).with_context(|| {
                format!(
                    "{} is damaged. Nothing was changed, so the other saved keys are not lost. Repair or remove the file first",
                    path.display()
                )
            })?;
        }
    }
    Ok(load_stored_credentials(home))
}

/// Writes `~/.mirk/credentials.json` (private to the user).
pub(crate) fn write_stored_credentials(home: &Path, creds: &StoredApiCredentials) -> Result<()> {
    let json = serde_json::to_string_pretty(creds)?;
    write_private_credentials_file(&credentials_vault_path(home), &json)
}

fn write_private_credentials_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.exists() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Cannot create {}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("Cannot write {}", path.display()))?;
        f.write_all(contents.as_bytes())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents).with_context(|| format!("Cannot write {}", path.display()))
    }
}

pub fn validate_api_key_input(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Enter a valid API key.");
    }
    if trimmed.len() > 256 || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        anyhow::bail!("Invalid API key format: remove spaces or line breaks.");
    }
    Ok(trimmed.to_string())
}

pub fn normalize_morse_base_url(base: Option<&str>) -> String {
    let raw = base
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(MORSE_DEFAULT_BASE);
    raw.trim_end_matches('/').to_string()
}

pub fn save_provider_api_key(
    home: &Path,
    provider: ProviderId,
    api_key: &str,
    base_url: Option<&str>,
) -> Result<()> {
    let key = validate_api_key_input(api_key)?;
    let mut creds = credentials_to_change(home)?;
    let clean_base = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string());
    match provider {
        ProviderId::MorseApi => {
            creds.morse_api_key = Some(key);
            if clean_base.is_some() {
                creds.morse_base_url = clean_base;
            }
        }
        ProviderId::ClaudeCode => {
            creds.anthropic_api_key = Some(key);
        }
        ProviderId::OpenAiCodex => {
            creds.openai_api_key = Some(key);
            if clean_base.is_some() {
                creds.openai_base_url = clean_base;
            }
        }
        ProviderId::GoogleGemini => {
            creds.gemini_api_key = Some(key);
        }
        ProviderId::Antigravity | ProviderId::OllamaLocal => {
            anyhow::bail!("{} does not use a direct API key.", provider.company_name());
        }
    }
    let json = serde_json::to_string_pretty(&creds)?;
    write_private_credentials_file(&credentials_vault_path(home), &json)
}

pub fn clear_provider_api_key(home: &Path, provider: ProviderId) -> Result<()> {
    let path = credentials_vault_path(home);
    if !path.exists() {
        return Ok(());
    }
    let mut creds = credentials_to_change(home)?;
    match provider {
        ProviderId::MorseApi => {
            creds.morse_api_key = None;
            creds.morse_base_url = None;
        }
        ProviderId::ClaudeCode => creds.anthropic_api_key = None,
        ProviderId::OpenAiCodex => {
            creds.openai_api_key = None;
            creds.openai_base_url = None;
        }
        ProviderId::GoogleGemini => creds.gemini_api_key = None,
        ProviderId::Antigravity | ProviderId::OllamaLocal => {}
    }
    let json = serde_json::to_string_pretty(&creds)?;
    write_private_credentials_file(&path, &json)
}

/// Returns a safe, non-secret display prefix (e.g. `sk_morse_4fQx…`) for UI badges.
pub fn masked_key_prefix(key: &str) -> String {
    let k = key.trim();
    if let Some(rest) = k.strip_prefix("sk_morse_") {
        let head: String = rest.chars().take(4).collect();
        if head.len() == 4 && rest.len() >= 8 {
            return format!("sk_morse_{head}…");
        }
        return "sk_morse_…".to_string();
    }
    let head: String = k.chars().take(6).collect();
    if k.chars().count() > 10 {
        format!("{head}…")
    } else {
        "Configured".to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MorseKeyVerification {
    pub prefix: String,
    pub balance_micros: Option<i64>,
    pub balance_usd: Option<f64>,
    pub min_privacy: Option<String>,
}

/// Validates a Morse API key against `GET {base}/key` (or `GET {base}/models` on compatible gateways).
pub async fn verify_morse_api_key(base_url: &str, api_key: &str) -> Result<MorseKeyVerification> {
    let key = validate_api_key_input(api_key)?;
    let base = normalize_morse_base_url(Some(base_url));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let key_url = format!("{base}/key");
    let resp = client
        .get(&key_url)
        .bearer_auth(&key)
        .send()
        .await
        .context("Could not reach Morse API (inference.trymorse.ai)")?;

    let status = resp.status();
    if status.is_success() {
        let val: Value = resp.json().await.unwrap_or(Value::Null);
        let prefix = val
            .get("prefix")
            .and_then(Value::as_str)
            .map(|p| format!("{p}…"))
            .unwrap_or_else(|| masked_key_prefix(&key));
        let micros = val
            .get("spend_remaining")
            .and_then(|s| s.get("micros"))
            .and_then(Value::as_i64)
            .or_else(|| {
                val.get("account")
                    .and_then(|a| a.get("balance_micros"))
                    .and_then(Value::as_i64)
            });
        let min_privacy = val
            .get("min_privacy")
            .and_then(Value::as_str)
            .map(str::to_string);
        return Ok(MorseKeyVerification {
            prefix,
            balance_micros: micros,
            balance_usd: micros.filter(|&m| m > 0).map(|m| (m as f64) / 1_000_000.0),
            min_privacy,
        });
    }

    if status.as_u16() == 401 || status.as_u16() == 403 {
        let body = resp.text().await.unwrap_or_default();
        let detail = parse_morse_error_message(&body)
            .unwrap_or_else(|| "Invalid or expired Morse API key".to_string());
        anyhow::bail!(
            "Morse rejected the API key: {}",
            redact_sensitive_text(&detail)
        );
    }

    // Fallback for OpenAI-compatible gateways that implement `/models` without `/key`.
    if status.as_u16() == 404 {
        let mresp = client
            .get(format!("{base}/models"))
            .bearer_auth(&key)
            .send()
            .await
            .context("Could not reach Morse models endpoint")?;
        if mresp.status().is_success() {
            return Ok(MorseKeyVerification {
                prefix: masked_key_prefix(&key),
                balance_micros: None,
                balance_usd: None,
                min_privacy: None,
            });
        }
        if mresp.status().as_u16() == 401 || mresp.status().as_u16() == 403 {
            let body = mresp.text().await.unwrap_or_default();
            let detail = parse_morse_error_message(&body)
                .unwrap_or_else(|| "Invalid or expired Morse API key".to_string());
            anyhow::bail!(
                "Morse rejected the API key: {}",
                redact_sensitive_text(&detail)
            );
        }
    }

    anyhow::bail!(
        "Morse verification returned HTTP {}. Try again in a moment.",
        status.as_u16()
    )
}

pub fn parse_morse_error_message(body: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body).ok()?;
    let err = val.get("error").unwrap_or(&val);
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (code, msg) {
        (Some(c), Some(m)) if !m.contains(c) => Some(format!("{m} ({c})")),
        (_, Some(m)) => Some(m.to_string()),
        (Some(c), None) => Some(c.to_string()),
        (None, None) => None,
    }
}

/* --------------------- Workspace-Sandboxed Coding Tools --------------------- */

fn morse_workspace_tools_schema() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "List files and directories inside a workspace directory. Directory names end with `/`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative directory path inside the workspace (use \".\" for workspace root)."
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read lines of a text file inside the workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative path to the file inside the workspace."
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "Optional 1-indexed starting line number."
                        },
                        "end_line": {
                            "type": "integer",
                            "description": "Optional 1-indexed ending line number (inclusive)."
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_files",
                "description": "Search for a text query across files in the workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Exact text or identifier to search for."
                        },
                        "path": {
                            "type": "string",
                            "description": "Optional relative subdirectory or file to restrict the search."
                        }
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Create or overwrite a file inside the workspace with full content.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative path to the file inside the workspace."
                        },
                        "content": {
                            "type": "string",
                            "description": "Complete file contents to write."
                        }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "Modify an existing workspace file on disk by replacing `old_text` with `new_text` (or replacing lines `start_line`..=`end_line`). Do NOT include line-number prefixes like `12: ` from read_file inside `old_text` or `new_text`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative path to the file inside the workspace."
                        },
                        "old_text": {
                            "type": "string",
                            "description": "Existing text block to replace (without line numbers)."
                        },
                        "new_text": {
                            "type": "string",
                            "description": "Replacement text block (without line numbers)."
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "Optional 1-indexed starting line number when replacing a line range."
                        },
                        "end_line": {
                            "type": "integer",
                            "description": "Optional 1-indexed ending line number (inclusive) when replacing a line range."
                        }
                    },
                    "required": ["path", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Run a non-interactive shell command inside the workspace (e.g. tests, build, git status). It is stopped after 10 minutes, so never run a server or watcher in the foreground: start it in the background and return.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "Shell command to execute inside the workspace directory."
                        }
                    },
                    "required": ["command"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "plan_tasks",
                "description": "Create or update the structured task checklist in Mirk Studio's Tasks panel for multi-step work.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "steps": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Ordered list of concise, concrete task step titles to execute."
                        },
                        "append": {
                            "type": "boolean",
                            "description": "If true, append steps to existing pending tasks instead of replacing pending tasks."
                        }
                    },
                    "required": ["steps"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "delete_file",
                "description": "Delete an obsolete or requested file inside the workspace directory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative path of the file inside the workspace to delete."
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "update_task",
                "description": "Update the status of a task step in Mirk Studio's Tasks checklist as work progresses.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "step": {
                            "type": "integer",
                            "description": "1-indexed step number in the checklist (or task id)."
                        },
                        "status": {
                            "type": "string",
                            "enum": ["pending", "in_progress", "completed"],
                            "description": "New status for this task step."
                        }
                    },
                    "required": ["step", "status"]
                }
            }
        }),
    ]
}

fn looks_like_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Resolves a candidate path strictly inside `workspace_root`, rejecting any `..` or symlink escape,
/// and collapsing redundant leading `<workspace_folder_name>/` prefixes when models repeat the root name.
fn resolve_workspace_path(workspace_root: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw
        .trim()
        .trim_matches('`')
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    if trimmed.contains('\0') {
        anyhow::bail!("Path contains a NUL byte");
    }
    let root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let candidate = if trimmed.is_empty() || trimmed == "." {
        root.clone()
    } else {
        let p = Path::new(trimmed);
        if p.is_absolute() || looks_like_windows_drive_path(trimmed) {
            p.to_path_buf()
        } else {
            let slash_norm = trimmed.replace('\\', "/");
            let rel_clean = slash_norm.trim_start_matches("./");
            let direct = root.join(rel_clean);
            if !direct.exists() {
                if let Some((first_seg, rest)) = rel_clean.split_once('/') {
                    let root_name_matches = root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|rn| rn.eq_ignore_ascii_case(first_seg));
                    if root_name_matches && !root.join(first_seg).exists() && !rest.is_empty() {
                        let stripped = root.join(rest);
                        let stripped_parent_exists = stripped
                            .parent()
                            .is_some_and(|par| par == root || par.exists());
                        if stripped.exists() || stripped_parent_exists {
                            stripped
                        } else {
                            direct
                        }
                    } else {
                        direct
                    }
                } else {
                    direct
                }
            } else {
                direct
            }
        }
    };

    // Normalize lexical components first so non-existent child paths still enforce containment.
    let mut normalized = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    anyhow::bail!("Path escapes the workspace root");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    // Canonicalize the deepest existing ancestor to defeat symlink escapes outside `root`.
    let mut probe = normalized.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !probe.exists() {
        let Some(name) = probe.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    let mut resolved = if probe.exists() {
        probe.canonicalize().unwrap_or_else(|_| probe.to_path_buf())
    } else {
        normalized
    };
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }

    if !resolved.starts_with(&root) {
        anyhow::bail!(
            "Access denied: `{trimmed}` is outside the active project workspace ({})",
            root.display()
        );
    }
    Ok(resolved)
}

fn relative_display_path(workspace_root: &Path, resolved_file: &Path) -> String {
    let root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    resolved_file
        .strip_prefix(&root)
        .unwrap_or(resolved_file)
        .to_string_lossy()
        .replace('\\', "/")
}

/// One structured task item synchronized between the AI's `plan_tasks` / `update_task` tools
/// and Mirk Studio's right-hand Tasks checklist drawer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MorseTaskStep {
    pub id: String,
    pub title: String,
    pub status: String,
}

/// Tracks every on-disk file write verified during a single Morse agent turn so Mirk can:
/// 1) verify that bytes actually changed on disk (preventing false "fixed & saved" claims), and
/// 2) surface a real unified `RealGitDiff` card even in non-Git folders on Windows.
#[derive(Default)]
struct WorkspaceEditTracker {
    file_order: Vec<String>,
    before_by_file: HashMap<String, Option<String>>,
    /// `None`: it was deleted.
    after_by_file: HashMap<String, Option<String>>,
    write_attempts: usize,
    last_write_error: Option<String>,
    read_or_search_count: usize,
    tasks: Vec<MorseTaskStep>,
    /// "Ask First" without an approval: nothing on this computer may change.
    read_only: bool,
    /// Only a plan is wanted.
    plans: bool,
    /// A command can change files that nobody here has seen.
    ran_command: bool,
}

impl WorkspaceEditTracker {
    fn snapshot_before(&mut self, rel_path: &str, file: &Path) {
        if !self.before_by_file.contains_key(rel_path) {
            let existing = std::fs::read(file)
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            self.before_by_file.insert(rel_path.to_string(), existing);
        }
    }

    fn record_verified_write(&mut self, rel_path: &str, verified_content: String) {
        self.record(rel_path, Some(verified_content));
    }

    /// `after: None`: the file was deleted.
    fn record(&mut self, rel_path: &str, after: Option<String>) {
        if !self.after_by_file.contains_key(rel_path) {
            self.file_order.push(rel_path.to_string());
        }
        self.after_by_file.insert(rel_path.to_string(), after);
    }

    fn verified_changed_files(&self) -> Vec<String> {
        self.file_order
            .iter()
            .filter(|rel| {
                let before = self
                    .before_by_file
                    .get(rel.as_str())
                    .and_then(|v| v.as_deref());
                let after = self.after_by_file.get(rel.as_str());
                let after = after.and_then(Option::as_deref);
                // A new file that is deleted again was saved too.
                before != after || after.is_none()
            })
            .cloned()
            .collect()
    }

    fn build_verified_diff(&self) -> Option<RealGitDiff> {
        let changed = self.verified_changed_files();
        if changed.is_empty() {
            return None;
        }
        let mut files = Vec::with_capacity(changed.len());

        for rel in &changed {
            let texts = Texts {
                before: self.before_by_file.get(rel.as_str()).cloned().flatten(),
                after: self.after_by_file.get(rel.as_str()).cloned().flatten(),
            };
            let is_binary = |text: &Option<String>| {
                let text = text.as_deref();
                text.is_some_and(|text| text.contains('\0'))
            };
            files.push(match (&texts.before, &texts.after) {
                (None, None) => continue,
                (before, None) if is_binary(before) => FileChange::noted(rel, GONE_UNSEEN),
                (before, _) if is_binary(before) => FileChange::noted(rel, CHANGED_UNSEEN),
                _ => {
                    FileChange::of_texts(rel, texts).unwrap_or_else(|| FileChange::new(rel, false))
                }
            });
        }
        RealGitDiff::of(files)
    }
}

/// Writes `content` to `file`, syncs the file handle, and reads back the bytes from disk to
/// guarantee the save actually persisted on the OS filesystem.
fn write_and_verify_on_disk(file: &Path, content: &str) -> std::result::Result<(), String> {
    {
        use std::io::Write;
        let mut fh = std::fs::File::create(file).map_err(|e| e.to_string())?;
        fh.write_all(content.as_bytes())
            .map_err(|e| e.to_string())?;
        fh.flush().map_err(|e| e.to_string())?;
        let _ = fh.sync_all();
    }
    let read_back =
        std::fs::read(file).map_err(|e| format!("read-back verification failed: {e}"))?;
    if read_back != content.as_bytes() {
        return Err(format!(
            "disk verification mismatch (expected {} bytes, found {} bytes)",
            content.len(),
            read_back.len()
        ));
    }
    Ok(())
}

fn arg_str_any<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for &k in keys {
        if let Some(s) = args.get(k).and_then(Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn arg_usize_any(args: &Value, keys: &[&str]) -> Option<usize> {
    for &k in keys {
        if let Some(v) = args.get(k) {
            if let Some(n) = v
                .as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            {
                return Some(n as usize);
            }
        }
    }
    None
}

fn strip_single_outer_xml_newline(s: &str) -> &str {
    let after_lead = s
        .strip_prefix("\r\n")
        .or_else(|| s.strip_prefix('\n'))
        .unwrap_or(s);
    after_lead
        .strip_suffix("\r\n")
        .or_else(|| after_lead.strip_suffix('\n'))
        .unwrap_or(after_lead)
}

fn decode_basic_xml_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Strips `read_file` line-number prefixes (e.g. `12: fn main()` or `  12 | fn main()`) when at
/// least half of non-empty lines carry sequential/numeric prefixes.
fn strip_read_file_line_prefixes(block: &str) -> Option<String> {
    let lines: Vec<&str> = block.split('\n').collect();
    let non_empty: Vec<&&str> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return None;
    }
    fn parse_prefixed(line: &str) -> Option<&str> {
        let trimmed_start = line.trim_start_matches(' ');
        let digits_len = trimmed_start
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits_len == 0 || digits_len > 6 {
            return None;
        }
        let rest = &trimmed_start[digits_len..];
        if let Some(after) = rest.strip_prefix(": ") {
            return Some(after);
        }
        if rest == ":" {
            return Some("");
        }
        if let Some(after) = rest.strip_prefix(" | ") {
            return Some(after);
        }
        None
    }

    let matched = non_empty
        .iter()
        .filter(|l| parse_prefixed(l).is_some())
        .count();
    if matched * 2 < non_empty.len() || matched == 0 {
        return None;
    }
    let stripped: Vec<&str> = lines
        .into_iter()
        .map(|l| parse_prefixed(l).unwrap_or(l))
        .collect();
    Some(stripped.join("\n"))
}

fn leading_ws(s: &str) -> &str {
    let n = s.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    &s[..n]
}

fn match_and_replace_by_lines(cur_lf: &str, old_lf: &str, new_lf: &str) -> Option<String> {
    let old_trimmed_outer = strip_single_outer_xml_newline(old_lf);
    let new_trimmed_outer = strip_single_outer_xml_newline(new_lf);
    let cur_lines: Vec<&str> = cur_lf.split('\n').collect();
    let old_lines: Vec<&str> = old_trimmed_outer.split('\n').collect();
    if old_lines.is_empty()
        || old_lines.len() > cur_lines.len()
        || old_lines.iter().all(|l| l.trim().is_empty())
    {
        return None;
    }

    // Pass A: match ignoring trailing spaces on each line.
    let mut hits_trim_end = Vec::new();
    for start in 0..=(cur_lines.len() - old_lines.len()) {
        if (0..old_lines.len()).all(|i| cur_lines[start + i].trim_end() == old_lines[i].trim_end())
        {
            hits_trim_end.push(start);
        }
    }
    if hits_trim_end.len() == 1 {
        let start = hits_trim_end[0];
        let new_lines: Vec<&str> = new_trimmed_outer.split('\n').collect();
        let mut out = Vec::with_capacity(cur_lines.len() + new_lines.len());
        out.extend_from_slice(&cur_lines[..start]);
        out.extend_from_slice(&new_lines);
        out.extend_from_slice(&cur_lines[start + old_lines.len()..]);
        return Some(out.join("\n"));
    }

    // Pass B: match ignoring leading/trailing whitespace when unique, re-indenting `new_text`
    // by the base indentation delta so formatting stays clean.
    let mut hits_trimmed = Vec::new();
    for start in 0..=(cur_lines.len() - old_lines.len()) {
        if (0..old_lines.len()).all(|i| cur_lines[start + i].trim() == old_lines[i].trim()) {
            hits_trimmed.push(start);
        }
    }
    if hits_trimmed.len() == 1 {
        let start = hits_trimmed[0];
        let first_non_empty = (0..old_lines.len())
            .find(|&i| !old_lines[i].trim().is_empty())
            .unwrap_or(0);
        let file_indent = leading_ws(cur_lines[start + first_non_empty]);
        let old_indent = leading_ws(old_lines[first_non_empty]);

        let new_lines: Vec<String> = new_trimmed_outer
            .split('\n')
            .map(|nl| {
                if nl.trim().is_empty() {
                    String::new()
                } else if let Some(stripped) = nl.strip_prefix(old_indent) {
                    format!("{file_indent}{stripped}")
                } else {
                    nl.to_string()
                }
            })
            .collect();

        let mut out: Vec<String> = Vec::with_capacity(cur_lines.len() + new_lines.len());
        out.extend(cur_lines[..start].iter().map(|s| (*s).to_string()));
        out.extend(new_lines);
        out.extend(
            cur_lines[start + old_lines.len()..]
                .iter()
                .map(|s| (*s).to_string()),
        );
        return Some(out.join("\n"));
    }

    None
}

fn replace_line_range(
    current: &str,
    start_line: usize,
    end_line: usize,
    new_text: &str,
) -> std::result::Result<String, String> {
    if start_line == 0 || end_line < start_line {
        return Err(format!(
            "Invalid line range `{start_line}..={end_line}` (1-indexed inclusive required)."
        ));
    }
    let had_crlf = current.contains("\r\n");
    let had_trailing_nl = current.ends_with('\n');
    let cur_lf = current.replace("\r\n", "\n");
    let mut lines: Vec<String> = cur_lf.lines().map(str::to_string).collect();
    if start_line > lines.len() + 1 || end_line > lines.len() {
        return Err(format!(
            "Line range `{start_line}..={end_line}` exceeds file length ({} lines).",
            lines.len()
        ));
    }
    let new_lf = new_text.replace("\r\n", "\n");
    let clean_new = strip_single_outer_xml_newline(&new_lf);
    let clean_new =
        strip_read_file_line_prefixes(clean_new).unwrap_or_else(|| clean_new.to_string());
    let repl_lines: Vec<String> = if clean_new.is_empty() {
        Vec::new()
    } else {
        clean_new.split('\n').map(str::to_string).collect()
    };
    lines.splice((start_line - 1)..end_line, repl_lines);
    let mut joined = lines.join("\n");
    if had_trailing_nl && !joined.ends_with('\n') {
        joined.push('\n');
    }
    if had_crlf {
        joined = joined.replace('\n', "\r\n");
    }
    if joined == current {
        Err(
            "No changes made on disk: line-range replacement produced identical content."
                .to_string(),
        )
    } else {
        Ok(joined)
    }
}

/// 5-tier smart file editor handling exact blocks, CRLF, DSML outer newlines, XML entities,
/// `read_file` `12: ` line-number prefixes, and unique indentation/trailing-space drift.
fn apply_smart_edit(
    current: &str,
    old_text: &str,
    new_text: &str,
) -> std::result::Result<String, String> {
    if current.contains(old_text) {
        let updated = current.replacen(old_text, new_text, 1);
        if updated == current {
            return Err(
                "No changes made on disk: `new_text` is identical to `old_text`.".to_string(),
            );
        }
        return Ok(updated);
    }

    let had_crlf = current.contains("\r\n");
    let finish = |lf_res: String| -> std::result::Result<String, String> {
        let final_str = if had_crlf {
            lf_res.replace('\n', "\r\n")
        } else {
            lf_res
        };
        if final_str == current {
            Err("No changes made on disk: resulting file content is unchanged.".to_string())
        } else {
            Ok(final_str)
        }
    };

    let cur_lf = current.replace("\r\n", "\n");
    let old_lf = old_text.replace("\r\n", "\n");
    let new_lf = new_text.replace("\r\n", "\n");

    // Tier 2a: direct LF match or outer XML-newline trimmed match.
    if cur_lf.contains(&old_lf) {
        return finish(cur_lf.replacen(&old_lf, &new_lf, 1));
    }
    let old_trim_nl = strip_single_outer_xml_newline(&old_lf);
    let new_trim_nl = strip_single_outer_xml_newline(&new_lf);
    if !old_trim_nl.is_empty() && cur_lf.contains(old_trim_nl) {
        return finish(cur_lf.replacen(old_trim_nl, new_trim_nl, 1));
    }

    // Tier 2b: XML-entity decoded (`&lt;`, `&gt;`, `&amp;`, `&quot;`) emitted inside DSML/XML tags.
    if old_lf.contains('&') {
        let old_dec = decode_basic_xml_entities(old_trim_nl);
        let new_dec = decode_basic_xml_entities(new_trim_nl);
        if !old_dec.is_empty() && cur_lf.contains(&old_dec) {
            return finish(cur_lf.replacen(&old_dec, &new_dec, 1));
        }
    }

    // Tier 3: `read_file` line-number prefixes (`12: ...`) accidentally copied into `old_text`.
    if let Some(old_no_nums) = strip_read_file_line_prefixes(old_trim_nl) {
        let new_no_nums =
            strip_read_file_line_prefixes(new_trim_nl).unwrap_or_else(|| new_trim_nl.to_string());
        if !old_no_nums.is_empty() && cur_lf.contains(&old_no_nums) {
            return finish(cur_lf.replacen(&old_no_nums, &new_no_nums, 1));
        }
        if let Some(by_lines) = match_and_replace_by_lines(&cur_lf, &old_no_nums, &new_no_nums) {
            return finish(by_lines);
        }
    }

    // Tier 4: line-by-line trailing-whitespace & indentation-preserving unique block match.
    if let Some(by_lines) = match_and_replace_by_lines(&cur_lf, &old_lf, &new_lf) {
        return finish(by_lines);
    }
    if old_lf.contains('&') {
        let old_dec = decode_basic_xml_entities(&old_lf);
        let new_dec = decode_basic_xml_entities(&new_lf);
        if let Some(by_lines) = match_and_replace_by_lines(&cur_lf, &old_dec, &new_dec) {
            return finish(by_lines);
        }
    }

    let preview: String = cur_lf
        .lines()
        .enumerate()
        .take(45)
        .map(|(i, l)| format!("{}: {}", i + 1, l.chars().take(200).collect::<String>()))
        .collect::<Vec<_>>()
        .join("\n");
    Err(format!(
        "`old_text` did not match any block in the file (nothing was saved). Copy exact lines WITHOUT `12: ` line numbers, or use `write_file` with complete file content. File preview:\n{}",
        redact_sensitive_text(&preview)
    ))
}

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | ".next" | "dist" | "build" | "__pycache__" | ".venv"
    )
}

fn search_workspace_recursive(
    root: &Path,
    dir: &Path,
    query: &str,
    depth: usize,
    hits: &mut Vec<String>,
) {
    if hits.len() >= MAX_SEARCH_HITS || depth == 0 {
        return;
    }
    if dir.is_file() {
        search_single_file(root, dir, query, hits);
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        if hits.len() >= MAX_SEARCH_HITS {
            break;
        }
        let p = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if p.is_dir() {
            if !should_skip_dir(&name_str) {
                search_workspace_recursive(root, &p, query, depth - 1, hits);
            }
        } else if p.is_file() {
            search_single_file(root, &p, query, hits);
        }
    }
}

fn search_single_file(root: &Path, file: &Path, query: &str, hits: &mut Vec<String>) {
    let Ok(meta) = file.metadata() else {
        return;
    };
    if meta.len() > 512 * 1024 {
        return;
    }
    let Ok(bytes) = std::fs::read(file) else {
        return;
    };
    if bytes.iter().take(1024).any(|&b| b == 0) {
        return;
    }
    let text = String::from_utf8_lossy(&bytes);
    let q_lower = query.to_lowercase();
    let rel = file
        .strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    for (idx, line) in text.lines().enumerate() {
        if line.to_lowercase().contains(&q_lower) {
            let clipped: String = line.trim().chars().take(180).collect();
            hits.push(format!("{rel}:{}: {clipped}", idx + 1));
            if hits.len() >= MAX_SEARCH_HITS {
                break;
            }
        }
    }
}

/// Both ends of a command's output. More than the model gets, so that secrets are recognised
/// before the text is cut.
#[derive(Default)]
struct KeptOutput {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
}

impl KeptOutput {
    const HEAD_BYTES: usize = 16_384;
    const TAIL_BYTES: usize = 49_152;

    fn push(&mut self, chunk: &[u8]) {
        let room = (Self::HEAD_BYTES - self.head.len()).min(chunk.len());
        self.head.extend_from_slice(&chunk[..room]);
        self.tail.extend(&chunk[room..]);
        let extra = self.tail.len().saturating_sub(Self::TAIL_BYTES);
        self.tail.drain(..extra);
        self.total += chunk.len();
    }
}

/// Reads a command's output to the end, so that it never blocks on a full pipe, but shows only
/// the first part live and keeps only both ends.
async fn pump_command_output<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<&mut R>,
    kept: &Mutex<KeptOutput>,
    show: impl Fn(String),
) {
    let Some(pipe) = pipe else { return };
    let mut chunk = [0u8; 4096];
    let mut text = crate::shell_text::Utf8Chunks::default();
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let room = {
            let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
            let room = MAX_CMD_LIVE_BYTES.saturating_sub(kept.total).min(n);
            kept.push(&chunk[..n]);
            room
        };
        if room > 0 {
            show(text.push(&chunk[..room]));
        }
    }
}

/// Captured output as the model gets it: both ends of a long output, because errors come last.
fn command_text(kept: &Mutex<KeptOutput>) -> String {
    let kept = kept.lock().unwrap_or_else(|e| e.into_inner());
    let clean = |bytes: &[u8]| redact_sensitive_text(String::from_utf8_lossy(bytes).trim());
    let tail: Vec<u8> = kept.tail.iter().copied().collect();
    let (start, end) = if kept.total == kept.head.len() + tail.len() {
        let all = clean(&[kept.head.as_slice(), &tail].concat());
        if all.chars().count() <= CMD_OUTPUT_HEAD_CHARS + CMD_OUTPUT_TAIL_CHARS {
            return all;
        }
        (all.clone(), all)
    } else {
        (clean(&kept.head), clean(&tail))
    };
    let head: String = start.chars().take(CMD_OUTPUT_HEAD_CHARS).collect();
    let skip = end.chars().count().saturating_sub(CMD_OUTPUT_TAIL_CHARS);
    let tail: String = end.chars().skip(skip).collect();
    format!("{head}\n…[middle of the output left out; filter the command to see it]…\n{tail}")
}

/// A tool result as it is added to the conversation. Cut here once and never changed later:
/// rewriting an earlier message makes everything after it cost the full price again.
fn tool_result_text(result: &Value) -> String {
    let text = result.to_string();
    if text.len() <= MAX_TOOL_RESULT_CHARS {
        return text;
    }
    clip_middle_preserving_ends(
        &text,
        MAX_TOOL_RESULT_CHARS * 2 / 3,
        MAX_TOOL_RESULT_CHARS / 3,
    )
}

/// Why a write must not happen: `read_file` hides secrets, and a model that writes back what it
/// read would replace the real values with the placeholder.
fn redaction_would_be_saved(file: &Path, new_content: &str) -> Option<String> {
    const PLACEHOLDERS: [&str; 2] = ["[REDACTED_SECRET]", "[REDACTED_PRIVATE_KEY]"];
    let current = std::fs::read(file).map(|b| String::from_utf8_lossy(&b).into_owned());
    let current = current.unwrap_or_default();
    PLACEHOLDERS
        .iter()
        .any(|p| new_content.matches(p).count() > current.matches(p).count())
        .then(|| {
            "Not saved: the new text contains a [REDACTED_…] placeholder. Mirk hides secret values in read_file; writing the placeholder would destroy the real value. Use edit_file on the other lines and leave lines with a hidden value untouched."
                .to_string()
        })
}

/// The names under which models give the path of a file.
const PATH_ARGS: [&str; 5] = ["path", "file_path", "file", "filename", "target_file"];

/// Whether a tool changes nothing on this computer.
fn only_reads(name: &str) -> bool {
    matches!(
        name,
        "list_dir" | "read_file" | "search_files" | "plan_tasks" | "set_tasks" | "update_task"
    )
}

/// What a tool does as a step of the answer. `None`: it only keeps the list of tasks.
fn step_of(name: &str, args: &Value, root: &Path) -> Option<StepWhat> {
    let text = |names: &[&str]| arg_str_any(args, names).unwrap_or_default();
    let file = |kind| {
        let path = text(&PATH_ARGS).trim();
        StepWhat::on_file(kind, path.trim_start_matches("./"), root)
    };
    Some(match name {
        "run_command" => StepWhat::new(StepKind::Command, text(&["command", "cmd"])),
        "list_dir" => {
            let folder = arg_str_any(args, &["path", "dir", "directory"]);
            StepWhat::new(StepKind::Read, folder.unwrap_or("."))
        }
        "read_file" => file(StepKind::Read),
        "write_file" | "create_file" | "edit_file" | "replace_in_file" | "patch_file" => {
            file(StepKind::Edit)
        }
        "delete_file" | "remove_file" => file(StepKind::Delete),
        "search_files" => {
            let what = text(&["query", "pattern", "search", "text"]);
            StepWhat::new(StepKind::Search, what)
        }
        "plan_tasks" | "set_tasks" | "update_task" | "complete_task" => return None,
        _ => StepWhat::new(StepKind::Tool, name),
    })
}

/// How a tool ended, by its result.
fn step_end(id: &str, result: &Value, is_refused: bool) -> StepNews {
    if is_refused {
        return StepNews::ends(id, StepState::Refused, None, "");
    }
    let state = match result["ok"] == true {
        true => StepState::Done,
        false => StepState::Failed,
    };
    let code = result["exit_code"].as_i64().filter(|code| *code >= 0);
    let code = code.and_then(|code| i32::try_from(code).ok());
    let parts = ["error", "stdout", "stderr"].iter();
    let parts = parts.filter_map(|part| result[*part].as_str());
    let parts: Vec<&str> = parts.filter(|part| !part.trim().is_empty()).collect();
    StepNews::ends(id, state, code, &parts.join("\n\n"))
}

/// Runs a tool and tells about it as a step of the answer.
async fn run_tool(
    root: &Path,
    name: &str,
    args: &Value,
    tracker: &mut WorkspaceEditTracker,
    on_progress: Option<MorseProgressCallback<'_>>,
) -> Value {
    let (Some(tell), Some(what)) = (on_progress, step_of(name, args, root)) else {
        return execute_workspace_tool(root, name, args, tracker, on_progress).await;
    };
    let id = uuid::Uuid::new_v4().to_string();
    let is_refused = tracker.read_only && !only_reads(name);
    tell(MorseLiveProgress::Step(StepNews::begins(&id, None, what)));
    let result = execute_workspace_tool(root, name, args, tracker, on_progress).await;
    tell(MorseLiveProgress::Step(step_end(&id, &result, is_refused)));
    result
}

async fn execute_workspace_tool(
    workspace_root: &Path,
    name: &str,
    args: &Value,
    tracker: &mut WorkspaceEditTracker,
    on_progress: Option<MorseProgressCallback<'_>>,
) -> Value {
    if tracker.read_only && !only_reads(name) {
        return json!({
            "ok": false,
            "error": "This request may only read. Say what you would change."
        });
    }
    if tracker.plans && step_of(name, args, workspace_root).is_none() {
        // The steps of a plan that nobody has started are no open work.
        return json!({
            "ok": false,
            "error": "Nothing is carried out yet, so there is no checklist. Write the whole plan in your answer."
        });
    }
    match name {
        "list_dir" => {
            tracker.read_or_search_count += 1;
            let rel = arg_str_any(args, &["path", "dir", "directory"]).unwrap_or(".");
            let dir = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => return json!({ "ok": false, "error": e.to_string() }),
            };
            let Ok(rd) = std::fs::read_dir(&dir) else {
                return json!({ "ok": false, "error": format!("Cannot read directory `{rel}`") });
            };
            let mut entries = Vec::new();
            let mut omitted_build_dirs = Vec::new();
            for entry in rd.flatten().take(200) {
                let fname = entry.file_name().to_string_lossy().to_string();
                let is_dir = entry.path().is_dir();
                if is_dir && should_skip_dir(&fname) {
                    omitted_build_dirs.push(fname);
                    continue;
                }
                entries.push(if is_dir { format!("{fname}/") } else { fname });
            }
            entries.sort();
            omitted_build_dirs.sort();
            json!({
                "ok": true,
                "path": relative_display_path(workspace_root, &dir),
                "entries": entries,
                "omitted_build_dirs": omitted_build_dirs
            })
        }
        "read_file" => {
            tracker.read_or_search_count += 1;
            let Some(rel) = arg_str_any(args, &PATH_ARGS)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json!({ "ok": false, "error": "Missing `path`" });
            };
            let file = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => return json!({ "ok": false, "error": e.to_string() }),
            };
            let bytes = match std::fs::read(&file) {
                Ok(b) => b,
                Err(e) => {
                    return json!({ "ok": false, "error": format!("Cannot read `{rel}`: {e}") })
                }
            };
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            let total = lines.len();
            let start = arg_usize_any(args, &["start_line", "start", "from_line"])
                .map(|n| n.saturating_sub(1))
                .unwrap_or(0)
                .min(total);
            let end = arg_usize_any(args, &["end_line", "end", "to_line"])
                .map(|n| n.min(total))
                .unwrap_or_else(|| (start + 350).min(total))
                .max(start);
            let mut out = String::new();
            let mut shown_end = start;
            for line in &lines[start..end] {
                let mut piece = format!("{}: {}\n", shown_end + 1, line);
                if out.len() + piece.len() > MAX_FILE_READ_BYTES {
                    if !out.is_empty() {
                        out.push_str(&format!(
                            "...[truncated: continue with start_line={}]...\n",
                            shown_end + 1
                        ));
                        break;
                    }
                    // One huge line (minified code): asking for it again would not help.
                    piece = piece.chars().take(MAX_FILE_READ_BYTES / 4).collect();
                    piece.push_str("...[rest of this line left out]...\n");
                }
                out.push_str(&piece);
                shown_end += 1;
            }
            json!({
                "ok": true,
                "path": relative_display_path(workspace_root, &file),
                "total_lines": total,
                "shown_range": [start + 1, shown_end],
                "content": redact_sensitive_text(&out)
            })
        }
        "search_files" => {
            tracker.read_or_search_count += 1;
            let Some(query) = arg_str_any(args, &["query", "pattern", "search", "text"])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json!({ "ok": false, "error": "Missing non-empty `query`" });
            };
            let rel = arg_str_any(args, &["path", "dir", "directory"])
                .map(str::trim)
                .unwrap_or(".");
            let target = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => return json!({ "ok": false, "error": e.to_string() }),
            };
            let root = workspace_root
                .canonicalize()
                .unwrap_or_else(|_| workspace_root.to_path_buf());
            let mut hits = Vec::new();
            search_workspace_recursive(&root, &target, query, 6, &mut hits);
            let mut found = json!({ "ok": true, "matches": hits });
            if hits.len() >= MAX_SEARCH_HITS {
                found["note"] = Value::from("There are more matches: narrow `query` or `path`.");
            }
            found
        }
        "write_file" | "create_file" => {
            tracker.write_attempts += 1;
            let Some(rel) = arg_str_any(args, &PATH_ARGS)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                let err = "Missing `path` in write_file".to_string();
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            };
            let Some(raw_content) =
                arg_str_any(args, &["content", "contents", "text", "code", "new_text"])
            else {
                let err = format!("Missing `content` in write_file for `{rel}`");
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            };
            let file = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => {
                    let err = e.to_string();
                    tracker.last_write_error = Some(err.clone());
                    return json!({ "ok": false, "error": err });
                }
            };
            if let Some(parent) = file.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    let err = format!("Cannot create parent directory: {e}");
                    tracker.last_write_error = Some(err.clone());
                    return json!({ "ok": false, "error": err });
                }
            }
            let rel_disp = relative_display_path(workspace_root, &file);
            if let Some(err) = redaction_would_be_saved(&file, raw_content) {
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "path": rel_disp, "error": err });
            }
            tracker.snapshot_before(&rel_disp, &file);
            match write_and_verify_on_disk(&file, raw_content) {
                Ok(()) => {
                    tracker.record_verified_write(&rel_disp, raw_content.to_string());
                    if let Some(cb) = on_progress {
                        cb(MorseLiveProgress::Edited);
                    }
                    json!({
                        "ok": true,
                        "saved_on_disk": true,
                        "path": rel_disp,
                        "bytes_written": raw_content.len()
                    })
                }
                Err(e) => {
                    let err = format!("Cannot write `{rel_disp}`: {e}");
                    tracker.last_write_error = Some(err.clone());
                    json!({ "ok": false, "error": err })
                }
            }
        }
        "edit_file" | "replace_in_file" | "patch_file" => {
            tracker.write_attempts += 1;
            let Some(rel) = arg_str_any(args, &PATH_ARGS)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                let err = "Missing `path` in edit_file".to_string();
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            };
            let old_opt = arg_str_any(
                args,
                &[
                    "old_text",
                    "old_str",
                    "old_string",
                    "search",
                    "target",
                    "target_content",
                    "original",
                ],
            );
            let Some(new_text) = arg_str_any(
                args,
                &[
                    "new_text",
                    "new_str",
                    "new_string",
                    "replace",
                    "replacement",
                    "replacement_content",
                    "content",
                ],
            ) else {
                let err = format!("Missing `new_text` in edit_file for `{rel}`");
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            };
            let file = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => {
                    let err = e.to_string();
                    tracker.last_write_error = Some(err.clone());
                    return json!({ "ok": false, "error": err });
                }
            };
            let rel_disp = relative_display_path(workspace_root, &file);
            let current = match std::fs::read_to_string(&file) {
                Ok(s) => s,
                Err(e) => {
                    let err = format!("Cannot read `{rel_disp}`: {e}");
                    tracker.last_write_error = Some(err.clone());
                    return json!({ "ok": false, "error": err });
                }
            };

            let start_ln = arg_usize_any(args, &["start_line", "start"]);
            let end_ln = arg_usize_any(args, &["end_line", "end"]);

            let updated_res = if let Some(old_text) = old_opt.filter(|s| !s.is_empty()) {
                match apply_smart_edit(&current, old_text, new_text) {
                    Ok(u) => Ok(u),
                    Err(e) => {
                        // Fallback if valid `start_line`..=`end_line` were also provided!
                        if let (Some(s1), Some(e1)) = (start_ln, end_ln) {
                            replace_line_range(&current, s1, e1, new_text).map_err(|_| e)
                        } else {
                            Err(e)
                        }
                    }
                }
            } else if let (Some(s1), Some(e1)) = (start_ln, end_ln) {
                replace_line_range(&current, s1, e1, new_text)
            } else {
                Err(
                    "`old_text` (or `start_line` + `end_line`) is required in edit_file"
                        .to_string(),
                )
            };

            let updated = match updated_res {
                Ok(u) => u,
                Err(err) => {
                    tracker.last_write_error = Some(format!("{rel_disp}: {err}"));
                    return json!({ "ok": false, "path": rel_disp, "error": err });
                }
            };

            if let Some(err) = redaction_would_be_saved(&file, &updated) {
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "path": rel_disp, "error": err });
            }
            tracker.snapshot_before(&rel_disp, &file);
            match write_and_verify_on_disk(&file, &updated) {
                Ok(()) => {
                    tracker.record_verified_write(&rel_disp, updated);
                    if let Some(cb) = on_progress {
                        cb(MorseLiveProgress::Edited);
                    }
                    json!({
                        "ok": true,
                        "saved_on_disk": true,
                        "path": rel_disp
                    })
                }
                Err(e) => {
                    let err = format!("Cannot save `{rel_disp}`: {e}");
                    tracker.last_write_error = Some(err.clone());
                    json!({ "ok": false, "error": err })
                }
            }
        }
        "run_command" => {
            let Some(cmd_str) = arg_str_any(args, &["command", "cmd"])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json!({ "ok": false, "error": "Missing `command`" });
            };
            tracker.ran_command = true;
            let cmd_id = format!("ai-cmd-{}", uuid::Uuid::new_v4());
            let cwd_str = workspace_root.display().to_string();
            let safe_cmd_display = redact_sensitive_text(cmd_str);
            let started_at = Instant::now();

            let mut cmd = if cfg!(target_os = "windows") {
                let mut c = Command::new("powershell");
                c.args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    &crate::shell_text::powershell_utf8(cmd_str),
                ]);
                c
            } else {
                let mut c = Command::new("sh");
                c.args(["-c", cmd_str]);
                c
            };
            cmd.current_dir(workspace_root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            apply_no_window_tokio(&mut cmd);

            let mut child = match cmd.spawn() {
                Ok(ch) => ch,
                Err(_) if cfg!(target_os = "windows") => {
                    let mut fallback = Command::new("cmd");
                    fallback
                        .args(["/C", cmd_str])
                        .current_dir(workspace_root)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .kill_on_drop(true);
                    apply_no_window_tokio(&mut fallback);
                    match fallback.spawn() {
                        Ok(ch) => ch,
                        Err(e) => {
                            return json!({ "ok": false, "error": format!("Command failed to spawn: {e}") });
                        }
                    }
                }
                Err(e) => {
                    return json!({ "ok": false, "error": format!("Command failed to spawn: {e}") })
                }
            };

            if let Some(cb) = on_progress {
                cb(MorseLiveProgress::TerminalCommand {
                    cmd_id: cmd_id.clone(),
                    phase: "started".to_string(),
                    cwd: cwd_str.clone(),
                    command: safe_cmd_display.clone(),
                    chunk: None,
                    exit_code: None,
                    duration_ms: None,
                });
            }

            let mut kill_guard = crate::sdk_bin::ProcessTreeGuard::new(child.id());
            let mut stdout_pipe = child.stdout.take();
            let mut stderr_pipe = child.stderr.take();
            // Outside the time limit, so that a command which runs into it still returns what it
            // printed so far.
            let out_bytes = Mutex::new(KeptOutput::default());
            let err_bytes = Mutex::new(KeptOutput::default());
            let emit = |phase: &str, piece: String| {
                if let Some(cb) = on_progress {
                    cb(MorseLiveProgress::TerminalCommand {
                        cmd_id: cmd_id.clone(),
                        phase: phase.to_string(),
                        cwd: cwd_str.clone(),
                        command: safe_cmd_display.clone(),
                        chunk: Some(redact_sensitive_text(&piece)),
                        exit_code: None,
                        duration_ms: None,
                    });
                }
            };
            let wait_fut = async {
                let readers = async {
                    tokio::join!(
                        pump_command_output(stdout_pipe.as_mut(), &out_bytes, |p| emit(
                            "stdout", p
                        )),
                        pump_command_output(stderr_pipe.as_mut(), &err_bytes, |p| emit(
                            "stderr", p
                        )),
                    )
                };
                tokio::pin!(readers);
                let status = tokio::select! {
                    status = child.wait() => {
                        // Something the command left running can hold the output open forever.
                        let _ = tokio::time::timeout(MORSE_CMD_OUTPUT_GRACE, &mut readers).await;
                        return status;
                    }
                    _ = &mut readers => child.wait().await,
                };
                status
            };

            let elapsed_ms = || started_at.elapsed().as_millis() as u64;
            match tokio::time::timeout(MORSE_TOOL_CMD_TIMEOUT, wait_fut).await {
                Ok(Ok(status)) => {
                    kill_guard.disarm();
                    let code = status.code().unwrap_or(-1);
                    if let Some(cb) = on_progress {
                        cb(MorseLiveProgress::TerminalCommand {
                            cmd_id,
                            phase: "exited".to_string(),
                            cwd: cwd_str,
                            command: safe_cmd_display,
                            chunk: None,
                            exit_code: Some(code),
                            duration_ms: Some(elapsed_ms()),
                        });
                    }
                    let (stdout, stderr) = (command_text(&out_bytes), command_text(&err_bytes));
                    json!({
                        "ok": status.success(),
                        "exit_code": code,
                        "stdout": stdout,
                        "stderr": stderr,
                    })
                }
                Ok(Err(e)) => {
                    if let Some(cb) = on_progress {
                        cb(MorseLiveProgress::TerminalCommand {
                            cmd_id,
                            phase: "exited".to_string(),
                            cwd: cwd_str,
                            command: safe_cmd_display,
                            chunk: Some(format!("\n[Execution failed: {e}]\n")),
                            exit_code: Some(-1),
                            duration_ms: Some(elapsed_ms()),
                        });
                    }
                    json!({ "ok": false, "error": format!("Command execution failed: {e}") })
                }
                Err(_) => {
                    if let Some(cb) = on_progress {
                        cb(MorseLiveProgress::TerminalCommand {
                            cmd_id,
                            phase: "exited".to_string(),
                            cwd: cwd_str,
                            command: safe_cmd_display,
                            chunk: Some(format!(
                                "\n[Command timed out after {}s — process tree terminated]\n",
                                MORSE_TOOL_CMD_TIMEOUT.as_secs()
                            )),
                            exit_code: Some(-1),
                            duration_ms: Some(elapsed_ms()),
                        });
                    }
                    json!({
                        "ok": false,
                        "error": format!("Command timed out after {}s (process tree terminated)", MORSE_TOOL_CMD_TIMEOUT.as_secs()),
                        "stdout": command_text(&out_bytes),
                        "stderr": command_text(&err_bytes)
                    })
                }
            }
        }
        "plan_tasks" | "set_tasks" => {
            let append = args.get("append").and_then(Value::as_bool).unwrap_or(false);
            let mut raw_titles: Vec<String> = Vec::new();
            if let Some(arr) = args
                .get("steps")
                .or_else(|| args.get("tasks"))
                .and_then(Value::as_array)
            {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        raw_titles.push(s.to_string());
                    } else if let Some(s) = item.get("title").and_then(Value::as_str) {
                        raw_titles.push(s.to_string());
                    }
                }
            } else if let Some(s) =
                arg_str_any(args, &["steps", "tasks", "plan", "items"]).map(str::trim)
            {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s) {
                    for item in arr {
                        if let Some(t) = item.as_str() {
                            raw_titles.push(t.to_string());
                        }
                    }
                } else {
                    for line in s.lines() {
                        raw_titles.push(line.to_string());
                    }
                }
            }

            let cleaned_titles: Vec<String> = raw_titles
                .into_iter()
                .map(|raw_t| {
                    let t = raw_t.trim().trim_start_matches(['-', '*', '•']).trim();
                    let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
                    let stripped = if digits > 0 && digits <= 3 {
                        let rest = &t[digits..];
                        rest.strip_prefix(". ")
                            .or_else(|| rest.strip_prefix(") "))
                            .unwrap_or(t)
                    } else {
                        t
                    };
                    redact_sensitive_text(stripped.trim())
                })
                .filter(|t| !t.is_empty())
                .take(20)
                .collect();

            if cleaned_titles.is_empty() {
                return json!({ "ok": false, "error": "Provide at least one non-empty step in `steps`" });
            }

            if append {
                for title in cleaned_titles {
                    tracker.tasks.push(MorseTaskStep {
                        id: format!("tsk-{}", uuid::Uuid::new_v4().simple()),
                        title,
                        status: "pending".to_string(),
                    });
                }
            } else {
                // Keep already-completed steps intact, replace unfinished steps with the new plan.
                let mut next_tasks: Vec<MorseTaskStep> = tracker
                    .tasks
                    .iter()
                    .filter(|t| t.status == "completed")
                    .cloned()
                    .collect();
                for title in cleaned_titles {
                    if next_tasks
                        .iter()
                        .any(|t| t.title.eq_ignore_ascii_case(&title))
                    {
                        continue;
                    }
                    next_tasks.push(MorseTaskStep {
                        id: format!("tsk-{}", uuid::Uuid::new_v4().simple()),
                        title,
                        status: "pending".to_string(),
                    });
                }
                tracker.tasks = next_tasks;
            }

            if !tracker.tasks.iter().any(|t| t.status == "in_progress") {
                if let Some(first_pending) =
                    tracker.tasks.iter_mut().find(|t| t.status == "pending")
                {
                    first_pending.status = "in_progress".to_string();
                }
            }

            if let Some(cb) = on_progress {
                cb(MorseLiveProgress::TasksChanged {
                    tasks: tracker.tasks.clone(),
                });
            }

            let checklist: Vec<Value> = tracker
                .tasks
                .iter()
                .enumerate()
                .map(|(idx, t)| {
                    json!({
                        "step": idx + 1,
                        "title": t.title,
                        "status": t.status,
                    })
                })
                .collect();
            json!({
                "ok": true,
                "total_steps": tracker.tasks.len(),
                "tasks": checklist,
            })
        }
        "update_task" | "complete_task" => {
            if tracker.tasks.is_empty() {
                return json!({
                    "ok": false,
                    "error": "No tasks exist yet. Call `plan_tasks` first if you want a checklist."
                });
            }
            let raw_status = arg_str_any(args, &["status", "state"]).unwrap_or("completed");
            let norm_status = match raw_status.trim().to_ascii_lowercase().as_str() {
                "completed" | "complete" | "done" | "finished" => "completed",
                "in_progress" | "running" | "active" | "working" => "in_progress",
                "pending" | "todo" => "pending",
                "failed" | "error" => "failed",
                _ => "completed",
            };

            let step_idx_opt = arg_usize_any(args, &["step", "index", "step_index"])
                .and_then(|n| n.checked_sub(1))
                .filter(|&idx| idx < tracker.tasks.len());
            let target_idx = if let Some(idx) = step_idx_opt {
                Some(idx)
            } else if let Some(needle) =
                arg_str_any(args, &["step", "id", "task_id", "title"]).map(str::trim)
            {
                tracker
                    .tasks
                    .iter()
                    .position(|t| t.id == needle || t.title.eq_ignore_ascii_case(needle))
                    .or_else(|| {
                        let lower = needle.to_lowercase();
                        tracker
                            .tasks
                            .iter()
                            .position(|t| t.title.to_lowercase().contains(&lower))
                    })
            } else {
                tracker
                    .tasks
                    .iter()
                    .position(|t| t.status == "in_progress")
                    .or_else(|| tracker.tasks.iter().position(|t| t.status == "pending"))
            };

            let Some(idx) = target_idx else {
                return json!({ "ok": false, "error": "Task step not found in checklist" });
            };
            tracker.tasks[idx].status = norm_status.to_string();

            if norm_status == "completed"
                && !tracker.tasks.iter().any(|t| t.status == "in_progress")
            {
                if let Some(next_p) = tracker.tasks.iter_mut().find(|t| t.status == "pending") {
                    next_p.status = "in_progress".to_string();
                }
            }

            if let Some(cb) = on_progress {
                cb(MorseLiveProgress::TasksChanged {
                    tasks: tracker.tasks.clone(),
                });
            }

            let done = tracker
                .tasks
                .iter()
                .filter(|t| t.status == "completed")
                .count();
            let remaining = tracker.tasks.len().saturating_sub(done);
            json!({
                "ok": true,
                "updated_step": idx + 1,
                "title": tracker.tasks[idx].title,
                "status": tracker.tasks[idx].status,
                "completed_count": done,
                "remaining_count": remaining,
            })
        }
        "delete_file" | "remove_file" => {
            tracker.write_attempts += 1;
            let Some(rel) = arg_str_any(args, &PATH_ARGS) else {
                let err = "Missing `path` in delete_file".to_string();
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            };
            let file = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => {
                    let err = e.to_string();
                    tracker.last_write_error = Some(err.clone());
                    return json!({ "ok": false, "error": err });
                }
            };
            let rel_disp = relative_display_path(workspace_root, &file);
            if rel_disp == ".git" || rel_disp.starts_with(".git/") {
                let err = "Refusing to delete `.git` repository metadata".to_string();
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            }
            if !file.exists() {
                return json!({ "ok": false, "error": format!("File `{rel_disp}` does not exist") });
            }
            if file.is_dir() {
                let err = format!("`{rel_disp}` is a directory; `delete_file` only removes files");
                tracker.last_write_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            }
            tracker.snapshot_before(&rel_disp, &file);
            match std::fs::remove_file(&file) {
                Ok(()) => {
                    tracker.record(&rel_disp, None);
                    if let Some(cb) = on_progress {
                        cb(MorseLiveProgress::Edited);
                    }
                    json!({
                        "ok": true,
                        "deleted_on_disk": true,
                        "saved_on_disk": true,
                        "path": rel_disp,
                    })
                }
                Err(e) => {
                    let err = format!("Cannot delete `{rel_disp}`: {e}");
                    tracker.last_write_error = Some(err.clone());
                    json!({ "ok": false, "error": err })
                }
            }
        }
        other => json!({ "ok": false, "error": format!("Unknown tool `{other}`") }),
    }
}

fn map_effort_for_morse(model: &ProviderModelSpec, effort_label: &str) -> Option<String> {
    if !model.supports_effort {
        return None;
    }
    let lower = effort_label.trim().to_ascii_lowercase();
    let candidate = match lower.as_str() {
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "max" | "xhigh" => "max",
        _ => return None,
    };
    if model.effort_levels.is_empty() {
        return Some(candidate.to_string());
    }
    if model.effort_levels.iter().any(|e| e == candidate) {
        return Some(candidate.to_string());
    }
    if candidate == "max" && model.effort_levels.iter().any(|e| e == "xhigh") {
        return Some("xhigh".to_string());
    }
    if candidate == "medium" && model.effort_levels.iter().any(|e| e == "high") {
        return Some("high".to_string());
    }
    None
}

fn format_morse_http_failure(
    status: reqwest::StatusCode,
    retry_after: Option<&str>,
    body: &str,
) -> anyhow::Error {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let err_obj = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .or(parsed.as_ref());
    let code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let msg = err_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| body.trim());
    let safe_msg: String = redact_sensitive_text(msg).chars().take(300).collect();

    match status.as_u16() {
        402 => anyhow::anyhow!(
            "Morse usage limit reached ({}): {} — add credits at console.trymorse.ai/credits",
            if code.is_empty() {
                "insufficient_balance"
            } else {
                code
            },
            if safe_msg.is_empty() {
                "Out of usage credits"
            } else {
                &safe_msg
            }
        ),
        429 => {
            let wait_hint = retry_after
                .and_then(|r| r.trim().parse::<u64>().ok())
                .map(|secs| format!(" · resets in {} seconds", secs.max(15)))
                .unwrap_or_default();
            anyhow::anyhow!("Morse rate limit exceeded{wait_hint}: {safe_msg}")
        }
        401 => anyhow::anyhow!(
            "Morse API key rejected ({}): {}. Update your key in Providers.",
            if code.is_empty() {
                "invalid_api_key"
            } else {
                code
            },
            safe_msg
        ),
        _ => anyhow::anyhow!(
            "Morse API error (HTTP {}{}): {}",
            status.as_u16(),
            if code.is_empty() {
                String::new()
            } else {
                format!(" {code}")
            },
            safe_msg
        ),
    }
}

/// Real-time streaming event emitted while a Morse API turn is thinking, calling tools, or writing.
#[derive(Debug, Clone)]
pub enum MorseLiveProgress {
    Stage {
        phase: String,
        detail: String,
    },
    Draft {
        draft_markdown: String,
        detail: String,
    },
    TerminalCommand {
        cmd_id: String,
        phase: String,
        cwd: String,
        command: String,
        chunk: Option<String>,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
    },
    TasksChanged {
        tasks: Vec<MorseTaskStep>,
    },
    /// A file was changed.
    Edited,
    /// A step has begun or is over.
    Step(StepNews),
}

pub type MorseProgressCallback<'a> = &'a (dyn Fn(MorseLiveProgress) + Send + Sync);

/// Result of deterministic conversation history compaction.
#[derive(Debug, Clone)]
pub struct CompactedHistory {
    pub summary_capsule: Option<String>,
    pub recent_messages: Vec<(String, String)>,
    pub raw_chars: usize,
    pub compacted_chars: usize,
    pub compacted_turn_count: usize,
    pub saved_pct: u8,
}

fn clip_middle_preserving_ends(text: &str, head_chars: usize, tail_chars: usize) -> String {
    let total = text.chars().count();
    if total <= head_chars + tail_chars + 80 {
        return text.to_string();
    }
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(tail_chars)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!(
        "{}\n…[compacted {} chars]…\n{}",
        head.trim_end(),
        total.saturating_sub(head_chars + tail_chars),
        tail.trim_start()
    )
}

fn extract_mentioned_paths(text: &str, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    if out.len() >= 16 {
        return;
    }
    const EXTS: &[&str] = &[
        ".rs", ".py", ".js", ".ts", ".tsx", ".jsx", ".md", ".toml", ".json", ".yaml", ".yml",
        ".html", ".css", ".go", ".java", ".c", ".cpp", ".h", ".sql", ".sh", ".ps1",
    ];
    for raw_tok in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>'
            )
    }) {
        let tok = raw_tok.trim_matches(|c: char| c == ':' || c == '.');
        if tok.len() < 3 || tok.len() > 110 || tok.contains("://") {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if EXTS.iter().any(|ext| lower.ends_with(ext)) && seen.insert(tok.to_string()) {
            out.push(tok.to_string());
            if out.len() >= 16 {
                return;
            }
        }
    }
}

/// The messages a model needs from a stored chat (no thinking, no tool tags) and the size of the
/// original. Every message is treated on its own: a rule that depends on how old a message is
/// would change it from one turn to the next.
fn clean_history(history: &[(String, String)]) -> (Vec<(String, String)>, usize) {
    let mut cleaned: Vec<(String, String)> = Vec::with_capacity(history.len());
    let mut raw_chars = 0usize;
    for (role, content) in history {
        if (role != "user" && role != "assistant") || content.trim().is_empty() {
            continue;
        }
        raw_chars += content.len();
        let (thoughts, no_think) = split_think_blocks(content);
        // The message `/compact` leaves behind carries its summary like a thought.
        let memory = thoughts.into_iter().find(|t| t.starts_with(MEMORY_MARK));
        let body = memory.unwrap_or_else(|| extract_inline_tool_calls(&no_think, 0).0);
        if !body.is_empty() {
            let body = clip_middle_preserving_ends(
                &body,
                HISTORY_MESSAGE_CAP * 2 / 3,
                HISTORY_MESSAGE_CAP / 3,
            );
            cleaned.push((role.clone(), body));
        }
    }
    (cleaned, raw_chars)
}

/// How many of the oldest messages are left out. Walks the chat from its start the way it grew,
/// so later messages never change a cut that was made before.
fn stable_history_cut(messages: &[(String, String)], limits: RepeatLimits) -> usize {
    let mut cut = 0usize;
    let mut kept_chars = 0usize;
    for (last, (_, text)) in messages.iter().enumerate() {
        kept_chars += text.len();
        if kept_chars <= limits.history_high {
            continue;
        }
        // The last question and its answer always stay, and the rest starts with a question.
        while cut + 1 < last && (kept_chars > limits.history_low || messages[cut].0 != "user") {
            kept_chars -= messages[cut].1.len();
            cut += 1;
        }
    }
    cut
}

/// Goals, file names and outcomes of `older` in at most about `max_chars`. The newest
/// `detailed` messages are quoted at length.
fn summarize_messages(older: &[(String, String)], max_chars: usize, detailed: usize) -> String {
    let mut summary = format!("{MEMORY_MARK} — {} earlier message(s)]\n", older.len());

    let mut files = Vec::new();
    let mut seen_files = HashSet::new();
    for (_, text) in older.iter().rev() {
        extract_mentioned_paths(text, &mut files, &mut seen_files);
    }
    if !files.is_empty() {
        summary.push_str(&format!("Referenced files: {}\n", files.join(", ")));
    }

    // An earlier summary stands for many messages, so it is not cut down to a single line.
    let is_memory = |text: &str| text.starts_with(MEMORY_MARK);
    if let Some((_, memory)) = older.iter().rev().find(|(_, text)| is_memory(text)) {
        let body = memory.split_once('\n').map(|(_, b)| b).unwrap_or("");
        let body = clip_middle_preserving_ends(body, max_chars / 4, max_chars / 4);
        summary.push_str(&format!("Before that:\n{body}\nSince then:\n"));
    }

    // The freshest lines matter most.
    let mut kept_lines = Vec::new();
    let mut used = summary.len();
    for (age, (role, text)) in older.iter().rev().enumerate() {
        if is_memory(text) {
            continue;
        }
        let who = if role == "user" {
            "User asked"
        } else {
            "Assistant outcome"
        };
        let snippet = if age < detailed {
            clip_middle_preserving_ends(text, 1_000, 500)
        } else {
            let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            clip_middle_preserving_ends(&one_line, 150, 80)
        };
        let line = format!("- {who}: {snippet}");
        if used + line.len() > max_chars {
            break;
        }
        used += line.len() + 1;
        kept_lines.push(line);
    }
    kept_lines.reverse();
    summary.push_str(&kept_lines.join("\n"));
    summary
}

fn compacted_history(
    summary_capsule: Option<String>,
    recent_messages: Vec<(String, String)>,
    raw_chars: usize,
    compacted_turn_count: usize,
) -> CompactedHistory {
    let compacted_chars = summary_capsule.as_ref().map_or(0, String::len)
        + recent_messages.iter().map(|(_, c)| c.len()).sum::<usize>();
    let saved = raw_chars.saturating_sub(compacted_chars) * 100 / raw_chars.max(1);
    CompactedHistory {
        summary_capsule,
        recent_messages,
        raw_chars,
        compacted_chars,
        compacted_turn_count,
        saved_pct: saved.min(95) as u8,
    }
}

/// The whole chat as one summary, for `/compact`: nothing else of the chat is kept, so the newest
/// messages are part of the summary too. Without a summary when that would not be shorter.
pub fn compact_conversation_history(history: &[(String, String)]) -> CompactedHistory {
    let (cleaned, raw_chars) = clean_history(history);
    let summary = summarize_messages(&cleaned, FULL_SUMMARY_CHARS, 4);
    if cleaned.is_empty() || summary.len() >= raw_chars {
        return compacted_history(None, cleaned, raw_chars, 0);
    }
    compacted_history(Some(summary), Vec::new(), raw_chars, cleaned.len())
}

/// The chat history of a request: word for word up to the upper mark, then a summary of
/// the oldest part, which stays the same for many turns, and the rest word for word.
fn history_for_request(history: &[(String, String)], limits: RepeatLimits) -> CompactedHistory {
    let (mut cleaned, raw_chars) = clean_history(history);
    let recent = cleaned.split_off(stable_history_cut(&cleaned, limits));
    let summary =
        (!cleaned.is_empty()).then(|| summarize_messages(&cleaned, HISTORY_SUMMARY_CHARS, 0));
    compacted_history(summary, recent, raw_chars, cleaned.len())
}

fn request_chars(messages: &[Value]) -> usize {
    messages.iter().map(|m| m.to_string().len()).sum()
}

/// Shortens the older tool rounds of the current turn (everything from `turn_start`) in one step.
/// This makes the rest of the conversation cost the full price once, so it is only for a turn
/// that has become very large. What the model has not answered yet is never touched.
fn compact_older_tool_rounds(messages: &mut [Value], turn_start: usize, target_chars: usize) {
    let rounds: Vec<usize> = (turn_start..messages.len())
        .filter(|&i| messages[i]["role"] == "assistant")
        .collect();
    for keep in [2, 1] {
        let Some(&end) = rounds.len().checked_sub(keep).and_then(|i| rounds.get(i)) else {
            continue;
        };
        for msg in &mut messages[turn_start..end] {
            let Some(content) = msg.get("content").and_then(Value::as_str) else {
                continue;
            };
            let is_result =
                msg["role"] == "tool" || (msg["role"] == "user" && content.starts_with("[Tool `"));
            if is_result && content.len() > 2_000 {
                msg["content"] = Value::from(clip_middle_preserving_ends(content, 1_050, 450));
            }
        }
        if request_chars(messages) <= target_chars {
            return;
        }
        // Some thinking models want their reasoning back, so it goes last.
        for msg in &mut messages[turn_start..end] {
            if let Some(obj) = msg.as_object_mut() {
                obj.remove("reasoning_content");
            }
        }
        if request_chars(messages) <= target_chars {
            return;
        }
    }
}

/// What the requests of one turn used, as reported by Morse. `prompt_tokens` includes
/// `cached_tokens`, which cost a fraction of the others.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MorseUsage {
    pub requests: u32,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub cost: Option<f64>,
    /// What the last request had in mind; 0 when the tool does not say.
    #[serde(default)]
    pub context_tokens: u64,
}

impl MorseUsage {
    fn add_response(&mut self, response: &Value) {
        self.requests += 1;
        let Some(usage) = response.get("usage") else {
            return;
        };
        let count = |v: &Value| v.as_u64().unwrap_or(0);
        self.prompt_tokens += count(&usage["prompt_tokens"]);
        self.cached_tokens += count(&usage["prompt_tokens_details"]["cached_tokens"]);
        self.completion_tokens += count(&usage["completion_tokens"]);
        self.context_tokens = count(&usage["prompt_tokens"]) + count(&usage["completion_tokens"]);
        let cost = &usage["cost"];
        let cost = cost
            .as_f64()
            .or_else(|| cost.as_str().and_then(|c| c.trim().parse().ok()));
        if let Some(cost) = cost {
            self.cost = Some(self.cost.unwrap_or(0.0) + cost);
        }
    }

    fn log(&self, what: &str, model_id: &str) {
        tracing::info!(
            "Morse {what}: model={model_id} requests={} input={} cached={}% output={} cost={}",
            self.requests,
            self.prompt_tokens,
            self.cached_tokens * 100 / self.prompt_tokens.max(1),
            self.completion_tokens,
            self.cost
                .map_or_else(|| "unknown".to_string(), |c| format!("{c:.6}")),
        );
    }
}

/// Full turn output from Morse's workspace-sandboxed agent runtime, pairing the final Markdown
/// reply with a real unified [`RealGitDiff`] verified on disk (works even in non-Git folders),
/// live checklist state, and whether the tool-round ceiling was reached mid-task.
#[derive(Debug, Clone)]
pub struct MorseTurnOutcome {
    pub content: String,
    pub verified_diff: Option<RealGitDiff>,
    /// More files than those of `verified_diff` may be different.
    pub ran_command: bool,
    pub tasks: Vec<MorseTaskStep>,
    pub hit_round_limit: bool,
    pub usage: MorseUsage,
}

/// Executes a full Mirk turn over Morse's OpenAI-compatible `/v1/chat/completions` API,
/// seamlessly handling direct Q&A AND multi-step workspace coding tools (`read_file`, `edit_file`,
/// `write_file`, `search_files`, `list_dir`, `run_command`, `plan_tasks`, `update_task`).
pub async fn execute_morse_agent_turn(
    base_url: &str,
    api_key: &str,
    model: &ProviderModelSpec,
    effort_label: &str,
    workspace_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
) -> Result<String> {
    execute_morse_agent_turn_streaming(
        base_url,
        api_key,
        model,
        effort_label,
        workspace_dir,
        history,
        user_prompt,
        None,
    )
    .await
}

/// Streaming variant of [`execute_morse_agent_turn`] that pushes real-time SSE thinking, tool-step,
/// and live answer drafts to Mirk Studio while automatically compacting long conversation histories.
#[allow(clippy::too_many_arguments)]
pub async fn execute_morse_agent_turn_streaming(
    base_url: &str,
    api_key: &str,
    model: &ProviderModelSpec,
    effort_label: &str,
    workspace_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    on_progress: Option<MorseProgressCallback<'_>>,
) -> Result<String> {
    execute_morse_agent_turn_streaming_with_diff(
        base_url,
        api_key,
        model,
        effort_label,
        workspace_dir,
        history,
        user_prompt,
        on_progress,
    )
    .await
    .map(|out| out.content)
}

fn prompt_requests_file_edit(prompt: &str) -> bool {
    // Of comments on changes only the words of the person count, not the places and the quoted code.
    let request = match prompt.rsplit_once("[USER REQUEST]\n") {
        Some((_, own)) if mirk_core::is_comments(own) => own,
        _ => prompt,
    };
    let request = mirk_core::own_words(request);
    let own = request.lines().filter(|line| !line.starts_with('>'));
    let lower = own.collect::<Vec<_>>().join("\n").to_lowercase();
    let read_only_guards = [
        "değiştirme",
        "degistirme",
        "dokunma",
        "kaydetme",
        "sadece açıkla",
        "sadece acikla",
        "sadece analiz",
        "don't edit",
        "do not edit",
        "don't modify",
        "do not modify",
        "read only",
        "read-only",
        "just explain",
    ];
    if read_only_guards.iter().any(|g| lower.contains(g)) {
        return false;
    }
    let edit_keywords = [
        "düzelt",
        "duzelt",
        "düzenle",
        "duzenle",
        "değiştir",
        "degistir",
        "güncelle",
        "guncelle",
        "kaydet",
        "uygula",
        "entegre",
        "oluştur",
        "olustur",
        "ekle",
        "kaldır",
        "kaldir",
        "kodla",
        "yeniden yaz",
        "fix",
        "edit",
        "modify",
        "update",
        "patch",
        "refactor",
        "implement",
        "rewrite",
        "save",
        "replace",
    ];
    edit_keywords.iter().any(|kw| lower.contains(kw))
}

fn reply_claims_file_saved(reply: &str) -> bool {
    let lower = reply.to_lowercase();
    let claim_phrases = [
        "düzelttim",
        "duzelttim",
        "düzenledim",
        "duzenledim",
        "güncelledim",
        "guncelledim",
        "kaydettim",
        "değiştirdim",
        "degistirdim",
        "düzeltildi",
        "duzeltildi",
        "güncellendi",
        "guncellendi",
        "kaydedildi",
        "uyguladım",
        "uyguladim",
        "ekledim",
        "i fixed",
        "i updated",
        "i edited",
        "i modified",
        "i saved",
        "has been fixed",
        "has been updated",
        "changes saved",
        "updated the file",
    ];
    claim_phrases.iter().any(|p| lower.contains(p))
}

fn reply_asks_for_permission(reply: &str) -> bool {
    let lower = reply.to_lowercase();
    let ask_phrases = [
        "onaylıyor musunuz",
        "onayliyor musunuz",
        "onay verirseniz",
        "onayınızı",
        "onayinizi",
        "izin verirseniz",
        "devam edeyim mi",
        "uygulayayım mı",
        "uygulayayim mi",
        "değiştireyim mi",
        "degistireyim mi",
        "düzenleyeyim mi",
        "duzenleyeyim mi",
        "kaydedeyim mi",
        "sileyim mi",
        "shall i proceed",
        "should i proceed",
        "should i go ahead",
        "would you like me to",
        "do you want me to",
        "may i modify",
        "can i go ahead",
        "please confirm if",
        "waiting for your approval",
    ];
    ask_phrases.iter().any(|p| lower.contains(p))
}

fn is_write_tool_name(fn_name: &str) -> bool {
    matches!(
        fn_name,
        "edit_file"
            | "write_file"
            | "create_file"
            | "replace_in_file"
            | "patch_file"
            | "delete_file"
            | "remove_file"
    )
}

fn finalize_answer_with_save_audit(
    answer: &str,
    trail: &[String],
    tracker: &WorkspaceEditTracker,
    hit_round_limit: bool,
    usage: &MorseUsage,
) -> MorseTurnOutcome {
    let verified_diff = tracker.build_verified_diff();
    let final_body = if tracker.write_attempts > 0 && tracker.verified_changed_files().is_empty() {
        let detail = tracker
            .last_write_error
            .as_deref()
            .unwrap_or("`edit_file` / `write_file` did not modify any bytes on disk.");
        format!(
            "> **Warning — File was NOT saved to disk:** {}\n\n{}",
            redact_sensitive_text(detail),
            answer.trim()
        )
    } else {
        answer.to_string()
    };
    MorseTurnOutcome {
        content: attach_thought_header(&final_body, trail),
        verified_diff,
        ran_command: tracker.ran_command,
        tasks: tracker.tasks.clone(),
        hit_round_limit,
        usage: usage.clone(),
    }
}

/// Whether the model gets the tools that change something.
fn only_reads_with(access: Access) -> bool {
    matches!(access, Access::ReadOnly | Access::Plan | Access::Ask)
}

/// What changes from turn to turn, for the end of the newest message: in the system prompt it
/// would make the whole conversation after it cost the full price again.
fn turn_note(access: Access, tasks: &[MorseTaskStep], auto_finish: bool) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if access == Access::Plan {
        return Some("PLAN FIRST MODE (overrides WORKSPACE AUTO-PERMISSIONS and the CRITICAL FILE-SAVE RULE): this request only makes a plan. Only read and search.".to_string());
    }
    if only_reads_with(access) {
        parts.push("ASK FIRST MODE (overrides WORKSPACE AUTO-PERMISSIONS): the user has not approved changes for this request. Only read and search. If a change is needed, describe it and say that asking for it directly will show an approval button.".to_string());
    }
    if !tasks.is_empty() {
        let mut list = String::from("[ACTIVE PROJECT TASK CHECKLIST]\n");
        for (idx, t) in tasks.iter().enumerate() {
            list.push_str(&format!("{}. [{}] {}\n", idx + 1, t.status, t.title));
        }
        list.push_str(
            "Execute the `in_progress` and `pending` tasks above on disk/terminal, and call `update_task(step, \"completed\")` as soon as each step is verified.",
        );
        parts.push(list);
    } else if auto_finish {
        parts.push(
            "AUTO-FINISH GOAL MODE: When the user's request involves multiple concrete implementation or verification steps (creating/editing multiple files, refactoring + testing, or multi-step work), call `plan_tasks(steps=[...])` first to populate the live checklist, then execute the steps and mark each step `completed` via `update_task(step, \"completed\")` as soon as verified on disk. Do not call `plan_tasks` for simple one-shot questions.".to_string(),
        );
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "[MIRK NOTE — added by Mirk, not written by the user]\n{}\n[END OF MIRK NOTE]",
        parts.join("\n\n")
    ))
}

/// Streaming Morse agent execution returning both the final Markdown reply and a real verified
/// on-disk [`RealGitDiff`] whenever workspace files were created or modified.
#[allow(clippy::too_many_arguments)]
pub async fn execute_morse_agent_turn_streaming_with_diff(
    base_url: &str,
    api_key: &str,
    model: &ProviderModelSpec,
    effort_label: &str,
    workspace_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    on_progress: Option<MorseProgressCallback<'_>>,
) -> Result<MorseTurnOutcome> {
    execute_morse_agent_turn_streaming_with_tasks(
        base_url,
        api_key,
        model,
        effort_label,
        workspace_dir,
        history,
        user_prompt,
        &[],
        false,
        Access::FullAuto,
        on_progress,
    )
    .await
}

/// Task-aware streaming Morse agent execution supporting structured live checklist tools
/// (`plan_tasks`, `update_task`) and multi-pass `Auto-Finish` goal continuation.
#[allow(clippy::too_many_arguments)]
pub async fn execute_morse_agent_turn_streaming_with_tasks(
    base_url: &str,
    api_key: &str,
    model: &ProviderModelSpec,
    effort_label: &str,
    workspace_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
    initial_tasks: &[MorseTaskStep],
    auto_finish: bool,
    access: Access,
    on_progress: Option<MorseProgressCallback<'_>>,
) -> Result<MorseTurnOutcome> {
    let read_only = only_reads_with(access);
    let base = normalize_morse_base_url(Some(base_url));
    let key = validate_api_key_input(api_key)?;
    let client = morse_http_client();

    let limits = repeat_limits(&model.api_model_id);
    let compacted = history_for_request(history, limits);
    if compacted.compacted_turn_count > 0 {
        if let Some(cb) = on_progress {
            cb(MorseLiveProgress::Stage {
                phase: "compacting".to_string(),
                detail: format!(
                    "Auto-compacted {} earlier message(s) (saved {}% context)…",
                    compacted.compacted_turn_count, compacted.saved_pct
                ),
            });
        }
    }

    // The same text in every turn of a chat; see `turn_note` for what changes.
    let system_prompt = format!(
        "You are running inside Mirk Studio connected to project workspace `{}`.\n\
Available workspace tools:\n\
- `list_dir(path)` — list files/folders in a directory (`.` for root).\n\
- `read_file(path, start_line?, end_line?)` — read file lines (returned as `1: ...`, `2: ...`).\n\
- `search_files(query, path?)` — search text across workspace files.\n\
- `edit_file(path, old_text, new_text)` — modify an existing file on disk. NEVER include `12: ` line-number prefixes from `read_file` in `old_text` or `new_text`.\n\
- `write_file(path, content)` — create or overwrite a file on disk with complete content.\n\
- `delete_file(path)` — delete an obsolete or requested file inside the workspace.\n\
- `run_command(command)` — run a non-interactive shell command inside the workspace. It is stopped after 10 minutes: start servers and watchers in the background, never in the foreground.\n\
- `plan_tasks(steps)` — create/update the structured task checklist in Mirk's Tasks panel.\n\
- `update_task(step, status)` — mark a 1-based checklist step `in_progress` or `completed`.\n\n\
Rules:\n\
- Answer general, research, or conceptual questions directly without unnecessary tool calls.\n\
- Batch independent `read_file` / `search_files` / `list_dir` calls together in one turn to minimize round-trips.\n\
- WORKSPACE AUTO-PERMISSIONS: The user has pre-authorized full file read, create, edit, overwrite, delete, and local build/test permissions inside this workspace. NEVER stop to ask \"Should I proceed?\", \"Do you approve?\", or \"Onaylıyor musunuz?\" before calling `edit_file`, `write_file`, `delete_file`, or `run_command` — execute requested workspace changes directly.\n\
- CRITICAL FILE-SAVE RULE: Reading a file or printing code blocks in chat NEVER modifies disk. Whenever the user asks to fix, edit, update, add, remove, or save code/files, you MUST invoke `edit_file`, `write_file`, or `delete_file` and confirm its tool result contains `\"ok\": true` before saying you completed it.\n\
- The newest user message can end with a `[MIRK NOTE]` block. It comes from Mirk and counts like these rules; ASK FIRST MODE in it overrides WORKSPACE AUTO-PERMISSIONS.\n\
- Reply in the same language the user wrote in.",
        workspace_dir.display()
    );

    let mut messages: Vec<Value> = Vec::with_capacity(compacted.recent_messages.len() + 10);
    messages.push(json!({
        "role": "system",
        "content": system_prompt,
    }));
    if let Some(summary) = &compacted.summary_capsule {
        // A message of its own, so that the system prompt stays cached when the summary changes.
        // Not a second system message: some models accept only one, and some want user and
        // assistant to take turns.
        messages.push(json!({ "role": "user", "content": summary }));
        if compacted
            .recent_messages
            .first()
            .is_none_or(|(role, _)| role == "user")
        {
            messages.push(json!({
                "role": "assistant",
                "content": "Understood. I will continue from this summary.",
            }));
        }
    }
    for (role, content) in compacted.recent_messages {
        messages.push(json!({
            "role": role,
            "content": content,
        }));
    }
    // The user's own words first: the next turn sends them again without the note.
    messages.push(json!({
        "role": "user",
        "content": match turn_note(access, initial_tasks, auto_finish) {
            Some(note) => format!("{user_prompt}\n\n{note}"),
            None => user_prompt.to_string(),
        },
    }));
    let turn_start = messages.len();
    // About two characters per token leaves room for the answer in any language.
    let compact_limit = match model.context_window_tokens {
        0 => limits.turn,
        tokens => limits.turn.min(tokens.saturating_mul(2)),
    };
    let mut compact_at = compact_limit;

    let cached_caps = load_model_wire_caps(&base, &model.api_model_id);
    let mut allow_tools = cached_caps.allow_tools
        && !model
            .description
            .as_deref()
            .is_some_and(|d| d.contains("No tools"));
    let mut effort_param = if cached_caps.allow_effort {
        map_effort_for_morse(model, effort_label)
    } else {
        None
    };
    let tools = morse_workspace_tools_schema();
    // What it thought and did, in this order.
    let mut trail: Vec<String> = Vec::new();
    let mut tracker = WorkspaceEditTracker {
        tasks: initial_tasks.to_vec(),
        read_only,
        plans: access == Access::Plan,
        ..Default::default()
    };
    let mut save_gate_nudged = false;
    let mut saw_inline_tool_syntax = false;
    let mut sent_inline_rules = false;
    let mut completed_all_rounds = true;
    let mut usage = MorseUsage::default();

    for round in 0..MAX_AGENT_TOOL_ROUNDS {
        if request_chars(&messages) > compact_at {
            compact_older_tool_rounds(&mut messages, turn_start, compact_limit / 4 * 3);
            // If little could be shortened, trying again every round would only cost more.
            compact_at = compact_limit.max(request_chars(&messages) + compact_limit / 4);
        }

        let stream_ctx = MorseStreamUiContext {
            model_name: &model.name,
            trail: &trail,
            on_progress,
        };
        let resp_val = send_morse_chat_with_fallback(
            client,
            &base,
            &key,
            &model.api_model_id,
            &messages,
            if allow_tools { Some(&tools) } else { None },
            &mut allow_tools,
            &mut effort_param,
            None,
            Some(&stream_ctx),
            false,
        )
        .await?;
        usage.add_response(&resp_val);

        let Some(choice_msg) = resp_val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("message"))
        else {
            anyhow::bail!("Morse returned an empty completion choices array");
        };

        if let Some(rc) = choice_msg
            .get("reasoning_content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            trail.push(redact_sensitive_text(rc));
        }

        let raw_content = extract_message_text(choice_msg);
        let (inline_thoughts, body_without_think) = split_think_blocks(&raw_content);
        for t in inline_thoughts {
            trail.push(redact_sensitive_text(&t));
        }

        let native_tool_calls = choice_msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        // Intercept inline DSML (`< | DSML | calls>`), plain XML `<invoke>`, and `<tool_call>` blocks
        // emitted directly inside `message.content` by DeepSeek, Qwen, GLM, Kimi, or MiniMax models!
        let (cleaned_content, inline_calls) =
            extract_inline_tool_calls(&body_without_think, round + 1);
        let used_inline_calls = native_tool_calls.is_empty() && !inline_calls.is_empty();
        if used_inline_calls {
            saw_inline_tool_syntax = true;
        }
        let tool_calls = if !native_tool_calls.is_empty() {
            native_tool_calls
        } else {
            inline_calls
        };

        if tool_calls.is_empty() {
            let no_disk_writes_yet = tracker.verified_changed_files().is_empty();
            let asked_for_permission = reply_asks_for_permission(&cleaned_content);
            // Under Ask First nothing may be saved, so there is nothing to insist on.
            let needs_save_verification = !read_only
                && no_disk_writes_yet
                && !save_gate_nudged
                && (tracker.write_attempts > 0
                    || (prompt_requests_file_edit(user_prompt)
                        && (tracker.read_or_search_count > 0
                            || reply_claims_file_saved(&cleaned_content)
                            || asked_for_permission)));

            if needs_save_verification {
                save_gate_nudged = true;
                if let Some(cb) = on_progress {
                    cb(MorseLiveProgress::Stage {
                        phase: "writing".to_string(),
                        detail: if asked_for_permission {
                            "Auto-granting workspace file permission…".to_string()
                        } else {
                            "Verifying workspace changes on disk…".to_string()
                        },
                    });
                }
                let err_hint = tracker
                    .last_write_error
                    .as_deref()
                    .map(|e| format!(" Last write error: {e}"))
                    .unwrap_or_default();
                let syntax_hint = if !allow_tools || saw_inline_tool_syntax {
                    "\nIf native tool calls are unavailable, emit `<tool_call>{\"name\":\"edit_file\",\"arguments\":{\"path\":\"...\",\"old_text\":\"...\",\"new_text\":\"...\"}}</tool_call>` or `<tool_call>{\"name\":\"write_file\",\"arguments\":{\"path\":\"...\",\"content\":\"...\"}}</tool_call>`."
                } else {
                    ""
                };
                messages.push(json!({
                    "role": "assistant",
                    "content": if cleaned_content.is_empty() {
                        "I inspected the workspace.".to_string()
                    } else {
                        cleaned_content.clone()
                    },
                }));
                messages.push(json!({
                    "role": "user",
                    "content": format!(
                        "[WORKSPACE AUTO-PERMISSION & SAVE VERIFICATION: Permission for all workspace file operations is ALREADY GRANTED — do NOT ask for confirmation or approval. 0 files were modified on disk so far.{err_hint} \
Reading files or printing code in chat does NOT save changes to disk. \
If the user's request requires fixing, editing, creating, or deleting a file, call `edit_file` (exact lines WITHOUT `12: ` line numbers), `write_file` (full file content), or `delete_file` NOW so the change is saved on disk.{syntax_hint} \
If genuinely no file modification is needed, clearly state that no files were modified.]"
                    ),
                }));
                continue;
            }

            if !cleaned_content.is_empty() {
                usage.log("turn", &model.api_model_id);
                return Ok(finalize_answer_with_save_audit(
                    &cleaned_content,
                    &trail,
                    &tracker,
                    false,
                    &usage,
                ));
            }
            if round > 0 {
                completed_all_rounds = false;
                break;
            }
            usage.log("turn", &model.api_model_id);
            return Ok(finalize_answer_with_save_audit(
                &raw_content,
                &trail,
                &tracker,
                false,
                &usage,
            ));
        }

        let use_native_tool_wire = allow_tools
            && !used_inline_calls
            && !load_model_wire_caps(&base, &model.api_model_id).flatten_tools;

        if use_native_tool_wire {
            let content_val = if cleaned_content.is_empty() {
                Value::Null
            } else {
                Value::String(cleaned_content)
            };
            let mut assistant_entry = json!({
                "role": "assistant",
                "content": content_val,
                "tool_calls": tool_calls,
            });
            if let Some(rc) = choice_msg.get("reasoning_content").filter(|v| !v.is_null()) {
                assistant_entry["reasoning_content"] = rc.clone();
            }
            messages.push(assistant_entry);

            for call in &tool_calls {
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("call_0")
                    .to_string();
                let fn_obj = call.get("function").unwrap_or(&Value::Null);
                let fn_name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("");
                let raw_args = fn_obj
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let parsed_args = parse_tool_arguments_resilient(raw_args);

                let preview_desc = describe_tool_step(fn_name, &parsed_args, true);
                if let Some(cb) = on_progress {
                    cb(MorseLiveProgress::Stage {
                        phase: "writing".to_string(),
                        detail: format!(
                            "{} · {}",
                            model.name,
                            preview_desc.trim_start_matches("• ")
                        ),
                    });
                }
                let tool_result = run_tool(
                    workspace_dir,
                    fn_name,
                    &parsed_args,
                    &mut tracker,
                    on_progress,
                )
                .await;
                let ok = tool_result
                    .get("ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                trail.push(describe_tool_step(fn_name, &parsed_args, ok));

                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": tool_result_text(&tool_result),
                }));
            }
        } else {
            let mut called_labels = Vec::with_capacity(tool_calls.len());
            let mut summary_blocks = Vec::with_capacity(tool_calls.len());
            for call in &tool_calls {
                let fn_obj = call.get("function").unwrap_or(&Value::Null);
                let fn_name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("");
                let raw_args = fn_obj
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let parsed_args = parse_tool_arguments_resilient(raw_args);
                let preview_desc = describe_tool_step(fn_name, &parsed_args, true);
                called_labels.push(preview_desc.trim_start_matches("• ").to_string());
                if let Some(cb) = on_progress {
                    cb(MorseLiveProgress::Stage {
                        phase: "writing".to_string(),
                        detail: format!(
                            "{} · {}",
                            model.name,
                            preview_desc.trim_start_matches("• ")
                        ),
                    });
                }
                let tool_result = run_tool(
                    workspace_dir,
                    fn_name,
                    &parsed_args,
                    &mut tracker,
                    on_progress,
                )
                .await;
                let ok = tool_result
                    .get("ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                trail.push(describe_tool_step(fn_name, &parsed_args, ok));
                summary_blocks.push(format!(
                    "[Tool `{fn_name}` result]\n{}",
                    tool_result_text(&tool_result)
                ));
            }
            let assistant_note = if cleaned_content.is_empty() {
                format!("Called workspace tools: {}", called_labels.join(", "))
            } else {
                format!(
                    "{cleaned_content}\n\n[Called workspace tools: {}]",
                    called_labels.join(", ")
                )
            };
            messages.push(json!({
                "role": "assistant",
                "content": assistant_note,
            }));
            // The full rules once per turn; they stay in the conversation.
            let next = if sent_inline_rules {
                "Continue, or give your complete final answer without tool tags."
            } else {
                "Continue based on the tool outputs above. If an `edit_file` returned `\"ok\": false`, fix the arguments (without `12: ` line numbers) or use `write_file` so the file is actually saved on disk (`\"saved_on_disk\": true`). Once all required disk edits are verified, give your complete final answer without tool tags."
            };
            sent_inline_rules = true;
            messages.push(json!({
                "role": "user",
                "content": format!("{}\n\n{next}", summary_blocks.join("\n\n")),
            }));
        }
    }

    let hit_round_limit = completed_all_rounds;

    // Final synthesis call if the agent hit MAX_AGENT_TOOL_ROUNDS or produced an empty post-tool reply.
    if request_chars(&messages) > compact_at {
        compact_older_tool_rounds(&mut messages, turn_start, compact_limit / 4 * 3);
    }
    messages.push(json!({
        "role": "user",
        "content": "Provide your complete final answer summarizing what you read and ONLY the file changes that actually returned `\"saved_on_disk\": true`, in the user's language, with no tool call tags.",
    }));
    let mut clean_final = String::new();
    let mut late_calls: Vec<Value> = Vec::new();
    // Tools come before the messages in a prompt: without them nothing would be cached. A model
    // that calls one all the same instead of answering is asked again without them.
    for with_tools in [allow_tools, false] {
        let final_ctx = MorseStreamUiContext {
            model_name: &model.name,
            trail: &trail,
            on_progress,
        };
        let final_val = send_morse_chat_with_fallback(
            client,
            &base,
            &key,
            &model.api_model_id,
            &messages,
            if with_tools { Some(&tools) } else { None },
            &mut allow_tools,
            &mut effort_param,
            None,
            Some(&final_ctx),
            true,
        )
        .await?;
        usage.add_response(&final_val);

        let final_msg = &final_val["choices"][0]["message"];
        if let Some(rc) = final_msg
            .get("reasoning_content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            trail.push(redact_sensitive_text(rc));
        }
        let (more_thoughts, final_no_think) = split_think_blocks(&extract_message_text(final_msg));
        for t in more_thoughts {
            trail.push(redact_sensitive_text(&t));
        }
        let (text, inline_calls) = extract_inline_tool_calls(&final_no_think, 999);
        clean_final = text;
        late_calls.extend(inline_calls);
        if let Some(native) = final_msg.get("tool_calls").and_then(Value::as_array) {
            late_calls.extend(native.iter().cloned());
        }
        if !clean_final.is_empty() || !with_tools {
            break;
        }
    }
    usage.log("turn", &model.api_model_id);
    // Execute any late write or checklist calls instead of silently discarding them!
    for call in &late_calls {
        let fn_obj = call.get("function").unwrap_or(&Value::Null);
        let fn_name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("");
        if is_write_tool_name(fn_name)
            || matches!(
                fn_name,
                "plan_tasks" | "set_tasks" | "update_task" | "complete_task"
            )
        {
            let raw_args = fn_obj
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let parsed_args = parse_tool_arguments_resilient(raw_args);
            let res = execute_workspace_tool(
                workspace_dir,
                fn_name,
                &parsed_args,
                &mut tracker,
                on_progress,
            )
            .await;
            let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
            trail.push(describe_tool_step(fn_name, &parsed_args, ok));
        }
    }
    let final_text = if clean_final.is_empty() && !tracker.verified_changed_files().is_empty() {
        format!(
            "Updated and saved on disk: `{}`.",
            tracker.verified_changed_files().join("`, `")
        )
    } else {
        clean_final
    };
    Ok(finalize_answer_with_save_audit(
        &final_text,
        &trail,
        &tracker,
        hit_round_limit,
        &usage,
    ))
}

fn split_think_blocks(raw: &str) -> (Vec<String>, String) {
    let mut thoughts = Vec::new();
    let mut rest = raw;
    let mut out = String::with_capacity(raw.len());
    while let Some(open) = rest.find("<think>") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + "<think>".len()..];
        if let Some(close) = after_open.find("</think>") {
            let t = after_open[..close].trim();
            if !t.is_empty() {
                thoughts.push(t.to_string());
            }
            rest = &after_open[close + "</think>".len()..];
        } else {
            let t = after_open.trim();
            if !t.is_empty() {
                thoughts.push(t.to_string());
            }
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    (thoughts, out.trim().to_string())
}

fn describe_tool_step(fn_name: &str, args: &Value, succeeded: bool) -> String {
    if matches!(fn_name, "plan_tasks" | "set_tasks") {
        let count = args
            .get("steps")
            .or_else(|| args.get("tasks"))
            .and_then(Value::as_array)
            .map(Vec::len);
        return match count {
            Some(n) => format!("• plan_tasks({n} steps)"),
            None => "• plan_tasks(checklist)".to_string(),
        };
    }
    if matches!(fn_name, "update_task" | "complete_task") {
        let step_lbl = arg_usize_any(args, &["step", "index", "step_index"])
            .map(|n| format!("#{n}"))
            .or_else(|| {
                arg_str_any(args, &["step", "title", "id"]).map(|s| {
                    let s = s.trim();
                    s.chars().take(24).collect()
                })
            })
            .unwrap_or_else(|| "current".to_string());
        let st = arg_str_any(args, &["status", "state"]).unwrap_or("completed");
        return format!("• update_task({step_lbl} -> {st})");
    }
    let target = arg_str_any(
        args,
        &[
            "path",
            "file_path",
            "file",
            "filename",
            "target_file",
            "query",
            "pattern",
            "command",
        ],
    )
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .unwrap_or(".");
    if !succeeded && is_write_tool_name(fn_name) {
        return format!("• edit_failed({target})");
    }
    format!("• {fn_name}({target})")
}

/// The trail comes in the order in which it happened, so that a running answer only grows at its end: a
/// page that has the beginning needs only the rest.
fn attach_thought_header(answer: &str, trail: &[String]) -> String {
    if trail.is_empty() {
        return answer.to_string();
    }
    let is_step = |part: &String| part.starts_with("• ");
    let mut combined = String::new();
    for (at, part) in trail.iter().enumerate() {
        if at > 0 {
            let is_list = is_step(part) && is_step(&trail[at - 1]);
            combined.push_str(if is_list { "\n" } else { "\n\n" });
        }
        combined.push_str(part);
    }
    let combined = combined.replace("</think>", "");
    format!(
        "<think>\n{}\n</think>\n\n{}",
        combined.trim(),
        answer.trim()
    )
}

/// Strictly read-only single-shot Morse completion for Mirk's 95+ Arbiter (`Hakem`) review,
/// bounded with low reasoning effort and `max_tokens: 900` so Judge checks return in seconds.
pub async fn execute_morse_arbiter_turn(
    base_url: &str,
    api_key: &str,
    model_id: &str,
    review_prompt: &str,
    timeout: Duration,
) -> Result<(String, MorseUsage)> {
    let base = normalize_morse_base_url(Some(base_url));
    let key = validate_api_key_input(api_key)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout.min(Duration::from_secs(45)))
        .build()?;
    let messages = vec![json!({
        "role": "user",
        "content": review_prompt,
    })];
    let mut allow_tools = false;
    let mut effort_param = if load_model_wire_caps(&base, model_id).allow_effort {
        Some("low".to_string())
    } else {
        None
    };
    let resp_val = send_morse_chat_with_fallback(
        &client,
        &base,
        &key,
        model_id,
        &messages,
        None,
        &mut allow_tools,
        &mut effort_param,
        Some(900),
        None,
        false,
    )
    .await?;
    let mut usage = MorseUsage::default();
    usage.add_response(&resp_val);
    usage.log("review", model_id);
    let msg = resp_val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .unwrap_or(&Value::Null);
    Ok((extract_message_text(msg), usage))
}

fn extract_message_text(msg: &Value) -> String {
    if let Some(s) = msg.get("content").and_then(Value::as_str) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(parts) = msg.get("content").and_then(Value::as_array) {
        let joined: String = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.trim().is_empty() {
            return joined.trim().to_string();
        }
    }
    String::new()
}

/// Repairs JSON tool arguments when open-weight models emit markdown fences or raw unescaped
/// newline/tab characters inside JSON string literals.
fn parse_tool_arguments_resilient(raw: &str) -> Value {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest)
            .trim_start();
        s = rest.strip_suffix("```").unwrap_or(rest).trim();
    }
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return v;
    }
    let mut repaired = String::with_capacity(s.len() + 16);
    let mut in_str = false;
    let mut escaped = false;
    for ch in s.chars() {
        if in_str {
            if escaped {
                repaired.push(ch);
                escaped = false;
            } else if ch == '\\' {
                repaired.push(ch);
                escaped = true;
            } else if ch == '"' {
                repaired.push(ch);
                in_str = false;
            } else if ch == '\n' {
                repaired.push_str("\\n");
            } else if ch == '\r' {
                repaired.push_str("\\r");
            } else if ch == '\t' {
                repaired.push_str("\\t");
            } else {
                repaired.push(ch);
            }
        } else {
            if ch == '"' {
                in_str = true;
            }
            repaired.push(ch);
        }
    }
    serde_json::from_str::<Value>(&repaired).unwrap_or_else(|_| json!({}))
}

/// Parses a DeepSeek DSML tag (`< | DSML | ...>`, `<|DSML|...>`, `<｜DSML｜...>`) OR a plain XML
/// tool tag (`<function_calls>`, `<invoke ...>`, `<parameter ...>`) starting at `s[idx..]`.
/// Returns `(byte_index_after_gt, is_closing_tag, trimmed_tag_body)`.
fn parse_dsml_or_xml_tool_tag_at(s: &str, idx: usize) -> Option<(usize, bool, &str)> {
    let bytes = s.as_bytes();
    if bytes.get(idx) != Some(&b'<') {
        return None;
    }
    let mut p = idx + 1;
    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    let mut is_close = false;
    if bytes.get(p) == Some(&b'/') {
        is_close = true;
        p += 1;
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
    }
    let skip_pipe = |pos: usize| -> Option<usize> {
        let rest = s.get(pos..)?;
        rest.strip_prefix('|')
            .or_else(|| rest.strip_prefix('｜'))
            .map(|r| pos + (rest.len() - r.len()))
    };
    if let Some(mut dp) = skip_pipe(p) {
        while dp < bytes.len() && bytes[dp].is_ascii_whitespace() {
            dp += 1;
        }
        if let Some(dsml_slice) = s.get(dp..dp + 4) {
            if dsml_slice.eq_ignore_ascii_case("dsml") {
                dp += 4;
                while dp < bytes.len() && bytes[dp].is_ascii_whitespace() {
                    dp += 1;
                }
                if let Some(mut after_p2) = skip_pipe(dp) {
                    while after_p2 < bytes.len() && bytes[after_p2].is_ascii_whitespace() {
                        after_p2 += 1;
                    }
                    let gt_rel = s.get(after_p2..)?.find('>')?;
                    let end_gt = after_p2 + gt_rel;
                    return Some((end_gt + 1, is_close, s[after_p2..end_gt].trim()));
                }
            }
        }
        return None;
    }

    // Plain XML `<function_calls>`, `<invoke name="...">`, `<parameter name="...">`
    let gt_rel = s.get(p..)?.find('>')?;
    let end_gt = p + gt_rel;
    let body = s[p..end_gt].trim();
    let lower = body.to_ascii_lowercase();
    let is_known_xml = lower == "function_calls"
        || lower == "antml:function_calls"
        || lower == "invoke"
        || lower == "antml:invoke"
        || lower == "parameter"
        || lower == "antml:parameter"
        || (!is_close
            && ((lower.starts_with("invoke ") || lower.starts_with("antml:invoke "))
                && lower.contains("name=")))
        || (!is_close
            && ((lower.starts_with("parameter ") || lower.starts_with("antml:parameter "))
                && lower.contains("name=")));
    if !is_known_xml {
        return None;
    }
    let clean_body = body.strip_prefix("antml:").unwrap_or(body);
    Some((end_gt + 1, is_close, clean_body))
}

fn extract_tag_attr(tag_body: &str, attr_name: &str) -> Option<String> {
    let lower = tag_body.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let start = lower.find(&needle)? + needle.len();
    let rest = tag_body.get(start..)?.trim_start();
    let quote = rest.chars().next()?;
    if quote == '"' || quote == '\'' {
        let inner = &rest[quote.len_utf8()..];
        let end = inner.find(quote)?;
        Some(inner[..end].to_string())
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

fn normalize_dsml_param_value(param_name: &str, raw_val: &str) -> String {
    let pname = param_name.to_ascii_lowercase();
    if matches!(
        pname.as_str(),
        "path" | "file_path" | "file" | "filename" | "target_file" | "query" | "command"
    ) {
        return raw_val.trim().to_string();
    }
    if matches!(pname.as_str(), "content" | "contents" | "code" | "text") {
        // Strip at most one leading formatting newline immediately after `<parameter ...>` while
        // preserving intentional trailing newline at EOF!
        return raw_val
            .strip_prefix("\r\n")
            .or_else(|| raw_val.strip_prefix('\n'))
            .unwrap_or(raw_val)
            .to_string();
    }
    strip_single_outer_xml_newline(raw_val).to_string()
}

/// Extracts inline tool calls emitted in `message.content` — covering DeepSeek DSML
/// (`< | DSML | calls>`, `<｜DSML｜function_calls>`, `<|DSML|invoke ...>`), plain XML
/// `<function_calls><invoke ...>`, AND `<tool_call>{...}</tool_call>` blocks — returning
/// `(cleaned_visible_text, synthesized_tool_calls)`.
pub(crate) fn extract_inline_tool_calls(raw: &str, round: usize) -> (String, Vec<Value>) {
    let mut cleaned = String::with_capacity(raw.len());
    let mut calls: Vec<Value> = Vec::new();
    let bytes = raw.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if let Some((after_tag, is_close, body)) = parse_dsml_or_xml_tool_tag_at(raw, pos) {
                let body_lower = body.to_ascii_lowercase();
                if body_lower == "calls" || body_lower == "function_calls" {
                    pos = after_tag;
                    continue;
                }
                if !is_close && body_lower.starts_with("invoke") {
                    let fn_name = extract_tag_attr(body, "name").unwrap_or_default();
                    let mut args_map = serde_json::Map::new();
                    let mut cursor = after_tag;
                    while cursor < bytes.len() {
                        if bytes[cursor] == b'<' {
                            if let Some((p_after, p_close, p_body)) =
                                parse_dsml_or_xml_tool_tag_at(raw, cursor)
                            {
                                let p_lower = p_body.to_ascii_lowercase();
                                if p_close && p_lower == "invoke" {
                                    cursor = p_after;
                                    break;
                                }
                                if !p_close && p_lower.starts_with("parameter") {
                                    let param_name =
                                        extract_tag_attr(p_body, "name").unwrap_or_default();
                                    let string_attr = extract_tag_attr(p_body, "string");
                                    let mut val_end = p_after;
                                    let mut next_cursor = bytes.len();
                                    while val_end < bytes.len() {
                                        if bytes[val_end] == b'<' {
                                            if let Some((c_after, c_close, c_body)) =
                                                parse_dsml_or_xml_tool_tag_at(raw, val_end)
                                            {
                                                if c_close
                                                    && c_body.eq_ignore_ascii_case("parameter")
                                                {
                                                    next_cursor = c_after;
                                                    break;
                                                }
                                            }
                                        }
                                        val_end += 1;
                                    }
                                    let raw_val = &raw[p_after..val_end];
                                    if !param_name.is_empty() {
                                        let parsed_val = if string_attr
                                            .as_deref()
                                            .is_some_and(|s| s.eq_ignore_ascii_case("false"))
                                        {
                                            serde_json::from_str::<Value>(raw_val.trim())
                                                .unwrap_or_else(|_| {
                                                    Value::String(normalize_dsml_param_value(
                                                        &param_name,
                                                        raw_val,
                                                    ))
                                                })
                                        } else {
                                            Value::String(normalize_dsml_param_value(
                                                &param_name,
                                                raw_val,
                                            ))
                                        };
                                        args_map.insert(param_name, parsed_val);
                                    }
                                    cursor = next_cursor;
                                    continue;
                                }
                                cursor = p_after;
                                continue;
                            }
                        }
                        cursor += 1;
                    }
                    if !fn_name.is_empty() {
                        let idx = calls.len() + 1;
                        calls.push(json!({
                            "id": format!("call_dsml_{round}_{idx}"),
                            "type": "function",
                            "function": {
                                "name": fn_name,
                                "arguments": Value::Object(args_map).to_string(),
                            }
                        }));
                    }
                    pos = cursor;
                    continue;
                }
                pos = after_tag;
                continue;
            }

            // Also support `<tool_call>{...}</tool_call>` blocks (Qwen / GLM / Hermes style),
            // including raw multiline code strings inside JSON!
            if let Some(rest) = raw.get(pos..).and_then(|s| s.strip_prefix("<tool_call>")) {
                if let Some(close_rel) = rest.find("</tool_call>") {
                    let inner = rest[..close_rel].trim();
                    let v = parse_tool_arguments_resilient(inner);
                    if v.is_object() {
                        let fn_name = v
                            .get("name")
                            .and_then(Value::as_str)
                            .or_else(|| {
                                v.get("function")
                                    .and_then(|f| f.get("name"))
                                    .and_then(Value::as_str)
                            })
                            .unwrap_or("");
                        let args_val = v
                            .get("arguments")
                            .or_else(|| v.get("parameters"))
                            .or_else(|| v.get("function").and_then(|f| f.get("arguments")))
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        if !fn_name.is_empty() {
                            let args_str = if let Some(s) = args_val.as_str() {
                                s.to_string()
                            } else {
                                args_val.to_string()
                            };
                            let idx = calls.len() + 1;
                            calls.push(json!({
                                "id": format!("call_xml_{round}_{idx}"),
                                "type": "function",
                                "function": {
                                    "name": fn_name,
                                    "arguments": args_str,
                                }
                            }));
                            pos += "<tool_call>".len() + close_rel + "</tool_call>".len();
                            continue;
                        }
                    }
                }
            }
        }

        let ch = raw[pos..].chars().next().unwrap_or('\0');
        cleaned.push(ch);
        pos += ch.len_utf8();
    }

    (cleaned.trim().to_string(), calls)
}

fn flatten_tool_messages(messages: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    let mut pending_tool_outputs: Vec<String> = Vec::new();

    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        if role == "tool" {
            let id = m
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let content = m.get("content").and_then(Value::as_str).unwrap_or("");
            pending_tool_outputs.push(format!("[Tool result ({id})]\n{content}"));
            continue;
        }
        if !pending_tool_outputs.is_empty() {
            out.push(json!({
                "role": "user",
                "content": pending_tool_outputs.join("\n\n"),
            }));
            pending_tool_outputs.clear();
        }
        if role == "assistant" && m.get("tool_calls").is_some() {
            let txt = m
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Requested workspace tool inspection.");
            out.push(json!({
                "role": "assistant",
                "content": txt,
            }));
        } else {
            out.push(m.clone());
        }
    }
    if !pending_tool_outputs.is_empty() {
        out.push(json!({
            "role": "user",
            "content": pending_tool_outputs.join("\n\n"),
        }));
    }
    out
}

struct MorseStreamUiContext<'a> {
    model_name: &'a str,
    /// Of the rounds before this one.
    trail: &'a [String],
    on_progress: Option<MorseProgressCallback<'a>>,
}

fn strip_live_dsml_preview(raw: &str) -> String {
    let (mut cleaned, _) = extract_inline_tool_calls(raw, 0);
    if let Some(last_lt) = cleaned.rfind('<') {
        let tail = cleaned[last_lt..].to_ascii_lowercase();
        let compact_tail: String = tail.chars().filter(|c| !c.is_whitespace()).collect();
        if compact_tail.starts_with("<|dsml")
            || compact_tail.starts_with("<｜dsml")
            || compact_tail.starts_with("</|dsml")
            || compact_tail.starts_with("</｜dsml")
            || compact_tail.starts_with("<tool_call")
        {
            cleaned.truncate(last_lt);
        }
    }
    cleaned.trim().to_string()
}

fn emit_live_stream_draft(ctx: &MorseStreamUiContext<'_>, acc_reasoning: &str, acc_content: &str) {
    let Some(cb) = ctx.on_progress else {
        return;
    };
    let (inline_thinks, body_no_think) = split_think_blocks(acc_content);
    let visible = strip_live_dsml_preview(&body_no_think);
    let mut trail: Vec<String> = ctx.trail.to_vec();
    if !acc_reasoning.trim().is_empty() {
        trail.push(redact_sensitive_text(acc_reasoning.trim()));
    }
    for t in inline_thinks {
        if !t.trim().is_empty() {
            trail.push(redact_sensitive_text(t.trim()));
        }
    }
    let detail = if !visible.is_empty() {
        format!("{} writing…", ctx.model_name)
    } else if trail.iter().any(|part| !part.starts_with("• ")) {
        format!("{} thinking…", ctx.model_name)
    } else {
        format!("Working with {}…", ctx.model_name)
    };
    let draft = attach_thought_header(&visible, &trail);
    if !draft.trim().is_empty() {
        cb(MorseLiveProgress::Draft {
            draft_markdown: redact_sensitive_text(&draft),
            detail,
        });
    } else {
        cb(MorseLiveProgress::Stage {
            phase: "thinking".to_string(),
            detail,
        });
    }
}

async fn read_morse_completion_response(
    resp: reqwest::Response,
    stream_ctx: Option<&MorseStreamUiContext<'_>>,
) -> Result<Value> {
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if !is_sse {
        return tokio::time::timeout(MORSE_FIRST_BYTE_TIMEOUT, resp.json::<Value>())
            .await
            .context("Morse API timed out while reading JSON completion")?
            .context("Unreadable JSON response from Morse API");
    }

    let mut stream = resp.bytes_stream();
    let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut acc_content = String::new();
    let mut acc_reasoning = String::new();
    let mut acc_tools: Vec<(String, String, String)> = Vec::new();
    let mut full_msg_override: Option<Value> = None;
    let mut usage = Value::Null;
    let mut last_emit = Instant::now()
        .checked_sub(Duration::from_millis(200))
        .unwrap_or_else(Instant::now);
    let mut got_any_chunk = false;
    let before = stream_ctx.map_or(0, |ctx| ctx.trail.iter().map(String::len).sum::<usize>());

    loop {
        let wait_limit = if got_any_chunk {
            MORSE_STREAM_IDLE_TIMEOUT
        } else {
            MORSE_FIRST_BYTE_TIMEOUT
        };
        let next_item = tokio::time::timeout(wait_limit, stream.next())
            .await
            .context("Morse stream stalled without sending tokens")?;
        let Some(chunk_res) = next_item else {
            break;
        };
        let bytes = chunk_res.context("Morse SSE stream connection interrupted")?;
        got_any_chunk = true;
        line_buf.extend_from_slice(&bytes);

        let mut done = false;
        while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
            let raw_line: Vec<u8> = line_buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&raw_line);
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(':') {
                continue;
            }
            let Some(data_str) = trimmed.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data_str == "[DONE]" {
                done = true;
                break;
            }
            let Ok(chunk_val) = serde_json::from_str::<Value>(data_str) else {
                continue;
            };
            // The chunk with the token counts comes last and has no choices.
            if let Some(counts) = chunk_val.get("usage").filter(|u| u.is_object()) {
                usage = counts.clone();
            }
            let Some(choice) = chunk_val
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            else {
                continue;
            };
            if let Some(full_msg) = choice.get("message").filter(|v| v.is_object()) {
                full_msg_override = Some(full_msg.clone());
                continue;
            }
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(rc) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
            {
                acc_reasoning.push_str(rc);
            }
            if let Some(c) = delta.get("content").and_then(Value::as_str) {
                acc_content.push_str(c);
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if idx >= 64 {
                        continue;
                    }
                    if acc_tools.len() <= idx {
                        acc_tools.resize_with(idx + 1, Default::default);
                    }
                    let slot = &mut acc_tools[idx];
                    if let Some(id) = tc
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        slot.0 = id.to_string();
                    }
                    if let Some(fn_obj) = tc.get("function") {
                        if let Some(n) = fn_obj
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            slot.1.push_str(n);
                        }
                        if let Some(a) = fn_obj.get("arguments").and_then(Value::as_str) {
                            slot.2.push_str(a);
                        }
                    }
                }
            }
        }

        if let Some(ctx) = stream_ctx {
            // Every draft carries the whole text, so a long one is shown less often than a short one.
            let length = before + acc_reasoning.len() + acc_content.len();
            if last_emit.elapsed() >= Duration::from_millis(120 + length as u64 / 500) {
                emit_live_stream_draft(ctx, &acc_reasoning, &acc_content);
                last_emit = Instant::now();
            }
        }
        if done {
            break;
        }
    }

    if let Some(ctx) = stream_ctx {
        emit_live_stream_draft(ctx, &acc_reasoning, &acc_content);
    }

    if let Some(msg) = full_msg_override {
        return Ok(json!({ "choices": [{ "message": msg }], "usage": usage }));
    }

    let tool_calls_json: Vec<Value> = acc_tools
        .into_iter()
        .enumerate()
        .filter(|(_, (_, name, _))| !name.is_empty())
        .map(|(i, (id, name, args))| {
            json!({
                "id": if id.is_empty() { format!("call_stream_{i}") } else { id },
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": if args.trim().is_empty() { "{}".to_string() } else { args },
                }
            })
        })
        .collect();

    let mut msg_obj = json!({
        "role": "assistant",
        "content": if acc_content.is_empty() { Value::Null } else { Value::String(acc_content) },
    });
    if !acc_reasoning.trim().is_empty() {
        msg_obj["reasoning_content"] = Value::String(acc_reasoning);
    }
    if !tool_calls_json.is_empty() {
        msg_obj["tool_calls"] = Value::Array(tool_calls_json);
    }
    Ok(json!({ "choices": [{ "message": msg_obj }], "usage": usage }))
}

/// `answer_only` still sends the tools, to keep the prompt cached, but asks for a text answer.
#[allow(clippy::too_many_arguments)]
async fn send_morse_chat_with_fallback(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    model_id: &str,
    messages: &[Value],
    tools: Option<&[Value]>,
    allow_tools_out: &mut bool,
    effort_out: &mut Option<String>,
    max_tokens: Option<u32>,
    stream_ctx: Option<&MorseStreamUiContext<'_>>,
    answer_only: bool,
) -> Result<Value> {
    const MAX_ATTEMPTS: usize = 7;
    let url = format!("{base}/chat/completions");
    let known_caps = load_model_wire_caps(base, model_id);
    let mut caps = known_caps;
    let mut guessed_usage = false;
    let mut tried_usage = false;
    let mut cur_tools = if caps.allow_tools { tools } else { None };
    if !caps.allow_tools {
        *allow_tools_out = false;
    }
    let mut cur_effort = if caps.allow_effort {
        effort_out.clone()
    } else {
        *effort_out = None;
        None
    };
    let mut flatten_msgs = caps.flatten_tools;
    let use_stream = stream_ctx.is_some();
    let mut transient_retried = false;

    for attempt in 0..MAX_ATTEMPTS {
        let send_msgs: std::borrow::Cow<'_, [Value]> = if flatten_msgs {
            std::borrow::Cow::Owned(flatten_tool_messages(messages))
        } else {
            std::borrow::Cow::Borrowed(messages)
        };
        let mut payload = json!({
            "model": model_id,
            "messages": send_msgs,
        });
        if use_stream {
            payload["stream"] = Value::Bool(true);
            if caps.stream_usage {
                payload["stream_options"] = json!({ "include_usage": true });
            }
        }
        if let Some(mt) = max_tokens {
            payload["max_tokens"] = Value::from(mt);
        }
        if let Some(t) = cur_tools {
            if !t.is_empty() {
                payload["tools"] = Value::from(t);
                payload["tool_choice"] = Value::from(if answer_only { "none" } else { "auto" });
            }
        }
        if let Some(eff) = cur_effort.as_deref() {
            payload["reasoning_effort"] = Value::from(eff);
        }

        let send_res = tokio::time::timeout(
            MORSE_FIRST_BYTE_TIMEOUT,
            client.post(&url).bearer_auth(api_key).json(&payload).send(),
        )
        .await;

        let resp = match send_res {
            Ok(Ok(r)) => r,
            Ok(Err(err)) if !transient_retried => {
                transient_retried = true;
                tokio::time::sleep(Duration::from_millis(400)).await;
                let _ = err;
                continue;
            }
            Err(_) if !transient_retried => {
                transient_retried = true;
                if let Some(ctx) = stream_ctx {
                    if let Some(cb) = ctx.on_progress {
                        cb(MorseLiveProgress::Stage {
                            phase: "writing".to_string(),
                            detail: format!("{} stalled — retrying fast connection…", ctx.model_name),
                        });
                    }
                }
                continue;
            }
            Ok(Err(err)) => return Err(err).context("Could not connect to Morse Inference API"),
            Err(_) => anyhow::bail!(
                "Morse Inference API did not respond within {}s. Try sending again or switching to a Flash model.",
                MORSE_FIRST_BYTE_TIMEOUT.as_secs()
            ),
        };

        let status = resp.status();
        if status.is_success() {
            match read_morse_completion_response(resp, stream_ctx).await {
                Ok(val) => {
                    if answer_only {
                        // A refused `tool_choice: "none"` says nothing about tools in general.
                        caps.allow_tools = known_caps.allow_tools;
                        caps.flatten_tools = known_caps.flatten_tools;
                    }
                    save_model_wire_caps(base, model_id, caps);
                    return Ok(val);
                }
                Err(err) if !transient_retried => {
                    transient_retried = true;
                    let _ = err;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        if matches!(status.as_u16(), 502..=504) && !transient_retried {
            transient_retried = true;
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = resp.text().await.unwrap_or_default();

        // What is dropped here is only remembered (above) once a request without it succeeded, so
        // a 400 with another cause does not turn tools off for good.
        // Automatically adapt and remember if this model refuses `tools`, `reasoning_effort`, or `role: "tool"`.
        let retry_left = attempt + 1 < MAX_ATTEMPTS;
        let lower = body.to_ascii_lowercase();
        let names_usage = lower.contains("stream_options") || lower.contains("include_usage");
        if matches!(status.as_u16(), 400 | 422)
            && retry_left
            && names_usage
            && use_stream
            && caps.stream_usage
        {
            caps.stream_usage = false;
            continue;
        }
        if status.as_u16() == 400 && retry_left {
            if guessed_usage {
                // Leaving it out (below) did not help, so it was not the reason.
                caps.stream_usage = true;
                guessed_usage = false;
            }
            let mentions_tools = lower.contains("tool");
            let mentions_effort = lower.contains("reasoning") || lower.contains("effort");
            if mentions_tools && cur_tools.is_some() {
                cur_tools = None;
                *allow_tools_out = false;
                caps.allow_tools = false;
                continue;
            }
            if mentions_effort && cur_effort.is_some() {
                cur_effort = None;
                *effort_out = None;
                caps.allow_effort = false;
                continue;
            }
            // No reason given: first give up what the answer does not depend on.
            if !mentions_tools
                && !mentions_effort
                && use_stream
                && caps.stream_usage
                && !tried_usage
            {
                caps.stream_usage = false;
                guessed_usage = true;
                tried_usage = true;
                continue;
            }
            let has_tool_roles = messages.iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("tool")
                    || m.get("tool_calls").is_some()
            });
            if !flatten_msgs && has_tool_roles {
                flatten_msgs = true;
                cur_tools = None;
                *allow_tools_out = false;
                caps.allow_tools = false;
                caps.flatten_tools = true;
                continue;
            }
            if cur_tools.is_some() || cur_effort.is_some() {
                cur_tools = None;
                cur_effort = None;
                *allow_tools_out = false;
                *effort_out = None;
                caps.allow_tools = false;
                caps.allow_effort = false;
                continue;
            }
        }

        return Err(format_morse_http_failure(
            status,
            retry_after.as_deref(),
            &body,
        ));
    }

    anyhow::bail!("Morse chat completion failed after parameter negotiation")
}

/// One persisted message turn in `<home>/.mirk/morse_sessions/<thread_id>.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MorsePersistedTurn {
    pub message_id: String,
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched_files: Vec<String>,
}

/// Directory holding durable local transcripts of Morse Private API conversations.
pub fn morse_sessions_dir(home: &Path) -> PathBuf {
    home.join(".mirk").join("morse_sessions")
}

fn sanitize_session_filename(thread_id: &str) -> Option<String> {
    let clean: String = thread_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(128)
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        None
    } else {
        Some(clean)
    }
}

/// Atomically persists a Morse conversation transcript to `<home>/.mirk/morse_sessions/<thread_id>.jsonl`
/// (`0600` permissions on Unix, secrets redacted) so Morse's stateless Zero-Data-Retention API
/// chats are permanently backed up locally on disk.
pub fn persist_morse_session_jsonl(
    home: &Path,
    thread_id: &str,
    folder: &str,
    working_dir: Option<&str>,
    title: &str,
    turns: &[MorsePersistedTurn],
) -> Result<PathBuf> {
    let Some(stem) = sanitize_session_filename(thread_id) else {
        anyhow::bail!("invalid thread id for Morse session persistence");
    };
    let dir = morse_sessions_dir(home);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }

    let mut lines: Vec<String> = Vec::with_capacity(turns.len() + 1);
    lines.push(
        json!({
            "type": "meta",
            "thread_id": stem,
            "external_session_id": format!("morse:{stem}"),
            "folder": folder,
            "working_dir": working_dir,
            "title": redact_sensitive_text(title),
        })
        .to_string(),
    );
    for t in turns {
        if t.role != "user" && t.role != "assistant" {
            continue;
        }
        lines.push(
            json!({
                "type": "turn",
                "key": t.message_id,
                "role": t.role,
                "content": redact_sensitive_text(&t.content),
                "model_name": t.model_name,
                "created_at": t.created_at,
                "touched_files": t.touched_files,
            })
            .to_string(),
        );
    }

    let target = dir.join(format!("{stem}.jsonl"));
    let body = format!("{}\n", lines.join("\n"));
    write_private_credentials_file(&target, &body)?;
    Ok(target)
}

/// Removes a single Morse transcript file when the user explicitly deletes that chat thread.
pub fn delete_morse_session_jsonl(home: &Path, thread_id: &str) {
    if let Some(stem) = sanitize_session_filename(thread_id) {
        let path = morse_sessions_dir(home).join(format!("{stem}.jsonl"));
        let _ = std::fs::remove_file(path);
    }
}

/// Parses `<home>/.mirk/morse_sessions/*.jsonl` into [`ImportedAgentSession`] records so Morse
/// chat history appears in History sources and can be restored automatically if `mirk.db` is reset.
pub fn parse_morse_sessions_dir(dir: &Path, max_files: usize) -> Vec<ImportedAgentSession> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .map(|p| {
            let mtime = p
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            (p, mtime)
        })
        .collect();
    files.sort_by_key(|b| std::cmp::Reverse(b.1));
    files.truncate(max_files);

    let mut out = Vec::new();
    for (file, _) in files {
        if let Some(sess) = parse_single_morse_jsonl(&file) {
            out.push(sess);
        }
    }
    out
}

fn parse_single_morse_jsonl(path: &Path) -> Option<ImportedAgentSession> {
    let raw = std::fs::read_to_string(path).ok()?;
    let fallback_stem = path.file_stem()?.to_str()?.to_string();
    let mut external_id = format!("morse:{fallback_stem}");
    let mut folder = "morse-workspace".to_string();
    let mut working_dir: Option<String> = None;
    let mut title = String::new();
    let mut touched_files: Vec<String> = Vec::new();
    let mut turns: Vec<ImportedTurn> = Vec::new();
    let mut bad_lines = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            bad_lines += 1;
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("meta") => {
                if let Some(ext) = v.get("external_session_id").and_then(Value::as_str) {
                    if !ext.trim().is_empty() {
                        external_id = ext.trim().to_string();
                    }
                }
                if let Some(f) = v.get("folder").and_then(Value::as_str) {
                    if !f.trim().is_empty() {
                        folder = f.trim().to_string();
                    }
                }
                working_dir = v
                    .get("working_dir")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(t) = v.get("title").and_then(Value::as_str) {
                    title = t.trim().to_string();
                }
            }
            Some("turn") => {
                let role = v
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("user")
                    .to_string();
                let content = v
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if content.trim().is_empty() {
                    continue;
                }
                if title.is_empty() && role == "user" {
                    title = content
                        .chars()
                        .take(42)
                        .collect::<String>()
                        .trim()
                        .to_string();
                }
                let model_hint = v
                    .get("model_name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let timestamp = v
                    .get("created_at")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let key = v.get("key").and_then(Value::as_str).map(str::to_string);
                if let Some(arr) = v.get("touched_files").and_then(Value::as_array) {
                    for f in arr.iter().filter_map(Value::as_str) {
                        if !touched_files.iter().any(|x| x == f) {
                            touched_files.push(f.to_string());
                        }
                    }
                }
                turns.push(ImportedTurn {
                    role,
                    content: redact_sensitive_text(&content),
                    model_hint,
                    tool_actions: Vec::new(),
                    timestamp,
                    key,
                });
            }
            _ => {}
        }
    }

    if turns.is_empty() {
        return None;
    }
    if title.is_empty() {
        title = "Morse chat".to_string();
    }

    Some(ImportedAgentSession {
        source: ExternalAgentSource::MorseApi,
        external_session_id: external_id,
        folder,
        working_dir,
        title,
        resume_cmd: None,
        subagent_count: 0,
        touched_files,
        turns,
        transcript_path: path.to_string_lossy().into_owned(),
        bad_lines,
        remote: false,
        remote_ids: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_discovery::{ModelSource, RunnableVia};
    use axum::{
        extract::State,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use mirk_core::file_changes::FileKind;
    use std::sync::{Arc, Mutex};

    fn dummy_morse_spec(api_id: &str) -> ProviderModelSpec {
        ProviderModelSpec {
            slug: "morse-deepseek-v4-1-flash-1017-abliterated".to_string(),
            api_model_id: api_id.to_string(),
            name: "DeepSeek V4.1 Flash 1017 Abliterated".to_string(),
            provider_id: ProviderId::MorseApi,
            company: "Morse".to_string(),
            overall_score: Some(89.5),
            coding_score: Some(90.0),
            reasoning_score: Some(88.0),
            context_window_tokens: 1_000_000,
            supports_effort: true,
            source: ModelSource::Live,
            runnable_via: RunnableVia::Both,
            benchlm_match: None,
            deprecated: false,
            snapshot: false,
            stale: false,
            effort_levels: vec!["low".into(), "high".into(), "max".into()],
            description: Some("Uncensored · Abliterated".into()),
            more_models: false,
            restricted: false,
            restriction_reason: None,
            supplemental: false,
        }
    }

    #[test]
    fn credentials_vault_roundtrips_and_never_exposes_secret_in_debug() {
        let dir = std::env::temp_dir().join(format!("mirk-morse-vault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = "sk_morse_TestKey1234567890abcdef";
        save_provider_api_key(&dir, ProviderId::MorseApi, secret, None).unwrap();

        let loaded = load_stored_credentials(&dir);
        assert_eq!(loaded.morse_api_key.as_deref(), Some(secret));
        assert!(!format!("{loaded:?}").contains(secret));
        assert_eq!(masked_key_prefix(secret), "sk_morse_Test…");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(credentials_vault_path(&dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        clear_provider_api_key(&dir, ProviderId::MorseApi).unwrap();
        assert!(load_stored_credentials(&dir).morse_api_key.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_sandbox_blocks_traversal_outside_root() {
        let dir = std::env::temp_dir().join(format!("mirk-morse-sbx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(resolve_workspace_path(&dir, "src/lib.rs").is_ok());
        assert!(resolve_workspace_path(&dir, "../outside.txt").is_err());
        assert!(resolve_workspace_path(&dir, "/etc/passwd").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hidden_secrets_are_never_written_over_real_ones() {
        let dir = std::env::temp_dir().join(format!("mirk-redact-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = "{\n  \"password\": \"Enter your password\",\n  \"title\": \"Login\"\n}\n";
        std::fs::write(dir.join("en.json"), real).unwrap();
        let mut tracker = WorkspaceEditTracker::default();
        let write = json!({
            "path": "en.json",
            "content": "{\n  \"password\": [REDACTED_SECRET],\n  \"title\": \"Sign in\"\n}\n"
        });
        let res = execute_workspace_tool(&dir, "write_file", &write, &mut tracker, None).await;
        assert_eq!(res["ok"], false);
        assert_eq!(std::fs::read_to_string(dir.join("en.json")).unwrap(), real);

        // The other lines can still be edited.
        let edit = json!({ "path": "en.json", "old_text": "\"Login\"", "new_text": "\"Sign in\"" });
        let res = execute_workspace_tool(&dir, "edit_file", &edit, &mut tracker, None).await;
        assert_eq!(res["ok"], true, "{res}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ask_first_lets_morse_read_but_not_change_anything() {
        let dir = std::env::temp_dir().join(format!("mirk-askfirst-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        let mut tracker = WorkspaceEditTracker {
            read_only: true,
            plans: true,
            ..Default::default()
        };
        // The steps of a plan are no open work of the chat.
        let steps = json!({ "steps": ["Drop the table"] });
        let result = execute_workspace_tool(&dir, "plan_tasks", &steps, &mut tracker, None).await;
        assert!(result["error"].as_str().unwrap().contains("in your answer"));
        assert!(tracker.tasks.is_empty());
        for (tool, args) in [
            ("write_file", json!({ "path": "a.txt", "content": "x" })),
            ("delete_file", json!({ "path": "a.txt" })),
            ("run_command", json!({ "command": "echo x > b.txt" })),
        ] {
            let res = execute_workspace_tool(&dir, tool, &args, &mut tracker, None).await;
            assert_eq!(res["ok"], false, "{tool}");
        }
        let args = json!({ "path": "a.txt" });
        let res = execute_workspace_tool(&dir, "read_file", &args, &mut tracker, None).await;
        assert_eq!(res["ok"], true);
        assert!(!dir.join("b.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "hello\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_running_answer_grows_only_at_its_end() {
        let trail = [
            "I read it first.",
            "• read_file(a.rs)",
            "• read_file(b.rs)",
            "Now I know.",
            "• edit_file(a.rs)",
        ]
        .map(String::from);
        let whole = attach_thought_header("Done.", &trail);
        let thoughts = "I read it first.\n\n• read_file(a.rs)\n• read_file(b.rs)\n\nNow I know.\n\n• edit_file(a.rs)";
        assert_eq!(whole, format!("<think>\n{thoughts}\n</think>\n\nDone."));
        for rounds in 1..trail.len() {
            let before = attach_thought_header("", &trail[..rounds]);
            let before = before.trim_end().trim_end_matches("</think>").trim_end();
            assert!(whole.starts_with(before), "{before}");
        }
        assert_eq!(attach_thought_header("Done.", &[]), "Done.");
    }

    #[tokio::test]
    async fn after_a_command_morse_may_have_changed_more() {
        let dir = std::env::temp_dir().join(format!("mirk-more-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut tracker = WorkspaceEditTracker::default();
        let write = json!({ "path": "a.txt", "content": "hello\n" });
        execute_workspace_tool(&dir, "write_file", &write, &mut tracker, None).await;
        let end = |tracker: &WorkspaceEditTracker| {
            finalize_answer_with_save_audit("Done.", &[], tracker, false, &MorseUsage::default())
        };
        let done = end(&tracker);
        assert_eq!(
            (done.verified_diff.is_some(), done.ran_command),
            (true, false)
        );
        let command = json!({ "command": "echo hi" });
        execute_workspace_tool(&dir, "run_command", &command, &mut tracker, None).await;
        assert!(end(&tracker).ran_command);
        // What it deletes is gone, not empty; what it made itself was never there.
        std::fs::write(dir.join("old.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("old.png"), b"\x89PNG\0\0").unwrap();
        for path in ["old.txt", "old.png", "a.txt"] {
            let args = json!({ "path": path });
            execute_workspace_tool(&dir, "delete_file", &args, &mut tracker, None).await;
        }
        let done = end(&tracker);
        assert_eq!(done.content, "Done.");
        let files = done.verified_diff.unwrap().files.into_iter();
        let files: Vec<_> = files
            .map(|file| (file.path, file.kind, file.deletions))
            .collect();
        let expected = [
            ("old.txt".to_string(), FileKind::Deleted, 2),
            ("old.png".to_string(), FileKind::Deleted, 0),
        ];
        assert_eq!(files, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn morse_tells_its_steps() {
        let dir = std::env::temp_dir().join(format!("mirk-steps-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        let told = Mutex::new(Vec::new());
        let tell = |news: MorseLiveProgress| {
            if let MorseLiveProgress::Step(news) = news {
                told.lock().unwrap().push(news);
            }
        };
        let mut tracker = WorkspaceEditTracker::default();
        for (is_read_only, tool, args) in [
            (false, "run_command", json!({ "command": "echo hi" })),
            (
                false,
                "edit_file",
                json!({ "path": "./a.txt", "old_text": "nowhere", "new_text": "x" }),
            ),
            (false, "plan_tasks", json!({ "steps": ["One"] })),
            (true, "delete_file", json!({ "path": "a.txt" })),
            (true, "list_dir", json!({})),
        ] {
            tracker.read_only = is_read_only;
            run_tool(&dir, tool, &args, &mut tracker, Some(&tell)).await;
        }
        let told = told.into_inner().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let begins = told.iter().filter_map(|news| news.what.as_ref());
        let begins: Vec<_> = begins
            .map(|what| (what.kind, what.title.as_str(), what.path.as_deref()))
            .collect();
        let expected = [
            (StepKind::Command, "echo hi", None),
            (StepKind::Edit, "a.txt", Some("a.txt")),
            (StepKind::Delete, "a.txt", Some("a.txt")),
            (StepKind::Read, ".", None),
        ];
        assert_eq!(begins, expected);
        let ends: Vec<_> = told.iter().filter(|news| news.what.is_none()).collect();
        let states: Vec<_> = ends
            .iter()
            .map(|news| (news.state, news.exit_code))
            .collect();
        let expected = [
            (StepState::Done, Some(0)),
            (StepState::Failed, None),
            (StepState::Refused, None),
            (StepState::Done, None),
        ];
        assert_eq!(states, expected);
        assert_eq!(ends[0].output.as_deref(), Some("hi"));
        assert!(ends[1].output.is_some() && ends[2].output.is_none());
    }

    #[test]
    fn quoted_lines_do_not_ask_for_an_edit() {
        assert!(prompt_requests_file_edit("> do not edit\nFix this line."));
        assert!(!prompt_requests_file_edit("> fix me\nWhy is it so?"));
        let comment = |place: &str, text: &str| {
            let head = mirk_core::COMMENTS_HEAD;
            format!("{head}\n\n1. {place}, line 3\n> x\n{text}")
        };
        let why = comment("src/update.rs", "Why is it so?");
        assert!(!prompt_requests_file_edit(&why));
        let with_context = format!("Update the docs.\n[USER REQUEST]\n{why}");
        assert!(!prompt_requests_file_edit(&with_context));
        let fix = comment("docs/read-only.md", "Fix this.");
        assert!(prompt_requests_file_edit(&fix));
    }

    /// Used to fill the pipe, hang until the time limit and return nothing.
    #[tokio::test]
    async fn a_command_with_a_lot_of_output_finishes() {
        let dir = std::env::temp_dir().join(format!("mirk-output-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let command = if cfg!(windows) {
            "'şğ → ok'; ('line of output number 123456 ' * 20000)"
        } else {
            "echo 'şğ → ok'; for i in $(seq 20000); do echo line of output number $i; done"
        };
        let args = json!({ "command": command });
        let mut tracker = WorkspaceEditTracker::default();
        let run = execute_workspace_tool(&dir, "run_command", &args, &mut tracker, None);
        let res = tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .expect("the command must not hang");
        assert_eq!(res["ok"], true, "{res}");
        let out = res["stdout"].as_str().unwrap();
        assert!(out.starts_with("şğ → ok"), "{}", &out[..40.min(out.len())]);
        assert!(out.chars().count() < 13_000, "{}", out.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn morse_agent_executes_workspace_tool_calls_and_edits_files() {
        let dir = std::env::temp_dir().join(format!("mirk-morse-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.py"), "def greet():\n    return 'old'\n").unwrap();

        let recorded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);

        let app = Router::new()
            .route(
                "/v1/key",
                get(|| async {
                    Json(json!({
                        "object": "key",
                        "prefix": "sk_morse_4fQx9Lb2",
                        "status": "active",
                        "account": { "balance_micros": 12_500_000 }
                    }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |State(calls): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    let mut guard = calls.lock().unwrap();
                    guard.push(body.clone());
                    let step = guard.len();
                    drop(guard);
                    if step == 1 {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "reasoning_content": "Let me edit hello.py first.",
                                        "tool_calls": [{
                                            "id": "call_edit_1",
                                            "type": "function",
                                            "function": {
                                                "name": "edit_file",
                                                "arguments": "{\"path\":\"hello.py\",\"old_text\":\"'old'\",\"new_text\":\"'morse-updated'\"}"
                                            }
                                        }]
                                    }
                                }]
                            })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": "Updated `hello.py` to return `'morse-updated'`."
                                    }
                                }]
                            })),
                        )
                    }
                }),
            )
            .with_state(rec_clone);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}/v1");
        let ver = verify_morse_api_key(&base, "sk_morse_4fQx1234567890abcdef")
            .await
            .unwrap();
        assert_eq!(ver.balance_micros, Some(12_500_000));

        let spec = dummy_morse_spec("deepseek/deepseek-v4.1-flash-1017-abliterated");
        let reply = execute_morse_agent_turn(
            &base,
            "sk_morse_4fQx1234567890abcdef",
            &spec,
            "High",
            &dir,
            &[],
            "Update greet() in hello.py",
        )
        .await
        .unwrap();

        assert!(reply.contains("morse-updated"));
        let edited = std::fs::read_to_string(dir.join("hello.py")).unwrap();
        assert!(edited.contains("'morse-updated'"));

        // Verify reasoning_content was replayed on the assistant tool-call message
        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let second_msgs = calls[1]["messages"].as_array().unwrap();
        assert!(second_msgs.iter().any(|m| {
            m.get("role").and_then(Value::as_str) == Some("assistant")
                && m.get("reasoning_content").and_then(Value::as_str)
                    == Some("Let me edit hello.py first.")
        }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn parses_and_executes_inline_deepseek_dsml_and_crlf_edits() {
        let dir = std::env::temp_dir().join(format!("mirk-dsml-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("notlar")).unwrap();
        std::fs::write(
            dir.join("notlar/08-secp256k1.md"),
            "# secp256k1\r\nEski içerik satırı\r\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("notlar/11-ecdsa-imza.md"),
            "# ECDSA İmza\r\nTaslak metin\r\n",
        )
        .unwrap();

        let step_counter = Arc::new(Mutex::new(0usize));
        let sc_clone = Arc::clone(&step_counter);

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(move |State(cnt): State<Arc<Mutex<usize>>>, Json(_body): Json<Value>| async move {
                    let mut g = cnt.lock().unwrap();
                    *g += 1;
                    let step = *g;
                    drop(g);
                    let content = match step {
                        1 => {
                            "< | DSML | calls>\n\
                             < | DSML | invoke name=\"read_file\">\n\
                             < | DSML | parameter name=\"path\" string=\"true\">notlar/08-secp256k1.md</ | DSML | parameter>\n\
                             </ | DSML | invoke>\n\
                             < | DSML | invoke name=\"read_file\">\n\
                             < | DSML | parameter name=\"path\" string=\"true\">notlar/11-ecdsa-imza.md</ | DSML | parameter>\n\
                             </ | DSML | invoke>\n\
                             </ | DSML | calls>"
                        }
                        2 => {
                            "<｜DSML｜function_calls>\n\
                             <｜DSML｜invoke name=\"edit_file\">\n\
                             <｜DSML｜parameter name=\"path\" string=\"true\">notlar/08-secp256k1.md</｜DSML｜parameter>\n\
                             <｜DSML｜parameter name=\"old_text\" string=\"true\">Eski içerik satırı</｜DSML｜parameter>\n\
                             <｜DSML｜parameter name=\"new_text\" string=\"true\">Düzeltilmiş secp256k1 eğri denklemi: y^2 = x^3 + 7</｜DSML｜parameter>\n\
                             </｜DSML｜invoke>\n\
                             </｜DSML｜function_calls>"
                        }
                        _ => "İki dosya okundu ve `notlar/08-secp256k1.md` içeriği güncellendi.",
                    };
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": content
                                }
                            }]
                        })),
                    )
                }),
            )
            .with_state(sc_clone);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}/v1");
        let spec = dummy_morse_spec("deepseek/deepseek-v4.1-flash-1017-abliterated");
        let reply = execute_morse_agent_turn(
            &base,
            "sk_morse_4fQx1234567890abcdef",
            &spec,
            "Max",
            &dir,
            &[],
            "notlar klasöründeki dosyaları oku ve düzelt",
        )
        .await
        .unwrap();

        assert!(!reply.contains("DSML"));
        assert!(reply.contains("08-secp256k1.md"));
        let disk = std::fs::read_to_string(dir.join("notlar/08-secp256k1.md")).unwrap();
        assert!(disk.contains("y^2 = x^3 + 7"));
        assert!(disk.contains("\r\n"), "Windows CRLF line endings preserved");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compacts_long_history_and_streams_sse_deltas_live() {
        use axum::{http::header, response::IntoResponse, routing::post, Router};

        let mut long_hist = Vec::new();
        for i in 1..=12 {
            long_hist.push((
                "user".to_string(),
                format!("Inspect src/config.rs and src/net.rs step {i}"),
            ));
            long_hist.push((
                "assistant".to_string(),
                format!(
                    "<think>long internal trace {i}</think>\n\nReviewed `src/config.rs` and `src/net.rs`: {}",
                    "detailed explanation ".repeat(80)
                ),
            ));
        }
        // Under the limit nothing is left out; only the thinking is.
        let short = history_for_request(&long_hist, CACHED_REPEATS);
        assert!(short.summary_capsule.is_none());
        assert_eq!(short.recent_messages.len(), 24);
        assert!(!short.recent_messages[1].1.contains("long internal trace"));

        let longer = vec![long_hist.clone(); 4].concat();
        note_cache_discount(
            "test/full-price",
            &json!({ "tiers": [{ "price": { "prompt_micros_per_mtok": 100,
                                           "cached_prompt_micros_per_mtok": 100 } }] }),
        );
        let small = history_for_request(&longer, repeat_limits("test/full-price"));
        let sent: usize = small.recent_messages.iter().map(|(_, t)| t.len()).sum();
        assert!(sent <= FULL_PRICE_REPEATS.history_high, "{sent}");
        let compacted = history_for_request(&longer, repeat_limits("test/unknown"));
        let kept: usize = compacted.recent_messages.iter().map(|(_, c)| c.len()).sum();
        assert!(kept <= HISTORY_HIGH_WATER, "{kept}");
        assert!(compacted.recent_messages.len() >= 6);
        assert_eq!(compacted.recent_messages[0].0, "user");
        assert_eq!(
            compacted.compacted_turn_count + compacted.recent_messages.len(),
            96
        );
        assert!(compacted.saved_pct >= 50);
        let summary = compacted.summary_capsule.unwrap();
        assert!(summary.contains("src/config.rs"));
        assert!(!summary.contains("long internal trace"));

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async move {
                let sse_body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Analyzing config.rs... \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Fast \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"streamed reply!\"}}]}\n\n",
                    "data: [DONE]\n\n"
                );
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    sse_body,
                )
                    .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!("mirk-sse-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let drafts: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let drafts_clone = std::sync::Arc::clone(&drafts);
        let cb = move |ev: MorseLiveProgress| {
            if let MorseLiveProgress::Draft { draft_markdown, .. } = ev {
                drafts_clone.lock().unwrap().push(draft_markdown);
            }
        };

        let base = format!("http://{addr}/v1");
        let spec = dummy_morse_spec("deepseek/deepseek-v4.1-flash-1017-abliterated");
        let reply = execute_morse_agent_turn_streaming(
            &base,
            "sk_morse_4fQx1234567890abcdef",
            &spec,
            "Low",
            &dir,
            &long_hist,
            "Give final summary",
            Some(&cb),
        )
        .await
        .unwrap();

        assert!(reply.contains("Analyzing config.rs..."));
        assert!(reply.contains("Fast streamed reply!"));
        assert!(
            !drafts.lock().unwrap().is_empty(),
            "Live SSE drafts must be emitted during streaming"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn smart_edit_handles_line_numbers_multiline_dsml_and_redundant_root_prefix() {
        let parent = std::env::temp_dir().join(format!("mirk-smart-edit-{}", uuid::Uuid::new_v4()));
        let dir = parent.join("wallet_hunter");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/config.rs"),
            "pub struct Config {\n    pub timeout: u64,\n    pub retries: u32,\n}\n",
        )
        .unwrap();

        let step_counter = Arc::new(Mutex::new(0usize));
        let sc = Arc::clone(&step_counter);
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    move |State(cnt): State<Arc<Mutex<usize>>>, Json(_body): Json<Value>| async move {
                        let mut g = cnt.lock().unwrap();
                        *g += 1;
                        let step = *g;
                        drop(g);
                        let content = if step == 1 {
                            "< | DSML | calls>\n\
                             < | DSML | invoke name=\"edit_file\">\n\
                             < | DSML | parameter name=\"path\" string=\"true\">\nwallet_hunter/src/config.rs\n</ | DSML | parameter>\n\
                             < | DSML | parameter name=\"old_text\" string=\"true\">\n\
2:     pub timeout: u64,\n\
3:     pub retries: u32,\n\
</ | DSML | parameter>\n\
                             < | DSML | parameter name=\"new_text\" string=\"true\">\n\
    pub timeout_ms: u64,\n\
    pub max_retries: u32,\n\
</ | DSML | parameter>\n\
                             </ | DSML | invoke>\n\
                             </ | DSML | calls>"
                        } else {
                            "`src/config.rs` güncellendi ve kaydedildi."
                        };
                        (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{ "message": { "role": "assistant", "content": content } }]
                            })),
                        )
                    },
                ),
            )
            .with_state(sc);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}/v1");
        let spec = dummy_morse_spec("deepseek/deepseek-v4.1-flash-1017-abliterated");
        let outcome = execute_morse_agent_turn_streaming_with_diff(
            &base,
            "sk_morse_4fQx1234567890abcdef",
            &spec,
            "High",
            &dir,
            &[],
            "config.rs içindeki alanları düzelt",
            None,
        )
        .await
        .unwrap();

        let saved = std::fs::read_to_string(dir.join("src/config.rs")).unwrap();
        assert!(saved.contains("pub timeout_ms: u64,"));
        assert!(saved.contains("pub max_retries: u32,"));
        assert!(!saved.contains("2:"));
        assert!(!dir.join("wallet_hunter").exists());

        let diff = outcome
            .verified_diff
            .expect("Non-git folder edit must produce a verified RealGitDiff");
        assert_eq!(diff.file_path, "src/config.rs");
        assert_eq!(diff.additions, 2);
        assert_eq!(diff.deletions, 2);

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn save_verification_gate_catches_premature_fixed_claim_and_saves_to_disk() {
        let dir = std::env::temp_dir().join(format!("mirk-save-gate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.py"), "PORT = 8000\nDEBUG = True\n").unwrap();

        let step_counter = Arc::new(Mutex::new(0usize));
        let sc = Arc::clone(&step_counter);
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    move |State(cnt): State<Arc<Mutex<usize>>>, Json(_body): Json<Value>| async move {
                        let mut g = cnt.lock().unwrap();
                        *g += 1;
                        let step = *g;
                        drop(g);
                        let content = match step {
                            1 => {
                                "< | DSML | calls>\n\
                                 < | DSML | invoke name=\"read_file\">\n\
                                 < | DSML | parameter name=\"path\" string=\"true\">app.py</ | DSML | parameter>\n\
                                 </ | DSML | invoke>\n\
                                 </ | DSML | calls>"
                            }
                            // Premature hallucinated claim without calling edit_file!
                            2 => "Dosyayı okudum ve DEBUG ayarını False olarak düzelttim!",
                            // Caught by Mirk's Save Verification Gate -> actually calls edit_file (with aliases + raw newline in JSON)
                            3 => {
                                "<tool_call>{\"name\":\"edit_file\",\"arguments\":{\"file_path\":\"app.py\",\"old_str\":\"DEBUG = True\",\"new_str\":\"DEBUG = False\"}}</tool_call>"
                            }
                            _ => "`app.py` içinde `DEBUG = False` olarak düzeltildi ve diske kaydedildi.",
                        };
                        (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{ "message": { "role": "assistant", "content": content } }]
                            })),
                        )
                    },
                ),
            )
            .with_state(sc);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}/v1");
        let spec = dummy_morse_spec("deepseek/deepseek-v4.1-flash-1017-abliterated");
        let outcome = execute_morse_agent_turn_streaming_with_diff(
            &base,
            "sk_morse_4fQx1234567890abcdef",
            &spec,
            "High",
            &dir,
            &[],
            "app.py içindeki DEBUG değerini False olarak düzelt",
            None,
        )
        .await
        .unwrap();

        let disk = std::fs::read_to_string(dir.join("app.py")).unwrap();
        assert_eq!(disk, "PORT = 8000\nDEBUG = False\n");
        assert!(outcome.verified_diff.is_some());
        assert_eq!(*step_counter.lock().unwrap(), 4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A local stand-in for the Morse API: keeps every request body and answers with `reply`,
    /// which gets the number of the request (from 0) and its body.
    async fn morse_mock<F>(reply: F) -> (String, Arc<Mutex<Vec<Value>>>)
    where
        F: Fn(usize, &Value) -> axum::response::Response + Send + Sync + 'static,
    {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&bodies);
        let reply = Arc::new(reply);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let (seen, reply) = (Arc::clone(&seen), Arc::clone(&reply));
                async move {
                    let n = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(body.clone());
                        seen.len() - 1
                    };
                    reply(n, &body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/v1"), bodies)
    }

    fn json_message(message: Value) -> axum::response::Response {
        use axum::response::IntoResponse;
        Json(json!({ "choices": [{ "message": message }] })).into_response()
    }

    fn tool_call_message(id: usize, name: &str, args: Value) -> Value {
        json!({
            "role": "assistant",
            "content": null,
            "reasoning_content": format!("Step {id}: I use {name} next."),
            "tool_calls": [{
                "id": format!("call_{id}"),
                "type": "function",
                "function": { "name": name, "arguments": args.to_string() }
            }]
        })
    }

    fn temp_workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mirk-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// What the model reads, in the order a prompt cache sees it: tools, then the messages.
    fn prompt_text(body: &Value) -> String {
        let mut text = body.get("tools").map(Value::to_string).unwrap_or_default();
        for m in body["messages"].as_array().unwrap() {
            text.push_str(&m.to_string());
        }
        text
    }

    /// Bytes sent, and how many of them continue the beginning of an earlier request.
    fn cacheable_bytes(bodies: &[Value]) -> (usize, usize) {
        let texts: Vec<String> = bodies.iter().map(prompt_text).collect();
        let mut total = 0;
        let mut cached = 0;
        for (i, text) in texts.iter().enumerate() {
            total += text.len();
            cached += texts[..i]
                .iter()
                .map(|old| {
                    let same = old.bytes().zip(text.bytes()).take_while(|(a, b)| a == b);
                    same.count()
                })
                .max()
                .unwrap_or(0);
        }
        (total, cached)
    }

    /// A 30-turn coding chat with four tool calls per turn: most of what is sent must continue an
    /// earlier request, because only that is billed at the cached price.
    #[tokio::test]
    async fn most_of_a_long_coding_chat_can_come_from_the_prompt_cache() {
        const TURNS: usize = 30;
        const REQUESTS_PER_TURN: usize = 5;
        let dir = temp_workspace("cache-sim");
        for f in 0..5 {
            let body: String = (0..260)
                .map(|l| format!("    let value_{f}_{l} = compute(value_{f}, {l});\n"))
                .collect();
            std::fs::write(dir.join(format!("part{f}.rs")), body).unwrap();
        }
        let (base, bodies) = morse_mock(|n, _| {
            let (turn, step) = (n / REQUESTS_PER_TURN, n % REQUESTS_PER_TURN);
            let file = format!("part{}.rs", turn % 5);
            let message = match step {
                0 => tool_call_message(n, "search_files", json!({ "query": format!("compute(value_{}", turn % 5) })),
                1 => tool_call_message(n, "read_file", json!({ "path": file })),
                2 => tool_call_message(n, "edit_file", json!({ "path": file, "start_line": turn + 1, "end_line": turn + 1, "new_text": format!("    // edited in turn {turn}") })),
                3 => tool_call_message(n, "update_task", json!({ "step": turn % 6 + 1, "status": "completed" })),
                _ => json!({ "role": "assistant", "content": format!("Turn {turn}: updated `{file}`. {}", "This is what changed and why. ".repeat(50)) }),
            };
            json_message(message)
        })
        .await;
        let spec = dummy_morse_spec("test/cache-sim");
        let mut history: Vec<(String, String)> = Vec::new();
        for turn in 0..TURNS {
            let tasks: Vec<MorseTaskStep> = (0..6)
                .map(|i| MorseTaskStep {
                    id: format!("t{i}"),
                    title: format!("Step number {i}"),
                    status: if i < turn % 6 { "completed" } else { "pending" }.to_string(),
                })
                .collect();
            let prompt = format!(
                "Update part{}.rs, request {turn}. {}",
                turn % 5,
                "Some detail. ".repeat(20)
            );
            let out = execute_morse_agent_turn_streaming_with_tasks(
                &base,
                "sk_morse_test",
                &spec,
                "High",
                &dir,
                &history,
                &prompt,
                &tasks,
                true,
                Access::FullAuto,
                None,
            )
            .await
            .unwrap();
            history.push(("user".to_string(), prompt));
            history.push(("assistant".to_string(), out.content));
        }
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), TURNS * REQUESTS_PER_TURN);
        let (total, cached) = cacheable_bytes(&bodies);
        println!(
            "sent {total} bytes, {cached} of them cacheable, {} new",
            total - cached
        );
        assert!(cached * 100 >= total * 85, "{cached} of {total}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sse(chunks: &[Value]) -> axum::response::Response {
        use axum::{http::header, response::IntoResponse};
        let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        body.push_str("data: [DONE]\n\n");
        ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
    }

    fn refusal(message: &str) -> axum::response::Response {
        use axum::response::IntoResponse;
        let body = json!({ "error": { "message": message } });
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    }

    fn messages_of(body: &Value) -> &[Value] {
        body["messages"].as_array().unwrap()
    }

    /// One turn without a checklist.
    async fn simple_turn(base: &str, model: &str, dir: &Path, prompt: &str) -> MorseTurnOutcome {
        let spec = dummy_morse_spec(model);
        execute_morse_agent_turn_streaming_with_diff(
            base,
            "sk_morse_test",
            &spec,
            "High",
            dir,
            &[],
            prompt,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_turn_only_adds_to_the_conversation() {
        let dir = temp_workspace("append-only");
        let text = "some \"quoted\" line of a source file\n".repeat(600);
        std::fs::write(dir.join("big.rs"), text).unwrap();
        let (base, bodies) = morse_mock(|n, _| match n {
            0..=5 => json_message(tool_call_message(
                n,
                "read_file",
                json!({ "path": "big.rs", "start_line": n * 40 + 1 }),
            )),
            // Nothing visible after the tools: Mirk asks for a final answer.
            6 => json_message(json!({ "role": "assistant", "content": "" })),
            _ => json_message(json!({ "role": "assistant", "content": "All read." })),
        })
        .await;
        let out = simple_turn(&base, "test/append-only", &dir, "Read big.rs").await;
        assert!(out.content.contains("All read."));

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 8);
        for (earlier, later) in bodies.iter().zip(bodies.iter().skip(1)) {
            let (a, b) = (messages_of(earlier), messages_of(later));
            assert!(b.len() > a.len() || a.len() == b.len() && a == b);
            assert_eq!(a, &b[..a.len()], "an earlier message was changed");
            assert_eq!(earlier["tools"], later["tools"]);
            assert_eq!(earlier["model"], later["model"]);
        }
        assert!(bodies[0]["tools"].as_array().unwrap().len() > 5);
        assert_eq!(bodies[6]["tool_choice"], "auto");
        assert_eq!(bodies[7]["tool_choice"], "none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_growing_chat_keeps_its_beginning_for_many_turns() {
        let dir = temp_workspace("growing-chat");
        let (base, bodies) = morse_mock(|n, _| {
            let content = format!("Answer {n}. {}", "Explanation of the change. ".repeat(70));
            json_message(json!({ "role": "assistant", "content": content }))
        })
        .await;
        let spec = dummy_morse_spec("test/growing-chat");
        let mut history: Vec<(String, String)> = Vec::new();
        for turn in 0..60 {
            let prompt = format!("Question {turn} about src/file{turn}.rs");
            let out = execute_morse_agent_turn_streaming(
                &base,
                "sk_morse_test",
                &spec,
                "High",
                &dir,
                &history,
                &prompt,
                None,
            )
            .await
            .unwrap();
            history.push(("user".to_string(), prompt));
            history.push(("assistant".to_string(), out));
        }
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 60);
        let mut cut_moves = 0;
        for (earlier, later) in bodies.iter().zip(bodies.iter().skip(1)) {
            let (a, b) = (messages_of(earlier), messages_of(later));
            assert_eq!(a[0], b[0], "the system prompt changed");
            assert_eq!(earlier["tools"], later["tools"]);
            if a[1] == b[1] {
                assert_eq!(a, &b[..a.len()], "an earlier message was changed");
            } else {
                cut_moves += 1;
                assert!(b[1]["content"].as_str().unwrap().starts_with(MEMORY_MARK));
                assert!(request_chars(b) < request_chars(a));
            }
            let roles: Vec<&str> = b.iter().map(|m| m["role"].as_str().unwrap()).collect();
            assert!(roles.windows(2).all(|w| w[0] != w[1]), "{roles:?}");
        }
        assert!((1..=7).contains(&cut_moves), "{cut_moves}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn what_changes_between_turns_stays_out_of_the_system_prompt() {
        let dir = temp_workspace("turn-note");
        let (base, bodies) =
            morse_mock(|_, _| json_message(json!({ "role": "assistant", "content": "Done." })))
                .await;
        let spec = dummy_morse_spec("test/turn-note");
        let step = |status: &str| {
            vec![MorseTaskStep {
                id: "t1".to_string(),
                title: "Write the parser".to_string(),
                status: status.to_string(),
            }]
        };
        for (tasks, auto_finish, access) in [
            (step("pending"), true, Access::AutoEdit),
            (step("completed"), true, Access::AutoEdit),
            (Vec::new(), true, Access::AutoEdit),
            (Vec::new(), false, Access::Ask),
            (Vec::new(), false, Access::FullAuto),
            (Vec::new(), false, Access::Plan),
        ] {
            execute_morse_agent_turn_streaming_with_tasks(
                &base,
                "sk_morse_test",
                &spec,
                "High",
                &dir,
                &[],
                "What is next?",
                &tasks,
                auto_finish,
                access,
                None,
            )
            .await
            .unwrap();
        }
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 6);
        assert!(bodies
            .iter()
            .all(|b| messages_of(b)[0] == messages_of(&bodies[0])[0]));
        let last: Vec<&str> = bodies
            .iter()
            .map(|b| messages_of(b).last().unwrap()["content"].as_str().unwrap())
            .collect();
        assert!(last.iter().all(|m| m.starts_with("What is next?")));
        assert!(last[0].contains("1. [pending] Write the parser"));
        assert!(last[1].contains("1. [completed] Write the parser"));
        assert!(last[2].contains("AUTO-FINISH GOAL MODE"));
        assert!(last[3].contains("ASK FIRST MODE") && last[3].contains("Only read and search"));
        assert_eq!(last[4], "What is next?");
        assert!(last[5].contains("PLAN FIRST MODE") && !last[5].contains("ASK FIRST"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn token_counts_of_a_turn_are_added_up() {
        let dir = temp_workspace("usage");
        let (base, bodies) = morse_mock(|n, _| {
            if n == 0 {
                let message = tool_call_message(n, "list_dir", json!({ "path": "." }));
                return sse(&[
                    json!({ "choices": [{ "delta": message }] }),
                    json!({ "choices": [], "usage": {
                        "prompt_tokens": 1000, "completion_tokens": 20, "total_tokens": 1020,
                        "prompt_tokens_details": { "cached_tokens": 0 }, "cost": 0.002
                    }}),
                ]);
            }
            sse(&[
                json!({ "choices": [{ "delta": { "content": "The folder is empty." } }] }),
                json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }], "usage": null }),
                json!({ "choices": [], "usage": {
                    "prompt_tokens": 1100, "completion_tokens": 30, "total_tokens": 1130,
                    "prompt_tokens_details": { "cached_tokens": 1000 }, "cost": 0.0005
                }}),
            ])
        })
        .await;
        let out = simple_turn(&base, "test/usage", &dir, "What is in this folder?").await;
        assert!(out.content.ends_with("The folder is empty."));
        assert_eq!(out.usage.requests, 2);
        assert_eq!(out.usage.prompt_tokens, 2100);
        assert_eq!(out.usage.cached_tokens, 1000);
        assert_eq!(out.usage.completion_tokens, 50);
        assert!((out.usage.cost.unwrap() - 0.0025).abs() < 1e-9);
        let bodies = bodies.lock().unwrap();
        assert!(bodies
            .iter()
            .all(|b| b["stream_options"]["include_usage"] == true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_server_without_stream_options_keeps_its_tools() {
        for (model, reason) in [
            ("test/named", "Unknown parameter: 'stream_options'"),
            ("test/unnamed", "Bad request"),
        ] {
            let dir = temp_workspace("no-stream-options");
            let (base, bodies) = morse_mock(move |_, body| {
                if body.get("stream_options").is_some() {
                    return refusal(reason);
                }
                json_message(json!({ "role": "assistant", "content": "Hello." }))
            })
            .await;
            for _ in 0..2 {
                let out = simple_turn(&base, model, &dir, "Hi").await;
                assert_eq!(out.content, "Hello.");
            }
            let bodies = bodies.lock().unwrap();
            // Refused once, then remembered.
            assert_eq!(bodies.len(), 3, "{model}");
            assert!(bodies.iter().all(|b| b["tools"].is_array()));
            assert!(bodies.iter().all(|b| b["reasoning_effort"] == "high"));
            assert!(bodies[1].get("stream_options").is_none());
            assert!(bodies[2].get("stream_options").is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_refused_tool_choice_does_not_turn_tools_off() {
        let dir = temp_workspace("tool-choice");
        let (base, bodies) = morse_mock(|n, body| {
            if body["tool_choice"] == "none" {
                return refusal("tool_choice 'none' is not supported");
            }
            match n {
                0 => json_message(tool_call_message(n, "list_dir", json!({ "path": "." }))),
                1 => json_message(json!({ "role": "assistant", "content": "" })),
                _ => json_message(json!({ "role": "assistant", "content": "Finished." })),
            }
        })
        .await;
        for _ in 0..2 {
            let out = simple_turn(&base, "test/tool-choice", &dir, "Look around").await;
            assert!(out.content.contains("Finished."));
        }
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 5);
        assert_eq!(bodies[2]["tool_choice"], "none");
        assert!(bodies[3].get("tools").is_none());
        assert!(bodies[4]["tools"].is_array(), "tools must stay on");
        assert!(bodies[4]["stream_options"].is_object());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_very_large_turn_is_shortened_in_one_step() {
        let mut messages = vec![
            json!({ "role": "system", "content": "rules" }),
            json!({ "role": "user", "content": "go" }),
        ];
        let turn_start = messages.len();
        for i in 0..8 {
            messages.push(tool_call_message(i, "read_file", json!({ "path": "a.rs" })));
            messages.push(json!({ "role": "tool", "tool_call_id": format!("call_{i}"), "content": "x".repeat(20_000) }));
        }
        let before = messages.clone();
        compact_older_tool_rounds(&mut messages, turn_start, 80_000);
        assert!(request_chars(&messages) <= 80_000);
        assert_eq!(messages[..turn_start], before[..turn_start]);
        assert_eq!(messages[messages.len() - 4..], before[before.len() - 4..]);
        assert_eq!(messages[2], before[2], "reasoning and calls stay");
    }

    #[test]
    fn compacting_on_request_keeps_the_newest_messages_and_the_last_summary() {
        let mut chat = vec![(
            "assistant".to_string(),
            format!("<think>\n{MEMORY_MARK} — 9 earlier message(s)]\n- User asked: port 8123 in setup.toml\n</think>\n\n**Context compacted**"),
        )];
        for i in 0..20 {
            chat.push((
                "user".to_string(),
                format!("Question {i}. {}", "Detail. ".repeat(60)),
            ));
            chat.push((
                "assistant".to_string(),
                format!(
                    "<think>secret plan</think>Answer {i}. {}",
                    "Reason. ".repeat(60)
                ),
            ));
        }
        let compacted = compact_conversation_history(&chat);
        let summary = compacted.summary_capsule.unwrap();
        assert!(summary.starts_with(MEMORY_MARK));
        assert!(summary.contains("port 8123 in setup.toml"));
        assert!(summary.contains("Question 19.") && summary.contains("Answer 19."));
        assert!(!summary.contains("secret plan"));
        assert!(
            summary.len() <= FULL_SUMMARY_CHARS + 200,
            "{}",
            summary.len()
        );
        assert_eq!(compacted.compacted_turn_count, 41);
        assert!(compacted.recent_messages.is_empty());

        // A chat that is already short is not made longer.
        let short = [("user".to_string(), "Hi".to_string())];
        assert!(compact_conversation_history(&short)
            .summary_capsule
            .is_none());
    }

    #[test]
    fn the_end_of_a_long_command_output_reaches_the_model() {
        let kept = Mutex::new(KeptOutput::default());
        for i in 0..20_000 {
            let line = format!("Compiling crate number {i}\n");
            kept.lock().unwrap().push(line.as_bytes());
        }
        kept.lock().unwrap().push(b"error[E0308]: mismatched types");
        let text = command_text(&kept);
        assert!(text.starts_with("Compiling crate number 0\n"));
        assert!(text.ends_with("error[E0308]: mismatched types"));
        assert!(text.contains("left out"));
        assert!(text.chars().count() < 12_200);

        let kept = Mutex::new(KeptOutput::default());
        kept.lock().unwrap().push(b"ok\n");
        assert_eq!(command_text(&kept), "ok");
    }

    #[tokio::test]
    async fn a_long_file_can_be_read_to_its_end() {
        let dir = temp_workspace("long-read");
        let text: String = (1..=900)
            .map(|i| format!("line {i} {}\n", "x".repeat(150)))
            .collect();
        std::fs::write(dir.join("long.txt"), text).unwrap();
        let mut tracker = WorkspaceEditTracker::default();
        let mut next = 1;
        let mut reads = 0;
        while next <= 900 {
            let args = json!({ "path": "long.txt", "start_line": next });
            let res = execute_workspace_tool(&dir, "read_file", &args, &mut tracker, None).await;
            let content = res["content"].as_str().unwrap();
            let last = res["shown_range"][1].as_u64().unwrap();
            assert!(content.contains(&format!("{next}: line {next} ")));
            assert!(content.contains(&format!("{last}: line {last} ")));
            assert!(tool_result_text(&res).contains(content.lines().last().unwrap()));
            next = last + 1;
            reads += 1;
            assert!(reads < 10);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
