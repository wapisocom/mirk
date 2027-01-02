//! What the answers of a chat changed, kept for as long as the texts are there: one archive for each
//! answer. The lines are made, cleaned and numbered when somebody asks for them.

use crate::file_swap::{Content, Swap};
use crate::session_importer::visible;
use crate::turn_diff::{
    is_same, left_out_in, moves, with_both, FileChange, Move, RealGitDiff, Texts, CHANGED_UNSEEN,
    GONE_UNSEEN, NEW_UNSEEN, SAME_LINES,
};
use mirk_core::file_changes::{FileKind, SavedFile};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

/// Files of one answer that get a row.
pub const MOST_FILES: usize = 5_000;
/// Kept of a file before or after an answer, and of all files of an answer.
pub const MOST_OF_A_SIDE: usize = 2 * 1024 * 1024;
pub const MOST_OF_ALL: usize = 64 * 1024 * 1024;
/// Given to the page of one file.
const MOST_LINES: usize = 50_000;
/// More than all lines of a file that is kept.
const MOST_CHARS: usize = 5 * 1024 * 1024;

pub const GONE: &str =
    "The changed lines are gone; the list stays. Mirk keeps them for 30 days, or \
                    shorter when there is no room.";

/// The texts of each file that are kept. The others keep the lines that are different.
fn kept(diff: &RealGitDiff) -> Vec<Option<&Texts>> {
    let mut room = MOST_OF_ALL;
    let files = diff.files.iter().map(|file| {
        let texts = file.texts.as_deref()?;
        let sizes = [&texts.before, &texts.after].map(|text| text.as_ref().map_or(0, String::len));
        let size = sizes[0] + sizes[1];
        if sizes.iter().any(|size| *size > MOST_OF_A_SIDE) || size > room {
            return None;
        }
        room -= size;
        Some(texts)
    });
    files.collect()
}

/// Tells one text from another. How the lines end does not count.
fn sum(text: &str) -> i64 {
    let mut sum = Sha256::new();
    for line in text.lines() {
        sum.update(line);
        sum.update("\n");
    }
    first_of(sum.finalize().into())
}

/// The same for any file. Of one without text every byte counts.
pub fn sum_of(bytes: &[u8]) -> i64 {
    match text_in(bytes) {
        Some(text) => sum(text),
        None => first_of(Sha256::digest(bytes).into()),
    }
}

/// `None`: it is no text for Mirk.
pub fn text_in(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok();
    text.filter(|text| !text.contains('\0'))
}

fn first_of(sum: [u8; 32]) -> i64 {
    let [a, b, c, d, e, f, g, h, ..] = sum;
    i64::from_be_bytes([a, b, c, d, e, f, g, h])
}

fn number(lines: usize) -> Option<u32> {
    u32::try_from(lines).ok()
}

/// The rows of a change. `nr` is the place in `diff.files`.
pub fn rows_of(diff: &RealGitDiff) -> Vec<SavedFile> {
    let kept = kept(diff);
    let rows = diff.files.iter().zip(&kept).enumerate();
    let rows = rows.map(|(nr, (file, texts))| {
        let note = file.text.trim_end();
        let is_known =
            !file.has_older && ![NEW_UNSEEN, CHANGED_UNSEEN, GONE_UNSEEN].contains(&note);
        let sum_of = |text: &Option<String>| text.as_deref().map(sum);
        SavedFile {
            nr: nr as u32,
            path: visible(&file.path),
            kind: file.kind,
            from_nr: None,
            additions: number(file.additions).filter(|_| is_known),
            deletions: number(file.deletions).filter(|_| is_known),
            sums: texts.map_or([None, None], |t| [sum_of(&t.before), sum_of(&t.after)]),
            is_exact: file.is_exact && texts.is_some(),
            has_older: file.has_older,
        }
    });
    let mut rows: Vec<SavedFile> = rows.collect();
    for Move { from, to, file } in moves(&diff.files) {
        if kept[from].is_none() || kept[to].is_none() {
            continue;
        }
        let row = &mut rows[to];
        (row.kind, row.from_nr) = (FileKind::Moved, Some(from as u32));
        (row.additions, row.deletions) = (number(file.additions), number(file.deletions));
    }
    rows
}

/// How many files the list shows: the old name of a moved one does not count, nor does a path twice.
pub fn count(files: &[SavedFile]) -> u32 {
    let old: HashSet<u32> = files.iter().filter_map(|file| file.from_nr).collect();
    let files = files.iter().filter(|file| !old.contains(&file.nr));
    let paths: HashSet<&str> = files.map(|file| file.path.as_str()).collect();
    paths.len() as u32
}

/// Leaves out what is behind the last row that is kept, and of a moved file both names or none.
pub fn cut(files: &mut Vec<SavedFile>) {
    if files.len() <= MOST_FILES {
        return;
    }
    let is_kept = |nr: u32| (nr as usize) < MOST_FILES;
    let gone = files.split_off(MOST_FILES);
    let old: HashSet<u32> = gone.iter().filter_map(|file| file.from_nr).collect();
    files.retain(|file| !old.contains(&file.nr) && file.from_nr.is_none_or(is_kept));
}

/// The rows of files that Mirk itself writes. `names`: how the chat calls them.
pub fn rows_of_swaps(swaps: &[Swap], names: &[String]) -> Vec<SavedFile> {
    let rows = swaps.iter().zip(names).zip(0..);
    let rows = rows.map(|((swap, name), nr)| {
        let sides = [&swap.before, &swap.after].map(|side| side.as_ref().map(|now| &*now.bytes));
        let kind = match sides {
            [None, _] => FileKind::New,
            [_, None] => FileKind::Deleted,
            _ => FileKind::Changed,
        };
        let is_text = sides.iter().flatten().all(|bytes| text_in(bytes).is_some());
        let lines = is_text.then(|| {
            let [before, after] = sides.map(|bytes| bytes.and_then(text_in).map(str::to_string));
            let change = FileChange::of_texts(name, Texts { before, after });
            change.map_or((0, 0), |change| (change.additions, change.deletions))
        });
        SavedFile {
            nr,
            path: visible(name),
            kind,
            from_nr: None,
            additions: lines.and_then(|(added, _)| number(added)),
            deletions: lines.and_then(|(_, deleted)| number(deleted)),
            sums: sides.map(|bytes| bytes.map(sum_of)),
            is_exact: true,
            has_older: false,
        }
    });
    rows.collect()
}

fn options() -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(1))
}

const PROGRAM: u32 = 0o755;

/// Writes the archive that belongs to [`rows_of_swaps`], with everything that is in the files.
pub fn write_swaps(swaps: &[Swap], to: impl Write + Seek) -> anyhow::Result<()> {
    let mut archive = ZipWriter::new(to);
    for (nr, swap) in swaps.iter().enumerate() {
        for (what, side) in SIDES.into_iter().zip([&swap.before, &swap.after]) {
            let Some(content) = side else { continue };
            let mode = if content.is_program { PROGRAM } else { 0o644 };
            let options = options()
                .unix_permissions(mode)
                .large_file(content.bytes.len() as u64 >= u64::from(u32::MAX));
            archive.start_file(format!("{nr}/{what}"), options)?;
            archive.write_all(&content.bytes)?;
        }
        let sides = [&swap.before, &swap.after].into_iter().flatten();
        if sides
            .clone()
            .any(|content| text_in(&content.bytes).is_none())
        {
            let note = match (&swap.before, &swap.after) {
                (None, _) => NEW_UNSEEN,
                (_, None) => GONE_UNSEEN,
                _ => CHANGED_UNSEEN,
            };
            archive.start_file(format!("{nr}/lines"), options())?;
            archive.write_all(note.as_bytes())?;
        }
    }
    archive.finish()?;
    Ok(())
}

const SIDES: [&str; 2] = ["before", "after"];

/// Reads one archive after the other, byte for byte.
pub struct SavedBytes(Option<Archive>);

fn may_start(mode: Option<u32>) -> bool {
    mode.is_some_and(|mode| mode & 0o100 != 0)
}

impl SavedBytes {
    /// A missing or damaged archive has no files.
    pub fn open(archive: &Path) -> Self {
        let file = File::open(archive).ok();
        Self(file.and_then(|file| ZipArchive::new(BufReader::new(file)).ok()))
    }

    /// What was in a file before (`side` 0) or after the change. `None`: it is not in there.
    pub fn read(&mut self, nr: u32, side: usize) -> Option<Content> {
        let name = format!("{nr}/{}", SIDES[side]);
        let mut entry = self.0.as_mut()?.by_name(&name).ok()?;
        let mut bytes = Vec::new();
        // The checksum is compared at its end.
        entry.read_to_end(&mut bytes).ok()?;
        Some(Content {
            bytes,
            is_program: may_start(entry.unix_mode()),
        })
    }

    /// Whether the file could be started as a program on each side, for one that is on both.
    pub fn were_programs(&mut self, nr: u32) -> Option<[bool; 2]> {
        let archive = self.0.as_mut()?;
        let mut side = |side: &str| {
            let entry = archive.by_name(&format!("{nr}/{side}")).ok()?;
            Some(may_start(entry.unix_mode()))
        };
        Some([side(SIDES[0])?, side(SIDES[1])?])
    }
}

/// Writes the archive that belongs to [`rows_of`]. No name of a project is a name in there.
pub fn write(diff: &RealGitDiff, to: impl Write + Seek) -> anyhow::Result<()> {
    let mut archive = ZipWriter::new(to);
    let options = options();
    let mut put = |nr: usize, what: &str, text: &str| -> anyhow::Result<()> {
        // Nobody noted its rights, but a file that begins like this is there to be started.
        let options = match text.starts_with("#!") {
            true => options.unix_permissions(PROGRAM),
            false => options,
        };
        archive.start_file(format!("{nr}/{what}"), options)?;
        Ok(archive.write_all(text.as_bytes())?)
    };
    let files = diff.files.iter().zip(kept(diff)).enumerate();
    for (nr, (file, texts)) in files.take(MOST_FILES) {
        let Some(texts) = texts else {
            put(nr, "lines", &file.text)?;
            continue;
        };
        for (what, text) in [("before", &texts.before), ("after", &texts.after)] {
            if let Some(text) = text {
                put(nr, what, text)?;
            }
        }
    }
    archive.finish()?;
    Ok(())
}

/// An answer. `archive: None`: its texts are gone or were never saved.
pub struct Turn {
    pub at: String,
    pub archive: Option<PathBuf>,
    pub files: Vec<SavedFile>,
}

/// A file as the list shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Listed {
    pub path: String,
    pub from: Option<String>,
    pub kind: FileKind,
    /// `None`: not known exactly.
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowKind {
    Same,
    Add,
    Del,
    /// Lines between two pieces, which are the same.
    Gap,
    /// Lines that are different and did not fit.
    Cut,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub kind: RowKind,
    /// The number of the line before and after, from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Changes that belong together: those of one answer, or of all of them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Part {
    pub at: String,
    pub notes: Vec<String>,
    pub lines: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileView {
    pub notes: Vec<String>,
    pub parts: Vec<Part>,
}

/// What all these answers together changed, each path once, in the order of the paths.
pub fn list(turns: &[Turn]) -> Vec<Listed> {
    let history = History::new(turns);
    let ends = history.links.iter();
    let mut files: Vec<Listed> = ends
        .filter_map(|(path, links)| history.end(path, links))
        .collect();
    // The moved files of one answer were found when it was saved.
    if turns.len() > 1 {
        history.find_moves(&mut files);
    }
    files
}

/// The lines of one file. `from`: its old name, as the list tells it. `None`: it is not in the list.
pub fn view(turns: &[Turn], path: &str, from: Option<&str>) -> Option<FileView> {
    let history = History::new(turns);
    let links = history.links.get(path)?;
    match from {
        Some(from) => Some(history.view_of_moved(history.links.get(from)?, links)),
        None => history.view(links),
    }
}

/// One change of a file.
#[derive(Clone, Copy)]
struct Link<'a> {
    turn: usize,
    file: &'a SavedFile,
}

impl Link<'_> {
    /// Only the ends of its lines or its mode are different.
    fn is_silent(&self) -> bool {
        let SavedFile {
            kind,
            additions,
            deletions,
            sums,
            ..
        } = self.file;
        *kind == FileKind::Changed
            && *sums == [None, None]
            && (*additions, *deletions) == (Some(0), Some(0))
    }
}

type Archive = ZipArchive<BufReader<File>>;

struct History<'a> {
    turns: &'a [Turn],
    /// The changes of each path, in the order of the answers.
    links: BTreeMap<&'a str, Vec<Link<'a>>>,
    /// The archives that were read. `None`: it is gone or damaged.
    open: RefCell<HashMap<usize, Option<Archive>>>,
}

impl<'a> History<'a> {
    fn new(turns: &'a [Turn]) -> Self {
        let mut links: BTreeMap<&str, Vec<Link>> = BTreeMap::new();
        for (turn, Turn { files, .. }) in turns.iter().enumerate() {
            for file in files {
                let link = Link { turn, file };
                links.entry(&file.path).or_default().push(link);
            }
        }
        for links in links.values_mut() {
            if links.iter().any(|link| !link.is_silent()) {
                links.retain(|link| !link.is_silent());
            }
        }
        Self {
            turns,
            links,
            open: RefCell::default(),
        }
    }

    fn with_archive<T>(
        &self,
        turn: usize,
        read: impl FnOnce(&mut Archive) -> Option<T>,
    ) -> Option<T> {
        /// A system can limit how many files are open.
        const MOST_OPEN: usize = 32;
        let mut open = self.open.borrow_mut();
        if open.len() >= MOST_OPEN && !open.contains_key(&turn) {
            open.clear();
        }
        let archive = open.entry(turn).or_insert_with(|| {
            let file = File::open(self.turns[turn].archive.as_ref()?).ok()?;
            ZipArchive::new(BufReader::new(file)).ok()
        });
        read(archive.as_mut()?)
    }

    fn is_there(&self, link: &Link) -> bool {
        self.with_archive(link.turn, |_| Some(())).is_some()
    }

    fn read(&self, link: &Link, what: &str) -> Option<String> {
        #[cfg(test)]
        tests::READS.with(|reads| reads.set(reads.get() + 1));
        self.with_archive(link.turn, |archive| {
            let entry = archive.by_name(&format!("{}/{what}", link.file.nr)).ok()?;
            let mut text = String::new();
            let most = MOST_CHARS as u64;
            // The checksum is compared at its end.
            entry.take(most).read_to_string(&mut text).ok()?;
            Some(text)
        })
    }

    /// What stood in the file before or after this change; the inner `None`: there was no such file.
    /// The outer one: nobody knows.
    fn side(&self, link: &Link, side: usize) -> Option<Option<String>> {
        match link.file.sums {
            [None, None] => None,
            sums if sums[side].is_none() => Some(None),
            _ => self.read(link, SIDES[side]).map(Some),
        }
    }

    /// What the changes come to, without what the person changed in between. `None`: a text is missing.
    fn together(&self, links: &[Link]) -> Option<Texts> {
        let mut before = self.side(links.first()?, 0)?;
        for pair in links.windows(2) {
            // With older changes in it, `before` is not what the last answer left.
            if pair[1].file.has_older || pair.iter().any(|link| link.file.sums == [None, None]) {
                return None;
            }
            if pair[0].file.sums[1] != pair[1].file.sums[0] {
                // As in `RealGitDiff::merge`.
                let (base, theirs) = (self.side(&pair[0], 1)?, self.side(&pair[1], 0)?);
                before = with_both(&base, &before, &theirs);
            }
        }
        let after = self.side(links.last()?, 1)?;
        Some(Texts { before, after })
    }

    /// The old name of a file that was moved and that no other answer changed.
    fn pair_of(&self, link: &Link) -> Option<&'a str> {
        let from = link.file.from_nr?;
        let turn = &self.turns[link.turn];
        let old = turn.files.iter().find(|file| file.nr == from)?;
        let is_alone = |path: &str| self.links.get(path).is_some_and(|links| links.len() == 1);
        (is_alone(&old.path) && is_alone(&link.file.path)).then_some(old.path.as_str())
    }

    /// Whether this is the old name in such a pair.
    fn is_old_name(&self, link: &Link) -> bool {
        let files = &self.turns[link.turn].files;
        let new = files.iter().find(|file| file.from_nr == Some(link.file.nr));
        new.is_some_and(|file| {
            let link = Link { file, ..*link };
            self.pair_of(&link).is_some()
        })
    }

    /// One file of the list. `None`: in the end nothing is different.
    fn end(&self, path: &str, links: &[Link]) -> Option<Listed> {
        let (first, last) = (links.first()?, links.last()?);
        let listed = |kind, additions, deletions| Listed {
            path: path.to_string(),
            from: None,
            kind,
            additions,
            deletions,
        };
        let own = |kind| listed(kind, first.file.additions, first.file.deletions);
        if links.len() == 1 && first.file.kind == FileKind::Moved {
            if let Some(from) = self.pair_of(first) {
                return Some(Listed {
                    from: Some(from.to_string()),
                    ..own(FileKind::Moved)
                });
            }
        } else if links.len() == 1 {
            let is_old_name = first.file.kind == FileKind::Deleted && self.is_old_name(first);
            return (!is_old_name).then(|| own(first.file.kind));
        }
        if let Some(texts) = self.together(links) {
            let change = FileChange::of_texts(path, texts)?;
            let is_known = !first.file.has_older;
            let numbers = [change.additions, change.deletions];
            let numbers = numbers.map(|lines| number(lines).filter(|_| is_known));
            // What the person wrote into it since does not make it older than the chat.
            let kind = match (first.file.kind, change.kind) {
                (FileKind::New | FileKind::Moved, FileKind::Changed) => FileKind::New,
                (_, kind) => kind,
            };
            return Some(listed(kind, numbers[0], numbers[1]));
        }
        let kind = match (first.file.kind, last.file.kind) {
            (FileKind::New | FileKind::Moved, FileKind::Deleted) => return None,
            (FileKind::New | FileKind::Moved, _) => FileKind::New,
            (_, FileKind::Deleted) => FileKind::Deleted,
            _ => FileKind::Changed,
        };
        Some(listed(kind, None, None))
    }

    /// Files that one answer deleted and another one made again elsewhere.
    fn find_moves(&self, files: &mut Vec<Listed>) {
        /// Of more on one side only those with the same text are read.
        const MOST: usize = 20;
        let sum_of = |file: &Listed| {
            let links = &self.links[file.path.as_str()];
            match file.kind {
                FileKind::New => links.last()?.file.sums[1],
                FileKind::Deleted => links.first()?.file.sums[0],
                _ => None,
            }
        };
        let of = |kind| {
            let files = files.iter().filter(move |file| file.kind == kind);
            files.filter_map(|file| Some((file.path.clone(), sum_of(file)?)))
        };
        let mut sides = [FileKind::Deleted, FileKind::New].map(|kind| of(kind).collect::<Vec<_>>());
        if sides.iter().any(|side| side.len() > MOST) {
            let sums = sides.each_ref().map(|side| {
                let sums = side.iter().map(|(_, sum)| *sum);
                sums.collect::<HashSet<i64>>()
            });
            sides[0].retain(|(_, sum)| sums[1].contains(sum));
            sides[1].retain(|(_, sum)| sums[0].contains(sum));
        }
        if sides.iter().any(Vec::is_empty) {
            return;
        }
        let mut room = MOST_OF_ALL;
        let mut read = Vec::new();
        for (path, _) in sides.into_iter().flatten() {
            let Some(texts) = self.together(&self.links[path.as_str()]) else {
                continue;
            };
            let size =
                [&texts.before, &texts.after].map(|text| text.as_ref().map_or(0, String::len));
            let Some(left) = room.checked_sub(size[0] + size[1]) else {
                break;
            };
            room = left;
            let mut file = FileChange::new(&path, false);
            (file.path, file.texts) = (path, Some(Box::new(texts)));
            read.push(file);
        }
        for Move { from, to, file } in moves(&read) {
            files.retain(|listed| listed.path != read[from].path);
            if let Some(listed) = files.iter_mut().find(|listed| listed.path == read[to].path) {
                *listed = Listed {
                    path: read[to].path.clone(),
                    from: Some(read[from].path.clone()),
                    kind: FileKind::Moved,
                    additions: number(file.additions),
                    deletions: number(file.deletions),
                };
            }
        }
    }

    fn view_of_moved(&self, old: &[Link], new: &[Link]) -> FileView {
        let texts = || {
            Some(Texts {
                before: self.together(old)?.before,
                after: self.together(new)?.after,
            })
        };
        let last = old.iter().chain(new).map(|link| link.turn).max();
        match (texts(), last) {
            (Some(texts), Some(last)) => {
                let text =
                    text_of(&texts).unwrap_or_else(|| "[moved, nothing else changed]".into());
                let part = self.part(last, &text, false, &mut { MOST_LINES });
                FileView {
                    notes: Vec::new(),
                    parts: vec![part],
                }
            }
            _ => FileView {
                notes: vec![GONE.to_string()],
                parts: Vec::new(),
            },
        }
    }

    /// All changes of a file in one part. The outer `None`: that is not possible; the inner one: in the
    /// end nothing is different.
    fn view_together(&self, links: &[Link], room: &mut usize) -> Option<Option<Part>> {
        let texts = self.together(links).filter(|_| links.len() > 1)?;
        let (first, last) = (links.first()?, links.last()?);
        let text = text_of(&texts);
        Some(text.map(|text| self.part(last.turn, &text, first.file.has_older, room)))
    }

    fn view(&self, links: &[Link]) -> Option<FileView> {
        let mut room = MOST_LINES;
        if let Some(part) = self.view_together(links, &mut room) {
            // Without a difference it is not in the list either.
            return part.map(|part| FileView {
                notes: Vec::new(),
                parts: vec![part],
            });
        }
        let gone = links.iter().rposition(|link| !self.is_there(link));
        let gone = gone.map_or(0, |at| at + 1);
        let links = &links[gone..];
        let mut notes = Vec::new();
        match (gone, links) {
            (_, []) => notes.push(GONE.to_string()),
            (0, _) => {}
            (1, _) => {
                let note = "An older answer changed this file too. Its lines are gone.";
                notes.push(note.to_string());
            }
            _ => notes.push(format!(
                "{gone} older answers changed this file too. Their lines are gone."
            )),
        }
        let together = (gone > 0).then(|| self.view_together(links, &mut room));
        if let Some(part) = together.flatten() {
            let parts = part.into_iter().collect();
            return Some(FileView { notes, parts });
        }
        let mut parts = Vec::new();
        if links.len() > 1 {
            let note =
                "Mirk cannot put these changes together, so they are shown answer by answer.";
            notes.push(note.to_string());
        }
        for link in links {
            let texts = self.together(&[*link]);
            let text = match &texts {
                Some(texts) => text_of(texts),
                None => self.read(link, "lines"),
            };
            parts.push(match text {
                Some(text) => self.part(link.turn, &text, link.file.has_older, &mut room),
                None => Part {
                    at: self.turns[link.turn].at.clone(),
                    notes: vec![GONE.to_string()],
                    lines: Vec::new(),
                },
            });
        }
        Some(FileView { notes, parts })
    }

    fn part(&self, turn: usize, text: &str, has_older: bool, room: &mut usize) -> Part {
        let (mut notes, lines) = rows(text, room);
        if has_older {
            let note =
                "This file had changes before this answer that were not committed. They are \
                        in here too.";
            notes.insert(0, note.to_string());
        }
        Part {
            at: self.turns[turn].at.clone(),
            notes,
            lines,
        }
    }
}

/// The lines that are different, with their places. `None`: no line is.
fn text_of(texts: &Texts) -> Option<String> {
    let (before, after) = (texts.before.as_deref(), texts.after.as_deref());
    if let Some(file) = FileChange::lines_between("", before, after, MOST_CHARS) {
        return Some(file.text);
    }
    if is_same(before, after) {
        return None;
    }
    let note = match before {
        None => "[new file, empty]",
        Some(_) => "[deleted, it was empty]",
    };
    Some(note.to_string())
}

/// Reads the text of a [`FileChange`]: notes, and lines with their numbers. `room`: for how many.
fn rows(text: &str, room: &mut usize) -> (Vec<String>, Vec<Row>) {
    let (mut notes, mut rows) = (Vec::new(), Vec::new());
    let skip = |kind, lines: usize| Row {
        kind,
        old: None,
        new: None,
        skipped: number(lines),
        text: None,
    };
    // The numbers of the next line on both sides. `None`: behind lines that were left out.
    let mut next = Some((1, 1));
    let mut too_many = 0;
    for line in text.lines() {
        if let Some((old, new)) = place_in(line) {
            if let Some((_, last)) = next.filter(|(_, last)| new > *last) {
                rows.push(skip(RowKind::Gap, (new - last) as usize));
            }
            next = Some((old, new));
        } else if let Some(lines) = left_out_in(line) {
            if too_many > 0 {
                too_many += lines;
            } else {
                rows.push(skip(RowKind::Cut, lines));
            }
            next = None;
        } else if line.starts_with('[') {
            notes.push(sentence(line));
        } else if let Some((mark, text)) = line.split_at_checked(1) {
            let kind = match mark {
                "+" => RowKind::Add,
                "-" => RowKind::Del,
                " " => RowKind::Same,
                // "\ No newline at end of file"
                _ => continue,
            };
            if *room == 0 {
                too_many += 1;
                continue;
            }
            *room -= 1;
            let (old, new) = (kind != RowKind::Add, kind != RowKind::Del);
            rows.push(Row {
                kind,
                old: next.filter(|_| old).map(|(line, _)| line),
                new: next.filter(|_| new).map(|(_, line)| line),
                skipped: None,
                text: Some(visible(text)),
            });
            next = next.map(|(a, b)| (a + u32::from(old), b + u32::from(new)));
        }
    }
    if too_many > 0 {
        while rows.last().is_some_and(|row| row.kind == RowKind::Gap) {
            rows.pop();
        }
        rows.push(skip(RowKind::Cut, too_many));
    }
    (notes, rows)
}

/// The first lines of a piece, from `@@ -1,2 +3,4 @@`. An empty side names the line before it.
fn place_in(line: &str) -> Option<(u32, u32)> {
    let mut sides = line.strip_prefix("@@ -")?.split(' ');
    let place = |side: &str| -> Option<u32> {
        let (start, count) = side.split_once(',').unwrap_or((side, "1"));
        Some(start.parse::<u32>().ok()? + u32::from(count == "0"))
    };
    let old = place(sides.next()?)?;
    let new = place(sides.next()?.strip_prefix('+')?)?;
    Some((old, new))
}

/// What a note in the place of lines says to a person.
fn sentence(note: &str) -> String {
    let why =
        "Its lines are not known: it is not a text file, it is very large, or it is one of very \
               many.";
    match note {
        NEW_UNSEEN => format!("This file is new. {why}"),
        CHANGED_UNSEEN => format!("This file was changed. {why}"),
        GONE_UNSEEN => "This file was deleted. Its lines are not known.".to_string(),
        "[new file, empty]" => "This file is new and empty.".to_string(),
        "[deleted, it was empty]" => "This file was deleted. It was empty.".to_string(),
        SAME_LINES => "Only the line ends are different.".to_string(),
        "[moved, nothing else changed]" => {
            "This file was moved. Nothing else is different.".to_string()
        }
        _ => {
            let note = note.trim_matches(['[', ']']);
            match note.strip_prefix("file mode is now ") {
                Some(mode) => format!("Only the file mode is different ({}).", visible(mode)),
                None => visible(note),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Cursor;

    thread_local! {
        /// How many texts were read from archives.
        pub(super) static READS: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn a_move_is_never_cut_in_half() {
        let row = |nr: usize, from: Option<usize>| SavedFile {
            nr: nr as u32,
            from_nr: from.map(|nr| nr as u32),
            path: format!("{nr:05}"),
            ..Default::default()
        };
        let mut few = vec![row(0, None), row(1, Some(0))];
        cut(&mut few);
        assert_eq!(few.len(), 2);
        let mut files: Vec<_> = (0..MOST_FILES + 2).map(|nr| row(nr, None)).collect();
        files[3].from_nr = Some(2);
        files[MOST_FILES].from_nr = Some(0);
        files[7].from_nr = Some(MOST_FILES as u32 + 1);
        cut(&mut files);
        assert_eq!(files.len(), MOST_FILES - 2);
        let has = |nr: u32| files.iter().any(|file| file.nr == nr);
        assert_eq!([0, 2, 3, 7].map(has), [false, true, true, false]);
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let folder = std::env::temp_dir().join(format!("mirk-s-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&folder).unwrap();
            Self(folder)
        }

        /// Saves what an answer changed, as the daemon does.
        fn turn(&self, diff: &RealGitDiff) -> Turn {
            let archive = self
                .0
                .join(format!("{}.zip", uuid::Uuid::new_v4().simple()));
            write(diff, File::create(&archive).unwrap()).unwrap();
            Turn {
                at: "2027-01-01T10:00:00+00:00".into(),
                archive: Some(archive),
                files: rows_of(diff),
            }
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn change(path: &str, before: Option<&str>, after: Option<&str>) -> FileChange {
        let texts = Texts {
            before: before.map(str::to_string),
            after: after.map(str::to_string),
        };
        FileChange::of_texts(path, texts).expect("nothing is different")
    }

    fn diff(files: Vec<FileChange>) -> RealGitDiff {
        RealGitDiff::of(files).unwrap()
    }

    fn numbered(lines: std::ops::Range<usize>) -> String {
        lines.map(|n| format!("line {n}\n")).collect()
    }

    fn listed(turns: &[Turn]) -> Vec<(String, FileKind, Option<u32>, Option<u32>)> {
        let files = list(turns).into_iter();
        files
            .map(|file| (file.path, file.kind, file.additions, file.deletions))
            .collect()
    }

    fn only_part(turns: &[Turn], path: &str) -> Part {
        let mut view = view(turns, path, None).unwrap();
        assert_eq!(view.parts.len(), 1, "{view:?}");
        view.parts.pop().unwrap()
    }

    /// Every number of a line must name that line in its text.
    fn assert_places(part: &Part, before: &str, after: &str) {
        let (before, after): (Vec<_>, Vec<_>) = (before.lines().collect(), after.lines().collect());
        for row in &part.lines {
            let Some(text) = &row.text else { continue };
            for (line, lines) in [(row.old, &before), (row.new, &after)] {
                if let Some(line) = line {
                    assert_eq!(lines[line as usize - 1], text, "{row:?}");
                }
            }
            let expected = match row.kind {
                RowKind::Add => (false, true),
                RowKind::Del => (true, false),
                _ => (true, true),
            };
            assert_eq!((row.old.is_some(), row.new.is_some()), expected, "{row:?}");
        }
    }

    #[test]
    fn what_is_written_is_read_byte_for_byte() {
        let folder = Folder::new();
        let texts = [
            ("crlf.txt", Some("one\r\ntwo\r\n"), Some("one\r\n2\r\n")),
            ("no-end.txt", Some("one\ntwo"), Some("one\ntwo\nthree")),
            ("empty.txt", None, Some("")),
            ("gone.txt", Some("bye\n"), None),
            ("yeni şey+100%.rs", None, Some("ş → 1\n")),
        ];
        let files = texts.map(|(path, before, after)| change(path, before, after));
        let turn = [folder.turn(&diff(files.to_vec()))];
        let history = History::new(&turn);
        for (path, before, after) in texts {
            let link = &history.links[path][0];
            let side = |side| history.side(link, side).unwrap();
            assert_eq!(side(0).as_deref(), before, "{path}");
            assert_eq!(side(1).as_deref(), after, "{path}");
        }
        assert_eq!(
            only_part(&turn, "empty.txt").notes,
            ["This file is new and empty."]
        );
        assert_eq!(view(&turn, "../crlf.txt", None), None);
        assert_eq!(view(&turn, "", None), None);
    }

    #[test]
    fn a_script_comes_back_as_something_that_can_be_started() {
        let folder = Folder::new();
        let script = "#!/bin/sh\necho hi\n";
        let files = [
            change("run.sh", Some(script), None),
            change("a.txt", Some("# no script\n"), None),
        ];
        let turn = folder.turn(&diff(files.to_vec()));
        let mut saved = SavedBytes::open(turn.archive.as_deref().unwrap());
        let content = saved.read(0, 0).unwrap();
        assert_eq!(content.bytes, script.as_bytes());
        // Windows has no such right, and the archive does not say it there.
        assert_eq!(content.is_program, cfg!(unix));
        assert!(!saved.read(1, 0).unwrap().is_program);
        assert!(saved.read(0, 1).is_none());
    }

    #[test]
    fn a_side_that_is_too_large_keeps_its_lines() {
        let folder = Folder::new();
        let large = "x".repeat(MOST_OF_A_SIDE) + "\n";
        let file = change("large.txt", Some(&large), Some(&(large.clone() + "end\n")));
        let turn = [folder.turn(&diff(vec![file]))];
        assert_eq!(turn[0].files[0].sums, [None, None]);
        assert!(!turn[0].files[0].is_exact);
        let part = only_part(&turn, "large.txt");
        let added = part.lines.iter().find(|row| row.kind == RowKind::Add);
        assert_eq!(added.unwrap().text.as_deref(), Some("end"));
    }

    #[test]
    fn all_lines_come_back_with_their_numbers() {
        let folder = Folder::new();
        let before = numbered(1..400);
        let after = before
            .replace("line 1\n", "")
            .replace("line 200\n", "line 200\nnew\nnew too\n")
            .replace("line 399\n", "end\n");
        let new = numbered(0..10_000);
        let files = vec![
            change("a.txt", Some(&before), Some(&after)),
            change("gone.txt", Some(&before), None),
            change("new.txt", None, Some(&new)),
        ];
        let turn = [folder.turn(&diff(files))];
        let part = only_part(&turn, "a.txt");
        assert_places(&part, &before, &after);
        let gaps = part.lines.iter().filter(|row| row.kind == RowKind::Gap);
        let gaps: Vec<_> = gaps.map(|row| row.skipped.unwrap()).collect();
        let shown = part.lines.iter().filter(|row| row.new.is_some()).count();
        // Only the end of the file stands behind the last piece, and here that is one of the changes.
        assert_eq!(gaps.len(), 2);
        assert_eq!(
            gaps.iter().sum::<u32>() as usize + shown,
            after.lines().count()
        );

        let part = only_part(&turn, "new.txt");
        assert_eq!(part.lines.len(), 10_000);
        assert_places(&part, "", &new);
        let part = only_part(&turn, "gone.txt");
        assert_eq!(part.lines.len(), 399);
        assert_places(&part, &before, "");
    }

    #[test]
    fn too_many_lines_end_with_how_many_are_left_out() {
        let folder = Folder::new();
        let new = numbered(0..60_000);
        let turn = [folder.turn(&diff(vec![change("new.txt", None, Some(&new))]))];
        let lines = only_part(&turn, "new.txt").lines;
        assert_eq!(lines.len(), MOST_LINES + 1);
        let last = lines.last().unwrap();
        assert_eq!((last.kind, last.skipped), (RowKind::Cut, Some(10_000)));

        let text = "@@ -1,1 +1,1 @@\n+a\n[... 7 lines left out ...]\n+b\n@@ -9,0 +20,1 @@\n+c\n";
        let (_, lines) = rows(text, &mut { MOST_LINES });
        let seen: Vec<_> = lines
            .iter()
            .map(|row| (row.kind, row.new, row.skipped))
            .collect();
        let expected = [
            (RowKind::Add, Some(1), None),
            (RowKind::Cut, None, Some(7)),
            // Behind the gap nobody knows the number.
            (RowKind::Add, None, None),
            (RowKind::Add, Some(20), None),
        ];
        assert_eq!(seen, expected);
    }

    #[test]
    fn a_secret_in_a_copy_never_leaves_it() {
        let folder = Folder::new();
        let token = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
        let key = "-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJBAKj34GkxFhD9\n-----END RSA PRIVATE KEY-----\n";
        let before = format!("password = \"hunter2-hunter2\"\n{key}");
        let after = format!("token = \"{token}\"\n{key}a\u{202e}b\n");
        let file = change("config.toml", Some(&before), Some(&after));
        let turn = [folder.turn(&diff(vec![file]))];
        let shown = serde_json::to_string(&view(&turn, "config.toml", None)).unwrap();
        for secret in [token.as_str(), "hunter2", "MIIBOg", "\u{202e}"] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        assert!(shown.contains("a\u{fffd}b"), "{shown}");
        // The copy itself is what stood in the file.
        let history = History::new(&turn);
        let link = &history.links["config.toml"][0];
        assert_eq!(
            history.side(link, 1).unwrap().as_deref(),
            Some(after.as_str())
        );
    }

    #[test]
    fn a_colour_code_in_a_file_stays_in_sight() {
        let folder = Folder::new();
        let file = change("log.txt", None, Some("\u{1b}[31mred\u{1b}[0m\n"));
        let turn = [folder.turn(&diff(vec![file]))];
        let text = only_part(&turn, "log.txt").lines.remove(0).text;
        assert_eq!(text.as_deref(), Some("\u{fffd}[31mred\u{fffd}[0m"));
    }

    #[test]
    fn a_damaged_archive_is_as_good_as_gone() {
        let folder = Folder::new();
        let new = numbered(0..500);
        let turn = [folder.turn(&diff(vec![change("a.txt", None, Some(&new))]))];
        let archive = turn[0].archive.as_ref().unwrap();
        let whole = std::fs::read(archive).unwrap();
        let mut wrong = whole.clone();
        wrong[60] ^= 0xff;
        for bytes in [&whole[..whole.len() / 2], &wrong, b""] {
            std::fs::write(archive, bytes).unwrap();
            let view = view(&turn, "a.txt", None).unwrap();
            let notes = view
                .notes
                .iter()
                .chain(view.parts.iter().flat_map(|part| &part.notes));
            assert_eq!(notes.collect::<Vec<_>>(), [GONE]);
            assert_eq!(
                listed(&turn),
                [("a.txt".into(), FileKind::New, Some(500), Some(0))]
            );
        }
    }

    #[test]
    fn a_path_is_listed_once() {
        let mut files = vec![
            change("a.txt", Some("1\n"), None),
            change("a.txt", None, Some("2\n")),
            change("b.txt", None, Some("2\n")),
        ];
        files[2].path = "b\u{200b}.txt".into();
        let rows = rows_of(&RealGitDiff {
            files: files.clone(),
            ..diff(files)
        });
        assert_eq!(rows[2].path, "b\u{fffd}.txt");
        assert_eq!(count(&rows), 2);
    }

    #[test]
    fn a_moved_file_is_one_file_with_its_old_name() {
        let folder = Folder::new();
        let old = numbered(0..50);
        let new = old.replace("line 7\n", "line seven\n");
        let files = vec![
            change("src/old.rs", Some(&old), None),
            change("src/new.rs", None, Some(&new)),
            change("z.txt", None, Some("z\n")),
        ];
        let diff = diff(files);
        assert_eq!(count(&rows_of(&diff)), 2);
        let turn = [folder.turn(&diff)];
        let files = list(&turn);
        assert_eq!(files.len(), 2, "{files:?}");
        assert_eq!(files[0].from.as_deref(), Some("src/old.rs"));
        assert_eq!((files[0].additions, files[0].deletions), (Some(1), Some(1)));
        let view = view(&turn, "src/new.rs", Some("src/old.rs")).unwrap();
        assert_places(&view.parts[0], &old, &new);
        let changed = view.parts[0]
            .lines
            .iter()
            .filter(|row| row.kind != RowKind::Same);
        assert_eq!(changed.filter(|row| row.text.is_some()).count(), 2);
    }

    #[test]
    fn moved_twice_is_one_file() {
        let folder = Folder::new();
        let text = numbered(0..50);
        let step = |from: &str, to: &str| {
            let files = vec![
                change(from, Some(&text), None),
                change(to, None, Some(&text)),
            ];
            folder.turn(&diff(files))
        };
        let turns = [step("a.txt", "b.txt"), step("b.txt", "c.txt")];
        let files = list(&turns);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(
            (files[0].path.as_str(), files[0].from.as_deref()),
            ("c.txt", Some("a.txt"))
        );
        assert_eq!((files[0].additions, files[0].deletions), (Some(0), Some(0)));
        let view = view(&turns, "c.txt", Some("a.txt")).unwrap();
        assert_eq!(
            view.parts[0].notes,
            ["This file was moved. Nothing else is different."]
        );
    }

    /// Numbers that look random and are the same on every run.
    fn numbers(mut seed: u64) -> impl FnMut(usize) -> usize {
        move |below| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963);
            (seed >> 33) as usize % below
        }
    }

    #[test]
    fn the_whole_chat_is_the_same_as_merging_every_call() {
        let folder = Folder::new();
        for seed in 0..8 {
            let mut next = numbers(seed);
            let mut files: BTreeMap<String, Option<String>> = BTreeMap::new();
            files.insert("f0".into(), Some(numbered(0..60)));
            files.insert("f1".into(), Some(numbered(0..60)));
            let mut merged = None;
            let mut turns = Vec::new();
            for turn in 0..30 {
                let mut changed = Vec::new();
                for _ in 0..=next(3) {
                    let path = format!("f{}", next(5));
                    let before = files.get(&path).cloned().flatten();
                    let after = match (&before, next(8)) {
                        (Some(_), 0) => None,
                        (Some(text), _) => {
                            let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
                            let at = next(lines.len().max(1)).min(lines.len());
                            match next(3) {
                                0 if !lines.is_empty() => drop(lines.remove(at)),
                                _ => lines.insert(at, format!("turn {turn} {}", next(1_000))),
                            }
                            Some(lines.iter().map(|line| format!("{line}\n")).collect())
                        }
                        (None, _) => Some(numbered(0..next(40) + 1)),
                    };
                    if changed.iter().any(|file: &FileChange| file.path == path) {
                        continue;
                    }
                    let texts = Texts {
                        before,
                        after: after.clone(),
                    };
                    changed.extend(FileChange::of_texts(&path, texts));
                    files.insert(path, after);
                }
                changed.sort_by(|a, b| a.path.cmp(&b.path));
                let Some(diff) = RealGitDiff::of(changed) else {
                    continue;
                };
                turns.push(folder.turn(&diff));
                RealGitDiff::merge(&mut merged, Some(diff));
            }
            let merged = merged.unwrap();
            let expected = [folder.turn(&merged)];
            assert_eq!(list(&turns), list(&expected), "seed {seed}");
            for file in list(&turns) {
                let lines = |turns: &[Turn]| {
                    let view = view(turns, &file.path, file.from.as_deref()).unwrap();
                    view.parts
                        .into_iter()
                        .flat_map(|part| part.lines)
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    lines(&turns),
                    lines(&expected),
                    "seed {seed}, {}",
                    file.path
                );
            }
        }
    }

    #[test]
    fn what_the_person_changed_in_between_is_not_counted() {
        let folder = Folder::new();
        let start = numbered(0..30);
        let first = start.replace("line 3\n", "by the agent\n");
        let own = first.replace("line 20\n", "by the person\nand more\n");
        let second = own.replace("line 28\n", "by the agent too\n");
        let turns = [
            folder.turn(&diff(vec![change("a", Some(&start), Some(&first))])),
            folder.turn(&diff(vec![change("a", Some(&own), Some(&second))])),
        ];
        assert_eq!(
            listed(&turns),
            [("a".into(), FileKind::Changed, Some(2), Some(2))]
        );
        let part = only_part(&turns, "a");
        let added = part.lines.iter().filter(|row| row.kind == RowKind::Add);
        let added: Vec<_> = added.map(|row| row.text.as_deref().unwrap()).collect();
        assert_eq!(added, ["by the agent", "by the agent too"]);
    }

    #[test]
    fn changed_and_changed_back_is_no_change() {
        let folder = Folder::new();
        let turn = |before, after| folder.turn(&diff(vec![change("a", before, after)]));
        let turns = [
            turn(Some("1\n"), Some("2\n")),
            turn(Some("2\n"), Some("1\n")),
        ];
        assert_eq!(listed(&turns), []);
        assert_eq!(view(&turns, "a", None), None);
        let turns = [turn(None, Some("2\n")), turn(Some("2\n"), None)];
        assert_eq!(listed(&turns), []);
        // The same without the texts.
        let turns = turns.map(|turn| Turn {
            archive: None,
            ..turn
        });
        assert_eq!(listed(&turns), []);
    }

    #[test]
    fn other_line_ends_do_not_split_a_file() {
        let folder = Folder::new();
        let turns = [
            folder.turn(&diff(vec![change("a", Some("1\n2\n"), Some("1\n2\n3\n"))])),
            folder.turn(&diff(vec![FileChange::noted("a", SAME_LINES)])),
            folder.turn(&diff(vec![change(
                "a",
                Some("1\r\n2\r\n3\r\n"),
                Some("1\r\n2\r\n4\r\n"),
            )])),
        ];
        assert_eq!(
            listed(&turns),
            [("a".into(), FileKind::Changed, Some(1), Some(0))]
        );
        assert_eq!(only_part(&turns, "a").notes, [] as [&str; 0]);
        // Alone it is told.
        let part = only_part(&turns[1..2], "a");
        assert_eq!(part.notes, ["Only the line ends are different."]);
    }

    #[test]
    fn a_file_without_texts_is_shown_answer_by_answer() {
        let folder = Folder::new();
        let there = |line: &str| {
            let text = format!("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -4,0 +5,1 @@\n+{line}\n");
            let mut diff = crate::turn_diff::parse_git_diff_output(&text).unwrap();
            diff.files[0].has_older = line == "two";
            folder.turn(&diff)
        };
        let turns = [there("one"), there("two")];
        assert_eq!(
            listed(&turns[..1]),
            [("a".into(), FileKind::Changed, Some(1), Some(0))]
        );
        assert_eq!(
            listed(&turns),
            [("a".into(), FileKind::Changed, None, None)]
        );
        let view = view(&turns, "a", None).unwrap();
        assert_eq!(view.notes.len(), 1);
        assert_eq!(view.parts.len(), 2);
        assert_eq!(view.parts[1].notes.len(), 1);
        let lines = view.parts.iter().map(|part| part.lines.last().unwrap());
        let lines: Vec<_> = lines.map(|row| (row.new, row.text.as_deref())).collect();
        assert_eq!(lines, [(Some(5), Some("one")), (Some(5), Some("two"))]);
    }

    #[test]
    fn a_gone_answer_takes_the_number_with_it() {
        let folder = Folder::new();
        let turn = |before, after| folder.turn(&diff(vec![change("a", before, after)]));
        let mut turns = [
            turn(Some("0\n"), Some("1\n")),
            turn(Some("1\n"), Some("1\n2\n")),
            turn(Some("1\n2\n"), Some("1\n2\n3\n")),
        ];
        turns[0].archive = None;
        assert_eq!(
            listed(&turns),
            [("a".into(), FileKind::Changed, None, None)]
        );
        let one = view(&turns, "a", None).unwrap();
        assert_eq!(
            one.notes,
            ["An older answer changed this file too. Its lines are gone."]
        );
        let added = one.parts[0]
            .lines
            .iter()
            .filter(|row| row.kind == RowKind::Add);
        assert_eq!(added.count(), 2);
        for turn in &mut turns {
            turn.archive = None;
        }
        let none = view(&turns, "a", None).unwrap();
        assert_eq!(
            (none.notes, none.parts),
            (vec![GONE.to_string()], Vec::new())
        );

        // Nothing stood in a new file, so its last text is enough.
        let mut turns = [turn(None, Some("1\n")), turn(Some("1\n"), Some("1\n2\n"))];
        turns[0].archive = None;
        assert_eq!(
            listed(&turns),
            [("a".into(), FileKind::New, Some(2), Some(0))]
        );
        assert_eq!(only_part(&turns, "a").lines.len(), 2);
    }

    #[test]
    fn older_changes_in_a_file_are_told() {
        let folder = Folder::new();
        let turn = |before, after, has_older| {
            let mut file = change("a", Some(before), Some(after));
            file.has_older = has_older;
            folder.turn(&diff(vec![file]))
        };
        let turns = [
            turn("1\n", "1\n2\n", true),
            turn("1\n2\n", "1\n2\n3\n", false),
        ];
        assert_eq!(
            listed(&turns),
            [("a".into(), FileKind::Changed, None, None)]
        );
        assert_eq!(only_part(&turns, "a").notes.len(), 1);
        // Here the older ones are those of the first answer, and nobody can take them out.
        let turns = [turn("1\n", "1\n2\n", false), turn("1\n", "1\n2\n3\n", true)];
        assert_eq!(
            listed(&turns),
            [("a".into(), FileKind::Changed, None, None)]
        );
        assert_eq!(view(&turns, "a", None).unwrap().parts.len(), 2);
    }

    #[test]
    fn three_hundred_answers_open_few_archives() {
        let folder = Folder::new();
        let mut text = numbered(0..100);
        let mut turns = Vec::new();
        for turn in 0..300 {
            let after = format!("{text}turn {turn}\n");
            let files = vec![
                change("log.txt", Some(&text), Some(&after)),
                change(&format!("only-{turn}.txt"), None, Some("one\n")),
            ];
            turns.push(folder.turn(&diff(files)));
            text = after;
        }
        READS.with(|reads| reads.set(0));
        let files = list(&turns);
        assert_eq!(files.len(), 301);
        assert_eq!(
            (files[0].additions, files[0].deletions),
            (Some(300), Some(0))
        );
        assert_eq!(READS.with(Cell::get), 2);
    }

    #[test]
    fn an_archive_names_no_file_of_the_project() {
        let mut bytes = Cursor::new(Vec::new());
        write(
            &diff(vec![change("../../secret-name.txt", None, Some("a\n"))]),
            &mut bytes,
        )
        .unwrap();
        let mut archive = ZipArchive::new(bytes).unwrap();
        assert_eq!(archive.len(), 1);
        assert!(archive.by_name("0/after").is_ok());
    }
}
