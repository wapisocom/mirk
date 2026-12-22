//! Chats that run in the cloud: which agent they belong to and which answer is still awaited.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudThread {
    pub thread_id: String,
    /// `jules`, `antigravity` or `claude`.
    pub engine: String,
    /// `owner/repo` the first message starts with.
    pub repo: Option<String>,
    /// Where the conversation continues on the vendor's side (JSON of the bridge's `CloudRef`).
    pub reference: String,
    /// The answer Mirk still waits for. It outlives a restart.
    pub run_id: Option<String>,
    /// The turn that asked for it.
    pub task_id: Option<String>,
    /// Page of the session on the vendor's site.
    pub url: Option<String>,
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudThread> {
    Ok(CloudThread {
        thread_id: row.get(0)?,
        engine: row.get(1)?,
        repo: row.get(2)?,
        reference: row.get(3)?,
        run_id: row.get(4)?,
        url: row.get(5)?,
        task_id: row.get(6)?,
    })
}

const COLUMNS: &str = "thread_id, engine, repo, reference, run_id, url, task_id";

impl MirkStore {
    pub fn get_cloud_thread(&self, thread_id: &str) -> Result<Option<CloudThread>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {COLUMNS} FROM cloud_threads WHERE thread_id = ?1"),
                params![thread_id],
                from_row,
            )
            .optional()?)
    }

    /// Adds or replaces the record of a cloud chat.
    pub fn save_cloud_thread(&self, t: &CloudThread) -> Result<()> {
        self.lock().execute(
            "INSERT INTO cloud_threads (thread_id, engine, repo, reference, run_id, url, task_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(thread_id) DO UPDATE SET
                engine = excluded.engine, repo = excluded.repo, reference = excluded.reference,
                run_id = excluded.run_id, task_id = excluded.task_id,
                url = COALESCE(excluded.url, cloud_threads.url)",
            params![
                t.thread_id,
                t.engine,
                t.repo,
                t.reference,
                t.run_id,
                t.url,
                t.task_id
            ],
        )?;
        Ok(())
    }

    /// Updates where the conversation stands while `run_id` is still awaited. `false` when it is
    /// not any more (stopped, or answered elsewhere).
    pub fn update_cloud_reference(
        &self,
        thread_id: &str,
        run_id: &str,
        reference: &str,
    ) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE cloud_threads SET reference = ?3 WHERE thread_id = ?1 AND run_id = ?2",
            params![thread_id, run_id, reference],
        )?;
        Ok(changed > 0)
    }

    /// Ends the wait for `run_id` and notes where the conversation continues (`None`: as stored).
    /// Only one caller gets `true`, so an answer is saved once.
    pub fn finish_cloud_run(
        &self,
        thread_id: &str,
        run_id: &str,
        reference: Option<&str>,
    ) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE cloud_threads SET run_id = NULL, task_id = NULL, reference = COALESCE(?3, reference)
              WHERE thread_id = ?1 AND run_id = ?2",
            params![thread_id, run_id, reference],
        )?;
        Ok(changed > 0)
    }

    /// Adds a message above `before`, or at the end when that one is not in the chat.
    pub fn insert_message_before(&self, msg: &ChatMessageRecord, before: &str) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::insert_message(&tx, msg)?;
        let place: Option<i64> = tx
            .query_row(
                "SELECT seq FROM chat_messages WHERE thread_id = ?1 AND message_id = ?2",
                params![msg.thread_id, before],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(place) = place {
            // Two messages may never share a place, so the later ones step aside first.
            tx.execute(
                "UPDATE chat_messages SET seq = -(seq + 1)
                  WHERE thread_id = ?1 AND seq >= ?2 AND message_id <> ?3",
                params![msg.thread_id, place, msg.message_id],
            )?;
            tx.execute(
                "UPDATE chat_messages SET seq = ?2 WHERE message_id = ?1",
                params![msg.message_id, place],
            )?;
            tx.execute(
                "UPDATE chat_messages SET seq = -seq WHERE thread_id = ?1 AND seq < 0",
                params![msg.thread_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Chats whose answer was still awaited when Mirk last ran.
    pub fn awaited_cloud_threads(&self) -> Result<Vec<CloudThread>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(&format!(
            "SELECT {COLUMNS} FROM cloud_threads WHERE run_id IS NOT NULL"
        ))?;
        let rows = stmt.query_map([], from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The chat of a session, if it is a cloud chat.
    pub fn cloud_thread_of_session(&self, session_id: &str) -> Result<Option<CloudThread>> {
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM cloud_threads WHERE thread_id =
                        (SELECT thread_id FROM chat_threads WHERE session_id = ?1 LIMIT 1)"
                ),
                params![session_id],
                from_row,
            )
            .optional()?)
    }

    /// Mirk writes this chat itself from now on, so the history sync leaves the vendor's session
    /// alone and nothing appears twice.
    pub fn own_cloud_session(&self, thread_id: &str, external_session_id: &str) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE chat_threads SET external_session_id = ?2 WHERE thread_id = ?1",
            params![thread_id, external_session_id],
        )?;
        tx.execute(
            "INSERT INTO linked_external_sessions (external_session_id, thread_id, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(external_session_id) DO UPDATE SET thread_id = excluded.thread_id",
            params![external_session_id, thread_id, Utc::now().to_rfc3339()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Removes one imported message when it is not `keep` any more. Used for the "Working: …"
    /// line of a Jules session, which changes and later disappears.
    pub fn drop_outdated_import(
        &self,
        external_session_id: &str,
        key: &str,
        keep: Option<&str>,
    ) -> Result<bool> {
        let changed = self.lock().execute(
            "DELETE FROM chat_messages
              WHERE external_message_key = ?2 AND content IS NOT ?3
                AND thread_id IN (SELECT thread_id FROM chat_threads WHERE external_session_id = ?1)",
            params![external_session_id, key, keep],
        )?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(store: &MirkStore, id: &str) -> CloudThread {
        store
            .create_thread_full(
                id,
                "Claude",
                None,
                "New chat",
                "claude_cloud",
                None,
                None,
                0,
            )
            .unwrap();
        let t = CloudThread {
            thread_id: id.into(),
            engine: "claude".into(),
            repo: None,
            reference: "{}".into(),
            run_id: Some("r1".into()),
            task_id: Some("task-1".into()),
            url: Some("https://example.com/1".into()),
        };
        store.save_cloud_thread(&t).unwrap();
        t
    }

    #[test]
    fn an_answer_is_finished_once_and_goes_with_its_chat() {
        let store = MirkStore::open_in_memory().unwrap();
        let t = chat(&store, "t1");
        assert_eq!(store.get_cloud_thread("t1").unwrap(), Some(t.clone()));
        assert_eq!(
            store.cloud_thread_of_session("sess-t1").unwrap(),
            Some(t.clone())
        );
        assert_eq!(store.get_thread("t1").unwrap().unwrap().origin, "cloud");
        assert_eq!(store.awaited_cloud_threads().unwrap(), vec![t]);

        assert!(!store.finish_cloud_run("t1", "another", None).unwrap());
        assert!(store
            .update_cloud_reference("t1", "r1", "{\"a\":1}")
            .unwrap());
        assert!(store.finish_cloud_run("t1", "r1", None).unwrap());
        assert!(!store.finish_cloud_run("t1", "r1", Some("{}")).unwrap());
        let stored = store.get_cloud_thread("t1").unwrap().unwrap();
        assert_eq!(stored.reference, "{\"a\":1}");
        assert!(!store.update_cloud_reference("t1", "r1", "{}").unwrap());
        assert!(store.awaited_cloud_threads().unwrap().is_empty());

        store.delete_thread("t1").unwrap();
        assert!(store.get_cloud_thread("t1").unwrap().is_none());
    }

    #[test]
    fn a_late_answer_goes_above_the_message_written_meanwhile() {
        let store = MirkStore::open_in_memory().unwrap();
        chat(&store, "t1");
        let msg = |id: &str| ChatMessageRecord {
            message_id: id.into(),
            thread_id: "t1".into(),
            seq: 0,
            role: "user".into(),
            content: id.into(),
            model_slug: None,
            model_name: None,
            effort: None,
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        };
        for id in ["q1", "q2", "note"] {
            store.append_message(&msg(id)).unwrap();
        }
        store.insert_message_before(&msg("a1"), "q2").unwrap();
        store.insert_message_before(&msg("end"), "gone").unwrap();
        let ids: Vec<_> = store.list_messages("t1").unwrap();
        let ids: Vec<_> = ids.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, ["q1", "a1", "q2", "note", "end"]);
    }
}
