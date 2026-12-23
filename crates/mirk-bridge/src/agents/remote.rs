//! Which sessions of this computer were opened for another device: the phone, a browser or another
//! computer drives them, but they run here.
//!
//! Codex says so in its list. Claude Code and Antigravity only note it in files of their own, which
//! no documentation describes. They are read with care: whatever looks different than expected
//! means "not remote". Only this fact leaves this module, with the session's name in Claude's list
//! of remote sessions, and the folder of an Antigravity chat, which is noted at the same place.

use super::{claude_cloud::bare_id, file_stamp, AgentKind, FileStamp, SessionInfo};
use crate::providers::is_safe_session_id;
use crate::session_importer::file_uri_to_path;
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
            for folder in claude_folders(home) {
                let records = claude_records(&folder.join("sessions"));
                remote.extend(records.into_iter().map(|(id, _)| id));
            }
        }
        AgentKind::Codex => {}
        AgentKind::Antigravity => {
            let chats = home.join(".gemini/antigravity-cli/conversations");
            let ids = listed.iter().map(|session| &session.id);
            remote.extend(
                ids.filter(|id| is_safe_session_id(id))
                    .filter(|id| antigravity_chat(&chats.join(format!("{id}.db"))).remote)
                    .cloned(),
            );
        }
    }
    remote
}

/// The Claude Code sessions that run on this computer and are open to another device: their ids,
/// each with its names in Claude's list of remote sessions, without prefix. Reads files, so it
/// blocks.
pub fn running_claude_bridges(home: &Path) -> HashMap<String, Vec<String>> {
    let mut running = HashMap::new();
    for folder in claude_folders(home) {
        add_claude_bridges(&folder, &mut running);
    }
    running
}

/// Like [`running_claude_bridges`], for one folder of Claude Code (`.claude`).
pub(crate) fn add_claude_bridges(folder: &Path, running: &mut HashMap<String, Vec<String>>) {
    for (id, bridge) in claude_records(&folder.join("sessions")) {
        // A name of another form still says "remote", but nothing can be found with it.
        if let Some(bridge) = bare_id(&bridge) {
            let known = running.entry(id).or_default();
            if !known.iter().any(|name| name == bridge) {
                known.push(bridge.to_string());
            }
        }
    }
}

fn claude_folders(home: &Path) -> impl Iterator<Item = PathBuf> {
    let chosen = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    chosen.into_iter().chain([home.join(".claude")])
}

/// Claude Code keeps a small `<pid>.json` for every running program. Returns the ids of the remote
/// ones, each with its remote name. The key files next to them are never opened.
fn claude_records(folder: &Path) -> Vec<(String, String)> {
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
            let bridge = text("bridgeSessionId")?;
            let id = text("sessionId").filter(|id| is_safe_session_id(id))?;
            Some((id.to_string(), bridge.to_string()))
        })
        .collect()
}

/// What Antigravity's database says about a chat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AntigravityChat {
    pub(crate) remote: bool,
    /// The folder it works in, when there is exactly one.
    pub(crate) folder: Option<String>,
}

/// Whether the Antigravity chat with this transcript is a remote one.
pub fn is_remote_antigravity_transcript(transcript: &Path) -> bool {
    antigravity_chat_of(transcript).remote
}

/// The chat of a transcript is in `conversations/<id>.db`, beside the `brain` folder that holds
/// `<id>/.system_generated/logs/transcript.jsonl`. Reads files, so it blocks.
pub(crate) fn antigravity_chat_of(transcript: &Path) -> AntigravityChat {
    let chat = transcript.ancestors().nth(3);
    let id = chat.and_then(|chat| chat.file_name()?.to_str());
    let (Some(chat), Some(id)) = (chat, id) else {
        return AntigravityChat::default();
    };
    let places = chat.ancestors().skip(1).take(2);
    places
        .map(|place| place.join("conversations").join(format!("{id}.db")))
        .find(|chat| chat.is_file())
        .map(|chat| antigravity_chat(&chat))
        .unwrap_or_default()
}

/// Remembers the answer until the file changes, because scans repeat. A remote chat stays one.
fn antigravity_chat(db: &Path) -> AntigravityChat {
    type Known = HashMap<PathBuf, ([FileStamp; 2], AntigravityChat)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);

    let log = db.with_extension("db-wal");
    let now = [file_stamp(db), file_stamp(&log)];
    if now[0].is_none() {
        return AntigravityChat::default();
    }
    let before = known().get(db).cloned();
    if let Some((then, chat)) = &before {
        if *then == now || (chat.remote && chat.folder.is_some()) {
            return chat.clone();
        }
    }
    let before = before.map(|(_, chat)| chat).unwrap_or_default();
    let in_log = now[1].is_some_and(|(_, length)| length > 0);
    let mut chat = match read_antigravity_chat(db, in_log) {
        Ok(chat) => chat,
        // Read again the next time.
        Err(err)
            if matches!(
                err.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::CannotOpen)
            ) =>
        {
            return before;
        }
        Err(_) => AntigravityChat::default(),
    };
    chat.remote |= before.remote;
    known().insert(db.to_path_buf(), (now, chat.clone()));
    chat
}

/// Looks for `remote_control_details` in the description of the chat, and then in that of its steps.
/// The numbers are those of Antigravity 1.6.
fn read_antigravity_chat(db: &Path, in_log: bool) -> rusqlite::Result<AntigravityChat> {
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
    let mut found = AntigravityChat::default();
    {
        let mut query = chat.prepare("SELECT data FROM trajectory_metadata_blob")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            if let Ok(about) = row.get_ref(0)?.as_blob() {
                found.remote |= has_field(about, IN_CHAT);
                found.folder = found.folder.or_else(|| folder_in(about));
            }
        }
    }
    if !found.remote {
        let mut query = chat.prepare("SELECT metadata FROM steps")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            if row
                .get_ref(0)?
                .as_blob()
                .is_ok_and(|m| has_field(m, IN_STEP))
            {
                found.remote = true;
                break;
            }
        }
    }
    Ok(found)
}

/// The folder in the description of a chat. It is there twice: in the list of the chat's folders and
/// as the main one. Only when both are the same, and it is the only one, it is certain.
fn folder_in(about: &[u8]) -> Option<String> {
    const FOLDERS: u64 = 1;
    const ADDRESS: u64 = 1;
    const MAIN: u64 = 7;
    let about = fields(about)?;
    let all = |wanted: u64| {
        let messages = about.iter().filter(move |(field, _)| *field == wanted);
        messages.map(|(_, message)| *message).collect::<Vec<_>>()
    };
    let ([folder], [main]) = (&all(FOLDERS)[..], &all(MAIN)[..]) else {
        return None;
    };
    let folder = fields(folder)?;
    let (_, address) = folder.iter().find(|(field, _)| *field == ADDRESS)?;
    let path = |address: &[u8]| {
        let address = std::str::from_utf8(address).ok()?;
        // With only two slashes the folder is on another computer.
        let path = Some(address).filter(|a| a.starts_with("file:///"));
        let path = file_uri_to_path(path?);
        Some(match path.as_bytes() {
            // As the other tools write it, so that their chats of one folder are together.
            [drive, b':', b'/', ..] if drive.is_ascii_alphabetic() => {
                let drive = char::from(drive.to_ascii_uppercase());
                format!("{drive}{}", path[1..].replace('/', "\\"))
            }
            _ => path,
        })
    };
    path(address).filter(|folder| path(main).as_ref() == Some(folder))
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
    fields(message).is_some_and(|fields| fields.iter().any(|(field, _)| *field == wanted))
}

/// The messages and texts in a protobuf message, with their numbers.
fn fields(message: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let (mut rest, mut found) = (message, Vec::new());
    while !rest.is_empty() {
        let (field, message) = next_field(&mut rest)?;
        found.extend(message.map(|message| (field, message)));
    }
    Some(found)
}

/// Steps over one field and returns its number, and its content if it can be a message.
fn next_field<'a>(rest: &mut &'a [u8]) -> Option<(u64, Option<&'a [u8]>)> {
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
    let (content, tail) = rest.split_at_checked(length)?;
    *rest = tail;
    Some((tag >> 3, (tag & 7 == 2).then_some(content)))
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
        let remote = ("a".to_string(), "session_x".to_string());
        assert_eq!(claude_records(&folder), [remote]);
        assert!(claude_records(&folder.join("none")).is_empty());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn running_claude_sessions_have_names_without_a_prefix() {
        let folder = folder();
        std::fs::create_dir_all(folder.join("sessions")).unwrap();
        for (n, id, bridge) in [
            (1, "a", "cse_01Ab"),
            (2, "a", "session_01Ab"),
            (3, "a", "cse_02Cd"),
            (4, "b", "new form"),
        ] {
            let record = serde_json::json!({"sessionId": id, "bridgeSessionId": bridge});
            let file = folder.join(format!("sessions/{n}.json"));
            std::fs::write(file, record.to_string()).unwrap();
        }
        let mut running = HashMap::new();
        add_claude_bridges(&folder, &mut running);
        let mut names = running.remove("a").unwrap();
        names.sort();
        assert_eq!(names, ["01Ab", "02Cd"]);
        assert!(running.is_empty());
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

    /// The part of a chat's description that names its folders.
    fn about(folders: &[&str], main: Option<&str>) -> Vec<u8> {
        let text = |field: u8, text: &[u8]| {
            [&[field << 3 | 2, u8::try_from(text.len()).unwrap()], text].concat()
        };
        let folders = folders.iter().map(|f| text(1, &text(1, f.as_bytes())));
        let main = main.map(|main| text(7, main.as_bytes()));
        folders.chain(main).flatten().collect()
    }

    #[test]
    fn the_folder_of_an_antigravity_chat_is_used_only_when_it_is_certain() {
        let folder = |folders: &[&str], main| folder_in(&about(folders, main));
        assert_eq!(
            folder(
                &["file:///c:/Work/My%20app"],
                Some("file:///c%3A/Work/My%20app")
            )
            .as_deref(),
            Some(r"C:\Work\My app")
        );
        let unix = "file:///home/me/app";
        assert_eq!(folder(&[unix], Some(unix)).as_deref(), Some("/home/me/app"));
        assert_eq!(folder(&[unix], None), None);
        assert_eq!(folder(&[unix], Some("file:///home/me/other")), None);
        assert_eq!(folder(&[unix, "file:///home/me/other"], Some(unix)), None);
        let elsewhere = "file://server/app";
        assert_eq!(folder(&[elsewhere], Some(elsewhere)), None);
        let whole = about(&[unix], Some(unix));
        assert_eq!(folder_in(&whole[..whole.len() - 1]), None, "cut off");
        assert_eq!(folder_in(b""), None);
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
