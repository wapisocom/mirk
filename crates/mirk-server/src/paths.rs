//! Validation of user supplied directories (`working_dir`, scan paths).

use mirk_bridge::path_norm::{plain_name, real_name};
use mirk_bridge::{is_path_hygienic, quote_shell_arg, ShellDialect};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

const MAX_PATH_LEN: usize = 4096;

/// Windows canonicalization returns extended-length paths. Convert stored disk and UNC
/// paths to their ordinary spelling before applying the same validation as a fresh path.
pub fn stored_dir_input(raw: &str) -> Cow<'_, str> {
    #[cfg(windows)]
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.strip_prefix(r"UNC\") {
            return Cow::Owned(format!(r"\\{unc}"));
        }
        let bytes = rest.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":\\" {
            return Cow::Borrowed(rest);
        }
    }
    Cow::Borrowed(raw)
}

/// `true` when any path segment (either separator style) is `..`.
pub fn has_parent_segment(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|seg| seg == "..")
}

/// Lexical checks that need no filesystem access (also valid for paths that live on
/// a remote bridge agent): bounded length, no control characters, no `..`, hygienic.
pub fn check_path_lexically(raw: &str) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("Path is empty".into());
    }
    if raw.len() > MAX_PATH_LEN {
        return Err("Path is too long".into());
    }
    if raw.chars().any(char::is_control) {
        return Err("Path contains control characters".into());
    }
    if has_parent_segment(raw) {
        return Err("Path must not contain `..` segments".into());
    }
    if !is_path_hygienic(raw) {
        return Err("Path failed the hygiene check".into());
    }
    Ok(())
}

/// `canonicalize` on Windows yields `\\?\C:\...` (verbatim) paths, which the hygiene check
/// deliberately refuses. Convert them back to the plain form so canonical paths can round-trip.
pub(crate) fn canonical(p: &Path) -> std::io::Result<PathBuf> {
    Ok(plain_name(p.canonicalize()?))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// The person's own folder, where the tools keep their files. On Windows `HOME` can name another one.
pub(crate) fn profile_dir() -> PathBuf {
    let dir = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    dir.map_or_else(|| PathBuf::from("."), PathBuf::from)
}

/// Where the copies of all projects lie. By the real name, as Git and the agents name them: the folder of
/// the person can be a link.
pub(crate) fn copies_in(home: &Path) -> PathBuf {
    real_name(&home.join("mirk-copies"))
}

/// Directories the daemon may be pointed at: the user's home, the daemon's working
/// directory and anything listed in `MIRK_ALLOWED_ROOTS` (platform path list). On Linux also
/// where the projects of a server usually lie.
/// Filesystem roots are never accepted as a root.
pub fn default_allowed_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "linux") {
        roots.extend(["/srv", "/var/www", "/opt"].map(PathBuf::from));
    }
    if let Some(h) = home_dir() {
        roots.push(h);
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Some(extra) = std::env::var_os("MIRK_ALLOWED_ROOTS") {
        roots.extend(std::env::split_paths(&extra));
    }
    roots
        .into_iter()
        // One that is not there yet counts from when it is.
        .filter_map(|r| canonical(&r).ok().or_else(|| r.is_absolute().then_some(r)))
        .filter(|r| r.parent().is_some())
        .collect()
}

/// Credential stores that must never be handed to a model or imported from.
fn is_sensitive(canon: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else {
        return false;
    };
    let Ok(home) = canonical(home) else {
        return false;
    };
    // the daemon's own per-folder workspaces live under ~/.mirk/workspaces
    if canon.starts_with(home.join(".mirk").join("workspaces")) {
        return false;
    }
    CREDENTIAL_DIRS
        .iter()
        .any(|sub| canon.starts_with(home.join(sub)))
}

const CREDENTIAL_DIRS: [&str; 8] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".mirk",
];

/// The same for a folder of another computer, whose real path and home folder are known.
pub(crate) fn holds_credentials(folder: &str, home: &str) -> bool {
    let inside = folder.strip_prefix(home.trim_end_matches('/'));
    let inside = inside.and_then(|rest| rest.strip_prefix('/'));
    let is_in = |rest: &str, dir: &str| {
        let below = rest.strip_prefix(dir);
        below.is_some_and(|below| below.is_empty() || below.starts_with('/'))
    };
    inside.is_some_and(|rest| CREDENTIAL_DIRS.iter().any(|dir| is_in(rest, dir)))
}

/// Validates a directory supplied by an API client: lexically clean, absolute, exists,
/// is a directory, and (after symlink resolution) lives under one of `roots` and outside
/// credential stores. Returns the canonical path.
pub fn validate_user_dir(raw: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    check_path_lexically(raw)?;
    let p = Path::new(raw.trim());
    if !p.is_absolute() {
        return Err("Path must be absolute".into());
    }
    let canon =
        canonical(p).map_err(|_| "Directory does not exist or is not accessible".to_string())?;
    if !canon.is_dir() {
        return Err("Path is not a directory".into());
    }
    if !roots.iter().any(|r| canon.starts_with(r)) {
        if cfg!(windows) {
            return Err("This folder is outside your home folder. In the Mirk window, open it with \"Choose a folder\", or drop it there".into());
        }
        let named = std::env::var("MIRK_ALLOWED_ROOTS").unwrap_or_default();
        let is_service = std::env::var_os("MIRK_SERVICE").is_some();
        return Err(how_to_allow(&canon, &named, is_service));
    }
    if is_sensitive(&canon, home_dir().as_deref()) {
        return Err("Directory holds credentials and cannot be used".into());
    }
    Ok(canon)
}

/// How a folder becomes one where Mirk may work. What was named before has to be named again.
fn how_to_allow(folder: &Path, named: &str, is_service: bool) -> String {
    let folder = folder.display().to_string();
    let all = match named.trim_matches(':') {
        "" => folder,
        named => format!("{named}:{folder}"),
    };
    let all = quote_shell_arg(&all, ShellDialect::Posix);
    let (first, command) = if is_service {
        ("run this on that computer", "mirk service install")
    } else {
        ("end Mirk and start it with this", "mirk")
    };
    format!("This folder is outside your home folder. To allow it, {first}: MIRK_ALLOWED_ROOTS={all} {command}")
}

/// Where Mirk may work on this computer: the usual places, and folders that the person chose in a
/// window of the system or dropped on the Mirk window. A request alone never adds a folder: a page
/// or a program could send it without the person.
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// The home folder, where every Mirk may work.
    home: Option<PathBuf>,
    fixed: Vec<PathBuf>,
    chosen: Arc<RwLock<Vec<PathBuf>>>,
    /// Remembers the chosen folders. Another Mirk process can add to it.
    file: Option<PathBuf>,
}

impl Places {
    /// The home folder, the folder of the copies, and what `MIRK_ALLOWED_ROOTS` names.
    pub fn usual() -> Self {
        Self::usual_for(&profile_dir())
    }

    fn usual_for(profile: &Path) -> Self {
        let mut fixed = default_allowed_roots();
        // It can be a link, and never to a whole drive.
        let copies = Some(copies_in(profile));
        fixed.extend(copies.filter(|folder| folder.parent().is_some()));
        Self {
            home: home_dir().and_then(|home| canonical(&home).ok()),
            fixed,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn kept_in(mut self, file: PathBuf) -> Self {
        self.file = Some(file);
        self.read_chosen();
        self
    }

    #[must_use]
    pub fn with(mut self, root: impl AsRef<Path>) -> Self {
        self.fixed.extend(canonical(root.as_ref()));
        self
    }

    /// [`validate_user_dir`] for these places.
    pub fn check(&self, raw: &str) -> Result<PathBuf, String> {
        let is_fine = validate_user_dir(raw, &self.roots());
        if is_fine.is_err() && self.read_chosen() {
            return validate_user_dir(raw, &self.roots());
        }
        is_fine
    }

    /// Whether a chat could work in this folder, which does not have to be there yet.
    pub(crate) fn holds(&self, folder: &Path) -> bool {
        self.roots().iter().any(|root| folder.starts_with(root))
    }

    /// Allows a folder that the person chose. Only for what a window of the system tells.
    pub fn choose(&self, folder: &Path) -> Result<PathBuf, String> {
        let raw = folder.to_string_lossy();
        self.read_chosen();
        // The other places are only those of this process, and only until it ends.
        let mut lasting = self.chosen();
        lasting.extend(self.home.clone());
        if let Ok(folder) = validate_user_dir(&raw, &lasting) {
            return Ok(folder);
        }
        let real = canonical(folder).map_err(|_| "This folder cannot be opened".to_string())?;
        if real.parent().is_none() {
            return Err("Choose a folder on the drive, not the whole drive".into());
        }
        let folder = validate_user_dir(&raw, std::slice::from_ref(&real))?;
        let mut chosen = self.chosen.write().unwrap_or_else(|e| e.into_inner());
        let mut next = chosen.clone();
        next.push(folder.clone());
        if let Some(file) = &self.file {
            write_list(file, &next).map_err(|err| format!("Mirk could not note this: {err}"))?;
        }
        *chosen = next;
        Ok(folder)
    }

    fn chosen(&self) -> Vec<PathBuf> {
        let chosen = self.chosen.read().unwrap_or_else(|e| e.into_inner());
        chosen.clone()
    }

    fn roots(&self) -> Vec<PathBuf> {
        let mut roots = self.fixed.clone();
        roots.extend(self.home.clone());
        roots.extend(self.chosen());
        roots
    }

    /// Whether the file has folders that were not known yet.
    fn read_chosen(&self) -> bool {
        let text = self.file.as_ref().map(std::fs::read_to_string);
        let Some(Ok(text)) = text else {
            return false;
        };
        let listed: Vec<PathBuf> = serde_json::from_str(&text).unwrap_or_default();
        let mut chosen = self.chosen.write().unwrap_or_else(|e| e.into_inner());
        let before = chosen.len();
        for folder in listed {
            if folder.is_absolute() && folder.parent().is_some() && !chosen.contains(&folder) {
                chosen.push(folder);
            }
        }
        chosen.len() > before
    }
}

fn write_list(file: &Path, folders: &[PathBuf]) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(folders)?;
    let new = file.with_extension("new");
    std::fs::write(&new, text)?;
    std::fs::rename(new, file)
}

/// Light check for a directory that is about to be *used* (e.g. as a chat turn's cwd):
/// lexically clean, absolute and an existing directory.
pub fn usable_existing_dir(raw: &str) -> Option<PathBuf> {
    check_path_lexically(raw).ok()?;
    let p = PathBuf::from(raw.trim());
    (p.is_absolute() && p.is_dir()).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("mirk-paths-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        canonical(&d).unwrap()
    }

    #[test]
    fn credentials_of_another_computer_are_left_alone() {
        assert!(holds_credentials("/home/u/.ssh", "/home/u"));
        assert!(holds_credentials("/home/u/.config/gcloud/x", "/home/u/"));
        assert!(!holds_credentials("/home/u/.sshuttle", "/home/u"));
        assert!(!holds_credentials("/home/u2/.ssh-notes", "/home/u"));
        assert!(!holds_credentials("/srv/app", "/home/u"));
    }

    #[test]
    fn a_folder_elsewhere_comes_with_the_command_that_allows_it() {
        let text = how_to_allow(Path::new("/data/web"), "", true);
        assert!(text.ends_with(": MIRK_ALLOWED_ROOTS='/data/web' mirk service install"));
        // What was allowed before stays allowed.
        let text = how_to_allow(Path::new("/data/my web"), "/a:/b:", false);
        assert!(text.ends_with(": MIRK_ALLOWED_ROOTS='/a:/b:/data/my web' mirk"));
    }

    #[test]
    fn parent_segments_are_rejected_in_raw_input() {
        assert!(has_parent_segment("/home/u/../../etc"));
        assert!(has_parent_segment("C:\\Users\\u\\..\\x"));
        assert!(!has_parent_segment("/home/u/..hidden/x"));
        assert!(check_path_lexically("/home/u/../../etc").is_err());
        assert!(check_path_lexically("").is_err());
        assert!(check_path_lexically("/a\0b").is_err());
    }

    #[test]
    fn only_directories_under_allowed_roots_are_accepted() {
        let root = tmp();
        let inside = root.join("proj");
        std::fs::create_dir_all(&inside).unwrap();
        let roots = vec![root.clone()];
        assert_eq!(
            validate_user_dir(inside.to_str().unwrap(), &roots).unwrap(),
            inside
        );
        // outside the root
        let other = tmp();
        assert!(validate_user_dir(other.to_str().unwrap(), &roots).is_err());
        // traversal
        let sneaky = format!("{}/proj/../../../etc", root.display());
        assert!(validate_user_dir(&sneaky, &roots).is_err());
        // not a directory / missing / relative
        std::fs::write(root.join("f.txt"), "x").unwrap();
        assert!(validate_user_dir(root.join("f.txt").to_str().unwrap(), &roots).is_err());
        assert!(validate_user_dir(root.join("missing").to_str().unwrap(), &roots).is_err());
        assert!(validate_user_dir("relative/dir", &roots).is_err());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_escape_the_allowed_roots() {
        let root = tmp();
        let outside = tmp();
        let link = root.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(validate_user_dir(link.to_str().unwrap(), std::slice::from_ref(&root)).is_err());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_chosen_folder_is_allowed_from_then_on() {
        let (home, elsewhere, data) = (tmp(), tmp(), tmp());
        std::fs::create_dir_all(elsewhere.join("app/src")).unwrap();
        let file = data.join("chosen-folders.json");
        let open = || Places {
            home: Some(home.clone()),
            ..Places::default().kept_in(file.clone())
        };
        let app = elsewhere.join("app");
        // This one was started in the folder, so it may work there anyway. Others may not.
        let (places, other_process) = (open().with(&app), open());
        assert_eq!(places.choose(&app).unwrap(), app);
        assert!(other_process.check(app.to_str().unwrap()).is_ok());
        std::fs::remove_file(&file).unwrap();

        let (places, other_process) = (open(), open());
        let app_text = app.to_str().unwrap();
        assert!(places.check(app_text).is_err());

        assert_eq!(places.choose(&app).unwrap(), app);
        assert_eq!(places.check(app_text).unwrap(), app);
        assert!(places.check(app.join("src").to_str().unwrap()).is_ok());
        assert!(places.check(elsewhere.to_str().unwrap()).is_err());
        assert_eq!(other_process.check(app_text).unwrap(), app);
        let after_restart = Places::default().kept_in(file.clone());
        assert_eq!(after_restart.check(app_text).unwrap(), app);

        // Again, or a folder that is allowed anyway: nothing to remember.
        let before = std::fs::read_to_string(&file).unwrap();
        places.choose(&app).unwrap();
        places.choose(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        // Not noted is not allowed, however often it is tried.
        let nowhere = open().kept_in(data.join("gone/list.json"));
        let other = elsewhere.join("other");
        std::fs::create_dir(&other).unwrap();
        assert!(nowhere.choose(&other).is_err() && nowhere.choose(&other).is_err());
        assert!(nowhere.check(other.to_str().unwrap()).is_err());
        for dir in [home, elsewhere, data] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn copies_may_lie_outside_the_home_folder() {
        let (home, profile) = (tmp(), tmp());
        let copies = copies_in(&profile);
        let places = Places {
            home: Some(home.clone()),
            fixed: vec![copies.clone()],
            ..Places::default()
        };
        assert!(places.holds(&copies.join("a1b2c3")));
        assert!(!places.holds(&profile.join("work")));
        // It was not there when Mirk started.
        let copy = copies.join("a1b2c3").join("shop");
        std::fs::create_dir_all(&copy).unwrap();
        assert_eq!(places.check(copy.to_str().unwrap()).unwrap(), copy);
        assert!(places.check(profile.to_str().unwrap()).is_err());
        assert!(Places::usual_for(&profile).fixed.contains(&copies));
        for dir in [home, profile] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_whole_drive_or_a_file_cannot_be_chosen() {
        let dir = tmp();
        let places = Places::default();
        let drive = dir.ancestors().last().unwrap();
        assert!(places.choose(drive).is_err());
        std::fs::write(dir.join("a.txt"), "").unwrap();
        assert!(places.choose(&dir.join("a.txt")).is_err());
        assert!(places.choose(&dir.join("missing")).is_err());
        // A damaged list does no harm.
        std::fs::write(dir.join("list.json"), "{").unwrap();
        assert!(Places::default()
            .kept_in(dir.join("list.json"))
            .roots()
            .is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn filesystem_root_is_never_an_allowed_root() {
        for r in default_allowed_roots() {
            assert!(r.parent().is_some(), "{r:?}");
        }
    }
}
