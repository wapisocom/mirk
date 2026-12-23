//! Messages that the person writes to a chat's session in another program, such as a terminal.
//!
//! The tool's transcript holds Mirk's own turns too, with other texts than the chat. So Mirk
//! remembers per session what the chat already covers, and only the rest is added. That record is
//! JSON in `imported_sources` as `sync:<tool>:<session id>`: the row goes away with its chat, and
//! older versions look there only for ids they know.

use super::*;
use crate::agent_sessions::agent_session_in;
use chrono::DateTime;
use std::collections::BTreeSet;

/// What of a session's transcript the chat has, as Mirk's own turns or because it was there before.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Covered {
    /// Everything that was written until then.
    pub until: Option<DateTime<Utc>>,
    /// Messages for which the tool notes no time, by key.
    pub keys: BTreeSet<String>,
    /// Mirk's turn that runs now, or broke off with Mirk.
    pub turn: Option<OwnTurn>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnTurn {
    /// Tells one run of Mirk from the next.
    pub mirk: String,
    pub number: u64,
    pub since: DateTime<Utc>,
}

/// The session in which a tool goes on in a chat, linked by a turn of Mirk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedSession {
    pub thread_id: String,
    pub tool: String,
    pub id: String,
}

impl LinkedSession {
    fn record(&self) -> String {
        format!("sync:{}:{}", self.tool, self.id)
    }

    /// The chat may be gone, or have moved on to another session.
    fn is_current(&self, conn: &Connection) -> Result<bool> {
        let now = agent_session_in(conn, &self.thread_id, &self.tool)?;
        Ok(now.is_some_and(|now| now.id == self.id && now.since.is_some()))
    }

    fn covered_in(&self, conn: &Connection) -> Result<Option<Covered>> {
        let json: Option<String> = conn
            .query_row(
                "SELECT imported_title FROM imported_sources
                  WHERE external_session_id = ?1 AND thread_id = ?2",
                params![self.record(), self.thread_id],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|json| serde_json::from_str(&json).context("reading what a chat covers"))
            .transpose()
    }

    fn save_in(&self, conn: &Connection, covered: &Covered) -> Result<()> {
        conn.execute(
            "INSERT INTO imported_sources
                (external_session_id, thread_id, source_agent, imported_title, last_imported_at)
             VALUES (?1, ?2, 'mirk_sync', ?3, ?4)
             ON CONFLICT(external_session_id) DO UPDATE SET
                thread_id = excluded.thread_id, imported_title = excluded.imported_title,
                last_imported_at = excluded.last_imported_at",
            params![
                self.record(),
                self.thread_id,
                serde_json::to_string(covered)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }
}

impl MirkStore {
    /// Every tool's current session of every chat.
    pub fn linked_sessions(&self) -> Result<Vec<LinkedSession>> {
        let guard = self.lock();
        let mut found = Vec::new();
        for tool in ["claude", "codex", "antigravity"] {
            // SQLite takes `external_session_id` from the row with the highest `created_at`.
            let mut stmt = guard.prepare_cached(
                "SELECT thread_id, substr(external_session_id, length(?1) + 1), MAX(created_at)
                   FROM linked_external_sessions
                  WHERE substr(external_session_id, 1, length(?1)) = ?1 GROUP BY thread_id",
            )?;
            let rows = stmt.query_map(params![format!("{tool}:")], |r| {
                Ok(LinkedSession {
                    thread_id: r.get(0)?,
                    tool: tool.to_string(),
                    id: r.get(1)?,
                })
            })?;
            for row in rows {
                found.push(row?);
            }
        }
        Ok(found)
    }

    pub fn covered(&self, session: &LinkedSession) -> Result<Option<Covered>> {
        session.covered_in(&self.lock())
    }

    /// Does nothing when the session is not the chat's current one any more.
    pub fn change_covered(
        &self,
        session: &LinkedSession,
        change: impl FnOnce(&mut Covered),
    ) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if session.is_current(&tx)? {
            let mut covered = session.covered_in(&tx)?.unwrap_or_default();
            change(&mut covered);
            session.save_in(&tx, &covered)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Adds messages from the session's transcript to the end of its chat and brings those up to
    /// date that were added before and have grown. Nothing else of the chat changes. `None`: a turn
    /// began or ended since the caller read `seen`, so its messages are not to be trusted.
    pub fn add_session_messages(
        &self,
        session: &LinkedSession,
        seen: &Covered,
        reason: &str,
        messages: &[ImportedMessageInput],
    ) -> Result<Option<usize>> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !session.is_current(&tx)?
            || session.covered_in(&tx)?.as_ref() != Some(seen)
            || Self::is_tombstoned_in(&tx, &session.id)?
        {
            return Ok(None);
        }
        let thread_id = &session.thread_id;
        let mut changed = 0;
        for m in messages {
            let known: Option<(String, String)> = tx
                .query_row(
                    "SELECT message_id, content FROM chat_messages
                      WHERE thread_id = ?1 AND external_message_key = ?2",
                    params![thread_id, m.key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match known {
                Some((_, content)) if content == m.content => continue,
                Some((message_id, _)) => {
                    tx.execute(
                        "UPDATE chat_messages SET content = ?2 WHERE message_id = ?1",
                        params![message_id, m.content],
                    )?;
                }
                None => {
                    tx.execute(
                        "INSERT INTO chat_messages (
                            message_id, thread_id, seq, role, content, model_name,
                            selection_reason, needs_approval, created_at, external_message_key
                         ) VALUES (?1, ?2,
                            (SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_messages
                              WHERE thread_id = ?2),
                            ?3, ?4, ?5, ?6, 0, ?7, ?8)",
                        params![
                            m.message_id,
                            thread_id,
                            m.role,
                            m.content,
                            m.model_name,
                            reason,
                            m.created_at.as_ref().unwrap_or(&Utc::now().to_rfc3339()),
                            m.key,
                        ],
                    )?;
                }
            }
            changed += 1;
        }
        let newest = messages.iter().filter_map(|m| m.created_at.as_ref()).max();
        if let Some(newest) = newest.filter(|_| changed > 0) {
            tx.execute(
                "UPDATE chat_threads SET updated_at = MAX(updated_at, ?2) WHERE thread_id = ?1",
                params![thread_id, newest],
            )?;
        }
        tx.commit()?;
        Ok(Some(changed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(key: &str, content: &str) -> ImportedMessageInput {
        ImportedMessageInput {
            key: key.into(),
            message_id: format!("m-{key}"),
            role: "assistant".into(),
            content: content.into(),
            model_name: Some("Claude Code".into()),
            created_at: Some("2027-01-01T10:00:00+00:00".into()),
        }
    }

    fn session(id: &str) -> LinkedSession {
        LinkedSession {
            thread_id: "t1".into(),
            tool: "claude".into(),
            id: id.into(),
        }
    }

    #[test]
    fn only_the_current_session_adds_messages_and_only_once() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t1", "proj", "Chat").unwrap();
        let link = |id: &str| {
            let command = format!("claude --resume {id}");
            store
                .link_agent_session("t1", "claude", id, Some(&command), true)
                .unwrap();
        };
        link("c1");
        let c1 = session("c1");
        let add = |to: &LinkedSession, seen: &Covered, m: &[ImportedMessageInput]| {
            store
                .add_session_messages(to, seen, "Imported from Claude Code local history", m)
                .unwrap()
        };
        let seen = Covered::default();
        let grown = [message("k1", "One, two")];
        assert_eq!(add(&c1, &seen, &grown), None, "no record yet");
        store.change_covered(&c1, |_| ()).unwrap();
        assert_eq!(store.covered(&c1).unwrap().as_ref(), Some(&seen));
        assert_eq!(add(&c1, &seen, &[message("k1", "One")]), Some(1));
        assert_eq!(add(&c1, &seen, &grown), Some(1));
        assert_eq!(add(&c1, &seen, &grown), Some(0));
        let messages = store.list_messages("t1").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "One, two");
        let thread = store.get_thread("t1").unwrap().unwrap();
        assert_eq!(thread.updated_at, "2027-01-01T10:00:00+00:00");
        assert_eq!(thread.title, "Chat");

        // A turn began meanwhile.
        store
            .change_covered(&c1, |covered| covered.until = Some(Utc::now()))
            .unwrap();
        assert_eq!(add(&c1, &seen, &[message("k2", "Three")]), None);

        std::thread::sleep(std::time::Duration::from_millis(5));
        link("c2");
        assert_eq!(store.linked_sessions().unwrap(), [session("c2")]);
        let seen = store.covered(&c1).unwrap().unwrap();
        assert_eq!(add(&c1, &seen, &[message("k2", "Three")]), None);
        store.change_covered(&session("c2"), |_| ()).unwrap();
        store.delete_thread("t1").unwrap();
        for id in ["c1", "c2"] {
            assert_eq!(store.covered(&session(id)).unwrap(), None);
            store.change_covered(&session(id), |_| ()).unwrap();
            assert_eq!(store.covered(&session(id)).unwrap(), None);
        }
        assert!(store.linked_sessions().unwrap().is_empty());
    }
}
