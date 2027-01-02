//! A chat can work in a copy of its project of its own, so two agents do not get into each other's way.
//! What it did there comes into the project when the person says so, and that can be undone like
//! everything else that Mirk writes.
//!
//! The work with Git is in [`mirk_bridge::project_copy`]. Here is who may do what when, and what is left
//! when something breaks: nothing in the project is touched but by [`AppState::write_files`].

use super::*;
use crate::agent_turns::locked;
use crate::folders::{place_of, Hold};
use crate::restore::{thread_in, Done, Refused, Writing};
use axum::response::Response;
use mirk_bridge::agents;
use mirk_bridge::project_copy::{self, File, Fit, No, Place, Plan};
use mirk_core::restore::{seen_from, Aim, CopyThen, FilesNote, Ground, Why};
use mirk_store::{ChatThreadSummary, CopyState, ProjectCopy};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// What only a removed copy has can be had back for so long.
const KEPT_DAYS: i64 = 30;
/// The same when everything is in the project.
const KEPT_DAYS_WITHOUT_LOSS: i64 = 2;
/// So many names are written into a message.
const MOST_NAMES: usize = 50;
/// How long the last answer of the chat itself may take to leave its copy.
const LEAVES_IN: Duration = Duration::from_secs(5);

/// What a chat does while another one works in its folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Beside {
    /// The person is asked first.
    Ask,
    /// It begins when the others have ended.
    Wait,
    /// It begins at once, and nobody asks again in this chat until Mirk is closed.
    Together,
}

/// What the work on copies needs to keep in mind.
#[derive(Default)]
pub(crate) struct Copies {
    /// Chats for which something is done with their copy. One thing at a time.
    at_work: Mutex<HashSet<String>>,
    /// Chats that may work beside others.
    beside: Mutex<HashSet<String>>,
}

/// Keeps others away from the copy of a chat.
pub(crate) struct AtWork {
    copies: Arc<Copies>,
    thread_id: String,
}

impl Drop for AtWork {
    fn drop(&mut self) {
        locked(&self.copies.at_work).remove(&self.thread_id);
    }
}

impl Copies {
    fn begin(self: &Arc<Self>, thread_id: &str) -> Result<AtWork, Refused> {
        if !locked(&self.at_work).insert(thread_id.to_string()) {
            return Err(at_work());
        }
        Ok(AtWork {
            copies: Arc::clone(self),
            thread_id: thread_id.to_string(),
        })
    }
}

fn at_work() -> Refused {
    Refused::new(
        "copy_at_work",
        "Mirk is working on the copy of this chat. Try again in a moment.",
    )
}

fn no_copy() -> Refused {
    Refused::new("no_copy", "This chat does not work in a copy.")
}

fn refused(why: No) -> Refused {
    Refused::new("no_copy_here", why.to_string())
}

/// What the page shows of the copy of a chat.
#[derive(Debug, Serialize)]
struct Shown {
    id: String,
    state: CopyState,
    /// Somebody deleted its folder.
    is_missing: bool,
    branch: String,
    work_dir: String,
    /// So many are not in the project.
    files: u32,
    is_brought: bool,
    /// Files that still have both versions of some lines.
    both_versions: Vec<String>,
    /// Names that got other capitals there. The person has to change them in the project.
    respelled: Vec<String>,
    /// Why Mirk cannot compare it with the project now. `files` is from the last time then.
    unknown: Option<String>,
    /// Mirk still has the files of one that was removed, or whose folder is gone.
    can_come_back: bool,
    /// Of a removed one: until then it can come back.
    kept_until: Option<String>,
}

#[derive(Debug, Serialize)]
struct FileOfPlan {
    path: String,
    kind: &'static str,
    /// The person changed other lines of it in the project.
    is_joined: bool,
    /// Lines go with it that the person had not committed.
    takes_out: bool,
}

#[derive(Debug, Serialize)]
struct Conflict {
    path: String,
    /// It cannot be joined line by line.
    is_whole: bool,
}

/// What would come into the project.
#[derive(Debug, Serialize)]
pub(crate) struct PlanShown {
    stamp: String,
    files: Vec<FileOfPlan>,
    conflicts: Vec<Conflict>,
    /// The person's own changes that the copy no longer has.
    kept: Vec<String>,
    both_versions: Vec<String>,
    /// Other repositories that the chat made, and files with names that nobody can read.
    left_out: Vec<String>,
    /// Names that the chat gave other capitals, which make no other file here.
    respelled: Vec<String>,
}

/// What would be lost, or end, if the copy went away.
#[derive(Debug, Default, Serialize)]
struct Losing {
    files: Vec<String>,
    /// Files that Git ignores, and other repositories.
    only_here: Vec<String>,
    /// Names with other capitals, which Mirk does not bring into the project.
    respelled: Vec<String>,
    ends: Vec<String>,
    /// Why Mirk cannot tell what is only there.
    unknown: Option<String>,
    /// The folder is gone already, so that the files are only in what Mirk kept.
    gone: Option<String>,
}

impl Losing {
    fn is_nothing(&self) -> bool {
        let names = [&self.files, &self.only_here, &self.respelled];
        names.iter().all(|names| names.is_empty()) && self.unknown.is_none()
    }

    /// For the person to decide.
    fn refuses(self, words: &str) -> Refused {
        let words = match self.unknown {
            Some(_) => {
                "Mirk cannot compare this copy with its project, so it does not know what is only \
                        there."
            }
            None => words,
        };
        let losing = serde_json::json!({ "losing": self });
        Refused::new("would_lose", words).saying(losing)
    }
}

/// A copy with its folders, as the chat names files there.
struct Known {
    row: ProjectCopy,
    place: Place,
    /// Of the chat's folder in the repository.
    prefix: String,
}

impl Known {
    fn shown(&self, path: &str) -> String {
        seen_from(&self.prefix, path)
    }

    fn all_shown(&self, paths: &[String]) -> Vec<String> {
        paths.iter().map(|path| self.shown(path)).collect()
    }

    fn plan(&self, plan: &Plan) -> PlanShown {
        let file = |file: &File| FileOfPlan {
            path: self.shown(&file.path),
            kind: match file.kind {
                project_copy::Kind::New => "new",
                project_copy::Kind::Changed => "changed",
                project_copy::Kind::Deleted => "deleted",
            },
            is_joined: file.is_joined,
            takes_out: file.takes_out,
        };
        let conflict = |(path, is_whole): &(String, bool)| Conflict {
            path: self.shown(path),
            is_whole: *is_whole,
        };
        let is_only_here = |path: &&String| !self.place.project.join(path).exists();
        let left_out = plan.copy.left_out.iter().filter(is_only_here);
        PlanShown {
            stamp: plan.stamp(),
            files: plan.files.iter().map(file).collect(),
            conflicts: plan.conflicts.iter().map(conflict).collect(),
            kept: self.all_shown(&plan.kept),
            both_versions: self.all_shown(&plan.both_versions),
            left_out: left_out.map(|path| self.shown(path)).collect(),
            respelled: self.all_shown(&plan.copy.respelled),
        }
    }
}

/// A copy as it was a moment ago.
pub(crate) struct LookedAt {
    known: Known,
    plan: Plan,
}

/// The room in the trash.
fn trash_of(room: &str) -> PathBuf {
    let room = Path::new(room);
    let name = room.file_name().unwrap_or_default();
    room.with_file_name(".trash").join(name)
}

/// The names for a message: not more than anybody reads.
fn list_of(names: &[String]) -> String {
    let shown = &names[..names.len().min(MOST_NAMES)];
    let mut text = shown.join(", ");
    if names.len() > shown.len() {
        text.push_str(&format!(" and {} more", names.len() - shown.len()));
    }
    text
}

impl AppState {
    fn copy_rooms(&self) -> PathBuf {
        paths::copies_in(&self.discovery.home())
    }

    /// For files of Mirk that go again. Not in the copies, where the chat would see them.
    fn copy_scratch(&self, id: &str) -> PathBuf {
        let folder = self.store.path().map(|path| {
            let mut folder = path.into_os_string();
            folder.push(".copies");
            PathBuf::from(folder)
        });
        let folder = folder.unwrap_or_else(|| std::env::temp_dir().join("mirk-copies"));
        folder.join(id)
    }

    fn known(&self, row: ProjectCopy) -> Known {
        let mut copy = PathBuf::from(&row.root);
        if row.state == CopyState::Removed {
            copy = trash_of(&row.room).join(copy.file_name().unwrap_or_default());
        }
        let inner = Path::new(&row.work_dir).strip_prefix(&row.root);
        let parts = inner.into_iter().flat_map(Path::components);
        let prefix = parts.map(|part| format!("{}/", part.as_os_str().to_string_lossy()));
        Known {
            place: Place {
                id: row.id.clone(),
                project: PathBuf::from(&row.repo_root),
                copy,
                scratch: self.copy_scratch(&row.id),
                start: row.start_commit.clone(),
            },
            prefix: prefix.collect(),
            row,
        }
    }

    /// Where the copy lies when the chat works in it.
    fn laid_out(&self, row: &ProjectCopy) -> Place {
        let known = self.known(ProjectCopy {
            state: CopyState::Ready,
            ..row.clone()
        });
        known.place
    }

    /// The copy that the chat works in now.
    fn copy_in_use(&self, thread_id: &str) -> Result<Known, Refused> {
        let row = self.store.copy_of_chat(thread_id)?;
        let row = row.filter(|row| row.state == CopyState::Ready);
        let known = self.known(row.ok_or_else(no_copy)?);
        match is_missing(&known.place) {
            false => Ok(known),
            // What is not there yet was not deleted.
            true if locked(&self.copies.at_work).contains(thread_id) => Err(at_work()),
            true => Err(copy_missing()),
        }
    }

    /// Keeps others away while files of a chat are written back that may have come out of its copy.
    pub(crate) fn hold_copy_of(&self, thread_id: &str) -> Result<Option<AtWork>, Refused> {
        match self.store.copy_of_chat(thread_id)? {
            Some(_) => self.copies.begin(thread_id).map(Some),
            None => Ok(None),
        }
    }

    /// How many files a removed copy has that are not in the project, as long as it can come back. The chat
    /// knows only its last copy.
    fn files_removed(&self, thread_id: &str) -> u32 {
        let row = self.store.copy_of_chat(thread_id).ok().flatten();
        let row = row.filter(|row| row.state == CopyState::Removed && can_come_back(row));
        row.map_or(0, |row| row.files)
    }

    /// Why Git could not compare the two sides.
    async fn cannot_compare(&self, place: &Place, why: No) -> Refused {
        match project_copy::is_project_there(place).await {
            Ok(()) => refused(why),
            Err(_) => Refused::new(
                "no_project",
                "The project is not where it was. Choose its folder again.",
            ),
        }
    }

    /// Whether the folder of the chat is free, for [`Beside::Ask`]. A chat that works there already has
    /// been asked.
    async fn ask_about_folder(&self, thread: &ChatThreadSummary) -> Result<(), Refused> {
        let Ok(folder) = self.thread_working_dir(thread) else {
            return Ok(());
        };
        let place = place_of(None, &folder);
        let working = self.folders.working(&place);
        let is_asked = locked(&self.copies.beside).contains(&thread.thread_id);
        if is_asked || working.contains(&thread.thread_id) || working.is_empty() {
            return Ok(());
        }
        let chats = working
            .iter()
            .filter_map(|id| self.store.get_thread(id).ok()?);
        let chats: Vec<serde_json::Value> = chats
            .map(|chat| {
                serde_json::json!({
                    "title": chat.title,
                    "waits_for_answer": self.agent_turns.asks_in(&chat.thread_id),
                    "thread_id": chat.thread_id,
                })
            })
            .collect();
        let fit = self.why_no_copy(thread).await;
        let words = "Another chat is working in this folder.";
        Err(
            Refused::new("folder_busy", words).saying(serde_json::json!({
                "chats": chats,
                "can_copy": fit.is_ok(),
                "why_not": fit.err().map(|why| why.words),
                "ends": self.left_running(&thread.thread_id),
                "removed_files": self.files_removed(&thread.thread_id),
            })),
        )
    }

    /// Everything that a message says about other chats in its folder, before anything is done for it.
    pub(crate) async fn settle_beside(
        &self,
        thread: &ChatThreadSummary,
        beside: Option<Beside>,
        only_looks: bool,
    ) -> Result<(), Refused> {
        if locked(&self.copies.at_work).contains(&thread.thread_id) {
            return Err(at_work());
        }
        if thread.copy.is_some() {
            self.copy_in_use(&thread.thread_id)?;
        }
        match beside {
            Some(Beside::Ask) if !only_looks && thread.computer.is_none() => {
                self.ask_about_folder(thread).await
            }
            Some(Beside::Together) => {
                locked(&self.copies.beside).insert(thread.thread_id.clone());
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Whether an answer begins only when no other chat works in the folder. Who is to be asked was asked
    /// when the message came, and the folder was free then: since that time the message may have waited
    /// for an answer or for an approval.
    pub(crate) fn comes_after_others(
        &self,
        thread: &ChatThreadSummary,
        beside: Option<Beside>,
    ) -> bool {
        match beside {
            Some(Beside::Wait) => true,
            Some(Beside::Ask) if thread.computer.is_none() => {
                !locked(&self.copies.beside).contains(&thread.thread_id)
            }
            _ => false,
        }
    }

    /// What a copy of the chat's project would be made from, or why there can be none.
    async fn why_no_copy(&self, thread: &ChatThreadSummary) -> Result<(Fit, PathBuf), Refused> {
        let no = |words: &str| Err(Refused::new("no_copy_here", words));
        if thread.copy.is_some() {
            return no("This chat works in a copy already.");
        }
        if thread.computer.is_some() {
            return no("Mirk can make copies only of projects on this computer.");
        }
        if cloud::is_cloud_chat(thread) || remote_sessions::is_claude(thread) {
            return no("This chat runs elsewhere.");
        }
        let folder = self.thread_working_dir(thread);
        let folder = folder.map_err(|err| Refused::new("no_folder", err.to_string()))?;
        let rooms = self.copy_rooms();
        if !self.places.holds(&rooms) {
            let rooms = rooms.display();
            return no(&format!(
                "Copies lie in {rooms}, and Mirk is not allowed to work there."
            ));
        }
        let fit = project_copy::fits(&folder, &rooms).await;
        Ok((fit.map_err(refused)?, folder))
    }

    /// From now on the chat works in a copy of its project. `words`: its first message, if it has none.
    async fn make_copy(&self, thread: &ChatThreadSummary, words: &str) -> Result<(), Refused> {
        let _at_work = self.copies.begin(&thread.thread_id)?;
        let (_hold, thread) = self.hold_idle_chat(thread).await?;
        // The same request a second time, or another window.
        if thread.copy.is_some() {
            return Ok(());
        }
        self.tidy_unfinished(&thread.thread_id).await?;
        let (fit, folder) = self.why_no_copy(&thread).await?;
        let title = match thread.title.as_str() {
            "New chat" | "Yeni Sohbet" => mirk_bridge::chat_title(words),
            title => title.to_string(),
        };
        let id = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
        let room = self.copy_rooms().join(&id);
        if room.exists() || trash_of(&room.to_string_lossy()).exists() {
            return Err(at_work());
        }
        let root = room.join(fit.root.file_name().unwrap_or("project".as_ref()));
        // Git names the folder in it with `/`.
        let work_dir: PathBuf = root.join(&fit.prefix).components().collect();
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let row = ProjectCopy {
            branch: project_copy::branch_for(&fit.root, &title, &id).await,
            thread_id: thread.thread_id.clone(),
            project: thread.folder.clone(),
            project_dir: thread.working_dir.clone().unwrap_or_else(|| text(&folder)),
            repo_root: text(&fit.root),
            work_dir: text(&work_dir),
            room: text(&room),
            root: text(&root),
            start_commit: fit.head.clone(),
            ground: Ground::default(),
            last: None,
            files: 0,
            is_brought: false,
            joins: 0,
            state: CopyState::Making,
            then: None,
            made_at: Utc::now().to_rfc3339(),
            removed_at: None,
            kept_until: None,
            id: id.clone(),
        };
        let branch = row.branch.clone();
        let known = self.known(row);
        if !self.store.begin_copy(&known.row)? {
            return Err(Refused::not_found("Thread not found"));
        }
        let made = match std::fs::create_dir_all(&room) {
            Ok(()) => project_copy::make(&fit, &known.place, &branch).await,
            Err(err) => Err(No::Git(err.to_string())),
        };
        // What somebody wrote into its session in a terminal until now.
        self.sync_before_turn(&thread).await;
        let sessions = self.live_sessions(&thread.thread_id);
        let entered = match made {
            Ok(ground) => {
                let entered = self.store.enter_copy(&id, Some(&ground));
                entered.map_err(Refused::from)
            }
            Err(why) => Err(Refused::new("no_copy_here", why.to_string())),
        };
        match entered {
            Ok(true) => {}
            entered => {
                self.unmake_copy(&known).await;
                entered?;
                return Err(Refused::not_found("Thread not found"));
            }
        }
        self.tell_moved(&thread, sessions);
        Ok(())
    }

    /// One that broke off and could not be removed then is in the way of a new one.
    async fn tidy_unfinished(&self, thread_id: &str) -> Result<(), Refused> {
        let unfinished = || -> Result<Option<ProjectCopy>> {
            let row = self.store.copy_of_chat(thread_id)?;
            let is_open = |state| matches!(state, CopyState::Making | CopyState::Removing);
            Ok(row.filter(|row| is_open(row.state)))
        };
        let Some(row) = unfinished()? else {
            return Ok(());
        };
        if row.state == CopyState::Making {
            self.unmake_copy(&self.known(row)).await;
        }
        match unfinished()? {
            None => Ok(()),
            Some(_) => Err(Refused::new(
                "unfinished_copy",
                "An unfinished copy could not be removed yet. Close programs that use its folder, and \
                 try again.",
            )),
        }
    }

    /// Removes what there is of a copy that was not finished. What stays is tried again at the next start.
    async fn unmake_copy(&self, known: &Known) {
        let room = Path::new(&known.row.room);
        match project_copy::unmake(&known.place, room, &known.row.branch).await {
            Ok(()) => {
                let _ = std::fs::remove_dir_all(&known.place.scratch);
                if let Err(err) = self.store.forget_copy(&known.row.id) {
                    warn!("Forgetting an unfinished copy failed: {err:#}");
                }
            }
            Err(why) => warn!("Removing an unfinished copy failed: {why}"),
        }
    }

    /// The copy, as long as nobody else works there. What this chat itself left running is ended.
    async fn hold_copy(&self, thread_id: &str, known: &Known) -> Result<Hold, Refused> {
        let place = place_of(None, &known.place.copy);
        let until = tokio::time::Instant::now() + LEAVES_IN;
        loop {
            let has_agent = self.has_other_agent_in(&place, thread_id)?;
            let words = match self.folders.files(&place, thread_id) {
                Ok(hold) if !has_agent => return Ok(hold),
                Ok(_) => "An agent of another chat is still working in this copy.",
                Err(chats) if chats.iter().all(|chat| chat == thread_id) => {
                    "Wait until this chat has finished its answer."
                }
                Err(_) => "Another chat is working in this copy. Try again when it has finished.",
            };
            if tokio::time::Instant::now() > until || words.starts_with("Another") {
                return Err(Refused::new("busy", words));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Both folders, as long as nobody works there. `thread` may be at work in neither.
    fn hold_both(&self, thread: &ChatThreadSummary, known: &Known) -> Result<[Hold; 2], Refused> {
        let id = &thread.thread_id;
        let hold = |folder: &Path| -> Result<Hold, Refused> {
            let place = place_of(None, folder);
            let has_agent = self.has_agent_in(&place, id)?;
            match self.folders.files(&place, id) {
                Ok(hold) if !has_agent => Ok(hold),
                Err(chats) if chats.contains(id) => Err(Refused::new(
                    "busy",
                    "Wait until this chat has finished its answer.",
                )),
                _ if folder == known.place.copy => Err(Refused::new(
                    "busy",
                    "An agent is still working in this copy.",
                )),
                _ => Err(Refused::new(
                    "busy",
                    "Another chat is working in the project. Try again when it has finished.",
                )),
            }
        };
        Ok([hold(&known.place.copy)?, hold(&known.place.project)?])
    }

    /// What the person agreed to, if it is still the same.
    async fn agreed_plan(&self, known: &Known, stamp: &str) -> Result<Plan, Refused> {
        let (settled, plan) = tokio::join!(
            project_copy::is_settled(&known.place),
            project_copy::plan(&known.place, &known.row.ground),
        );
        let plan = match settled.and(plan) {
            Ok(plan) => plan,
            Err(why) => return Err(self.cannot_compare(&known.place, why).await),
        };
        if plan.stamp() != stamp {
            let words = "Files changed in the meantime. This is the new list.";
            let shown = serde_json::json!({ "plan": known.plan(&plan) });
            return Err(Refused::new("plan_changed", words).saying(shown));
        }
        Ok(plan)
    }

    /// Writes files on one side of the copy, with an entry in the chat that can be undone.
    async fn write_for_copy(
        &self,
        thread: &ChatThreadSummary,
        known: &Known,
        aim: Aim,
        ready: project_copy::Ready,
    ) -> Result<Done, Refused> {
        let left = ready.left.into_iter();
        let left: Vec<_> = left.map(|(path, why)| (known.shown(&path), why)).collect();
        if ready.swaps.is_empty() {
            let why = left.first();
            let why = why.map(|(name, why)| format!("{name}: {}", why.words()));
            let words = format!("No file was changed. {}", why.unwrap_or_default());
            return Err(Refused::new("failed", words));
        }
        let (folder, root) = match aim {
            Aim::Bring => (&known.row.project_dir, &known.place.project),
            _ => (&known.row.work_dir, &known.place.copy),
        };
        let names = ready.swaps.iter().map(|swap| known.shown(&swap.path));
        let writing = Writing {
            thread: thread.clone(),
            folder: folder.replace('\\', "/"),
            root: root.clone(),
            since: SystemTime::now(),
            note: FilesNote {
                aim,
                planned: (ready.swaps.len() + left.len()) as u32,
                copy: Some(CopyThen {
                    id: known.row.id.clone(),
                    ground: known.row.ground.clone(),
                }),
                left,
                ..FilesNote::default()
            },
            undoes: None,
            grounds: Vec::new(),
            names: names.collect(),
            swaps: ready.swaps,
            stay: Vec::new(),
            knows_all: false,
        };
        let state = self.clone();
        let done = tokio::task::spawn_blocking(move || state.write_files(writing)).await;
        done.map_err(anyhow::Error::from)?
    }

    /// The work of the chat comes into the project.
    async fn add_to_project(
        &self,
        thread: &ChatThreadSummary,
        stamp: &str,
    ) -> Result<Done, Refused> {
        // While something is at work, a missing folder would count as one that is coming.
        self.copy_in_use(&thread.thread_id)?;
        let _at_work = self.copies.begin(&thread.thread_id)?;
        let known = self.copy_in_use(&thread.thread_id)?;
        // Until it is noted what both sides have in common: an undo would count with what was before.
        let _holds = self.hold_both(thread, &known)?;
        let plan = self.agreed_plan(&known, stamp).await?;
        if !plan.both_versions.is_empty() {
            let names = list_of(&known.all_shown(&plan.both_versions));
            let words = format!("These files still have both versions of some lines: {names}.");
            return Err(Refused::new("both_versions", words));
        }
        if !plan.conflicts.is_empty() {
            return Err(Refused::new(
                "conflicts",
                "Some lines were changed in the project and in the copy.",
            ));
        }
        let ready = project_copy::to_bring(&known.place, &plan).await;
        let ready = ready.map_err(refused)?;
        let done = self
            .write_for_copy(thread, &known, Aim::Bring, ready)
            .await?;
        // From the top again: the chat names files as it sees them.
        let written: HashSet<&str> = done.written.iter().map(String::as_str).collect();
        let paths = plan.files.iter().map(|file| file.path.clone());
        let paths: Vec<String> = paths
            .filter(|path| written.contains(known.shown(path).as_str()))
            .collect();
        let ground = &known.row.ground;
        let ground = project_copy::ground_after(&known.place, ground, &plan, &paths).await;
        // Nothing is lost when this fails: both sides have the same then, which is no change.
        let _ = self.move_ground(&known, ground, Some(true)).await;
        let rest = plan.count().saturating_sub(paths.len());
        self.note_copy(&known, &plan.copy.commit, rest).await;
        self.tell_chats_changed();
        Ok(done)
    }

    /// Returns whether it is noted.
    async fn move_ground(
        &self,
        known: &Known,
        ground: Result<Ground, No>,
        is_brought: Option<bool>,
    ) -> bool {
        let moved = match ground {
            Ok(ground) => {
                let kept = project_copy::keep_ground(&known.place, &ground).await;
                let kept = kept.map_err(|why| anyhow::anyhow!("{why}"));
                kept.and_then(|()| {
                    self.store
                        .set_copy_ground(&known.row.id, &ground, is_brought)
                })
            }
            Err(why) => Err(anyhow::anyhow!("{why}")),
        };
        if let Err(err) = &moved {
            warn!("Noting what a copy and its project have in common failed: {err:#}");
        }
        moved.is_ok()
    }

    async fn note_copy(&self, known: &Known, last: &str, files: usize) {
        if let Err(why) = project_copy::keep(&known.place, "last", last).await {
            return warn!("Keeping the files of a copy failed: {why}");
        }
        match self.store.note_copy(&known.row.id, last, files) {
            Ok(true) => self.tell_chats_changed(),
            Ok(false) => {}
            Err(err) => warn!("Noting the files of a copy failed: {err:#}"),
        }
    }

    /// The project as it is now comes into the copy, with both versions of lines that both changed. The
    /// answer is the message that asks the chat to make one of them.
    async fn join(&self, thread: &ChatThreadSummary, stamp: &str) -> Result<String, Refused> {
        self.copy_in_use(&thread.thread_id)?;
        let _at_work = self.copies.begin(&thread.thread_id)?;
        let known = self.copy_in_use(&thread.thread_id)?;
        let _holds = self.hold_both(thread, &known)?;
        let plan = self.agreed_plan(&known, stamp).await?;
        let ready = project_copy::to_take_in(&known.place, &plan).await;
        let mut ready = ready.map_err(refused)?;
        // The chat's own version stays within reach.
        let mine = format!("mine/{}", self.store.count_copy_join(&known.row.id)?);
        let kept = project_copy::keep(&known.place, &mine, &plan.copy.commit).await;
        kept.map_err(refused)?;
        let not_ready: Vec<String> = ready.left.iter().map(|(path, _)| path.clone()).collect();
        // These tell what to do in the project, and there it is done already.
        let is_for_project = |why: &Why| matches!(why, Why::Rights | Why::Hidden);
        ready.left.retain(|(_, why)| !is_for_project(why));
        let all: Vec<String> = ready.swaps.iter().map(|swap| swap.path.clone()).collect();
        let done = self
            .write_for_copy(thread, &known, Aim::Join, ready)
            .await?;
        let written: HashSet<&str> = done.written.iter().map(String::as_str).collect();
        let not_done = all
            .into_iter()
            .filter(|path| !written.contains(known.shown(path).as_str()));
        let not_done: Vec<String> = not_done.chain(not_ready).collect();
        let ground = &known.row.ground;
        let ground = project_copy::ground_joined(&known.place, ground, &plan.project, &not_done);
        let _ = self.move_ground(&known, ground.await, None).await;

        let conflicts = plan.conflicts.iter();
        let conflicts = conflicts.filter(|(path, _)| !not_done.contains(path));
        let (whole, in_text): (Vec<_>, Vec<_>) = conflicts.partition(|(_, is_whole)| *is_whole);
        let whole: Vec<&str> = whole.into_iter().map(|(path, _)| path.as_str()).collect();
        let had = project_copy::had(&known.place, &plan, &whole).await;
        let had = had.unwrap_or_default();
        let (had, gone): (Vec<&str>, Vec<&str>) =
            whole.iter().copied().partition(|path| had.contains(*path));
        let names = |paths: &[&str]| -> Vec<String> {
            paths.iter().map(|path| known.shown(path)).collect()
        };
        let in_text: Vec<&str> = in_text.into_iter().map(|(path, _)| path.as_str()).collect();
        let mut words =
            "The project has changed since this copy was made, and its files as they are \
                         now are in this copy."
                .to_string();
        let [begin, end] = project_copy::MARKS;
        if !in_text.is_empty() {
            words.push_str(&format!(
                " In these files both sides changed the same lines: {}. Both versions are there, \
                 between \"{begin}\" and \"{end}\". Join them so that both changes work, and remove the \
                 marks.",
                list_of(&names(&in_text))
            ));
        }
        if !whole.is_empty() {
            words.push_str(&format!(
                " These files could not be joined and are as in the project now: {}.",
                list_of(&names(&whole)),
            ));
        }
        if let Some(path) = had.first() {
            words.push_str(&format!(
                " Your version is in Git, for example `git show refs/mirk/copies/{}/{mine}:{path}`. If \
                 your change is still needed, make it again.",
                known.row.id,
            ));
        }
        if !gone.is_empty() {
            words.push_str(&format!(
                " You had deleted or moved: {}. If that is still right, take over what was changed there \
                 and delete them again.",
                list_of(&names(&gone)),
            ));
        }
        self.tell_chats_changed();
        Ok(words)
    }

    /// What a copy and the project have in common is what it was then, for these files. Without this they
    /// would count as being in the project, and go with the copy. Returns whether it is noted.
    pub(crate) async fn ground_goes_back(&self, then: &CopyThen, names: &[String]) -> bool {
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let row = match self.store.project_copy(&then.id) {
                Ok(row) => row.filter(|row| row.state != CopyState::Gone),
                Err(_) => continue,
            };
            let Some(row) = row else {
                return true;
            };
            let known = self.known(row);
            let inside =
                |name: &String| mirk_core::restore::inside(&known.prefix, name, cfg!(windows));
            let paths: Vec<String> = names.iter().filter_map(inside).collect();
            let ground = &known.row.ground;
            let ground = project_copy::ground_back(&known.place, ground, &then.ground, &paths);
            let ground = ground.await;
            if ground.is_err() {
                let has = project_copy::has_commit(&known.place, &then.ground.base).await;
                // There is nothing left that could be noted.
                if has == Ok(false) {
                    return true;
                }
            }
            let count = match &ground {
                Ok(ground) => self.count_without_copy(&known, ground).await,
                Err(_) => None,
            };
            if self.move_ground(&known, ground, None).await {
                if let Some(count) = count {
                    let days = match count {
                        0 => KEPT_DAYS_WITHOUT_LOSS,
                        _ => KEPT_DAYS,
                    };
                    let until = Utc::now() + chrono::Duration::days(days);
                    if let Err(err) = self.store.count_again(&known.row.id, count, until) {
                        warn!("Noting the files of a copy failed: {err:#}");
                    }
                    self.tell_chats_changed();
                }
                return true;
            }
        }
        false
    }

    /// How many files of a copy are not in the project with this ground, when its folder is not where the
    /// chat works: nobody looks at it there.
    async fn count_without_copy(&self, known: &Known, ground: &Ground) -> Option<usize> {
        let is_away = known.row.state == CopyState::Removed || is_missing(&known.place);
        let last = known.row.last.as_ref().filter(|_| is_away)?;
        let (before, now) = tokio::join!(
            project_copy::count_in(&known.place, &known.row.ground, last),
            project_copy::count_in(&known.place, ground, last),
        );
        // What Git does not see counts as well.
        let others = (known.row.files as usize).saturating_sub(before.ok()?);
        Some(now.ok()? + others)
    }

    /// Looks at the copy again and notes what it has.
    pub(crate) async fn look_at_copy(&self, thread_id: &str) -> Result<LookedAt, Refused> {
        let known = self.copy_in_use(thread_id)?;
        let plan = match project_copy::plan(&known.place, &known.row.ground).await {
            Ok(plan) => plan,
            Err(why) => return Err(self.cannot_compare(&known.place, why).await),
        };
        // Whoever does something with the copy at this moment notes the number.
        if !locked(&self.copies.at_work).contains(thread_id) {
            self.note_copy(&known, &plan.copy.commit, plan.count())
                .await;
        }
        Ok(LookedAt { known, plan })
    }

    /// Second: the files of the copy, as a commit. Without it Mirk could not compare anything, for example
    /// because the project is gone.
    async fn what_goes(&self, known: &Known) -> (Losing, Option<String>) {
        let (plan, here) = tokio::join!(
            project_copy::plan(&known.place, &known.row.ground),
            project_copy::only_here(&known.place),
        );
        let ends = self.left_running(&known.row.thread_id);
        let (plan, here) = match plan.and_then(|plan| Ok((plan, here?))) {
            Ok(both) => both,
            Err(why) => {
                let losing = Losing {
                    ends,
                    unknown: Some(why.to_string()),
                    ..Losing::default()
                };
                return (losing, None);
            }
        };
        let shown = known.plan(&plan);
        let conflicts = shown.conflicts.into_iter().map(|file| file.path);
        let files = shown.files.into_iter().map(|file| file.path);
        let mut only_here = known.all_shown(&here);
        only_here.extend(shown.left_out);
        let losing = Losing {
            files: files.chain(conflicts).collect(),
            only_here,
            respelled: shown.respelled,
            ends,
            ..Losing::default()
        };
        (losing, Some(plan.copy.commit))
    }

    /// The chat works in the project again. The copy lies in the trash for a while. `sure`: also when
    /// something is only in there.
    async fn remove_copy(&self, thread: &ChatThreadSummary, sure: bool) -> Result<(), Refused> {
        let _at_work = self.copies.begin(&thread.thread_id)?;
        let (_hold, thread) = self.hold_idle_chat(thread).await?;
        self.remove_copy_of_held(thread, sure, false).await
    }

    /// `with_chat`: the chat is deleted, and what it left running ends in any case.
    async fn remove_copy_of_held(
        &self,
        thread: ChatThreadSummary,
        sure: bool,
        with_chat: bool,
    ) -> Result<(), Refused> {
        let row = self.store.copy_of_chat(&thread.thread_id)?;
        let row = row.filter(|row| row.state == CopyState::Ready);
        let known = self.known(row.ok_or_else(no_copy)?);
        project_copy::remove_half_made(&known.place).await;
        if is_missing(&known.place) {
            self.sync_before_turn(&thread).await;
            let sessions = self.live_sessions(&thread.thread_id);
            // Its files from the last answer are in Git.
            let until = Utc::now() + chrono::Duration::days(KEPT_DAYS);
            self.store.leave_copy(&known.row.id, None, until)?;
            self.tell_moved(&thread, sessions);
            return Ok(());
        }
        let _nobody_else = self.hold_copy(&thread.thread_id, &known).await?;
        let (losing, last) = self.what_goes(&known).await;
        if !sure && !losing.is_nothing() {
            return Err(losing.refuses("Some files are only in this copy."));
        }
        if !sure && !with_chat && !losing.ends.is_empty() {
            return Err(losing.refuses("Something that this chat left running ends with the copy."));
        }
        if let Some(last) = &last {
            // What only the copy has goes as well, until it is put back.
            let count = losing.files.len() + losing.only_here.len();
            self.note_copy(&known, last, count).await;
        }
        // What somebody wrote into its session in a terminal until now.
        self.sync_before_turn(&thread).await;
        let sessions = self.live_sessions(&thread.thread_id);
        self.end_left_running(&thread.thread_id).await;
        self.terminals.kill_active(&thread.thread_id);
        let days = match losing.is_nothing() {
            true => KEPT_DAYS_WITHOUT_LOSS,
            false => KEPT_DAYS,
        };
        self.store
            .set_copy_state(&known.row.id, CopyState::Removing)?;
        let (room, trash) = (PathBuf::from(&known.row.room), trash_of(&known.row.room));
        let moved = tokio::task::spawn_blocking(move || project_copy::rename_room(&room, &trash));
        if let Err(err) = moved.await.map_err(anyhow::Error::from)? {
            warn!("Moving a copy away failed: {err}");
            self.store.set_copy_state(&known.row.id, CopyState::Ready)?;
            return Err(Refused::new(
                "in_use",
                "Another program still uses the folder of this copy. Close editors and terminals that \
                 are open there, then try again. Nothing was removed.",
            ));
        }
        self.copy_is_away(known.row, days).await?;
        self.tell_moved(&thread, sessions);
        Ok(())
    }

    /// The folder lies in the trash. Git and the chat learn it.
    async fn copy_is_away(&self, row: ProjectCopy, days: i64) -> Result<()> {
        let known = self.known(ProjectCopy {
            state: CopyState::Removed,
            ..row
        });
        let row = &known.row;
        let free = async {
            project_copy::find_again(&known.place).await?;
            project_copy::free_branches(&known.place, &row.branch, &row.start_commit).await
        };
        let then = free.await;
        let then = then.inspect_err(|why| warn!("Letting the branch of a copy go failed: {why}"));
        let until = Utc::now() + chrono::Duration::days(days);
        self.store.leave_copy(&row.id, then.ok().as_ref(), until)
    }

    /// The chat works in another folder now. `sessions`: those of its tools until then.
    fn tell_moved(&self, thread: &ChatThreadSummary, sessions: Vec<String>) {
        for session in sessions {
            agents::let_go(&session);
        }
        self.nobody_works_outside(thread);
        self.tell_chat_changed(thread);
        self.tell_chats_changed();
    }

    /// A removed copy comes back, or one whose folder somebody deleted.
    async fn put_copy_back(&self, thread: &ChatThreadSummary) -> Result<(), Refused> {
        let _at_work = self.copies.begin(&thread.thread_id)?;
        let (_hold, thread) = self.hold_idle_chat(thread).await?;
        let row = self.store.copy_of_chat(&thread.thread_id)?;
        let row = row.ok_or_else(|| Refused::not_found("The copy is gone."))?;
        if !matches!(row.state, CopyState::Removed | CopyState::Ready) {
            return Err(at_work());
        }
        let place = self.laid_out(&row);
        project_copy::remove_half_made(&place).await;
        if project_copy::is_half_made(&place) {
            return Err(Refused::new(
                "in_use",
                "Another program still uses the folder of this copy. Close editors and terminals that \
                 are open there, then try again.",
            ));
        }
        let is_laid_out = project_copy::is_laid_out(&place.copy);
        if row.state == CopyState::Ready && is_laid_out {
            return Ok(());
        }
        let then = row.then.clone();
        let (room, trash) = (PathBuf::from(&row.room), trash_of(&row.room));
        let is_in_trash = is_in_trash(&row);
        let known = self.known(ProjectCopy {
            state: CopyState::Ready,
            ..row
        });
        let (row, place) = (&known.row, &known.place);
        if project_copy::is_project_there(place).await.is_err() {
            return Err(Refused::new(
                "no_project",
                "The project of this copy is not where it was. Choose its folder again, then put the \
                 copy back.",
            ));
        }
        if is_laid_out || is_in_trash {
            // It may have been moved already when Mirk ended.
            if !is_laid_out {
                let _ = std::fs::remove_dir(&place.copy);
                make_way(&room)?;
                let (from, to) = (trash.clone(), room.clone());
                let moved =
                    tokio::task::spawn_blocking(move || project_copy::rename_room(&from, &to));
                let moved = moved.await.map_err(anyhow::Error::from)?;
                moved.map_err(|err| refused(No::Git(err.to_string())))?;
            }
            let known_again = async {
                project_copy::find_again(place).await?;
                match &then {
                    Some((Some(branch), head)) => {
                        project_copy::take_branch(place, branch, head).await
                    }
                    _ => Ok(()),
                }
            };
            if let Err(why) = known_again.await {
                // It can come back later only from where it was.
                let is_back = is_laid_out || project_copy::rename_room(&room, &trash).is_ok();
                if !is_back {
                    warn!("Moving a copy back into the trash failed");
                }
                return Err(refused(why));
            }
        } else {
            make_way(&place.copy)?;
            let last = row.last.as_ref();
            let last = last.ok_or_else(|| Refused::not_found("The copy is gone."))?;
            let head = then.map_or_else(|| row.start_commit.clone(), |(_, head)| head);
            let made = project_copy::make_again(place, &row.branch, &head, last).await;
            made.map_err(refused)?;
        }
        self.sync_before_turn(&thread).await;
        let sessions = self.live_sessions(&thread.thread_id);
        if !self.store.enter_copy(&row.id, None)? {
            return Err(Refused::not_found("Thread not found"));
        }
        self.tell_moved(&thread, sessions);
        Ok(())
    }

    /// Before a chat is deleted, as long as everything in it still goes on. An error: something would be
    /// lost.
    pub(crate) async fn may_lose_copy(&self, thread: &ChatThreadSummary) -> Result<(), Refused> {
        let known = match self.copy_in_use(&thread.thread_id) {
            Ok(known) => known,
            Err(why) if why.code == "copy_missing" => return self.may_lose_missing(thread),
            Err(why) if why.code == "no_copy" => return self.may_lose_removed(thread),
            Err(why) => return Err(why),
        };
        let (losing, _) = self.what_goes(&known).await;
        match losing.is_nothing() {
            true => Ok(()),
            false => Err(losing.refuses("Some files are only in the copy of this chat.")),
        }
    }

    /// The same when somebody deleted the folder: then only Mirk has the files.
    fn may_lose_missing(&self, thread: &ChatThreadSummary) -> Result<(), Refused> {
        let row = self.store.copy_of_chat(&thread.thread_id)?;
        let count = row.filter(can_come_back).map_or(0, |row| row.files);
        goes_with_chat(
            "The folder of this copy is gone, but Mirk still has its files.",
            count,
        )
    }

    /// The same when the copy was removed and can still be put back.
    fn may_lose_removed(&self, thread: &ChatThreadSummary) -> Result<(), Refused> {
        let count = self.files_removed(&thread.thread_id);
        goes_with_chat(
            "The copy of this chat was removed, but Mirk still has it.",
            count,
        )
    }

    /// Before many chats are deleted at once. Those stay in which something is only in the copy, or
    /// somebody still works there: for a single one Mirk asks. The copies of the others are removed.
    pub(crate) async fn keep_work_in_copies(&self, chats: &[(String, String)]) -> HashSet<String> {
        let mut keep = HashSet::new();
        for (id, _) in chats {
            let Some(thread) = self.store.get_thread(id).ok().flatten() else {
                continue;
            };
            if self.may_lose_copy(&thread).await.is_err() {
                keep.insert(id.clone());
                continue;
            }
            if thread.copy.is_none() {
                continue;
            }
            let stopped = self.stop_for_good(&thread);
            if let Err(why) = self.remove_copy_with_chat(&thread, false).await {
                debug!("A chat stays because of its copy: {}", why.words);
                self.give_up(&thread, &stopped);
                keep.insert(id.clone());
            }
        }
        keep
    }

    /// Somebody chose the folder of a project. Copies whose repository is no longer where it was go along
    /// when it is this one, whatever its name is now.
    pub(crate) async fn copies_follow(&self, dir: &str) {
        let rows = self.store.project_copies().unwrap_or_default();
        let gone = rows.into_iter().filter(|row| {
            let is_open = matches!(row.state, CopyState::Ready | CopyState::Removed);
            is_open && !project_copy::is_laid_out(Path::new(&row.repo_root))
        });
        for row in gone {
            let Some(root) = project_copy::root_with(Path::new(dir), &row.id).await else {
                continue;
            };
            let Ok(_at_work) = self.copies.begin(&row.thread_id) else {
                continue;
            };
            // The chat may have worked in a folder of the project.
            let project_dir = root.join(&self.known(row.clone()).prefix);
            let project_dir = project_dir.to_string_lossy();
            let project_dir = project_dir.trim_end_matches(['/', '\\']);
            let project_dir = match cfg!(windows) {
                true => project_dir.replace('/', "\\"),
                false => project_dir.to_string(),
            };
            let repo_root = root.to_string_lossy().into_owned();
            if let Err(err) = self.store.move_copy(&row.id, &project_dir, &repo_root) {
                warn!("Noting where the project of a copy is failed: {err:#}");
                continue;
            }
            let known = self.known(ProjectCopy {
                project_dir,
                repo_root,
                ..row
            });
            if project_copy::is_laid_out(&known.place.copy) {
                if let Err(why) = project_copy::find_again(&known.place).await {
                    warn!("Telling Git where a copy is failed: {why}");
                }
            }
        }
    }

    /// Before a chat is deleted, when its answer was stopped. `sure`: the person knows what goes with it.
    /// Otherwise this looks once more, because the agent went on writing until it was stopped.
    pub(crate) async fn remove_copy_with_chat(
        &self,
        thread: &ChatThreadSummary,
        sure: bool,
    ) -> Result<(), Refused> {
        if thread.copy.is_none() {
            return Ok(());
        }
        let _at_work = self.copies.begin(&thread.thread_id)?;
        let (_hold, free) = self.hold_chat(thread).await;
        free?;
        self.remove_copy_of_held(thread.clone(), sure, true).await
    }

    /// Looks after the copy of a chat when an answer in it has ended, in whatever way.
    pub(crate) async fn watch_copy(
        &self,
        thread: &ChatThreadSummary,
        task_id: &str,
    ) -> Option<Watch> {
        thread.copy.as_ref()?;
        let known = self.copy_in_use(&thread.thread_id).ok()?;
        let stashes = project_copy::stashes(&known.place.copy).await;
        Some(Watch {
            state: self.clone(),
            thread_id: thread.thread_id.clone(),
            task_id: task_id.to_string(),
            stashes: stashes.unwrap_or_default(),
        })
    }

    /// What was begun with a copy when Mirk ended is finished or taken back, and what was kept long enough
    /// goes. Folders that no row knows stay: another Mirk may have made them.
    pub(crate) async fn tidy_copies(&self) -> Result<()> {
        for row in self.store.project_copies()? {
            let Ok(_at_work) = self.copies.begin(&row.thread_id) else {
                continue;
            };
            // While the ones before it were tidied, somebody may have put this one back.
            let Some(row) = self.store.project_copy(&row.id)? else {
                continue;
            };
            let chat = self.store.get_thread(&row.thread_id)?;
            let room = PathBuf::from(&row.room);
            let place = self.laid_out(&row);
            project_copy::remove_half_made(&place).await;
            if project_copy::is_half_made(&place) {
                continue;
            }
            let is_laid_out = project_copy::is_laid_out(&place.copy);
            let is_old = || {
                let until = row.kept_until.as_deref().and_then(utc_time);
                until.is_none_or(|until| until < Utc::now())
            };
            match row.state {
                CopyState::Making => self.unmake_copy(&self.known(row)).await,
                CopyState::Removing if is_laid_out => {
                    self.store.set_copy_state(&row.id, CopyState::Ready)?;
                }
                CopyState::Removing => self.copy_is_away(row, KEPT_DAYS).await?,
                CopyState::Ready if chat.is_none() && is_laid_out => {
                    let trash = trash_of(&row.room);
                    if project_copy::rename_room(&room, &trash).is_ok() {
                        self.copy_is_away(row, KEPT_DAYS).await?;
                    }
                }
                CopyState::Ready if chat.is_none() => {
                    let until = Utc::now() + chrono::Duration::days(KEPT_DAYS);
                    self.store.leave_copy(&row.id, None, until)?;
                }
                // Mirk ended while it was put back.
                CopyState::Removed if is_laid_out && !trash_of(&row.room).is_dir() => {
                    if project_copy::rename_room(&room, &trash_of(&row.room)).is_ok() {
                        let known = self.known(row);
                        if let Err(why) = project_copy::find_again(&known.place).await {
                            warn!("Telling Git where a removed copy is failed: {why}");
                        }
                    }
                }
                CopyState::Removed if is_old() => {
                    let trash = trash_of(&row.room);
                    let was_missing = !is_laid_out && row.then.is_none();
                    let known = self.known(row);
                    match project_copy::delete(&known.place, &trash).await {
                        Ok(()) => {
                            if was_missing {
                                let (branch, start) = (&known.row.branch, &known.row.start_commit);
                                project_copy::forget_missing(&place, branch, start).await;
                            }
                            let _ = std::fs::remove_dir_all(&known.place.scratch);
                            self.store.set_copy_state(&known.row.id, CopyState::Gone)?;
                        }
                        Err(why) => warn!("Deleting an old copy failed: {why}"),
                    }
                }
                CopyState::Ready | CopyState::Removed | CopyState::Gone => {}
            }
        }
        Ok(())
    }

    /// A tool that begins a session here has to know where it is. It is told with the whole chat, which
    /// names files of another folder.
    pub(crate) fn words_about_copy(&self, thread: &ChatThreadSummary) -> Option<String> {
        let row = self.store.copy_of_chat(&thread.thread_id).ok()??;
        Some(match row.state {
            CopyState::Ready => format!(
                "[Mirk: this chat works in a copy of the project, in {}, on the branch {}. The project \
                 itself is in {}: do not change files there, also when earlier messages name it. Files \
                 that Git ignores, such as node_modules, may be missing here; install them again if you \
                 need them. Do not bring your work into the project yourself, the user does that with a \
                 button. Git stashes and branches are shared with the project, so leave those of the user \
                 alone.]\n",
                row.work_dir, row.branch, row.project_dir
            ),
            CopyState::Removed => format!(
                "[Mirk: this chat works in the project itself again, in {}. Its copy in {} is gone.]\n",
                row.project_dir, row.work_dir
            ),
            _ => return None,
        })
    }
}

/// Whether the chat cannot work there. What was not laid out to its end does not count either.
fn is_missing(place: &Place) -> bool {
    !project_copy::is_laid_out(&place.copy) || project_copy::is_half_made(place)
}

fn is_in_trash(row: &ProjectCopy) -> bool {
    let name = Path::new(&row.root).file_name().unwrap_or_default();
    project_copy::is_laid_out(&trash_of(&row.room).join(name))
}

/// Whether Mirk has the files of a copy that is not where the chat works.
fn can_come_back(row: &ProjectCopy) -> bool {
    row.last.is_some() || is_in_trash(row)
}

/// `what`: why only Mirk has the files of a copy, `count` of which are not in the project. They go with the
/// chat.
fn goes_with_chat(what: &str, count: u32) -> Result<(), Refused> {
    let words = match count {
        0 => return Ok(()),
        1 => format!("{what} One of them is not in the project."),
        _ => format!("{what} {count} files of it are not in the project."),
    };
    let losing = Losing {
        gone: Some(words.clone()),
        ..Losing::default()
    };
    let losing = serde_json::json!({ "losing": losing });
    Err(Refused::new("would_lose", words).saying(losing))
}

/// Only an empty folder goes. An editor that saves a file of a removed copy makes the folder again.
fn make_way(folder: &Path) -> Result<(), Refused> {
    let _ = std::fs::remove_dir(folder);
    match std::fs::symlink_metadata(folder) {
        Err(_) => Ok(()),
        Ok(_) => Err(Refused::new(
            "in_the_way",
            format!(
                "Another folder is where this copy belongs. Move it somewhere else, then try again: {}",
                folder.display()
            ),
        )),
    }
}

fn copy_missing() -> Refused {
    Refused::new(
        "copy_missing",
        "The folder of this copy is gone. Mirk has its files from the last answer.",
    )
}

/// See [`AppState::watch_copy`].
pub(crate) struct Watch {
    state: AppState,
    thread_id: String,
    task_id: String,
    stashes: Vec<(String, String)>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (state, thread_id) = (self.state.clone(), std::mem::take(&mut self.thread_id));
        let (task_id, stashes) = (
            std::mem::take(&mut self.task_id),
            std::mem::take(&mut self.stashes),
        );
        drop(runtime.spawn(async move {
            // `git stash pop` after a `git stash` that had nothing to put away takes one of the person's.
            let used = state.store.task_ran(&thread_id, &task_id, "stash");
            if !stashes.is_empty() && used.unwrap_or(false) {
                if let Ok(known) = state.copy_in_use(&thread_id) {
                    match project_copy::keep_stashes(&known.place.copy, &stashes).await {
                        Ok(0) => {}
                        Ok(count) => info!("Put {count} stash entries back that an answer took"),
                        Err(why) => warn!("Putting stash entries back failed: {why}"),
                    }
                }
            }
            if let Err(why) = state.look_at_copy(&thread_id).await {
                debug!("Looking at a copy after an answer failed: {}", why.words);
            }
        }));
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP

/// The copy of the chat as it is now.
pub(crate) async fn shown_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let (mut both_versions, mut respelled, mut unknown) = (Vec::new(), Vec::new(), None);
    if thread.copy.is_some() {
        match state.look_at_copy(&thread_id).await {
            Ok(LookedAt { known, plan }) => {
                both_versions = known.all_shown(&plan.both_versions);
                respelled = known.all_shown(&plan.copy.respelled);
            }
            Err(why) if matches!(why.code, "copy_missing" | "copy_at_work" | "no_copy") => {}
            Err(why) => unknown = Some(why.words),
        }
    }
    let row = state.store.copy_of_chat(&thread_id)?;
    let why_not = match &row {
        Some(row) if row.state == CopyState::Ready => None,
        _ => state.why_no_copy(&thread).await.err(),
    };
    let copy = row.map(|row| Shown {
        can_come_back: can_come_back(&row),
        is_missing: row.state == CopyState::Ready && is_missing(&state.laid_out(&row)),
        id: row.id,
        state: row.state,
        branch: row.branch,
        work_dir: row.work_dir,
        files: row.files,
        is_brought: row.is_brought,
        both_versions,
        respelled,
        unknown,
        kept_until: row.kept_until,
    });
    Ok(Json(serde_json::json!({
        "copy": copy,
        "can_copy": why_not.is_none(),
        "why_not": why_not.map(|why| why.words),
        // What the chat has left running ends when it moves.
        "ends": state.left_running(&thread_id),
    })))
}

#[derive(Default, Deserialize)]
pub(crate) struct MakeBody {
    /// The message that waits for it. The branch is named after it.
    #[serde(default)]
    words: String,
}

/// Runs to its end, also when the page is closed.
async fn to_the_end<T: Send + 'static>(
    run: impl std::future::Future<Output = Result<T, Refused>> + Send + 'static,
) -> Result<T, Refused> {
    tokio::spawn(run).await.map_err(anyhow::Error::from)?
}

pub(crate) async fn make_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<MakeBody>,
) -> Result<Json<ChatThreadSummary>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let run = {
        let state = state.clone();
        async move { state.make_copy(&thread, &body.words).await }
    };
    to_the_end(run).await?;
    Ok(Json(thread_in(&state, &thread_id)?))
}

pub(crate) async fn back_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<ChatThreadSummary>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let run = {
        let state = state.clone();
        async move { state.put_copy_back(&thread).await }
    };
    to_the_end(run).await?;
    Ok(Json(thread_in(&state, &thread_id)?))
}

pub(crate) async fn plan_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<PlanShown>, Refused> {
    let place = state.copy_in_use(&thread_id)?.place;
    let (settled, looked) = tokio::join!(
        project_copy::is_settled(&place),
        state.look_at_copy(&thread_id),
    );
    if let Err(why) = settled {
        return Err(state.cannot_compare(&place, why).await);
    }
    let LookedAt { known, plan } = looked?;
    Ok(Json(known.plan(&plan)))
}

#[derive(Deserialize)]
pub(crate) struct AddBody {
    /// Of the list that the person saw.
    stamp: String,
}

pub(crate) async fn add_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<AddBody>,
) -> Result<Json<Done>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let run = async move { state.add_to_project(&thread, &body.stamp).await };
    Ok(Json(to_the_end(run).await?))
}

pub(crate) async fn join_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<AddBody>,
) -> Result<Json<serde_json::Value>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let run = async move { state.join(&thread, &body.stamp).await };
    let message = to_the_end(run).await?;
    Ok(Json(serde_json::json!({ "message": message })))
}

#[derive(Default, Deserialize)]
pub(crate) struct RemoveBody {
    #[serde(default)]
    sure: bool,
}

pub(crate) async fn remove_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<RemoveBody>,
) -> Result<Response, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let run = {
        let state = state.clone();
        async move { state.remove_copy(&thread, body.sure).await }
    };
    to_the_end(run).await?;
    Ok(Json(thread_in(&state, &thread_id)?).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::DiscoveryRuntime;

    struct Chat {
        state: AppState,
        folder: PathBuf,
    }

    impl Chat {
        /// A chat in a project with one commit. `None`: there is no git here, or it is too old.
        async fn begin() -> Option<Self> {
            let folder = std::env::temp_dir().join(format!("mirk-p-{}", uuid::Uuid::new_v4()));
            let project = folder.join("shop");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join("cart.js"), "one\n").unwrap();
            let git = |args: &[&str]| {
                let run = std::process::Command::new("git")
                    .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                    .args(args)
                    .current_dir(&project)
                    .output();
                run.is_ok_and(|run| run.status.success())
            };
            if !git(&["init", "-q"]) || !git(&["add", "."]) || !git(&["commit", "-qm", "a"]) {
                return None;
            }
            let store = MirkStore::open(folder.join("mirk.db")).unwrap();
            store.create_thread("t", "shop", "Paint it").unwrap();
            store
                .attach_project_folder("shop", &project.to_string_lossy())
                .unwrap();
            let mut state = AppState::new(DaemonMode::Local, store).with_allowed_root(&folder);
            let service = mirk_bridge::DiscoveryService::new();
            let home = Some(folder.join("home"));
            state.discovery = Arc::new(DiscoveryRuntime::with(service, None, home));
            let chat = Self { state, folder };
            match chat.state.make_copy(&chat.thread(), "").await {
                Ok(()) => Some(chat),
                Err(why) => {
                    assert!(why.words.contains("needs Git"), "{}", why.words);
                    None
                }
            }
        }

        fn thread(&self) -> ChatThreadSummary {
            self.state.store.get_thread("t").unwrap().unwrap()
        }

        fn row(&self) -> ProjectCopy {
            let rows = self.state.store.project_copies().unwrap();
            rows.into_iter().next().unwrap()
        }

        fn set(&self, state: CopyState) {
            let id = self.row().id;
            self.state.store.set_copy_state(&id, state).unwrap();
        }

        async fn tidy(&self) -> Option<CopyState> {
            self.state.tidy_copies().await.unwrap();
            let rows = self.state.store.project_copies().unwrap();
            rows.first().map(|row| row.state)
        }
    }

    impl Drop for Chat {
        fn drop(&mut self) {
            self.state.store = MirkStore::open_in_memory().unwrap();
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    #[tokio::test]
    async fn what_was_begun_when_mirk_ended_is_finished_or_taken_back() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let row = chat.row();
        let root = PathBuf::from(&row.root);
        assert!(root.join("cart.js").is_file());

        // Nothing was moved yet.
        chat.set(CopyState::Removing);
        assert_eq!(chat.tidy().await, Some(CopyState::Ready));
        assert!(root.is_dir());
        // The folder was moved, and nobody noted it.
        chat.set(CopyState::Removing);
        project_copy::rename_room(Path::new(&row.room), &trash_of(&row.room)).unwrap();
        assert_eq!(chat.tidy().await, Some(CopyState::Removed));
        assert!(chat.thread().copy.is_none());
        assert!(chat.thread().working_dir.unwrap().ends_with("shop"));
        // It is kept, so that it can come back.
        assert_eq!(chat.tidy().await, Some(CopyState::Removed));
        chat.state.put_copy_back(&chat.thread()).await.unwrap();
        assert!(root.join("cart.js").is_file());

        // It was not ready.
        chat.set(CopyState::Making);
        assert_eq!(chat.tidy().await, None);
        assert!(!Path::new(&row.room).exists());
    }

    /// The names of what is not in the project.
    async fn files(chat: &Chat) -> Vec<String> {
        let looked = chat.state.look_at_copy("t").await.ok().unwrap();
        let shown = looked.known.plan(&looked.plan);
        shown.files.into_iter().map(|file| file.path).collect()
    }

    fn new_file(chat: &Chat) {
        std::fs::write(Path::new(&chat.row().root).join("new.js"), "new\n").unwrap();
    }

    #[tokio::test]
    async fn a_copy_goes_without_its_project_and_finds_one_that_was_moved() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        new_file(&chat);
        let (here, there) = (chat.folder.join("shop"), chat.folder.join("moved"));
        std::fs::rename(&here, &there).unwrap();
        let state = &chat.state;
        let why = state.may_lose_copy(&chat.thread()).await.err().unwrap();
        assert!(why.words.contains("cannot compare"), "{}", why.words);
        let why = state.remove_copy(&chat.thread(), false).await;
        let why = why.err().unwrap();
        assert!(why.words.contains("cannot compare"), "{}", why.words);
        assert!(Path::new(&chat.row().root).is_dir());
        state.remove_copy(&chat.thread(), true).await.ok().unwrap();
        assert_eq!(chat.row().state, CopyState::Removed);
        assert!(chat.thread().copy.is_none());

        let trash = trash_of(&chat.row().room);
        let why = state.put_copy_back(&chat.thread()).await.err().unwrap();
        assert!(why.words.contains("not where it was"), "{}", why.words);
        assert!(trash.is_dir(), "it is not half moved");
        // The person chooses the folder of the project again. It is another project by its name, and an
        // empty folder is still at the old place.
        std::fs::create_dir_all(&here).unwrap();
        let dir = there.to_string_lossy().into_owned();
        state.copies_follow(&chat.folder.to_string_lossy()).await;
        assert!(Path::new(&chat.row().repo_root).ends_with("shop"));
        state.store.attach_project_folder("moved", &dir).unwrap();
        state.copies_follow(&dir).await;
        assert!(Path::new(&chat.row().repo_root).ends_with("moved"));
        let found = Path::new(&chat.row().project_dir).canonicalize();
        assert_eq!(found.unwrap(), there.canonicalize().unwrap());
        state.put_copy_back(&chat.thread()).await.ok().unwrap();
        assert_eq!(files(&chat).await, ["new.js"]);
    }

    /// Its work is still in the project, so nothing may say that the files are as they were.
    #[tokio::test]
    async fn what_was_added_before_the_project_was_moved_is_named() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let state = &chat.state;
        let message = serde_json::json!({
            "message_id": "user-1", "thread_id": "t", "seq": 0, "role": "user",
            "content": "Add a file", "needs_approval": false, "created_at": Utc::now().to_rfc3339(),
        });
        let message = serde_json::from_value(message).unwrap();
        state.store.append_message(&message).unwrap();
        new_file(&chat);
        add(&chat).await;
        let plan = || async {
            let at = crate::restore::At::Message("user-1".to_string());
            let plan = state.plan_restore(&chat.thread(), &at).await;
            serde_json::to_value(plan.ok().unwrap()).unwrap()
        };
        state.remove_copy(&chat.thread(), false).await.ok().unwrap();
        assert_eq!(plan().await["files"][0]["path"], "new.js");

        let (here, there) = (chat.folder.join("shop"), chat.folder.join("moved"));
        std::fs::rename(&here, &there).unwrap();
        let dir = there.to_string_lossy().into_owned();
        state.store.set_thread_working_dir("t", &dir).unwrap();
        state.store.attach_project_folder("shop", &dir).unwrap();
        state.copies_follow(&dir).await;
        let plan = plan().await;
        assert_eq!(plan["files"], serde_json::json!([]));
        let left = plan["left"][0]["path"].as_str().unwrap();
        assert!(left.ends_with("shop/new.js"), "{left}");
    }

    #[tokio::test]
    async fn an_undo_ends_also_when_the_repository_was_made_anew() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        new_file(&chat);
        let at = add(&chat).await;
        let project = chat.folder.join("shop");
        std::fs::remove_file(project.join("new.js")).unwrap();
        std::fs::rename(project.join(".git"), chat.folder.join("old.git")).unwrap();
        let made = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&project)
            .status();
        assert!(made.unwrap().success());
        assert!(undo(&chat, &at).await.written.is_empty());
    }

    #[tokio::test]
    async fn a_look_does_not_overwrite_what_a_removal_has_noted() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let state = &chat.state;
        let row = chat.row();
        {
            let _at_work = state.copies.begin("t").ok().unwrap();
            state
                .store
                .note_copy(&row.id, &row.start_commit, 1)
                .unwrap();
            state.look_at_copy("t").await.ok().unwrap();
            assert_eq!(chat.row().files, 1);
        }
        state.look_at_copy("t").await.ok().unwrap();
        assert_eq!(chat.row().files, 0);
        // One that began before the removal ends after it.
        state.remove_copy(&chat.thread(), false).await.ok().unwrap();
        assert!(!state.store.note_copy(&row.id, "c0", 5).unwrap());
        assert_eq!(chat.row().files, 0);
    }

    /// What the agent wrote after the person was asked.
    #[tokio::test]
    async fn a_chat_stays_when_its_answer_wrote_something_until_it_was_stopped() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let state = &chat.state;
        assert!(state.may_lose_copy(&chat.thread()).await.is_ok());
        new_file(&chat);
        let why = state.remove_copy_with_chat(&chat.thread(), false).await;
        assert_eq!(why.err().unwrap().code, "would_lose");
        assert!(Path::new(&chat.row().root).join("new.js").is_file());
        let gone = state.remove_copy_with_chat(&chat.thread(), true).await;
        gone.ok().unwrap();
        assert_eq!(chat.row().state, CopyState::Removed);
    }

    #[tokio::test]
    async fn git_forgets_a_copy_whose_folder_was_deleted_by_hand() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let state = &chat.state;
        let row = chat.row();
        let project = chat.folder.join("shop");
        let git = |args: &[&str]| {
            let run = std::process::Command::new("git")
                .args(args)
                .current_dir(&project)
                .output();
            String::from_utf8(run.unwrap().stdout).unwrap()
        };
        std::fs::rename(&row.room, chat.folder.join("away")).unwrap();
        state.remove_copy(&chat.thread(), false).await.ok().unwrap();
        assert!(git(&["branch", "--list", "mirk/*"]).contains(&row.branch));
        let past = Utc::now() - chrono::Duration::days(1);
        state.store.count_again(&row.id, 0, past).unwrap();
        assert_eq!(chat.tidy().await, None, "nothing of it is left");
        assert_eq!(git(&["branch", "--list", "mirk/*"]), "");
        assert_eq!(git(&["worktree", "list"]).lines().count(), 1);
    }

    #[tokio::test]
    async fn a_copy_that_was_not_finished_makes_room_for_a_new_one() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let first = chat.row().id;
        chat.state
            .store
            .leave_copy(&first, None, Utc::now())
            .unwrap();
        chat.set(CopyState::Making);
        let made = chat.state.make_copy(&chat.thread(), "").await;
        made.ok().unwrap();
        let rows = chat.state.store.project_copies().unwrap();
        let states: Vec<_> = rows.iter().map(|row| row.state).collect();
        assert_eq!(states, [CopyState::Ready]);
        assert_ne!(rows[0].id, first);
    }

    #[tokio::test]
    async fn a_copy_stays_while_another_chat_works_in_it() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let place = place_of(None, Path::new(&chat.row().root));
        let hold = chat.state.folders.files(&place, "u").ok().unwrap();
        let why = chat.state.remove_copy(&chat.thread(), true).await;
        let why = why.err().unwrap();
        assert!(why.words.starts_with("Another chat"), "{}", why.words);
        assert!(chat.thread().copy.is_some());
        drop(hold);
        let removed = chat.state.remove_copy(&chat.thread(), false).await;
        removed.ok().unwrap();
        assert!(chat.thread().copy.is_none());
    }

    #[tokio::test]
    async fn many_chats_go_at_once_but_not_their_work() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        chat.state
            .store
            .create_thread("u", "shop", "Other")
            .unwrap();
        let chats = ["t", "u", "gone"].map(|id| (id.to_string(), String::new()));
        new_file(&chat);
        let keep = chat.state.keep_work_in_copies(&chats).await;
        assert_eq!(keep, HashSet::from(["t".to_string()]));
        assert!(chat.thread().copy.is_some());
        std::fs::remove_file(Path::new(&chat.row().root).join("new.js")).unwrap();
        let keep = chat.state.keep_work_in_copies(&chats).await;
        assert!(keep.is_empty(), "{keep:?}");
        assert_eq!(chat.row().state, CopyState::Removed);
    }

    #[tokio::test]
    async fn what_was_taken_back_when_mirk_ended_is_not_in_the_project() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        new_file(&chat);
        let state = &chat.state;
        let looked = state.look_at_copy("t").await.ok().unwrap();
        let stamp = looked.known.plan(&looked.plan).stamp;
        let done = state.add_to_project(&chat.thread(), &stamp).await;
        let task = done.ok().unwrap().task.unwrap();
        let in_project = chat.folder.join("shop").join("new.js");
        assert!(in_project.is_file());
        assert!(files(&chat).await.is_empty());

        let at = crate::restore::At::Undo(task);
        state.restore_until_the_note(&chat.thread(), &at).await;
        assert!(!in_project.exists());
        state.settle_file_writes();
        for _ in 0..200 {
            if files(&chat).await == ["new.js"] {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("The copy still counts it as being in the project.");
    }

    /// Mirk ended after the files were noted as taken back, and before the copy knew.
    #[tokio::test]
    async fn a_copy_learns_at_the_next_start_what_was_taken_back() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        new_file(&chat);
        let state = &chat.state;
        let looked = state.look_at_copy("t").await.ok().unwrap();
        let stamp = looked.known.plan(&looked.plan).stamp;
        let done = state.add_to_project(&chat.thread(), &stamp).await;
        let task = done.ok().unwrap().task.unwrap();
        assert!(state.store.open_file_writes().unwrap().is_empty());
        // Git cannot move the ground then, for whatever reason.
        let locks = ["base", "floor"].map(|name| {
            let name = format!("shop/.git/refs/mirk/copies/{}/{name}.lock", chat.row().id);
            chat.folder.join(name)
        });
        locks
            .iter()
            .for_each(|lock| std::fs::write(lock, "").unwrap());
        let at = crate::restore::At::Undo(task);
        let go = crate::restore::Go {
            only_if_clean: true,
            ..Default::default()
        };
        let undone = state.restore_files(&chat.thread(), &at, go).await;
        assert_eq!(undone.ok().unwrap().written, ["new.js"]);
        locks
            .iter()
            .for_each(|lock| std::fs::remove_file(lock).unwrap());
        assert_eq!(state.store.open_file_writes().unwrap().len(), 1);
        assert!(files(&chat).await.is_empty());

        state.settle_file_writes();
        for _ in 0..200 {
            if state.store.open_file_writes().unwrap().is_empty() {
                assert_eq!(files(&chat).await, ["new.js"]);
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("The copy did not learn it.");
    }

    /// Adds everything, and gives the task by which that can be undone.
    async fn add(chat: &Chat) -> crate::restore::At {
        let looked = chat.state.look_at_copy("t").await.ok().unwrap();
        let stamp = looked.known.plan(&looked.plan).stamp;
        let done = chat.state.add_to_project(&chat.thread(), &stamp).await;
        assert!(files(chat).await.is_empty());
        crate::restore::At::Undo(done.ok().unwrap().task.unwrap())
    }

    async fn undo(chat: &Chat, at: &crate::restore::At) -> Done {
        let go = crate::restore::Go {
            only_if_clean: true,
            ..Default::default()
        };
        let done = chat.state.restore_files(&chat.thread(), at, go).await;
        done.ok().unwrap()
    }

    /// With git or by hand. Undo has nothing left to write there.
    #[tokio::test]
    async fn what_the_person_took_back_before_the_undo_is_work_of_the_copy_again() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        new_file(&chat);
        std::fs::write(Path::new(&chat.row().root).join("cart.js"), "two\n").unwrap();
        let project = chat.folder.join("shop");
        for written in [1, 0] {
            let at = add(&chat).await;
            std::fs::write(project.join("cart.js"), "one\n").unwrap();
            if written == 0 {
                std::fs::remove_file(project.join("new.js")).unwrap();
            }
            assert_eq!(undo(&chat, &at).await.written.len(), written);
            assert_eq!(files(&chat).await, ["cart.js", "new.js"]);
        }
    }

    #[tokio::test]
    async fn a_removed_copy_is_not_forgotten_together_with_its_chat() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let state = &chat.state;
        let chats = [("t".to_string(), String::new())];
        new_file(&chat);
        let at = add(&chat).await;
        state.remove_copy(&chat.thread(), false).await.ok().unwrap();
        assert!(state.may_lose_copy(&chat.thread()).await.is_ok());
        // What is taken back now is only in the removed copy.
        undo(&chat, &at).await;
        let days = |row: ProjectCopy| {
            let until = row.kept_until.as_deref().and_then(utc_time).unwrap();
            (until - Utc::now()).num_days()
        };
        assert_eq!((chat.row().files, days(chat.row())), (1, 29));
        let why = state.may_lose_copy(&chat.thread()).await.err().unwrap();
        assert!(why.words.contains("was removed"), "{}", why.words);
        let keep = state.keep_work_in_copies(&chats).await;
        assert!(keep.contains("t"));
        state.put_copy_back(&chat.thread()).await.ok().unwrap();
        assert_eq!(files(&chat).await, ["new.js"]);

        // A file that Git does not see is work too.
        let root = PathBuf::from(&chat.row().root);
        std::fs::remove_file(root.join("new.js")).unwrap();
        let exclude = chat.folder.join("shop/.git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(exclude, "*.sqlite\n").unwrap();
        std::fs::write(root.join("data.sqlite"), "data\n").unwrap();
        let why = state.remove_copy(&chat.thread(), false).await;
        assert_eq!(why.err().unwrap().code, "would_lose");
        state.remove_copy(&chat.thread(), true).await.ok().unwrap();
        assert_eq!(state.files_removed("t"), 1);
        assert!(state.may_lose_copy(&chat.thread()).await.is_err());
    }

    #[tokio::test]
    async fn another_folder_at_the_place_of_a_copy_is_none() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        new_file(&chat);
        let state = &chat.state;
        let row = chat.row();
        let (root, room) = (PathBuf::from(&row.root), PathBuf::from(&row.room));
        state.look_at_copy("t").await.ok().unwrap();
        // Somebody deleted the folder, and an editor saved a file there.
        let away = chat.folder.join("away");
        std::fs::rename(&root, &away).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cart.js"), "of the editor\n").unwrap();
        let why = state.look_at_copy("t").await.err().unwrap();
        assert_eq!(why.code, "copy_missing");
        let why = state.add_to_project(&chat.thread(), "").await;
        assert_eq!(why.err().unwrap().code, "copy_missing");
        let why = state.put_copy_back(&chat.thread()).await.err().unwrap();
        assert!(why.words.contains("Another folder"), "{}", why.words);
        // Nothing is noted as deleted, and the chat does not go without a question.
        assert_eq!(chat.row().files, 1);
        let why = state.may_lose_copy(&chat.thread()).await.err().unwrap();
        assert!(why.words.contains("One of them"), "{}", why.words);
        std::fs::remove_dir_all(&root).unwrap();
        state.put_copy_back(&chat.thread()).await.ok().unwrap();
        assert_eq!(files(&chat).await, ["new.js"]);

        // The same with one that was removed.
        state.remove_copy(&chat.thread(), true).await.ok().unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("new.js"), "of the editor\n").unwrap();
        let why = state.put_copy_back(&chat.thread()).await.err().unwrap();
        assert!(why.words.contains("Another folder"), "{}", why.words);
        assert!(is_in_trash(&chat.row()));
        assert_eq!(chat.tidy().await, Some(CopyState::Removed));
        assert!(root.join("new.js").is_file());
        std::fs::remove_file(root.join("new.js")).unwrap();
        state.put_copy_back(&chat.thread()).await.ok().unwrap();
        assert!(room.is_dir() && !trash_of(&row.room).exists());
        assert_eq!(files(&chat).await, ["new.js"]);
    }

    #[tokio::test]
    async fn a_copy_that_is_being_laid_out_is_not_looked_at() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        new_file(&chat);
        let state = &chat.state;
        state.look_at_copy("t").await.ok().unwrap();
        let (row, place) = (chat.row(), state.laid_out(&chat.row()));
        std::fs::create_dir_all(&place.scratch).unwrap();
        std::fs::write(place.scratch.join("half-made"), "").unwrap();
        std::fs::remove_file(place.copy.join("new.js")).unwrap();
        let at_work = state.copies.begin("t").ok().unwrap();
        let why = state.look_at_copy("t").await.err().unwrap();
        assert_eq!(why.code, "copy_at_work");
        drop(at_work);
        let why = state.look_at_copy("t").await.err().unwrap();
        assert_eq!(why.code, "copy_missing");
        assert_eq!((chat.row().last, chat.row().files), (row.last, 1));
        state.put_copy_back(&chat.thread()).await.ok().unwrap();
        assert_eq!(files(&chat).await, ["new.js"]);
    }

    #[tokio::test]
    async fn a_message_that_waited_looks_at_the_folder_again() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let (state, thread) = (&chat.state, chat.thread());
        assert!(state.comes_after_others(&thread, Some(Beside::Ask)));
        assert!(state.comes_after_others(&thread, Some(Beside::Wait)));
        // From a program that knows nothing of this.
        assert!(!state.comes_after_others(&thread, None));
        locked(&state.copies.beside).insert("t".to_string());
        assert!(!state.comes_after_others(&thread, Some(Beside::Ask)));
        assert!(state.comes_after_others(&thread, Some(Beside::Wait)));
    }

    #[tokio::test]
    async fn the_copy_of_a_chat_that_is_gone_goes_later() {
        let Some(chat) = Chat::begin().await else {
            return;
        };
        let row = chat.row();
        std::fs::write(Path::new(&row.root).join("new.js"), "new\n").unwrap();
        // As when Mirk ended in between: this way nobody asked.
        chat.state.store.delete_thread("t").unwrap();
        assert_eq!(chat.tidy().await, Some(CopyState::Removed));
        let trash = trash_of(&row.room);
        assert!(!Path::new(&row.room).exists());
        assert!(trash.join("shop").join("new.js").is_file());

        let past = Utc::now() - chrono::Duration::hours(1);
        chat.state.store.leave_copy(&row.id, None, past).unwrap();
        chat.tidy().await;
        assert!(!trash.exists());
        let project = chat.folder.join("shop");
        assert!(project.join("cart.js").is_file());
        // Nothing of it is left in Git.
        let refs = std::process::Command::new("git")
            .args(["for-each-ref", "refs/mirk", "refs/heads/mirk"])
            .current_dir(project)
            .output();
        assert_eq!(String::from_utf8_lossy(&refs.unwrap().stdout), "");
    }
}
