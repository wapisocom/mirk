//! Native Morse Private Inference (`https://inference.trymorse.ai/v1`) API key vault,
//! live key/balance verifier, and workspace-sandboxed Agentic Tool Runtime for Mirk.
//!
//! Lets any Morse chat model (such as `deepseek/deepseek-v4.1-flash-1017-abliterated`,
//! `moonshotai/kimi-k3.1-pro`, `z-ai/glm-5.3`, `qwen/qwen3.5-397b-a17b`, `minimax/minimax-m3`,
//! `openai/gpt-oss-120b`) operate inside Mirk identically to a full coding agent: answering
//! direct questions AND reading, searching, creating, editing files, and running commands inside
//! the active project workspace without needing any external CLI or Python setup.

use crate::providers::{ProviderId, ProviderModelSpec};
use crate::sdk_bin::apply_no_window_tokio;
use crate::session_importer::{
    redact_sensitive_text, ExternalAgentSource, ImportedAgentSession, ImportedTurn,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const MORSE_DEFAULT_BASE: &str = "https://inference.trymorse.ai/v1";
const MORSE_TURN_TIMEOUT: Duration = Duration::from_secs(360);
const MORSE_TOOL_CMD_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_AGENT_TOOL_ROUNDS: usize = 25;
const MAX_FILE_READ_BYTES: usize = 65_536;
const MAX_CMD_OUTPUT_BYTES: usize = 24_576;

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
}

impl std::fmt::Debug for StoredApiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredApiCredentials")
            .field("morse_api_key", &self.morse_api_key.is_some())
            .field("morse_base_url", &self.morse_base_url.is_some())
            .field("anthropic_api_key", &self.anthropic_api_key.is_some())
            .field("openai_api_key", &self.openai_api_key.is_some())
            .field("gemini_api_key", &self.gemini_api_key.is_some())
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
    let mut parsed: StoredApiCredentials = serde_json::from_str(&raw).unwrap_or_default();
    parsed.morse_api_key = clean_opt(parsed.morse_api_key);
    parsed.morse_base_url = clean_opt(parsed.morse_base_url);
    parsed.anthropic_api_key = clean_opt(parsed.anthropic_api_key);
    parsed.openai_api_key = clean_opt(parsed.openai_api_key);
    parsed.openai_base_url = clean_opt(parsed.openai_base_url);
    parsed.gemini_api_key = clean_opt(parsed.gemini_api_key);
    parsed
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
    let mut creds = load_stored_credentials(home);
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
    let mut creds = load_stored_credentials(home);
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
                "description": "List files and directories inside a workspace directory.",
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
                "description": "Replace an exact string block in an existing workspace file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative path to the file inside the workspace."
                        },
                        "old_text": {
                            "type": "string",
                            "description": "Exact existing text to replace."
                        },
                        "new_text": {
                            "type": "string",
                            "description": "Replacement text."
                        }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Run a non-interactive shell command inside the workspace (e.g. tests, build, git status).",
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
    ]
}

/// Resolves a candidate path strictly inside `workspace_root`, rejecting any `..` or symlink escape.
fn resolve_workspace_path(workspace_root: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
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
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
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
    if hits.len() >= 80 || depth == 0 {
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
        if hits.len() >= 80 {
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
            if hits.len() >= 80 {
                break;
            }
        }
    }
}

async fn execute_workspace_tool(workspace_root: &Path, name: &str, args: &Value) -> Value {
    match name {
        "list_dir" => {
            let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
            let dir = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => return json!({ "ok": false, "error": e.to_string() }),
            };
            let Ok(rd) = std::fs::read_dir(&dir) else {
                return json!({ "ok": false, "error": format!("Cannot read directory `{rel}`") });
            };
            let mut entries = Vec::new();
            for entry in rd.flatten().take(200) {
                let fname = entry.file_name().to_string_lossy().to_string();
                let kind = if entry.path().is_dir() { "dir" } else { "file" };
                entries.push(json!({ "name": fname, "type": kind }));
            }
            entries.sort_by(|a, b| {
                a.get("name")
                    .and_then(Value::as_str)
                    .cmp(&b.get("name").and_then(Value::as_str))
            });
            json!({ "ok": true, "path": rel, "entries": entries })
        }
        "read_file" => {
            let Some(rel) = args.get("path").and_then(Value::as_str).map(str::trim) else {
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
            let as_num = |k: &str| -> Option<usize> {
                args.get(k)
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                    })
                    .map(|n| n as usize)
            };
            let start = as_num("start_line")
                .map(|n| n.saturating_sub(1))
                .unwrap_or(0)
                .min(total);
            let end = as_num("end_line")
                .map(|n| n.min(total))
                .unwrap_or_else(|| (start + 500).min(total))
                .max(start);
            let mut out = String::new();
            for (idx, line) in lines[start..end].iter().enumerate() {
                let piece = format!("{}: {}\n", start + idx + 1, line);
                if out.len() + piece.len() > MAX_FILE_READ_BYTES {
                    out.push_str("...[truncated]...\n");
                    break;
                }
                out.push_str(&piece);
            }
            json!({
                "ok": true,
                "path": rel,
                "total_lines": total,
                "shown_range": [start + 1, end],
                "content": redact_sensitive_text(&out)
            })
        }
        "search_files" => {
            let Some(query) = args
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json!({ "ok": false, "error": "Missing non-empty `query`" });
            };
            let rel = args
                .get("path")
                .and_then(Value::as_str)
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
            json!({ "ok": true, "matches": hits })
        }
        "write_file" => {
            let Some(rel) = args.get("path").and_then(Value::as_str).map(str::trim) else {
                return json!({ "ok": false, "error": "Missing `path`" });
            };
            let Some(content) = args.get("content").and_then(Value::as_str) else {
                return json!({ "ok": false, "error": "Missing `content`" });
            };
            let file = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => return json!({ "ok": false, "error": e.to_string() }),
            };
            if let Some(parent) = file.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return json!({ "ok": false, "error": format!("Cannot create parent directory: {e}") });
                }
            }
            match std::fs::write(&file, content) {
                Ok(()) => json!({ "ok": true, "path": rel, "bytes_written": content.len() }),
                Err(e) => json!({ "ok": false, "error": format!("Cannot write `{rel}`: {e}") }),
            }
        }
        "edit_file" => {
            let Some(rel) = args.get("path").and_then(Value::as_str).map(str::trim) else {
                return json!({ "ok": false, "error": "Missing `path`" });
            };
            let Some(old_text) = args.get("old_text").and_then(Value::as_str) else {
                return json!({ "ok": false, "error": "Missing `old_text`" });
            };
            let Some(new_text) = args.get("new_text").and_then(Value::as_str) else {
                return json!({ "ok": false, "error": "Missing `new_text`" });
            };
            if old_text.is_empty() {
                return json!({ "ok": false, "error": "`old_text` must not be empty" });
            }
            let file = match resolve_workspace_path(workspace_root, rel) {
                Ok(p) => p,
                Err(e) => return json!({ "ok": false, "error": e.to_string() }),
            };
            let current = match std::fs::read_to_string(&file) {
                Ok(s) => s,
                Err(e) => {
                    return json!({ "ok": false, "error": format!("Cannot read `{rel}`: {e}") })
                }
            };
            let updated = if current.contains(old_text) {
                current.replacen(old_text, new_text, 1)
            } else {
                // Handle Windows CRLF (`\r\n`) files when the model provides LF (`\n`) snippets.
                let had_crlf = current.contains("\r\n");
                let cur_lf = current.replace("\r\n", "\n");
                let old_lf = old_text.replace("\r\n", "\n");
                let new_lf = new_text.replace("\r\n", "\n");
                if !cur_lf.contains(&old_lf) {
                    return json!({
                        "ok": false,
                        "error": "`old_text` was not found in the file. Read the file first to get exact lines."
                    });
                }
                let replaced = cur_lf.replacen(&old_lf, &new_lf, 1);
                if had_crlf {
                    replaced.replace('\n', "\r\n")
                } else {
                    replaced
                }
            };
            match std::fs::write(&file, updated) {
                Ok(()) => json!({ "ok": true, "path": rel }),
                Err(e) => json!({ "ok": false, "error": format!("Cannot save `{rel}`: {e}") }),
            }
        }
        "run_command" => {
            let Some(cmd_str) = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json!({ "ok": false, "error": "Missing `command`" });
            };
            let mut cmd = if cfg!(target_os = "windows") {
                let mut c = Command::new("cmd");
                c.args(["/C", cmd_str]);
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

            match tokio::time::timeout(MORSE_TOOL_CMD_TIMEOUT, cmd.output()).await {
                Ok(Ok(out)) => {
                    let stdout: String = String::from_utf8_lossy(&out.stdout)
                        .chars()
                        .take(MAX_CMD_OUTPUT_BYTES)
                        .collect();
                    let stderr: String = String::from_utf8_lossy(&out.stderr)
                        .chars()
                        .take(MAX_CMD_OUTPUT_BYTES)
                        .collect();
                    json!({
                        "ok": out.status.success(),
                        "exit_code": out.status.code().unwrap_or(-1),
                        "stdout": redact_sensitive_text(stdout.trim()),
                        "stderr": redact_sensitive_text(stderr.trim()),
                    })
                }
                Ok(Err(e)) => {
                    json!({ "ok": false, "error": format!("Command failed to spawn: {e}") })
                }
                Err(_) => json!({
                    "ok": false,
                    "error": format!("Command timed out after {}s", MORSE_TOOL_CMD_TIMEOUT.as_secs())
                }),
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

/// Executes a full Mirk turn over Morse's OpenAI-compatible `/v1/chat/completions` API,
/// seamlessly handling direct Q&A AND multi-step workspace coding tools (`read_file`, `edit_file`,
/// `write_file`, `search_files`, `list_dir`, `run_command`).
pub async fn execute_morse_agent_turn(
    base_url: &str,
    api_key: &str,
    model: &ProviderModelSpec,
    effort_label: &str,
    workspace_dir: &Path,
    history: &[(String, String)],
    user_prompt: &str,
) -> Result<String> {
    let base = normalize_morse_base_url(Some(base_url));
    let key = validate_api_key_input(api_key)?;
    let client = reqwest::Client::builder()
        .timeout(MORSE_TURN_TIMEOUT)
        .build()?;

    let system_prompt = format!(
        "You are running inside Mirk Studio connected to workspace `{}`.\n\
- Answer general, research, security, or conceptual questions directly and thoroughly.\n\
- When the user asks to inspect, create, edit, fix, debug, or test files in the project workspace, use your workspace tools (`list_dir`, `read_file`, `search_files`, `write_file`, `edit_file`, `run_command`) to read the files, apply any requested fixes directly on disk, and then write a clear, complete summary of your findings and changes.\n\
- Reply in the same language the user wrote in.",
        workspace_dir.display()
    );

    let mut messages: Vec<Value> = Vec::with_capacity(history.len() + 8);
    messages.push(json!({
        "role": "system",
        "content": system_prompt,
    }));
    let recent: Vec<&(String, String)> = history
        .iter()
        .rev()
        .filter(|(r, c)| (r == "user" || r == "assistant") && !c.trim().is_empty())
        .take(32)
        .collect();
    for (role, content) in recent.into_iter().rev() {
        let (_, no_think) = split_think_blocks(content);
        let (clean_hist, _) = extract_inline_tool_calls(&no_think, 0);
        if !clean_hist.is_empty() {
            messages.push(json!({
                "role": role,
                "content": clean_hist,
            }));
        }
    }
    messages.push(json!({
        "role": "user",
        "content": user_prompt,
    }));

    let mut allow_tools = !model
        .description
        .as_deref()
        .is_some_and(|d| d.contains("No tools"));
    let mut effort_param = map_effort_for_morse(model, effort_label);
    let tools = morse_workspace_tools_schema();
    let mut collected_thoughts: Vec<String> = Vec::new();
    let mut executed_steps: Vec<String> = Vec::new();

    for round in 0..MAX_AGENT_TOOL_ROUNDS {
        let resp_val = send_morse_chat_with_fallback(
            &client,
            &base,
            &key,
            &model.api_model_id,
            &messages,
            if allow_tools { Some(&tools) } else { None },
            &mut allow_tools,
            &mut effort_param,
        )
        .await?;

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
            collected_thoughts.push(redact_sensitive_text(rc));
        }

        let raw_content = extract_message_text(choice_msg);
        let (inline_thoughts, body_without_think) = split_think_blocks(&raw_content);
        for t in inline_thoughts {
            collected_thoughts.push(redact_sensitive_text(&t));
        }

        let native_tool_calls = choice_msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        // Intercept inline DSML (`< | DSML | calls>`) and `<tool_call>` blocks emitted directly
        // inside `message.content` by open-weight / abliterated DeepSeek, Qwen, or GLM models!
        let (cleaned_content, inline_calls) =
            extract_inline_tool_calls(&body_without_think, round + 1);
        let tool_calls = if !native_tool_calls.is_empty() {
            native_tool_calls
        } else {
            inline_calls
        };

        if tool_calls.is_empty() {
            if !cleaned_content.is_empty() {
                return Ok(attach_thought_header(
                    &cleaned_content,
                    &collected_thoughts,
                    &executed_steps,
                ));
            }
            // If the model produced no visible text after tool execution, ask for the final summary once.
            if round > 0 {
                break;
            }
            return Ok(attach_thought_header(
                &raw_content,
                &collected_thoughts,
                &executed_steps,
            ));
        }

        if allow_tools {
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
                let parsed_args: Value =
                    serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));

                executed_steps.push(describe_tool_step(fn_name, &parsed_args));
                let tool_result =
                    execute_workspace_tool(workspace_dir, fn_name, &parsed_args).await;
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": tool_result.to_string(),
                }));
            }
        } else {
            // Plain message fallback for TEE / non-tool templates that still emitted inline DSML.
            messages.push(json!({
                "role": "assistant",
                "content": if cleaned_content.is_empty() {
                    "Inspecting workspace files...".to_string()
                } else {
                    cleaned_content
                },
            }));
            let mut summary_blocks = Vec::with_capacity(tool_calls.len());
            for call in &tool_calls {
                let fn_obj = call.get("function").unwrap_or(&Value::Null);
                let fn_name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("");
                let raw_args = fn_obj
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let parsed_args: Value =
                    serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
                executed_steps.push(describe_tool_step(fn_name, &parsed_args));
                let tool_result =
                    execute_workspace_tool(workspace_dir, fn_name, &parsed_args).await;
                summary_blocks.push(format!("[Tool `{fn_name}` result]\n{tool_result}"));
            }
            messages.push(json!({
                "role": "user",
                "content": format!(
                    "{}\n\nContinue based on the tool outputs above. If all edits/inspections are done, give your complete final answer without tool tags.",
                    summary_blocks.join("\n\n")
                ),
            }));
        }
    }

    // Final synthesis call with tools disabled if the agent hit MAX_AGENT_TOOL_ROUNDS or empty reply.
    messages.push(json!({
        "role": "user",
        "content": "Provide your complete final answer summarizing what you read and any changes you made, in the user's language, with no tool call tags.",
    }));
    let mut allow_final_tools = false;
    let final_val = send_morse_chat_with_fallback(
        &client,
        &base,
        &key,
        &model.api_model_id,
        &messages,
        None,
        &mut allow_final_tools,
        &mut effort_param,
    )
    .await?;

    let final_msg = final_val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .unwrap_or(&Value::Null);
    if let Some(rc) = final_msg
        .get("reasoning_content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        collected_thoughts.push(redact_sensitive_text(rc));
    }
    let (more_thoughts, final_no_think) = split_think_blocks(&extract_message_text(final_msg));
    for t in more_thoughts {
        collected_thoughts.push(redact_sensitive_text(&t));
    }
    let (clean_final, _) = extract_inline_tool_calls(&final_no_think, 999);
    Ok(attach_thought_header(
        &clean_final,
        &collected_thoughts,
        &executed_steps,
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

fn describe_tool_step(fn_name: &str, args: &Value) -> String {
    let target = args
        .get("path")
        .or_else(|| args.get("query"))
        .or_else(|| args.get("command"))
        .and_then(Value::as_str)
        .unwrap_or(".");
    format!("• {fn_name}({target})")
}

fn attach_thought_header(answer: &str, thoughts: &[String], steps: &[String]) -> String {
    if thoughts.is_empty() && steps.is_empty() {
        return answer.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    if !steps.is_empty() {
        parts.push(steps.join("\n"));
    }
    if !thoughts.is_empty() {
        parts.push(thoughts.join("\n\n"));
    }
    let combined = parts.join("\n\n").replace("</think>", "");
    format!(
        "<think>\n{}\n</think>\n\n{}",
        combined.trim(),
        answer.trim()
    )
}

/// Strictly read-only single-shot Morse completion for Mirk's 95+ Arbiter (`Hakem`) review.
pub async fn execute_morse_arbiter_turn(
    base_url: &str,
    api_key: &str,
    model_id: &str,
    review_prompt: &str,
    timeout: Duration,
) -> Result<String> {
    let base = normalize_morse_base_url(Some(base_url));
    let key = validate_api_key_input(api_key)?;
    let client = reqwest::Client::builder().timeout(timeout).build()?;
    let messages = vec![json!({
        "role": "user",
        "content": review_prompt,
    })];
    let mut allow_tools = false;
    let mut effort_param = None;
    let resp_val = send_morse_chat_with_fallback(
        &client,
        &base,
        &key,
        model_id,
        &messages,
        None,
        &mut allow_tools,
        &mut effort_param,
    )
    .await?;
    let msg = resp_val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .unwrap_or(&Value::Null);
    Ok(extract_message_text(msg))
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

/// Parses a DeepSeek DSML tag starting at `s[idx..]` (where `s.as_bytes()[idx] == b'<'`),
/// handling all delimiter styles: `< | DSML | ...>`, `<|DSML|...>`, and `<｜DSML｜...>`.
/// Returns `(byte_index_after_gt, is_closing_tag, trimmed_tag_body)`.
fn parse_dsml_tag_at(s: &str, idx: usize) -> Option<(usize, bool, &str)> {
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
    p = skip_pipe(p)?;
    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    let dsml_slice = s.get(p..p + 4)?;
    if !dsml_slice.eq_ignore_ascii_case("dsml") {
        return None;
    }
    p += 4;
    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    p = skip_pipe(p)?;
    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    let gt_rel = s.get(p..)?.find('>')?;
    let end_gt = p + gt_rel;
    let body = s[p..end_gt].trim();
    Some((end_gt + 1, is_close, body))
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

/// Extracts inline tool calls emitted in `message.content` — covering DeepSeek DSML
/// (`< | DSML | calls>`, `<｜DSML｜function_calls>`, `<|DSML|invoke ...>`) AND XML
/// `<tool_call>{...}</tool_call>` blocks — returning `(cleaned_visible_text, synthesized_tool_calls)`.
pub(crate) fn extract_inline_tool_calls(raw: &str, round: usize) -> (String, Vec<Value>) {
    let mut cleaned = String::with_capacity(raw.len());
    let mut calls: Vec<Value> = Vec::new();
    let bytes = raw.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if let Some((after_tag, is_close, body)) = parse_dsml_tag_at(raw, pos) {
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
                            if let Some((p_after, p_close, p_body)) = parse_dsml_tag_at(raw, cursor)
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
                                    // Scan strictly for the closing DSML `parameter` tag so arbitrary `<` / `>` inside code or Markdown never break parsing!
                                    let mut val_end = p_after;
                                    let mut next_cursor = bytes.len();
                                    while val_end < bytes.len() {
                                        if bytes[val_end] == b'<' {
                                            if let Some((c_after, c_close, c_body)) =
                                                parse_dsml_tag_at(raw, val_end)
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
                                                    Value::String(raw_val.to_string())
                                                })
                                        } else {
                                            Value::String(raw_val.to_string())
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
                // Any other stray DSML tag is stripped cleanly.
                pos = after_tag;
                continue;
            }

            // Also support `<tool_call>{...}</tool_call>` blocks (Qwen / GLM / Hermes style).
            if let Some(rest) = raw.get(pos..).and_then(|s| s.strip_prefix("<tool_call>")) {
                if let Some(close_rel) = rest.find("</tool_call>") {
                    let inner = rest[..close_rel].trim();
                    if let Ok(v) = serde_json::from_str::<Value>(inner) {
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
) -> Result<Value> {
    let url = format!("{base}/chat/completions");
    let mut cur_tools = tools;
    let mut cur_effort = effort_out.clone();
    let mut flatten_msgs = false;

    for attempt in 0..4 {
        let send_msgs: std::borrow::Cow<'_, [Value]> = if flatten_msgs {
            std::borrow::Cow::Owned(flatten_tool_messages(messages))
        } else {
            std::borrow::Cow::Borrowed(messages)
        };
        let mut payload = json!({
            "model": model_id,
            "messages": send_msgs,
        });
        if let Some(t) = cur_tools {
            if !t.is_empty() {
                payload["tools"] = Value::from(t);
                payload["tool_choice"] = Value::from("auto");
            }
        }
        if let Some(eff) = cur_effort.as_deref() {
            payload["reasoning_effort"] = Value::from(eff);
        }

        let resp = client
            .post(&url)
            .bearer_auth(api_key)
            .json(&payload)
            .send()
            .await
            .context("Could not connect to Morse Inference API")?;

        let status = resp.status();
        if status.is_success() {
            return resp
                .json::<Value>()
                .await
                .context("Unreadable JSON response from Morse API");
        }

        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = resp.text().await.unwrap_or_default();

        // Automatically adapt if this specific model/key refuses `tools`, `reasoning_effort`, or `role: "tool"`.
        if status.as_u16() == 400 && attempt < 3 {
            let lower = body.to_ascii_lowercase();
            let mentions_tools = lower.contains("tool");
            let mentions_effort = lower.contains("reasoning") || lower.contains("effort");
            if mentions_tools && cur_tools.is_some() {
                cur_tools = None;
                *allow_tools_out = false;
                continue;
            }
            if mentions_effort && cur_effort.is_some() {
                cur_effort = None;
                *effort_out = None;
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
                continue;
            }
            if cur_tools.is_some() || cur_effort.is_some() {
                cur_tools = None;
                cur_effort = None;
                *allow_tools_out = false;
                *effort_out = None;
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
}
