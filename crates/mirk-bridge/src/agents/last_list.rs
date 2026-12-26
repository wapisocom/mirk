//! The sessions of Codex and Antigravity as their programs named them last. Both can only be asked
//! through a large program that then stays in memory, so a mere look at the list starts it rarely,
//! and only when a chat has changed.

use super::{AgentError, SessionInfo};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// A list starts a program at most this often.
const START_PAUSE: Duration = Duration::from_secs(5 * 60);
/// After this long it does so without a changed chat too: a new title, for example, may be kept
/// somewhere else.
const MAX_AGE: Duration = Duration::from_secs(30 * 60);
/// Codex keeps its chats in folders by year, month and day.
const DEPTH: usize = 4;

pub(super) type Answer = Result<Vec<SessionInfo>, AgentError>;

/// What a folder of chats looks like from outside. No file is opened. Windows tells late that a file
/// has grown that some program keeps open, but at once that there is a new one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FolderStamp {
    files: u64,
    bytes: u64,
    newest: Option<SystemTime>,
}

impl FolderStamp {
    pub(super) async fn of(folder: PathBuf) -> Self {
        let look = move || {
            let mut stamp = Self::default();
            stamp.add(&folder, DEPTH);
            stamp
        };
        tokio::task::spawn_blocking(look).await.unwrap_or_default()
    }

    pub(super) fn add(&mut self, folder: &Path, depth: usize) {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let Ok(file) = entry.metadata() else { continue };
            if file.is_dir() {
                if depth > 0 {
                    self.add(&entry.path(), depth - 1);
                }
                continue;
            }
            self.files += 1;
            self.bytes += file.len();
            self.newest = self.newest.max(file.modified().ok());
        }
    }
}

struct Last {
    at: Instant,
    chats: FolderStamp,
    answer: Answer,
}

fn lists() -> MutexGuard<'static, HashMap<PathBuf, Last>> {
    static LISTS: LazyLock<Mutex<HashMap<PathBuf, Last>>> = LazyLock::new(Mutex::default);
    LISTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The last answer of `program`, unless it is time to start it for a new one.
pub(super) fn still_good(program: &Path, chats: FolderStamp) -> Option<Answer> {
    let lists = lists();
    let last = lists.get(program)?;
    // The chats of another computer cannot be looked at from outside.
    let unchanged = last.chats == chats && !crate::ssh::is_address(program);
    let limit = if unchanged && last.answer.is_ok() {
        MAX_AGE
    } else {
        START_PAUSE
    };
    (last.at.elapsed() < limit).then(|| last.answer.clone())
}

/// `chats`: from before the question.
pub(super) fn keep(program: &Path, chats: FolderStamp, answer: &Answer) {
    let last = Last {
        at: Instant::now(),
        chats,
        answer: answer.clone(),
    };
    lists().insert(program.to_path_buf(), last);
}

pub(super) fn forget(program: &Path) {
    lists().remove(program);
}

/// Makes the last answer older.
#[cfg(test)]
pub(super) fn age(program: &Path, by: Duration) {
    let mut lists = lists();
    let last = lists.get_mut(program).unwrap();
    last.at = last.at.checked_sub(by).unwrap();
}
