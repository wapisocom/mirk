//! Cloud agents as normal chats: one message in, one reply out.
//!
//! Every engine uses its vendor's documented HTTP interface with an API key the person added:
//! * Jules: `jules.googleapis.com/v1alpha` (alpha)
//! * Antigravity: Gemini Interactions API, managed agent in a remote environment (preview)
//! * Claude: Claude Managed Agents (beta)
//! * Codex: no documented way to message a cloud task yet, so it only reports that.
//!
//! The module keeps no state. The caller stores the [`CloudRef`] of the latest answer (`start`
//! and every `poll` return one) and passes it back in.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::jules::{
    patch_paths, plan_text, pull_requests, session_id as jules_session_id, str_at, urlencode,
    JULES_API_BASE,
};
use crate::model_discovery::{ANTHROPIC_DEFAULT_BASE, GEMINI_DEFAULT_BASE};
use crate::session_importer::redact_sensitive_text;

/// Typed instead of a message, it accepts what the agent is waiting for (a plan or a tool call).
pub const APPROVE_COMMAND: &str = "/approve";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// Stops a paging loop that never ends.
const MAX_PAGES: usize = 100;

const ANTIGRAVITY_AGENT: &str = "antigravity-preview-09-2026";
const GEMINI_API_REVISION: &str = "2026-05-20";
const ANTHROPIC_VERSION: &str = "2026-10-21";
const ANTHROPIC_BETA: &str = "managed-agents-2026-04-01";
const CLAUDE_MODEL: &str = "claude-opus-5-6";
const CLAUDE_SYSTEM: &str = "You are a coding agent. A person chats with you from the Mirk app \
and only sees the messages you write, not your tools or files. Attached repositories are under \
/workspace. End every turn with a short, plain answer that says what you did and what is left.";

// ---------------------------------------------------------------------------------------------
// Public types

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloudEngine {
    Jules,
    Antigravity,
    Claude,
    Codex,
}

impl CloudEngine {
    pub const ALL: [Self; 4] = [Self::Jules, Self::Antigravity, Self::Claude, Self::Codex];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jules => "jules",
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::ALL
            .into_iter()
            .find(|e| s.eq_ignore_ascii_case(e.as_str()))
    }

    /// The `source_agent` value of chats that belong to this engine.
    pub fn source_agent(self) -> &'static str {
        match self {
            Self::Jules => "jules_cloud",
            Self::Antigravity => "antigravity_cloud",
            Self::Claude => "claude_cloud",
            Self::Codex => "codex_cloud",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Jules => "Jules",
            Self::Antigravity => "Antigravity",
            Self::Claude => "Claude",
            Self::Codex => "Codex",
        }
    }
}

/// Where a chat continues on the vendor's side. Opaque to the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudRef {
    /// Jules and Claude: the session. Antigravity: the first interaction.
    pub session_id: Option<String>,
    /// Antigravity: the remote environment that holds the files.
    pub env_id: Option<String>,
    /// Antigravity: the interaction the next message continues from.
    pub last_run_id: Option<String>,
    /// Jules and Claude: time of the newest event of earlier turns.
    /// Antigravity: the last interaction that finished.
    pub cursor: Option<String>,
}

/// API keys, one per vendor.
#[derive(Clone, Default)]
pub struct CloudKeys {
    pub jules: Option<String>,
    pub gemini: Option<String>,
    pub anthropic: Option<String>,
}

impl std::fmt::Debug for CloudKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mark = |k: &Option<String>| if k.is_some() { "[set]" } else { "[none]" };
        f.debug_struct("CloudKeys")
            .field("jules", &mark(&self.jules))
            .field("gemini", &mark(&self.gemini))
            .field("anthropic", &mark(&self.anthropic))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct CloudCtx {
    pub http: reqwest::Client,
    pub jules_base: String,
    pub gemini_base: String,
    pub anthropic_base: String,
    pub keys: CloudKeys,
    /// Stored result of [`ensure_claude_agent`].
    pub claude_agent_id: Option<String>,
    pub claude_environment_id: Option<String>,
}

impl CloudCtx {
    pub fn new(keys: CloudKeys) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(WRITE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("mirk/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            jules_base: JULES_API_BASE.to_string(),
            gemini_base: GEMINI_DEFAULT_BASE.to_string(),
            anthropic_base: ANTHROPIC_DEFAULT_BASE.to_string(),
            keys,
            claude_agent_id: None,
            claude_environment_id: None,
        }
    }

    pub fn with_claude_agent(mut self, agent_id: String, environment_id: String) -> Self {
        self.claude_agent_id = Some(agent_id);
        self.claude_environment_id = Some(environment_id);
        self
    }

    fn key(&self, engine: CloudEngine) -> Result<&str, CloudError> {
        let key = match engine {
            CloudEngine::Jules => &self.keys.jules,
            CloudEngine::Antigravity => &self.keys.gemini,
            CloudEngine::Claude => &self.keys.anthropic,
            CloudEngine::Codex => return Err(codex_unavailable()),
        };
        key.as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                let kind = match engine {
                    CloudEngine::Antigravity => "Gemini",
                    CloudEngine::Claude => "Claude Console",
                    _ => engine.display_name(),
                };
                CloudError::Key(format!(
                    "Add your {kind} API key in Mirk settings to use {} in the cloud.",
                    engine.display_name()
                ))
            })
    }
}

/// Every message is a plain sentence for a person and never contains a key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CloudError {
    /// The key is missing or was rejected.
    #[error("{0}")]
    Key(String),
    /// Too many requests, no quota or no credits left.
    #[error("{0}")]
    RateLimited(String),
    /// Network or vendor trouble; worth trying again.
    #[error("{message}")]
    Temporary {
        message: String,
        /// The vendor may have accepted the message anyway, so sending it again could repeat it.
        maybe_sent: bool,
    },
    /// The session, environment or saved agent no longer exists.
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Permanent(String),
}

impl CloudError {
    /// A later `poll` may work. For `start`, also check [`Self::maybe_sent`].
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Temporary { .. } | Self::RateLimited(_))
    }

    pub fn maybe_sent(&self) -> bool {
        matches!(
            self,
            Self::Temporary {
                maybe_sent: true,
                ..
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Started {
    pub reference: CloudRef,
    pub run_id: String,
    /// Page of this session on the vendor's site.
    pub url: Option<String>,
}

/// `next` is the reference to store and pass to the next call, also after `Working`: it can carry
/// what was learned while the turn runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum CloudPoll {
    Working {
        /// What the agent is doing now, in a few words.
        detail: String,
        /// Reply text so far (may be empty).
        draft: String,
        next: CloudRef,
    },
    Done {
        reply: String,
        url: Option<String>,
        /// Paths the agent changed, when the vendor reports them.
        files: Vec<String>,
        next: CloudRef,
    },
    Failed {
        message: String,
        next: CloudRef,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    Stopped,
    /// The vendor has no way to stop a running task.
    NotSupported,
}

// ---------------------------------------------------------------------------------------------
// Entry points

/// Sends one message: a new conversation when `reference` is empty, otherwise a follow-up.
///
/// `repo` (`owner/repo` or a GitHub address) is only used for a new conversation. Never repeat a
/// call whose error says [`CloudError::maybe_sent`] without asking the person.
pub async fn start(
    ctx: &CloudCtx,
    engine: CloudEngine,
    reference: &CloudRef,
    prompt: &str,
    repo: Option<&str>,
) -> Result<Started, CloudError> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(CloudError::Permanent("Write a message first.".into()));
    }
    let repo = match repo.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => Some(parse_repo(r)?),
        None => None,
    };
    match engine {
        CloudEngine::Jules => jules_start(ctx, reference, prompt, repo).await,
        CloudEngine::Antigravity => antigravity_start(ctx, reference, prompt, repo).await,
        CloudEngine::Claude => claude_start(ctx, reference, prompt, repo).await,
        CloudEngine::Codex => Err(codex_unavailable()),
    }
}

/// Reads the state of the turn that `start` began.
pub async fn poll(
    ctx: &CloudCtx,
    engine: CloudEngine,
    reference: &CloudRef,
    run_id: &str,
) -> Result<CloudPoll, CloudError> {
    match engine {
        CloudEngine::Jules => jules_poll(ctx, reference).await,
        CloudEngine::Antigravity => antigravity_poll(ctx, reference, run_id).await,
        CloudEngine::Claude => claude_poll(ctx, reference, run_id).await,
        CloudEngine::Codex => Err(codex_unavailable()),
    }
}

/// Stops the running turn; the conversation can go on afterwards.
pub async fn cancel(
    ctx: &CloudCtx,
    engine: CloudEngine,
    reference: &CloudRef,
    run_id: &str,
) -> Result<CancelOutcome, CloudError> {
    match engine {
        CloudEngine::Antigravity => antigravity_cancel(ctx, run_id).await,
        CloudEngine::Claude => {
            let session = require_id(engine, reference.session_id.as_deref())?;
            claude_send(ctx, session, json!([{ "type": "user.interrupt" }])).await?;
            Ok(CancelOutcome::Stopped)
        }
        // Jules only documents deleting a session, which would lose the chat.
        CloudEngine::Jules | CloudEngine::Codex => Ok(CancelOutcome::NotSupported),
    }
}

/// Proves that the engine's key works with one cheap read. Nothing is created and no model runs.
pub async fn check_key(ctx: &CloudCtx, engine: CloudEngine) -> Result<(), CloudError> {
    let (url, query) = match engine {
        CloudEngine::Jules => (jules_url(ctx, "sessions"), ("pageSize", "1")),
        CloudEngine::Antigravity => {
            let base = ctx.gemini_base.trim_end_matches('/');
            (format!("{base}/v1beta/models"), ("pageSize", "1"))
        }
        // The agent list also shows whether the account may use Managed Agents.
        CloudEngine::Claude => (claude_url(ctx, "agents"), ("limit", "1")),
        CloudEngine::Codex => return Err(codex_unavailable()),
    };
    match call(ctx, engine, Method::GET, &url, &[query], None).await {
        Ok(_) => Ok(()),
        // Nothing specific was asked for, so the whole service is missing for this account.
        Err(CloudError::NotFound(_)) => Err(CloudError::Permanent(format!(
            "This account cannot use {} in the cloud yet.",
            engine.display_name()
        ))),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP

/// One JSON request. An empty answer reads as `Null`.
async fn call(
    ctx: &CloudCtx,
    engine: CloudEngine,
    method: Method,
    url: &str,
    query: &[(&str, &str)],
    body: Option<Value>,
) -> Result<Value, CloudError> {
    let key = ctx.key(engine)?;
    let name = engine.display_name();
    let writes = method == Method::POST;
    let mut req = ctx
        .http
        .request(method, url)
        .query(query)
        .timeout(if writes { WRITE_TIMEOUT } else { READ_TIMEOUT });
    req = match engine {
        CloudEngine::Claude => req
            .header("x-api-key", key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("anthropic-beta", ANTHROPIC_BETA),
        CloudEngine::Antigravity => req
            .header("x-goog-api-key", key)
            .header("Api-Revision", GEMINI_API_REVISION),
        _ => req.header("X-Goog-Api-Key", key),
    };
    if let Some(body) = &body {
        req = req.json(body);
    }
    let resp = req.send().await.map_err(|e| {
        let why = if e.is_timeout() {
            format!("{name} took too long to answer.")
        } else {
            format!("Mirk could not reach {name}. Check the internet connection.")
        };
        temporary(why, writes && !e.is_connect())
    })?;
    let status = resp.status();
    let bytes = resp.bytes().await;
    if !status.is_success() {
        let body = bytes
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        return Err(http_error(engine, status, &body, key, writes));
    }
    let bytes = bytes
        .map_err(|_| temporary(format!("The connection to {name} was interrupted."), writes))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|_| {
        temporary(
            format!("{name} sent an answer Mirk could not read."),
            writes,
        )
    })
}

fn temporary(message: String, maybe_sent: bool) -> CloudError {
    let message = if maybe_sent {
        format!("{message} The request may have arrived anyway.")
    } else {
        message
    };
    CloudError::Temporary {
        message,
        maybe_sent,
    }
}

fn http_error(
    engine: CloudEngine,
    status: StatusCode,
    body: &Value,
    key: &str,
    writes: bool,
) -> CloudError {
    let name = engine.display_name();
    let vendor = str_at(body, &["error", "message"])
        .unwrap_or("")
        .replace(key, "[redacted]");
    // Google answers a mistyped key with 400.
    let bad_key = status == StatusCode::BAD_REQUEST
        && (vendor.to_ascii_lowercase().contains("api key not valid")
            || body.to_string().contains("API_KEY_INVALID"));
    match status.as_u16() {
        _ if bad_key => CloudError::Key(format!("{name} rejected this API key.")),
        401 => CloudError::Key(format!(
            "{name} rejected this API key. Check it in Mirk settings or create a new one."
        )),
        403 => CloudError::Key(with_reason(
            &format!("{name} does not allow this API key to do that."),
            &vendor,
        )),
        402 => CloudError::RateLimited(format!(
            "{name} has no credits left on this account. Add credits, then try again."
        )),
        429 => CloudError::RateLimited(format!(
            "{name} is limiting requests or the quota is used up. Try again later."
        )),
        404 => CloudError::NotFound(format!(
            "{name} no longer has this conversation. Start a new chat."
        )),
        code @ (408 | 500..=599) => temporary(
            format!("{name} has a problem right now (HTTP {code})."),
            writes,
        ),
        code => CloudError::Permanent(with_reason(
            &format!("{name} did not accept this request (HTTP {code})."),
            &vendor,
        )),
    }
}

/// Appends the vendor's own explanation when it is a readable sentence.
fn with_reason(sentence: &str, vendor: &str) -> String {
    let reason = short(vendor, 240);
    if reason.is_empty() || reason.contains(['{', '<']) {
        sentence.to_string()
    } else {
        format!("{sentence} It said: {reason}")
    }
}

/// One redacted line of at most `max` characters.
fn short(text: &str, max: usize) -> String {
    let line = redact_sensitive_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= max {
        return line;
    }
    line.chars().take(max).chain(['…']).collect()
}

// ---------------------------------------------------------------------------------------------
// Shared helpers

/// Ids go into request addresses, so only plain characters are accepted.
fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.=~".contains(&b))
}

fn require_id(engine: CloudEngine, id: Option<&str>) -> Result<&str, CloudError> {
    id.filter(|id| is_safe_id(id)).ok_or_else(|| {
        CloudError::Permanent(format!(
            "Mirk does not know which {} conversation this chat belongs to. Start a new chat.",
            engine.display_name()
        ))
    })
}

/// Reads an id out of the answer to a request that created something.
fn created_id(engine: CloudEngine, answer: &Value) -> Result<String, CloudError> {
    str_at(answer, &["id"])
        .filter(|id| is_safe_id(id))
        .map(ToString::to_string)
        .ok_or_else(|| {
            temporary(
                format!(
                    "{} sent an answer Mirk could not read.",
                    engine.display_name()
                ),
                true,
            )
        })
}

fn array<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// Joined `text` parts of a `content` array.
fn content_text(v: &Value) -> String {
    array(v, "content")
        .iter()
        .filter(|c| str_at(c, &["type"]) == Some("text"))
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect()
}

fn is_newer(time: &str, than: &str) -> bool {
    let parse = chrono::DateTime::parse_from_rfc3339;
    match (parse(time), parse(than)) {
        (Ok(a), Ok(b)) => a > b,
        _ => time > than,
    }
}

/// `owner/repo` from a slug or a GitHub address.
pub fn parse_repo(raw: &str) -> Result<(String, String), CloudError> {
    let bare = [
        "https://github.com/",
        "http://github.com/",
        "https://www.github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
        "github.com/",
    ]
    .iter()
    .find_map(|p| raw.strip_prefix(p))
    .unwrap_or(raw)
    .trim_end_matches('/');
    let bare = bare.strip_suffix(".git").unwrap_or(bare);
    let ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && !s.starts_with('.')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    match bare.split_once('/') {
        Some((owner, repo)) if ok(owner) && ok(repo) => Ok((owner.into(), repo.into())),
        _ => Err(CloudError::Permanent(
            "Cloud agents need a GitHub repository written as owner/name.".into(),
        )),
    }
}

// ---------------------------------------------------------------------------------------------
// Jules

/// Marks a cursor whose turn was already seen running.
const ACTIVE_MARK: &str = "|active";

fn jules_url(ctx: &CloudCtx, path: &str) -> String {
    format!("{}/{path}", ctx.jules_base.trim_end_matches('/'))
}

async fn jules_get(
    ctx: &CloudCtx,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Value, CloudError> {
    let url = jules_url(ctx, path);
    call(ctx, CloudEngine::Jules, Method::GET, &url, query, None).await
}

async fn jules_post(ctx: &CloudCtx, path: &str, body: Value) -> Result<Value, CloudError> {
    let url = jules_url(ctx, path);
    call(ctx, CloudEngine::Jules, Method::POST, &url, &[], Some(body)).await
}

/// All activities of a session, oldest first.
async fn jules_activities(ctx: &CloudCtx, id: &str) -> Result<Vec<Value>, CloudError> {
    let path = format!("sessions/{id}/activities");
    let mut all = Vec::new();
    let mut token = String::new();
    for _ in 0..MAX_PAGES {
        let mut query = vec![("pageSize", "100")];
        if !token.is_empty() {
            query.push(("pageToken", &token));
        }
        let page = jules_get(ctx, &path, &query).await?;
        all.extend(array(&page, "activities").iter().cloned());
        let next = str_at(&page, &["nextPageToken"]).unwrap_or("").to_string();
        if next.is_empty() || next == token {
            break;
        }
        token = next;
    }
    all.sort_by_key(|a| {
        str_at(a, &["createTime"])
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.timestamp_nanos_opt().unwrap_or(i64::MAX))
    });
    Ok(all)
}

fn newest_time(activities: &[Value]) -> Option<String> {
    activities
        .iter()
        .rev()
        .find_map(|a| str_at(a, &["createTime"]))
        .map(ToString::to_string)
}

/// The source name and default branch of a repository connected to Jules.
async fn jules_source(ctx: &CloudCtx, owner: &str, repo: &str) -> Result<Value, CloudError> {
    // Google's two references spell the source name differently.
    for name in [
        format!("sources/github/{owner}/{repo}"),
        format!("sources/github-{owner}-{repo}"),
    ] {
        match jules_get(ctx, &name, &[]).await {
            Ok(source) => {
                let branch = str_at(&source, &["githubRepo", "defaultBranch", "displayName"]);
                return Ok(json!({
                    "source": str_at(&source, &["name"]).unwrap_or(&name),
                    "githubRepoContext": { "startingBranch": branch.unwrap_or("main") }
                }));
            }
            Err(CloudError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Err(CloudError::Permanent(format!(
        "Jules cannot see {owner}/{repo}. Connect the repository on jules.google.com first."
    )))
}

async fn jules_start(
    ctx: &CloudCtx,
    reference: &CloudRef,
    prompt: &str,
    repo: Option<(String, String)>,
) -> Result<Started, CloudError> {
    if reference.session_id.is_none() {
        let mut body = json!({ "prompt": prompt });
        if let Some((owner, repo)) = repo {
            body["sourceContext"] = jules_source(ctx, &owner, &repo).await?;
        }
        let session = jules_post(ctx, "sessions", body).await?;
        let id = match jules_session_id(&session) {
            Some(id) => id,
            None => created_id(CloudEngine::Jules, &session)?,
        };
        return Ok(Started {
            run_id: id.clone(),
            url: str_at(&session, &["url"]).map(ToString::to_string),
            reference: CloudRef {
                session_id: Some(id),
                ..CloudRef::default()
            },
        });
    }

    let id = require_id(CloudEngine::Jules, reference.session_id.as_deref())?;
    let session = jules_get(ctx, &format!("sessions/{id}"), &[]).await?;
    // Everything up to here belongs to earlier turns.
    let cursor = newest_time(&jules_activities(ctx, id).await?)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
    let waits_for_plan = str_at(&session, &["state"]) == Some("AWAITING_PLAN_APPROVAL");
    if prompt == APPROVE_COMMAND && waits_for_plan {
        jules_post(ctx, &format!("sessions/{id}:approvePlan"), json!({})).await?;
    } else {
        let body = json!({ "prompt": prompt });
        jules_post(ctx, &format!("sessions/{id}:sendMessage"), body).await?;
    }
    Ok(Started {
        run_id: uuid::Uuid::new_v4().to_string(),
        url: str_at(&session, &["url"]).map(ToString::to_string),
        reference: CloudRef {
            cursor: Some(cursor),
            ..reference.clone()
        },
    })
}

async fn jules_poll(ctx: &CloudCtx, reference: &CloudRef) -> Result<CloudPoll, CloudError> {
    let id = require_id(CloudEngine::Jules, reference.session_id.as_deref())?;
    // The state first: activities read afterwards are at least as new.
    let session = jules_get(ctx, &format!("sessions/{id}"), &[]).await?;
    let activities = jules_activities(ctx, id).await?;
    Ok(jules_state(reference, &session, &activities))
}

/// What a session and its activities (oldest first) mean for the current turn.
fn jules_state(reference: &CloudRef, session: &Value, activities: &[Value]) -> CloudPoll {
    let stored = reference.cursor.as_deref().unwrap_or("");
    let since = stored.strip_suffix(ACTIVE_MARK).unwrap_or(stored);
    let state = str_at(session, &["state"]).unwrap_or("");

    let fresh: Vec<&Value> = activities
        .iter()
        .filter(|a| {
            since.is_empty() || str_at(a, &["createTime"]).is_some_and(|t| is_newer(t, since))
        })
        .collect();
    let has = |kind: &str| fresh.iter().any(|a| a.get(kind).is_some());
    let last_of = |kind: &str| fresh.iter().rev().find_map(|a| a.get(kind));

    let messages: Vec<&str> = fresh
        .iter()
        .filter_map(|a| str_at(a, &["agentMessaged", "agentMessage"]))
        .collect();
    let progress = last_of("progressUpdated").and_then(|p| {
        let title = str_at(p, &["title"]);
        title.or_else(|| str_at(p, &["description"]))
    });

    // The state can still be the previous turn's. It counts once this turn left a final trace or
    // was seen running.
    let seen_running = since.is_empty() || stored.ends_with(ACTIVE_MARK);
    let ended = match state {
        "COMPLETED" => has("sessionCompleted") || has("sessionFailed"),
        "FAILED" => has("sessionFailed"),
        "AWAITING_PLAN_APPROVAL" => has("planGenerated"),
        "AWAITING_USER_FEEDBACK" => !messages.is_empty(),
        "PAUSED" => false,
        _ => {
            let running = matches!(state, "QUEUED" | "PLANNING" | "IN_PROGRESS");
            return jules_working(reference, since, running, state, &messages, progress);
        }
    };
    if !ended && !seen_running {
        let began = has("progressUpdated") || has("planGenerated") || !messages.is_empty();
        return jules_working(reference, since, began, "", &messages, progress);
    }

    let next = CloudRef {
        cursor: newest_time(activities).or_else(|| Some(since.to_string())),
        ..reference.clone()
    };
    if state == "FAILED" {
        let reason = last_of("sessionFailed").and_then(|f| str_at(f, &["reason"]));
        let message = match reason {
            Some(r) => format!("Jules could not finish: {}", short(r, 400)),
            None => "Jules could not finish this task.".to_string(),
        };
        return CloudPoll::Failed { message, next };
    }

    let mut parts: Vec<String> = messages.iter().map(ToString::to_string).collect();
    match state {
        "AWAITING_PLAN_APPROVAL" => {
            let plan = last_of("planGenerated").and_then(|p| p.get("plan"));
            parts.extend(plan.and_then(plan_text));
            parts.push(format!(
                "Jules waits for your approval. Reply {APPROVE_COMMAND} to start, or write what to change."
            ));
        }
        "PAUSED" => parts.push("Jules paused this task. Write a message to go on.".into()),
        "AWAITING_USER_FEEDBACK" if parts.is_empty() => {
            parts.push("Jules is waiting for your answer.".into());
        }
        _ => {}
    }
    for (title, url) in pull_requests(session) {
        if !parts.iter().any(|p| p.contains(&url)) {
            parts.push(format!("Pull request: {title}\n{url}"));
        }
    }
    if parts.is_empty() {
        parts.push(progress.map_or("Jules finished this task.".into(), ToString::to_string));
    }
    let mut files = BTreeSet::new();
    for artifact in fresh.iter().flat_map(|a| array(a, "artifacts")) {
        if let Some(p) = str_at(artifact, &["changeSet", "gitPatch", "unidiffPatch"]) {
            patch_paths(p, &mut files);
        }
    }
    CloudPoll::Done {
        reply: redact_sensitive_text(&parts.join("\n\n")),
        url: str_at(session, &["url"]).map(ToString::to_string),
        files: files.into_iter().collect(),
        next,
    }
}

fn jules_working(
    reference: &CloudRef,
    since: &str,
    running: bool,
    state: &str,
    messages: &[&str],
    progress: Option<&str>,
) -> CloudPoll {
    let mut next = reference.clone();
    if running && !since.is_empty() {
        next.cursor = Some(format!("{since}{ACTIVE_MARK}"));
    }
    let detail = match (progress, state) {
        (Some(p), _) => short(p, 160),
        (None, "QUEUED") => "Waiting in the Jules queue".to_string(),
        (None, "PLANNING") => "Planning".to_string(),
        _ => "Working".to_string(),
    };
    CloudPoll::Working {
        detail,
        draft: redact_sensitive_text(&messages.join("\n\n")),
        next,
    }
}

// ---------------------------------------------------------------------------------------------
// Antigravity (Gemini Interactions API)

fn interactions_url(ctx: &CloudCtx, rest: &str) -> String {
    let base = ctx.gemini_base.trim_end_matches('/');
    format!("{base}/v1beta/interactions{rest}")
}

async fn interaction(ctx: &CloudCtx, id: &str) -> Result<Value, CloudError> {
    let id = require_id(CloudEngine::Antigravity, Some(id))?;
    let url = interactions_url(ctx, &format!("/{}", urlencode(id)));
    call(ctx, CloudEngine::Antigravity, Method::GET, &url, &[], None).await
}

fn environment_id(interaction: &Value) -> Option<String> {
    str_at(interaction, &["environment_id"]).map(ToString::to_string)
}

async fn antigravity_start(
    ctx: &CloudCtx,
    reference: &CloudRef,
    prompt: &str,
    repo: Option<(String, String)>,
) -> Result<Started, CloudError> {
    let engine = CloudEngine::Antigravity;
    let mut body = json!({
        "agent": ANTIGRAVITY_AGENT,
        "input": prompt,
        "environment": "remote",
        "background": true,
    });
    let mut env_id = None;
    if let Some(previous) = reference.last_run_id.as_deref() {
        let previous = require_id(engine, Some(previous))?;
        env_id = reference.env_id.clone();
        if env_id.is_none() {
            env_id = environment_id(&interaction(ctx, previous).await?);
        }
        body["previous_interaction_id"] = json!(previous);
        if let Some(env) = &env_id {
            body["environment"] = json!(env);
        }
    } else if let Some((owner, repo)) = repo {
        body["environment"] = json!({
            "type": "remote",
            "sources": [{
                "type": "repository",
                "source": format!("https://github.com/{owner}/{repo}"),
                "target": format!("/workspace/{repo}"),
            }]
        });
    }
    let url = interactions_url(ctx, "");
    let continued = reference.last_run_id.clone();
    let made = call(ctx, engine, Method::POST, &url, &[], Some(body))
        .await
        .map_err(|e| match e {
            CloudError::NotFound(_) if continued.is_none() => CloudError::Permanent(
                "Google no longer offers this Antigravity version. Update Mirk.".into(),
            ),
            other => other,
        })?;
    let id = created_id(engine, &made)?;
    let session_id = match &continued {
        Some(_) => reference.session_id.clone(),
        None => None,
    };
    Ok(Started {
        run_id: id.clone(),
        url: None,
        reference: CloudRef {
            session_id: session_id.or_else(|| Some(id.clone())),
            env_id: environment_id(&made).or(env_id),
            last_run_id: Some(id),
            cursor: continued,
        },
    })
}

async fn antigravity_poll(
    ctx: &CloudCtx,
    reference: &CloudRef,
    run_id: &str,
) -> Result<CloudPoll, CloudError> {
    let turn = interaction(ctx, run_id).await?;
    Ok(antigravity_state(reference, run_id, &turn))
}

/// The model's closing text, or all of its text when `everything` is set.
fn output_text(steps: &[Value], everything: bool) -> String {
    let mut parts = Vec::new();
    for step in steps.iter().rev() {
        match str_at(step, &["type"]) {
            Some("model_output") => parts.push(content_text(step)),
            Some("thought") => {}
            _ if everything => {}
            _ => break,
        }
    }
    parts.retain(|p| !p.trim().is_empty());
    parts.reverse();
    redact_sensitive_text(parts.join("\n\n").trim())
}

/// Where the chat continues once `run_id` was stopped or failed. Antigravity cannot continue
/// from such a turn: it goes back to the last finished one, or starts over.
pub fn after_stop(engine: CloudEngine, reference: &CloudRef, run_id: &str) -> CloudRef {
    if engine != CloudEngine::Antigravity {
        return reference.clone();
    }
    match reference.cursor.clone().filter(|c| c != run_id) {
        Some(good) => CloudRef {
            last_run_id: Some(good),
            ..reference.clone()
        },
        None => CloudRef::default(),
    }
}

fn antigravity_state(reference: &CloudRef, run_id: &str, turn: &Value) -> CloudPoll {
    let steps = array(turn, "steps");
    let so_far = output_text(steps, true);
    let env_id = environment_id(turn).or_else(|| reference.env_id.clone());
    let going_on = CloudRef {
        env_id: env_id.clone(),
        last_run_id: Some(run_id.to_string()),
        ..reference.clone()
    };
    let done = |reply: String| CloudPoll::Done {
        reply,
        url: None,
        files: Vec::new(),
        next: CloudRef {
            cursor: Some(run_id.to_string()),
            ..going_on.clone()
        },
    };
    let failed = |message: String| CloudPoll::Failed {
        message,
        next: after_stop(CloudEngine::Antigravity, &going_on, run_id),
    };
    let closing = output_text(steps, false);
    let reply = if closing.is_empty() {
        so_far.clone()
    } else {
        closing
    };
    match str_at(turn, &["status"]).unwrap_or("") {
        "completed" if reply.is_empty() => {
            done("Antigravity finished without writing an answer.".into())
        }
        "completed" => done(reply),
        "incomplete" | "requires_continuation" => done(join_note(
            reply,
            "Antigravity stopped before it was finished. Write a message to go on.",
        )),
        "requires_action" => done(join_note(
            reply,
            "Antigravity asked for something Mirk cannot do for it. Write how it should go on.",
        )),
        "failed" => failed(antigravity_failure(turn)),
        "cancelled" => failed("Antigravity was stopped.".into()),
        _ => CloudPoll::Working {
            detail: antigravity_detail(steps).to_string(),
            draft: so_far,
            next: going_on,
        },
    }
}

fn join_note(reply: String, note: &str) -> String {
    if reply.is_empty() {
        note.to_string()
    } else {
        format!("{reply}\n\n{note}")
    }
}

fn antigravity_detail(steps: &[Value]) -> &'static str {
    let kind = steps
        .last()
        .and_then(|s| str_at(s, &["type"]))
        .unwrap_or("");
    match kind {
        "" | "user_input" => "Starting",
        "thought" => "Thinking",
        "model_output" => "Writing",
        k if k.starts_with("code_execution") => "Running code",
        k if k.starts_with("google_search") => "Searching the web",
        k if k.starts_with("url_context") => "Reading a web page",
        _ => "Working",
    }
}

fn antigravity_failure(turn: &Value) -> String {
    let error = array(turn, "errors").first();
    let code = error
        .and_then(|e| str_at(e, &["code"]))
        .unwrap_or("")
        .to_ascii_uppercase();
    let message = error.and_then(|e| str_at(e, &["message"])).unwrap_or("");
    match code.as_str() {
        "RESOURCE_EXHAUSTED"
        | "QUOTA_EXCEEDED"
        | "RATE_LIMIT_EXCEEDED"
        | "TOO_MANY_REQUESTS"
        | "PAYMENT_REQUIRED" => {
            "The Gemini quota for this API key is used up. Try again later or check billing.".into()
        }
        "UNAVAILABLE" | "SERVICE_UNAVAILABLE" | "DEADLINE_EXCEEDED" | "INTERNAL" | "API_ERROR" => {
            "Antigravity had a temporary problem. Send the message again.".into()
        }
        _ => with_reason("Antigravity could not finish this task.", message),
    }
}

async fn antigravity_cancel(ctx: &CloudCtx, run_id: &str) -> Result<CancelOutcome, CloudError> {
    let engine = CloudEngine::Antigravity;
    let id = urlencode(require_id(engine, Some(run_id))?);
    let url = interactions_url(ctx, &format!("/{id}/cancel"));
    let mut result = call(ctx, engine, Method::POST, &url, &[], None).await;
    if matches!(result, Err(CloudError::NotFound(_))) {
        // One Google page documents this spelling instead.
        let url = interactions_url(ctx, &format!("/{id}:cancel"));
        result = call(ctx, engine, Method::POST, &url, &[], None).await;
    }
    match result {
        Ok(_) => Ok(CancelOutcome::Stopped),
        // Only running turns can be cancelled; one that just ended needs no stop.
        Err(e @ CloudError::Permanent(_)) => {
            let turn = interaction(ctx, run_id).await?;
            match str_at(&turn, &["status"]) {
                Some("in_progress") | None => Err(e),
                Some(_) => Ok(CancelOutcome::Stopped),
            }
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------
// Claude (Managed Agents)

/// Event types a turn is read from; tool results are left out because they can be large.
const CLAUDE_EVENTS: [&str; 9] = [
    "user.message",
    "user.tool_confirmation",
    "agent.message",
    "agent.tool_use",
    "session.error",
    "session.status_running",
    "session.status_idle",
    "session.status_rescheduled",
    "session.status_terminated",
];

fn claude_url(ctx: &CloudCtx, path: &str) -> String {
    format!("{}/v1/{path}", ctx.anthropic_base.trim_end_matches('/'))
}

async fn claude_call(
    ctx: &CloudCtx,
    method: Method,
    path: &str,
    query: &[(&str, &str)],
    body: Option<Value>,
) -> Result<Value, CloudError> {
    let url = claude_url(ctx, path);
    call(ctx, CloudEngine::Claude, method, &url, query, body).await
}

/// The agent and environment all Claude cloud chats of this installation share, as
/// `(agent_id, environment_id)`. Creates what `ctx` does not have yet. Store the result: every
/// call without stored ids creates new ones.
pub async fn ensure_claude_agent(ctx: &CloudCtx) -> Result<(String, String), CloudError> {
    let environment = match &ctx.claude_environment_id {
        Some(id) => id.clone(),
        None => {
            let body = json!({
                "name": "Mirk",
                "config": {
                    "type": "cloud",
                    "networking": { "type": "limited", "allow_package_managers": true }
                }
            });
            let made = claude_call(ctx, Method::POST, "environments", &[], Some(body)).await?;
            created_id(CloudEngine::Claude, &made)?
        }
    };
    let agent = match &ctx.claude_agent_id {
        Some(id) => id.clone(),
        None => {
            let body = json!({
                "name": "Mirk",
                "model": CLAUDE_MODEL,
                "system": CLAUDE_SYSTEM,
                "tools": [{
                    "type": "agent_toolset_20260401",
                    // Anthropic checks each tool call and asks the person when unsure.
                    "default_config": { "permission_policy": { "type": "auto" } },
                    "configs": [
                        { "name": "web_fetch", "enabled": false },
                        { "name": "web_search", "enabled": false }
                    ]
                }]
            });
            let made = claude_call(ctx, Method::POST, "agents", &[], Some(body)).await?;
            created_id(CloudEngine::Claude, &made)?
        }
    };
    Ok((agent, environment))
}

fn user_message(text: &str) -> Value {
    json!({ "type": "user.message", "content": [{ "type": "text", "text": text }] })
}

/// Sends events and returns the id of the last one.
async fn claude_send(
    ctx: &CloudCtx,
    session: &str,
    events: Value,
) -> Result<Option<String>, CloudError> {
    let path = format!("sessions/{}/events", urlencode(session));
    let body = json!({ "events": events });
    let sent = claude_call(ctx, Method::POST, &path, &[], Some(body)).await?;
    Ok(array(&sent, "data")
        .last()
        .and_then(|e| str_at(e, &["id"]))
        .map(ToString::to_string))
}

async fn claude_start(
    ctx: &CloudCtx,
    reference: &CloudRef,
    prompt: &str,
    repo: Option<(String, String)>,
) -> Result<Started, CloudError> {
    let engine = CloudEngine::Claude;
    ctx.key(engine)?;
    let Some(session) = reference.session_id.as_deref() else {
        let (Some(agent), Some(environment)) = (&ctx.claude_agent_id, &ctx.claude_environment_id)
        else {
            return Err(CloudError::Permanent(
                "Claude in the cloud is not set up yet. Set it up in Mirk settings.".into(),
            ));
        };
        let mut body = json!({
            "agent": agent,
            "environment_id": environment,
            "initial_events": [user_message(prompt)],
        });
        if let Some((owner, repo)) = repo {
            body["resources"] = json!([{
                "type": "github_repository",
                "url": format!("https://github.com/{owner}/{repo}"),
            }]);
        }
        let made = claude_call(ctx, Method::POST, "sessions", &[], Some(body))
            .await
            .map_err(|e| match e {
                CloudError::NotFound(_) => CloudError::NotFound(
                    "The saved Claude agent no longer exists. Set up Claude in the cloud again."
                        .into(),
                ),
                other => other,
            })?;
        let id = created_id(engine, &made)?;
        return Ok(Started {
            // The first message has no event id yet; the session id stands for it.
            run_id: id.clone(),
            url: None,
            reference: CloudRef {
                session_id: Some(id),
                ..CloudRef::default()
            },
        });
    };

    let session = require_id(engine, Some(session))?;
    let mut query = vec![("order", "desc"), ("limit", "1")];
    query.extend(
        CLAUDE_EVENTS
            .iter()
            .filter(|t| t.starts_with("session.status_"))
            .map(|t| ("types[]", *t)),
    );
    let path = format!("sessions/{}/events", urlencode(session));
    let latest = claude_call(ctx, Method::GET, &path, &query, None).await?;
    let status = array(&latest, "data").first();
    if status.and_then(|s| str_at(s, &["type"])) == Some("session.status_terminated") {
        return Err(CloudError::NotFound(
            "This Claude cloud session has ended. Start a new chat.".into(),
        ));
    }
    let cursor = status
        .and_then(|s| str_at(s, &["processed_at"]))
        .map(ToString::to_string)
        .or_else(|| reference.cursor.clone());

    let waiting = status.map(pending_calls).unwrap_or_default();
    let approve = prompt == APPROVE_COMMAND && !waiting.is_empty();
    let mut run_id = None;
    if !waiting.is_empty() {
        let answers: Vec<Value> = waiting
            .iter()
            .map(|id| {
                if approve {
                    json!({ "type": "user.tool_confirmation", "tool_use_id": id, "result": "allow" })
                } else {
                    json!({
                        "type": "user.tool_confirmation",
                        "tool_use_id": id,
                        "result": "deny",
                        "deny_message": "Not approved. The person's next message says how to go on.",
                    })
                }
            })
            .collect();
        run_id = claude_send(ctx, session, json!(answers)).await?;
    }
    if !approve {
        run_id = claude_send(ctx, session, json!([user_message(prompt)])).await?;
    }
    let run_id = run_id
        .ok_or_else(|| temporary("Claude sent an answer Mirk could not read.".into(), true))?;
    Ok(Started {
        run_id,
        url: None,
        reference: CloudRef {
            cursor,
            ..reference.clone()
        },
    })
}

/// Tool calls an idle session waits for.
fn pending_calls(status: &Value) -> Vec<String> {
    if str_at(status, &["stop_reason", "type"]) != Some("requires_action") {
        return Vec::new();
    }
    array(&status["stop_reason"], "event_ids")
        .iter()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect()
}

async fn claude_poll(
    ctx: &CloudCtx,
    reference: &CloudRef,
    run_id: &str,
) -> Result<CloudPoll, CloudError> {
    let session = require_id(CloudEngine::Claude, reference.session_id.as_deref())?;
    let path = format!("sessions/{}/events", urlencode(session));
    let mut events = Vec::new();
    let mut page = String::new();
    for _ in 0..MAX_PAGES {
        let mut query = vec![("order", "asc"), ("limit", "1000")];
        query.extend(CLAUDE_EVENTS.iter().map(|t| ("types[]", *t)));
        if let Some(since) = reference.cursor.as_deref() {
            query.push(("created_at[gt]", since));
        }
        if !page.is_empty() {
            query.push(("page", &page));
        }
        let got = claude_call(ctx, Method::GET, &path, &query, None).await?;
        events.extend(array(&got, "data").iter().cloned());
        let next = str_at(&got, &["next_page"]).unwrap_or("").to_string();
        if next.is_empty() || next == page {
            break;
        }
        page = next;
    }
    Ok(claude_state(reference, session, run_id, &events))
}

/// What the events since the last turn (oldest first) mean for the message `run_id`.
fn claude_state(reference: &CloudRef, session: &str, run_id: &str, events: &[Value]) -> CloudPoll {
    let sent = events.iter().position(|e| {
        if run_id == session {
            str_at(e, &["type"]) == Some("user.message")
        } else {
            str_at(e, &["id"]) == Some(run_id)
        }
    });
    // `processed_at` stays empty while the message waits behind earlier events.
    let picked_up = sent.filter(|i| str_at(&events[*i], &["processed_at"]).is_some());
    let Some(at) = picked_up else {
        return CloudPoll::Working {
            detail: "Waiting for Claude to start".into(),
            draft: String::new(),
            next: reference.clone(),
        };
    };
    let turn = &events[at + 1..];

    let texts: Vec<String> = turn
        .iter()
        .filter(|e| str_at(e, &["type"]) == Some("agent.message"))
        .map(content_text)
        .filter(|t| !t.trim().is_empty())
        .collect();
    let text = redact_sensitive_text(texts.join("\n\n").trim());
    let status = turn
        .iter()
        .rev()
        .find(|e| str_at(e, &["type"]).is_some_and(|t| t.starts_with("session.status_")));
    let next = CloudRef {
        cursor: events
            .iter()
            .rev()
            .find_map(|e| str_at(e, &["processed_at"]))
            .map(ToString::to_string),
        ..reference.clone()
    };
    let failed = |message: String| CloudPoll::Failed {
        message,
        next: next.clone(),
    };
    let done = |reply: String| CloudPoll::Done {
        reply,
        url: None,
        files: claude_files(turn),
        next: next.clone(),
    };
    let error = turn
        .iter()
        .rev()
        .find_map(|e| str_at(e, &["error", "message"]))
        .unwrap_or("");

    match status.and_then(|s| str_at(s, &["type"])) {
        Some("session.status_terminated") => failed(with_reason(
            "This Claude cloud session has ended. Start a new chat.",
            error,
        )),
        Some("session.status_idle") => {
            let status = status.unwrap_or(&Value::Null);
            match str_at(status, &["stop_reason", "type"]).unwrap_or("") {
                "requires_action" => done(join_note(
                    text,
                    &permission_question(turn, &pending_calls(status)),
                )),
                "refusal" => failed(with_reason(
                    "Claude declined this request.",
                    str_at(status, &["stop_details", "explanation"]).unwrap_or(""),
                )),
                "retries_exhausted" => failed(with_reason(
                    "Claude ran into a problem and gave up. Send the message again later.",
                    error,
                )),
                "budget_reached" => {
                    failed("This Claude cloud session has used up its budget.".into())
                }
                _ if text.is_empty() => done("Claude stopped without writing an answer.".into()),
                _ => done(text),
            }
        }
        _ => CloudPoll::Working {
            detail: claude_detail(turn),
            draft: text,
            // The cursor stays at the start of the turn until the turn is over.
            next: reference.clone(),
        },
    }
}

fn claude_detail(turn: &[Value]) -> String {
    let Some(last) = turn.last() else {
        return "Starting".into();
    };
    match str_at(last, &["type"]).unwrap_or("") {
        "session.error" | "session.status_rescheduled" => {
            "Claude had a problem and is trying again".into()
        }
        "agent.tool_use" => match str_at(last, &["name"]).unwrap_or("") {
            "bash" => "Running a command".into(),
            "read" | "glob" | "grep" => "Reading files".into(),
            "write" | "edit" => "Editing files".into(),
            _ => "Using a tool".into(),
        },
        _ => "Working".into(),
    }
}

fn tool_path(call: &Value) -> Option<&str> {
    str_at(call, &["input", "file_path"]).or_else(|| str_at(call, &["input", "path"]))
}

fn claude_files(turn: &[Value]) -> Vec<String> {
    turn.iter()
        .filter(|e| str_at(e, &["type"]) == Some("agent.tool_use"))
        .filter(|e| matches!(str_at(e, &["name"]), Some("write" | "edit")))
        .filter_map(tool_path)
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn permission_question(turn: &[Value], waiting: &[String]) -> String {
    let calls: Vec<String> = turn
        .iter()
        .filter(|e| str_at(e, &["id"]).is_some_and(|id| waiting.iter().any(|w| w == id)))
        .map(|e| {
            let name = str_at(e, &["name"]).unwrap_or("a tool");
            match str_at(e, &["input", "command"]).or_else(|| tool_path(e)) {
                Some(what) => format!("- {name}: {}", short(what, 300)),
                None => format!("- {name}"),
            }
        })
        .collect();
    let list = if calls.is_empty() {
        String::new()
    } else {
        format!("\n{}\n", calls.join("\n"))
    };
    format!(
        "Claude needs your permission to go on.{list}\nReply {APPROVE_COMMAND} to allow it, or write what to do instead."
    )
}

// ---------------------------------------------------------------------------------------------
// Codex

fn codex_unavailable() -> CloudError {
    CloudError::Permanent(
        "Codex in the cloud is not available in Mirk yet: OpenAI has no official way for other \
         apps to chat with a cloud task."
            .into(),
    )
}

/// Whether this Codex CLI lists `--cloud` in `codex exec --help`. Clear answers are remembered
/// until the program changes. Only information: `start` does not use it.
pub async fn codex_cloud_exec_supported(bin: &Path) -> bool {
    type Stamp = Option<(std::time::SystemTime, u64)>;
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Stamp, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    let stamp: Stamp = std::fs::metadata(bin)
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())));
    let known = cache.lock().ok().and_then(|c| c.get(bin).copied());
    if let Some((_, supported)) = known.filter(|(s, _)| *s == stamp) {
        return supported;
    }
    let path = bin.to_owned();
    let help = tokio::task::spawn_blocking(move || {
        crate::sdk_bin::run_blocking(&path, &["exec", "--help"], Duration::from_secs(4), None)
    })
    .await;
    let Some(run) = help.ok().and_then(Result::ok).filter(|r| r.code == Some(0)) else {
        return false;
    };
    let supported = lists_cloud_flag(&run.stdout);
    if let Ok(mut c) = cache.lock() {
        c.insert(bin.to_owned(), (stamp, supported));
    }
    supported
}

fn lists_cloud_flag(help: &str) -> bool {
    help.split_whitespace()
        .any(|word| word.trim_end_matches(',') == "--cloud")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    const KEY: &str = "test-key-not-real";

    #[derive(Debug, Clone)]
    struct Seen {
        line: String,
        key: String,
        beta: String,
        body: Value,
    }

    /// Answers requests in order from a script and records them.
    struct Fake {
        ctx: CloudCtx,
        seen: Arc<Mutex<Vec<Seen>>>,
        script: Arc<Mutex<VecDeque<(u16, Value)>>>,
    }

    impl Fake {
        async fn new(answers: Vec<(u16, Value)>) -> Self {
            let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
            let script = Arc::new(Mutex::new(VecDeque::from(answers)));
            let (log, left) = (seen.clone(), script.clone());
            let app = axum::Router::new().fallback(
                move |method: axum::http::Method,
                      uri: axum::http::Uri,
                      headers: axum::http::HeaderMap,
                      body: String| async move {
                    let header = |n: &str| {
                        let v = headers.get(n).and_then(|v| v.to_str().ok());
                        v.unwrap_or("").to_string()
                    };
                    log.lock().unwrap().push(Seen {
                        line: format!("{method} {uri}"),
                        key: header("x-api-key") + &header("x-goog-api-key"),
                        beta: header("anthropic-beta"),
                        body: serde_json::from_str(&body).unwrap_or(Value::Null),
                    });
                    let (status, body) = left
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or((418, json!({"error": {"message": "unexpected request"}})));
                    let text = if body.is_null() {
                        String::new()
                    } else {
                        body.to_string()
                    };
                    (axum::http::StatusCode::from_u16(status).unwrap(), text)
                },
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let key = Some(KEY.to_string());
            let mut ctx = CloudCtx::new(CloudKeys {
                jules: key.clone(),
                gemini: key.clone(),
                anthropic: key,
            })
            .with_claude_agent("agent_1".into(), "env_1".into());
            ctx.jules_base = format!("{base}/v1alpha");
            ctx.gemini_base = base.clone();
            ctx.anthropic_base = base;
            Self { ctx, seen, script }
        }

        fn seen(&self) -> Vec<Seen> {
            assert!(self.script.lock().unwrap().is_empty(), "unused answers");
            self.seen.lock().unwrap().clone()
        }
    }

    fn reply_of(p: CloudPoll) -> (String, CloudRef) {
        match p {
            CloudPoll::Done { reply, next, .. } => (reply, next),
            other => panic!("expected Done, got {other:?}"),
        }
    }

    fn next_of_working(p: CloudPoll) -> (String, String, CloudRef) {
        match p {
            CloudPoll::Working {
                detail,
                draft,
                next,
            } => (detail, draft, next),
            other => panic!("expected Working, got {other:?}"),
        }
    }

    fn failure_of(p: CloudPoll) -> (String, CloudRef) {
        match p {
            CloudPoll::Failed { message, next } => (message, next),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    // --- shared -------------------------------------------------------------------------------

    #[test]
    fn engines_have_stable_names() {
        for e in CloudEngine::ALL {
            assert_eq!(CloudEngine::parse(e.as_str()), Some(e));
            assert_eq!(e.source_agent(), format!("{}_cloud", e.as_str()));
            assert_eq!(serde_json::to_value(e).unwrap(), json!(e.as_str()));
        }
        assert_eq!(CloudEngine::parse(" Jules "), Some(CloudEngine::Jules));
        assert_eq!(CloudEngine::parse("cursor"), None);
    }

    #[test]
    fn debug_output_hides_keys_and_old_references_still_load() {
        let ctx = CloudCtx::new(CloudKeys {
            jules: Some(KEY.into()),
            ..CloudKeys::default()
        });
        assert!(!format!("{ctx:?}").contains(KEY));
        let r: CloudRef = serde_json::from_str(r#"{"session_id":"s1"}"#).unwrap();
        assert_eq!(r.session_id.as_deref(), Some("s1"));
    }

    #[test]
    fn repositories_are_read_from_slugs_and_addresses() {
        for raw in [
            "acme/web.app",
            "https://github.com/acme/web.app.git",
            "https://github.com/acme/web.app/",
            "git@github.com:acme/web.app.git",
        ] {
            let want = ("acme".to_string(), "web.app".to_string());
            assert_eq!(parse_repo(raw), Ok(want), "{raw}");
        }
        for raw in [
            "acme",
            "acme/../x",
            "acme/web/tree/x",
            "https://gitlab.com/a/b",
            "a/b?x",
        ] {
            assert!(parse_repo(raw).is_err(), "{raw}");
        }
    }

    #[tokio::test]
    async fn http_errors_are_told_apart_for_every_engine() {
        for engine in [
            CloudEngine::Jules,
            CloudEngine::Antigravity,
            CloudEngine::Claude,
        ] {
            let echo = json!({"error": {"message": format!("bad key {KEY}"), "code": "x"}});
            let codes = [401, 403, 402, 429, 500, 503, 529, 404, 400];
            let fake = Fake::new(codes.iter().map(|c| (*c, echo.clone())).collect()).await;
            for code in codes {
                let err = start(&fake.ctx, engine, &CloudRef::default(), "Hi", None)
                    .await
                    .unwrap_err();
                let ok = match code {
                    401 | 403 => matches!(err, CloudError::Key(_)),
                    402 | 429 => matches!(err, CloudError::RateLimited(_)),
                    500..=599 => err.is_retryable() && err.maybe_sent(),
                    404 => !err.is_retryable(),
                    _ => matches!(err, CloudError::Permanent(_)),
                };
                assert!(ok, "{engine:?} {code}: {err:?}");
                let text = err.to_string();
                assert!(!text.contains(KEY) && !text.contains('{'), "{text}");
                assert!(text.ends_with(['.', ']']), "{text}");
            }
            assert!(fake.seen().iter().all(|s| s.key == KEY));

            // Reading never leaves a message in doubt.
            let fake = Fake::new(vec![(503, Value::Null), (401, Value::Null)]).await;
            let r = CloudRef {
                session_id: Some("s1".into()),
                ..CloudRef::default()
            };
            let err = poll(&fake.ctx, engine, &r, "r1").await.unwrap_err();
            assert!(err.is_retryable() && !err.maybe_sent(), "{err:?}");
            let err = poll(&fake.ctx, engine, &r, "r1").await.unwrap_err();
            assert!(matches!(err, CloudError::Key(_)), "{err:?}");
        }
    }

    #[tokio::test]
    async fn a_key_is_checked_with_one_read() {
        for (engine, line) in [
            (CloudEngine::Jules, "GET /v1alpha/sessions?pageSize=1"),
            (CloudEngine::Antigravity, "GET /v1beta/models?pageSize=1"),
            (CloudEngine::Claude, "GET /v1/agents?limit=1"),
        ] {
            let codes = [200, 401, 404, 503];
            let fake = Fake::new(codes.map(|c| (c, json!({}))).into()).await;
            assert_eq!(check_key(&fake.ctx, engine).await, Ok(()));
            let rejected = check_key(&fake.ctx, engine).await;
            assert!(matches!(rejected, Err(CloudError::Key(_))), "{rejected:?}");
            let missing = check_key(&fake.ctx, engine).await.unwrap_err();
            assert!(missing.to_string().contains("cannot use"), "{missing}");
            assert!(check_key(&fake.ctx, engine)
                .await
                .unwrap_err()
                .is_retryable());
            assert!(fake.seen().iter().all(|s| s.line == line && s.key == KEY));
        }
        let none = CloudCtx::new(CloudKeys::default());
        let codex = check_key(&none, CloudEngine::Codex).await;
        assert_eq!(codex, Err(codex_unavailable()));
        let missing = check_key(&none, CloudEngine::Claude).await;
        assert!(matches!(missing, Err(CloudError::Key(_))));
    }

    #[tokio::test]
    async fn a_google_400_for_a_bad_key_is_a_key_error() {
        let body = json!({"error": {"code": 400, "message": "API key not valid. Please pass a valid API key."}});
        let fake = Fake::new(vec![(400, body)]).await;
        let r = CloudRef::default();
        let err = start(&fake.ctx, CloudEngine::Antigravity, &r, "Hi", None).await;
        assert!(matches!(err, Err(CloudError::Key(_))));
    }

    #[tokio::test]
    async fn nothing_is_sent_without_a_key_or_a_message() {
        let mut fake = Fake::new(vec![]).await;
        let r = CloudRef::default();
        let err = start(&fake.ctx, CloudEngine::Jules, &r, "  ", None).await;
        assert!(matches!(err, Err(CloudError::Permanent(_))));
        fake.ctx.keys = CloudKeys::default();
        for engine in [
            CloudEngine::Jules,
            CloudEngine::Antigravity,
            CloudEngine::Claude,
        ] {
            let err = start(&fake.ctx, engine, &r, "Hi", None).await;
            assert!(matches!(err, Err(CloudError::Key(_))), "{engine:?}");
        }
        assert!(fake.seen().is_empty());
    }

    #[tokio::test]
    async fn an_unreachable_vendor_is_temporary_and_nothing_was_sent() {
        // A port that was just free: nothing listens there.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let mut fake = Fake::new(vec![]).await;
        fake.ctx.gemini_base = base;
        let r = CloudRef::default();
        let err = start(&fake.ctx, CloudEngine::Antigravity, &r, "Hi", None)
            .await
            .unwrap_err();
        assert!(err.is_retryable() && !err.maybe_sent(), "{err:?}");
    }

    #[tokio::test]
    async fn codex_says_it_is_not_available() {
        let fake = Fake::new(vec![]).await;
        let r = CloudRef::default();
        let err = start(&fake.ctx, CloudEngine::Codex, &r, "Hi", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not available"), "{err}");
        assert!(poll(&fake.ctx, CloudEngine::Codex, &r, "x").await.is_err());
        let stop = cancel(&fake.ctx, CloudEngine::Codex, &r, "x").await;
        assert_eq!(stop, Ok(CancelOutcome::NotSupported));
        assert!(!codex_cloud_exec_supported(Path::new("no-such-codex-program")).await);
        assert!(lists_cloud_flag("Options:\n  --cloud, --remote  Run it"));
        assert!(!lists_cloud_flag("  --cloud-env <ID>  see cloud"));
    }

    // --- Antigravity --------------------------------------------------------------------------

    fn output(text: &str) -> Value {
        json!({"type": "model_output", "content": [{"type": "text", "text": text}]})
    }

    #[tokio::test]
    async fn antigravity_chats_in_one_environment() {
        let fake = Fake::new(vec![
            (200, json!({"id": "v1_a", "status": "in_progress"})),
            (200, json!({"id": "v1_a", "status": "in_progress", "environment_id": "env9",
                "steps": [{"type": "user_input"}, output("Looking."), {"type": "code_execution_call"}]})),
            (200, json!({"id": "v1_a", "status": "completed", "environment_id": "env9",
                "steps": [output("Looking."), {"type": "code_execution_result"}, output("All fixed.")]})),
            (200, json!({"id": "v1_b", "status": "in_progress", "environment_id": "env9"})),
            (200, json!({"id": "v1_b", "status": "completed", "steps": [output("Yes.")]})),
        ])
        .await;
        let e = CloudEngine::Antigravity;
        let first = start(
            &fake.ctx,
            e,
            &CloudRef::default(),
            "Fix it",
            Some("acme/web"),
        )
        .await
        .unwrap();
        assert_eq!(first.run_id, "v1_a");
        let p = poll(&fake.ctx, e, &first.reference, "v1_a").await.unwrap();
        let (detail, draft, next) = next_of_working(p);
        assert_eq!(
            (detail.as_str(), draft.as_str()),
            ("Running code", "Looking.")
        );
        assert_eq!(next.env_id.as_deref(), Some("env9"));
        let (reply, next) = reply_of(poll(&fake.ctx, e, &next, "v1_a").await.unwrap());
        assert_eq!(reply, "All fixed.");

        let second = start(&fake.ctx, e, &next, "Sure?", None).await.unwrap();
        assert_eq!(second.reference.session_id.as_deref(), Some("v1_a"));
        let p = poll(&fake.ctx, e, &second.reference, "v1_b").await.unwrap();
        let (reply, next) = reply_of(p);
        assert_eq!(reply, "Yes.");
        assert_eq!(next.last_run_id.as_deref(), Some("v1_b"));

        let seen = fake.seen();
        assert_eq!(seen[0].line, "POST /v1beta/interactions");
        assert_eq!(seen[0].body["background"], true);
        assert_eq!(seen[0].body["agent"], ANTIGRAVITY_AGENT);
        assert_eq!(
            seen[0].body["environment"]["sources"][0]["source"],
            "https://github.com/acme/web"
        );
        assert_eq!(seen[1].line, "GET /v1beta/interactions/v1_a");
        assert_eq!(seen[3].body["previous_interaction_id"], "v1_a");
        assert_eq!(seen[3].body["environment"], "env9");
        assert_eq!(seen[3].body["input"], "Sure?");
    }

    #[tokio::test]
    async fn a_failed_antigravity_turn_goes_back_to_the_last_good_one() {
        let failed = json!({"id": "v1_b", "status": "failed",
            "errors": [{"code": "RESOURCE_EXHAUSTED", "message": "{\"raw\": 1}"}]});
        let fake = Fake::new(vec![(200, failed.clone()), (200, failed)]).await;
        let e = CloudEngine::Antigravity;
        let r = CloudRef {
            session_id: Some("v1_a".into()),
            env_id: Some("env9".into()),
            last_run_id: Some("v1_b".into()),
            cursor: Some("v1_a".into()),
        };
        let (message, next) = failure_of(poll(&fake.ctx, e, &r, "v1_b").await.unwrap());
        assert!(message.contains("quota"), "{message}");
        assert_eq!(next.last_run_id.as_deref(), Some("v1_a"));
        assert_eq!(next.env_id.as_deref(), Some("env9"));
        // A failed first message leaves nothing to continue.
        let first = CloudRef {
            cursor: None,
            ..r.clone()
        };
        let (_, next) = failure_of(poll(&fake.ctx, e, &first, "v1_b").await.unwrap());
        assert_eq!(next, CloudRef::default());

        let turn = json!({"status": "requires_action"});
        let (reply, _) = reply_of(antigravity_state(&r, "v1_b", &turn));
        assert!(reply.contains("asked for something"));
        let turn = json!({"status": "a_new_status"});
        next_of_working(antigravity_state(&r, "v1_b", &turn));
    }

    #[tokio::test]
    async fn antigravity_can_be_stopped() {
        let fake = Fake::new(vec![
            (200, json!({"id": "v1_a", "status": "cancelled"})),
            (404, Value::Null),
            (200, json!({"id": "v1_a", "status": "cancelled"})),
            (400, json!({"error": {"message": "not running"}})),
            (200, json!({"id": "v1_a", "status": "completed"})),
        ])
        .await;
        let r = CloudRef::default();
        for _ in 0..3 {
            let stop = cancel(&fake.ctx, CloudEngine::Antigravity, &r, "v1_a").await;
            assert_eq!(stop, Ok(CancelOutcome::Stopped));
        }
        let seen = fake.seen();
        assert_eq!(seen[0].line, "POST /v1beta/interactions/v1_a/cancel");
        assert_eq!(seen[2].line, "POST /v1beta/interactions/v1_a:cancel");
        let bad = cancel(&fake.ctx, CloudEngine::Antigravity, &r, "../x").await;
        assert!(matches!(bad, Err(CloudError::Permanent(_))));
    }

    // --- Jules --------------------------------------------------------------------------------

    fn jules_session(state: &str) -> Value {
        json!({"name": "sessions/77", "id": "77", "state": state,
               "url": "https://jules.google.com/session/77"})
    }

    fn activity(minute: u32, kind: &str, value: Value) -> Value {
        json!({"id": format!("a{minute}"), "originator": "agent", kind: value,
               "createTime": format!("2026-12-20T10:{minute:02}:00Z")})
    }

    fn said(minute: u32, text: &str) -> Value {
        activity(minute, "agentMessaged", json!({"agentMessage": text}))
    }

    #[tokio::test]
    async fn jules_chats_and_ignores_the_previous_completed_state() {
        let old = vec![
            said(1, "First answer."),
            activity(2, "sessionCompleted", json!({})),
        ];
        let mut new = old.clone();
        new.push(said(5, "Second answer."));
        new.push(
            json!({"createTime": "2026-12-20T10:06:00Z", "sessionCompleted": {},
            "artifacts": [{"changeSet": {"gitPatch": {"unidiffPatch": "+++ b/src/a.rs\n"}}}]}),
        );
        let fake = Fake::new(vec![
            // first message
            (200, json!({"name": "sources/github/acme/web",
                "githubRepo": {"defaultBranch": {"displayName": "trunk"}}})),
            (200, json!({"name": "sessions/77", "id": "77"})),
            (200, jules_session("IN_PROGRESS")),
            (200, json!({"activities": [activity(1, "progressUpdated", json!({"title": "Reading"}))]})),
            (200, jules_session("COMPLETED")),
            (200, json!({"activities": [old[0]], "nextPageToken": "p 2"})),
            (200, json!({"activities": [old[1]]})),
            // follow-up
            (200, jules_session("COMPLETED")),
            (200, json!({"activities": old})),
            (200, Value::Null),
            // still the old state
            (200, jules_session("COMPLETED")),
            (200, json!({"activities": old})),
            (200, jules_session("COMPLETED")),
            (200, json!({"activities": new})),
        ])
        .await;
        let e = CloudEngine::Jules;
        let first = start(
            &fake.ctx,
            e,
            &CloudRef::default(),
            "Fix it",
            Some("acme/web"),
        )
        .await
        .unwrap();
        let p = poll(&fake.ctx, e, &first.reference, &first.run_id).await;
        let (detail, _, next) = next_of_working(p.unwrap());
        assert_eq!(detail, "Reading");
        let p = poll(&fake.ctx, e, &next, &first.run_id).await.unwrap();
        let (reply, next) = reply_of(p);
        assert_eq!(reply, "First answer.");

        let second = start(&fake.ctx, e, &next, "And b?", None).await.unwrap();
        let r = &second.reference;
        assert_eq!(r.cursor.as_deref(), Some("2026-12-20T10:02:00Z"));
        let p = poll(&fake.ctx, e, r, &second.run_id).await.unwrap();
        let (_, draft, next) = next_of_working(p);
        assert_eq!(draft, "", "the old answer is not shown again");
        match poll(&fake.ctx, e, &next, &second.run_id).await.unwrap() {
            CloudPoll::Done {
                reply, files, url, ..
            } => {
                assert_eq!(reply, "Second answer.");
                assert_eq!(files, ["src/a.rs"]);
                assert!(url.unwrap().ends_with("/77"));
            }
            other => panic!("{other:?}"),
        }

        let seen = fake.seen();
        let lines: Vec<&str> = seen.iter().map(|s| s.line.as_str()).collect();
        assert_eq!(lines[0], "GET /v1alpha/sources/github/acme/web");
        assert_eq!(lines[1], "POST /v1alpha/sessions");
        let source = &seen[1].body["sourceContext"];
        assert_eq!(source["githubRepoContext"]["startingBranch"], "trunk");
        assert!(lines[6].ends_with("pageToken=p+2") || lines[6].ends_with("pageToken=p%202"));
        assert_eq!(lines[9], "POST /v1alpha/sessions/77:sendMessage");
        assert_eq!(seen[9].body, json!({"prompt": "And b?"}));
    }

    #[test]
    fn a_jules_turn_seen_running_may_end_without_a_message() {
        let old = [said(1, "Old.")];
        let r = CloudRef {
            session_id: Some("77".into()),
            cursor: Some("2026-12-20T10:01:00Z".into()),
            ..CloudRef::default()
        };
        let p = jules_state(&r, &jules_session("IN_PROGRESS"), &old);
        let (_, _, next) = next_of_working(p);
        let (reply, next) = reply_of(jules_state(&next, &jules_session("COMPLETED"), &old));
        assert_eq!(reply, "Jules finished this task.");
        assert_eq!(next.cursor.as_deref(), Some("2026-12-20T10:01:00Z"));
        // A message in the middle of the turn does not end it while the state is old.
        let mid = [said(1, "Old."), said(3, "On it.")];
        let (_, draft, _) = next_of_working(jules_state(&r, &jules_session("COMPLETED"), &mid));
        assert_eq!(draft, "On it.");
        next_of_working(jules_state(&r, &jules_session("SOMETHING_NEW"), &mid));
        // The old failure is not reported for the new message.
        let failed = [activity(1, "sessionFailed", json!({"reason": "x"}))];
        next_of_working(jules_state(&r, &jules_session("FAILED"), &failed));
    }

    #[tokio::test]
    async fn a_jules_plan_is_approved_from_the_chat() {
        let plan = activity(
            3,
            "planGenerated",
            json!({"plan": {"steps": [{"title": "Test"}]}}),
        );
        let fake = Fake::new(vec![
            (200, jules_session("AWAITING_PLAN_APPROVAL")),
            (200, json!({"activities": [plan]})),
            (200, jules_session("AWAITING_PLAN_APPROVAL")),
            (200, json!({"activities": [plan]})),
            (200, json!({})),
        ])
        .await;
        let r = CloudRef {
            session_id: Some("77".into()),
            ..CloudRef::default()
        };
        let p = poll(&fake.ctx, CloudEngine::Jules, &r, "x").await.unwrap();
        let (reply, next) = reply_of(p);
        assert!(
            reply.contains("1. Test") && reply.contains("/approve"),
            "{reply}"
        );
        start(&fake.ctx, CloudEngine::Jules, &next, "/approve", None)
            .await
            .unwrap();
        assert_eq!(fake.seen()[4].line, "POST /v1alpha/sessions/77:approvePlan");
    }

    #[tokio::test]
    async fn jules_failures_are_readable_and_it_cannot_be_stopped() {
        let r = CloudRef {
            session_id: Some("77".into()),
            ..CloudRef::default()
        };
        let failed = [activity(
            1,
            "sessionFailed",
            json!({"reason": "tests broke"}),
        )];
        let p = jules_state(&r, &jules_session("FAILED"), &failed);
        assert_eq!(failure_of(p).0, "Jules could not finish: tests broke");

        let fake = Fake::new(vec![(404, Value::Null), (404, Value::Null)]).await;
        let stop = cancel(&fake.ctx, CloudEngine::Jules, &r, "x").await;
        assert_eq!(stop, Ok(CancelOutcome::NotSupported));
        let none = CloudRef::default();
        let err = start(&fake.ctx, CloudEngine::Jules, &none, "Hi", Some("a/b")).await;
        assert!(err.unwrap_err().to_string().contains("cannot see a/b"));
        assert_eq!(fake.seen().len(), 2, "no session was made");
    }

    // --- Claude -------------------------------------------------------------------------------

    fn event(n: u32, kind: &str, extra: Value) -> Value {
        let mut e = json!({"id": format!("sevt_{n}"), "type": kind,
            "processed_at": format!("2026-12-20T10:{n:02}:00Z")});
        for (k, v) in extra.as_object().unwrap() {
            e[k] = v.clone();
        }
        e
    }

    fn agent_said(n: u32, text: &str) -> Value {
        event(
            n,
            "agent.message",
            json!({"content": [{"type": "text", "text": text}]}),
        )
    }

    fn idle(n: u32, reason: Value) -> Value {
        event(n, "session.status_idle", json!({"stop_reason": reason}))
    }

    fn page(events: &[Value]) -> (u16, Value) {
        (200, json!({"data": events, "next_page": null}))
    }

    #[tokio::test]
    async fn the_claude_agent_is_made_once() {
        let mut fake = Fake::new(vec![
            (200, json!({"id": "env_new"})),
            (200, json!({"id": "agent_new"})),
        ])
        .await;
        let kept = ensure_claude_agent(&fake.ctx).await.unwrap();
        assert_eq!(kept, ("agent_1".into(), "env_1".into()));
        fake.ctx.claude_agent_id = None;
        fake.ctx.claude_environment_id = None;
        let err = start(
            &fake.ctx,
            CloudEngine::Claude,
            &CloudRef::default(),
            "Hi",
            None,
        )
        .await;
        assert!(err.unwrap_err().to_string().contains("not set up"));
        let made = ensure_claude_agent(&fake.ctx).await.unwrap();
        assert_eq!(made, ("agent_new".into(), "env_new".into()));
        let seen = fake.seen();
        assert_eq!(seen[0].line, "POST /v1/environments");
        assert_eq!(seen[1].line, "POST /v1/agents");
        assert_eq!(seen[1].body["model"], CLAUDE_MODEL);
        assert!(seen.iter().all(|s| s.beta == ANTHROPIC_BETA));
    }

    #[tokio::test]
    async fn claude_chats_in_one_session() {
        let first_turn = [
            event(1, "user.message", json!({})),
            event(2, "session.status_running", json!({})),
            agent_said(3, "Looking."),
            event(
                4,
                "agent.tool_use",
                json!({"name": "edit", "input": {"file_path": "/workspace/web/a.rs"}}),
            ),
            agent_said(5, "Fixed."),
            idle(6, json!({"type": "end_turn"})),
        ];
        let queued = json!({"id": "sevt_8", "type": "user.message", "processed_at": null});
        let fake = Fake::new(vec![
            (200, json!({"id": "sesn_1", "status": "running"})),
            page(&first_turn[..4]),
            (200, json!({"data": first_turn[..3], "next_page": "p2"})),
            page(&first_turn[3..]),
            page(&first_turn[5..]),
            (200, json!({"data": [queued]})),
            page(std::slice::from_ref(&queued)),
            page(&[
                event(8, "user.message", json!({})),
                agent_said(9, "Yes."),
                idle(10, json!({"type": "end_turn"})),
            ]),
        ])
        .await;
        let e = CloudEngine::Claude;
        let first = start(
            &fake.ctx,
            e,
            &CloudRef::default(),
            "Fix it",
            Some("acme/web"),
        )
        .await
        .unwrap();
        let p = poll(&fake.ctx, e, &first.reference, &first.run_id).await;
        let (detail, draft, next) = next_of_working(p.unwrap());
        assert_eq!(
            (detail.as_str(), draft.as_str()),
            ("Editing files", "Looking.")
        );
        let next = match poll(&fake.ctx, e, &next, &first.run_id).await.unwrap() {
            CloudPoll::Done {
                reply, files, next, ..
            } => {
                assert_eq!(reply, "Looking.\n\nFixed.");
                assert_eq!(files, ["/workspace/web/a.rs"]);
                next
            }
            other => panic!("{other:?}"),
        };

        let second = start(&fake.ctx, e, &next, "Sure?", None).await.unwrap();
        assert_eq!(second.run_id, "sevt_8");
        let p = poll(&fake.ctx, e, &second.reference, "sevt_8").await;
        let (detail, _, next) = next_of_working(p.unwrap());
        assert!(detail.contains("Waiting"));
        let (reply, _) = reply_of(poll(&fake.ctx, e, &next, "sevt_8").await.unwrap());
        assert_eq!(reply, "Yes.");

        let seen = fake.seen();
        assert_eq!(seen[0].line, "POST /v1/sessions");
        assert_eq!(seen[0].body["agent"], "agent_1");
        assert_eq!(seen[0].body["initial_events"][0], user_message("Fix it"));
        assert_eq!(
            seen[0].body["resources"][0]["url"],
            "https://github.com/acme/web"
        );
        assert!(seen[3].line.contains("page=p2"));
        assert_eq!(seen[5].line, "POST /v1/sessions/sesn_1/events");
        assert_eq!(seen[5].body, json!({"events": [user_message("Sure?")]}));
        assert!(seen[6]
            .line
            .contains("created_at%5Bgt%5D=2026-12-20T10%3A06"));
    }

    #[tokio::test]
    async fn a_claude_permission_question_is_answered_from_the_chat() {
        let asks = idle(
            4,
            json!({"type": "requires_action", "event_ids": ["sevt_3"]}),
        );
        let turn = [
            event(1, "user.message", json!({})),
            event(
                3,
                "agent.tool_use",
                json!({"name": "bash", "input": {"command": "rm -rf build"}}),
            ),
            asks.clone(),
        ];
        let sent = |id: &str| (200, json!({"data": [{"id": id, "processed_at": null}]}));
        let fake = Fake::new(vec![
            page(&turn),
            page(std::slice::from_ref(&asks)),
            sent("sevt_5"),
            page(std::slice::from_ref(&asks)),
            sent("sevt_6"),
            sent("sevt_7"),
        ])
        .await;
        let e = CloudEngine::Claude;
        let r = CloudRef {
            session_id: Some("sesn_1".into()),
            ..CloudRef::default()
        };
        let (reply, next) = reply_of(poll(&fake.ctx, e, &r, "sesn_1").await.unwrap());
        assert!(reply.contains("bash: rm -rf build"), "{reply}");
        assert!(reply.contains("/approve"));
        let yes = start(&fake.ctx, e, &next, "/approve", None).await.unwrap();
        assert_eq!(yes.run_id, "sevt_5");
        let no = start(&fake.ctx, e, &next, "Keep it", None).await.unwrap();
        assert_eq!(no.run_id, "sevt_7");
        let seen = fake.seen();
        assert_eq!(seen[2].body["events"][0]["result"], "allow");
        assert_eq!(seen[2].body["events"][0]["tool_use_id"], "sevt_3");
        assert_eq!(seen[4].body["events"][0]["result"], "deny");
        assert_eq!(seen[5].body["events"][0], user_message("Keep it"));
    }

    #[tokio::test]
    async fn claude_failures_are_readable_and_it_can_be_stopped() {
        let r = CloudRef {
            session_id: Some("sesn_1".into()),
            ..CloudRef::default()
        };
        let user = event(1, "user.message", json!({}));
        let state = |rest: Vec<Value>| {
            let events: Vec<Value> = std::iter::once(user.clone()).chain(rest).collect();
            claude_state(&r, "sesn_1", "sesn_1", &events)
        };
        let error = event(
            2,
            "session.error",
            json!({"error": {"message": "Overloaded"}}),
        );
        let (detail, _, _) = next_of_working(state(vec![error.clone()]));
        assert!(detail.contains("trying again"));
        let gave_up = idle(3, json!({"type": "retries_exhausted"}));
        let (message, _) = failure_of(state(vec![error, gave_up]));
        assert!(message.contains("Overloaded"), "{message}");
        failure_of(state(vec![idle(3, json!({"type": "refusal"}))]));
        failure_of(state(vec![event(
            3,
            "session.status_terminated",
            json!({}),
        )]));

        let fake = Fake::new(vec![(200, json!({"data": [{"id": "sevt_2"}]}))]).await;
        let stop = cancel(&fake.ctx, CloudEngine::Claude, &r, "sesn_1").await;
        assert_eq!(stop, Ok(CancelOutcome::Stopped));
        let seen = fake.seen();
        assert_eq!(seen[0].line, "POST /v1/sessions/sesn_1/events");
        assert_eq!(
            seen[0].body,
            json!({"events": [{"type": "user.interrupt"}]})
        );
    }
}
