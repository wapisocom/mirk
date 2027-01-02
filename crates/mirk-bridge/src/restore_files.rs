//! Finds out what it takes to bring the files of a project back to an older state: which of them can go
//! back, what was in them, and what lies there now. Writes nothing.

use crate::file_swap::{is_behind_link, look_at_all, Content, Found, Swap};
use crate::providers::is_commit;
use crate::saved_changes::{sum_of, text_in, SavedBytes, MOST_OF_ALL, MOST_OF_A_SIDE};
use crate::sdk_bin::apply_no_window_tokio;
use mirk_core::restore::{judge, Doubt, Now, Source, Step, Wanted, What, Why};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// A large repository on a slow disk takes its time.
const GIT_LIMIT: Duration = Duration::from_secs(120);
/// So many characters of names fit into one command line on every system.
const MOST_NAMES: usize = 20_000;
/// From so many files on git is asked by several programs at once.
const MANY: usize = 200;
const PROGRAMS: usize = 4;

/// A file that should go back.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// As the chat calls it.
    pub name: String,
    /// From the top of the repository.
    pub path: String,
    pub wanted: Wanted,
    /// Mirk changed it itself, so the archive also has who could start it as a program.
    pub is_by_mirk: bool,
}

/// A file that can go back.
#[derive(Debug, Clone)]
pub struct Planned {
    pub name: String,
    pub what: What,
    /// It goes back only when the person says so.
    pub doubt: Option<Doubt>,
    pub swap: Swap,
}

#[derive(Debug, Clone, Default)]
pub struct FilePlan {
    pub files: Vec<Planned>,
    pub left: Vec<(String, Why)>,
}

/// The files are too large to be kept together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooMuch;

impl FilePlan {
    /// The same only as long as the same files would be written in the same way.
    pub fn stamp(&self) -> String {
        let mut sum = Sha256::new();
        let mut add = |bytes: &[u8]| {
            sum.update((bytes.len() as u64).to_le_bytes());
            sum.update(bytes);
        };
        for file in &self.files {
            add(file.name.as_bytes());
            let doubt = file.doubt.as_ref().map(Doubt::words);
            add(doubt.unwrap_or_default().as_bytes());
            for side in [&file.swap.before, &file.swap.after] {
                match side {
                    Some(content) => {
                        add(&content.bytes);
                        add(&[content.is_program.into()]);
                    }
                    None => add(b"no file"),
                }
            }
        }
        hex::encode(sum.finalize())
    }

    /// A moved file has two names. As long as the old one stays or needs a word, the new one may hold
    /// the only copy of what somebody wrote, so it does not go without one either. `from`: the names
    /// that a name had before.
    pub fn keep_moved(&mut self, from: &HashMap<String, Vec<String>>) {
        let left = self.left.iter().map(|(name, why)| (name.as_str(), *why));
        let left: HashMap<&str, Why> = left.collect();
        let doubts = self.files.iter().filter_map(|file| {
            let doubt = file.doubt.as_ref()?;
            Some((file.name.as_str(), doubt))
        });
        let doubts: HashMap<&str, &Doubt> = doubts.collect();
        let mut found = Vec::new();
        for (at, file) in self.files.iter().enumerate() {
            if file.what != What::Delete {
                continue;
            }
            let old = older_names(from, &file.name);
            if let Some(why) = old.iter().find_map(|name| left.get(name)) {
                found.push((at, Err(*why)));
            } else if file.doubt.is_none() {
                let doubt = old.iter().find_map(|name| doubts.get(name));
                found.extend(doubt.map(|doubt| (at, Ok((*doubt).clone()))));
            }
        }
        for (at, what) in found.into_iter().rev() {
            match what {
                Ok(doubt) => self.files[at].doubt = Some(doubt),
                Err(why) => self.left.push((self.files.remove(at).name, why)),
            }
        }
        self.left.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    }

    fn has_room(&self) -> bool {
        let size = |side: fn(&Swap) -> &Option<Content>| -> usize {
            let sides = self
                .files
                .iter()
                .filter_map(|file| side(&file.swap).as_ref());
            sides.map(|content| content.bytes.len()).sum()
        };
        size(|swap| &swap.before) <= MOST_OF_ALL && size(|swap| &swap.after) <= MOST_OF_ALL
    }
}

/// All names that a file had before this one, over as many moves as there were.
fn older_names<'a>(from: &'a HashMap<String, Vec<String>>, name: &'a str) -> Vec<&'a str> {
    let mut names = vec![name];
    let mut at = 0;
    while let Some(name) = names.get(at) {
        for old in from.get(*name).into_iter().flatten() {
            if !names.contains(&old.as_str()) {
                names.push(old);
            }
        }
        at += 1;
    }
    names.split_off(1)
}

/// Whether `path` lies in `folder`.
fn lies_in(path: &str, folder: &str) -> bool {
    let rest = path.strip_prefix(folder);
    rest.is_some_and(|rest| rest.starts_with('/'))
}

/// Looks at the files and gets their old texts. `archive`: where the archive of this name is.
pub async fn plan(
    root: &Path,
    candidates: Vec<Candidate>,
    archive: impl Fn(&str) -> Option<PathBuf>,
) -> Result<FilePlan, TooMuch> {
    let mut plan = FilePlan::default();
    let (folder, paths) = (root.to_path_buf(), names(&candidates));
    let now = tokio::task::spawn_blocking(move || {
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        look_at_all(&folder, &paths, MOST_OF_ALL as u64)
    });
    let now = now.await.unwrap_or_default();
    let changed_rights = changed_rights(&candidates, &archive).await;
    let mut open = Vec::new();
    let mut blocked = Vec::new();
    // Whether those of `open` could be started before Mirk changed that.
    let mut old_rights = HashMap::new();
    for (nr, (candidate, found)) in candidates.into_iter().zip(now).enumerate() {
        let (now, present) = match found {
            Found::No(Why::Link) => {
                blocked.push(candidate);
                continue;
            }
            Found::Nothing => (Now::Nothing, None),
            Found::No(why) => (Now::No(why), None),
            Found::File(content) => {
                let sum = sum_of(&content.bytes);
                let wanted = &candidate.wanted;
                // Mirk itself writes any file, and knows all of it.
                let is_known = [wanted.expected, wanted.target].contains(&Some(sum));
                let is_text = text_in(&content.bytes).is_some();
                match content.bytes.len() > MOST_OF_A_SIDE {
                    _ if is_known => (Now::Text(sum), Some(content)),
                    true => (Now::No(Why::TooLarge), None),
                    false if !is_text => (Now::No(Why::NoText), None),
                    false => (Now::Text(sum), Some(content)),
                }
            }
        };
        // Somebody may have changed it again since then.
        let is_still = |new: bool| present.as_ref().is_some_and(|now| now.is_program == new);
        let old_right = changed_rights.get(&nr).filter(|[_, new]| is_still(*new));
        let step = match judge(&candidate.wanted, now) {
            Step::Same if old_right.is_some() => Step::Do {
                what: What::Back,
                doubt: None,
            },
            step => step,
        };
        match step {
            Step::Same => {}
            Step::Left(why) => plan.left.push((candidate.name, why)),
            Step::Do { what, doubt } => {
                old_rights.extend(old_right.map(|[old, _]| (open.len(), *old)));
                open.push((candidate, present, what, doubt));
            }
        }
    }
    // A folder can lie where a file has to come back, or the other way round. That is no hindrance when
    // it goes with this.
    let goes = open
        .iter()
        .filter(|(_, _, what, doubt)| *what == What::Delete && doubt.is_none());
    let goes: Vec<String> = goes.map(|(file, ..)| file.path.clone()).collect();
    for candidate in blocked {
        let path = &candidate.path;
        let is_free = goes
            .iter()
            .any(|gone| lies_in(gone, path) || lies_in(path, gone));
        match is_free.then(|| judge(&candidate.wanted, Now::Nothing)) {
            Some(Step::Do { what, doubt }) => open.push((candidate, None, what, doubt)),
            _ => plan.left.push((candidate.name, Why::Link)),
        }
    }

    let of_source = open.iter().map(|(candidate, ..)| candidate);
    let mut saved = from_archives(of_source.clone(), archive).await;
    let mut committed = from_git(root, of_source).await;
    for (nr, (candidate, before, what, doubt)) in open.into_iter().enumerate() {
        let after = match &candidate.wanted.source {
            Source::Nothing => Ok(None),
            Source::Archive { .. } => saved.remove(&nr).map(Some).ok_or(Why::Expired),
            Source::Commit(_) => match (committed.remove(&nr), candidate.wanted.target) {
                (Some(Old::Nothing), None) => Ok(None),
                (Some(Old::File(content, true)), Some(_)) => {
                    Ok(Some(with_ends_of(content, &before)))
                }
                (Some(Old::File(content, false)), Some(_)) => Ok(Some(content)),
                _ => Err(Why::Unknown),
            },
        };
        let mut after = match after {
            Ok(after) => after,
            Err(why) => {
                plan.left.push((candidate.name, why));
                continue;
            }
        };
        if let (Some(after), Some(before)) = (&mut after, &before) {
            after.is_program = old_rights.get(&nr).copied().unwrap_or(before.is_program);
        }
        plan.files.push(Planned {
            name: candidate.name,
            what,
            doubt,
            swap: Swap {
                path: candidate.path,
                before,
                after,
            },
        });
    }
    plan.left.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    plan.has_room().then_some(plan).ok_or(TooMuch)
}

fn names(candidates: &[Candidate]) -> Vec<String> {
    let names = candidates.iter().map(|candidate| candidate.path.clone());
    names.collect()
}

/// Whether a file could be started before and after Mirk changed it, by the place of the candidate. Only
/// where that is not the same.
async fn changed_rights(
    candidates: &[Candidate],
    archive: impl Fn(&str) -> Option<PathBuf>,
) -> HashMap<usize, [bool; 2]> {
    let mut wanted = BTreeMap::<&str, Vec<(usize, u32)>>::new();
    // Windows does not know this.
    for (at, candidate) in candidates.iter().enumerate().filter(|_| cfg!(unix)) {
        match &candidate.wanted.source {
            Source::Archive { mark, nr } if candidate.is_by_mirk => {
                wanted.entry(mark).or_default().push((at, *nr));
            }
            _ => {}
        }
    }
    let wanted = wanted.into_iter();
    let wanted: Vec<_> = wanted
        .filter_map(|(mark, files)| Some((archive(mark)?, files)))
        .collect();
    let read = tokio::task::spawn_blocking(move || {
        let mut rights = HashMap::new();
        for (archive, files) in wanted {
            let mut archive = SavedBytes::open(&archive);
            let sides = files
                .into_iter()
                .filter_map(|(at, nr)| Some((at, archive.were_programs(nr)?)));
            rights.extend(sides.filter(|(_, [old, new])| old != new));
        }
        rights
    });
    read.await.unwrap_or_default()
}

/// The saved texts, by the place of the candidate. Only those that are what the row says.
async fn from_archives<'a>(
    candidates: impl Iterator<Item = &'a Candidate>,
    archive: impl Fn(&str) -> Option<PathBuf>,
) -> HashMap<usize, Content> {
    let mut wanted = BTreeMap::<&str, Vec<_>>::new();
    for (at, candidate) in candidates.enumerate() {
        if let Source::Archive { mark, nr } = &candidate.wanted.source {
            let files = wanted.entry(mark).or_default();
            files.push((at, *nr, candidate.wanted.target));
        }
    }
    let wanted = wanted.into_iter();
    let wanted: Vec<_> = wanted
        .filter_map(|(mark, files)| Some((archive(mark)?, files)))
        .collect();
    let read = tokio::task::spawn_blocking(move || {
        let mut texts = HashMap::new();
        for (archive, files) in wanted {
            let mut archive = SavedBytes::open(&archive);
            for (at, nr, sum) in files {
                let content = archive.read(nr, 0);
                let content = content.filter(|content| Some(sum_of(&content.bytes)) == sum);
                texts.extend(content.map(|content| (at, content)));
            }
        }
        texts
    });
    read.await.unwrap_or_default()
}

/// What a commit shows at a place.
enum Old {
    Nothing,
    /// Second: with other line ends it is the same file for git.
    File(Content, bool),
}

/// What the commits have, by the place of the candidate. Nothing for what git cannot tell, or has in
/// another form than the row says.
async fn from_git<'a>(
    root: &Path,
    candidates: impl Iterator<Item = &'a Candidate>,
) -> HashMap<usize, Old> {
    let mut wanted: BTreeMap<&str, Vec<(usize, &Candidate)>> = BTreeMap::new();
    for (at, candidate) in candidates.enumerate() {
        if let Source::Commit(commit) = &candidate.wanted.source {
            wanted.entry(commit).or_default().push((at, candidate));
        }
    }
    let mut old = HashMap::new();
    let mut ask = Vec::new();
    for (commit, files) in wanted {
        let paths: Vec<&str> = files.iter().map(|(_, file)| file.path.as_str()).collect();
        let Some(tree) = tree_of(root, commit, &paths).await else {
            continue;
        };
        for (at, file) in files {
            match (tree.get(&file.path), file.wanted.target) {
                (None, None) => {
                    old.insert(at, Old::Nothing);
                }
                (Some(blob), Some(sum)) if blob.is_file => ask.push((at, file, blob.clone(), sum)),
                _ => {}
            }
        }
    }
    let programs = if ask.len() > MANY { PROGRAMS } else { 1 };
    let parts = (0..programs).map(|part| {
        let of_part = ask.iter().skip(part).step_by(programs);
        let of_part = of_part.map(|(_, file, blob, _)| (blob.id.as_str(), file.path.as_str()));
        texts_of(root, of_part.collect())
    });
    let parts = futures_util::future::join_all(parts).await;
    let names = ask.iter().map(|(_, file, ..)| file.path.as_str());
    let has_free_ends = free_ends(root, names.collect()).await;
    for (part, texts) in parts.into_iter().enumerate() {
        let of_part = ask.iter().skip(part).step_by(programs);
        for ((at, file, blob, sum), (bytes, is_raw)) in of_part.zip(texts) {
            // A program of the repository that rewrites its files did not run, or the row is of
            // another text.
            if text_in(&bytes).is_some() && sum_of(&bytes) == *sum {
                let is_program = blob.is_program;
                // Git changes no file that has such ends in the repository itself.
                let is_dos_in_git = is_raw && memchr::memmem::find(&bytes, b"\r\n").is_some();
                let is_free = !is_dos_in_git && has_free_ends(&file.path);
                old.insert(*at, Old::File(Content { bytes, is_program }, is_free));
            }
        }
    }
    old
}

#[derive(Debug, Clone)]
struct Blob {
    id: String,
    /// Not a link, a folder or another repository.
    is_file: bool,
    is_program: bool,
}

/// What a commit has at these places. `None`: git does not know it.
async fn tree_of(root: &Path, commit: &str, paths: &[&str]) -> Option<HashMap<String, Blob>> {
    if !is_commit(commit) {
        return None;
    }
    let mut args = vec!["ls-tree", "-z", "--full-tree"];
    let length: usize = paths.iter().map(|path| path.len() + 3).sum();
    if length <= MOST_NAMES {
        args.extend([commit, "--"]);
        args.extend(paths);
    } else {
        args.extend(["-r", commit]);
    }
    let out = git(root, &args, Vec::new()).await?;
    let entries = out.split(|byte| *byte == 0).filter_map(|entry| {
        let entry = std::str::from_utf8(entry).ok()?;
        let (head, path) = entry.split_once('\t')?;
        let mut head = head.split(' ');
        let (mode, kind, id) = (head.next()?, head.next()?, head.next()?);
        let blob = Blob {
            id: id.to_string(),
            is_file: kind == "blob" && mode != "120000",
            is_program: mode == "100755",
        };
        Some((path.to_string(), blob))
    });
    Some(entries.collect())
}

/// Tells of a file whether git takes it for the same with other line ends, because it changes them on
/// the way in.
pub(crate) async fn free_ends(root: &Path, paths: Vec<&str>) -> impl Fn(&str) -> bool {
    let mut of_all = false;
    let mut of_file: HashMap<String, bool> = HashMap::new();
    if !paths.is_empty() {
        let setting = git(root, &["config", "--get", "core.autocrlf"], Vec::new()).await;
        let setting = String::from_utf8(setting.unwrap_or_default()).unwrap_or_default();
        let setting = setting.trim().to_ascii_lowercase();
        of_all = ["true", "input", "yes", "on", "1"].contains(&setting.as_str());
        let asked = paths.join("\0").into_bytes();
        let args = ["check-attr", "-z", "--stdin", "text", "eol"];
        let told = git(root, &args, asked).await.unwrap_or_default();
        let told = String::from_utf8_lossy(&told);
        let told: Vec<&str> = told.split('\0').collect();
        for part in told.chunks_exact(3) {
            let is_free = match (part[1], part[2]) {
                ("text", "unset") => false,
                ("text", "set" | "auto") | ("eol", "lf" | "crlf") => true,
                _ => continue,
            };
            // What is no text stays as it is, whatever its ends should be.
            let known = of_file.entry(part[0].to_string()).or_insert(is_free);
            *known &= is_free;
        }
    }
    move |path| of_file.get(path).copied().unwrap_or(of_all)
}

/// The files that git does not show, of those that were written: because of its rules, or because they
/// are new and lie beside `folder`, which is where it looks for new ones.
pub async fn not_shown(root: &Path, folder: &str, paths: &[String]) -> Vec<String> {
    if !root.join(".git").exists() {
        return Vec::new();
    }
    let all = paths.iter().map(String::as_str);
    let (behind, asked): (Vec<&str>, Vec<&str>) = all.partition(|path| is_behind_link(root, path));
    let (mut found, is_all) = not_shown_by_git(root, folder, &asked).await;
    // Git does not look behind a link, except for the usual kind on Windows. It says so by breaking off.
    let mut by_folder = BTreeMap::<&str, Vec<&str>>::new();
    for path in behind {
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        by_folder.entry(folder).or_default().push(path);
    }
    for paths in by_folder.into_values() {
        match not_shown_by_git(root, folder, &paths).await {
            (told, true) => found.extend(told),
            _ => found.extend(paths.into_iter().map(str::to_string)),
        }
    }
    if !is_all {
        // It ends at a file that lies in another repository within this one.
        let others = repositories_in(root).await;
        let is_in_other = |path: &&str| others.iter().any(|other| lies_in(path, other));
        let (theirs, asked): (Vec<&str>, Vec<&str>) = asked.into_iter().partition(is_in_other);
        if !theirs.is_empty() {
            found.extend(theirs.into_iter().map(str::to_string));
            found.extend(not_shown_by_git(root, folder, &asked).await.0);
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// The other repositories that git has as part of this one.
async fn repositories_in(root: &Path) -> Vec<String> {
    let all = git(root, &["ls-files", "--stage", "-z"], Vec::new()).await;
    let all = all.unwrap_or_default();
    let others = all.split(|byte| *byte == 0).filter_map(|entry| {
        let entry = entry.strip_prefix(b"160000 ")?;
        let (_, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
        Some(path.to_string())
    });
    others.collect()
}

/// Second: git looked at all of them.
async fn not_shown_by_git(root: &Path, folder: &str, paths: &[&str]) -> (Vec<String>, bool) {
    if paths.is_empty() {
        return (Vec::new(), true);
    }
    // It knows no literal names, and one that begins with a colon would be a command to it.
    let asked: String = paths.iter().map(|path| format!("./{path}\0")).collect();
    let ignored = ["--no-literal-pathspecs", "check-ignore", "-z", "--stdin"];
    let beside = paths.iter().filter(|path| !path.starts_with(folder));
    let beside: Vec<&str> = beside.copied().collect();
    let mut unknown = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
    unknown.extend(&beside);
    let fits = beside.iter().map(|path| path.len() + 3).sum::<usize>() <= MOST_NAMES;
    let unknown = async {
        match fits && !beside.is_empty() {
            true => git(root, &unknown, Vec::new()).await,
            false => None,
        }
    };
    let (ignored, unknown) = tokio::join!(said_by(root, &ignored, asked.into_bytes()), unknown);
    let (code, ignored) = ignored.unwrap_or_default();
    let found = [Some(ignored), unknown].into_iter().flatten();
    let found: Vec<String> = found
        .filter_map(|names| String::from_utf8(names).ok())
        .collect();
    let found = found.iter().flat_map(|names| names.split('\0'));
    let found = found
        .filter(|name| !name.is_empty())
        .map(|name| name.strip_prefix("./").unwrap_or(name).to_string());
    // 1: none of them is ignored.
    (found.collect(), matches!(code, Some(0 | 1)))
}

/// The files as git would write them into the folder, in the same order; fewer when git broke off.
/// Second: git has it in the same size, so it changes nothing in it.
async fn texts_of(root: &Path, files: Vec<(&str, &str)>) -> Vec<(Vec<u8>, bool)> {
    if files.is_empty() {
        return Vec::new();
    }
    // The size that git tells is that from before its filters. So a name that nobody has is asked for
    // after each file, and the answer to it marks the end.
    let mark = format!("mirk-{}", uuid::Uuid::new_v4().simple());
    let mut asked = String::new();
    for (id, path) in &files {
        asked.push_str(&format!("{id} {path}\n{mark} -\n"));
    }
    let args = ["cat-file", "--batch", "--filters"];
    let Some(out) = git(root, &args, asked.into_bytes()).await else {
        return Vec::new();
    };
    let end = format!("\n{mark} missing\n");
    let mut rest = out.as_slice();
    let mut texts = Vec::new();
    while let Some(at) = memchr::memmem::find(rest, end.as_bytes()) {
        let (file, next) = (&rest[..at], &rest[at + end.len()..]);
        let Some(head) = memchr::memchr(b'\n', file) else {
            break;
        };
        let size = std::str::from_utf8(&file[..head]).ok();
        let size = size.and_then(|head| head.rsplit(' ').next()?.parse().ok());
        let text = file[head + 1..].to_vec();
        let is_raw = size == Some(text.len());
        texts.push((text, is_raw));
        rest = next;
    }
    match texts.len() == files.len() {
        true => texts,
        false => Vec::new(),
    }
}

/// A text from git gets the line ends of the file that lies there, when those are all the same.
pub(crate) fn with_ends_of(old: Content, now: &Option<Content>) -> Content {
    let count = |bytes: &[u8]| {
        let ends = memchr::memchr_iter(b'\n', bytes);
        let dos = memchr::memmem::find_iter(bytes, b"\r\n");
        (ends.count(), dos.count())
    };
    let is_dos = match now.as_ref().map(|now| count(&now.bytes)) {
        Some((ends, 0)) if ends > 0 => false,
        Some((ends, dos)) if ends > 0 && ends == dos => true,
        _ => return old,
    };
    let Some(text) = text_in(&old.bytes) else {
        return old;
    };
    let text = text.replace("\r\n", "\n");
    let text = if is_dos {
        text.replace('\n', "\r\n")
    } else {
        text
    };
    Content {
        bytes: text.into_bytes(),
        ..old
    }
}

/// The commit that is checked out.
pub async fn head_of(root: &Path) -> Option<String> {
    let out = git(root, &["rev-parse", "--verify", "HEAD"], Vec::new()).await?;
    let commit = String::from_utf8(out).ok()?.trim().to_string();
    is_commit(&commit).then_some(commit)
}

/// Runs a git command that only reads. `None`: it failed or took too long.
async fn git(root: &Path, args: &[&str], stdin: Vec<u8>) -> Option<Vec<u8>> {
    let (code, out) = said_by(root, args, stdin).await?;
    (code == Some(0)).then_some(out)
}

/// How it ended, and what it said until then.
async fn said_by(root: &Path, args: &[&str], stdin: Vec<u8>) -> Option<(Option<i32>, Vec<u8>)> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false"])
        .args(["--no-optional-locks", "--literal-pathspecs"])
        .args(args)
        .current_dir(root)
        // Nothing is fetched from elsewhere for this.
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_no_window_tokio(&mut cmd);
    let run = async {
        let mut child = cmd.spawn().ok()?;
        let (mut input, mut output) = (child.stdin.take()?, child.stdout.take()?);
        let mut out = Vec::new();
        // It answers while it still reads.
        let write = async move {
            let written = input.write_all(&stdin).await;
            drop(input);
            written
        };
        let (_, read) = tokio::join!(write, output.read_to_end(&mut out));
        read.ok()?;
        Some((child.wait().await.ok()?.code(), out))
    };
    tokio::time::timeout(GIT_LIMIT, run).await.ok()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::arbiter_review_tests::Repo;
    use crate::saved_changes::write_swaps;
    use std::fs::File;

    fn head(repo: &Repo) -> String {
        let mut git = std::process::Command::new("git");
        git.args(["rev-parse", "HEAD"]).current_dir(&repo.0);
        let out = git.output().unwrap().stdout;
        String::from_utf8(out).unwrap().trim().to_string()
    }

    fn sum(text: &str) -> Option<i64> {
        Some(sum_of(text.as_bytes()))
    }

    /// An answer changed this file from `old` to `new`; the old text is at `source`.
    fn candidate(path: &str, old: Option<&str>, new: Option<&str>, source: Source) -> Candidate {
        Candidate {
            name: path.to_string(),
            path: path.to_string(),
            wanted: Wanted {
                target: old.and_then(sum),
                expected: new.and_then(sum),
                source,
                doubt: None,
            },
            is_by_mirk: false,
        }
    }

    async fn plan_in(repo: &Repo, files: Vec<Candidate>) -> FilePlan {
        plan(&repo.0, files, |_| None).await.unwrap()
    }

    fn texts(plan: &FilePlan) -> Vec<(&str, What, Option<&str>)> {
        let files = plan.files.iter().map(|file| {
            let after = file.swap.after.as_ref();
            let after = after.map(|content| std::str::from_utf8(&content.bytes).unwrap());
            (file.name.as_str(), file.what, after)
        });
        files.collect()
    }

    #[tokio::test]
    async fn old_texts_come_from_git_as_it_would_write_them() {
        let Some(repo) = Repo::new() else { return };
        repo.git(&["config", "core.autocrlf", "true"]);
        repo.write(".gitattributes", "*.sh text eol=lf\n");
        repo.write("run.sh", "echo 1\n");
        repo.write("a b [c].txt", "one\ntwo\n");
        repo.write("yeni şey.txt", "ş\nno end");
        repo.write("dos.txt", "one\n");
        repo.git(&["add", "-A"]);
        repo.git(&["update-index", "--chmod=+x", "run.sh"]);
        repo.old_commit("last.txt", "last\n");
        let base = head(&repo);
        for (path, text) in [
            ("run.sh", Some("echo 2\n")),
            ("a b [c].txt", Some("one\n")),
            ("yeni şey.txt", None),
            ("dos.txt", Some("one\r\ntwo\r\n")),
            ("new.txt", Some("new\n")),
            ("last.txt", Some("")),
        ] {
            match text {
                Some(text) => repo.write(path, text),
                None => std::fs::remove_file(repo.0.join(path)).unwrap(),
            }
        }
        let at = || Source::Commit(base.clone());
        let files = vec![
            candidate("run.sh", Some("echo 1\n"), Some("echo 2\n"), at()),
            candidate("a b [c].txt", Some("one\ntwo\n"), Some("one\n"), at()),
            candidate("yeni şey.txt", Some("ş\nno end\n"), None, at()),
            candidate("dos.txt", Some("one\n"), Some("one\ntwo\n"), at()),
            // Git shows that there was none.
            candidate("new.txt", None, Some("new\n"), at()),
            candidate("last.txt", Some("last\n"), Some(""), at()),
        ];
        let plan = plan_in(&repo, files).await;
        assert_eq!(plan.left, []);
        // Git's own form for this repository, and the line ends of what lies there.
        let expected = [
            ("run.sh", What::Back, Some("echo 1\n")),
            ("a b [c].txt", What::Back, Some("one\ntwo\n")),
            ("yeni şey.txt", What::New, Some("ş\r\nno end")),
            ("dos.txt", What::Back, Some("one\r\n")),
            ("new.txt", What::Delete, None),
            ("last.txt", What::Back, Some("last\r\n")),
        ];
        assert_eq!(texts(&plan), expected);
    }

    #[tokio::test]
    async fn line_ends_follow_the_file_only_where_git_changes_them() {
        let Some(repo) = Repo::new() else { return };
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.write(".gitattributes", "*.md text\n*.raw -text\n");
        for path in ["a.txt", "b.md", "c.raw"] {
            repo.write(path, "one\ntwo\n");
        }
        repo.old_commit("dos.txt", "one\r\ntwo\r\n");
        let base = head(&repo);
        for path in ["a.txt", "b.md", "c.raw"] {
            repo.write(path, "1\r\n");
        }
        repo.write("dos.txt", "1\n");
        let files = || {
            let names = ["a.txt", "b.md", "c.raw", "dos.txt"];
            let at = Source::Commit(base.clone());
            let files =
                names.map(|name| candidate(name, Some("one\ntwo\n"), Some("1\n"), at.clone()));
            files.to_vec()
        };
        let ends = |plan: &FilePlan| -> Vec<bool> {
            let files = texts(plan).into_iter();
            files
                .map(|(.., text)| text.unwrap().contains('\r'))
                .collect()
        };
        assert_eq!(
            ends(&plan_in(&repo, files()).await),
            [false, true, false, true]
        );
        // `dos.txt` has such ends in the repository itself, and git leaves them alone.
        repo.git(&["config", "core.autocrlf", "input"]);
        assert_eq!(
            ends(&plan_in(&repo, files()).await),
            [true, true, false, true]
        );
    }

    #[tokio::test]
    async fn a_file_comes_back_where_a_folder_goes_and_the_other_way_round() {
        let Some(repo) = Repo::new() else { return };
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.write("conf/a.txt", "a\n");
        repo.old_commit("deploy", "run\n");
        let base = head(&repo);
        for old in ["conf/a.txt", "deploy"] {
            std::fs::remove_file(repo.0.join(old)).unwrap();
        }
        let _ = std::fs::remove_dir(repo.0.join("conf"));
        repo.write("conf", "all\n");
        repo.write("deploy/run.sh", "run\n");
        let at = || Source::Commit(base.clone());
        let mut files = vec![
            candidate("conf", None, Some("all\n"), Source::Nothing),
            candidate("conf/a.txt", Some("a\n"), None, at()),
            candidate("deploy", Some("run\n"), None, at()),
            candidate("deploy/run.sh", None, Some("run\n"), Source::Nothing),
        ];
        let plan = plan_in(&repo, files.clone()).await;
        assert_eq!(plan.left, []);
        let what = plan.files.iter().map(|file| (&*file.name, file.what));
        let expected = [
            ("conf", What::Delete),
            ("deploy/run.sh", What::Delete),
            ("conf/a.txt", What::New),
            ("deploy", What::New),
        ];
        assert_eq!(what.collect::<Vec<_>>(), expected);
        let swaps: Vec<Swap> = plan.files.into_iter().map(|file| file.swap).collect();
        let since = std::time::SystemTime::UNIX_EPOCH;
        let done = crate::file_swap::swap(&repo.0, "test", &swaps, since);
        assert_eq!(done, [Ok(()); 4]);
        let text = |path: &str| std::fs::read_to_string(repo.0.join(path)).unwrap();
        assert_eq!([text("deploy"), text("conf/a.txt")], ["run\n", "a\n"]);

        // What needs a word does not make room.
        std::fs::remove_file(repo.0.join("deploy")).unwrap();
        repo.write("deploy/run.sh", "run\n");
        files[3].wanted.doubt = Some(Doubt::Unnamed);
        let plan = plan_in(&repo, files.split_off(2)).await;
        assert_eq!(plan.left, [("deploy".to_string(), Why::Link)]);
    }

    #[test]
    fn a_moved_file_stays_as_long_as_its_old_name_does() {
        let file = |name: &str, what: What, doubt: Option<Doubt>| Planned {
            name: name.to_string(),
            what,
            doubt,
            swap: Swap {
                path: name.to_string(),
                before: None,
                after: None,
            },
        };
        let mut plan = FilePlan {
            files: vec![
                file("a", What::New, Some(Doubt::Between)),
                file("c", What::Delete, None),
                file("new", What::Delete, None),
                file("y", What::Delete, None),
                file("z", What::New, None),
                file("z2", What::Delete, None),
            ],
            left: vec![("x".to_string(), Why::Expired)],
        };
        let from = [("b", "a"), ("c", "b"), ("b", "c"), ("y", "x"), ("z2", "z")];
        let mut names: HashMap<String, Vec<String>> = HashMap::new();
        for (new, old) in from {
            names.entry(new.into()).or_default().push(old.into());
        }
        plan.keep_moved(&names);
        let doubts = plan.files.iter().map(|file| (&*file.name, &file.doubt));
        let between = Some(Doubt::Between);
        let expected = [
            ("a", &between),
            ("c", &between),
            ("new", &None),
            ("z", &None),
            ("z2", &None),
        ];
        assert_eq!(doubts.collect::<Vec<_>>(), expected);
        let left = [("x", Why::Expired), ("y", Why::Expired)];
        assert_eq!(plan.left, left.map(|(name, why)| (name.to_string(), why)));
    }

    #[tokio::test]
    async fn files_that_git_leaves_out_are_told_from_those_that_did_not_change() {
        let Some(repo) = Repo::new() else { return };
        repo.write("app/same.txt", "same\n");
        repo.old_commit(".gitignore", ".env\n");
        repo.write("app/.env", "A=1\n");
        repo.write("docs/new file.md", "new\n");
        let names = [
            "app/.env",
            "app/same.txt",
            "app/gone.txt",
            "docs/new file.md",
        ];
        let names = names.map(str::to_string);
        let found = not_shown(&repo.0, "app/", &names).await;
        assert_eq!(found, ["app/.env", "docs/new file.md"]);
        assert!(not_shown(&repo.0, "", &names[1..3]).await.is_empty());
    }

    /// Git gives up at these, and says nothing about the files after them.
    #[tokio::test]
    async fn a_file_that_git_cannot_look_at_hides_no_other_one() {
        let Some(repo) = Repo::new() else { return };
        repo.write("same.txt", "same\n");
        repo.old_commit(".gitignore", ".env\nsecret/\n");
        let other = format!("160000,{},sub", "1".repeat(40));
        repo.git(&["update-index", "--add", "--cacheinfo", &other]);
        for path in ["a/.env", "sub/s.txt", "secret/k", "new.txt"] {
            repo.write(path, "x\n");
        }
        let names = ["a/.env", "sub/s.txt", "same.txt", "secret/k", "new.txt"];
        let names = names.map(str::to_string);
        let found = not_shown(&repo.0, "a/", &names).await;
        assert_eq!(found, ["a/.env", "new.txt", "secret/k", "sub/s.txt"]);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../secret", repo.0.join("a/link")).unwrap();
            let names = ["a/link/k", "a/.env", "same.txt"].map(str::to_string);
            let found = not_shown(&repo.0, "", &names).await;
            assert_eq!(found, ["a/.env", "a/link/k"]);
        }
    }

    /// Mirk made a program of one file and took it away from another. Only that goes back, and not what
    /// the person did since then.
    #[cfg(unix)]
    #[tokio::test]
    async fn who_may_start_a_file_goes_back_too() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("mirk-rx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let side = |text: &str, is_program| {
            Some(Content {
                is_program,
                ..Content::new(text)
            })
        };
        let swap = |path: &str, before, after| Swap {
            path: path.to_string(),
            before,
            after,
        };
        let swaps = [
            swap("only.sh", side("a\n", false), side("a\n", true)),
            swap("both.sh", side("old\n", true), side("new\n", false)),
            swap("text.sh", side("old\n", false), side("new\n", false)),
            swap("mine.sh", side("a\n", false), side("a\n", true)),
        ];
        let archive = folder.join("x.zip");
        write_swaps(&swaps, File::create(&archive).unwrap()).unwrap();
        let put = |path: &str, text: &str, mode| {
            let file = folder.join(path);
            std::fs::write(&file, text).unwrap();
            let rights = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(file, rights).unwrap();
        };
        put("only.sh", "a\n", 0o755);
        put("both.sh", "new\n", 0o644);
        // These two are what the person made of them.
        put("text.sh", "new\n", 0o755);
        put("mine.sh", "a\n", 0o644);
        let text = |side: &Option<Content>| {
            let side = side.as_ref().unwrap();
            String::from_utf8(side.bytes.clone()).unwrap()
        };
        let files = swaps.iter().zip(0..).map(|(swap, nr)| Candidate {
            is_by_mirk: true,
            ..candidate(
                &swap.path,
                Some(&text(&swap.before)),
                Some(&text(&swap.after)),
                Source::Archive {
                    mark: "x".to_string(),
                    nr,
                },
            )
        });
        let files: Vec<Candidate> = files.collect();
        let known = |_: &str| Some(archive.clone());
        let found = plan(&folder, files.clone(), known).await.unwrap();
        assert_eq!(found.left, []);
        let swaps: Vec<Swap> = found.files.iter().map(|file| file.swap.clone()).collect();
        let after = swaps.iter().map(|swap| {
            let after = swap.after.as_ref().unwrap();
            (&*swap.path, after.is_program)
        });
        let expected = [("only.sh", false), ("both.sh", true), ("text.sh", true)];
        assert_eq!(after.collect::<Vec<_>>(), expected);
        let since = std::time::SystemTime::UNIX_EPOCH;
        let done = crate::file_swap::swap(&folder, "test", &swaps, since);
        assert_eq!(done, [Ok(()); 3]);
        let mode = |path: &str| {
            let meta = std::fs::metadata(folder.join(path)).unwrap();
            meta.permissions().mode() & 0o777
        };
        assert_eq!([mode("only.sh"), mode("both.sh")], [0o644, 0o755]);

        // Of an answer nobody noted this, so the file keeps what it has.
        put("both.sh", "new\n", 0o644);
        let of_answer = Candidate {
            is_by_mirk: false,
            ..files[1].clone()
        };
        let found = plan(&folder, vec![of_answer], known).await.unwrap();
        assert!(!found.files[0].swap.after.as_ref().unwrap().is_program);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[tokio::test]
    async fn what_git_does_not_have_like_that_stays() {
        let Some(repo) = Repo::new() else { return };
        repo.write("image.png", "\0");
        repo.old_commit("a.txt", "one\n");
        let base = head(&repo);
        for path in ["a.txt", "gone.txt", "far.txt", "image.png"] {
            repo.write(path, "new\n");
        }
        let at = || Source::Commit(base.clone());
        let none = || Source::Commit("1".repeat(40));
        let files = vec![
            candidate("a.txt", Some("another\n"), Some("new\n"), at()),
            candidate("image.png", Some("one\n"), Some("new\n"), at()),
            // The row takes it for new, but the commit has it.
            candidate("a.txt", None, Some("new\n"), at()),
            candidate("gone.txt", Some("one\n"), Some("new\n"), at()),
            candidate("far.txt", Some("one\n"), Some("new\n"), none()),
            candidate(
                "far.txt",
                Some("one\n"),
                Some("new\n"),
                Source::Commit("--all".into()),
            ),
        ];
        let plan = plan_in(&repo, files).await;
        assert!(plan.files.is_empty(), "{:?}", plan.files);
        assert!(plan.left.iter().all(|(_, why)| *why == Why::Unknown));
        assert_eq!(plan.left.len(), 6);
    }

    #[tokio::test]
    async fn many_files_are_read_at_once() {
        let Some(repo) = Repo::new() else { return };
        let name = |nr: usize| format!("a folder with a longer name than others/file {nr}.txt");
        let count = MOST_NAMES / name(0).len() + 10;
        assert!(count > MANY);
        for nr in 0..count {
            repo.write(&name(nr), &format!("old {nr}\n"));
        }
        repo.old_commit("last.txt", "");
        let base = head(&repo);
        let mut files = Vec::new();
        for nr in 0..count {
            repo.write(&name(nr), "new\n");
            let old = format!("old {nr}\n");
            let source = Source::Commit(base.clone());
            files.push(candidate(&name(nr), Some(&old), Some("new\n"), source));
        }
        let plan = plan_in(&repo, files).await;
        assert_eq!((plan.files.len(), plan.left.len()), (count, 0));
        for (nr, file) in plan.files.iter().enumerate() {
            let old = Content::new(format!("old {nr}\n"));
            assert_eq!(file.swap.after, Some(old));
        }
    }

    #[tokio::test]
    async fn texts_come_from_an_archive_byte_for_byte() {
        let folder = std::env::temp_dir().join(format!("mirk-rf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let swap = |path: &str, before: &str| Swap {
            path: path.to_string(),
            before: Some(Content::new(before)),
            after: None,
        };
        let swaps = [swap("a.txt", "one\r\ntwo"), swap("b.txt", "b")];
        let archive = folder.join("x.zip");
        write_swaps(&swaps, File::create(&archive).unwrap()).unwrap();
        std::fs::write(folder.join("a.txt"), "now\n").unwrap();
        let from = |mark: &str, nr| Source::Archive {
            mark: mark.to_string(),
            nr,
        };
        let files = vec![
            candidate("a.txt", Some("one\ntwo\n"), Some("now\n"), from("x", 0)),
            candidate("b.txt", Some("another"), None, from("x", 1)),
            candidate("c.txt", Some("c"), None, from("x", 7)),
            candidate("d.txt", Some("d"), None, from("gone", 0)),
        ];
        let known = |mark: &str| (mark == "x").then(|| archive.clone());
        let found = plan(&folder, files.clone(), known).await.unwrap();
        // Not the line ends of what lies there now.
        let expected = [("a.txt", What::Back, Some("one\r\ntwo"))];
        assert_eq!(texts(&found), expected);
        let left = ["b.txt", "c.txt", "d.txt"].map(|name| (name.to_string(), Why::Expired));
        assert_eq!(found.left, left);

        // Another text there, and the plan is another one.
        let stamp = found.stamp();
        let again = plan(&folder, files.clone(), known).await.unwrap();
        assert_eq!(again.stamp(), stamp);
        std::fs::write(folder.join("a.txt"), "now\r\n").unwrap();
        let other = plan(&folder, files, known).await.unwrap();
        assert_ne!(other.stamp(), stamp);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
