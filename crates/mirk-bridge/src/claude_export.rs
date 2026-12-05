//! Importer for the official Claude app data export (claude.ai / Claude Desktop →
//! Settings → Privacy → Export data). The export is a ZIP archive containing
//! `conversations.json`: an array of conversations, each with `chat_messages`.
//!
//! Only the user's own export file is read — Mirk never talks to claude.ai and never
//! touches the desktop app's session cookies.

use crate::session_importer::{
    redact_sensitive_text, ExternalAgentSource, ImportedAgentSession, ImportedTurn,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::io::{Cursor, Read};

/// Upper bound for the decompressed `conversations.json` (protects against zip bombs).
const MAX_CONVERSATIONS_JSON_BYTES: u64 = 1024 * 1024 * 1024;
/// Very long single messages (pasted logs, files) are clipped to keep the UI responsive.
const MAX_MESSAGE_CHARS: usize = 60_000;

pub const CLAUDE_APP_FOLDER: &str = "Claude app";

#[derive(Debug, Deserialize)]
struct ExportConversation {
    uuid: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    chat_messages: Vec<ExportMessage>,
}

#[derive(Debug, Deserialize)]
struct ExportMessage {
    #[serde(default)]
    sender: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    content: Vec<ExportContentBlock>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    attachments: Vec<ExportAttachment>,
    #[serde(default)]
    files: Vec<ExportAttachment>,
}

#[derive(Debug, Deserialize)]
struct ExportContentBlock {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExportAttachment {
    #[serde(default)]
    file_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ExportPayload {
    Many(Vec<ExportConversation>),
    One(Box<ExportConversation>),
}

/// Parses an uploaded Claude export: either the ZIP archive as downloaded from the
/// export e-mail, or the extracted `conversations.json`.
pub fn parse_claude_export_bytes(bytes: &[u8]) -> Result<Vec<ImportedAgentSession>> {
    if bytes.starts_with(b"PK") {
        let json = read_conversations_json_from_zip(bytes)?;
        return parse_claude_export_json(&json);
    }
    let text =
        std::str::from_utf8(bytes).context("The file is neither a ZIP archive nor UTF-8 JSON")?;
    parse_claude_export_json(text)
}

fn read_conversations_json_from_zip(bytes: &[u8]) -> Result<String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).context("Could not open the ZIP archive")?;
    let index = (0..archive.len())
        .find(|&i| {
            archive
                .name_for_index(i)
                .map(|n| {
                    let base = n.rsplit(['/', '\\']).next().unwrap_or(n);
                    base.eq_ignore_ascii_case("conversations.json")
                })
                .unwrap_or(false)
        })
        .context("conversations.json was not found in the ZIP. Use the archive from Claude's 'Export data' e-mail.")?;
    let entry = archive.by_index(index)?;
    let mut out = String::new();
    entry
        .take(MAX_CONVERSATIONS_JSON_BYTES)
        .read_to_string(&mut out)
        .context("conversations.json could not be read as UTF-8 text")?;
    Ok(out)
}

/// Parses the `conversations.json` text of a Claude export.
pub fn parse_claude_export_json(text: &str) -> Result<Vec<ImportedAgentSession>> {
    let payload: ExportPayload = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("This JSON is not a Claude conversations export (expected `chat_messages`)")?;
    let conversations = match payload {
        ExportPayload::Many(v) => v,
        ExportPayload::One(c) => vec![*c],
    };
    Ok(conversations
        .into_iter()
        .filter_map(conversation_to_session)
        .collect())
}

fn message_text(msg: &ExportMessage) -> String {
    let mut parts: Vec<String> = msg
        .content
        .iter()
        .filter(|b| b.kind == "text" || b.kind.is_empty())
        .filter_map(|b| b.text.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(ToString::to_string)
        .collect();
    if parts.is_empty() {
        if let Some(t) = msg.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            parts.push(t.to_string());
        }
    }
    let names: Vec<&str> = msg
        .attachments
        .iter()
        .chain(msg.files.iter())
        .filter_map(|a| a.file_name.as_deref())
        .filter(|n| !n.trim().is_empty())
        .collect();
    if !names.is_empty() {
        parts.push(format!("📎 {}", names.join(", ")));
    }
    let joined = parts.join("\n\n");
    if joined.chars().count() > MAX_MESSAGE_CHARS {
        let clipped: String = joined.chars().take(MAX_MESSAGE_CHARS).collect();
        format!("{clipped}\n\n… (message clipped)")
    } else {
        joined
    }
}

fn conversation_to_session(conv: ExportConversation) -> Option<ImportedAgentSession> {
    if conv.uuid.trim().is_empty() {
        return None;
    }
    let turns: Vec<ImportedTurn> = conv
        .chat_messages
        .iter()
        .filter_map(|m| {
            let role = match m.sender.as_str() {
                "human" | "user" => "user",
                "assistant" => "assistant",
                _ => return None,
            };
            let content = message_text(m);
            if content.is_empty() {
                return None;
            }
            Some(ImportedTurn {
                role: role.to_string(),
                content: redact_sensitive_text(&content),
                model_hint: (role == "assistant").then(|| "Claude".to_string()),
                tool_actions: Vec::new(),
                timestamp: m.created_at.clone().or_else(|| conv.created_at.clone()),
            })
        })
        .collect();
    if turns.is_empty() {
        return None;
    }
    let title = conv
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            turns
                .iter()
                .find(|t| t.role == "user")
                .map(|t| {
                    t.content
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(60)
                        .collect()
                })
                .filter(|s: &String| !s.trim().is_empty())
                .unwrap_or_else(|| "Claude chat".to_string())
        });
    Some(ImportedAgentSession {
        source: ExternalAgentSource::ClaudeApp,
        external_session_id: format!("ca-{}", conv.uuid.trim()),
        folder: CLAUDE_APP_FOLDER.to_string(),
        working_dir: None,
        title,
        resume_cmd: None,
        subagent_count: 0,
        touched_files: Vec::new(),
        turns,
        transcript_path: "claude-export:conversations.json".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const SAMPLE: &str = r#"[
      {
        "uuid": "5f1c2d3e-0000-4000-8000-000000000001",
        "name": "Rust lifetimes",
        "created_at": "2026-11-01T10:00:00Z",
        "chat_messages": [
          {"sender": "human", "text": "Explain lifetimes", "content": [{"type": "text", "text": "Explain lifetimes"}], "created_at": "2026-11-01T10:00:01Z", "attachments": [], "files": []},
          {"sender": "assistant", "text": "", "content": [{"type": "text", "text": "A lifetime is a scope."}, {"type": "tool_use"}], "created_at": "2026-11-01T10:00:05Z"}
        ]
      },
      {"uuid": "5f1c2d3e-0000-4000-8000-000000000002", "name": "", "chat_messages": []},
      {
        "uuid": "5f1c2d3e-0000-4000-8000-000000000003",
        "name": "",
        "chat_messages": [
          {"sender": "human", "text": "my key is sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789", "attachments": [{"file_name": "notes.txt"}]}
        ]
      }
    ]"#;

    #[test]
    fn parses_conversations_json() {
        let sessions = parse_claude_export_json(SAMPLE).expect("parse");
        assert_eq!(sessions.len(), 2, "empty conversations are skipped");
        let first = &sessions[0];
        assert_eq!(first.source, ExternalAgentSource::ClaudeApp);
        assert_eq!(first.title, "Rust lifetimes");
        assert_eq!(first.folder, CLAUDE_APP_FOLDER);
        assert_eq!(first.turns.len(), 2);
        assert_eq!(first.turns[0].role, "user");
        assert_eq!(first.turns[1].content, "A lifetime is a scope.");
        assert!(first.external_session_id.starts_with("ca-"));

        let second = &sessions[1];
        assert!(second.title.starts_with("my key is"));
        assert!(!second.turns[0].content.contains("abcdefghijklmnop"));
        assert!(second.turns[0].content.contains("notes.txt"));
    }

    #[test]
    fn parses_zip_archive() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("users.json", opts).unwrap();
            zw.write_all(b"[]").unwrap();
            zw.start_file("data-2026/conversations.json", opts).unwrap();
            zw.write_all(SAMPLE.as_bytes()).unwrap();
            zw.finish().unwrap();
        }
        let sessions = parse_claude_export_bytes(buf.get_ref()).expect("zip parse");
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn rejects_unrelated_files() {
        assert!(parse_claude_export_bytes(b"{\"hello\": 1}").is_err());
        assert!(parse_claude_export_bytes(&[0xff, 0xfe, 0x00]).is_err());
    }
}
