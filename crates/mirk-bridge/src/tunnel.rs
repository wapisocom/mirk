use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use mirk_core::protocol::{AgentWsMessage, ServerToAgentCommand, StreamChannel};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue, Uri};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};
use tracing::{error, info, warn};

use crate::executor::{discover_installed_clis, execute_bridge_job, StreamLine};
use crate::path_norm::ShellDialect;
use crate::session_importer::redact_sensitive_text;

/// Environment variable carrying the shared secret / pairing token for the hub.
pub const AGENT_TOKEN_ENV: &str = "MIRK_AGENT_TOKEN";

/// Hub -> agent frames are small JSON commands; anything larger is refused by the WebSocket layer.
const MAX_INBOUND_MESSAGE_BYTES: usize = 1024 * 1024;
/// Jobs that may run at the same time on one agent.
const MAX_CONCURRENT_JOBS: usize = 4;
/// Outbound queue depth (backpressure towards the job forwarders).
const OUTBOUND_QUEUE: usize = 1024;
/// Client-side keep-alive: ping every interval, give up when the hub is silent for the timeout.
const PING_INTERVAL: Duration = Duration::from_secs(30);
const HUB_SILENCE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub agent_id: String,
    pub hub_ws_url: String,
}

/// Returns the pairing token configured in `MIRK_AGENT_TOKEN`, if any.
pub fn agent_token_from_env() -> Option<String> {
    std::env::var(AGENT_TOKEN_ENV)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Validates the hub URL against the tunnel security policy:
/// * only `ws://` / `wss://`;
/// * plain `ws://` is accepted for loopback hosts only (credentials and prompts would otherwise
///   cross the network unencrypted);
/// * a non-loopback hub requires a pairing token.
pub fn validate_hub_url(url: &str, has_token: bool) -> Result<Uri> {
    let uri: Uri = url
        .parse()
        .with_context(|| format!("Invalid hub URL `{url}`"))?;
    let scheme = uri.scheme_str().unwrap_or("");
    let host = uri.host().unwrap_or("");
    if host.is_empty() {
        anyhow::bail!("Hub URL `{url}` has no host");
    }
    let loopback = is_loopback_host(host);
    match scheme {
        "wss" => {}
        "ws" if loopback => {}
        "ws" => anyhow::bail!(
            "Refusing plaintext ws:// tunnel to non-loopback host `{host}`; use wss://"
        ),
        other => anyhow::bail!(
            "Unsupported hub URL scheme `{other}` (expected wss:// or loopback ws://)"
        ),
    }
    if !loopback && !has_token {
        anyhow::bail!(
            "A pairing token is required to connect to non-loopback hub `{host}` (set {AGENT_TOKEN_ENV})"
        );
    }
    Ok(uri)
}

/// Builds the WebSocket upgrade request, attaching `Authorization: Bearer <token>` when a token
/// is configured. The token is marked sensitive so it never shows up in `Debug` output.
pub fn build_tunnel_request(
    hub_ws_url: &str,
    token: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
    let uri = validate_hub_url(hub_ws_url, token.is_some())?;
    let mut request = uri
        .into_client_request()
        .context("Could not build tunnel handshake request")?;
    if let Some(token) = token {
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("Pairing token contains characters that are not valid in an HTTP header")?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    Ok(request)
}

/// Returns a stable, unique agent id for this installation. The id is generated once
/// (`<host>-<random>`) and persisted in `~/.mirk/agent_id`; if persisting fails a random
/// per-process id is returned. Use this instead of a fixed default such as `workstation-local`.
pub fn default_agent_id() -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match home {
        Some(h) => {
            let path = PathBuf::from(h).join(".mirk").join("agent_id");
            load_or_create_agent_id(&path).unwrap_or_else(|_| generate_agent_id())
        }
        None => generate_agent_id(),
    }
}

fn generate_agent_id() -> String {
    let host: String = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "workstation".to_string())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(24)
        .collect();
    let host = if host.is_empty() {
        "workstation".to_string()
    } else {
        host
    };
    format!(
        "{host}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

fn load_or_create_agent_id(path: &Path) -> Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let id = existing.trim();
        if !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Ok(id.to_string());
        }
    }
    let id = generate_agent_id();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, &id)?;
    Ok(id)
}

fn encode(msg: &AgentWsMessage) -> Option<Message> {
    serde_json::to_string(msg).ok().map(Message::Text)
}

/// Connects outbound once to `mirkd` (`/ws/agent`), registers host capabilities,
/// and processes streamed execution jobs until the connection closes.
/// The pairing token is read from `MIRK_AGENT_TOKEN`.
pub async fn run_bridge_connection_once(cfg: &BridgeConfig) -> Result<()> {
    run_bridge_connection_with_token(cfg, agent_token_from_env().as_deref()).await
}

/// Same as [`run_bridge_connection_once`] with an explicit pairing token (sent as
/// `Authorization: Bearer`). Frames from the hub are size-limited, jobs are concurrency-limited,
/// streamed output is redacted before it leaves the machine, and running jobs are cancelled when
/// the connection drops.
pub async fn run_bridge_connection_with_token(
    cfg: &BridgeConfig,
    token: Option<&str>,
) -> Result<()> {
    let request = build_tunnel_request(&cfg.hub_ws_url, token)?;
    let ws_config = WebSocketConfig {
        max_message_size: Some(MAX_INBOUND_MESSAGE_BYTES),
        max_frame_size: Some(MAX_INBOUND_MESSAGE_BYTES),
        ..WebSocketConfig::default()
    };
    let (ws_stream, _) = connect_async_with_config(request, Some(ws_config), false)
        .await
        .with_context(|| format!("Failed to connect outbound tunnel to {}", cfg.hub_ws_url))?;

    let (mut ws_sink, mut ws_source) = ws_stream.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(OUTBOUND_QUEUE);

    let register_msg = AgentWsMessage::Register {
        agent_id: cfg.agent_id.clone(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        default_shell: ShellDialect::detect_host_default().as_str().to_string(),
        detected_clis: discover_installed_clis(),
    };
    if let Some(m) = encode(&register_msg) {
        out_tx.send(m).await.ok();
    }

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_JOBS));
    let mut jobs: JoinSet<()> = JoinSet::new();
    let mut ping_timer = tokio::time::interval(PING_INTERVAL);
    ping_timer.tick().await;
    let mut last_inbound = Instant::now();

    let result: Result<()> = loop {
        let frame = tokio::select! {
            _ = ping_timer.tick() => {
                if last_inbound.elapsed() > HUB_SILENCE_TIMEOUT {
                    break Err(anyhow::anyhow!("Hub did not answer for {}s; dropping tunnel", HUB_SILENCE_TIMEOUT.as_secs()));
                }
                let _ = out_tx.try_send(Message::Ping(Vec::new()));
                continue;
            }
            // Reap finished jobs so the set does not grow without bound.
            Some(_) = jobs.join_next(), if !jobs.is_empty() => continue,
            frame = ws_source.next() => frame,
        };
        let Some(frame) = frame else {
            break Ok(());
        };
        last_inbound = Instant::now();
        let msg = match frame {
            Ok(m) => m,
            Err(e) => break Err(e.into()),
        };
        let Message::Text(text) = msg else {
            continue;
        };

        let Ok(cmd) = serde_json::from_str::<ServerToAgentCommand>(&text) else {
            // Never log the frame body: it may carry prompts, code or commands.
            warn!(
                "Ignored unrecognized frame from server ({} bytes)",
                text.len()
            );
            continue;
        };

        match cmd {
            ServerToAgentCommand::Registered { agent_id } => {
                info!("Bridge agent `{agent_id}` registered on hub");
            }
            ServerToAgentCommand::Ping => {
                if let Some(m) = encode(&AgentWsMessage::Heartbeat {
                    agent_id: cfg.agent_id.clone(),
                }) {
                    let _ = out_tx.try_send(m);
                }
            }
            ServerToAgentCommand::ExecuteJob {
                session_id,
                job_id,
                engine,
                working_dir,
                prompt_or_cmd,
                verify_cmd,
            } => {
                let tx_job = out_tx.clone();
                let permits = permits.clone();
                jobs.spawn(async move {
                    let Ok(_permit) = permits.acquire_owned().await else {
                        return;
                    };
                    run_job(
                        tx_job,
                        session_id,
                        job_id,
                        engine,
                        working_dir,
                        prompt_or_cmd,
                        verify_cmd,
                    )
                    .await;
                });
            }
        }
    };

    // Connection is gone: cancel running jobs (their child processes are `kill_on_drop`).
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    writer_task.abort();
    result
}

/// Redacts secrets from one streamed line before it is sent to the hub.
fn sanitize_line(line: &str) -> String {
    redact_sensitive_text(line)
}

async fn run_job(
    tx_job: mpsc::Sender<Message>,
    session_id: String,
    job_id: String,
    engine: mirk_core::EngineId,
    working_dir: String,
    prompt_or_cmd: String,
    verify_cmd: Option<String>,
) {
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<StreamLine>();
    let tx_chunks = tx_job.clone();
    let sid_clone = session_id.clone();
    let jid_clone = job_id.clone();

    let forwarder = tokio::spawn(async move {
        while let Some(sl) = line_rx.recv().await {
            let msg = AgentWsMessage::StreamChunk {
                session_id: sid_clone.clone(),
                job_id: jid_clone.clone(),
                stream: sl.channel,
                line: sanitize_line(&sl.line),
            };
            if let Some(m) = encode(&msg) {
                if tx_chunks.send(m).await.is_err() {
                    break;
                }
            }
        }
    });

    let exec_res = execute_bridge_job(
        engine,
        &working_dir,
        &prompt_or_cmd,
        verify_cmd.as_deref(),
        line_tx,
    )
    .await;

    let _ = forwarder.await;

    let final_msg = match exec_res {
        Ok(summary) => AgentWsMessage::JobCompleted {
            session_id,
            job_id,
            exec_exit_code: summary.exec_exit_code,
            verify_exit_code: summary.verify_exit_code,
            output_digest: summary.output_digest,
            touched_files: summary.touched_files,
        },
        Err(err) => {
            let chunk = AgentWsMessage::StreamChunk {
                session_id: session_id.clone(),
                job_id: job_id.clone(),
                stream: StreamChannel::Stderr,
                line: sanitize_line(&format!("Bridge execution error: {err:#}")),
            };
            if let Some(m) = encode(&chunk) {
                let _ = tx_job.send(m).await;
            }
            AgentWsMessage::JobCompleted {
                session_id,
                job_id,
                exec_exit_code: 127,
                verify_exit_code: 127,
                output_digest: "sha256:error".to_string(),
                touched_files: Vec::new(),
            }
        }
    };
    if let Some(m) = encode(&final_msg) {
        let _ = tx_job.send(m).await;
    }
}

fn jitter_ms(max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    let bytes = uuid::Uuid::new_v4();
    let b = bytes.as_bytes();
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) % max
}

/// Resilient outbound tunnel loop with bounded exponential backoff (with jitter) for long-lived
/// workstation agents. The backoff resets after a connection that stayed up for a while.
/// Configuration errors (insecure URL, missing token) are returned immediately instead of retried.
pub async fn run_persistent_tunnel(cfg: BridgeConfig) -> Result<()> {
    let token = agent_token_from_env();
    // Fail fast on policy violations; retrying cannot fix them.
    validate_hub_url(&cfg.hub_ws_url, token.is_some())?;

    let mut backoff_ms = 500u64;
    loop {
        let started = Instant::now();
        match run_bridge_connection_with_token(&cfg, token.as_deref()).await {
            Ok(()) => {
                warn!("Tunnel closed cleanly; reconnecting...");
            }
            Err(err) => {
                error!("Outbound tunnel disconnected: {err:#}; retrying");
            }
        }
        if started.elapsed() > Duration::from_secs(30) {
            backoff_ms = 500;
        } else {
            backoff_ms = (backoff_ms * 2).min(15_000);
        }
        tokio::time::sleep(Duration::from_millis(
            backoff_ms + jitter_ms(backoff_ms / 2),
        ))
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_ws_is_only_allowed_for_loopback() {
        assert!(validate_hub_url("ws://127.0.0.1:7420/ws/agent", false).is_ok());
        assert!(validate_hub_url("ws://localhost:7420/ws/agent", false).is_ok());
        assert!(validate_hub_url("ws://[::1]:7420/ws/agent", false).is_ok());
        assert!(validate_hub_url("ws://hub.example.com/ws/agent", true).is_err());
        assert!(validate_hub_url("ws://10.0.0.5:7420/ws/agent", true).is_err());
        assert!(validate_hub_url("http://127.0.0.1/ws/agent", false).is_err());
        assert!(validate_hub_url("not a url", false).is_err());
    }

    #[test]
    fn remote_hubs_require_wss_and_a_token() {
        assert!(validate_hub_url("wss://hub.example.com/ws/agent", true).is_ok());
        assert!(validate_hub_url("wss://hub.example.com/ws/agent", false).is_err());
    }

    #[test]
    fn token_is_sent_as_sensitive_bearer_header() {
        let req = build_tunnel_request("wss://hub.example.com/ws/agent", Some("s3cret")).unwrap();
        let value = req.headers().get(AUTHORIZATION).unwrap();
        assert_eq!(value.to_str().unwrap(), "Bearer s3cret");
        assert!(value.is_sensitive());
        assert!(!format!("{req:?}").contains("s3cret"));

        let no_token = build_tunnel_request("ws://127.0.0.1:1/ws/agent", None).unwrap();
        assert!(no_token.headers().get(AUTHORIZATION).is_none());
        assert!(build_tunnel_request("wss://h.example.com/x", Some("bad\ntoken")).is_err());
    }

    #[test]
    fn agent_ids_are_unique_and_persisted() {
        let a = generate_agent_id();
        let b = generate_agent_id();
        assert_ne!(a, b);
        assert_ne!(a, "workstation-local");

        let dir = std::env::temp_dir().join(format!("mirk-agent-id-{}", uuid::Uuid::new_v4()));
        let path = dir.join(".mirk").join("agent_id");
        let first = load_or_create_agent_id(&path).unwrap();
        let second = load_or_create_agent_id(&path).unwrap();
        assert_eq!(first, second, "id must be stable across runs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streamed_lines_are_redacted_before_leaving_the_machine() {
        let line = "OPENAI_API_KEY=sk-abcdefghijklmnopqrstuvwxyz0123456789 done";
        let out = sanitize_line(line);
        assert!(!out.contains("sk-abcdefghijklmnopqrstuvwxyz"), "{out}");
        let out = sanitize_line("Authorization: Bearer abcdef0123456789abcdef0123456789");
        assert!(!out.contains("abcdef0123456789abcdef0123456789"), "{out}");
    }

    #[tokio::test]
    async fn persistent_tunnel_fails_fast_on_insecure_hub_url() {
        let cfg = BridgeConfig {
            agent_id: "a".into(),
            hub_ws_url: "ws://hub.example.com/ws/agent".into(),
        };
        let res = tokio::time::timeout(Duration::from_secs(2), run_persistent_tunnel(cfg)).await;
        assert!(matches!(res, Ok(Err(_))));
    }

    /// Fake hub: records the handshake `Authorization` header, answers `Register` with an
    /// `ExecuteJob` whose working directory does not exist, and returns every agent frame.
    async fn run_fake_hub(
        listener: tokio::net::TcpListener,
        working_dir: &str,
    ) -> (Option<String>, Vec<AgentWsMessage>) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let (sock, _) = listener.accept().await.unwrap();
        let seen_auth = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let seen = seen_auth.clone();
        let mut ws =
            tokio_tungstenite::accept_hdr_async(sock, move |req: &Request, resp: Response| {
                *seen.lock().unwrap() = req
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                Ok(resp)
            })
            .await
            .unwrap();

        let mut frames = Vec::new();
        let job = serde_json::to_string(&ServerToAgentCommand::ExecuteJob {
            session_id: "s1".into(),
            job_id: "j1".into(),
            engine: mirk_core::EngineId::Codex,
            working_dir: working_dir.to_string(),
            prompt_or_cmd: "hi".into(),
            verify_cmd: None,
        })
        .unwrap();
        ws.send(Message::Text(job)).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_secs(5), ws.next()).await
            else {
                break;
            };
            if let Ok(m) = serde_json::from_str::<AgentWsMessage>(&t) {
                let done = matches!(m, AgentWsMessage::JobCompleted { .. });
                frames.push(m);
                if done {
                    break;
                }
            }
        }
        let _ = ws.close(None).await;
        let auth = seen_auth.lock().unwrap().clone();
        (auth, frames)
    }

    #[tokio::test]
    async fn tunnel_sends_bearer_token_and_redacts_streamed_error_output() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
        let wd = format!("/nonexistent/{secret}");
        let hub = tokio::spawn(async move { run_fake_hub(listener, &wd).await });

        let cfg = BridgeConfig {
            agent_id: "test-agent".into(),
            hub_ws_url: format!("ws://{addr}/ws/agent"),
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(15),
            run_bridge_connection_with_token(&cfg, Some("pairing-token")),
        )
        .await;

        let (auth, frames) = hub.await.unwrap();
        assert_eq!(auth.as_deref(), Some("Bearer pairing-token"));
        let chunks: Vec<&AgentWsMessage> = frames
            .iter()
            .filter(|f| matches!(f, AgentWsMessage::StreamChunk { .. }))
            .collect();
        assert!(
            !chunks.is_empty(),
            "expected an error chunk, got {frames:?}"
        );
        let all = serde_json::to_string(&chunks).unwrap();
        assert!(!all.contains(secret), "secret leaked through tunnel: {all}");
        assert!(frames.iter().any(|f| matches!(
            f,
            AgentWsMessage::JobCompleted {
                exec_exit_code: 127,
                ..
            }
        )));
    }
}
