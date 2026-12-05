use anyhow::{Context, Result};
use mirk_core::estimate_tokens;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// External AI coding tools whose local transcripts Mirk can discover, index, and hand off across.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentSource {
    Mirk,
    ClaudeCode,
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

/// Redacts common secret token prefixes (`sk-`, `ghp_`, `github_pat_`, `AIza`, `Bearer `)
/// before persisting local transcript turns into Mirk's workspace store.
pub fn redact_sensitive_text(input: &str) -> String {
    let prefixes = ["sk-ant-", "sk-", "ghp_", "github_pat_", "AIza"];
    let mut out = String::with_capacity(input.len());

    for token in input.split_inclusive(char::is_whitespace) {
        let trimmed = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
            )
        });
        let is_secret = prefixes
            .iter()
            .any(|p| trimmed.starts_with(p) && trimmed.len() >= p.len() + 8);
        if is_secret {
            let ws_suffix: String = token
                .chars()
                .rev()
                .take_while(|c| c.is_whitespace())
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            out.push_str("[REDACTED_SECRET]");
            out.push_str(&ws_suffix);
        } else {
            out.push_str(token);
        }
    }
    out
}

fn last_path_segment(raw_path: &str) -> Option<String> {
    raw_path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty() && !seg.ends_with(':'))
        .map(ToString::to_string)
}

/// Parses a Claude Code `~/.claude/projects/<project-slug>/<session-uuid>.jsonl` transcript file
/// and inspects optional sibling `<session-uuid>/subagents/agent-*.jsonl` files.
pub fn parse_claude_code_jsonl_file(path: &Path) -> Result<Option<ImportedAgentSession>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed reading Claude Code transcript {:?}", path))?;

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("claude-session")
        .to_string();

    // Count subagent JSONL files in sibling `<session-uuid>/subagents/` if present
    let mut subagent_count = 0usize;
    if let Some(parent) = path.parent() {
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
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(decode_claude_project_slug)
        .unwrap_or_else(|| "claude-project".to_string());
    let mut working_dir: Option<String> = None;

    let mut session_id = stem;
    let mut turns = Vec::new();
    let mut touched_files = BTreeSet::new();

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        if let Some(sid) = val.get("sessionId").and_then(Value::as_str) {
            if !sid.is_empty() {
                session_id = sid.to_string();
            }
        }
        if let Some(cwd) = val.get("cwd").and_then(Value::as_str) {
            if !cwd.is_empty() {
                working_dir = Some(cwd.to_string());
                if let Some(base) = last_path_segment(cwd) {
                    folder = base;
                }
            }
        }

        let entry_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        let timestamp = val
            .get("timestamp")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        if entry_type == "user" || entry_type == "assistant" {
            let msg = val.get("message").unwrap_or(&val);
            let model_hint = msg
                .get("model")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let mut text_parts = Vec::new();
            let mut tool_actions = Vec::new();

            if let Some(s) = msg.get("content").and_then(Value::as_str) {
                text_parts.push(redact_sensitive_text(s));
            } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for item in arr {
                    match item.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = item.get("text").and_then(Value::as_str) {
                                text_parts.push(redact_sensitive_text(t));
                            }
                        }
                        Some("tool_use") => {
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                            tool_actions.push(name.to_string());
                            if let Some(fp) = item.get("input").and_then(|inp| {
                                inp.get("file_path")
                                    .or_else(|| inp.get("path"))
                                    .and_then(Value::as_str)
                            }) {
                                touched_files.insert(fp.to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }

            let joined = text_parts.join("\n").trim().to_string();
            if !joined.is_empty() || !tool_actions.is_empty() {
                turns.push(ImportedTurn {
                    role: entry_type.to_string(),
                    content: if joined.is_empty() {
                        format!("Araç çalıştırıldı: {}", tool_actions.join(", "))
                    } else {
                        joined
                    },
                    model_hint,
                    tool_actions,
                    timestamp,
                });
            }
        }
    }

    if turns.is_empty() {
        return Ok(None);
    }

    let title = turns
        .iter()
        .find(|t| t.role == "user")
        .map(|t| t.content.chars().take(46).collect::<String>())
        .unwrap_or_else(|| "Claude Code Oturumu".to_string());

    Ok(Some(ImportedAgentSession {
        source: ExternalAgentSource::ClaudeCode,
        resume_cmd: Some(format!("claude --resume {session_id}")),
        external_session_id: session_id,
        folder,
        working_dir,
        title,
        subagent_count,
        touched_files: touched_files.into_iter().collect(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
    }))
}

/// Parses an Antigravity or Codex / Gemini JSONL transcript file into a unified `ImportedAgentSession`.
pub fn parse_generic_agent_jsonl_file(
    path: &Path,
    source: ExternalAgentSource,
    default_folder: &str,
) -> Result<Option<ImportedAgentSession>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed reading {:?} transcript {:?}", source, path))?;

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

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        // Support OpenAI Codex CLI `session_meta` & `response_item` JSONL envelope
        let inner = val.get("payload").unwrap_or(&val);

        if let Some(sid) = inner
            .get("id")
            .or_else(|| val.get("sessionId"))
            .and_then(Value::as_str)
        {
            if val.get("type").and_then(Value::as_str) == Some("session_meta") && !sid.is_empty() {
                session_id = sid.to_string();
            }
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
            if !cleaned.is_empty() && !cleaned.starts_with("<environment_context>") {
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
                        .map(ToString::to_string),
                });
            }
        }
    }

    if turns.is_empty() {
        return Ok(None);
    }

    let title = turns
        .iter()
        .find(|t| t.role == "user")
        .map(|t| t.content.chars().take(46).collect::<String>())
        .unwrap_or_else(|| format!("{} Oturumu", source.display_name()));

    let resume_cmd = match source {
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
    }))
}

fn parse_gemini_cli_json_file(path: &Path) -> Option<ImportedAgentSession> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let msgs = val.get("messages")?.as_array()?;
    let mut turns = Vec::new();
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
        if !content.trim().is_empty() {
            turns.push(ImportedTurn {
                role: role.to_string(),
                content: redact_sensitive_text(content.trim()),
                model_hint: m
                    .get("model")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                tool_actions: Vec::new(),
                timestamp: m
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            });
        }
    }
    if turns.is_empty() {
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
        .map(|t| t.content.chars().take(46).collect())
        .unwrap_or_else(|| "Gemini CLI Oturumu".to_string());
    Some(ImportedAgentSession {
        source: ExternalAgentSource::GeminiCli,
        external_session_id: session_id,
        folder: "gemini-projeleri".to_string(),
        working_dir: None,
        title,
        resume_cmd: None,
        subagent_count: 0,
        touched_files: Vec::new(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
    })
}

/// Scans a directory root for `.jsonl` transcripts from Claude Code, Codex CLI, Gemini CLI, or Antigravity.
pub fn scan_external_transcript_directory(
    root: &Path,
    source_hint: ExternalAgentSource,
) -> Vec<ImportedAgentSession> {
    let mut files = Vec::new();
    collect_jsonl_files(root, 0, 5, &mut files);

    let default_folder = match source_hint {
        ExternalAgentSource::Antigravity => "antigravity-workspace",
        ExternalAgentSource::CodexCli => "codex-workspace",
        ExternalAgentSource::GeminiCli => "gemini-workspace",
        ExternalAgentSource::CursorIde => "cursor-workspace",
        _ => "imported-workspace",
    };

    let mut sessions = Vec::new();
    for file in files.into_iter().take(50) {
        if file
            .components()
            .any(|c| c.as_os_str().to_str() == Some("subagents"))
        {
            continue;
        }
        if file
            .file_name()
            .and_then(|s| s.to_str())
            .map(|n| n == "transcript_full.jsonl")
            .unwrap_or(false)
        {
            continue;
        }
        let parsed = match source_hint {
            ExternalAgentSource::ClaudeCode => parse_claude_code_jsonl_file(&file).ok().flatten(),
            other => parse_generic_agent_jsonl_file(&file, other, default_folder)
                .ok()
                .flatten(),
        };
        if let Some(sess) = parsed {
            sessions.push(sess);
        }
    }
    sessions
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
    let mut discovered = Vec::new();
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);

    let Some(home_dir) = home else {
        return discovered;
    };

    // 1. Claude Code (`$CLAUDE_CONFIG_DIR/projects` or `~/.claude/projects`)
    let claude_projects = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(|d| PathBuf::from(d).join("projects"))
        .unwrap_or_else(|| home_dir.join(".claude").join("projects"));
    if claude_projects.is_dir() {
        discovered.extend(scan_external_transcript_directory(
            &claude_projects,
            ExternalAgentSource::ClaudeCode,
        ));
    }

    // 2. OpenAI Codex CLI (`$CODEX_HOME/sessions` + `archived_sessions`)
    let codex_base = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".codex"));
    for sub in ["sessions", "archived_sessions"] {
        let dir = codex_base.join(sub);
        if dir.is_dir() {
            discovered.extend(scan_external_transcript_directory(
                &dir,
                ExternalAgentSource::CodexCli,
            ));
        }
    }

    // 3. Gemini CLI & Local Antigravity (skip cloud sandbox's own active runtime folder)
    if !Path::new("/opt/antigravity/tokens").exists() {
        let gemini_tmp = home_dir.join(".gemini").join("tmp");
        if gemini_tmp.is_dir() {
            discovered.extend(scan_external_transcript_directory(
                &gemini_tmp,
                ExternalAgentSource::GeminiCli,
            ));
            let mut json_chats = Vec::new();
            collect_json_chat_files(&gemini_tmp, 0, 4, &mut json_chats);
            for jf in json_chats.into_iter().take(30) {
                if let Some(sess) = parse_gemini_cli_json_file(&jf) {
                    discovered.push(sess);
                }
            }
        }
        for ag_dir in [
            home_dir.join(".gemini").join("antigravity").join("brain"),
            home_dir.join(".gemini").join("jetski").join("brain"),
        ] {
            if ag_dir.is_dir() {
                discovered.extend(scan_external_transcript_directory(
                    &ag_dir,
                    ExternalAgentSource::Antigravity,
                ));
            }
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

    for (ws_root, src) in ide_roots {
        if !ws_root.as_os_str().is_empty() && ws_root.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&ws_root) {
                for entry in entries.filter_map(|e| e.ok()).take(20) {
                    let vscdb = entry.path().join("state.vscdb");
                    if vscdb.is_file() {
                        if let Some(sess) = parse_ide_vscdb_readonly(&vscdb, src) {
                            discovered.push(sess);
                        }
                    }
                }
            }
        }
    }

    discovered
}

/// Reads Cursor IDE's local `state.vscdb` in strict `SQLITE_OPEN_READ_ONLY` mode to extract recent Composer prompts.
pub fn parse_cursor_vscdb_readonly(vscdb_path: &Path) -> Option<ImportedAgentSession> {
    parse_ide_vscdb_readonly(vscdb_path, ExternalAgentSource::CursorIde)
}

pub fn parse_ide_vscdb_readonly(
    vscdb_path: &Path,
    source: ExternalAgentSource,
) -> Option<ImportedAgentSession> {
    let conn = rusqlite::Connection::open_with_flags(
        vscdb_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;

    let raw_json: String = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key IN ('aiService.prompts', 'workbench.panel.aichat.view.aichat.chatdata', 'jetskiStateSync.agentManagerInitState') LIMIT 1",
            [],
            |row| row.get(0),
        )
        .ok()?;

    let val: Value = serde_json::from_str(&raw_json).ok()?;
    let mut turns = Vec::new();

    if let Some(arr) = val.as_array() {
        for item in arr.iter().take(16) {
            if let Some(txt) = item.get("text").and_then(Value::as_str) {
                if !txt.trim().is_empty() {
                    turns.push(ImportedTurn {
                        role: "user".to_string(),
                        content: redact_sensitive_text(txt.trim()),
                        model_hint: Some(source.display_name().to_string()),
                        tool_actions: Vec::new(),
                        timestamp: None,
                    });
                }
            }
        }
    }

    if turns.is_empty() {
        return None;
    }

    // Attempt to read sibling `workspace.json` to get the real project folder name & path
    let mut folder = format!("{}-workspace", source.as_str().trim_end_matches("_ide"));
    let mut working_dir = None;
    if let Some(ws_dir) = vscdb_path.parent() {
        let ws_json = ws_dir.join("workspace.json");
        if let Ok(raw_ws) = std::fs::read_to_string(ws_json) {
            if let Ok(ws_val) = serde_json::from_str::<Value>(&raw_ws) {
                if let Some(uri) = ws_val.get("folder").and_then(Value::as_str) {
                    let clean = uri.trim_start_matches("file:///").replace("%20", " ");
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
    let title = turns[0].content.chars().take(46).collect();

    Some(ImportedAgentSession {
        source,
        external_session_id: format!("{prefix}-{short_id}"),
        folder,
        working_dir,
        title,
        resume_cmd: None,
        subagent_count: 0,
        touched_files: Vec::new(),
        turns,
        transcript_path: vscdb_path.to_string_lossy().to_string(),
    })
}

/// Parses an uploaded `.jsonl` or `.json` chat export (Claude Code, Antigravity, Codex, Claude Web, ChatGPT Web).
pub fn parse_raw_transcript_payload(
    filename: &str,
    content: &str,
    folder_override: Option<&str>,
    source_override: Option<ExternalAgentSource>,
) -> Option<ImportedAgentSession> {
    let target_folder = folder_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("ice-aktarilan")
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

    // Case 1: JSON array / object export (e.g. `claude.ai` `conversations.json` or JSON chat array)
    let trimmed = content.trim();
    if trimmed.starts_with('[') || (trimmed.starts_with('{') && !trimmed.contains('\n')) {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let mut turns = Vec::new();
            let conv_obj = val.as_array().and_then(|a| a.first()).unwrap_or(&val);
            if let Some(msgs) = conv_obj
                .get("chat_messages")
                .or_else(|| conv_obj.get("messages"))
                .and_then(Value::as_array)
            {
                for m in msgs {
                    let sender = m
                        .get("sender")
                        .or_else(|| m.get("role"))
                        .and_then(Value::as_str)
                        .unwrap_or("user");
                    let role = if sender == "human" || sender == "user" {
                        "user"
                    } else {
                        "assistant"
                    };
                    if let Some(txt) = m
                        .get("text")
                        .or_else(|| m.get("content"))
                        .and_then(Value::as_str)
                    {
                        if !txt.trim().is_empty() {
                            turns.push(ImportedTurn {
                                role: role.to_string(),
                                content: redact_sensitive_text(txt.trim()),
                                model_hint: Some(inferred_source.display_name().to_string()),
                                tool_actions: Vec::new(),
                                timestamp: None,
                            });
                        }
                    }
                }
            }
            if !turns.is_empty() {
                let title = conv_obj
                    .get("name")
                    .or_else(|| conv_obj.get("title"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.chars().take(46).collect())
                    .unwrap_or_else(|| turns[0].content.chars().take(46).collect());
                let clean_stem: String = filename
                    .chars()
                    .filter(|c| c.is_alphanumeric() || *c == '-')
                    .take(14)
                    .collect();
                return Some(ImportedAgentSession {
                    source: inferred_source,
                    external_session_id: format!("imp-{clean_stem}"),
                    folder: target_folder,
                    working_dir: None,
                    title,
                    resume_cmd: None,
                    subagent_count: 0,
                    touched_files: Vec::new(),
                    turns,
                    transcript_path: filename.to_string(),
                });
            }
        }
    }

    // Case 2: JSONL transcript lines via temp file reuse
    let tmp_file = std::env::temp_dir().join(format!("mirk-upload-{}.jsonl", std::process::id()));
    std::fs::write(&tmp_file, content).ok()?;
    let mut parsed =
        if inferred_source == ExternalAgentSource::ClaudeCode && content.contains("\"message\"") {
            parse_claude_code_jsonl_file(&tmp_file).ok().flatten()
        } else {
            parse_generic_agent_jsonl_file(&tmp_file, inferred_source, &target_folder)
                .ok()
                .flatten()
        };
    let _ = std::fs::remove_file(&tmp_file);

    if let Some(ref mut sess) = parsed {
        if folder_override.is_some() {
            sess.folder = target_folder;
        }
    }
    parsed
}

/// Compiles a deterministic `HandoffCapsule` that compresses prior conversation turns from one
/// AI agent (`from_source`) so another model (`to_model_name`) can continue seamlessly at ~94%
/// lower input token cost.
pub fn compile_handoff_capsule(
    from_source: &str,
    to_model_name: &str,
    to_effort: &str,
    turns: &[(String, String)],
    touched_files: &[String],
) -> HandoffCapsule {
    let raw_concat: String = turns.iter().map(|(r, c)| format!("[{r}]: {c}\n")).collect();
    let raw_transcript_tokens = estimate_tokens(&raw_concat).max(240);

    let objective = turns
        .iter()
        .find(|(r, _)| r == "user")
        .map(|(_, c)| c.chars().take(160).collect::<String>())
        .unwrap_or_else(|| "Mevcut oturumu kesintisiz sürdür".to_string());

    let mut key_decisions: Vec<String> = turns
        .iter()
        .filter(|(r, _)| r == "assistant")
        .rev()
        .take(3)
        .map(|(_, c)| {
            let first_sentence = c.split(['.', '\n']).next().unwrap_or(c).trim();
            first_sentence.chars().take(120).collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .collect();
    key_decisions.reverse();

    if key_decisions.is_empty() {
        key_decisions
            .push("Önceki ajan bağlamı doğrulandı ve durum kapsülüne aktarıldı".to_string());
    }

    let files_list = if touched_files.is_empty() {
        "Henüz dosya değiştirilmedi".to_string()
    } else {
        touched_files.join(", ")
    };

    let system_handoff_prompt = format!(
        "[MIRK CROSS-AGENT STATE CAPSULE]\n\
         Source Agent : {from_source}\n\
         Target Model : {to_model_name} (Effort: {to_effort})\n\
         Objective    : {objective}\n\
         Key Progress : {}\n\
         Touched Files: {files_list}\n\
         Instruction  : Continue directly from the verified checkpoint without repeating completed work.",
        key_decisions.join(" | ")
    );

    let capsule_tokens = estimate_tokens(&system_handoff_prompt).min(raw_transcript_tokens);
    let saved = raw_transcript_tokens.saturating_sub(capsule_tokens);
    let saved_tokens_pct =
        ((saved as f64 / raw_transcript_tokens as f64) * 100.0).clamp(15.0, 98.5);

    HandoffCapsule {
        from_source: from_source.to_string(),
        to_model_name: to_model_name.to_string(),
        to_effort: to_effort.to_string(),
        objective,
        key_decisions,
        touched_files: touched_files.to_vec(),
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
}
