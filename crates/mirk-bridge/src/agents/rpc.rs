//! JSON-RPC over a tool's stdin and stdout, one message per line: `codex app-server` and `agy acp`.
//!
//! ```text
//! let (rpc, mut incoming) = Rpc::start(child, Dialect::Acp)?;
//! let answer = rpc.request("initialize", json!({…}), Some(limit)).await?;
//! while let Some(message) = incoming.recv().await { … }   // notifications, requests, the end
//! ```
//!
//! Answers may come in any order. Notifications and the tool's own requests arrive in one channel,
//! in the order the tool sent them. Every [`Incoming::Request`] needs an answer.
//! The tool ends when all clones of [`Rpc`] are gone, or at once with [`Rpc::stop`].

use super::child::AgentChild;
use super::AgentError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot, Notify};

/// Longer lines are skipped; nothing Mirk asks for comes near this.
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;
/// A tool whose stdin was closed gets this long to end by itself.
const CLOSE_GRACE: Duration = Duration::from_secs(3);
/// The standard code for "I do not know this method".
const METHOD_NOT_FOUND: i64 = -32601;

/// Reads one JSON value per line. Lines that are not JSON (banners, warnings) are skipped.
pub struct JsonLines<R> {
    reader: BufReader<R>,
    line: Vec<u8>,
    too_long: bool,
}

impl<R: AsyncRead + Unpin> JsonLines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader: BufReader::with_capacity(64 * 1024, reader),
            line: Vec::new(),
            too_long: false,
        }
    }

    /// `None` at the end of the stream. Safe in `select!`: nothing is lost when it is given up.
    pub async fn next(&mut self) -> Option<Value> {
        loop {
            let chunk = self.reader.fill_buf().await.unwrap_or_default();
            if chunk.is_empty() {
                // A last line without a line break still counts.
                return self.take_line();
            }
            let end = chunk.iter().position(|&b| b == b'\n');
            let part = &chunk[..end.unwrap_or(chunk.len())];
            if self.line.len() + part.len() > MAX_LINE_BYTES {
                self.too_long = true;
                self.line = Vec::new();
            }
            if !self.too_long {
                self.line.extend_from_slice(part);
            }
            let used = part.len() + usize::from(end.is_some());
            self.reader.consume(used);
            if end.is_some() {
                if let Some(value) = self.take_line() {
                    return Some(value);
                }
            }
        }
    }

    fn take_line(&mut self) -> Option<Value> {
        let line = std::mem::take(&mut self.line);
        if std::mem::take(&mut self.too_long) {
            tracing::warn!("Skipped a message of more than {MAX_LINE_BYTES} bytes from a tool");
            return None;
        }
        serde_json::from_slice(&line).ok()
    }
}

/// Writes one JSON value as a line.
pub async fn write_json_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
) -> std::io::Result<()> {
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Without the `jsonrpc` field.
    Codex,
    /// Agent Client Protocol: with `"jsonrpc": "2.0"`.
    Acp,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    /// Answer with [`Rpc::respond`], [`Rpc::respond_error`] or [`Rpc::refuse`].
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// The last message: why the tool ended, as a sentence for the person.
    Closed(String),
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RpcError {
    /// The tool answered with an error.
    #[error("{message}")]
    Remote {
        code: i64,
        message: String,
        data: Value,
    },
    /// The tool never got the request.
    #[error("{0}")]
    NotSent(String),
    /// The tool ended before it answered.
    #[error("{0}")]
    Closed(String),
    #[error("{tool} did not answer in time ({method}).")]
    TimedOut { tool: &'static str, method: String },
}

impl RpcError {
    /// The tool may have acted on the request.
    pub fn maybe_sent(&self) -> bool {
        matches!(self, Self::Closed(_) | Self::TimedOut { .. })
    }

    /// For the request that carries the person's message: tells "not sent" from "maybe sent".
    pub fn while_sending(self) -> AgentError {
        if self.maybe_sent() {
            AgentError::MaybeSent(format!(
                "{self} Your message may have arrived, so Mirk does not send it again."
            ))
        } else {
            self.into()
        }
    }
}

/// For requests that may safely be repeated.
impl From<RpcError> for AgentError {
    fn from(error: RpcError) -> Self {
        Self::Failed(error.to_string())
    }
}

struct Pending {
    answer: oneshot::Sender<Result<Value, RpcError>>,
    /// Writing it to the tool has begun.
    sent: bool,
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, Pending>,
    /// Why the tool ended.
    closed: Option<String>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    stop: Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self, reason: &str) {
        let mut state = self.state();
        state.closed = Some(reason.to_string());
        for (_, request) in state.pending.drain() {
            let reason = reason.to_string();
            let _ = request.answer.send(Err(if request.sent {
                RpcError::Closed(reason)
            } else {
                RpcError::NotSent(reason)
            }));
        }
    }
}

struct Outgoing {
    message: Value,
    /// Set for requests, whose fate matters.
    request: Option<u64>,
}

/// One connection. Cheap to clone.
#[derive(Clone)]
pub struct Rpc {
    tool: &'static str,
    dialect: Dialect,
    shared: Arc<Shared>,
    outgoing: mpsc::UnboundedSender<Outgoing>,
    next_id: Arc<AtomicU64>,
}

impl Rpc {
    /// Takes over a freshly started tool.
    pub fn start(
        mut child: AgentChild,
        dialect: Dialect,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Incoming>), AgentError> {
        let tool = child.kind().name();
        let (Some(stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
            return Err(AgentError::Failed(format!("{tool} cannot be reached.")));
        };
        let shared = Arc::new(Shared::default());
        let (outgoing, to_write) = mpsc::unbounded_channel();
        // Unbounded on purpose: a slow reader of notifications must not hold back the answer it is
        // waiting for itself.
        let (events, incoming) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_messages(stdin, to_write, shared.clone()));
        tokio::spawn(run(
            child,
            JsonLines::new(stdout),
            writer,
            shared.clone(),
            events,
        ));
        let rpc = Self {
            tool,
            dialect,
            shared,
            outgoing,
            next_id: Arc::new(AtomicU64::new(1)),
        };
        Ok((rpc, incoming))
    }

    /// Sends a request and waits for its answer. Without `limit` it waits until the tool answers or
    /// ends. Giving up the future forgets the answer but does not take the request back.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        limit: Option<Duration>,
    ) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        {
            let mut state = self.shared.state();
            if let Some(reason) = &state.closed {
                return Err(RpcError::NotSent(reason.clone()));
            }
            let request = Pending {
                answer,
                sent: false,
            };
            state.pending.insert(id, request);
        }
        let _forget = Forget {
            shared: &self.shared,
            id,
        };
        let message = json!({"id": id, "method": method, "params": params});
        self.send(message, Some(id));
        let gone = || RpcError::Closed(format!("{} is no longer running.", self.tool));
        match limit {
            None => answered.await.unwrap_or_else(|_| Err(gone())),
            Some(limit) => match tokio::time::timeout(limit, answered).await {
                Ok(answer) => answer.unwrap_or_else(|_| Err(gone())),
                Err(_) => Err(RpcError::TimedOut {
                    tool: self.tool,
                    method: method.to_string(),
                }),
            },
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(json!({"method": method, "params": params}), None);
    }

    /// Answers one of the tool's requests.
    pub fn respond(&self, id: Value, result: Value) {
        self.send(json!({"id": id, "result": result}), None);
    }

    pub fn respond_error(&self, id: Value, code: i64, message: &str) {
        let error = json!({"code": code, "message": message});
        self.send(json!({"id": id, "error": error}), None);
    }

    /// The answer to a request that Mirk does not know.
    pub fn refuse(&self, id: Value, method: &str) {
        let message = format!("Mirk does not support {method}");
        self.respond_error(id, METHOD_NOT_FOUND, &message);
    }

    pub fn is_closed(&self) -> bool {
        self.shared.state().closed.is_some()
    }

    /// Ends the tool and everything it started. [`Incoming::Closed`] follows once it is gone, on
    /// Windows after about a second.
    pub fn stop(&self) {
        self.shared.stop.notify_one();
    }

    fn send(&self, mut message: Value, request: Option<u64>) {
        if let (Dialect::Acp, Some(fields)) = (self.dialect, message.as_object_mut()) {
            fields.insert("jsonrpc".to_string(), "2.0".into());
        }
        // This fails only when the tool is ending, and `run` tells everybody who waits.
        let _ = self.outgoing.send(Outgoing { message, request });
    }
}

/// Removes a request whose caller stopped waiting.
struct Forget<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.shared.state().pending.remove(&self.id);
    }
}

/// Ends, and so closes the tool's stdin, when every [`Rpc`] is gone or writing fails.
async fn write_messages(
    mut stdin: ChildStdin,
    mut messages: mpsc::UnboundedReceiver<Outgoing>,
    shared: Arc<Shared>,
) {
    while let Some(Outgoing { message, request }) = messages.recv().await {
        if let Some(id) = request {
            match shared.state().pending.get_mut(&id) {
                Some(request) => request.sent = true,
                // The caller gave up before anything was sent.
                None => continue,
            }
        }
        if write_json_line(&mut stdin, &message).await.is_err() {
            break;
        }
    }
}

/// Reads until the tool ends or is stopped, then tells everybody who still waits.
async fn run(
    child: AgentChild,
    mut lines: JsonLines<tokio::process::ChildStdout>,
    mut writer: tokio::task::JoinHandle<()>,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<Incoming>,
) {
    let kind = child.kind();
    let errors = child.errors();
    let mut stopped = false;
    let mut grace = CLOSE_GRACE;
    let mut writing = true;
    let give_up = tokio::time::sleep(Duration::MAX);
    tokio::pin!(give_up);
    loop {
        tokio::select! {
            line = lines.next() => match line {
                Some(message) => deliver(message, &shared, &events),
                None => break,
            },
            () = shared.stop.notified() => {
                stopped = true;
                grace = Duration::ZERO;
                break;
            }
            _ = &mut writer, if writing => {
                writing = false;
                give_up.set(tokio::time::sleep(CLOSE_GRACE));
            }
            () = &mut give_up, if !writing => {
                grace = Duration::ZERO;
                break;
            }
        }
    }
    let status = child.finish(grace).await;
    writer.abort();
    let reason = if stopped {
        format!("{} was stopped.", kind.name())
    } else {
        errors.ended_message(kind, status)
    };
    shared.close(&reason);
    let _ = events.send(Incoming::Closed(reason));
}

fn deliver(message: Value, shared: &Shared, events: &mpsc::UnboundedSender<Incoming>) {
    let Value::Object(mut message) = message else {
        return;
    };
    let id = message.remove("id").filter(|id| !id.is_null());
    let method = match message.remove("method") {
        Some(Value::String(method)) => Some(method),
        _ => None,
    };
    let Some(method) = method else {
        // An answer. One that nobody waits for any more is dropped.
        let request = id
            .and_then(|id| id.as_u64())
            .and_then(|id| shared.state().pending.remove(&id));
        if let Some(request) = request {
            let _ = request.answer.send(answer_of(message));
        }
        return;
    };
    let params = message.remove("params").unwrap_or_default();
    let _ = events.send(match id {
        Some(id) => Incoming::Request { id, method, params },
        None => Incoming::Notification { method, params },
    });
}

fn answer_of(mut message: Map<String, Value>) -> Result<Value, RpcError> {
    match message.remove("error").filter(|error| !error.is_null()) {
        None => Ok(message.remove("result").unwrap_or_default()),
        Some(error) => Err(RpcError::Remote {
            code: error["code"].as_i64().unwrap_or_default(),
            message: error["message"]
                .as_str()
                .unwrap_or("Unknown error")
                .to_string(),
            data: error["data"].clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake_agent::FakeAgent;
    use super::super::AgentKind;
    use super::*;

    const LIMIT: Option<Duration> = Some(Duration::from_secs(20));

    async fn connect(
        fake: &FakeAgent,
        dialect: Dialect,
    ) -> (Rpc, mpsc::UnboundedReceiver<Incoming>) {
        let child = AgentChild::spawn(AgentKind::Codex, &fake.program(), &[], None)
            .await
            .unwrap();
        Rpc::start(child, dialect).unwrap()
    }

    async fn closed(incoming: &mut mpsc::UnboundedReceiver<Incoming>) -> String {
        while let Some(message) = incoming.recv().await {
            if let Incoming::Closed(reason) = message {
                return reason;
            }
        }
        panic!("the end was not reported");
    }

    #[tokio::test]
    async fn answers_may_come_in_any_order() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "slow"}, "as": "slow"}),
            json!({"expect": {"method": "fast"}}),
            json!({"send": {"id": "$last/id", "result": "fast answer"}}),
            json!({"wait_ms": 100}),
            json!({"send": {"id": "$slow/id", "result": "slow answer"}}),
        ]);
        let (rpc, _incoming) = connect(&fake, Dialect::Codex).await;
        let (slow, fast) = tokio::join!(
            rpc.request("slow", json!({}), LIMIT),
            rpc.request("fast", json!({}), LIMIT),
        );
        assert_eq!(slow.unwrap(), "slow answer");
        assert_eq!(fast.unwrap(), "fast answer");
        assert!(fake.received()[0].get("jsonrpc").is_none());
    }

    #[tokio::test]
    async fn notifications_and_requests_keep_their_order() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"jsonrpc": "2.0", "method": "initialize", "params": {"v": 1}}}),
            json!({"raw": "a banner, not JSON"}),
            json!({"send": {"jsonrpc": "2.0", "method": "note", "params": {"n": 1}}}),
            json!({"send": {"jsonrpc": "2.0", "id": "ask-1", "method": "ask"}}),
            json!({"send": {"jsonrpc": "2.0", "method": "note", "params": {"n": 2}}}),
            json!({"send": {"id": "$last/id", "error": {"code": -32000, "message": "Sign in"}}}),
            json!({"expect": {"jsonrpc": "2.0", "id": "ask-1", "error": {"code": -32601}}}),
            json!({"note": "refused"}),
        ]);
        let (rpc, mut incoming) = connect(&fake, Dialect::Acp).await;
        let error = rpc
            .request("initialize", json!({"v": 1, "more": true}), LIMIT)
            .await
            .unwrap_err();
        assert!(matches!(&error, RpcError::Remote { code: -32000, .. }));
        assert_eq!(error.while_sending(), AgentError::Failed("Sign in".into()));

        let note = |n: u64| Incoming::Notification {
            method: "note".into(),
            params: json!({"n": n}),
        };
        assert_eq!(incoming.recv().await, Some(note(1)));
        let Some(Incoming::Request { id, method, params }) = incoming.recv().await else {
            panic!("no request");
        };
        assert_eq!((id.as_str(), params), (Some("ask-1"), Value::Null));
        rpc.refuse(id, &method);
        assert_eq!(incoming.recv().await, Some(note(2)));

        // Letting go of the connection ends the tool by itself.
        drop(rpc);
        closed(&mut incoming).await;
        assert_eq!(fake.notes(), ["refused"]);
    }

    #[tokio::test]
    async fn a_crash_ends_waiting_requests_as_maybe_sent() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "turn/start"}}),
            json!({"stderr": "out of memory\n"}),
            json!({"wait_ms": 100}),
            json!({"exit": 7}),
        ]);
        let (rpc, mut incoming) = connect(&fake, Dialect::Codex).await;
        let error = rpc
            .request("turn/start", json!({}), None)
            .await
            .unwrap_err();
        assert!(matches!(&error, RpcError::Closed(why) if why.contains("out of memory")));
        assert!(matches!(error.while_sending(), AgentError::MaybeSent(_)));
        assert!(closed(&mut incoming).await.contains("Codex stopped"));

        let later = rpc
            .request("turn/start", json!({}), None)
            .await
            .unwrap_err();
        assert!(matches!(&later, RpcError::NotSent(_)));
        assert!(matches!(later.while_sending(), AgentError::Failed(_)));
        assert!(rpc.is_closed());
    }

    #[tokio::test]
    async fn a_late_answer_is_dropped_after_the_time_limit() {
        let fake = FakeAgent::new(&[
            json!({"expect": {"method": "one"}, "as": "one"}),
            json!({"expect": {"method": "two"}}),
            json!({"send": {"id": "$one/id", "result": 1}}),
            json!({"send": {"id": "$last/id", "result": 2}}),
        ]);
        let (rpc, _incoming) = connect(&fake, Dialect::Codex).await;
        let limit = Some(Duration::from_millis(50));
        let error = rpc.request("one", json!({}), limit).await.unwrap_err();
        assert!(matches!(&error, RpcError::TimedOut { .. }));
        assert_eq!(rpc.request("two", json!({}), LIMIT).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn stop_ends_a_tool_that_does_not_listen() {
        let fake = FakeAgent::new(&[json!({"wait_ms": 60_000})]);
        let (rpc, mut incoming) = connect(&fake, Dialect::Codex).await;
        rpc.stop();
        // `taskkill` usually needs a second, but much longer on a busy computer.
        let reason = tokio::time::timeout(Duration::from_secs(120), closed(&mut incoming))
            .await
            .unwrap();
        assert_eq!(reason, "Codex was stopped.");
    }

    #[tokio::test]
    async fn long_and_split_lines_are_read_whole() {
        let long = "x".repeat(300_000);
        let text = format!("{{\"a\":\"{long}\"}}\r\nnoise\n\n{{\"b\":2}}");
        let (mut writer, reader) = tokio::io::duplex(1000);
        tokio::spawn(async move { writer.write_all(text.as_bytes()).await });
        let mut lines = JsonLines::new(reader);
        assert_eq!(lines.next().await.unwrap()["a"], long);
        assert_eq!(lines.next().await, Some(json!({"b": 2})));
        assert_eq!(lines.next().await, None);
    }
}
