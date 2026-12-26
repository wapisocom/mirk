//! Signing in to another computer from the window: Mirk shows what ssh asks, the person answers.
//! See [`mirk_bridge::ssh_sign_in`]. The answers go straight to ssh; nothing here keeps or logs them.

use crate::{computers::not_here, json_error, AppState};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use mirk_bridge::ssh;
use mirk_bridge::ssh_sign_in::{self as ssh_in, Asks, Failed, FailedAs, KnownKey, Question};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

/// A page asks again after this long without news.
const LONGEST_WAIT: Duration = Duration::from_secs(20);
/// The end of a sign-in can be read for this long.
const KEPT_FOR: Duration = Duration::from_secs(15 * 60);
const LONGEST_ANSWER: usize = 1024;

#[derive(Default)]
pub(crate) struct SignIns {
    all: Mutex<HashMap<String, Arc<SignIn>>>,
}

struct SignIn {
    host: String,
    begun: Instant,
    now: watch::Sender<View>,
    /// Where the answer to the open question goes, and the number of the question.
    reply: Mutex<Option<(u32, oneshot::Sender<String>)>>,
    known: Mutex<Option<KnownKey>>,
    work: Mutex<Option<tokio::task::AbortHandle>>,
}

#[derive(Clone, Serialize)]
struct View {
    id: String,
    host: String,
    /// Goes up with every change.
    version: u32,
    #[serde(flatten)]
    state: Stage,
}

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Stage {
    Working,
    Asking {
        question: u32,
        kind: Asks,
        text: String,
        from: Option<String>,
        fingerprint: Option<String>,
        again: bool,
    },
    Done,
    Failed {
        kind: FailedAs,
        message: String,
        fingerprint: Option<String>,
        /// The old key can be taken off the list here.
        can_replace: bool,
        /// What lets Mirk in when the person runs it there.
        command: Option<String>,
    },
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SignIn {
    fn set(&self, state: Stage) {
        self.now.send_modify(|view| {
            view.version += 1;
            view.state = state;
        });
    }

    fn is_over(&self) -> bool {
        matches!(self.now.borrow().state, Stage::Done | Stage::Failed { .. })
    }

    fn ask(&self, question: Question) {
        let number = self.now.borrow().version + 1;
        *lock(&self.reply) = Some((number, question.reply));
        self.set(Stage::Asking {
            question: number,
            kind: question.kind,
            text: question.text,
            from: question.from,
            fingerprint: question.fingerprint,
            again: question.again,
        });
    }

    fn fail(&self, failed: Failed) {
        let by_hand = matches!(failed.kind, FailedAs::Refused);
        let command = by_hand.then(|| ssh_in::command_by_hand(&self.host));
        let can_replace = failed.known.is_some();
        *lock(&self.known) = failed.known;
        self.set(Stage::Failed {
            kind: failed.kind,
            message: failed.message,
            fingerprint: failed.fingerprint,
            can_replace,
            command: command.flatten(),
        });
    }

    async fn go_through(&self) {
        let (questions, mut asked) = mpsc::channel(1);
        let signing_in = ssh_in::sign_in(&self.host, questions);
        tokio::pin!(signing_in);
        let end = loop {
            tokio::select! {
                end = &mut signing_in => break end,
                Some(question) = asked.recv() => self.ask(question),
            }
        };
        lock(&self.reply).take();
        match end {
            Ok(()) => self.set(Stage::Done),
            Err(failed) => self.fail(failed),
        }
    }

    fn stop(&self) {
        if let Some(work) = lock(&self.work).take() {
            work.abort();
        }
    }
}

impl SignIns {
    fn get(&self, id: &str) -> Option<Arc<SignIn>> {
        lock(&self.all).get(id).cloned()
    }

    pub(crate) fn is_open(&self, host: &str) -> bool {
        lock(&self.all)
            .values()
            .any(|one| one.host == host && !one.is_over())
    }

    /// One at a time for each computer: the new one takes the place of an open one.
    fn begin(&self, host: String) -> View {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let view = View {
            id: id.clone(),
            host: host.clone(),
            version: 0,
            state: Stage::Working,
        };
        let sign_in = Arc::new(SignIn {
            host,
            begun: Instant::now(),
            now: watch::Sender::new(view.clone()),
            reply: Mutex::default(),
            known: Mutex::default(),
            work: Mutex::default(),
        });
        let mut all = lock(&self.all);
        all.retain(|_, other| {
            let stays = other.host != sign_in.host
                && !(other.is_over() && other.begun.elapsed() > KEPT_FOR);
            if !stays {
                other.stop();
            }
            stays
        });
        let work = tokio::spawn({
            let sign_in = sign_in.clone();
            async move { sign_in.go_through().await }
        });
        *lock(&sign_in.work) = Some(work.abort_handle());
        all.insert(id, sign_in);
        view
    }
}

fn gone() -> Response {
    json_error(
        StatusCode::NOT_FOUND,
        "This sign-in is over. Connect again to begin a new one.",
    )
}

#[derive(Deserialize)]
pub(crate) struct BeginBody {
    host: String,
    /// A sign-in that failed because the computer has a new key, which the person trusts.
    replaces: Option<String>,
}

pub(crate) async fn begin_handler(
    State(state): State<AppState>,
    Json(body): Json<BeginBody>,
) -> Response {
    if let Some(refused) = not_here(&state) {
        return refused;
    }
    let host = match ssh::typed_host(&body.host) {
        Ok(host) => host,
        Err(why) => return json_error(StatusCode::BAD_REQUEST, &why),
    };
    if let Some(old) = &body.replaces {
        let old = state.sign_ins.get(old).filter(|old| old.host == host);
        let Some(known) = old.and_then(|old| lock(&old.known).take()) else {
            return gone();
        };
        let forgot = tokio::task::spawn_blocking(move || ssh_in::forget(&known)).await;
        if let Ok(Err(why)) = forgot {
            return json_error(StatusCode::BAD_GATEWAY, &why.to_string());
        }
    }
    let view = state.sign_ins.begin(host);
    if let Some(sign_in) = state.sign_ins.get(&view.id) {
        let (mut news, host) = (sign_in.now.subscribe(), view.host.clone());
        tokio::spawn(async move {
            let is_done = |view: &View| matches!(view.state, Stage::Done);
            // An error: it was ended without that.
            if news.wait_for(is_done).await.is_ok() {
                state.drop_key_if_never_used(host).await;
            }
        });
    }
    (StatusCode::CREATED, Json(view)).into_response()
}

#[derive(Deserialize)]
pub(crate) struct LookQuery {
    /// The version the page knows. The answer waits for a newer one.
    after: Option<u32>,
}

pub(crate) async fn look_handler(
    Path(id): Path<String>,
    Query(query): Query<LookQuery>,
    State(state): State<AppState>,
) -> Response {
    let Some(sign_in) = state.sign_ins.get(&id) else {
        return gone();
    };
    let mut news = sign_in.now.subscribe();
    let is_new = |view: &View| query.after.is_none_or(|after| view.version > after);
    let _ = tokio::time::timeout(LONGEST_WAIT, news.wait_for(is_new)).await;
    let view = sign_in.now.borrow().clone();
    Json(view).into_response()
}

#[derive(Deserialize)]
pub(crate) struct AnswerBody {
    question: u32,
    answer: String,
}

pub(crate) async fn answer_handler(
    Path(id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<AnswerBody>,
) -> Response {
    let Some(sign_in) = state.sign_ins.get(&id) else {
        return gone();
    };
    if body.answer.len() > LONGEST_ANSWER {
        return json_error(StatusCode::BAD_REQUEST, "This answer is too long.");
    }
    let reply = lock(&sign_in.reply).take_if(|(number, _)| *number == body.question);
    let Some((_, reply)) = reply else {
        return json_error(StatusCode::CONFLICT, "This question is over.");
    };
    // Before the answer: ssh can be quick with its next question.
    sign_in.set(Stage::Working);
    if reply.send(body.answer).is_err() {
        return gone();
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn end_handler(Path(id): Path<String>, State(state): State<AppState>) -> Response {
    let ended = lock(&state.sign_ins.all).remove(&id);
    match ended {
        Some(sign_in) => {
            sign_in.stop();
            StatusCode::NO_CONTENT.into_response()
        }
        None => gone(),
    }
}
