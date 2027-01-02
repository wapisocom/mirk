//! Which files can go back to what they were before an answer. Only rules: nothing here reads or writes
//! a file.
//!
//! What is not known for certain is left alone, and what somebody else may have written goes back only
//! when the person says so.

use crate::file_changes::{FileKind, SavedFile};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One change of a file, by an answer or by Mirk itself.
#[derive(Debug, Clone, Copy)]
pub struct Link<'a> {
    pub file: &'a SavedFile,
    /// The commit from before the answer.
    pub base: Option<&'a str>,
    /// The archive with its texts, as long as it is there.
    pub mark: Option<&'a str>,
    /// A step of the answer says that it wrote this file, or Mirk did it.
    pub is_named: bool,
    /// A new file may have been there before, unseen by Mirk.
    pub may_be_older: bool,
}

/// Why a file stays as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The chat worked in another folder then.
    OtherFolder,
    /// A name that could lead somewhere else.
    Name,
    /// Another file has the same name in other capitals.
    Capitals,
    /// Only how its lines end, or its rights, were changed.
    LineEnds,
    NoText,
    TooLarge,
    /// It had changes from before the answer that Mirk did not see.
    Older,
    /// The saved text is gone.
    Expired,
    Unknown,
    /// Git leaves it out, so nobody saw what stood in it.
    Unseen,
    /// It is a link or a folder, or lies behind a link.
    Link,
    WriteProtected,
    InUse,
    /// A file that Git ignores lies where a new one should go.
    InTheWay,
    /// Another file of the same folder has this name with other capitals, and the disk knows only one.
    SameName,
    /// The person wants it not on the disk, as in a sparse checkout.
    Hidden,
    /// Only whether it may be started as a program changed, and the disk does not keep that.
    Rights,
    /// Somebody wrote it in the last moment.
    ChangedJustNow,
    Failed,
}

impl Why {
    pub fn words(self) -> &'static str {
        match self {
            Self::OtherFolder => "Was changed in another folder",
            Self::Name
            | Self::Capitals
            | Self::LineEnds
            | Self::Older
            | Self::Expired
            | Self::Unknown => "Mirk does not know the old version for certain",
            Self::NoText | Self::TooLarge => "Not a text file, or too large",
            Self::Unseen => "Git does not show this file",
            Self::Link => "Is a link or a folder, or lies behind a link",
            Self::WriteProtected | Self::InUse | Self::Failed => {
                "Is write-protected, or open in another program"
            }
            Self::InTheWay => "A file with this name is already there, and Git ignores it",
            Self::SameName => "Another file has the same name, only with other capitals",
            Self::Hidden => {
                "The sparse checkout of the project hides it. Delete it there with git rm --sparse"
            }
            Self::Rights => {
                "Only its right to run was changed. This disk does not keep that, so change it in the \
                 project with git update-index --chmod"
            }
            Self::ChangedJustNow => "Was changed just now",
        }
    }
}

/// Why a file goes back only when the person says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Doubt {
    /// An answer of another chat changed it too. With the name of the chat.
    OtherChat(String),
    /// Somebody changed it after the last answer, or between two of them.
    After,
    Between,
    /// It counts as new, but may be older.
    MaybeOlder,
    /// No step of the answer says that it wrote this file.
    Unnamed,
}

impl Doubt {
    pub fn words(&self) -> String {
        match self {
            Self::OtherChat(title) => format!("Also changed in \"{title}\""),
            Self::After => "Changed since then".to_string(),
            Self::Between => "Changed between the answers".to_string(),
            Self::MaybeOlder => "May be older than the answer".to_string(),
            Self::Unnamed => "Changed while the agent worked. It may be yours.".to_string(),
        }
    }
}

/// Where the old text is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// There was no such file.
    Nothing,
    Archive {
        mark: String,
        nr: u32,
    },
    /// In this commit, or, for a file that was not there, the commit has to show that.
    Commit(String),
}

/// What a file should become, as far as the saved changes tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// The sum of the old text. `None`: there was no such file.
    pub target: Option<i64>,
    /// The sum of what the last answer left.
    pub expected: Option<i64>,
    pub source: Source,
    pub doubt: Option<Doubt>,
}

/// What lies there now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Now {
    Nothing,
    Text(i64),
    No(Why),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// Its text becomes the old one.
    Back,
    /// It was deleted and comes back.
    New,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// It is as it was already.
    Same,
    Do {
        what: What,
        doubt: Option<Doubt>,
    },
    Left(Why),
}

fn is_silent(file: &SavedFile) -> bool {
    file.kind == FileKind::Changed
        && file.sums == [None, None]
        && (file.additions, file.deletions) == (Some(0), Some(0))
}

/// What the changes of one file, the oldest first, come to.
pub fn wanted(links: &[Link]) -> Result<Wanted, Why> {
    let links: Vec<&Link> = links.iter().filter(|link| !is_silent(link.file)).collect();
    let (Some(first), Some(last)) = (links.first(), links.last()) else {
        return Err(Why::LineEnds);
    };
    let has_no_text = |link: &&&Link| link.file.sums == [None, None];
    if let Some(link) = links.iter().find(has_no_text) {
        let was_not_kept = link.file.has_older;
        return Err(if was_not_kept {
            Why::Older
        } else {
            Why::NoText
        });
    }
    let target = first.file.sums[0];
    let source = match (first.file.is_exact, target, first.mark, first.base) {
        (false, ..) if first.file.has_older => return Err(Why::Older),
        (true, None, ..) => Source::Nothing,
        (true, _, Some(mark), _) => Source::Archive {
            mark: mark.to_string(),
            nr: first.file.nr,
        },
        (true, _, None, _) => return Err(Why::Expired),
        (false, .., Some(base)) => Source::Commit(base.to_string()),
        (false, ..) => return Err(Why::Unknown),
    };
    let has_gap = links.windows(2).any(|pair| {
        let next = pair[1].file;
        // With older changes in it, its text from before is not what the last answer left.
        pair[0].file.sums[1] != next.sums[0] || next.has_older && !next.is_exact
    });
    let doubt = if has_gap {
        Some(Doubt::Between)
    } else if target.is_none() && first.may_be_older {
        Some(Doubt::MaybeOlder)
    } else if links.iter().any(|link| !link.is_named) {
        Some(Doubt::Unnamed)
    } else {
        None
    };
    Ok(Wanted {
        target,
        expected: last.file.sums[1],
        source,
        doubt,
    })
}

/// What to do with the file as it is now.
pub fn judge(wanted: &Wanted, now: Now) -> Step {
    let now = match now {
        Now::No(why) => return Step::Left(why),
        Now::Nothing => None,
        Now::Text(sum) => Some(sum),
    };
    let what = match (now, wanted.target) {
        (now, target) if now == target => return Step::Same,
        (_, None) => What::Delete,
        (None, Some(_)) => What::New,
        (Some(_), Some(_)) => What::Back,
    };
    let is_untouched = now == wanted.expected;
    let doubt = match &wanted.doubt {
        Some(Doubt::OtherChat(title)) => Some(Doubt::OtherChat(title.clone())),
        _ if !is_untouched => Some(Doubt::After),
        doubt => doubt.clone(),
    };
    Step::Do { what, doubt }
}

/// Where a file lies in the repository: `folder` is how git names the folder that `path` begins in,
/// empty or `app/`. `None`: the name is not one that Mirk writes to.
pub fn inside(folder: &str, path: &str, on_windows: bool) -> Option<String> {
    if path.contains("[REDACTED") || path.chars().any(|c| c == '\u{fffd}' || c.is_control()) {
        return None;
    }
    let mut parts: Vec<&str> = folder.split('/').filter(|part| !part.is_empty()).collect();
    let mut rest = path;
    while let Some(above) = rest.strip_prefix("../") {
        parts.pop()?;
        rest = above;
    }
    for part in rest.split('/') {
        let is_bad = matches!(part, "" | "." | "..")
            || part.eq_ignore_ascii_case(".git")
            || part.contains('\\')
            || on_windows && !fits_windows(part);
        if is_bad {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

/// How a chat in this folder calls a file of the repository. The way back of [`inside`].
pub fn seen_from(folder: &str, path: &str) -> String {
    let mut rest = path;
    let mut above = folder.split('/').filter(|part| !part.is_empty()).peekable();
    while let Some(part) = above.peek() {
        let next = rest.strip_prefix(part);
        let Some(next) = next.and_then(|rest| rest.strip_prefix('/')) else {
            break;
        };
        rest = next;
        above.next();
    }
    "../".repeat(above.count()) + rest
}

/// Windows takes some names for a device, and cuts others.
fn fits_windows(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let is_numbered = |name: &str| {
        let rest = stem.strip_prefix(name);
        rest.is_some_and(|rest| rest.chars().count() == 1 && !rest.contains('0'))
            && !stem.ends_with(|c: char| c.is_ascii_alphabetic())
    };
    let is_device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || is_numbered("COM")
        || is_numbered("LPT");
    !is_device && !part.ends_with(['.', ' ']) && !part.contains(['<', '>', ':', '"', '|', '?', '*'])
}

/// The names that are equal without their capitals. On Windows and macOS they are one file, so that
/// deleting the one would delete the other.
pub fn equal_without_capitals<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut names: HashMap<String, Vec<&str>> = HashMap::new();
    for path in paths {
        names.entry(path.to_lowercase()).or_default().push(path);
    }
    let twins = names.into_values().filter(|names| names.len() > 1);
    twins.flatten().collect()
}

/// What Mirk wrote files for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aim {
    /// Before a message.
    #[default]
    Message,
    /// The files of an earlier version of the chat.
    Version,
    /// Before something that Mirk itself wrote.
    Undo,
    /// Work from the chat's copy comes into the project.
    Bring,
    /// The project as it is now comes into the chat's copy.
    Join,
}

/// What the project and the copy of a chat had in common last, and what Git alone would give the copy. Both
/// are commits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ground {
    /// What a side changed is what differs from this.
    pub base: String,
    /// Where a file of the copy is as in `floor` again although `base` has the person's own change, nobody
    /// meant to take that away: an agent that cleans up with `git reset --hard` does this.
    pub floor: String,
}

/// The [`Ground`] of a copy at some time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyThen {
    pub id: String,
    #[serde(flatten)]
    pub ground: Ground,
}

/// Stands at the note about files that Mirk wrote.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FilesNote {
    pub aim: Aim,
    /// How many were written, and how many of them were deleted.
    pub done: u32,
    pub deleted: u32,
    /// How many should have been. When Mirk takes back what it wrote, these are all of those files, so
    /// that the rest can still be taken back later.
    pub planned: u32,
    /// Mirk ended before it was through.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_broken: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_undone: bool,
    /// The message that it was for, and how that begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default)]
    pub title: String,
    /// When this changed what a copy and its project have in common: how that was before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyThen>,
    /// The first files that stayed although they were wanted, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left: Vec<(String, Why)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(kind: FileKind, before: i64, after: i64) -> SavedFile {
        let sum = |sum: i64| (sum != 0).then_some(sum);
        SavedFile {
            nr: 3,
            path: "a.txt".to_string(),
            kind,
            sums: [sum(before), sum(after)],
            is_exact: true,
            ..SavedFile::default()
        }
    }

    fn changed(before: i64, after: i64) -> SavedFile {
        file(FileKind::Changed, before, after)
    }

    fn link(file: &SavedFile) -> Link<'_> {
        Link {
            file,
            base: Some("abc"),
            mark: Some("m"),
            is_named: true,
            may_be_older: false,
        }
    }

    fn of(files: &[SavedFile]) -> Result<Wanted, Why> {
        wanted(&files.iter().map(link).collect::<Vec<_>>())
    }

    #[test]
    fn the_first_before_and_the_last_after_count() {
        let all = of(&[changed(1, 2), changed(2, 3), changed(3, 4)]).unwrap();
        assert_eq!(
            (all.target, all.expected, all.doubt),
            (Some(1), Some(4), None)
        );
        let mark = "m".to_string();
        assert_eq!(all.source, Source::Archive { mark, nr: 3 });

        let new = of(&[file(FileKind::New, 0, 2), changed(2, 3)]).unwrap();
        assert_eq!((new.target, new.source), (None, Source::Nothing));
        let gone = of(&[changed(1, 2), file(FileKind::Deleted, 2, 0)]).unwrap();
        assert_eq!((gone.target, gone.expected), (Some(1), None));
    }

    #[test]
    fn work_of_somebody_else_in_between_needs_a_word() {
        let gap = of(&[changed(1, 2), changed(9, 4)]).unwrap();
        assert_eq!(gap.doubt, Some(Doubt::Between));
        let older = SavedFile {
            has_older: true,
            is_exact: false,
            ..changed(2, 4)
        };
        assert_eq!(
            of(&[changed(1, 2), older]).unwrap().doubt,
            Some(Doubt::Between)
        );
    }

    #[test]
    fn a_file_that_no_step_names_needs_a_word() {
        let files = [changed(1, 2), changed(2, 3)];
        let mut links: Vec<_> = files.iter().map(link).collect();
        links[1].is_named = false;
        assert_eq!(wanted(&links).unwrap().doubt, Some(Doubt::Unnamed));
        let new = file(FileKind::New, 0, 2);
        let mut link = link(&new);
        link.may_be_older = true;
        assert_eq!(wanted(&[link]).unwrap().doubt, Some(Doubt::MaybeOlder));
    }

    #[test]
    fn a_text_that_was_not_kept_is_not_called_too_large() {
        let small = SavedFile {
            sums: [None, None],
            has_older: true,
            is_exact: false,
            ..changed(1, 2)
        };
        assert_eq!(of(&[small.clone(), changed(2, 3)]), Err(Why::Older));
        let large = SavedFile {
            has_older: false,
            ..small
        };
        assert_eq!(of(&[large]), Err(Why::NoText));
    }

    #[test]
    fn what_is_not_known_stays() {
        let not_exact = SavedFile {
            is_exact: false,
            ..changed(1, 2)
        };
        let mut links = [link(&not_exact)];
        let source = wanted(&links).unwrap().source;
        assert_eq!(source, Source::Commit("abc".to_string()));
        links[0].base = None;
        assert_eq!(wanted(&links), Err(Why::Unknown));

        let older = SavedFile {
            has_older: true,
            ..not_exact.clone()
        };
        assert_eq!(of(std::slice::from_ref(&older)), Err(Why::Older));
        // Byte for byte it is known all the same.
        let exact = SavedFile {
            is_exact: true,
            ..older
        };
        assert!(of(&[exact]).is_ok());

        let old = changed(1, 2);
        let mut links = [link(&old)];
        links[0].mark = None;
        assert_eq!(wanted(&links), Err(Why::Expired));
        assert_eq!(of(&[changed(1, 2), changed(0, 0)]), Err(Why::NoText));
    }

    #[test]
    fn other_line_ends_are_no_step_of_their_own() {
        let silent = SavedFile {
            additions: Some(0),
            deletions: Some(0),
            ..changed(0, 0)
        };
        assert_eq!(of(std::slice::from_ref(&silent)), Err(Why::LineEnds));
        let all = of(&[changed(1, 2), silent, changed(2, 3)]).unwrap();
        assert_eq!((all.target, all.doubt), (Some(1), None));
    }

    #[test]
    fn the_present_file_decides() {
        let all = of(&[changed(1, 2)]).unwrap();
        let go = |what, doubt| Step::Do { what, doubt };
        assert_eq!(judge(&all, Now::Text(2)), go(What::Back, None));
        assert_eq!(judge(&all, Now::Text(1)), Step::Same);
        assert_eq!(
            judge(&all, Now::Text(7)),
            go(What::Back, Some(Doubt::After))
        );
        assert_eq!(judge(&all, Now::Nothing), go(What::New, Some(Doubt::After)));
        assert_eq!(judge(&all, Now::No(Why::Link)), Step::Left(Why::Link));

        let new = of(&[file(FileKind::New, 0, 2)]).unwrap();
        assert_eq!(judge(&new, Now::Nothing), Step::Same);
        assert_eq!(judge(&new, Now::Text(2)), go(What::Delete, None));
        assert_eq!(
            judge(&new, Now::Text(5)),
            go(What::Delete, Some(Doubt::After))
        );
        let gone = of(&[file(FileKind::Deleted, 1, 0)]).unwrap();
        assert_eq!(judge(&gone, Now::Nothing), go(What::New, None));

        let other = Wanted {
            doubt: Some(Doubt::OtherChat("Cart".to_string())),
            ..all
        };
        let doubt = Some(Doubt::OtherChat("Cart".to_string()));
        assert_eq!(judge(&other, Now::Text(7)), go(What::Back, doubt));
    }

    #[test]
    fn no_name_leads_out_of_the_repository() {
        let on_windows = |path| inside("app/", path, true);
        assert_eq!(
            on_windows("src/[slug] ş.ts"),
            Some("app/src/[slug] ş.ts".into())
        );
        assert_eq!(on_windows("../docs/a.md"), Some("docs/a.md".into()));
        for (folder, path, name) in [
            ("", "a.txt", "a.txt"),
            ("app/", "app/src/a.ts", "src/a.ts"),
            ("app/", "apple/a.ts", "../apple/a.ts"),
            ("app/web/", "app/docs/a.md", "../docs/a.md"),
            ("app/web/", "a.md", "../../a.md"),
        ] {
            assert_eq!(seen_from(folder, path), name);
            assert_eq!(inside(folder, name, true).as_deref(), Some(path));
        }
        for bad in [
            "",
            "../../x",
            "a/../b",
            "./a",
            "a//b",
            "/etc/passwd",
            ".git/config",
            "src/.GIT/config",
            "a\\b",
            "C:/x",
            "a.txt:stream",
            "nul",
            "src/Com1.txt",
            "lpt9",
            "a.",
            "b ",
            "a\u{fffd}b",
            "k-[REDACTED].txt",
            "a\nb",
        ] {
            assert_eq!(on_windows(bad), None, "{bad:?}");
        }
        for fine in [
            "com.txt",
            "com10",
            "console.log",
            "lpt0",
            ".github/a.yml",
            ".gitignore",
        ] {
            assert!(on_windows(fine).is_some(), "{fine}");
        }
        assert_eq!(inside("", "nul", false), Some("nul".into()));
        assert_eq!(inside("", "a:b", false), Some("a:b".into()));
    }

    #[test]
    fn names_that_differ_only_in_capitals_are_found() {
        let names = ["src/Button.tsx", "src/button.tsx", "src/a.ts", "SRC/a.tsx"];
        let mut twins = equal_without_capitals(names.into_iter());
        twins.sort_unstable();
        assert_eq!(twins, ["src/Button.tsx", "src/button.tsx"]);
    }

    #[test]
    fn a_note_without_new_fields_is_still_read() {
        let old = r#"{"aim":"undo","done":2,"deleted":1,"planned":2}"#;
        let note: FilesNote = serde_json::from_str(old).unwrap();
        assert_eq!((note.aim, note.done, note.is_undone), (Aim::Undo, 2, false));
        let saved = serde_json::to_string(&note).unwrap();
        assert!(!saved.contains("is_undone") && !saved.contains("left"));
    }
}
