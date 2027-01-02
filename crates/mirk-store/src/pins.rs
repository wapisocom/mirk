//! Chats that the person keeps at the top of the list, whatever tool they are from.
//!
//! A pin belongs to the conversation: it also counts for the chat with which the tool's app went on in a
//! new session, and for the one that takes the place of a copy. A session that only a tool lists has no
//! chat here until it is opened or read, so its pin is kept by its own name and then goes to the chat.

use super::*;

pub(crate) const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS pinned_chats (
        thread_id TEXT PRIMARY KEY REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
        pinned_at TEXT NOT NULL
     );
     CREATE TABLE IF NOT EXISTS pinned_sessions (
        session_id TEXT PRIMARY KEY,
        pinned_at TEXT NOT NULL
     );";

/// Since when a chat is pinned.
pub(crate) const PINNED_SQL: &str = "(SELECT MIN(pin.pinned_at) FROM pinned_chats pin
    WHERE pin.thread_id = chat_threads.thread_id OR pin.thread_id IN
        (SELECT p.thread_id FROM chat_parts p
          WHERE p.main_id = chat_threads.thread_id AND p.part <> 'branch'))";

/// Whether the chat or one that stands under it in the list is pinned, such as a branch that went on in a
/// new session.
pub(crate) const FAMILY_SQL: &str = "EXISTS(SELECT 1 FROM pinned_chats pin
    WHERE pin.thread_id = chat_threads.thread_id
       OR pin.thread_id IN
        (SELECT p.thread_id FROM chat_parts p WHERE p.main_id = chat_threads.thread_id)
       OR pin.thread_id IN
        (SELECT own.thread_id FROM chat_parts p JOIN chat_parts own ON own.main_id = p.thread_id
          WHERE p.main_id = chat_threads.thread_id AND own.part <> 'branch'))";

/// The session has a chat now. Returns whether it was pinned.
pub(crate) fn goes_to_chat(
    tx: &Transaction<'_>,
    session_id: &str,
    thread_id: &str,
) -> Result<bool> {
    goes_to(tx, ["pinned_sessions", "session_id"], session_id, thread_id)
}

/// A chat is about to be deleted. If it was only an older part or a copy of another one, that keeps the pin.
pub(crate) fn stays_with_main_chat(tx: &Transaction<'_>, thread_id: &str) -> Result<()> {
    let sql = "SELECT main_id FROM chat_parts WHERE thread_id = ?1 AND part <> 'branch'";
    let main: Option<String> = tx.query_row(sql, [thread_id], |r| r.get(0)).optional()?;
    if let Some(main) = main {
        goes_to(tx, ["pinned_chats", "thread_id"], thread_id, &main)?;
    }
    Ok(())
}

/// Mirk takes its empty copy of a session away. The session can be listed again later.
pub(crate) fn goes_back_to_session(tx: &Transaction<'_>, thread_id: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO pinned_sessions (session_id, pinned_at)
         SELECT s.id, s.pinned_at FROM
            (SELECT CASE WHEN json_valid(c.reference)
                    THEN json_extract(c.reference, '$.session_id') END AS id, pin.pinned_at
               FROM pinned_chats pin JOIN cloud_threads c ON c.thread_id = pin.thread_id
              WHERE pin.thread_id = ?1 AND c.engine = ?2) s
          WHERE s.id IS NOT NULL
         ON CONFLICT DO NOTHING",
        params![thread_id, remote_chats::CLAUDE_REMOTE],
    )?;
    Ok(())
}

/// Moves a pin. The older one counts if the chat has one already.
fn goes_to(
    tx: &Transaction<'_>,
    [table, key]: [&str; 2],
    from: &str,
    thread_id: &str,
) -> Result<bool> {
    let moved = tx.execute(
        &format!(
            "INSERT INTO pinned_chats (thread_id, pinned_at)
             SELECT t.thread_id, pin.pinned_at FROM {table} pin JOIN chat_threads t
              WHERE pin.{key} = ?1 AND t.thread_id = ?2
             ON CONFLICT(thread_id) DO UPDATE SET pinned_at = MIN(pinned_at, excluded.pinned_at)"
        ),
        params![from, thread_id],
    )?;
    if moved > 0 {
        tx.execute(&format!("DELETE FROM {table} WHERE {key} = ?1"), [from])?;
    }
    Ok(moved > 0)
}

/// A session is known to have this chat, by these `names`. Those in `new` are news: if Mirk had a copy of
/// the session in place of its chat until now, the pin of that goes along too. Returns how many pins moved.
pub(crate) fn go_to_own_chat(
    conn: &mut Connection,
    names: &[&str],
    new: &[&str],
    thread_id: &str,
) -> Result<usize> {
    let mut moved = 0;
    for name in names {
        let is_pinned: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pinned_sessions WHERE session_id = ?1)",
            [name],
            |r| r.get(0),
        )?;
        if is_pinned {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            moved += usize::from(goes_to_chat(&tx, name, thread_id)?);
            tx.commit()?;
        }
    }
    for name in new {
        let Some(copy) = remote_chats::remote_chat_in(conn, name)?.filter(|id| id != thread_id)
        else {
            continue;
        };
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        moved += usize::from(goes_to(
            &tx,
            ["pinned_chats", "thread_id"],
            &copy,
            thread_id,
        )?);
        tx.commit()?;
    }
    Ok(moved)
}

impl MirkStore {
    /// Pins these chats or lets them go. One that is pinned already stays where it is among the others.
    /// Returns whether something changed.
    pub fn set_chats_pinned(&self, thread_ids: &[String], is_pinned: bool) -> Result<bool> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        let mut changed = 0;
        for id in thread_ids {
            changed += if is_pinned {
                tx.execute(
                    "INSERT INTO pinned_chats (thread_id, pinned_at)
                     SELECT thread_id, ?2 FROM chat_threads WHERE thread_id = ?1
                     ON CONFLICT DO NOTHING",
                    params![id, now],
                )?
            } else {
                tx.execute(
                    "DELETE FROM pinned_chats WHERE thread_id = ?1 OR thread_id IN
                        (SELECT thread_id FROM chat_parts WHERE main_id = ?1 AND part <> 'branch')",
                    [id],
                )?
            };
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// The same for a session that has no chat here.
    pub fn set_session_pinned(&self, session_id: &str, is_pinned: bool) -> Result<bool> {
        let guard = self.lock();
        let changed = if is_pinned {
            guard.execute(
                "INSERT INTO pinned_sessions (session_id, pinned_at) VALUES (?1, ?2)
                 ON CONFLICT DO NOTHING",
                params![session_id, Utc::now().to_rfc3339()],
            )?
        } else {
            guard.execute(
                "DELETE FROM pinned_sessions WHERE session_id = ?1",
                [session_id],
            )?
        };
        Ok(changed > 0)
    }

    /// The pinned sessions without a chat, and since when.
    pub fn pinned_sessions(&self) -> Result<HashMap<String, String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare("SELECT session_id, pinned_at FROM pinned_sessions")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_sessions::tests::imported;

    /// `a`, `b`, `c` and so on, the last one is the newest.
    fn store_with(chats: &[&str]) -> MirkStore {
        let store = MirkStore::open_in_memory().unwrap();
        for (minute, id) in chats.iter().enumerate() {
            store.create_thread(id, "F", &format!("Chat {id}")).unwrap();
            let at = format!("2026-12-01T10:{minute:02}:00+00:00");
            let sql = "UPDATE chat_threads SET updated_at = ?2 WHERE thread_id = ?1";
            store.lock().execute(sql, [*id, &at]).unwrap();
        }
        store
    }

    fn belongs(store: &MirkStore, id: &str, main: &str, part: &str) {
        let sql = "INSERT INTO chat_parts (thread_id, main_id, part) VALUES (?1, ?2, ?3)";
        store.lock().execute(sql, [id, main, part]).unwrap();
    }

    fn pin(store: &MirkStore, ids: &[&str], is_pinned: bool) -> bool {
        let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
        store.set_chats_pinned(&ids, is_pinned).unwrap()
    }

    fn is_pinned(store: &MirkStore, id: &str) -> bool {
        let chat = store.get_thread(id).unwrap().unwrap();
        chat.pinned_at.is_some()
    }

    /// What is listed of the pinned ones, as the page asks for it.
    fn listed(store: &MirkStore, origin: Option<&str>) -> Vec<String> {
        let filter = ThreadFilter {
            origin,
            pinned: true,
            ..ThreadFilter::default()
        };
        let page = store.list_chats(10, None, filter).unwrap();
        page.threads.into_iter().map(|t| t.thread_id).collect()
    }

    #[test]
    fn a_pinned_chat_is_found_however_old_it_is() {
        let store = store_with(&["a", "b", "c"]);
        assert!(pin(&store, &["a"], true));
        assert!(!pin(&store, &["a", "gone"], true), "it is pinned already");
        let first = store.get_thread("a").unwrap().unwrap().pinned_at;
        assert_eq!(listed(&store, None), ["a"]);
        pin(&store, &["c"], true);
        // The page puts them in the order in which they were pinned.
        let second = store.get_thread("c").unwrap().unwrap().pinned_at;
        assert!(first < second);
        assert_eq!(store.get_thread("a").unwrap().unwrap().pinned_at, first);
        let newest = store.list_chats(1, None, ThreadFilter::default()).unwrap();
        assert_eq!(
            (newest.threads[0].thread_id.as_str(), newest.total),
            ("c", 3)
        );

        assert!(pin(&store, &["a", "c"], false));
        assert_eq!(listed(&store, None), [] as [String; 0]);
        pin(&store, &["b"], true);
        store.delete_thread("b").unwrap();
        assert_eq!(listed(&store, None), [] as [String; 0]);
    }

    #[test]
    fn a_pin_goes_along_when_the_chat_goes_on_in_a_new_session() {
        let store = store_with(&["old", "copy", "fork", "new"]);
        pin(&store, &["old"], true);
        belongs(&store, "old", "new", "earlier");
        belongs(&store, "copy", "new", "same");
        belongs(&store, "fork", "new", "branch");
        assert!(is_pinned(&store, "new"));
        assert!(!is_pinned(&store, "fork"));
        assert_eq!(listed(&store, None), ["new", "fork", "old"]);
        // Whoever lets the chat go means all of it.
        pin(&store, &["new"], false);
        assert!(!is_pinned(&store, "old") && !is_pinned(&store, "new"));
        pin(&store, &["copy"], true);
        assert!(is_pinned(&store, "new"));
        pin(&store, &["new"], false);

        // A branch is pinned by itself. It is listed under its chat, so that comes too.
        pin(&store, &["fork"], true);
        assert!(is_pinned(&store, "fork") && !is_pinned(&store, "new"));
        assert_eq!(listed(&store, None), ["new", "fork", "old"]);
        pin(&store, &["new"], false);
        assert!(is_pinned(&store, "fork"));
        pin(&store, &["new", "fork"], false);
        assert_eq!(listed(&store, None), [] as [String; 0]);

        // Only its older part is deleted, then the whole chat.
        for (part, keeps_it) in [("earlier", true), ("branch", false)] {
            let store = store_with(&["old", "new"]);
            belongs(&store, "old", "new", part);
            pin(&store, &["old"], true);
            store.delete_thread("old").unwrap();
            assert_eq!(is_pinned(&store, "new"), keeps_it, "{part}");
            store.delete_thread("new").unwrap();
            assert_eq!(listed(&store, None), [] as [String; 0]);
        }

        // The branch goes on in a new session too.
        let store = store_with(&["main", "fork", "later"]);
        pin(&store, &["fork"], true);
        belongs(&store, "fork", "later", "same");
        belongs(&store, "later", "main", "branch");
        assert!(is_pinned(&store, "later") && !is_pinned(&store, "main"));
        assert_eq!(listed(&store, None), ["main", "later"]);
        pin(&store, &["later"], false);
        assert_eq!(listed(&store, None), [] as [String; 0]);
    }

    /// Of a session on this computer whose transcript is read only now.
    #[test]
    fn the_pin_of_a_session_or_of_its_copy_goes_to_the_chat_it_gets() {
        let store = store_with(&["a"]);
        let mark = |id: &str, names: &[&str]| {
            let names = names.iter().map(ToString::to_string).collect();
            let (tool, id) = ("claude".to_string(), id.to_string());
            let mark = RemoteMark { tool, id, names };
            store.mark_remote_sessions(&[mark]).unwrap()
        };
        let copy_of = |session_id: &str| {
            let chat = NewRemoteChat {
                thread_id: &format!("copy-{session_id}"),
                session_id,
                folder: "webapp",
                title: "Fix",
                reference: &format!("{{\"session_id\":\"{session_id}\"}}"),
                url: "https://claude.ai/code/x",
            };
            store.open_remote_chat(&chat).unwrap()
        };
        store.set_session_pinned("01A", true).unwrap();
        let first = store.pinned_sessions().unwrap()["01A"].clone();
        let copy = copy_of("01B");
        pin(&store, &[&copy], true);
        mark("s", &["01A"]);
        assert_eq!(store.pinned_sessions().unwrap().len(), 1, "it has no chat");

        let input = imported("s", "claude --resume s");
        store.upsert_imported_session(&input).unwrap();
        let own = || store.get_thread("imp-s").unwrap().unwrap().pinned_at;
        assert_eq!(own(), None);
        assert!(mark("s", &["01A"]) > 0);
        assert_eq!(own(), Some(first.clone()));
        assert!(store.pinned_sessions().unwrap().is_empty());
        assert!(mark("s", &["01B"]) > 0);
        assert_eq!(own(), Some(first), "the older pin counts");
        assert!(!is_pinned(&store, &copy));
        assert_eq!(mark("s", &["01A", "01B"]), 0);

        // Whoever pins it later under a name that is known, or pins the copy, means just that.
        pin(&store, &["imp-s"], false);
        store.set_session_pinned("01B", true).unwrap();
        pin(&store, &[&copy], true);
        assert!(mark("s", &["01B"]) > 0);
        assert!(own().is_some() && is_pinned(&store, &copy));
    }

    #[test]
    fn the_pin_of_a_session_goes_to_its_chat() {
        let store = store_with(&["a"]);
        assert!(store.set_session_pinned("s1", true).unwrap());
        assert!(!store.set_session_pinned("s1", true).unwrap());
        let at = store.pinned_sessions().unwrap()["s1"].clone();
        let open = |session_id: &str| {
            let chat = NewRemoteChat {
                thread_id: &format!("chat-{session_id}"),
                session_id,
                folder: "webapp",
                title: "Fix",
                reference: &format!("{{\"session_id\":\"{session_id}\"}}"),
                url: "https://claude.ai/code/x",
            };
            store.open_remote_chat(&chat).unwrap()
        };
        let (pinned, other) = (open("s1"), open("s2"));
        let chat = store.get_thread(&pinned).unwrap().unwrap();
        assert_eq!(chat.pinned_at, Some(at.clone()));
        assert!(!is_pinned(&store, &other));
        assert!(store.pinned_sessions().unwrap().is_empty());
        assert_eq!(listed(&store, Some("remote")), [pinned.as_str()]);

        // Another account is signed in, and nothing was read of the session.
        assert!(store.forget_empty_thread(&pinned).unwrap());
        assert!(store.forget_empty_thread(&other).unwrap());
        let kept = HashMap::from([("s1".to_string(), at)]);
        assert_eq!(store.pinned_sessions().unwrap(), kept);
        store.set_session_pinned("s1", false).unwrap();

        store.set_session_pinned("s3", true).unwrap();
        assert!(store.set_session_pinned("s3", false).unwrap());
        assert!(store.pinned_sessions().unwrap().is_empty());
    }
}
