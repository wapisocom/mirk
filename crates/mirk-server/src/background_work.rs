//! What a tool has started in a chat and left running beside its answers, such as a dev server. The
//! page lists it above the message box and can stop it there.

use crate::{internal_error, json_error, redact_sensitive_text, AppState};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use mirk_bridge::agents::{self, BackgroundTask};
use mirk_core::protocol::ServerWsEvent;
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;

impl AppState {
    /// The sessions of a chat in which something runs or has just ended. A chat can have gone on in
    /// another session since.
    pub(crate) fn sessions_with_background_work(&self, thread_id: &str) -> Vec<String> {
        let mut sessions = agents::sessions_with_background_tasks();
        sessions.retain(|session| {
            let thread = self.store.thread_of_agent_session(session);
            thread.ok().flatten().as_deref() == Some(thread_id)
        });
        sessions
    }

    /// Where something runs or has just ended.
    pub(crate) fn chats_with_background_work(&self) -> Vec<String> {
        let sessions = agents::sessions_with_background_tasks();
        let chats = sessions.iter().filter_map(|session| {
            let thread = self.store.thread_of_agent_session(session);
            thread.ok().flatten()
        });
        let mut chats: Vec<String> = chats.collect();
        chats.sort_unstable();
        chats.dedup();
        chats
    }

    pub(crate) fn background_work(&self, thread_id: &str) -> Vec<BackgroundTask> {
        let sessions = self.sessions_with_background_work(thread_id);
        let tasks = sessions.iter().flat_map(|id| agents::background_tasks(id));
        let mut tasks: Vec<_> = tasks.map(without_secrets).collect();
        tasks.sort_by_key(|task| task.since_ms);
        tasks
    }

    /// The chat is about to be deleted. What runs in it would go on with nobody to stop it.
    pub(crate) fn end_background_work(&self, thread_id: &str) {
        for session in self.sessions_with_background_work(thread_id) {
            agents::let_go(&session);
        }
    }

    /// Tells the page whenever something begins or ends beside the answers.
    pub(crate) fn follow_background_work(&self) {
        let state = self.clone();
        let mut changes = agents::background_changes();
        let mut shutdown = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            loop {
                let change = tokio::select! {
                    change = changes.recv() => change,
                    _ = shutdown.wait_for(|stop| *stop) => return,
                };
                let sessions = match change {
                    Ok(session) => vec![session],
                    Err(RecvError::Lagged(_)) => agents::sessions_with_background_tasks(),
                    Err(RecvError::Closed) => return,
                };
                for session in sessions {
                    state.tell_background_work(&session);
                }
            }
        });
    }

    fn tell_background_work(&self, agent_session: &str) {
        let thread = self.store.thread_of_agent_session(agent_session);
        let thread = thread.and_then(|id| match id {
            Some(id) => self.store.get_thread(&id),
            None => Ok(None),
        });
        match thread {
            Ok(Some(thread)) => {
                let tasks = self.background_work(&thread.thread_id);
                let tasks = tasks.iter().map(|task| serde_json::json!(task)).collect();
                let _ = self.events_tx.send(ServerWsEvent::BackgroundWork {
                    session_id: thread.session_id,
                    thread_id: thread.thread_id,
                    tasks,
                });
            }
            Ok(None) => {}
            Err(err) => warn!("finding the chat of background work failed: {err:#}"),
        }
    }
}

fn without_secrets(task: BackgroundTask) -> BackgroundTask {
    let clean = |text: String| redact_sensitive_text(&text);
    BackgroundTask {
        title: clean(task.title),
        command: task.command.map(clean),
        ended: task.ended.map(|end| agents::BackgroundEnd {
            words: clean(end.words),
            ..end
        }),
        ..task
    }
}

/// Stops something that runs, or takes away the note about something that has ended.
pub(crate) async fn stop_handler(
    AxumPath((thread_id, task_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Response {
    match state.store.get_thread(&thread_id) {
        Ok(Some(_)) => {}
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "Thread not found"),
        Err(err) => return internal_error("Reading the thread", &err),
    }
    let sessions = state.sessions_with_background_work(&thread_id);
    let mut stopped = sessions
        .iter()
        .filter(|session| agents::stop_background_task(session, &task_id));
    let found = stopped.next().is_some();
    // The page may show something that is gone already.
    let tasks = state.background_work(&thread_id);
    Json(serde_json::json!({ "found": found, "tasks": tasks })).into_response()
}
