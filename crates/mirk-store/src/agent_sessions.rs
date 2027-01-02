//! Which session of Claude Code, Codex or Antigravity belongs to which chat.
//!
//! A chat remembers the last session of every tool that answered in it, so that the tool continues
//! where it was. This lives in `linked_external_sessions` next to the plain session ids, which the
//! history import skips, as `<tool>:<session id>`. The table is the one older versions know.

use super::*;

fn key(tool: &str, session_id: &str) -> String {
    format!("{tool}:{session_id}")
}

/// Tool and session of a terminal command. Only these two forms continue a session: a chat can also
/// hold others, such as `codex cloud apply <task>` from version 0.7.5.
fn session_of_command(resume_cmd: &str) -> Option<(&str, &str)> {
    let words: Vec<&str> = resume_cmd.split_whitespace().collect();
    let (tool, id) = match words[..] {
        ["claude", "--resume", id] => ("claude", id),
        ["codex", "resume", id] => ("codex", id),
        _ => return None,
    };
    (!id.starts_with('-')).then_some((tool, id))
}

/// The session in which a tool goes on in a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSession {
    pub id: String,
    /// When Mirk's first turn ran in it. `None`: none did, the chat only knows it from the import
    /// or from an older version.
    pub since: Option<String>,
}

fn put_link(tx: &Transaction<'_>, external_id: &str, thread_id: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO linked_external_sessions (external_session_id, thread_id, created_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(external_session_id) DO UPDATE SET
            thread_id = excluded.thread_id, created_at = excluded.created_at",
        params![external_id, thread_id, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

/// The session of a tool. The time stays that of the first turn, also when the chat goes on in it.
fn put_tool_link(tx: &Transaction<'_>, tool: &str, id: &str, thread_id: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO linked_external_sessions (external_session_id, thread_id, created_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(external_session_id) DO UPDATE SET
            created_at = CASE WHEN thread_id = excluded.thread_id
                              THEN created_at ELSE excluded.created_at END,
            thread_id = excluded.thread_id",
        params![key(tool, id), thread_id, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

pub(crate) fn agent_session_in(
    conn: &Connection,
    thread_id: &str,
    tool: &str,
) -> Result<Option<AgentSession>> {
    let linked = conn
        .query_row(
            "SELECT substr(external_session_id, length(?2) + 1), created_at
               FROM linked_external_sessions
              WHERE thread_id = ?1 AND substr(external_session_id, 1, length(?2)) = ?2
              ORDER BY created_at DESC, rowid DESC LIMIT 1",
            params![thread_id, key(tool, "")],
            |r| {
                Ok(AgentSession {
                    id: r.get(0)?,
                    since: Some(r.get(1)?),
                })
            },
        )
        .optional()?;
    if linked.is_some() {
        return Ok(linked);
    }
    // An imported chat, or one from before version 0.8.
    let resume_cmd: Option<String> = conn
        .query_row(
            "SELECT resume_cmd FROM chat_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(resume_cmd
        .as_deref()
        .and_then(session_of_command)
        .filter(|(of, _)| *of == tool)
        .map(|(_, id)| AgentSession {
            id: id.to_string(),
            since: None,
        }))
}

fn thread_of_session_in(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT thread_id FROM (
                SELECT thread_id, 0 AS place FROM linked_external_sessions
                 WHERE external_session_id = ?1
                UNION ALL
                SELECT thread_id, 1 FROM chat_threads WHERE external_session_id = ?1
             ) AS chat
             ORDER BY place, EXISTS(SELECT 1 FROM chat_parts p
                                     WHERE p.thread_id = chat.thread_id AND p.part = 'same')
             LIMIT 1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn remote_key(tool: &str, session_id: &str) -> String {
    format!("remote:{}", key(tool, session_id))
}

/// A session that was opened for another device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMark {
    pub tool: String,
    pub id: String,
    /// What the vendor's list of remote sessions calls it, as far as this is known. It gets a new
    /// name whenever it is opened to another device.
    pub names: Vec<String>,
}

/// Others would not survive being kept in one line.
fn is_plain(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The chat that this session has marked as remote, and the session's names in the vendor's list.
fn remote_mark_in(
    conn: &Connection,
    tool: &str,
    session_id: &str,
) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT thread_id, imported_title FROM imported_sources WHERE external_session_id = ?1",
            params![remote_key(tool, session_id)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The vendor's list also names sessions that have no chat, and they must not look like those of
/// another computer. Each name becomes a row of the deleted sessions,
/// `remote:<tool>:<session id>:<name>`, which means nothing to older versions. `mark`: the part
/// before the name. Returns how many names are new.
fn keep_names<'a>(
    conn: &Connection,
    mark: &str,
    names: impl Iterator<Item = &'a str>,
    now: &str,
) -> Result<usize> {
    let mut new = 0;
    for name in names {
        let row = format!("{mark}:{name}");
        let known: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM deleted_external_sessions WHERE external_session_id = ?1)",
            params![row],
            |r| r.get(0),
        )?;
        // Mostly it is known, and reading alone keeps nobody waiting.
        if !known {
            new += conn.execute(
                "INSERT OR IGNORE INTO deleted_external_sessions (external_session_id, deleted_at)
                 VALUES (?1, ?2)",
                params![row, now],
            )?;
        }
    }
    Ok(new)
}

/// Before the chat is deleted, and its marks with it.
pub(crate) fn keep_remote_names(conn: &Connection, thread_id: &str, now: &str) -> Result<()> {
    let marks: Vec<(String, String)> = conn
        .prepare(
            "SELECT external_session_id, imported_title FROM imported_sources
              WHERE thread_id = ?1 AND external_session_id GLOB 'remote:*'",
        )?
        .query_map(params![thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (mark, names) in marks {
        let names = names.split(',').filter(|name| !name.is_empty());
        keep_names(conn, &mark, names, now)?;
    }
    Ok(())
}

impl MirkStore {
    /// Mirk's turn runs in this session, so the history import must not make a chat of it. With
    /// `resume_cmd` it becomes the session in which the chat goes on; an empty command means that
    /// there is none for a terminal. `new`: the session began with this turn.
    pub fn link_agent_session(
        &self,
        thread_id: &str,
        tool: &str,
        session_id: &str,
        resume_cmd: Option<&str>,
        new: bool,
    ) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT external_session_id, resume_cmd FROM chat_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_id, old_cmd)) = before else {
            // Deleted while the turn ran: the import must not bring the chat back.
            tx.execute(
                "INSERT OR IGNORE INTO deleted_external_sessions (external_session_id, deleted_at)
                 VALUES (?1, ?2)",
                params![session_id, Utc::now().to_rfc3339()],
            )?;
            tx.commit()?;
            return Ok(());
        };
        if new {
            // The import may have been faster and made a chat of its own.
            let copies: Vec<String> = tx
                .prepare(
                    "SELECT thread_id FROM chat_threads t
                      WHERE external_session_id = ?1 AND thread_id <> ?2
                        AND NOT EXISTS (SELECT 1 FROM chat_messages m
                                         WHERE m.thread_id = t.thread_id
                                           AND m.external_message_key IS NULL)",
                )?
                .query_map(params![session_id, thread_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for copy in copies {
                Self::delete_thread_in_tx(&tx, &copy, false)?;
            }
        }
        if let Some(resume_cmd) = resume_cmd {
            if let Some(old_id) = old_id.filter(|id| id != session_id) {
                // The chat loses sight of this session below. It still belongs to it.
                put_link(&tx, &old_id, thread_id)?;
                let old_tool = old_cmd.as_deref().and_then(session_of_command);
                if let Some((old_tool, _)) = old_tool.filter(|(old, _)| *old != tool) {
                    tx.execute(
                        "INSERT INTO linked_external_sessions
                            (external_session_id, thread_id, created_at)
                         VALUES (?1, ?2, ?3) ON CONFLICT(external_session_id) DO NOTHING",
                        params![key(old_tool, &old_id), thread_id, Utc::now().to_rfc3339()],
                    )?;
                }
            }
            // A session belongs to one chat.
            tx.execute(
                "UPDATE chat_threads SET external_session_id = NULL, resume_cmd = NULL
                  WHERE external_session_id = ?1 AND thread_id <> ?2",
                params![session_id, thread_id],
            )?;
            tx.execute(
                "UPDATE chat_threads SET external_session_id = ?2, resume_cmd = NULLIF(?3, '')
                  WHERE thread_id = ?1",
                params![thread_id, session_id, resume_cmd],
            )?;
            put_tool_link(&tx, tool, session_id, thread_id)?;
        }
        put_link(&tx, session_id, thread_id)?;
        tx.commit()?;
        Ok(())
    }

    /// The session in which `tool` last answered in this chat.
    pub fn agent_session_of(&self, thread_id: &str, tool: &str) -> Result<Option<String>> {
        Ok(self
            .agent_session(thread_id, tool)?
            .map(|session| session.id))
    }

    pub fn agent_session(&self, thread_id: &str, tool: &str) -> Result<Option<AgentSession>> {
        agent_session_in(&self.lock(), thread_id, tool)
    }

    /// What the tool itself called an imported session, whatever its chat is called now.
    pub fn source_title(&self, external_session_id: &str) -> Result<Option<String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare_cached(
            "SELECT imported_title FROM imported_sources WHERE external_session_id = ?1",
        )?;
        let title: Option<Option<String>> = stmt
            .query_row([external_session_id], |r| r.get(0))
            .optional()?;
        Ok(title.flatten().filter(|title| !title.is_empty()))
    }

    /// True when Mirk itself has run a turn in this session, or its chat has moved on from it.
    pub fn is_external_session_linked(&self, external_session_id: &str) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM linked_external_sessions WHERE external_session_id = ?1)",
            params![external_session_id],
            |r| r.get(0),
        )?)
    }

    /// The chat that holds a session of a tool, whether Mirk runs it or imported it.
    pub fn thread_of_agent_session(&self, session_id: &str) -> Result<Option<String>> {
        thread_of_session_in(&self.lock(), session_id)
    }

    /// Notes that these sessions were opened for another device. The mark belongs to
    /// the chat, stays when the chat goes on in another session, and goes away with it. It is a row
    /// in `imported_sources`, so older versions can still open the database. Its `imported_title`
    /// holds the names that the vendor's list gives the session, separated by commas. Of a session
    /// without a chat only the names are kept, see [`Self::remote_names_without_chat`]. Nothing
    /// else of the chat changes, except that it gets the pin of its session. Returns how many marks,
    /// names and pins are new.
    pub fn mark_remote_sessions(&self, sessions: &[RemoteMark]) -> Result<usize> {
        let mut new = 0;
        // A scan names the same sessions each time, so this mostly only reads. One lock per
        // session lets others in between.
        for RemoteMark { tool, id, names } in sessions {
            let mut conn = self.lock();
            let Some(thread_id) = thread_of_session_in(&conn, id)? else {
                let names = names.iter().map(String::as_str);
                let names = names.filter(|name| is_plain(name));
                let now = Utc::now().to_rfc3339();
                new += keep_names(&conn, &remote_key(tool, id), names, &now)?;
                continue;
            };
            let known = remote_mark_in(&conn, tool, id)?;
            let old = known.as_ref().map_or("", |(_, names)| names.as_str());
            let mut all: Vec<&str> = old.split(',').filter(|name| !name.is_empty()).collect();
            for name in names.iter().filter(|name| is_plain(name)) {
                if !all.contains(&name.as_str()) {
                    all.push(name);
                }
            }
            let is_same_chat = known.as_ref().is_some_and(|(of, _)| *of == thread_id);
            let old: Vec<&str> = old.split(',').filter(|_| is_same_chat).collect();
            let added = all.iter().copied().filter(|name| !old.contains(name));
            let added: Vec<&str> = added.collect();
            new += pins::go_to_own_chat(&mut conn, &all, &added, &thread_id)?;
            let all = all.join(",");
            if known
                .as_ref()
                .is_some_and(|(of, names)| *of == thread_id && *names == all)
            {
                continue;
            }
            // The chat may be deleted by another program at this moment.
            new += conn.execute(
                "INSERT INTO imported_sources
                    (external_session_id, thread_id, source_agent, imported_title, last_imported_at)
                 SELECT ?1, thread_id, 'mirk_remote', ?4, ?3 FROM chat_threads WHERE thread_id = ?2
                 ON CONFLICT(external_session_id) DO UPDATE SET
                    thread_id = excluded.thread_id, imported_title = excluded.imported_title",
                params![
                    remote_key(tool, id),
                    thread_id,
                    Utc::now().to_rfc3339(),
                    all
                ],
            )?;
        }
        Ok(new)
    }

    /// Whether [`Self::mark_remote_sessions`] has marked this session.
    pub fn is_remote_session(&self, tool: &str, session_id: &str) -> Result<bool> {
        Ok(remote_mark_in(&self.lock(), tool, session_id)?.is_some())
    }

    /// The sessions of this computer that were seen without a chat, by the names that the vendor's
    /// list gives them: the chat was deleted, or nothing was written in the session. It may have
    /// one again by now, see [`Self::threads_by_remote_name`].
    pub fn remote_names_without_chat(&self, tool: &str) -> Result<HashMap<String, String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare_cached(
            "SELECT substr(external_session_id, length(?1) + 1) FROM deleted_external_sessions
              WHERE substr(external_session_id, 1, length(?1)) = ?1",
        )?;
        let rows = stmt.query_map(params![remote_key(tool, "")], |r| r.get::<_, String>(0))?;
        let mut sessions = HashMap::new();
        for row in rows {
            if let Some((id, name)) = row?.rsplit_once(':') {
                sessions.insert(name.to_string(), id.to_string());
            }
        }
        Ok(sessions)
    }

    /// The chats of this computer's sessions by the names that the vendor's list gives them, the
    /// newest chat first: a remote session keeps its name when its conversation is begun anew, and
    /// then several chats belong to it.
    pub fn threads_by_remote_name(&self, tool: &str) -> Result<HashMap<String, Vec<String>>> {
        let guard = self.lock();
        let mut stmt = guard.prepare_cached(
            "SELECT s.thread_id, s.imported_title
               FROM imported_sources s JOIN chat_threads t ON t.thread_id = s.thread_id
              WHERE substr(s.external_session_id, 1, length(?1)) = ?1 AND s.imported_title <> ''
              ORDER BY t.updated_at DESC, s.rowid DESC",
        )?;
        let rows = stmt.query_map(params![remote_key(tool, "")], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut threads: HashMap<String, Vec<String>> = HashMap::new();
        for row in rows {
            let (thread_id, names) = row?;
            for name in names.split(',').filter(|name| !name.is_empty()) {
                let chats = threads.entry(name.to_string()).or_default();
                // Two of its sessions can have the same name.
                if !chats.contains(&thread_id) {
                    chats.push(thread_id.clone());
                }
            }
        }
        Ok(threads)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn imported(id: &str, resume_cmd: &str) -> ImportedThreadInput {
        ImportedThreadInput {
            thread_id: format!("imp-{id}"),
            folder: "proj".into(),
            title: "Imported".into(),
            working_dir: None,
            source_agent: "claude_code".into(),
            external_session_id: id.into(),
            resume_cmd: Some(resume_cmd.into()),
            subagent_count: 0,
            selection_reason: "Imported from Claude Code".into(),
            default_model_name: "Claude".into(),
            messages: vec![ImportedMessageInput {
                key: format!("{id}:1"),
                message_id: format!("m-{id}"),
                role: "user".into(),
                content: "hello".into(),
                model_name: None,
                created_at: None,
            }],
            touched_files: Vec::new(),
            force: false,
            computer: None,
        }
    }

    #[test]
    fn a_remote_session_marks_its_chat() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .upsert_imported_session(&imported("a", "claude --resume a"))
            .unwrap();
        store.create_thread("t1", "proj", "Own").unwrap();
        store
            .link_agent_session("t1", "codex", "b", Some("codex resume b"), true)
            .unwrap();
        store.create_thread("t2", "proj", "Plain").unwrap();
        store
            .create_thread_with_source("t3", "proj", "Cloud", "codex_cloud", None, None, 0)
            .unwrap();
        let before = store.list_threads().unwrap();
        let mark = |tool: &str, id: &str| {
            let session = RemoteMark {
                tool: tool.to_string(),
                id: id.to_string(),
                names: Vec::new(),
            };
            store.mark_remote_sessions(&[session]).unwrap()
        };
        assert_eq!(mark("claude", "a") + mark("codex", "b"), 2);
        assert_eq!(mark("claude", "a") + mark("codex", "b"), 0);
        assert_eq!(mark("claude", "unknown"), 0);
        assert!(store.is_remote_session("claude", "a").unwrap());
        assert!(!store.is_remote_session("codex", "a").unwrap());

        let page = |origin| {
            let page = store
                .list_threads_page_by_origin(50, None, None, origin)
                .unwrap();
            let mut ids: Vec<_> = page.threads.into_iter().map(|t| t.thread_id).collect();
            ids.sort();
            assert_eq!(ids.len(), page.total);
            assert_eq!((page.cloud_total, page.remote_total), (1, 3));
            ids
        };
        assert_eq!(page(Some("remote")), ["imp-a", "t1", "t3"]);
        assert_eq!(page(Some("local")), ["imp-a", "t1", "t2"]);
        assert_eq!(page(Some("cloud")), ["t3"]);
        let searched = store
            .list_threads_page_by_origin(50, None, Some("Own"), Some("remote"))
            .unwrap();
        assert_eq!((searched.total, searched.remote_total), (1, 1));

        // Nothing else changes, above all not the time by which the chats are sorted.
        let mut after = store.list_threads().unwrap();
        let of = |id: &str| store.get_thread(id).unwrap().unwrap();
        for thread in &mut after {
            assert_eq!(thread.remote, of(&thread.thread_id).remote);
            assert_eq!(thread.remote, ["imp-a", "t1"].contains(&&*thread.thread_id));
            thread.remote = false;
        }
        assert_eq!(serde_json::json!(after), serde_json::json!(before));

        // The chat goes on in a copy and stays remote.
        store
            .link_agent_session("t1", "codex", "copy", Some("codex resume copy"), true)
            .unwrap();
        assert!(of("t1").remote);
        store.delete_thread("t1").unwrap();
        assert!(!store.is_remote_session("codex", "b").unwrap());
        assert_eq!(mark("codex", "b"), 0);
        assert_eq!(
            store.schema_version().unwrap(),
            crate::LATEST_SCHEMA_VERSION
        );
    }

    #[test]
    fn a_mark_collects_the_names_of_its_session() {
        let store = MirkStore::open_in_memory().unwrap();
        for id in ["a", "b"] {
            let input = imported(id, &format!("claude --resume {id}"));
            store.upsert_imported_session(&input).unwrap();
        }
        let before = serde_json::json!(store.get_thread("imp-a").unwrap());
        let mark = |id: &str, names: &[&str]| {
            let mark = RemoteMark {
                tool: "claude".into(),
                id: id.into(),
                names: names.iter().map(|name| name.to_string()).collect(),
            };
            store.mark_remote_sessions(&[mark]).unwrap()
        };
        let threads = || store.threads_by_remote_name("claude").unwrap();
        // From an older version, without a name. The next scan adds it.
        assert_eq!(mark("a", &[]), 1);
        assert!(threads().is_empty());
        assert_eq!(mark("a", &["01A"]), 1);
        assert_eq!(mark("a", &["01A"]), 0);
        assert_eq!(
            mark("a", &[]),
            0,
            "a scan that knows no name takes none away"
        );
        assert_eq!(mark("a", &["01B", "x,y", ""]), 1);
        assert_eq!(mark("b", &["01C"]), 1);
        let expected = [("01A", "imp-a"), ("01B", "imp-a"), ("01C", "imp-b")];
        let expected = expected.map(|(name, chat)| (name.to_string(), vec![chat.to_string()]));
        assert_eq!(threads(), HashMap::from(expected));
        assert!(store.threads_by_remote_name("codex").unwrap().is_empty());
        let mut after = serde_json::json!(store.get_thread("imp-a").unwrap());
        after["remote"] = false.into();
        assert_eq!(after, before);

        let deleted = || store.remote_names_without_chat("claude").unwrap();
        assert!(deleted().is_empty());
        store.delete_thread("imp-a").unwrap();
        assert_eq!(threads().len(), 1);
        let expected = ["01A", "01B"].map(|name| (name.to_string(), "a".to_string()));
        assert_eq!(deleted(), HashMap::from(expected), "they are still ours");
        assert!(store.remote_names_without_chat("codex").unwrap().is_empty());

        // Of a session without a chat at least its names stay.
        assert_eq!(mark("empty", &["01D", "x,y"]), 1);
        assert_eq!(mark("empty", &["01D"]), 0);
        assert_eq!(deleted().get("01D").map(String::as_str), Some("empty"));
        assert!(!store.is_external_session_tombstoned("empty").unwrap());
    }

    #[test]
    fn a_name_that_several_chats_share_names_the_newest_one_first() {
        let store = MirkStore::open_in_memory().unwrap();
        // The scan begins with the newest transcript.
        for (id, day) in [("new", 3), ("old", 1), ("middle", 2)] {
            let mut input = imported(id, &format!("claude --resume {id}"));
            input.messages[0].created_at = Some(format!("2026-12-0{day}T10:00:00+00:00"));
            store.upsert_imported_session(&input).unwrap();
            let mark = RemoteMark {
                tool: "claude".into(),
                id: id.into(),
                names: vec!["01A".into()],
            };
            store.mark_remote_sessions(&[mark]).unwrap();
        }
        let chats = store.threads_by_remote_name("claude").unwrap();
        assert_eq!(chats["01A"], ["imp-new", "imp-middle", "imp-old"]);
    }

    #[test]
    fn every_tool_keeps_its_session_in_the_chat() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t1", "proj", "Chat").unwrap();
        let of = |tool: &str| store.agent_session_of("t1", tool).unwrap();
        assert_eq!(of("claude"), None);
        let link = |tool: &str, id: &str, cmd: &str| {
            store
                .link_agent_session("t1", tool, id, Some(cmd), true)
                .unwrap()
        };
        link("claude", "c1", "claude --resume c1");
        link("codex", "x1", "codex resume x1");
        link("antigravity", "a1", "");
        assert_eq!(of("claude").as_deref(), Some("c1"));
        assert_eq!(of("codex").as_deref(), Some("x1"));
        assert_eq!(of("antigravity").as_deref(), Some("a1"));
        link("claude", "c2", "claude --resume c2");
        assert_eq!(of("claude").as_deref(), Some("c2"));
        let thread = store.get_thread("t1").unwrap().unwrap();
        assert_eq!(thread.resume_cmd.as_deref(), Some("claude --resume c2"));

        // A side turn, such as one step of a relay, changes nothing of that.
        store
            .link_agent_session("t1", "claude", "side", None, true)
            .unwrap();
        assert_eq!(of("claude").as_deref(), Some("c2"));
        for id in ["c1", "c2", "x1", "a1", "side"] {
            let skipped = store.upsert_imported_session(&imported(id, "")).unwrap();
            assert_eq!(skipped.skipped_reason.as_deref(), Some("linked"), "{id}");
            let owner = store.thread_of_agent_session(id).unwrap();
            assert_eq!(owner.as_deref(), Some("t1"));
        }
        assert_eq!(store.list_threads().unwrap().len(), 1);
    }

    #[test]
    fn an_imported_chat_keeps_its_first_session_when_another_tool_answers() {
        let store = MirkStore::open_in_memory().unwrap();
        let input = imported("c1", "claude --resume c1");
        store.upsert_imported_session(&input).unwrap();
        let of = |tool: &str| store.agent_session_of("imp-c1", tool).unwrap();
        assert_eq!(of("claude").as_deref(), Some("c1"));
        assert_eq!(of("codex"), None);
        store
            .link_agent_session("imp-c1", "codex", "x1", Some("codex resume x1"), true)
            .unwrap();
        assert_eq!(of("claude").as_deref(), Some("c1"));
        assert_eq!(of("codex").as_deref(), Some("x1"));
        store.upsert_imported_session(&input).unwrap();
        assert_eq!(store.list_threads().unwrap().len(), 1);
    }

    #[test]
    fn a_cloud_task_is_not_a_session() {
        let store = MirkStore::open_in_memory().unwrap();
        for (n, command) in [
            "codex cloud apply task_e_x",
            "codex resume",
            "claude --resume --help",
            "codex exec x1",
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("s{n}");
            store
                .upsert_imported_session(&imported(&id, command))
                .unwrap();
            for tool in ["claude", "codex"] {
                let session = store.agent_session(&format!("imp-{id}"), tool).unwrap();
                assert_eq!(session, None, "{command}");
            }
        }
    }

    #[test]
    fn a_session_knows_since_when_mirk_runs_in_it() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .upsert_imported_session(&imported("x1", "codex resume x1"))
            .unwrap();
        let session = || store.agent_session("imp-x1", "codex").unwrap().unwrap();
        assert_eq!((session().id.as_str(), session().since), ("x1", None));
        let link = |id: &str| {
            let command = format!("codex resume {id}");
            store
                .link_agent_session("imp-x1", "codex", id, Some(&command), false)
                .unwrap();
        };
        link("x1");
        let first = session().since;
        assert!(first.is_some());
        std::thread::sleep(std::time::Duration::from_millis(5));
        link("x1");
        assert_eq!(session().since, first);
        link("x2");
        assert_eq!(session().id, "x2");
        assert!(session().since > first);
    }

    #[test]
    fn a_copy_made_by_a_faster_import_goes_away() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t1", "proj", "Chat").unwrap();
        let input = imported("c1", "claude --resume c1");
        store.upsert_imported_session(&input).unwrap();
        assert_eq!(store.list_threads().unwrap().len(), 2);
        store
            .link_agent_session("t1", "claude", "c1", Some("claude --resume c1"), true)
            .unwrap();
        store.upsert_imported_session(&input).unwrap();
        let left = store.list_threads().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].thread_id, "t1");
    }

    #[test]
    fn a_session_of_a_deleted_chat_does_not_come_back() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .link_agent_session("gone", "claude", "c1", Some("claude --resume c1"), true)
            .unwrap();
        let input = imported("c1", "claude --resume c1");
        let outcome = store.upsert_imported_session(&input).unwrap();
        assert_eq!(outcome.skipped_reason.as_deref(), Some("deleted"));
        assert!(store.list_threads().unwrap().is_empty());
    }
}
