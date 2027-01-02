//! Files that Mirk itself wrote in a project, e.g. to restore them. Each time is an entry like the one
//! of an answer (see [`crate::turn_files`]), with one more row here. It is on the disk before the first
//! file is written, so that after a crash nobody has to guess.

use super::*;
use crate::turn_files::{changes_of, put_changes};
use mirk_core::file_changes::Sight;
use mirk_core::restore::{Aim, CopyThen, FilesNote};

pub(crate) const TABLE: &str = "CREATE TABLE IF NOT EXISTS file_writes (
        thread_id TEXT NOT NULL,
        task_id TEXT NOT NULL,
        state TEXT NOT NULL,
        note_json TEXT NOT NULL,
        undoes TEXT NULL,
        grounds_json TEXT NULL,
        PRIMARY KEY (thread_id, task_id),
        FOREIGN KEY (thread_id, task_id) REFERENCES turn_changes(thread_id, task_id)
            ON DELETE CASCADE ON UPDATE CASCADE
     ) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS file_writes_open ON file_writes(state)
        WHERE state = 'writing' OR grounds_json IS NOT NULL;";

/// What a copy and its project had in common before something was written there, with the files of that
/// time.
pub type GroundThen = (CopyThen, Vec<String>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteState {
    /// It runs, or Mirk ended in the middle of it.
    Writing,
    Done,
    /// Only a part of the files was written before Mirk ended.
    Broken,
}

/// What Mirk wrote, or is about to.
#[derive(Debug, Clone, PartialEq)]
pub struct FileWrite {
    pub thread_id: String,
    pub task_id: String,
    pub state: WriteState,
    pub note: FilesNote,
    /// The task of the entry that this one takes back.
    pub undoes: Option<String>,
    /// As long as it is not done: to what the files that were taken back go back in a copy, the last time
    /// first.
    pub grounds: Vec<GroundThen>,
}

/// A step of an answer that wrote files. Of several files in one step only the title names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritingStep {
    pub task_id: String,
    pub path: Option<String>,
    pub title: String,
}

/// A file that an answer of another chat changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElsewhereChanged {
    pub folder: String,
    pub path: String,
    pub chat: String,
}

/// From where on the answers are to be taken back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Since {
    /// The first of their numbers, see [`TurnChanges`].
    pub seq: i64,
    /// When the message was written.
    pub at: String,
}

const COLUMNS: &str = "thread_id, task_id, state, note_json, undoes, grounds_json";

fn json_of(grounds: &[GroundThen]) -> Result<Option<String>> {
    let json = (!grounds.is_empty()).then(|| serde_json::to_string(grounds));
    Ok(json.transpose()?)
}

fn write_in(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileWrite> {
    let note: String = row.get(3)?;
    let grounds: Option<String> = row.get(5)?;
    let grounds = grounds.map(|grounds| serde_json::from_str(&grounds));
    Ok(FileWrite {
        thread_id: row.get(0)?,
        task_id: row.get(1)?,
        state: turn_steps::enum_in(row, 2)?,
        note: serde_json::from_str(&note).map_err(|e| json_column_error(3, e))?,
        undoes: row.get(4)?,
        grounds: grounds
            .transpose()
            .map_err(|e| json_column_error(5, e))?
            .unwrap_or_default(),
    })
}

/// Until it is dropped, what is committed is on the disk and not only on its way there.
struct Durable<'a>(MutexGuard<'a, Connection>);

impl<'a> Durable<'a> {
    fn new(conn: MutexGuard<'a, Connection>) -> Result<Self> {
        conn.execute_batch("PRAGMA synchronous = FULL")?;
        Ok(Self(conn))
    }
}

impl Drop for Durable<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("PRAGMA synchronous = NORMAL");
    }
}

impl MirkStore {
    /// Notes what will be written. `false`: the chat is gone. Only after this may a file be written.
    pub fn begin_file_write(&self, write: &FileWrite, files: &TurnChanges) -> Result<bool> {
        let mut conn = Durable::new(self.lock())?;
        let tx = conn
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !put_changes(&tx, &write.thread_id, files)? {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO file_writes (thread_id, task_id, state, note_json, undoes, grounds_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                write.thread_id,
                write.task_id,
                enum_to_string(&write.state)?,
                serde_json::to_string(&write.note)?,
                write.undoes,
                json_of(&write.grounds)?,
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// It is over. Only the files in `kept` were written, or may have been. `message` tells it in the
    /// chat.
    pub fn end_file_write(
        &self,
        write: &FileWrite,
        kept: &HashSet<u32>,
        message: &ChatMessageRecord,
    ) -> Result<()> {
        let mut conn = Durable::new(self.lock())?;
        let tx = conn
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = [&write.thread_id, &write.task_id];
        {
            let mut all =
                tx.prepare("SELECT nr FROM turn_files WHERE thread_id = ?1 AND task_id = ?2")?;
            let all = all.query_map(key, |row| row.get::<_, u32>(0))?;
            let all = all.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut stmt = tx.prepare(
                "DELETE FROM turn_files WHERE thread_id = ?1 AND task_id = ?2 AND nr = ?3",
            )?;
            for nr in all.iter().filter(|nr| !kept.contains(nr)) {
                stmt.execute(params![key[0], key[1], nr])?;
            }
        }
        tx.execute(
            "UPDATE turn_changes SET sight = ?3, files = ?4 WHERE thread_id = ?1 AND task_id = ?2",
            params![
                key[0],
                key[1],
                enum_to_string(&Sight::All)?,
                kept.len() as i64
            ],
        )?;
        let ended = tx.execute(
            "UPDATE file_writes SET state = ?3, note_json = ?4, grounds_json = ?5
              WHERE thread_id = ?1 AND task_id = ?2",
            params![
                key[0],
                key[1],
                enum_to_string(&write.state)?,
                serde_json::to_string(&write.note)?,
                json_of(&write.grounds)?
            ],
        )?;
        // The chat was deleted meanwhile.
        if ended == 0 {
            return Ok(());
        }
        Self::insert_message(&tx, message)?;
        Ok(tx.commit()?)
    }

    /// The copies know that the files were taken back.
    pub fn grounds_are_back(&self, thread_id: &str, task_id: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE file_writes SET grounds_json = NULL WHERE thread_id = ?1 AND task_id = ?2",
            [thread_id, task_id],
        )?;
        Ok(())
    }

    /// The entry was taken back, and its note says so from now on.
    pub fn mark_undone(&self, thread_id: &str, task_id: &str) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE file_writes SET note_json = json_set(note_json, '$.is_undone', json('true'))
              WHERE thread_id = ?1 AND task_id = ?2",
            [thread_id, task_id],
        )?;
        tx.execute(
            "UPDATE chat_messages
                SET work_json = json_set(work_json, '$.by_mirk.is_undone', json('true'))
              WHERE thread_id = ?1 AND message_id = ?2
                AND json_extract(work_json, '$.by_mirk') IS NOT NULL",
            [thread_id, task_id],
        )?;
        Ok(tx.commit()?)
    }

    /// Nothing was written after all.
    pub fn forget_file_write(&self, thread_id: &str, task_id: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM turn_changes WHERE thread_id = ?1 AND task_id = ?2
                AND EXISTS (SELECT 1 FROM file_writes WHERE thread_id = ?1 AND task_id = ?2)",
            [thread_id, task_id],
        )?;
        Ok(())
    }

    pub fn file_write(&self, thread_id: &str, task_id: &str) -> Result<Option<FileWrite>> {
        let sql =
            format!("SELECT {COLUMNS} FROM file_writes WHERE thread_id = ?1 AND task_id = ?2");
        let guard = self.lock();
        Ok(guard
            .query_row(&sql, [thread_id, task_id], write_in)
            .optional()?)
    }

    /// Those that nobody ended: Mirk was closed in the middle of them, or before the copies knew.
    pub fn open_file_writes(&self) -> Result<Vec<FileWrite>> {
        let guard = self.lock();
        let sql = format!(
            "SELECT {COLUMNS} FROM file_writes WHERE state = 'writing' OR grounds_json IS NOT NULL"
        );
        let mut stmt = guard.prepare(&sql)?;
        let open = stmt.query_map([], write_in)?;
        Ok(open.collect::<rusqlite::Result<_>>()?)
    }

    /// The archives of the chat that hold what Mirk wrote over.
    pub fn marks_of_file_writes(&self, thread_id: &str) -> Result<HashSet<String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT c.mark FROM file_writes w JOIN turn_changes c USING (thread_id, task_id)
              WHERE w.thread_id = ?1 AND c.mark IS NOT NULL",
        )?;
        let marks = stmt.query_map([thread_id], |row| row.get(0))?;
        Ok(marks.collect::<rusqlite::Result<_>>()?)
    }

    /// What was written for this aim, and what took it back. [`Aim::Bring`]: the same work of the chat once
    /// more. [`Aim::Join`]: the work of others.
    pub fn written_for(&self, thread_id: &str, aim: Aim) -> Result<HashSet<String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "WITH RECURSIVE written(task_id) AS (
                SELECT task_id FROM file_writes
                 WHERE thread_id = ?1 AND json_extract(note_json, '$.aim') = ?2
                 UNION
                SELECT w.task_id FROM file_writes w JOIN written b ON w.undoes = b.task_id
                 WHERE w.thread_id = ?1)
             SELECT task_id FROM written",
        )?;
        let tasks = stmt.query_map([thread_id, &enum_to_string(&aim)?], |row| row.get(0))?;
        Ok(tasks.collect::<rusqlite::Result<_>>()?)
    }

    /// The first change by an answer to this message or to one after it. `None`: there is no such
    /// message, or nothing was changed since. Of replaced messages only those count that were
    /// written later: what they changed was there when the person corrected them. The same goes for
    /// what Mirk wrote then, which stands above the messages that came back with a version.
    pub fn changes_begin_at(&self, thread_id: &str, message_id: &str) -> Result<Option<Since>> {
        let found = self.lock().query_row(
            "SELECT (SELECT MIN(c.seq) FROM turn_changes c JOIN chat_messages m
                        ON m.thread_id = c.thread_id AND m.message_id IN (c.task_id,
                           'user-' || c.task_id,
                           'user-' || substr(c.task_id, 1, instr(c.task_id, '.') - 1))
                      WHERE c.thread_id = ?1 AND (m.seq >= at.seq
                         OR m.message_id GLOB 'restore-*' AND m.created_at > at.created_at)),
                    (SELECT MIN(c.seq) FROM turn_changes c JOIN earlier_messages m
                        ON m.thread_id = c.thread_id AND m.message_id IN (c.task_id,
                           'user-' || c.task_id,
                           'user-' || substr(c.task_id, 1, instr(c.task_id, '.') - 1))
                      WHERE c.thread_id = ?1 AND m.created_at > at.created_at), at.created_at
               FROM chat_messages at WHERE at.thread_id = ?1 AND at.message_id = ?2",
            [thread_id, message_id],
            |row| {
                let seqs: [Option<i64>; 2] = [row.get(0)?, row.get(1)?];
                Ok((seqs.into_iter().flatten().min(), row.get(2)?))
            },
        );
        let found = found.optional()?;
        Ok(found.and_then(|(seq, at)| Some(Since { seq: seq?, at })))
    }

    /// The entries of the chat from this number on.
    pub fn changes_since(&self, thread_id: &str, seq: i64) -> Result<Vec<TurnChanges>> {
        let mut guard = self.lock();
        let view = guard.transaction()?;
        changes_of(&view, thread_id, None, seq)
    }

    /// The steps of the chat that wrote files. Not those that failed or were refused.
    pub fn writing_steps(&self, thread_id: &str) -> Result<Vec<WritingStep>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT task_id, path, title FROM turn_steps
              WHERE thread_id = ?1 AND kind IN ('edit', 'delete')
                AND state NOT IN ('failed', 'refused')",
        )?;
        let steps = stmt.query_map([thread_id], |row| {
            Ok(WritingStep {
                task_id: row.get(0)?,
                path: row.get(1)?,
                title: row.get(2)?,
            })
        })?;
        Ok(steps.collect::<rusqlite::Result<_>>()?)
    }

    /// What the other chats changed since then, wherever they work.
    pub fn changed_elsewhere(&self, thread_id: &str, since: &str) -> Result<Vec<ElsewhereChanged>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT c.folder, f.path, t.title
               FROM turn_changes c
               JOIN turn_files f USING (thread_id, task_id)
               JOIN chat_threads t ON t.thread_id = c.thread_id
              WHERE c.thread_id != ?1 AND c.at >= ?2 ORDER BY c.at DESC",
        )?;
        let files = stmt.query_map([thread_id, since], |row| {
            Ok(ElsewhereChanged {
                folder: row.get(0)?,
                path: row.get(1)?,
                chat: row.get(2)?,
            })
        })?;
        Ok(files.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_steps::tests::{answer_to, store_with_chat};
    use mirk_core::file_changes::{FileKind, SavedFile};
    use mirk_core::steps::{StepKind, StepState, TurnStep};
    use mirk_core::Note;

    fn changes(task: &str, paths: &[&str]) -> TurnChanges {
        let files = paths.iter().zip(0..).map(|(path, nr)| SavedFile {
            nr,
            path: path.to_string(),
            kind: FileKind::Changed,
            sums: [Some(1), Some(2)],
            is_exact: true,
            ..SavedFile::default()
        });
        TurnChanges {
            task_id: task.to_string(),
            at: Utc::now().to_rfc3339(),
            folder: "C:/shop".to_string(),
            sight: Sight::None,
            base: None,
            mark: Some(format!("mark-{task}")),
            count: paths.len() as u32,
            files: files.collect(),
        }
    }

    fn write(task: &str) -> FileWrite {
        FileWrite {
            thread_id: "t1".to_string(),
            task_id: task.to_string(),
            state: WriteState::Writing,
            note: FilesNote {
                planned: 2,
                title: "Make it blue".to_string(),
                ..FilesNote::default()
            },
            undoes: None,
            grounds: Vec::new(),
        }
    }

    fn note_about(write: &FileWrite) -> ChatMessageRecord {
        let mut message = answer_to(&write.task_id);
        message.message_id.clone_from(&write.task_id);
        let work = message.work.as_mut().unwrap();
        work.by_mirk = Some(Box::new(write.note.clone()));
        message
    }

    #[test]
    fn an_entry_begins_ends_and_is_undone() {
        let store = store_with_chat();
        let mut entry = write("restore-1");
        let files = changes("restore-1", &["a.txt", "b.txt"]);
        assert!(store.begin_file_write(&entry, &files).unwrap());
        assert_eq!(store.open_file_writes().unwrap(), [entry.clone()]);
        // The next start of Mirk does not wait longer for the disk than before.
        let level: i64 = store
            .lock()
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(level, 1);

        (entry.state, entry.note.done) = (WriteState::Done, 1);
        store
            .end_file_write(&entry, &HashSet::from([1]), &note_about(&entry))
            .unwrap();
        assert_eq!(store.open_file_writes().unwrap(), []);
        let saved = &store.changes_in("t1", None).unwrap()[0];
        assert_eq!((saved.sight, saved.count), (Sight::All, 1));
        assert_eq!(saved.files[0].path, "b.txt");
        let work = || {
            let messages = store.list_messages("t1").unwrap();
            messages[0].work.clone().unwrap()
        };
        assert_eq!((work().files, work().sight), (1, Sight::All));
        assert_eq!(work().by_mirk.as_deref(), Some(&entry.note));

        store.mark_undone("t1", "restore-1").unwrap();
        assert!(work().by_mirk.unwrap().is_undone);
        let entry = store.file_write("t1", "restore-1").unwrap().unwrap();
        assert!(entry.note.is_undone);
        assert_eq!(Note::of(&entry.task_id), Some(Note::Files));
    }

    #[test]
    fn it_is_open_until_the_copies_know() {
        let store = store_with_chat();
        let mut entry = write("restore-1");
        let then = CopyThen {
            id: "c".to_string(),
            ground: Default::default(),
        };
        entry.grounds = vec![(then, vec!["a.txt".to_string()])];
        let files = changes("restore-1", &["a.txt"]);
        assert!(store.begin_file_write(&entry, &files).unwrap());
        entry.state = WriteState::Done;
        store
            .end_file_write(&entry, &HashSet::from([0]), &note_about(&entry))
            .unwrap();
        assert_eq!(store.open_file_writes().unwrap(), [entry.clone()]);
        store.grounds_are_back("t1", "restore-1").unwrap();
        assert_eq!(store.open_file_writes().unwrap(), []);
        entry.grounds.clear();
        assert_eq!(store.file_write("t1", "restore-1").unwrap(), Some(entry));
    }

    #[test]
    fn what_comes_out_of_a_copy_and_goes_back_is_known() {
        let store = store_with_chat();
        let add = |task: &str, aim, undoes: Option<&str>| {
            let mut entry = write(task);
            (entry.note.aim, entry.undoes) = (aim, undoes.map(str::to_string));
            let files = changes(task, &["a.txt"]);
            store.begin_file_write(&entry, &files).unwrap();
        };
        add("restore-1", Aim::Bring, None);
        add("restore-2", Aim::Undo, Some("restore-1"));
        add("restore-3", Aim::Undo, Some("restore-2"));
        add("restore-4", Aim::Join, None);
        add("restore-5", Aim::Undo, Some("restore-4"));
        let brought = store.written_for("t1", Aim::Bring).unwrap();
        let expected = ["restore-1", "restore-2", "restore-3"].map(str::to_string);
        assert_eq!(brought, HashSet::from(expected));
        let joined = store.written_for("t1", Aim::Join).unwrap();
        let expected = ["restore-4", "restore-5"].map(str::to_string);
        assert_eq!(joined, HashSet::from(expected));
        assert!(store.written_for("t2", Aim::Bring).unwrap().is_empty());
    }

    #[test]
    fn an_entry_goes_when_nothing_was_written_and_with_its_chat() {
        let store = store_with_chat();
        let files = changes("restore-1", &["a.txt"]);
        store.begin_file_write(&write("restore-1"), &files).unwrap();
        store.forget_file_write("t1", "restore-1").unwrap();
        assert_eq!(store.changes_in("t1", None).unwrap(), []);
        assert_eq!(store.file_write("t1", "restore-1").unwrap(), None);

        // An answer never goes this way.
        store.save_changes("t1", &changes("a", &["a.txt"])).unwrap();
        store.forget_file_write("t1", "a").unwrap();
        assert_eq!(store.changes_in("t1", None).unwrap().len(), 1);

        store.begin_file_write(&write("restore-1"), &files).unwrap();
        store.delete_thread("t1").unwrap();
        assert_eq!(store.open_file_writes().unwrap(), []);
        assert!(!store.begin_file_write(&write("restore-1"), &files).unwrap());
        let gone = write("restore-1");
        store
            .end_file_write(&gone, &HashSet::new(), &note_about(&gone))
            .unwrap();
    }

    #[test]
    fn a_message_leads_to_the_first_change_after_it() {
        let store = store_with_chat();
        let say = |task: &str| {
            let id = format!("user-{task}");
            let text = "Go on".to_string();
            store
                .append_message(&MirkStore::note_of("t1", id, "user", text))
                .unwrap();
        };
        let change = |task| {
            store
                .save_changes("t1", &changes(task, &["a.txt"]))
                .unwrap();
        };
        say("a");
        change("a");
        // Only words.
        say("b");
        store.append_message(&answer_to("b")).unwrap();
        say("c");
        change("c");
        // It runs once more, and its first try is a row of its own.
        store.expect_changes("t1", "c", "C:/shop", true).unwrap();
        say("d");
        let first = |id: &str| {
            let since = store.changes_begin_at("t1", id).unwrap();
            since.map(|since| since.seq)
        };
        assert_eq!(first("user-a"), Some(1));
        assert_eq!(first("user-b"), Some(2));
        assert_eq!(first("user-c"), Some(2));
        assert_eq!(first("user-d"), None);
        assert_eq!(first("user-x"), None);
        let tasks = store.changes_since("t1", 2).unwrap();
        let tasks: Vec<_> = tasks.iter().map(|turn| turn.task_id.as_str()).collect();
        assert_eq!(tasks, ["c.2", "c"]);
    }

    #[test]
    fn steps_and_other_chats_tell_who_wrote_a_file() {
        let store = store_with_chat();
        store.create_thread("t2", "F", "Fix the cart").unwrap();
        store
            .save_changes("t2", &changes("x", &["cart.js"]))
            .unwrap();
        let others = |since| store.changed_elsewhere("t1", since).unwrap();
        let cart = ElsewhereChanged {
            folder: "C:/shop".to_string(),
            path: "cart.js".to_string(),
            chat: "Fix the cart".to_string(),
        };
        assert_eq!(others("2027-01-01T00:00:00+00:00"), [cart]);
        assert_eq!(others("9999-01-01T00:00:00+00:00"), []);

        let kinds = [
            (StepKind::Edit, StepState::Done),
            (StepKind::Edit, StepState::Failed),
            (StepKind::Delete, StepState::Done),
            (StepKind::Command, StepState::Done),
            (StepKind::Edit, StepState::Refused),
        ];
        let rows = kinds.iter().zip(1..).map(|((kind, state), seq)| StepRow {
            step: TurnStep {
                seq,
                parent: None,
                who: String::new(),
                kind: *kind,
                title: format!("file {seq}"),
                path: Some(format!("{seq}.txt")),
                state: *state,
                exit_code: None,
                ms: None,
            },
            output: None,
        });
        let rows: Vec<_> = rows.collect();
        store.save_steps("t1", "a", &rows).unwrap();
        let named = store.writing_steps("t1").unwrap();
        let named: Vec<_> = named.iter().map(|step| step.title.as_str()).collect();
        assert_eq!(named, ["file 1", "file 3"]);
    }
}
