//! Chats with a session that runs elsewhere, in the cloud or on another computer. Its messages are
//! read from the vendor again and again, so each keeps the name it has there. Which session a chat
//! shows stands in the `reference` of its [`CloudThread`].

use super::*;
use chrono::DateTime;

/// The `source_agent` of these chats, and the `engine` of their records.
pub const CLAUDE_REMOTE: &str = "claude_remote";

#[derive(Debug, Clone)]
pub struct NewRemoteChat<'a> {
    /// Used when the session has no chat yet.
    pub thread_id: &'a str,
    pub session_id: &'a str,
    pub folder: &'a str,
    pub title: &'a str,
    /// JSON with at least `session_id`.
    pub reference: &'a str,
    pub url: &'a str,
}

/// What [`MirkStore::merge_remote_messages`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteMerge {
    pub added: usize,
    /// Messages that have grown.
    pub changed: usize,
}

/// A message of the chat while the new ones are given their places.
struct Place {
    message_id: String,
    key: Option<String>,
    content: String,
    time: Option<DateTime<Utc>>,
}

fn time_of(text: &str) -> Option<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(text).ok()?;
    Some(time.with_timezone(&Utc))
}

pub(crate) fn remote_chat_in(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT thread_id FROM cloud_threads
              WHERE engine = ?1 AND ?2 =
                CASE WHEN json_valid(reference) THEN json_extract(reference, '$.session_id') END
              ORDER BY rowid LIMIT 1",
            params![CLAUDE_REMOTE, session_id],
            |r| r.get(0),
        )
        .optional()?)
}

impl MirkStore {
    /// The chat of a session that runs elsewhere.
    pub fn remote_chat_of(&self, session_id: &str) -> Result<Option<String>> {
        remote_chat_in(&self.lock(), session_id)
    }

    /// Makes the chat of a session, or returns the one it has: two clicks never make two chats. Its
    /// folder is not noted as a project, which would stay behind when the chat is deleted.
    pub fn open_remote_chat(&self, new: &NewRemoteChat<'_>) -> Result<String> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(thread_id) = remote_chat_in(&tx, new.session_id)? {
            return Ok(thread_id);
        }
        let now = Utc::now().to_rfc3339();
        let session_id = format!("sess-{}", new.thread_id);
        Self::load_or_init_in_tx(&tx, &session_id)?;
        tx.execute(
            "INSERT INTO chat_threads (thread_id, folder, title, session_id, source_agent,
                subagent_count, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)",
            params![
                new.thread_id,
                new.folder,
                new.title,
                session_id,
                CLAUDE_REMOTE,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO cloud_threads (thread_id, engine, reference, url) VALUES (?1, ?2, ?3, ?4)",
            params![new.thread_id, CLAUDE_REMOTE, new.reference, new.url],
        )?;
        pins::goes_to_chat(&tx, new.session_id, new.thread_id)?;
        tx.commit()?;
        Ok(new.thread_id.to_string())
    }

    /// The records of all chats of one kind.
    pub fn cloud_threads_of(&self, engine: &str) -> Result<Vec<CloudThread>> {
        cloud::records(&self.lock(), "engine = ?1", params![engine])
    }

    /// Changes only where the conversation stands. `false`: the chat is gone.
    pub fn set_cloud_reference(&self, thread_id: &str, reference: &str) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE cloud_threads SET reference = ?2 WHERE thread_id = ?1",
            params![thread_id, reference],
        )?;
        Ok(changed > 0)
    }

    /// Gives a chat the new title of its session, unless the person has given it another one than
    /// `old`. It does not count as news in the chat.
    pub fn follow_title(&self, thread_id: &str, old: &str, new: &str) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE chat_threads SET title = ?3 WHERE thread_id = ?1 AND title = ?2",
            params![thread_id, old, new],
        )?;
        Ok(changed > 0)
    }

    /// Whether a chat with Codex in the cloud, or with a remote session of Codex, is there.
    pub fn has_remote_codex_chat(&self) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_threads WHERE source_agent = 'codex_cloud')
                 OR EXISTS(SELECT 1 FROM imported_sources
                            WHERE external_session_id GLOB 'remote:codex:*')",
            [],
            |r| r.get(0),
        )?)
    }

    /// The messages that have a name at the source: name to message id.
    pub fn message_keys(&self, thread_id: &str) -> Result<HashMap<String, String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare_cached(
            "SELECT external_message_key, message_id FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn has_message_with_key(
        conn: &Connection,
        thread_id: &str,
        key: Option<&str>,
    ) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key = ?2)",
            params![thread_id, key],
            |r| r.get(0),
        )?)
    }

    /// Brings a chat up to date with the conversation of its session, oldest first. A message
    /// without its name yet, but with the `message_id` of one in the chat, is that one: Mirk sent
    /// it. The new ones go where the conversation has them. `None`: the chat is gone.
    pub fn merge_remote_messages(
        &self,
        thread_id: &str,
        reason: &str,
        messages: &[ImportedMessageInput],
    ) -> Result<Option<RemoteMerge>> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::has_thread(&tx, thread_id)? {
            return Ok(None);
        }
        let mut done = RemoteMerge::default();
        let (mut chat, mut seqs) = (Vec::new(), Vec::new());
        {
            let mut stmt = tx.prepare(
                "SELECT message_id, external_message_key, content, created_at, seq
                   FROM chat_messages WHERE thread_id = ?1 ORDER BY seq",
            )?;
            let mut rows = stmt.query(params![thread_id])?;
            while let Some(row) = rows.next()? {
                chat.push(Place {
                    message_id: row.get(0)?,
                    key: row.get(1)?,
                    content: row.get(2)?,
                    time: time_of(&row.get::<_, String>(3)?),
                });
                seqs.push(row.get::<_, i64>(4)?);
            }
        }
        let mut last_seq = seqs.last().copied().unwrap_or(0);
        let before: Vec<String> = chat.iter().map(|m| m.message_id.clone()).collect();
        let is_same = |place: &Place, m: &ImportedMessageInput| match &place.key {
            Some(key) => *key == m.key,
            None => place.message_id == m.message_id,
        };
        // Claude gives out only the end of a conversation that was summarized. What the chat has
        // from before that end stays above it.
        let mut firsts = messages.iter();
        let first = firsts.find_map(|m| chat.iter().position(|place| is_same(place, m)));
        let earlier = &chat[..first.unwrap_or(chat.len())];
        let last = earlier.iter().rposition(|place| place.key.is_some());
        // Everything up to here has its place.
        let mut next = last.map_or(0, |at| at + 1);
        for m in messages {
            let known = |place: &Place| is_same(place, m);
            // Mostly the very next one.
            let later = chat[next..].iter().position(known).map(|at| next + at);
            if let Some(at) = later.or_else(|| chat[..next].iter().position(known)) {
                let place = &mut chat[at];
                if place.key.is_none() {
                    tx.execute(
                        "UPDATE chat_messages SET external_message_key = ?2 WHERE message_id = ?1",
                        params![place.message_id, m.key],
                    )?;
                    place.key = Some(m.key.clone());
                }
                // What the person wrote in Mirk stays as it was written.
                let own = place.message_id.starts_with("user-");
                if place.content != m.content && !own {
                    tx.execute(
                        "UPDATE chat_messages SET content = ?2 WHERE message_id = ?1",
                        params![place.message_id, m.content],
                    )?;
                    place.content.clone_from(&m.content);
                    done.changed += 1;
                }
                next = next.max(at + 1);
                continue;
            }
            let time = m.created_at.as_deref().and_then(time_of);
            // Mirk's own notes, and what other models said here, stay above it when they are older.
            while chat.get(next).is_some_and(|place| {
                place.key.is_none()
                    && (time.is_none() || place.time.is_none() || place.time <= time)
            }) {
                next += 1;
            }
            last_seq += 1;
            tx.execute(
                "INSERT INTO chat_messages (
                    message_id, thread_id, seq, role, content, model_name, selection_reason,
                    needs_approval, created_at, external_message_key
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9)",
                params![
                    m.message_id,
                    thread_id,
                    last_seq,
                    m.role,
                    m.content,
                    m.model_name,
                    reason,
                    m.created_at
                        .clone()
                        .unwrap_or_else(|| Utc::now().to_rfc3339()),
                    m.key,
                ],
            )?;
            seqs.push(last_seq);
            let place = Place {
                message_id: m.message_id.clone(),
                key: Some(m.key.clone()),
                content: m.content.clone(),
                time,
            };
            chat.insert(next, place);
            next += 1;
            done.added += 1;
        }
        if done.added > 0 {
            Self::give_places(&tx, &chat, &before, &seqs)?;
        }
        let newest = messages.iter().filter_map(|m| m.created_at.as_ref()).max();
        if let Some(newest) = newest.filter(|_| done != RemoteMerge::default()) {
            tx.execute(
                "UPDATE chat_threads SET updated_at = MAX(updated_at, ?2) WHERE thread_id = ?1",
                params![thread_id, newest],
            )?;
        }
        tx.commit()?;
        Ok(Some(done))
    }

    /// `before` and then the new ones have the numbers `seqs` now.
    fn give_places(
        tx: &Transaction<'_>,
        chat: &[Place],
        before: &[String],
        seqs: &[i64],
    ) -> Result<()> {
        let same = chat
            .iter()
            .zip(before)
            .take_while(|(m, id)| m.message_id == **id);
        let same = same.count();
        if same == before.len() {
            return Ok(());
        }
        // Two messages may never share a place, so all of them step aside first.
        let moved = || chat.iter().zip(seqs).skip(same);
        for sign in ["-", ""] {
            let mut stmt = tx.prepare_cached(&format!(
                "UPDATE chat_messages SET seq = {sign}?2 WHERE message_id = ?1"
            ))?;
            for (m, seq) in moved() {
                stmt.execute(params![m.message_id, seq])?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(store: &MirkStore, thread_id: &str, session_id: &str) -> String {
        store
            .open_remote_chat(&NewRemoteChat {
                thread_id,
                session_id,
                folder: "webapp",
                title: "Fix the test",
                reference: &serde_json::json!({ "session_id": session_id }).to_string(),
                url: "https://claude.ai/code/session_01A",
            })
            .unwrap()
    }

    fn message(key: &str, role: &str, text: &str, minute: u32) -> ImportedMessageInput {
        ImportedMessageInput {
            message_id: format!("m-{key}"),
            key: key.into(),
            role: role.into(),
            content: text.into(),
            model_name: None,
            created_at: Some(format!("2027-01-01T10:{minute:02}:00Z")),
        }
    }

    fn local(store: &MirkStore, id: &str, role: &str, text: &str, minute: u32) {
        let time = format!("2027-01-01T10:{minute:02}:00+00:00");
        let record = serde_json::json!({"message_id": id, "thread_id": "t1", "seq": 0,
            "role": role, "content": text, "needs_approval": false, "created_at": time});
        let record: ChatMessageRecord = serde_json::from_value(record).unwrap();
        store.append_message(&record).unwrap();
    }

    fn ids(store: &MirkStore) -> Vec<String> {
        let messages = store.list_messages("t1").unwrap();
        let mut last = 0;
        for m in &messages {
            assert!(m.seq > last, "the places are in order");
            last = m.seq;
        }
        messages.into_iter().map(|m| m.message_id).collect()
    }

    #[test]
    fn a_session_has_one_chat_until_it_is_deleted() {
        let store = MirkStore::open_in_memory().unwrap();
        // An unreadable record of another chat does no harm.
        store
            .create_thread_with_source("t0", "old", "Old", "codex_cloud", None, None, 0)
            .unwrap();
        let old = CloudThread {
            thread_id: "t0".into(),
            engine: CLAUDE_REMOTE.into(),
            repo: None,
            reference: "{ half".into(),
            run_id: None,
            task_id: None,
            url: None,
        };
        store.save_cloud_thread(&old).unwrap();
        assert_eq!(open(&store, "t1", "01A"), "t1");
        assert_eq!(open(&store, "t2", "01A"), "t1");
        assert_eq!(open(&store, "t3", "01B"), "t3");
        assert_eq!(store.remote_chat_of("01A").unwrap().as_deref(), Some("t1"));
        assert_eq!(store.cloud_threads_of(CLAUDE_REMOTE).unwrap().len(), 3);
        let projects = store.list_project_folders().unwrap();
        assert_eq!(projects.len(), 1, "only that of the other chat");
        let thread = store.get_thread("t1").unwrap().unwrap();
        assert_eq!(thread.origin, "cloud");
        assert_eq!(thread.folder, "webapp");
        assert_eq!(thread.source_agent, CLAUDE_REMOTE);
        for (origin, count) in [("remote", 3), ("local", 0)] {
            let page = store
                .list_threads_page_by_origin(50, None, None, Some(origin))
                .unwrap();
            assert_eq!(page.total, count, "{origin}");
        }
        let found = store
            .list_threads_page_by_origin(50, None, Some("fix the"), Some("remote"))
            .unwrap();
        assert_eq!(found.total, 2);

        store.delete_thread("t1").unwrap();
        assert_eq!(store.remote_chat_of("01A").unwrap(), None);
        assert!(!store.set_cloud_reference("t1", "{}").unwrap());
        let late = [message("a", "user", "Late", 1)];
        let merged = store.merge_remote_messages("t1", "r", &late).unwrap();
        assert_eq!(merged, None, "late news do not bring a deleted chat back");
        assert_eq!(open(&store, "t4", "01A"), "t4");
        assert_eq!(
            store.schema_version().unwrap(),
            crate::LATEST_SCHEMA_VERSION
        );
    }

    #[test]
    fn messages_are_added_once_and_in_the_order_of_the_session() {
        let store = MirkStore::open_in_memory().unwrap();
        open(&store, "t1", "01A");
        let merge = |messages: &[ImportedMessageInput]| {
            let done = store.merge_remote_messages("t1", "Imported from x", messages);
            let done = done.unwrap().unwrap();
            (done.added, done.changed)
        };
        let mut session = vec![
            message("q1", "user", "Look", 1),
            message("a1", "assistant", "I", 3),
        ];
        assert_eq!(merge(&session), (2, 0));
        assert_eq!(merge(&session), (0, 0));

        // An answer grows while it is written.
        session[1].content = "I see.".into();
        assert_eq!(merge(&session), (0, 1));
        assert_eq!(ids(&store), ["m-q1", "m-a1"]);

        // Sent from Mirk; another device was faster, which Mirk learns only now.
        local(&store, "user-t1", "user", "Fix it", 10);
        local(&store, "note", "assistant", "You stopped waiting.", 12);
        session.push(message("q2", "user", "From the phone", 8));
        session.push(message("a2", "assistant", "To the phone", 9));
        let mut sent = message("q3", "user", "Fix  it", 10);
        sent.message_id = "user-t1".into();
        session.push(sent);
        session.push(message("a3", "assistant", "Fixed", 14));
        assert_eq!(merge(&session), (3, 0));
        let expected = ["m-q1", "m-a1", "m-q2", "m-a2", "user-t1", "note", "m-a3"];
        assert_eq!(ids(&store), expected);
        // Without knowing any more that Mirk sent it.
        session[4].message_id = "m-again".into();
        assert_eq!(merge(&session), (0, 0));
        assert_eq!(ids(&store), expected);
        let messages = store.list_messages("t1").unwrap();
        assert_eq!(messages[4].content, "Fix it", "as it was written in Mirk");
        assert_eq!(store.message_keys("t1").unwrap()["q3"], "user-t1");
        let empty: (usize, usize) = merge(&[]);
        assert_eq!(empty, (0, 0));
    }

    #[test]
    fn a_summarized_session_goes_on_below_what_the_chat_has() {
        let store = MirkStore::open_in_memory().unwrap();
        open(&store, "t1", "01A");
        let merge = |messages: &[ImportedMessageInput]| {
            let done = store.merge_remote_messages("t1", "Imported from x", messages);
            done.unwrap().unwrap().added
        };
        let q = |n: u32| message(&format!("q{n}"), "user", "Go on", n);
        assert_eq!(merge(&[q(1), q(2), q(3)]), 3);
        local(&store, "note", "assistant", "You stopped waiting.", 4);
        // Nothing of the old messages is given out any more.
        assert_eq!(merge(&[q(8), q(9)]), 2);
        let expected = ["m-q1", "m-q2", "m-q3", "note", "m-q8", "m-q9"];
        assert_eq!(ids(&store), expected);
        assert_eq!(merge(&[q(8), q(9), q(10)]), 1);
        // Summarized again, but Mirk has seen some of the rest.
        assert_eq!(merge(&[q(10), q(11)]), 1);
        let expected = [&expected[..], &["m-q10", "m-q11"]].concat();
        assert_eq!(ids(&store), expected);
    }

    #[test]
    fn a_title_is_followed_until_the_person_chooses_one() {
        let store = MirkStore::open_in_memory().unwrap();
        open(&store, "t1", "01A");
        let thread = || store.get_thread("t1").unwrap().unwrap();
        let before = thread().updated_at;
        assert!(store.follow_title("t1", "Fix the test", "Test").unwrap());
        assert_eq!(
            (thread().title.as_str(), thread().updated_at),
            ("Test", before)
        );
        store.update_thread_title("t1", "Mine").unwrap();
        assert!(!store.follow_title("t1", "Test", "Tests").unwrap());
        assert_eq!(thread().title, "Mine");
    }
}
