//! Whether somebody has gone on with a session outside of Mirk: its file in Claude's own folder has
//! changed since Mirk's last turn. The same files tell whether a new list of sessions is worth a
//! start of the program. No file is ever opened.

use super::super::last_list::FolderStamp;
use super::super::{claude_cloud, file_stamp, FileStamp};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Claude's folder for settings, sign-in and sessions.
#[cfg(not(test))]
pub(super) fn config_dir(_cwd: &Path) -> PathBuf {
    use crate::auth_detect::{claude_config_dir, AuthEnv};
    let home = crate::sdk_bin::user_home_dir();
    claude_config_dir(&AuthEnv::real(&home))
}

/// Tests never look into the real one.
#[cfg(test)]
pub(super) fn config_dir(cwd: &Path) -> PathBuf {
    cwd.to_path_buf()
}

/// The file of a session as it was at one moment.
#[derive(Debug, Clone)]
pub(super) struct Transcript {
    path: PathBuf,
    stamp: FileStamp,
}

impl Transcript {
    /// `None` when there is none, e.g. because Claude keeps it somewhere else.
    pub(super) async fn find(config: &Path, session: &str) -> Option<Self> {
        let (projects, session) = (config.join("projects"), session.to_string());
        let search = move || Self::find_in(&projects, &session);
        tokio::task::spawn_blocking(search).await.ok().flatten()
    }

    /// One folder per project; how Claude names them is its own business.
    fn find_in(projects: &Path, session: &str) -> Option<Self> {
        let file = format!("{session}.jsonl");
        let folders = std::fs::read_dir(projects).ok()?.flatten();
        folders
            .filter_map(|folder| {
                let path = folder.path().join(&file);
                let stamp = file_stamp(&path);
                stamp.is_some().then_some(Self { path, stamp })
            })
            .max_by_key(|found| found.stamp)
    }

    /// The files of the agents that work for the session. Its own one stays the same meanwhile.
    fn agents(&self) -> FolderStamp {
        let mut stamp = FolderStamp::default();
        stamp.add(&self.path.with_extension("").join("subagents"), 0);
        stamp
    }

    pub(super) fn has_changed(&self) -> bool {
        file_stamp(&self.path) != self.stamp
    }
}

/// Time and length of the files that change when a session starts, ends or works: Claude's record of
/// each running program, which stays the same while a session works, and the transcripts of the
/// open sessions and of their agents.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct SignsOfLife {
    records: BTreeMap<PathBuf, FileStamp>,
    transcripts: BTreeMap<String, (FileStamp, FolderStamp)>,
}

impl SignsOfLife {
    pub(super) async fn look(config: &Path, open: Vec<String>) -> Self {
        let config = config.to_path_buf();
        let look = move || {
            let projects = config.join("projects");
            let transcript = |id: String| {
                let found = Transcript::find_in(&projects, &id);
                let stamp = found.map(|found| (found.stamp, found.agents()));
                (id, stamp.unwrap_or_default())
            };
            Self {
                records: records(&config.join("sessions")),
                transcripts: open.into_iter().map(transcript).collect(),
            }
        };
        tokio::task::spawn_blocking(look).await.unwrap_or_default()
    }

    /// Adds the sessions that only the new list has. What was seen before the question stays: a
    /// change during it counts as a change the next time.
    pub(super) fn add_new(&mut self, later: Self) {
        let before = std::mem::take(&mut self.transcripts);
        let stamp = |(id, stamp): (String, _)| {
            let stamp = before.get(&id).copied().unwrap_or(stamp);
            (id, stamp)
        };
        self.transcripts = later.transcripts.into_iter().map(stamp).collect();
    }
}

/// Claude's `<pid>.json` files, without the one of Mirk's own helper. The key files next to them are
/// left alone.
fn records(folder: &Path) -> BTreeMap<PathBuf, FileStamp> {
    let is_own = |path: &Path| {
        let pid = path
            .file_stem()
            .and_then(|name| name.to_str()?.parse().ok());
        pid.is_some_and(claude_cloud::is_own_process)
    };
    let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    files
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|end| end == "json") && !is_own(path))
        .map(|path| {
            let stamp = file_stamp(&path);
            (path, stamp)
        })
        .collect()
}
