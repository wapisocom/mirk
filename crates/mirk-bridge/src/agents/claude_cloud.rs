//! The Claude sessions of the person's account that run elsewhere: in the cloud, or on another
//! computer through Remote Control. Asked of the installed Claude Code program, which uses its own
//! sign-in; Mirk never reads a token.
//!
//! The requests for the list and the messages are not documented and can change with any version of
//! Claude Code. Whatever looks different than expected becomes [`CloudError::Unsupported`].

use super::child::{AgentChild, ErrorTail};
use super::AgentKind;
use crate::claude_rows;
use crate::provider_setup::strip_ansi;
use crate::session_importer::{
    normalize_timestamp, parse_raw_transcript_payload, redact_sensitive_text, ExternalAgentSource,
    ImportedTurn, MAX_TRANSCRIPT_BYTES,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One page has 200 sessions.
const LIST_PAGES: usize = 10;
/// Claude Code takes 1 to 1000. More make a long conversation quicker to read. When a page would be
/// too large for it because of pictures or the output of tools, it gives out fewer rows by itself.
const TRANSCRIPT_ROWS: usize = 500;
const TRANSCRIPT_PAGES: usize = 200;
const SEND_LIMIT: Duration = Duration::from_secs(120);
const MAX_REPLY_BYTES: u64 = 1024 * 1024;
const MAX_TITLE: usize = 200;
const MAX_DETAIL: usize = 200;
const MAX_NAME: usize = 200;
const MAX_ERROR: usize = 400;
/// The title of a session that has none.
pub const UNTITLED: &str = "Untitled session";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// On Anthropic's computers.
    Cloud,
    /// On a computer of the person, through Remote Control. Maybe this one.
    Computer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudState {
    Working,
    NeedsYou,
    Idle,
    Archived,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudSession {
    /// Without its prefix (`session_`, `cse_`), so that both spellings are equal.
    pub id: String,
    pub title: String,
    pub place: Place,
    pub state: CloudState,
    /// Whether the computer behind it can be reached. Always true in the cloud.
    pub online: bool,
    /// `owner/name`.
    pub repository: Option<String>,
    pub branch: Option<String>,
    /// What the session waits for, or what it does, in one line.
    pub detail: Option<String>,
    /// RFC 3339.
    pub last_event_at: String,
    /// RFC 3339. Also moves with changes that are no news in the conversation.
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CloudError {
    #[error("Claude Code is not installed yet.")]
    NotInstalled,
    #[error("Sign in to Claude Code with your Claude account first.")]
    NotSignedIn,
    #[error("This version of Claude Code cannot list remote sessions. Update Claude Code.")]
    Unsupported,
    #[error("This session no longer exists.")]
    Gone,
    #[error("{0}")]
    Failed(String),
}

impl CloudError {
    /// After [`send`]: whether the message has surely not arrived. Claude Code names the number of a
    /// refusal only when no other try of it may have got through.
    pub fn was_not_sent(&self) -> bool {
        let Self::Failed(why) = self else {
            return true;
        };
        let why = why.to_lowercase();
        let refusals = [
            "is archived",
            "(http 4",
            "nothing was sent",
            "disabled by your organization",
        ];
        refusals.iter().any(|refusal| why.contains(refusal))
    }
}

/// The part after the prefix of a session id, if `id` is one: letters and digits only.
pub fn bare_id(id: &str) -> Option<&str> {
    let bare = id
        .strip_prefix("session_")
        .or_else(|| id.strip_prefix("cse_"))?;
    is_bare(bare).then_some(bare)
}

fn is_bare(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// `id` with the prefix that Claude's own list uses. It goes to a command line, so nothing else
/// than an id gets through.
fn full_id(id: &str) -> Result<String, CloudError> {
    let bare = bare_id(id).or_else(|| is_bare(id).then_some(id));
    bare.map(|id| format!("session_{id}"))
        .ok_or(CloudError::Gone)
}

/// Where a person sees the session in a browser.
pub fn address(id: &str) -> String {
    format!("https://claude.ai/code/session_{id}")
}

/// All sessions, newest first. `for_person`: somebody asked for them just now. Only then does Claude
/// Code say that the sign-in has expired; otherwise it calls that a passing trouble.
pub async fn list(program: &Path, for_person: bool) -> Result<Vec<CloudSession>, CloudError> {
    let mut sessions = Vec::new();
    let (mut known, mut rows) = (HashSet::new(), 0);
    let mut request = json!({"subtype": "list_cloud_sessions"});
    if for_person {
        request["user_initiated"] = true.into();
    }
    let read = read_pages(program, request, "sessions", LIST_PAGES, |page| {
        rows += page.len();
        // A session can move to the next page while the pages are read.
        let page = page.iter().filter_map(session);
        sessions.extend(page.filter(|session| known.insert(session.id.clone())));
        Ok(())
    });
    match read.await {
        // Only a single session can be gone.
        Err(CloudError::Gone) => return Err(CloudError::Unsupported),
        read => read?,
    };
    if rows > 0 && sessions.is_empty() {
        return Err(CloudError::Unsupported);
    }
    sessions.sort_by(|a, b| b.last_event_at.cmp(&a.last_event_at));
    Ok(sessions)
}

/// The conversation of a cloud session, oldest first. Of a session on a computer Claude gives out
/// only a small recent part, or nothing.
///
/// Each message has the key that a transcript on this computer would give it (`cc:<id>`). The last
/// answer can grow under its key while Claude works.
pub async fn messages(program: &Path, id: &str) -> Result<Vec<ImportedTurn>, CloudError> {
    let request = json!({
        "subtype": "get_cloud_session_transcript",
        "session_id": full_id(id)?,
        "limit": TRANSCRIPT_ROWS,
    });
    let too_long = || {
        let why = "This session is too long to be shown here. Open it on claude.ai.";
        CloudError::Failed(why.to_string())
    };
    let mut transcript = Transcript::default();
    let complete = read_pages(program, request, "entries", TRANSCRIPT_PAGES, |page| {
        transcript.add(page);
        (transcript.size <= MAX_TRANSCRIPT_BYTES)
            .then_some(())
            .ok_or_else(too_long)
    });
    // Without its end, the conversation would look as if Claude had never answered.
    if !complete.await? {
        return Err(too_long());
    }
    if transcript.rows > 0 && transcript.known.is_empty() {
        return Err(CloudError::Unsupported);
    }
    let turns = tokio::task::spawn_blocking(move || transcript.turns()).await;
    turns.map_err(|_| CloudError::Unsupported)
}

/// Hands one message to a session. It returns as soon as Claude has taken it; the answer comes with
/// [`messages`]. This is the documented `claude -p --cloud <id>`.
pub async fn send(program: &Path, id: &str, text: &str) -> Result<(), CloudError> {
    let id = full_id(id)?;
    let args = ["-p", "--cloud", &id, "--output-format", "json"];
    let mut child = spawn(program, &args).await?;
    let errors = child.errors();
    if let Some(mut stdin) = child.take_stdin() {
        let text = text.to_string();
        // Apart from reading. If this fails, Claude Code has ended and says why.
        tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }
    let run = async {
        let mut said = Vec::new();
        if let Some(stdout) = child.take_stdout() {
            let _ = stdout.take(MAX_REPLY_BYTES).read_to_end(&mut said).await;
        }
        (said, child.wait().await.ok())
    };
    let unsure = || {
        let why = "Claude Code did not confirm your message. It may have arrived, so look at the \
                   session on claude.ai before you send it again.";
        CloudError::Failed(why.to_string())
    };
    let Ok((said, status)) = tokio::time::timeout(SEND_LIMIT, run).await else {
        child.finish(Duration::ZERO).await;
        return Err(unsure());
    };
    let Some(result) = send_result(&String::from_utf8_lossy(&said)) else {
        return Err(if status.is_some_and(|status| status.success()) {
            unsure()
        } else {
            // Wrong settings are reported in this way.
            ended(&errors, status).await
        });
    };
    if result["ok"] == true {
        // A version that does not know this use of `--cloud` starts a new session instead.
        let arrived_in = result["session_id"].as_str().and_then(bare_id);
        return if arrived_in.is_none_or(|other| Some(other) == bare_id(&id)) {
            Ok(())
        } else {
            Err(CloudError::Unsupported)
        };
    }
    let error = result["error"].as_str().unwrap_or_default();
    Err(if error.to_lowercase().starts_with("session not found") {
        CloudError::Gone
    } else {
        failure(error)
    })
}

/// The answer of `--output-format json`; other lines around it do not matter.
fn send_result(said: &str) -> Option<Value> {
    let whole = std::iter::once(said.trim());
    whole
        .chain(said.lines().rev())
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find(|value| value["ok"].is_boolean())
}

fn session(row: &Value) -> Option<CloudSession> {
    let text = |field: &str| row[field].as_str().filter(|text| !text.is_empty());
    let line = |text: &str, max: usize| Some(one_line(text, max)).filter(|line| !line.is_empty());
    let id = bare_id(text("id")?)?.to_string();
    let last_event_at = ["last_event_at", "updated_at", "created_at"]
        .into_iter()
        .find_map(|field| normalize_timestamp(text(field)?))?;
    // Whatever else there may be is no computer of the person.
    let place = match text("environment_kind") {
        Some("bridge") => Place::Computer,
        _ => Place::Cloud,
    };
    let summary = &row["summary"];
    let needs = &summary["needs_action"];
    let waits = match needs {
        Value::Null | Value::Bool(false) => false,
        Value::String(what) => !what.trim().is_empty(),
        _ => true,
    };
    let state = match (text("worker_status"), text("status")) {
        (_, Some("archived")) => CloudState::Archived,
        _ if text("lifecycle_status") == Some("archived") => CloudState::Archived,
        (Some("requires_action"), _) => CloudState::NeedsYou,
        (Some("running"), _) => CloudState::Working,
        _ if waits => CloudState::NeedsYou,
        (Some("idle"), _) => CloudState::Idle,
        (_, Some("running")) => CloudState::Working,
        _ => CloudState::Idle,
    };
    let what = needs.as_str().filter(|_| state == CloudState::NeedsYou);
    let detail = [what, summary["status_detail"].as_str()]
        .into_iter()
        .flatten()
        .find_map(|text| line(text, MAX_DETAIL));
    let repository = &row["repository"];
    let part = |field: &str| line(repository[field].as_str()?, MAX_NAME);
    Some(CloudSession {
        id,
        title: text("title")
            .and_then(|title| line(title, MAX_TITLE))
            .unwrap_or_else(|| UNTITLED.to_string()),
        place,
        state,
        online: place == Place::Cloud || text("connection_status") == Some("connected"),
        repository: part("owner")
            .zip(part("name"))
            .map(|(owner, name)| format!("{owner}/{name}")),
        branch: ["current_branch", "branch"]
            .into_iter()
            .find_map(|field| line(text(field)?, MAX_NAME)),
        detail,
        last_event_at,
        updated_at: text("updated_at").and_then(normalize_timestamp),
    })
}

/// What was read of a conversation, without what is not shown: a few megabytes at most, while the
/// pages can be hundreds.
#[derive(Default)]
struct Transcript {
    /// The time of the first row and the rows as lines, for each page.
    pages: Vec<(Option<String>, String)>,
    known: HashSet<String>,
    rows: usize,
    size: usize,
}

impl Transcript {
    fn add(&mut self, page: Vec<Value>) {
        self.rows += page.len();
        let (mut start, mut lines) = (None, String::new());
        for row in page.into_iter().filter_map(claude_rows::slim_row) {
            // Without an id a message would be new each time.
            let Some(id) = row["uuid"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            if !self.known.insert(id.to_string()) {
                continue;
            }
            if start.is_none() {
                start = row["timestamp"].as_str().and_then(normalize_timestamp);
            }
            lines.push_str(&row.to_string());
            lines.push('\n');
        }
        self.size += lines.len();
        self.pages.push((start, lines));
    }

    /// Reads the rows the way the importer reads a transcript of this computer.
    fn turns(mut self) -> Vec<ImportedTurn> {
        // The order of the pages is not documented either.
        let mut starts = self.pages.iter().filter_map(|(start, _)| start.as_ref());
        if let (Some(first), Some(last)) = (starts.next(), starts.next_back()) {
            if first > last {
                self.pages.reverse();
            }
        }
        // The importer leaves out a conversation that Mirk itself began, which it knows by the
        // first message. This one has to be shown, so another row comes first; without an id, it
        // is left out again below.
        let mut text = json!({"type": "user", "message": {"content": "-"}}).to_string();
        text.push('\n');
        for (_, lines) in &self.pages {
            text.push_str(lines);
        }
        let source = Some(ExternalAgentSource::ClaudeCode);
        let session = parse_raw_transcript_payload("session.jsonl", &text, None, source);
        let turns = session.map(|session| session.turns).unwrap_or_default();
        // Tools without an answer so far ("Tools run: …") are no message: while Claude works they
        // would look like its answer.
        turns
            .into_iter()
            .filter(|turn| {
                let key = turn.key.as_deref();
                key.is_some_and(|key| !key.ends_with(":tools"))
            })
            .collect()
    }
}

/// Reads up to `most` pages of a list. `false`: there are more.
async fn read_pages(
    program: &Path,
    mut request: Value,
    field: &str,
    most: usize,
    mut take: impl FnMut(Vec<Value>) -> Result<(), CloudError>,
) -> Result<bool, CloudError> {
    for _ in 0..most {
        let mut page = helper::ask(program, &request).await?;
        let Some(Value::Array(rows)) = page.get_mut(field).map(Value::take) else {
            return Err(CloudError::Unsupported);
        };
        take(rows)?;
        let next = page["next_cursor"].as_str().unwrap_or_default();
        // An empty page is not the end while there is a next one. The same place again would never
        // end.
        let ended = next.is_empty() || request["cursor"] == next;
        if ended || page["truncated"] == false {
            return Ok(true);
        }
        request["cursor"] = next.into();
    }
    Ok(false)
}

async fn spawn(program: &Path, args: &[&str]) -> Result<AgentChild, CloudError> {
    // Not Mirk's own folder, whose settings Claude Code would read.
    let home = crate::sdk_bin::user_home_dir();
    let cwd = Some(home.as_path()).filter(|home| home.is_dir());
    let child = AgentChild::spawn(AgentKind::Claude, program, args, cwd).await;
    child.map_err(|error| {
        if program.exists() {
            CloudError::Failed(error.to_string())
        } else {
            CloudError::NotInstalled
        }
    })
}

/// Why a program that ended by itself has done so.
async fn ended(errors: &ErrorTail, status: Option<ExitStatus>) -> CloudError {
    // Its last words can arrive a moment after its end.
    for _ in 0..25 {
        if !errors.text().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let said = errors.text();
    if said.is_empty() {
        CloudError::Failed(errors.ended_message(AgentKind::Claude, status))
    } else {
        failure(said.strip_prefix("Error: ").unwrap_or(&said))
    }
}

/// An error in Claude Code's own words, which reach the person unless Mirk knows better ones.
fn failure(text: &str) -> CloudError {
    let lower = text.to_lowercase().replace('_', " ");
    let says = |parts: &[&str]| parts.iter().any(|part| lower.contains(part));
    if says(&[
        "not logged in",
        "not signed in",
        "signed out",
        "/login",
        "claude auth login",
        "claude.ai sign-in",
        "unauthenticated",
        "not authenticated",
        "organization uuid",
    ]) {
        CloudError::NotSignedIn
    } else if says(&[
        "unknown option",
        "unsupported control request",
        "unknown control request",
    ]) {
        CloudError::Unsupported
    } else {
        let text = one_line(text, MAX_ERROR);
        CloudError::Failed(if text.is_empty() {
            "Claude Code could not do this. Try again.".to_string()
        } else {
            text
        })
    }
}

/// Text from outside as one line: no colour codes, no secrets, and nothing that is invisible or
/// turns the reading direction around.
fn one_line(text: &str, max: usize) -> String {
    let text: String = redact_sensitive_text(&strip_ansi(text))
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| {
            !matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}' | '\u{feff}')
        })
        .collect();
    let words: Vec<&str> = text.split_whitespace().collect();
    let line = words.join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let short: String = line.chars().take(max).collect();
    format!("{}…", short.trim_end())
}

/// One `claude` that only answers requests. Starting it takes seconds and an open chat asks every
/// few seconds, so it stays until nobody has asked for a while. It never gets a message, so it
/// starts no turn and uses nothing of the person's plan.
mod helper {
    use super::super::rpc::{write_json_line, JsonLines};
    use super::*;
    use crate::agents::{file_stamp, FileStamp};
    use std::collections::{BTreeSet, HashMap};
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex, PoisonError};
    use tokio::process::ChildStdout;
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;
    use tokio::time::Instant;

    pub(super) const ARGS: [&str; 7] = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
    ];
    /// Leaves out the person's MCP servers, hooks, plugins and instructions, but not the sign-in, as
    /// `--bare` would. A program that does not answer with it is started without it.
    pub(super) const SAFE: &str = "--safe-mode";
    /// Starting takes a second or two, but a virus scanner or a busy computer can make it far
    /// longer.
    const START_LIMIT: Duration = Duration::from_secs(120);
    const REQUEST_LIMIT: Duration = Duration::from_secs(45);
    /// Longer than the minute after which a visible list is asked for again: a new start every minute
    /// would cost far more than one that waits.
    const IDLE_TIME: Duration = Duration::from_secs(120);
    /// Claude Code ends by itself when its input ends.
    const CLOSE_GRACE: Duration = Duration::from_secs(5);
    /// One that is just being started, or is stuck, does not hold up an update for longer.
    const END_LIMIT: Duration = Duration::from_secs(10);

    pub(super) struct Ask {
        pub(super) request: Value,
        pub(super) answer: oneshot::Sender<Result<Value, Trouble>>,
    }

    #[derive(Debug)]
    pub(super) enum Trouble {
        Refused(CloudError),
        /// The program ended before it answered.
        Ended(CloudError),
    }

    pub(super) struct Helper {
        /// The program and the sign-in it was started with: it knows no newer ones.
        stamps: [FileStamp; 2],
        /// Started without [`SAFE`].
        plain: bool,
        pub(super) asks: mpsc::UnboundedSender<Ask>,
        pub(super) task: JoinHandle<()>,
    }

    impl Helper {
        /// `limit` is for one request.
        pub(super) fn open(program: &Path, plain: bool, idle: Duration, limit: Duration) -> Self {
            let (asks, asked) = mpsc::unbounded_channel();
            Self {
                stamps: stamps(program),
                plain,
                asks,
                task: tokio::spawn(serve(program.to_path_buf(), plain, asked, idle, limit)),
            }
        }
    }

    static HELPERS: LazyLock<Mutex<HashMap<PathBuf, Helper>>> = LazyLock::new(Mutex::default);

    /// Sends one request and returns the `response` of a good answer.
    pub(super) async fn ask(program: &Path, request: &Value) -> Result<Value, CloudError> {
        let (mut why, mut plain, mut ends) = (None, false, 0);
        // A second time with a new program when the first one has ended meanwhile: these requests
        // only read.
        while ends < 2 {
            let (answer, answered) = oneshot::channel();
            let request = request.clone();
            let (asks, is_plain) = current(program, plain);
            // When this fails, the answer is dropped with it.
            let _ = asks.send(Ask { request, answer });
            match answered.await {
                Ok(Ok(response)) => return Ok(response),
                Ok(Err(Trouble::Refused(CloudError::Unsupported))) if !is_plain => plain = true,
                Ok(Err(Trouble::Refused(error))) => return Err(error),
                Ok(Err(Trouble::Ended(error))) => (why, ends) = (Some(error), ends + 1),
                Err(_) => ends += 1,
            }
        }
        Err(why.unwrap_or_else(|| {
            CloudError::Failed("Claude Code cannot be reached. Try again.".to_string())
        }))
    }

    /// The running helper, or a new one, and whether it is a plain one. `plain`: no other will do.
    fn current(program: &Path, plain: bool) -> (mpsc::UnboundedSender<Ask>, bool) {
        let mut helpers = HELPERS.lock().unwrap_or_else(PoisonError::into_inner);
        let known = helpers.get(program);
        let known = known.filter(|helper| helper.stamps == stamps(program));
        // Once it had to be plain, it is so until there is another version.
        let plain = plain || known.is_some_and(|helper| helper.plain);
        let running = known.filter(|helper| !helper.asks.is_closed() && helper.plain == plain);
        if let Some(helper) = running {
            return (helper.asks.clone(), plain);
        }
        let helper = Helper::open(program, plain, IDLE_TIME, REQUEST_LIMIT);
        let asks = helper.asks.clone();
        // An old one ends once nobody can ask it any more.
        helpers.insert(program.to_path_buf(), helper);
        (asks, plain)
    }

    /// See [`super::restart`].
    pub(super) async fn end(program: &Path) {
        let helper = {
            let mut helpers = HELPERS.lock().unwrap_or_else(PoisonError::into_inner);
            helpers.remove(program)
        };
        if let Some(Helper { asks, mut task, .. }) = helper {
            drop(asks);
            if tokio::time::timeout(END_LIMIT, &mut task).await.is_err() {
                // Its program ends with it.
                task.abort();
                let _ = task.await;
            }
        }
    }

    /// Only the time and length of the file with the sign-in; it is never opened.
    fn stamps(program: &Path) -> [FileStamp; 2] {
        // Tests never look into the real folder.
        let sign_in = (!cfg!(test)).then(|| {
            use crate::auth_detect::{claude_config_dir, AuthEnv};
            let home = crate::sdk_bin::user_home_dir();
            claude_config_dir(&AuthEnv::real(&home)).join(".credentials.json")
        });
        [
            file_stamp(program),
            sign_in.and_then(|file| file_stamp(&file)),
        ]
    }

    /// Answers requests until nobody has asked for the time `idle`. Whoever is dropped without an
    /// answer asks the next helper.
    async fn serve(
        program: PathBuf,
        plain: bool,
        mut asks: mpsc::UnboundedReceiver<Ask>,
        idle: Duration,
        limit: Duration,
    ) {
        let mut link = match Link::start(&program, plain).await {
            Ok(link) => link,
            Err(error) => {
                asks.close();
                while let Some(ask) = asks.recv().await {
                    let _ = ask.answer.send(Err(Trouble::Refused(error.clone())));
                }
                return;
            }
        };
        let mut waiting = HashMap::new();
        let mut number = 0u64;
        let mut used = Instant::now();
        loop {
            let limits = waiting.values().map(|(limit, _)| *limit);
            let until = limits.min().unwrap_or(used + idle);
            tokio::select! {
                ask = asks.recv() => {
                    let Some(Ask { request, answer }) = ask else { break };
                    number += 1;
                    let id = format!("mirk-{number}");
                    link.request(&id, request);
                    waiting.insert(id, (Instant::now() + limit, answer));
                }
                message = link.lines.next() => {
                    let Some(message) = message else {
                        asks.close();
                        let error = link.ended().await;
                        for (_, answer) in waiting.into_values() {
                            let _ = answer.send(Err(Trouble::Ended(error.clone())));
                        }
                        return;
                    };
                    let id = answered_request(&message);
                    let Some((_, answer)) = id.and_then(|id| waiting.remove(id)) else {
                        continue;
                    };
                    used = Instant::now();
                    let read = read_answer(message, link.no_account);
                    let _ = answer.send(read.map_err(Trouble::Refused));
                }
                () = tokio::time::sleep_until(until) => break,
            }
        }
        // Asked for nothing any more, replaced, or stuck. A stuck one is not used again.
        asks.close();
        let now = Instant::now();
        for (limit, answer) in waiting.into_values() {
            if limit <= now {
                let why = "Claude Code did not answer in time. Try again.".to_string();
                let _ = answer.send(Err(Trouble::Refused(CloudError::Failed(why))));
            }
        }
        // Those that still wait for their turn need not wait for the end of this program.
        drop(asks);
        link.close().await;
    }

    struct Link {
        child: AgentChild,
        lines: JsonLines<ChildStdout>,
        input: mpsc::UnboundedSender<Value>,
        /// Claude Code named no sign-in at its start.
        no_account: bool,
        own: Option<OwnProcess>,
    }

    /// The processes of helpers that run now, by the ids that they name themselves: what Mirk has
    /// started can be a script around Claude Code.
    static OWN: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());

    struct OwnProcess(u64);

    impl OwnProcess {
        fn new(id: u64) -> Self {
            OWN.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
            Self(id)
        }
    }

    impl Drop for OwnProcess {
        fn drop(&mut self) {
            OWN.lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.0);
        }
    }

    pub(super) fn is_own_process(id: u64) -> bool {
        OWN.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
    }

    impl Link {
        async fn start(program: &Path, plain: bool) -> Result<Self, CloudError> {
            let safe = (!plain).then_some(SAFE);
            let args: Vec<_> = ARGS.into_iter().chain(safe).collect();
            let mut child = spawn(program, &args).await?;
            let (Some(mut stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
                let why = "Claude Code cannot be reached.".to_string();
                return Err(CloudError::Failed(why));
            };
            // A task of its own, so that a program that does not read holds up nobody.
            let (input, mut to_write) = mpsc::unbounded_channel::<Value>();
            tokio::spawn(async move {
                while let Some(message) = to_write.recv().await {
                    if write_json_line(&mut stdin, &message).await.is_err() {
                        break;
                    }
                }
            });
            let mut link = Self {
                child,
                lines: JsonLines::new(stdout),
                input,
                no_account: false,
                own: None,
            };
            link.request("mirk-0", json!({"subtype": "initialize"}));
            match tokio::time::timeout(START_LIMIT, link.hello()).await {
                Ok(Some(Ok(hello))) => {
                    link.no_account = no_account(&hello["account"]);
                    link.own = hello["pid"].as_u64().map(OwnProcess::new);
                    Ok(link)
                }
                Ok(Some(Err(error))) => {
                    link.close().await;
                    Err(error)
                }
                Ok(None) => Err(link.ended().await),
                Err(_) => {
                    link.child.finish(Duration::ZERO).await;
                    let why = "Claude Code did not start in time. Try again.".to_string();
                    Err(CloudError::Failed(why))
                }
            }
        }

        /// The answer to the first request; `None` when the program has ended.
        async fn hello(&mut self) -> Option<Result<Value, CloudError>> {
            loop {
                let mut message = self.lines.next().await?;
                if message["type"] == "result" {
                    // Written just before the program gives up.
                    let errors = message["errors"].as_array().into_iter().flatten();
                    let said = message["result"].as_str();
                    let mut said = said.into_iter().chain(errors.filter_map(Value::as_str));
                    let said = said.find(|text| !text.trim().is_empty());
                    return Some(Err(failure(said.unwrap_or_default())));
                }
                if answered_request(&message) != Some("mirk-0") {
                    continue;
                }
                let response = &mut message["response"];
                return Some(if response["subtype"] == "success" {
                    Ok(response["response"].take())
                } else {
                    Err(failure(response["error"].as_str().unwrap_or_default()))
                });
            }
        }

        /// Fails only when the program is ending, which its output tells.
        fn request(&self, id: &str, request: Value) {
            let _ = self.input.send(json!({
                "type": "control_request",
                "request_id": id,
                "request": request,
            }));
        }

        async fn close(self) {
            let Self {
                child,
                mut lines,
                input,
                ..
            } = self;
            drop(input);
            // It could not end while it waits for somebody to read.
            let rest = tokio::spawn(async move { while lines.next().await.is_some() {} });
            child.finish(CLOSE_GRACE).await;
            rest.abort();
        }

        async fn ended(self) -> CloudError {
            let errors = self.child.errors();
            let status = self.child.finish(CLOSE_GRACE).await;
            super::ended(&errors, status).await
        }
    }

    /// The id of the request that `message` answers.
    fn answered_request(message: &Value) -> Option<&str> {
        let is_answer = message["type"] == "control_response";
        is_answer.then(|| message["response"]["request_id"].as_str())?
    }

    /// `message` is one that [`answered_request`] knows.
    fn read_answer(mut message: Value, no_account: bool) -> Result<Value, CloudError> {
        let response = &mut message["response"];
        if response["subtype"] != "success" {
            let error = response["error"].as_str().unwrap_or_default();
            return Err(or_signed_out(failure(error), no_account));
        }
        let response = response["response"].take();
        let status = match response["status"].as_str() {
            Some("ok") => return Ok(response),
            Some(status) => status,
            None => return Err(CloudError::Unsupported),
        };
        // Claude Code 2.1.337 says {"status": "unavailable", "reason": "not_found", "message": …}.
        let reason = response["reason"].as_str().filter(|word| !word.is_empty());
        let word = match reason.unwrap_or(status) {
            "not_found" => return Err(CloudError::Gone),
            "not_signed_in" | "sign_in_expired" => return Err(CloudError::NotSignedIn),
            "temporarily_unavailable" => {
                let why = "Claude cannot be reached right now. Try again in a moment.".to_string();
                return Err(CloudError::Failed(why));
            }
            word => word,
        };
        let error = match failure(word) {
            // Only a word for programs: a sentence next to it is better.
            CloudError::Failed(word) => ["error", "message", "detail"]
                .iter()
                .filter_map(|field| response[*field].as_str())
                .find(|text| !text.trim().is_empty())
                .map_or_else(
                    || CloudError::Failed(format!("Claude Code answered \"{word}\". Try again.")),
                    failure,
                ),
            error => error,
        };
        Err(or_signed_out(error, no_account))
    }

    /// Not every version says in clear words that the sign-in is missing.
    fn or_signed_out(error: CloudError, no_account: bool) -> CloudError {
        match error {
            CloudError::Failed(_) if no_account => CloudError::NotSignedIn,
            error => error,
        }
    }

    /// The answer names no sign-in at all. An older version says nothing about the account.
    fn no_account(account: &Value) -> bool {
        let missing = |field: &&str| matches!(account[*field].as_str(), None | Some("" | "none"));
        account.is_object() && ["tokenSource", "apiKeySource", "email"].iter().all(missing)
    }
}

/// Whether `id` is the process of a helper that lists the remote sessions now.
pub(super) fn is_own_process(id: u64) -> bool {
    helper::is_own_process(id)
}

/// Call this after a sign-in or a sign-out, and before an update of `program`: the helper ends now,
/// and the next request starts a new one.
pub async fn restart(program: &Path) {
    helper::end(program).await;
}

#[cfg(test)]
mod tests {
    use super::super::fake_agent::FakeAgent;
    use super::*;
    use tokio::sync::oneshot;

    /// The start of every conversation.
    fn hello() -> [Value; 2] {
        [
            json!({"expect": {"type": "control_request", "request": {"subtype": "initialize"}}}),
            answer(json!({"account": {"email": "a@example.com", "tokenSource": "claude.ai"}})),
        ]
    }

    fn answer(response: Value) -> Value {
        json!({"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "$last/request_id", "response": response}}})
    }

    fn refusal(error: &str) -> Value {
        json!({"send": {"type": "control_response", "response": {
            "subtype": "error", "request_id": "$last/request_id", "error": error}}})
    }

    fn list_request() -> Value {
        json!({"expect": {"request": {"subtype": "list_cloud_sessions"}}})
    }

    /// One request after the start, and what comes then.
    fn after_hello(steps: impl IntoIterator<Item = Value>) -> FakeAgent {
        let steps: Vec<Value> = hello().into_iter().chain(steps).collect();
        FakeAgent::new(&steps)
    }

    /// As Claude Code 2.1.355 writes it.
    fn row(id: &str, time: &str, more: Value) -> Value {
        let mut row = json!({
            "id": id, "title": "Fix the login", "updated_at": time, "last_event_at": time,
            "created_at": "2026-12-01T00:00:00Z", "status": "idle", "lifecycle_status": "active",
            "worker_status": "idle", "connection_status": "disconnected",
            "environment_kind": "anthropic_cloud", "pinned": false, "tags": ["config"],
            "origin": "ios", "model": "claude-opus-5-6",
        });
        for (name, value) in more.as_object().unwrap() {
            row[name] = value.clone();
        }
        row
    }

    fn said(role: &str, uuid: &str, parent: &str, second: u32, content: Value) -> Value {
        json!({
            "type": role, "uuid": uuid, "parentUuid": parent, "isSidechain": false,
            "timestamp": format!("2026-12-10T09:28:{second:02}.922Z"), "sessionId": "s",
            "message": {"id": format!("msg_{uuid}"), "role": role, "content": content},
            "dataFlowOn": true,
        })
    }

    #[tokio::test]
    async fn the_helper_is_no_running_session() {
        let [asked, mut hello] = hello();
        hello["send"]["response"]["response"]["pid"] = json!(4_242_001);
        let empty = json!({"status": "ok", "truncated": false, "sessions": []});
        let fake = FakeAgent::new(&[asked, hello, list_request(), answer(empty)]);
        let program = fake.program();
        assert_eq!(list(&program, false).await, Ok(Vec::new()));
        let entry = |pid: u32, id: char| {
            let id = format!("{id}0000000-0000-4000-8000-000000000000");
            json!({"pid": pid, "kind": "interactive", "cwd": "/a", "sessionId": id, "status": "idle"})
        };
        let both = json!([entry(4_242_001, 'a'), entry(4_242_002, 'b')]).to_string();
        let lister = FakeAgent::new(&[json!({"raw": both}), json!({"exit": 0})]);
        let running = crate::agents::claude::live_sessions(Some(lister.program())).await;
        let running: Vec<_> = running.unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(running, ["b0000000-0000-4000-8000-000000000000"]);
        restart(&program).await;
        assert!(
            !is_own_process(4_242_001),
            "the number can be another program's now"
        );
    }

    #[tokio::test]
    async fn the_list_is_read_in_pages_by_one_helper() {
        let bridge = json!({
            "environment_kind": "bridge", "connection_status": "connected",
            "worker_status": "running", "status": "running", "branch": "main",
            "current_branch": "fix/login", "repository": {"owner": "me", "name": "app"},
            "summary": {"status_category": "x", "status_detail": "Runs\n the \u{202e}tests"},
        });
        let first = [
            row("session_01A", "2026-12-23T14:55:44.341753Z", bridge),
            row("session_01B", "2026-12-22T06:49:03Z", json!({})),
        ];
        let second = [
            row("session_01B", "2026-12-22T06:49:03Z", json!({})),
            row(
                "cse_01C",
                "2026-12-20T06:49:03Z",
                json!({"status": "archived"}),
            ),
        ];
        let next_page = json!({"subtype": "list_cloud_sessions", "cursor": "next"});
        let fake = after_hello([
            list_request(),
            answer(
                json!({"status": "ok", "truncated": true, "next_cursor": "next", "sessions": first}),
            ),
            json!({"expect": {"request": next_page}}),
            answer(json!({"status": "ok", "truncated": false, "sessions": second})),
            list_request(),
            answer(json!({"status": "ok", "truncated": false, "sessions": []})),
        ]);
        let sessions = list(&fake.program(), false).await.unwrap();
        let plain = CloudSession {
            id: "01B".into(),
            title: "Fix the login".into(),
            place: Place::Cloud,
            state: CloudState::Idle,
            online: true,
            repository: None,
            branch: None,
            detail: None,
            last_event_at: "2026-12-22T06:49:03+00:00".into(),
            updated_at: Some("2026-12-22T06:49:03+00:00".into()),
        };
        let expected = [
            CloudSession {
                id: "01A".into(),
                place: Place::Computer,
                state: CloudState::Working,
                repository: Some("me/app".into()),
                branch: Some("fix/login".into()),
                detail: Some("Runs the tests".into()),
                last_event_at: "2026-12-23T14:55:44.341753+00:00".into(),
                updated_at: Some("2026-12-23T14:55:44.341753+00:00".into()),
                ..plain.clone()
            },
            plain.clone(),
            CloudSession {
                id: "01C".into(),
                state: CloudState::Archived,
                last_event_at: "2026-12-20T06:49:03+00:00".into(),
                updated_at: Some("2026-12-20T06:49:03+00:00".into()),
                ..plain
            },
        ];
        assert_eq!(sessions, expected);
        assert_eq!(list(&fake.program(), false).await, Ok(Vec::new()));
        assert_eq!(fake.off_script(), Vec::<String>::new());
        let starts = fake.starts();
        assert_eq!(starts.len(), 1, "one helper for everything");
        assert_eq!(
            starts[0].args,
            [&helper::ARGS[..], &[helper::SAFE]].concat()
        );
        assert_eq!(starts[0].api_keys, Vec::<String>::new());

        // As before an update of the program and after a sign-in.
        crate::agents::restart(AgentKind::Claude, &fake.program()).await;
        assert_eq!(fake.hung_up(), 1, "it is gone before the restart returns");
    }

    #[tokio::test]
    async fn an_empty_page_is_not_the_end() {
        let more = |next: &str, field: &str| {
            let mut page = json!({"status": "ok", "truncated": true, "next_cursor": next});
            page[field] = json!([]);
            answer(page)
        };
        let person = json!({"subtype": "list_cloud_sessions", "user_initiated": true});
        let last = json!({"subtype": "list_cloud_sessions", "user_initiated": true, "cursor": "n"});
        let found = [row("session_01A", "2026-12-22T06:49:03Z", json!({}))];
        let answered = said(
            "assistant",
            "b",
            "a",
            1,
            json!([{"type": "text", "text": "Yes"}]),
        );
        let transcript =
            json!({"expect": {"request": {"subtype": "get_cloud_session_transcript"}}});
        let fake = after_hello([
            json!({"expect": {"request": person}}),
            more("n", "sessions"),
            json!({"expect": {"request": last}}),
            answer(json!({"status": "ok", "truncated": false, "sessions": found})),
            transcript.clone(),
            more("n", "entries"),
            transcript,
            answer(json!({"status": "ok", "entries": [answered]})),
        ]);
        assert_eq!(list(&fake.program(), true).await.unwrap().len(), 1);
        assert_eq!(messages(&fake.program(), "01A").await.unwrap().len(), 1);
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_list_without_an_end_is_given_up() {
        let mut steps = Vec::new();
        for page in 0..LIST_PAGES {
            let id = format!("session_{page}");
            let sessions = [row(&id, "2026-12-22T06:49:03Z", json!({}))];
            let next = format!("page {page}");
            steps.push(list_request());
            steps.push(answer(
                json!({"status": "ok", "truncated": true, "next_cursor": next, "sessions": sessions}),
            ));
        }
        steps.push(json!({"expect": {"never": "asked"}}));
        let fake = after_hello(steps);
        assert_eq!(
            list(&fake.program(), false).await.unwrap().len(),
            LIST_PAGES
        );
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }

    #[test]
    fn unknown_words_and_wrong_rows_do_no_harm() {
        let time = "2026-12-22T06:49:03Z";
        let strange = json!({
            "status": "dreaming", "worker_status": "WORKER_STATUS_UNSPECIFIED",
            "lifecycle_status": 7, "environment_kind": "moon", "connection_status": ["?"],
            "title": null, "repository": "me/app", "branch": {}, "summary": "none",
        });
        let strange = session(&row("session_01A", time, strange)).unwrap();
        assert_eq!(strange.title, "Untitled session");
        assert_eq!(strange.state, CloudState::Idle);
        assert_eq!((strange.place, strange.online), (Place::Cloud, true));
        assert_eq!((strange.repository, strange.branch), (None, None));

        let state = |more: Value| session(&row("session_01A", time, more)).unwrap().state;
        let asks = json!({"needs_action": "Allow the push?", "status_detail": "Waiting"});
        for (more, expected) in [
            (
                json!({"worker_status": "requires_action"}),
                CloudState::NeedsYou,
            ),
            (json!({"summary": asks}), CloudState::NeedsYou),
            (
                json!({"summary": asks, "worker_status": "running"}),
                CloudState::Working,
            ),
            (
                json!({"summary": {"needs_action": false}}),
                CloudState::Idle,
            ),
            (
                json!({"status": "running", "worker_status": null}),
                CloudState::Working,
            ),
            (
                json!({"status": "archived", "worker_status": "running"}),
                CloudState::Archived,
            ),
            (
                json!({"lifecycle_status": "archived"}),
                CloudState::Archived,
            ),
        ] {
            assert_eq!(state(more.clone()), expected, "{more}");
        }
        let waiting = session(&row("session_01A", time, json!({"summary": asks}))).unwrap();
        assert_eq!(waiting.detail.as_deref(), Some("Allow the push?"));
        let secret = json!({"title": "token ghp_abcdefghijklmnopqrstuvwxyz0123456789"});
        let secret = session(&row("session_01A", time, secret)).unwrap();
        assert!(!secret.title.contains("abcdefghij"), "{}", secret.title);

        for wrong in [
            json!(null),
            json!("session_01A"),
            json!([1]),
            json!({}),
            json!({"id": "session_01A"}),
            row("session_01A/../x", time, json!({})),
            row("01A", time, json!({})),
            row(
                "session_01A",
                "yesterday",
                json!({"created_at": 5, "updated_at": ""}),
            ),
        ] {
            assert_eq!(session(&wrong), None, "{wrong}");
        }
    }

    #[test]
    fn only_ids_are_ids() {
        assert_eq!(bare_id("session_01HJKLmn"), Some("01HJKLmn"));
        assert_eq!(bare_id("cse_01HJKLmn"), Some("01HJKLmn"));
        let long = format!("session_{}", "a".repeat(65));
        for wrong in [
            "",
            "session_",
            "cse_",
            "01HJKLmn",
            "session_a b",
            "session_a\n",
            "session_../a",
            "session_\u{e9}",
            "session_session_a",
            "--resume",
            " session_a",
            &long,
        ] {
            assert_eq!(bare_id(wrong), None, "{wrong}");
        }
        assert_eq!(address("01A"), "https://claude.ai/code/session_01A");
    }

    #[tokio::test]
    async fn a_wrong_id_reaches_no_program() {
        let fake = FakeAgent::new(&[]);
        for wrong in ["", "--resume", "a b", "session_"] {
            let read = messages(&fake.program(), wrong).await;
            assert_eq!(read.unwrap_err(), CloudError::Gone, "{wrong}");
            let sent = send(&fake.program(), wrong, "Hi").await;
            assert_eq!(sent, Err(CloudError::Gone), "{wrong}");
        }
        assert!(fake.starts().is_empty());
    }

    /// As Claude Code 2.1.337 writes it.
    fn unavailable(reason: &str, message: &str) -> Value {
        answer(json!({"status": "unavailable", "reason": reason, "message": message}))
    }

    #[tokio::test]
    async fn refusals_are_told_apart() {
        let failed = |why: &str| CloudError::Failed(why.into());
        let unknown = "Unsupported control request subtype: list_cloud_sessions";
        for (step, expected) in [
            (refusal(unknown), CloudError::Unsupported),
            (refusal("Something broke"), failed("Something broke")),
            (answer(json!({})), CloudError::Unsupported),
            (answer(json!("ok")), CloudError::Unsupported),
            (answer(json!({"status": "ok"})), CloudError::Unsupported),
            (
                answer(json!({"status": "ok", "sessions": [{"new": "form"}]})),
                CloudError::Unsupported,
            ),
            (
                answer(json!({"status": "signed_out"})),
                CloudError::NotSignedIn,
            ),
            (
                answer(json!({"status": "refused", "message": "Not for your plan."})),
                failed("Not for your plan."),
            ),
            (
                answer(json!({"status": "failed"})),
                failed("Claude Code answered \"failed\". Try again."),
            ),
            (
                answer(json!({"status": "temporarily_unavailable"})),
                failed("Claude cannot be reached right now. Try again in a moment."),
            ),
            (
                unavailable("sign_in_expired", "Your sign-in was not accepted."),
                CloudError::NotSignedIn,
            ),
            (
                unavailable("temporarily_unavailable", "Not right now."),
                failed("Claude cannot be reached right now. Try again in a moment."),
            ),
            (
                unavailable("policy", "Cloud sessions are disabled."),
                failed("Cloud sessions are disabled."),
            ),
        ] {
            let fake = after_hello([list_request(), step.clone()]);
            assert_eq!(list(&fake.program(), false).await, Err(expected), "{step}");
        }
    }

    #[tokio::test]
    async fn a_missing_sign_in_or_program_is_said() {
        // The answer itself does not say it, but the start did.
        let nobody = json!({"account": {"tokenSource": "none", "apiKeySource": "none"}});
        let fake = FakeAgent::new(&[
            hello()[0].clone(),
            answer(nobody),
            list_request(),
            answer(json!({"status": "failed"})),
        ]);
        let signed_out = Err(CloudError::NotSignedIn);
        assert_eq!(list(&fake.program(), false).await, signed_out);

        let fake = FakeAgent::new(&[
            json!({"stderr": "Error: Not logged in \u{b7} Please run /login\n"}),
            json!({"exit": 1}),
        ]);
        assert_eq!(list(&fake.program(), false).await, signed_out);

        let missing = std::env::temp_dir().join("mirk-no-such-claude.exe");
        assert_eq!(list(&missing, false).await, Err(CloudError::NotInstalled));
        let sent = send(&missing, "01A", "Hi").await;
        assert_eq!(sent, Err(CloudError::NotInstalled));
    }

    #[tokio::test]
    async fn a_program_that_does_not_answer_in_safe_mode_is_started_without_it() {
        let empty = [
            list_request(),
            answer(json!({"status": "ok", "sessions": []})),
        ];
        let refused = [
            list_request(),
            refusal("Unsupported control request subtype: list_cloud_sessions"),
        ];
        let unknown = [
            json!({"stderr": "error: unknown option '--safe-mode'\n"}),
            json!({"exit": 1}),
        ];
        let safe = json!({"args": [helper::SAFE]});
        for (safe_steps, is_ended) in [
            ([&hello()[..], &refused].concat(), false),
            (unknown.to_vec(), true),
        ] {
            let mut steps = vec![safe.clone()];
            steps.extend(safe_steps);
            steps.push(json!({"args": ["-p"]}));
            steps.extend([&hello()[..], &empty, &empty].concat());
            let fake = FakeAgent::new(&steps);
            for _ in 0..2 {
                assert_eq!(list(&fake.program(), false).await, Ok(Vec::new()));
            }
            let starts = fake.starts();
            assert_eq!(starts.len(), 2, "it stays without it: {is_ended}");
            assert_eq!(starts[1].args, helper::ARGS);
        }

        // A version that knows no such list is not started again and again.
        let fake = after_hello([&refused[..], &refused].concat());
        for _ in 0..2 {
            let read = list(&fake.program(), false).await;
            assert_eq!(read, Err(CloudError::Unsupported));
        }
        assert_eq!(fake.starts().len(), 2);
    }

    #[tokio::test]
    async fn a_crash_is_survived_once() {
        let crash = |once: bool| {
            let mut steps = vec![json!({"args": ["-p"], "once": once})];
            steps.extend(hello());
            steps.extend([
                list_request(),
                json!({"stderr": "out of memory\n"}),
                json!({"exit": 134}),
            ]);
            steps
        };
        let mut steps = crash(true);
        steps.push(json!({"args": ["-p"]}));
        steps.extend(hello());
        steps.extend([
            list_request(),
            answer(json!({"status": "ok", "sessions": []})),
        ]);
        let fake = FakeAgent::new(&steps);
        assert_eq!(list(&fake.program(), false).await, Ok(Vec::new()));
        assert_eq!(fake.starts().len(), 2);

        let fake = FakeAgent::new(&crash(false));
        let error = CloudError::Failed("out of memory".into());
        assert_eq!(list(&fake.program(), false).await, Err(error));
        assert_eq!(fake.starts().len(), 2, "not again and again");
    }

    #[tokio::test]
    async fn an_unused_helper_ends() {
        let fake = after_hello([
            list_request(),
            answer(json!({"status": "ok", "sessions": []})),
        ]);
        let (short, long) = (Duration::from_millis(100), Duration::from_secs(60));
        let helper = helper::Helper::open(&fake.program(), false, short, long);
        let (answer, answered) = oneshot::channel();
        let request = json!({"subtype": "list_cloud_sessions"});
        assert!(helper.asks.send(helper::Ask { request, answer }).is_ok());
        assert!(answered.await.unwrap().is_ok());
        helper.task.await.unwrap();
        assert!(helper.asks.is_closed());
        assert_eq!(fake.hung_up(), 1);
    }

    #[tokio::test]
    async fn a_helper_that_does_not_answer_is_given_up() {
        let fake = after_hello([list_request()]);
        let (short, long) = (Duration::from_millis(100), Duration::from_secs(60));
        let helper = helper::Helper::open(&fake.program(), false, long, short);
        let (answer, answered) = oneshot::channel();
        let request = json!({"subtype": "list_cloud_sessions"});
        assert!(helper.asks.send(helper::Ask { request, answer }).is_ok());
        let error = answered.await.unwrap().unwrap_err();
        assert!(
            matches!(&error, helper::Trouble::Refused(CloudError::Failed(why)) if why.contains("in time")),
            "{error:?}"
        );
        helper.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_conversation_reads_like_a_local_one() {
        let text = |text: &str| json!([{"type": "text", "text": text}]);
        let tool = json!([{"type": "tool_use", "id": "t", "name": "Bash", "input": {}}]);
        let mut meta = said("user", "m", "a", 1, json!("Injected"));
        meta["isMeta"] = true.into();
        let mut side = said("assistant", "x", "a", 2, text("A helper's words"));
        side["isSidechain"] = true.into();
        let first = json!([
            // Mirk's own mark at the start is no reason to hide a conversation in the cloud.
            said("user", "a", "", 0, json!("[Sent from Mirk]\nFix it")),
            {"type": "attachment", "uuid": "b", "parentUuid": "a", "attachment": {"type": "x"}},
            meta,
            side,
            said("assistant", "c", "b", 3, json!([{"type": "thinking", "thinking": "Hm"}])),
            said("assistant", "d", "c", 4, tool.clone()),
            7,
            {"type": "assistant", "message": {"content": "no id"}},
        ]);
        let result = json!([{"type": "tool_result", "content": "a lot", "tool_use_id": "t"}]);
        let second = json!([
            said("assistant", "d", "c", 4, tool.clone()),
            said("user", "e", "d", 5, result),
            said("assistant", "f", "e", 6, text("Done. password=hunter2secret")),
            {"type": "system", "uuid": "g", "parentUuid": "f", "subtype": "stop_hook_summary"},
            said("user", "h", "g", 7, json!("Thanks, go on")),
            said("assistant", "i", "h", 8, tool),
        ]);
        let request = |more: Value| {
            let mut request = json!({"subtype": "get_cloud_session_transcript",
                "session_id": "session_01A"});
            for (name, value) in more.as_object().unwrap() {
                request[name] = value.clone();
            }
            json!({"expect": {"request": request}})
        };
        let pages = |first: &Value, second: &Value| {
            after_hello([
                request(json!({})),
                answer(json!({"status": "ok", "entries": first, "next_cursor": "n"})),
                request(json!({"cursor": "n"})),
                answer(json!({"status": "ok", "entries": second})),
            ])
        };
        // Whichever page Claude begins with.
        for fake in [pages(&first, &second), pages(&second, &first)] {
            let turns = messages(&fake.program(), "01A").await.unwrap();
            assert_eq!(fake.off_script(), Vec::<String>::new());
            let seen: Vec<_> = turns
                .iter()
                .map(|t| (t.role.as_str(), t.key.as_deref().unwrap()))
                .collect();
            let expected = [
                ("user", "cc:a"),
                ("assistant", "cc:msg_f"),
                ("user", "cc:h"),
            ];
            assert_eq!(seen, expected);
            assert_eq!(turns[0].content, "[Sent from Mirk]\nFix it");
            assert!(turns[1].content.starts_with("Done."));
            assert!(!turns[1].content.contains("hunter2"));
            assert_eq!(turns[1].tool_actions, ["Bash"]);
            let time = turns[2].timestamp.as_deref();
            assert_eq!(time, Some("2026-12-10T09:28:07.922Z"));
        }
    }

    #[tokio::test]
    async fn a_conversation_can_be_empty_gone_or_of_another_form() {
        for (response, expected) in [
            (json!({"status": "ok", "entries": []}), Ok(0)),
            (json!({"status": "not_found"}), Err(CloudError::Gone)),
            (
                json!({"status": "unavailable", "reason": "not_found",
                    "message": "That cloud session was not found for this sign-in."}),
                Err(CloudError::Gone),
            ),
            (
                json!({"status": "ok", "entries": [{"role": "user", "text": "Hi"}]}),
                Err(CloudError::Unsupported),
            ),
            (json!({"status": "ok"}), Err(CloudError::Unsupported)),
        ] {
            let request = json!({"expect": {"request": {"session_id": "session_01A"}}});
            let fake = after_hello([request, answer(response.clone())]);
            let read = messages(&fake.program(), "cse_01A").await;
            assert_eq!(read.map(|turns| turns.len()), expected, "{response}");
        }
    }

    #[tokio::test]
    async fn a_message_is_handed_over() {
        let sent = json!({"ok": true, "session_id": "session_01A", "url": "https://claude.ai/x"});
        let fake = FakeAgent::new(&[
            json!({"read_text": true}),
            json!({"raw": "A new version is available"}),
            json!({"send": sent}),
            json!({"exit": 0}),
        ]);
        let text = "--help me\nwith \"this\"";
        assert_eq!(send(&fake.program(), "01A", text).await, Ok(()));
        let args = ["-p", "--cloud", "session_01A", "--output-format", "json"];
        assert_eq!(fake.starts()[0].args, args);
        assert_eq!(fake.texts(), [text]);
    }

    #[tokio::test]
    async fn a_message_that_is_not_taken_says_why() {
        let archived = "cloud session session_01A is archived and cannot accept new messages";
        let refused =
            |error: &str| json!({"send": {"ok": false, "session_id": "01A", "error": error}});
        let elsewhere = json!({"send": {"ok": true, "session_id": "session_01B"}});
        let policy = "Cloud sessions are disabled by your organization's policy.";
        for (step, code, expected) in [
            (refused(archived), 1, CloudError::Failed(archived.into())),
            (
                refused("Session not found: session_01A"),
                1,
                CloudError::Gone,
            ),
            (elsewhere, 0, CloudError::Unsupported),
            (
                json!({"stderr": format!("Error: {policy}\n")}),
                1,
                CloudError::Failed(policy.into()),
            ),
            (
                json!({"stderr": "Error: Cloud sessions need a claude.ai sign-in.\n"}),
                1,
                CloudError::NotSignedIn,
            ),
        ] {
            let steps = [
                json!({"read_text": true}),
                step.clone(),
                json!({"exit": code}),
            ];
            let fake = FakeAgent::new(&steps);
            let sent = send(&fake.program(), "01A", "Hi").await;
            assert_eq!(sent, Err(expected), "{step}");
            assert_eq!(fake.starts().len(), 1, "a message is never sent twice");
        }
        let fake = FakeAgent::new(&[json!({"read_text": true}), json!({"exit": 0})]);
        let sent = send(&fake.program(), "01A", "Hi").await;
        assert!(matches!(&sent, Err(CloudError::Failed(why)) if why.contains("may have arrived")));
        assert!(!sent.unwrap_err().was_not_sent());
        let failed = |why: &str| CloudError::Failed(why.into()).was_not_sent();
        assert!(failed(archived) && failed(policy) && failed("Too long (HTTP 413)"));
        assert!(!failed("timeout of 30000ms exceeded") && !failed("HTTP 502"));
    }
}
