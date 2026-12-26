//! Validation of user supplied directories (`working_dir`, scan paths).

use mirk_bridge::is_path_hygienic;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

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
    let c = p.canonicalize()?;
    #[cfg(windows)]
    {
        if let Some(s) = c.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return Ok(PathBuf::from(format!(r"\\{rest}")));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let b = rest.as_bytes();
                if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
                    return Ok(PathBuf::from(rest));
                }
            }
        }
    }
    Ok(c)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Directories the daemon may be pointed at: the user's home, the daemon's working
/// directory and anything listed in `MIRK_ALLOWED_ROOTS` (platform path list).
/// Filesystem roots are never accepted as a root.
pub fn default_allowed_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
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
        .filter_map(|r| canonical(&r).ok())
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
        return Err(
            "Directory is outside the allowed roots (your home folder, the daemon's working directory or MIRK_ALLOWED_ROOTS)"
                .into(),
        );
    }
    if is_sensitive(&canon, home_dir().as_deref()) {
        return Err("Directory holds credentials and cannot be used".into());
    }
    Ok(canon)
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
    fn filesystem_root_is_never_an_allowed_root() {
        for r in default_allowed_roots() {
            assert!(r.parent().is_some(), "{r:?}");
        }
    }
}
