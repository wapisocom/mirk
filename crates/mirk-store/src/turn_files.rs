//! What the answers changed: a row for each answer, and one for each of its files. The texts of the
//! files are not in here, but in an archive next to the database.

use super::*;
use crate::turn_steps::enum_in;
use mirk_core::file_changes::{SavedFile, Sight};

/// Two tables, because "changed nothing" and "nobody knows" both have no file. `seq` gives the order:
/// a clock can go back.
pub(crate) const TABLES: &str = "CREATE TABLE IF NOT EXISTS turn_changes (
        thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
        task_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        at TEXT NOT NULL,
        folder TEXT NOT NULL,
        sight TEXT NOT NULL,
        base TEXT NULL,
        mark TEXT NULL,
        files INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (thread_id, task_id)
     ) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS turn_files (
        thread_id TEXT NOT NULL,
        task_id TEXT NOT NULL,
        nr INTEGER NOT NULL,
        path TEXT NOT NULL,
        kind TEXT NOT NULL,
        from_nr INTEGER NULL,
        additions INTEGER NULL,
        deletions INTEGER NULL,
        before_sum INTEGER NULL,
        after_sum INTEGER NULL,
        is_exact INTEGER NOT NULL,
        has_older INTEGER NOT NULL,
        PRIMARY KEY (thread_id, task_id, nr),
        FOREIGN KEY (thread_id, task_id) REFERENCES turn_changes(thread_id, task_id)
            ON DELETE CASCADE ON UPDATE CASCADE
     ) WITHOUT ROWID;";

/// What an answer changed.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnChanges {
    pub task_id: String,
    pub at: String,
    /// The folder that the paths begin in. A chat can get another one.
    pub folder: String,
    pub sight: Sight,
    /// The commit from before the answer.
    pub base: Option<String>,
    /// The name of the archive with the texts. `None`: there are none, or they could not be saved.
    pub mark: Option<String>,
    /// How many files, also when not all of them have a row.
    pub count: u32,
    pub files: Vec<SavedFile>,
}

/// Makes the row of an answer whose changes nobody knows yet. How many rows: 0 when the chat is gone.
fn expect(conn: &Connection, thread_id: &str, task_id: &str, folder: &str) -> Result<usize> {
    Ok(conn.execute(
        "INSERT INTO turn_changes (thread_id, task_id, seq, at, folder, sight)
         SELECT ?1, ?2,
                (SELECT COALESCE(MAX(seq), 0) + 1 FROM turn_changes WHERE thread_id = ?1),
                ?3, ?4, 'none'
          WHERE EXISTS (SELECT 1 FROM chat_threads WHERE thread_id = ?1)
         ON CONFLICT (thread_id, task_id) DO UPDATE
            SET sight = CASE files WHEN 0 THEN 'none' ELSE 'partly' END",
        params![thread_id, task_id, Utc::now().to_rfc3339(), folder],
    )?)
}

/// Writes the row of an entry and those of its files, in place of what was saved for it. Whether the
/// chat is still there.
pub(crate) fn put_changes(conn: &Connection, thread_id: &str, turn: &TurnChanges) -> Result<bool> {
    if expect(conn, thread_id, &turn.task_id, &turn.folder)? == 0 {
        return Ok(false);
    }
    conn.execute(
        "UPDATE turn_changes SET at = ?3, folder = ?4, sight = ?5, base = ?6, mark = ?7,
             files = ?8 WHERE thread_id = ?1 AND task_id = ?2",
        params![
            thread_id,
            turn.task_id,
            turn.at,
            turn.folder,
            enum_to_string(&turn.sight)?,
            turn.base,
            turn.mark,
            turn.count,
        ],
    )?;
    conn.execute(
        "DELETE FROM turn_files WHERE thread_id = ?1 AND task_id = ?2",
        [thread_id, &turn.task_id],
    )?;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO turn_files (thread_id, task_id, nr, path, kind, from_nr, additions,
             deletions, before_sum, after_sum, is_exact, has_older)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    for file in &turn.files {
        stmt.execute(params![
            thread_id,
            turn.task_id,
            file.nr,
            file.path,
            enum_to_string(&file.kind)?,
            file.from_nr,
            file.additions,
            file.deletions,
            file.sums[0],
            file.sums[1],
            file.is_exact,
            file.has_older,
        ])?;
    }
    Ok(true)
}

/// In the order of the answers: that of one task, or all from a number on.
pub(crate) fn changes_of(
    conn: &Connection,
    thread_id: &str,
    task_id: Option<&str>,
    from_seq: i64,
) -> Result<Vec<TurnChanges>> {
    let mut turns = conn.prepare_cached(
        "SELECT task_id, at, folder, sight, base, mark, files FROM turn_changes
          WHERE thread_id = ?1 AND (?2 IS NULL OR task_id = ?2) AND seq >= ?3 ORDER BY seq",
    )?;
    let turns = turns.query_map(params![thread_id, task_id, from_seq], |row| {
        Ok(TurnChanges {
            task_id: row.get(0)?,
            at: row.get(1)?,
            folder: row.get(2)?,
            sight: enum_in(row, 3)?,
            base: row.get(4)?,
            mark: row.get(5)?,
            count: row.get(6)?,
            files: Vec::new(),
        })
    })?;
    let mut turns = turns.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut files = conn.prepare_cached(
        "SELECT nr, path, kind, from_nr, additions, deletions, before_sum, after_sum, is_exact,
                has_older
           FROM turn_files WHERE thread_id = ?1 AND task_id = ?2 ORDER BY nr",
    )?;
    for turn in &mut turns {
        let rows = files.query_map([thread_id, &turn.task_id], |row| {
            Ok(SavedFile {
                nr: row.get(0)?,
                path: row.get(1)?,
                kind: enum_in(row, 2)?,
                from_nr: row.get(3)?,
                additions: row.get(4)?,
                deletions: row.get(5)?,
                sums: [row.get(6)?, row.get(7)?],
                is_exact: row.get(8)?,
                has_older: row.get(9)?,
            })
        })?;
        turn.files = rows.collect::<rusqlite::Result<_>>()?;
    }
    Ok(turns)
}

impl MirkStore {
    /// A tool starts for this answer; until its changes are saved, nobody knows them. `is_first`: its
    /// first call. What an earlier try of the same message changed stays, under another name.
    pub fn expect_changes(
        &self,
        thread_id: &str,
        task_id: &str,
        folder: &str,
        is_first: bool,
    ) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if is_first {
            tx.execute(
                "UPDATE turn_changes SET task_id = task_id || '.' || seq
                  WHERE thread_id = ?1 AND task_id = ?2",
                [thread_id, task_id],
            )?;
        }
        expect(&tx, thread_id, task_id, folder)?;
        Ok(tx.commit()?)
    }

    /// Takes the place of what was saved for this answer. Whether the answer is in the chat already;
    /// `None`: the chat is gone.
    pub fn save_changes(&self, thread_id: &str, turn: &TurnChanges) -> Result<Option<bool>> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !put_changes(&tx, thread_id, turn)? {
            return Ok(None);
        }
        let is_answered = tell_answer(&tx, thread_id, &turn.task_id)? > 0;
        tx.commit()?;
        Ok(Some(is_answered))
    }

    /// In the order of the answers; with `task_id` only that one.
    pub fn changes_in(&self, thread_id: &str, task_id: Option<&str>) -> Result<Vec<TurnChanges>> {
        let mut guard = self.lock();
        // Rows and files of the same moment.
        let view = guard.transaction()?;
        changes_of(&view, thread_id, task_id, 0)
    }

    /// The names of the archives that belong to the chat.
    pub fn change_marks(&self, thread_id: &str) -> Result<HashSet<String>> {
        let guard = self.lock();
        let mut stmt = guard
            .prepare("SELECT mark FROM turn_changes WHERE thread_id = ?1 AND mark IS NOT NULL")?;
        let marks = stmt.query_map([thread_id], |row| row.get(0))?;
        Ok(marks.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether the chat has answers of which nothing can be known here: imported, or from before
    /// version 0.10.0. Notes of Mirk itself are no answers.
    pub fn has_answers_elsewhere(&self, thread_id: &str) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (SELECT 1 FROM chat_messages
                WHERE thread_id = ?1 AND role = 'assistant' AND work_json IS NULL
                  AND message_id NOT GLOB 'error-*' AND message_id NOT GLOB 'compact-*'
                  AND message_id NOT GLOB 'gate-*')",
            [thread_id],
            |row| row.get(0),
        )?)
    }
}

/// Puts `files` and `sight` into the message that answers the task, if both are there by now. How many
/// messages: 0 or 1.
pub(crate) fn tell_answer(conn: &Connection, thread_id: &str, task_id: &str) -> Result<usize> {
    let tell = |table: &str| {
        let sql = format!(
            "UPDATE {table}
                SET work_json = json_set(work_json, '$.files', c.files, '$.sight', c.sight)
               FROM turn_changes c
              WHERE c.thread_id = ?1 AND c.task_id = ?2 AND {table}.thread_id = ?1
                AND json_valid({table}.work_json)
                AND json_extract({table}.work_json, '$.task') = ?2"
        );
        conn.execute(&sql, [thread_id, task_id])
    };
    Ok(tell("chat_messages")? + tell("earlier_messages")?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_steps::tests::{answer_to, store_with_chat, work_in};
    use mirk_core::file_changes::FileKind;

    fn file(nr: u32, path: &str) -> SavedFile {
        SavedFile {
            nr,
            path: path.to_string(),
            kind: FileKind::New,
            from_nr: Some(7),
            additions: Some(3),
            deletions: None,
            sums: [None, Some(-5)],
            is_exact: true,
            has_older: false,
        }
    }

    fn turn(task: &str, files: Vec<SavedFile>) -> TurnChanges {
        TurnChanges {
            task_id: task.to_string(),
            at: "2027-01-01T10:00:00+00:00".to_string(),
            folder: "C:/shop".to_string(),
            sight: Sight::All,
            base: Some("abc".to_string()),
            mark: Some(format!("mark-of-{task}")),
            count: files.len() as u32,
            files,
        }
    }

    #[test]
    fn the_number_reaches_the_message_in_either_order() {
        let store = store_with_chat();
        store.append_message(&answer_to("a")).unwrap();
        let files = vec![file(0, "a.rs"), file(1, "yeni şey.rs")];
        let changes = turn("a", files.clone());
        assert_eq!(store.save_changes("t1", &changes).unwrap(), Some(true));
        assert_eq!(store.changes_in("t1", Some("a")).unwrap(), [changes]);

        let later = turn("b", files);
        assert_eq!(store.save_changes("t1", &later).unwrap(), Some(false));
        store.append_message(&answer_to("b")).unwrap();
        for at in [0, 1] {
            let work = work_in(&store, at);
            assert_eq!((work.files, work.sight, work.steps), (2, Sight::All, 0));
        }
        let marks = ["mark-of-a", "mark-of-b"].map(str::to_string);
        assert_eq!(store.change_marks("t1").unwrap(), HashSet::from(marks));
    }

    #[test]
    fn a_call_that_never_ended_is_not_known() {
        let store = store_with_chat();
        let expect = |is_first| {
            store
                .expect_changes("t1", "a", "C:/shop", is_first)
                .unwrap();
            store.changes_in("t1", None).unwrap()[0].sight
        };
        assert_eq!(expect(true), Sight::None);
        store.save_changes("t1", &turn("a", Vec::new())).unwrap();
        assert_eq!(expect(false), Sight::None);
        store
            .save_changes("t1", &turn("a", vec![file(0, "a.rs")]))
            .unwrap();
        // What the calls before it changed is known.
        assert_eq!(expect(false), Sight::Partly);
        assert_eq!(store.changes_in("t1", None).unwrap()[0].files.len(), 1);
    }

    #[test]
    fn a_message_that_runs_again_keeps_what_its_first_try_changed() {
        let store = store_with_chat();
        store
            .save_changes("t1", &turn("a", vec![file(0, "a.rs")]))
            .unwrap();
        store.expect_changes("t1", "a", "C:/shop", true).unwrap();
        let tries = store.changes_in("t1", None).unwrap();
        let names: Vec<_> = tries.iter().map(|turn| turn.task_id.as_str()).collect();
        assert_eq!(names, ["a.1", "a"]);
        assert_eq!((tries[0].files.len(), tries[1].files.len()), (1, 0));
    }

    #[test]
    fn answers_keep_their_order_and_go_with_the_chat() {
        let store = store_with_chat();
        for task in ["z", "a", "m"] {
            store.expect_changes("t1", task, "", true).unwrap();
        }
        store
            .save_changes("t1", &turn("z", vec![file(0, "a.rs")]))
            .unwrap();
        let order = store.changes_in("t1", None).unwrap();
        let order: Vec<_> = order.iter().map(|turn| turn.task_id.as_str()).collect();
        assert_eq!(order, ["z", "a", "m"]);
        store.delete_thread("t1").unwrap();
        assert!(store.changes_in("t1", None).unwrap().is_empty());
        assert_eq!(
            store.save_changes("t1", &turn("z", Vec::new())).unwrap(),
            None
        );
        store.expect_changes("t1", "z", "", true).unwrap();
        assert!(store.changes_in("t1", None).unwrap().is_empty());
    }

    #[test]
    fn own_notes_are_no_answers_from_elsewhere() {
        let store = store_with_chat();
        let note = |id: &str, role| MirkStore::note_of("t1", id.to_string(), role, "x".to_string());
        for (id, role) in [
            ("user-a", "user"),
            ("error-a", "assistant"),
            ("compact-a", "assistant"),
            ("gate-a", "assistant"),
        ] {
            store.append_message(&note(id, role)).unwrap();
        }
        store.append_message(&answer_to("a")).unwrap();
        assert!(!store.has_answers_elsewhere("t1").unwrap());
        store.append_message(&note("m7", "assistant")).unwrap();
        assert!(store.has_answers_elsewhere("t1").unwrap());
    }
}
