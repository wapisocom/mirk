//! Choosing a project folder of this computer: the projects that are found here, and a look into a
//! folder for those who have no window of the system for it.

use super::{json_error, paths, AppState};
use crate::paths::Places;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use mirk_store::ProjectFolderRecord;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Folders looked at and projects listed per place, so that a huge folder cannot stall the dialog.
const MOST_LOOKED_AT: usize = 1_000;
const MOST_PER_PLACE: usize = 60;
const MOST_PROJECTS: usize = 300;
const MOST_FOLDERS: usize = 500;

/// Any of these makes a folder a project.
const PROJECT_MARKS: [&str; 15] = [
    ".git",
    "package.json",
    "Cargo.toml",
    "pyproject.toml",
    "requirements.txt",
    "go.mod",
    "composer.json",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "pubspec.yaml",
    "Gemfile",
    "CMakeLists.txt",
    "CLAUDE.md",
    "AGENTS.md",
];

#[derive(Debug, Serialize)]
struct FoundProject {
    name: String,
    path: String,
    /// When somebody last worked in it, as far as its files tell.
    used_at: Option<String>,
    /// Its name in Mirk, when it is a project there already.
    folder_name: Option<String>,
    /// The person has to choose it in a window of the system before Mirk may use it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    needs_choice: bool,
}

pub(crate) async fn projects_handler(State(state): State<AppState>) -> Response {
    let known = state.store.list_project_folders().unwrap_or_default();
    let (places, home) = (state.places.clone(), state.discovery.home());
    let home_text = home.to_string_lossy().into_owned();
    // A folder of a network drive or of OneDrive can take its time.
    let found = tokio::task::spawn_blocking(move || find_projects(&home, &known, &places)).await;
    let projects = found.unwrap_or_default();
    Json(serde_json::json!({ "projects": projects, "home": home_text })).into_response()
}

/// Where people keep their projects, besides the folders around the projects they already use.
fn usual_places(home: &Path) -> Vec<PathBuf> {
    // OneDrive moves Desktop and Documents into its own folder on many Windows computers.
    let mut bases = vec![home.to_path_buf()];
    for var in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        bases.extend(std::env::var_os(var).map(PathBuf::from));
    }
    let mut places = Vec::new();
    for base in &bases {
        places.push(base.join("Desktop"));
        places.push(base.join("Documents"));
        places.push(base.join("Documents").join("GitHub"));
    }
    for name in [
        "Projects",
        "projects",
        "Developer",
        "code",
        "dev",
        "git",
        "src",
        "work",
        "workspace",
        "repos",
        "GitHub",
    ] {
        places.push(home.join(name));
    }
    places.push(home.join("source").join("repos"));
    places
}

fn find_projects(home: &Path, known: &[ProjectFolderRecord], places: &Places) -> Vec<FoundProject> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut to_look_into = usual_places(home);
    for project in known.iter().filter(|project| project.computer.is_none()) {
        let dir = project.working_dir.as_deref().unwrap_or_default();
        let dir = PathBuf::from(paths::stored_dir_input(dir).as_ref());
        if dir.as_os_str().is_empty() || !dir.is_dir() || !seen.insert(identity(&dir)) {
            continue;
        }
        // A chat that ran in the home folder says nothing about the folders beside it.
        if dir != home {
            to_look_into.extend(dir.parent().map(Path::to_path_buf));
        }
        found.push(look_at(&dir, Some(&project.folder_name), places));
    }

    let own = std::env::current_dir().ok();
    let mut others: Vec<PathBuf> = own
        .filter(|d| d.join(".git").exists())
        .into_iter()
        .collect();
    let mut looked_into = HashSet::new();
    for place in to_look_into {
        if looked_into.insert(identity(&place)) {
            others.extend(projects_in(&place));
        }
    }
    for dir in others {
        if found.len() >= MOST_PROJECTS {
            break;
        }
        if places.check(&dir.to_string_lossy()).is_ok() && seen.insert(identity(&dir)) {
            found.push(look_at(&dir, None, places));
        }
    }

    found.sort_by_key(|(used_at, _)| std::cmp::Reverse(*used_at));
    found.into_iter().map(|(_, project)| project).collect()
}

/// The same folder can be written in several ways.
fn identity(dir: &Path) -> PathBuf {
    paths::canonical(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn projects_in(place: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(place).into_iter().flatten().flatten();
    entries
        .take(MOST_LOOKED_AT)
        .filter(|entry| !is_hidden(entry))
        .map(|entry| entry.path())
        .filter(|dir| dir.is_dir() && PROJECT_MARKS.iter().any(|mark| dir.join(mark).exists()))
        .take(MOST_PER_PLACE)
        .collect()
}

fn look_at(
    dir: &Path,
    folder_name: Option<&str>,
    places: &Places,
) -> (Option<SystemTime>, FoundProject) {
    let path = dir.to_string_lossy().into_owned();
    let name = dir.file_name().map(|name| name.to_string_lossy().into());
    // Git writes its index with most of what it does; a folder changes only with the names in it.
    let changed = |file: &Path| file.metadata().and_then(|meta| meta.modified()).ok();
    let used_at = [
        dir.join(".git").join("index"),
        dir.join(".git").join("HEAD"),
    ]
    .iter()
    .filter_map(|file| changed(file))
    .chain(changed(dir))
    .max();
    let project = FoundProject {
        name: name.unwrap_or_else(|| path.clone()),
        used_at: used_at.map(|at| chrono::DateTime::<chrono::Utc>::from(at).to_rfc3339()),
        folder_name: folder_name.map(str::to_string),
        needs_choice: places.check(&path).is_err(),
        path,
    };
    (used_at, project)
}

fn is_hidden(entry: &std::fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        let attributes = entry.metadata().map_or(0, |meta| meta.file_attributes());
        if attributes & HIDDEN_OR_SYSTEM != 0 {
            return true;
        }
    }
    entry.file_name().to_string_lossy().starts_with('.')
}

#[derive(Deserialize)]
pub(crate) struct FolderQuery {
    path: Option<String>,
}

/// A folder and the names of the folders in it, like for other computers.
#[derive(Debug, Serialize)]
struct LocalFolder {
    path: String,
    /// `None` where Mirk may not look any further up.
    parent: Option<String>,
    folders: Vec<String>,
}

pub(crate) async fn folder_handler(
    State(state): State<AppState>,
    Query(query): Query<FolderQuery>,
) -> Response {
    if state.mode == super::DaemonMode::Hub {
        let why = "Folders can only be chosen in Mirk on your own computer.";
        return json_error(StatusCode::FORBIDDEN, why);
    }
    let path = query.path.filter(|path| !path.trim().is_empty());
    let path = path.unwrap_or_else(|| state.discovery.home().to_string_lossy().into_owned());
    let places = state.places.clone();
    match tokio::task::spawn_blocking(move || look_into(&path, &places)).await {
        Ok(Ok(folder)) => Json(folder).into_response(),
        Ok(Err(why)) => json_error(StatusCode::BAD_REQUEST, &why),
        Err(err) => super::internal_error("Looking into a folder", &err),
    }
}

fn look_into(path: &str, places: &Places) -> Result<LocalFolder, String> {
    let dir = places.check(path)?;
    let entries =
        std::fs::read_dir(&dir).map_err(|_| "This folder cannot be opened".to_string())?;
    let mut folders: Vec<String> = entries
        .flatten()
        .filter(|entry| !is_hidden(entry) && entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    folders.sort_by_cached_key(|name| name.to_lowercase());
    folders.truncate(MOST_FOLDERS);
    let parent = dir
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned());
    Ok(LocalFolder {
        path: dir.to_string_lossy().into_owned(),
        parent: parent.filter(|parent| places.check(parent).is_ok()),
        folders,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mirk-folders-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        paths::canonical(&dir).unwrap()
    }

    fn project(name: &str, dir: &Path) -> ProjectFolderRecord {
        ProjectFolderRecord {
            folder_name: name.into(),
            working_dir: Some(dir.to_string_lossy().into_owned()),
            created_at: String::new(),
            computer: None,
        }
    }

    #[test]
    fn projects_beside_a_known_one_are_found_too() {
        let root = temp();
        let home = root.join("home");
        for dir in [
            "home/Desktop/shop/.git",
            "home/Desktop/holiday",
            "work/api",
            "work/web/.git",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("home/Desktop/.hidden"), "").unwrap();
        let places = Places::default().with(&root);
        let known = [project("api", &root.join("work/api"))];
        let found = find_projects(&home, &known, &places);
        let names = |name: &str| found.iter().find(|p| p.name == name);
        assert_eq!(names("api").unwrap().folder_name.as_deref(), Some("api"));
        assert!(names("shop").unwrap().folder_name.is_none());
        assert!(names("web").is_some(), "beside a project that is known");
        assert!(names("holiday").is_none(), "no project");
        assert_eq!(found.iter().filter(|p| p.name == "api").count(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_known_project_elsewhere_has_to_be_chosen_first() {
        let (root, elsewhere) = (temp(), temp());
        let places = Places::default().with(&root);
        let known = [project("far", &elsewhere)];
        let found = find_projects(&root, &known, &places);
        let far = found
            .iter()
            .find(|p| p.folder_name.as_deref() == Some("far"));
        assert!(far.unwrap().needs_choice);
        places.choose(&elsewhere).unwrap();
        let found = find_projects(&root, &known, &places);
        let far = found
            .iter()
            .find(|p| p.folder_name.as_deref() == Some("far"));
        assert!(!far.unwrap().needs_choice);
        for dir in [root, elsewhere] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_look_into_a_folder_stays_within_the_allowed_places() {
        let root = temp();
        for dir in ["Beta", "alpha", ".git"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("notes.txt"), "").unwrap();
        let places = Places::default().with(&root);
        let top = look_into(&root.to_string_lossy(), &places).unwrap();
        assert_eq!(top.folders, ["alpha", "Beta"]);
        assert_eq!(top.parent, None, "above it is not allowed");
        let inside = look_into(&root.join("alpha").to_string_lossy(), &places).unwrap();
        assert_eq!(inside.parent.as_deref(), root.to_str());
        let above = root.parent().unwrap().to_string_lossy();
        assert!(look_into(&above, &places).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
