//! The steps of the answers. They stay with the chat; what they printed goes after 30 days.

use super::*;
use mirk_core::steps::{AnswerWork, TurnStep, LISTED_STEPS};
use serde::de::DeserializeOwned;

pub(crate) const TABLE: &str = "CREATE TABLE IF NOT EXISTS turn_steps (
        thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
        task_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        parent INTEGER NULL,
        who TEXT NOT NULL,
        kind TEXT NOT NULL,
        state TEXT NOT NULL,
        title TEXT NOT NULL,
        path TEXT NULL,
        exit_code INTEGER NULL,
        ms INTEGER NULL,
        printed_at TEXT NULL,
        output TEXT NULL,
        PRIMARY KEY (thread_id, task_id, seq)
     );
     CREATE INDEX IF NOT EXISTS turn_steps_open ON turn_steps(state)
        WHERE state IN ('running', 'background');
     CREATE INDEX IF NOT EXISTS turn_steps_printed ON turn_steps(printed_at)
        WHERE printed_at IS NOT NULL;";

/// Stands in the place of an output, so that nobody reads that the step printed nothing.
const REMOVED: &str = "… (removed: Mirk keeps what steps printed for 30 days) …";

/// A step with what it printed.
#[derive(Debug, Clone, PartialEq)]
pub struct StepRow {
    pub step: TurnStep,
    pub output: Option<String>,
}

/// The value of a unit variant in the column `idx`.
pub(crate) fn enum_in<T: DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    idx: usize,
) -> rusqlite::Result<T> {
    let word = serde_json::Value::String(row.get(idx)?);
    serde_json::from_value(word).map_err(|e| json_column_error(idx, e))
}

impl MirkStore {
    /// Whether a command of the answer has this word in it.
    pub fn task_ran(&self, thread_id: &str, task_id: &str, word: &str) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM turn_steps
              WHERE thread_id = ?1 AND task_id = ?2 AND instr(title, ?3) > 0)",
            [thread_id, task_id, word],
            |row| row.get(0),
        )?)
    }

    /// The message begins to run: what a first try of it did does not count.
    pub fn begin_steps(&self, thread_id: &str, task_id: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM turn_steps WHERE thread_id = ?1 AND task_id = ?2",
            [thread_id, task_id],
        )?;
        Ok(())
    }

    /// Writes a group and returns the numbers of the whole answer. A chat that is gone gets nothing.
    pub fn save_steps(
        &self,
        thread_id: &str,
        task_id: &str,
        rows: &[StepRow],
    ) -> Result<AnswerWork> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO turn_steps (thread_id, task_id, seq, parent, who, kind, state, title,
                     path, exit_code, ms, printed_at, output)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
                  WHERE EXISTS (SELECT 1 FROM chat_threads WHERE thread_id = ?1)
                 ON CONFLICT (thread_id, task_id, seq) DO UPDATE SET kind = excluded.kind,
                     state = excluded.state, title = excluded.title, path = excluded.path,
                     exit_code = excluded.exit_code, ms = excluded.ms,
                     printed_at = excluded.printed_at, output = excluded.output",
            )?;
            for StepRow { step, output } in rows {
                stmt.execute(params![
                    thread_id,
                    task_id,
                    step.seq,
                    step.parent,
                    step.who,
                    enum_to_string(&step.kind)?,
                    enum_to_string(&step.state)?,
                    step.title,
                    step.path,
                    step.exit_code,
                    step.ms.map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                    output.as_ref().map(|_| &now),
                    output,
                ])?;
            }
        }
        let work = count(&tx, thread_id, task_id)?;
        tx.commit()?;
        Ok(work)
    }

    /// How many there are, and those that have words, as the list shows them.
    pub fn steps_of(&self, thread_id: &str, task_id: &str) -> Result<(u32, Vec<TurnStep>)> {
        let guard = self.lock();
        let all = count(&guard, thread_id, task_id)?.steps;
        let mut stmt = guard.prepare_cached(
            "SELECT seq, parent, who, kind, title, path, state, exit_code, ms FROM turn_steps
              WHERE thread_id = ?1 AND task_id = ?2 AND seq <= ?3 ORDER BY seq",
        )?;
        let steps = stmt.query_map(params![thread_id, task_id, LISTED_STEPS], |row| {
            let step = TurnStep {
                seq: row.get(0)?,
                parent: row.get(1)?,
                who: row.get(2)?,
                kind: enum_in(row, 3)?,
                title: row.get(4)?,
                path: row.get(5)?,
                state: enum_in(row, 6)?,
                exit_code: row.get(7)?,
                ms: row.get::<_, Option<i64>>(8)?.map(|ms| ms.max(0) as u64),
            };
            Ok(step.for_the_list())
        })?;
        Ok((all, steps.collect::<rusqlite::Result<_>>()?))
    }

    /// The whole title and the output of one step.
    pub fn step_text(
        &self,
        thread_id: &str,
        task_id: &str,
        seq: u32,
    ) -> Result<Option<(String, Option<String>)>> {
        let step = self.lock().query_row(
            "SELECT title, output FROM turn_steps WHERE thread_id = ?1 AND task_id = ?2 AND seq = ?3",
            params![thread_id, task_id, seq],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        Ok(step.optional()?)
    }

    /// Removes what was printed before `cutoff`.
    pub fn clear_old_outputs(&self, cutoff: &str) -> Result<usize> {
        Ok(self.lock().execute(
            "UPDATE turn_steps SET output = ?2, printed_at = NULL WHERE printed_at < ?1",
            [cutoff, REMOVED],
        )?)
    }
}

/// The numbers of an answer, without those of its files.
pub(crate) fn count(conn: &Connection, thread_id: &str, task_id: &str) -> Result<AnswerWork> {
    let mut stmt = conn.prepare_cached(
        "SELECT COUNT(*) FILTER (WHERE kind != 'unseen'),
                COUNT(*) FILTER (WHERE kind = 'command'),
                COUNT(*) FILTER (WHERE state = 'failed'),
                COUNT(*) FILTER (WHERE kind = 'unseen') > 0
           FROM turn_steps WHERE thread_id = ?1 AND task_id = ?2",
    )?;
    Ok(stmt.query_row([thread_id, task_id], |row| {
        Ok(AnswerWork {
            steps: row.get(0)?,
            commands: row.get(1)?,
            failed: row.get(2)?,
            unseen: row.get(3)?,
            ..AnswerWork::of(task_id)
        })
    })?)
}

/// Nobody will tell any more how these ended. Only a command in the background can go on without its tool.
pub(crate) fn end_lost(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE turn_steps SET state = 'unfinished'
          WHERE state IN ('running', 'background') AND (state = 'running' OR kind != 'command')",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mirk_core::steps::{StepKind, StepState};

    pub(crate) fn store_with_chat() -> MirkStore {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t1", "F", "Chat").unwrap();
        store
    }

    /// An answer of the chat as whoever saves it writes it down.
    pub(crate) fn answer_to(task: &str) -> ChatMessageRecord {
        ChatMessageRecord {
            work: Some(AnswerWork::of(task)),
            ..MirkStore::note_of(
                "t1",
                format!("answer-{task}"),
                "assistant",
                "Done.".to_string(),
            )
        }
    }

    pub(crate) fn work_in(store: &MirkStore, at: usize) -> AnswerWork {
        let messages = store.list_messages("t1").unwrap();
        messages[at].work.clone().unwrap()
    }

    fn row(seq: u32, kind: StepKind, state: StepState) -> StepRow {
        StepRow {
            step: TurnStep {
                seq,
                parent: None,
                who: "Opus".to_string(),
                kind,
                title: format!("step {seq}"),
                path: None,
                state,
                exit_code: None,
                ms: None,
            },
            output: None,
        }
    }

    #[test]
    fn the_numbers_are_counted_when_the_answer_is_written() {
        let store = store_with_chat();
        let running = row(1, StepKind::Command, StepState::Running);
        store.save_steps("t1", "a", &[running]).unwrap();
        let rows = [
            row(1, StepKind::Command, StepState::Failed),
            row(2, StepKind::Read, StepState::Done),
            row(3, StepKind::Unseen, StepState::Done),
        ];
        let work = store.save_steps("t1", "a", &rows).unwrap();
        let of_other = [row(1, StepKind::Edit, StepState::Done)];
        store.save_steps("t1", "b", &of_other).unwrap();
        // Whoever saves the answer may say anything about it.
        let mut answer = answer_to("a");
        answer.work.as_mut().unwrap().steps = 99;
        store.append_message(&answer).unwrap();
        let saved = work_in(&store, 0);
        assert_eq!(saved, work);
        assert_eq!((saved.steps, saved.commands, saved.failed), (2, 1, 1));
        assert!(saved.unseen);
        assert_eq!(store.steps_of("t1", "a").unwrap().0, 2);
    }

    #[test]
    fn a_refused_or_unfinished_step_has_not_failed() {
        let store = store_with_chat();
        let states = [
            StepState::Refused,
            StepState::Unfinished,
            StepState::Background,
        ];
        let rows = (1..).zip(states);
        let rows: Vec<_> = rows
            .map(|(seq, state)| row(seq, StepKind::Command, state))
            .collect();
        let work = store.save_steps("t1", "a", &rows).unwrap();
        assert_eq!((work.steps, work.commands, work.failed), (3, 3, 0));
    }

    #[test]
    fn all_steps_count_although_not_all_are_listed() {
        let store = store_with_chat();
        let rows = (1..=LISTED_STEPS + 5).map(|seq| row(seq, StepKind::Read, StepState::Done));
        let mut rows: Vec<_> = rows.collect();
        rows[0].step.title = "ş".repeat(1_000);
        store.save_steps("t1", "a", &rows).unwrap();
        let (count, listed) = store.steps_of("t1", "a").unwrap();
        assert_eq!(count, LISTED_STEPS + 5);
        assert_eq!(listed.len(), LISTED_STEPS as usize);
        assert!(listed[0].title.ends_with('…'));
        let whole = store.step_text("t1", "a", 1).unwrap().unwrap();
        assert_eq!(whole.0.chars().count(), 1_000);
        assert_eq!(store.step_text("t1", "a", 9_999).unwrap(), None);
    }

    #[test]
    fn a_message_that_runs_again_begins_without_steps() {
        let store = store_with_chat();
        let done = [row(1, StepKind::Read, StepState::Done)];
        for task in ["a", "b"] {
            store.save_steps("t1", task, &done).unwrap();
        }
        store.begin_steps("t1", "a").unwrap();
        assert_eq!(store.steps_of("t1", "a").unwrap(), (0, Vec::new()));
        assert_eq!(store.steps_of("t1", "b").unwrap().0, 1);
    }

    fn crash_during(prompt_is_saved: bool) -> MirkStore {
        let store = store_with_chat();
        let session = store.get_thread("t1").unwrap().unwrap().session_id;
        let chat = ChatTurn {
            thread_id: "t1".to_string(),
            request: serde_json::json!({}),
            approval: Default::default(),
            claimed: prompt_is_saved,
            needs_resubmission: false,
        };
        let from = ClientOrigin::DesktopStudio;
        store
            .submit_with_chat(&session, "a", "Go", from, false, Some(chat))
            .unwrap();
        if prompt_is_saved {
            let prompt = MirkStore::note_of("t1", "user-a".to_string(), "user", "Go".to_string());
            store.append_message(&prompt).unwrap();
            let rows = [
                row(1, StepKind::Command, StepState::Done),
                row(2, StepKind::Command, StepState::Running),
                row(3, StepKind::Command, StepState::Background),
                row(4, StepKind::Helper, StepState::Background),
            ];
            store.save_steps("t1", "a", &rows).unwrap();
        }
        store.recover_interrupted_sessions_on_boot().unwrap();
        store
    }

    #[test]
    fn a_start_ends_the_steps_of_a_crash() {
        let store = crash_during(true);
        let steps = store.steps_of("t1", "a").unwrap().1;
        let states: Vec<_> = steps.iter().map(|step| step.state).collect();
        let lost = StepState::Unfinished;
        assert_eq!(states, [StepState::Done, lost, StepState::Background, lost]);
        let work = work_in(&store, 1);
        assert_eq!((work.task.as_str(), work.steps), ("a", 4));
    }

    #[test]
    fn a_message_that_never_ran_has_no_numbers() {
        let store = crash_during(false);
        let messages = store.list_messages("t1").unwrap();
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().all(|message| message.work.is_none()));
    }

    #[test]
    fn old_outputs_go_and_say_so() {
        let store = store_with_chat();
        let mut printed = row(1, StepKind::Command, StepState::Done);
        printed.output = Some("a.rs".to_string());
        let silent = row(2, StepKind::Command, StepState::Done);
        store.save_steps("t1", "a", &[printed, silent]).unwrap();
        let output = |seq| store.step_text("t1", "a", seq).unwrap().unwrap().1;
        let past = (Utc::now() - chrono::Duration::days(1)).to_rfc3339();
        assert_eq!(store.clear_old_outputs(&past).unwrap(), 0);
        assert_eq!(output(1).as_deref(), Some("a.rs"));
        let soon = (Utc::now() + chrono::Duration::days(1)).to_rfc3339();
        assert_eq!(store.clear_old_outputs(&soon).unwrap(), 1);
        assert_eq!(output(1).as_deref(), Some(REMOVED));
        assert_eq!(output(2), None);
        assert_eq!(store.clear_old_outputs(&soon).unwrap(), 0);
        assert_eq!(store.steps_of("t1", "a").unwrap().0, 2);
    }

    #[test]
    fn steps_go_with_their_chat_and_none_come_after_it() {
        let store = store_with_chat();
        let done = [row(1, StepKind::Read, StepState::Done)];
        store.save_steps("t1", "a", &done).unwrap();
        store.delete_thread("t1").unwrap();
        assert_eq!(store.steps_of("t1", "a").unwrap().0, 0);
        let work = store.save_steps("t1", "a", &done).unwrap();
        assert_eq!(work, AnswerWork::of("a"));
    }

    #[test]
    fn an_older_database_gets_the_column_and_the_tables() {
        let path = std::env::temp_dir().join(format!("mirk-work-{}.db", std::process::id()));
        let store = MirkStore::open(&path).unwrap();
        store.create_thread("t1", "F", "Chat").unwrap();
        let old = MirkStore::note_of("t1", "old".to_string(), "assistant", "Old.".to_string());
        store.append_message(&old).unwrap();
        drop(store);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP VIEW all_chat_messages;
             ALTER TABLE chat_messages DROP COLUMN work_json;
             DROP TABLE turn_steps; DROP TABLE turn_files; DROP TABLE turn_changes;
             PRAGMA user_version = 15;",
        )
        .unwrap();
        drop(conn);
        for task in ["a", "b"] {
            let store = MirkStore::open(&path).unwrap();
            let done = [row(1, StepKind::Read, StepState::Done)];
            store.save_steps("t1", task, &done).unwrap();
            store.append_message(&answer_to(task)).unwrap();
            let messages = store.list_messages("t1").unwrap();
            assert_eq!(messages[0].work, None);
            assert_eq!(messages.last().unwrap().work.as_ref().unwrap().steps, 1);
        }
        let _ = std::fs::remove_file(&path);
    }
}
