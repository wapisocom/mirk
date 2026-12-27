//! Reads the rows of a Claude Code transcript and keeps only what the importer uses.
//!
//! A session that Claude worked in for days can be hundreds of megabytes long, and nearly all of it
//! is what tools printed: the conversation itself is a megabyte or two. The file is read line by
//! line and the rest is skipped while parsing, so that only the conversation is ever in memory.

use crate::session_importer::{is_claude_plumbing, MAX_TRANSCRIPT_BYTES};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;
use std::io::{BufRead, Read};

/// The file holds more conversation than Mirk imports. Reading it again changes nothing until the
/// file changes, so those that read it often remember it.
#[derive(Debug, thiserror::Error)]
#[error("the conversation is larger than the {MAX_TRANSCRIPT_BYTES} byte import limit")]
pub struct TooLarge;

/// The rows of a transcript.
#[derive(Debug, Default)]
pub(crate) struct Rows {
    pub(crate) rows: Vec<Value>,
    /// Lines that are no JSON.
    pub(crate) bad_lines: usize,
}

/// Reads all rows. `limit` applies to what is kept, and to a single line.
pub(crate) fn read(mut reader: impl BufRead, limit: usize) -> anyhow::Result<Rows> {
    let mut read = Rows::default();
    let mut line = Vec::new();
    let (mut seen, mut kept) = (0, 0);
    loop {
        line.clear();
        let length = reader
            .by_ref()
            .take(limit as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if length == 0 {
            return Ok(read);
        }
        if length > limit {
            return Err(TooLarge.into());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Some(row) = parse(&line) else {
            read.bad_lines += 1;
            continue;
        };
        seen += length;
        kept += size(&row);
        // Many tiny rows need more memory than their text. A file below the limit always fits.
        if seen > limit && kept > limit {
            return Err(TooLarge.into());
        }
        read.rows.push(row);
    }
}

fn parse(line: &[u8]) -> Option<Value> {
    let mut row = match slim(line) {
        Ok(row) => row,
        // One stray byte must not lose the message.
        Err(_) if std::str::from_utf8(line).is_err() => {
            slim(String::from_utf8_lossy(line).as_bytes()).ok()?
        }
        Err(_) => return None,
    };
    if let Some(row) = row.as_object_mut().filter(|row| !is_shown(row)) {
        for body in ["message", "content"] {
            row.remove(body);
        }
    }
    if queued_prompt(&row).is_none() {
        if let Some(row) = row.as_object_mut() {
            row.remove("attachment");
        }
    }
    Some(row)
}

fn slim(line: &[u8]) -> serde_json::Result<Value> {
    let mut json = serde_json::Deserializer::from_slice(line);
    let row = Place::Row.deserialize(&mut json)?;
    json.end()?;
    Ok(row)
}

/// The same for a row that did not come from a file. `None` when it is no row at all.
pub(crate) fn slim_row(row: Value) -> Option<Value> {
    let row = Place::Row.deserialize(row).ok()?;
    row.is_object().then_some(row)
}

/// What the person wrote while Claude worked. Claude Code notes it as an attachment of that work, just
/// like its own news for Claude.
pub(crate) fn queued_prompt(row: &Value) -> Option<&Value> {
    let queued = row
        .get("attachment")
        .filter(|_| row["type"] == "attachment")?;
    let is_prompt = queued["type"] == "queued_command"
        && queued["isMeta"] != true
        && queued["commandMode"].as_str().unwrap_or("prompt") == "prompt";
    queued.get("prompt").filter(|_| is_prompt)
}

/// Whether the person says something new with this row, a message or a command. `None`: a note beside
/// one, which tells nothing about it.
pub(crate) fn begins_turn(row: &Value) -> Option<bool> {
    let is_hidden = |row: &Value| HIDDEN.iter().any(|flag| row[*flag] == true);
    match row["type"].as_str() {
        Some("attachment") if queued_prompt(row).is_none() => return None,
        Some("user") if is_hidden(row) => return None,
        Some("user") => {}
        _ => return Some(false),
    }
    let content = row["message"].get("content").unwrap_or(&row["content"]);
    let text = match content {
        Value::Array(parts) if parts.iter().any(|part| part["type"] == "tool_result") => {
            return Some(false);
        }
        Value::Array(parts) => parts.iter().find_map(|part| part["text"].as_str()),
        content => content.as_str(),
    };
    // Claude Code notes its own events as such rows too.
    let text = text.unwrap_or_default().trim_start();
    let is_command = ["<command-", "<bash-input>"]
        .iter()
        .any(|tag| text.starts_with(tag));
    Some(is_command || !is_claude_plumbing(text))
}

/// Rows that are not shown still hold the tree of the conversation together.
fn is_shown(row: &Map<String, Value>) -> bool {
    let is_message = matches!(
        row.get("type").and_then(Value::as_str),
        Some("user" | "assistant")
    );
    is_message
        && !HIDDEN
            .iter()
            .any(|flag| row.get(*flag) == Some(&Value::Bool(true)))
}

/// A row with one of these is not part of the visible conversation.
pub(crate) const HIDDEN: [&str; 4] = [
    "isSidechain",
    "isMeta",
    "isCompactSummary",
    "isVisibleInTranscriptOnly",
];

/// Roughly the memory a value takes.
fn size(value: &Value) -> usize {
    32 + match value {
        Value::String(text) => text.len(),
        Value::Array(items) => items.iter().map(size).sum(),
        Value::Object(fields) => fields.iter().map(|(key, v)| key.len() + size(v)).sum(),
        _ => 0,
    }
}

/// Where in a row a value stands.
#[derive(Debug, Clone, Copy)]
enum Place {
    Row,
    Message,
    /// The text of a message, or its parts.
    Content,
    Part,
    ToolInput,
    Attachment,
}

enum Keep {
    Whole,
    Inside(Place),
    Nothing,
}

impl Place {
    fn keep(self, field: &str) -> Keep {
        match (self, field) {
            // Without a `message`, the row itself is the message.
            (Self::Row | Self::Message, "content") => Keep::Inside(Self::Content),
            (Self::Row | Self::Message, "model" | "id") => Keep::Whole,
            (Self::Row, "message") => Keep::Inside(Self::Message),
            (Self::Row, "attachment") => Keep::Inside(Self::Attachment),
            (Self::Attachment, "prompt") => Keep::Inside(Self::Content),
            (Self::Attachment, "type" | "commandMode" | "isMeta") => Keep::Whole,
            (
                Self::Row,
                "type" | "uuid" | "parentUuid" | "logicalParentUuid" | "sessionId" | "cwd"
                | "timestamp" | "summary" | "aiTitle" | "ai_title" | "customTitle" | "title"
                | "bridgeSessionId",
            ) => Keep::Whole,
            (Self::Row, flag) if HIDDEN.contains(&flag) => Keep::Whole,
            (Self::Part, "type" | "text" | "name") => Keep::Whole,
            (Self::Part, "input") => Keep::Inside(Self::ToolInput),
            (Self::ToolInput, "file_path" | "path") => Keep::Whole,
            _ => Keep::Nothing,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Place {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, json: D) -> Result<Value, D::Error> {
        json.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Place {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a row of a transcript")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
        let mut kept = Map::new();
        while let Some(field) = fields.next_key::<String>()? {
            let value = match self.keep(&field) {
                Keep::Whole => fields.next_value()?,
                Keep::Inside(place) => fields.next_value_seed(place)?,
                Keep::Nothing => {
                    fields.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            kept.insert(field, value);
        }
        Ok(Value::Object(kept))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut kept = Vec::new();
        if let Self::Content = self {
            while let Some(part) = items.next_element_seed(Self::Part)? {
                // Of what a tool said and of an image it is only kept that they were there.
                let kinds = ["text", "tool_use", "tool_result", "image"];
                if kinds.iter().any(|kind| part["type"] == *kind) {
                    kept.push(part);
                }
            }
        } else {
            while items.next_element::<IgnoredAny>()?.is_some() {}
        }
        Ok(Value::Array(kept))
    }

    fn visit_str<E>(self, text: &str) -> Result<Value, E> {
        Ok(Value::String(text.to_string()))
    }

    // Numbers and the like have no meaning in these places.
    fn visit_bool<E>(self, _: bool) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(text: &str) -> Rows {
        read(text.as_bytes(), MAX_TRANSCRIPT_BYTES).unwrap()
    }

    #[test]
    fn only_the_conversation_is_kept() {
        let row = json!({"type": "assistant", "uuid": "b", "parentUuid": "a", "sessionId": "s",
            "toolUseResult": {"stdout": "x"}, "message": {"id": "m", "model": "opus", "usage": {},
            "content": [
                {"type": "text", "text": "Hi"},
                {"type": "tool_use", "name": "Write", "input": {"file_path": "a.rs", "content": "x"}},
                {"type": "tool_result", "content": "x"},
                {"type": "image", "source": {"data": "x"}}]}});
        let attachment = json!({"type": "attachment", "uuid": "c", "parentUuid": "b",
            "attachment": {"content": "x"}, "content": "x"});
        let hidden = json!({"type": "user", "uuid": "d", "isMeta": true,
            "message": {"content": "x"}});
        let read = rows(&format!("{row}\r\n\n{attachment}\n{hidden}\nno json\n7"));
        let expected = [
            json!({"type": "assistant", "uuid": "b", "parentUuid": "a", "sessionId": "s",
                "message": {"id": "m", "model": "opus", "content": [
                    {"type": "text", "text": "Hi"},
                    {"type": "tool_use", "name": "Write", "input": {"file_path": "a.rs"}},
                    {"type": "tool_result"},
                    {"type": "image"}]}}),
            json!({"type": "attachment", "uuid": "c", "parentUuid": "b"}),
            json!({"type": "user", "uuid": "d", "isMeta": true}),
            Value::Null,
        ];
        assert_eq!(read.rows, expected);
        assert_eq!(read.bad_lines, 1);
    }

    #[test]
    fn of_the_attachments_only_what_the_person_wrote_is_kept() {
        let row = |attachment: Value| json!({"type": "attachment", "attachment": attachment});
        let parts = json!([{"type": "text", "text": "Hi"}, {"type": "image", "source": "x"}]);
        let prompts = [
            json!({"type": "queued_command", "prompt": "Hi", "commandMode": "prompt", "x": "x"}),
            json!({"type": "queued_command", "prompt": parts}),
        ];
        let kept = prompts.map(|prompt| {
            let read = rows(&row(prompt).to_string());
            queued_prompt(&read.rows[0]).cloned()
        });
        let parts = json!([{"type": "text", "text": "Hi"}, {"type": "image"}]);
        assert_eq!(kept, [Some(json!("Hi")), Some(parts)]);
        for other in [
            json!({"type": "queued_command", "prompt": "x", "commandMode": "task-notification"}),
            json!({"type": "queued_command", "prompt": "x", "isMeta": true}),
            json!({"type": "file", "prompt": "x"}),
        ] {
            let read = rows(&row(other).to_string());
            assert_eq!(read.rows, [json!({"type": "attachment"})]);
        }
    }

    #[test]
    fn a_row_from_elsewhere_is_kept_the_same_way() {
        let row = json!({"type": "user", "uuid": "a", "sentAtMs": 5, "toolUseResult": "x",
            "message": {"role": "user", "content": [
                {"type": "text", "text": "Hi"}, {"type": "tool_result", "content": "x"}, 7]}});
        let kept = json!({"type": "user", "uuid": "a",
            "message": {"content": [{"type": "text", "text": "Hi"}, {"type": "tool_result"}]}});
        assert_eq!(slim_row(row), Some(kept));
        for none in [json!("text"), json!(7), json!([]), Value::Null] {
            assert_eq!(slim_row(none), None);
        }
    }

    #[test]
    fn a_stray_byte_does_not_lose_the_message() {
        let mut line = br#"{"type":"user","message":{"content":"caf"#.to_vec();
        line.extend_from_slice(b"\xff\"}}\n{\"half");
        let read = read(line.as_slice(), 1000).unwrap();
        assert_eq!(read.rows[0]["message"]["content"], "caf\u{fffd}");
        assert_eq!((read.rows.len(), read.bad_lines), (1, 1));
    }

    #[test]
    fn the_limit_counts_what_is_kept() {
        let printed = json!({"type": "user", "toolUseResult": "x".repeat(600)}).to_string();
        let said = json!({"type": "user", "message": {"content": "x".repeat(600)}}).to_string();
        let many = |line: &str| read(format!("{line}\n").repeat(3).as_bytes(), 1000);
        assert_eq!(many(&printed).unwrap().rows.len(), 3);
        assert!(many(&said).unwrap_err().is::<TooLarge>());
        // Below the limit nothing is refused, however many rows there are.
        let tiny = r#"{"type":"user"}"#;
        assert_eq!(
            read(format!("{tiny}\n").repeat(60).as_bytes(), 1000)
                .unwrap()
                .rows
                .len(),
            60
        );
        assert!(read("x".repeat(1001).as_bytes(), 1000)
            .unwrap_err()
            .is::<TooLarge>());
    }
}
