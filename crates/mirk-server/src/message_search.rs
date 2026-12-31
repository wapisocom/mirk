//! Finds chats by what was said in them.

use super::{internal_error, AppState};
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use mirk_store::SearchLimits;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const LIMITS: SearchLimits = SearchLimits {
    chats: 40,
    time: Duration::from_secs(5),
};
/// Nobody types more, and a whole page of pasted text would be found nowhere.
const MOST_CHARS: usize = 200;

#[derive(Deserialize)]
pub(crate) struct SearchQuery {
    q: String,
    /// `local` or `remote`, like the list of chats.
    origin: Option<String>,
}

/// Says that the page does not wait any more: it asks anew with every key.
struct Waits(Arc<AtomicBool>);

impl Drop for Waits {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

pub(crate) async fn handler(
    State(state): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> Response {
    let words: String = query.q.chars().take(MOST_CHARS).collect();
    let is_wanted = Arc::new(AtomicBool::new(true));
    let _waits = Waits(is_wanted.clone());
    let store = state.store.clone();
    let found = tokio::task::spawn_blocking(move || {
        let is_wanted = || is_wanted.load(Ordering::Relaxed);
        store.search_messages(&words, query.origin.as_deref(), &LIMITS, &is_wanted)
    });
    match found.await {
        Ok(Ok(found)) => Json(found).into_response(),
        Ok(Err(err)) => internal_error("Searching the messages", &err),
        Err(err) => internal_error("Searching the messages", &err),
    }
}
