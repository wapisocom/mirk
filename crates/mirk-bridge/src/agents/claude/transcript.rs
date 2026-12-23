//! Whether somebody has gone on with a session outside of Mirk: its file in Claude's own folder has
//! changed since Mirk's last turn. The file is never opened.

use super::super::{file_stamp, FileStamp};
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
        let (projects, file) = (config.join("projects"), format!("{session}.jsonl"));
        // One folder per project; how Claude names them is its own business.
        let search = move || {
            let folders = std::fs::read_dir(projects).ok()?.flatten();
            folders
                .filter_map(|folder| {
                    let path = folder.path().join(&file);
                    let stamp = file_stamp(&path);
                    stamp.is_some().then_some(Self { path, stamp })
                })
                .max_by_key(|found| found.stamp)
        };
        tokio::task::spawn_blocking(search).await.ok().flatten()
    }

    pub(super) fn has_changed(&self) -> bool {
        file_stamp(&self.path) != self.stamp
    }
}
