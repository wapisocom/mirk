//! Writes files of a project in place of others, but only where nobody else has changed anything: each
//! file is read again and compared byte for byte right before it is replaced.
//!
//! A file is never half written: the new one is made beside the old one and then takes its name.

use mirk_core::restore::Why;
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// So many files are read or written at the same time.
const WORKERS: usize = 8;
/// Another program often has a file open only for a moment, e.g. to search it for viruses.
const TRIES: u32 = 5;

/// What is in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content {
    pub bytes: Vec<u8>,
    /// It may be started as a program. Windows does not know this.
    pub is_program: bool,
}

impl Content {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            bytes: bytes.into(),
            is_program: false,
        }
    }
}

/// A file that is to be replaced, made or deleted. `None`: there is no such file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swap {
    /// From the folder that is given with it, with `/`. See [`mirk_core::restore::inside`].
    pub path: String,
    pub before: Option<Content>,
    pub after: Option<Content>,
}

impl Swap {
    pub fn back(self) -> Self {
        Self {
            before: self.after,
            after: self.before,
            ..self
        }
    }
}

/// What lies at a place now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Nothing,
    File(Content),
    No(Why),
}

fn place(root: &Path, path: &str) -> PathBuf {
    let mut place = root.to_path_buf();
    // Windows reads a long name only with its own separators.
    place.extend(path.split('/'));
    place
}

/// The file's own data, when only real folders lead to it. A link could lead out of the project.
fn meta_of(root: &Path, path: &str) -> Result<Option<Metadata>, Why> {
    let mut at = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        let meta = match fs::symlink_metadata(&at) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            // A file stands where the folder should be.
            Err(err) if err.kind() == ErrorKind::NotADirectory => return Err(Why::Link),
            Err(_) => return Err(Why::Failed),
        };
        match parts.peek() {
            // On Windows a junction counts as a link here too.
            Some(_) if !meta.is_dir() => return Err(Why::Link),
            Some(_) => {}
            None if !meta.is_file() => return Err(Why::Link),
            None => return Ok(Some(meta)),
        }
    }
    Ok(None)
}

#[cfg(unix)]
fn is_program(meta: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_program(_: &Metadata) -> bool {
    false
}

/// Whether one of the folders above the file is a link. Git does not look behind it.
pub fn is_behind_link(root: &Path, path: &str) -> bool {
    let folders = path.rsplit_once('/').map(|(folders, _)| folders.split('/'));
    let mut at = root.to_path_buf();
    folders.into_iter().flatten().any(|folder| {
        at.push(folder);
        fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_symlink())
    })
}

/// Reads a file that has at most `most` bytes, and that may be written.
pub fn look(root: &Path, path: &str, most: u64) -> Found {
    match meta_of(root, path) {
        Ok(Some(meta)) if meta.permissions().readonly() => Found::No(Why::WriteProtected),
        meta => read_with(root, path, most, meta),
    }
}

/// The same for a file that is only read.
pub fn read(root: &Path, path: &str, most: u64) -> Found {
    read_with(root, path, most, meta_of(root, path))
}

fn read_with(root: &Path, path: &str, most: u64, meta: Result<Option<Metadata>, Why>) -> Found {
    let meta = match meta {
        Ok(Some(meta)) => meta,
        Ok(None) => return Found::Nothing,
        Err(why) => return Found::No(why),
    };
    if meta.len() > most {
        return Found::No(Why::TooLarge);
    }
    match fs::read(place(root, path)) {
        Ok(bytes) => Found::File(Content {
            bytes,
            is_program: is_program(&meta),
        }),
        Err(err) if err.kind() == ErrorKind::NotFound => Found::Nothing,
        Err(_) => Found::No(Why::InUse),
    }
}

/// Does `work` for each of them, several at a time, and keeps the order.
pub(crate) fn for_all<T: Sync, R: Send + Sync>(
    items: &[T],
    work: impl Fn(usize, &T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Vec<OnceLock<R>> = items.iter().map(|_| OnceLock::new()).collect();
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(items.len()) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(at) else { return };
                let _ = results[at].set(work(at, item));
            });
        }
    });
    let results = results.into_iter().map(OnceLock::into_inner);
    results
        .map(|result| result.expect("every item had its turn"))
        .collect()
}

/// Reads all of them.
pub fn look_at_all(root: &Path, paths: &[&str], most: u64) -> Vec<Found> {
    for_all(paths, |_, path| look(root, path, most))
}

/// The file that is made before it takes the name of the old one. `id` tells one run from another.
fn temp_of(path: &str, id: &str, nr: usize) -> String {
    let folder = path.rfind('/').map_or("", |at| &path[..=at]);
    format!("{folder}.mirk-{id}-{nr}.tmp")
}

/// Files that a run left when Mirk ended in the middle of it.
pub fn remove_temps(root: &Path, id: &str, paths: &[&str]) {
    for (nr, path) in paths.iter().enumerate() {
        let temp = temp_of(path, id, nr);
        if matches!(meta_of(root, &temp), Ok(Some(_))) {
            let _ = fs::remove_file(place(root, &temp));
        }
    }
}

/// Puts `after` in the place of `before`, file by file. A file that is not as in `before` any more
/// stays. Folders that are empty after that go, if they are younger than `since` or a file has to take
/// their place.
pub fn swap(root: &Path, id: &str, swaps: &[Swap], since: SystemTime) -> Vec<Result<(), Why>> {
    let run = |nr: usize, swap: &Swap| swap_one(root, id, nr, swap);
    let is_deleted = |swap: &Swap| swap.after.is_none();
    // First what goes: a folder can lie where a file has to come back.
    let gone = for_all(swaps, |nr, swap| is_deleted(swap).then(|| run(nr, swap)));
    let emptied = swaps.iter().zip(&gone);
    let emptied = emptied.filter(|(_, done)| matches!(done, Some(Ok(()))));
    let made = swaps.iter().filter(|swap| !is_deleted(swap));
    let made: HashSet<&str> = made.map(|swap| swap.path.as_str()).collect();
    let emptied = emptied.map(|(swap, _)| swap.path.as_str());
    remove_empty_folders(root, emptied, |folder, created| {
        let mut above = std::iter::successors(Some(folder), |folder| {
            folder.rsplit_once('/').map(|(above, _)| above)
        });
        created >= since || above.any(|folder| made.contains(folder))
    });
    // Git never shows an empty folder, so nobody planned for one.
    for path in &made {
        let place = place(root, path);
        if matches!(meta_of(root, path), Err(Why::Link)) && has_only_folders(&place) {
            remove_folders(&place);
        }
    }
    let made = for_all(swaps, |nr, swap| (!is_deleted(swap)).then(|| run(nr, swap)));
    let all = gone.into_iter().zip(made);
    all.map(|(gone, made)| gone.or(made).unwrap_or(Err(Why::Failed)))
        .collect()
}

/// Whether this is a real folder without any file in it, also further down.
pub(crate) fn has_only_folders(at: &Path) -> bool {
    let is_folder = fs::symlink_metadata(at).is_ok_and(|meta| meta.is_dir());
    let entries = || fs::read_dir(at).map(Iterator::collect::<std::io::Result<Vec<_>>>);
    is_folder
        && matches!(entries(), Ok(Ok(entries)) if entries.iter().all(|entry| has_only_folders(&entry.path())))
}

/// Only empty ones go this way.
fn remove_folders(at: &Path) {
    for entry in fs::read_dir(at).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_folders(&entry.path());
        }
    }
    let _ = fs::remove_dir(at);
}

/// The file with the capitals that its name has on the disk: taking its place would change them.
fn as_it_is_spelled(file: PathBuf) -> PathBuf {
    if !cfg!(any(windows, target_os = "macos")) {
        return file;
    }
    let real = file.canonicalize().ok();
    let real = real.as_ref().and_then(|real| real.file_name()?.to_str());
    let name = file.file_name().and_then(|name| name.to_str());
    match (real, name) {
        (Some(real), Some(name)) if real.to_lowercase() == name.to_lowercase() => {
            file.with_file_name(real)
        }
        _ => file,
    }
}

fn swap_one(root: &Path, id: &str, nr: usize, swap: &Swap) -> Result<(), Why> {
    let file = place(root, &swap.path);
    let Some(after) = &swap.after else {
        let is_same = || is_as_before(root, swap);
        return is_same().and_then(|()| again(is_same, || fs::remove_file(&file)));
    };
    // Not through a link, not even to make a folder there.
    let old = meta_of(root, &swap.path)?;
    let file = match &old {
        Some(_) => as_it_is_spelled(file),
        None => file,
    };
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder).map_err(|_| Why::Failed)?;
    }
    let temp = place(root, &temp_of(&swap.path, id, nr));
    let written = write_new(&temp, after, old.as_ref())
        .map_err(|_| Why::Failed)
        // As late as possible. Nobody can hold the file between this and the next step.
        .and_then(|()| is_as_before(root, swap))
        .and_then(|()| again(|| is_as_before(root, swap), || fs::rename(&temp, &file)));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Whether the file is still what it was when everything was planned.
fn is_as_before(root: &Path, swap: &Swap) -> Result<(), Why> {
    let most = swap.before.as_ref().map_or(0, |old| old.bytes.len() as u64);
    match (look(root, &swap.path, most), &swap.before) {
        (Found::Nothing, None) => Ok(()),
        (Found::File(now), Some(before)) if now.bytes == before.bytes => Ok(()),
        (Found::No(Why::TooLarge), _) | (Found::Nothing | Found::File(_), _) => {
            Err(Why::ChangedJustNow)
        }
        (Found::No(why), _) => Err(why),
    }
}

/// `old`: the file whose place it takes, and whose rights.
fn write_new(temp: &Path, content: &Content, old: Option<&Metadata>) -> std::io::Result<()> {
    let _ = fs::remove_file(temp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options.open(temp)?;
    file.write_all(&content.bytes)?;
    give_rights(&file, content, old)?;
    sync(&file)
}

/// Waits until a file is on the disk. Not every disk can tell, such as a network folder on macOS, and
/// then what was written is there all the same.
pub fn sync(file: &File) -> std::io::Result<()> {
    file.sync_all().or_else(|err| match cannot_tell(&err) {
        true => Ok(()),
        false => Err(err),
    })
}

fn cannot_tell(err: &std::io::Error) -> bool {
    // ENOTTY and ENOTSUP there. Rust has no kind for them.
    let is_of_apple = cfg!(target_vendor = "apple") && matches!(err.raw_os_error(), Some(25 | 45));
    is_of_apple || matches!(err.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput)
}

#[cfg(unix)]
fn give_rights(file: &File, content: &Content, old: Option<&Metadata>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let own = file.metadata()?.permissions().mode();
    let mode = old.map_or(own, |old| old.permissions().mode());
    // Whoever may read it may also start it.
    let mode = match content.is_program {
        true => mode | (mode & 0o444) >> 2,
        false => mode & !0o111,
    };
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn give_rights(_: &File, _: &Content, _: Option<&Metadata>) -> std::io::Result<()> {
    Ok(())
}

/// `is_same` is asked before each further try: somebody can save the file while this waits.
fn again(
    is_same: impl Fn() -> Result<(), Why>,
    act: impl Fn() -> std::io::Result<()>,
) -> Result<(), Why> {
    for attempt in 0..TRIES {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(50) * attempt);
            match is_same() {
                Ok(()) => {}
                Err(Why::InUse) => continue,
                Err(why) => return Err(why),
            }
        }
        match act() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => return Err(Why::ChangedJustNow),
            Err(_) => {}
        }
    }
    Err(Why::InUse)
}

/// Git knows no empty folders. An older one may have been empty before too, so `goes` is asked for each,
/// with the time when it was made.
fn remove_empty_folders<'a>(
    root: &Path,
    files: impl Iterator<Item = &'a str>,
    goes: impl Fn(&str, SystemTime) -> bool,
) {
    let mut folders = BTreeSet::new();
    for file in files {
        let mut rest = file;
        while let Some((folder, _)) = rest.rsplit_once('/') {
            folders.insert(folder);
            rest = folder;
        }
    }
    // The inner ones have the longer names.
    for name in folders.into_iter().rev() {
        let folder = place(root, name);
        let Ok(meta) = fs::symlink_metadata(&folder) else {
            continue;
        };
        // Not every disk knows when a folder was made.
        let created = meta.created().unwrap_or(SystemTime::UNIX_EPOCH);
        if goes(name, created) {
            // Only an empty one goes this way.
            let _ = fs::remove_dir(&folder);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn only_a_disk_that_cannot_tell_is_believed_without_a_word() {
        for kind in [ErrorKind::Unsupported, ErrorKind::InvalidInput] {
            assert!(cannot_tell(&kind.into()));
        }
        for kind in [ErrorKind::StorageFull, ErrorKind::PermissionDenied] {
            assert!(!cannot_tell(&kind.into()));
        }
        let of_mac = std::io::Error::from_raw_os_error(45);
        assert_eq!(cannot_tell(&of_mac), cfg!(target_vendor = "apple"));
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let folder = std::env::temp_dir().join(format!("mirk-sw-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&folder).unwrap();
            Self(folder.canonicalize().unwrap())
        }

        fn write(&self, path: &str, text: &str) {
            let file = place(&self.0, path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(place(&self.0, path)).ok()
        }

        /// Everything that is in there, folders with a `/`.
        fn all(&self) -> Vec<String> {
            fn add(folder: &Path, name: &str, names: &mut Vec<String>) {
                for entry in fs::read_dir(folder).unwrap().flatten() {
                    let name = format!("{name}{}", entry.file_name().to_string_lossy());
                    if entry.file_type().unwrap().is_dir() {
                        names.push(format!("{name}/"));
                        add(&entry.path(), &format!("{name}/"), names);
                    } else {
                        names.push(name);
                    }
                }
            }
            let mut names = Vec::new();
            add(&self.0, "", &mut names);
            names.sort();
            names
        }

        fn swap(&self, swaps: &[Swap]) -> Vec<Result<(), Why>> {
            swap(&self.0, "test", swaps, SystemTime::UNIX_EPOCH)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn change(path: &str, before: Option<&str>, after: Option<&str>) -> Swap {
        Swap {
            path: path.to_string(),
            before: before.map(Content::new),
            after: after.map(Content::new),
        }
    }

    #[test]
    fn what_is_saved_between_two_tries_is_not_overwritten() {
        let run = |said: &[Result<(), Why>], works_at: usize| {
            let (looks, tries) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let next = |count: &AtomicUsize| count.fetch_add(1, Ordering::Relaxed);
            let done = again(
                || said[next(&looks)],
                || match next(&tries) == works_at {
                    true => Ok(()),
                    false => Err(ErrorKind::PermissionDenied.into()),
                },
            );
            (done, tries.into_inner())
        };
        assert_eq!(run(&[], 0), (Ok(()), 1));
        assert_eq!(run(&[Ok(())], 1), (Ok(()), 2));
        // Somebody reads it, which is no change.
        assert_eq!(run(&[Err(Why::InUse), Ok(())], 1), (Ok(()), 2));
        let changed = [Ok(()), Err(Why::ChangedJustNow)];
        assert_eq!(run(&changed, 9), (Err(Why::ChangedJustNow), 2));
        assert_eq!(run(&[Ok(()); 4], 9), (Err(Why::InUse), 5));
    }

    #[test]
    fn files_are_replaced_made_and_deleted() {
        let folder = Folder::new();
        folder.write("a.txt", "new\r\n");
        folder.write("src/deep/er/b.txt", "b");
        folder.write("src/stays.txt", "own");
        let swaps = [
            change("a.txt", Some("new\r\n"), Some("old\n")),
            change("src/deep/er/b.txt", Some("b"), None),
            change("other/ş x/c.txt", None, Some("c")),
        ];
        assert_eq!(folder.swap(&swaps), [Ok(()); 3]);
        let all = [
            "a.txt",
            "other/",
            "other/ş x/",
            "other/ş x/c.txt",
            "src/",
            "src/stays.txt",
        ];
        assert_eq!(folder.all(), all);
        assert_eq!(folder.read("a.txt").unwrap(), "old\n");
        assert_eq!(folder.swap(&swaps.map(Swap::back)), [Ok(()); 3]);
        assert_eq!(folder.read("a.txt").unwrap(), "new\r\n");
        assert_eq!(folder.read("src/deep/er/b.txt").unwrap(), "b");
    }

    #[test]
    fn what_somebody_wrote_meanwhile_stays() {
        let folder = Folder::new();
        folder.write("longer.txt", "planned and more");
        folder.write("other.txt", "another");
        folder.write("there.txt", "now it is there");
        folder.write("deleted.txt", "changed");
        let swaps = [
            change("longer.txt", Some("planned"), Some("old")),
            change("other.txt", Some("planned"), Some("old")),
            change("there.txt", None, Some("old")),
            change("gone.txt", Some("planned"), Some("old")),
            change("deleted.txt", Some("planned"), None),
        ];
        let before = folder.all();
        assert_eq!(folder.swap(&swaps), [Err(Why::ChangedJustNow); 5]);
        assert_eq!(folder.all(), before);
        assert_eq!(folder.read("other.txt").unwrap(), "another");
    }

    #[test]
    fn a_file_comes_back_where_a_new_folder_was() {
        let folder = Folder::new();
        folder.write("a/b.txt", "new");
        let swaps = [
            change("a", None, Some("old")),
            change("a/b.txt", Some("new"), None),
        ];
        assert_eq!(folder.swap(&swaps), [Ok(()); 2]);
        assert_eq!(folder.read("a").unwrap(), "old");
    }

    #[test]
    fn an_older_empty_folder_stays() {
        let folder = Folder::new();
        folder.write("old/new.txt", "new");
        std::thread::sleep(Duration::from_millis(30));
        let since = SystemTime::now();
        std::thread::sleep(Duration::from_millis(30));
        folder.write("old/young/new.txt", "new");
        let swaps = ["old/new.txt", "old/young/new.txt"];
        let swaps = swaps.map(|path| change(path, Some("new"), None));
        assert_eq!(swap(&folder.0, "test", &swaps, since), [Ok(()); 2]);
        assert_eq!(folder.all(), ["old/"]);
    }

    #[test]
    fn an_older_folder_goes_when_a_file_takes_its_place() {
        let folder = Folder::new();
        folder.write("util/deep/er.js", "old");
        folder.write("other/x.js", "old");
        let swaps = [
            change("other/x.js", Some("old"), None),
            change("util", None, Some("new")),
            change("util/deep/er.js", Some("old"), None),
        ];
        let later = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(swap(&folder.0, "test", &swaps, later), [Ok(()); 3]);
        assert_eq!(folder.all(), ["other/", "util"]);
    }

    #[test]
    fn an_empty_folder_below_does_not_stop_a_file() {
        let folder = Folder::new();
        folder.write("util/index.js", "old");
        fs::create_dir_all(folder.0.join("util/old/er")).unwrap();
        fs::create_dir_all(folder.0.join("empty/one")).unwrap();
        folder.write("full/one/a.txt", "own");
        let swaps = [
            change("util", None, Some("new")),
            change("util/index.js", Some("old"), None),
            change("empty", None, Some("new")),
            change("full", None, Some("new")),
        ];
        let done = [Ok(()), Ok(()), Ok(()), Err(Why::Link)];
        assert_eq!(folder.swap(&swaps), done);
        let all = ["empty", "full/", "full/one/", "full/one/a.txt", "util"];
        assert_eq!(folder.all(), all);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_name_keeps_its_capitals() {
        let folder = Folder::new();
        folder.write("src/button.tsx", "old");
        let swaps = [change("src/Button.tsx", Some("old"), Some("new"))];
        assert_eq!(folder.swap(&swaps), [Ok(())]);
        assert_eq!(folder.all(), ["src/", "src/button.tsx"]);
        assert_eq!(folder.read("src/button.tsx").unwrap(), "new");
    }

    #[test]
    fn a_protected_file_and_one_that_is_too_large_are_not_read() {
        let folder = Folder::new();
        folder.write("a.txt", "0123456789");
        assert_eq!(look(&folder.0, "a.txt", 9), Found::No(Why::TooLarge));
        assert!(matches!(look(&folder.0, "a.txt", 10), Found::File(_)));
        assert_eq!(look(&folder.0, "b/c.txt", 10), Found::Nothing);
        assert_eq!(look(&folder.0, "a.txt/c", 10), Found::No(Why::Link));
        let file = folder.0.join("a.txt");
        let free = fs::metadata(&file).unwrap().permissions();
        let mut kept = free.clone();
        kept.set_readonly(true);
        fs::set_permissions(&file, kept).unwrap();
        assert_eq!(look(&folder.0, "a.txt", 10), Found::No(Why::WriteProtected));
        assert!(matches!(read(&folder.0, "a.txt", 10), Found::File(_)));
        assert_eq!(read(&folder.0, "a.txt", 9), Found::No(Why::TooLarge));
        let swaps = [change("a.txt", Some("0123456789"), Some("old"))];
        assert_eq!(folder.swap(&swaps), [Err(Why::WriteProtected)]);
        assert_eq!(folder.all(), ["a.txt"]);
        fs::set_permissions(&file, free).unwrap();
    }

    #[cfg(windows)]
    pub(crate) fn link_folder(link: &Path, to: &Path) {
        // A junction: everybody may make one.
        let mut cmd = std::process::Command::new("cmd");
        // `mklink` does not take the long form of a name.
        let plain = |path: &Path| path.to_string_lossy().replace(r"\\?\", "");
        cmd.args(["/c", "mklink", "/J", &plain(link), &plain(to)]);
        assert!(cmd.output().unwrap().status.success());
    }

    #[cfg(unix)]
    pub(crate) fn link_folder(link: &Path, to: &Path) {
        std::os::unix::fs::symlink(to, link).unwrap();
    }

    #[test]
    fn no_link_is_followed() {
        let folder = Folder::new();
        let outside = Folder::new();
        outside.write("a.txt", "of somebody else");
        link_folder(&folder.0.join("link"), &outside.0);
        for path in ["link", "link/a.txt", "link/deep/new.txt"] {
            assert_eq!(look(&folder.0, path, 99), Found::No(Why::Link), "{path}");
        }
        let swaps = [
            change("link/a.txt", Some("of somebody else"), Some("old")),
            change("link/new.txt", None, Some("new")),
            change("link/deep/new.txt", None, Some("new")),
            change("link/a.txt", Some("of somebody else"), None),
        ];
        assert_eq!(folder.swap(&swaps), [Err(Why::Link); 4]);
        fs::write(outside.0.join(".mirk-test-0.tmp"), "").unwrap();
        remove_temps(&folder.0, "test", &["link/a.txt"]);
        assert_eq!(outside.all(), [".mirk-test-0.tmp", "a.txt"]);
        #[cfg(windows)]
        fs::remove_dir(folder.0.join("link")).unwrap();
    }

    #[test]
    fn what_a_crash_left_is_removed() {
        let folder = Folder::new();
        folder.write("src/.mirk-test-1.tmp", "half");
        folder.write("src/b.txt", "old");
        remove_temps(&folder.0, "test", &["a.txt", "src/b.txt", "gone/c.txt"]);
        assert_eq!(folder.all(), ["src/", "src/b.txt"]);
        // One that is still there does not stop the next run.
        folder.write("src/.mirk-test-0.tmp", "half");
        let swaps = [change("src/b.txt", Some("old"), Some("new"))];
        assert_eq!(folder.swap(&swaps), [Ok(())]);
        assert_eq!(folder.all(), ["src/", "src/b.txt"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_a_program_holds_stays_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = Folder::new();
        folder.write("a.txt", "new");
        folder.write("b.txt", "new");
        // Others may read it, and that is all.
        let held = ["a.txt", "b.txt"].map(|name| {
            let mut options = OpenOptions::new();
            options.read(true).share_mode(1);
            options.open(folder.0.join(name)).unwrap()
        });
        let swaps = [
            change("a.txt", Some("new"), Some("old")),
            change("b.txt", Some("new"), None),
        ];
        assert_eq!(folder.swap(&swaps), [Err(Why::InUse); 2]);
        drop(held);
        assert_eq!(folder.all(), ["a.txt", "b.txt"]);
        assert_eq!(folder.read("a.txt").unwrap(), "new");
    }

    #[cfg(windows)]
    #[test]
    fn long_names_are_written() {
        let folder = Folder::new();
        let path = format!("{}/a.txt", ["a folder with a long name"; 14].join("/"));
        assert_eq!(folder.swap(&[change(&path, None, Some("x"))]), [Ok(())]);
        assert_eq!(folder.read(&path).unwrap(), "x");
    }

    #[cfg(unix)]
    #[test]
    fn a_program_stays_one() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new();
        folder.write("run.sh", "new");
        let file = folder.0.join("run.sh");
        let mode = || fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
        let Found::File(before) = look(&folder.0, "run.sh", 9) else {
            panic!("it is there");
        };
        assert!(before.is_program);
        let after = Content {
            bytes: b"old".to_vec(),
            is_program: true,
        };
        let deleted = Swap {
            path: "run.sh".to_string(),
            before: Some(after.clone()),
            after: None,
        };
        let replaced = Swap {
            before: Some(before),
            after: Some(after),
            ..deleted.clone()
        };
        assert_eq!(folder.swap(&[replaced]), [Ok(())]);
        assert_eq!(mode(), 0o750);
        assert_eq!(folder.swap(std::slice::from_ref(&deleted)), [Ok(())]);
        assert_eq!(folder.swap(&[deleted.back()]), [Ok(())]);
        assert_eq!(mode() & 0o100, 0o100);
    }
}
