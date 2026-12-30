//! A request that arrives twice runs once.
//!
//! A connection can break after Mirk did the work and before the page has the answer. The page then
//! asks again, and a browser even repeats a request by itself when a kept connection is gone.
//! Without a name for the request a message would run twice, and a second Stop would end the next
//! message of the queue. So the page names each request that changes something with a random id in
//! [`HEADER`]. The first one runs, to its end, also when nobody waits for it any more; every other
//! one with the same id gets the answer of the first.

use crate::{json_error, AppState};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Request, State},
    http::{
        header::{CONTENT_LENGTH, CONTENT_TYPE},
        request::Parts,
        HeaderMap, HeaderValue, Method, StatusCode,
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub(crate) const HEADER: &str = "x-mirk-request";

/// Longer than any page goes on asking: see `STOPS_ASKING_AFTER_MS` in app.js.
const KEPT_FOR: Duration = Duration::from_secs(900);
/// Long enough to write a message into the list. Its turn is not waited for.
const TAKING_IN: Duration = Duration::from_secs(3);
/// All kept answers together; the oldest go first.
const KEPT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    since: Instant,
}

impl Answer {
    async fn of(response: Response) -> Self {
        let (parts, body) = response.into_parts();
        match to_bytes(body, usize::MAX).await {
            Ok(body) => Self {
                status: parts.status,
                headers: parts.headers,
                body,
                since: Instant::now(),
            },
            Err(_) => Self::broken(),
        }
    }

    fn broken() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            headers: HeaderMap::new(),
            body: Bytes::new(),
            since: Instant::now(),
        }
    }

    fn stopped() -> Self {
        let body = serde_json::json!({
            "error": "This message was stopped before it was sent.",
            "code": "message_stopped",
        });
        Self {
            status: StatusCode::CONFLICT,
            headers: HeaderMap::from_iter([(
                CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )]),
            body: body.to_string().into(),
            since: Instant::now(),
        }
    }
}

impl IntoResponse for Answer {
    fn into_response(self) -> Response {
        (self.status, self.headers, self.body).into_response()
    }
}

type Heard = watch::Receiver<Option<Answer>>;

struct Known {
    id: String,
    /// Method and address. An id is good for one request only. `None`: for a message that was stopped
    /// before it came.
    what: Option<String>,
    answer: Heard,
}

#[derive(Default)]
pub(crate) struct Repeats(Mutex<Vec<Known>>);

enum Entry {
    First(watch::Sender<Option<Answer>>, Heard),
    Again(Heard),
    OtherRequest,
}

impl Repeats {
    fn known(&self) -> MutexGuard<'_, Vec<Known>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The person stops a message while the page does not know yet whether it came. One that is on its
    /// way must not begin afterwards. One that is just being taken in is waited for, so that it can be
    /// stopped like any other.
    pub(crate) async fn stop(&self, id: &str) {
        let coming = {
            let mut known = self.known();
            let coming = known.iter().find(|one| one.id == id);
            let coming = coming.map(|one| one.answer.clone());
            if coming.is_none() {
                known.push(Known {
                    id: id.to_string(),
                    what: None,
                    answer: watch::channel(Some(Answer::stopped())).1,
                });
            }
            coming
        };
        if let Some(mut coming) = coming {
            let taken_in = coming.wait_for(Option::is_some);
            let _ = tokio::time::timeout(TAKING_IN, taken_in).await;
        }
    }

    fn enter(&self, id: &str, what: &str) -> Entry {
        let mut known = self.known();
        let mut room = KEPT_BYTES;
        // From the newest to the oldest, and one that still runs always stays.
        for at in (0..known.len()).rev() {
            let stays = known[at].answer.borrow().as_ref().is_none_or(|answer| {
                let fits = room.checked_sub(answer.body.len());
                room = fits.unwrap_or(0);
                fits.is_some() && answer.since.elapsed() < KEPT_FOR
            });
            if !stays {
                known.remove(at);
            }
        }
        if let Some(one) = known.iter().find(|one| one.id == id) {
            return if one.what.as_deref().is_none_or(|first| first == what) {
                Entry::Again(one.answer.clone())
            } else {
                Entry::OtherRequest
            };
        }
        let (tell, heard) = watch::channel(None);
        known.push(Known {
            id: id.to_string(),
            what: Some(what.to_string()),
            answer: heard.clone(),
        });
        Entry::First(tell, heard)
    }
}

pub(crate) fn is_id(id: &str) -> bool {
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    id.len() == 32 && id.bytes().all(is_hex)
}

/// The id of a request, when it has one that can be used.
pub(crate) fn id_of(headers: &HeaderMap) -> Option<String> {
    let id = headers.get(HEADER)?.to_str().ok()?;
    is_id(id).then(|| id.to_string())
}

/// Only below the address where a request has shown its token by now: nobody else may make Mirk keep
/// something.
fn name_of(parts: &Parts) -> Option<(String, String)> {
    let changes = ![Method::GET, Method::HEAD, Method::OPTIONS].contains(&parts.method);
    let is_ours = parts.uri.path().starts_with("/api/v1/");
    let id = id_of(&parts.headers).filter(|_| changes && is_ours)?;
    Some((id, format!("{} {}", parts.method, parts.uri)))
}

/// The most that the handler of this address reads.
fn limit_of(path: &str) -> usize {
    match path {
        "/api/v1/import/claude-export" => crate::CLAUDE_EXPORT_MAX_BYTES,
        "/api/v1/external-sessions/import-raw" => crate::IMPORT_RAW_MAX_BYTES,
        path if path.starts_with("/api/v1/threads/") && path.ends_with("/pictures") => {
            crate::pictures::MAX_BYTES
        }
        _ => crate::DEFAULT_BODY_LIMIT_BYTES,
    }
}

pub(crate) async fn once(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let Some((id, what)) = name_of(&parts) else {
        return next.run(Request::from_parts(parts, body)).await;
    };
    let limit = limit_of(parts.uri.path());
    let length = parts.headers.get(CONTENT_LENGTH);
    let length = length.and_then(|length| length.to_str().ok()?.parse::<usize>().ok());
    if length.is_some_and(|length| length > limit) {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "The request is too large.");
    }
    // A request that breaks off half-way has not arrived, so its repeat has to run.
    let Ok(body) = to_bytes(body, limit).await else {
        return json_error(StatusCode::BAD_REQUEST, "The request did not arrive whole.");
    };
    let mut heard = match state.repeats.enter(&id, &what) {
        Entry::Again(heard) => heard,
        Entry::OtherRequest => {
            return json_error(
                StatusCode::CONFLICT,
                "This request id belongs to another request.",
            )
        }
        Entry::First(tell, heard) => {
            let request = Request::from_parts(parts, Body::from(body));
            let work = tokio::spawn(async move { Answer::of(next.run(request).await).await });
            tokio::spawn(async move {
                let answer = work.await.unwrap_or_else(|_| Answer::broken());
                tell.send_replace(Some(answer));
            });
            heard
        }
    };
    let answer = heard.wait_for(Option::is_some).await;
    let answer = answer.ok().and_then(|answer| answer.clone());
    answer.unwrap_or_else(Answer::broken).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn answer(bytes: usize) -> Answer {
        Answer {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: vec![b'x'; bytes].into(),
            since: Instant::now(),
        }
    }

    fn first(repeats: &Repeats, id: &str) -> watch::Sender<Option<Answer>> {
        match repeats.enter(id, "POST /api/v1/a") {
            Entry::First(tell, _) => tell,
            _ => panic!("{id} is known already"),
        }
    }

    fn is_known(repeats: &Repeats, id: &str) -> bool {
        matches!(repeats.enter(id, "POST /api/v1/a"), Entry::Again(_))
    }

    #[test]
    fn an_id_is_good_for_one_request() {
        let repeats = Repeats::default();
        let _running = first(&repeats, ID);
        assert!(is_known(&repeats, ID));
        let other = repeats.enter(ID, "POST /api/v1/b");
        assert!(matches!(other, Entry::OtherRequest));
    }

    #[tokio::test]
    async fn a_message_that_was_stopped_before_it_came_does_not_begin() {
        let repeats = Repeats::default();
        repeats.stop(ID).await;
        let Entry::Again(heard) = repeats.enter(ID, "POST /api/v1/a") else {
            panic!("it begins");
        };
        let status = heard.borrow().as_ref().map(|answer| answer.status);
        assert_eq!(status, Some(StatusCode::CONFLICT));

        // One that is here already is waited for.
        let tell = first(&repeats, "coming");
        let (stopped, _) = tokio::join!(repeats.stop("coming"), async {
            tokio::task::yield_now().await;
            tell.send_replace(Some(answer(1)));
        });
        assert_eq!(stopped, ());
        assert!(is_known(&repeats, "coming"));
    }

    #[test]
    fn only_random_ids_of_changes_count() {
        let named = |method: Method, path: &str, id: &str| {
            let request = Request::builder().method(method).uri(path);
            let request = request.header(HEADER, id).body(()).unwrap();
            name_of(&request.into_parts().0)
        };
        let expected = (ID.to_string(), "POST /api/v1/a".to_string());
        assert_eq!(named(Method::POST, "/api/v1/a", ID), Some(expected));
        assert_eq!(named(Method::GET, "/api/v1/a", ID), None);
        assert_eq!(named(Method::POST, "/api/v1/a", "1"), None);
        let other = ID.to_uppercase();
        assert_eq!(named(Method::POST, "/api/v1/a", &other), None);
        // These ask for no token.
        assert_eq!(named(Method::POST, "/health", ID), None);
    }

    #[test]
    fn old_and_large_answers_go_and_running_requests_stay() {
        let repeats = Repeats::default();
        let _running = first(&repeats, "running");
        let mut old = answer(1);
        let Some(then) = Instant::now().checked_sub(KEPT_FOR) else {
            return; // The computer has only just started.
        };
        old.since = then;
        first(&repeats, "old").send_replace(Some(old));
        first(&repeats, "large").send_replace(Some(answer(KEPT_BYTES)));
        assert!(is_known(&repeats, "large"));
        first(&repeats, "small").send_replace(Some(answer(1)));
        assert!(is_known(&repeats, "small"));
        assert!(is_known(&repeats, "running"));
        drop(first(&repeats, "old"));
        drop(first(&repeats, "large"));
    }
}
