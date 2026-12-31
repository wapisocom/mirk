//! What the chats used and how long the answers took, for the page.

use super::*;

#[derive(Deserialize)]
pub(crate) struct Period {
    days: Option<u32>,
}

pub(crate) async fn report(
    State(state): State<AppState>,
    Query(period): Query<Period>,
) -> axum::response::Response {
    let days = period.days.unwrap_or(30).clamp(1, 366);
    let since = Utc::now() - chrono::Duration::days(days.into());
    let work = state.store.work_report(since);
    match state.store.token_report(since).and_then(|r| Ok((r, work?))) {
        Ok((report, work)) => {
            let body = serde_json::json!({"days": days, "report": report, "work": work});
            Json(body).into_response()
        }
        Err(err) => internal_error("Reading the token use", &err),
    }
}

pub(crate) async fn of_chat(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
) -> axum::response::Response {
    match state.store.chat_tokens(&thread_id) {
        Ok(tokens) => Json(tokens).into_response(),
        Err(err) => internal_error("Reading the tokens of the chat", &err),
    }
}
