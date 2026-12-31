//! Finds a file of the project while its name is typed after an `@`.

use super::{computers, json_error, paths, AppState, DaemonMode};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use mirk_bridge::project_files::{self as bridge, ProjectFiles};
use mirk_store::folded;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MOST_SHOWN: usize = 50;
/// The last of the ranks of [`Entry::rank`] for what has the word as it was typed.
const LAST_WITH_WORD: u8 = 4;
/// Projects whose lists are kept.
const MOST_KEPT: usize = 4;
const FRESH: Duration = Duration::from_secs(5);
const FRESH_THERE: Duration = Duration::from_secs(10);
/// So long a new list is waited for when there is an old one. Another computer always takes longer.
const WAIT_WITH_OLD: Duration = Duration::from_millis(120);

/// The folder of a project.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    Here(PathBuf),
    There { host: String, folder: String },
}

impl Place {
    fn good_for(&self) -> Duration {
        match self {
            Self::Here(_) => FRESH,
            Self::There { .. } => FRESH_THERE,
        }
    }

    fn wait_with_old(&self) -> Duration {
        match self {
            Self::Here(_) => WAIT_WITH_OLD,
            Self::There { .. } => Duration::ZERO,
        }
    }

    async fn list(&self) -> Result<ProjectFiles, String> {
        match self {
            Self::Here(dir) => Ok(bridge::here(dir).await),
            Self::There { host, folder } => {
                let found = bridge::there(host, folder).await;
                found.map_err(|why| why.to_string())
            }
        }
    }
}

/// A file or a folder of a project. Folders end with `/`.
#[derive(Debug)]
struct Entry {
    path: String,
    folded: String,
    /// Where the name begins in `folded`.
    name: usize,
    is_changed: bool,
}

impl Entry {
    fn new(path: String, is_changed: bool) -> Self {
        let folded = folded(&path);
        let name = folded.trim_end_matches('/').rfind('/');
        Self {
            name: name.map_or(0, |at| at + 1),
            path,
            folded,
            is_changed,
        }
    }

    fn is_folder(&self) -> bool {
        self.path.ends_with('/')
    }

    /// How well it fits, 0 is the best. `None`: not at all.
    fn rank(&self, wanted: &str) -> Option<u8> {
        let name = &self.folded[self.name..];
        if wanted.is_empty() {
            return Some(0);
        }
        if let Some((folder, _)) = wanted.rsplit_once('/') {
            // Somebody goes down the folders: what is right there comes first.
            let is_right_there = self.name == folder.len() + 1;
            return match self.folded.find(wanted) {
                Some(0) if self.folded.len() == wanted.len() && self.is_folder() => None,
                Some(0) if is_right_there => Some(0),
                Some(0) => Some(1),
                Some(at) if self.folded.as_bytes()[at - 1] == b'/' => Some(2),
                Some(_) => Some(3),
                None => has_in_order(&self.folded, wanted).then_some(6),
            };
        }
        match name.find(wanted) {
            Some(0) if name.trim_end_matches('/').len() == wanted.len() => return Some(0),
            Some(0) if name[wanted.len()..].starts_with('.') => return Some(0),
            Some(0) => return Some(1),
            Some(at) if !name.as_bytes()[at - 1].is_ascii_alphanumeric() => return Some(2),
            Some(_) => return Some(3),
            None => {}
        }
        if self.folded.contains(wanted) {
            return Some(LAST_WITH_WORD);
        }
        if has_in_order(name, wanted) {
            return Some(5);
        }
        has_in_order(&self.folded, wanted).then_some(6)
    }
}

/// "appjs" is in "app.js".
fn has_in_order(text: &str, wanted: &str) -> bool {
    let mut signs = text.chars();
    wanted.chars().all(|sign| signs.any(|c| c == sign))
}

#[derive(Debug, Default)]
struct List {
    entries: Vec<Entry>,
    is_cut: bool,
}

impl List {
    fn of(found: ProjectFiles) -> Self {
        let mut folders = HashSet::new();
        let mut entries = Vec::with_capacity(found.files.len());
        for (path, is_changed) in found.files {
            for (at, _) in path.match_indices('/') {
                // A repository within this one is listed as a folder.
                if at + 1 < path.len() && !folders.contains(&path[..=at]) {
                    folders.insert(path[..=at].to_string());
                }
            }
            entries.push(Entry::new(path, is_changed));
        }
        entries.extend(folders.into_iter().map(|path| Entry::new(path, false)));
        Self {
            entries,
            is_cut: found.is_cut,
        }
    }

    /// The best ones, and how many there are.
    fn find(&self, wanted: &str) -> (Vec<&Entry>, usize) {
        let wanted = folded(wanted).replace('\\', "/");
        let wanted = wanted.strip_prefix("./").unwrap_or(&wanted);
        let mut found: Vec<_> = self
            .entries
            .iter()
            .filter_map(|entry| Some((entry.rank(wanted)?, entry)))
            .collect();
        // Letters that stand here and there in a path are only for when there is nothing better.
        let best = found.iter().map(|(rank, _)| *rank).min().unwrap_or(0);
        found.retain(|(rank, _)| *rank <= best.max(LAST_WITH_WORD));
        let total = found.len();
        let order = |(rank, entry): &(u8, &Entry)| {
            // Without a word there is only what was worked on, and what is at the top.
            let is_quiet = wanted.is_empty() && entry.folded[entry.name..].starts_with('.');
            let depth = entry.folded.trim_end_matches('/').matches('/').count();
            let far = if wanted.is_empty() {
                depth
            } else {
                entry.path.len()
            };
            // The one that is named to the end, whatever was changed: "app.js" is not "app.js.map".
            let is_named = !entry.is_folder()
                && !wanted.is_empty()
                && (entry.folded.strip_suffix(wanted))
                    .is_some_and(|before| before.is_empty() || before.ends_with('/'));
            (
                !is_named,
                *rank,
                !entry.is_changed,
                is_quiet,
                far,
                entry.is_folder(),
            )
        };
        let by = |a: &(u8, &Entry), b: &(u8, &Entry)| {
            order(a)
                .cmp(&order(b))
                .then_with(|| a.1.folded.cmp(&b.1.folded))
        };
        if total > MOST_SHOWN {
            found.select_nth_unstable_by(MOST_SHOWN, by);
            found.truncate(MOST_SHOWN);
        }
        found.sort_unstable_by(by);
        (found.into_iter().map(|(_, entry)| entry).collect(), total)
    }
}

#[derive(Debug, Default)]
struct Slot {
    /// Only one looks at a time; the others get what it found.
    looks: tokio::sync::Mutex<()>,
    known: Mutex<Known>,
}

#[derive(Debug, Default)]
struct Known {
    list: Option<(Instant, Arc<List>)>,
    /// Why the last look did not work.
    failure: Option<(Instant, String)>,
}

/// A list, and whether a newer one is on its way.
type Listed = (Arc<List>, bool);

/// The lists of the projects that were asked for last.
#[derive(Debug, Default)]
pub(crate) struct Lists(Mutex<HashMap<Place, (Instant, Arc<Slot>)>>);

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(|err| err.into_inner())
}

impl Lists {
    fn slot(&self, place: &Place) -> Arc<Slot> {
        let mut slots = lock(&self.0);
        if !slots.contains_key(place) && slots.len() >= MOST_KEPT {
            let oldest = slots.iter().min_by_key(|(_, (used, _))| *used);
            if let Some(oldest) = oldest.map(|(place, _)| place.clone()) {
                slots.remove(&oldest);
            }
        }
        let now = Instant::now();
        let (used, slot) = slots
            .entry(place.clone())
            .or_insert_with(|| (now, Arc::default()));
        *used = now;
        slot.clone()
    }

    /// `is_patient`: an old list is of no use.
    async fn of(&self, place: Place, is_patient: bool) -> Result<Listed, String> {
        let slot = self.slot(&place);
        let old = {
            let known = lock(&slot.known);
            let old = known.list.clone();
            if let Some((_, list)) = old.iter().find(|(at, _)| at.elapsed() < place.good_for()) {
                return Ok((list.clone(), false));
            }
            // A computer that does not answer is not asked with every key.
            if let Some((_, why)) = known.failure.iter().find(|(at, _)| at.elapsed() < FRESH) {
                return old.map_or(Err(why.clone()), |(_, list)| Ok((list, false)));
            }
            old.map(|(_, list)| list)
        };
        let wait = if old.is_some() && !is_patient {
            place.wait_with_old()
        } else {
            Duration::from_secs(60)
        };
        let asked = Instant::now();
        // It goes on when the page does not wait any more: the next key asks for the same.
        let look = tokio::spawn(async move {
            let _alone = slot.looks.lock().await;
            {
                let known = lock(&slot.known);
                if let Some((_, list)) = known.list.iter().find(|(at, _)| *at >= asked) {
                    return Ok(list.clone());
                }
                if let Some((_, why)) = known.failure.iter().find(|(at, _)| *at >= asked) {
                    return Err(why.clone());
                }
            }
            let found = place.list().await.map(|files| Arc::new(List::of(files)));
            let mut known = lock(&slot.known);
            match &found {
                Ok(list) => {
                    known.list = Some((Instant::now(), list.clone()));
                    known.failure = None;
                }
                Err(why) => known.failure = Some((Instant::now(), why.clone())),
            }
            found
        });
        match (tokio::time::timeout(wait, look).await, old) {
            (Ok(Ok(Ok(list))), _) => Ok((list, false)),
            (Err(_), Some(list)) => Ok((list, !is_patient)),
            (_, Some(list)) => Ok((list, false)),
            (Ok(Ok(Err(why))), None) => Err(why),
            (_, None) => Err("The files of this project could not be listed.".to_string()),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct FilesQuery {
    /// The chat, or before there is one the project.
    thread: Option<String>,
    folder: Option<String>,
    #[serde(default)]
    q: String,
    /// The last answer was an old one: wait for the new list.
    #[serde(default)]
    wait: bool,
}

#[derive(Serialize)]
struct FoundFiles<'a> {
    files: Vec<FoundFile<'a>>,
    total: usize,
    /// The project has more files than are looked at.
    is_cut: bool,
    /// A newer list is on its way.
    is_old: bool,
}

#[derive(Serialize)]
struct FoundFile<'a> {
    path: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_changed: bool,
}

pub(crate) async fn handler(
    State(state): State<AppState>,
    Query(query): Query<FilesQuery>,
) -> Response {
    let place = match state.files_of(&query) {
        Ok(place) => place,
        Err((status, why)) => return json_error(status, &why),
    };
    match state.file_lists.of(place, query.wait).await {
        Ok((list, is_old)) => {
            let (found, total) = list.find(&query.q);
            let files = found.into_iter().map(|entry| FoundFile {
                path: &entry.path,
                is_changed: entry.is_changed,
            });
            Json(FoundFiles {
                files: files.collect(),
                total,
                is_cut: list.is_cut,
                is_old,
            })
            .into_response()
        }
        Err(why) => json_error(StatusCode::BAD_GATEWAY, &why),
    }
}

impl AppState {
    fn files_of(&self, query: &FilesQuery) -> Result<Place, (StatusCode, String)> {
        let refuse = |status, why: &str| Err((status, why.to_string()));
        if self.mode == DaemonMode::Hub {
            let why = "Files can only be chosen in Mirk on your own computer.";
            return refuse(StatusCode::FORBIDDEN, why);
        }
        let thread = match &query.thread {
            Some(id) => match self.store.get_thread(id).ok().flatten() {
                Some(thread) => Some(thread),
                None => return refuse(StatusCode::NOT_FOUND, "Thread not found"),
            },
            None => None,
        };
        let name = match (&thread, &query.folder) {
            (Some(thread), _) => &thread.folder,
            (None, Some(folder)) => folder,
            (None, None) => return refuse(StatusCode::BAD_REQUEST, "Name a chat or a project"),
        };
        let project = self.store.get_project_folder(name).ok().flatten();
        let host = match &thread {
            Some(thread) => thread.computer.clone(),
            None => project.as_ref().and_then(|p| p.computer.clone()),
        };
        let own = thread.as_ref().and_then(|t| t.working_dir.clone());
        let Some(folder) = own.or_else(|| project.and_then(|p| p.working_dir)) else {
            return refuse(StatusCode::CONFLICT, "This project has no folder.");
        };
        if let Some(host) = host {
            if !self.is_connected(&host) {
                return refuse(StatusCode::NOT_FOUND, &computers::not_connected(&host));
            }
            return Ok(Place::There { host, folder });
        }
        let checked = self.places.check(&paths::stored_dir_input(&folder));
        checked.map(Place::Here).map_err(|why| {
            let why = format!("Cannot use the project directory '{folder}': {why}");
            (StatusCode::CONFLICT, why)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(files: &[(&str, bool)]) -> List {
        let files = files.iter().map(|(path, new)| (path.to_string(), *new));
        List::of(ProjectFiles {
            files: files.collect(),
            is_cut: false,
        })
    }

    fn found<'a>(list: &'a List, wanted: &str) -> Vec<&'a str> {
        let (found, _) = list.find(wanted);
        found.into_iter().map(|entry| entry.path.as_str()).collect()
    }

    fn project() -> List {
        list(&[
            ("apps/studio/public/app.js", false),
            ("apps/studio/public/styles.css", true),
            ("apps/studio/tests/page.test.mjs", false),
            ("crates/store/src/lib.rs", false),
            ("crates/server/src/lib.rs", true),
            ("crates/server/src/Görünüm.rs", false),
            ("README.md", false),
        ])
    }

    #[test]
    fn without_a_word_there_is_what_was_worked_on_and_the_top() {
        let project = project();
        let all = found(&project, "");
        let expected = [
            "apps/studio/public/styles.css",
            "crates/server/src/lib.rs",
            "README.md",
            "apps/",
            "crates/",
        ];
        assert_eq!(all[..5], expected);
    }

    #[test]
    fn a_name_comes_before_a_folder_with_the_same_letters() {
        let project = project();
        let first = |wanted| found(&project, wanted)[0];
        assert_eq!(first("app"), "apps/studio/public/app.js");
        assert_eq!(first("appjs"), "apps/studio/public/app.js");
        assert_eq!(first("test"), "apps/studio/tests/");
        assert_eq!(first("page"), "apps/studio/tests/page.test.mjs");
        assert_eq!(
            first("lib.rs"),
            "crates/server/src/lib.rs",
            "it was changed"
        );
        assert_eq!(first("gorunum"), "crates/server/src/Görünüm.rs");
        assert_eq!(first("READ"), "README.md");
        assert!(found(&project, "zzz").is_empty());
        // "s…t…y" is in other paths as well.
        assert_eq!(found(&project, "sty"), ["apps/studio/public/styles.css"]);
    }

    #[test]
    fn one_can_go_down_the_folders() {
        let project = project();
        assert_eq!(
            found(&project, "crates/"),
            [
                "crates/store/",
                "crates/server/",
                "crates/server/src/lib.rs",
                "crates/store/src/",
                "crates/server/src/",
                "crates/store/src/lib.rs",
                "crates/server/src/Görünüm.rs"
            ]
        );
        assert_eq!(
            found(&project, r"store\src\l")[0],
            "crates/store/src/lib.rs"
        );
        assert_eq!(found(&project, "./READ")[0], "README.md");
        assert_eq!(found(&project, "server/lib")[0], "crates/server/src/lib.rs");
        assert!(!found(&project, "apps/").contains(&"apps/"));
        // The one that is named to the end comes first, whatever was changed.
        let project = list(&[("src/config.js", false), ("src/config.json", true)]);
        assert_eq!(found(&project, "src/config.js")[0], "src/config.js");
        assert_eq!(found(&project, "src/config")[0], "src/config.json");
        let project = list(&[
            ("Dockerfile.dev", true),
            ("services/api/Dockerfile", false),
            ("web/src/app.js", false),
            ("web/src/app.js.map", true),
        ]);
        assert_eq!(found(&project, "dockerfile")[0], "services/api/Dockerfile");
        assert_eq!(found(&project, "app.js")[0], "web/src/app.js");
        assert_eq!(found(&project, "src/app.js")[0], "web/src/app.js");
        assert_eq!(found(&project, "")[0], "Dockerfile.dev");
    }

    #[test]
    fn only_the_best_are_shown() {
        let names: Vec<String> = (0..400)
            .map(|i| format!("deep/in/file-{i:03}.txt"))
            .collect();
        let mut files: Vec<_> = names.iter().map(|name| (name.as_str(), false)).collect();
        files.push(("file.txt", false));
        let list = list(&files);
        let (shown, total) = list.find("file");
        assert_eq!((shown.len(), total), (MOST_SHOWN, 401));
        assert_eq!(shown[0].path, "file.txt");
        assert_eq!(shown[1].path, "deep/in/file-000.txt");
    }

    #[tokio::test]
    async fn a_new_file_is_in_the_list_and_only_a_few_lists_are_kept() {
        let root = std::env::temp_dir().join(format!("mirk-lists-{}", uuid::Uuid::new_v4()));
        let lists = Lists::default();
        for i in 0..6 {
            let dir = root.join(i.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.txt"), "").unwrap();
            let list = lists.of(Place::Here(dir), false).await.unwrap().0;
            assert_eq!(found(&list, "a"), ["a.txt"]);
        }
        assert_eq!(lock(&lists.0).len(), MOST_KEPT);

        let place = Place::Here(root.join("5"));
        std::fs::write(root.join("5/b.txt"), "").unwrap();
        let (list, _) = lists.of(place.clone(), false).await.unwrap();
        assert!(found(&list, "b").is_empty(), "it was listed just now");
        let slot = lists.slot(&place);
        lock(&slot.known).list.as_mut().unwrap().0 -= FRESH;
        // The old one can come first if the new one takes long. Then somebody can wait for it.
        let (list, is_old) = lists.of(place.clone(), false).await.unwrap();
        assert_eq!(found(&list, "b").is_empty(), is_old);
        let (list, is_old) = lists.of(place, true).await.unwrap();
        assert_eq!((found(&list, "b"), is_old), (vec!["b.txt"], false));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_computer_that_does_not_answer_is_not_asked_with_every_key() {
        let lists = Lists::default();
        let place = Place::There {
            host: "nobody.invalid".into(),
            folder: "/work".into(),
        };
        let slot = lists.slot(&place);
        lock(&slot.known).failure = Some((Instant::now(), "It is off.".into()));
        let why = lists.of(place.clone(), true).await.unwrap_err();
        assert_eq!(why, "It is off.");
        // With an old list there is something to choose from.
        let old = Arc::new(list(&[("a.txt", false)]));
        lock(&slot.known).list = Some((Instant::now() - FRESH_THERE, old));
        let (list, is_old) = lists.of(place, false).await.unwrap();
        assert_eq!((found(&list, ""), is_old), (vec!["a.txt"], false));
    }
}
