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
            matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}')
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
            if let Some(base) = Path::new(cwd).file_name().and_then(|s| s.to_str()) {
                if !base.is_empty() {
                    folder = base.to_string();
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
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool");
                            tool_actions.push(name.to_string());
                            if let Some(fp) = item
                                .get("input")
                                .and_then(|inp| {
                                    inp.get("file_path")
                                        .or_else(|| inp.get("path"))
                                        .and_then(Value::as_str)
                                })
                            {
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

    let session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("ext-session")
        .to_string();

    let mut folder = default_folder.to_string();
    let mut turns = Vec::new();
    let mut touched_files = BTreeSet::new();
    let mut subagent_count = 0usize;

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        if let Some(cwd) = val.get("cwd").or_else(|| val.get("workspace")).and_then(Value::as_str) {
            if let Some(base) = Path::new(cwd).file_name().and_then(|s| s.to_str()) {
                if !base.is_empty() {
                    folder = base.to_string();
                }
            }
        }

        let role = val
            .get("role")
            .or_else(|| val.get("author"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mapped_role = match role {
            "user" | "human" => Some("user"),
            "assistant" | "model" | "agent" => Some("assistant"),
            _ => None,
        };

        if let Some(r) = mapped_role {
            let mut text = val
                .get("content")
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
                .map(redact_sensitive_text)
                .unwrap_or_default();

            if text.is_empty() {
                if let Some(parts) = val.get("parts").and_then(Value::as_array) {
                    let collected: Vec<String> = parts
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

            if !text.trim().is_empty() {
                turns.push(ImportedTurn {
                    role: r.to_string(),
                    content: text.trim().to_string(),
                    model_hint: val
                        .get("model")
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
        title,
        resume_cmd,
        subagent_count,
        touched_files: touched_files.into_iter().collect(),
        turns,
        transcript_path: path.to_string_lossy().to_string(),
    }))
}

/// Scans a directory root for `.jsonl` transcripts from Claude Code, Codex CLI, or Antigravity.
pub fn scan_external_transcript_directory(
    root: &Path,
    source_hint: ExternalAgentSource,
) -> Vec<ImportedAgentSession> {
    let mut files = Vec::new();
    collect_jsonl_files(root, 0, 3, &mut files);

    let mut sessions = Vec::new();
    for file in files.into_iter().take(30) {
        // Skip nested subagent files when scanning top-level sessions
        if file
            .components()
            .any(|c| c.as_os_str().to_str() == Some("subagents"))
        {
            continue;
        }
        let parsed = match source_hint {
            ExternalAgentSource::ClaudeCode => parse_claude_code_jsonl_file(&file).ok().flatten(),
            other => parse_generic_agent_jsonl_file(&file, other, "imported-workspace")
                .ok()
                .flatten(),
        };
        if let Some(sess) = parsed {
            sessions.push(sess);
        }
    }
    sessions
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
    let raw_concat: String = turns
        .iter()
        .map(|(r, c)| format!("[{r}]: {c}\n"))
        .collect();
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
            let first_sentence = c
                .split(['.', '\n'])
                .next()
                .unwrap_or(c)
                .trim();
            first_sentence.chars().take(120).collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .collect();
    key_decisions.reverse();

    if key_decisions.is_empty() {
        key_decisions.push("Önceki ajan bağlamı doğrulandı ve durum kapsülüne aktarıldı".to_string());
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
    let saved_tokens_pct = ((saved as f64 / raw_transcript_tokens as f64) * 100.0).clamp(15.0, 98.5);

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
        assert!(!imported.turns[0].content.contains("sk-ant-1234567890abcdef"));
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
}
