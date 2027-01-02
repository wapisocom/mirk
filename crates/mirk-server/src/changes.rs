//! What an answer changed in the files: collected while it runs, kept beside the database, and given to
//! the page. Each answer has one archive, in the folder of its chat, and goes with the chat.

use super::agent_turns::locked;
use super::*;
use crate::folders::Hold;
use crate::pictures::is_folder_name;
use axum::response::Response;
use mirk_bridge::file_swap;
use mirk_bridge::path_norm::real_name;
use mirk_bridge::providers::Seen;
use mirk_bridge::saved_changes::{self, FileView, Listed, Turn};
use mirk_core::file_changes::{SavedFile, Sight};
use mirk_core::restore::Aim;
use mirk_store::TurnChanges;
use std::fs::{DirBuilder, File, OpenOptions};
use std::time::SystemTime;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// What may stay when the archives are tidied.
struct Limits {
    age: Duration,
    /// Of an archive that no answer names: it may just have been written.
    unnamed: Duration,
    /// Bytes of all archives.
    room: u64,
}

const LIMITS: Limits = Limits {
    age: Duration::from_secs(30 * 24 * 60 * 60),
    unnamed: DAY,
    room: 1024 * 1024 * 1024,
};

/// Collects what the calls of an answer change, and saves it.
#[derive(Clone)]
pub(crate) struct Keeper {
    state: AppState,
    session_id: String,
    thread_id: String,
    task_id: String,
    folder: String,
    all: Arc<Mutex<Changes>>,
    /// As long as a tool may still change files.
    _hold: Hold,
}

#[derive(Default)]
struct Changes {
    diff: Option<RealGitDiff>,
    /// The commit from before the answer.
    base: Option<String>,
    mark: Option<String>,
    has_begun: bool,
    has_missed: bool,
    may_be_older: bool,
}

impl Changes {
    fn add(&mut self, seen: Seen) {
        self.has_missed |= matches!(seen.sight, Sight::None | Sight::Partly);
        self.may_be_older |= seen.sight == Sight::Unsure;
        RealGitDiff::merge(&mut self.diff, seen.diff);
    }

    fn sight(&self) -> Sight {
        match (self.has_missed, self.may_be_older, self.diff.is_some()) {
            (true, _, true) => Sight::Partly,
            (false, true, true) => Sight::Unsure,
            (false, false, _) => Sight::All,
            _ => Sight::None,
        }
    }
}

impl Keeper {
    pub(crate) fn new(
        state: &AppState,
        thread: &mirk_store::ChatThreadSummary,
        task_id: &str,
        folder: &std::path::Path,
        hold: Hold,
    ) -> Self {
        Self {
            _hold: hold,
            state: state.clone(),
            session_id: thread.session_id.clone(),
            thread_id: thread.thread_id.clone(),
            task_id: task_id.to_string(),
            folder: folder.to_string_lossy().replace('\\', "/"),
            all: Arc::default(),
        }
    }

    /// A tool has the message now, and until it is done nobody knows what it changes. `commit`: that
    /// of the folder before it.
    pub(crate) fn begins(&self, commit: Option<&str>) {
        let mut all = locked(&self.all);
        let is_first = !std::mem::replace(&mut all.has_begun, true);
        if is_first {
            all.base = commit.map(str::to_string);
        }
        let store = &self.state.store;
        if let Err(err) =
            store.expect_changes(&self.thread_id, &self.task_id, &self.folder, is_first)
        {
            warn!("Could not note that an answer may change files: {err:#}");
        }
    }

    /// Adds what a call changed, and saves all of it.
    pub(crate) async fn add(&self, seen: Seen) {
        let keeper = self.clone();
        let saved = tokio::task::spawn_blocking(move || keeper.save(seen)).await;
        if let Err(err) = saved {
            warn!("Saving what an answer changed broke off: {err}");
        }
    }

    /// Everything that the answer changed so far.
    pub(crate) fn diff(&self) -> Option<RealGitDiff> {
        locked(&self.all).diff.clone()
    }

    /// An error on the disk or in the database never fails an answer.
    fn save(&self, seen: Seen) {
        let mut all = locked(&self.all);
        let has_news = seen.diff.is_some();
        let old = all.mark.clone();
        all.add(seen);
        if has_news {
            all.mark = all.diff.as_ref().and_then(|diff| self.write(diff));
        }
        let files = all.diff.as_ref().map(saved_changes::rows_of);
        let mut files = files.unwrap_or_default();
        let count = saved_changes::count(&files);
        saved_changes::cut(&mut files);
        let turn = TurnChanges {
            task_id: self.task_id.clone(),
            at: Utc::now().to_rfc3339(),
            folder: self.folder.clone(),
            sight: all.sight(),
            base: all.base.clone(),
            mark: all.mark.clone(),
            count,
            files,
        };
        // The archive is there before the row that names it, and the old one goes after that.
        match self.state.store.save_changes(&self.thread_id, &turn) {
            Ok(Some(is_answered)) => {
                if has_news {
                    self.remove(old);
                }
                // The answer was stopped, and stands in the chat without this.
                if is_answered {
                    let _ = self.state.events_tx.send(ServerWsEvent::ChatChanged {
                        session_id: self.session_id.clone(),
                        thread_id: self.thread_id.clone(),
                    });
                }
            }
            Ok(None) => self.state.forget_changes(&self.thread_id),
            Err(err) => {
                warn!("Could not save what an answer changed: {err:#}");
                if has_news {
                    let new = std::mem::replace(&mut all.mark, old);
                    self.remove(new);
                }
            }
        }
    }

    /// Writes the texts of the files. Returns the name of their archive.
    fn write(&self, diff: &RealGitDiff) -> Option<String> {
        self.state.write_archive(&self.thread_id, false, |file| {
            saved_changes::write(diff, file)
        })
    }

    fn remove(&self, mark: Option<String>) {
        if let Some(path) = mark.and_then(|mark| self.state.archive_of(&self.thread_id, &mark)) {
            remove(std::fs::remove_file(path));
        }
    }
}

/// Only the person who runs Mirk can read it. On Windows the folder of the profile sees to that.
fn new_file(folder: &std::path::Path, path: &std::path::Path) -> anyhow::Result<File> {
    let mut folders = DirBuilder::new();
    folders.recursive(true);
    let mut file = OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        folders.mode(0o700);
        file.mode(0o600);
    }
    folders.create(folder)?;
    // The folder can be tidied away in between while it is empty.
    let opened = file.open(path).or_else(|_| {
        folders.create(folder)?;
        file.open(path)
    });
    Ok(opened?)
}

fn remove(done: std::io::Result<()>) {
    if let Err(err) = done {
        if err.kind() != std::io::ErrorKind::NotFound {
            warn!("removing copies of changed files failed: {err}");
        }
    }
}

/// Only names that [`Keeper::write`] gives: they lead nowhere else.
fn is_mark(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// When the project comes into the copy of a chat, most of its files are as others left them. Only those
/// that the chat had changed before are steps of its own work.
fn leave_out_work_of_others(turns: &mut [TurnChanges], joined: &HashSet<String>) {
    let mut own: HashSet<(String, String)> = HashSet::new();
    for turn in turns {
        let name = |file: &SavedFile| (turn.folder.clone(), file.path.clone());
        if joined.contains(&turn.task_id) {
            let before = saved_changes::count(&turn.files);
            turn.files.retain(|file| own.contains(&name(file)));
            turn.count -= (before - saved_changes::count(&turn.files)).min(turn.count);
        } else {
            own.extend(turn.files.iter().map(name));
        }
    }
}

impl AppState {
    /// Every database has a folder of its own, as for the pictures.
    fn all_changes(&self) -> Option<PathBuf> {
        let mut folder = self.store.path()?.into_os_string();
        folder.push(".changes");
        Some(folder.into())
    }

    fn changes_of(&self, thread_id: &str) -> Option<PathBuf> {
        let all = self.all_changes().filter(|_| is_folder_name(thread_id))?;
        Some(all.join(thread_id))
    }

    /// Makes a new archive of the chat and returns its name. `is_durable`: nobody goes on before it is
    /// on the disk.
    pub(crate) fn write_archive(
        &self,
        thread_id: &str,
        is_durable: bool,
        write: impl FnOnce(&mut std::io::BufWriter<File>) -> anyhow::Result<()>,
    ) -> Option<String> {
        let folder = self.changes_of(thread_id)?;
        let mark = uuid::Uuid::new_v4().simple().to_string();
        let path = folder.join(format!("{mark}.zip"));
        let written = new_file(&folder, &path).and_then(|file| {
            let mut file = std::io::BufWriter::new(file);
            write(&mut file)?;
            let file = file.into_inner()?;
            if is_durable {
                file_swap::sync(&file)?;
                // Its name too. Windows does not open folders for this.
                #[cfg(unix)]
                file_swap::sync(&File::open(&folder)?)?;
            }
            Ok(())
        });
        if let Err(err) = written {
            warn!("Could not keep the texts of changed files: {err:#}");
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(mark)
    }

    pub(crate) fn archive_of(&self, thread_id: &str, mark: &str) -> Option<PathBuf> {
        let folder = self.changes_of(thread_id).filter(|_| is_mark(mark))?;
        Some(folder.join(format!("{mark}.zip")))
    }

    pub(crate) fn forget_changes(&self, thread_id: &str) {
        if let Some(folder) = self.changes_of(thread_id) {
            remove(std::fs::remove_dir_all(folder));
        }
    }

    /// Removes the archives of chats that are gone, old ones, and what no longer has room.
    pub(crate) fn tidy_changes(&self) -> anyhow::Result<()> {
        self.tidy_changes_to(&LIMITS)
    }

    fn tidy_changes_to(&self, limits: &Limits) -> anyhow::Result<()> {
        let Some(chats) = self.all_changes().and_then(|all| all.read_dir().ok()) else {
            return Ok(());
        };
        let now = SystemTime::now();
        let mut kept = Vec::new();
        let mut folders = Vec::new();
        for chat in chats.flatten() {
            let thread_id = chat.file_name().to_string_lossy().into_owned();
            if !is_folder_name(&thread_id) || !chat.path().is_dir() {
                continue;
            }
            if self.store.get_thread(&thread_id)?.is_none() {
                self.forget_changes(&thread_id);
                continue;
            }
            let files = std::fs::read_dir(chat.path())?.flatten();
            let files: Vec<_> = files
                .filter_map(|file| {
                    let path = file.path();
                    let mark = path.file_stem()?.to_str()?.to_string();
                    let is_ours = is_mark(&mark) && path.extension()? == "zip";
                    let meta = file.metadata().ok().filter(|_| is_ours)?;
                    Some((path, mark, meta.modified().ok()?, meta.len()))
                })
                .collect();
            // Read after the files: a new one may get its row in between, but not lose it.
            let named = self.store.change_marks(&thread_id)?;
            let overwritten = self.store.marks_of_file_writes(&thread_id)?;
            for (path, mark, written, size) in files {
                let age = now.duration_since(written).unwrap_or_default();
                if age > limits.age || (age > limits.unnamed && !named.contains(&mark)) {
                    remove(std::fs::remove_file(path));
                } else {
                    // Without the archive of a restore its Undo is gone, so those go last.
                    kept.push((overwritten.contains(&mark), written, size, path));
                }
            }
            folders.push(chat.path());
        }
        let mut all: u64 = kept.iter().map(|(_, _, size, _)| size).sum();
        kept.sort_unstable();
        for (_, _, size, path) in kept {
            if all <= limits.room {
                break;
            }
            remove(std::fs::remove_file(path));
            all -= size;
        }
        for folder in folders {
            // Only an empty one goes this way.
            let _ = std::fs::remove_dir(folder);
        }
        Ok(())
    }

    /// The answers whose changes are known, for one or for all of them.
    fn changed_by(&self, thread_id: &str, task: Option<&str>) -> Result<Known> {
        // The one that runs right now has no end yet.
        let running = || {
            let thread = self.store.get_thread(thread_id).ok().flatten()?;
            let draft = self.drafts.get(&thread.session_id)?;
            Some(draft.task_id().to_string())
        };
        let running = if task.is_none() { running() } else { None };
        let mut turns = self.store.changes_in(thread_id, task)?;
        if task.is_none() {
            // The same files once more.
            let brought = self.store.written_for(thread_id, Aim::Bring)?;
            turns.retain(|turn| !brought.contains(&turn.task_id));
            // In its copy the chat goes on with the files of the project.
            for turn in &mut turns {
                if let Some(place) = self.store.place_in_copy(&turn.folder)? {
                    // Answers in the project itself have its real name.
                    let folder = paths::stored_dir_input(&place.in_project);
                    let folder = real_name(std::path::Path::new(&*folder));
                    turn.folder = folder.to_string_lossy().replace('\\', "/");
                }
            }
            let joined = self.store.written_for(thread_id, Aim::Join)?;
            leave_out_work_of_others(&mut turns, &joined);
        }
        let folder = turns.last().map(|turn| turn.folder.clone());
        for turn in &mut turns {
            // The same name in another project is another file.
            if folder.as_ref() != Some(&turn.folder) {
                for file in &mut turn.files {
                    file.path = format!("{}/{}", turn.folder.trim_end_matches('/'), file.path);
                }
            }
        }
        let archive = |turn: &TurnChanges| {
            let archive = self.archive_of(thread_id, turn.mark.as_deref()?)?;
            archive.is_file().then_some(archive)
        };
        Ok(Known {
            unknown: turns
                .iter()
                .filter(|turn| turn.sight != Sight::All && Some(&turn.task_id) != running.as_ref())
                .map(|turn| turn.sight)
                .collect(),
            files: turns.iter().map(|turn| turn.count as usize).sum(),
            most: turns.iter().map(|turn| turn.count).max().unwrap_or(0) as usize,
            rows: turns
                .iter()
                .map(|turn| saved_changes::count(&turn.files) as usize)
                .sum(),
            changing: turns.iter().filter(|turn| turn.count > 0).count(),
            lost: turns
                .iter()
                .filter(|turn| turn.count > 0 && archive(turn).is_none())
                .count(),
            turns: turns
                .into_iter()
                .map(|turn| Turn {
                    archive: archive(&turn),
                    at: turn.at,
                    files: turn.files,
                })
                .collect(),
        })
    }

    /// `read` gets the answers; once more when an archive was replaced meanwhile.
    fn read_changes<T>(
        &self,
        thread_id: &str,
        task: Option<&str>,
        read: impl Fn(&Known) -> T,
    ) -> Result<T> {
        let mut known = self.changed_by(thread_id, task)?;
        if known.lost > 0 {
            known = self.changed_by(thread_id, task)?;
        }
        let first = read(&known);
        let is_gone = |turn: &Turn| turn.archive.as_ref().is_some_and(|file| !file.is_file());
        if known.turns.iter().any(is_gone) {
            return Ok(read(&self.changed_by(thread_id, task)?));
        }
        Ok(first)
    }
}

struct Known {
    turns: Vec<Turn>,
    /// Of the answers whose changes are not known exactly.
    unknown: Vec<Sight>,
    /// How many files the answers changed, and how many of them have a row. A file counts once for each
    /// answer. `most`: of the answer that changed the most.
    files: usize,
    rows: usize,
    most: usize,
    /// The answers that changed files, and those of them whose lines are gone.
    changing: usize,
    lost: usize,
}

#[derive(Serialize)]
struct ChangeList {
    count: usize,
    sight: Sight,
    notes: Vec<String>,
    files: Vec<Listed>,
}

const NOTHING_KEPT: &str =
    "Nothing is kept here. Mirk keeps the changes of its own answers since version 0.10.0.";

fn list_of(known: &Known, task: Option<&str>, has_others: bool) -> ChangeList {
    let files = saved_changes::list(&known.turns);
    let mut notes = Vec::new();
    let mut note = |text: &str| notes.push(text.to_string());
    let has_no_room = known.files > known.rows;
    let mut sight = Sight::All;
    if known.turns.is_empty() {
        sight = Sight::None;
        note(NOTHING_KEPT);
    } else if task.is_some() {
        sight = known.unknown.first().copied().unwrap_or(Sight::All);
        match sight {
            Sight::All if files.is_empty() => note(
                "Git shows no changed files for this answer. Files that Git ignores are not looked at.",
            ),
            Sight::All => {}
            Sight::Partly => note(
                "There may be more: Mirk did not see all of this answer, or the folder has too many \
                 files that Git does not know.",
            ),
            Sight::Unsure => note(
                "Mirk could not look at the folder before this answer, so some of these changes may \
                 be older.",
            ),
            Sight::None => note(
                "Mirk could not see what this answer changed. It needs Git in the project folder and \
                 has to see the end of the answer.",
            ),
        }
    } else {
        if known.unknown.contains(&Sight::Unsure) {
            sight = Sight::Unsure;
        } else if !known.unknown.is_empty() || has_others || has_no_room {
            sight = Sight::Partly;
        }
        if files.is_empty() {
            note("Mirk saw no changed files in this chat.");
        }
        match known.unknown.len() {
            0 => {}
            1 => note("Mirk does not know exactly what one answer changed."),
            n => note(&format!(
                "Mirk does not know exactly what {n} answers changed."
            )),
        }
        if has_others {
            note("Imported answers and those from before version 0.10.0 are not in this list.");
        }
    }
    if has_no_room {
        let (rows, all) = (with_commas(known.rows), with_commas(known.files));
        note(&match task {
            Some(_) => format!("The first {rows} of {all} files are listed."),
            None => format!(
                "Not all files are listed: Mirk keeps up to {} of each answer.",
                with_commas(saved_changes::MOST_FILES)
            ),
        });
    }
    if known.lost > 0 && !files.is_empty() {
        let gone = saved_changes::GONE;
        match known.lost == known.changing {
            true => note(gone),
            false => note(&gone.replace("changed lines", "changed lines of some answers")),
        }
    }
    ChangeList {
        count: if has_no_room {
            files.len().max(known.most)
        } else {
            files.len()
        },
        sight,
        notes,
        files,
    }
}

fn with_commas(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[derive(Deserialize)]
pub(crate) struct OfChanges {
    /// Without it, the whole chat.
    task: Option<String>,
}

pub(crate) async fn list_handler(
    AxumPath(thread_id): AxumPath<String>,
    Query(wanted): Query<OfChanges>,
    State(state): State<AppState>,
) -> Response {
    if let Err(no) = step_log::chat_exists(&state, &thread_id) {
        return *no;
    }
    let list = tokio::task::spawn_blocking(move || {
        let has_others = wanted.task.is_none() && state.store.has_answers_elsewhere(&thread_id)?;
        let task = wanted.task.as_deref();
        state.read_changes(&thread_id, task, |known| list_of(known, task, has_others))
    });
    match list.await.map_err(anyhow::Error::from) {
        Ok(Ok(list)) => Json(list).into_response(),
        Ok(Err(err)) | Err(err) => internal_error("Reading the changes", &err),
    }
}

#[derive(Deserialize)]
pub(crate) struct OfFile {
    task: Option<String>,
    path: String,
    /// The old name of a file that was moved, as the list told it.
    from: Option<String>,
}

pub(crate) async fn file_handler(
    AxumPath(thread_id): AxumPath<String>,
    Query(wanted): Query<OfFile>,
    State(state): State<AppState>,
) -> Response {
    if let Err(no) = step_log::chat_exists(&state, &thread_id) {
        return *no;
    }
    let view = tokio::task::spawn_blocking(move || -> Result<Option<FileView>> {
        let OfFile { task, path, from } = wanted;
        state.read_changes(&thread_id, task.as_deref(), |known| {
            saved_changes::view(&known.turns, &path, from.as_deref())
        })
    });
    match view.await.map_err(anyhow::Error::from) {
        Ok(Ok(Some(view))) => Json(view).into_response(),
        Ok(Ok(None)) => json_error(
            StatusCode::NOT_FOUND,
            "This file is not in the list of changes.",
        ),
        Ok(Err(err)) | Err(err) => internal_error("Reading the changes", &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_bridge::saved_changes::RowKind;
    use mirk_core::file_changes::FileKind;

    struct Chat {
        state: AppState,
        keeper: Keeper,
        folder: PathBuf,
    }

    impl Chat {
        fn new() -> Self {
            let folder = std::env::temp_dir().join(format!("mirk-k-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&folder).unwrap();
            let store = MirkStore::open(folder.join("mirk.db")).unwrap();
            store.create_thread("t", "F", "Chat").unwrap();
            let state = AppState::new(DaemonMode::Local, store);
            let keeper = Self::keeper_of(&state, "k", "C:\\shop");
            Self {
                state,
                keeper,
                folder,
            }
        }

        fn keeper_of(state: &AppState, task: &str, folder: &str) -> Keeper {
            let thread = state.store.get_thread("t").unwrap().unwrap();
            let hold = state.folders.files(task, "t").unwrap();
            Keeper::new(state, &thread, task, std::path::Path::new(folder), hold)
        }

        fn archives(&self) -> Vec<PathBuf> {
            let folder = self.folder.join("mirk.db.changes").join("t");
            let files = folder.read_dir().into_iter().flatten().flatten();
            files.map(|file| file.path()).collect()
        }

        fn list(&self, task: Option<&str>) -> ChangeList {
            let state = &self.state;
            state
                .read_changes("t", task, |known| list_of(known, task, false))
                .unwrap()
        }

        fn is_shown(&self, path: &str) -> bool {
            let view = self.state.read_changes("t", None, |known| {
                saved_changes::view(&known.turns, path, None)
            });
            let view = view.unwrap().unwrap();
            let mut lines = view.parts.iter().flat_map(|part| &part.lines);
            lines.any(|row| row.kind == RowKind::Add)
        }
    }

    impl Drop for Chat {
        fn drop(&mut self) {
            // The database is still open.
            let _ = std::fs::remove_dir_all(self.folder.join("mirk.db.changes"));
            self.state.store = MirkStore::open_in_memory().unwrap();
            self.keeper.state.store = self.state.store.clone();
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    /// A call that made the file `path`.
    fn made(path: &str) -> Seen {
        let mut diff = RealGitDiff::default();
        diff.files.push(Default::default());
        let file = &mut diff.files[0];
        file.path = path.to_string();
        file.kind = FileKind::New;
        file.additions = 1;
        file.text = "@@ -0,0 +1,1 @@\n+one\n".to_string();
        file.texts = Some(Default::default());
        if let Some(texts) = &mut file.texts {
            texts.after = Some("one\n".to_string());
        }
        Seen {
            diff: Some(diff),
            sight: Sight::All,
        }
    }

    fn make_older(file: &std::path::Path, days: u32) {
        let file = File::options().write(true).open(file).unwrap();
        file.set_modified(SystemTime::now() - DAY * days).unwrap();
    }

    #[tokio::test]
    async fn every_call_adds_to_one_archive() {
        let chat = Chat::new();
        chat.keeper.begins(Some("abc"));
        assert_eq!(chat.list(Some("k")).sight, Sight::None);
        chat.keeper.add(made("a.txt")).await;
        assert_eq!(chat.list(Some("k")).sight, Sight::All);
        // The next pass runs, and nobody knows yet what it does.
        chat.keeper.begins(None);
        assert_eq!(chat.list(Some("k")).sight, Sight::Partly);
        chat.keeper.add(made("b.txt")).await;
        chat.keeper.add(Seen::default()).await;
        let list = chat.list(Some("k"));
        assert_eq!((list.count, list.sight), (2, Sight::Partly));
        let row = &chat.state.store.changes_in("t", Some("k")).unwrap()[0];
        assert_eq!(
            (row.base.as_deref(), row.folder.as_str()),
            (Some("abc"), "C:/shop")
        );
        assert_eq!(chat.archives().len(), 1);
        assert!(chat.is_shown("a.txt") && chat.is_shown("b.txt"));
    }

    #[tokio::test]
    async fn texts_go_after_thirty_days_and_numbers_stay() {
        let chat = Chat::new();
        chat.keeper.add(made("a.txt")).await;
        make_older(&chat.archives()[0], 29);
        chat.state.tidy_changes().unwrap();
        assert!(chat.is_shown("a.txt"));
        make_older(&chat.archives()[0], 31);
        chat.state.tidy_changes().unwrap();
        assert_eq!(chat.archives(), Vec::<PathBuf>::new());
        let list = chat.list(None);
        assert_eq!((list.count, list.files[0].additions), (1, Some(1)));
        assert_eq!(list.notes, [saved_changes::GONE]);
        assert!(!chat.is_shown("a.txt"));

        let next = Chat::keeper_of(&chat.state, "k2", "C:/shop");
        next.add(made("b.txt")).await;
        let note = &chat.list(None).notes[0];
        assert!(
            note.starts_with("The changed lines of some answers are gone;"),
            "{note}"
        );
    }

    #[tokio::test]
    async fn the_oldest_go_first_when_the_folder_is_full() {
        let chat = Chat::new();
        for task in 0..4 {
            let keeper = Chat::keeper_of(&chat.state, &format!("k{task}"), "C:/shop");
            let before = chat.archives();
            keeper.add(made(&format!("{task}.txt"))).await;
            let new = chat
                .archives()
                .into_iter()
                .find(|file| !before.contains(file));
            make_older(&new.unwrap(), 10 - task);
        }
        let sizes = chat.archives();
        let sizes = sizes.iter().map(|file| file.metadata().unwrap().len());
        let size = sizes.max().unwrap();
        let limits = Limits {
            room: size * 2,
            ..LIMITS
        };
        // What Mirk wrote over goes last, however old it is.
        let entry = chat.state.store.changes_in("t", Some("k0")).unwrap();
        let write = mirk_store::FileWrite {
            thread_id: "t".to_string(),
            task_id: "k0".to_string(),
            state: mirk_store::WriteState::Done,
            note: Default::default(),
            undoes: None,
            grounds: Vec::new(),
        };
        let store = &chat.state.store;
        assert!(store.begin_file_write(&write, &entry[0]).unwrap());
        chat.state.tidy_changes_to(&limits).unwrap();
        let shown: Vec<_> = (0..4).map(|n| chat.is_shown(&format!("{n}.txt"))).collect();
        assert_eq!(shown, [true, false, false, true]);
    }

    #[tokio::test]
    async fn tidying_leaves_what_is_just_written() {
        let chat = Chat::new();
        chat.keeper.add(made("a.txt")).await;
        let folder = chat.archives()[0].parent().unwrap().to_path_buf();
        let named = |letter: &str| folder.join(format!("{}.zip", letter.repeat(32)));
        // Nobody names these: one may get its row in a moment.
        std::fs::write(named("a"), "new").unwrap();
        std::fs::write(named("b"), "old").unwrap();
        make_older(&named("b"), 2);
        std::fs::write(folder.join("mine.txt"), "not from Mirk").unwrap();
        make_older(&folder.join("mine.txt"), 90);
        let gone = folder.parent().unwrap().join("deleted-chat");
        std::fs::create_dir_all(&gone).unwrap();
        chat.state.tidy_changes().unwrap();
        assert!(named("a").exists() && !named("b").exists() && !gone.exists());
        assert!(folder.join("mine.txt").exists() && chat.is_shown("a.txt"));
    }

    #[tokio::test]
    async fn a_chat_deleted_during_the_save_leaves_nothing() {
        let chat = Chat::new();
        chat.keeper.begins(None);
        chat.state.store.delete_chats(&["t".into()]).unwrap();
        chat.keeper.add(made("a.txt")).await;
        assert!(!chat.folder.join("mirk.db.changes").join("t").exists());
        assert_eq!(chat.state.store.changes_in("t", None).unwrap(), []);
    }

    #[tokio::test]
    async fn without_room_on_the_disk_the_numbers_are_still_saved() {
        let chat = Chat::new();
        // Nothing can be written there.
        std::fs::write(chat.folder.join("mirk.db.changes"), "").unwrap();
        chat.keeper.add(made("a.txt")).await;
        let row = &chat.state.store.changes_in("t", None).unwrap()[0];
        assert_eq!((row.mark.as_deref(), row.count), (None, 1));
        assert_eq!(chat.list(None).files[0].additions, Some(1));
        std::fs::remove_file(chat.folder.join("mirk.db.changes")).unwrap();
        chat.keeper.add(made("b.txt")).await;
        assert!(chat.is_shown("a.txt"));
    }

    #[tokio::test]
    async fn no_name_leads_out_of_the_folder() {
        let chat = Chat::new();
        for name in ["", "..", "a/b", "a\\b", "C:", "t.zip"] {
            assert_eq!(chat.state.changes_of(name), None, "{name}");
        }
        let mark = "a".repeat(32);
        assert!(chat.state.archive_of("t", &mark).is_some());
        for mark in ["", "../../mirk", &format!("../{}", &mark[3..]), &mark[1..]] {
            assert_eq!(chat.state.archive_of("t", mark), None, "{mark}");
        }
    }

    #[tokio::test]
    async fn the_same_name_in_another_project_is_another_file() {
        let chat = Chat::new();
        chat.keeper.add(made("a.txt")).await;
        let next = Chat::keeper_of(&chat.state, "k2", "D:/other");
        next.add(made("a.txt")).await;
        let files = chat.list(None).files.into_iter().map(|file| file.path);
        assert_eq!(files.collect::<Vec<_>>(), ["C:/shop/a.txt", "a.txt"]);
        assert!(chat.is_shown("C:/shop/a.txt"));
        assert_eq!(chat.list(Some("k")).files[0].path, "a.txt");
    }

    /// A tool can name the folder of the project in its own way, and the chat keeps that name.
    #[tokio::test]
    async fn a_file_that_was_changed_in_the_project_and_in_the_copy_is_one() {
        let chat = Chat::new();
        let store = &chat.state.store;
        let project = chat.folder.join("shop");
        std::fs::create_dir_all(&project).unwrap();
        let real = paths::canonical(&project).unwrap();
        let named = chat.folder.join("other name");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&project, &named).unwrap();
        // Everybody can make this kind of link.
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&named, &project])
            .output()
            .unwrap()
            .status
            .success());
        let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
        let room = chat.folder.join("mirk-copies").join("a1b2c3");
        let copy = room.join("shop");
        let row = mirk_store::ProjectCopy {
            id: "a1b2c3".to_string(),
            thread_id: "t".to_string(),
            project: "F".to_string(),
            project_dir: text(&named),
            repo_root: text(&real),
            room: text(&room),
            root: text(&copy),
            work_dir: text(&copy),
            branch: "mirk/chat-a1b2c3".to_string(),
            start_commit: "s".to_string(),
            ground: Default::default(),
            last: None,
            files: 0,
            is_brought: false,
            joins: 0,
            state: mirk_store::CopyState::Making,
            then: None,
            made_at: Utc::now().to_rfc3339(),
            removed_at: None,
            kept_until: None,
        };
        assert!(store.begin_copy(&row).unwrap());
        assert!(store.enter_copy("a1b2c3", None).unwrap());
        for (task, folder) in [("k1", &real), ("k2", &copy)] {
            let keeper = Chat::keeper_of(&chat.state, task, &text(folder));
            keeper.begins(None);
            keeper.add(made("a.txt")).await;
        }
        let known = chat.state.changed_by("t", None).unwrap();
        let files = known.turns.iter().flat_map(|turn| &turn.files);
        let names: Vec<&str> = files.map(|file| file.path.as_str()).collect();
        assert_eq!(names, ["a.txt", "a.txt"]);
        #[cfg(windows)]
        std::fs::remove_dir(&named).unwrap();
    }

    #[test]
    fn a_list_without_room_for_all_files_gives_no_wrong_number() {
        let known = |turns: usize| Known {
            turns: Vec::new(),
            unknown: Vec::new(),
            files: 6_000 * turns,
            rows: 5_000 * turns,
            most: 6_000,
            changing: turns,
            lost: 0,
        };
        let turn = || Turn {
            at: String::new(),
            archive: None,
            files: Vec::new(),
        };
        let mut one = known(1);
        one.turns.push(turn());
        let list = list_of(&one, Some("a"), false);
        let note = "The first 5,000 of 6,000 files are listed.";
        assert_eq!((list.count, list.notes[1].as_str()), (6_000, note));
        // Both answers changed the same files.
        let mut two = known(2);
        two.turns.extend([turn(), turn()]);
        let list = list_of(&two, None, false);
        let note = "Not all files are listed: Mirk keeps up to 5,000 of each answer.";
        assert_eq!((list.count, list.notes[1].as_str()), (6_000, note));
        assert_eq!(list.sight, Sight::Partly);
    }

    #[test]
    fn large_numbers_are_easy_to_read() {
        let numbers = [0, 12, 123, 1_234, 1_234_567].map(with_commas);
        assert_eq!(numbers, ["0", "12", "123", "1,234", "1,234,567"]);
    }
}
