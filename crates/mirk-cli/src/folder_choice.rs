//! Project folders that the person gives to the window: chosen in the folder window of Windows, or
//! dropped on Mirk. Both are clicks of the person, so Mirk may use such a folder from then on, also
//! outside the home folder. Dropped pictures are given to the page, which cannot open files itself.

use super::DesktopCmd;
use base64::Engine;
use mirk_server::paths::Places;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tao::event_loop::EventLoopProxy;
use winsafe::prelude::*;
use winsafe::{co, HWND};
use wry::DragDropEvent;

/// What the page is told about a folder.
#[derive(Debug, Default, PartialEq, Serialize)]
struct Choice {
    path: Option<String>,
    problem: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Dropped {
    folders: Vec<String>,
    pictures: Vec<Picture>,
    files: Vec<String>,
    /// In pixels of the screen, from the top left corner of the page.
    x: i32,
    y: i32,
}

#[derive(Debug, PartialEq, Serialize)]
struct Picture {
    kind: &'static str,
    /// Its bytes in Base64.
    data: String,
}

/// All pictures that are dropped at once. Of larger ones the page gets the path.
const MAX_PICTURE_BYTES: u64 = 24 * 1024 * 1024;

/// The picture in this file, if it is one and there is still `room` for it.
fn picture(path: &Path, room: &mut u64) -> Option<Picture> {
    let ending = path.extension()?.to_str()?.to_ascii_lowercase();
    let kind = match ending.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => return None,
    };
    *room = room.checked_sub(std::fs::metadata(path).ok()?.len())?;
    let data = base64::engine::general_purpose::STANDARD.encode(std::fs::read(path).ok()?);
    Some(Picture { kind, data })
}

/// Runs in the page. It gets data only, never anything that is read as a script.
fn tell(function: &str, what: &impl Serialize) -> DesktopCmd {
    let what = serde_json::to_string(what).unwrap_or_else(|_| "null".into());
    // Both are fine in JSON and end a line in older scripts.
    let what = what
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    DesktopCmd::TellPage(format!("window.{function}?.({what})"))
}

fn allow(places: &Places, folder: &std::path::Path) -> Choice {
    match places.choose(folder) {
        Ok(folder) => Choice {
            path: Some(folder.to_string_lossy().into_owned()),
            problem: None,
        },
        Err(why) => Choice {
            path: None,
            problem: Some(why),
        },
    }
}

/// Opens the folder window. It blocks its thread, and Mirk has to go on drawing behind it.
pub fn ask(places: Places, page: EventLoopProxy<DesktopCmd>) {
    let owner = HWND::GetActiveWindow().unwrap_or(HWND::NULL);
    std::thread::spawn(move || {
        let choice = match folder_window(&owner) {
            Ok(Some(folder)) => allow(&places, &folder),
            Ok(None) => Choice::default(),
            Err(err) => Choice {
                path: None,
                problem: Some(format!("Windows could not show the folder window: {err}")),
            },
        };
        let _ = page.send_event(DesktopCmd::FolderAsked);
        let _ = page.send_event(tell("__mirkFolderChosen", &choice));
    });
}

/// `None` when the person closes it.
fn folder_window(owner: &HWND) -> winsafe::HrResult<Option<PathBuf>> {
    let _com = winsafe::CoInitializeEx(co::COINIT::APARTMENTTHREADED)?;
    let window = winsafe::CoCreateInstance::<winsafe::IFileOpenDialog>(
        &co::CLSID::FileOpenDialog,
        None::<&winsafe::IUnknown>,
        co::CLSCTX::INPROC_SERVER,
    )?;
    let options = co::FOS::PICKFOLDERS | co::FOS::FORCEFILESYSTEM | co::FOS::PATHMUSTEXIST;
    window.SetOptions(window.GetOptions()? | options)?;
    window.SetTitle("Choose a project folder")?;
    if !window.Show(owner)? {
        return Ok(None);
    }
    let folder = window.GetResult()?;
    let path = folder.GetDisplayName(co::SIGDN::FILESYSPATH)?;
    Ok(Some(path.into()))
}

/// Takes what is dropped on the window. The page says what it was for: a folder may be used only
/// when it is opened, not when its path is put into a message.
#[derive(Clone)]
pub struct Drops {
    places: Places,
    page: EventLoopProxy<DesktopCmd>,
    /// The one folder that was dropped last, until it is opened.
    folder: Arc<Mutex<Option<PathBuf>>>,
}

impl Drops {
    pub fn new(places: Places, page: EventLoopProxy<DesktopCmd>) -> Self {
        Self {
            places,
            page,
            folder: Arc::default(),
        }
    }

    /// Something is dragged over the window or dropped on it.
    pub fn dragged(&self, event: DragDropEvent) {
        match event {
            DragDropEvent::Enter { paths, .. } => {
                let is_folder = matches!(paths.as_slice(), [only] if only.is_dir());
                let _ = self
                    .page
                    .send_event(tell("__mirkDragged", &Some(is_folder)));
            }
            DragDropEvent::Leave => {
                let _ = self.page.send_event(tell("__mirkDragged", &None::<bool>));
            }
            DragDropEvent::Drop { paths, position } => {
                let drops = self.clone();
                // The folder can be on a drive that takes its time.
                std::thread::spawn(move || {
                    let (dropped, folder) = sorted(paths, position);
                    *drops.folder.lock().unwrap_or_else(|e| e.into_inner()) = folder;
                    let _ = drops.page.send_event(tell("__mirkDropped", &dropped));
                });
            }
            _ => {}
        }
    }

    /// The page wants to open the folder that was dropped.
    pub fn open(&self) {
        let folder = self.folder.lock().unwrap_or_else(|e| e.into_inner()).take();
        let drops = self.clone();
        std::thread::spawn(move || {
            let choice =
                folder.map_or_else(Choice::default, |folder| allow(&drops.places, &folder));
            let _ = drops.page.send_event(tell("__mirkFolderChosen", &choice));
        });
    }
}

/// What the page is told, and the folder if it is only one.
fn sorted(paths: Vec<PathBuf>, (x, y): (i32, i32)) -> (Dropped, Option<PathBuf>) {
    let (folders, mut files): (Vec<_>, Vec<_>) = paths.into_iter().partition(|path| path.is_dir());
    let (mut pictures, mut room) = (Vec::new(), MAX_PICTURE_BYTES);
    files.retain(|path| match picture(path, &mut room) {
        Some(picture) => {
            pictures.push(picture);
            false
        }
        None => true,
    });
    let names = |paths: &[PathBuf]| {
        let names = paths.iter().map(|path| path.to_string_lossy().into_owned());
        names.collect()
    };
    let dropped = Dropped {
        folders: names(&folders),
        pictures,
        files: names(&files),
        x,
        y,
    };
    let only = <[PathBuf; 1]>::try_from(folders).ok();
    (dropped, only.map(|[folder]| folder))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_dropped_is_only_named() {
        let root = std::env::temp_dir().join(format!("mirk-drop-{}", std::process::id()));
        let folder = root.join("app");
        std::fs::create_dir_all(&folder).unwrap();
        let file = root.join("notes.txt");
        std::fs::write(&file, "").unwrap();
        let (dropped, only) = sorted(vec![folder.clone(), file.clone()], (3, 4));
        assert_eq!(dropped.folders, [folder.to_string_lossy()]);
        assert_eq!(dropped.files, [file.to_string_lossy()]);
        assert_eq!((dropped.x, dropped.y), (3, 4));
        assert_eq!(only.as_ref(), Some(&folder));
        let shot = root.join("Shot 1.PNG");
        std::fs::write(&shot, b"\x89PNG").unwrap();
        let gone = root.join("gone.png");
        let (dropped, _) = sorted(vec![shot, gone.clone(), file.clone()], (0, 0));
        let picture = Picture {
            kind: "image/png",
            data: "iVBORw==".into(),
        };
        assert_eq!(dropped.pictures, [picture]);
        assert_eq!(
            dropped.files,
            [gone.to_string_lossy(), file.to_string_lossy()]
        );
        let (two, only) = sorted(vec![folder.clone(), root.clone()], (0, 0));
        assert_eq!((two.folders.len(), only), (2, None));

        // Opened, it may be used. A whole drive is refused.
        let places = Places::default();
        let choice = allow(&places, &folder);
        assert!(places.check(&choice.path.unwrap()).is_ok());
        let whole = allow(&places, root.ancestors().last().unwrap());
        assert!(whole.path.is_none() && whole.problem.is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_name_cannot_become_a_script() {
        let name = "C:\\a\");alert(1)//\u{2028}</script>";
        let choice = Choice {
            path: Some(name.into()),
            problem: None,
        };
        let DesktopCmd::TellPage(script) = tell("__mirkFolderChosen", &choice) else {
            panic!("the page is told");
        };
        let told = script
            .strip_prefix("window.__mirkFolderChosen?.(")
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap();
        assert!(!told.contains('\u{2028}'));
        let told: serde_json::Value = serde_json::from_str(told).unwrap();
        assert_eq!(told["path"], name);
    }
}
