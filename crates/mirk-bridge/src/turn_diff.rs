//! What a turn changed, file by file. The page shows the first lines of it; the Judge has to see
//! all of it.

use crate::session_importer::redact_sensitive_text;
use mirk_core::file_changes::FileKind;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

/// Lines the page gets of a turn.
const SHOWN_LINES: usize = 180;
const MAX_FILES_NAMED: usize = 6;
/// Kept of one file and of all files. A change beyond that is no longer reviewed line by line.
const MAX_FILE_CHARS: usize = 200_000;
const MAX_CHARS: usize = 600_000;
/// The same for files whose texts are not known: of those there is nothing else to show.
const MAX_FILE_CHARS_ALONE: usize = 1_000_000;
const MAX_CHARS_ALONE: usize = 3_000_000;
/// Given to the Judge, shared between the files.
const JUDGE_CHARS: usize = 60_000;
const MAX_LINE_CHARS: usize = 2_000;
/// So much more of a cut line is read, so that a secret at the cut is still recognized.
const BEHIND_THE_CUT: usize = 200;

/// What stands on the card for a file whose lines are not known: a binary or a very large one, or one
/// of very many.
pub(crate) const NEW_UNSEEN: &str = "[new file, content not shown]";
pub(crate) const CHANGED_UNSEEN: &str = "[changed, content not shown]";
pub(crate) const GONE_UNSEEN: &str = "[deleted, content not shown]";
pub(crate) const SAME_LINES: &str = "[only the line ends are different]";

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
    pub kind: FileKind,
    pub additions: usize,
    pub deletions: usize,
    /// Changed lines with their surroundings, without secrets.
    pub text: String,
    /// Where `texts` are not known: this holds all uncommitted changes of the file, so a later one
    /// of the same file takes its place.
    pub is_whole: bool,
    /// Known for a text that is not too large.
    pub texts: Option<Box<Texts>>,
    /// `texts.before` is what stood in the file before the turn, byte for byte.
    pub is_exact: bool,
    /// Changes from before the turn are among the lines.
    pub has_older: bool,
    /// It was changed before the call, and is as in the last commit now.
    pub(crate) is_taken_back: bool,
    /// Lines that did not fit into `text`.
    pub(crate) left_out: usize,
}

/// A file before and after a call; `None` where there was none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Texts {
    pub before: Option<String>,
    pub after: Option<String>,
}

impl FileChange {
    pub(crate) fn new(path: &str, is_whole: bool) -> Self {
        Self {
            path: redact_sensitive_text(path),
            is_whole,
            ..Default::default()
        }
    }

    /// A file with a note in place of lines.
    pub(crate) fn noted(path: &str, note: &str) -> Self {
        let mut file = Self::new(path, true);
        file.kind = match note {
            _ if note.starts_with("[new") => FileKind::New,
            _ if note.starts_with("[deleted") => FileKind::Deleted,
            _ => FileKind::Changed,
        };
        file.text = format!("{note}\n");
        file
    }

    /// Git calls it new, but it lay there before the call, and what stood in it is not known.
    pub(crate) fn was_there(&mut self) {
        (self.kind, self.has_older) = (FileKind::Changed, true);
        (self.texts, self.is_whole) = (None, true);
        if self.text.trim_end() == NEW_UNSEEN {
            self.text = format!("{CHANGED_UNSEEN}\n");
        }
    }

    /// `None`: no line is different.
    pub(crate) fn of_texts(path: &str, texts: Texts) -> Option<Self> {
        let (before, after) = (texts.before.as_deref(), texts.after.as_deref());
        let kind = match (before, after) {
            (None, _) => FileKind::New,
            (_, None) => FileKind::Deleted,
            _ => FileKind::Changed,
        };
        let file = Self::between(path, before, after).or_else(|| {
            let note = match (before, after) {
                (None, Some(_)) => "[new file, empty]",
                (Some(_), None) => "[deleted, it was empty]",
                _ => return None,
            };
            Some(Self::noted(path, note))
        });
        file.map(|file| Self {
            kind,
            texts: Some(Box::new(texts)),
            is_whole: false,
            ..file
        })
    }

    /// The lines that are different, each with three around it as in `git diff`. `None`: no line is.
    fn between(path: &str, before: Option<&str>, after: Option<&str>) -> Option<Self> {
        Self::lines_between(path, before, after, MAX_FILE_CHARS)
    }

    /// The same for a file whose texts are not kept: its lines are all there is to show.
    pub(crate) fn lines_alone(
        path: &str,
        before: Option<&str>,
        after: Option<&str>,
    ) -> Option<Self> {
        Self::lines_between(path, before, after, MAX_FILE_CHARS_ALONE)
    }

    /// The same with `most` characters.
    pub(crate) fn lines_between(
        path: &str,
        before: Option<&str>,
        after: Option<&str>,
        most: usize,
    ) -> Option<Self> {
        const AROUND: usize = 3;
        let (old, new) = (lines_of(before), lines_of(after));
        let changes = changed_ranges(&old, &new);
        if changes.is_empty() {
            return None;
        }
        let secret = [&old, &new].map(|lines| {
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            private_key_lines(&lines)
        });
        let mut file = Self::new(path, false);
        let put = |file: &mut Self, mark: char, lines: &[String], secret: &[bool], of: Range<_>| {
            for (line, is_secret) in lines[of.clone()].iter().zip(&secret[of]) {
                let line = if *is_secret { HIDDEN_KEY } else { line };
                file.push(&format!("{mark}{line}"), most);
            }
        };
        let mut at = 0;
        while at < changes.len() {
            // Changes that are close to each other stand in one piece.
            let mut last = at;
            while changes
                .get(last + 1)
                .is_some_and(|next| next.0.start - changes[last].0.end <= 2 * AROUND)
            {
                last += 1;
            }
            let piece = &changes[at..=last];
            let above = piece[0].0.start.min(AROUND);
            let below = (old.len() - changes[last].0.end).min(AROUND);
            let (from, to) = (piece[0].0.start - above, changes[last].0.end + below);
            let new_from = piece[0].1.start - above;
            let new_count = changes[last].1.end + below - new_from;
            // Git counts from 1, and names the line before an empty range.
            let start = |from: usize, count: usize| from + usize::from(count > 0);
            let place = format!(
                "@@ -{},{} +{},{} @@",
                start(from, to - from),
                to - from,
                start(new_from, new_count),
                new_count
            );
            file.push(&place, most);
            let mut shown = from;
            for (gone, come) in piece {
                put(&mut file, ' ', &old, &secret[0], shown..gone.start);
                put(&mut file, '-', &old, &secret[0], gone.clone());
                put(&mut file, '+', &new, &secret[1], come.clone());
                shown = gone.end;
            }
            put(&mut file, ' ', &old, &secret[0], shown..to);
            at = last + 1;
        }
        file.say_what_is_left_out();
        Some(file)
    }

    fn push(&mut self, line: &str, most: usize) {
        match line.as_bytes().first() {
            Some(b'+') => self.additions += 1,
            Some(b'-') => self.deletions += 1,
            _ => {}
        }
        if self.text.len() >= most {
            self.left_out += 1;
            return;
        }
        let more = match line.len() > MAX_LINE_CHARS {
            true => line.chars().count().saturating_sub(MAX_LINE_CHARS),
            false => 0,
        };
        if more == 0 {
            self.text.push_str(&redact_sensitive_text(line));
        } else {
            let read = line.chars().take(MAX_LINE_CHARS + BEHIND_THE_CUT);
            let clean = redact_sensitive_text(&read.collect::<String>());
            self.text.extend(clean.chars().take(MAX_LINE_CHARS));
            self.text.push_str(&format!(" … ({more} more characters)"));
        }
        self.text.push('\n');
    }

    fn say_what_is_left_out(&mut self) {
        if self.left_out > 0 {
            self.text.push_str(&left_out_note(self.left_out));
        }
    }
}

impl RealGitDiff {
    /// `None`: nothing was changed.
    pub(crate) fn of(mut files: Vec<FileChange>) -> Option<Self> {
        files.retain(|file| !file.text.is_empty());
        if files.is_empty() {
            return None;
        }
        let shown = with_moves(&files);
        let additions = shown.iter().map(|file| file.additions).sum();
        let deletions = shown.iter().map(|file| file.deletions).sum();
        let mut paths: Vec<&str> = Vec::new();
        for file in &shown {
            if !paths.contains(&file.path.as_str()) {
                paths.push(&file.path);
            }
        }
        let mut file_path = paths[..paths.len().min(MAX_FILES_NAMED)].join(", ");
        if paths.len() > MAX_FILES_NAMED {
            file_path = format!("{file_path} (+{} more)", paths.len() - MAX_FILES_NAMED);
        }
        let is_one = paths.len() == 1;
        let lines = shown.iter().flat_map(|file| {
            let name = (!is_one).then(|| format!("@@ {} @@", file.path));
            name.into_iter()
                .chain(file.text.lines().map(str::to_string))
        });
        let lines = lines.take(SHOWN_LINES).collect();
        let mut room = [MAX_CHARS, MAX_CHARS_ALONE];
        for file in &mut files {
            let room = &mut room[usize::from(file.texts.is_none())];
            // A note in the place of lines is short, and is known by its words.
            if file.text.len() > *room && !file.text.starts_with('[') {
                file.text = excerpt(&file.text, *room);
            }
            *room = room.saturating_sub(file.text.len());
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
            // There can be two parts of one that cannot be put together. This one follows the last.
            let Some(at) = files.iter().rposition(|old| old.path == file.path) else {
                files.push(file);
                continue;
            };
            let is_unseen = |file: &FileChange, note: &str| file.text.trim_end() == note;
            // Only the ends of its lines or its mode are different now. Its lines stay as they were told,
            // if that is not said of the last commit.
            let is_silent = file.kind == FileKind::Changed
                && !file.has_older
                && file.texts.is_none()
                && (file.additions, file.deletions) == (0, 0)
                && !is_unseen(&file, CHANGED_UNSEEN);
            if is_silent {
                continue;
            }
            // It is as in the last commit, and that is how the first call met it.
            let is_undone = file.is_taken_back
                && files[at].kind != FileKind::New
                && !files[at].has_older
                && !files[at].is_exact;
            let since_the_first = match (&files[at].texts, &file.texts) {
                (Some(first), Some(last)) => {
                    let before = match file.has_older {
                        // Then `last.before` is the last commit, and not what the later call met.
                        true => first.before.clone(),
                        // What others changed between the two calls belongs to neither of them.
                        false => with_both(&first.after, &first.before, &last.before),
                    };
                    let after = last.after.clone();
                    FileChange::of_texts(&file.path, Texts { before, after })
                }
                _ if files[at].kind == FileKind::New && file.kind == FileKind::Deleted => None,
                _ if is_undone => None,
                _ if file.is_whole || file.has_older || is_unseen(&files[at], NEW_UNSEEN) => {
                    Some(file)
                }
                _ => {
                    files.push(file);
                    continue;
                }
            };
            match since_the_first {
                Some(mut file) => {
                    let first = &files[at];
                    let before = |file: &FileChange| {
                        let texts = file.texts.as_deref();
                        texts.map(|texts| texts.before.clone())
                    };
                    file.is_exact = first.is_exact && before(first) == before(&file);
                    // Told of the last commit, it holds what the person had changed before the first call.
                    let began_later = first.is_exact && first.kind != FileKind::New;
                    file.has_older = first.has_older || file.has_older && began_later;
                    if first.kind == FileKind::New && file.kind == FileKind::Changed {
                        file.kind = FileKind::New;
                    }
                    files[at] = file;
                }
                // Taken back by the later call.
                None => drop(files.remove(at)),
            }
        }
        *turn = Self::of(files);
    }

    /// All changes as far as they fit, every file with its fair part.
    pub(crate) fn for_judge(&self) -> String {
        let files = with_moves(&self.files);
        let sizes: Vec<usize> = files.iter().map(|file| file.text.len()).collect();
        let shares = shares(&sizes, JUDGE_CHARS);
        let mut out = String::new();
        let mut unseen = Vec::new();
        for (file, share) in files.iter().zip(shares) {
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

const HIDDEN_KEY: &str = "[REDACTED_PRIVATE_KEY]";

/// Stands in the place of lines that did not fit.
fn left_out_note(lines: usize) -> String {
    format!("[... {lines} lines left out ...]\n")
}

/// The number in such a note.
pub(crate) fn left_out_in(line: &str) -> Option<usize> {
    let lines = line.strip_prefix("[... ")?;
    lines.strip_suffix(" lines left out ...]")?.parse().ok()
}

/// Which of `lines` are the content of a private key. One line of it alone looks like any other text.
fn private_key_lines(lines: &[&str]) -> Vec<bool> {
    // `-----BEGIN RSA PRIVATE KEY-----` or `---- BEGIN SSH2 ENCRYPTED PRIVATE KEY ----`
    let is_edge = |line: &str, edge: &str| {
        line.split_once(edge).is_some_and(|(dashes, label)| {
            let label = label.split("----").next().unwrap_or_default();
            dashes.trim_end().ends_with("----") && label.contains("PRIVATE KEY")
        })
    };
    // The keys of PuTTY.
    let is_count = |line: &str| line.trim_start().starts_with("Private-Lines:");
    let is_content = |line: &str| {
        // It can stand in quotes in the middle of a program, or in a comment.
        let line = line.trim_matches(|c: char| c.is_whitespace() || "\"'`,;+#*/".contains(c));
        let is_header = line.split_once(": ").is_some_and(|(name, _)| {
            let mut name = name.bytes();
            name.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
        let is_data = |byte: u8| byte.is_ascii_alphanumeric() || b"+/=\\".contains(&byte);
        is_header || line.bytes().all(is_data)
    };
    let mut secret = vec![false; lines.len()];
    for (at, line) in lines.iter().enumerate() {
        let (begins, ends) = (is_edge(line, "BEGIN "), is_edge(line, "END "));
        if begins && ends {
            // All of it stands in this one line.
            continue;
        }
        if begins || is_count(line) {
            let content = lines[at + 1..].iter().take_while(|line| is_content(line));
            let end = at + 1 + content.count();
            secret[at + 1..end].fill(true);
        }
        if ends {
            let content = lines[..at].iter().rev().take_while(|line| is_content(line));
            let start = at - content.count();
            secret[start..at].fill(true);
        }
    }
    secret
}

fn lines_of(text: Option<&str>) -> Vec<String> {
    let lines = text.unwrap_or_default().lines();
    lines.map(str::to_string).collect()
}

/// Whether two files have the same lines. How the lines end does not count.
pub(crate) fn is_same(one: Option<&str>, other: Option<&str>) -> bool {
    match (one, other) {
        (Some(one), Some(other)) => one.lines().eq(other.lines()),
        (one, other) => one.is_none() && other.is_none(),
    }
}

/// The file with what `mine` and what `theirs` changed in `base`, as in a merge. Where both changed the
/// same lines, those of both stand there.
pub(crate) fn with_both(
    base: &Option<String>,
    mine: &Option<String>,
    theirs: &Option<String>,
) -> Option<String> {
    let [base, my, their] = [base, mine, theirs].map(Option::as_deref);
    if is_same(base, their) || is_same(my, their) {
        return mine.clone();
    }
    if is_same(base, my) {
        return theirs.clone();
    }
    let is_gone = my.is_none() || their.is_none();
    let [base, my, their] = [base, my, their].map(lines_of);
    let sides = [&my, &their].map(|side| (changed_ranges(&base, side), side));
    let mut next = [0, 0];
    let mut lines: Vec<String> = Vec::new();
    let mut at = 0;
    loop {
        let start = |side: usize| sides[side].0.get(next[side]).map(|change| change.0.start);
        let Some(first) = (0..2).filter_map(start).min() else {
            break;
        };
        // All changes that touch the same lines of `base`.
        let mut end = first;
        let mut new = [Vec::new(), Vec::new()];
        while let Some(side) = (0..2).find(|side| {
            let change = sides[*side].0.get(next[*side]);
            change.is_some_and(|(gone, _)| gone.start == first || gone.start < end)
        }) {
            let (changes, text) = &sides[side];
            let (gone, come) = &changes[next[side]];
            new[side].extend_from_slice(&text[come.clone()]);
            end = end.max(gone.end);
            next[side] += 1;
        }
        lines.extend_from_slice(&base[at..first]);
        at = end;
        // What both wrote there stands there once.
        let [my, their] = new;
        let mut done = (0, 0);
        let ends = [(my.len(), their.len())];
        for (a, b) in common_lines(&my, &their).into_iter().chain(ends) {
            lines.extend_from_slice(&my[done.0..a]);
            lines.extend_from_slice(&their[done.1..b]);
            lines.extend(my.get(a).cloned());
            done = (a + 1, b + 1);
        }
    }
    lines.extend_from_slice(&base[at..]);
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    (!(is_gone && text.is_empty())).then_some(text)
}

/// The one of `befores` that needs the fewest changes to become `after`.
pub(crate) fn nearest(befores: Vec<Option<String>>, after: &Option<String>) -> Option<String> {
    let after = lines_of(after.as_deref());
    let changes = |before: &Option<String>| -> usize {
        let changes = changed_ranges(&lines_of(before.as_deref()), &after).into_iter();
        changes.map(|(gone, come)| gone.len() + come.len()).sum()
    };
    befores.into_iter().min_by_key(changes).flatten()
}

/// Which lines of `old` were replaced by which of `new`.
fn changed_ranges(old: &[String], new: &[String]) -> Vec<(Range<usize>, Range<usize>)> {
    let same = |(a, b): &(&String, &String)| a == b;
    let head = old.iter().zip(new).take_while(same).count();
    let rest = (&old[head..], &new[head..]);
    let tail = rest.0.iter().rev().zip(rest.1.iter().rev());
    let tail = tail.take_while(same).count();
    let (old_end, new_end) = (old.len() - tail, new.len() - tail);
    let common = common_lines(&old[head..old_end], &new[head..new_end]);
    let mut ranges = Vec::new();
    let mut at = (head, head);
    let common = common.into_iter().map(|(a, b)| (a + head, b + head));
    for (a, b) in common.chain([(old_end, new_end)]) {
        if (a, b) != at {
            ranges.push((at.0..a, at.1..b));
        }
        at = (a + 1, b + 1);
    }
    ranges
}

/// The lines that both have, in order.
fn common_lines(old: &[String], new: &[String]) -> Vec<(usize, usize)> {
    // Lines that only one of them has are left out: with many of those it takes a hundredth of the time.
    let [in_old, in_new] = [old, new].map(|lines| lines.iter().collect::<HashSet<_>>());
    let places = |lines: &[String], others: &HashSet<&String>| -> Vec<usize> {
        let places = 0..lines.len();
        places.filter(|&at| others.contains(&lines[at])).collect()
    };
    let (old_places, new_places) = (places(old, &in_new), places(new, &in_old));
    let at = |lines: &[String], places: &[usize]| -> Vec<String> {
        places.iter().map(|&at| lines[at].clone()).collect()
    };
    let (old, new) = (at(old, &old_places), at(new, &new_places));
    let common = common_of_shared(&old, &new).into_iter();
    let common = common.map(|(a, b)| (old_places[a], new_places[b]));
    common.collect()
}

fn common_of_shared(old: &[String], new: &[String]) -> Vec<(usize, usize)> {
    if let Some(common) = most_common_lines(old, new) {
        return common;
    }
    // Very much is different. A line that stands exactly once in both is the same one, unless it
    // changed its place among the others; what lies between two of them is compared on its own.
    let mut places: HashMap<&str, [Vec<usize>; 2]> = HashMap::new();
    for (side, lines) in [old, new].into_iter().enumerate() {
        for (at, line) in lines.iter().enumerate() {
            let places = places.entry(line).or_default();
            // More than two say nothing more.
            if places[side].len() < 2 {
                places[side].push(at);
            }
        }
    }
    let once = places.into_values().filter_map(|places| match places {
        [old, new] if old.len() == 1 && new.len() == 1 => Some((old[0], new[0])),
        _ => None,
    });
    let mut once: Vec<(usize, usize)> = once.collect();
    once.sort_unstable();
    let mut common = Vec::new();
    let mut at = (0, 0);
    let ends = [(old.len(), new.len())];
    for (a, b) in longest_in_order(&once).into_iter().chain(ends) {
        let between = most_common_lines(&old[at.0..a], &new[at.1..b]);
        let between = between.unwrap_or_default().into_iter();
        common.extend(between.map(|(x, y)| (x + at.0, y + at.1)));
        if a < old.len() {
            common.push((a, b));
        }
        at = (a + 1, b + 1);
    }
    common
}

/// The most of `pairs`, which are in the order of their first number, whose second one rises too.
fn longest_in_order(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // The last pair of the best row of each length so far, and what stands before each pair in its row.
    let mut ends: Vec<usize> = Vec::new();
    let mut before = Vec::with_capacity(pairs.len());
    for (i, pair) in pairs.iter().enumerate() {
        let length = ends.partition_point(|&end| pairs[end].1 < pair.1);
        before.push(length.checked_sub(1).map(|shorter| ends[shorter]));
        match ends.get_mut(length) {
            Some(end) => *end = i,
            None => ends.push(i),
        }
    }
    let mut row = Vec::new();
    let mut next = ends.last().copied();
    while let Some(i) = next {
        row.push(pairs[i]);
        next = before[i];
    }
    row.reverse();
    row
}

/// The same, so that the fewest others are left (Myers 1986). `None`: too much is different.
fn most_common_lines(old: &[String], new: &[String]) -> Option<Vec<(usize, usize)>> {
    const MOST_CHANGES: usize = 1_000;
    let most = MOST_CHANGES.min(old.len() + new.len());
    let (old_len, new_len) = (old.len() as isize, new.len() as isize);
    // How far each diagonal (place in `old` minus place in `new`) got, for each number of changes.
    let zero = most as isize + 1;
    let mut far = vec![0isize; 2 * most + 3];
    let mut steps: Vec<Vec<isize>> = Vec::new();
    let goes_down = |far: &dyn Fn(isize) -> isize, k: isize, changes: isize| {
        k == -changes || (k != changes && far(k - 1) < far(k + 1))
    };
    let mut is_done = false;
    for changes in 0..=most as isize {
        let first = (zero - changes - 1) as usize;
        steps.push(far[first..=(zero + changes + 1) as usize].to_vec());
        for k in (-changes..=changes).step_by(2) {
            let known = |k: isize| far[(zero + k) as usize];
            let mut x = if goes_down(&known, k, changes) {
                known(k + 1)
            } else {
                known(k - 1) + 1
            };
            while x < old_len && x - k < new_len && old[x as usize] == new[(x - k) as usize] {
                x += 1;
            }
            far[(zero + k) as usize] = x;
            is_done |= x >= old_len && x - k >= new_len;
            if is_done {
                break;
            }
        }
        if is_done {
            break;
        }
    }
    if !is_done {
        return None;
    }
    let mut common = Vec::new();
    let (mut x, mut y) = (old_len, new_len);
    for (changes, far) in steps.iter().enumerate().rev() {
        let changes = changes as isize;
        let known = |k: isize| far[(k + changes + 1) as usize];
        let k = x - y;
        let before = if goes_down(&known, k, changes) {
            k + 1
        } else {
            k - 1
        };
        let (old_x, old_y) = (known(before), known(before) - before);
        while x > old_x.max(0) && y > old_y.max(0) {
            (x, y) = (x - 1, y - 1);
            common.push((x as usize, y as usize));
        }
        (x, y) = (old_x, old_y);
    }
    common.reverse();
    Some(common)
}

/// A file that got another place: what was deleted and what is new of `files`, and what is different.
pub(crate) struct Move {
    pub from: usize,
    pub to: usize,
    pub file: FileChange,
}

/// The files that were moved, by their place in `files`.
pub(crate) fn moves(files: &[FileChange]) -> Vec<Move> {
    /// Up to so many are looked at line by line; of more, only those with the same text are found.
    const MOST: usize = 20;
    /// The same for the bytes of all of them.
    const MOST_BYTES: usize = 10 * 1024 * 1024;
    /// Of 1,000 parts of the larger one.
    const ALIKE: usize = 500;
    let (mut gone, mut come) = (Vec::new(), Vec::new());
    for (at, file) in files.iter().enumerate() {
        match file.texts.as_deref() {
            Some(Texts {
                before: Some(text),
                after: None,
            }) => gone.push((at, text)),
            Some(Texts {
                before: None,
                after: Some(text),
            }) => come.push((at, text)),
            _ => {}
        }
    }
    let bytes: usize = gone.iter().chain(&come).map(|(_, text)| text.len()).sum();
    let are_few = gone.len().max(come.len()) <= MOST && bytes <= MOST_BYTES;
    let name = |at: usize| files[at].path.rsplit('/').next();
    let sum = |text: &str| {
        let mut sum = DefaultHasher::new();
        text.lines().for_each(|line| line.hash(&mut sum));
        sum.finish()
    };
    let come: Vec<_> = come
        .into_iter()
        .map(|(at, text)| (at, text, sum(text)))
        .collect();
    let mut pairs = Vec::new();
    for &(from, old) in &gone {
        let old_sum = sum(old);
        for &(to, new, new_sum) in &come {
            let alike = match old_sum == new_sum {
                // All empty files are the same.
                true if old.trim().is_empty() && name(from) != name(to) => 0,
                true => 1_000,
                // The sizes alone can say that too little is the same.
                false if !are_few || old.len().min(new.len()) * 2 < old.len().max(new.len()) => 0,
                false => alikeness(old, new),
            };
            if alike >= ALIKE {
                pairs.push((alike, name(from) == name(to), from, to, old, new));
            }
        }
    }
    pairs.sort_by_key(|&(alike, has_same_name, ..)| std::cmp::Reverse((alike, has_same_name)));
    let mut used = HashSet::new();
    let mut moves = Vec::new();
    for (_, _, from, to, old, new) in pairs {
        if used.contains(&from) || used.contains(&to) {
            continue;
        }
        used.extend([from, to]);
        let path = format!("{} → {}", files[from].path, files[to].path);
        let file = FileChange::between(&path, Some(old), Some(new));
        let mut file = file.unwrap_or_else(|| {
            let mut file = FileChange::new(&path, false);
            file.text.push_str("[moved, nothing else changed]\n");
            file
        });
        file.kind = FileKind::Moved;
        moves.push(Move { from, to, file });
    }
    moves
}

/// The files as they are shown: one that was moved is one file with what is different in it, not a
/// deleted and a new one.
fn with_moves(files: &[FileChange]) -> Vec<Cow<'_, FileChange>> {
    let mut used = HashSet::new();
    let mut moved = HashMap::new();
    for Move { from, to, file } in moves(files) {
        used.extend([from, to]);
        moved.insert(to, file);
    }
    let files = files.iter().enumerate().filter_map(|(at, file)| {
        let file = moved.remove(&at).map(Cow::Owned).or_else(|| {
            let is_shown = !used.contains(&at);
            is_shown.then_some(Cow::Borrowed(file))
        });
        file
    });
    files.collect()
}

/// How much of the larger of two texts stands in the other one too, line by line, of 1,000.
fn alikeness(old: &str, new: &str) -> usize {
    let mut lines: HashMap<&str, usize> = HashMap::new();
    old.lines()
        .for_each(|line| *lines.entry(line).or_default() += 1);
    let common = new.lines().filter(|line| match lines.get_mut(line) {
        Some(left) if *left > 0 => {
            *left -= 1;
            true
        }
        _ => false,
    });
    let common: usize = common.map(|line| line.len() + 1).sum();
    common * 1_000 / old.len().max(new.len()).max(1)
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
        // One of them can be the note of an earlier cut.
        let gone = lines[head..tail].iter();
        let gone = gone.map(|line| left_out_in(line).unwrap_or(1)).sum();
        out.push_str(&left_out_note(gone));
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
    RealGitDiff::of(files_of(raw))
}

/// How many lines a part of `git diff` adds and removes.
pub(crate) fn lines_changed_in(section: &str) -> usize {
    let body = section.lines().skip_while(|line| !line.starts_with("@@"));
    body.filter(|line| line.starts_with(['+', '-'])).count()
}

/// A file before the changes in `section` of a `git diff`, worked out from the text after them. The
/// inner `None`: there was no such file. The outer one: the two do not belong together.
pub(crate) fn text_before(section: &str, after: Option<&str>) -> Option<Option<String>> {
    let new: Vec<&str> = after.unwrap_or_default().lines().collect();
    let mut old = String::new();
    let mut keep = |line: &str| {
        old.push_str(line);
        old.push('\n');
    };
    let mut at = 0;
    let mut lines = section.lines().peekable();
    let (mut is_new, mut is_gone, mut is_binary) = (false, false, false);
    while let Some(line) = lines.next_if(|line| !line.starts_with("@@")) {
        is_new |= line.starts_with("new file");
        is_gone |= line.starts_with("deleted file");
        is_binary |= line.starts_with("Binary files ");
    }
    if is_binary {
        return None;
    }
    if lines.peek().is_none() {
        // An empty file, or only its mode is another one.
        return Some(match (is_new, is_gone) {
            (true, _) => None,
            (_, true) => Some(String::new()),
            _ => after.map(str::to_string),
        });
    }
    for line in lines {
        if let Some(place) = line.strip_prefix("@@ ") {
            // `-1,2 +3,4 @@`: the line where the piece begins, counted from 1, and its length.
            let place = place.split(' ').find_map(|word| word.strip_prefix('+'))?;
            let (start, count) = place.split_once(',').unwrap_or((place, "1"));
            let start: usize = start.parse().ok()?;
            let start = start.checked_sub(usize::from(count != "0"))?;
            new.get(at..start)?.iter().for_each(|line| keep(line));
            at = start;
            continue;
        }
        let (mark, text) = line.split_at_checked(1).unwrap_or((" ", ""));
        match mark {
            "-" => keep(text),
            "\\" => {}
            _ if new.get(at) != Some(&text) => return None,
            _ => {
                at += 1;
                if mark == " " {
                    keep(text);
                }
            }
        }
    }
    new.get(at..)?.iter().for_each(|line| keep(line));
    Some((!is_new).then_some(old))
}

/// The files in the output of `git diff`: the first line of each and all of it.
pub(crate) fn sections_of(raw: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut starts: Vec<usize> = raw.match_indices("diff --git ").map(|(i, _)| i).collect();
    starts.retain(|&i| i == 0 || raw.as_bytes()[i - 1] == b'\n');
    for (k, &s) in starts.iter().enumerate() {
        let e = starts.get(k + 1).copied().unwrap_or(raw.len());
        let section = &raw[s..e];
        let header = section.lines().next().unwrap_or("");
        out.push((header, section));
    }
    out
}

/// The same as they stand on the card.
pub(crate) fn files_of(raw: &str) -> Vec<FileChange> {
    let sections = sections_of(raw).into_iter();
    sections.map(|(_, section)| file_of(section)).collect()
}

fn file_of(section: &str) -> FileChange {
    let mut lines = section.lines().peekable();
    // Right for every path without " b/"; the lines below name it exactly.
    let names = lines.next().unwrap_or_default().rsplit_once(" b/");
    let mut file = FileChange::new(names.map_or("workspace", |(_, new)| new), true);
    let mut old_path = "";
    let (mut is_new, mut is_gone, mut is_unseen, mut mode) = (false, false, false, None);
    while let Some(line) = lines.next_if(|line| !line.starts_with("@@")) {
        if let Some(rest) = line.strip_prefix("--- ") {
            // `a/<path>`, or the bare path with `diff.noprefix`.
            old_path = rest.trim();
            old_path = old_path.strip_prefix("a/").unwrap_or(old_path);
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let path = match rest.trim() {
                "/dev/null" => old_path,
                path => path.strip_prefix("b/").unwrap_or(path),
            };
            file.path = redact_sensitive_text(path);
        }
        is_new |= line.starts_with("new file");
        is_gone |= line.starts_with("deleted file");
        is_unseen |= line.starts_with("Binary files ") || line.starts_with("[not shown");
        mode = mode.or(line.strip_prefix("new mode "));
    }
    let lines: Vec<&str> = lines.collect();
    let bare: Vec<&str> = lines
        .iter()
        .map(|line| line.get(1..).unwrap_or(""))
        .collect();
    for (line, is_secret) in lines.iter().zip(private_key_lines(&bare)) {
        match line.get(..1) {
            Some(mark) if is_secret => {
                file.push(&format!("{mark}{HIDDEN_KEY}"), MAX_FILE_CHARS_ALONE);
            }
            _ => file.push(line, MAX_FILE_CHARS_ALONE),
        }
    }
    file.say_what_is_left_out();
    file.kind = match (is_new, is_gone) {
        (true, _) => FileKind::New,
        (_, true) => FileKind::Deleted,
        _ => FileKind::Changed,
    };
    if lines.is_empty() {
        file.text = match (is_unseen, is_new, is_gone) {
            (true, true, _) => format!("{NEW_UNSEEN}\n"),
            (true, _, true) => format!("{GONE_UNSEEN}\n"),
            (true, ..) => format!("{CHANGED_UNSEEN}\n"),
            (_, true, _) => "[new file, empty]\n".to_string(),
            (_, _, true) => "[deleted, it was empty]\n".to_string(),
            _ => mode.map_or(String::new(), |mode| format!("[file mode is now {mode}]\n")),
        };
    }
    file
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
        let raw = section("a.rs", 290, "bug_far_below();") + &section("b.rs", 3, "other();");
        let diff = parse_git_diff_output(&raw).unwrap();
        assert_eq!(diff.lines.len(), SHOWN_LINES);
        assert_eq!(
            (diff.additions, diff.file_path.as_str()),
            (295, "a.rs, b.rs")
        );
        let seen = diff.for_judge();
        assert!(seen.contains("bug_far_below();") && seen.contains("--- b.rs (+4 / -0)"));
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
            file.push(text, MAX_FILE_CHARS);
            RealGitDiff::of(vec![file])
        };
        let mut turn = part("+first");
        RealGitDiff::merge(&mut turn, part("+second"));
        assert_eq!(turn.unwrap().for_judge().matches("+first\n").count(), 1);
    }

    #[test]
    fn two_texts_are_compared_line_by_line() {
        let old: String = (1..=20).map(|n| format!("{n}\r\n")).collect();
        let new = old.replace("\r\n", "\n");
        assert!(FileChange::between("a", Some(&old), Some(&new)).is_none());
        let new = new.replace("\n2\n", "\ntwo\n").replace("\n19\n", "\n");
        let new = new.replace("\n4\n", "\n4\n4b\n");
        let change = FileChange::between("a", Some(&old), Some(&new)).unwrap();
        assert_eq!(
            change.text,
            "@@ -1,7 +1,8 @@\n 1\n-2\n+two\n 3\n 4\n+4b\n 5\n 6\n 7\n\
             @@ -16,5 +17,4 @@\n 16\n 17\n 18\n-19\n 20\n"
        );
        let new = FileChange::between("a", None, Some("x\ny\n")).unwrap();
        assert_eq!(new.text, "@@ -0,0 +1,2 @@\n+x\n+y\n");
        let gone = FileChange::between("a", Some("x\n"), None).unwrap();
        assert_eq!(gone.text, "@@ -1,1 +0,0 @@\n-x\n");
    }

    #[test]
    fn a_secret_is_hidden_in_a_line_that_goes_and_in_one_that_comes() {
        let token = format!("ghp_{}", "0123456789abcdef".repeat(3));
        let old = format!("DB_PASSWORD=hunter2xy\npassword: s3cretvalue\n{token}\nsame\n");
        let new = "same\n".to_string();
        for (before, after) in [(&old, &new), (&new, &old)] {
            let (before, after) = (Some(before.clone()), Some(after.clone()));
            let file = FileChange::of_texts("a.env", Texts { before, after }).unwrap();
            assert_eq!(file.additions + file.deletions, 3);
            for secret in ["hunter2xy", "s3cretvalue", "ghp_"] {
                assert!(!file.text.contains(secret), "{}", file.text);
            }
        }
    }

    #[test]
    fn only_the_lines_of_a_private_key_are_hidden() {
        let hidden = |text: &str| -> Vec<usize> {
            let lines: Vec<&str> = text.lines().collect();
            let secret = private_key_lines(&lines).into_iter().enumerate();
            secret.filter_map(|(at, is)| is.then_some(at)).collect()
        };
        let label = ["PRIVATE", "KEY"].join(" ");
        let one_line = format!(
            "HOST=localhost\nMODE=production\n\
             APP_KEY=\"-----BEGIN {label}-----\\nMIIE\\n-----END {label}-----\\n\"\n\
             PORT=3000\nDEBUG=true\n"
        );
        assert_eq!(hidden(&one_line), Vec::<usize>::new());
        let comment = format!(
            "# See below.\n# -----BEGIN RSA {label}-----\n# MIIEabc+/\n# QUJD==\n\
             # -----END RSA {label}-----\nname = 1\n"
        );
        assert_eq!(hidden(&comment), [2, 3]);
        let ssh2 = format!(
            "---- BEGIN SSH2 ENCRYPTED {label} ----\nComment: \"mine\"\nP2/56wAA\n\
             ---- END SSH2 ENCRYPTED {label} ----\n"
        );
        assert_eq!(hidden(&ssh2), [1, 2]);
        let putty = "PuTTY-User-Key-File-3: ssh-ed25519\nPublic-Lines: 1\nAAAA\n\
                     Private-Lines: 1\nBBBB\nPrivate-MAC: 0a1b\n";
        assert_eq!(hidden(putty), [4, 5]);
    }

    #[test]
    fn a_comparison_leaves_out_nothing_and_finds_the_fewest_changes() {
        let mut number = 7u64;
        let mut next = |below: u64| {
            number = number
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (number >> 33) % below
        };
        for _ in 0..400 {
            let mut text = |most: u64| -> Vec<String> {
                let len = next(most);
                (0..len).map(|_| next(4).to_string()).collect()
            };
            let (old, new) = (text(14), text(14));
            let mut rebuilt = Vec::new();
            let mut at = 0;
            let mut kept = 0;
            for (gone, come) in changed_ranges(&old, &new) {
                rebuilt.extend_from_slice(&old[at..gone.start]);
                kept += gone.start - at;
                rebuilt.extend_from_slice(&new[come]);
                at = gone.end;
            }
            rebuilt.extend_from_slice(&old[at..]);
            kept += old.len() - at;
            assert_eq!(rebuilt, new, "{old:?}");
            let mut best = vec![vec![0; new.len() + 1]; old.len() + 1];
            for (a, line) in old.iter().enumerate() {
                for (b, other) in new.iter().enumerate() {
                    best[a + 1][b + 1] = if line == other {
                        best[a][b] + 1
                    } else {
                        best[a][b + 1].max(best[a + 1][b])
                    };
                }
            }
            assert_eq!(kept, best[old.len()][new.len()], "{old:?} {new:?}");
        }
        // Nothing in common, and far more than is compared.
        let many =
            |mark: &str| -> Vec<String> { (0..5_000).map(|n| format!("{mark}{n}")).collect() };
        assert_eq!(
            changed_ranges(&many("a"), &many("b")),
            [(0..5_000, 0..5_000)]
        );
    }

    #[test]
    fn many_changes_in_different_places_do_not_make_the_rest_look_new() {
        let old: Vec<String> = (0..2_000).map(|n| format!("line {n}")).collect();
        let mut new = vec!["import".to_string()];
        new.extend(old.iter().cloned());
        new.extend((0..1_500).map(|n| format!("more {n}")));
        assert_eq!(
            changed_ranges(&old, &new),
            [(0..0, 0..1), (2_000..2_000, 2_001..3_501)]
        );
        // One in three is another line, and one stands at another place now.
        for at in (0..2_000).step_by(3) {
            new[at + 1] = format!("changed {at}");
        }
        new.swap(101, 1_001);
        let same: usize = changed_ranges(&old, &new)
            .iter()
            .map(|(gone, _)| gone.len())
            .sum();
        assert_eq!(same, 667 + 2);
    }

    #[test]
    fn two_changes_of_one_text_are_put_together() {
        let text = |lines: &str| {
            Some(
                lines
                    .split_terminator(' ')
                    .fold(String::new(), |all, line| all + line + "\n"),
            )
        };
        let base = text("1 2 3 4 5 6 7 8");
        let both = |mine: &str, theirs: &str| with_both(&base, &text(mine), &text(theirs));
        // In different places, also right beside each other.
        assert_eq!(
            both("1 a 3 4 5 6 7 8", "1 2 3 4 5 6 b 8 9"),
            text("1 a 3 4 5 6 b 8 9")
        );
        assert_eq!(
            both("1 2 a 4 5 6 7 8", "1 2 3 b 5 6 7 8"),
            text("1 2 a b 5 6 7 8")
        );
        assert_eq!(
            both("1 2 4 5 6 7 8", "0 1 2 3 4 5 6 7"),
            text("0 1 2 4 5 6 7")
        );
        // In the same place: the lines of both, and once what both wrote.
        assert_eq!(
            both("1 a 3 4 5 6 7 8", "1 b 3 4 5 6 7 8"),
            text("1 a b 3 4 5 6 7 8")
        );
        assert_eq!(
            both("1 x a y 5 6 7 8", "1 x b y 4 5 6 7 8"),
            text("1 x a b y 5 6 7 8")
        );
        assert_eq!(
            both("1 2 a 3 4 5 6 7 8", "1 2 b 3 4 5 6 7 8"),
            text("1 2 a b 3 4 5 6 7 8")
        );
        // One side did nothing, or both the same.
        let mine = text("1 3 z");
        assert_eq!(with_both(&base, &mine, &base), mine);
        assert_eq!(with_both(&base, &base, &mine), mine);
        assert_eq!(with_both(&base, &mine, &mine), mine);
        // No file.
        assert_eq!(with_both(&base, &None, &base), None);
        assert_eq!(with_both(&None, &None, &mine), mine);
        assert_eq!(
            with_both(&base, &None, &text("1 2 3 4 5 6 7 8 9")),
            text("9")
        );
        assert_eq!(with_both(&None, &text("a b"), &text("a c")), text("a b c"));
        let befores = vec![base.clone(), mine.clone(), None];
        assert_eq!(nearest(befores, &text("1 3 z z")), mine);
    }

    #[test]
    fn only_the_content_of_a_private_key_is_hidden() {
        let label = ["PRIVATE", "KEY"].join(" ");
        let (begin, end) = (
            format!("-----BEGIN {label}-----"),
            format!("-----END {label}-----"),
        );
        let hidden = |lines: &[&str]| private_key_lines(lines);
        let yes = [false, true, true, true, false, false];
        let head = "Proc-Type: 4,ENCRYPTED";
        assert_eq!(
            hidden(&[&begin, head, "", "MIIabc+/=", &end, "let x = 1;"]),
            yes
        );
        // In a program, and cut off at either side.
        let line = "    \"MIIabc\\n\" +";
        assert_eq!(hidden(&[&begin, line, "return (a);"]), [false, true, false]);
        assert_eq!(
            hidden(&["fn a() {", "MIIabc", &end, "abc"]),
            [false, true, false, false]
        );
        let public = "-----BEGIN CERTIFICATE-----";
        assert_eq!(
            hidden(&[public, "MIIabc", &format!("// {label}")]),
            [false; 3]
        );
    }

    #[test]
    fn a_text_is_worked_out_from_what_changed_in_it() {
        let old: String = (1..=30).map(|n| format!("{n}\n")).collect();
        let new = old.replace("\n2\n", "\n2\n2b\n").replace("\n20\n", "\n");
        let new = new.replace("1\n2\n", "2\n");
        let head = "diff --git a/a b/a\n--- a/a\n+++ b/a\n";
        let change = FileChange::between("a", Some(&old), Some(&new)).unwrap();
        let section = format!("{head}{}\\ No newline at end of file\n", change.text);
        assert_eq!(lines_changed_in(&section), 3);
        let after = new.replace('\n', "\r\n");
        assert_eq!(text_before(&section, Some(&after)), Some(Some(old)));
        assert_eq!(text_before(&section, Some("another\ntext\n")), None);
        assert_eq!(text_before(&section, None), None);
        let added =
            "diff --git a/a b/a\nnew file mode 100644\n--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+x\n";
        assert_eq!(text_before(added, Some("x\n")), Some(None));
        let gone = format!("{head}@@ -1,2 +0,0 @@\n-x\n-- y\n");
        assert_eq!(text_before(&gone, None), Some(Some("x\n- y\n".into())));
        let head = "diff --git a/a b/a\n";
        let mode = format!("{head}old mode 100644\nnew mode 100755\n");
        assert_eq!(text_before(&mode, Some("x")), Some(Some("x".into())));
        assert_eq!(files_of(&mode)[0].text, "[file mode is now 100755]\n");
        let empty = format!("{head}deleted file mode 100644\nindex 1..0\n");
        assert_eq!(text_before(&empty, None), Some(Some(String::new())));
        let picture = format!("{head}Binary files a/a and b/a differ\n");
        assert_eq!(text_before(&picture, None), None);
    }

    #[test]
    fn a_moved_file_is_shown_once_with_what_is_different_in_it() {
        let text: String = (0..50).map(|n| format!("line {n}\n")).collect();
        let file = |path: &str, before: Option<&str>, after: Option<&str>| {
            let [before, after] = [before, after].map(|text| text.map(str::to_string));
            FileChange::of_texts(path, Texts { before, after }).unwrap()
        };
        let edited = text.replace("line 7\n", "line seven\n");
        let moved = |new: &str| {
            RealGitDiff::of(vec![
                file("old/a.rs", Some(&text), None),
                file("b.rs", None, Some("something else\n")),
                file("new/a.rs", None, Some(new)),
            ])
        };
        let card = moved(&edited).unwrap();
        assert_eq!(card.file_path, "b.rs, old/a.rs → new/a.rs");
        assert_eq!((card.additions, card.deletions), (2, 1));
        let seen = card.for_judge();
        assert!(seen.contains("--- old/a.rs → new/a.rs (+1 / -1)") && !seen.contains("line 20"));
        let seen = moved(&text).unwrap().for_judge();
        assert!(seen.contains("[moved, nothing else changed]"), "{seen}");

        // Moved in one call and changed in the next, then taken back.
        let mut turn = RealGitDiff::of(vec![
            file("a", Some(&text), None),
            file("b", None, Some(&text)),
        ]);
        assert_eq!(turn.as_ref().unwrap().file_path, "a → b");
        let next = RealGitDiff::of(vec![file("b", Some(&text), Some(&edited))]);
        RealGitDiff::merge(&mut turn, next);
        let card = turn.as_ref().unwrap();
        assert_eq!((card.additions, card.deletions), (1, 1));
        let back = vec![file("a", None, Some(&text)), file("b", Some(&edited), None)];
        RealGitDiff::merge(&mut turn, RealGitDiff::of(back));
        assert!(turn.is_none());
    }

    #[test]
    fn a_later_note_does_not_take_the_place_of_lines() {
        let new: String = (0..200).map(|n| format!("line {n}\n")).collect();
        for note in [SAME_LINES, "[file mode is now 100755]"] {
            let mut turn = RealGitDiff::of(vec![change(None, Some(&new))]);
            let next = RealGitDiff::of(vec![FileChange::noted("a", note)]);
            RealGitDiff::merge(&mut turn, next);
            let file = &turn.unwrap().files[0];
            assert_eq!((file.kind, file.additions), (FileKind::New, 200), "{note}");
            assert!(file.texts.is_some());
        }
    }

    #[test]
    fn a_later_call_that_only_knows_the_last_commit_adds_nothing_older() {
        let (committed, mine) = ("a\n", "a\nmine\n");
        let mut turn = RealGitDiff::of(vec![change(Some(mine), Some("a\nmine\n1\n"))]);
        let mut later = change(Some(committed), Some("a\nmine\n1\n2\n"));
        later.has_older = true;
        RealGitDiff::merge(&mut turn, RealGitDiff::of(vec![later]));
        let file = &turn.unwrap().files[0];
        assert_eq!((file.additions, file.has_older), (2, false));
        assert_eq!(file.texts.as_ref().unwrap().before.as_deref(), Some(mine));
    }

    #[test]
    fn what_a_later_call_took_back_is_no_change() {
        let lines = |has_older: bool| {
            let mut file = FileChange::new("a", false);
            (file.text, file.additions) = ("@@ -1,0 +2,1 @@\n+x\n".to_string(), 1);
            file.has_older = has_older;
            RealGitDiff::of(vec![file])
        };
        let back = |kind| {
            let mut file = FileChange::noted("a", CHANGED_UNSEEN);
            (file.kind, file.has_older, file.is_taken_back) = (kind, true, true);
            RealGitDiff::of(vec![file])
        };
        let mut turn = lines(false);
        RealGitDiff::merge(&mut turn, back(FileKind::Changed));
        assert!(turn.is_none());
        // The change of the person went with it.
        let mut turn = lines(true);
        RealGitDiff::merge(&mut turn, back(FileKind::Changed));
        let file = &turn.unwrap().files[0];
        assert_eq!(
            (file.text.trim_end(), file.has_older),
            (CHANGED_UNSEEN, true)
        );
        let mut turn = lines(false);
        turn.as_mut().unwrap().files[0].kind = FileKind::New;
        RealGitDiff::merge(&mut turn, back(FileKind::Deleted));
        assert!(turn.is_none());
        // It lay there before the turn, so it is not back where it was.
        let mut turn = lines(false);
        turn.as_mut().unwrap().files[0].kind = FileKind::New;
        RealGitDiff::merge(&mut turn, back(FileKind::Changed));
        assert!(turn.is_some());
    }

    #[test]
    fn what_the_person_had_changed_is_not_forgotten_between_two_calls() {
        let first = |kind| {
            let mut file = change(Some("one\nmine\n"), Some("one\nmine\n1\n"));
            (file.kind, file.is_exact) = (kind, true);
            Some(RealGitDiff::of(vec![file]).unwrap())
        };
        // It was saved in a form that is no text for Mirk.
        let unreadable = |has_older: bool| {
            let mut file = FileChange::new("a", true);
            (file.text, file.additions) = ("@@ -1,0 +2,3 @@\n+x\n+y\n+z\n".to_string(), 3);
            file.has_older = has_older;
            RealGitDiff::of(vec![file])
        };
        let back = || {
            let mut file = FileChange::noted("a", CHANGED_UNSEEN);
            (file.has_older, file.is_taken_back) = (true, true);
            RealGitDiff::of(vec![file])
        };
        let mut turn = first(FileKind::Changed);
        RealGitDiff::merge(&mut turn, unreadable(true));
        assert!(turn.as_ref().unwrap().files[0].has_older);
        RealGitDiff::merge(&mut turn, back());
        assert!(turn.is_some(), "the lines of the person are gone");
        // Nobody had changed this one.
        let mut turn = first(FileKind::Changed);
        RealGitDiff::merge(&mut turn, unreadable(false));
        RealGitDiff::merge(&mut turn, back());
        assert!(turn.is_none());
        let mut turn = first(FileKind::New);
        RealGitDiff::merge(&mut turn, unreadable(true));
        assert!(!turn.unwrap().files[0].has_older);
    }

    #[test]
    fn what_is_told_of_the_last_commit_takes_the_place_of_lines() {
        let lines = |kind, additions: usize, has_older: bool| {
            let mut file = FileChange::new("a", has_older);
            file.text = format!("@@ -1,0 +2,{additions} @@\n{}", "+x\n".repeat(additions));
            (file.kind, file.additions, file.has_older) = (kind, additions, has_older);
            RealGitDiff::of(vec![file])
        };
        // The same lines once more, and one more.
        let mut turn = lines(FileKind::Changed, 1, false);
        RealGitDiff::merge(&mut turn, lines(FileKind::Changed, 2, true));
        assert_eq!(turn.unwrap().files[0].additions, 2);
        // This call committed what the first one did, so its lines come on top.
        let mut turn = lines(FileKind::Changed, 1, false);
        RealGitDiff::merge(&mut turn, lines(FileKind::Changed, 2, false));
        assert_eq!(turn.unwrap().files.len(), 2);
    }

    #[test]
    fn a_text_that_is_cut_twice_says_how_much_is_missing() {
        let once = excerpt(&"+x\n".repeat(9_000), 0);
        assert_eq!(left_out_in(once.trim_end()), Some(9_000));
        assert_eq!(excerpt(&once, 0), once);
    }

    #[test]
    fn deleted_and_binary_files_are_named() {
        let raw = "diff --git a/x.rs b/x.rs\ndeleted file mode 100644\n--- a/x.rs\n+++ /dev/null\n\
                   @@ -1 +0,0 @@\n-gone\ndiff --git a/p.png b/p.png\nBinary files a/p.png and b/p.png differ\n";
        let diff = parse_git_diff_output(raw).unwrap();
        assert_eq!(diff.file_path, "x.rs, p.png");
        assert!(diff.for_judge().contains(CHANGED_UNSEEN));
    }

    fn change(before: Option<&str>, after: Option<&str>) -> FileChange {
        let texts = Texts {
            before: before.map(str::to_string),
            after: after.map(str::to_string),
        };
        FileChange::of_texts("a", texts).unwrap()
    }

    #[test]
    fn the_card_and_the_judge_get_what_they_got() {
        let new: String = (0..10_000).map(|n| format!("line {n}\n")).collect();
        let diff = RealGitDiff::of(vec![change(None, Some(&new))]).unwrap();
        assert_eq!((diff.lines.len(), diff.additions), (SHOWN_LINES, 10_000));
        assert!(diff.for_judge().len() < JUDGE_CHARS + 500);
    }

    #[test]
    fn ten_thousand_lines_from_git_are_all_there() {
        let long = "x".repeat(60);
        let lines: String = (0..10_000).map(|n| format!("+{n} {long}\n")).collect();
        let raw = format!("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -0,0 +1,10000 @@\n{lines}");
        let diff = parse_git_diff_output(&raw).unwrap();
        assert_eq!(diff.files[0].text.lines().count(), 10_001);
        assert!(diff.files[0].text.contains("+9999 "));
        assert!(diff.for_judge().len() < JUDGE_CHARS + 500);
    }

    #[test]
    fn what_is_cut_says_so() {
        let new: String = (0..60_000).map(|n| format!("line {n}\n")).collect();
        let text = change(None, Some(&new)).text;
        let shown = text.lines().filter(|line| line.starts_with('+')).count();
        let last = text.lines().last().and_then(left_out_in);
        assert_eq!(last.map(|left_out| shown + left_out), Some(60_000));

        let text = change(None, Some(&format!("{}\n", "ş".repeat(5_000)))).text;
        assert!(text.ends_with("ş … (3001 more characters)\n"), "{text}");
        assert!(!change(None, Some("short\n")).text.contains('…'));
    }

    #[test]
    fn a_secret_at_the_cut_is_hidden() {
        let token = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
        for before in (MAX_LINE_CHARS - 45)..=MAX_LINE_CHARS {
            let line = format!("{} {token}\n", "x".repeat(before - 2));
            let text = change(None, Some(&line)).text;
            assert!(
                !text.contains("ghp_a1B2"),
                "{before}: {}",
                &text[text.len() - 90..]
            );
        }
    }

    #[test]
    fn new_stays_new_and_exact_is_lost_when_the_text_before_changes() {
        let exact = |file: FileChange| {
            let file = FileChange {
                is_exact: true,
                ..file
            };
            RealGitDiff::of(vec![file])
        };
        let merged = |first, last| {
            let mut turn = exact(first);
            RealGitDiff::merge(&mut turn, exact(last));
            let file = turn.unwrap().files.remove(0);
            (file.kind, file.is_exact)
        };
        let (one, two) = (Some("1\n"), Some("1\n2\n"));
        let new = merged(change(None, one), change(one, two));
        assert_eq!(new, (FileKind::New, true));
        let changed = merged(change(one, two), change(two, Some("1\n2\n3\n")));
        assert_eq!(changed, (FileKind::Changed, true));
        // The person wrote a line in between.
        let other = merged(
            change(one, two),
            change(Some("0\n1\n2\n"), Some("0\n1\n2\n3\n")),
        );
        assert_eq!(other, (FileKind::Changed, false));
        assert_eq!(
            merged(change(one, two), change(two, None)).0,
            FileKind::Deleted
        );
    }

    #[test]
    fn huge_files_are_not_compared_line_by_line() {
        let text = |lines: usize, end: &str| {
            let lines = (0..lines).map(|n| format!("line {n} {}\n", "x".repeat(90)));
            lines.collect::<String>() + end
        };
        let moved = |lines: usize| {
            let (old, new) = (text(lines, ""), text(lines, "end\n"));
            let mut files = vec![change(Some(&old), None), change(None, Some(&new))];
            files[1].path = "b".into();
            moves(&files).len()
        };
        assert_eq!((moved(100), moved(60_000)), (1, 0));
    }
}
