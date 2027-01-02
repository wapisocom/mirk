//! A copy of a project for one chat: a working tree of its own of the same repository, with the files as
//! they are now. What the chat did there is compared with the project in Git's own objects, so nothing
//! in the project or in the copy is touched before everything is known.
//!
//! Commits with the files of a moment hold all of this. They lie behind `refs/mirk/copies/<id>/` and are
//! on no branch. Nothing of the person's is changed: no index, no branch, no stash, no setting.

use crate::file_swap::{has_only_folders, look_at_all, read, Content, Found, Swap};
use crate::path_norm;
use crate::providers::is_commit;
use crate::restore_files::{free_ends, with_ends_of};
use crate::sdk_bin::apply_no_window_tokio;
use mirk_core::restore::{Ground, Why};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const GIT_LIMIT: Duration = Duration::from_secs(120);
/// Laying out or reading all files of a large project takes its time.
const LONG_LIMIT: Duration = Duration::from_secs(900);
/// More new files than this are a folder that somebody forgot to ignore.
const MOST_NEW: usize = 20_000;
/// Files that Git ignores and that come along, all together.
const MOST_IGNORED: u64 = 50 * 1024 * 1024;
/// In a folder that Git ignores so many files are looked at, and so many are named one by one.
const MOST_LOOKED_AT: usize = 5_000;
const MOST_NAMED: usize = 50;
/// All files that are written at once, each side for itself: both are kept for Undo.
const MOST_AT_ONCE: u64 = crate::saved_changes::MOST_OF_ALL as u64;
/// A larger text is not read line by line.
const MOST_IN_TEXT: usize = 2 * 1024 * 1024;
/// So many bytes of the person's that stand elsewhere now are no chance.
const LEAST_MOVED: usize = 40;
/// Older ones cannot join two states without touching files.
const OLDEST_GIT: (u32, u32) = (2, 38);

/// Lies beside a copy that is being laid out again.
const HALF_MADE: &str = "half-made";

/// The marks around both versions of the same lines.
pub const MARKS: [&str; 2] = ["<<<<<<< the project now", ">>>>>>> this copy"];
const LFS_POINTER: &[u8] = b"version https://git-lfs";

/// Why there can be no copy. It is shown as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum No {
    NoGit,
    NoCommit,
    OldGit(String),
    Submodules,
    Unfinished,
    UnfinishedInCopy,
    TooMuchNew,
    LongNames,
    NothingHere,
    /// What git said.
    Git(String),
}

impl fmt::Display for No {
    fn fmt(&self, to: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (major, minor) = OLDEST_GIT;
        to.write_str(match self {
            Self::NoGit => "A copy needs a project with Git.",
            Self::NoCommit => "A copy needs at least one commit in this project.",
            Self::OldGit(now) => {
                return write!(
                    to,
                    "A copy needs Git {major}.{minor} or newer. This computer has {now}."
                )
            }
            Self::Submodules => "Copies do not work yet in projects with submodules.",
            Self::Unfinished => {
                "A merge or rebase is not finished in this project, or a file still has conflicts in \
                 Git. Finish it first."
            }
            Self::UnfinishedInCopy => {
                "A merge or rebase is not finished in this copy, or a file still has conflicts in Git. \
                 Ask the agent to finish it."
            }
            Self::TooMuchNew => {
                "This project has more than 20,000 new files that Git does not know. Commit them, or \
                 add them to .gitignore."
            }
            Self::LongNames => {
                "Some files of this project have names that are too long for a copy. Allow long paths \
                 in Git and in Windows first."
            }
            Self::NothingHere => "Git knows no file in the folder of this chat.",
            Self::Git(said) => return write!(to, "Git could not do this: {said}"),
        })
    }
}

/// A project that can have a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fit {
    /// The top of the repository.
    pub root: PathBuf,
    /// The folder of the chat from there: empty, or `app/`.
    pub prefix: String,
    pub head: String,
}

/// Where a copy lies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub id: String,
    /// The top of the project's repository.
    pub project: PathBuf,
    /// The same in the copy.
    pub copy: PathBuf,
    /// For files of Mirk that nobody needs later. Not in the copy.
    pub scratch: PathBuf,
    /// The commit at which the copy was made.
    pub start: String,
}

/// The files of a moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub commit: String,
    pub tree: String,
    /// What is not in there: other repositories, which end with a slash, and files whose names are no
    /// proper text.
    pub left_out: Vec<String>,
    /// Git knows these files, but the person wants them not on the disk, as in a sparse checkout.
    absent: HashSet<String>,
    /// Names of which only the capitals changed. They stay as they were, see [`same_name`].
    pub respelled: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    New,
    Changed,
    Deleted,
}

/// A file that the chat changed in its copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// From the top of the repository.
    pub path: String,
    pub kind: Kind,
    /// The person changed other lines of it in the project.
    pub is_joined: bool,
    /// Lines go with it that the person had not committed when they came into the copy.
    pub takes_out: bool,
}

/// Everything that is known before a file is touched.
#[derive(Debug, Clone)]
pub struct Plan {
    pub project: State,
    pub copy: State,
    /// The files that lay in the copy, and what they were compared with.
    found: String,
    base: String,
    /// Both together, where that is clear.
    merged: String,
    /// The files that are not in the project.
    pub files: Vec<File>,
    /// Both sides changed the same lines. `true`: it is no text, or one side deleted it.
    pub conflicts: Vec<(String, bool)>,
    /// The person's own changes that are no longer in the copy. They stay in the project.
    pub kept: Vec<String>,
    /// Files of the copy that still have both versions.
    pub both_versions: Vec<String>,
    /// All that differ between the project and `merged`.
    to_bring: Vec<String>,
}

impl Plan {
    /// The files that are not in the project as the chat has them.
    pub fn count(&self) -> usize {
        self.files.len() + self.conflicts.len()
    }

    /// The same only as long as no file was changed.
    pub fn stamp(&self) -> String {
        format!("{}-{}", self.project.tree, self.copy.tree)
    }
}

/// Files that are ready to be written.
#[derive(Debug, Default)]
pub struct Ready {
    pub swaps: Vec<Swap>,
    pub left: Vec<(String, Why)>,
}

type Done<T> = Result<T, No>;
type Blob = (String, String);

#[derive(Clone, Copy)]
struct Git<'a> {
    at: &'a Path,
    index: Option<&'a Path>,
    limit: Duration,
}

fn git(at: &Path) -> Git<'_> {
    Git {
        at,
        index: None,
        limit: GIT_LIMIT,
    }
}

fn is_held_by_a_scanner(why: &str) -> bool {
    let of_objects = ["unable to write file", "unable to create temporary file"];
    cfg!(windows)
        && why.contains("Permission denied")
        && of_objects.iter().any(|words| why.contains(words))
}

impl<'a> Git<'a> {
    fn with_index(self, index: &'a Path) -> Self {
        Self {
            index: Some(index),
            ..self
        }
    }

    fn slow(self) -> Self {
        Self {
            limit: LONG_LIMIT,
            ..self
        }
    }

    /// What it printed, if it ended with one of `codes`.
    async fn ends_with(self, codes: &[i32], args: &[&str], stdin: Vec<u8>) -> Done<Vec<u8>> {
        let mut tried = 0;
        loop {
            match self.once(codes, args, &stdin).await {
                // A virus scanner looks at the new file at this moment. Git itself does not try again, and
                // until then it has only written what it would write once more.
                Err(No::Git(why)) if tried < 3 && is_held_by_a_scanner(&why) => {
                    tried += 1;
                    tokio::time::sleep(Duration::from_millis(200 * tried)).await;
                }
                said => return said,
            }
        }
    }

    async fn once(self, codes: &[i32], args: &[&str], stdin: &[u8]) -> Done<Vec<u8>> {
        let mut cmd = Command::new("git");
        cmd.args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
            // The person's hooks are for what the person does.
            "-c",
            "core.hooksPath=/mirk-runs-no-hooks",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "advice.addEmbeddedRepo=false",
            "-c",
            "merge.conflictStyle=merge",
            // A new file stays where it was made.
            "-c",
            "merge.directoryRenames=false",
            "-c",
            "checkout.workers=8",
            "-c",
            "checkout.thresholdForParallelism=100",
        ]);
        if cfg!(windows) {
            cmd.args(["-c", "core.longpaths=true"]);
        }
        cmd.args(args).current_dir(self.at);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().to_uppercase().starts_with("GIT_") {
                cmd.env_remove(name);
            }
        }
        if let Some(index) = self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd.env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Mirk")
            .env("GIT_AUTHOR_EMAIL", "mirk@localhost")
            .env("GIT_COMMITTER_NAME", "Mirk")
            .env("GIT_COMMITTER_EMAIL", "mirk@localhost")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_no_window_tokio(&mut cmd);
        let failed = |err: std::io::Error| No::Git(err.to_string());
        let run = async {
            let mut child = cmd.spawn().map_err(failed)?;
            let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
            let (Some(mut input), Some(mut output), Some(mut errors)) = pipes else {
                return Err(No::Git("it gave no answer".to_string()));
            };
            let (mut out, mut said) = (Vec::new(), Vec::new());
            // It answers while it still reads.
            let write = async move {
                let _ = input.write_all(stdin).await;
                drop(input);
            };
            let ((), read, _) = tokio::join!(
                write,
                output.read_to_end(&mut out),
                errors.read_to_end(&mut said)
            );
            read.map_err(failed)?;
            let code = child.wait().await.map_err(failed)?.code();
            if code.is_some_and(|code| codes.contains(&code)) {
                return Ok(out);
            }
            let said = String::from_utf8_lossy(&said);
            let mut lines = said.lines().map(str::trim).filter(|line| !line.is_empty());
            let is_reason = |line: &&str| line.starts_with("fatal:") || line.starts_with("error:");
            let line = lines.clone().find(is_reason).or(lines.next_back());
            let line = line.unwrap_or("it ended without a word");
            let line = line
                .trim_start_matches("fatal: ")
                .trim_start_matches("error: ");
            Err(No::Git(line.chars().take(300).collect()))
        };
        let in_time = tokio::time::timeout(self.limit, run).await;
        in_time.unwrap_or_else(|_| Err(No::Git("it took too long".to_string())))
    }

    async fn run(self, args: &[&str]) -> Done<Vec<u8>> {
        self.ends_with(&[0], args, Vec::new()).await
    }

    async fn feed(self, args: &[&str], names: &[impl AsRef<str>]) -> Done<Vec<u8>> {
        let mut stdin = Vec::new();
        for name in names {
            stdin.extend_from_slice(name.as_ref().as_bytes());
            stdin.push(0);
        }
        self.ends_with(&[0], args, stdin).await
    }

    async fn line(self, args: &[&str]) -> Done<String> {
        let out = self.run(args).await?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// The parts of an answer with `-z`. A name that is no proper text cannot be written again, so its
    /// file is left alone.
    async fn names(self, args: &[&str]) -> Done<Vec<String>> {
        Ok(parts_of(&self.run(args).await?))
    }
}

fn raw_parts_of(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|byte| *byte == 0).filter(|part| !part.is_empty())
}

fn parts_of(out: &[u8]) -> Vec<String> {
    raw_parts_of(out)
        .filter_map(|part| String::from_utf8(part.to_vec()).ok())
        .collect()
}

/// The names that [`parts_of`] leaves out, as far as they can be shown.
fn unreadable_in(out: &[u8]) -> impl Iterator<Item = String> + '_ {
    let parts = raw_parts_of(out).filter(|part| std::str::from_utf8(part).is_err());
    parts.map(|part| String::from_utf8_lossy(part).into_owned())
}

/// Two names of the same file are equal in this form. Where capitals make no other file, a new spelling
/// of a name is not taken to the other side: it would be a file to delete and one to make at one and the
/// same place.
fn same_name(path: &str) -> String {
    match cfg!(any(windows, target_os = "macos")) {
        true => path.to_lowercase(),
        false => path.to_string(),
    }
}

/// Whether a file is there, and only real folders lead to it. Git takes none that lies behind a link.
fn is_there(root: &Path, path: &str) -> bool {
    let mut at = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        let Ok(meta) = fs::symlink_metadata(&at) else {
            return false;
        };
        if meta.is_dir() != parts.peek().is_some() {
            return false;
        }
    }
    true
}

/// Whether `path` lies in `folder`.
fn lies_in(path: &str, folder: &str) -> bool {
    let rest = path.strip_prefix(folder);
    rest.is_some_and(|rest| rest.starts_with('/'))
}

/// A file for one run, which goes with it.
struct Scratch(PathBuf);

impl Scratch {
    fn new(folder: &Path, what: &str) -> Done<Self> {
        fs::create_dir_all(folder).map_err(|err| No::Git(err.to_string()))?;
        Ok(Self(
            folder.join(format!("{}.{what}", uuid::Uuid::new_v4().simple())),
        ))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(self.0.with_extension("idx.lock"));
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A copy of the folder's index. Its time tells git which entries it has to look at again, so it stays.
async fn index_of(root: &Path, scratch: &Path) -> Done<Scratch> {
    let index = git(root)
        .line(&["rev-parse", "--git-path", "index"])
        .await?;
    let index = root.join(index);
    let copy = Scratch::new(scratch, "idx")?;
    if index.exists() {
        let copied = fs::copy(&index, &copy.0).and_then(|_| {
            let time = fs::metadata(&index)?.modified()?;
            let file = fs::OpenOptions::new().write(true).open(&copy.0)?;
            file.set_modified(time)
        });
        copied.map_err(|err| No::Git(err.to_string()))?;
    }
    Ok(copy)
}

/// The files of a folder as they are now, also those that are not committed and new ones. `parent`: what
/// they were before. Nobody sees anything of it.
pub async fn state_of(root: &Path, scratch: &Path, parent: &str) -> Done<State> {
    let state = files_of(root, scratch, parent).await?;
    Ok(State {
        commit: commit_of(root, &state.tree, parent).await?,
        ..state
    })
}

/// The same without a commit.
async fn files_of(root: &Path, scratch: &Path, parent: &str) -> Done<State> {
    // On some computers every start of git takes a tenth of a second: what needs nothing of the other
    // runs beside it.
    let before = ["ls-tree", "-r", "-z", "--full-tree", "--name-only", parent];
    let (index, all, before) = tokio::join!(
        index_of(root, scratch),
        git(root).slow().names(&["ls-files", "-v", "-z"]),
        git(root).names(&before),
    );
    let (index, all, before) = (index?, all?, before?);
    let on = || git(root).with_index(&index.0).slow();

    // Files that the person hid from git are files all the same.
    let hidden = all.iter().filter_map(|line| {
        let (flag, path) = line.split_once(' ')?;
        let is_hidden = flag.starts_with(|c: char| c == 'S' || c.is_lowercase());
        is_hidden.then_some(path)
    });
    let (hidden, absent): (Vec<&str>, Vec<&str>) = hidden.partition(|path| is_there(root, path));
    if !hidden.is_empty() {
        for flag in ["--no-skip-worktree", "--no-assume-unchanged"] {
            on().feed(&["update-index", flag, "-z", "--stdin"], &hidden)
                .await?;
        }
    }
    on().run(&["add", "-u", "--sparse"]).await?;

    let new = ["ls-files", "--others", "--exclude-standard", "-z"];
    let (new, staged) = tokio::join!(on().run(&new), on().names(&["ls-files", "--stage", "-z"]),);
    let (new, staged) = (new?, staged?);
    // Another repository ends with a slash.
    let (mut left_out, mut add): (Vec<String>, Vec<String>) = parts_of(&new)
        .into_iter()
        .partition(|name| name.ends_with('/'));
    left_out.extend(unreadable_in(&new));
    if add.len() > MOST_NEW {
        return Err(No::TooMuchNew);
    }
    // Ignored since, but still there: nobody deleted it.
    let mut staged: Vec<(&str, &str)> = staged
        .iter()
        .filter_map(|line| line.split_once('\t'))
        .collect();
    let known = staged.iter().map(|(_, path)| *path);
    let known: HashMap<String, String> = known
        .chain(add.iter().map(String::as_str))
        .map(|path| (same_name(path), path.to_string()))
        .collect();
    // The new spelling first.
    let mut respelled: Vec<(String, String)> = Vec::new();
    let all_before: HashSet<&str> = before.iter().map(String::as_str).collect();
    for path in &before {
        match known.get(&same_name(path)) {
            Some(now) if now == path || all_before.contains(now.as_str()) => {}
            Some(now) => respelled.push((now.clone(), path.clone())),
            None if is_there(root, path) => add.push(path.clone()),
            None => {}
        }
    }
    if !add.is_empty() {
        on().feed(&["update-index", "--add", "-z", "--stdin"], &add)
            .await?;
    }
    staged.retain(|(meta, _)| meta.starts_with("160000 "));
    if !staged.is_empty() {
        let names: Vec<&str> = staged.iter().map(|(_, path)| *path).collect();
        on().feed(&["update-index", "--force-remove", "-z", "--stdin"], &names)
            .await?;
        left_out.extend(names.iter().map(|name| format!("{name}/")));
    }
    if !respelled.is_empty() {
        let staged = on().names(&["ls-files", "--stage", "-z"]).await?;
        let staged = staged.iter().filter_map(|line| line.split_once('\t'));
        let staged: HashMap<&str, &str> = staged.map(|(meta, path)| (path, meta)).collect();
        let mut others = BTreeMap::new();
        for (now, old) in &respelled {
            let meta = staged.get(now.as_str()).and_then(|meta| {
                let (mode, rest) = meta.split_once(' ')?;
                Some((mode.to_string(), rest.split(' ').next()?.to_string()))
            });
            // Another repository is out of the list by now.
            if meta.is_some() {
                others.insert(now.clone(), None);
                others.insert(old.clone(), meta);
            }
        }
        let lines = lines_for(&others, parent);
        on().feed(&["update-index", "-z", "--index-info"], &lines)
            .await?;
    }
    let tree = on().line(&["write-tree"]).await?;
    left_out.sort_unstable();
    Ok(State {
        commit: String::new(),
        tree,
        left_out,
        absent: absent.into_iter().map(String::from).collect(),
        respelled: respelled.into_iter().map(|(now, _)| now).collect(),
    })
}

async fn commit_of(root: &Path, tree: &str, parent: &str) -> Done<String> {
    let args = ["commit-tree", tree, "-p", parent, "-m", "Files of a moment"];
    git(root).line(&args).await
}

async fn tree_of(root: &Path, commit: &str) -> Done<String> {
    let name = format!("{commit}^{{tree}}");
    git(root).line(&["rev-parse", "--verify", &name]).await
}

/// The trees of `base` and `floor`. Second: where attributes lie that are in no tree.
async fn trees_of(root: &Path, ground: &Ground) -> Done<([String; 2], PathBuf)> {
    let sides = [&ground.base, &ground.floor].map(|commit| format!("{commit}^{{tree}}"));
    let [base, floor] = &sides;
    let args = ["rev-parse", base, floor, "--git-path", "info/attributes"];
    let said = git(root).line(&args).await?;
    let mut lines = said.lines();
    match (lines.next(), lines.next(), lines.next()) {
        (Some(base), Some(floor), Some(path)) => {
            Ok(([base.to_string(), floor.to_string()], root.join(path)))
        }
        _ => Err(No::Git("it did not find the two states".to_string())),
    }
}

/// Files at some places, as git reads them into an index. `None`: no file there.
type Others = BTreeMap<String, Option<Blob>>;

/// `id`: any of this repository. Git has two lengths of them.
fn lines_for(others: &Others, id: &str) -> Vec<String> {
    let none = "0".repeat(id.len());
    // First what goes: a file can take the place of a folder.
    let mut lines = Vec::new();
    for is_first in [true, false] {
        for (path, blob) in others {
            match blob {
                None if is_first => lines.push(format!("0 {none}\t{path}")),
                Some((mode, blob)) if !is_first => lines.push(format!("{mode} {blob}\t{path}")),
                _ => {}
            }
        }
    }
    lines
}

/// The same files with others at some places.
async fn tree_with(place: &Place, tree: &str, others: &Others) -> Done<String> {
    let index = Scratch::new(&place.scratch, "idx")?;
    let on = || git(&place.project).with_index(&index.0);
    on().run(&["read-tree", tree]).await?;
    if !others.is_empty() {
        let lines = lines_for(others, tree);
        on().feed(&["update-index", "-z", "--index-info"], &lines)
            .await?;
    }
    on().line(&["write-tree"]).await
}

async fn with_others(place: &Place, commit: &str, others: &Others) -> Done<State> {
    let tree = tree_with(place, commit, others).await?;
    Ok(State {
        commit: commit_of(&place.project, &tree, commit).await?,
        tree,
        ..State::default()
    })
}

/// A file with its two sides.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Differs {
    path: String,
    sides: [Option<Blob>; 2],
}

async fn between(root: &Path, one: &str, other: &str) -> Done<Vec<Differs>> {
    Ok(all_between(root, one, other).await?.0)
}

/// Second: the files whose names are no proper text.
async fn all_between(root: &Path, one: &str, other: &str) -> Done<(Vec<Differs>, Vec<String>)> {
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--raw",
        "--no-abbrev",
        "--no-renames",
    ];
    let out = git(root).run(&[&args[..], &[one, other]].concat()).await?;
    let parts: Vec<&[u8]> = raw_parts_of(&out).collect();
    let (mut files, mut unnamed) = (Vec::new(), Vec::new());
    for pair in parts.chunks_exact(2) {
        // ":100644 100755 <blob> <blob> M", then the name.
        let meta = String::from_utf8_lossy(pair[0]);
        let meta: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, old, new, _] = meta[..] else {
            continue;
        };
        let side = |mode: &str, blob: &str| {
            (mode != "000000").then(|| (mode.to_string(), blob.to_string()))
        };
        match std::str::from_utf8(pair[1]) {
            Ok(path) => files.push(Differs {
                path: path.to_string(),
                sides: [side(old_mode, old), side(new_mode, new)],
            }),
            Err(_) => unnamed.push(String::from_utf8_lossy(pair[1]).into_owned()),
        }
    }
    Ok((files, unnamed))
}

/// What the files at these places are in a commit.
async fn blobs_at(root: &Path, commit: &str) -> Done<HashMap<String, Blob>> {
    let lines = git(root)
        .names(&["ls-tree", "-r", "-z", "--full-tree", commit])
        .await?;
    let blobs = lines.iter().filter_map(|line| {
        let (meta, path) = line.split_once('\t')?;
        let meta: Vec<&str> = meta.split(' ').collect();
        let [mode, _, blob] = meta[..] else {
            return None;
        };
        Some((path.to_string(), (mode.to_string(), blob.to_string())))
    });
    Ok(blobs.collect())
}

/// Whether a chat in `folder` can have a copy below `rooms`.
pub async fn fits(folder: &Path, rooms: &Path) -> Done<Fit> {
    let version = git(folder).line(&["version"]).await?;
    let root = git(folder).line(&["rev-parse", "--show-toplevel"]).await;
    let root = PathBuf::from(root.map_err(|_| No::NoGit)?);
    if root.as_os_str().is_empty() {
        return Err(No::NoGit);
    }
    if !is_new_enough(&version) {
        let now = version.trim_start_matches("git version ").to_string();
        return Err(No::OldGit(now));
    }
    let prefix = git(folder).line(&["rev-parse", "--show-prefix"]).await?;
    let head = ["rev-parse", "--verify", "-q", "HEAD^{commit}"];
    let head = git(folder).line(&head).await.map_err(|_| No::NoCommit)?;
    if !is_commit(&head) {
        return Err(No::NoCommit);
    }
    if is_unfinished(&root).await? {
        return Err(No::Unfinished);
    }
    let files = git(&root).names(&["ls-files", "--stage", "-z"]).await?;
    let files: Vec<(&str, &str)> = files
        .iter()
        .filter_map(|line| line.split_once('\t'))
        .collect();
    if files.iter().any(|(meta, _)| meta.starts_with("160000 ")) {
        return Err(No::Submodules);
    }
    if !files.iter().any(|(_, path)| path.starts_with(&prefix)) {
        return Err(No::NothingHere);
    }
    if cfg!(windows) {
        let name = root.file_name().unwrap_or_default();
        // The room of a copy has six characters.
        let before = rooms.join("123456").join(name);
        let before = before.as_os_str().len() + 1;
        let longest = files.iter().map(|(_, path)| path.encode_utf16().count());
        let is_long = before + longest.max().unwrap_or(0) >= 260;
        if is_long && !takes_long_names(&root).await {
            return Err(No::LongNames);
        }
    }
    Ok(Fit { root, prefix, head })
}

/// Whether somebody is in the middle of a merge or a rebase, or a file has more than one version, as
/// after `git stash pop` with a conflict.
async fn is_unfinished(root: &Path) -> Done<bool> {
    let parts = [
        "MERGE_HEAD",
        "rebase-merge",
        "rebase-apply",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ];
    let paths = parts.iter().flat_map(|part| ["--git-path", part]);
    let paths: Vec<&str> = std::iter::once("rev-parse").chain(paths).collect();
    let (paths, versions) = tokio::join!(
        git(root).line(&paths),
        git(root).run(&["ls-files", "--unmerged", "-z"]),
    );
    let is_there = |path: &str| root.join(path).exists();
    Ok(!versions?.is_empty() || paths?.lines().any(is_there))
}

/// Before files go from one side to the other: in the middle of a merge they are neither old nor new.
pub async fn is_settled(place: &Place) -> Done<()> {
    let (project, copy) = tokio::join!(is_unfinished(&place.project), is_unfinished(&place.copy));
    if project? {
        return Err(No::Unfinished);
    }
    if copy? {
        return Err(No::UnfinishedInCopy);
    }
    Ok(())
}

/// Whether the person allowed it. Mirk's own commands do so in any case, and that does not count.
async fn takes_long_names(root: &Path) -> bool {
    let args = [
        "config",
        "--type=bool",
        "--show-scope",
        "--get-all",
        "core.longpaths",
    ];
    let said = git(root).line(&args).await.unwrap_or_default();
    let mut said = said.lines().filter_map(|line| line.split_once('\t'));
    said.rfind(|(scope, _)| *scope != "command")
        .is_some_and(|(_, value)| value == "true")
}

fn is_new_enough(version: &str) -> bool {
    let numbers = version.split(|c: char| !c.is_ascii_digit());
    let mut numbers = numbers.filter_map(|part| part.parse::<u32>().ok());
    match (numbers.next(), numbers.next()) {
        (Some(major), Some(minor)) => (major, minor) >= OLDEST_GIT,
        // Nobody knows such a version. Git itself says what it cannot do.
        _ => true,
    }
}

fn ref_of(place: &Place, name: &str) -> String {
    format!("refs/mirk/copies/{}/{name}", place.id)
}

/// Keeps a commit as long as the copy is known.
pub async fn keep(place: &Place, name: &str, commit: &str) -> Done<()> {
    let name = ref_of(place, name);
    let args = ["update-ref", &name, commit];
    git(&place.project).run(&args).await.map(drop)
}

/// Both sides of it, or none. Two starts of git at the same time can lock each other out.
pub async fn keep_ground(place: &Place, ground: &Ground) -> Done<()> {
    let sides = [("base", &ground.base), ("floor", &ground.floor)];
    let lines = sides.map(|(name, commit)| format!("update {} {commit}\n", ref_of(place, name)));
    let on = git(&place.project);
    let args = ["update-ref", "--stdin"];
    let said = on.ends_with(&[0], &args, lines.concat().into_bytes());
    said.await.map(drop)
}

/// Lets everything go that was kept for this copy.
pub async fn forget(place: &Place) -> Done<()> {
    let below = format!("refs/mirk/copies/{}/", place.id);
    let args = ["for-each-ref", "--format=%(refname)", &below];
    let names = git(&place.project).line(&args).await?;
    for name in names.lines() {
        git(&place.project).run(&["update-ref", "-d", name]).await?;
    }
    Ok(())
}

/// A name for the branch of a copy in the repository `root`, from the first words of the chat.
pub async fn branch_for(root: &Path, title: &str, id: &str) -> String {
    let name = named_after(title, id);
    // Git keeps branches like files: below one called `mirk` there can be no other.
    match commit_at(root, &head_ref("mirk")).await {
        Some(_) => name.replacen('/', "-", 1),
        None => name,
    }
}

fn named_after(title: &str, id: &str) -> String {
    let mut words = String::new();
    for c in title.chars() {
        // ç, ğ and ü have no place in every tool. The letter below them does.
        let c = match c {
            'ç' | 'Ç' => 'c',
            'ğ' | 'Ğ' => 'g',
            'ı' | 'İ' => 'i',
            'ö' | 'Ö' => 'o',
            'ş' | 'Ş' => 's',
            'ü' | 'Ü' => 'u',
            c => c.to_ascii_lowercase(),
        };
        if c.is_ascii_alphanumeric() {
            words.push(c);
        } else if !words.is_empty() && !words.ends_with('-') {
            words.push('-');
        }
    }
    words.truncate(30);
    match words.trim_end_matches('-') {
        "" => format!("mirk/chat-{id}"),
        words => format!("mirk/{words}-{id}"),
    }
}

/// Makes the copy, with the files as they are in the project now: what is not committed there is not
/// committed here either. When this fails, [`unmake`] removes what there is of it.
pub async fn make(fit: &Fit, place: &Place, branch: &str) -> Done<Ground> {
    let state = state_of(&fit.root, &place.scratch, &fit.head).await?;
    let base = match state.tree == tree_of(&fit.root, &fit.head).await? {
        true => fit.head.clone(),
        false => state.commit,
    };
    keep(place, "base", &base).await?;
    lay_out(place, &["--no-track", "-b", branch], &fit.head, &base).await?;
    take_ignored(place).await?;
    Ok(Ground {
        base,
        floor: fit.head.clone(),
    })
}

async fn take_ignored(place: &Place) -> Done<()> {
    let (root, copy) = (place.project.clone(), place.copy.clone());
    let ignored = ignored_to_take(&root).await?;
    let copied = tokio::task::spawn_blocking(move || copy_ignored(&root, &copy, &ignored));
    let _ = copied.await;
    Ok(())
}

/// A working tree at `head` with the files of `files`.
async fn lay_out(place: &Place, branch: &[&str], head: &str, files: &str) -> Done<()> {
    let copy = place.copy.to_string_lossy();
    let args = ["worktree", "add", "-q", "--no-checkout"];
    let args = [&args[..], branch, &[&copy, head]].concat();
    git(&place.project).slow().run(&args).await?;
    let on = || git(&place.copy).slow();
    on().run(&["read-tree", "-u", "--reset", files]).await?;
    if files != head {
        on().run(&["read-tree", "-m", head]).await?;
    }
    Ok(())
}

/// Files that Git leaves out and that the work needs: settings of this computer, and what the project
/// itself names in `.worktreeinclude`.
async fn ignored_to_take(root: &Path) -> Done<BTreeSet<String>> {
    let on = || git(root).slow();
    let args = [
        "ls-files",
        "-o",
        "-i",
        "--exclude-standard",
        "--directory",
        "-z",
    ];
    let ignored = on().names(&args).await?;
    let is_settings = |path: &String| {
        let name = path.rsplit('/').next().unwrap_or_default();
        name == ".env" || name.starts_with(".env.")
    };
    let mut take: BTreeSet<String> = ignored.into_iter().filter(is_settings).collect();
    if root.join(".worktreeinclude").is_file() {
        let args = ["ls-files", "-o", "-i", "-X", ".worktreeinclude", "-z"];
        let wanted = on().names(&args).await?;
        if !wanted.is_empty() {
            let mut stdin = wanted.join("\0").into_bytes();
            stdin.push(0);
            let args = ["check-ignore", "-z", "--stdin"];
            // 1: none of them is ignored.
            let confirmed = on().ends_with(&[0, 1], &args, stdin).await?;
            take.extend(parts_of(&confirmed));
        }
    }
    Ok(take)
}

fn copy_ignored(from: &Path, to: &Path, files: &BTreeSet<String>) {
    let mut room = MOST_IGNORED;
    for path in files {
        let (old, new) = (from.join(path), to.join(path));
        let Ok(meta) = fs::symlink_metadata(&old) else {
            continue;
        };
        if !meta.is_file() || meta.len() > room || fs::symlink_metadata(&new).is_ok() {
            continue;
        }
        let folder = new.parent().map(fs::create_dir_all);
        if folder.is_some_and(|made| made.is_ok()) && fs::copy(&old, &new).is_ok() {
            room -= meta.len();
        }
    }
}

/// Removes what there is of a copy that was not finished.
pub async fn unmake(place: &Place, room: &Path, branch: &str) -> Done<()> {
    delete(place, room).await?;
    let _ = git(&place.project).run(&["branch", "-D", branch]).await;
    Ok(())
}

/// Git forgets a working tree whose folder is gone. Those of the person that are not there at this moment,
/// such as on a disk that is not connected, stay known: nothing is pruned.
async fn let_go_of(place: &Place, folder: &Path) {
    // Git has the one that was the real name when the copy was made. A link can lead there now.
    let real = path_norm::real_name(folder);
    for name in [real.as_path(), folder] {
        let name = for_git(name);
        let args = ["worktree", "remove", "--force", "--force", &name];
        if git(&place.project).run(&args).await.is_ok() || real == folder {
            return;
        }
    }
}

/// A full name as Git writes it.
fn for_git(path: &Path) -> String {
    let name = path.to_string_lossy();
    match cfg!(windows) {
        true => name.replace('\\', "/"),
        false => name.into_owned(),
    }
}

/// Compares the copy with the project. Writes nothing to either.
pub async fn plan(place: &Place, ground: &Ground) -> Done<Plan> {
    let settings = ["config", "--list", "-z"];
    let (trees, settings, project, copy) = tokio::join!(
        trees_of(&place.project, ground),
        git(&place.project).run(&settings),
        files_of(&place.project, &place.scratch, &ground.base),
        files_of(&place.copy, &place.scratch, &ground.base),
    );
    let (trees, attributes) = trees?;
    let settings = settings.ok();
    let seen = Seen {
        start: place.start.clone(),
        rules: settings.map(|settings| rules_of(&place.project, &settings, &attributes)),
        ground: trees,
        project: project?,
        copy: copy?,
    };
    let looks = looks_at(&place.copy);
    // Whoever asks for the same at this moment gets the answer that is being made.
    let mut looks = looks.lock().await;
    let known = looks.iter().position(|(other, _)| *other == seen);
    let mut known = known.and_then(|at| looks.remove(at));
    if let Some((_, plan)) = &known {
        if !is_all_there(&place.project, plan).await {
            known = None;
        }
    }
    let (plan, is_sure) = match known {
        Some((_, plan)) => (plan, true),
        None => plan_of(place, ground, &seen).await?,
    };
    let mut answer = plan.clone();
    if is_sure && seen.rules.is_some() {
        looks.push_front((seen, plan));
        looks.truncate(LOOKS_KEPT);
    }
    drop(looks);

    answer.base.clone_from(&ground.base);
    let (root, paths) = (place.copy.clone(), answer.to_bring.clone());
    let both_versions = tokio::task::spawn_blocking(move || with_marks(&root, paths));
    answer.both_versions = both_versions.await.unwrap_or_default();
    Ok(answer)
}

/// Everything on which a [`Plan`] depends.
#[derive(PartialEq, Eq)]
struct Seen {
    start: String,
    /// See [`rules_of`]. `None`: they could not be read.
    rules: Option<u64>,
    /// The trees of the [`Ground`]: after an Undo it has other commits with the same files.
    ground: [String; 2],
    /// Without their commits.
    project: State,
    copy: State,
}

/// How Git joins two texts depends on its settings too, and on attributes that are in no tree. Only a
/// number of all that: settings can hold secrets. Which of the files Git takes depends on the computer, and
/// one too many only costs a comparison. Left out: the file that is installed with Git, and ignored ones in
/// folders of the project.
fn rules_of(root: &Path, settings: &[u8], attributes: &Path) -> u64 {
    let folder = |name: &str| {
        let value = std::env::var_os(name).filter(|value| !value.is_empty());
        value.map(PathBuf::from)
    };
    let on_drive = folder("HOMEDRIVE").zip(folder("HOMEPATH"));
    let on_drive = on_drive.map(|(drive, path)| drive.join(path));
    let homes = [folder("HOME"), on_drive, folder("USERPROFILE")];
    let homes: Vec<PathBuf> = homes.into_iter().flatten().collect();

    let mut files = vec![attributes.to_path_buf(), root.join(".gitattributes")];
    for setting in raw_parts_of(settings) {
        let Some(path) = setting.strip_prefix(b"core.attributesfile\n") else {
            continue;
        };
        let path = String::from_utf8_lossy(path);
        match path.strip_prefix("~/") {
            Some(rest) => files.extend(homes.iter().map(|home| home.join(rest))),
            None => files.push(root.join(path.as_ref())),
        }
    }
    files.extend(homes.iter().map(|home| home.join(".config/git/attributes")));
    files.extend(folder("XDG_CONFIG_HOME").map(|folder| folder.join("git/attributes")));
    files.extend(folder("APPDATA").map(|folder| folder.join("Git/attributes")));

    let mut rules = DefaultHasher::new();
    settings.hash(&mut rules);
    for file in files {
        fs::read(file).ok().hash(&mut rules);
    }
    rules.finish()
}

/// What came out the last times. The same is asked again and again, by the chat, its list, "Add to the
/// project" and after Undo, and Git has to be started many times for it.
type Looks = Arc<tokio::sync::Mutex<VecDeque<(Seen, Plan)>>>;
static LOOKS: LazyLock<Mutex<VecDeque<(PathBuf, Looks)>>> = LazyLock::new(Mutex::default);
const LOOKS_KEPT: usize = 4;
const COPIES_KEPT: usize = 8;

fn looks_at(copy: &Path) -> Looks {
    let mut all = LOOKS.lock().unwrap_or_else(PoisonError::into_inner);
    let known = all.iter().position(|(other, _)| other == copy);
    let known = known.and_then(|at| all.remove(at));
    let known = known.unwrap_or_else(|| (copy.to_path_buf(), Looks::default()));
    let looks = known.1.clone();
    all.push_front(known);
    all.truncate(COPIES_KEPT);
    looks
}

/// No branch has what a plan names, so `git gc` may have taken it away.
async fn is_all_there(root: &Path, plan: &Plan) -> bool {
    let names = [&plan.project.commit, &plan.copy.commit, &plan.merged];
    let names = names.map(|name| format!("{name}\n")).concat();
    let on = git(root);
    let args = ["cat-file", "--batch-check"];
    let said = on.ends_with(&[0], &args, names.into_bytes()).await;
    said.is_ok_and(|said| {
        let said = String::from_utf8_lossy(&said);
        said.lines().count() == 3 && !said.lines().any(|line| line.ends_with(" missing"))
    })
}

/// Both sides in one tree, and the files for which that is not clear. `follows_names`: a file that only got
/// another name is the same file.
async fn join(
    root: &Path,
    [project, copy]: [&str; 2],
    follows_names: bool,
) -> Done<(String, HashSet<String>)> {
    let renames = format!("merge.renames={follows_names}");
    let args = [
        "-c",
        &renames,
        "-c",
        "merge.directoryRenames=false",
        "merge-tree",
        "--write-tree",
        "-z",
        "--no-messages",
        project,
        copy,
    ];
    let joined = git(root).slow();
    let joined = joined.ends_with(&[0, 1], &args, Vec::new()).await?;
    let mut parts = parts_of(&joined).into_iter();
    let merged = parts.next().unwrap_or_default();
    if !is_commit(&merged) {
        return Err(No::Git("it did not join the two states".to_string()));
    }
    // "100644 <blob> <1 to 3>", then the name: a line for each version that there is.
    let unclear = parts.filter_map(|line| {
        let (_, path) = line.split_once('\t')?;
        let real = real_name(path, [project, copy]);
        Some(real.unwrap_or(path).to_string())
    });
    let unclear = unclear.collect();
    Ok((merged, unclear))
}

/// What came out of [`with_changes`].
struct Joined {
    tree: String,
    /// The files for which it is not clear, and how Git calls them then.
    unclear: HashSet<String>,
    commits: [String; 2],
}

/// The files of `tree` with what changed elsewhere from `old` to `new`.
async fn with_changes(root: &Path, tree: &str, [old, new]: [&str; 2]) -> Done<Joined> {
    let (one, other) = tokio::join!(commit_of(root, tree, old), commit_of(root, new, old));
    let commits = [one?, other?];
    let sides = commits.each_ref().map(String::as_str);
    let (tree, unclear) = join(root, sides, true).await?;
    Ok(Joined {
        tree,
        unclear,
        commits,
    })
}

fn goes_with(path: &str, unclear: &HashSet<String>) -> bool {
    let mut unclear = unclear.iter();
    unclear.any(|other| path == other || lies_in(path, other) || lies_in(other, path))
}

/// Lines by which a text is known. A bracket alone says nothing.
fn lines_in(text: &[u8]) -> HashSet<&[u8]> {
    lines_by(text, <[u8]>::trim_ascii)
}

fn lines_by(text: &[u8], trim: fn(&[u8]) -> &[u8]) -> HashSet<&[u8]> {
    let lines = text.split(|byte| *byte == b'\n').map(trim);
    let says_something = |line: &&[u8]| {
        let mut bytes = line.iter();
        bytes.any(|byte| byte.is_ascii_alphanumeric() || !byte.is_ascii())
    };
    lines.filter(says_something).collect()
}

fn without_end(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// What the copy no longer has of the changes that came along with it from the person.
#[derive(Default)]
struct Missing {
    /// The agent took them for its own when it cleaned up, for example with `git checkout`. As they have to
    /// be in the copy.
    lost: Others,
    /// Files in which the chat took some of them back.
    taken_out: HashSet<String>,
}

async fn missing_in_copy(place: &Place, ground: &Ground, seen: &Seen) -> Done<Missing> {
    let root = &place.project;
    let Ground { base, floor } = ground;
    let [base_tree, floor_tree] = &seen.ground;
    let copy = &seen.copy;
    if base_tree == floor_tree {
        return Ok(Missing::default());
    }
    let (given, changed) =
        tokio::join!(between(root, floor, base), between(root, base, &copy.tree));
    let (given, changed) = (given?, changed?);
    let by_path = |files: &'_ [Differs]| -> HashMap<String, [Option<Blob>; 2]> {
        let files = files.iter();
        files
            .map(|file| (file.path.clone(), file.sides.clone()))
            .collect()
    };
    let by_chat = by_path(&changed);
    if !given.iter().any(|file| by_chat.contains_key(&file.path)) {
        return Ok(Missing::default());
    }
    let joined = with_changes(root, &copy.tree, [floor, base_tree]).await?;
    let commits = joined.commits.each_ref().map(String::as_str);
    let of_unclear = async {
        match joined.unclear.is_empty() {
            true => Ok(Default::default()),
            false => tokio::try_join!(blobs_at(root, base_tree), blobs_at(root, &copy.tree)),
        }
    };
    let (back, start, of_unclear) = tokio::join!(
        between(root, &copy.tree, &joined.tree),
        blobs_at(root, &place.start),
        of_unclear,
    );
    let (mut back, of_unclear) = (back?, of_unclear?);
    if back.is_empty() && joined.unclear.is_empty() {
        return Ok(Missing::default());
    }
    let start = start?;
    // Where the chat went on with the lines of the person, its own version counts.
    back.retain(|file| {
        !goes_with(&file.path, &joined.unclear) && real_name(&file.path, commits).is_none()
    });
    let mut missing = Missing {
        lost: reset(&start, of_unclear, &joined.unclear),
        ..Missing::default()
    };
    // Neither Git nor the rule above could tell what became of the person's lines there.
    let untold = given.iter().filter(|file| {
        by_chat.contains_key(&file.path)
            && goes_with(&file.path, &joined.unclear)
            && !missing.lost.contains_key(&file.path)
    });
    let untold: Vec<Differs> = untold.cloned().collect();
    if back.is_empty() && untold.is_empty() {
        return Ok(missing);
    }

    let given = by_path(&given);
    let of_given = back.iter().chain(&changed);
    let of_given = of_given.filter_map(|file| given.get(&file.path));
    let of_start = changed.iter().filter_map(|file| start.get(&file.path));
    let sides = back.iter().chain(&changed);
    let sides = sides.map(|file| &file.sides).chain(of_given);
    let blobs = sides.flat_map(|sides| sides.iter().flatten());
    let blobs = blobs.chain(of_start).map(|(_, blob)| blob.as_str());
    let blobs: BTreeSet<&str> = blobs.collect();
    // These are few, and nothing else tells whose lines are in them.
    let of_both = untold.iter().flat_map(|file| &file.sides);
    let of_both = of_both.chain(untold.iter().map(|file| &by_chat[&file.path][1]));
    let of_both = of_both.flatten().map(|(_, blob)| blob.as_str());
    let (mut texts, whole) = tokio::try_join!(
        contents_of(root, blobs, Some(MOST_IN_TEXT)),
        contents_of(root, of_both.collect(), None),
    )?;
    texts.extend(whole);
    let lines = |side: &Option<Blob>| match side {
        None => Some(HashSet::new()),
        Some((_, blob)) => texts.get(blob).map(|text| lines_in(text)),
    };
    let of_person = |[old, new]: &[Option<Blob>; 2], now: &Option<Blob>| {
        let (old, new, now) = (lines(old)?, lines(new)?, lines(now)?);
        let all: HashSet<&[u8]> = new.difference(&old).copied().collect();
        let gone: HashSet<&[u8]> = all.difference(&now).copied().collect();
        Some((all.len(), gone))
    };
    // What the person took out may not be there again. Here the space before a line counts.
    let stays_out = |sides: &[Option<Blob>; 2], now: &Option<Blob>| {
        let written = |side: &Option<Blob>| match side {
            None => Some(HashSet::new()),
            Some((_, blob)) => {
                let text = texts.get(blob)?;
                Some(lines_by(text, without_end))
            }
        };
        let (old, new, now) = (written(&sides[0])?, written(&sides[1])?, written(now)?);
        // If only brackets changed, or the order of the lines, nobody can tell.
        Some(old != new && old.difference(&new).all(|line| !now.contains(line)))
    };
    let of_chat = changed.iter().filter(|file| file.sides[1].is_some());
    let of_chat = of_chat.filter_map(|file| {
        let there = lines(&file.sides[1])?;
        // What stood there when the copy was made, or before the person changed it, only came back.
        let older = given.get(&file.path).map_or(&None, |[floor, _]| floor);
        let mut new = there.clone();
        for side in [&file.sides[0], &start.get(&file.path).cloned(), older] {
            let before = lines(side)?;
            new.retain(|line| !before.contains(line));
        }
        Some((file.path.as_str(), there, new))
    });
    let of_chat: Vec<_> = of_chat.collect();
    // Another file that the chat changed has all of them, and the chat wrote enough of them there: the same
    // line can always have been in two files. One that only came back when the agent cleaned up is no such
    // file: the person may have moved it, and then it has the same lines.
    let are_elsewhere = |path: &str, gone: &HashSet<&[u8]>, lost: &Others| {
        let mut others = of_chat.iter().filter(|(other, ..)| *other != path);
        others.any(|(other, there, new)| {
            let moved: Vec<&&[u8]> = gone.intersection(new).collect();
            let size: usize = moved.iter().map(|line| line.len()).sum();
            size >= LEAST_MOVED
                && moved.len() * 2 > gone.len()
                && gone.is_subset(there)
                && !lost.contains_key(*other)
        })
    };
    // The person moved or deleted this file. It can be there because it only came back: then it is the old
    // one, or the agent changed a part of it, which goes to its new name. Otherwise the chat wrote it. Also
    // returns the files into which Git put what stands in it now.
    let came_back = |file: &Differs| {
        let (at_old, old) = (&file.sides[0], &given[&file.path][0]);
        if at_old == old || at_old.as_ref() == start.get(&file.path) {
            return (true, Vec::new());
        }
        // The new files of the person: as they gave them, and with what Git put into them.
        let others = back.iter().filter_map(|other| {
            let (Some([None, theirs]), joined) = (given.get(&other.path), &other.sides[1]) else {
                return None;
            };
            let sides = (theirs.is_some() && joined.is_some()).then_some([theirs, joined])?;
            Some((other.path.as_str(), sides))
        });
        let (Some(old), Some(now)) = (lines(old), lines(at_old)) else {
            // Too large to read.
            let others = others.filter(|(_, [_, joined])| *joined == at_old);
            return (false, others.map(|(path, _)| path).collect());
        };
        let taken: Vec<&&[u8]> = old.difference(&now).collect();
        let others = others.filter(|(_, [theirs, joined])| {
            let (Some(theirs), Some(there)) = (lines(theirs), lines(joined)) else {
                return false;
            };
            (theirs.intersection(&old).count() * 2 > old.len()
                || now.intersection(&there).count() * 2 > now.len()
                || now.is_empty() && there.is_empty())
                && now.difference(&old).all(|line| there.contains(line))
                && !taken.iter().any(|line| there.contains(**line))
        });
        let others: Vec<&str> = others.map(|(path, _)| path).collect();
        let is_old = taken.len() * 2 < old.len() && !now.is_empty();
        (is_old && !others.is_empty(), others)
    };
    let mut written = HashSet::new();
    let mut as_given = HashSet::new();
    for file in back.iter().filter(|file| file.sides[1].is_none()) {
        // One that neither the person nor the start of the copy knows is the chat's own.
        let (is_old, others) = match given.contains_key(&file.path) {
            true => came_back(file),
            false => (false, Vec::new()),
        };
        if !is_old {
            as_given.extend(others);
            written.insert(file.path.as_str());
        }
    }
    // As it has to be in the copy. What the chat wrote at the old name does not belong into the new one.
    let in_place = |file: &Differs| match given.get(&file.path) {
        Some([_, theirs]) if as_given.contains(file.path.as_str()) => theirs.clone(),
        _ => file.sides[1].clone(),
    };
    let mut moved = Vec::new();
    for file in &back {
        let [now, with_it] = &file.sides;
        if written.contains(file.path.as_str()) {
            continue;
        }
        let theirs = given.get(&file.path).unwrap_or(&file.sides);
        let known = with_it.as_ref().and_then(|_| of_person(theirs, now));
        if let Some((all, gone)) = known {
            if gone.len() * 2 < all {
                // Most of it is there, so this was no cleaning up.
                missing.taken_out.insert(file.path.clone());
                continue;
            }
            moved.push((file, gone));
            continue;
        }
        missing.lost.insert(file.path.clone(), in_place(file));
    }
    // One that is lost can have been the place of the lines of another.
    loop {
        let before = moved.len();
        moved.retain(|(file, gone)| {
            let is_moved = are_elsewhere(&file.path, gone, &missing.lost);
            if !is_moved {
                missing.lost.insert(file.path.clone(), in_place(file));
            }
            is_moved
        });
        if moved.len() == before {
            break;
        }
    }
    for file in &untold {
        let now = &by_chat[&file.path][1];
        let is_known = of_person(&file.sides, now).is_some_and(|(_, gone)| {
            gone.is_empty() || are_elsewhere(&file.path, &gone, &missing.lost)
        });
        if !is_known || stays_out(&file.sides, now) != Some(true) {
            missing.taken_out.insert(file.path.clone());
        }
    }
    Ok(missing)
}

/// Those of these files that are as they were when the copy was made, while the project went on. As they
/// have to be in the copy.
fn reset(
    start: &HashMap<String, Blob>,
    (base, copy): (HashMap<String, Blob>, HashMap<String, Blob>),
    files: &HashSet<String>,
) -> Others {
    let is_free = |path: &str| {
        let mut others = copy.keys();
        !others.any(|other| lies_in(other, path) || lies_in(path, other))
    };
    let files = files
        .iter()
        .filter(|path| copy.get(*path) == start.get(*path) && is_free(path));
    files
        .map(|path| (path.clone(), base.get(path).cloned()))
        .collect()
}

/// Everything but `both_versions`. Second: whether the next time would bring the same.
async fn plan_of(place: &Place, ground: &Ground, seen: &Seen) -> Done<(Plan, bool)> {
    let root = &place.project;
    let base = &ground.base;
    let (mut project, mut copy) = (seen.project.clone(), seen.copy.clone());
    let (missing, of_project, of_copy) = tokio::join!(
        missing_in_copy(place, ground, seen),
        commit_of(root, &project.tree, base),
        commit_of(root, &copy.tree, base),
    );
    (project.commit, copy.commit) = (of_project?, of_copy?);
    let Missing { lost, taken_out } = missing?;
    let kept: Vec<String> = lost.keys().cloned().collect();
    let work = match lost.is_empty() {
        true => copy.clone(),
        false => {
            let tree = tree_with(place, &copy.tree, &lost).await?;
            State {
                commit: commit_of(root, &tree, base).await?,
                tree,
                ..State::default()
            }
        }
    };
    let commits = [project.commit.as_str(), work.commit.as_str()];
    // Every file by its own name. One that was moved on one side and changed on the other goes to the chat:
    // its two names can come apart when something cannot be written, or when it is taken back.
    let (merged, in_both) = join(root, commits, false).await?;
    let mut in_both: Vec<String> = in_both.into_iter().collect();
    in_both.sort_unstable();

    let (to_bring, by_person) = tokio::join!(
        all_between(root, &project.tree, &merged),
        between(root, base, &project.tree),
    );
    let by_person: HashSet<String> = by_person?.into_iter().map(|file| file.path).collect();
    let (to_bring, unnamed) = to_bring?;
    let is_clear = |file: &&Differs| {
        in_both.binary_search(&file.path).is_err() && real_name(&file.path, commits).is_none()
    };
    let files = to_bring.iter().filter(is_clear).map(|file| File {
        path: file.path.clone(),
        kind: match &file.sides {
            [None, _] => Kind::New,
            [_, None] => Kind::Deleted,
            _ => Kind::Changed,
        },
        is_joined: by_person.contains(&file.path),
        takes_out: taken_out.contains(&file.path),
    });
    let files: Vec<File> = files.collect();
    let (mut conflicts, mut is_sure) = (Vec::new(), true);
    if !in_both.is_empty() {
        let (texts, has_all) = texts_of(place, &merged, &in_both).await?;
        is_sure = has_all;
        for path in in_both {
            let text = texts.get(&path);
            let has_marks = text.is_some_and(|text| {
                let begin = format!("<<<<<<< {}", project.commit);
                let end = format!(">>>>>>> {}", work.commit);
                has_line(&text.bytes, &begin) && has_line(&text.bytes, &end)
            });
            let is_lfs = text.is_some_and(|text| text.bytes.starts_with(LFS_POINTER));
            conflicts.push((path, !has_marks || is_lfs));
        }
    }
    let to_bring = to_bring.into_iter().map(|file| file.path).collect();
    let mut left_out = copy.left_out;
    left_out.extend(unnamed);
    left_out.sort_unstable();
    left_out.dedup();
    let mut respelled = copy.respelled;
    respelled.retain(|name| !project.respelled.contains(name));
    let plan = Plan {
        both_versions: Vec::new(),
        to_bring,
        project,
        copy: State {
            left_out,
            respelled,
            absent: copy.absent,
            ..work
        },
        found: copy.tree,
        base: base.clone(),
        merged,
        files,
        conflicts,
        kept,
    };
    Ok((plan, is_sure))
}

/// Where one side has a file and the other a folder of that name, Git calls the file `util~<commit>` in
/// what it joins. This is its name without that.
fn real_name<'a>(path: &'a str, commits: [&str; 2]) -> Option<&'a str> {
    let is_number = |rest: &str| {
        let number = rest.strip_prefix('_').unwrap_or_default();
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    };
    commits.iter().find_map(|commit| {
        let (name, rest) = path.split_once(&format!("~{commit}"))?;
        (rest.is_empty() || is_number(rest)).then_some(name)
    })
}

fn has_line(text: &[u8], line: &str) -> bool {
    let mut lines = text.split(|byte| *byte == b'\n');
    lines.any(|one| one.strip_suffix(b"\r").unwrap_or(one) == line.as_bytes())
}

/// Those that still have both versions of some lines.
fn with_marks(root: &Path, mut paths: Vec<String>) -> Vec<String> {
    paths.retain(|path| match read(root, path, MOST_AT_ONCE) {
        Found::File(now) => MARKS.iter().all(|mark| has_line(&now.bytes, mark)),
        _ => false,
    });
    paths
}

/// The files of a tree as they would lie in the project, with the person's settings for line ends and the
/// filters of the repository. Second: `false` when one could not be read, for example because another
/// program held it open.
async fn texts_of(
    place: &Place,
    tree: &str,
    paths: &[String],
) -> Done<(HashMap<String, Content>, bool)> {
    let index = Scratch::new(&place.scratch, "idx")?;
    let folder = Scratch::new(&place.scratch, "files")?;
    let on = || git(&place.project).with_index(&index.0).slow();
    on().run(&["read-tree", tree]).await?;
    let there = on().names(&["ls-files", "--stage", "-z"]).await?;
    let there = there.iter().filter_map(|line| line.split_once('\t'));
    let there: HashMap<&str, &str> = there.map(|(meta, path)| (path, meta)).collect();
    let wanted = paths.iter().filter(|path| {
        // A link would be a link here too.
        there
            .get(path.as_str())
            .is_some_and(|meta| meta.starts_with("100"))
    });
    let wanted: Vec<&String> = wanted.collect();
    if wanted.is_empty() {
        return Ok((HashMap::new(), true));
    }
    fs::create_dir_all(&folder.0).map_err(|err| No::Git(err.to_string()))?;
    let prefix = format!("--prefix={}/", folder.0.to_string_lossy());
    on().feed(&["checkout-index", "-f", "-z", "--stdin", &prefix], &wanted)
        .await?;
    let paths: Vec<String> = wanted.iter().map(|path| (*path).clone()).collect();
    let is_program: Vec<bool> = paths
        .iter()
        .map(|path| there[path.as_str()].starts_with("100755"))
        .collect();
    let root = folder.0.clone();
    let read = tokio::task::spawn_blocking(move || {
        let names: Vec<&str> = paths.iter().map(String::as_str).collect();
        let found = look_at_all(&root, &names, MOST_AT_ONCE);
        let is_read = |found: &Found| matches!(found, Found::File(_) | Found::No(Why::TooLarge));
        let has_all = found.iter().all(is_read);
        let found = found.into_iter().zip(is_program).zip(&paths);
        let texts = found.filter_map(|((found, is_program), path)| match found {
            Found::File(content) => {
                let bytes = content.bytes;
                Some((path.clone(), Content { bytes, is_program }))
            }
            _ => None,
        });
        (texts.collect(), has_all)
    });
    let texts = read.await.unwrap_or_default();
    drop(folder);
    Ok(texts)
}

/// The files that go into the project, with what lies there now. Nobody can write them in a way that would
/// lose something: each one is compared again right before it is written.
pub async fn to_bring(place: &Place, plan: &Plan) -> Done<Ready> {
    let root = &place.project;
    let (changes, from_copy) = tokio::join!(
        between(root, &plan.project.tree, &plan.merged),
        // What was put back for the person is not in the folder of the copy.
        blobs_at(root, &plan.found),
    );
    let sides = Sides {
        to: &place.project,
        seen: &plan.project,
        newer: HashSet::new(),
        from: &place.copy,
        in_from: &from_copy?,
        absent_there: &plan.copy.absent,
    };
    swaps(place, sides, &plan.merged, changes?).await
}

/// The files that go into the copy, so that the project as it is now is in there too, and both versions
/// where the same lines were changed. What is no text becomes as in the project.
pub async fn to_take_in(place: &Place, plan: &Plan) -> Done<Ready> {
    let root = &place.project;
    let theirs = blobs_at(root, &plan.project.tree).await?;
    let whole = plan.conflicts.iter().filter(|(_, is_whole)| *is_whole);
    let whole = whole.map(|(path, _)| (path.clone(), theirs.get(path).cloned()));
    let mut whole: Others = whole.collect();
    let mut merged = plan.merged.clone();
    if !whole.is_empty() {
        let commits = [plan.project.commit.as_str(), plan.copy.commit.as_str()];
        let files: Vec<&String> = whole
            .iter()
            .filter(|(_, blob)| blob.is_some())
            .map(|(path, _)| path)
            .collect();
        let all = blobs_at(root, &merged).await?;
        // Where the project has a file, the copy can have a folder of that name.
        let goes = all.into_keys().filter(|path| {
            real_name(path, commits).is_some() || files.iter().any(|file| lies_in(path, file))
        });
        let goes: Vec<String> = goes.collect();
        whole.extend(goes.into_iter().map(|path| (path, None)));
        merged = tree_with(place, &merged, &whole).await?;
    }
    // Not as in the plan: what the person had and the copy lost comes back with this. What somebody wrote
    // since the plan was made is not in `merged`.
    let (now, again) = tokio::join!(
        files_of(&place.copy, &place.scratch, &plan.project.tree),
        files_of(&place.copy, &place.scratch, &plan.base),
    );
    let (now, again) = (now?, again?);
    let (changes, newer) = tokio::join!(
        between(root, &now.tree, &merged),
        between(root, &plan.found, &again.tree),
    );
    let changes = changes?;
    let sides = Sides {
        to: &place.copy,
        seen: &now,
        newer: newer?.into_iter().map(|file| file.path).collect(),
        from: &place.project,
        in_from: &theirs,
        absent_there: &plan.project.absent,
    };
    let mut ready = swaps(place, sides, &merged, changes).await?;
    let names = [
        (format!("<<<<<<< {}", plan.project.commit), MARKS[0]),
        (format!(">>>>>>> {}", plan.copy.commit), MARKS[1]),
    ];
    let in_text = plan.conflicts.iter().filter(|(_, is_whole)| !is_whole);
    let in_text: HashSet<&str> = in_text.map(|(path, _)| path.as_str()).collect();
    for swap in &mut ready.swaps {
        let Some(after) = &mut swap.after else {
            continue;
        };
        if in_text.contains(swap.path.as_str()) {
            for (long, short) in &names {
                after.bytes = replaced(&after.bytes, long.as_bytes(), short.as_bytes());
            }
        }
    }
    Ok(ready)
}

fn replaced(text: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut done = Vec::with_capacity(text.len());
    let mut from = 0;
    for at in memchr::memmem::find_iter(text, old) {
        done.extend_from_slice(&text[from..at]);
        done.extend_from_slice(new);
        from = at + old.len();
    }
    done.extend_from_slice(&text[from..]);
    done
}

/// From where to where files go.
struct Sides<'a> {
    to: &'a Path,
    /// What was there when everything was compared.
    seen: &'a State,
    /// What was written there in the meantime, as far as that is known already.
    newer: HashSet<String>,
    from: &'a Path,
    in_from: &'a HashMap<String, Blob>,
    /// Files of `from` that only Git has.
    absent_there: &'a HashSet<String>,
}

/// Whether the disk keeps which files may be started as programs. Elsewhere only Git's index has it.
async fn keeps_rights(root: &Path) -> bool {
    let args = ["config", "--type=bool", "--get", "core.fileMode"];
    !cfg!(windows)
        && git(root)
            .line(&args)
            .await
            .map_or(true, |said| said != "false")
}

/// Names of a tree, in the form of [`same_name`], and how many files have them. Empty where that is always
/// one.
async fn twins_in(root: &Path, tree: &str) -> Done<HashMap<String, usize>> {
    let mut names = HashMap::new();
    if cfg!(any(windows, target_os = "macos")) {
        let args = ["ls-tree", "-r", "-z", "--full-tree", "--name-only", tree];
        for name in git(root).names(&args).await? {
            *names.entry(same_name(&name)).or_default() += 1;
        }
    }
    Ok(names)
}

/// A text that got the line ends of the file whose place it takes.
struct Turned {
    path: String,
    as_it_was: Vec<u8>,
    blobs: Vec<String>,
}

/// `changes` of the folder `to`, whose new side is in `tree`. Where `from` has the very same, its file is
/// taken byte for byte: out of Git its line ends could be others.
async fn swaps(place: &Place, sides: Sides<'_>, tree: &str, changes: Vec<Differs>) -> Done<Ready> {
    let Sides {
        to,
        seen,
        newer: mut written,
        from,
        in_from,
        absent_there,
    } = sides;
    if changes.is_empty() {
        return Ok(Ready::default());
    }
    let is_link = |side: &Option<Blob>| side.as_ref().is_some_and(|(mode, _)| mode == "120000");
    let is_same = |file: &Differs| {
        in_from.get(&file.path) == file.sides[1].as_ref() && !absent_there.contains(&file.path)
    };
    let of_git = changes.iter().filter(|file| {
        file.sides[1].is_some() && !file.sides.iter().any(is_link) && !is_same(file)
    });
    let of_git: Vec<String> = of_git.map(|file| file.path.clone()).collect();

    let all: Vec<String> = changes.iter().map(|file| file.path.clone()).collect();
    let root = to.to_path_buf();
    let present = tokio::task::spawn_blocking(move || {
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        look_at_all(&root, &all, MOST_AT_ONCE)
    });
    let unread = |_| No::Git("the files could not be read".to_string());
    let present = present.await.map_err(unread)?;
    // Since they were compared somebody may have written one of them. What is written from here on is
    // seen right before its place is taken.
    let (texts, now, twins, keeps_rights) = tokio::join!(
        texts_of(place, tree, &of_git),
        files_of(to, &place.scratch, &seen.tree),
        twins_in(&place.project, tree),
        keeps_rights(to),
    );
    let ((mut texts, _), now, twins) = (texts?, now?, twins?);
    if now.tree != seen.tree {
        let newer = between(&place.project, &seen.tree, &now.tree).await?;
        written.extend(newer.into_iter().map(|file| file.path));
    }
    // On this disk the other one is the same file.
    let has_twin = move |file: &Differs| {
        let count = twins.get(&same_name(&file.path)).copied();
        let comes_or_goes = file.sides.iter().any(Option::is_none);
        comes_or_goes && count.unwrap_or(0) > usize::from(file.sides[1].is_some())
    };
    let has_other_rights = move |file: &Differs| match &file.sides {
        [Some((old, one)), Some((new, other))] => !keeps_rights && one == other && old != new,
        _ => false,
    };

    let (root, other_root) = (to.to_path_buf(), from.to_path_buf());
    let absent = seen.absent.clone();
    let files: Vec<(Differs, bool)> = changes
        .into_iter()
        .map(|file| {
            let is_same = is_same(&file);
            (file, is_same)
        })
        .collect();
    let read = tokio::task::spawn_blocking(move || {
        let mut ready = Ready::default();
        let mut turned = Vec::new();
        let mut room = [MOST_AT_ONCE; 2];
        for ((change, is_same), present) in files.iter().zip(present) {
            let path = &change.path;
            let is_newer = written.contains(path);
            let is_hidden = absent.contains(path) && change.sides[1].is_none();
            let before = match (present, &change.sides[0]) {
                _ if change.sides.iter().any(is_link) => Err(Why::Link),
                _ if is_newer => Err(Why::ChangedJustNow),
                _ if has_twin(change) => Err(Why::SameName),
                _ if has_other_rights(change) => Err(Why::Rights),
                (Found::Nothing, Some(_)) if is_hidden => Err(Why::Hidden),
                (Found::File(now), Some(_)) => Ok(Some(now)),
                (Found::Nothing, None) => Ok(None),
                (Found::Nothing, Some(_)) if absent.contains(path) => Ok(None),
                // A folder that goes with this can lie there.
                (Found::No(Why::Link), None) => is_freed(&root, path, &files).map(|()| None),
                // Git shows no such file: it is ignored, and it is the person's.
                (Found::File(_), None) => Err(Why::InTheWay),
                (Found::Nothing, Some(_)) => Err(Why::ChangedJustNow),
                (Found::No(why), _) => Err(why),
            };
            let after = match &change.sides[1] {
                None => Ok(None),
                Some((mode, _)) => {
                    let found = match is_same {
                        true => read(&other_root, path, MOST_AT_ONCE),
                        false => texts
                            .remove(path)
                            .map_or(Found::No(Why::TooLarge), Found::File),
                    };
                    match found {
                        Found::File(Content { bytes, is_program }) => {
                            // Where Git does not look at it, only the files themselves know. On some disks
                            // all of them look as if they could be started.
                            let is_script = *is_same && is_program && bytes.starts_with(b"#!");
                            let is_program = match &before {
                                Ok(Some(before)) if !keeps_rights => before.is_program,
                                _ => mode == "100755" || !keeps_rights && is_script,
                            };
                            Ok(Some(Content { bytes, is_program }))
                        }
                        Found::Nothing => Err(Why::ChangedJustNow),
                        Found::No(why) => Err(why),
                    }
                }
            };
            let (before, mut after) = match (before, after) {
                (Ok(before), Ok(after)) => (before, after),
                (Err(why), _) | (_, Err(why)) => {
                    ready.left.push((path.clone(), why));
                    continue;
                }
            };
            let size =
                |side: &Option<Content>| side.as_ref().map_or(0, |now| now.bytes.len() as u64);
            let sizes = [size(&before), size(&after)];
            if sizes.iter().zip(&room).any(|(size, room)| size > room) {
                ready.left.push((path.clone(), Why::TooLarge));
                continue;
            }
            room = [room[0] - sizes[0], room[1] - sizes[1]];
            if let Some(content) = after.take() {
                let same_ends = with_ends_of(content.clone(), &before);
                if same_ends.bytes != content.bytes {
                    let blobs = change.sides.iter().flatten();
                    turned.push(Turned {
                        path: path.clone(),
                        as_it_was: content.bytes,
                        blobs: blobs.map(|(_, blob)| blob.clone()).collect(),
                    });
                }
                after = Some(same_ends);
            }
            ready.swaps.push(Swap {
                path: path.clone(),
                before,
                after,
            });
        }
        leave_what_hangs_together(&mut ready, &files);
        (ready, turned)
    });
    let (mut ready, turned) = read.await.map_err(unread)?;
    if !turned.is_empty() {
        turn_back(place, to, &mut ready, turned).await?;
    }
    Ok(ready)
}

/// Other line ends are no change only where Git takes both for the same. Elsewhere they are what the chat
/// did, or the next comparison would find a change in every line.
async fn turn_back(place: &Place, to: &Path, ready: &mut Ready, turned: Vec<Turned>) -> Done<()> {
    let paths = turned.iter().map(|file| file.path.as_str()).collect();
    let blobs: BTreeSet<&str> = turned
        .iter()
        .flat_map(|file| file.blobs.iter().map(String::as_str))
        .collect();
    let (is_free, dos) = tokio::join!(free_ends(to, paths), with_dos_ends(&place.project, blobs));
    let dos = dos?;
    let back = turned
        .iter()
        .filter(|file| !is_free(&file.path) || file.blobs.iter().any(|blob| dos.contains(blob)));
    let back: HashMap<&str, &Vec<u8>> = back
        .map(|file| (file.path.as_str(), &file.as_it_was))
        .collect();
    for swap in &mut ready.swaps {
        if let (Some(bytes), Some(after)) = (back.get(swap.path.as_str()), &mut swap.after) {
            after.bytes = bytes.to_vec();
        }
    }
    Ok(())
}

/// What these blobs hold, except for those that are larger than `most`.
async fn contents_of(
    root: &Path,
    blobs: BTreeSet<&str>,
    most: Option<usize>,
) -> Done<HashMap<String, Vec<u8>>> {
    if blobs.is_empty() {
        return Ok(HashMap::new());
    }
    let ask = |what: &'static str, asked: String| {
        let on = git(root).slow();
        async move {
            on.ends_with(&[0], &["cat-file", what], asked.into_bytes())
                .await
        }
    };
    let mut asked: String = blobs.iter().map(|blob| format!("{blob}\n")).collect();
    if let Some(most) = most {
        let sizes = ask("--batch-check", asked).await?;
        // "<blob> blob <size>"
        let small = String::from_utf8_lossy(&sizes);
        let small = small.lines().filter_map(|line| {
            let mut parts = line.split(' ');
            let (blob, size) = (parts.next()?, parts.nth(1)?);
            (size.parse::<usize>().ok()? <= most).then(|| format!("{blob}\n"))
        });
        asked = small.collect();
    }
    let said = ask("--batch", asked).await?;
    let mut rest = &said[..];
    let mut found = HashMap::new();
    // The same, then what it holds, and the end of a line.
    while let Some(end) = memchr::memchr(b'\n', rest) {
        let head = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 1..];
        let mut head = head.split(' ');
        let (Some(blob), Some(_), Some(size)) = (head.next(), head.next(), head.next()) else {
            continue;
        };
        let size = size.parse::<usize>().unwrap_or(0).min(rest.len());
        found.insert(blob.to_string(), rest[..size].to_vec());
        rest = rest.get(size + 1..).unwrap_or_default();
    }
    Ok(found)
}

/// Those of these files that have such line ends in Git itself.
async fn with_dos_ends(root: &Path, blobs: BTreeSet<&str>) -> Done<HashSet<String>> {
    let texts = contents_of(root, blobs, None).await?;
    let dos = texts
        .into_iter()
        .filter(|(_, text)| memchr::memmem::find(text, b"\r\n").is_some());
    Ok(dos.map(|(blob, _)| blob).collect())
}

/// Whether what lies there goes away together with this.
fn is_freed(root: &Path, path: &str, all: &[(Differs, bool)]) -> Result<(), Why> {
    let gone = all.iter().filter(|(other, _)| other.sides[1].is_none());
    let gone = gone.map(|(other, _)| other.path.as_str());
    let (in_it, above): (Vec<&str>, Vec<&str>) = gone
        .filter(|other| lies_in(other, path) || lies_in(path, other))
        .partition(|other| lies_in(other, path));
    if !above.is_empty() {
        return Ok(());
    }
    let is_folder = fs::symlink_metadata(root.join(path)).is_ok_and(|meta| meta.is_dir());
    if !is_folder || (in_it.is_empty() && !has_only_folders(&root.join(path))) {
        return Err(Why::Link);
    }
    // What Git ignores would keep the folder there.
    let in_it: HashSet<String> = in_it.into_iter().map(same_name).collect();
    let mut folders = vec![path.to_string()];
    while let Some(folder) = folders.pop() {
        let entries = fs::read_dir(root.join(&folder)).map_err(|_| Why::Link)?;
        for entry in entries.flatten() {
            let path = format!("{folder}/{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                folders.push(path);
            } else if !in_it.contains(&same_name(&path)) {
                return Err(Why::InTheWay);
            }
        }
    }
    Ok(())
}

/// Where a file takes the place of a folder, or the other way round, either all of it is done or nothing.
fn leave_what_hangs_together(ready: &mut Ready, all: &[(Differs, bool)]) {
    let goes: HashMap<&str, bool> = all
        .iter()
        .map(|(file, _)| (file.path.as_str(), file.sides[1].is_none()))
        .collect();
    let mut at = 0;
    while let Some((left, why)) = ready.left.get(at).cloned() {
        let hangs = |path: &str| {
            goes.get(path) != goes.get(left.as_str())
                && (lies_in(path, &left) || lies_in(&left, path))
        };
        let with_it = ready.swaps.iter().filter(|swap| hangs(&swap.path));
        let with_it: Vec<(String, Why)> = with_it.map(|swap| (swap.path.clone(), why)).collect();
        if !with_it.is_empty() {
            ready.swaps.retain(|swap| !hangs(&swap.path));
            ready.left.extend(with_it);
        }
        at += 1;
    }
}

/// What both sides have in common after these files of the copy went into the project.
pub async fn ground_after(
    place: &Place,
    ground: &Ground,
    plan: &Plan,
    done: &[String],
) -> Done<Ground> {
    let root = &place.project;
    let is_one = ground.floor == ground.base;
    let of_floor = async {
        match is_one {
            true => Ok(Default::default()),
            false => {
                tokio::try_join!(tree_of(root, &ground.floor), blobs_at(root, &ground.floor))
            }
        }
    };
    let (now, before, of_floor, keeps_rights) = tokio::join!(
        blobs_at(root, &plan.copy.tree),
        blobs_at(root, &ground.base),
        of_floor,
        keeps_rights(root),
    );
    let (now, before, (floor, old)) = (now?, before?, of_floor?);
    // The text is there, and the rights are still as they were.
    let as_written = |path: &String, blob: Option<&Blob>| {
        let (mode, blob) = blob?;
        let mode = match before.get(path) {
            _ if keeps_rights || !is_file(mode) => mode,
            Some((before, _)) if is_file(before) => before,
            _ => PLAIN,
        };
        Some((mode.to_string(), blob.clone()))
    };
    let others = done
        .iter()
        .map(|path| (path.clone(), as_written(path, now.get(path))));
    let others: Others = others.collect();
    let base = with_others(place, &ground.base, &others);
    if is_one {
        let base = base.await?.commit;
        let floor = base.clone();
        return Ok(Ground { base, floor });
    }
    let sides = [ground.base.as_str(), &plan.copy.tree];
    let (base, joined) = tokio::try_join!(base, async {
        let joined = with_changes(root, &floor, sides).await?;
        let clear = blobs_at(root, &joined.tree).await?;
        Ok((joined, clear))
    })?;
    let (joined, clear) = joined;
    // The chat's own work is no change of the person, also when the chat takes it back. Lines of the person
    // in the same file stay theirs.
    let (unclear, sure): (Vec<&String>, Vec<&String>) = done
        .iter()
        .partition(|path| goes_with(path, &joined.unclear));
    let mut others: Others = sure
        .into_iter()
        .map(|path| (path.clone(), as_written(path, clear.get(path))))
        .collect();
    let without = without_person(root, &unclear, [&old, &before, &now]).await?;
    for (path, blob) in without {
        others.insert(path.clone(), as_written(&path, blob.as_ref()));
    }
    let floor = with_others(place, &ground.floor, &others).await?;
    Ok(Ground {
        base: base.commit,
        floor: floor.commit,
    })
}

/// A place where two texts differ: the lines of the old one, and those of the new one.
type Hunk = [Range<usize>; 2];

async fn hunks_between(root: &Path, one: &str, other: &str) -> Done<Vec<Hunk>> {
    let args = [
        "diff",
        "--unified=0",
        "--inter-hunk-context=0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--text",
        one,
        other,
    ];
    let said = git(root).run(&args).await?;
    Ok(hunks_in(&said))
}

/// "@@ -<line>,<how many> +<line>,<how many> @@" at the begin of each. All other lines begin differently.
fn hunks_in(said: &[u8]) -> Vec<Hunk> {
    let range = |part: &str| {
        let (at, count) = part.split_once(',').unwrap_or((part, "1"));
        let (at, count): (usize, usize) = (at.parse().ok()?, count.parse().ok()?);
        // Without a line of its own it names the one before.
        let at = if count == 0 { at } else { at.checked_sub(1)? };
        Some(at..at + count)
    };
    let heads = said.split(|byte| *byte == b'\n');
    let heads = heads.filter_map(|line| line.strip_prefix(b"@@ -"));
    let hunks = heads.filter_map(|head| {
        let head = String::from_utf8_lossy(head);
        let mut parts = head.split(' ');
        let (old, new) = (parts.next()?, parts.next()?.strip_prefix('+')?);
        Some([range(old)?, range(new)?])
    });
    hunks.collect()
}

/// What the chat made of `base` in `now`, put into `old`, which the person had before. `by_person` leads
/// from `base` to `old`, and `by_chat` to `now`. Where both changed the same lines, those of the chat
/// count, without those `of_person`, and what the person took out stands with them, so that it stays taken
/// out.
fn taken_apart(
    [old, base, now]: [&[u8]; 3],
    [by_person, by_chat]: [&[Hunk]; 2],
    of_person: &HashSet<&[u8]>,
) -> Vec<u8> {
    let [old, base, now] = [old, base, now].map(|text| -> Vec<&[u8]> {
        let lines = text.split_inclusive(|byte| *byte == b'\n');
        lines.collect()
    });
    let some = |lines: &[&[u8]], which: Range<usize>| -> Vec<Vec<u8>> {
        let lines = lines.get(which).unwrap_or_default();
        lines.iter().map(|line| line.to_vec()).collect()
    };
    let is_beside =
        |[one, _]: &Hunk, [other, _]: &Hunk| one.start <= other.end && other.start <= one.end;
    // The chat put lines there again that the person had taken out.
    let puts_back = |one: &(&Hunk, bool), other: &(&Hunk, bool)| {
        let (person, chat) = match (one, other) {
            ((person, false), (chat, true)) | ((chat, true), (person, false)) => (person, chat),
            _ => return false,
        };
        let back = some(&now, chat[1].clone());
        let mut before = some(&old, person[1].clone()).into_iter();
        is_beside(person, chat) && before.any(|line| is_among(&back, &line))
    };
    let all_now: HashSet<&[u8]> = now.iter().map(|line| without_end(line)).collect();
    // Later nobody could tell by these that the person took them out.
    let say_nothing = |lines: &[Vec<u8>]| {
        let mut lines = lines.iter();
        !lines.any(|line| !lines_in(line).is_empty() && !all_now.contains(without_end(line)))
    };
    let of_both = by_person.iter().map(|hunk| (hunk, false));
    let of_both = of_both.chain(by_chat.iter().map(|hunk| (hunk, true)));
    let mut hunks: Vec<(&Hunk, bool)> = of_both.collect();
    hunks.sort_by_key(|([there, _], is_chat)| (there.start, there.end, *is_chat));
    let mut lines = Vec::new();
    let mut at = 0;
    let mut rest = &hunks[..];
    while let Some(([there, _], _)) = rest.first() {
        let begin = there.start;
        let (mut end, mut count) = (there.end, 1);
        while let Some(next) = rest.get(count) {
            let [there, _] = next.0;
            if there.start >= end && !rest[..count].iter().any(|one| puts_back(one, next)) {
                break;
            }
            end = end.max(there.end);
            count += 1;
        }
        let (together, others) = rest.split_at(count);
        rest = others;
        lines.extend(some(&base, at..begin));
        at = end;
        if let [(hunk, is_chat)] = together {
            let text = some(if *is_chat { &now } else { &old }, hunk[1].clone());
            let is_beside = !is_chat && by_chat.iter().any(|chat| is_beside(hunk, chat));
            if !is_beside || !say_nothing(&text) {
                lines.extend(text);
            }
            continue;
        }
        let mut of_chat = together.iter().filter(|(_, is_chat)| *is_chat);
        let Some(([first, first_now], _)) = of_chat.next() else {
            continue;
        };
        let (last, last_now) = of_chat
            .next_back()
            .map_or((first, first_now), |([there, now], _)| (there, now));
        let begin = (first_now.start + begin).saturating_sub(first.start);
        let mut text = some(&now, begin..last_now.end + end - last.end);
        text.retain(|line| !of_person.contains(line.trim_ascii()));
        for (hunk, _) in together.iter().filter(|(_, is_chat)| !is_chat) {
            let before = some(&old, hunk[1].clone());
            let (_, out): (Vec<_>, Vec<_>) = before
                .iter()
                .cloned()
                .partition(|line| is_among(&text, line));
            if !say_nothing(&out) {
                text = with_taken_out(text, before);
            }
        }
        lines.extend(text);
    }
    lines.extend(some(&base, at..base.len()));
    let count = lines.len();
    for line in lines.iter_mut().take(count.saturating_sub(1)) {
        // It was the last one.
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
    }
    lines.concat()
}

fn is_among(lines: &[Vec<u8>], line: &[u8]) -> bool {
    lines
        .iter()
        .any(|other| without_end(other) == without_end(line))
}

/// `text` with those lines of `before` that it does not have. They stand as they did next to lines that are
/// in both, else at the end.
fn with_taken_out(text: Vec<Vec<u8>>, before: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let (mut from, mut out) = (0, Vec::new());
    // For each line of `text` what comes before it, and what comes last.
    let mut places: Vec<Vec<Vec<u8>>> = vec![Vec::new(); text.len() + 1];
    for line in before {
        let mut rest = text[from..].iter();
        if let Some(at) = rest.position(|other| without_end(other) == without_end(&line)) {
            // The first ones stand before it, all others after the line before them.
            places[if from == 0 { at } else { from }].append(&mut out);
            from += at + 1;
        } else if !is_among(&text, &line) {
            out.push(line);
        }
    }
    places[if from == 0 { text.len() } else { from }].append(&mut out);
    let last = places.pop().unwrap_or_default();
    let all = places.into_iter().zip(text);
    let all = all.flat_map(|(mut lines, line)| {
        lines.push(line);
        lines
    });
    all.chain(last).collect()
}

/// These files as they are `now`, without what came in from `floor` to `base`. For those that Git cannot
/// take apart, because both wrote side by side.
async fn without_person(
    root: &Path,
    paths: &[&String],
    sides: [&HashMap<String, Blob>; 3],
) -> Done<Others> {
    let all = paths.iter().map(|path| sides.map(|side| side.get(*path)));
    let all: Vec<[Option<&Blob>; 3]> = all.collect();
    let blobs = all
        .iter()
        .flatten()
        .flatten()
        .map(|(_, blob)| blob.as_str());
    // They have just been written, so all of them can be read.
    let texts = contents_of(root, blobs.collect(), None).await?;
    let text = |side: Option<&Blob>| match side {
        None => Some(&[][..]),
        Some((_, blob)) => texts.get(blob).map(Vec::as_slice),
    };
    let mut others = Others::new();
    for (path, [floor, base, now]) in paths.iter().zip(all) {
        let mut blob = now.cloned();
        if let (Some(old), Some(new), Some(there), Some((_, name))) =
            (text(floor), text(base), text(now), &mut blob)
        {
            let mut of_person = lines_in(new);
            lines_in(old).iter().for_each(|line| {
                of_person.remove(line);
            });
            let rest = match (floor, base) {
                (Some((_, floor)), Some((_, base))) => {
                    let (by_person, by_chat) = tokio::try_join!(
                        hunks_between(root, base, floor),
                        hunks_between(root, base, name),
                    )?;
                    taken_apart([old, new, there], [&by_person, &by_chat], &of_person)
                }
                _ => {
                    let lines = there.split_inclusive(|byte| *byte == b'\n');
                    let lines = lines.filter(|line| !of_person.contains(line.trim_ascii()));
                    lines.collect::<Vec<&[u8]>>().concat()
                }
            };
            if rest != there {
                let args = ["hash-object", "-w", "--stdin"];
                let said = git(root).ends_with(&[0], &args, rest).await?;
                *name = String::from_utf8_lossy(&said).trim().to_string();
            }
        }
        others.insert((*path).clone(), blob);
    }
    Ok(others)
}

/// A file as it is without further rights.
const PLAIN: &str = "100644";

fn is_file(mode: &str) -> bool {
    mode.starts_with("100")
}

/// How many files of a copy that is not laid out are not in the project, as far as Mirk knows.
pub async fn count_in(place: &Place, ground: &Ground, last: &str) -> Done<usize> {
    let differ = between(&place.project, &ground.base, last).await?;
    Ok(differ.len())
}

/// Those of these files that the copy had, also as a folder of that name.
pub async fn had(place: &Place, plan: &Plan, paths: &[&str]) -> Done<HashSet<String>> {
    let all = blobs_at(&place.project, &plan.copy.tree).await?;
    let had = paths
        .iter()
        .filter(|path| all.contains_key(**path) || all.keys().any(|inner| lies_in(inner, path)));
    Ok(had.map(ToString::to_string).collect())
}

/// What both sides have in common after the project as it is now went into the copy, except for `not_done`.
pub async fn ground_joined(
    place: &Place,
    ground: &Ground,
    project: &State,
    not_done: &[String],
) -> Done<Ground> {
    let root = &place.project;
    let (old, keeps_rights) = tokio::join!(blobs_at(root, &ground.base), keeps_rights(&place.copy));
    let old = old?;
    let others = not_done
        .iter()
        .map(|path| (path.clone(), old.get(path).cloned()));
    let mut others: Others = others.collect();
    if !keeps_rights {
        // Only the text came into the copy. That a program may be started now is a change of the project.
        for file in between(root, &ground.base, &project.tree).await? {
            let [before, Some((mode, blob))] = file.sides else {
                continue;
            };
            let before = before.map_or_else(|| PLAIN.to_string(), |(mode, _)| mode);
            if is_file(&mode) && is_file(&before) && mode != before {
                others.entry(file.path).or_insert(Some((before, blob)));
            }
        }
    }
    let base = with_others(place, &project.commit, &others).await?;
    Ok(Ground {
        base: base.commit,
        floor: ground.floor.clone(),
    })
}

/// The ground again as it was in `old` at these places.
pub async fn ground_back(
    place: &Place,
    ground: &Ground,
    old: &Ground,
    paths: &[String],
) -> Done<Ground> {
    let (base, floor) = tokio::try_join!(
        with_old(place, &ground.base, &old.base, paths),
        with_old(place, &ground.floor, &old.floor, paths),
    )?;
    Ok(Ground { base, floor })
}

async fn with_old(place: &Place, now: &str, old: &str, paths: &[String]) -> Done<String> {
    let old = blobs_at(&place.project, old).await?;
    let others = paths
        .iter()
        .map(|path| (path.clone(), old.get(path).cloned()));
    let back = with_others(place, now, &others.collect()).await?;
    Ok(back.commit)
}

/// What only the copy has: files that Git ignores and that the project does not have like this. A folder
/// that Git ignores as a whole ends with a slash.
pub async fn only_here(place: &Place) -> Done<Vec<String>> {
    let args = [
        "ls-files",
        "-o",
        "-i",
        "--exclude-standard",
        "--directory",
        "-z",
    ];
    let ignored = git(&place.copy).slow().run(&args).await?;
    let (copy, project) = (place.copy.clone(), place.project.clone());
    let compared = tokio::task::spawn_blocking(move || {
        let mut found: Vec<String> = unreadable_in(&ignored).collect();
        let mut room = MOST_IGNORED;
        for path in parts_of(&ignored) {
            match path.ends_with('/') {
                true if is_made_again(&path) => {}
                true if !project.join(&path).is_dir() => found.push(path),
                true => found.extend(others_in(&copy, &project, &path, &mut room)),
                false if is_same_file(&copy, &project, &path, &mut room) => {}
                false => found.push(path),
            }
        }
        found
    });
    compared
        .await
        .map_err(|_| No::Git("the files could not be read".to_string()))
}

/// `room`: so many bytes are still read for this. Mirk copies no larger files of this kind.
fn is_same_file(copy: &Path, project: &Path, path: &str, room: &mut u64) -> bool {
    const OF_THE_SYSTEM: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];
    if OF_THE_SYSTEM.contains(&path.rsplit('/').next().unwrap_or_default()) {
        return true;
    }
    let both = [copy, project].map(|root| root.join(path));
    let sizes = both
        .each_ref()
        .map(|file| fs::metadata(file).map(|meta| meta.len()));
    let [Ok(one), Ok(other)] = sizes else {
        return false;
    };
    if one != other || one > *room {
        return false;
    }
    *room -= one;
    let [here, there] = both.map(|file| fs::read(file).ok());
    here == there
}

/// The files of an ignored folder that the project does not have like this, or the folder itself when they
/// are many. Goes through no link.
fn others_in(copy: &Path, project: &Path, folder: &str, room: &mut u64) -> Vec<String> {
    let mut found = Vec::new();
    let mut looked_at = 0;
    let mut folders = vec![folder.to_string()];
    while let Some(at) = folders.pop() {
        for entry in fs::read_dir(copy.join(&at)).into_iter().flatten().flatten() {
            let path = format!("{at}{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if !is_made_again(&path) {
                    folders.push(format!("{path}/"));
                }
            } else if !is_same_file(copy, project, &path, room) {
                found.push(path);
            }
            looked_at += 1;
            if looked_at > MOST_LOOKED_AT || found.len() > MOST_NAMED {
                return vec![folder.to_string()];
            }
        }
    }
    found.sort_unstable();
    found
}

/// Packages and builds.
fn is_made_again(path: &str) -> bool {
    const MADE: [&str; 27] = [
        "node_modules",
        "target",
        "dist",
        "build",
        "out",
        "__pycache__",
        ".venv",
        "venv",
        ".next",
        ".cache",
        ".turbo",
        ".gradle",
        ".pytest_cache",
        "coverage",
        "bin",
        "obj",
        ".nuxt",
        ".svelte-kit",
        ".parcel-cache",
        ".mypy_cache",
        ".ruff_cache",
        ".tox",
        ".dart_tool",
        "Pods",
        ".terraform",
        ".vite",
        ".eggs",
    ];
    let name = path.trim_end_matches('/').rsplit('/').next();
    name.is_some_and(|name| MADE.contains(&name))
}

/// Moves the copy away in one step: with everything that is in it, or not at all when a program uses it.
pub fn rename_room(room: &Path, to: &Path) -> std::io::Result<()> {
    const TRIES: u32 = 12;
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    for attempt in 1.. {
        match fs::rename(room, to) {
            Err(err) if attempt < TRIES && err.kind() != std::io::ErrorKind::NotFound => {
                std::thread::sleep(Duration::from_millis(250));
            }
            done => return done,
        }
    }
    Ok(())
}

/// Tells Git where the copy lies after [`rename_room`], and the copy where its project is. `git worktree
/// repair` does that for all working trees of the project at once: it also writes into the folder of one
/// that somebody deleted, and fails when another repository lies there now.
pub async fn find_again(place: &Place) -> Done<()> {
    let args = ["rev-parse", "--git-common-dir"];
    let shared = git(&place.project).line(&args).await?;
    let trees = path_norm::real_name(&place.project.join(shared)).join("worktrees");
    note_place(&trees, &place.copy).map_err(|err| No::Git(err.to_string()))
}

/// `trees`: where Git keeps what it knows of the working trees of the project.
fn note_place(trees: &Path, copy: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    let unknown = || std::io::Error::other("it does not know this copy any more");
    // What the file `.git` of a working tree names.
    let named_in = |link: &Path| {
        let text = fs::read_to_string(link).ok()?;
        let name = text.strip_prefix("gitdir:")?.trim();
        (!name.is_empty()).then(|| PathBuf::from(name))
    };
    let link = copy.join(".git");
    let named = named_in(&link).ok_or_else(unknown)?;
    let id = named.file_name().ok_or_else(unknown)?;
    let tree = trees.join(id);
    let note = tree.join("gitdir");
    let before = fs::read_to_string(&note).map_err(|_| unknown())?;
    let real = path_norm::real_name(&link);
    // When Git has forgotten one, another can get its name.
    let holder = path_norm::real_name(&tree.join(before.trim_end_matches(['\r', '\n'])));
    let is_taken = || named_in(&holder).is_some_and(|other| other.file_name() == Some(id));
    // A copy lies only in its own room or, under the same id, in the trash.
    let room = |link: &Path| Some(link.ancestors().nth(2)?.file_name()?.to_owned());
    let is_own = before.trim().is_empty() || room(&holder) == room(&link);
    if holder != real && (!is_own || is_taken()) {
        return Err(unknown());
    }
    let here = format!("{}\n", for_git(&real));
    if before != here {
        fs::write(&note, here)?;
    }
    if path_norm::real_name(&copy.join(&named)) != tree {
        // It is a hidden file, and Windows makes none of these anew. It gets its length at the end: one
        // that is empty after an error would not tell any more which copy this is.
        let mut file = fs::OpenOptions::new().write(true).open(&link)?;
        let line = format!("gitdir: {}\n", for_git(&tree));
        file.write_all(line.as_bytes())?;
        file.set_len(line.len() as u64)?;
    }
    Ok(())
}

/// The branch that is checked out, if any, and the commit.
pub async fn head_of(copy: &Path) -> Done<(Option<String>, String)> {
    let head = git(copy).line(&["rev-parse", "--verify", "HEAD"]).await?;
    let args = ["symbolic-ref", "-q", "--short", "HEAD"];
    let branch = git(copy).line(&args).await;
    Ok((branch.ok(), head))
}

fn head_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

async fn commit_at(root: &Path, name: &str) -> Option<String> {
    let commit = git(root).line(&["rev-parse", "--verify", "-q", name]).await;
    commit.ok().filter(|commit| is_commit(commit))
}

/// Lets the branches go that a copy in the trash holds, so that they can be used elsewhere. `made`: the one
/// that Mirk made at `start`. It goes when it has no commit of its own, and takes those that no branch has.
pub async fn free_branches(
    place: &Place,
    made: &str,
    start: &str,
) -> Done<(Option<String>, String)> {
    let (branch, head) = head_of(&place.copy).await?;
    if branch.is_some() {
        let args = ["update-ref", "--no-deref", "HEAD", &head];
        git(&place.copy).run(&args).await?;
    }
    let root = &place.project;
    let made_ref = head_ref(made);
    let args = [
        "for-each-ref",
        "--count=1",
        "--contains",
        &head,
        "refs/heads",
    ];
    let is_on_branch = !git(root).line(&args).await?.is_empty();
    let at = commit_at(root, &made_ref).await;
    if !is_on_branch && head != start {
        let is_behind = match &at {
            Some(at) => {
                let args = ["merge-base", "--is-ancestor", at, &head];
                git(root).run(&args).await.is_ok()
            }
            None => true,
        };
        let name = match is_behind {
            true => made_ref,
            false => format!("{made_ref}-2"),
        };
        git(root).run(&["update-ref", &name, &head]).await?;
    } else if at.as_deref() == Some(start) {
        git(root)
            .run(&["update-ref", "-d", &made_ref, start])
            .await?;
    }
    Ok((branch, head))
}

/// Checks the branch out again that [`free_branches`] let go, if nobody else went on with it.
pub async fn take_branch(place: &Place, branch: &str, head: &str) -> Done<()> {
    let root = &place.project;
    let name = head_ref(branch);
    let held = git(root)
        .names(&["worktree", "list", "--porcelain", "-z"])
        .await?;
    if held
        .iter()
        .any(|line| line.strip_prefix("branch ") == Some(&name))
    {
        return Ok(());
    }
    match commit_at(root, &name).await {
        Some(at) if at != head => return Ok(()),
        Some(_) => {}
        None => git(root)
            .run(&["update-ref", &name, head])
            .await
            .map(drop)?,
    }
    let args = ["symbolic-ref", "HEAD", &name];
    git(&place.copy).run(&args).await.map(drop)
}

/// Lays the copy out again whose folder somebody deleted, with the files of `last`.
pub async fn make_again(place: &Place, branch: &str, head: &str, last: &str) -> Done<()> {
    let_go_of(place, &place.copy).await;
    // Files that are not there yet would count as deleted ones.
    let mark = place.scratch.join(HALF_MADE);
    let marked = fs::create_dir_all(&place.scratch).and_then(|()| fs::write(&mark, ""));
    marked.map_err(|err| No::Git(err.to_string()))?;
    let name = head_ref(branch);
    let made = match commit_at(&place.project, &name).await {
        Some(_) => lay_out(place, &[], branch, last).await,
        None => lay_out(place, &["--no-track", "-b", branch], head, last).await,
    };
    if made.is_err() {
        remove_half_made(place).await;
        return made;
    }
    // Git does not have these. The work can go on without them.
    let _ = take_ignored(place).await;
    fs::remove_file(&mark).map_err(|err| No::Git(err.to_string()))
}

/// Whether the working tree of a copy is there. Any other folder at its place, such as one that an editor
/// made by saving a file, is none.
pub fn is_laid_out(copy: &Path) -> bool {
    copy.join(".git").exists()
}

/// While [`make_again`] is at work, and after it broke off: what is not there yet was not deleted.
pub fn is_half_made(place: &Place) -> bool {
    place.scratch.join(HALF_MADE).is_file()
}

/// Removes the folder when [`make_again`] did not get to its end, for example because Mirk ended.
pub async fn remove_half_made(place: &Place) {
    if !is_half_made(place) {
        return;
    }
    let mark = place.scratch.join(HALF_MADE);
    let copy = place.copy.clone();
    let removed = tokio::task::spawn_blocking(move || {
        remove_folder(&copy)?;
        // The room around it, if nothing else is there.
        let _ = copy.parent().map(fs::remove_dir);
        Ok::<_, std::io::Error>(())
    });
    if matches!(removed.await, Ok(Ok(()))) {
        let_go_of(place, &place.copy).await;
        let _ = fs::remove_file(mark);
    }
}

/// Deletes a copy for good, with what Git knows of it.
pub async fn delete(place: &Place, room: &Path) -> Done<()> {
    let folder = room.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || remove_folder(&folder)).await;
    match removed {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(No::Git(err.to_string())),
        Err(err) => return Err(No::Git(err.to_string())),
    }
    let_go_of(place, &place.copy).await;
    match forget(place).await {
        // The project is gone, and with it what was kept for this.
        Err(_) if !place.project.join(".git").exists() => Ok(()),
        done => done,
    }
}

/// Where the repository of `folder` begins, if this copy was made from it: a project can be moved. A clone
/// has the same commits, but not what Mirk keeps for the copy.
pub async fn root_with(folder: &Path, id: &str) -> Option<PathBuf> {
    let root = git(folder).line(&["rev-parse", "--show-toplevel"]).await;
    let root = PathBuf::from(root.ok().filter(|root| !root.is_empty())?);
    commit_at(&root, &format!("refs/mirk/copies/{id}/base")).await?;
    Some(root)
}

/// Git forgets a copy whose folder somebody deleted, and the branch that Mirk made for it at `start`, unless
/// that has a commit of its own.
pub async fn forget_missing(place: &Place, branch: &str, start: &str) {
    let_go_of(place, &place.copy).await;
    let at = commit_at(&place.project, &head_ref(branch)).await;
    if at.is_some_and(|at| at == start) {
        let _ = git(&place.project).run(&["branch", "-D", branch]).await;
    }
}

/// Whether the project has this commit. Without it the two have nothing in common any more: its repository
/// was made anew, or there is none.
pub async fn has_commit(place: &Place, commit: &str) -> Done<bool> {
    if place.project.is_dir() && !place.project.join(".git").exists() {
        return Ok(false);
    }
    // Git takes a whole name for a commit without looking for it.
    let name = format!("{commit}^{{commit}}");
    let args = ["rev-parse", "--verify", "-q", &name];
    let said = git(&place.project).ends_with(&[0, 1], &args, Vec::new());
    Ok(!said.await?.trim_ascii().is_empty())
}

/// Whether Git still works in the project.
pub async fn is_project_there(place: &Place) -> Done<()> {
    let args = ["rev-parse", "--git-dir"];
    git(&place.project).run(&args).await.map(drop)
}

/// Goes through no link.
fn remove_folder(folder: &Path) -> std::io::Result<()> {
    // In this form Windows also takes names that are longer than usual.
    let Ok(folder) = folder.canonicalize() else {
        return Ok(());
    };
    let mut tried = 0;
    loop {
        match fs::remove_dir_all(&folder) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if tried < 4 => {
                tried += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            done => return done,
        }
    }
}

/// What the person has stashed. All working trees of a repository share it.
pub async fn stashes(root: &Path) -> Done<Vec<(String, String)>> {
    let list = git(root)
        .line(&["stash", "list", "--format=%H %gs"])
        .await?;
    let entries = list.lines().filter_map(|line| line.split_once(' '));
    Ok(entries
        .map(|(commit, words)| (commit.to_string(), words.to_string()))
        .collect())
}

/// Puts those back that are gone since, the oldest first. Returns how many.
pub async fn keep_stashes(root: &Path, before: &[(String, String)]) -> Done<usize> {
    let now = stashes(root).await?;
    let gone = before.iter().rev().filter(|entry| !now.contains(entry));
    let mut count = 0;
    for (commit, words) in gone {
        git(root)
            .run(&["stash", "store", "-m", words, commit])
            .await?;
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_swap::{swap, tests::link_folder};
    use crate::providers::arbiter_review_tests::Repo;
    use std::time::SystemTime;

    /// A project and the copy that a chat works in.
    struct Work {
        repo: Repo,
        rooms: PathBuf,
        place: Place,
        ground: Ground,
        start: String,
    }

    impl Drop for Work {
        fn drop(&mut self) {
            let _ = remove_folder(&self.rooms);
        }
    }

    const BRANCH: &str = "mirk/fix-the-cart-a1b2c3";

    impl Work {
        /// `before`: what the person has done since the last commit. `None` without git.
        async fn begin(ends: &str, before: impl FnOnce(&Repo)) -> Option<Self> {
            let repo = Repo::new()?;
            repo.git(&["config", "core.autocrlf", ends]);
            repo.git(&["config", "user.name", "P"]);
            repo.git(&["config", "user.email", "p@localhost"]);
            repo.write(".gitignore", ".env\n/node_modules/\n*.log\n");
            for name in ["a.js", "b.js", "c.js"] {
                repo.write(name, &text_of(name));
            }
            repo.write("app/shop.js", "shop\n");
            repo.old_commit("old.txt", "old\n");
            before(&repo);
            let rooms = std::env::temp_dir().join(format!("mirk-c-{}", uuid::Uuid::new_v4()));
            let fit = fits(&repo.0.join("app"), &rooms).await.unwrap();
            assert_eq!((fit.prefix.as_str(), fit.head.len()), ("app/", 40));
            let place = Place {
                id: "a1b2c3".to_string(),
                project: fit.root.clone(),
                copy: rooms.join("a1b2c3/shop"),
                scratch: rooms.join("scratch"),
                start: fit.head.clone(),
            };
            let ground = make(&fit, &place, BRANCH).await.unwrap();
            Some(Self {
                repo,
                rooms,
                place,
                ground,
                start: fit.head,
            })
        }

        fn write(&self, path: &str, text: &str) {
            let file = self.place.copy.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        fn git(&self, args: &[&str]) {
            let run = std::process::Command::new("git")
                .args(["-c", "user.name=A", "-c", "user.email=a@localhost"])
                .args(args)
                .current_dir(&self.place.copy)
                .output()
                .unwrap();
            assert!(run.status.success(), "{args:?}: {run:?}");
        }

        fn said(&self, folder: &Path, args: &[&str]) -> String {
            let run = std::process::Command::new("git")
                .args(args)
                .current_dir(folder)
                .output()
                .unwrap();
            String::from_utf8(run.stdout).unwrap()
        }

        async fn plan(&self) -> Plan {
            plan(&self.place, &self.ground).await.unwrap()
        }

        /// Brings everything, and says which files were written.
        async fn bring(&mut self) -> Vec<String> {
            let plan = self.plan().await;
            assert_eq!(plan.conflicts, []);
            let ready = to_bring(&self.place, &plan).await.unwrap();
            assert_eq!(ready.left, []);
            let done = swap(&self.place.project, "t", &ready.swaps, SystemTime::now());
            assert!(done.iter().all(Result::is_ok), "{done:?}");
            let names: Vec<String> = ready.swaps.into_iter().map(|swap| swap.path).collect();
            let ground = ground_after(&self.place, &self.ground, &plan, &names).await;
            self.ground = ground.unwrap();
            names
        }

        /// The project as it is now comes into the copy.
        async fn take_in(&mut self) -> Plan {
            let plan = self.plan().await;
            let ready = to_take_in(&self.place, &plan).await.unwrap();
            assert_eq!(ready.left, []);
            let done = swap(&self.place.copy, "t", &ready.swaps, SystemTime::now());
            assert!(done.iter().all(Result::is_ok), "{done:?}");
            let ground = ground_joined(&self.place, &self.ground, &plan.project, &[]).await;
            self.ground = ground.unwrap();
            plan
        }

        fn in_project(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.repo.0.join(path)).ok()
        }

        fn in_copy(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.place.copy.join(path)).ok()
        }
    }

    fn text_of(name: &str) -> String {
        (1..30).map(|nr| format!("{name} {nr}\n")).collect()
    }

    /// `text_of` with another line `nr`.
    fn with_line(name: &str, nr: usize, line: &str) -> String {
        text_of(name).replace(&format!("{name} {nr}\n"), &format!("{line}\n"))
    }

    /// Name, kind, and whether the person changed it too.
    fn files(plan: &Plan) -> Vec<(&str, Kind, bool)> {
        let files = plan.files.iter();
        files
            .map(|file| (file.path.as_str(), file.kind, file.is_joined))
            .collect()
    }

    /// Also when `git gc` took away what it had, and when an Undo made other commits with the same files.
    #[tokio::test]
    async fn what_is_known_already_is_not_compared_again() {
        let work = Work::begin("false", |repo| {
            repo.write("a.js", &with_line("a.js", 3, "mine"));
        });
        let Some(mut work) = work.await else { return };
        keep_ground(&work.place, &work.ground).await.unwrap();
        for (name, commit) in [("base", &work.ground.base), ("floor", &work.ground.floor)] {
            let name = ref_of(&work.place, name);
            let there = work.said(&work.place.project, &["rev-parse", &name]);
            assert_eq!(there.trim(), commit);
        }
        let looks = looks_at(&work.place.copy);
        let count = async || looks.lock().await.len();
        // The chat takes back what the person did, and two ask at once.
        work.git(&["reset", "-q", "--hard"]);
        work.write("b.js", &with_line("b.js", 9, "theirs"));
        let (one, other) = tokio::join!(work.plan(), work.plan());
        assert_eq!(count().await, 1);
        assert_eq!(one.copy.commit, other.copy.commit);
        assert_eq!((files(&one), &one.kept), (files(&other), &other.kept));
        assert_eq!(files(&one), [("b.js", Kind::Changed, false)]);
        assert_eq!(one.kept, ["a.js"]);

        work.write("b.js", &with_line("b.js", 9, "other words"));
        let newer = work.plan().await;
        assert_ne!(newer.stamp(), one.stamp());
        assert_eq!(count().await, 2);

        // The same files as in the beginning.
        work.write("b.js", &with_line("b.js", 9, "theirs"));
        work.repo.git(&["prune", "--expire=now"]);
        let gone = !is_all_there(&work.place.project, &one).await;
        assert!(gone, "the test does not test it");
        let again = work.plan().await;
        assert_eq!(again.stamp(), one.stamp());
        assert!(is_all_there(&work.place.project, &again).await);
        assert_eq!(count().await, 2);

        let before = work.ground.clone();
        assert_eq!(work.bring().await, ["b.js"]);
        assert_eq!(files(&work.plan().await), []);
        work.repo.write("b.js", &text_of("b.js"));
        let paths = ["b.js".to_string()];
        let back = ground_back(&work.place, &work.ground, &before, &paths).await;
        work.ground = back.unwrap();
        assert_ne!(work.ground.base, before.base);
        let known = count().await;
        let again = work.plan().await;
        assert_eq!((files(&again), &again.kept), (files(&one), &one.kept));
        assert_eq!((count().await, &again.base), (known, &work.ground.base));
        assert_eq!(work.bring().await, ["b.js"]);
        assert_eq!(
            work.in_project("a.js").unwrap(),
            with_line("a.js", 3, "mine")
        );
    }

    /// No file changes with that.
    #[tokio::test]
    async fn other_rules_for_joining_are_seen() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.repo.write("a.js", &with_line("a.js", 9, "mine"));
        work.write("a.js", &with_line("a.js", 9, "theirs"));
        let conflict = vec![("a.js".to_string(), false)];
        assert_eq!(work.plan().await.conflicts, conflict);
        work.repo.git(&["config", "merge.default", "union"]);
        assert_eq!(work.plan().await.conflicts, []);
        work.repo.git(&["config", "--unset", "merge.default"]);
        assert_eq!(work.plan().await.conflicts, conflict);
        let info = work.repo.0.join(".git/info");
        fs::create_dir_all(&info).unwrap();
        fs::write(info.join("attributes"), "a.js merge=union\n").unwrap();
        assert_eq!(work.plan().await.conflicts, []);
        fs::write(info.join("attributes"), "").unwrap();
        fs::write(info.join("exclude"), ".gitattributes\n").unwrap();
        assert_eq!(work.plan().await.conflicts, conflict);
        work.repo.write(".gitattributes", "a.js merge=union\n");
        assert_eq!(work.plan().await.conflicts, []);
    }

    /// Whoever asks sees what stands in the files at this moment.
    #[tokio::test]
    async fn both_versions_are_looked_for_each_time() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        let both = format!("one\n{}\nmine\n{}\n", MARKS[0], MARKS[1]);
        work.write("a.js", &both);
        for _ in 0..2 {
            assert_eq!(work.plan().await.both_versions, ["a.js"]);
        }
        work.write("a.js", "one\nmine\n");
        assert!(work.plan().await.both_versions.is_empty());
    }

    #[tokio::test]
    async fn a_copy_has_the_files_of_now_and_touches_nothing() {
        for ends in ["false", "true"] {
            let mut seen = String::new();
            let work = Work::begin(ends, |repo| {
                repo.write("a.js", &with_line("a.js", 3, "mine"));
                repo.write("b.js", &with_line("b.js", 3, "staged"));
                repo.git(&["add", "b.js"]);
                repo.write("yeni dosya ş.txt", "new\n");
                fs::remove_file(repo.0.join("old.txt")).unwrap();
                repo.write(".env", "KEY=1\n");
                repo.write("node_modules/x/index.js", "x\n");
                repo.write("other/inside.txt", "a repository without a commit\n");
                repo.git(&["init", "-q", "other"]);
                repo.git(&["update-index", "--assume-unchanged", "c.js"]);
                repo.write("c.js", &with_line("c.js", 3, "hidden"));
            });
            let Some(work) = work.await else { return };
            let status = ["status", "--porcelain", "-uall"];
            seen.push_str(&work.said(&work.repo.0, &status));
            assert!(
                seen.contains("M  b.js") && seen.contains(" M a.js"),
                "{seen}"
            );
            assert!(!seen.contains("c.js"), "{seen}");

            assert_eq!(work.in_copy("old.txt"), None);
            assert_eq!(work.in_copy(".env").unwrap(), "KEY=1\n");
            assert_eq!(work.in_copy("other/inside.txt"), None);
            assert!(!work.place.copy.join("node_modules").exists());
            for name in ["a.js", "b.js", "c.js", "yeni dosya ş.txt", "app/shop.js"] {
                let [project, copy] = [work.in_project(name), work.in_copy(name)];
                let plain = |text: Option<String>| text.unwrap().replace("\r\n", "\n");
                assert_eq!(plain(project), plain(copy), "{name}");
            }
            let there = work.said(&work.place.copy, &status);
            for line in [" M a.js", " M b.js", " M c.js", " D old.txt", "?? \"yeni"] {
                assert!(there.contains(line), "{line} in {there}");
            }
            let branch = head_of(&work.place.copy).await.unwrap();
            assert_eq!(branch, (Some(BRANCH.to_string()), work.start.clone()));

            let plan = work.plan().await;
            assert_eq!((files(&plan), &plan.conflicts), (vec![], &vec![]));
            assert_eq!(plan.kept, [""; 0]);
            assert_eq!(plan.project.left_out, ["other/"]);
            assert_eq!(work.said(&work.repo.0, &status), seen);
            let here = only_here(&work.place).await.unwrap();
            assert_eq!(here, [""; 0]);
        }
    }

    #[tokio::test]
    async fn work_comes_into_the_project_beside_the_changes_of_the_person() {
        for ends in ["false", "true"] {
            let work = Work::begin(ends, |repo| {
                repo.write("a.js", &with_line("a.js", 3, "mine"));
                repo.write("notes.md", "my notes\n");
            });
            let Some(mut work) = work.await else { return };
            let in_copy = work.in_copy("a.js").unwrap();
            work.write("a.js", &in_copy.replace("a.js 20", "theirs"));
            work.write("new/er.js", "new\n");
            fs::write(work.place.copy.join("logo.png"), b"\x89PNG\0\r\n\x1a\n").unwrap();
            fs::remove_file(work.place.copy.join("b.js")).unwrap();
            work.git(&["add", "-A"]);
            work.git(&["commit", "-qm", "the agent commits"]);
            // Meanwhile the person goes on, commits, and changes the branch.
            work.repo.write("c.js", &with_line("c.js", 5, "later"));
            work.repo.git(&["checkout", "-qb", "feature"]);
            work.repo.git(&["commit", "-qam", "mine"]);
            work.repo.write("a.js", &with_line("a.js", 3, "mine again"));
            work.repo.git(&["add", "a.js"]);
            let status = ["status", "--porcelain", "-uall"];

            let plan = work.plan().await;
            let all = [
                ("a.js", Kind::Changed, true),
                ("b.js", Kind::Deleted, false),
                ("logo.png", Kind::New, false),
                ("new/er.js", Kind::New, false),
            ];
            assert_eq!(files(&plan), all);
            assert_eq!(plan.stamp(), work.plan().await.stamp());
            assert_eq!(work.bring().await.len(), 4);
            let text = with_line("a.js", 3, "mine again").replace("a.js 20", "theirs");
            // The line ends stay those of the file in the project.
            assert_eq!(work.in_project("a.js").unwrap(), text);
            assert_eq!(work.in_project("b.js"), None);
            assert_eq!(
                work.in_project("c.js").unwrap(),
                with_line("c.js", 5, "later")
            );
            assert_eq!(work.in_project("new/er.js").unwrap(), "new\n");
            let logo = fs::read(work.repo.0.join("logo.png")).unwrap();
            assert_eq!(logo, b"\x89PNG\0\r\n\x1a\n");
            let seen = work.said(&work.repo.0, &status);
            assert!(
                seen.contains("MM a.js") && seen.contains("?? notes.md"),
                "{seen}"
            );
            assert_eq!(files(&work.plan().await), []);

            // Only what is new comes the next time, also when the person changed the same file again.
            work.write("new/er.js", "newer\n");
            work.repo
                .write("a.js", &text.replace("a.js 25", "once more"));
            let plan = work.plan().await;
            assert_eq!(files(&plan), [("new/er.js", Kind::Changed, false)]);
            assert_eq!(work.bring().await, ["new/er.js"]);
            // What the chat made it may also take back.
            fs::remove_file(work.place.copy.join("new/er.js")).unwrap();
            assert_eq!(work.bring().await, ["new/er.js"]);
            assert!(!work.repo.0.join("new/er.js").exists());
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn a_name_with_other_capitals_is_the_same_file() {
        let work = Work::begin("false", |repo| {
            repo.git(&["mv", "a.js", "A.js"]);
        });
        let Some(mut work) = work.await else { return };
        let before = work.plan().await;
        assert_eq!((files(&before), &before.kept), (vec![], &vec![]));
        work.git(&["mv", "b.js", "B.js"]);
        work.git(&["mv", "app/shop.js", "app/Shop.js"]);
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        work.write("B.js", &with_line("b.js", 3, "theirs"));
        let plan = work.plan().await;
        let all = [
            ("a.js", Kind::Changed, false),
            ("b.js", Kind::Changed, false),
        ];
        assert_eq!(files(&plan), all);
        assert_eq!(plan.copy.respelled, ["app/Shop.js", "B.js"]);
        assert_eq!(work.bring().await, ["a.js", "b.js"]);
        for name in ["a.js", "b.js"] {
            assert_eq!(work.in_project(name).unwrap(), with_line(name, 3, "theirs"));
        }
        assert_eq!(work.in_project("app/shop.js").unwrap(), "shop\n");
        assert_eq!(files(&work.plan().await), []);
        let plan = work.take_in().await;
        assert_eq!(plan.conflicts, []);
    }

    /// Windows lets not everybody make links.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_that_became_a_link_stays_a_folder_in_the_project() {
        let work = Work::begin("false", |repo| {
            repo.old_commit("one/skills/a.md", "a\n");
        });
        let Some(work) = work.await else { return };
        let copy = &work.place.copy;
        fs::create_dir_all(copy.join("other")).unwrap();
        fs::rename(copy.join("one/skills"), copy.join("other/skills")).unwrap();
        std::os::unix::fs::symlink("../other/skills", copy.join("one/skills")).unwrap();
        for is_committed in [false, true] {
            if is_committed {
                work.git(&["add", "-A"]);
                work.git(&["commit", "-qm", "a link"]);
            }
            let ready = to_bring(&work.place, &work.plan().await).await.unwrap();
            let written: Vec<&str> = ready.swaps.iter().map(|swap| swap.path.as_str()).collect();
            assert_eq!(written, ["other/skills/a.md"]);
            let left = [("one/skills", Why::Link), ("one/skills/a.md", Why::Link)];
            assert_eq!(ready.left, left.map(|(path, why)| (path.to_string(), why)));
        }
    }

    #[tokio::test]
    async fn other_line_ends_are_a_change_where_git_keeps_them() {
        for ends in ["false", "true"] {
            let work = Work::begin(ends, |repo| {
                // With such ends in the repository itself.
                repo.git(&["config", "core.autocrlf", "false"]);
                repo.old_commit("run.sh", "one\r\ntwo\r\nthree\r\n");
                repo.git(&["config", "core.autocrlf", ends]);
            });
            let Some(mut work) = work.await else { return };
            work.write("run.sh", "one\ntwo\nthree\n");
            assert_eq!(work.bring().await, ["run.sh"]);
            assert_eq!(work.in_project("run.sh").unwrap(), "one\ntwo\nthree\n");
            assert_eq!(files(&work.plan().await), []);
            work.write("run.sh", "one\ntwo\n3\n");
            assert_eq!(work.bring().await, ["run.sh"]);
            assert_eq!(work.in_project("run.sh").unwrap(), "one\ntwo\n3\n");

            // Where Git takes both for the same, those of the person stay.
            let (dos, unix) = (text_of("b.js").replace('\n', "\r\n"), text_of("b.js"));
            work.repo.write("b.js", &dos);
            work.write("b.js", &unix.replace("b.js 7\n", "theirs\n"));
            if ends == "true" {
                assert_eq!(work.bring().await, ["b.js"]);
                let text = dos.replace("b.js 7\r", "theirs\r");
                assert_eq!(work.in_project("b.js").unwrap(), text);
            }
        }
    }

    #[tokio::test]
    async fn what_is_written_while_mirk_compares_stays() {
        let Some(mut work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        work.write("b.js", &with_line("b.js", 3, "theirs"));
        let plan = work.plan().await;
        work.repo.write("a.js", &with_line("a.js", 20, "just now"));
        let ready = to_bring(&work.place, &plan).await.unwrap();
        assert_eq!(ready.left, [("a.js".to_string(), Why::ChangedJustNow)]);
        let written: Vec<&str> = ready.swaps.iter().map(|swap| swap.path.as_str()).collect();
        assert_eq!(written, ["b.js"]);
        // The next time both are there.
        assert_eq!(work.bring().await, ["a.js", "b.js"]);
        let text = with_line("a.js", 20, "just now").replace("a.js 3\n", "theirs\n");
        assert_eq!(work.in_project("a.js").unwrap(), text);
    }

    #[tokio::test]
    async fn a_file_with_conflicts_in_git_goes_nowhere() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.write("a.js", &with_line("a.js", 3, "one"));
        work.git(&["stash", "-q"]);
        work.write("a.js", &with_line("a.js", 3, "other"));
        work.git(&["commit", "-qam", "other"]);
        is_settled(&work.place).await.unwrap();
        let popped = std::process::Command::new("git")
            .args(["stash", "pop"])
            .current_dir(&work.place.copy)
            .output()
            .unwrap();
        assert!(!popped.status.success());
        assert_eq!(is_settled(&work.place).await, Err(No::UnfinishedInCopy));
        work.git(&["add", "a.js"]);
        is_settled(&work.place).await.unwrap();
    }

    #[tokio::test]
    async fn a_name_that_is_no_text_hides_no_other_file() {
        let Some(repo) = Repo::new() else { return };
        repo.old_commit("a.js", "a\n");
        let root = &repo.0;
        let blob = git(root).line(&["rev-parse", "HEAD:a.js"]).await.unwrap();
        let mut lines = Vec::new();
        for name in [&b"M\xfcller.txt"[..], b"b.js", b"z.js"] {
            lines.extend_from_slice(format!("100644 {blob}\t").as_bytes());
            lines.extend_from_slice(name);
            lines.push(0);
        }
        let args = ["update-index", "-z", "--index-info"];
        git(root).ends_with(&[0], &args, lines).await.unwrap();
        let tree = git(root).line(&["write-tree"]).await.unwrap();
        let (files, unnamed) = all_between(root, "HEAD", &tree).await.unwrap();
        let files: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(files, ["b.js", "z.js"]);
        assert_eq!(unnamed, ["M\u{fffd}ller.txt"]);
    }

    #[tokio::test]
    async fn what_lies_in_an_ignored_folder_is_named() {
        let work = Work::begin("false", |repo| {
            repo.write(".gitignore", "/output/\nnode_modules/\n");
            repo.write("output/old.md", "old\n");
            repo.write("node_modules/x.js", "x\n");
        });
        let Some(work) = work.await else { return };
        work.write("output/old.md", "old\n");
        work.write("node_modules/y.js", "y\n");
        assert_eq!(only_here(&work.place).await.unwrap(), [""; 0]);
        work.write("output/deep/report.md", "report\n");
        work.write("output/old.md", "new\n");
        let found = only_here(&work.place).await.unwrap();
        assert_eq!(found, ["output/deep/report.md", "output/old.md"]);
        for nr in 0..=MOST_NAMED {
            work.write(&format!("output/{nr}.md"), "many\n");
        }
        assert_eq!(only_here(&work.place).await.unwrap(), ["output/"]);
    }

    #[tokio::test]
    async fn a_file_takes_the_place_of_a_folder_as_a_whole_or_not() {
        for is_kept in [false, true] {
            let work = Work::begin("false", |repo| {
                repo.write("util/index.js", "index\n");
                repo.old_commit("util/deep/er.js", "deep\n");
                fs::create_dir_all(repo.0.join("util/old")).unwrap();
                if is_kept {
                    repo.write("util/debug.log", "of the person\n");
                }
            });
            let Some(mut work) = work.await else { return };
            fs::remove_dir_all(work.place.copy.join("util")).unwrap();
            work.write("util", "a file\n");
            work.write("b.js", "other\n");
            if is_kept {
                let ready = to_bring(&work.place, &work.plan().await).await.unwrap();
                let written: Vec<&str> =
                    ready.swaps.iter().map(|swap| swap.path.as_str()).collect();
                assert_eq!(written, ["b.js"]);
                assert!(ready.left.iter().all(|(_, why)| *why == Why::InTheWay));
                assert_eq!(ready.left.len(), 3);
            } else {
                assert_eq!(work.bring().await.len(), 4);
                assert_eq!(work.in_project("util").unwrap(), "a file\n");
                assert_eq!(files(&work.plan().await), []);
            }
        }
    }

    #[tokio::test]
    async fn a_folder_in_the_place_of_a_file_that_the_person_changed() {
        let Some(mut work) = Work::begin("false", |repo| repo.old_commit("util", "one\n")).await
        else {
            return;
        };
        fs::remove_file(work.place.copy.join("util")).unwrap();
        work.write("util/index.js", "index\n");
        work.repo.write("util", "one, and mine\n");
        let plan = work.plan().await;
        assert_eq!(plan.conflicts, [("util".to_string(), true)]);
        assert_eq!(files(&plan), [("util/index.js", Kind::New, false)]);
        work.take_in().await;
        assert_eq!(work.in_copy("util").unwrap(), "one, and mine\n");
        let plan = work.plan().await;
        assert_eq!((files(&plan), &plan.conflicts), (vec![], &vec![]));
    }

    #[tokio::test]
    async fn files_that_the_person_does_not_want_on_the_disk_come_too() {
        let work = Work::begin("false", |repo| {
            repo.old_commit("out/b.js", "out\n");
            repo.git(&["sparse-checkout", "set", "app"]);
        });
        let Some(mut work) = work.await else { return };
        assert_eq!(work.in_project("out/b.js"), None);
        assert_eq!(files(&work.plan().await), []);
        work.write("out/b.js", "changed\n");
        work.write("out/n.js", "new\n");
        assert_eq!(work.bring().await, ["out/b.js", "out/n.js"]);
        assert_eq!(work.in_project("out/b.js").unwrap(), "changed\n");
        assert_eq!(files(&work.plan().await), []);
    }

    #[tokio::test]
    async fn a_hidden_file_that_only_git_has_comes_too_and_is_not_deleted() {
        let work = Work::begin("false", |repo| {
            repo.old_commit("out/b.js", "out\n");
            repo.old_commit("out/c.js", "out\n");
            repo.git(&["sparse-checkout", "set", "app"]);
        });
        let Some(mut work) = work.await else { return };
        // As after a merge: Git writes only to the disk what the person wants there.
        let changed = work.rooms.join("changed.js");
        fs::write(&changed, "merged\n").unwrap();
        let name = changed.to_string_lossy().into_owned();
        let blob = work.said(&work.place.copy, &["hash-object", "-w", &name]);
        let entry = format!("100644,{},out/b.js", blob.trim());
        work.git(&["update-index", "--cacheinfo", &entry]);
        work.git(&["update-index", "--skip-worktree", "out/b.js"]);
        assert_eq!(work.in_copy("out/b.js"), None);
        assert_eq!(work.bring().await, ["out/b.js"]);
        assert_eq!(work.in_project("out/b.js").unwrap(), "merged\n");
        assert_eq!(files(&work.plan().await), []);

        work.git(&["sparse-checkout", "disable"]);
        fs::remove_file(work.place.copy.join("out/c.js")).unwrap();
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("out/c.js", Kind::Deleted, false)]);
        let ready = to_bring(&work.place, &plan).await.unwrap();
        assert_eq!(ready.left, [("out/c.js".to_string(), Why::Hidden)]);
    }

    /// One side moved a file that both changed: Git alone would know only the new name.
    #[tokio::test]
    async fn a_file_with_another_name_on_one_side_is_not_lost() {
        let work = Work::begin("false", |repo| {
            fs::write(repo.0.join("logo.png"), [&b"\0"[..], &[7; 900]].concat()).unwrap();
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-qm", "logo"]);
        });
        let Some(mut work) = work.await else { return };
        let png = |last: &[u8]| [&b"\0"[..], &[7; 900], last].concat();
        let mine = with_line("a.js", 3, "mine").replace("a.js 28", "mine too");
        // The chat moves these, and changes them.
        for (old, new) in [("a.js", "lib/z.js"), ("b.js", "lib/b.js")] {
            fs::remove_file(work.place.copy.join(old)).unwrap();
            work.write(new, &with_line(old, 3, "theirs"));
        }
        fs::create_dir_all(work.place.copy.join("img")).unwrap();
        fs::remove_file(work.place.copy.join("logo.png")).unwrap();
        fs::write(work.place.copy.join("img/logo.png"), png(b"theirs")).unwrap();
        // The person changes other lines of one of them only.
        work.repo.write("b.js", &with_line("b.js", 20, "mine"));
        let plan = work.plan().await;
        assert_eq!(plan.conflicts, [("b.js".to_string(), true)]);
        assert_eq!(work.in_project("lib/b.js"), None);

        work.repo.write("a.js", &mine);
        fs::write(work.repo.0.join("logo.png"), png(b"mine")).unwrap();
        let plan = work.take_in().await;
        let whole = ["a.js", "b.js", "logo.png"].map(|path| (path.to_string(), true));
        assert_eq!(plan.conflicts, whole);
        let had = had(&work.place, &plan, &["a.js", "lib/z.js"])
            .await
            .unwrap();
        assert_eq!(had, HashSet::from(["lib/z.js".to_string()]));
        // Both are there now: nothing of the person goes before the chat has seen it.
        assert_eq!(work.in_copy("a.js").unwrap(), mine);
        assert_eq!(
            fs::read(work.place.copy.join("logo.png")).unwrap(),
            png(b"mine")
        );
        assert!(work.in_copy("lib/z.js").unwrap().contains("theirs"));
        let plan = work.plan().await;
        assert!(plan.conflicts.is_empty() && plan.files.iter().all(|file| file.kind == Kind::New));

        // The other way round the version of the chat stays within reach.
        fs::remove_file(work.repo.0.join("c.js")).unwrap();
        work.repo.write("lib/c.js", &with_line("c.js", 3, "mine"));
        work.write("c.js", &with_line("c.js", 3, "theirs"));
        let plan = work.take_in().await;
        assert_eq!(plan.conflicts, [("c.js".to_string(), true)]);
        assert_eq!(work.in_copy("c.js"), None);
        let moved = work.in_copy("lib/c.js").unwrap();
        assert_eq!(moved, with_line("c.js", 3, "mine"));
    }

    /// One side of a copy, where somebody works by chance. Each line that they write has a name, such as
    /// `P12.`, by which it is found again.
    struct Side {
        folder: PathBuf,
        who: char,
    }

    /// The same numbers for the same beginning.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, count: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % count as u64) as usize
        }

        fn one_of<'a, T>(&mut self, all: &'a [T]) -> Option<&'a T> {
            (!all.is_empty()).then(|| &all[self.below(all.len())])
        }
    }

    fn lines_of(bytes: &[u8]) -> Vec<&[u8]> {
        bytes.split(|byte| *byte == b'\n').collect()
    }

    /// What `who` wrote there.
    fn written_by(who: char, bytes: &[u8]) -> HashSet<String> {
        let lines = lines_of(bytes).into_iter();
        let lines = lines.map(|line| String::from_utf8_lossy(line).trim_end().to_string());
        lines
            .filter(|line| line.starts_with(who) && line.ends_with('.'))
            .collect()
    }

    impl Side {
        fn files(&self) -> BTreeMap<String, Vec<u8>> {
            let mut files = BTreeMap::new();
            let mut folders = vec![String::new()];
            while let Some(inner) = folders.pop() {
                for entry in fs::read_dir(self.folder.join(&inner)).unwrap().flatten() {
                    let name = format!("{inner}{}", entry.file_name().to_string_lossy());
                    if name == ".git" {
                        continue;
                    }
                    match entry.path().is_dir() {
                        true => folders.push(format!("{name}/")),
                        false => drop(files.insert(name, fs::read(entry.path()).unwrap())),
                    }
                }
            }
            files
        }

        fn lines(&self, who: char) -> HashSet<String> {
            let files = self.files();
            files
                .values()
                .flat_map(|text| written_by(who, text))
                .collect()
        }

        /// Whether a file can be made there.
        fn is_free(&self, path: &str) -> bool {
            let file = self.folder.join(path);
            let mut above = Path::new(path).ancestors().skip(1);
            !file.exists() && above.all(|folder| !self.folder.join(folder).is_file())
        }

        /// The chat keeps away from what the person wrote: what it deletes knowingly is not meant here.
        fn work(&self, dice: &mut Dice, nr: &mut usize) {
            const NEW: [&str; 7] = [
                "z.js",
                "lib/z.js",
                "lib/b.js",
                "moved/a.js",
                "moved/c.js",
                "util",
                "util/u.js",
            ];
            *nr += 1;
            let line = format!("{}{nr}.", self.who);
            let files = self.files();
            let is_mine = |text: &[u8]| self.who == 'P' || written_by('P', text).is_empty();
            let names: Vec<&String> = files.keys().filter(|name| *name != ".gitignore").collect();
            let Some(name) = dice.one_of(&names) else {
                return;
            };
            let text = &files[*name];
            let put = |path: &str, text: &[u8]| {
                let file = self.folder.join(path);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, text).unwrap();
            };
            let new = dice.one_of(&NEW).unwrap();
            match dice.below(10) {
                0 if is_mine(text) => {
                    println!("{line} deletes {name}");
                    fs::remove_file(self.folder.join(name)).unwrap();
                }
                1 if self.is_free(new) => {
                    println!("{line} makes {new}");
                    put(new, format!("{line}\nnew\n").as_bytes());
                }
                2 | 3 if self.is_free(new) => {
                    println!("{line} moves {name} to {new}");
                    fs::rename(self.folder.join(name), {
                        let file = self.folder.join(new);
                        fs::create_dir_all(file.parent().unwrap()).unwrap();
                        file
                    })
                    .unwrap();
                }
                _ if text.contains(&0) => {
                    if is_mine(text) {
                        println!("{line} replaces {name}");
                        put(
                            name,
                            &[&b"\0"[..], &[7; 300], b"\n", line.as_bytes(), b"\n"].concat(),
                        );
                    }
                }
                what => {
                    let mut lines: Vec<Vec<u8>> =
                        lines_of(text).into_iter().map(<[u8]>::to_vec).collect();
                    let at = dice.below(lines.len().min(7));
                    let end: &[u8] = match lines[0].ends_with(b"\r") {
                        true => b"\r",
                        false => b"",
                    };
                    let old = String::from_utf8_lossy(&lines[at]).trim_end().to_string();
                    println!("{line} in {name}, line {at}, at or before {old:?}");
                    let line = [line.as_bytes(), end].concat();
                    match what % 2 == 0 && is_mine(&lines[at]) && at + 1 < lines.len() {
                        true => lines[at] = line,
                        false => lines.insert(at, line),
                    }
                    put(name, &lines.join(&b'\n'));
                }
            }
        }
    }

    impl Work {
        /// Writes these files, some of them only by chance, and says which.
        fn swap_some(&self, folder: &Path, swaps: &[Swap], dice: &mut Dice) -> Vec<Swap> {
            let mut swaps = swaps.to_vec();
            if dice.below(4) == 0 {
                swaps.retain(|_| dice.below(3) > 0);
            }
            let done = swap(folder, "t", &swaps, SystemTime::now());
            let done = swaps.into_iter().zip(done);
            done.filter_map(|(swap, done)| done.ok().map(|_| swap))
                .collect()
        }

        /// As with Undo. `false`: not all of it could be written.
        async fn take_back(&mut self, folder: &Path, done: Vec<Swap>, before: &Ground) -> bool {
            let back: Vec<Swap> = done.into_iter().map(Swap::back).collect();
            let results = swap(folder, "t", &back, SystemTime::now());
            let is_whole = results.iter().all(Result::is_ok);
            let names = back.into_iter().zip(results);
            let names = names.filter_map(|(swap, done)| done.ok().map(|_| swap.path));
            let names: Vec<String> = names.collect();
            let ground = ground_back(&self.place, &self.ground, before, &names).await;
            self.ground = ground.unwrap();
            is_whole
        }
    }

    /// The chat leaves both versions of lines there.
    fn leave_both(chat: &Side) {
        let marks = [MARKS[0], "=======", MARKS[1]];
        for (path, text) in chat.files() {
            let all = lines_of(&text);
            let lines = all.iter().copied();
            let lines =
                lines.filter(|line| !marks.contains(&String::from_utf8_lossy(line).trim_end()));
            let lines: Vec<&[u8]> = lines.collect();
            if lines.len() < all.len() {
                fs::write(chat.folder.join(path), lines.join(&b'\n')).unwrap();
            }
        }
    }

    /// Both sides work for some rounds, and the work of the chat comes into the project. Some of it is taken
    /// back, some cannot be written, and now and then the agent cleans up.
    async fn random_work(seed: u64) {
        let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        for _ in 0..8 {
            dice.below(2);
        }
        let ends = ["false", "true"][dice.below(2)];
        let mut nr = 0;
        let work = Work::begin(ends, |repo| {
            fs::write(repo.0.join("logo.png"), [&b"\0"[..], &[7; 300]].concat()).unwrap();
            repo.write("lib/d.js", &text_of("d.js"));
            repo.old_commit("lib/deep/f.js", &text_of("f.js"));
            let person = Side {
                folder: repo.0.clone(),
                who: 'P',
            };
            (0..dice.below(4)).for_each(|_| person.work(&mut dice, &mut nr));
        });
        let Some(mut work) = work.await else { return };
        let (project, copy) = (work.place.project.clone(), work.place.copy.clone());
        let side = |folder: &Path, who| Side {
            folder: folder.to_path_buf(),
            who,
        };
        let (person, chat) = (side(&project, 'P'), side(&copy, 'C'));
        let mut brought = HashSet::new();
        // What the person had taken out and came again with a file of the chat. It is the chat's now.
        let mut came_again = HashSet::new();
        for round in 0..4 {
            let at = format!("seed {seed}, round {round}");
            println!("{at}");
            (0..dice.below(4)).for_each(|_| person.work(&mut dice, &mut nr));
            (0..1 + dice.below(4)).for_each(|_| chat.work(&mut dice, &mut nr));
            match dice.below(8) {
                0 | 1 => {
                    println!("everything is committed");
                    work.git(&["add", "-A"]);
                    work.git(&["commit", "-q", "--allow-empty", "-m", "some"]);
                }
                2 => {
                    println!("everything is thrown away");
                    work.git(&["reset", "-q", "--hard"]);
                    work.git(&["clean", "-fdq"]);
                    (0..dice.below(3)).for_each(|_| chat.work(&mut dice, &mut nr));
                }
                3 => {
                    let known = work.said(&copy, &["ls-tree", "-r", "--name-only", "HEAD"]);
                    let known: Vec<&str> = known.lines().collect();
                    let name = dice.one_of(&known).unwrap();
                    println!("{name} is thrown away");
                    if chat.is_free(name) || copy.join(name).is_file() {
                        work.git(&["checkout", "HEAD", "--", name]);
                    }
                    chat.work(&mut dice, &mut nr);
                }
                _ => {}
            }
            let mut plan = work.plan().await;
            let ground = work.ground.clone();
            if !plan.conflicts.is_empty() {
                let (mine, before) = (person.files(), chat.files());
                let ready = to_take_in(&work.place, &plan).await.unwrap();
                let done = work.swap_some(&copy, &ready.swaps, &mut dice);
                let has = |path: &String| done.iter().any(|swap| swap.path == *path);
                let failed = ready.swaps.iter().map(|swap| &swap.path);
                let left = ready.left.iter().map(|(path, _)| path);
                let not_done = failed.chain(left).filter(|path| !has(path)).cloned();
                let not_done: Vec<String> = not_done.collect();
                let joined = ground_joined(&work.place, &ground, &plan.project, &not_done);
                work.ground = joined.await.unwrap();
                assert_eq!(person.files(), mine, "{at}: the project was touched");
                println!("joined {:?}, without {not_done:?}", plan.conflicts);
                if dice.below(4) == 0 {
                    println!("and taken back");
                    work.take_back(&copy, done, &ground).await;
                    leave_both(&chat);
                    continue;
                }
                if !not_done.is_empty() {
                    // The next time it is asked again.
                    leave_both(&chat);
                    continue;
                }
                // The list says so later of what the chat took out knowingly.
                let takes_out = |path: &String| {
                    let mut files = plan.files.iter();
                    files.any(|file| file.takes_out && file.path == *path)
                };
                let all = person.files();
                let all = all.iter().filter(|(path, _)| !takes_out(path));
                let all: HashSet<String> =
                    all.flat_map(|(_, text)| written_by('P', text)).collect();
                let seen = chat.lines('P');
                let unseen: Vec<&String> = all.difference(&seen).collect();
                assert!(unseen.is_empty(), "{at}: {unseen:?} are not seen");
                // Of the chat only goes what is named to it, and what the person took out of the project.
                let whole = plan.conflicts.iter().filter(|(_, is_whole)| *is_whole);
                let whole: Vec<&String> = whole.map(|(path, _)| path).collect();
                let is_named =
                    |path: &str| whole.iter().any(|one| path == *one || lies_in(path, one));
                let kept = before.iter().filter(|(path, _)| !is_named(path));
                let kept: HashSet<String> =
                    kept.flat_map(|(_, text)| written_by('C', text)).collect();
                let (now, in_project) = (chat.lines('C'), person.lines('C'));
                let by_person =
                    |line: &&String| brought.contains(*line) && !in_project.contains(*line);
                let gone: Vec<&String> = kept.difference(&now).collect();
                assert!(gone.iter().all(by_person), "{at}: {gone:?} are gone");
                leave_both(&chat);
                plan = work.plan().await;
                assert!(plan.both_versions.is_empty(), "{at}");
            }
            assert_eq!(plan.conflicts, [], "{at}");
            let (mine, theirs) = (person.files(), chat.lines('C'));
            let had = person.lines('P');
            let before = person.lines('C');
            let ground = work.ground.clone();
            let ready = to_bring(&work.place, &plan).await.unwrap();
            let done = work.swap_some(&project, &ready.swaps, &mut dice);
            let paths: Vec<String> = done.iter().map(|swap| swap.path.clone()).collect();
            let after = ground_after(&work.place, &ground, &plan, &paths).await;
            work.ground = after.unwrap();
            println!(
                "added {paths:?} of {:?}, kept {:?}",
                files(&plan),
                plan.kept
            );
            // Nothing of the person goes unless the list says so.
            let is_named = |path: &String| {
                let mut files = plan.files.iter();
                files.any(|file| file.takes_out && file.path == *path)
            };
            let mine = mine.iter().filter(|(path, _)| !is_named(path));
            let mine: HashSet<String> = mine.flat_map(|(_, text)| written_by('P', text)).collect();
            let now = person.lines('P');
            let gone = mine.difference(&now);
            let gone: Vec<&String> = gone.filter(|line| !came_again.contains(*line)).collect();
            assert!(gone.is_empty(), "{at}: {gone:?} of the person are gone");
            came_again.extend(now.difference(&had).cloned());
            let again = work.plan().await;
            let is_whole = paths.len() == plan.files.len();
            if is_whole {
                assert_eq!(files(&again), [], "{at}");
                // Everything of the chat arrives, except what was there already and the person took out.
                let now = person.lines('C');
                let missing = theirs.difference(&now);
                let missing: Vec<&String> = missing
                    .filter(|line| before.contains(*line) || !brought.contains(*line))
                    .collect();
                assert!(missing.is_empty(), "{at}: {missing:?} did not arrive");
                brought.extend(now);
            }
            if dice.below(4) == 0 {
                println!("and taken back");
                let is_back = work.take_back(&project, done, &ground).await;
                let again = work.plan().await;
                if is_back {
                    assert_eq!(files(&again), files(&plan), "{at}");
                    assert_eq!(again.kept, plan.kept, "{at}");
                }
            }
        }
    }

    #[tokio::test]
    async fn whatever_both_do_nothing_of_the_person_is_lost() {
        // MIRK_ROUNDS=100-160 tries those.
        let rounds = std::env::var("MIRK_ROUNDS").ok();
        let rounds = rounds.and_then(|rounds| {
            let (first, last) = rounds.split_once('-')?;
            Some(first.parse().ok()?..last.parse().ok()?)
        });
        for seed in rounds.unwrap_or(1..3) {
            random_work(seed).await;
        }
    }

    /// Its two names would come apart as soon as one of them cannot be written, or is taken back.
    #[tokio::test]
    async fn a_moved_file_that_the_person_changed_goes_over_the_chat() {
        let work = Work::begin("false", |repo| {
            repo.write(".gitignore", ".env\ndist/\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-qm", "dist"]);
            // It is in the way of the new name.
            repo.write("dist/c.js", "built\n");
        });
        let Some(mut work) = work.await else { return };
        for (old, new) in [("a.js", "lib/a.js"), ("c.js", "dist/c.js")] {
            fs::remove_file(work.place.copy.join(old)).unwrap();
            work.write(new, &text_of(old));
            work.repo.write(old, &with_line(old, 20, "mine"));
        }
        work.write(".gitignore", ".env\n");
        work.write("b.js", &with_line("b.js", 3, "theirs"));
        work.repo.write("b.js", &with_line("b.js", 3, "mine"));
        let whole = ["a.js", "b.js", "c.js"].map(|path| (path.to_string(), path != "b.js"));

        // Twice: the first time the person takes it back.
        let plan = work.plan().await;
        assert_eq!(plan.conflicts, whole);
        let ready = to_take_in(&work.place, &plan).await.unwrap();
        let before = work.ground.clone();
        work.take_in().await;
        assert!(work.in_copy("a.js").unwrap().contains("mine"));
        let back: Vec<Swap> = ready.swaps.into_iter().map(Swap::back).collect();
        let done = swap(&work.place.copy, "t", &back, SystemTime::now());
        assert!(done.iter().all(Result::is_ok), "{done:?}");
        let names: Vec<String> = back.into_iter().map(|swap| swap.path).collect();
        let ground = ground_back(&work.place, &work.ground, &before, &names).await;
        work.ground = ground.unwrap();
        assert_eq!(work.plan().await.conflicts, whole);
        work.take_in().await;

        // The chat takes over what was changed.
        for (old, new) in [("a.js", "lib/a.js"), ("c.js", "dist/c.js")] {
            work.write(new, &work.in_copy(old).unwrap());
            fs::remove_file(work.place.copy.join(old)).unwrap();
        }
        work.write("b.js", &with_line("b.js", 3, "mine and theirs"));
        fs::remove_file(work.repo.0.join("dist/c.js")).unwrap();
        let brought = [
            ".gitignore",
            "a.js",
            "b.js",
            "c.js",
            "dist/c.js",
            "lib/a.js",
        ];
        assert_eq!(work.bring().await, brought);
        for (old, new) in [("a.js", "lib/a.js"), ("c.js", "dist/c.js")] {
            assert_eq!(work.in_project(old), None);
            assert_eq!(work.in_project(new).unwrap(), with_line(old, 20, "mine"));
        }
    }

    #[tokio::test]
    async fn what_is_written_into_the_copy_meanwhile_stays_when_it_is_joined() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        work.write("notes.md", "one\n");
        work.repo.write("a.js", &with_line("a.js", 3, "mine"));
        let plan = work.plan().await;
        work.write("notes.md", "saved just now\n");
        let ready = to_take_in(&work.place, &plan).await.unwrap();
        assert_eq!(ready.left, [("notes.md".to_string(), Why::ChangedJustNow)]);
        let names: Vec<&str> = ready.swaps.iter().map(|swap| swap.path.as_str()).collect();
        assert_eq!(names, ["a.js"]);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn rights_that_the_disk_does_not_keep_are_not_lost_silently() {
        let Some(mut work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.git(&["update-index", "--chmod=+x", "a.js"]);
        let ready = to_bring(&work.place, &work.plan().await).await.unwrap();
        assert_eq!(ready.left, [("a.js".to_string(), Why::Rights)]);
        // Together with other lines the text goes, and the rights stay in the list.
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        assert_eq!(work.bring().await, ["a.js"]);
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::Changed, false)]);
        let ready = to_bring(&work.place, &plan).await.unwrap();
        assert_eq!(ready.left, [("a.js".to_string(), Why::Rights)]);
        work.repo.git(&["update-index", "--chmod=+x", "a.js"]);
        assert_eq!(files(&work.plan().await), []);

        // What the project may start is no work of the chat.
        work.repo.write("tool.sh", "a tool\n");
        work.repo.git(&["add", "--chmod=+x", "tool.sh"]);
        work.repo.git(&["update-index", "--chmod=+x", "b.js"]);
        work.write("b.js", &with_line("b.js", 3, "theirs"));
        assert_eq!(work.bring().await, ["b.js"]);
        assert_eq!(files(&work.plan().await), []);
        work.repo.write("c.js", &with_line("c.js", 3, "mine"));
        work.write("c.js", &with_line("c.js", 3, "theirs"));
        let plan = work.plan().await;
        let ready = to_take_in(&work.place, &plan).await.unwrap();
        assert_eq!(ready.left, [("b.js".to_string(), Why::Rights)]);
        let done = swap(&work.place.copy, "t", &ready.swaps, SystemTime::now());
        assert!(done.iter().all(Result::is_ok), "{done:?}");
        let left = ["b.js".to_string()];
        let ground = ground_joined(&work.place, &work.ground, &plan.project, &left).await;
        work.ground = ground.unwrap();
        work.write("c.js", &with_line("c.js", 3, "both"));
        assert_eq!(files(&work.plan().await), [("c.js", Kind::Changed, false)]);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn two_names_of_one_file_delete_nothing() {
        let work = Work::begin("false", |repo| {
            // As somebody made them on Linux.
            repo.old_commit("README.md", "read me\n");
            let out = std::process::Command::new("git")
                .args(["rev-parse", "HEAD:README.md"])
                .current_dir(&repo.0)
                .output()
                .unwrap();
            let blob = String::from_utf8(out.stdout).unwrap();
            let entry = format!("100644,{},Readme.md", blob.trim());
            repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
            repo.git(&["commit", "-qm", "two"]);
        });
        let Some(work) = work.await else { return };
        work.git(&["rm", "-q", "--cached", "README.md"]);
        work.write("todo.md", "theirs\n");
        work.repo.write("TODO.md", "mine\n");
        let ready = to_bring(&work.place, &work.plan().await).await.unwrap();
        assert!(ready.swaps.is_empty(), "{:?}", ready.swaps);
        assert!(ready.left.iter().all(|(_, why)| *why == Why::SameName));
        assert!(ready.left.iter().any(|(path, _)| path == "todo.md"));
    }

    #[tokio::test]
    async fn a_large_or_protected_file_says_why_it_stays() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        let large = fs::File::create(work.place.copy.join("large.bin")).unwrap();
        large.set_len(MOST_AT_ONCE + 1).unwrap();
        work.write("kept.js", "kept\n");
        let kept = work.place.copy.join("kept.js");
        let free = fs::metadata(&kept).unwrap().permissions();
        let mut protected = free.clone();
        protected.set_readonly(true);
        fs::set_permissions(&kept, protected).unwrap();
        let ready = to_bring(&work.place, &work.plan().await).await.unwrap();
        fs::set_permissions(&kept, free).unwrap();
        assert_eq!(ready.left, [("large.bin".to_string(), Why::TooLarge)]);
        let names: Vec<&str> = ready.swaps.iter().map(|swap| swap.path.as_str()).collect();
        assert_eq!(names, ["kept.js"]);
    }

    #[tokio::test]
    async fn a_copy_goes_also_without_its_project_and_finds_a_moved_one() {
        let Some(mut work) = Work::begin("false", |_| {}).await else {
            return;
        };
        let moved = work.repo.0.with_extension("moved");
        fs::rename(&work.repo.0, &moved).unwrap();
        assert!(is_project_there(&work.place).await.is_err());
        let clone = work.rooms.join("clone");
        let clone = clone.to_string_lossy();
        git(&moved)
            .run(&["clone", "-q", ".", &clone])
            .await
            .unwrap();
        assert_eq!(root_with(Path::new(&*clone), &work.place.id).await, None);
        let there = root_with(&moved.join("app"), &work.place.id).await;
        let there = there.unwrap();
        assert_eq!(there.canonicalize().unwrap(), moved.canonicalize().unwrap());
        work.place.project = there;
        find_again(&work.place).await.unwrap();
        work.write("a.js", "theirs\n");
        assert_eq!(files(&work.plan().await), [("a.js", Kind::Changed, false)]);
        remove_folder(&moved).unwrap();
        let room = work.place.copy.parent().unwrap().to_path_buf();
        delete(&work.place, &room).await.unwrap();
        assert!(!room.exists());
    }

    /// The file under its old name has all lines of the new one, but nobody moved it back.
    #[tokio::test]
    async fn a_file_that_the_person_moved_stays_when_the_agent_cleans_up() {
        let work = Work::begin("false", |repo| {
            fs::rename(repo.0.join("a.js"), repo.0.join("moved.js")).unwrap();
        });
        let Some(mut work) = work.await else { return };
        let clean = |work: &Work| {
            work.git(&["reset", "-q", "--hard"]);
            work.git(&["clean", "-fdq"]);
        };
        clean(&work);
        work.write("b.js", &with_line("b.js", 3, "theirs"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("b.js", Kind::Changed, false)]);
        assert_eq!(plan.kept, ["a.js", "moved.js"]);
        assert_eq!(work.bring().await, ["b.js"]);
        assert_eq!(work.in_project("moved.js").unwrap(), text_of("a.js"));
        assert_eq!(work.in_project("a.js"), None);

        // The agent has committed it with a line of the person, who then moves it.
        work.repo.write("c.js", &with_line("c.js", 3, "mine"));
        work.write("c.js", &with_line("c.js", 3, "theirs"));
        work.take_in().await;
        work.write("c.js", &with_line("c.js", 3, "mine"));
        work.git(&["add", "-A"]);
        work.git(&["commit", "-qm", "all"]);
        fs::rename(work.repo.0.join("c.js"), work.repo.0.join("away.js")).unwrap();
        work.repo.write("b.js", &with_line("b.js", 3, "mine"));
        work.write("b.js", &with_line("b.js", 3, "theirs again"));
        work.take_in().await;
        clean(&work);
        let plan = work.plan().await;
        assert!(!plan.files.iter().any(|file| file.path == "away.js"));
        work.bring().await;
        let away = work.in_project("away.js").unwrap();
        assert_eq!(away, with_line("c.js", 3, "mine"));
    }

    /// The same line can always have been in two files.
    #[tokio::test]
    async fn a_line_that_was_there_before_is_no_proof_of_moving() {
        let script = "<script src=\"/js/analytics-loader.js\" defer></script>";
        let work = Work::begin("false", |repo| {
            repo.write("b.js", &with_line("b.js", 9, script));
            repo.write("c.js", &with_line("c.js", 3, "return [];"));
            repo.git(&["commit", "-qam", "a script"]);
            repo.write("a.js", &with_line("a.js", 9, script));
            repo.write("b2.js", &with_line("b.js", 9, script));
            repo.write("app/shop.js", "return [];\n");
        });
        let Some(mut work) = work.await else { return };
        work.write("app/shop.js", "return cached;\n");
        work.write("c.js", &(work.in_copy("c.js").unwrap() + "theirs\n"));
        let plan = work.plan().await;
        let named = plan.files.iter().filter(|file| file.takes_out);
        let named: Vec<&str> = named.map(|file| file.path.as_str()).collect();
        assert_eq!(named, ["app/shop.js"]);

        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        work.write("b.js", &(work.in_copy("b.js").unwrap() + "theirs\n"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("b.js", Kind::Changed, false)]);
        assert_eq!(plan.kept, ["a.js", "app/shop.js", "b2.js"]);
        assert_eq!(work.bring().await, ["b.js"]);
        assert!(work.in_project("a.js").unwrap().contains(script));
        assert!(work.in_project("b2.js").is_some());
    }

    #[tokio::test]
    async fn what_the_chat_writes_in_the_place_of_a_moved_file_arrives() {
        let work = Work::begin("false", |repo| {
            repo.write("lib/a.js", &text_of("a.js"));
            fs::remove_file(repo.0.join("a.js")).unwrap();
        });
        let Some(mut work) = work.await else { return };
        let lead = "module.exports = require('./lib/a.js')\n";
        work.write("a.js", lead);
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::New, false)]);
        assert_eq!(plan.kept, [""; 0]);

        // The old one comes back without the new one going, and the agent writes in it.
        work.git(&["reset", "-q", "--hard"]);
        let plan = work.plan().await;
        assert_eq!(
            (files(&plan), &plan.kept[..]),
            (vec![], &["a.js".to_string()][..])
        );
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        assert_eq!(files(&work.plan().await), [("a.js", Kind::New, false)]);
        // Cleaned up, its work goes to the new name.
        work.git(&["clean", "-fdq"]);
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("lib/a.js", Kind::Changed, false)]);
        work.write("a.js", lead);
        work.write("lib/a.js", &text_of("a.js"));
        assert_eq!(work.bring().await, ["a.js"]);
        assert_eq!(work.in_project("a.js").unwrap(), lead);
        assert_eq!(work.in_project("lib/a.js").unwrap(), text_of("a.js"));
    }

    /// The chat moves it further and leaves a small file at its first name.
    #[tokio::test]
    async fn a_file_at_the_old_name_is_not_taken_for_the_old_one() {
        for goes_on in [false, true] {
            let work = Work::begin("false", |repo| {
                repo.write("lib/a.js", &text_of("a.js"));
                fs::remove_file(repo.0.join("a.js")).unwrap();
                repo.write("draft.txt", "a thought\n");
            });
            let Some(mut work) = work.await else { return };
            let lead = "module.exports = require('./src/a.js')\n";
            work.write("a.js", lead);
            fs::remove_file(work.place.copy.join("lib/a.js")).unwrap();
            let text = match goes_on {
                true => with_line("a.js", 20, "theirs"),
                false => text_of("a.js"),
            };
            work.write("src/a.js", &text);
            let plan = work.plan().await;
            let has = |name: &str| plan.files.iter().any(|file| file.path == name);
            assert!(has("a.js") && has("src/a.js"), "{plan:?}");
            assert!(!plan.kept.contains(&"a.js".to_string()), "{plan:?}");
            work.bring().await;
            assert_eq!(work.in_project("a.js").unwrap(), lead);
            assert_eq!(work.in_project("src/a.js").unwrap(), text);
            let old = work.in_project("lib/a.js");
            assert!(old.is_none() || old.unwrap() == text_of("a.js"));
            assert!(work.in_project("draft.txt").is_some());
        }
        // An empty one, while another file of the person goes.
        let work = Work::begin("false", |repo| {
            repo.write("lib/a.js", &text_of("a.js"));
            fs::remove_file(repo.0.join("a.js")).unwrap();
            repo.write("draft.txt", "a thought\n");
        });
        let Some(mut work) = work.await else { return };
        fs::remove_file(work.place.copy.join("draft.txt")).unwrap();
        work.write("a.js", "");
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::New, false)]);
        work.bring().await;
        assert_eq!(work.in_project("a.js").unwrap(), "");
        assert_eq!(work.in_project("lib/a.js").unwrap(), text_of("a.js"));
    }

    /// It came back when the agent cleaned up, and the agent left only the first lines of it there.
    #[tokio::test]
    async fn a_file_that_the_chat_cut_short_at_the_old_name_is_its_own() {
        let first: String = text_of("a.js").split_inclusive('\n').take(11).collect();
        let mine = (1..7).fold(text_of("a.js"), |text, nr| {
            text.replace(&format!("a.js {nr}\n"), &format!("mine {nr}\n"))
        });
        for mine in [mine, text_of("a.js")] {
            let work = Work::begin("false", |repo| {
                for (name, text) in [("a.js", &mine), ("b.js", &text_of("b.js"))] {
                    repo.write(&format!("lib/{name}"), text);
                    fs::remove_file(repo.0.join(name)).unwrap();
                }
            });
            let Some(mut work) = work.await else { return };
            work.git(&["reset", "-q", "--hard"]);
            work.git(&["clean", "-fdq"]);
            work.write("a.js", &first);
            work.write("b.js", &with_line("b.js", 9, "theirs"));
            let plan = work.plan().await;
            let brought = [
                ("a.js", Kind::New, false),
                ("lib/b.js", Kind::Changed, false),
            ];
            assert_eq!(files(&plan), brought);
            assert!(plan.kept.contains(&"lib/a.js".to_string()), "{plan:?}");
            work.bring().await;
            assert_eq!(work.in_project("lib/a.js").unwrap(), mine);
            assert_eq!(
                work.in_project("lib/b.js").unwrap(),
                with_line("b.js", 9, "theirs")
            );
        }
    }

    #[tokio::test]
    async fn what_is_too_large_to_read_keeps_what_the_person_did() {
        let picture = |nr: u8| [&[0, nr][..], &vec![nr; MOST_IN_TEXT]].concat();
        let big = |mine: &str, theirs: &str, far: &str| {
            let line = |nr: usize| match nr {
                100 if !mine.is_empty() => format!("{mine}\n"),
                101 if !theirs.is_empty() => format!("{theirs}\n"),
                5000 if !far.is_empty() => format!("{far}\n"),
                _ => format!("insert into cities (id) values ({nr});\n"),
            };
            (0..70_000).map(line).collect::<String>()
        };
        assert!(big("", "", "").len() > MOST_IN_TEXT);
        let work = Work::begin("false", |repo| {
            fs::write(repo.0.join("hero.png"), picture(1)).unwrap();
            repo.write("big.sql", &big("", "", ""));
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-qm", "large files"]);
            repo.write("big.sql", &big("mine", "", ""));
            fs::create_dir(repo.0.join("img")).unwrap();
            fs::rename(repo.0.join("hero.png"), repo.0.join("img/hero.png")).unwrap();
        });
        let Some(mut work) = work.await else { return };
        // The chat takes back what it wrote itself.
        work.write("big.sql", &big("mine", "theirs", "more of it"));
        assert_eq!(work.bring().await, ["big.sql"]);
        work.write("big.sql", &big("mine", "theirs", ""));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("big.sql", Kind::Changed, false)]);
        assert_eq!((plan.files[0].takes_out, plan.kept.len()), (false, 0));
        work.bring().await;

        // The old picture came back, and another one is there now.
        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        work.write("big.sql", &big("mine", "theirs", ""));
        fs::write(work.place.copy.join("hero.png"), picture(2)).unwrap();
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("hero.png", Kind::New, false)]);
        assert_eq!(plan.kept, ["img/hero.png"]);
        work.bring().await;
        let there = |name: &str| fs::read(work.repo.0.join(name)).unwrap();
        assert!(there("img/hero.png") == picture(1) && there("hero.png") == picture(2));
    }

    #[tokio::test]
    async fn a_move_is_also_known_when_the_file_was_brought_before() {
        let work = Work::begin("false", |repo| {
            repo.write("b.js", &with_line("b.js", 3, "mine"));
            repo.write("draft.js", &text_of("draft.js"));
        });
        let Some(mut work) = work.await else { return };
        let both = with_line("b.js", 3, "mine").replace("b.js 20\n", "theirs\n");
        work.write("b.js", &both);
        assert_eq!(work.bring().await, ["b.js"]);
        work.write("b.js", &(both + &text_of("draft.js")));
        fs::remove_file(work.place.copy.join("draft.js")).unwrap();
        let plan = work.plan().await;
        let brought = [
            ("b.js", Kind::Changed, false),
            ("draft.js", Kind::Deleted, false),
        ];
        assert_eq!(files(&plan), brought);
        assert_eq!(plan.kept, [""; 0]);
    }

    /// The lines came back in the other file because the agent cleaned up, so nobody moved them there.
    #[tokio::test]
    async fn lines_that_came_back_elsewhere_are_no_proof_of_moving() {
        let block: Vec<String> = (10..20).map(|nr| format!("b.js {nr}\n")).collect();
        let work = Work::begin("false", |repo| {
            repo.write("b.js", &text_of("b.js").replace(&block.concat(), ""));
            repo.write("a.js", &(text_of("a.js") + &block[..5].concat()));
            repo.write("part.js", &block[5..].concat());
        });
        let Some(work) = work.await else { return };
        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        work.write("b.js", &with_line("b.js", 19, "b.js 19\ntheirs"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("b.js", Kind::Changed, false)]);
        assert!(plan.files[0].takes_out);
        assert_eq!(plan.kept, ["a.js", "part.js"]);

        // The person moved the file, and the chat has put another one at its place before.
        let work = Work::begin("false", |repo| {
            repo.write("lib/a.js", &text_of("a.js"));
            fs::remove_file(repo.0.join("a.js")).unwrap();
        });
        let Some(mut work) = work.await else { return };
        work.write("a.js", "module.exports = require('./lib/a.js')\n");
        assert_eq!(work.bring().await, ["a.js"]);
        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        work.write("b.js", &with_line("b.js", 3, "theirs"));
        let plan = work.plan().await;
        assert!(plan.kept.contains(&"lib/a.js".to_string()), "{plan:?}");
        work.bring().await;
        assert_eq!(work.in_project("lib/a.js").unwrap(), text_of("a.js"));
    }

    /// Both changed the same lines, and then the agent cleans up.
    #[tokio::test]
    async fn what_the_person_changed_around_the_work_of_the_chat_stays_theirs() {
        let indented = |line: &str| {
            let nr = line.trim_start_matches("a.js ").parse::<usize>();
            let is_in = nr.is_ok_and(|nr| (5..=15).contains(&nr));
            format!("{}{line}\n", if is_in { "    " } else { "" })
        };
        let mine: String = text_of("a.js").lines().map(indented).collect();
        let without = text_of("b.js").replace("b.js 10\nb.js 11\nb.js 12\n", "");
        let work = Work::begin("false", |repo| {
            repo.write("a.js", &mine);
            repo.write("b.js", &without);
        });
        let Some(mut work) = work.await else { return };
        work.write("a.js", &mine.replace("    a.js 8\n", "    theirs\n"));
        work.write(
            "b.js",
            &without.replace("b.js 9\nb.js 13\n", "nine\nthirteen\n"),
        );
        assert_eq!(work.bring().await, ["a.js", "b.js"]);
        work.git(&["reset", "-q", "--hard"]);
        work.write("c.js", &with_line("c.js", 3, "theirs"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("c.js", Kind::Changed, false)]);
        assert_eq!(plan.kept, ["a.js", "b.js"]);
    }

    /// The person took out an empty line, or spaces at the end of one, where the chat wrote.
    #[tokio::test]
    async fn work_beside_what_nobody_sees_takes_back_nothing() {
        let (ten, eight) = ("a.js 10\n", "b.js 8\n");
        let work = Work::begin("false", |repo| {
            repo.write("a.js", &text_of("a.js").replace(ten, "a.js 10\n\n"));
            repo.write("b.js", &text_of("b.js").replace(eight, "b.js 8  \n"));
            repo.git(&["commit", "-qam", "spaces"]);
            repo.write("a.js", &text_of("a.js"));
            repo.write("b.js", &text_of("b.js"));
        });
        let Some(mut work) = work.await else { return };
        let words = |ten: &str, eleven: &str| {
            let text = with_line("a.js", 10, ten);
            text.replace("a.js 11\n", &format!("{eleven}\n"))
        };
        work.write("a.js", &words("ten", "eleven"));
        work.write("b.js", &with_line("b.js", 8, "theirs"));
        assert_eq!(work.bring().await, ["a.js", "b.js"]);
        work.write("a.js", &words("ten", "eleven again"));
        work.write("b.js", &text_of("b.js"));
        let plan = work.plan().await;
        assert_eq!(plan.files.len(), 2);
        assert!(plan.files.iter().all(|file| !file.takes_out), "{plan:?}");
        assert_eq!(plan.kept, [""; 0]);
    }

    /// The chat puts back two of three lines, and then it cleans up.
    #[tokio::test]
    async fn the_line_that_stayed_out_does_not_come_back_unnamed() {
        for out in [10, 11, 12] {
            let without = |lines: &[usize]| {
                let lines = lines.iter().map(|nr| format!("a.js {nr}\n"));
                lines.fold(text_of("a.js"), |text, line| text.replace(&line, ""))
            };
            let work = Work::begin("false", |repo| repo.write("a.js", &without(&[10, 11, 12])));
            let Some(mut work) = work.await else { return };
            work.write("a.js", &without(&[out]));
            assert!(work.plan().await.files[0].takes_out);
            work.bring().await;
            work.git(&["reset", "-q", "--hard"]);
            let plan = work.plan().await;
            assert_eq!(
                (files(&plan), &plan.kept[..]),
                (vec![], &["a.js".to_string()][..])
            );
        }
    }

    /// The person was told and added it. From then on it is the chat's.
    #[tokio::test]
    async fn what_the_chat_put_back_is_told_once() {
        let without = text_of("a.js").replace("a.js 10\na.js 11\na.js 12\n", "");
        let work = Work::begin("false", |repo| repo.write("a.js", &without));
        let Some(mut work) = work.await else { return };
        work.git(&["reset", "-q", "--hard"]);
        work.write("a.js", &with_line("a.js", 13, "theirs"));
        assert!(work.plan().await.files[0].takes_out);
        work.bring().await;
        work.write("a.js", &with_line("a.js", 13, "theirs again"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::Changed, false)]);
        assert!(!plan.files[0].takes_out);
        work.write("a.js", &text_of("a.js"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::Changed, false)]);
        assert_eq!(plan.kept, [""; 0]);
    }

    #[tokio::test]
    async fn what_the_person_took_out_does_not_come_back_unnamed() {
        let without = |name: &str| {
            let lines = [10, 11, 12].map(|nr| format!("{name} {nr}\n"));
            text_of(name).replace(&lines.concat(), "")
        };
        let work = Work::begin("false", |repo| {
            repo.write("a.js", &without("a.js"));
            repo.write("b.js", &without("b.js"));
            repo.write("c.js", &with_line("c.js", 10, "  c.js 10"));
        });
        let Some(mut work) = work.await else { return };
        // The work of the chat right beside it.
        work.write("a.js", &without("a.js").replace("a.js 13\n", "theirs\n"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::Changed, false)]);
        assert!(!plan.files[0].takes_out);
        work.bring().await;
        let floor = work.said(
            &work.repo.0,
            &["show", &format!("{}:a.js", work.ground.floor)],
        );
        assert_eq!(floor, with_line("a.js", 13, "theirs"));

        work.git(&["reset", "-q", "--hard"]);
        let plan = work.plan().await;
        assert_eq!(files(&plan), []);
        assert_eq!(plan.kept, ["a.js", "b.js", "c.js"]);
        for name in ["b.js", "c.js"] {
            work.write(
                name,
                &with_line(name, if name == "b.js" { 13 } else { 11 }, "theirs"),
            );
        }
        let plan = work.plan().await;
        assert_eq!(plan.kept, ["a.js"]);
        let named = plan
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.takes_out));
        assert_eq!(named.collect::<Vec<_>>(), [("b.js", true), ("c.js", true)]);
    }

    #[test]
    fn changes_side_by_side_are_taken_apart() {
        let apart = |old: &str, base: &str, now: &str, by_person: &str, by_chat: &str| {
            let sides = [old, base, now].map(str::as_bytes);
            let hunks = [by_person, by_chat].map(|said| hunks_in(said.as_bytes()));
            let mut of_person = lines_in(sides[1]);
            of_person.retain(|line| !lines_in(sides[0]).contains(line));
            let text = taken_apart(sides, [&hunks[0], &hunks[1]], &of_person);
            String::from_utf8(text).unwrap()
        };
        // Taken out above, changed below.
        let text = apart(
            "1\n2\n3\n",
            "1\n3\n",
            "1\nx\n",
            "@@ -1,0 +2 @@\n+2\n",
            "@@ -2 +2 @@ 1\n-3\n+x\n",
        );
        assert_eq!(text, "1\n2\nx\n");
        // Written above and below, at the end without an end of line.
        let text = apart(
            "1\n2",
            "1\nmine\n2",
            "1\nmine\n2\nx",
            "@@ -2 +1,0 @@\n",
            "@@ -3 +3,2 @@\n",
        );
        assert_eq!(text, "1\n2\nx");
        let text = apart(
            "1\n2",
            "1\n2\nmine",
            "0\n1\n2\nmine\nx",
            "@@ -2,2 +2 @@\n",
            "@@ -0,0 +1 @@\n@@ -3 +4,2 @@\n",
        );
        assert_eq!(text, "0\n1\n2\nx");
        // In the middle of what the person wrote.
        let text = apart(
            "1\n5\n",
            "1\nm2\nm3\nm4\n5\n",
            "1\nm2\nx\nm4\n5\n",
            "@@ -2,3 +1,0 @@\n",
            "@@ -3 +3 @@\n",
        );
        assert_eq!(text, "1\nx\n5\n");
        // Indented by the person, and one of these lines changed by the chat.
        let text = apart(
            "1\n2\n3\n4\n",
            "1\n  2\n  3\n4\n",
            "1\n  2\n  x\n4\n",
            "@@ -2,2 +2,2 @@\n",
            "@@ -3 +3 @@\n",
        );
        assert_eq!(text, "1\n  2\n  x\n2\n3\n4\n");
        // The chat put back what the person had taken out, and went on below it.
        let text = apart(
            "1\n2\n3\n",
            "1\n3\n",
            "1\n2\nx\n",
            "@@ -1,0 +2 @@\n",
            "@@ -2 +2,2 @@\n",
        );
        assert_eq!(text, "1\n2\nx\n");
        // Only a part of it came back: the rest stands where it was.
        for now in ["1\n2\n3\n5\n", "1\n2\n4\n5\n", "1\n3\n4\n5\n", "1\n3\n5\n"] {
            let count = now.len() / 2 - 2;
            let text = apart(
                "1\n2\n3\n4\n5\n",
                "1\n5\n",
                now,
                "@@ -1,0 +2,3 @@\n",
                &format!("@@ -1,0 +2,{count} @@\n"),
            );
            assert_eq!(text, "1\n2\n3\n4\n5\n", "{now}");
        }
        // Nobody knows an empty line again, nor one that also stands elsewhere.
        for line in ["", "}", "4"] {
            let text = apart(
                &format!("1\n{line}\n2\n4\n"),
                "1\n2\n4\n",
                "x\ny\n4\n",
                "@@ -1,0 +2 @@\n",
                "@@ -1,2 +1,2 @@\n",
            );
            assert_eq!(text, "x\ny\n4\n");
        }
        // Nothing of both.
        assert_eq!(apart("1\n", "1\n", "1\n", "", ""), "1\n");
    }

    #[test]
    fn a_file_that_goes_is_written_in_the_length_of_the_repository() {
        let others = Others::from([("a.js".to_string(), None)]);
        for length in [40, 64] {
            let lines = lines_for(&others, &"a".repeat(length));
            assert_eq!(lines, [format!("0 {}\ta.js", "0".repeat(length))]);
        }
    }

    #[tokio::test]
    async fn an_agent_that_cleans_up_takes_nothing_of_the_person_away() {
        let work = Work::begin("false", |repo| {
            repo.write("a.js", &with_line("a.js", 3, "mine"));
            repo.write("notes.md", "my notes\n");
            fs::remove_file(repo.0.join("old.txt")).unwrap();
        });
        let Some(mut work) = work.await else { return };
        work.write("b.js", &with_line("b.js", 3, "theirs"));
        work.git(&["commit", "-qm", "fix", "b.js"]);
        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("b.js", Kind::Changed, false)]);
        assert_eq!(plan.kept, ["a.js", "notes.md", "old.txt"]);
        assert_eq!(work.bring().await, ["b.js"]);
        assert_eq!(work.in_project("notes.md").unwrap(), "my notes\n");
        assert_eq!(
            work.in_project("a.js").unwrap(),
            with_line("a.js", 3, "mine")
        );
        assert_eq!(work.in_project("old.txt"), None);
    }

    /// An agent that gives up an attempt gives up what the person had not committed too, and goes on.
    #[tokio::test]
    async fn lines_of_the_person_come_through_a_reset() {
        let mine = |name: &str| with_line(name, 3, "mine");
        let work = Work::begin("false", |repo| {
            for name in ["a.js", "b.js", "c.js"] {
                repo.write(name, &mine(name));
            }
        });
        let Some(mut work) = work.await else { return };
        let both = |name: &str| mine(name).replace(&format!("{name} 20\n"), "theirs\n");
        work.git(&["checkout", "-q", "a.js", "b.js"]);
        work.write("a.js", &with_line("a.js", 20, "theirs"));
        // This one is moved after that, and the last one is changed with the lines of the person.
        fs::create_dir_all(work.place.copy.join("lib")).unwrap();
        fs::rename(
            work.place.copy.join("b.js"),
            work.place.copy.join("lib/b.js"),
        )
        .unwrap();
        work.write("c.js", &both("c.js"));
        let plan = work.plan().await;
        assert_eq!(plan.kept, ["a.js", "lib/b.js"]);
        assert_eq!(work.bring().await, ["a.js", "b.js", "c.js", "lib/b.js"]);
        let now = ["a.js", "c.js", "lib/b.js"].map(|path| work.in_project(path).unwrap());
        assert_eq!(now, [both("a.js"), both("c.js"), mine("b.js")]);

        // The same with work that is in the project already.
        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        work.write("c.js", &with_line("c.js", 25, "again"));
        work.bring().await;
        let now = ["a.js", "c.js", "b.js"].map(|path| work.in_project(path).unwrap());
        let again = mine("c.js").replace("c.js 25\n", "again\n");
        assert_eq!(now, [mine("a.js"), again, mine("b.js")]);
        assert_eq!(files(&work.plan().await), []);

        // After a join all of the project counts like that.
        work.repo.write("old.txt", "old\nnew in the project\n");
        work.repo
            .write("c.js", &with_line("c.js", 25, "the person again"));
        work.write("c.js", &with_line("c.js", 25, "and the chat"));
        work.take_in().await;
        work.git(&["reset", "-q", "--hard"]);
        work.write("old.txt", "first\nold\n");
        assert_eq!(work.bring().await, ["old.txt"]);
        let old = work.in_project("old.txt").unwrap();
        assert_eq!(old, "first\nold\nnew in the project\n");
        assert!(work
            .in_project("c.js")
            .unwrap()
            .contains("the person again"));
    }

    /// Git cannot take lines apart that stand side by side.
    #[tokio::test]
    async fn lines_of_both_next_to_each_other_are_known_apart() {
        let work = Work::begin("false", |repo| {
            repo.write("a.js", &with_line("a.js", 3, "mine"));
            repo.write("draft.js", &with_line("draft.js", 3, "mine"));
            repo.write("util/u.js", "const all_of_it = 'mine'\n");
        });
        let Some(mut work) = work.await else { return };
        let both =
            |name: &str| with_line(name, 3, "mine").replace(&format!("{name} 4\n"), "theirs\n");
        let takes_out = |plan: &Plan| {
            let files = plan.files.iter().filter(|file| file.takes_out);
            files.map(|file| file.path.clone()).collect::<Vec<_>>()
        };
        work.write("a.js", &both("a.js"));
        work.write("draft.js", &both("draft.js"));
        assert_eq!(work.bring().await, ["a.js", "draft.js"]);

        // The chat takes back what it wrote itself.
        work.write("a.js", &with_line("a.js", 3, "mine"));
        assert_eq!(takes_out(&work.plan().await), [""; 0]);
        assert_eq!(work.bring().await, ["a.js"]);
        assert_eq!(
            work.in_project("a.js").unwrap(),
            with_line("a.js", 3, "mine")
        );
        work.write("a.js", &both("a.js"));
        work.bring().await;

        // It goes on without the line of the person, and the list says so.
        work.write("a.js", &with_line("a.js", 4, "theirs again"));
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::Changed, false)]);
        assert_eq!(takes_out(&plan), ["a.js"]);

        // It cleans up, which says nothing about the work of the person.
        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        let plan = work.plan().await;
        assert_eq!(files(&plan), []);
        assert_eq!(plan.kept, ["a.js", "draft.js", "util/u.js"]);
        // Nothing can be put back beside that.
        work.write("util", "a file\n");
        let plan = work.plan().await;
        let goes = [
            ("util", Kind::New, false),
            ("util/u.js", Kind::Deleted, false),
        ];
        assert_eq!(files(&plan), goes);
        assert_eq!(takes_out(&plan), ["util/u.js"]);
    }

    #[tokio::test]
    async fn what_the_chat_moves_or_takes_out_knowingly_stays_so() {
        let mine: String = (1..6)
            .map(|nr| format!("  const mine{nr} = {nr};\n"))
            .collect();
        let with_mine = |name: &str| format!("{}{mine}", text_of(name));
        let work = Work::begin("true", |repo| {
            repo.write("a.js", &with_mine("a.js"));
            let three = with_line("b.js", 3, "one of mine").replace("b.js 20\n", "two of mine\n");
            repo.write("b.js", &three.replace("b.js 10\n", "a log\n"));
            repo.write("draft.js", &mine);
        });
        let Some(mut work) = work.await else { return };
        work.write("a.js", &format!("import lib\n{}", text_of("a.js")));
        work.write("lib/mine.js", &mine);
        fs::create_dir_all(work.place.copy.join("drafts")).unwrap();
        fs::rename(
            work.place.copy.join("draft.js"),
            work.place.copy.join("drafts/draft.js"),
        )
        .unwrap();
        let b = work.in_copy("b.js").unwrap().replace("a log", "b.js 10");
        work.write("b.js", &b);
        let plan = work.plan().await;
        assert_eq!(plan.kept, Vec::<String>::new());
        let named = plan.files.iter().filter(|file| file.takes_out);
        let named: Vec<&str> = named.map(|file| file.path.as_str()).collect();
        assert_eq!(named, ["b.js"]);
        let brought = ["a.js", "b.js", "draft.js", "drafts/draft.js", "lib/mine.js"];
        assert_eq!(work.bring().await, brought);
        assert!(!work.in_project("a.js").unwrap().contains("mine1"));
        assert!(!work.in_project("b.js").unwrap().contains("a log"));
        assert_eq!(work.in_project("draft.js"), None);
    }

    #[tokio::test]
    async fn a_file_that_is_ignored_now_is_not_deleted() {
        let work = Work::begin("true", |repo| {
            repo.write("data/customers.csv", "a,b\n");
            repo.write("config.local.json", "{}\n");
            repo.git(&["add", "config.local.json"]);
            repo.git(&["commit", "-qm", "config"]);
        });
        let Some(mut work) = work.await else { return };
        let ignore = work.in_copy(".gitignore").unwrap() + "data/\n*.local.json\n";
        work.write(".gitignore", &ignore);
        work.git(&["rm", "-q", "--cached", "config.local.json"]);
        assert_eq!(work.bring().await, [".gitignore"]);
        assert!(work.in_project("data/customers.csv").is_some());
        assert!(work.in_project("config.local.json").is_some());
    }

    #[tokio::test]
    async fn the_same_lines_changed_twice_are_joined_in_the_copy() {
        let work = Work::begin("false", |repo| {
            fs::write(repo.0.join("logo.png"), b"\0one").unwrap();
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-qm", "logo"]);
        });
        let Some(mut work) = work.await else { return };
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        work.write("c.js", &with_line("c.js", 3, "theirs"));
        fs::write(work.place.copy.join("logo.png"), b"\0theirs").unwrap();
        fs::remove_file(work.place.copy.join("b.js")).unwrap();
        work.repo.write("a.js", &with_line("a.js", 3, "mine"));
        work.repo.write("b.js", &with_line("b.js", 3, "mine"));
        fs::write(work.repo.0.join("logo.png"), b"\0mine").unwrap();
        work.repo.write("later.js", "later\n");

        let plan = work.take_in().await;
        let expected = [("a.js", false), ("b.js", true), ("logo.png", true)];
        let expected = expected.map(|(path, is_whole)| (path.to_string(), is_whole));
        assert_eq!(plan.conflicts, expected);
        let both = work.in_copy("a.js").unwrap();
        let lines: Vec<&str> = both.lines().skip(2).take(5).collect();
        let marked = [MARKS[0], "mine", "=======", "theirs", MARKS[1]];
        assert_eq!(lines, marked);
        assert_eq!(
            fs::read(work.place.copy.join("logo.png")).unwrap(),
            b"\0mine"
        );
        assert_eq!(work.in_copy("b.js").unwrap(), with_line("b.js", 3, "mine"));
        assert_eq!(work.in_copy("later.js").unwrap(), "later\n");
        assert_eq!(
            work.in_project("a.js").unwrap(),
            with_line("a.js", 3, "mine")
        );

        let plan = work.plan().await;
        assert_eq!(plan.both_versions, ["a.js"]);
        work.write("a.js", &with_line("a.js", 3, "mine and theirs"));
        let plan = work.plan().await;
        assert_eq!(
            (&plan.both_versions[..], &plan.conflicts[..]),
            (&[][..], &[][..])
        );
        assert_eq!(work.bring().await, ["a.js", "c.js"]);
        assert_eq!(
            work.in_project("a.js").unwrap(),
            with_line("a.js", 3, "mine and theirs")
        );

        // What the person had by then is theirs as well when the agent cleans up.
        work.git(&["reset", "-q", "--hard"]);
        work.git(&["clean", "-fdq"]);
        let plan = work.plan().await;
        assert!(
            plan.kept.contains(&"later.js".to_string()),
            "{:?}",
            plan.kept
        );
        assert!(!files(&plan).iter().any(|(path, ..)| *path == "later.js"));
    }

    #[tokio::test]
    async fn an_ignored_file_in_the_way_stays() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.repo.write("x.log", "of the person\n");
        work.write(".gitignore", ".env\n");
        work.write("x.log", "of the agent\n");
        let plan = work.plan().await;
        let ready = to_bring(&work.place, &plan).await.unwrap();
        assert_eq!(ready.left, [("x.log".to_string(), Why::InTheWay)]);
        let names: Vec<&str> = ready.swaps.iter().map(|swap| swap.path.as_str()).collect();
        assert_eq!(names, [".gitignore"]);
    }

    #[tokio::test]
    async fn the_ground_goes_back_with_what_was_brought() {
        let Some(mut work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        work.write("b.js", &with_line("b.js", 3, "theirs"));
        let before = work.ground.clone();
        assert_eq!(work.bring().await, ["a.js", "b.js"]);
        work.repo.write("a.js", &text_of("a.js"));
        // Undone by Mirk, so it is not in the project again.
        let paths = ["a.js".to_string()];
        let ground = ground_back(&work.place, &work.ground, &before, &paths).await;
        work.ground = ground.unwrap();
        let plan = work.plan().await;
        assert_eq!(files(&plan), [("a.js", Kind::Changed, false)]);
    }

    #[tokio::test]
    async fn a_removed_copy_can_come_back_with_everything() {
        let Some(mut work) = Work::begin("false", |_| {}).await else {
            return;
        };
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        work.write(".env", "KEY=2\n");
        work.write("sub/inside.txt", "inside\n");
        work.git(&["init", "-q", "sub"]);
        let here = only_here(&work.place).await.unwrap();
        assert_eq!(here, [".env"]);
        assert_eq!(work.plan().await.copy.left_out, ["sub/"]);

        let (room, trash) = (work.rooms.join("a1b2c3"), work.rooms.join(".trash/a1b2c3"));
        rename_room(&room, &trash).unwrap();
        let there = Place {
            copy: trash.join("shop"),
            ..work.place.clone()
        };
        find_again(&there).await.unwrap();
        let (branch, head) = free_branches(&there, BRANCH, &work.start).await.unwrap();
        assert_eq!((branch.as_deref(), &head), (Some(BRANCH), &work.start));
        assert_eq!(work.said(&work.repo.0, &["branch", "--list", "mirk/*"]), "");

        rename_room(&trash, &room).unwrap();
        find_again(&work.place).await.unwrap();
        take_branch(&work.place, BRANCH, &head).await.unwrap();
        assert_eq!(
            head_of(&work.place.copy).await.unwrap().0.as_deref(),
            Some(BRANCH)
        );
        assert_eq!(work.in_copy(".env").unwrap(), "KEY=2\n");
        assert_eq!(files(&work.plan().await), [("a.js", Kind::Changed, false)]);
        assert_eq!(work.bring().await, ["a.js"]);

        // A commit that no branch has is kept by the branch of the copy.
        work.git(&["checkout", "-q", "--detach"]);
        work.git(&["commit", "-qam", "on no branch"]);
        rename_room(&room, &trash).unwrap();
        find_again(&there).await.unwrap();
        let (branch, head) = free_branches(&there, BRANCH, &work.start).await.unwrap();
        assert_eq!(branch, None);
        assert_eq!(commit_at(&work.repo.0, &head_ref(BRANCH)).await, Some(head));
        // Now for good. Another working tree of the person that is away stays known.
        let other = work.rooms.join("other");
        let away = work.rooms.join("away");
        let name = other.to_string_lossy();
        work.repo
            .git(&["worktree", "add", "-q", "-b", "other", &name]);
        fs::rename(&other, &away).unwrap();
        delete(&there, &trash).await.unwrap();
        assert!(!trash.exists());
        fs::rename(&away, &other).unwrap();
        assert_eq!(work.said(&other, &["status", "--porcelain"]), "");
        let refs = work.said(&work.repo.0, &["for-each-ref", "refs/mirk"]);
        assert_eq!(refs, "");
    }

    #[tokio::test]
    async fn a_copy_whose_folder_was_deleted_is_made_again() {
        let work = Work::begin("false", |repo| repo.write(".env", "KEY=1\n"));
        let Some(work) = work.await else { return };
        work.write("a.js", &with_line("a.js", 3, "theirs"));
        work.write("new.js", "new\n");
        let plan = work.plan().await;
        remove_folder(&work.rooms.join("a1b2c3")).unwrap();
        make_again(&work.place, BRANCH, &work.start, &plan.copy.commit)
            .await
            .unwrap();
        assert_eq!(work.in_copy("new.js").unwrap(), "new\n");
        assert_eq!(work.in_copy(".env").unwrap(), "KEY=1\n");
        assert_eq!(files(&work.plan().await), files(&plan));
        // One that is whole stays. One that is not would look as if the chat had deleted files.
        remove_half_made(&work.place).await;
        assert!(work.place.copy.is_dir());
        fs::write(work.place.scratch.join(HALF_MADE), "").unwrap();
        fs::remove_file(work.place.copy.join("new.js")).unwrap();
        remove_half_made(&work.place).await;
        assert!(!work.place.copy.exists());
        make_again(&work.place, BRANCH, &work.start, &plan.copy.commit)
            .await
            .unwrap();
        assert_eq!(files(&work.plan().await), files(&plan));
    }

    /// The folder of the copies lies on another disk since then, and a link leads there.
    #[tokio::test]
    async fn a_deleted_copy_is_made_again_when_its_place_is_a_link_now() {
        let Some(mut work) = Work::begin("false", |_| {}).await else {
            return;
        };
        let rooms = path_norm::real_name(&work.rooms);
        work.place.copy = rooms.join("a1b2c3").join("shop");
        find_again(&work.place).await.unwrap();
        work.write("new.js", "new\n");
        let plan = work.plan().await;
        let moved = rooms.with_extension("moved");
        rename_room(&rooms, &moved).unwrap();
        link_folder(&rooms, &moved);
        remove_folder(&moved.join("a1b2c3")).unwrap();
        let again = make_again(&work.place, BRANCH, &work.start, &plan.copy.commit).await;
        let text = work.in_copy("new.js");
        #[cfg(windows)]
        fs::remove_dir(&rooms).unwrap();
        #[cfg(unix)]
        fs::remove_file(&rooms).unwrap();
        remove_folder(&moved).unwrap();
        again.unwrap();
        assert_eq!(text.unwrap(), "new\n");
    }

    #[tokio::test]
    async fn in_the_middle_of_a_merge_nothing_goes_from_side_to_side() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        is_settled(&work.place).await.unwrap();
        for (root, why) in [
            (&work.place.copy, No::UnfinishedInCopy),
            (&work.place.project, No::Unfinished),
        ] {
            let mark = work.said(root, &["rev-parse", "--git-path", "MERGE_HEAD"]);
            let mark = root.join(mark.trim());
            fs::write(&mark, format!("{}\n", work.start)).unwrap();
            assert_eq!(is_settled(&work.place).await, Err(why));
            fs::remove_file(mark).unwrap();
        }
        is_settled(&work.place).await.unwrap();
    }

    #[tokio::test]
    async fn projects_that_cannot_have_a_copy_say_why() {
        let rooms = std::env::temp_dir().join("mirk-rooms");
        let Some(repo) = Repo::new() else { return };
        assert_eq!(fits(&repo.0, &rooms).await, Err(No::NoCommit));
        repo.old_commit("a/b.txt", "b\n");
        fs::create_dir(repo.0.join("empty")).unwrap();
        let empty = fits(&repo.0.join("empty"), &rooms).await;
        assert_eq!(empty, Err(No::NothingHere));
        fs::write(repo.0.join(".git/MERGE_HEAD"), "x").unwrap();
        assert_eq!(fits(&repo.0, &rooms).await, Err(No::Unfinished));
        fs::remove_file(repo.0.join(".git/MERGE_HEAD")).unwrap();
        assert!(fits(&repo.0, &rooms).await.is_ok());
        let long = rooms.join("x".repeat(250));
        if cfg!(windows) {
            assert_eq!(fits(&repo.0, &long).await, Err(No::LongNames));
        }
        let head = git(&repo.0).line(&["rev-parse", "HEAD"]).await.unwrap();
        let info = format!("160000,{head},sub");
        repo.git(&["update-index", "--add", "--cacheinfo", &info]);
        assert_eq!(fits(&repo.0, &rooms).await, Err(No::Submodules));
        assert!(is_new_enough("git version 2.38.0.windows.1"));
        assert!(!is_new_enough("git version 2.34.1"));
        assert!(is_new_enough("git version 3.0.0"));
    }

    #[tokio::test]
    async fn a_stash_that_the_agent_took_is_put_back() {
        let Some(work) = Work::begin("false", |repo| {
            repo.write("a.js", &with_line("a.js", 3, "idea"));
            repo.git(&["stash", "-q", "-m", "my idea"]);
            repo.write("b.js", &with_line("b.js", 3, "other"));
            repo.git(&["stash", "-q", "-m", "another"]);
        })
        .await
        else {
            return;
        };
        let before = stashes(&work.repo.0).await.unwrap();
        assert_eq!(before.len(), 2);
        work.git(&["stash", "clear"]);
        assert_eq!(keep_stashes(&work.place.copy, &before).await, Ok(2));
        assert_eq!(stashes(&work.repo.0).await.unwrap(), before);
        assert_eq!(keep_stashes(&work.place.copy, &before).await, Ok(0));
    }

    #[tokio::test]
    async fn a_repository_that_was_made_anew_has_nothing_in_common() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        let (place, root) = (&work.place, &work.repo.0);
        let head = git(root).line(&["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(has_commit(place, &head).await, Ok(true));
        std::fs::rename(root.join(".git"), root.join("old")).unwrap();
        assert_eq!(has_commit(place, &head).await, Ok(false));
        work.repo.git(&["init", "-q"]);
        assert_eq!(has_commit(place, &head).await, Ok(false));
    }

    #[tokio::test]
    async fn a_branch_is_named_after_the_chat() {
        assert_eq!(named_after("Sepeti Düzelt!", "a1"), "mirk/sepeti-duzelt-a1");
        assert_eq!(named_after("修复", "a1"), "mirk/chat-a1");
        let long = named_after("Correct the totals in the checkout page", "a1");
        assert_eq!(long, "mirk/correct-the-totals-in-the-chec-a1");

        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        let root = &work.repo.0;
        assert_eq!(branch_for(root, "Fix it", "a1").await, "mirk/fix-it-a1");
        work.repo.git(&["branch", "-m", BRANCH, "elsewhere"]);
        work.repo.git(&["branch", "mirk"]);
        let name = branch_for(root, "Fix it", "a1").await;
        assert_eq!(name, "mirk-fix-it-a1");
        work.repo.git(&["branch", &name]);
    }

    /// Git still knows two that somebody deleted, and something else lies in their places now.
    #[tokio::test]
    async fn a_copy_is_found_again_without_touching_another_working_tree() {
        let Some(work) = Work::begin("false", |_| {}).await else {
            return;
        };
        let other = |name: &str| work.rooms.join(name);
        let add = |folder: &Path, branch: &str| {
            let name = folder.to_string_lossy();
            work.repo
                .git(&["worktree", "add", "-q", "-b", branch, &name]);
        };
        let (edited, cloned) = (other("b1b2c3/shop"), other("cloned"));
        for (nr, folder) in [&edited, &cloned].into_iter().enumerate() {
            add(folder, &format!("other-{nr}"));
            remove_folder(folder).unwrap();
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("a.js"), "of an editor\n").unwrap();
        }
        work.repo.git(&["init", "-q", &cloned.to_string_lossy()]);

        let (room, trash) = (other("a1b2c3"), other(".trash/a1b2c3"));
        let there = Place {
            copy: trash.join("shop"),
            ..work.place.clone()
        };
        rename_room(&room, &trash).unwrap();
        find_again(&there).await.unwrap();
        let (branch, head) = free_branches(&there, BRANCH, &work.start).await.unwrap();
        assert_eq!(branch.as_deref(), Some(BRANCH));
        rename_room(&trash, &room).unwrap();
        find_again(&work.place).await.unwrap();
        take_branch(&work.place, BRANCH, &head).await.unwrap();
        assert_eq!(files(&work.plan().await), []);
        assert!(!is_laid_out(&edited));
        assert!(cloned.join(".git").is_dir());

        // Git has forgotten the copy, and then another gets its name.
        let shared = work.said(&work.repo.0, &["rev-parse", "--absolute-git-dir"]);
        let named = fs::read_to_string(work.place.copy.join(".git")).unwrap();
        let name = Path::new(named.trim()).file_name().unwrap();
        let tree = Path::new(shared.trim()).join("worktrees").join(name);
        fs::remove_dir_all(&tree).unwrap();
        assert!(find_again(&work.place).await.is_err());
        let next = other("next/shop");
        add(&next, "next");
        assert!(find_again(&work.place).await.is_err());
        let head = work.said(&next, &["symbolic-ref", "--short", "HEAD"]);
        assert_eq!(head.trim(), "next");
        // Nor while the folder of that one is away, such as on a disk that is not connected.
        let noted = fs::read_to_string(tree.join("gitdir")).unwrap();
        rename_room(&next, &other("next/away")).unwrap();
        assert!(find_again(&work.place).await.is_err());
        assert_eq!(fs::read_to_string(tree.join("gitdir")).unwrap(), noted);
    }

    /// The person set this, and their files differ from what Git has: `chmod` in the project stays theirs.
    #[cfg(unix)]
    #[tokio::test]
    async fn where_git_does_not_look_at_rights_the_files_keep_theirs() {
        use std::os::unix::fs::PermissionsExt;
        let set = |file: PathBuf, mode| {
            fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
        };
        let may_start =
            |file: PathBuf| fs::metadata(file).unwrap().permissions().mode() & 0o111 != 0;
        let work = Work::begin("false", |repo| {
            repo.git(&["config", "core.fileMode", "false"]);
            repo.old_commit("run.sh", "#!/bin/sh\necho 1\n");
            set(repo.0.join("run.sh"), 0o755);
        });
        let Some(mut work) = work.await else { return };
        work.write("run.sh", "#!/bin/sh\necho 2\n");
        work.write("new.sh", "#!/bin/sh\n");
        work.write("new.txt", "text\n");
        for name in ["new.sh", "new.txt"] {
            set(work.place.copy.join(name), 0o755);
        }
        assert_eq!(work.bring().await, ["new.sh", "new.txt", "run.sh"]);
        let in_project = |name: &str| may_start(work.repo.0.join(name));
        assert!(in_project("run.sh") && in_project("new.sh"));
        assert!(!in_project("new.txt"));
        assert_eq!(work.in_project("run.sh").unwrap(), "#!/bin/sh\necho 2\n");
        assert_eq!(files(&work.plan().await), []);

        // The other way round.
        work.repo.write("run.sh", "#!/bin/sh\necho 3\n");
        set(work.place.copy.join("run.sh"), 0o644);
        work.take_in().await;
        assert_eq!(work.in_copy("run.sh").unwrap(), "#!/bin/sh\necho 3\n");
        assert!(!may_start(work.place.copy.join("run.sh")));
    }
}
