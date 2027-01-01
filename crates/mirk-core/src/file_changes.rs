//! What an answer changed, as the bridge finds it and the store keeps it.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    New,
    #[default]
    Changed,
    Deleted,
    Moved,
}

/// How much Mirk knows of what an answer changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sight {
    /// Nobody could look: no git, git took too long, or nobody saw the end of the answer.
    #[default]
    None,
    /// The files are right, but there may be more.
    Partly,
    /// The folder could not be looked at before the answer, so some of it may be older.
    Unsure,
    All,
}

/// One file of an answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SavedFile {
    /// Its place in the answer, and the name of its texts in the archive.
    pub nr: u32,
    pub path: String,
    pub kind: FileKind,
    /// For a moved file: the `nr` of the deleted one that it was.
    pub from_nr: Option<u32>,
    /// `None`: not known, or changes from before the answer are among them.
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
    /// Sums of the lines before and after. `None`: no such file. Both `None`: no texts are saved.
    pub sums: [Option<i64>; 2],
    /// The text from before the answer is saved byte for byte. For the version that puts files back.
    pub is_exact: bool,
    /// Its lines hold changes from before the answer too.
    pub has_older: bool,
}
