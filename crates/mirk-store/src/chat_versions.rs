//! Earlier versions of a chat. Who corrects a message goes on from there, in the same chat. What stood
//! there before moves into a table of its own, so nothing that reads a chat can take it for a part of
//! it, and it can be used again.

use super::*;
use mirk_core::Note;

/// Every column of `chat_messages`, and of `earlier_messages` too.
const COLUMNS: &str = "message_id, thread_id, seq, role, content, model_slug, model_name, effort,
    selection_reason, saved_tokens_pct, code_diff_json, handoff_json, needs_approval, created_at,
    external_message_key, arbiter_json, pictures_json, work_json, planning_json";

/// `files_seq`: the last of the chat's [`TurnChanges`] that belongs to the version, so everything
/// later has to be taken back to have its files again. `files_differ`: when the version was set
/// aside, the files stayed as they were, and the agent has to hear of it.
pub(crate) fn tables() -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS chat_versions (
            version_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
            at_message_id TEXT NOT NULL,
            set_aside_at TEXT NOT NULL,
            messages INTEGER NOT NULL,
            files_seq INTEGER NOT NULL,
            files_differ INTEGER NOT NULL,
            kept_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS chat_versions_of_thread ON chat_versions(thread_id);
         CREATE TABLE IF NOT EXISTS earlier_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            model_slug TEXT NULL,
            model_name TEXT NULL,
            effort TEXT NULL,
            selection_reason TEXT NULL,
            saved_tokens_pct REAL NULL,
            code_diff_json TEXT NULL,
            handoff_json TEXT NULL,
            needs_approval INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            external_message_key TEXT NULL,
            arbiter_json TEXT NULL,
            pictures_json TEXT NULL,
            work_json TEXT NULL,
            planning_json TEXT NULL,
            version_id TEXT NOT NULL REFERENCES chat_versions(version_id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS earlier_messages_of_version
            ON earlier_messages(version_id, seq);
         CREATE INDEX IF NOT EXISTS earlier_messages_of_thread
            ON earlier_messages(thread_id, seq, created_at);
         CREATE INDEX IF NOT EXISTS earlier_messages_by_key
            ON earlier_messages(thread_id, external_message_key)
            WHERE external_message_key IS NOT NULL;
         CREATE VIEW IF NOT EXISTS all_chat_messages AS
            SELECT {COLUMNS} FROM chat_messages UNION ALL SELECT {COLUMNS} FROM earlier_messages;"
    )
}

/// What the chat loses together with the messages, and gets back with them.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Kept {
    /// The sessions in which the tools went on, and since when.
    links: Vec<(String, String)>,
    external: Option<String>,
    resume_cmd: Option<String>,
    /// The history import would have made a second chat of this session, so it was told not to.
    hides: Option<String>,
    tasks: Vec<ThreadTaskItem>,
    plan: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatVersion {
    pub id: String,
    /// The message of the person that stands in its place now.
    pub at: String,
    pub messages: u32,
    pub set_aside_at: String,
    #[serde(skip)]
    pub files_seq: i64,
}

/// What became of the files when messages were replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesThen<'a> {
    Stay,
    /// They were brought back before. `note`: the task of what Mirk wrote for it, if it had to write
    /// something.
    Back {
        note: Option<&'a str>,
        /// Every one of them, as far as Mirk knows.
        is_whole: bool,
    },
}

/// The title goes along with the first message, unless the person chose one.
#[derive(Debug, Clone, Copy)]
pub struct NewTitle<'a> {
    pub old: &'a str,
    pub new: &'a str,
}

/// A message of the person that is to stand in the place of another one.
pub struct Correction<'a> {
    /// The name that the replaced messages get as a version.
    pub version_id: &'a str,
    pub thread_id: &'a str,
    pub message_id: &'a str,
    /// The state of the session that the caller saw. With another one something else has begun.
    pub seen: u64,
    /// The task that was stopped for this, and what it had written.
    pub stopped: Option<(&'a str, &'a ChatMessageRecord)>,
    pub files: FilesThen<'a>,
    pub title: Option<NewTitle<'a>>,
    pub task_id: &'a str,
    pub prompt: &'a str,
    pub requires_approval_on_commit: bool,
    pub chat: ChatTurn,
}

#[derive(Debug)]
pub enum Corrected {
    Done(Box<SessionMachine>, Option<TransitionRecord>),
    /// The message or the version is not in the chat any more.
    Gone,
    /// Something else began in the chat meanwhile.
    Moved,
}

/// Which messages leave the chat.
struct Aside<'a> {
    version_id: &'a str,
    /// The message that stands in their place.
    at: &'a str,
    /// Those from this one on.
    seq: i64,
    files: FilesThen<'a>,
    /// The last of the changes that the messages know that come instead. `None`: they come after
    /// everything that stays.
    known: Option<i64>,
}

/// The chat as it is to be changed.
struct Place {
    session_id: String,
    title: String,
    external: Option<String>,
    resume_cmd: Option<String>,
}

fn place_in(tx: &Transaction<'_>, thread_id: &str) -> Result<Option<Place>> {
    let place = tx.query_row(
        "SELECT session_id, title, external_session_id, resume_cmd FROM chat_threads
          WHERE thread_id = ?1",
        [thread_id],
        |row| {
            Ok(Place {
                session_id: row.get(0)?,
                title: row.get(1)?,
                external: row.get(2)?,
                resume_cmd: row.get(3)?,
            })
        },
    );
    Ok(place.optional()?)
}

/// Where a message of the person stands.
fn seq_of(tx: &Transaction<'_>, thread_id: &str, message_id: &str) -> Result<Option<i64>> {
    let seq = tx.query_row(
        "SELECT seq FROM chat_messages WHERE thread_id = ?1 AND message_id = ?2 AND role = 'user'",
        [thread_id, message_id],
        |row| row.get(0),
    );
    Ok(seq.optional()?)
}

const TOOL_LINKS: &str = "thread_id = ?1 AND (external_session_id GLOB 'claude:*'
    OR external_session_id GLOB 'codex:*' OR external_session_id GLOB 'antigravity:*')";

/// The tools begin a new session with the next message: theirs knows what is being replaced.
fn let_sessions_go(tx: &Transaction<'_>, thread_id: &str, place: &Place) -> Result<Kept> {
    let links = {
        let mut stmt = tx.prepare(&format!(
            "SELECT external_session_id, created_at FROM linked_external_sessions
              WHERE {TOOL_LINKS} ORDER BY created_at, rowid"
        ))?;
        let links = stmt.query_map([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        links.collect::<rusqlite::Result<_>>()?
    };
    tx.execute(
        &format!("DELETE FROM linked_external_sessions WHERE {TOOL_LINKS}"),
        [thread_id],
    )?;
    let hides = match &place.external {
        Some(external) => {
            let new = tx.execute(
                "INSERT OR IGNORE INTO linked_external_sessions
                    (external_session_id, thread_id, created_at) VALUES (?1, ?2, ?3)",
                params![external, thread_id, Utc::now().to_rfc3339()],
            )?;
            (new > 0).then(|| external.clone())
        }
        None => None,
    };
    tx.execute(
        "UPDATE chat_threads SET resume_cmd = NULL WHERE thread_id = ?1",
        [thread_id],
    )?;
    Ok(Kept {
        links,
        external: place.external.clone(),
        resume_cmd: place.resume_cmd.clone(),
        hides,
        ..Kept::default()
    })
}

/// The chat works in another folder from now on. The sessions of its tools know the files of the old one
/// by their full names, so none of them goes on, also not with an earlier version of the chat. They stay
/// known as sessions of this chat, or the next import would bring one of them back.
pub(crate) fn forget_sessions(tx: &Transaction<'_>, thread_id: &str) -> Result<()> {
    if let Some(place) = place_in(tx, thread_id)? {
        let_sessions_go(tx, thread_id, &place)?;
    }
    tx.execute(
        "UPDATE chat_versions
            SET kept_json = json_set(kept_json, '$.links', json('[]'), '$.resume_cmd', NULL,
                                     '$.hides', NULL)
          WHERE thread_id = ?1",
        [thread_id],
    )?;
    Ok(())
}

/// The opposite. Sessions that went to another chat meanwhile stay there.
fn take_sessions_back(tx: &Transaction<'_>, thread_id: &str, kept: &Kept) -> Result<()> {
    for (link, since) in &kept.links {
        tx.execute(
            "INSERT OR IGNORE INTO linked_external_sessions
                (external_session_id, thread_id, created_at) VALUES (?1, ?2, ?3)",
            [link, thread_id, since],
        )?;
    }
    if let Some(hides) = &kept.hides {
        tx.execute(
            "DELETE FROM linked_external_sessions
              WHERE external_session_id = ?1 AND thread_id = ?2",
            [hides, thread_id],
        )?;
    }
    tx.execute(
        "UPDATE chat_threads SET external_session_id = ?2, resume_cmd = ?3
          WHERE thread_id = ?1
            AND NOT EXISTS (SELECT 1 FROM chat_threads o
                             WHERE o.external_session_id = ?2 AND o.thread_id <> ?1)",
        params![thread_id, kept.external, kept.resume_cmd],
    )?;
    Ok(())
}

/// A row under Tasks belongs to an answer with the task itself, or `<task>-step-3`, or `<task>.2`.
fn is_of_task(row: &str, tasks: &HashSet<String>) -> bool {
    let whole = row.split_once("-step-").map_or(row, |(task, _)| task);
    let whole = whole.split_once('.').map_or(whole, |(task, _)| task);
    tasks.contains(whole)
}

impl MirkStore {
    /// Moves the messages from `seq` on into a version at the message `at`. What Mirk wrote into the
    /// project and can still undo stays in the chat: nobody would find it in a version.
    fn set_aside(
        tx: &Transaction<'_>,
        thread_id: &str,
        place: &Place,
        aside: &Aside<'_>,
    ) -> Result<()> {
        let Aside {
            version_id, seq, ..
        } = *aside;
        let moves = "thread_id = ?1 AND seq >= ?2 AND NOT (message_id GLOB 'restore-*'
            AND json_extract(work_json, '$.by_mirk') IS NOT NULL
            AND json_extract(work_json, '$.by_mirk.is_undone') IS NOT 1)";
        let tasks: HashSet<String> = {
            let sql = format!("SELECT message_id FROM chat_messages WHERE {moves}");
            let mut stmt = tx.prepare(&sql)?;
            let ids = stmt.query_map(params![thread_id, seq], |row| row.get::<_, String>(0))?;
            let ids = ids.collect::<rusqlite::Result<Vec<_>>>()?;
            let tasks = ids.iter().filter_map(|id| id.strip_prefix("user-"));
            tasks.map(str::to_string).collect()
        };

        let mut kept = let_sessions_go(tx, thread_id, place)?;
        kept.tasks = Self::thread_tasks_in(tx, thread_id)?;
        kept.tasks.retain(|row| is_of_task(&row.task_id, &tasks));
        for task in &kept.tasks {
            tx.execute(
                "DELETE FROM thread_tasks WHERE task_id = ?1",
                [&task.task_id],
            )?;
        }
        let plan: Option<String> = tx
            .query_row(
                "SELECT plan_json FROM agent_plans WHERE thread_id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let plan = plan.map(|plan| serde_json::from_str::<serde_json::Value>(&plan));
        let plan = plan.transpose().context("corrupt agent plan")?;
        kept.plan = plan.filter(|plan| {
            let task = plan["task_id"].as_str();
            task.is_some_and(|task| is_of_task(task, &tasks))
        });
        if kept.plan.is_some() {
            tx.execute("DELETE FROM agent_plans WHERE thread_id = ?1", [thread_id])?;
        }

        // Of what Mirk just wrote to bring the files back, nothing belongs to the version.
        let (note, stay) = match aside.files {
            FilesThen::Stay => ("", true),
            FilesThen::Back { note, is_whole } => (note.unwrap_or_default(), !is_whole),
        };
        let files_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM turn_changes WHERE thread_id = ?1 AND task_id <> ?2",
            [thread_id, note],
            |row| row.get(0),
        )?;
        let changed = match aside.known {
            // Everything since the files that the coming messages know.
            Some(since) => tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM turn_changes
                    WHERE thread_id = ?1 AND seq > ?2 AND (files > 0 OR sight <> 'all'))",
                params![thread_id, since],
                |row| row.get(0),
            )?,
            None => {
                let mut changes = tx.prepare(
                    "SELECT task_id FROM turn_changes
                      WHERE thread_id = ?1 AND (files > 0 OR sight <> 'all')",
                )?;
                let changes = changes.query_map([thread_id], |row| row.get::<_, String>(0))?;
                let changes = changes.collect::<rusqlite::Result<Vec<_>>>()?;
                changes.iter().any(|task| is_of_task(task, &tasks))
            }
        };
        // Nobody knows what answers from a terminal changed.
        let changed = changed || {
            let sql = format!(
                "SELECT EXISTS (SELECT 1 FROM chat_messages WHERE {moves}
                    AND role = 'assistant' AND work_json IS NULL
                    AND NOT (message_id GLOB 'gate-*' OR message_id GLOB 'error-*'
                      OR message_id GLOB 'compact-*' OR message_id GLOB 'restore-*'))"
            );
            tx.query_row(&sql, params![thread_id, seq], |row| row.get(0))?
        };
        tx.execute(
            "INSERT INTO chat_versions (version_id, thread_id, at_message_id, set_aside_at, messages,
                files_seq, files_differ, kept_json)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7)",
            params![
                version_id,
                thread_id,
                aside.at,
                Utc::now().to_rfc3339(),
                files_seq,
                stay && changed,
                serde_json::to_string(&kept)?,
            ],
        )?;
        let moved = tx.execute(
            &format!(
                "INSERT INTO earlier_messages ({COLUMNS}, version_id)
                 SELECT {COLUMNS}, ?3 FROM chat_messages WHERE {moves}"
            ),
            params![thread_id, seq, version_id],
        )?;
        tx.execute(
            "UPDATE chat_versions SET messages = ?2 WHERE version_id = ?1",
            params![version_id, moved as i64],
        )?;
        tx.execute(
            &format!("DELETE FROM chat_messages WHERE {moves}"),
            params![thread_id, seq],
        )?;
        // What stays of the notes about files names no message that is gone: the agent reads them.
        tx.execute(
            "UPDATE chat_messages SET content = replace(content,
                ' before the message \"' || json_extract(work_json, '$.by_mirk.title') || '\"', ' before')
              WHERE thread_id = ?1 AND message_id LIKE ?2 || '%'
                AND json_extract(work_json, '$.by_mirk.message_id') NOT IN
                    (SELECT message_id FROM chat_messages WHERE thread_id = ?1)",
            [thread_id, Note::FILES],
        )?;
        Ok(())
    }

    fn rename_in(
        tx: &Transaction<'_>,
        thread_id: &str,
        place: &Place,
        title: Option<NewTitle<'_>>,
    ) -> Result<()> {
        if let Some(title) = title.filter(|title| title.old == place.title) {
            tx.execute(
                "UPDATE chat_threads SET title = ?2 WHERE thread_id = ?1",
                [thread_id, title.new],
            )?;
        }
        Ok(())
    }

    /// Puts a corrected message in the place of an old one and begins its turn. What stood there is a
    /// version from now on. Either all of it happens or nothing.
    pub fn correct_message(&self, correction: Correction<'_>) -> Result<Corrected> {
        let thread_id = correction.thread_id;
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(place) = place_in(&tx, thread_id)? else {
            return Ok(Corrected::Gone);
        };
        let Some(seq) = seq_of(&tx, thread_id, correction.message_id)? else {
            return Ok(Corrected::Gone);
        };
        let mut machine = Self::load_or_init_in_tx(&tx, &place.session_id)?;
        if machine.transition_seq != correction.seen {
            return Ok(Corrected::Moved);
        }
        let history = machine.history.len();
        let reason = "Corrected by the person";
        Self::reset_in_tx(&tx, &mut machine, false, reason, correction.stopped)?;
        for next in &mut machine.pending_queue {
            next.handed = false;
        }

        let id = format!("user-{}", correction.task_id);
        let aside = Aside {
            version_id: correction.version_id,
            at: &id,
            seq,
            files: correction.files,
            known: None,
        };
        Self::set_aside(&tx, thread_id, &place, &aside)?;
        tx.execute(
            "UPDATE chat_versions SET at_message_id = ?3
              WHERE thread_id = ?1 AND at_message_id = ?2",
            [thread_id, correction.message_id, &id],
        )?;
        let mut message = Self::prompt_of(&correction.chat, id, correction.prompt);
        if let Some(plan) = correction.chat.request["starts_plan"].as_str() {
            let plan = plan.to_string();
            message.planning = Some(PlanMark::Started { plan, cut: false });
        }
        Self::insert_message(&tx, &message)?;
        Self::rename_in(&tx, thread_id, &place, correction.title)?;

        let begun = machine.submit_first(
            correction.task_id,
            correction.prompt,
            ClientOrigin::DesktopStudio,
            correction.requires_approval_on_commit,
            correction.chat,
        )?;
        Self::persist_machine_and_deltas(&tx, &machine, history)?;
        tx.commit()?;
        Ok(Corrected::Done(Box::new(machine), Some(begun)))
    }

    /// Makes an earlier version the chat again. What stands in its place becomes one, with the name
    /// `new_id`.
    pub fn use_version(
        &self,
        thread_id: &str,
        version_id: &str,
        seen: u64,
        files: FilesThen<'_>,
        title: Option<NewTitle<'_>>,
        new_id: &str,
    ) -> Result<Corrected> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(place) = place_in(&tx, thread_id)? else {
            return Ok(Corrected::Gone);
        };
        let version = tx.query_row(
            "SELECT v.at_message_id, m.seq, v.files_seq, v.kept_json
               FROM chat_versions v JOIN chat_messages m
                 ON m.message_id = v.at_message_id AND m.thread_id = v.thread_id
              WHERE v.thread_id = ?1 AND v.version_id = ?2",
            [thread_id, version_id],
            |row| {
                let kept: String = row.get(3)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    serde_json::from_str::<Kept>(&kept).map_err(|e| json_column_error(3, e))?,
                ))
            },
        );
        let Some((at, seq, files_seq, kept)) = version.optional()? else {
            return Ok(Corrected::Gone);
        };
        let machine = Self::load_or_init_in_tx(&tx, &place.session_id)?;
        if machine.transition_seq != seen || machine.state.is_locked() {
            return Ok(Corrected::Moved);
        }
        let first: String = tx.query_row(
            "SELECT message_id FROM earlier_messages WHERE version_id = ?1 ORDER BY seq LIMIT 1",
            [version_id],
            |row| row.get(0),
        )?;

        let aside = Aside {
            version_id: new_id,
            at: &at,
            seq,
            files,
            known: Some(files_seq),
        };
        Self::set_aside(&tx, thread_id, &place, &aside)?;
        tx.execute(
            &format!(
                "INSERT INTO chat_messages ({COLUMNS})
                 SELECT message_id, thread_id,
                        (SELECT COALESCE(MAX(seq), 0) FROM chat_messages WHERE thread_id = ?1)
                            + ROW_NUMBER() OVER (ORDER BY seq),
                        role, content, model_slug, model_name, effort, selection_reason,
                        saved_tokens_pct, code_diff_json, handoff_json, needs_approval, created_at,
                        external_message_key, arbiter_json, pictures_json, work_json, planning_json
                   FROM earlier_messages WHERE version_id = ?2"
            ),
            [thread_id, version_id],
        )?;
        tx.execute(
            "DELETE FROM chat_versions WHERE version_id = ?1",
            [version_id],
        )?;
        tx.execute(
            "UPDATE chat_versions SET at_message_id = ?3
              WHERE thread_id = ?1 AND at_message_id = ?2",
            [thread_id, &at, &first],
        )?;

        take_sessions_back(&tx, thread_id, &kept)?;
        for task in &kept.tasks {
            Self::write_chat_task(&tx, task)?;
        }
        if let Some(plan) = &kept.plan {
            tx.execute(
                "INSERT INTO agent_plans (thread_id, plan_json) VALUES (?1, ?2)
                 ON CONFLICT(thread_id) DO UPDATE SET plan_json = excluded.plan_json",
                params![thread_id, plan.to_string()],
            )?;
        }
        Self::rename_in(&tx, thread_id, &place, title)?;
        tx.execute(
            "UPDATE chat_threads SET updated_at = ?2 WHERE thread_id = ?1",
            params![thread_id, Utc::now().to_rfc3339()],
        )?;
        tx.commit()?;
        Ok(Corrected::Done(Box::new(machine), None))
    }

    /// The versions that can be seen in the chat, the oldest first. One that belongs to a replaced
    /// message comes back together with it.
    pub fn chat_versions(&self, thread_id: &str) -> Result<Vec<ChatVersion>> {
        let guard = self.lock();
        let mut stmt = guard.prepare_cached(
            "SELECT v.version_id, v.at_message_id, v.messages, v.set_aside_at, v.files_seq
               FROM chat_versions v JOIN chat_messages m
                 ON m.message_id = v.at_message_id AND m.thread_id = v.thread_id
              WHERE v.thread_id = ?1
              ORDER BY m.seq, (SELECT MIN(e.created_at) FROM earlier_messages e
                                WHERE e.version_id = v.version_id), v.rowid",
        )?;
        let versions = stmt.query_map([thread_id], |row| {
            Ok(ChatVersion {
                id: row.get(0)?,
                at: row.get(1)?,
                messages: row.get(2)?,
                set_aside_at: row.get(3)?,
                files_seq: row.get(4)?,
            })
        })?;
        Ok(versions.collect::<rusqlite::Result<_>>()?)
    }

    pub fn messages_of_version(
        &self,
        thread_id: &str,
        version_id: &str,
    ) -> Result<Vec<ChatMessageRecord>> {
        Self::messages_from(
            &self.lock(),
            "earlier_messages WHERE thread_id = ?1 AND version_id = ?2",
            params![thread_id, version_id],
        )
    }

    /// Whether messages were replaced after the last answer that the agent knows, and the files were
    /// left as they were then. `None`: it knows no answer.
    pub fn files_differ_since(&self, thread_id: &str, last_answer: Option<&str>) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (SELECT 1 FROM chat_versions v JOIN chat_messages m
                ON m.message_id = v.at_message_id AND m.thread_id = v.thread_id
              WHERE v.thread_id = ?1 AND v.files_differ AND v.set_aside_at > ?2)",
            [thread_id, last_answer.unwrap_or_default()],
            |row| row.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_steps::tests::{answer_to, store_with_chat};
    use mirk_core::file_changes::{FileKind, SavedFile, Sight};
    use mirk_core::restore::FilesNote;

    fn turn(request: serde_json::Value) -> ChatTurn {
        ChatTurn {
            thread_id: "t1".to_string(),
            request,
            approval: mirk_core::state_machine::ExecutionApproval::NotRequested,
            claimed: false,
            needs_resubmission: false,
        }
    }

    fn say(store: &MirkStore, task: &str) {
        let id = format!("user-{task}");
        let message = MirkStore::note_of("t1", id, "user", format!("Ask {task}"));
        store.append_message(&message).unwrap();
    }

    /// Messages with an answer each.
    fn talk(store: &MirkStore, tasks: &[&str]) {
        for task in tasks {
            say(store, task);
            store.append_message(&answer_to(task)).unwrap();
        }
    }

    fn change(store: &MirkStore, task: &str) {
        let file = SavedFile {
            path: "a.txt".to_string(),
            kind: FileKind::Changed,
            ..SavedFile::default()
        };
        let changes = TurnChanges {
            task_id: task.to_string(),
            at: Utc::now().to_rfc3339(),
            folder: "C:/shop".to_string(),
            sight: Sight::All,
            base: None,
            mark: None,
            count: 1,
            files: vec![file],
        };
        store.save_changes("t1", &changes).unwrap();
    }

    fn seen(store: &MirkStore) -> u64 {
        let session = store.get_thread("t1").unwrap().unwrap().session_id;
        store
            .get_or_create_session(&session)
            .unwrap()
            .transition_seq
    }

    fn correction<'a>(store: &MirkStore, old: &'a str, new: &'a str) -> Correction<'a> {
        Correction {
            version_id: new,
            thread_id: "t1",
            message_id: old,
            seen: seen(store),
            stopped: None,
            files: FilesThen::Stay,
            title: None,
            task_id: new,
            prompt: "Better",
            requires_approval_on_commit: false,
            chat: turn(serde_json::json!({})),
        }
    }

    /// The version that this makes has the name of the new task.
    fn correct(store: &MirkStore, old: &str, new: &str) {
        let done = store.correct_message(correction(store, old, new)).unwrap();
        assert!(matches!(done, Corrected::Done(_, Some(_))), "{done:?}");
    }

    /// The answer is there, and nothing runs any more.
    fn end(store: &MirkStore) {
        let session = store.get_thread("t1").unwrap().unwrap().session_id;
        let ended = store.force_reset_session(&session, true, "test", None);
        ended.unwrap();
    }

    fn take(store: &MirkStore, version: &str, files: FilesThen<'_>) -> Corrected {
        let new_id = format!("back-{version}");
        let seen = seen(store);
        store
            .use_version("t1", version, seen, files, None, &new_id)
            .unwrap()
    }

    fn short(messages: &[ChatMessageRecord]) -> String {
        let ids = messages.iter().map(|message| {
            let id = message.message_id.as_str();
            id.trim_start_matches("user-").replace("answer-", "=")
        });
        ids.collect::<Vec<_>>().join(" ")
    }

    fn chat(store: &MirkStore) -> String {
        let messages = store.list_messages("t1").unwrap();
        let in_order = messages.windows(2).all(|two| two[0].seq < two[1].seq);
        assert!(in_order);
        short(&messages)
    }

    /// Each version as `name@message: messages`.
    fn versions(store: &MirkStore) -> Vec<String> {
        let versions = store.chat_versions("t1").unwrap().into_iter().map(|v| {
            let messages = store.messages_of_version("t1", &v.id).unwrap();
            assert_eq!(messages.len() as u32, v.messages);
            format!("{}@{}: {}", v.id, v.at, short(&messages))
        });
        versions.collect()
    }

    #[test]
    fn both_tables_have_the_same_columns() {
        let store = store_with_chat();
        let guard = store.lock();
        let columns = |table: &str| {
            let sql = format!("SELECT name, type FROM pragma_table_info('{table}') ORDER BY name");
            let mut stmt = guard.prepare(&sql).unwrap();
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
            let rows = rows.unwrap().collect::<rusqlite::Result<Vec<_>>>();
            rows.unwrap()
        };
        let messages = columns("chat_messages");
        let mut earlier = columns("earlier_messages");
        earlier.retain(|(name, _)| name != "version_id");
        assert_eq!(earlier, messages);
        let mut named: Vec<&str> = COLUMNS.split(',').map(str::trim).collect();
        named.sort_unstable();
        let names: Vec<&str> = messages.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(named, names);
    }

    #[test]
    fn what_came_after_a_corrected_message_is_a_version_and_comes_back() {
        let store = store_with_chat();
        talk(&store, &["a", "b", "c"]);
        correct(&store, "user-b", "d");
        assert_eq!(chat(&store), "a =a d");
        assert_eq!(versions(&store), ["d@user-d: b =b c =c"]);
        let messages = store.list_messages("t1").unwrap();
        assert_eq!(messages[2].content, "Better");

        // Twice at the same place.
        store.append_message(&answer_to("d")).unwrap();
        correct(&store, "user-d", "e");
        assert_eq!(chat(&store), "a =a e");
        assert_eq!(versions(&store), ["d@user-e: b =b c =c", "e@user-e: d =d"]);

        assert!(matches!(
            take(&store, "d", FilesThen::Stay),
            Corrected::Moved
        ));
        end(&store);
        assert!(matches!(
            take(&store, "d", FilesThen::Stay),
            Corrected::Done(_, None)
        ));
        assert_eq!(chat(&store), "a =a b =b c =c");
        let now = ["e@user-b: d =d", "back-d@user-b: e"];
        assert_eq!(versions(&store), now);
        take(&store, "e", FilesThen::Stay);
        assert_eq!(chat(&store), "a =a d =d");
        let now = ["back-e@user-d: b =b c =c", "back-d@user-d: e"];
        assert_eq!(versions(&store), now);
        // The next message stands at the end.
        talk(&store, &["f"]);
        assert_eq!(chat(&store), "a =a d =d f =f");
    }

    #[test]
    fn a_version_within_a_version_comes_back_with_it() {
        let store = store_with_chat();
        talk(&store, &["a", "b"]);
        correct(&store, "user-b", "c");
        store.append_message(&answer_to("c")).unwrap();
        correct(&store, "user-a", "d");
        assert_eq!(chat(&store), "d");
        assert_eq!(versions(&store), ["d@user-d: a =a c =c"]);
        end(&store);
        take(&store, "d", FilesThen::Stay);
        assert_eq!(chat(&store), "a =a c =c");
        assert_eq!(versions(&store), ["back-d@user-a: d", "c@user-c: b =b"]);
        take(&store, "c", FilesThen::Stay);
        assert_eq!(chat(&store), "a =a b =b");
        assert_eq!(
            versions(&store),
            ["back-d@user-a: d", "back-c@user-b: c =c"]
        );

        store.delete_thread("t1").unwrap();
        let guard = store.lock();
        for table in ["chat_versions", "earlier_messages"] {
            let sql = format!("SELECT COUNT(*) FROM {table}");
            let rows: i64 = guard.query_row(&sql, [], |row| row.get(0)).unwrap();
            assert_eq!(rows, 0, "{table}");
        }
    }

    #[test]
    fn nothing_changes_when_the_chat_has_moved_on() {
        let store = store_with_chat();
        store.create_thread("t2", "F", "Other").unwrap();
        talk(&store, &["a", "b"]);
        let correct = |change: &dyn Fn(&mut Correction<'static>)| {
            let mut wanted = correction(&store, "user-b", "c");
            change(&mut wanted);
            store.correct_message(wanted).unwrap()
        };
        assert!(matches!(correct(&|c| c.seen += 1), Corrected::Moved));
        for id in ["user-x", "answer-b"] {
            assert!(matches!(correct(&|c| c.message_id = id), Corrected::Gone));
        }
        assert!(matches!(correct(&|c| c.thread_id = "t2"), Corrected::Gone));
        assert!(matches!(correct(&|c| c.thread_id = "t3"), Corrected::Gone));
        assert!(matches!(
            take(&store, "x", FilesThen::Stay),
            Corrected::Gone
        ));
        assert_eq!(chat(&store), "a =a b =b");
        assert_eq!(versions(&store), [""; 0]);
        assert_eq!(seen(&store), 0);
    }

    #[test]
    fn a_running_answer_goes_along_and_the_waiting_messages_stay() {
        let store = store_with_chat();
        talk(&store, &["a"]);
        let session = store.get_thread("t1").unwrap().unwrap().session_id;
        let send = |task: &str| {
            let origin = ClientOrigin::DesktopStudio;
            let chat = Some(turn(
                serde_json::json!({ "pictures": [format!("{task}.png")] }),
            ));
            store
                .submit_with_chat(&session, task, task, origin, false, chat)
                .unwrap()
        };
        for task in ["b", "c", "d"] {
            send(task);
        }
        say(&store, "b");
        store.set_handed(&session, "c", true).unwrap();
        let half = answer_to("b");
        let wanted = Correction {
            stopped: Some(("b", &half)),
            ..correction(&store, "user-b", "e")
        };
        let Corrected::Done(machine, Some(_)) = store.correct_message(wanted).unwrap() else {
            panic!("not corrected");
        };
        assert_eq!(chat(&store), "a =a e");
        assert_eq!(versions(&store), ["e@user-e: b =b"]);
        assert_eq!(machine.active_task.as_ref().unwrap().task_id, "e");
        let waiting = machine.pending_queue.iter();
        let waiting: Vec<_> = waiting.map(|next| (&*next.task_id, next.handed)).collect();
        assert_eq!(waiting, [("c", false), ("d", false)]);
        assert!(machine.has_next());

        // A repeated request finds its message, and one of a version is not taken for a new one.
        for task in ["a", "b", "c", "e"] {
            assert!(store.knows_task(&session, task).unwrap(), "{task}");
        }
        assert!(!store.knows_task(&session, "f").unwrap());
    }

    #[test]
    fn what_waits_can_be_made_to_wait_for_the_person() {
        let store = store_with_chat();
        let session = store.get_thread("t1").unwrap().unwrap().session_id;
        let send = |task: &str| {
            let origin = ClientOrigin::DesktopStudio;
            let chat = Some(turn(serde_json::json!({})));
            store
                .submit_with_chat(&session, task, task, origin, false, chat)
                .unwrap()
                .0
        };
        send("a");
        send("b");
        let machine = store.stop_and_pause(&session, "test", None).unwrap();
        assert!(!machine.has_next());
        assert_eq!(
            (machine.state, machine.pending_queue.len()),
            (SessionState::Idle, 1)
        );
        assert!(store
            .drain_next_queued_if_ready(&session)
            .unwrap()
            .1
            .is_none());
        // A new message goes first, and the other one goes on waiting.
        let machine = send("c");
        assert_eq!(machine.active_task.unwrap().task_id, "c");
        let (machine, next) = store
            .force_reset_session(&session, false, "test", None)
            .unwrap();
        assert!(next.is_none() && !machine.has_next());
        let (_, next) = store.run_held(&session).unwrap();
        assert_eq!(next.unwrap().0.task_id, "b");
    }

    #[test]
    fn sessions_tasks_and_the_list_of_the_agent_go_along() {
        let store = store_with_chat();
        talk(&store, &["a", "b"]);
        let cmd = Some("claude --resume s1");
        store
            .link_agent_session("t1", "codex", "c1", None, true)
            .unwrap();
        store
            .link_agent_session("t1", "claude", "s1", cmd, true)
            .unwrap();
        let task = |id: &str| ThreadTaskItem {
            task_id: id.to_string(),
            thread_id: "t1".to_string(),
            step_index: 0,
            title: id.to_string(),
            status: "completed".to_string(),
            model_name: "Opus".to_string(),
            effort: "high".to_string(),
        };
        for id in ["a", "tsk-own", "b", "b-step-2"] {
            store.upsert_chat_task(&task(id)).unwrap();
        }
        let plan = AgentPlan {
            task_id: "b".to_string(),
            ..AgentPlan::default()
        };
        store.save_agent_plan("t1", &plan).unwrap();
        let tasks = || {
            let tasks = store.list_thread_tasks("t1").unwrap().into_iter();
            tasks.map(|task| task.task_id).collect::<Vec<_>>()
        };
        let session = |tool| store.agent_session_of("t1", tool).unwrap();

        correct(&store, "user-b", "c");
        assert_eq!(tasks(), ["a", "tsk-own"]);
        assert_eq!(store.agent_plan("t1").unwrap(), None);
        assert_eq!((session("claude"), session("codex")), (None, None));
        assert!(store.linked_sessions().unwrap().is_empty());
        // The import makes no chat of it.
        assert!(store.is_external_session_linked("s1").unwrap());
        let cmd = Some("claude --resume s2");
        store
            .link_agent_session("t1", "claude", "s2", cmd, true)
            .unwrap();
        store.upsert_chat_task(&task("c")).unwrap();
        end(&store);

        take(&store, "c", FilesThen::Stay);
        assert_eq!(tasks(), ["a", "tsk-own", "b", "b-step-2"]);
        assert_eq!(store.agent_plan("t1").unwrap(), Some(plan));
        assert_eq!(session("claude").as_deref(), Some("s1"));
        let thread = store.get_thread("t1").unwrap().unwrap();
        assert_eq!(thread.resume_cmd.as_deref(), Some("claude --resume s1"));
        for id in ["s1", "s2"] {
            assert!(store.is_external_session_linked(id).unwrap(), "{id}");
        }

        take(&store, "back-c", FilesThen::Stay);
        assert_eq!(tasks(), ["a", "tsk-own", "c"]);
        assert_eq!(session("claude").as_deref(), Some("s2"));
        assert_eq!(session("codex"), None);
    }

    #[test]
    fn the_title_follows_the_first_message_until_the_person_chooses_one() {
        let store = store_with_chat();
        let title = || store.get_thread("t1").unwrap().unwrap().title;
        talk(&store, &["a"]);
        let named = |old: &str, new: &str, from: &'static str| {
            let wanted = Correction {
                title: Some(NewTitle { old, new }),
                ..correction(&store, "user-a", "b")
            };
            store.update_thread_title("t1", from).unwrap();
            store.correct_message(wanted).unwrap();
        };
        named("Ask a", "Better", "Ask a");
        assert_eq!(title(), "Better");
        end(&store);
        store.update_thread_title("t1", "My cart").unwrap();
        let back = Some(NewTitle {
            old: "Better",
            new: "Ask a",
        });
        let seen = seen(&store);
        store
            .use_version("t1", "b", seen, FilesThen::Stay, back, "v")
            .unwrap();
        assert_eq!(chat(&store), "a =a");
        assert_eq!(title(), "My cart");
    }

    fn restored(store: &MirkStore, task: &str, is_undone: bool) {
        change(store, task);
        let mut message = answer_to(task);
        message.message_id = task.to_string();
        message.content = "As before the message \"Ask b\". Read it again.".to_string();
        let note = FilesNote {
            is_undone,
            message_id: Some("user-b".to_string()),
            title: "Ask b".to_string(),
            ..FilesNote::default()
        };
        message.work.as_mut().unwrap().by_mirk = Some(Box::new(note));
        store.append_message(&message).unwrap();
    }

    #[test]
    fn what_mirk_restored_can_still_be_undone_in_the_chat() {
        let store = store_with_chat();
        talk(&store, &["a", "b"]);
        restored(&store, "restore-1", false);
        restored(&store, "restore-2", true);
        talk(&store, &["c"]);
        restored(&store, "restore-3", false);
        let wanted = Correction {
            files: FilesThen::Back {
                note: Some("restore-3"),
                is_whole: true,
            },
            ..correction(&store, "user-b", "d")
        };
        let words = || {
            let messages = store.list_messages("t1").unwrap().into_iter();
            let notes = messages.filter(|m| m.message_id.starts_with(Note::FILES));
            notes.map(|note| note.content).collect::<Vec<_>>()
        };
        assert_eq!(
            words(),
            [r#"As before the message "Ask b". Read it again."#; 3]
        );
        store.correct_message(wanted).unwrap();
        // The agent hears nothing of a message that it is not to know.
        assert_eq!(words(), ["As before. Read it again."; 2]);
        assert_eq!(chat(&store), "a =a restore-1 restore-3 d");
        assert_eq!(versions(&store), ["d@user-d: b =b restore-2 c =c"]);
        // Of the last one nothing belongs to the version.
        assert_eq!(store.chat_versions("t1").unwrap()[0].files_seq, 2);
        end(&store);
        take(&store, "d", FilesThen::Stay);
        let now = "a =a restore-1 restore-3 b =b restore-2 c =c";
        assert_eq!(chat(&store), now);
    }

    #[test]
    fn files_are_restored_from_the_right_answer_on() {
        let store = store_with_chat();
        let begins = |id: &str| {
            let since = store.changes_begin_at("t1", id).unwrap();
            since.map(|since| since.seq)
        };
        talk(&store, &["a", "b", "c"]);
        change(&store, "b");
        change(&store, "c");
        // The files stay: what `b` and `c` changed was there when `d` was written.
        correct(&store, "user-b", "d");
        change(&store, "d");
        talk(&store, &["e"]);
        change(&store, "e");
        assert_eq!(begins("user-e"), Some(4));
        assert_eq!(begins("user-d"), Some(3));
        // But not when `a` was, which itself changed nothing.
        assert_eq!(begins("user-a"), Some(1));

        end(&store);
        take(&store, "d", FilesThen::Stay);
        talk(&store, &["f"]);
        change(&store, "f");
        assert_eq!(begins("user-f"), Some(5));
        assert_eq!(begins("user-c"), Some(2));
    }

    /// A message that changed nothing and came back with its version stands below what Mirk wrote then.
    #[test]
    fn files_do_not_go_back_too_far_after_a_version() {
        let store = store_with_chat();
        talk(&store, &["a", "b", "c"]);
        change(&store, "b");
        restored(&store, "restore-1", false);
        let back = |note| FilesThen::Back {
            note: Some(note),
            is_whole: true,
        };
        let wanted = Correction {
            files: back("restore-1"),
            ..correction(&store, "user-b", "d")
        };
        store.correct_message(wanted).unwrap();
        change(&store, "d");
        end(&store);
        restored(&store, "restore-2", false);
        take(&store, "d", back("restore-2"));
        assert_eq!(chat(&store), "a =a restore-1 restore-2 b =b c =c");
        let begins = |id: &str| {
            let since = store.changes_begin_at("t1", id).unwrap();
            since.map(|since| since.seq)
        };
        assert_eq!((begins("user-c"), begins("user-b")), (Some(2), Some(1)));
    }

    #[test]
    fn nobody_knows_what_a_terminal_changed() {
        let store = store_with_chat();
        talk(&store, &["a", "b"]);
        let last = "9999-01-01T00:00:00+00:00";
        let differ = || {
            let version = &store.chat_versions("t1").unwrap()[0];
            let guard = store.lock();
            let sql = "SELECT files_differ FROM chat_versions WHERE version_id = ?1";
            let differ = guard.query_row(sql, [&version.id], |row| row.get::<_, bool>(0));
            differ.unwrap()
        };
        assert!(!store.files_differ_since("t1", Some(last)).unwrap());
        correct(&store, "user-b", "c");
        assert!(
            !differ(),
            "these answers changed nothing, and Mirk saw that"
        );
        let note = |id: &str| {
            let note = MirkStore::note_of("t1", id.into(), "assistant", "Done".into());
            store.append_message(&note).unwrap();
        };
        store.delete_thread("t1").unwrap();
        store.create_thread("t1", "F", "New chat").unwrap();
        talk(&store, &["a", "b"]);
        note("error-b");
        note("m-1");
        correct(&store, "user-b", "c");
        assert!(differ());
    }

    #[test]
    fn a_message_that_becomes_a_yes_starts_the_plan_above_it() {
        let store = store_with_chat();
        talk(&store, &["a", "b"]);
        let wanted = Correction {
            chat: turn(serde_json::json!({ "starts_plan": "answer-a" })),
            ..correction(&store, "user-b", "c")
        };
        store.correct_message(wanted).unwrap();
        let messages = store.list_messages("t1").unwrap();
        let (plan, cut) = ("answer-a".to_string(), false);
        let started = PlanMark::Started { plan, cut };
        assert_eq!(messages.last().unwrap().planning, Some(started));
    }

    /// Stop is pressed once more while the answer still ends.
    #[test]
    fn the_text_of_a_stopped_answer_is_not_lost_by_a_second_stop() {
        let store = store_with_chat();
        let session = store.get_thread("t1").unwrap().unwrap().session_id;
        let origin = ClientOrigin::DesktopStudio;
        let chat = Some(turn(serde_json::json!({})));
        store
            .submit_with_chat(&session, "a", "a", origin, false, chat)
            .unwrap();
        say(&store, "a");
        store
            .keep_unsaved_answer(&session, "a", &answer_to("a"))
            .unwrap();
        end(&store);
        end(&store);
        assert_eq!(self::chat(&store), "a =a");
    }

    #[test]
    fn an_imported_chat_follows_its_session_again_when_its_version_is_back() {
        let store = store_with_chat();
        let import = |keys: &[&str]| {
            let messages = keys.iter().map(|key| ImportedMessageInput {
                message_id: format!("m-{key}"),
                key: key.to_string(),
                role: "user".to_string(),
                content: key.to_string(),
                model_name: None,
                created_at: None,
            });
            let input = ImportedThreadInput {
                thread_id: "i1".to_string(),
                folder: "F".to_string(),
                working_dir: None,
                title: "By hand".to_string(),
                source_agent: "codex".to_string(),
                external_session_id: "s-1".to_string(),
                resume_cmd: Some("codex resume s-1".to_string()),
                subagent_count: 0,
                selection_reason: String::new(),
                default_model_name: "Codex".to_string(),
                messages: messages.collect(),
                touched_files: Vec::new(),
                force: false,
                computer: None,
            };
            store.upsert_imported_session(&input).unwrap()
        };
        import(&["one", "two"]);
        let wanted = Correction {
            thread_id: "i1",
            seen: 0,
            chat: ChatTurn {
                thread_id: "i1".to_string(),
                ..turn(serde_json::json!({}))
            },
            ..correction(&store, "m-two", "c")
        };
        let done = store.correct_message(wanted).unwrap();
        assert!(matches!(done, Corrected::Done(..)), "{done:?}");
        let skipped = import(&["one", "two", "three"]).skipped_reason;
        assert_eq!(skipped.as_deref(), Some("linked"));
        let session = store.get_thread("i1").unwrap().unwrap().session_id;
        store
            .force_reset_session(&session, true, "test", None)
            .unwrap();
        let use_it = |id: &str, again: &str| {
            let seen = store.get_or_create_session(&session).unwrap();
            let seen = seen.transition_seq;
            store
                .use_version("i1", id, seen, FilesThen::Stay, None, again)
                .unwrap();
        };
        use_it("c", "back");
        assert_eq!(import(&["one", "two", "three"]).skipped_reason, None);
        let texts = store.list_messages("i1").unwrap().into_iter();
        let texts: Vec<_> = texts.map(|message| message.content).collect();
        assert_eq!(texts, ["one", "two", "three"]);

        // Not when the chat has moved to another folder since: nobody goes on with that session.
        use_it("back", "again");
        {
            let mut guard = store.lock();
            let tx = guard.transaction().unwrap();
            forget_sessions(&tx, "i1").unwrap();
            tx.commit().unwrap();
        }
        use_it("again", "last");
        let skipped = import(&["one", "two", "three", "four"]).skipped_reason;
        assert_eq!(skipped.as_deref(), Some("linked"));
    }

    #[test]
    fn the_agent_hears_that_the_files_differ_until_it_has_answered() {
        let store = store_with_chat();
        talk(&store, &["a", "b"]);
        let last = || {
            let messages = store.list_messages("t1").unwrap();
            let answer = messages.iter().rfind(|message| message.role == "assistant");
            answer.map(|answer| answer.created_at.clone())
        };
        let differ = || store.files_differ_since("t1", last().as_deref()).unwrap();
        // Words leave nothing behind.
        store
            .save_changes(
                "t1",
                &TurnChanges {
                    task_id: "b".to_string(),
                    at: Utc::now().to_rfc3339(),
                    folder: "C:/shop".to_string(),
                    sight: Sight::All,
                    base: None,
                    mark: None,
                    count: 0,
                    files: Vec::new(),
                },
            )
            .unwrap();
        correct(&store, "user-b", "c");
        assert!(!differ());
        change(&store, "c");
        store.append_message(&answer_to("c")).unwrap();
        correct(&store, "user-c", "d");
        assert!(differ());
        store.append_message(&answer_to("d")).unwrap();
        assert!(!differ());

        // The files of `c` are still there, and `b` knows nothing of them.
        end(&store);
        take(&store, "c", FilesThen::Stay);
        assert!(differ());
        take(
            &store,
            "back-c",
            FilesThen::Back {
                note: None,
                is_whole: true,
            },
        );
        assert!(!differ());
    }

    #[test]
    fn pictures_and_sizes_of_replaced_messages() {
        let store = store_with_chat();
        let with_picture = ChatMessageRecord {
            pictures: vec!["a.png".to_string()],
            ..MirkStore::note_of("t1", "user-a".into(), "user", "Look".into())
        };
        store.append_message(&with_picture).unwrap();
        let used = |task: &str, context| {
            let used = TokenUse {
                thread_id: "t1".to_string(),
                task_id: task.to_string(),
                purpose: "answer".to_string(),
                provider: "claude_code".to_string(),
                model: "opus".to_string(),
                context,
                ..TokenUse::default()
            };
            store.add_token_use(&used).unwrap();
        };
        let size = || {
            let last = store.last_call("t1", "claude_code").unwrap();
            last.map(|last| last.context)
        };
        used("a", 9_000);
        talk(&store, &["b"]);
        used("b", 180_000);
        correct(&store, "user-b", "c");
        assert_eq!(size(), Some(9_000));
        correct(&store, "user-a", "d");
        assert_eq!(size(), None);
        // The picture is still needed.
        assert_eq!(store.pictures_in("t1").unwrap(), ["a.png"]);
    }

    #[test]
    fn a_long_chat_is_moved_at_once() {
        let store = store_with_chat();
        store
            .lock()
            .execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
                 INSERT INTO chat_messages (message_id, thread_id, seq, role, content, created_at)
                 SELECT 'user-m' || i, 't1', i, 'user', 'Ask', '2027-01-01T00:00:00+00:00' FROM n",
            )
            .unwrap();
        correct(&store, "user-m2", "a");
        end(&store);
        take(&store, "a", FilesThen::Stay);
        let messages = store.list_messages("t1").unwrap();
        assert_eq!(messages.len(), 5000);
        assert_eq!(messages[4999].message_id, "user-m5000");
    }
}
