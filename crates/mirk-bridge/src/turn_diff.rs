//! What a turn changed, file by file. The page shows the first lines of it; the Judge has to see
//! all of it.

use crate::session_importer::redact_sensitive_text;
use serde::{Deserialize, Serialize};

/// Lines the page gets of one call.
const SHOWN_LINES: usize = 36;
/// Lines the page gets of a whole turn.
const SHOWN_LINES_OF_TURN: usize = 180;
const MAX_FILES_NAMED: usize = 6;
/// Kept of one file and of all files. A change beyond that is no longer reviewed line by line.
const MAX_FILE_CHARS: usize = 200_000;
const MAX_CHARS: usize = 600_000;
/// Given to the Judge, shared between the files.
const JUDGE_CHARS: usize = 60_000;
const MAX_LINE_CHARS: usize = 2_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RealGitDiff {
    pub file_path: String,
    pub additions: usize,
    pub deletions: usize,
    /// The first lines, for the page.
    pub lines: Vec<String>,
    /// Everything, for the Judge.
    #[serde(skip)]
    pub files: Vec<FileChange>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileChange {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
    /// Changed lines with their surroundings, without secrets.
    pub text: String,
    /// Holds all uncommitted changes of the file, so a later one of the same file takes its place.
    pub is_whole: bool,
}

impl FileChange {
    pub(crate) fn new(path: &str, is_whole: bool) -> Self {
        Self {
            path: redact_sensitive_text(path),
            is_whole,
            ..Default::default()
        }
    }

    pub(crate) fn push(&mut self, line: &str) {
        match line.as_bytes().first() {
            Some(b'+') => self.additions += 1,
            Some(b'-') => self.deletions += 1,
            _ => {}
        }
        if self.text.len() < MAX_FILE_CHARS {
            let short: String = line.chars().take(MAX_LINE_CHARS).collect();
            self.text.push_str(&redact_sensitive_text(&short));
            self.text.push('\n');
        }
    }
}

impl RealGitDiff {
    /// `None`: nothing was changed.
    pub(crate) fn of(files: Vec<FileChange>) -> Option<Self> {
        Self::with_lines(files, SHOWN_LINES)
    }

    fn with_lines(mut files: Vec<FileChange>, most: usize) -> Option<Self> {
        let additions = files.iter().map(|file| file.additions).sum();
        let deletions = files.iter().map(|file| file.deletions).sum();
        if additions == 0 && deletions == 0 {
            return None;
        }
        let mut paths: Vec<&str> = Vec::new();
        for file in &files {
            if !paths.contains(&file.path.as_str()) {
                paths.push(&file.path);
            }
        }
        let mut file_path = paths[..paths.len().min(MAX_FILES_NAMED)].join(", ");
        if paths.len() > MAX_FILES_NAMED {
            file_path = format!("{file_path} (+{} more)", paths.len() - MAX_FILES_NAMED);
        }
        let is_one = paths.len() == 1;
        let lines = files.iter().flat_map(|file| {
            let name = (!is_one).then(|| format!("@@ {} @@", file.path));
            name.into_iter()
                .chain(file.text.lines().map(str::to_string))
        });
        let lines = lines.take(most).collect();
        let mut room = MAX_CHARS;
        for file in &mut files {
            if file.text.len() > room {
                file.text = excerpt(&file.text, room);
            }
            room = room.saturating_sub(file.text.len());
        }
        Some(Self {
            file_path,
            additions,
            deletions,
            lines,
            files,
        })
    }

    /// Adds what a later call of the same turn changed.
    pub fn merge(turn: &mut Option<Self>, next: Option<Self>) {
        let Some(next) = next else { return };
        let Some(before) = turn.take() else {
            *turn = Some(next);
            return;
        };
        let mut files = before.files;
        for file in next.files {
            let old = files.iter_mut().find(|old| old.path == file.path);
            match old {
                Some(old) if file.is_whole => *old = file,
                _ => files.push(file),
            }
        }
        *turn = Self::with_lines(files, SHOWN_LINES_OF_TURN);
    }

    /// All changes as far as they fit, every file with its fair part.
    pub(crate) fn for_judge(&self) -> String {
        let shares = shares(
            &self.files.iter().map(|f| f.text.len()).collect::<Vec<_>>(),
            JUDGE_CHARS,
        );
        let mut out = String::new();
        let mut unseen = Vec::new();
        for (file, share) in self.files.iter().zip(shares) {
            if share < 80 && file.text.len() > share {
                unseen.push(file.path.as_str());
                continue;
            }
            out.push_str(&format!(
                "--- {} (+{} / -{})\n",
                file.path, file.additions, file.deletions
            ));
            if file.text.len() > share {
                out.push_str(&excerpt(&file.text, share));
            } else {
                out.push_str(&file.text);
            }
        }
        if !unseen.is_empty() {
            let named = unseen[..unseen.len().min(60)].join(", ");
            out.push_str(&format!(
                "[{} more changed files are not shown: {named}]\n",
                unseen.len()
            ));
        }
        out
    }
}

/// Shares `room` so that small texts are complete and the large ones get the same part each.
fn shares(sizes: &[usize], room: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| sizes[i]);
    let mut shares = vec![0; sizes.len()];
    let (mut room, mut left) = (room, sizes.len());
    for i in order {
        shares[i] = sizes[i].min(room / left);
        room -= shares[i];
        left -= 1;
    }
    shares
}

/// The beginning and the end of a text in whole lines, with a note in between.
fn excerpt(text: &str, room: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let (mut head, mut used) = (0, 0);
    while head < lines.len() && used + lines[head].len() < room * 2 / 3 {
        used += lines[head].len() + 1;
        head += 1;
    }
    let mut tail = lines.len();
    while tail > head && used + lines[tail - 1].len() < room {
        used += lines[tail - 1].len() + 1;
        tail -= 1;
    }
    let mut out = String::with_capacity(used + 60);
    for line in &lines[..head] {
        out.push_str(line);
        out.push('\n');
    }
    if tail > head {
        out.push_str(&format!("[... {} lines left out ...]\n", tail - head));
    }
    for line in &lines[tail..] {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Turns unified `git diff` text into a [`RealGitDiff`]. Hunk bodies are told apart from file
/// headers by position (headers only occur between `diff --git` and the first `@@`), so removed
/// lines such as `-- sql comment` and added `++ x` lines are counted correctly.
pub(crate) fn parse_git_diff_output(raw: &str) -> Option<RealGitDiff> {
    let mut files: Vec<FileChange> = Vec::new();
    let mut in_hunk = false;
    let mut old_path = "";
    for line in raw.lines() {
        if let Some(names) = line.strip_prefix("diff --git ") {
            in_hunk = false;
            old_path = "";
            // Right for every path without " b/"; the lines below name it exactly.
            let path = names.rsplit_once(" b/").map_or("workspace", |(_, new)| new);
            files.push(FileChange::new(path, true));
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if in_hunk || line.starts_with("@@") {
            in_hunk = true;
            file.push(line);
        } else if let Some(rest) = line.strip_prefix("--- ") {
            // `a/<path>`, or the bare path with `diff.noprefix`.
            old_path = rest.trim();
            old_path = old_path.strip_prefix("a/").unwrap_or(old_path);
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let path = rest.trim();
            let path = match path {
                "/dev/null" => old_path,
                path => path.strip_prefix("b/").unwrap_or(path),
            };
            file.path = redact_sensitive_text(path);
        } else if line.starts_with("Binary files ") || line.starts_with("[not shown") {
            file.text.push_str("[not shown: binary or very large]\n");
        }
    }
    RealGitDiff::of(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(path: &str, lines: usize, last: &str) -> String {
        let body: String = (0..lines).map(|n| format!("+line {n}\n")).collect();
        format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n{body}+{last}\n"
        )
    }

    #[test]
    fn the_judge_sees_what_the_page_leaves_out() {
        let raw = section("a.rs", 90, "bug_after_line_36();") + &section("b.rs", 3, "other();");
        let diff = parse_git_diff_output(&raw).unwrap();
        assert_eq!(diff.lines.len(), SHOWN_LINES);
        assert_eq!(
            (diff.additions, diff.file_path.as_str()),
            (95, "a.rs, b.rs")
        );
        let seen = diff.for_judge();
        assert!(seen.contains("bug_after_line_36();") && seen.contains("--- b.rs (+4 / -0)"));
        assert!(!seen.contains("left out"));
    }

    #[test]
    fn a_huge_file_does_not_push_the_others_out() {
        let raw = section("big.json", 40_000, "end_of_big") + &section("small.rs", 50, "small_bug");
        let seen = parse_git_diff_output(&raw).unwrap().for_judge();
        assert!(seen.len() < JUDGE_CHARS + 500);
        assert!(seen.contains("small_bug") && seen.contains("lines left out"));
        assert!(seen.contains("+line 0\n") && seen.contains("--- big.json (+40001 / -0)"));
    }

    #[test]
    fn a_later_call_replaces_the_same_file_and_keeps_the_others() {
        let mut turn = parse_git_diff_output(&(section("a", 1, "old") + &section("b", 1, "keep")));
        RealGitDiff::merge(&mut turn, parse_git_diff_output(&section("a", 2, "new")));
        RealGitDiff::merge(&mut turn, None);
        let turn = turn.unwrap();
        assert_eq!((turn.additions, turn.file_path.as_str()), (5, "a, b"));
        let seen = turn.for_judge();
        assert!(seen.contains("+new") && seen.contains("+keep") && !seen.contains("+old"));

        // Calls that only know their own part add to each other.
        let part = |text: &str| {
            let mut file = FileChange::new("a", false);
            file.push(text);
            RealGitDiff::of(vec![file])
        };
        let mut turn = part("+first");
        RealGitDiff::merge(&mut turn, part("+second"));
        assert_eq!(turn.unwrap().for_judge().matches("+first\n").count(), 1);
    }

    #[test]
    fn deleted_and_binary_files_are_named() {
        let raw = "diff --git a/x.rs b/x.rs\ndeleted file mode 100644\n--- a/x.rs\n+++ /dev/null\n\
                   @@ -1 +0,0 @@\n-gone\ndiff --git a/p.png b/p.png\nBinary files a/p.png and b/p.png differ\n";
        let diff = parse_git_diff_output(raw).unwrap();
        assert_eq!(diff.file_path, "x.rs, p.png");
        assert!(diff
            .for_judge()
            .contains("[not shown: binary or very large]"));
    }
}
