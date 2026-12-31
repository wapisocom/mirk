//! The copy of the database from before it gets a new form.
//!
//! A new form cannot be undone and older versions of Mirk cannot open it. The copy stays next to
//! the database, with the name `mirk.db.backup-v11-20261228T005912Z`: the version of its form and
//! when it was made. It ends with `.part` while it is written, and with `.ready` until the new
//! form is stored.

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::{fs, thread, time::Duration};

/// Chats that are deleted in Mirk are still in the copy, so it does not stay for good.
const KEEP: TimeDelta = TimeDelta::days(30);
const MARK: &str = ".backup-v";
const TIME: &str = "%Y%m%dT%H%M%SZ";
const PART: &str = "part";
const READY: &str = "ready";

struct Copy {
    path: PathBuf,
    version: i64,
    made: DateTime<Utc>,
    ending: &'static str,
}

/// The copies next to a database.
pub(crate) struct Copies<'a> {
    db: &'a Path,
    /// When the database was written last, as its file says. A clock that is wrong for once
    /// neither removes a copy nor dates one so that it goes too soon.
    used: DateTime<Utc>,
}

impl<'a> Copies<'a> {
    /// At a start, to be called before the database is opened.
    pub(crate) fn of(db: &'a Path) -> Self {
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        let time = |file: &Path| fs::metadata(file).ok()?.modified().ok();
        let used = time(db).max(time(wal.as_ref()));
        let used = used.map_or_else(Utc::now, DateTime::from);
        Self { db, used }
    }

    /// Files with any other name are not Mirk's.
    fn all(&self) -> Vec<Copy> {
        let folder = self.db.parent().filter(|dir| !dir.as_os_str().is_empty());
        let name = self.db.file_name().unwrap_or_default().as_encoded_bytes();
        let files = fs::read_dir(folder.unwrap_or(Path::new(".")));
        let files = files.into_iter().flatten().flatten();
        let copy = |path: PathBuf| {
            let rest = path.file_name()?.as_encoded_bytes().strip_prefix(name)?;
            let rest = std::str::from_utf8(rest).ok()?.strip_prefix(MARK)?;
            let (rest, ending) = rest.split_once('.').unwrap_or((rest, ""));
            let (version, made) = rest.split_once('-')?;
            Some(Copy {
                version: version.parse().ok()?,
                made: NaiveDateTime::parse_from_str(made, TIME).ok()?.and_utc(),
                ending: ["", PART, READY].into_iter().find(|e| *e == ending)?,
                path,
            })
        };
        files.filter_map(|file| copy(file.path())).collect()
    }

    /// Copies the database as it is now, in the form `version`. The caller holds the write lock,
    /// so nothing can be stored between the copy and the new form.
    pub(crate) fn start(&self, version: i64) -> Result<PathBuf> {
        for copy in self.all() {
            // Of a start that was ended: half a copy, or one that this one replaces.
            if copy.ending == PART || copy.ending == READY && copy.version == version {
                remove(&copy.path);
            }
        }
        let mut part = self.db.as_os_str().to_owned();
        let made = Utc::now().max(self.used).format(TIME);
        part.push(format!("{MARK}{version}-{made}.{PART}"));
        let part = PathBuf::from(part);
        self.write(&part)
            .inspect_err(|_| remove(&part))
            .with_context(|| format!("could not write {}", part.display()))
    }

    fn write(&self, part: &Path) -> Result<PathBuf> {
        crate::create_private_db_file(part)?;
        // The connection with the write lock cannot be read from here.
        let from = Connection::open_with_flags(self.db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut to = Connection::open(part)?;
        let end = Backup::new(&from, &mut to)?.step(-1)?;
        ensure!(end == StepResult::Done, "the database is in use");
        to.close().map_err(|(_, e)| e)?;
        let ready = part.with_extension(READY);
        // An antivirus program may hold a new file for a moment.
        for _ in 0..20 {
            if fs::rename(part, &ready).is_ok() {
                return Ok(ready);
            }
            thread::sleep(Duration::from_millis(100));
        }
        fs::rename(part, &ready)?;
        Ok(ready)
    }

    /// Gives the copies their names once the database has the form `version`, and removes old ones.
    pub(crate) fn finish(&self, version: i64) {
        let now = Utc::now().min(self.used);
        for copy in self.all() {
            if now - copy.made > KEEP {
                remove(&copy.path);
            } else if copy.ending == READY && copy.version < version {
                // Another Mirk that starts now may do the same. Else the next start does it.
                let _ = fs::rename(&copy.path, copy.path.with_extension(""));
            }
        }
    }

    /// The newest copy that a build with the form `version` can open.
    pub(crate) fn newest(&self, version: i64) -> Option<PathBuf> {
        let fits = |copy: &Copy| copy.ending != PART && copy.version <= version;
        let newest = self.all().into_iter().filter(fits).max_by_key(|c| c.made);
        Some(newest?.path)
    }
}

/// Removes a copy, with what SQLite leaves next to one that was not finished.
pub(crate) fn remove(copy: &Path) {
    let mut journal = copy.as_os_str().to_owned();
    journal.push("-journal");
    let _ = fs::remove_file(copy);
    let _ = fs::remove_file(journal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MirkStore, LATEST_SCHEMA_VERSION};

    /// A folder with a database of the form 11 that holds a chat with one message.
    struct Old(PathBuf);

    impl Old {
        fn new(tag: &str) -> Self {
            let nanos = Utc::now().timestamp_nanos_opt().unwrap();
            let name = format!("mirk-backup-{tag}-{}-{nanos}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let old = Self(folder);
            let store = MirkStore::open(old.db()).unwrap();
            store.create_thread("th", "proj", "Chat").unwrap();
            drop(store);
            old.run(
                "INSERT INTO chat_messages (message_id, thread_id, seq, role, content, created_at)
                 VALUES ('m', 'th', 1, 'user', 'hello', 'now');
                 DROP TABLE chat_parts;
                 PRAGMA user_version = 11;",
            );
            old
        }

        /// The same with the form of this build.
        fn updated(tag: &str) -> Self {
            let old = Self::new(tag);
            drop(MirkStore::open(old.db()).unwrap());
            for copy in old.others() {
                fs::remove_file(old.0.join(copy)).unwrap();
            }
            old
        }

        fn db(&self) -> PathBuf {
            self.0.join("mirk.db")
        }

        fn run(&self, sql: &str) {
            let conn = Connection::open(self.db()).unwrap();
            conn.execute_batch(sql).unwrap();
        }

        /// The files next to the database.
        fn others(&self) -> Vec<String> {
            let files = fs::read_dir(&self.0).unwrap();
            let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<_> = names
                .filter(|n| !["mirk.db", "mirk.db-wal", "mirk.db-shm"].contains(&n.as_str()))
                .collect();
            names.sort();
            names
        }

        fn add(&self, name: &str) {
            fs::write(self.0.join(name), "").unwrap();
        }
    }

    impl Drop for Old {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn version_of(path: &Path) -> i64 {
        let conn = Connection::open(path).unwrap();
        conn.pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    fn has_table(path: &Path, name: &str) -> bool {
        let conn = Connection::open(path).unwrap();
        conn.table_exists(None::<&str>, name).unwrap()
    }

    fn name_of(version: i64, days_ago: i64) -> String {
        let made = Utc::now() - TimeDelta::days(days_ago);
        format!("mirk.db{MARK}{version}-{}", made.format(TIME))
    }

    #[test]
    fn a_database_is_copied_before_it_gets_a_new_form() {
        let old = Old::new("copy");
        // What another window has just stored is not in the main file yet.
        let window = Connection::open(old.db()).unwrap();
        window
            .execute_batch("UPDATE chat_messages SET content = 'just stored'")
            .unwrap();
        assert!(fs::metadata(old.0.join("mirk.db-wal")).unwrap().len() > 0);

        drop(MirkStore::open(old.db()).unwrap());
        drop(window);
        assert_eq!(version_of(&old.db()), LATEST_SCHEMA_VERSION);
        let copies = old.others();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(copies[0].starts_with("mirk.db.backup-v11-"), "{copies:?}");
        assert!(copies[0].ends_with('Z'), "{copies:?}");
        let copy = old.0.join(&copies[0]);
        assert_eq!(version_of(&copy), 11);
        assert!(!has_table(&copy, "chat_parts"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // One copy for one new form.
        drop(MirkStore::open(old.db()).unwrap());
        assert_eq!(old.others(), copies);

        // Put back, it is the database that it was.
        for name in ["mirk.db", "mirk.db-wal", "mirk.db-shm"] {
            let _ = fs::remove_file(old.0.join(name));
        }
        fs::rename(copy, old.db()).unwrap();
        let conn = Connection::open(old.db()).unwrap();
        let check = conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0));
        assert_eq!(check.unwrap(), "ok");
        drop(conn);
        let store = MirkStore::open(old.db()).unwrap();
        let messages = store.list_messages("th").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "just stored");
    }

    #[test]
    fn a_new_database_has_no_copy() {
        let old = Old::new("new");
        // Not in the place of the old one: Windows can keep a file for a moment after it was deleted.
        let new = Old(old.0.join("new"));
        fs::create_dir(&new.0).unwrap();
        drop(MirkStore::open(new.db()).unwrap());
        assert_eq!(version_of(&new.db()), LATEST_SCHEMA_VERSION);
        assert!(new.others().is_empty(), "{:?}", new.others());
    }

    #[test]
    fn a_database_gets_its_new_form_as_a_whole_or_not_at_all() {
        let old = Old::new("whole");
        // Version 11 works, version 12 does not.
        old.run(
            "DROP TABLE token_use;
             CREATE TABLE chat_parts (other TEXT);
             PRAGMA user_version = 10;",
        );
        for _ in 0..2 {
            let failed = MirkStore::open(old.db()).err().expect("must fail");
            assert!(failed.to_string().contains("version 12"), "{failed:#}");
            assert_eq!(version_of(&old.db()), 10);
            assert!(!has_table(&old.db(), "token_use"));
            assert!(old.others().is_empty(), "{:?}", old.others());
        }
        old.run("DROP TABLE chat_parts");
        drop(MirkStore::open(old.db()).unwrap());
        let copies = old.others();
        assert_eq!(copies.len(), 1);
        assert!(copies[0].starts_with("mirk.db.backup-v10-"), "{copies:?}");
    }

    #[test]
    fn a_database_that_cannot_be_copied_stays_as_it_is() {
        let old = Old::new("full");
        // Something is where the copy would be, whenever it is made.
        let now = Utc::now();
        for seconds in 0..120 {
            let made = now + TimeDelta::seconds(seconds);
            let name = format!("mirk.db{MARK}11-{}.{PART}", made.format(TIME));
            let _ = fs::create_dir(old.0.join(name));
        }
        let failed = MirkStore::open(old.db()).err().expect("must refuse");
        let text = failed.to_string();
        assert!(text.contains("nothing was changed"), "{text}");
        assert!(text.contains(".backup-v11-"), "{text}");
        assert_eq!(version_of(&old.db()), 11);
        assert!(!has_table(&old.db(), "chat_parts"));
    }

    #[test]
    fn many_that_start_at_once_make_one_copy() {
        let old = Old::new("many");
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    start.wait();
                    drop(MirkStore::open(old.db()).unwrap());
                });
            }
        });
        let copies = old.others();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(version_of(&old.0.join(&copies[0])), 11);
    }

    #[test]
    fn copies_go_after_a_month_and_nothing_else_does() {
        let old = Old::updated("month");
        let (recent, ended) = (name_of(10, 29), name_of(11, 3));
        let others = [
            "mirk.db.backup".to_string(),
            "mirk.db.backup-v11-mine".to_string(),
            name_of(9, 90).replace("mirk.db", "my.db"),
            name_of(9, 90) + "-old",
        ];
        for name in others.iter().chain([&recent, &name_of(9, 31)]) {
            old.add(name);
        }
        // Mirk was ended right after the database had its new form, and much earlier.
        old.add(&format!("{ended}.{READY}"));
        old.add(&format!("{}.{READY}", name_of(8, 40)));
        // Half a copy never gets the name of a whole one.
        let half = format!("{}.{PART}", name_of(10, 2));
        old.add(&half);
        old.add(&format!("{}.{PART}", name_of(7, 40)));
        drop(MirkStore::open(old.db()).unwrap());
        let mut left = Vec::from(others);
        left.extend([recent, ended, half]);
        left.sort();
        assert_eq!(old.others(), left);
    }

    #[test]
    fn a_start_that_was_ended_leaves_nothing() {
        let old = Old::new("ended");
        let before = name_of(11, 1);
        let earlier = name_of(9, 2);
        for name in [&before, &earlier] {
            old.add(&format!("{name}.{PART}"));
            old.add(&format!("{name}.{PART}-journal"));
        }
        old.add(&format!("{before}.{READY}"));
        drop(MirkStore::open(old.db()).unwrap());
        let copies = old.others();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_ne!(copies[0], before);
        assert_eq!(version_of(&old.0.join(&copies[0])), 11);
    }

    #[test]
    fn a_wrong_clock_does_not_remove_a_copy() {
        let used = |old: &Old, time: DateTime<Utc>| {
            let file = fs::File::options().write(true).open(old.db()).unwrap();
            file.set_modified(time.into()).unwrap();
        };
        // The computer says that it is much later than when Mirk was used last.
        let old = Old::updated("ahead");
        let copy = name_of(11, 31);
        old.add(&copy);
        used(&old, Utc::now() - TimeDelta::days(30));
        let store = MirkStore::open(old.db()).unwrap();
        assert_eq!(old.others(), [copy]);
        // It still says so when Mirk has been in use.
        store.create_thread("later", "proj", "Chat").unwrap();
        store.remove_old_copies();
        assert!(old.others().is_empty());

        // The computer says that it is years earlier.
        let old = Old::new("behind");
        let last = Utc::now() + TimeDelta::days(900);
        used(&old, last);
        drop(MirkStore::open(old.db()).unwrap());
        let name = format!("mirk.db{MARK}11-{}", last.format(TIME));
        assert_eq!(old.others(), [name]);
    }

    #[test]
    fn a_database_that_is_too_new_names_the_copy() {
        let old = Old::new("newer");
        let newer = LATEST_SCHEMA_VERSION + 1;
        old.run(&format!("PRAGMA user_version = {newer}"));
        let refused = || MirkStore::open(old.db()).err().unwrap().to_string();
        assert!(refused().ends_with("upgrade Mirk"), "{}", refused());
        let copy = name_of(LATEST_SCHEMA_VERSION, 1);
        for name in [&copy, &name_of(11, 5), &name_of(newer, 0)] {
            old.add(name);
        }
        assert!(refused().ends_with(&copy), "{}", refused());
    }
}
