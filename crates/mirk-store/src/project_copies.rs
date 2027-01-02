//! Copies of a project in which one chat works alone. A row says which chat that is, and where it was
//! before. It outlives the chat and the copy: a session of a tool can still name the folder.

use super::*;
use crate::chat_versions::forget_sessions;
use mirk_core::restore::Ground;

pub(crate) const TABLE: &str = "CREATE TABLE IF NOT EXISTS project_copies (
        copy_id TEXT PRIMARY KEY,
        thread_id TEXT NOT NULL,
        project TEXT NOT NULL,
        project_dir TEXT NOT NULL,
        binding_before TEXT NULL,
        repo_root TEXT NOT NULL,
        room TEXT NOT NULL,
        root TEXT NOT NULL,
        work_dir TEXT NOT NULL,
        branch TEXT NOT NULL,
        start_commit TEXT NOT NULL,
        ground_json TEXT NOT NULL,
        last_commit TEXT NULL,
        files INTEGER NOT NULL DEFAULT 0,
        is_brought INTEGER NOT NULL DEFAULT 0,
        joins INTEGER NOT NULL DEFAULT 0,
        state TEXT NOT NULL,
        branch_then TEXT NULL,
        head_then TEXT NULL,
        made_at TEXT NOT NULL,
        removed_at TEXT NULL,
        kept_until TEXT NULL
     ) WITHOUT ROWID;
     CREATE UNIQUE INDEX IF NOT EXISTS project_copies_of_chat ON project_copies(thread_id)
        WHERE state IN ('making', 'ready', 'removing');";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyState {
    /// It is not finished. The chat still works in the project.
    Making,
    Ready,
    /// It is on its way into the trash.
    Removing,
    /// It lies in the trash and can come back.
    Removed,
    /// Nothing of it is left but this row.
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCopy {
    /// Six characters, also the name of its room.
    pub id: String,
    pub thread_id: String,
    /// The name of the project in the list.
    pub project: String,
    /// The folder of the chat before, maybe below the top of the repository.
    pub project_dir: String,
    pub repo_root: String,
    /// The folder that holds nothing but the copy.
    pub room: String,
    /// The top of the repository in the copy.
    pub root: String,
    /// The folder of the chat there.
    pub work_dir: String,
    /// The branch that Mirk made for it.
    pub branch: String,
    pub start_commit: String,
    pub ground: Ground,
    /// The files after the last answer, as a commit.
    pub last: Option<String>,
    /// How many of them are not in the project.
    pub files: u32,
    /// Something of it was added to the project.
    pub is_brought: bool,
    /// How often the project came into it because both had changed the same lines.
    pub joins: u32,
    pub state: CopyState,
    /// The branch and the commit that were checked out when it was removed.
    pub then: Option<(Option<String>, String)>,
    pub made_at: String,
    pub removed_at: Option<String>,
    /// After that, nothing of a removed copy is left.
    pub kept_until: Option<String>,
}

/// The short form in the list of chats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyInList {
    pub id: String,
    pub files: u32,
    pub is_brought: bool,
}

/// What a folder in a copy belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyPlace {
    pub project: String,
    /// The same folder in the project.
    pub in_project: String,
    /// Where the files are: in the copy as long as there is one.
    pub here: String,
}

const COLUMNS: &str =
    "copy_id, thread_id, project, project_dir, repo_root, room, root, work_dir, branch,
    start_commit, ground_json, last_commit, files, is_brought, joins, state, branch_then, head_then,
    made_at, removed_at, kept_until";

/// For the column list of a chat. The first condition on the state is that of the index.
pub(crate) const IN_LIST_SQL: &str = "(SELECT json_object('id', c.copy_id, 'files', c.files,
        'is_brought', json(CASE WHEN c.is_brought THEN 'true' ELSE 'false' END))
      FROM project_copies c WHERE c.thread_id = chat_threads.thread_id
       AND c.state IN ('making', 'ready', 'removing') AND c.state <> 'making')";

fn copy_in(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectCopy> {
    let ground: String = row.get(10)?;
    let head: Option<String> = row.get(17)?;
    let branch: Option<String> = row.get(16)?;
    Ok(ProjectCopy {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        project: row.get(2)?,
        project_dir: row.get(3)?,
        repo_root: row.get(4)?,
        room: row.get(5)?,
        root: row.get(6)?,
        work_dir: row.get(7)?,
        branch: row.get(8)?,
        start_commit: row.get(9)?,
        ground: serde_json::from_str(&ground).map_err(|e| json_column_error(10, e))?,
        last: row.get(11)?,
        files: row.get(12)?,
        is_brought: row.get(13)?,
        joins: row.get(14)?,
        state: turn_steps::enum_in(row, 15)?,
        then: head.map(|head| (branch, head)),
        made_at: row.get(18)?,
        removed_at: row.get(19)?,
        kept_until: row.get(20)?,
    })
}

/// With `/`, and on Windows and macOS without capitals: there both name the same folder.
fn plain(path: &str) -> String {
    let path = path.trim_start_matches(r"\\?\").replace('\\', "/");
    match cfg!(any(windows, target_os = "macos")) {
        true => path.to_lowercase(),
        false => path,
    }
}

/// What comes after `folder`, if `path` lies in there: nothing, or `/app`.
pub fn path_below<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    let is_below = plain(path)
        .strip_prefix(plain(folder).trim_end_matches('/'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    let path = path.trim_start_matches(r"\\?\");
    is_below.then(|| path.get(folder.trim_end_matches(['/', '\\']).len()..))?
}

/// The copy that a folder lies in, also one that is gone.
pub(crate) fn place_of_folder(conn: &Connection, dir: &str) -> Result<Option<CopyPlace>> {
    let is_id = |part: &&str| part.len() == 6 && part.bytes().all(|c| c.is_ascii_hexdigit());
    for id in dir.split(['/', '\\']).filter(is_id) {
        let sql = format!("SELECT {COLUMNS} FROM project_copies WHERE copy_id = ?1");
        let copy = conn
            .query_row(&sql, [id.to_lowercase()], copy_in)
            .optional()?;
        let Some(copy) = copy else { continue };
        let Some(rest) = path_below(dir, &copy.root) else {
            continue;
        };
        // The chat's own folder is named as it always was.
        let (folder, rest) = match path_below(dir, &copy.work_dir) {
            Some(rest) => (&copy.project_dir, rest),
            None => (&copy.repo_root, rest),
        };
        // `C:\work\shop`, and not one sign here and another there.
        let rest = match folder.contains('/') {
            true => rest.to_string(),
            false => rest.replace('/', "\\"),
        };
        let in_project = format!("{}{rest}", folder.trim_end_matches(['/', '\\']));
        let is_there = matches!(copy.state, CopyState::Ready | CopyState::Removing);
        return Ok(Some(CopyPlace {
            project: copy.project,
            here: match is_there {
                true => dir.to_string(),
                false => in_project.clone(),
            },
            in_project,
        }));
    }
    Ok(None)
}

/// Copies that were made from a folder in this copy get the project for it, which has the same repository.
fn made_from_copy(conn: &Connection, id: &str) -> Result<()> {
    let sql = format!("SELECT {COLUMNS} FROM project_copies");
    let mut sql = conn.prepare(&sql)?;
    let copies = sql.query_map([], copy_in)?;
    let copies: Vec<ProjectCopy> = copies.collect::<rusqlite::Result<_>>()?;
    let Some(left) = copies.iter().find(|copy| copy.id == id) else {
        return Ok(());
    };
    for copy in &copies {
        if path_below(&copy.repo_root, &left.root).is_none() {
            continue;
        }
        let in_project = |dir: &str| -> Result<String> {
            let place = place_of_folder(conn, dir)?;
            Ok(place.map_or_else(|| dir.to_string(), |place| place.in_project))
        };
        let (dir, root) = (in_project(&copy.project_dir)?, in_project(&copy.repo_root)?);
        conn.execute(
            "UPDATE project_copies SET project_dir = ?2, repo_root = ?3 WHERE copy_id = ?1",
            [&copy.id, &dir, &root],
        )?;
    }
    Ok(())
}

/// The chats of sessions that somebody began by hand in a copy, with the same folder in the project. Each
/// tool names the folder in its own way.
fn chats_in_copy(conn: &Connection, id: &str) -> Result<Vec<(String, String)>> {
    let sql = "SELECT root FROM project_copies WHERE copy_id = ?1";
    let root: Option<String> = conn.query_row(sql, [id], |row| row.get(0)).optional()?;
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let mut sql = conn.prepare(
        "SELECT thread_id, working_dir FROM chat_threads
          WHERE computer IS NULL AND working_dir LIKE '%' || ?1 || '%'",
    )?;
    let chats = sql.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let chats: Vec<(String, String)> = chats.collect::<rusqlite::Result<_>>()?;
    let mut found = Vec::new();
    for (chat, dir) in chats {
        if path_below(&dir, &root).is_some() {
            let place = place_of_folder(conn, &dir)?;
            found.extend(place.map(|place| (chat, place.in_project)));
        }
    }
    Ok(found)
}

impl MirkStore {
    /// Before the first file of it is laid out. `false`: the chat is gone, or has a copy already.
    pub fn begin_copy(&self, copy: &ProjectCopy) -> Result<bool> {
        let added = self.lock().execute(
            "INSERT OR IGNORE INTO project_copies (copy_id, thread_id, project, project_dir,
                binding_before, repo_root, room, root, work_dir, branch, start_commit, ground_json,
                state, made_at)
             SELECT ?1, thread_id, folder, ?3, dir_binding, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'making', ?11
               FROM chat_threads WHERE thread_id = ?2",
            params![
                copy.id,
                copy.thread_id,
                copy.project_dir,
                copy.repo_root,
                copy.room,
                copy.root,
                copy.work_dir,
                copy.branch,
                copy.start_commit,
                serde_json::to_string(&copy.ground)?,
                copy.made_at,
            ],
        )?;
        Ok(added == 1)
    }

    /// All files are there: from now on the chat works in it. Its tools begin new sessions, because the
    /// present ones know the files of the project by their full names. `ground`: of a new copy. In one that
    /// comes back something can have been taken back meanwhile. `false`: the chat is gone.
    pub fn enter_copy(&self, id: &str, ground: Option<&Ground>) -> Result<bool> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let moved = tx.execute(
            "UPDATE chat_threads SET working_dir = c.work_dir, dir_binding = 'thread'
               FROM project_copies c
              WHERE c.copy_id = ?1 AND chat_threads.thread_id = c.thread_id",
            [id],
        )?;
        if moved == 0 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE project_copies SET state = 'ready', ground_json = COALESCE(?2, ground_json),
                removed_at = NULL, kept_until = NULL, branch_then = NULL, head_then = NULL
              WHERE copy_id = ?1",
            params![id, ground.map(serde_json::to_string).transpose()?],
        )?;
        forget_sessions_of_copy(&tx, id)?;
        tx.commit()?;
        Ok(true)
    }

    /// The chat works in the project again. `then`: what was checked out in the copy.
    pub fn leave_copy(
        &self,
        id: &str,
        then: Option<&(Option<String>, String)>,
        kept_until: DateTime<Utc>,
    ) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        forget_sessions_of_copy(&tx, id)?;
        tx.execute(
            "UPDATE chat_threads SET working_dir = c.project_dir, dir_binding = c.binding_before
               FROM project_copies c
              WHERE c.copy_id = ?1 AND chat_threads.thread_id = c.thread_id",
            [id],
        )?;
        for (chat, dir) in chats_in_copy(&tx, id)? {
            tx.execute(
                "UPDATE chat_threads SET working_dir = ?2 WHERE thread_id = ?1",
                [chat, dir],
            )?;
        }
        made_from_copy(&tx, id)?;
        tx.execute(
            "UPDATE project_copies SET state = 'removed', removed_at = ?2, branch_then = ?3,
                head_then = ?4, kept_until = ?5 WHERE copy_id = ?1",
            params![
                id,
                Utc::now().to_rfc3339(),
                then.and_then(|(branch, _)| branch.as_deref()),
                then.map(|(_, head)| head),
                kept_until.to_rfc3339(),
            ],
        )?;
        Ok(tx.commit()?)
    }

    pub fn set_copy_state(&self, id: &str, state: CopyState) -> Result<()> {
        self.lock().execute(
            "UPDATE project_copies SET state = ?2 WHERE copy_id = ?1",
            params![id, enum_to_string(&state)?],
        )?;
        Ok(())
    }

    /// The files as they are now: `last` holds them, and `files` of them are not in the project. Returns
    /// whether that is another number than before. What a look found before the copy was removed comes too
    /// late: the number of a removed one counts more than Git sees.
    pub fn note_copy(&self, id: &str, last: &str, files: usize) -> Result<bool> {
        let guard = self.lock();
        let before: Option<i64> = guard
            .query_row(
                "SELECT files FROM project_copies WHERE copy_id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let noted = guard.execute(
            "UPDATE project_copies SET last_commit = ?2, files = ?3
              WHERE copy_id = ?1 AND state = 'ready'",
            params![id, last, files as i64],
        )?;
        Ok(noted > 0 && before.is_some_and(|before| before != files as i64))
    }

    /// The same for a copy that the chat does not work in. `kept_until`: of a removed one.
    pub fn count_again(&self, id: &str, files: usize, kept_until: DateTime<Utc>) -> Result<()> {
        self.lock().execute(
            "UPDATE project_copies SET files = ?2,
                    kept_until = CASE WHEN state = 'removed' THEN ?3 ELSE kept_until END
              WHERE copy_id = ?1",
            params![id, files as i64, kept_until.to_rfc3339()],
        )?;
        Ok(())
    }

    /// The project lies elsewhere now.
    pub fn move_copy(&self, id: &str, project_dir: &str, repo_root: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE project_copies SET project_dir = ?2, repo_root = ?3 WHERE copy_id = ?1",
            params![id, project_dir, repo_root],
        )?;
        Ok(())
    }

    /// `is_brought`: something was added to the project. `None`: as it was.
    pub fn set_copy_ground(
        &self,
        id: &str,
        ground: &Ground,
        is_brought: Option<bool>,
    ) -> Result<()> {
        self.lock().execute(
            "UPDATE project_copies SET ground_json = ?2, is_brought = COALESCE(?3, is_brought)
              WHERE copy_id = ?1",
            params![id, serde_json::to_string(ground)?, is_brought],
        )?;
        Ok(())
    }

    /// The number of the next time that the project comes into the copy.
    pub fn count_copy_join(&self, id: &str) -> Result<u32> {
        let nr = self.lock().query_row(
            "UPDATE project_copies SET joins = joins + 1 WHERE copy_id = ?1 RETURNING joins",
            [id],
            |row| row.get(0),
        )?;
        Ok(nr)
    }

    /// There is no such copy, and there was none.
    pub fn forget_copy(&self, id: &str) -> Result<()> {
        self.lock()
            .execute("DELETE FROM project_copies WHERE copy_id = ?1", [id])?;
        Ok(())
    }

    /// The copy of the chat. Without one, the last that was removed and can come back.
    pub fn copy_of_chat(&self, thread_id: &str) -> Result<Option<ProjectCopy>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM project_copies WHERE thread_id = ?1 AND state <> 'gone'
              ORDER BY state = 'removed', removed_at DESC LIMIT 1"
        );
        let guard = self.lock();
        Ok(guard.query_row(&sql, [thread_id], copy_in).optional()?)
    }

    pub fn project_copy(&self, id: &str) -> Result<Option<ProjectCopy>> {
        let sql = format!("SELECT {COLUMNS} FROM project_copies WHERE copy_id = ?1");
        Ok(self.lock().query_row(&sql, [id], copy_in).optional()?)
    }

    /// All of which something is left, the oldest first.
    pub fn project_copies(&self) -> Result<Vec<ProjectCopy>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(&format!(
            "SELECT {COLUMNS} FROM project_copies WHERE state <> 'gone' ORDER BY made_at, copy_id"
        ))?;
        let copies = stmt.query_map([], copy_in)?;
        Ok(copies.collect::<rusqlite::Result<_>>()?)
    }

    /// What a folder belongs to, if it lies in a copy.
    pub fn place_in_copy(&self, dir: &str) -> Result<Option<CopyPlace>> {
        place_of_folder(&self.lock(), dir)
    }
}

fn forget_sessions_of_copy(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let chat: Option<String> = tx
        .query_row(
            "SELECT thread_id FROM project_copies WHERE copy_id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    chat.map_or(Ok(()), |chat| forget_sessions(tx, &chat))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_steps::tests::store_with_chat;

    fn copy(id: &str, thread_id: &str) -> ProjectCopy {
        ProjectCopy {
            id: id.to_string(),
            thread_id: thread_id.to_string(),
            project: "F".to_string(),
            project_dir: r"C:\work\shop\app".to_string(),
            repo_root: "C:/work/shop".to_string(),
            room: format!(r"C:\Users\p\mirk-copies\{id}"),
            root: format!(r"C:\Users\p\mirk-copies\{id}\shop"),
            work_dir: format!(r"C:\Users\p\mirk-copies\{id}\shop\app"),
            branch: format!("mirk/chat-{id}"),
            start_commit: "s".to_string(),
            ground: Ground::default(),
            last: None,
            files: 0,
            is_brought: false,
            joins: 0,
            state: CopyState::Making,
            then: None,
            made_at: "2026-12-01T10:00:00+00:00".to_string(),
            removed_at: None,
            kept_until: None,
        }
    }

    fn ground(base: &str) -> Ground {
        Ground {
            base: base.to_string(),
            floor: "s".to_string(),
        }
    }

    fn session_in(id: &str, dir: &str) -> ImportedThreadInput {
        ImportedThreadInput {
            thread_id: "imported".to_string(),
            folder: "app".to_string(),
            working_dir: Some(dir.to_string()),
            title: "By hand".to_string(),
            source_agent: "claude_code".to_string(),
            external_session_id: id.to_string(),
            resume_cmd: Some(format!("claude --resume {id}")),
            subagent_count: 0,
            selection_reason: String::new(),
            default_model_name: "Claude".to_string(),
            messages: vec![ImportedMessageInput {
                message_id: "m1".to_string(),
                key: "k1".to_string(),
                role: "user".to_string(),
                content: "Hello".to_string(),
                model_name: None,
                created_at: None,
            }],
            touched_files: Vec::new(),
            force: false,
            computer: None,
        }
    }

    fn dir_of(store: &MirkStore, id: &str) -> Option<String> {
        store.get_thread(id).unwrap().unwrap().working_dir
    }

    #[test]
    fn a_chat_moves_into_its_copy_and_back() {
        let store = store_with_chat();
        store
            .attach_project_folder("F", r"C:\work\shop\app")
            .unwrap();
        let tool = Some("claude --resume s-1");
        store
            .link_agent_session("t1", "claude", "s-1", tool, true)
            .unwrap();
        assert!(store.begin_copy(&copy("a1b2c3", "t1")).unwrap());
        // One at a time, and none for a chat that is gone.
        assert!(!store.begin_copy(&copy("b1b2c3", "t1")).unwrap());
        assert!(!store.begin_copy(&copy("c1b2c3", "t9")).unwrap());
        assert_eq!(dir_of(&store, "t1").unwrap(), r"C:\work\shop\app");
        assert_eq!(store.get_thread("t1").unwrap().unwrap().copy, None);

        assert!(store.enter_copy("a1b2c3", Some(&ground("b1"))).unwrap());
        let chat = store.get_thread("t1").unwrap().unwrap();
        assert_eq!(chat.working_dir, Some(copy("a1b2c3", "t1").work_dir));
        assert_eq!(chat.folder, "F");
        assert_eq!(chat.copy.unwrap().files, 0);
        assert_eq!(store.agent_session("t1", "claude").unwrap(), None);
        // It is still the session of this chat, so nobody makes a second chat of it.
        let import = session_in("s-1", r"C:\work\shop\app");
        let import = store.upsert_imported_session(&import).unwrap();
        assert_eq!(import.skipped_reason.as_deref(), Some("linked"));
        // The project gets another folder. The copy stays what it is.
        store.attach_project_folder("F", r"D:\shop").unwrap();
        assert_eq!(dir_of(&store, "t1"), Some(copy("a1b2c3", "t1").work_dir));

        assert!(store.note_copy("a1b2c3", "c0", 3).unwrap());
        assert!(!store.note_copy("a1b2c3", "c1", 3).unwrap());
        store
            .set_copy_ground("a1b2c3", &ground("b2"), Some(true))
            .unwrap();
        store
            .set_copy_ground("a1b2c3", &ground("b3"), None)
            .unwrap();
        assert_eq!(store.count_copy_join("a1b2c3").unwrap(), 1);
        assert_eq!(store.count_copy_join("a1b2c3").unwrap(), 2);
        let now = store.copy_of_chat("t1").unwrap().unwrap();
        assert_eq!((now.files, now.is_brought, now.joins), (3, true, 2));
        assert_eq!((now.state, now.ground), (CopyState::Ready, ground("b3")));
        let short = store.get_thread("t1").unwrap().unwrap().copy.unwrap();
        assert!(short.is_brought && short.files == 3);

        let tool = Some("claude --resume s-2");
        store
            .link_agent_session("t1", "claude", "s-2", tool, true)
            .unwrap();
        let then = (Some("mirk/chat-a1b2c3".to_string()), "h".to_string());
        store.leave_copy("a1b2c3", Some(&then), Utc::now()).unwrap();
        assert_eq!(dir_of(&store, "t1").unwrap(), r"C:\work\shop\app");
        assert_eq!(store.agent_session("t1", "claude").unwrap(), None);
        let now = store.copy_of_chat("t1").unwrap().unwrap();
        assert_eq!((now.state, now.then), (CopyState::Removed, Some(then)));
        assert_eq!(store.get_thread("t1").unwrap().unwrap().copy, None);

        // It can come back with what was noted meanwhile, and a new one can be made instead.
        let until = Utc::now() + chrono::Duration::days(30);
        store.count_again("a1b2c3", 4, until).unwrap();
        let now = store.copy_of_chat("t1").unwrap().unwrap();
        assert_eq!((now.files, now.kept_until), (4, Some(until.to_rfc3339())));
        store
            .set_copy_ground("a1b2c3", &ground("b4"), None)
            .unwrap();
        assert!(store.enter_copy("a1b2c3", None).unwrap());
        let now = store.copy_of_chat("t1").unwrap().unwrap();
        assert_eq!((now.ground, now.kept_until), (ground("b4"), None));
        store.leave_copy("a1b2c3", None, Utc::now()).unwrap();
        assert!(store.begin_copy(&copy("d1b2c3", "t1")).unwrap());
        assert_eq!(store.copy_of_chat("t1").unwrap().unwrap().id, "d1b2c3");
        store.forget_copy("d1b2c3").unwrap();
        store.set_copy_state("a1b2c3", CopyState::Gone).unwrap();
        assert_eq!(store.copy_of_chat("t1").unwrap(), None);
        assert_eq!(store.project_copies().unwrap(), []);
        assert!(store.project_copy("a1b2c3").unwrap().is_some());
    }

    #[test]
    fn a_folder_in_a_copy_belongs_to_the_project() {
        let store = store_with_chat();
        store.begin_copy(&copy("a1b2c3", "t1")).unwrap();
        store.enter_copy("a1b2c3", Some(&ground("b"))).unwrap();
        let inside = "C:/Users/p/mirk-copies/a1b2c3/shop/app/src";
        let place = store.place_in_copy(inside).unwrap().unwrap();
        assert_eq!(place.project, "F");
        assert_eq!(place.in_project, r"C:\work\shop\app\src");
        assert_eq!(place.here, inside);
        for other in [
            "C:/Users/p/mirk-copies/a1b2c3/shopping",
            "C:/other/a1b2c3/shop",
            "C:/Users/p/mirk-copies/ffffff/shop",
            "C:/work/shop",
        ] {
            assert_eq!(store.place_in_copy(other).unwrap(), None, "{other}");
        }
        store.leave_copy("a1b2c3", None, Utc::now()).unwrap();
        let place = store.place_in_copy(inside).unwrap().unwrap();
        assert_eq!(place.here, r"C:\work\shop\app\src");
    }

    #[test]
    fn a_session_that_was_begun_by_hand_in_a_copy_is_a_chat_of_the_project() {
        let store = store_with_chat();
        store
            .attach_project_folder("F", r"C:\work\shop\app")
            .unwrap();
        store.begin_copy(&copy("a1b2c3", "t1")).unwrap();
        store.enter_copy("a1b2c3", Some(&ground("b"))).unwrap();
        let dir = copy("a1b2c3", "t1").work_dir;
        let input = session_in("s-9", &dir);
        assert!(store.upsert_imported_session(&input).unwrap().created);
        let chat = store.get_thread("imported").unwrap().unwrap();
        assert_eq!(
            (chat.folder.as_str(), &chat.working_dir),
            ("F", &Some(dir.clone()))
        );
        let again = store.upsert_imported_session(&input).unwrap();
        assert!(!again.created && again.appended == 0);
        let folders = store.list_project_folders().unwrap();
        assert!(folders.iter().all(|folder| folder.folder_name != "app"));

        // The tool names it in another way, or the session works beside the folder of the chat.
        let root = copy("a1b2c3", "t1").root;
        let others = [
            ("below", format!(r"{root}\app\src"), r"C:\work\shop\app\src"),
            ("top", root.replace('\\', "/"), "C:/work/shop"),
            ("beside", format!("{root}ping"), ""),
        ];
        for (chat, dir, _) in &others {
            store.create_thread(chat, "F", "By hand").unwrap();
            store.set_thread_working_dir(chat, dir).unwrap();
        }
        // One of them has a copy of its own by now.
        store.create_thread("own", "F", "By hand").unwrap();
        store.set_thread_working_dir("own", &dir).unwrap();
        let own = ProjectCopy {
            project_dir: dir.clone(),
            repo_root: root.replace('\\', "/"),
            ..copy("b1b2c3", "own")
        };
        store.begin_copy(&own).unwrap();
        store.enter_copy("b1b2c3", Some(&ground("b"))).unwrap();

        store.leave_copy("a1b2c3", None, Utc::now()).unwrap();
        for (chat, dir, there) in &others {
            let there = if there.is_empty() { dir } else { *there };
            assert_eq!(dir_of(&store, chat).unwrap(), there);
        }
        assert_eq!(dir_of(&store, "imported").unwrap(), r"C:\work\shop\app");
        assert_eq!(dir_of(&store, "own").unwrap(), own.work_dir);
        let row = store.project_copy("b1b2c3").unwrap().unwrap();
        assert_eq!(row.repo_root, "C:/work/shop");
        store.leave_copy("b1b2c3", None, Utc::now()).unwrap();
        assert_eq!(dir_of(&store, "own").unwrap(), r"C:\work\shop\app");
        store.upsert_imported_session(&input).unwrap();
        let chat = store.get_thread("imported").unwrap().unwrap();
        assert_eq!(chat.folder, "F");
        assert_eq!(chat.working_dir.unwrap(), r"C:\work\shop\app");
    }
}
