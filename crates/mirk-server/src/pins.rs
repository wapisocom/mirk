//! Keeps chats at the top of the list, see `mirk_store::pins`.

use super::*;
use anyhow::Result;

/// The most chats that one wish names: a chat with everything under it.
const MOST: usize = 1000;

#[derive(Deserialize)]
pub(crate) struct PinBody {
    #[serde(default)]
    threads: Vec<String>,
    /// A session in the list of Claude, which may have no chat here yet.
    #[serde(default)]
    session: Option<String>,
    pinned: bool,
}

impl AppState {
    /// Returns whether there is such a chat.
    fn pin(&self, mut threads: Vec<String>, session: Option<&str>, pinned: bool) -> Result<bool> {
        if let Some(session) = session {
            // The page may not know yet that it has a chat.
            if threads.is_empty() {
                let mut own = self.store.threads_by_remote_name("claude")?;
                let own = own.remove(session).unwrap_or_default();
                threads.extend(own.into_iter().next());
            }
            if threads.is_empty() || !pinned {
                threads.extend(self.store.remote_chat_of(session)?);
            }
            let names = self.names_of_session(session)?;
            if !pinned {
                for name in &names {
                    self.store.set_session_pinned(name, false)?;
                }
            } else if threads.is_empty() {
                let known = self.store.pinned_sessions()?;
                if !names.iter().any(|name| known.contains_key(name)) {
                    self.store.set_session_pinned(session, true)?;
                }
            }
        } else if pinned {
            let mut is_there = false;
            for id in &threads {
                is_there |= self.store.get_thread(id)?.is_some();
            }
            if !is_there {
                return Ok(false);
            }
        }
        self.store.set_chats_pinned(&threads, pinned)?;
        Ok(true)
    }
}

pub(crate) async fn pin_handler(
    State(state): State<AppState>,
    Json(body): Json<PinBody>,
) -> axum::response::Response {
    let threads = body.threads;
    if threads.len() > MOST {
        return json_error(StatusCode::BAD_REQUEST, "These are too many chats");
    }
    let session = match &body.session {
        None => None,
        Some(name) => match remote_sessions::session_id_of(name) {
            Some(id) => Some(id),
            None => return remote_sessions::not_a_session(),
        },
    };
    match state.pin(threads, session.as_deref(), body.pinned) {
        Ok(true) => {}
        Ok(false) => return json_error(StatusCode::NOT_FOUND, "Thread not found"),
        Err(err) => return internal_error("Pinning the chat", &err),
    }
    state.tell_chats_changed();
    if session.is_some() {
        state.tell_remote_sessions_changed();
    }
    StatusCode::NO_CONTENT.into_response()
}
