//! Decides what becomes of a request from the internet.
//!
//! Without the password there is the page to sign in, and nothing else. Every check is made here: what
//! gets past is handed on with a mark, and the local checks are not asked again.

use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body, HttpBody};
use axum::extract::{ConnectInfo, Form, FromRequest, Request};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use flate2::{write::GzEncoder, Compression};
use serde::Deserialize;
use tower_service::Service;
use tracing::{info, warn};

use super::door::Guest;
use super::sign_in::{device, random, Known};
use super::{Name, ViaDoor, Web};
use crate::{auth, json_error, preview};

const COOKIE: &str = "__Host-mirk";
/// As long as an unused session lasts.
const COOKIE_LIVES: i64 = 30 * 24 * 60 * 60;
/// A page that is shown loads its files without a cookie. They are given to the network from which
/// somebody who is signed in came so short a time ago.
const SHOWN_WITHIN: i64 = 30 * 60;
const MAX_FORM_BYTES: usize = 1024;
const FORM_TIMEOUT: Duration = Duration::from_secs(10);
/// Tells the page that it has to sign in again.
const SIGN_IN_AGAIN: &str = "x-mirk-sign-in";

/// Not for a browser elsewhere, also when it is signed in: other computers that offer to work, the
/// window on this computer, and what the setup asks for.
const NEVER: [&str; 4] = ["/ws/agent", "/api/v1/desktop", "/download", "/health"];

/// The one value of a header. Two of them, or one that is no text, are an error.
fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut all = headers.get_all(name).iter();
    let first = all.next();
    if all.next().is_some() {
        return Err(());
    }
    first
        .map(|value| value.to_str())
        .transpose()
        .map_err(|_| ())
}

/// What a browser says about a request. A program can leave it out or make it up, but then it has no
/// cookie of somebody else.
struct Asked<'a> {
    host: Option<&'a str>,
    origin: Option<&'a str>,
    site: Option<&'a str>,
    mode: Option<&'a str>,
    dest: Option<&'a str>,
}

impl<'a> Asked<'a> {
    fn of(headers: &'a HeaderMap) -> Result<Self, ()> {
        Ok(Self {
            host: one(headers, "host")?,
            origin: one(headers, "origin")?,
            site: one(headers, "sec-fetch-site")?,
            mode: one(headers, "sec-fetch-mode")?,
            dest: one(headers, "sec-fetch-dest")?,
        })
    }

    fn is_from_elsewhere(&self) -> bool {
        !matches!(self.site, None | Some("none" | "same-origin"))
    }

    /// The person follows a link, or types the address.
    fn is_visit(&self) -> bool {
        matches!(self.mode, None | Some("navigate")) && matches!(self.dest, None | Some("document"))
    }
}

fn cookie_of(headers: &HeaderMap) -> Option<&str> {
    let all = headers.get_all(header::COOKIE).iter();
    let parts = all.filter_map(|all| all.to_str().ok());
    let mut parts = parts.flat_map(|all| all.split(';'));
    parts.find_map(|part| part.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

/// Given out at the sign-in, and sent back by the page, as the local page does with the token.
fn key_of(headers: &HeaderMap) -> Option<String> {
    auth::bearer_token(headers).or_else(|| Some(auth::ws_protocol_token(headers)?.1))
}

fn with_cookie(mut response: Response, cookie: &str, lives: i64) -> Response {
    let text =
        format!("{COOKIE}={cookie}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={lives}");
    if let Ok(value) = HeaderValue::from_str(&text) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

/// A page of the door itself. `script` is the sign that its only script carries.
fn page(status: StatusCode, html: String, script: Option<&str>) -> Response {
    let script = script.map_or_else(String::new, |sign| format!("script-src 'nonce-{sign}'; "));
    let policy = format!(
        "default-src 'none'; {script}style-src 'unsafe-inline'; form-action 'self'; \
        base-uri 'none'; frame-ancestors 'none'"
    );
    let mut response = (status, html).into_response();
    let headers = response.headers_mut();
    for (name, value) in [
        ("content-type", "text/html; charset=utf-8"),
        ("content-security-policy", policy.as_str()),
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        // Without this, a form is sent with `Origin: null`.
        ("referrer-policy", "same-origin"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
    ] {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(header::HeaderName::from_static(name), value);
        }
    }
    response
}

fn sign_in_page(status: StatusCode, wrong: Option<&str>) -> Response {
    let (field, text) = wrong.map_or_else(Default::default, |wrong| {
        (
            " aria-invalid=\"true\" aria-describedby=\"wrong\"",
            format!("<p class=\"wrong\" id=\"wrong\" role=\"alert\">{wrong}</p>\n"),
        )
    });
    let html = include_str!("sign_in.html")
        .replace("__WRONG_FIELD__", field)
        .replace("__WRONG__", &text);
    page(status, html, None)
}

/// A link on another page brings the person here without the cookie. From here on it is sent.
fn once_more() -> Response {
    let html = "<!DOCTYPE html><meta charset=\"UTF-8\"><title>Mirk</title>\
        <meta http-equiv=\"refresh\" content=\"0;url=/\"><a href=\"/\">Open Mirk</a>";
    page(StatusCode::OK, html.to_string(), None)
}

fn sign_in_first() -> Response {
    let mut response = json_error(StatusCode::UNAUTHORIZED, "Sign in to Mirk first.");
    let needed = HeaderValue::from_static("needed");
    response.headers_mut().insert(SIGN_IN_AGAIN, needed);
    response
}

fn refused(why: &str) -> Response {
    json_error(StatusCode::FORBIDDEN, why)
}

#[derive(Deserialize)]
struct Typed {
    password: String,
}

/// Tries the password that was typed.
async fn sign_in(web: &Web, guest: &Guest, peer: SocketAddr, request: Request) -> Response {
    let from = peer.ip();
    let wait = web.tries().wait(from, Instant::now());
    if let Some(wait) = wait {
        let minutes = wait.as_secs().div_ceil(60);
        let text = match minutes {
            1 => "Too many tries. Wait a minute.".to_string(),
            _ => format!("Too many tries. Wait {minutes} minutes."),
        };
        let mut response = sign_in_page(StatusCode::TOO_MANY_REQUESTS, Some(&text));
        let seconds = HeaderValue::from(wait.as_secs().max(1));
        response.headers_mut().insert(header::RETRY_AFTER, seconds);
        return response;
    }
    let agent = request.headers().get(header::USER_AGENT);
    let agent = agent.and_then(|agent| agent.to_str().ok());
    let device = device(agent.unwrap_or_default());
    let before = cookie_of(request.headers()).map(str::to_string);
    let (parts, body) = request.into_parts();
    let body = tokio::time::timeout(FORM_TIMEOUT, to_bytes(body, MAX_FORM_BYTES)).await;
    let Ok(Ok(body)) = body else {
        return sign_in_page(StatusCode::BAD_REQUEST, Some("Try again."));
    };
    let form = Request::from_parts(parts, Body::from(body));
    let Ok(Form(Typed { password })) = Form::from_request(form, &()).await else {
        return sign_in_page(StatusCode::BAD_REQUEST, Some("Try again."));
    };
    let begun = match web.is_password(&password) {
        true => web.begin_session(&password, from, &device, before.as_deref()),
        false => Ok(None),
    };
    let Some(begun) = begun.transpose() else {
        let count = web.tries().wrong(from, Instant::now());
        warn!("web: wrong password from {from} ({count})");
        let text = "That is not the password. Capitals and dashes do not matter.";
        return sign_in_page(StatusCode::FORBIDDEN, Some(text));
    };
    web.tries().right(from);
    let sign = random::<16>().map(hex::encode);
    let (secrets, sign) = match begun.and_then(|secrets| Ok((secrets, sign?))) {
        Ok(ready) => ready,
        Err(why) => {
            warn!("web: nobody can sign in: {why:#}");
            let text = "This did not work. Is the disk of the server full?";
            return sign_in_page(StatusCode::INTERNAL_SERVER_ERROR, Some(text));
        }
    };
    guest.is_known();
    info!("web: signed in from {from} ({device})");
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><meta charset=\"UTF-8\"><title>Mirk</title>\
        <body data-key=\"{key}\"><noscript>Mirk needs JavaScript.</noscript><script nonce=\"{sign}\">\
        try {{ localStorage.setItem(\"mirk_web_key\", document.body.dataset.key); }} catch (e) {{}}\
        location.replace(\"/\");</script></body></html>",
        key = secrets.key
    );
    let response = page(StatusCode::OK, html, Some(&sign));
    with_cookie(response, &secrets.cookie, COOKIE_LIVES)
}

fn signed_out() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    // Pictures of chats are kept for a year otherwise, and what was typed and not sent stays too.
    // Not the cookies: those of a control panel at the same address would go as well.
    let clear = HeaderValue::from_static("\"cache\", \"storage\"");
    response.headers_mut().insert("clear-site-data", clear);
    with_cookie(response, "", 0)
}

/// Files of a page that a chat made. The page has an origin of its own, so it gets no cookie.
async fn show(
    web: &Web,
    app: &Router,
    guest: &Guest,
    peer: SocketAddr,
    request: Request,
    known: Option<Known>,
) -> Response {
    let is_mine = known.as_ref().is_some_and(|known| known.has_key);
    let asked = Asked::of(request.headers());
    match asked.as_ref().map(|asked| (asked.dest, asked.site)) {
        // A page that somebody else wrote must not stand under the address of Mirk all by itself:
        // it could ask for the password.
        Ok((Some("document"), _)) => {
            return refused("This page is only shown within Mirk.");
        }
        // The page may load its files but not read them: it could send them away.
        Ok((Some("empty"), site)) => {
            if !is_mine || site != Some("same-origin") {
                return refused("A page that is shown cannot read files.");
            }
        }
        Ok((Some(_), _)) => {
            if known.is_none() && !web.is_used_from(peer.ip(), SHOWN_WITHIN) {
                return sign_in_first();
            }
        }
        // An older browser does not say what it wants the file for.
        _ => return refused("This browser is too old to show pages of a project."),
    }
    guest.is_known();
    hand_on(web, app, peer, request, None).await
}

async fn hand_on(
    web: &Web,
    app: &Router,
    peer: SocketAddr,
    mut request: Request,
    session: Option<Known>,
) -> Response {
    let packs = request.headers().get(header::ACCEPT_ENCODING);
    let packs = packs.is_some_and(|kinds| kinds.to_str().is_ok_and(|kinds| kinds.contains("gzip")));
    let is_signed_in = session.is_some();
    let via = ViaDoor {
        origin: web.origin(),
        is_signed_in,
        ended: session.map(|session| session.ended),
    };
    request.extensions_mut().insert(via);
    request.extensions_mut().insert(ConnectInfo(peer));
    match app.clone().call(request).await {
        Ok(response) if packs && is_signed_in => packed(response).await,
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// A smaller answer is not worth the work.
const PACK_FROM: u64 = 4 * 1024;

/// A long chat is megabytes of text, and a phone may be on a slow line.
async fn packed(response: Response) -> Response {
    let headers = response.headers();
    let kind = headers.get(header::CONTENT_TYPE);
    let is_json = kind.is_some_and(|kind| kind.as_bytes().starts_with(b"application/json"));
    let size = HttpBody::size_hint(response.body()).exact();
    if !is_json
        || headers.contains_key(header::CONTENT_ENCODING)
        || size.is_none_or(|size| size < PACK_FROM)
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(body) = to_bytes(body, usize::MAX).await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "The answer broke off.");
    };
    let plain = body.clone();
    let work = tokio::task::spawn_blocking(move || {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(&plain)?;
        gzip.finish()
    });
    let Ok(Ok(small)) = work.await else {
        return Response::from_parts(parts, body.into());
    };
    let headers = &mut parts.headers;
    headers.insert(header::CONTENT_LENGTH, small.len().into());
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    Response::from_parts(parts, small.into())
}

pub(super) async fn answer(
    web: &Arc<Web>,
    app: &Router,
    guest: &Guest,
    peer: SocketAddr,
    request: Request,
) -> Response {
    let mut response = checked(web, app, guest, peer, request).await;
    // Browsers do not remember this for an address. It counts for all ports of a name, and with one of
    // its own, Mirk is not the only one there.
    let is_alone = web.live().port == 443;
    if is_alone && matches!(web.name(), Some(Name::Dns(_))) {
        let always = HeaderValue::from_static("max-age=31536000");
        response
            .headers_mut()
            .insert(header::STRICT_TRANSPORT_SECURITY, always);
    }
    response
}

async fn checked(
    web: &Arc<Web>,
    app: &Router,
    guest: &Guest,
    peer: SocketAddr,
    request: Request,
) -> Response {
    let headers = request.headers();
    let (method, path) = (request.method(), request.uri().path());
    let Ok(asked) = Asked::of(headers) else {
        return json_error(StatusCode::BAD_REQUEST, "This request is unclear.");
    };
    // A whole address in the first line would count more than the name below it.
    if request.uri().authority().is_some() || !asked.host.is_some_and(|host| web.is_host(host)) {
        return json_error(
            StatusCode::MISDIRECTED_REQUEST,
            "This is not the address of this Mirk.",
        );
    }

    let is_read = matches!(*method, Method::GET | Method::HEAD);
    let is_shown = *method == Method::GET && web.shows(path);
    // Another program on this server with a page of its own counts as "the same site".
    let is_own = asked.origin.is_some_and(|origin| *origin == *web.origin());
    let is_socket = headers.contains_key(header::UPGRADE) || path.starts_with("/ws/");
    let needs_origin = !is_read || is_socket;
    if !is_own && !is_shown && (asked.origin.is_some() || needs_origin) {
        return refused("Mirk only accepts requests from its own page.");
    }
    let is_start = is_read && matches!(path, "/" | "/sign-in");
    if asked.is_from_elsewhere() && !is_shown && !(is_start && asked.is_visit()) {
        return refused("Mirk only accepts requests from its own page.");
    }

    let cookie = cookie_of(headers).map(str::to_string);
    let key = key_of(headers);
    let known = cookie
        .as_deref()
        .and_then(|cookie| web.find_session(cookie, key.as_deref(), peer.ip()));

    if path.starts_with(preview::PREFIX) {
        if !is_shown {
            return json_error(StatusCode::NOT_FOUND, "There is no such file here.");
        }
        return show(web, app, guest, peer, request, known).await;
    }
    if path == "/sign-in" {
        return match *method {
            Method::POST => sign_in(web, guest, peer, request).await,
            Method::GET | Method::HEAD => sign_in_page(StatusCode::OK, None),
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    }
    let Some(known) = known else {
        return match path {
            "/" if is_read && asked.is_from_elsewhere() => once_more(),
            "/" if is_read => sign_in_page(StatusCode::OK, None),
            _ => sign_in_first(),
        };
    };
    // The cookie alone is not enough for that: other programs on the server can get it.
    if known.has_key {
        guest.is_known();
    }

    let needs_key = path.starts_with("/api/") || path.starts_with("/ws/") || path == "/sign-out";
    if needs_key && !known.has_key {
        return sign_in_first();
    }
    if path == "/sign-out" {
        if *method != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        let everywhere = request.uri().query() == Some("everywhere");
        match cookie.filter(|_| !everywhere) {
            Some(cookie) => web.end_session(&cookie),
            None => web.end_all_sessions(),
        }
        return signed_out();
    }
    let is_below = |start: &&str| {
        let rest = path.strip_prefix(*start);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let changes_the_door = path.starts_with("/api/v1/web") && !is_read;
    if changes_the_door || NEVER.iter().any(is_below) {
        return json_error(
            StatusCode::NOT_FOUND,
            "This is only possible on the server itself.",
        );
    }
    let longer = cookie.filter(|_| path == "/" && known.is_old);
    let response = hand_on(web, app, peer, request, Some(known)).await;
    match longer {
        Some(cookie) => with_cookie(response, &cookie, COOKIE_LIVES),
        None => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_that_comes_twice_is_no_answer() {
        let mut headers = HeaderMap::new();
        assert_eq!(one(&headers, "host"), Ok(None));
        headers.append("host", "a".parse().unwrap());
        assert_eq!(one(&headers, "host"), Ok(Some("a")));
        headers.append("host", "b".parse().unwrap());
        assert_eq!(one(&headers, "host"), Err(()));
        headers.insert("host", HeaderValue::from_bytes(b"\xff").unwrap());
        assert_eq!(one(&headers, "host"), Err(()));
    }

    #[test]
    fn the_cookie_is_found_among_others() {
        let with = |text: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, text.parse().unwrap());
            cookie_of(&headers).map(str::to_string)
        };
        assert_eq!(with("a=b; __Host-mirk=12; c=d").as_deref(), Some("12"));
        assert_eq!(with("__Host-mirk=12").as_deref(), Some("12"));
        assert_eq!(with("__Host-mirkx=12; mirk=3; x__Host-mirk=4"), None);
    }

    #[test]
    fn the_page_to_sign_in_says_what_was_wrong_and_nothing_else() {
        let html = include_str!("sign_in.html");
        for name in ["__WRONG_FIELD__", "__WRONG__"] {
            assert_eq!(html.matches(name).count(), 1, "{name}");
        }
        // Everything is in the one file: whoever has no password gets no other.
        for part in ["src=", "<link", "<script", "url("] {
            assert!(!html.contains(part), "{part}");
        }
    }
}
