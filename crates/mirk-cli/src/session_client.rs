//! HTTP / WebSocket client used by `mirk session ...` and the "already running" probe.
//!
//! Everything here is plain functions over a server URL and an access token so it can be
//! tested against an in-process `mirkd`.

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use mirk_core::{protocol::ClientWsRequest, ClientOrigin, EffortLevel, RoutingMode};
use reqwest::{Client, Response, StatusCode, Url};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(not(test))]
const RECONNECT_BASE_MS: u64 = 1000;
#[cfg(test)]
const RECONNECT_BASE_MS: u64 = 10;

/// Client with a bounded timeout that presents the access token on every request.
pub fn build_client(token: Option<&str>) -> Result<Client> {
    let client = client_with(token)?.build();
    client.context("Cannot create the HTTP client")
}

/// The same for a Mirk on this computer. A proxy must not get the token, and would not find it.
pub fn build_near_client(token: &str) -> Result<Client> {
    let client = client_with(Some(token))?.no_proxy().build();
    client.context("Cannot create the HTTP client")
}

fn client_with(token: Option<&str>) -> Result<reqwest::ClientBuilder> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(t) = token {
        let mut v = reqwest::header::HeaderValue::from_str(&format!("Bearer {t}"))
            .context("access token contains characters that cannot be sent in a header")?;
        v.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, v);
    }
    Ok(Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .default_headers(headers))
}

/// `{server}/{segments...}` with every segment percent-encoded (an id containing `/`, `?`
/// or `#` can never change the request path).
pub fn endpoint(server: &str, segments: &[&str]) -> Result<Url> {
    let mut url = Url::parse(server.trim_end_matches('/'))
        .with_context(|| format!("`{server}` is not a valid server URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("Server URL must start with http:// or https://");
    }
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .map_err(|_| anyhow!("Server URL cannot be used as a base"))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

/// `ws(s)://.../ws/client` for the given HTTP server URL.
pub fn client_ws_url(server: &str) -> Result<Url> {
    let mut url = endpoint(server, &["ws", "client"])?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|_| anyhow!("Cannot derive a WebSocket URL from `{server}`"))?;
    Ok(url)
}

/// Turns transport errors into advice a person can act on.
pub fn describe_send_error(err: reqwest::Error, server: &str) -> anyhow::Error {
    if err.is_connect() {
        anyhow!(
            "Cannot reach mirkd at {server}. Is it running? Start it with `mirk daemon` (or `mirk studio`)."
        )
    } else if err.is_timeout() {
        anyhow!(
            "mirkd at {server} did not answer within {}s",
            HTTP_TIMEOUT.as_secs()
        )
    } else {
        anyhow!("Request to {server} failed: {err}")
    }
}

/// Reads a JSON answer, turning HTTP errors into a readable message with the server's
/// own explanation.
pub async fn read_json(resp: Response) -> Result<Value> {
    let status = resp.status();
    let body = resp.text().await.context("Could not read the response")?;
    if status.is_success() {
        return serde_json::from_str(&body)
            .with_context(|| format!("The server answered {status} with a non-JSON body"));
    }
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
        .unwrap_or_else(|| body.chars().take(300).collect());
    let hint = match status {
        StatusCode::UNAUTHORIZED => {
            " (the access token is missing or wrong: set MIRK_TOKEN or start mirkd on this machine so ~/.mirk/token exists)"
        }
        StatusCode::FORBIDDEN => " (the request was refused by the daemon)",
        StatusCode::TOO_MANY_REQUESTS => " (slow down and retry)",
        _ => "",
    };
    bail!("Server answered {status}: {detail}{hint}")
}

async fn send(server: &str, req: reqwest::RequestBuilder) -> Result<Value> {
    let resp = req
        .send()
        .await
        .map_err(|e| describe_send_error(e, server))?;
    read_json(resp).await
}

/// Whether the service knows a request that comes again by its id. An older one, e.g. on a hub, would
/// run it twice.
async fn knows_repeats(http: &Client, server: &str) -> bool {
    let Ok(url) = endpoint(server, &["health"]) else {
        return false;
    };
    for pause in [0, 250, 1000] {
        tokio::time::sleep(Duration::from_millis(pause)).await;
        let asked = http.get(url.clone()).timeout(CONNECT_TIMEOUT).send().await;
        if let Ok(answer) = asked {
            let health = answer.json::<Value>().await;
            return health.is_ok_and(|health| health["request_ids"] == true);
        }
    }
    false
}

/// Sends something that must happen once, and again when the connection breaks and that is safe.
async fn send_once(http: &Client, server: &str, req: reqwest::RequestBuilder) -> Result<Value> {
    let req = req.header("x-mirk-request", uuid::Uuid::new_v4().simple().to_string());
    for pause in [250, 1000] {
        let Some(copy) = req.try_clone() else { break };
        let err = match copy.send().await {
            Ok(resp) => return read_json(resp).await,
            Err(err) => err,
        };
        // Without a connection nothing was sent. Otherwise it may be at work by now.
        if !err.is_connect() && (err.is_timeout() || !knows_repeats(http, server).await) {
            return Err(describe_send_error(err, server));
        }
        tokio::time::sleep(Duration::from_millis(pause)).await;
    }
    send(server, req).await
}

pub async fn session_status(server: &str, token: Option<&str>, session_id: &str) -> Result<Value> {
    let http = build_client(token)?;
    send(
        server,
        http.get(endpoint(server, &["api", "v1", "sessions", session_id])?),
    )
    .await
}

/// The person's own choice of model and effort. `None`: Mirk chooses.
#[derive(Debug, Clone, Default)]
pub struct Choice {
    pub model: Option<String>,
    pub effort: Option<EffortLevel>,
}

pub async fn session_send(
    server: &str,
    token: Option<&str>,
    session_id: &str,
    prompt: &str,
    mode: RoutingMode,
    require_approval: bool,
    choice: &Choice,
) -> Result<Value> {
    let http = build_client(token)?;
    send_once(
        &http,
        server,
        http.post(endpoint(
            server,
            &["api", "v1", "sessions", session_id, "commands"],
        )?)
        .json(&json!({
            "prompt": prompt,
            "origin": ClientOrigin::Cli,
            "mode": mode,
            "requires_approval_on_commit": require_approval,
            "model_override": choice.model,
            "effort_override": choice.effort,
        })),
    )
    .await
}

/// Approves the pending approval of a session. The daemon issues a single-use nonce while
/// the session waits; it is fetched here and sent back with the approval.
pub async fn session_approve(
    server: &str,
    token: Option<&str>,
    session_id: &str,
    approver: &str,
) -> Result<Value> {
    let http = build_client(token)?;
    let session = send(
        server,
        http.get(endpoint(server, &["api", "v1", "sessions", session_id])?),
    )
    .await?;
    let nonce = session
        .get("approval_nonce")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow!(
                "Session `{session_id}` is not waiting for approval (state: {})",
                session
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            )
        })?;
    send(
        server,
        http.post(endpoint(
            server,
            &["api", "v1", "sessions", session_id, "events"],
        )?)
        .json(&json!({
            "type": "approve_action",
            "approver": approver,
            "origin": ClientOrigin::Cli,
            "nonce": nonce,
        })),
    )
    .await
}

/// How a watch ended.
#[derive(Debug, PartialEq, Eq)]
pub enum WatchEnd {
    /// The caller's shutdown future fired (Ctrl+C) or `max_events` was reached.
    Stopped,
}

/// Streams live events of a session to `out`. Reconnects (up to 3 times, with back-off)
/// when the connection drops; a server-side close or error after that is an `Err`.
pub async fn watch_session(
    server: &str,
    token: Option<&str>,
    session_id: &str,
    max_events: Option<usize>,
    mut out: impl FnMut(&str),
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<WatchEnd> {
    tokio::pin!(shutdown);
    let ws_url = client_ws_url(server)?;
    let mut seen = 0usize;
    let mut attempt = 0u32;
    loop {
        let mut req = ws_url
            .as_str()
            .into_client_request()
            .context("Cannot build the WebSocket request")?;
        if let Some(t) = token {
            req.headers_mut().insert(
                "authorization",
                format!("Bearer {t}")
                    .parse()
                    .context("access token contains characters that cannot be sent in a header")?,
            );
        }
        let connected = tokio::select! {
            r = connect_async(req) => Some(r),
            _ = &mut shutdown => return Ok(WatchEnd::Stopped),
        };
        let Some(connected) = connected else {
            return Ok(WatchEnd::Stopped);
        };
        let mut stream = match connected {
            Ok((s, _)) => s,
            Err(e) => {
                if attempt >= 3 {
                    bail!(
                        "Cannot connect to {ws_url}: {e}. Is mirkd running (`mirk daemon`) and is the access token right?"
                    );
                }
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(RECONNECT_BASE_MS << attempt)).await;
                continue;
            }
        };
        let sub = ClientWsRequest::Subscribe {
            session_id: session_id.to_string(),
            origin: ClientOrigin::Cli,
        };
        let sub = Message::Text(serde_json::to_string(&sub)?);
        let is_watching = stream.send(sub).await.is_ok();
        if is_watching {
            out(&format!(
                "Watching live session `{session_id}` on {ws_url}..."
            ));
        }

        loop {
            let frame = tokio::select! {
                f = stream.next(), if is_watching => f,
                () = std::future::ready(()), if !is_watching => None,
                _ = &mut shutdown => {
                    let _ = stream.close(None).await;
                    return Ok(WatchEnd::Stopped);
                }
            };
            match frame {
                Some(Ok(Message::Text(txt))) => {
                    attempt = 0;
                    if matches!(
                        serde_json::from_str::<mirk_core::protocol::ServerWsEvent>(&txt),
                        Ok(mirk_core::protocol::ServerWsEvent::ToolSetupUpdated { .. }
                            | mirk_core::protocol::ServerWsEvent::ProvidersUpdated
                            | mirk_core::protocol::ServerWsEvent::ComputersUpdated
                            | mirk_core::protocol::ServerWsEvent::AgentSessionsUpdated
                            | mirk_core::protocol::ServerWsEvent::UsageUpdated { .. }
                            | mirk_core::protocol::ServerWsEvent::TerminalEvent { .. }
                            | mirk_core::protocol::ServerWsEvent::TasksUpdated { .. }
                            | mirk_core::protocol::ServerWsEvent::PlanUpdated { .. }
                            | mirk_core::protocol::ServerWsEvent::StepsUpdated { .. })
                    ) {
                        continue;
                    }
                    out(&format_event(&txt));
                    seen += 1;
                    if max_events.map(|m| seen >= m).unwrap_or(false) {
                        let _ = stream.close(None).await;
                        return Ok(WatchEnd::Stopped);
                    }
                }
                Some(Ok(Message::Ping(p))) => {
                    let _ = stream.send(Message::Pong(p)).await;
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
        if attempt >= 3 {
            bail!("Lost the connection to mirkd and could not re-establish it");
        }
        attempt += 1;
        out(&format!(
            "Connection lost; reconnecting (attempt {attempt}/3)..."
        ));
        tokio::time::sleep(Duration::from_millis(RECONNECT_BASE_MS << attempt)).await;
    }
}

fn format_event(txt: &str) -> String {
    use mirk_core::protocol::ServerWsEvent;
    match serde_json::from_str::<ServerWsEvent>(txt) {
        Ok(ServerWsEvent::AgentApproval { approval, .. }) => format!(
            "Waiting for your answer in the Mirk window: {}",
            approval["title"].as_str().unwrap_or("a question")
        ),
        Ok(evt) => format!("{evt:?}"),
        Err(_) => txt.to_string(),
    }
}

/// Is a real Mirk daemon answering on `base_url`? (a bare TCP connect only proves that
/// *something* listens there). A free port is found out quickly; a Mirk that is there gets time to
/// answer, because on a busy computer it can take more than a second.
pub async fn is_mirk_running(base_url: &str) -> bool {
    let Ok(url) = endpoint(base_url, &["health"]) else {
        return false;
    };
    let Ok(http) = Client::builder()
        .connect_timeout(Duration::from_millis(800))
        .timeout(Duration::from_secs(5))
        // It is asked on this computer. A proxy of the network knows nothing about it.
        .no_proxy()
        .build()
    else {
        return false;
    };
    match http.get(url).send().await {
        Ok(r) => r
            .json::<Value>()
            .await
            .map(|v| v.get("app").and_then(Value::as_str) == Some("mirk"))
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_server::{spawn_server, AppState, DaemonMode};
    use mirk_store::MirkStore;

    async fn daemon() -> (
        String,
        String,
        tokio::task::JoinHandle<Result<()>>,
        AppState,
    ) {
        let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap());
        let token = state.auth_token().to_string();
        let (addr, h) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
            .await
            .unwrap();
        (format!("http://{addr}"), token, h, state)
    }

    #[test]
    fn ids_are_percent_encoded_into_a_single_segment() {
        let u = endpoint(
            "http://127.0.0.1:7420/",
            &["api", "v1", "sessions", "a/b?c#d e"],
        )
        .unwrap();
        assert_eq!(u.path(), "/api/v1/sessions/a%2Fb%3Fc%23d%20e");
        assert_eq!(u.query(), None);
        assert_eq!(u.fragment(), None);
        let u = endpoint("http://h:1", &["api", "..", "x"]).unwrap();
        assert!(!u.path().contains("/../"), "{}", u.path());
    }

    #[test]
    fn server_url_must_be_http() {
        assert!(endpoint("ftp://x", &["a"]).is_err());
        assert!(endpoint("not a url", &["a"]).is_err());
        assert_eq!(
            client_ws_url("http://127.0.0.1:7420").unwrap().as_str(),
            "ws://127.0.0.1:7420/ws/client"
        );
        assert_eq!(
            client_ws_url("https://hub.example/").unwrap().as_str(),
            "wss://hub.example/ws/client"
        );
    }

    #[tokio::test]
    async fn status_reports_http_errors_instead_of_decoding_garbage() {
        let (server, token, h, _st) = daemon().await;
        // wrong token -> readable 401 hint
        let err = session_status(&server, Some("wrong-wrong-wrong-wrong-wrong"), "s1")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("401") && err.contains("MIRK_TOKEN"), "{err}");
        // invalid id -> the server's own 400 message
        let err = session_status(&server, Some(&token), "bad id")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("400") && err.contains("Invalid session id"),
            "{err}"
        );
        // ok
        let v = session_status(&server, Some(&token), "s1").await.unwrap();
        assert_eq!(v["state"], "IDLE");
        h.abort();
    }

    #[tokio::test]
    async fn send_then_approve_flow_uses_the_server_nonce() {
        let (server, token, h, st) = daemon().await;
        let v = session_send(
            &server,
            Some(&token),
            "s-cli",
            "hello world",
            RoutingMode::Balanced,
            true,
            &Choice::default(),
        )
        .await
        .unwrap();
        assert_eq!(v["outcome"]["outcome"], "transitioned");
        // not waiting yet -> clear message
        let err = session_approve(&server, Some(&token), "s-cli", "me")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not waiting for approval"), "{err}");

        use mirk_core::{EngineId, SessionEvent};
        for evt in [
            SessionEvent::PlanReady {
                selected_engine: EngineId::ClaudeCode,
                recommended_skills: vec![],
                skills_need_confirm: false,
            },
            SessionEvent::ExecutionFinished {
                exit_code: 0,
                output_digest: "d".into(),
                touched_files: vec![],
            },
            SessionEvent::VerificationPassed {
                arbiter_score: 99.0,
                needs_human_approval: false,
                summary: "ok".into(),
            },
        ] {
            st.handle_apply_event("s-cli", evt).unwrap();
        }
        let v = session_approve(&server, Some(&token), "s-cli", "alice")
            .await
            .unwrap();
        assert_eq!(v["state"], "COMPLETED");
        h.abort();
    }

    #[tokio::test]
    async fn unreachable_server_gets_a_helpful_message() {
        let err = session_status("http://127.0.0.1:1", None, "s")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Cannot reach mirkd") && err.contains("mirk daemon"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn requests_time_out_instead_of_hanging() {
        // a listener that accepts but never answers
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                if let Ok((s, _)) = l.accept().await {
                    held.push(s);
                }
            }
        });
        let http = Client::builder()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        let err = http
            .get(format!("http://{addr}/x"))
            .send()
            .await
            .unwrap_err();
        assert!(describe_send_error(err, "http://x")
            .to_string()
            .contains("did not answer"));
        // and the production client is configured with a bounded timeout
        assert!(HTTP_TIMEOUT <= Duration::from_secs(60));
    }

    #[tokio::test]
    async fn watch_streams_events_with_the_token_and_stops() {
        let (server, token, h, _st) = daemon().await;
        let mut lines = Vec::new();
        let end = watch_session(
            &server,
            Some(&token),
            "s-w",
            Some(1),
            |l| lines.push(l.to_string()),
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(end, WatchEnd::Stopped);
        assert!(
            lines.iter().any(|l| l.contains("SessionSnapshot")),
            "{lines:?}"
        );
        // wrong token: fails with an error (non-zero exit) instead of silently ending
        let r = tokio::time::timeout(
            Duration::from_secs(20),
            watch_session(
                &server,
                Some("wrong-wrong-wrong-wrong-wrong"),
                "s-w",
                Some(1),
                |_| {},
                std::future::pending(),
            ),
        )
        .await
        .unwrap();
        assert!(r.is_err());
        h.abort();
    }

    /// The first connection of a command breaks after it was read.
    #[tokio::test]
    async fn a_command_is_repeated_only_where_its_id_is_known() {
        use std::io::{Read, Write};
        for is_known in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let server = format!("http://{}", listener.local_addr().unwrap());
            let service = std::thread::spawn(move || {
                let mut commands = Vec::new();
                loop {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut buf = [0; 4096];
                    let length = stream.read(&mut buf).unwrap();
                    let asked = String::from_utf8_lossy(&buf[..length]).to_string();
                    let body = if asked.starts_with("GET /health") {
                        format!(r#"{{"status":"ok","request_ids":{is_known}}}"#)
                    } else if asked.starts_with("POST") {
                        let id = asked.lines().find(|l| l.starts_with("x-mirk-request"));
                        commands.push(id.unwrap().to_string());
                        if commands.len() == 1 {
                            continue;
                        }
                        r#"{"status":"started"}"#.to_string()
                    } else {
                        return commands;
                    };
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            });
            let http = build_client(None).unwrap();
            let command = http.post(endpoint(&server, &["x"]).unwrap());
            let answer = send_once(&http, &server, command).await;
            assert_eq!(answer.is_ok(), is_known, "{answer:?}");
            let _ = std::net::TcpStream::connect(server.trim_start_matches("http://"));
            let commands = service.join().unwrap();
            assert_eq!(commands.len(), if is_known { 2 } else { 1 });
            assert_eq!(commands.first(), commands.last());
        }
    }

    #[tokio::test]
    async fn is_mirk_running_checks_the_health_payload() {
        let (server, _t, h, _st) = daemon().await;
        assert!(is_mirk_running(&server).await);
        // something else listening on a port is not Mirk
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = format!("http://{}", l.local_addr().unwrap());
        assert!(!is_mirk_running(&other).await);
        h.abort();
    }
}
