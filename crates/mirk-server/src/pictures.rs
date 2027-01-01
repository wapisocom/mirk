//! The pictures of messages. The page sends each one while the message is still written, and the
//! message then names them. They lie beside the database, one folder per chat, and go with it.

use crate::{internal_error, json_error, remote_sessions, AppState};
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tracing::warn;

/// The page makes larger ones smaller before it sends them.
pub(crate) const MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_PER_MESSAGE: usize = 10;
/// A picture that no message names stays that long: the message may still be written.
const KEPT_UNUSED: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The ending and the type of a picture that all tools can read, by its first bytes.
fn kind_of(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some(("png", "image/png")),
        [0xff, 0xd8, 0xff, ..] => Some(("jpg", "image/jpeg")),
        [b'G', b'I', b'F', b'8', ..] => Some(("gif", "image/gif")),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => {
            Some(("webp", "image/webp"))
        }
        _ => None,
    }
}

/// Only names that [`add`] gives: they lead nowhere else.
fn is_name(name: &str) -> bool {
    let Some((id, ending)) = name.split_once('.') else {
        return false;
    };
    id.len() == 32
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && ["png", "jpg", "gif", "webp"].contains(&ending)
}

/// The name of a chat is also the name of its folder.
pub(crate) fn is_folder_name(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

impl AppState {
    /// Every database has a folder of its own: for another one, all of these chats would be gone.
    fn all_pictures(&self) -> Option<PathBuf> {
        let mut folder = self.store.path()?.into_os_string();
        folder.push(".pictures");
        Some(folder.into())
    }

    fn pictures_of(&self, thread_id: &str) -> Option<PathBuf> {
        is_folder_name(thread_id)
            .then(|| self.all_pictures())?
            .map(|all| all.join(thread_id))
    }

    /// The files of the pictures that a message names.
    pub(crate) fn picture_files(
        &self,
        thread_id: &str,
        names: &[String],
    ) -> Result<Vec<PathBuf>, &'static str> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        if names.len() > MAX_PER_MESSAGE {
            return Err("A message can have up to 10 pictures.");
        }
        let gone = "A picture of this message is gone. Add it again.";
        let folder = self.pictures_of(thread_id).ok_or(gone)?;
        let file = |name: &String| {
            let path = folder.join(name);
            (is_name(name) && path.is_file())
                .then_some(path)
                .ok_or(gone)
        };
        names.iter().map(file).collect()
    }

    pub(crate) fn forget_pictures(&self, thread_id: &str) {
        if let Some(folder) = self.pictures_of(thread_id) {
            remove(std::fs::remove_dir_all(folder));
        }
    }

    /// Removes the pictures of chats that are gone, and old ones that no message names.
    pub(crate) fn tidy_pictures(&self) -> anyhow::Result<()> {
        let Some(chats) = self.all_pictures().and_then(|all| all.read_dir().ok()) else {
            return Ok(());
        };
        for chat in chats.flatten() {
            let thread_id = chat.file_name().to_string_lossy().into_owned();
            if self.store.get_thread(&thread_id)?.is_none() {
                self.forget_pictures(&thread_id);
                continue;
            }
            let used: HashSet<String> = self.store.pictures_in(&thread_id)?.into_iter().collect();
            for file in std::fs::read_dir(chat.path())?.flatten() {
                let is_used = used.contains(file.file_name().to_string_lossy().as_ref());
                if !is_used && is_old(&file.path()) {
                    remove(std::fs::remove_file(file.path()));
                }
            }
        }
        Ok(())
    }
}

fn is_old(path: &Path) -> bool {
    let written = std::fs::metadata(path).and_then(|file| file.modified());
    let age = written.map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
    age.is_ok_and(|age| age > KEPT_UNUSED)
}

fn remove(done: std::io::Result<()>) {
    if let Err(err) = done.or_else(|err| match err.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(err),
    }) {
        warn!("removing pictures failed: {err}");
    }
}

/// Keeps a picture for a message that is still written.
pub(crate) async fn add(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    bytes: Bytes,
) -> Response {
    let Ok(Some(thread)) = state.store.get_thread(&thread_id) else {
        return json_error(StatusCode::NOT_FOUND, "Thread not found");
    };
    // Once Claude no longer has its session, such a chat goes on here.
    let is_claudes =
        remote_sessions::is_claude(&thread) && !remote_sessions::is_gone(&state, &thread);
    if thread.computer.is_some() || crate::cloud::is_codex(&thread) || is_claudes {
        let why = "This chat works on another computer, and pictures cannot be sent there yet.";
        return json_error(StatusCode::CONFLICT, why);
    }
    let Some((ending, _)) = kind_of(&bytes) else {
        let why = "This is no picture that the tools can read. Use PNG, JPEG, WebP or GIF.";
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, why);
    };
    let Some(folder) = state.pictures_of(&thread_id) else {
        let why = "This Mirk keeps nothing on the disk, so it takes no pictures.";
        return json_error(StatusCode::CONFLICT, why);
    };
    let name = format!("{}.{ending}", uuid::Uuid::new_v4().simple());
    let path = folder.join(&name);
    let written = async {
        tokio::fs::create_dir_all(&folder).await?;
        tokio::fs::write(&path, &bytes).await
    };
    match written.await {
        Ok(()) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "name": name })),
        )
            .into_response(),
        Err(err) => internal_error("Saving the picture", &anyhow::Error::from(err)),
    }
}

/// A picture, for the page that shows its message.
pub(crate) async fn show(
    AxumPath((thread_id, name)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Response {
    let gone = || json_error(StatusCode::NOT_FOUND, "This picture is gone.");
    let Some(folder) = state.pictures_of(&thread_id).filter(|_| is_name(&name)) else {
        return gone();
    };
    let Ok(bytes) = tokio::fs::read(folder.join(&name)).await else {
        return gone();
    };
    let Some((_, kind)) = kind_of(&bytes) else {
        return gone();
    };
    let headers = [
        (header::CONTENT_TYPE, kind),
        // A name never stands for another picture.
        (
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        ),
    ];
    (headers, bytes).into_response()
}
