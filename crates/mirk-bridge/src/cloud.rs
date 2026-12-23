//! Whether this Codex can work in the cloud (see [`crate::agents::codex_cloud`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

/// A program can need this long to start on a busy computer.
const HELP_LIMIT: Duration = Duration::from_secs(20);

/// Whether this Codex lists `--cloud` in `codex exec --help`; `None` when it did not say. Clear
/// answers are remembered until the program changes.
pub async fn codex_works_in_cloud(program: &Path) -> Option<bool> {
    type Stamp = Option<(SystemTime, u64)>;
    static KNOWN: OnceLock<Mutex<HashMap<PathBuf, (Stamp, bool)>>> = OnceLock::new();
    let known = || {
        let known = KNOWN.get_or_init(Mutex::default);
        known.lock().unwrap_or_else(PoisonError::into_inner)
    };
    let stamp: Stamp = std::fs::metadata(program)
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())));
    let before = known().get(program).copied();
    if let Some((_, works)) = before.filter(|(seen, _)| *seen == stamp) {
        return Some(works);
    }
    let path = program.to_owned();
    let help = tokio::task::spawn_blocking(move || {
        crate::sdk_bin::run_blocking(&path, &["exec", "--help"], HELP_LIMIT, None)
    });
    let run = help.await.ok()?.ok()?;
    if run.code != Some(0) {
        return None;
    }
    let works = lists_cloud_flag(&run.stdout);
    known().insert(program.to_owned(), (stamp, works));
    Some(works)
}

fn lists_cloud_flag(help: &str) -> bool {
    help.split_whitespace()
        .any(|word| word.trim_end_matches(',') == "--cloud")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_clear_answer_counts() {
        assert!(lists_cloud_flag("Options:\n  --cloud, --remote  Run it"));
        assert!(!lists_cloud_flag("  --cloud-env <ID>  see cloud"));
        let missing = Path::new("no-such-codex-program");
        assert_eq!(codex_works_in_cloud(missing).await, None);
    }
}
