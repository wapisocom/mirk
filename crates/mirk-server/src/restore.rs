//! "Restore files": brings the files of a project back to how they were before a message of the
//! person, and takes that back again.
//!
//! What lies there now is saved first, then the files are written one by one. What nobody can be sure
//! of stays, or goes back only when the person says so. The rules are in [`mirk_core::restore`].

use super::*;
use crate::folders::{name_of, place_of, root_of, Hold};
use axum::response::Response;
use mirk_bridge::file_swap::{self, Found, Swap};
use mirk_bridge::path_norm::{plain_name, real_name};
use mirk_bridge::restore_files::{self, Candidate, FilePlan, TooMuch};
use mirk_bridge::saved_changes::{self, SavedBytes};
use mirk_core::file_changes::{FileKind, SavedFile, Sight};
use mirk_core::restore::{self, Aim, CopyThen, Doubt, FilesNote, Link, Why};
use mirk_core::steps::AnswerWork;
use mirk_store::{ChatThreadSummary, FileWrite, GroundThen, TurnChanges, WriteState};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::SystemTime;

/// So many names are told to the agent and kept at the note.
const MOST_NAMES: usize = 50;

/// What is to be taken back.
#[derive(Debug, Clone)]
pub(crate) enum At {
    /// Everything since this message of the person.
    Message(String),
    /// Everything that an earlier version of the chat knows nothing of.
    Version(String),
    /// What Mirk itself wrote, by its task.
    Undo(String),
}

/// What the page shows before anything is written.
#[derive(Debug, Serialize)]
pub(crate) struct Plan {
    /// The same only as long as the same would be done.
    pub stamp: String,
    title: String,
    files: Vec<FileOfPlan>,
    left: Vec<LeftFile>,
    notes: Vec<&'static str>,
    blocked_by: Vec<Blocker>,
    /// Programs that an agent left running there. They hold up nothing.
    running: Vec<Blocker>,
    #[serde(skip)]
    all: FilePlan,
    /// Mirk saw everything that was changed since.
    #[serde(skip)]
    knows_all: bool,
}

impl Plan {
    /// Another chat is in the way, and not only this one.
    pub(crate) fn others_work(&self) -> bool {
        self.blocked_by.iter().any(|busy| !busy.is_here)
    }

    /// The same plan, if what the person agreed to still fits it.
    fn for_go(self, go: &Go) -> Result<Self, Refused> {
        if go.stamp.as_ref().is_some_and(|stamp| *stamp != self.stamp) {
            let words = "Files changed in the meantime. This is the new list.";
            return Err(Refused::new("plan_changed", words).with(self));
        }
        let has_doubt = self.all.files.iter().any(|file| file.doubt.is_some());
        if go.only_if_clean && (has_doubt || !self.all.left.is_empty()) {
            let words = match has_doubt {
                true => "Some files were changed since. Choose what to do with them.",
                false => "Some files cannot go back now.",
            };
            return Err(Refused::new("not_clean", words).with(self));
        }
        Ok(self)
    }
}

#[derive(Debug, Serialize)]
struct FileOfPlan {
    path: String,
    what: restore::What,
    /// It goes back only when the person says so, and this is why.
    #[serde(skip_serializing_if = "Option::is_none")]
    doubt: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
struct LeftFile {
    path: String,
    words: &'static str,
}

impl From<&(String, Why)> for LeftFile {
    fn from((path, why): &(String, Why)) -> Self {
        Self {
            path: path.clone(),
            words: why.words(),
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
struct Blocker {
    thread_id: String,
    title: String,
    /// It is the chat that the files are restored in.
    is_here: bool,
    kind: Busy,
    /// Of a task in the background.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Busy {
    Answer,
    /// It was stopped, but the tool is not gone yet.
    Ending,
    /// An agent in the background.
    Agent,
    Command,
    /// An agent that works in this chat's session, but not through Mirk.
    Outside,
}

/// Why nothing was written, or not sent. The page reads `code`.
#[derive(Debug)]
pub(crate) struct Refused {
    status: StatusCode,
    pub code: &'static str,
    pub words: String,
    /// The files as they are now.
    plan: Option<Box<Plan>>,
    /// An answer was stopped for it all the same.
    stopped: bool,
    /// What else the page has to know, an object.
    more: serde_json::Value,
}

impl Refused {
    pub(crate) fn new(code: &'static str, words: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            words: words.into(),
            plan: None,
            stopped: false,
            more: serde_json::Value::Null,
        }
    }

    pub(crate) fn not_found(words: &str) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            ..Self::new("not_found", words)
        }
    }

    pub(crate) fn bad_request(words: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            ..Self::new("bad_request", words)
        }
    }

    pub(crate) fn with(self, plan: Plan) -> Self {
        Self {
            plan: Some(Box::new(plan)),
            ..self
        }
    }

    pub(crate) fn saying(self, more: serde_json::Value) -> Self {
        Self { more, ..self }
    }

    /// `words` come first.
    pub(crate) fn after(self, words: &str) -> Self {
        Self {
            words: format!("{words} {}", self.words),
            ..self
        }
    }

    pub(crate) fn stopped(self, stopped: bool) -> Self {
        Self { stopped, ..self }
    }

    fn internal(err: &anyhow::Error) -> Self {
        warn!("Restoring files failed: {err:#}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            ..Self::new("failed", "Restoring files failed (see daemon log)")
        }
    }
}

impl From<anyhow::Error> for Refused {
    fn from(err: anyhow::Error) -> Self {
        Self::internal(&err)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({
            "error": self.words,
            "code": self.code,
            "plan": self.plan,
            "stopped": self.stopped,
        });
        if let (Some(body), serde_json::Value::Object(more)) = (body.as_object_mut(), self.more) {
            body.extend(more);
        }
        (self.status, Json(body)).into_response()
    }
}

/// What the person has agreed to.
#[derive(Debug, Clone, Default)]
pub(crate) struct Go {
    /// Only if the plan is still this one.
    pub stamp: Option<String>,
    /// The files with a doubt that go back too.
    pub also: HashSet<String>,
    /// Only if no file is left and none has a doubt.
    pub only_if_clean: bool,
}

/// What was written.
#[derive(Debug, Default, Serialize)]
pub(crate) struct Done {
    /// Of the note in the chat. `None`: the files were already as wanted.
    pub task: Option<String>,
    done: u32,
    deleted: u32,
    not_done: Vec<LeftFile>,
    /// The task of Mirk that is taken back completely now.
    undone: Option<String>,
    /// Every file is as it was, as far as Mirk can know.
    #[serde(skip)]
    pub is_whole: bool,
    /// Mirk saw everything that was changed since.
    #[serde(skip)]
    pub knows_all: bool,
    /// The names of the files.
    #[serde(skip)]
    pub written: Vec<String>,
}

/// The folder of a chat, in its repository.
struct Place {
    /// How the chat's answers name it.
    folder: String,
    root: PathBuf,
    /// How git names the folder: empty, or `app/`.
    prefix: String,
}

impl Place {
    fn of(folder: &Path) -> Self {
        let root = root_of(folder);
        // As `root_of` has it, also for one that is gone.
        let inner = folder.canonicalize();
        let inner = inner.unwrap_or_else(|_| folder.to_path_buf());
        let inner = inner.strip_prefix(&root).ok();
        let parts = inner.into_iter().flat_map(Path::components);
        let prefix = parts.map(|part| format!("{}/", part.as_os_str().to_string_lossy()));
        Self {
            folder: folder.to_string_lossy().replace('\\', "/"),
            prefix: prefix.collect(),
            root,
        }
    }

    /// From the top of the repository.
    fn inside(&self, path: &str) -> Option<String> {
        restore::inside(&self.prefix, path, cfg!(windows))
    }

    /// The same for the name that a step gives a file.
    fn of_step(&self, name: &str) -> Option<String> {
        let name = name.replace('\\', "/");
        if !Path::new(&name).is_absolute() {
            return self.inside(&name);
        }
        self.below(Path::new(&name)).or_else(|| {
            // It can be named through a link. Nobody asks another computer for this.
            let is_here = !name.starts_with("//");
            self.below(&is_here.then(|| real_name(Path::new(&name)))?)
        })
    }

    /// The same for a full name.
    fn below(&self, name: &Path) -> Option<String> {
        let text = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let (name, root) = (text(name), text(&plain_name(self.root.clone())));
        // That of a whole drive ends with one.
        let root = root.trim_end_matches('/');
        let begin = name.get(..root.len())?;
        let is_same = name_of(Path::new(begin)) == name_of(Path::new(root));
        let rest = name[root.len()..].strip_prefix('/').filter(|_| is_same)?;
        restore::inside("", rest, cfg!(windows))
    }

    /// Git shows a file behind a link only where it really lies.
    fn without_links(&self, path: String) -> String {
        let real = || {
            let (folder, file) = path.rsplit_once('/')?;
            let is_behind = file_swap::is_behind_link(&self.root, &path);
            let folder = is_behind.then(|| real_name(&self.root.join(folder)))?;
            self.below(&folder.join(file))
        };
        real().unwrap_or(path)
    }
}

/// Everything since a message, sorted by file.
struct Since {
    title: String,
    message_id: Option<String>,
    /// A folder that is older than this was there before.
    at: SystemTime,
    entries: Vec<TurnChanges>,
    is_undo: bool,
    /// An answer of which Mirk knows nothing is among them.
    has_answers_elsewhere: bool,
}

fn time_of(at: &str) -> SystemTime {
    utc_time(at).map_or_else(SystemTime::now, SystemTime::from)
}

/// An answer of which Mirk did not see the work.
fn is_from_elsewhere(message: &ChatMessageRecord) -> bool {
    message.role == "assistant" && message.work.is_none() && Note::of(&message.message_id).is_none()
}

/// An entry with what belongs to all of its files.
struct Entry<'a> {
    turn: &'a TurnChanges,
    /// `None`: it is in another repository.
    place: Option<&'a Place>,
    mark: Option<&'a str>,
    /// The files that its steps name, from the top of the repository.
    written: Vec<String>,
    /// The same as [`name_of`] has them.
    named: HashSet<String>,
    is_by_mirk: bool,
}

impl<'a> Entry<'a> {
    fn link(&self, file: &'a SavedFile) -> Link<'a>
    where
        Self: 'a,
    {
        let turn = self.turn;
        let is_named = |path: &str| {
            let path = self.place.and_then(|place| place.inside(path));
            path.is_some_and(|path| self.named.contains(&name_of(Path::new(&path))))
        };
        let old = file.from_nr;
        let old = old.and_then(|nr| turn.files.iter().find(|file| file.nr == nr));
        let moved_to = turn.files.iter().find(|new| new.from_nr == Some(file.nr));
        let others = [old, moved_to].into_iter().flatten();
        let is_new = matches!(file.kind, FileKind::New | FileKind::Moved);
        Link {
            file,
            base: turn.base.as_deref(),
            mark: self.mark,
            is_named: self.is_by_mirk
                || is_named(&file.path)
                || others.into_iter().any(|file| is_named(&file.path)),
            may_be_older: is_new && !file.is_exact,
        }
    }
}

/// What was changed since a message, sorted by file.
#[derive(Default)]
struct Sorted {
    candidates: Vec<Candidate>,
    /// Nothing can be done for these.
    left: Vec<(String, Why)>,
    /// The names that a file had before.
    moved_from: HashMap<String, Vec<String>>,
    /// A step says that it wrote them, but no answer shows a change. From the top of the repository.
    unlisted: Vec<String>,
}

/// What a program says about a file that it wrote, for [`Entry::written`].
fn names_in(step: &mirk_store::WritingStep) -> impl Iterator<Item = &str> {
    let of_title = step.path.is_none().then(|| step.title.split(", "));
    let whole = step.path.is_none().then_some(step.title.as_str());
    step.path
        .as_deref()
        .into_iter()
        .chain(whole)
        .chain(of_title.into_iter().flatten())
}

impl AppState {
    fn since(&self, thread: &ChatThreadSummary, at: &At) -> Result<Since, Refused> {
        let id = &thread.thread_id;
        match at {
            At::Undo(task) => {
                let Some(write) = self.store.file_write(id, task)? else {
                    return Err(Refused::not_found("There is nothing to undo."));
                };
                if write.note.is_undone {
                    return Err(Refused::new("undone", "This was undone already."));
                }
                let entries = self.store.changes_in(id, Some(task))?;
                let at = entries.first().map(|entry| time_of(&entry.at));
                Ok(Since {
                    title: write.note.title,
                    message_id: write.note.message_id,
                    at: at.unwrap_or_else(SystemTime::now),
                    entries,
                    is_undo: true,
                    has_answers_elsewhere: false,
                })
            }
            At::Version(version_id) => {
                let versions = self.store.chat_versions(id)?;
                let version = versions
                    .into_iter()
                    .find(|version| version.id == *version_id);
                let version = version
                    .ok_or_else(|| Refused::not_found("This version is no longer in the chat."))?;
                let entries = self.store.changes_since(id, version.files_seq + 1)?;
                let set_aside_at = time_of(&version.set_aside_at);
                let at = entries.first().map(|entry| time_of(&entry.at));
                let words = self.store.messages_of_version(id, version_id)?;
                let words = words.first().map(|message| message.content.as_str());
                let now = self.store.list_messages(id)?;
                let later = now
                    .iter()
                    .skip_while(|message| message.message_id != version.at);
                Ok(Since {
                    title: mirk_bridge::chat_title(words.unwrap_or_default()),
                    message_id: None,
                    at: at.map_or(set_aside_at, |at| at.min(set_aside_at)),
                    entries,
                    is_undo: false,
                    has_answers_elsewhere: later.into_iter().any(is_from_elsewhere),
                })
            }
            At::Message(message_id) => {
                let messages = self.store.list_messages(id)?;
                let at = messages
                    .iter()
                    .position(|message| &message.message_id == message_id)
                    .filter(|at| messages[*at].role == "user");
                let Some(at) = at else {
                    return Err(Refused::not_found("This message is not in the chat."));
                };
                let (message, later) = (&messages[at], &messages[at + 1..]);
                if message.selection_reason.as_deref() == Some(mirk_store::READ_DURING_ANSWER) {
                    return Err(Refused::new(
                        "during_answer",
                        "The agent read this message while it was answering. Restore the files at \
                         the message before it.",
                    ));
                }
                let begin = self.store.changes_begin_at(id, message_id)?;
                let entries = match &begin {
                    Some(begin) => self.store.changes_since(id, begin.seq)?,
                    None => Vec::new(),
                };
                Ok(Since {
                    title: mirk_bridge::chat_title(&message.content),
                    message_id: Some(message_id.clone()),
                    at: time_of(&message.created_at),
                    entries,
                    is_undo: false,
                    has_answers_elsewhere: later.iter().any(is_from_elsewhere),
                })
            }
        }
    }

    /// The files that other chats changed in this repository since then, with the name of a chat.
    fn changed_by_others(
        &self,
        thread_id: &str,
        place: &Place,
        since: SystemTime,
    ) -> Result<HashMap<String, String>> {
        let since = chrono::DateTime::<Utc>::from(since).to_rfc3339();
        let mut places: HashMap<String, Option<Place>> = HashMap::new();
        let mut files = HashMap::new();
        for file in self.store.changed_elsewhere(thread_id, &since)? {
            let there = places.entry(file.folder).or_insert_with_key(|folder| {
                let there = Place::of(Path::new(folder));
                (name_of(&there.root) == name_of(&place.root)).then_some(there)
            });
            let path = there.as_ref().and_then(|there| there.inside(&file.path));
            if let Some(path) = path {
                files.entry(name_of(Path::new(&path))).or_insert(file.chat);
            }
        }
        Ok(files)
    }

    fn sort_by_file(
        &self,
        thread: &ChatThreadSummary,
        place: &Place,
        since: &Since,
    ) -> Result<Sorted> {
        let id = &thread.thread_id;
        let mut places: HashMap<&str, Option<Place>> = HashMap::new();
        for entry in &since.entries {
            places.entry(&entry.folder).or_insert_with_key(|folder| {
                let there = Place::of(Path::new(folder));
                (name_of(&there.root) == name_of(&place.root)).then_some(there)
            });
        }
        let steps = self.store.writing_steps(id)?;
        let entries = since.entries.iter().map(|turn| {
            let there = places[&*turn.folder].as_ref();
            // In a folder that is gone nothing can go back. What git does not show there is named all the same.
            let place = there.filter(|_| Path::new(&turn.folder).is_dir());
            let steps = steps.iter().filter(|step| step.task_id == turn.task_id);
            let written = steps.flat_map(names_in);
            let shown = turn
                .files
                .iter()
                .filter_map(|file| there?.inside(&file.path));
            let shown: HashSet<String> = shown.map(|path| name_of(Path::new(&path))).collect();
            let written = written.filter_map(|name| {
                let path = there?.of_step(name)?;
                match shown.contains(&name_of(Path::new(&path))) {
                    true => place.map(|_| path),
                    false => Some(there?.without_links(path)),
                }
            });
            let written: Vec<String> = written.collect();
            let mark = turn.mark.as_deref();
            let is_kept = |mark: &&str| {
                let archive = self.archive_of(id, mark);
                archive.is_some_and(|archive| archive.is_file())
            };
            Entry {
                turn,
                place,
                mark: mark.filter(is_kept),
                named: written
                    .iter()
                    .map(|name| name_of(Path::new(name)))
                    .collect(),
                written,
                is_by_mirk: Note::of(&turn.task_id) == Some(Note::Files),
            }
        });
        let entries: Vec<Entry> = entries.collect();

        let mut left = Vec::new();
        let mut files: BTreeMap<String, Vec<Link>> = BTreeMap::new();
        let mut moved_from: HashMap<String, Vec<String>> = HashMap::new();
        for entry in &entries {
            let Some(there) = entry.place else {
                let folder = entry.turn.folder.trim_end_matches('/');
                let names = entry.turn.files.iter().map(|file| &file.path);
                left.extend(names.map(|name| (format!("{folder}/{name}"), Why::OtherFolder)));
                continue;
            };
            let shown = |file: &SavedFile| match there.inside(&file.path) {
                Some(path) => restore::seen_from(&place.prefix, &path),
                None => file.path.clone(),
            };
            for file in &entry.turn.files {
                let mut all = entry.turn.files.iter();
                let old = file.from_nr.and_then(|nr| all.find(|file| file.nr == nr));
                if let Some(old) = old {
                    let names = moved_from.entry(shown(file)).or_default();
                    names.push(shown(old));
                }
                match there.inside(&file.path) {
                    Some(path) => files.entry(path).or_default().push(entry.link(file)),
                    None => left.push((file.path.clone(), Why::Name)),
                }
            }
        }
        let mut is_listed: HashSet<String> =
            files.keys().map(|path| name_of(Path::new(path))).collect();
        let written = entries.iter().flat_map(|entry| &entry.written);
        let unlisted = written.filter(|path| is_listed.insert(name_of(Path::new(path))));
        let unlisted = unlisted.cloned().collect();
        let twins = match cfg!(any(windows, target_os = "macos")) {
            true => restore::equal_without_capitals(files.keys().map(String::as_str)),
            false => Vec::new(),
        };
        let others = match since.is_undo {
            true => HashMap::new(),
            false => self.changed_by_others(id, place, since.at)?,
        };
        let mut candidates = Vec::new();
        for (path, links) in &files {
            let name = restore::seen_from(&place.prefix, path);
            let wanted = match twins.contains(&path.as_str()) {
                true => Err(Why::Capitals),
                false => restore::wanted(links),
            };
            match wanted {
                Ok(mut wanted) => {
                    if let Some(chat) = others.get(&name_of(Path::new(path))) {
                        wanted.doubt = Some(Doubt::OtherChat(chat.clone()));
                    }
                    let path = path.clone();
                    candidates.push(Candidate {
                        name,
                        path,
                        wanted,
                        is_by_mirk: since.is_undo,
                    });
                }
                Err(why) => left.push((name, why)),
            }
        }
        left.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        left.dedup_by(|a, b| a.0 == b.0);
        Ok(Sorted {
            candidates,
            left,
            moved_from,
            unlisted,
        })
    }

    /// Who would be disturbed. First those that Mirk has to wait for.
    fn busy_in(&self, place: &str, thread_id: &str) -> Result<[Vec<Blocker>; 2]> {
        let blocker = |thread: &ChatThreadSummary, kind| Blocker {
            thread_id: thread.thread_id.clone(),
            title: thread.title.clone(),
            is_here: thread.thread_id == thread_id,
            kind,
            id: None,
        };
        let mut blocked_by = Vec::new();
        for chat in self.folders.chats(place) {
            let Some(thread) = self.store.get_thread(&chat)? else {
                continue;
            };
            let session = self.store.get_or_create_session(&thread.session_id)?;
            let kind = match session.active_task {
                Some(_) => Busy::Answer,
                None => Busy::Ending,
            };
            blocked_by.push(blocker(&thread, kind));
        }
        let mut running = Vec::new();
        // For how long is not known for certain, so it holds up nothing.
        if self.live_chats.work_in(thread_id).is_working {
            let thread = self.store.get_thread(thread_id)?;
            running.extend(thread.map(|thread| blocker(&thread, Busy::Outside)));
        }
        for chat in self.chats_with_background_work() {
            let Some(thread) = self.store.get_thread(&chat)? else {
                continue;
            };
            let folder = self.thread_working_dir(&thread).ok();
            if folder.is_none_or(|folder| place_of(None, &folder) != place) {
                continue;
            }
            for task in self.background_work(&chat) {
                let (list, kind) = match (&task.ended, &task.command) {
                    (Some(_), _) => continue,
                    (None, Some(_)) => (&mut running, Busy::Command),
                    (None, None) => (&mut blocked_by, Busy::Agent),
                };
                list.push(Blocker {
                    title: task.title,
                    id: Some(task.id),
                    ..blocker(&thread, kind)
                });
            }
        }
        Ok([blocked_by, running])
    }

    /// Whether [`Self::restore_files`] would refuse this now, for something that has to end first.
    pub(crate) async fn may_restore(
        &self,
        thread: &ChatThreadSummary,
        at: &At,
        go: &Go,
    ) -> Result<(), Refused> {
        let plan = self.plan_restore(thread, at).await?;
        if plan.others_work() {
            let words = "Another chat is working in this folder.";
            return Err(Refused::new("busy", words).with(plan));
        }
        plan.for_go(go).map(drop)
    }

    /// The same without the agents of this chat itself.
    pub(crate) fn has_other_agent_in(&self, place: &str, thread_id: &str) -> Result<bool> {
        let [blocked_by, _] = self.busy_in(place, thread_id)?;
        let is_other = |busy: &Blocker| busy.kind == Busy::Agent && busy.thread_id != thread_id;
        Ok(blocked_by.iter().any(is_other))
    }

    /// The chats and agents in the background that work there, without this chat's own answer.
    pub(crate) fn has_agent_in(&self, place: &str, thread_id: &str) -> Result<bool> {
        let [blocked_by, _] = self.busy_in(place, thread_id)?;
        Ok(blocked_by.iter().any(|busy| busy.kind == Busy::Agent))
    }

    /// Where the files are. What Mirk wrote is taken back where it was written, also when the chat works
    /// elsewhere by now.
    fn restore_place(&self, thread: &ChatThreadSummary, at: &At) -> Result<Place, Refused> {
        if thread.computer.is_some() {
            return Err(Refused::new(
                "not_here",
                "Mirk can restore files only in projects on this computer.",
            ));
        }
        if let At::Undo(task) = at {
            let entries = self.store.changes_in(&thread.thread_id, Some(task))?;
            if let Some(entry) = entries.first() {
                let folder = Path::new(&entry.folder);
                if !folder.is_dir() {
                    let words = "The folder of these files is gone.";
                    return Err(Refused::new("no_folder", words));
                }
                return Ok(Place::of(folder));
            }
        }
        let folder = self.thread_working_dir(thread);
        let folder = folder.map_err(|err| Refused::new("no_folder", err.to_string()))?;
        Ok(Place::of(&folder))
    }

    /// Leaves out what was written in another folder and has nothing to do with this one: a copy and its
    /// project are two places, and what came from one into the other is an entry of its own there. What
    /// Mirk wrote where the project was before it was moved stays in the list.
    fn leave_out_elsewhere(&self, entries: &mut Vec<TurnChanges>, place: &Place) -> Result<()> {
        let here = name_of(&place.root);
        let here_is_copy = self.store.place_in_copy(&place.folder)?.is_some();
        let mut is_out: HashMap<String, [bool; 2]> = HashMap::new();
        for entry in &*entries {
            if is_out.contains_key(&entry.folder) {
                continue;
            }
            let is_elsewhere = name_of(&root_of(Path::new(&entry.folder))) != here;
            let of_copy = self.store.place_in_copy(&entry.folder)?;
            let is_other_side = is_elsewhere && (here_is_copy || of_copy.is_some());
            let is_of_copy =
                of_copy.is_some_and(|of| name_of(&root_of(Path::new(&of.in_project))) == here);
            is_out.insert(
                entry.folder.clone(),
                [is_other_side, is_elsewhere && is_of_copy],
            );
        }
        entries.retain(|entry| {
            let [is_other_side, is_of_copy] = is_out[&entry.folder];
            let is_by_mirk = Note::of(&entry.task_id) == Some(Note::Files);
            !(is_of_copy || is_other_side && is_by_mirk)
        });
        Ok(())
    }

    /// What a copy and its project had in common before each of these entries that changed it, the last
    /// one first, with the files of the entry. Files in another folder are not written.
    fn grounds_before(
        &self,
        thread_id: &str,
        place: &Place,
        entries: &[TurnChanges],
    ) -> Result<Vec<GroundThen>> {
        let mut thens = Vec::new();
        for entry in entries.iter().rev() {
            let root = || root_of(Path::new(&entry.folder));
            if Note::of(&entry.task_id) != Some(Note::Files)
                || name_of(&root()) != name_of(&place.root)
            {
                continue;
            }
            let write = self.store.file_write(thread_id, &entry.task_id)?;
            if let Some(then) = write.and_then(|write| write.note.copy) {
                let names = entry.files.iter().map(|file| file.path.clone());
                thens.push((then, names.collect()));
            }
        }
        Ok(thens)
    }

    /// What would be done. Writes nothing.
    pub(crate) async fn plan_restore(
        &self,
        thread: &ChatThreadSummary,
        at: &At,
    ) -> Result<Plan, Refused> {
        let place = self.restore_place(thread, at)?;
        let [blocked_by, running] =
            self.busy_in(&place_of(None, &place.root), &thread.thread_id)?;
        let (plan, _) = self.look_at_restore(thread, at, &place).await?;
        Ok(Plan {
            blocked_by,
            running,
            ..plan
        })
    }

    async fn look_at_restore(
        &self,
        thread: &ChatThreadSummary,
        at: &At,
        place: &Place,
    ) -> Result<(Plan, Since), Refused> {
        let mut since = self.since(thread, at)?;
        if !since.is_undo {
            self.leave_out_elsewhere(&mut since.entries, place)?;
        }
        let sorted = self.sort_by_file(thread, place, &since)?;
        let archive = |mark: &str| self.archive_of(&thread.thread_id, mark);
        let (all, unseen) = tokio::join!(
            restore_files::plan(&place.root, sorted.candidates, archive),
            restore_files::not_shown(&place.root, &place.prefix, &sorted.unlisted),
        );
        let mut all = all.map_err(|TooMuch| Refused {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            ..Refused::new(
                "too_large",
                "These files are too large to restore together.",
            )
        })?;
        all.left.extend(sorted.left);
        let unseen = unseen
            .iter()
            .map(|path| restore::seen_from(&place.prefix, path));
        all.left.extend(unseen.map(|name| (name, Why::Unseen)));
        all.keep_moved(&sorted.moved_from);

        let mut notes = Vec::new();
        let base = since.entries.first().and_then(|entry| entry.base.as_ref());
        if let Some(base) = base.filter(|_| !all.files.is_empty()) {
            let now = restore_files::head_of(&place.root).await;
            if now.is_some_and(|now| now != *base) {
                notes.push(
                    "There are new commits since then. They stay in Git, and the restored files \
                     show up there as changed.",
                );
            }
        }
        let is_known = |entry: &TurnChanges| {
            !matches!(entry.sight, Sight::None | Sight::Partly)
                && entry.count <= saved_changes::count(&entry.files)
        };
        let knows_all = since.entries.iter().all(is_known);
        // An empty list would look as if nothing had changed.
        let is_empty = all.files.is_empty() && all.left.is_empty();
        // Without Git nobody can say whether an answer changed these.
        let mut unlisted = sorted.unlisted.iter();
        let has_unlisted = unlisted.any(|path| place.root.join(path).is_file());
        let is_unknown = !knows_all || has_unlisted || since.entries.is_empty();
        let is_unknown = is_unknown || since.has_answers_elsewhere;
        if is_empty && is_unknown && !since.is_undo && !place.root.join(".git").exists() {
            let words = "Mirk can restore files only in projects with Git.";
            return Err(Refused::new("no_git", words));
        }
        if !knows_all {
            notes.push(
                "Mirk could not follow one of the answers completely, so there may be more \
                 changed files.",
            );
        }
        if since.has_answers_elsewhere {
            notes.push("Mirk does not know what earlier or imported answers changed.");
        }
        let files = all.files.iter().map(|file| FileOfPlan {
            path: file.name.clone(),
            what: file.what,
            doubt: file.doubt.as_ref().map(Doubt::words),
        });
        let plan = Plan {
            stamp: all.stamp(),
            title: since.title.clone(),
            files: files.collect(),
            left: all.left.iter().map(LeftFile::from).collect(),
            notes,
            blocked_by: Vec::new(),
            running: Vec::new(),
            all,
            knows_all: knows_all && !since.has_answers_elsewhere,
        };
        Ok((plan, since))
    }

    /// Does it. Nothing is written when this is refused.
    pub(crate) async fn restore_files(
        &self,
        thread: &ChatThreadSummary,
        at: &At,
        go: Go,
    ) -> Result<Done, Refused> {
        // What comes out of the project now is work that only the copy has.
        let at_work = self.hold_copy_of(&thread.thread_id)?;
        let chat = thread.copy.as_ref().map(|_| thread.thread_id.clone());
        let writing = match self.agree(thread, at, go).await? {
            Agreed::Write(writing) => writing,
            Agreed::Nothing { undone, knows_all } => {
                drop(at_work);
                self.look_at_copy_later(chat);
                return Ok(Done {
                    undone,
                    is_whole: knows_all,
                    knows_all,
                    ..Done::default()
                });
            }
        };
        let (writing, hold) = *writing;
        let state = self.clone();
        // It goes on when the page is closed.
        let done = tokio::spawn(async move {
            let (writer, thread_id) = (state.clone(), writing.thread.thread_id.clone());
            let done = tokio::task::spawn_blocking(move || writer.write_files(writing)).await;
            let done = done.map_err(anyhow::Error::from)??;
            if let Some(task) = &done.task {
                state.grounds_go_back(&thread_id, task).await;
            }
            // Until now nothing may come out of the copy: it would count with what was before.
            drop((hold, at_work));
            state.look_at_copy_later(chat);
            Ok(done)
        });
        done.await.map_err(anyhow::Error::from)?
    }

    /// Other files are missing in the project now. Nobody waits for the number of them.
    fn look_at_copy_later(&self, chat: Option<String>) {
        let (Some(chat), state) = (chat, self.clone()) else {
            return;
        };
        drop(tokio::spawn(async move {
            if let Err(why) = state.look_at_copy(&chat).await {
                debug!("Looking at a copy after a restore failed: {}", why.words);
            }
        }));
    }

    /// Holds the folder, and looks whether what the person agreed to is still what would be done.
    async fn agree(&self, thread: &ChatThreadSummary, at: &At, go: Go) -> Result<Agreed, Refused> {
        let place = self.restore_place(thread, at)?;
        let name = place_of(None, &place.root);
        let hold = self.folders.files(&name, &thread.thread_id);
        let [blocked_by, running] = self.busy_in(&name, &thread.thread_id)?;
        // While it is held, the chat itself is in that list.
        let has_agent = blocked_by.iter().any(|busy| busy.kind == Busy::Agent);
        let (plan, since) = self.look_at_restore(thread, at, &place).await?;
        let hold = match hold {
            Ok(hold) if !has_agent => hold,
            hold => {
                let is_held = hold.is_ok();
                let by_agents = |busy: &Blocker| busy.kind == Busy::Agent || !is_held;
                let plan = Plan {
                    blocked_by: blocked_by.into_iter().filter(by_agents).collect(),
                    running,
                    ..plan
                };
                let words = "An agent is working in this folder.";
                return Err(Refused::new("busy", words).with(plan));
            }
        };
        let plan = plan.for_go(&go)?;
        let undoes = match at {
            At::Undo(task) => Some(task.clone()),
            At::Message(_) | At::Version(_) => None,
        };
        let mut grounds = self.grounds_before(&thread.thread_id, &place, &since.entries)?;
        if plan.all.files.is_empty() && plan.all.left.is_empty() {
            // Somebody took the files back by hand. The copy has to know that too.
            for (then, names) in &grounds {
                if !self.ground_goes_back(then, names).await {
                    return Err(Refused::new(
                        "not_noted",
                        "The files are as they were, but Mirk could not note it. Try again.",
                    ));
                }
            }
            if let Some(task) = &undoes {
                self.store.mark_undone(&thread.thread_id, task)?;
                self.tell_chat_changed(thread);
            }
            return Ok(Agreed::Nothing {
                undone: undoes,
                knows_all: plan.knows_all,
            });
        }
        let mut stay: Vec<String> = plan.all.left.iter().map(|(name, _)| name.clone()).collect();
        let (mut names, mut swaps) = (Vec::new(), Vec::new());
        for file in plan.all.files {
            if file.doubt.is_none() || go.also.contains(&file.name) {
                names.push(file.name);
                swaps.push(file.swap);
            } else {
                stay.push(file.name);
            }
        }
        if swaps.is_empty() {
            return Err(Refused::new("nothing", "No file was chosen."));
        }
        let (aim, planned) = match at {
            At::Undo(_) => (Aim::Undo, swaps.len() + stay.len()),
            At::Message(_) => (Aim::Message, swaps.len()),
            At::Version(_) => (Aim::Version, swaps.len()),
        };
        // Files that were like that already count as taken back.
        for (_, names) in &mut grounds {
            names.retain(|name| !stay.contains(name));
        }
        let copy = match grounds.first() {
            Some((then, _)) => self.store.project_copy(&then.id)?,
            None => None,
        };
        let note = FilesNote {
            aim,
            planned: planned as u32,
            copy: copy.map(|copy| CopyThen {
                id: copy.id,
                ground: copy.ground,
            }),
            message_id: since.message_id,
            title: since.title,
            ..FilesNote::default()
        };
        let writing = Writing {
            thread: thread.clone(),
            folder: place.folder,
            root: place.root,
            since: since.at,
            note,
            undoes,
            grounds,
            names,
            swaps,
            knows_all: plan.knows_all,
            stay,
        };
        Ok(Agreed::Write(Box::new((writing, hold))))
    }

    /// Saves what lies there now, and notes what will be written. After this a crash is settled at the
    /// next start.
    fn begin_writing(&self, writing: &Writing) -> Result<Begun, Refused> {
        let Writing {
            thread,
            names,
            swaps,
            ..
        } = writing;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let task = format!("{}{id}", Note::FILES);
        let not_saved = || Refused {
            status: StatusCode::INSUFFICIENT_STORAGE,
            ..Refused::new(
                "not_saved",
                "Mirk could not save a copy of the present files, so nothing was changed. Is the \
                 disk full?",
            )
        };
        let mark = self.write_archive(&thread.thread_id, true, |file| {
            saved_changes::write_swaps(swaps, file)
        });
        let mark = mark.ok_or_else(not_saved)?;
        let files = saved_changes::rows_of_swaps(swaps, names);
        let entry = TurnChanges {
            task_id: task.clone(),
            at: Utc::now().to_rfc3339(),
            folder: writing.folder.clone(),
            sight: Sight::None,
            base: None,
            mark: Some(mark),
            count: saved_changes::count(&files),
            files,
        };
        let write = FileWrite {
            thread_id: thread.thread_id.clone(),
            task_id: task,
            state: WriteState::Writing,
            note: writing.note.clone(),
            undoes: writing.undoes.clone(),
            grounds: writing.grounds.clone(),
        };
        match self.store.begin_file_write(&write, &entry) {
            Ok(true) => Ok(Begun { id, entry, write }),
            Ok(false) => {
                self.forget_changes(&thread.thread_id);
                Err(Refused::not_found("Thread not found"))
            }
            Err(err) => {
                warn!("Could not note which files are written: {err:#}");
                self.remove_archive(&entry, &thread.thread_id);
                Err(not_saved())
            }
        }
    }

    fn remove_archive(&self, entry: &TurnChanges, thread_id: &str) {
        let mark = entry.mark.as_deref();
        if let Some(archive) = mark.and_then(|mark| self.archive_of(thread_id, mark)) {
            let _ = std::fs::remove_file(archive);
        }
    }

    pub(crate) fn write_files(&self, writing: Writing) -> Result<Done, Refused> {
        let Begun {
            id,
            entry,
            mut write,
        } = self.begin_writing(&writing)?;
        let (thread, names) = (&writing.thread, &writing.names);
        let results = file_swap::swap(&writing.root, &id[..8], &writing.swaps, writing.since);
        let mut done = HashSet::new();
        for (nr, result) in results.iter().enumerate() {
            if let Err(why) = result {
                write.note.left.push((names[nr].clone(), *why));
            } else {
                done.insert(nr as u32);
            }
        }
        if done.is_empty() {
            self.store
                .forget_file_write(&thread.thread_id, &write.task_id)?;
            self.remove_archive(&entry, &thread.thread_id);
            let why = write.note.left.first();
            let why = why.map(|(name, why)| format!("{name}: {}", why.words()));
            let words = format!("No file was changed. {}", why.unwrap_or_default());
            return Err(Refused::new("failed", words));
        }
        let not_done: Vec<LeftFile> = write.note.left.iter().map(LeftFile::from).collect();
        let written = (0..).zip(names).filter(|(nr, _)| done.contains(nr));
        let written = written.map(|(_, name)| name.clone()).collect();
        write.state = WriteState::Done;
        let ended = self.end_writing(&mut write, &entry, &done, &done, &writing.stay);
        if let Err(err) = ended {
            warn!("Could not note which files were written: {err:#}");
            return Err(Refused {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                ..Refused::new(
                    "not_noted",
                    "The files were written, but Mirk could not note it. Start Mirk again to see it \
                     in the chat, with Undo.",
                )
            });
        }
        self.tell_chat_changed(thread);
        let is_whole = write.note.done == write.note.planned;
        Ok(Done {
            task: Some(write.task_id),
            done: write.note.done,
            deleted: write.note.deleted,
            is_whole: writing.knows_all && writing.stay.is_empty() && not_done.is_empty(),
            knows_all: writing.knows_all,
            not_done,
            written,
            undone: write.undoes.filter(|_| is_whole),
        })
    }

    /// Notes what was written, for the page and for the agent. `kept`: the files that were written, or
    /// may have been. `stay`: what else is not as it was.
    fn end_writing(
        &self,
        write: &mut FileWrite,
        entry: &TurnChanges,
        done: &HashSet<u32>,
        kept: &HashSet<u32>,
        stay: &[String],
    ) -> Result<()> {
        let is_done = |file: &&SavedFile| done.contains(&file.nr);
        let (files, not_done): (Vec<_>, Vec<_>) = entry.files.iter().partition(is_done);
        let not_done: HashSet<&str> = not_done.iter().map(|file| file.path.as_str()).collect();
        let files = files.into_iter();
        let (deleted, back): (Vec<_>, Vec<_>) = files.partition(|file| file.sums[1].is_none());
        let note = &mut write.note;
        (note.done, note.deleted) = (done.len() as u32, deleted.len() as u32);
        note.is_broken = write.state == WriteState::Broken;
        let names = |files: &[&SavedFile]| -> Vec<String> {
            files.iter().map(|file| file.path.clone()).collect()
        };
        for (_, taken_back) in &mut write.grounds {
            taken_back.retain(|name| !not_done.contains(name.as_str()));
        }
        write.grounds.retain(|(_, names)| !names.is_empty());
        let failed = note.left.iter().map(|(name, _)| name.clone());
        let stay: Vec<String> = failed.chain(stay.iter().cloned()).collect();
        let text = words_for_agent(note, &names(&back), &names(&deleted), &stay);
        note.left.truncate(MOST_NAMES);
        let message = ChatMessageRecord {
            work: Some(AnswerWork {
                by_mirk: Some(Box::new(note.clone())),
                ..AnswerWork::of(&write.task_id)
            }),
            ..MirkStore::note_of(&write.thread_id, write.task_id.clone(), "assistant", text)
        };
        let is_whole = note.done == note.planned;
        self.store.end_file_write(write, kept, &message)?;
        if let Some(task) = write.undoes.as_ref().filter(|_| is_whole) {
            self.store.mark_undone(&write.thread_id, task)?;
        }
        Ok(())
    }

    /// Mirk ended while it wrote files. Looks at what was done, and writes no file itself: the person
    /// may have gone on with them since. Until that is known, no answer begins there.
    pub(crate) fn settle_file_writes(&self) {
        let open = match self.store.open_file_writes() {
            Ok(open) => open,
            Err(err) => return warn!("Reading which files were written failed: {err:#}"),
        };
        for write in open {
            let entry = self
                .store
                .changes_in(&write.thread_id, Some(&write.task_id));
            let entry = entry.map(|mut entries| entries.pop());
            let Ok(Some(entry)) = entry else { continue };
            let place = place_of(None, Path::new(&entry.folder));
            let hold = self.folders.files(&place, &write.thread_id).ok();
            let state = self.clone();
            drop(tokio::spawn(async move {
                let _hold = hold;
                if let Err(err) = state.settle_open_write(write, entry).await {
                    warn!("Could not find out which files were written: {err:#}");
                }
            }));
        }
    }

    /// As when Mirk ends after the files were written, and before anything was noted.
    #[cfg(test)]
    pub(crate) async fn restore_until_the_note(&self, thread: &ChatThreadSummary, at: &At) {
        let plan = self.plan_restore(thread, at).await.ok().unwrap();
        let go = Go {
            stamp: Some(plan.stamp.clone()),
            also: plan.files.iter().map(|file| file.path.clone()).collect(),
            only_if_clean: false,
        };
        let Ok(Agreed::Write(writing)) = self.agree(thread, at, go).await else {
            panic!("nothing to write");
        };
        let writing = &writing.0;
        let begun = self.begin_writing(writing).ok().unwrap();
        file_swap::swap(&writing.root, &begun.id[..8], &writing.swaps, writing.since);
    }

    async fn settle_open_write(&self, write: FileWrite, entry: TurnChanges) -> Result<()> {
        let (thread_id, task) = (write.thread_id.clone(), write.task_id.clone());
        if write.state == WriteState::Writing {
            let state = self.clone();
            let settled =
                tokio::task::spawn_blocking(move || state.settle_file_write(write, &entry)).await;
            settled??;
        }
        self.grounds_go_back(&thread_id, &task).await;
        Ok(())
    }

    /// After files of the chat were written back: what its copy and the project have in common goes back
    /// with them. What does not work now is tried again at the next start.
    async fn grounds_go_back(&self, thread_id: &str, task: &str) {
        let write = self.store.file_write(thread_id, task).ok().flatten();
        let Some(write) =
            write.filter(|write| write.state != WriteState::Writing && !write.grounds.is_empty())
        else {
            return;
        };
        let mut are_back = true;
        for (then, names) in &write.grounds {
            are_back &= self.ground_goes_back(then, names).await;
        }
        if are_back {
            if let Err(err) = self.store.grounds_are_back(thread_id, task) {
                warn!("Noting that a copy knows what was taken back failed: {err:#}");
            }
        }
    }

    fn settle_file_write(&self, mut write: FileWrite, entry: &TurnChanges) -> Result<()> {
        let folder = Path::new(&entry.folder);
        if !folder.is_dir() {
            // It may be on a disk that is not there now.
            return Ok(());
        }
        let place = Place::of(folder);
        let paths: Vec<String> = entry
            .files
            .iter()
            .map(|file| place.inside(&file.path).unwrap_or_default())
            .collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let id = write.task_id.trim_start_matches(Note::FILES);
        file_swap::remove_temps(&place.root, id.get(..8).unwrap_or(id), &paths);
        let archive = entry.mark.as_deref();
        let archive = archive.and_then(|mark| self.archive_of(&write.thread_id, mark));
        let mut archive = SavedBytes::open(&archive.unwrap_or_default());
        let most = saved_changes::MOST_OF_ALL as u64;
        let now = file_swap::look_at_all(&place.root, &paths, most);
        // A file that is neither as before nor as wanted was changed after Mirk wrote it, as far as
        // anybody can tell. What stood there before stays within reach.
        let (mut done, mut kept) = (HashSet::new(), HashSet::new());
        for (file, now) in entry.files.iter().zip(now) {
            let mut is_side = |side: usize| match (&now, file.sums[side]) {
                (Found::Nothing, None) => true,
                (Found::File(now), Some(sum)) => match archive.read(file.nr, side) {
                    Some(saved) => now.bytes == saved.bytes,
                    None => saved_changes::sum_of(&now.bytes) == sum,
                },
                _ => false,
            };
            if is_side(1) {
                done.insert(file.nr);
            }
            if done.contains(&file.nr) || !is_side(0) {
                kept.insert(file.nr);
            }
        }
        if kept.is_empty() {
            self.store
                .forget_file_write(&write.thread_id, &write.task_id)?;
        } else {
            write.state = match done.len() == entry.files.len() {
                true => WriteState::Done,
                false => WriteState::Broken,
            };
            let rest = entry.files.iter().filter(|file| !done.contains(&file.nr));
            let rest: Vec<String> = rest.map(|file| file.path.clone()).collect();
            self.end_writing(&mut write, entry, &done, &kept, &rest)?;
        }
        if let Some(thread) = self.store.get_thread(&write.thread_id)? {
            self.tell_chat_changed(&thread);
        }
        Ok(())
    }
}

struct Begun {
    id: String,
    entry: TurnChanges,
    write: FileWrite,
}

enum Agreed {
    /// Everything is as wanted.
    Nothing {
        /// The task of Mirk that is taken back by that.
        undone: Option<String>,
        knows_all: bool,
    },
    /// No agent begins there as long as the hold is kept.
    Write(Box<(Writing, Hold)>),
}

/// Everything that is needed to write.
pub(crate) struct Writing {
    pub thread: ChatThreadSummary,
    /// The folder that the names are seen from.
    pub folder: String,
    pub root: PathBuf,
    pub since: SystemTime,
    pub note: FilesNote,
    pub undoes: Option<String>,
    pub grounds: Vec<GroundThen>,
    pub names: Vec<String>,
    pub swaps: Vec<Swap>,
    /// Files that are not as they were, and stay so.
    pub stay: Vec<String>,
    /// Mirk saw everything that was changed since.
    pub knows_all: bool,
}

/// The agent reads this with the next message.
fn words_for_agent(
    note: &FilesNote,
    back: &[String],
    deleted: &[String],
    stay: &[String],
) -> String {
    let title = &note.title;
    let mut text = match note.aim {
        Aim::Undo => {
            "The files were put back as they were before Mirk last wrote them.".to_string()
        }
        Aim::Version => "The files were put back as they were at the end of this version of the \
                         chat."
            .to_string(),
        Aim::Bring => "The user added your work from this copy to the project.".to_string(),
        Aim::Join => "The files of the project as they are now came into this copy.".to_string(),
        Aim::Message => {
            format!("The files were put back as they were before the message \"{title}\".")
        }
    };
    let [is_back, is_not] = match note.aim {
        Aim::Bring => ["Added or changed there", "Not added"],
        Aim::Join => ["Changed", "Not changed"],
        _ => ["Back", "Not put back"],
    };
    if note.aim != Aim::Bring {
        text.push_str(" Read a file again before you edit it.");
    }
    for (what, names) in [(is_back, back), ("Deleted", deleted), (is_not, stay)] {
        if names.is_empty() {
            continue;
        }
        let shown = &names[..names.len().min(MOST_NAMES)];
        text.push_str(&format!("\n{what}: {}", shown.join(", ")));
        if names.len() > shown.len() {
            text.push_str(&format!(" and {} more", names.len() - shown.len()));
        }
    }
    text
}

// ---------------------------------------------------------------------------------------------
// HTTP

#[derive(Deserialize)]
pub(crate) struct Wanted {
    message: Option<String>,
    version: Option<String>,
    undo: Option<String>,
}

impl Wanted {
    fn at(self) -> Result<At, Refused> {
        match (self.message, self.version, self.undo) {
            (Some(message), None, None) => Ok(At::Message(message)),
            (None, Some(version), None) => Ok(At::Version(version)),
            (None, None, Some(task)) => Ok(At::Undo(task)),
            _ => Err(Refused::bad_request("Name a message, or what to undo.")),
        }
    }
}

pub(crate) fn thread_in(state: &AppState, thread_id: &str) -> Result<ChatThreadSummary, Refused> {
    let thread = state.store.get_thread(thread_id)?;
    thread.ok_or_else(|| Refused::not_found("Thread not found"))
}

pub(crate) async fn plan_handler(
    AxumPath(thread_id): AxumPath<String>,
    Query(wanted): Query<Wanted>,
    State(state): State<AppState>,
) -> Result<Json<Plan>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    Ok(Json(state.plan_restore(&thread, &wanted.at()?).await?))
}

#[derive(Deserialize)]
pub(crate) struct RestoreBody {
    #[serde(flatten)]
    wanted: Wanted,
    stamp: Option<String>,
    #[serde(default)]
    also: HashSet<String>,
    #[serde(default)]
    only_if_clean: bool,
}

pub(crate) async fn restore_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(body): Json<RestoreBody>,
) -> Result<Json<Done>, Refused> {
    let thread = thread_in(&state, &thread_id)?;
    let at = body.wanted.at()?;
    if body.stamp.is_none() && !body.only_if_clean {
        return Err(Refused::bad_request("The stamp of the list is missing."));
    }
    let go = Go {
        stamp: body.stamp,
        also: body.also,
        only_if_clean: body.only_if_clean,
    };
    // A page that is closed meanwhile does not stop it.
    let run = tokio::spawn(async move { state.restore_files(&thread, &at, go).await });
    Ok(Json(run.await.map_err(anyhow::Error::from)??))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::Keeper;
    use mirk_bridge::providers::{changes_of_turn, WorkingTreeSnapshot};
    use mirk_core::steps::{StepKind, StepState, TurnStep};
    use mirk_store::StepRow;
    use std::fs;

    /// A chat in the folder `app` of a repository.
    struct Chat {
        state: AppState,
        home: PathBuf,
        root: PathBuf,
    }

    impl Drop for Chat {
        fn drop(&mut self) {
            // The database is still open.
            self.state.store = MirkStore::open_in_memory().unwrap();
            let _ = fs::remove_dir_all(&self.home);
        }
    }

    type Files = BTreeMap<String, Vec<u8>>;

    impl Chat {
        /// `None` without git.
        fn new(autocrlf: &str) -> Option<Self> {
            let home = std::env::temp_dir().join(format!("mirk-re-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(home.join("shop/app")).unwrap();
            let store = MirkStore::open(home.join("mirk.db")).unwrap();
            let chat = Self {
                state: AppState::new(DaemonMode::Local, store).with_allowed_root(&home),
                root: home.join("shop"),
                home,
            };
            chat.git(&["init", "-q"])?;
            chat.git(&["config", "core.autocrlf", autocrlf])?;
            chat.git(&["config", "gc.auto", "0"])?;
            chat.chat("t", "Chat", "shop/app");
            Some(chat)
        }

        fn chat(&self, id: &str, title: &str, folder: &str) {
            let folder = self.home.join(folder);
            let store = &self.state.store;
            store.create_thread(id, "F", title).unwrap();
            let folder = folder.to_string_lossy();
            store.set_thread_working_dir(id, &folder).unwrap();
        }

        fn git(&self, args: &[&str]) -> Option<String> {
            let mut git = std::process::Command::new("git");
            git.args(["-c", "user.name=T", "-c", "user.email=t@example.com"]);
            git.args(["-c", "commit.gpgsign=false"]);
            let out = git.args(args).current_dir(&self.root).output().ok()?;
            assert!(out.status.success(), "{args:?}: {out:?}");
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }

        fn commit(&self) {
            self.git(&["add", "-A"]).unwrap();
            self.git(&["commit", "-qm", "x", "--allow-empty"]).unwrap();
        }

        fn put(&self, path: &str, text: Option<&[u8]>) {
            let file = self.root.join(path);
            match text {
                Some(text) => {
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    fs::write(file, text).unwrap();
                }
                None => drop(fs::remove_file(file)),
            }
        }

        fn write(&self, path: &str, text: &str) {
            self.put(path, Some(text.as_bytes()));
        }

        /// All files but git's own.
        fn files(&self) -> Files {
            fn add(folder: &Path, name: &str, files: &mut Files) {
                for entry in fs::read_dir(folder).unwrap().flatten() {
                    let name = format!("{name}{}", entry.file_name().to_string_lossy());
                    if entry.path().is_dir() {
                        if name != ".git" {
                            add(&entry.path(), &format!("{name}/"), files);
                        }
                    } else {
                        files.insert(name, fs::read(entry.path()).unwrap());
                    }
                }
            }
            let mut files = Files::new();
            add(&self.root, "", &mut files);
            files
        }

        fn text(&self, path: &str) -> Option<String> {
            let bytes = self.files().remove(path)?;
            Some(String::from_utf8(bytes).unwrap())
        }

        fn thread(&self, id: &str) -> ChatThreadSummary {
            self.state.store.get_thread(id).unwrap().unwrap()
        }

        /// A message in the chat `id`, and the answer to it, which does `work`. Its steps name `named`.
        async fn answer(&self, id: &str, task: &str, named: &[&str], work: impl FnOnce()) {
            let store = &self.state.store;
            let note =
                |message, role, text: &str| MirkStore::note_of(id, message, role, text.into());
            let asked = note(format!("user-{task}"), "user", &format!("Do {task}"));
            store.append_message(&asked).unwrap();
            let thread = self.thread(id);
            let folder = self.state.thread_working_dir(&thread).unwrap();
            let place = place_of(None, &folder);
            let hold = self
                .state
                .folders
                .enter(&place, id, folders::Use::Works, false, |_, _| {});
            let keeper = Keeper::new(&self.state, &thread, task, &folder, hold.await);
            let before = WorkingTreeSnapshot::take(&folder).await;
            keeper.begins(before.as_ref().and_then(WorkingTreeSnapshot::commit));
            work();
            keeper
                .add(changes_of_turn(before.as_ref(), &folder).await)
                .await;
            let rows = named.iter().zip(1..).map(|(name, seq)| StepRow {
                step: TurnStep {
                    seq,
                    parent: None,
                    who: String::new(),
                    kind: StepKind::Edit,
                    title: name.to_string(),
                    path: (!name.contains([',', ':'])).then(|| name.to_string()),
                    state: StepState::Done,
                    exit_code: None,
                    ms: None,
                },
                output: None,
            });
            let rows: Vec<_> = rows.collect();
            store.save_steps(id, task, &rows).unwrap();
            let mut answer = note(task.to_string(), "assistant", "Done.");
            answer.work = Some(AnswerWork::of(task));
            store.append_message(&answer).unwrap();
        }

        async fn plan(&self, at: &At) -> Plan {
            self.state
                .plan_restore(&self.thread("t"), at)
                .await
                .unwrap()
        }

        async fn restore(&self, at: &At, go: Go) -> Result<Done, Refused> {
            self.state.restore_files(&self.thread("t"), at, go).await
        }

        /// What is listed: the name, what would be done, and why it needs a word.
        async fn list(&self, at: &At) -> Vec<(String, restore::What, Option<String>)> {
            let plan = self.plan(at).await;
            let files = plan.files.into_iter();
            files
                .map(|file| (file.path, file.what, file.doubt))
                .collect()
        }

        fn note(&self, task: &str) -> ChatMessageRecord {
            let messages = self.state.store.list_messages("t").unwrap();
            let note = messages.into_iter().find(|m| m.message_id == task);
            note.unwrap()
        }

        fn files_note(&self, task: &str) -> FilesNote {
            *self.note(task).work.unwrap().by_mirk.unwrap()
        }
    }

    fn before(task: &str) -> At {
        At::Message(format!("user-{task}"))
    }

    fn all_of(plan: &Plan) -> Go {
        Go {
            stamp: Some(plan.stamp.clone()),
            also: plan.files.iter().map(|file| file.path.clone()).collect(),
            only_if_clean: false,
        }
    }

    /// Its files were not at the top of the repository, where others have the same names.
    #[tokio::test]
    async fn what_was_in_a_folder_that_is_gone_is_not_looked_for_elsewhere() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        for path in ["app/package.json", "package.json", "docs/x.md"] {
            chat.write(path, "1\n");
        }
        chat.write(".gitignore", ".env\n");
        chat.commit();
        let names = ["package.json", "new.js", "../docs/x.md", "../docs/y.md"];
        chat.answer("t", "t1", &names, || {
            chat.write("app/package.json", "2\n");
            chat.write("app/new.js", "new\n");
            chat.write("docs/x.md", "2\n");
            chat.write("docs/y.md", "new\n");
        })
        .await;
        chat.answer("t", "t2", &[".env"], || chat.write("app/.env", "KEY=1\n"))
            .await;
        chat.chat("o", "Other", "shop/docs");
        chat.answer("o", "o1", &["x.md"], || chat.write("docs/x.md", "3\n"))
            .await;

        // Another chat worked in the folder that is gone now.
        fs::remove_file(chat.root.join("docs/x.md")).unwrap();
        fs::rename(chat.root.join("docs"), chat.root.join("texts")).unwrap();
        let list = chat.list(&before("t1")).await;
        let words = |name: &str| {
            let file = list.iter().find(|(path, ..)| path == name).unwrap();
            file.2.clone()
        };
        assert_eq!(words("package.json"), None);
        assert!(words("../docs/x.md").unwrap().contains("Other"));

        // And now this chat does.
        fs::rename(chat.root.join("texts"), chat.root.join("docs")).unwrap();
        fs::rename(chat.root.join("app"), chat.root.join("store")).unwrap();
        let folder = chat.root.join("store");
        let store = &chat.state.store;
        store
            .set_thread_working_dir("t", &folder.to_string_lossy())
            .unwrap();
        let plan = chat.plan(&before("t1")).await;
        assert!(plan.files.is_empty(), "{:?}", plan.files);
        let left = |plan: &Plan| {
            let left = plan.all.left.iter().map(|(name, why)| {
                let name = name.rsplit_once("shop/").map_or(&**name, |(_, name)| name);
                (name.to_string(), *why)
            });
            left.collect::<HashSet<_>>()
        };
        let hidden = |name: &str| (name.to_string(), Why::Unseen);
        let [a, b, c, _] = names.map(|name| (format!("app/{name}"), Why::OtherFolder));
        // Git looks for new files only in the folder of the chat.
        let expected = [a, b, c, hidden("../docs/y.md"), hidden("../app/.env")];
        assert_eq!(left(&plan), expected.into());
        // Git does not show what this answer wrote, and that does not get lost.
        let plan = chat.plan(&before("t2")).await;
        assert_eq!(left(&plan), [hidden("../app/.env")].into());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_behind_a_link_is_the_one_that_git_shows() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        let link = |to: &str, name: &str| {
            std::os::unix::fs::symlink(to, chat.root.join(name)).unwrap();
        };
        chat.write("shared/a.txt", "1\n");
        chat.write(".gitignore", ".env\n");
        fs::create_dir_all(chat.home.join("outside")).unwrap();
        fs::create_dir_all(chat.root.join("app")).unwrap();
        link("../shared", "app/shared");
        link("../../outside", "app/out");
        chat.commit();
        let named = ["shared/a.txt", "out/b.txt", ".env"];
        chat.answer("t", "t1", &named, || {
            chat.write("app/shared/a.txt", "2\n");
            chat.write("app/out/b.txt", "b\n");
            chat.write("app/.env", "A=1\n");
        })
        .await;
        let plan = chat.plan(&before("t1")).await;
        let files = plan.files.iter().map(|file| (&*file.path, &file.doubt));
        assert_eq!(files.collect::<Vec<_>>(), [("../shared/a.txt", &None)]);
        let left = plan.all.left.iter().map(|(name, why)| (&**name, *why));
        let expected = [(".env", Why::Unseen), ("out/b.txt", Why::Unseen)];
        assert_eq!(left.collect::<Vec<_>>(), expected);
    }

    #[tokio::test]
    async fn files_go_back_and_forth() {
        let Some(chat) = Chat::new("true") else {
            return;
        };
        chat.write("app/a.txt", "one\r\n");
        chat.write("app/gone.txt", "was here\r\n");
        chat.write("docs/x.md", "x\r\n");
        chat.commit();
        chat.write("app/own.txt", "not committed\r\n");
        let start = chat.files();
        let named = ["a.txt, gone.txt", "new/b.txt", "own.txt"];
        let docs = chat.root.join("docs/x.md").to_string_lossy().into_owned();
        chat.answer("t", "t1", &[&named[..], &[&docs]].concat(), || {
            chat.write("app/a.txt", "two\r\n");
            chat.write("app/new/b.txt", "b\r\n");
            chat.write("app/own.txt", "changed\r\n");
            chat.write("docs/x.md", "y\r\n");
            chat.put("app/gone.txt", None);
        })
        .await;
        let middle = chat.files();
        chat.answer("t", "t2", &["a.txt"], || {
            chat.write("app/a.txt", "three\r\n");
            chat.commit();
        })
        .await;
        let end = chat.files();

        use restore::What::{Back, Delete, New};
        let plan = chat.plan(&before("t1")).await;
        let files = plan.files.iter().map(|file| (&*file.path, file.what));
        let expected = [
            ("a.txt", Back),
            ("gone.txt", New),
            ("new/b.txt", Delete),
            ("own.txt", Back),
            ("../docs/x.md", Back),
        ];
        assert_eq!(files.collect::<Vec<_>>(), expected);
        assert!(plan.files.iter().all(|file| file.doubt.is_none()));
        assert_eq!((plan.title.as_str(), plan.left.len()), ("Do t1", 0));
        assert!(plan.notes[0].starts_with("There are new commits"));
        assert_eq!(chat.files(), end, "nothing is written yet");

        // Only the last answer, then all of them.
        let clean = || Go {
            only_if_clean: true,
            ..Go::default()
        };
        let one = chat.restore(&before("t2"), clean()).await.unwrap();
        assert_eq!((one.done, chat.files()), (1, middle.clone()));
        let all = chat.restore(&before("t1"), clean()).await.unwrap();
        assert_eq!((all.done, all.deleted), (5, 1));
        assert_eq!(chat.files(), start);
        assert!(!chat.root.join("app/new").exists());
        let task = all.task.unwrap();
        let note = chat.files_note(&task);
        assert_eq!((note.done, note.planned, note.deleted), (5, 5, 1));
        let words = chat.note(&task).content;
        assert!(words.contains("before the message \"Do t1\""), "{words}");
        assert!(words.contains("\nDeleted: new/b.txt"), "{words}");

        // Twice does nothing, and each of them can be undone.
        let again = chat.restore(&before("t1"), clean()).await.unwrap();
        assert!(again.task.is_none());
        let undo = At::Undo(task.clone());
        let undone = chat.restore(&undo, clean()).await.unwrap();
        assert_eq!(chat.files(), middle);
        assert!(chat.files_note(&task).is_undone);
        let refused = chat.restore(&undo, clean()).await.unwrap_err();
        assert_eq!(refused.code, "undone");
        let redo = At::Undo(undone.task.unwrap());
        chat.restore(&redo, clean()).await.unwrap();
        assert_eq!(chat.files(), start);
        assert_eq!(chat.git(&["stash", "list"]).unwrap(), "");
    }

    #[tokio::test]
    async fn what_may_be_of_somebody_else_needs_a_word() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        for name in ["a", "b", "c", "d", "e"] {
            chat.write(&format!("app/{name}.txt"), "old\n");
        }
        chat.commit();
        chat.chat("t9", "Fix the cart", "shop");
        let all = ["a.txt", "b.txt", "c.txt", "d.txt"];
        chat.answer("t", "t1", &all, || {
            for name in ["a", "b", "c", "d", "e"] {
                chat.write(&format!("app/{name}.txt"), "one\n");
            }
        })
        .await;
        chat.write("app/b.txt", "by the person\n");
        chat.answer("t", "t2", &["b.txt"], || chat.write("app/b.txt", "two\n"))
            .await;
        chat.write("app/c.txt", "by the person\n");
        chat.answer("t9", "x1", &["app/d.txt"], || {
            chat.write("app/d.txt", "by the cart\n");
        })
        .await;
        let list = chat.list(&before("t1")).await;
        let doubts: Vec<_> = list.iter().map(|(_, _, doubt)| doubt.as_deref()).collect();
        let expected = [
            None,
            Some("Changed between the answers"),
            Some("Changed since then"),
            Some("Also changed in \"Fix the cart\""),
            Some("Changed while the agent worked. It may be yours."),
        ];
        assert_eq!(doubts, expected);

        let plan = chat.plan(&before("t1")).await;
        let clean = Go {
            only_if_clean: true,
            ..Go::default()
        };
        let refused = chat.restore(&before("t1"), clean).await.unwrap_err();
        assert_eq!((refused.code, refused.plan.is_some()), ("not_clean", true));
        let some = Go {
            also: HashSet::from(["c.txt".to_string()]),
            ..all_of(&plan)
        };
        let done = chat.restore(&before("t1"), some).await.unwrap();
        assert_eq!(done.done, 2);
        let texts = ["a", "b", "c", "d", "e"];
        let texts = texts.map(|name| chat.text(&format!("app/{name}.txt")).unwrap());
        assert_eq!(texts, ["old\n", "two\n", "old\n", "by the cart\n", "one\n"]);
        let words = chat.note(&done.task.unwrap()).content;
        assert!(
            words.ends_with("\nNot put back: b.txt, d.txt, e.txt"),
            "{words}"
        );
    }

    #[tokio::test]
    async fn a_moved_file_does_not_take_the_work_of_the_person_with_it() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        let lines = |last: &str| format!("one\ntwo\nthree\nfour\n{last}\n");
        chat.write("app/Header.tsx", &lines("old"));
        chat.commit();
        chat.write("app/notes.md", &lines("not committed"));
        chat.answer("t", "t1", &["Header.tsx"], || {
            chat.write("app/Header.tsx", &lines("new"));
        })
        .await;
        let mine = lines("by the person");
        chat.write("app/Header.tsx", &mine);
        chat.answer("t", "t2", &["TopBar.tsx", "docs/notes.md"], || {
            chat.put("app/Header.tsx", None);
            chat.write("app/TopBar.tsx", &mine);
            chat.put("app/notes.md", None);
            chat.write("app/docs/notes.md", &lines("not committed"));
        })
        .await;
        use restore::What::{Delete, New};
        let between = || Some("Changed between the answers".to_string());
        let list = chat.list(&before("t1")).await;
        let expected = [
            ("Header.tsx".to_string(), New, between()),
            ("TopBar.tsx".to_string(), Delete, between()),
            ("docs/notes.md".to_string(), Delete, None),
            ("notes.md".to_string(), New, None),
        ];
        assert_eq!(list, expected);

        // The old text of the other one is gone: then the moved file is all there is.
        let entries = chat.state.store.changes_in("t", None).unwrap();
        for mark in entries.iter().filter_map(|entry| entry.mark.as_deref()) {
            fs::remove_file(chat.state.archive_of("t", mark).unwrap()).unwrap();
        }
        let plan = chat.plan(&before("t1")).await;
        let left: Vec<_> = plan.left.iter().map(|file| &*file.path).collect();
        assert_eq!(left, ["docs/notes.md", "notes.md"]);
        assert_eq!(plan.files.len(), 2);
    }

    #[tokio::test]
    async fn what_stays_at_an_undo_can_be_undone_later() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        for name in ["a", "b"] {
            chat.write(&format!("app/{name}.txt"), "old\n");
        }
        chat.commit();
        chat.answer("t", "t1", &["a.txt", "b.txt"], || {
            chat.write("app/a.txt", "one\n");
            chat.write("app/b.txt", "one\n");
        })
        .await;
        let plan = chat.plan(&before("t1")).await;
        let done = chat.restore(&before("t1"), all_of(&plan)).await.unwrap();
        assert_eq!(done.undone, None);
        let task = done.task.unwrap();
        let undo = At::Undo(task.clone());
        chat.write("app/b.txt", "by the person\n");
        let clean = Go {
            only_if_clean: true,
            ..Go::default()
        };
        let refused = chat.restore(&undo, clean).await.unwrap_err();
        assert!(refused.words.starts_with("Some files were changed since"));
        let some = chat.restore(&undo, Go::default()).await.unwrap();
        assert_eq!((some.done, some.undone), (1, None));
        let note = chat.files_note(&some.task.unwrap());
        assert_eq!((note.done, note.planned), (1, 2));
        assert!(!chat.files_note(&task).is_undone);
        assert_eq!(chat.text("app/b.txt").unwrap(), "by the person\n");

        let rest = chat.plan(&undo).await;
        assert_eq!(rest.files.len(), 1);
        let done = chat.restore(&undo, all_of(&rest)).await.unwrap();
        assert_eq!(done.undone.as_ref(), Some(&task));
        assert!(chat.files_note(&task).is_undone);
        assert_eq!(chat.text("app/b.txt").unwrap(), "one\n");
        // And what this wrote over comes back as well.
        let redo = At::Undo(done.task.unwrap());
        chat.restore(&redo, Go::default()).await.unwrap();
        assert_eq!(chat.text("app/b.txt").unwrap(), "by the person\n");
    }

    #[tokio::test]
    async fn a_file_that_was_changed_after_a_crash_keeps_its_undo() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        let names = ["a.txt", "b.txt", "c.txt"];
        for name in names {
            chat.write(&format!("app/{name}"), "old\n");
        }
        chat.commit();
        chat.answer("t", "t1", &names, || {
            for name in names {
                chat.write(&format!("app/{name}"), "one\n");
            }
        })
        .await;
        for (is_first_touched, done) in [(false, 1), (true, 0)] {
            let thread = chat.thread("t");
            let go = all_of(&chat.plan(&before("t1")).await);
            let agreed = chat.state.agree(&thread, &before("t1"), go).await;
            let Ok(Agreed::Write(writing)) = &agreed else {
                panic!("nothing to write");
            };
            let writing = &writing.0;
            let begun = chat.state.begin_writing(writing).unwrap();
            let (root, some) = (&writing.root, &writing.swaps[..2]);
            file_swap::swap(root, &begun.id[..8], some, writing.since);
            drop(agreed);
            // The person goes on with it before Mirk is started again.
            chat.write("app/b.txt", "by the person\n");
            if is_first_touched {
                chat.write("app/a.txt", "by the person\n");
            }
            let task = begun.write.task_id.clone();
            chat.state
                .settle_file_write(begun.write, &begun.entry)
                .unwrap();
            let note = chat.files_note(&task);
            assert_eq!((note.done, note.planned, note.is_broken), (done, 3, true));
            let undo = At::Undo(task);
            let list = chat.list(&undo).await;
            let since = |is_changed: bool| is_changed.then(|| "Changed since then".to_string());
            let back = restore::What::Back;
            let expected = [
                ("a.txt".to_string(), back, since(is_first_touched)),
                ("b.txt".to_string(), back, since(true)),
            ];
            assert_eq!(list, expected);
            let go = all_of(&chat.plan(&undo).await);
            chat.restore(&undo, go).await.unwrap();
            for name in names {
                assert_eq!(chat.text(&format!("app/{name}")).unwrap(), "one\n");
            }
        }
    }

    #[tokio::test]
    async fn files_that_git_does_not_show_are_named() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        chat.write("app/a.txt", "old\n");
        chat.write(".gitignore", ".env\n");
        chat.commit();
        chat.write("app/.env", "A=1\n");
        let named = ["a.txt", ".env", "../docs/new.md", "same.txt"];
        chat.answer("t", "t1", &named, || {
            chat.write("app/a.txt", "one\n");
            chat.write("app/.env", "A=2\n");
            chat.write("docs/new.md", "new\n");
        })
        .await;
        let plan = chat.plan(&before("t1")).await;
        let words = "Git does not show this file";
        let left = ["../docs/new.md", ".env"].map(|path| LeftFile {
            path: path.to_string(),
            words,
        });
        assert_eq!(plan.left, left);
        let done = chat.restore(&before("t1"), all_of(&plan)).await.unwrap();
        let task = done.task.unwrap();
        let told = chat.note(&task).content;
        assert!(
            told.contains("Not put back: ../docs/new.md, .env"),
            "{told}"
        );
        // They hold up no undo: Mirk did not write them.
        let clean = Go {
            only_if_clean: true,
            ..Go::default()
        };
        chat.restore(&At::Undo(task), clean).await.unwrap();
    }

    #[tokio::test]
    async fn another_list_than_the_one_on_the_screen_is_not_written() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        chat.write("app/a.txt", "old\n");
        chat.commit();
        chat.answer("t", "t1", &["a.txt"], || chat.write("app/a.txt", "one\n"))
            .await;
        let plan = chat.plan(&before("t1")).await;
        chat.write("app/a.txt", "by the person\n");
        let refused = chat.restore(&before("t1"), all_of(&plan)).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, "plan_changed");
        let plan = refused.plan.unwrap();
        assert!(plan.files[0].doubt.is_some());
        assert_eq!(chat.text("app/a.txt").unwrap(), "by the person\n");
        let nothing = Go {
            also: HashSet::new(),
            ..all_of(&plan)
        };
        let refused = chat.restore(&before("t1"), nothing).await.unwrap_err();
        assert_eq!(refused.code, "nothing");

        for (at, status) in [
            (At::Message("user-x".into()), StatusCode::NOT_FOUND),
            (At::Message("t1".into()), StatusCode::NOT_FOUND),
            (At::Undo("t1".into()), StatusCode::NOT_FOUND),
        ] {
            let refused = chat.restore(&at, Go::default()).await.unwrap_err();
            assert_eq!(refused.status, status, "{at:?}");
        }
    }

    #[tokio::test]
    async fn nobody_is_disturbed_at_work() {
        let Some(chat) = Chat::new("false") else {
            return;
        };
        chat.write("app/a.txt", "old\n");
        chat.commit();
        chat.chat("t9", "Fix the cart", "shop");
        chat.chat("t8", "Elsewhere", "other");
        fs::create_dir_all(chat.home.join("other")).unwrap();
        chat.answer("t", "t1", &["a.txt"], || chat.write("app/a.txt", "one\n"))
            .await;
        let folders = &chat.state.folders;
        let works = |id: &str, folder: &str| {
            let (id, place) = (id.to_string(), place_of(None, &chat.home.join(folder)));
            async move {
                folders
                    .enter(&place, &id, folders::Use::Works, false, |_, _| {})
                    .await
            }
        };
        let _elsewhere = works("t8", "other").await;
        let cart = works("t9", "shop").await;
        let plan = chat.plan(&before("t1")).await;
        let refused = chat.restore(&before("t1"), all_of(&plan)).await;
        assert_eq!(refused.unwrap_err().code, "busy");
        let blocker = Blocker {
            thread_id: "t9".to_string(),
            title: "Fix the cart".to_string(),
            is_here: false,
            kind: Busy::Ending,
            id: None,
        };
        assert_eq!(plan.blocked_by, [blocker]);
        assert_eq!(chat.text("app/a.txt").unwrap(), "one\n");

        // As long as one part of the answer is not over.
        let rest = cart.clone();
        drop(cart);
        assert_eq!(chat.plan(&before("t1")).await.blocked_by.len(), 1);
        drop(rest);
        chat.restore(&before("t1"), all_of(&plan)).await.unwrap();
        assert_eq!(chat.text("app/a.txt").unwrap(), "old\n");

        // An answer begins when Mirk is through.
        let place = place_of(None, &chat.root);
        let mirk = folders.files(&place, "t").unwrap();
        let begins = works("t9", "shop/app");
        tokio::pin!(begins);
        let early = tokio::time::timeout(Duration::from_millis(50), &mut begins);
        assert!(early.await.is_err());
        drop(mirk);
        let _works = begins.await;
        assert_eq!(folders.files(&place, "t").err().unwrap(), ["t9"]);
    }

    /// Small numbers that look like chance, and the same ones every time.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, most: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % most as u64) as usize
        }
    }

    /// Answers, edits of the person between them, commits, a restore at any message that breaks off at
    /// any file, and the undo.
    async fn random_chat(seed: u64) {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let autocrlf = ["true", "false"][dice.below(2)];
        let Some(chat) = Chat::new(autocrlf) else {
            return;
        };
        let eol = ["\r\n", "\n"][dice.below(2)];
        let names: Vec<String> = (0..8)
            .map(|nr| format!("app/d{}/s p{}/f{nr}.txt", nr % 3, nr % 2))
            .collect();
        let text = |dice: &mut Dice, who: usize| -> Vec<u8> {
            let lines = (0..dice.below(5)).map(|_| format!("{who} {}{eol}", dice.below(99)));
            lines.collect::<String>().into_bytes()
        };
        for name in &names[..5] {
            chat.put(name, Some(&text(&mut dice, 0)));
        }
        chat.commit();

        let sum = |text: Option<&Vec<u8>>| text.map(|text| saved_changes::sum_of(text));
        // What a file was before the first answer that changed it, by the number of that answer.
        let mut was: Vec<(usize, String, Option<Vec<u8>>)> = Vec::new();
        let mut by_person: Vec<(usize, String)> = Vec::new();
        for turn in 1..=5 {
            let now = chat.files();
            let mut edits: Vec<(String, Option<Vec<u8>>)> = Vec::new();
            for name in &names {
                if dice.below(3) > 0 {
                    continue;
                }
                let new = (dice.below(3) > 0).then(|| text(&mut dice, turn));
                if sum(new.as_ref()) != sum(now.get(name)) {
                    was.push((turn, name.clone(), now.get(name).cloned()));
                    edits.push((name.clone(), new));
                }
            }
            let named = edits.iter().map(|(name, _)| &name["app/".len()..]);
            let named: Vec<&str> = named.collect();
            // Now and then the person writes while the agent works. No step names that file.
            let other = &names[dice.below(names.len())];
            let beside = (dice.below(4) == 0 && !named.contains(&&other["app/".len()..]))
                .then(|| text(&mut dice, 80 + turn))
                .filter(|new| sum(Some(new)) != sum(now.get(other)));
            if beside.is_some() {
                was.push((turn, other.clone(), now.get(other).cloned()));
                by_person.push((turn, other.clone()));
            }
            chat.answer("t", &format!("t{turn}"), &named, || {
                for (name, new) in &edits {
                    chat.put(name, new.as_deref());
                }
                if beside.is_some() {
                    chat.put(other, beside.as_deref());
                }
            })
            .await;
            if dice.below(5) < 2 {
                chat.commit();
            }
            if dice.below(2) == 0 {
                let name = &names[dice.below(names.len())];
                let new = (dice.below(2) == 0).then(|| text(&mut dice, 70 + turn));
                if sum(new.as_ref()) != sum(chat.files().get(name)) {
                    by_person.push((turn, name.clone()));
                }
                chat.put(name, new.as_deref());
            }
        }

        let at = 1 + dice.below(5);
        let start = chat.files();
        let git_now = || {
            (
                chat.git(&["rev-parse", "HEAD"]),
                fs::read(chat.root.join(".git/index")).unwrap(),
            )
        };
        let git_before = git_now();
        let thread = chat.thread("t");
        let message = before(&format!("t{at}"));
        let plan = chat.plan(&message).await;
        let go = Go {
            also: HashSet::new(),
            ..all_of(&plan)
        };
        let writing = match chat.state.agree(&thread, &message, go).await {
            Ok(Agreed::Write(agreed)) => agreed.0,
            Ok(Agreed::Nothing { .. }) => return,
            Err(refused) => return assert_eq!(refused.code, "nothing", "{seed}"),
        };
        let count = writing.swaps.len();
        // In a third of the chats Mirk ends after some of the files.
        let stop = (dice.below(3) == 0).then(|| dice.below(count + 1));
        let task = if let Some(stop) = stop {
            let begun = chat.state.begin_writing(&writing).unwrap();
            let some = &writing.swaps[..stop];
            file_swap::swap(&writing.root, &begun.id[..8], some, writing.since);
            drop(writing);
            let entry = &chat
                .state
                .store
                .changes_in("t", Some(&begun.write.task_id))
                .unwrap()[0];
            chat.state
                .settle_file_write(begun.write.clone(), entry)
                .unwrap();
            assert!(chat.state.store.open_file_writes().unwrap().is_empty());
            begun.write.task_id
        } else {
            let done = chat.state.write_files(writing).unwrap();
            assert_eq!((done.done as usize, done.not_done.len()), (count, 0));
            done.task.unwrap()
        };

        let end = chat.files();
        let written = chat.state.store.changes_in("t", Some(&task)).unwrap();
        let written = written.first().map(|entry| entry.files.clone());
        let written: HashSet<String> = written
            .unwrap_or_default()
            .iter()
            .map(|file| format!("app/{}", file.path))
            .collect();
        assert_eq!(written.len(), stop.unwrap_or(count), "{seed}");
        for name in &names {
            let first = was.iter().find(|(turn, of, _)| *turn >= at && of == name);
            let touched = |since: usize| {
                let mut edits = by_person.iter();
                edits.any(|(turn, of)| *turn >= since && of == name)
            };
            if written.contains(name) {
                let (turn, _, old) = first.unwrap();
                assert!(
                    !touched(*turn),
                    "{seed}: work of the person in {name} is lost"
                );
                assert_eq!(sum(end.get(name)), sum(old.as_ref()), "{seed}: {name}");
                // A deleted file with "\n" comes back as git writes it here.
                let is_free = autocrlf == "true"
                    && !start.get(name).is_some_and(|text| text.contains(&b'\n'));
                assert!(is_free || end.get(name) == old.as_ref(), "{seed}: {name}");
            } else {
                assert_eq!(end.get(name), start.get(name), "{seed}: {name} was touched");
                let is_back =
                    first.is_none_or(|(_, _, old)| sum(old.as_ref()) == sum(end.get(name)));
                assert!(
                    is_back || stop.is_some() || touched(at),
                    "{seed}: {name} stayed"
                );
            }
        }
        assert!(end.keys().all(|name| names.contains(name)), "{seed}");
        assert_eq!(git_now(), git_before, "{seed}");

        if written.is_empty() {
            assert!(chat.state.store.file_write("t", &task).unwrap().is_none());
            return;
        }
        let note = chat.files_note(&task);
        assert_eq!(note.is_broken, written.len() < count, "{seed}");
        let clean = Go {
            only_if_clean: true,
            ..Go::default()
        };
        chat.restore(&At::Undo(task), clean).await.unwrap();
        assert_eq!(chat.files(), start, "{seed}: after the undo");
        let again = chat.plan(&message).await;
        assert_eq!(again.stamp, plan.stamp, "{seed}");
    }

    #[tokio::test]
    async fn whatever_happens_nobody_loses_work() {
        // MIRK_ROUNDS=100-160 tries those.
        let rounds = std::env::var("MIRK_ROUNDS").ok();
        let rounds = rounds.and_then(|rounds| {
            let (first, last) = rounds.split_once('-')?;
            Some(first.parse().ok()?..last.parse().ok()?)
        });
        for seed in rounds.unwrap_or(1..4) {
            random_chat(seed).await;
        }
    }
}
