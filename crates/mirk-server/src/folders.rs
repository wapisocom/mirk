//! Who works in which project folder. Mirk writes files there itself only while no agent does, and an
//! agent begins only when Mirk is through.

use super::agent_turns::locked;
use mirk_bridge::path_norm::plain_name;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    /// An agent works there and may change files.
    Works,
    /// An agent only makes a plan, so others need not wait for it.
    Looks,
    /// Mirk itself writes files.
    Files,
}

#[derive(Default)]
pub(crate) struct Folders {
    held: Mutex<Vec<Held>>,
    freed: Notify,
    last_number: AtomicU64,
}

struct Held {
    number: u64,
    place: String,
    thread_id: String,
    what: Use,
}

/// The folder is free again when the last copy of this is gone.
#[derive(Clone)]
pub(crate) struct Hold {
    _inner: Arc<Inner>,
}

struct Inner {
    folders: Arc<Folders>,
    number: u64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        locked(&self.folders.held).retain(|held| held.number != self.number);
        self.folders.freed.notify_waiters();
    }
}

impl Folders {
    fn take(self: &Arc<Self>, held: &mut Vec<Held>, place: &str, thread: &str, what: Use) -> Hold {
        let number = self.last_number.fetch_add(1, Ordering::Relaxed);
        held.push(Held {
            number,
            place: place.to_string(),
            thread_id: thread.to_string(),
            what,
        });
        Hold {
            _inner: Arc::new(Inner {
                folders: Arc::clone(self),
                number,
            }),
        }
    }

    /// For an answer: waits while Mirk writes files there, and with `after_others` also for the work
    /// of other chats. `waits` is called once if it has to.
    pub(crate) async fn enter(
        self: &Arc<Self>,
        place: &str,
        thread_id: &str,
        what: Use,
        after_others: bool,
        waits: impl FnOnce(&str, Use),
    ) -> Hold {
        let mut waits = Some(waits);
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            let before = {
                let mut held = locked(&self.held);
                let before = held.iter().find(|held| {
                    let is_other = held.what == Use::Works && held.thread_id != thread_id;
                    held.place == place && (held.what == Use::Files || after_others && is_other)
                });
                match before {
                    Some(before) => (before.thread_id.clone(), before.what),
                    None => return self.take(&mut held, place, thread_id, what),
                }
            };
            if let Some(waits) = waits.take() {
                waits(&before.0, before.1);
            }
            freed.await;
        }
    }

    /// For Mirk itself. An error names the chats that work there.
    pub(crate) fn files(
        self: &Arc<Self>,
        place: &str,
        thread_id: &str,
    ) -> Result<Hold, Vec<String>> {
        let mut held = locked(&self.held);
        let there = chats_in(&held, place);
        if !there.is_empty() {
            return Err(there);
        }
        Ok(self.take(&mut held, place, thread_id, Use::Files))
    }

    /// The chats in which an agent works there now.
    pub(crate) fn working(&self, place: &str) -> Vec<String> {
        let held = locked(&self.held);
        let held = held.iter().filter(|held| held.what == Use::Works);
        let there = held.filter(|held| held.place == place);
        let mut chats: Vec<String> = there.map(|held| held.thread_id.clone()).collect();
        chats.sort_unstable();
        chats.dedup();
        chats
    }

    /// The chats that use this folder now.
    pub(crate) fn chats(&self, place: &str) -> Vec<String> {
        chats_in(&locked(&self.held), place)
    }
}

fn chats_in(held: &[Held], place: &str) -> Vec<String> {
    let there = held.iter().filter(|held| held.place == place);
    let mut chats: Vec<String> = there.map(|held| held.thread_id.clone()).collect();
    chats.sort_unstable();
    chats.dedup();
    chats
}

/// The folder that holds all files of the same repository; without one only the folder itself.
pub(crate) fn root_of(folder: &Path) -> PathBuf {
    let folder = folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf());
    let mut above = folder.ancestors();
    // In an own working tree of the repository it is a file.
    let root = above.find(|folder| folder.join(".git").exists());
    root.map_or_else(|| folder.clone(), Path::to_path_buf)
}

/// The name under which [`Folders`] knows the root of a folder.
pub(crate) fn place_of(computer: Option<&str>, folder: &Path) -> String {
    match computer {
        // Nobody looks at the folders there only for this.
        Some(host) => format!("{host}:{}", folder.display()),
        None => name_of(&root_of(folder)),
    }
}

/// Two names of the same folder are equal in this form.
pub(crate) fn name_of(folder: &Path) -> String {
    if cfg!(windows) {
        // Only one that is there can be asked for its real name, which begins with `\\?\`.
        let name = plain_name(folder.to_path_buf());
        name.to_string_lossy().replace('/', "\\").to_lowercase()
    } else {
        folder.to_string_lossy().into_owned()
    }
}
