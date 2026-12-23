//! Which sessions of this computer were opened for another device: the phone, a browser or another
//! computer drives them, but they run here.
//!
//! Codex says so in its list. Claude Code and Antigravity only note it in files of their own, which
//! no documentation describes. They are read with care: whatever looks different than expected
//! means "not remote", and nothing but this one fact leaves this module.

use super::{file_stamp, AgentKind, FileStamp, SessionInfo};
use crate::providers::is_safe_session_id;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

/// A larger file is not one of Claude's records of a running program.
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

/// The ids of the sessions known to be remote. `listed` are those that the tool has just named; for
/// Claude Code the answer also holds others that run. Reads files, so it blocks.
pub fn remote_sessions(kind: AgentKind, home: &Path, listed: &[SessionInfo]) -> HashSet<String> {
    let mut remote: HashSet<String> = listed
        .iter()
        .filter(|session| session.remote)
        .map(|session| session.id.clone())
        .collect();
    match kind {
        AgentKind::Claude => {
            let chosen = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
            for folder in chosen.into_iter().chain([home.join(".claude")]) {
                remote.extend(claude_records(&folder.join("sessions")));
            }
        }
        AgentKind::Codex => {}
        AgentKind::Antigravity => {
            let chats = home.join(".gemini/antigravity-cli/conversations");
            let ids = listed.iter().map(|session| &session.id);
            remote.extend(
                ids.filter(|id| is_safe_session_id(id))
                    .filter(|id| antigravity_chat(&chats.join(format!("{id}.db"))))
                    .cloned(),
            );
        }
    }
    remote
}

/// Claude Code keeps a small `<pid>.json` for every running program. The key files next to them are
/// never opened.
fn claude_records(folder: &Path) -> Vec<String> {
    let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    files
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|end| end == "json"))
        .filter_map(|path| {
            let size = std::fs::metadata(&path).ok()?.len();
            let text =
                (size <= MAX_RECORD_BYTES).then(|| std::fs::read_to_string(&path).ok())??;
            let record: Value = serde_json::from_str(&text).ok()?;
            let text = |field: &str| record[field].as_str().filter(|text| !text.is_empty());
            text("bridgeSessionId")?;
            let id = text("sessionId").filter(|id| is_safe_session_id(id))?;
            Some(id.to_string())
        })
        .collect()
}

/// Whether the Antigravity chat with this transcript is a remote one. The chat itself is in
/// `conversations/<id>.db`, beside the `brain` folder that holds
/// `<id>/.system_generated/logs/transcript.jsonl`.
pub fn is_remote_antigravity_transcript(transcript: &Path) -> bool {
    let Some(chat) = transcript.ancestors().nth(3) else {
        return false;
    };
    let Some(id) = chat.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let places = chat.ancestors().skip(1).take(2);
    places
        .map(|place| place.join("conversations").join(format!("{id}.db")))
        .find(|chat| chat.is_file())
        .is_some_and(|chat| antigravity_chat(&chat))
}

/// Remembers the answer until the file changes, because scans repeat. A remote chat stays one.
fn antigravity_chat(db: &Path) -> bool {
    type Known = HashMap<PathBuf, ([FileStamp; 2], bool)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);

    let log = db.with_extension("db-wal");
    let now = [file_stamp(db), file_stamp(&log)];
    if now[0].is_none() {
        return false;
    }
    if let Some((then, remote)) = known().get(db) {
        if *remote || *then == now {
            return *remote;
        }
    }
    let in_log = now[1].is_some_and(|(_, length)| length > 0);
    let remote = match antigravity_mark(db, in_log) {
        Ok(remote) => remote,
        // Read again the next time.
        Err(err)
            if matches!(
                err.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::CannotOpen)
            ) =>
        {
            return false;
        }
        Err(_) => false,
    };
    known().insert(db.to_path_buf(), (now, remote));
    remote
}

/// Looks for `remote_control_details` in the description of the chat, and then in that of its steps.
/// The numbers are those of Antigravity 1.6.
fn antigravity_mark(db: &Path, in_log: bool) -> rusqlite::Result<bool> {
    const IN_CHAT: u64 = 23;
    const IN_STEP: u64 = 37;
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let chat = if in_log {
        Connection::open_with_flags(db, read_only)?
    } else {
        // Otherwise SQLite would create files of its own in Antigravity's folder.
        let address = format!("file:{}?immutable=1", address_of(db));
        Connection::open_with_flags(address, read_only | OpenFlags::SQLITE_OPEN_URI)?
    };
    let has = |query: &str, field: u64| -> rusqlite::Result<bool> {
        let mut query = chat.prepare(query)?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            if row.get_ref(0)?.as_blob().is_ok_and(|m| has_field(m, field)) {
                return Ok(true);
            }
        }
        Ok(false)
    };
    Ok(has("SELECT data FROM trajectory_metadata_blob", IN_CHAT)?
        || has("SELECT metadata FROM steps", IN_STEP)?)
}

/// A path as part of a `file:` address for SQLite.
fn address_of(path: &Path) -> String {
    let path = path.to_string_lossy();
    // `\\?\` is not known there.
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let path = match cfg!(windows) {
        true => path.replace('\\', "/"),
        false => path.to_string(),
    };
    let path = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    // `C:/x` needs a slash in front, and `//server/x` an empty server name.
    match path.starts_with('/') {
        true => format!("//{path}"),
        false => format!("///{path}"),
    }
}

/// Whether a protobuf message holds another message under this number. A message that cannot be read
/// to its end holds nothing.
fn has_field(message: &[u8], wanted: u64) -> bool {
    let (mut rest, mut found) = (message, false);
    while !rest.is_empty() {
        let Some((field, holds_message)) = next_field(&mut rest) else {
            return false;
        };
        found |= field == wanted && holds_message;
    }
    found
}

/// Steps over one field and returns its number, and whether it can be a message.
fn next_field(rest: &mut &[u8]) -> Option<(u64, bool)> {
    let tag = number(rest)?;
    let length = match tag & 7 {
        0 => {
            number(rest)?;
            0
        }
        1 => 8,
        2 => usize::try_from(number(rest)?).ok()?,
        5 => 4,
        _ => return None,
    };
    *rest = rest.get(length..)?;
    Some((tag >> 3, tag & 7 == 2))
}

fn number(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, tail) = rest.split_first()?;
        *rest = tail;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::SessionState;
    use super::*;

    fn folder() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("mirk-remote-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn listed(kind: AgentKind, id: &str, remote: bool) -> SessionInfo {
        SessionInfo {
            kind,
            id: id.into(),
            title: "Chat".into(),
            cwd: None,
            updated_at_ms: None,
            state: SessionState::Idle,
            open_elsewhere: false,
            remote,
        }
    }

    #[test]
    fn claude_notes_which_program_is_remote() {
        let folder = folder();
        let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();
        write(
            "1.json",
            r#"{"sessionId":"a","bridgeSessionId":"session_x"}"#,
        );
        write("2.json", r#"{"sessionId":"b","bridgeSessionId":""}"#);
        write("3.json", r#"{"sessionId":"c"}"#);
        write("4.json", r#"{"sessionId":["d"],"bridgeSessionId":7}"#);
        write("5.json", "half a rec");
        write(
            "6.key",
            r#"{"sessionId":"e","bridgeSessionId":"session_x"}"#,
        );
        assert_eq!(claude_records(&folder), ["a"]);
        assert!(claude_records(&folder.join("none")).is_empty());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn codex_says_it_in_its_list() {
        let list = [
            listed(AgentKind::Codex, "a", true),
            listed(AgentKind::Codex, "b", false),
        ];
        let remote = remote_sessions(AgentKind::Codex, Path::new("/none"), &list);
        assert_eq!(remote, HashSet::from(["a".to_string()]));
    }

    #[test]
    fn a_field_is_found_only_in_a_message_that_is_whole() {
        // Field 23 with a message, after a number, a text, and fixed lengths.
        let other = [0x08, 0x96, 0x01, 0x12, 2, b'h', b'i', 0x1d, 1, 2, 3, 4];
        let whole = [&other[..], &[0xba, 0x01, 2, 8, 1]].concat();
        assert!(has_field(&whole, 23));
        assert!(!has_field(&whole, 37));
        assert!(!has_field(&other, 23));
        assert!(!has_field(&whole[..whole.len() - 1], 23), "cut off");
        assert!(!has_field(&[0xb8, 0x01, 1], 23), "a number, no message");
        assert!(!has_field(
            b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff",
            23
        ));
    }

    #[test]
    fn antigravity_marks_a_chat_or_one_of_its_steps() {
        let home = folder();
        let cli = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(cli.join("conversations")).unwrap();
        let chat = |id: &str, about: &[u8], step: &[u8]| {
            let db = Connection::open(cli.join(format!("conversations/{id}.db"))).unwrap();
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS trajectory_metadata_blob (data BLOB);
                 CREATE TABLE IF NOT EXISTS steps (metadata BLOB);
                 DELETE FROM trajectory_metadata_blob; DELETE FROM steps;",
            )
            .unwrap();
            db.execute("INSERT INTO trajectory_metadata_blob VALUES (?1)", [about])
                .unwrap();
            db.execute("INSERT INTO steps VALUES (?1)", [step]).unwrap();
        };
        let plain: &[u8] = &[0x08, 1];
        chat("one", &[0xba, 0x01, 2, 8, 1], plain);
        chat("two", plain, &[0xaa, 0x02, 2, 8, 1]);
        chat("three", plain, plain);
        std::fs::write(cli.join("conversations/four.db"), "no database").unwrap();
        let list = ["one", "two", "three", "four", "five", "../one"]
            .map(|id| listed(AgentKind::Antigravity, id, false));
        let find = || remote_sessions(AgentKind::Antigravity, &home, &list);
        let expected = HashSet::from(["one".to_string(), "two".to_string()]);
        assert_eq!(find(), expected);
        assert_eq!(find(), expected, "from memory");
        let logs = |id: &str| cli.join(format!("brain/{id}/.system_generated/logs"));
        let of = |id: &str| is_remote_antigravity_transcript(&logs(id).join("transcript.jsonl"));
        assert!(of("one") && of("two"));
        assert!(!of("three") && !of("five"));

        // Used from the phone later on, while Antigravity has the file open.
        let open = Connection::open(cli.join("conversations/three.db")).unwrap();
        open.pragma_update(None, "journal_mode", "wal").unwrap();
        open.execute(
            "INSERT INTO steps VALUES (?1)",
            [&[0xaa_u8, 0x02, 2, 8, 1][..]],
        )
        .unwrap();
        assert!(of("three"));
        drop(open);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
