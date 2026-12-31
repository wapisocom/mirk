//! The files of a project, so that a message can name one. Git says which ones belong to it. A folder
//! without git is looked through, up to a limit.

use crate::agents::AgentError;
use crate::computers::GIT;
use crate::sdk_bin::{apply_no_window_tokio, kill_process_tree};
use crate::ssh::{self, quote, Sections};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

/// Beyond this only a part of a project is listed.
pub const MOST_FILES: usize = 50_000;
const MOST_THERE: usize = 20_000;
/// For a folder without git.
const MOST_FOUND: usize = 20_000;
const MOST_DEPTH: usize = 10;
const LOOK_LIMIT: Duration = Duration::from_secs(2);
const LIST_LIMIT: Duration = Duration::from_secs(15);
/// What changed is good to know, but a huge project must not wait for it.
const CHANGED_LIMIT: Duration = Duration::from_secs(3);
const THERE_LIMIT: Duration = Duration::from_secs(30);

/// Of one folder without git, so that one with thousands of pictures does not hide all the others.
const MOST_IN_FOLDER: usize = 2_000;

/// Folders that hold the work of others, or what a tool made.
const FOREIGN: [&str; 9] = [
    "node_modules",
    "target",
    "vendor",
    "venv",
    "__pycache__",
    "bower_components",
    "Library",
    "AppData",
    "$RECYCLE.BIN",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFiles {
    /// From the project folder on, with `/` on every system. `true`: new or changed since the last commit.
    pub files: Vec<(String, bool)>,
    /// There are more.
    pub is_cut: bool,
}

impl ProjectFiles {
    /// From what git says: the files it knows, each with a letter before it, and its status, which
    /// names them from the top of the repository on. `prefix` is the way from there to the project.
    fn of_git(known: &str, status: &str, prefix: &str, end: char, most: usize) -> Self {
        let (mut changed, mut new, mut gone) = (Vec::new(), Vec::new(), HashSet::new());
        for entry in status.split(end) {
            let Some((mark, path)) = entry.split_at_checked(3) else {
                continue;
            };
            let path = path.strip_prefix(prefix).unwrap_or_default();
            match mark.as_bytes() {
                _ if !is_name(path) => {}
                b"?? " if path.split('/').any(|part| FOREIGN.contains(&part)) => {}
                b"?? " => new.push(path),
                // Of two that do not fit together one is still there.
                b"UD " => changed.push(path),
                [_, b'D', b' '] | b"D  " => _ = gone.insert(path),
                [_, _, b' '] => changed.push(path),
                _ => {}
            }
        }
        // "S": left out of this checkout, so it is not on the disk.
        let known = known
            .split(end)
            .filter_map(|entry| match entry.split_at_checked(2) {
                Some(("S ", _)) | None => None,
                Some((_, path)) => (is_name(path) && !gone.contains(path)).then_some((path, false)),
            });

        // What was worked on goes first, so that the limit does not take it.
        let (first, rest) = new.split_at(new.len().min(most / 10));
        let with_sign = |paths: &[&'_ str]| -> Vec<_> {
            paths.iter().map(|path| (path.to_string(), true)).collect()
        };
        let (changed, first, rest) = (with_sign(&changed), with_sign(first), with_sign(rest));
        let known = known.map(|(path, sign)| (path.to_string(), sign));
        let mut files = BTreeMap::new();
        let mut is_cut = false;
        for (path, sign) in changed.into_iter().chain(first).chain(known).chain(rest) {
            if files.len() == most && !files.contains_key(&path) {
                is_cut = true;
                break;
            }
            files.entry(path).or_insert(sign);
        }
        Self {
            files: files.into_iter().collect(),
            is_cut,
        }
    }
}

/// A name that can stand in a message.
fn is_name(path: &str) -> bool {
    let is_odd = |c: char| c.is_control() || c == char::REPLACEMENT_CHARACTER || c == '"';
    !path.is_empty() && !path.contains(is_odd)
}

/// What git is asked: the files it knows, also those of its submodules, what is new or changed, and
/// where in the repository the project is. Asking `ls-files` for what changed takes eight times as long
/// as `status`.
const KNOWN: &str = "ls-files -z -t -c --recurse-submodules";
const KNOWN_PLAIN: &str = "ls-files -z -t -c";
const STATUS: &str = "status --porcelain -z -uall --no-renames --ignore-submodules=all -- .";
const PREFIX: &str = "rev-parse --show-prefix";

/// The files of a folder on this computer.
pub async fn here(dir: &Path) -> ProjectFiles {
    let (known, status, prefix) = tokio::join!(
        git(dir, KNOWN, LIST_LIMIT),
        git(dir, STATUS, CHANGED_LIMIT),
        git(dir, PREFIX, CHANGED_LIMIT),
    );
    if let Some(prefix) = prefix {
        let known = match known {
            Some(known) => known,
            // An old git, or a submodule that is not as it should be.
            None => git(dir, KNOWN_PLAIN, LIST_LIMIT).await.unwrap_or_default(),
        };
        let status = status.unwrap_or_default();
        let found = ProjectFiles::of_git(&known, &status, prefix.trim_end(), '\0', MOST_FILES);
        if !found.files.is_empty() {
            return found;
        }
        // Nothing is in there yet, or git ignores this folder.
    }
    let dir = dir.to_path_buf();
    let found = tokio::task::spawn_blocking(move || look_through(&dir)).await;
    found.unwrap_or_default()
}

async fn git(dir: &Path, args: &str, limit: Duration) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "--no-optional-locks"])
        .args(args.split(' '))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_no_window_tokio(&mut cmd);
    let child = cmd.stdout(Stdio::piped()).spawn().ok()?;
    let id = child.id();
    let mut run = std::pin::pin!(child.wait_with_output());
    let Ok(out) = tokio::time::timeout(limit, &mut run).await else {
        // On Windows the git in the search path only starts the real one, which would go on.
        if let Some(id) = id {
            let _ = tokio::task::spawn_blocking(move || kill_process_tree(id)).await;
        }
        return None;
    };
    let out = out.ok().filter(|out| out.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The nearest folders first, so that the limit takes what is far down.
fn look_through(dir: &Path) -> ProjectFiles {
    let ends = Instant::now() + LOOK_LIMIT;
    let mut found = ProjectFiles::default();
    let mut folders = VecDeque::from([(dir.to_path_buf(), String::new(), 0)]);
    while let Some((folder, name, depth)) = folders.pop_front() {
        let entries = std::fs::read_dir(&folder).into_iter().flatten().flatten();
        let mut from_here = 0;
        for entry in entries {
            if found.files.len() == MOST_FOUND || Instant::now() > ends {
                found.is_cut = true;
                return found;
            }
            let Ok(own) = entry.file_name().into_string() else {
                continue;
            };
            // A link can lead out of the project or in a circle.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = format!("{name}{own}");
            if own.starts_with('.') || !is_name(&path) {
                continue;
            }
            if kind.is_file() {
                // The folders in it can come after all of the files.
                if from_here == MOST_IN_FOLDER {
                    found.is_cut = true;
                    continue;
                }
                from_here += 1;
                found.files.push((path, false));
            } else if kind.is_dir() && !FOREIGN.contains(&own.as_str()) {
                if depth < MOST_DEPTH {
                    folders.push_back((entry.path(), format!("{path}/"), depth + 1));
                } else {
                    found.is_cut = true;
                }
            }
        }
    }
    found
}

/// The files of a folder on another computer.
pub async fn there(host: &str, folder: &str) -> Result<ProjectFiles, AgentError> {
    let sections = Sections::new();
    let run = ssh::ask(host, script(&sections, folder), THERE_LIMIT).await?;
    if run.code == Some(ssh::NO_FOLDER) {
        return Err(AgentError::Failed(format!(
            "The project folder does not exist on {host}: {folder}"
        )));
    }
    let mut parts = sections.read(&run.stdout);
    let mut text = |name| parts.remove(name).map_or(String::new(), |(_, text)| text);
    let (known, status, prefix) = (text("known"), text("status"), text("prefix"));
    let found = ProjectFiles::of_git(&known, &status, prefix.trim_end(), '\n', MOST_THERE);
    if !found.files.is_empty() {
        return Ok(found);
    }
    let looked = text("looked");
    let mut found = ProjectFiles::of_git(&looked, "", "", '\n', MOST_THERE);
    found.is_cut |= looked.lines().any(|line| line == CUT);
    Ok(found)
}

/// Stands on a line of its own when files are missing.
const CUT: &str = "C";

fn script(sections: &Sections, folder: &str) -> String {
    let foreign = FOREIGN.map(|name| format!("-o -name {} ", quote(name)));
    // Names stand on lines of their own. One with a line break in it gets a sign that no name may have.
    // What is ended in the middle of a name gets an end that no name has either.
    format!(
        "{functions}\n\
         cd -- {folder} || return {gone}\n\
         has() {{ [ -n \"$(\"$@\" 2>/dev/null | head -n 1)\" ]; }}\n\
         lines() {{ LC_ALL=C tr '\\0\\n' '\\n\\001' | LC_ALL=C sed '/^S /d; /\\/\\/cut$/d' | head -n {limit}; }}\n\
         known() {{ {{ {GIT} {KNOWN} || {GIT} {KNOWN_PLAIN}; }} 2>/dev/null | lines; }}\n\
         status() {{ {{ limited 5 {GIT} {STATUS} || printf '//cut\\0'; }} | lines; }}\n\
         files() {{ limited 8 find . -maxdepth \"$1\" \\( -name '.?*' {foreign}\\) -prune \
         -o -type f -print 2>/dev/null || echo //cut; }}\n\
         looked() {{ {{ files 3; files {MOST_DEPTH}; }} | LC_ALL=C awk '/\\/\\/cut$/ {{ cut = 1; next }} \
         !known[$0]++ {{ folder = $0; sub(\"[^/]*$\", \"\", folder); \
         if (n[folder]++ < {MOST_IN_FOLDER}) print \"H \" substr($0, 3); else cut = 1 }} \
         END {{ if (cut) print \"{CUT}\" }}' | head -n {limit}; }}\n\
         if has {GIT} ls-files -c || has limited 5 {GIT} ls-files -o --exclude-standard; then\n\
         part known known\n\
         part status status\n\
         part prefix {GIT} {PREFIX}\n\
         else part looked looked; fi",
        functions = sections.functions(),
        folder = quote(folder),
        gone = ssh::NO_FOLDER,
        limit = MOST_THERE + 1,
        foreign = foreign.concat(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(found: &ProjectFiles) -> Vec<&str> {
        found.files.iter().map(|(path, _)| path.as_str()).collect()
    }

    fn temp() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mirk-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_lists_of_git_become_one() {
        let known =
            "H src/a.rs\0H src/b.rs\0H gone.rs\0M ours.rs\0H src/b.rs\0S far.rs\0H odd\"name\0";
        let status = " D app/gone.rs\0 M app/src/b.rs\0UD app/ours.rs\0\
                      ?? app/new file.md\0?? app/node_modules/x.js\0 M other/x.rs\0";
        let found = ProjectFiles::of_git(known, status, "app/", '\0', 10);
        let expected = [
            ("new file.md", true),
            ("ours.rs", true),
            ("src/a.rs", false),
            ("src/b.rs", true),
        ];
        assert_eq!(found.files, expected.map(|(path, new)| (path.into(), new)));
        assert!(!found.is_cut);
        // What was worked on is not what a limit takes.
        let few = ProjectFiles::of_git(known, status, "app/", '\0', 2);
        assert!(few.is_cut);
        assert_eq!(names(&few), ["ours.rs", "src/b.rs"]);
    }

    #[test]
    fn a_folder_without_git_is_looked_through() {
        let dir = temp();
        for folder in ["src/deep", "node_modules/x", ".hidden"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        for file in [
            "top.txt",
            "src/deep/a.rs",
            "node_modules/x/index.js",
            ".hidden/b",
            ".env",
        ] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let found = look_through(&dir);
        assert_eq!(names(&found), ["top.txt", "src/deep/a.rs"]);
        assert!(!found.is_cut);

        // Thousands of pictures do not hide the folder beside them.
        for i in 0..=MOST_IN_FOLDER {
            std::fs::write(dir.join(format!("a-{i}.jpg")), "").unwrap();
        }
        let found = look_through(&dir);
        assert_eq!(found.files.len(), MOST_IN_FOLDER + 1);
        assert_eq!(names(&found).last(), Some(&"src/deep/a.rs"));
        assert!(found.is_cut);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn git_says_what_belongs_to_the_project() {
        let dir = temp();
        let git = |args: &[&str]| {
            let run = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&dir)
                .output();
            assert!(run.unwrap().status.success(), "{args:?}");
        };
        std::fs::create_dir_all(dir.join("app/src")).unwrap();
        for file in [
            "app/src/kept.rs",
            "app/changed.rs",
            "app/gone.rs",
            "beside.rs",
        ] {
            std::fs::write(dir.join(file), "1").unwrap();
        }
        std::fs::write(dir.join(".gitignore"), "*.log\nout/\n").unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "1"]);
        std::fs::write(dir.join("app/changed.rs"), "other").unwrap();
        std::fs::write(dir.join("app/new.rs"), "").unwrap();
        std::fs::write(dir.join("app/noise.log"), "").unwrap();
        std::fs::remove_file(dir.join("app/gone.rs")).unwrap();
        std::fs::write(dir.join("app/staged.rs"), "").unwrap();
        git(&["add", "app/staged.rs"]);
        std::fs::write(dir.join("beside.rs"), "other").unwrap();
        std::fs::create_dir_all(dir.join("out")).unwrap();
        std::fs::write(dir.join("out/made.txt"), "").unwrap();

        // The project can be a folder within a repository.
        let found = here(&dir.join("app")).await;
        let expected = [
            ("changed.rs", true),
            ("new.rs", true),
            ("src/kept.rs", false),
            ("staged.rs", true),
        ];
        assert_eq!(found.files, expected.map(|(path, new)| (path.into(), new)));
        // What git ignores as a whole can be a project too.
        assert_eq!(names(&here(&dir.join("out")).await), ["made.txt"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
