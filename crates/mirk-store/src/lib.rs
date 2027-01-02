use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use icu_normalizer::properties::{CanonicalDecompositionBorrowed, Decomposed};
use mirk_core::planning::{plan_states, Marked, PlanMark, PlanState};
use mirk_core::steps::AnswerWork;
use mirk_core::{
    embedded_benchlm_catalog, AgentPlan, ArbiterReport, ChatTurn, ClientOrigin, DispatchOutcome,
    PendingCommand, SessionEvent, SessionMachine, SessionState, TaskCategory, TransitionRecord,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

mod agent_sessions;
mod backup;
mod chat_parts;
mod chat_versions;
mod cloud;
mod file_writes;
mod message_search;
mod pins;
mod project_copies;
mod remote_chats;
mod session_sync;
mod token_use;
mod turn_facts;
mod turn_files;
mod turn_steps;
pub use agent_sessions::{AgentSession, RemoteMark};
pub use chat_parts::{AppSession, ChatPart};
pub use chat_versions::{ChatVersion, Corrected, Correction, FilesThen, NewTitle};
pub use cloud::CloudThread;
pub use file_writes::{ElsewhereChanged, FileWrite, GroundThen, Since, WriteState, WritingStep};
pub use message_search::{FoundChat, FoundInMessages, SearchLimits};
pub use project_copies::{path_below, CopyInList, CopyPlace, CopyState, ProjectCopy};
pub use remote_chats::{NewRemoteChat, RemoteMerge, CLAUDE_REMOTE};
pub use session_sync::{Covered, LinkedSession, OwnTurn};
pub use token_use::{ChatTokens, LastCall, TokenReport, TokenShare, TokenSums, TokenUse};
pub use turn_facts::{JudgeWork, ModelTimes, StillWrong, TurnFacts, WorkReport};
pub use turn_files::TurnChanges;
pub use turn_steps::StepRow;

use backup::Copies;
use chat_parts::ARCHIVED_SQL;

const SQLITE_SCHEMA: &str = include_str!("../migrations/001_init_sqlite.sql");

/// How long a write waits for another process that writes.
const BUSY_LIMIT: Duration = Duration::from_secs(5);
/// The same while the database gets its new form.
const MIGRATION_LIMIT: Duration = Duration::from_secs(60);

/// Highest schema version this build knows about (tracked in `PRAGMA user_version`).
pub const LATEST_SCHEMA_VERSION: i64 = 17;

pub struct SettledTransition {
    pub session: SessionMachine,
    pub record: TransitionRecord,
    pub next: Option<(SessionMachine, TransitionRecord)>,
}

/// Transitions to broadcast only after the chat transcript, task, and session commit.
pub struct ChatStepCommit {
    pub transition: SettledTransition,
    pub verification: Option<(ArbiterReport, SettledTransition)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectedModelRecord {
    pub slug: String,
    pub enabled: bool,
    pub auth_source: String,
}

/// A provider-discovered model as stored in `connected_models` (schema v4 columns).
/// `slug` lives in the router's slug space (the live provider profile slug), unlike the
/// BenchLM-seeded rows which have `provider_id = NULL`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredModelRecord {
    pub slug: String,
    pub provider_id: String,
    pub api_model_id: String,
    pub display_name: String,
    pub context_window: Option<i64>,
    /// `live` / `cli_cache` / `static` / `last_good` (free text, owned by the caller).
    pub source: String,
    /// `cli` / `api` / `both`.
    pub runnable_via: String,
    pub benchlm_match: Option<String>,
    /// The user's on/off choice (preserved across re-discovery).
    pub enabled: bool,
    /// `false` once the provider disconnected or the model vanished from the listing.
    pub available: bool,
    /// Last time a discovery run saw this model (RFC 3339).
    pub discovered_at: String,
}

/// Input for [`MirkStore::upsert_discovered_models`].
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredModelInput {
    pub slug: String,
    pub api_model_id: String,
    pub display_name: String,
    pub context_window: Option<i64>,
    pub source: String,
    pub runnable_via: String,
    pub benchlm_match: Option<String>,
    /// Initial `enabled` value for a row seen for the first time; ignored for existing rows.
    pub default_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectFolderRecord {
    pub folder_name: String,
    pub working_dir: Option<String>,
    pub created_at: String,
    /// The other computer that has the folder, as the person types it after `ssh`.
    #[serde(default)]
    pub computer: Option<String>,
}

/// What [`MirkStore::remove_empty_project_folder`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderRemoval {
    Removed,
    NotFound,
    /// Left alone: this many chats still belong to the project.
    HasChats(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatThreadSummary {
    pub thread_id: String,
    pub folder: String,
    pub working_dir: Option<String>,
    pub title: String,
    pub session_id: String,
    pub source_agent: String,
    pub external_session_id: Option<String>,
    pub resume_cmd: Option<String>,
    pub subagent_count: usize,
    pub handoff_from: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// `"cloud"` for chats of a cloud service, else `"local"`.
    #[serde(default = "local_origin")]
    pub origin: String,
    /// One of its sessions was opened for another device at some time; see
    /// [`MirkStore::mark_remote_sessions`].
    #[serde(default)]
    pub remote: bool,
    /// The other computer on which its tools work; `working_dir` is then a folder there.
    #[serde(default)]
    pub computer: Option<String>,
    /// The chat that this one is a part of; see [`ChatPart`].
    #[serde(default)]
    pub main_id: Option<String>,
    #[serde(default)]
    pub part: Option<ChatPart>,
    /// The person put it away.
    #[serde(default)]
    pub archived: bool,
    /// It works in a copy of its project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyInList>,
    /// Since when the person keeps it at the top of the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<String>,
}

/// A chat that was opened with "New chat" and never used.
const EMPTY_CHAT_SQL: &str = "chat_threads.source_agent = 'mirk'
    AND chat_threads.title IN ('New chat', 'Yeni Sohbet')
    AND chat_threads.external_session_id IS NULL
    AND NOT EXISTS(SELECT 1 FROM chat_messages m WHERE m.thread_id = chat_threads.thread_id)
    AND NOT EXISTS(SELECT 1 FROM thread_tasks k WHERE k.thread_id = chat_threads.thread_id)
    AND NOT EXISTS(SELECT 1 FROM pending_queue q WHERE q.session_id = chat_threads.session_id)
    AND NOT EXISTS(SELECT 1 FROM linked_external_sessions l
                    WHERE l.thread_id = chat_threads.thread_id)";

/// The columns that [`read_thread`] reads, of `chat_threads`.
fn thread_columns() -> String {
    format!(
        "thread_id, folder, working_dir, title, session_id, source_agent, external_session_id,
         resume_cmd, subagent_count, handoff_from, created_at, updated_at,
         {REMOTE_THREAD_SQL}, computer,
         (SELECT p.main_id FROM chat_parts p WHERE p.thread_id = chat_threads.thread_id),
         (SELECT p.part FROM chat_parts p WHERE p.thread_id = chat_threads.thread_id),
         {ARCHIVED_SQL}, {}, {}",
        project_copies::IN_LIST_SQL,
        pins::PINNED_SQL
    )
}

fn read_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatThreadSummary> {
    let part: Option<String> = row.get(15)?;
    let copy: Option<String> = row.get(17)?;
    let copy = copy.map(|copy| serde_json::from_str(&copy));
    Ok(with_origin(ChatThreadSummary {
        thread_id: row.get(0)?,
        folder: row.get(1)?,
        working_dir: row.get(2)?,
        title: row.get(3)?,
        session_id: row.get(4)?,
        source_agent: row.get(5)?,
        external_session_id: row.get(6)?,
        resume_cmd: row.get(7)?,
        subagent_count: row.get::<_, i64>(8)?.max(0) as usize,
        handoff_from: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        origin: String::new(),
        remote: row.get(12)?,
        computer: row.get(13)?,
        main_id: row.get(14)?,
        part: part.as_deref().map(ChatPart::of),
        archived: row.get(16)?,
        copy: copy.transpose().map_err(|e| json_column_error(17, e))?,
        pinned_at: row.get(18)?,
    }))
}

fn read_folder(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectFolderRecord> {
    Ok(ProjectFolderRecord {
        folder_name: row.get(0)?,
        working_dir: row.get(1)?,
        created_at: row.get(2)?,
        computer: row.get(3)?,
    })
}

fn local_origin() -> String {
    "local".to_string()
}

/// SQL condition matching cloud chats; keep in step with [`thread_origin`].
const CLOUD_THREAD_SQL: &str = r"(source_agent IN ('codex_cloud', 'jules_cloud', 'antigravity_cloud', 'claude_cloud', 'claude_remote')
    OR COALESCE(external_session_id, '') LIKE 'codex-cloud-%'
    OR COALESCE(external_session_id, '') LIKE 'conv\_%' ESCAPE '\')";

/// SQL condition matching the chats that [`MirkStore::mark_remote_sessions`] has marked.
const REMOTE_THREAD_SQL: &str = "(thread_id IN
    (SELECT thread_id FROM imported_sources WHERE external_session_id GLOB 'remote:*'))";

/// SQL condition matching all chats but those that are only a copy of another one.
const NO_COPY_SQL: &str = "NOT EXISTS(SELECT 1 FROM chat_parts p
    WHERE p.thread_id = chat_threads.thread_id AND p.part = 'same')";

/// `"cloud"` for chats that live in a cloud service, else `"local"`.
pub fn thread_origin(source_agent: &str, external_session_id: Option<&str>) -> &'static str {
    let ext = external_session_id.unwrap_or("");
    let own = matches!(
        source_agent,
        "codex_cloud" | "jules_cloud" | "antigravity_cloud" | "claude_cloud" | CLAUDE_REMOTE
    );
    if own || ext.starts_with("codex-cloud-") || ext.starts_with("conv_") {
        "cloud"
    } else {
        "local"
    }
}

/// Fills [`ChatThreadSummary::origin`] from the stored source.
fn with_origin(mut t: ChatThreadSummary) -> ChatThreadSummary {
    t.origin = thread_origin(&t.source_agent, t.external_session_id.as_deref()).to_string();
    t
}

/// One page of the thread list (newest `updated_at` first).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadPage {
    pub threads: Vec<ChatThreadSummary>,
    /// Number of threads matching the filter (independent of paging).
    pub total: usize,
    /// Pass back as the cursor to fetch the next page; `None` on the last page.
    pub next_cursor: Option<ThreadCursor>,
    /// Cloud chats matching the search, whatever the origin filter (for the sidebar tabs).
    #[serde(default)]
    pub cloud_total: usize,
    /// The same for cloud chats together with those that were opened for another device.
    #[serde(default)]
    pub remote_total: usize,
    /// Chats matching the search and the origin that are put away.
    #[serde(default)]
    pub archived_total: usize,
}

/// Which chats [`MirkStore::list_chats`] lists.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadFilter<'a> {
    /// Words that are all in the title, the folder, the tool or the names of its parts.
    pub query: Option<&'a str>,
    /// `"cloud"` or `"local"` chats, `None`: all. `"remote"` are the cloud chats and those marked as
    /// remote, which are local ones too.
    pub origin: Option<&'a str>,
    /// Only those that are put away, or only the others.
    pub archived: Option<bool>,
    /// Only those of this project.
    pub folder: Option<&'a str>,
    /// Only those that the person keeps at the top.
    pub pinned: bool,
}

/// The chats of a project that the list shows as rows of their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderChats {
    pub count: usize,
    /// When something last happened in one of them.
    pub updated_at: String,
}

/// Keyset cursor for [`MirkStore::list_threads_page`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadCursor {
    pub updated_at: String,
    pub thread_id: String,
}

/// A message to import into a thread.
#[derive(Debug, Clone)]
pub struct ImportedMessageInput {
    pub message_id: String,
    /// Stable per-source key (e.g. a transcript line uuid); the dedupe identity of the message.
    pub key: String,
    pub role: String,
    pub content: String,
    pub model_name: Option<String>,
    /// RFC 3339; `None` when the source had no (parsable) timestamp.
    pub created_at: Option<String>,
}

/// The time from the first to the last message that was read of a source.
struct Span<'a> {
    oldest: &'a str,
    newest: &'a str,
}

impl<'a> Span<'a> {
    fn of(messages: &'a [ImportedMessageInput]) -> Option<Self> {
        let times = || messages.iter().filter_map(|m| m.created_at.as_deref());
        Some(Self {
            oldest: times().min()?,
            newest: times().max()?,
        })
    }

    /// Whether the source had this message and took it back. `key`: one that was not read again.
    fn has_lost(&self, key: &str, at: &str) -> bool {
        // Only stands for an answer until that is there.
        if key.to_ascii_lowercase().ends_with(":tools") {
            return at >= self.oldest;
        }
        // The keys of the others can change without the message.
        Self::names_a_row(key) && at > self.oldest && at < self.newest
    }

    fn names_a_row(key: &str) -> bool {
        key.starts_with("cc:") || key.starts_with("gm:")
    }
}

/// By this the same message of two versions is found: Mirk has left out the marks around the pictures
/// of Codex since 0.8.3.
fn said_in(text: &str) -> String {
    let words = chat_parts::bare(text);
    match words.is_empty() {
        true => "[Image]".into(),
        false => words,
    }
}

fn time_in(at: &str) -> Option<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(at).ok()?;
    Some(time.with_timezone(&Utc))
}

/// A message that an older build imported without a key.
struct OldMessage {
    id: String,
    seq: i64,
    role: String,
    content: String,
    at: Option<DateTime<Utc>>,
}

/// See [`MirkStore::older_form_in`].
#[derive(Default)]
struct OlderForm {
    /// They have another form now, which is there or comes with this import.
    gone: Vec<OldMessage>,
    copied: Vec<Copied>,
}

/// An old message that came once more.
struct Copied {
    old: String,
    copy: String,
    key: String,
    content: String,
}

impl OlderForm {
    fn is_empty(&self) -> bool {
        self.gone.is_empty() && self.copied.is_empty()
    }
}

/// A transcript of a tool that keeps every message, so all that was said between the first and the
/// last one is in there.
struct WholeSource<'a> {
    first: DateTime<Utc>,
    newest: DateTime<Utc>,
    last: &'a ImportedMessageInput,
}

impl<'a> WholeSource<'a> {
    fn of(input: &'a ImportedThreadInput) -> Option<Self> {
        let named = input.messages.iter();
        let named = named.filter(|m| Span::names_a_row(&m.key));
        let timed = named.filter_map(|m| Some((time_in(m.created_at.as_deref()?)?, m)));
        let timed: Vec<_> = timed.collect();
        let (newest, last) = *timed.iter().max_by_key(|(at, _)| *at)?;
        Some(Self {
            first: timed.iter().map(|(at, _)| *at).min()?,
            newest,
            last,
        })
    }

    /// For each of the old messages, in their order, whether it is in there.
    fn has(&self, old: &[OldMessage]) -> Vec<bool> {
        // The parts of the last answer had a message and a time each.
        let framed = |text: &str| format!("\n\n{}\n\n", text.trim());
        let answer = framed(&self.last.content);
        let mut is_same_answer = true;
        let is_in_there = |m: &OldMessage| {
            let Some(at) = m.at.filter(|at| *at >= self.first) else {
                return false;
            };
            if at <= self.newest {
                return true;
            }
            is_same_answer &= m.role == self.last.role;
            let is_part = || {
                at - self.newest < chrono::Duration::minutes(10)
                    && answer.contains(&framed(&m.content))
            };
            is_same_answer && (m.content.starts_with(TOOLS_RUN) || is_part())
        };
        old.iter().map(is_in_there).collect()
    }
}

/// Whether nothing is lost when `input` takes the place of all these messages.
fn has_them_all(input: &ImportedThreadInput, old: &[OldMessage]) -> bool {
    if let Some(whole) = WholeSource::of(input) {
        return whole.has(old).into_iter().all(|is_there| is_there);
    }
    let mut prompts: HashMap<String, usize> = HashMap::new();
    let mut answers = String::new();
    for m in &input.messages {
        if m.role == "user" {
            *prompts.entry(said_in(&m.content)).or_default() += 1;
        } else {
            answers.push_str(&m.content);
            answers.push('\n');
        }
    }
    // Each answer behind the one before it: the same words can be there more than once.
    let mut answers = answers.as_str();
    let mut has_answer = |text: &str| match answers.split_once(text) {
        Some((_, rest)) => {
            answers = rest;
            true
        }
        None => false,
    };
    old.iter().all(|m| match m.role.as_str() {
        "user" => match prompts.get_mut(&said_in(&m.content)) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        },
        _ => m.content.starts_with(TOOLS_RUN) || has_answer(m.content.trim()),
    })
}

/// A whole imported conversation, applied atomically by [`MirkStore::upsert_imported_session`].
#[derive(Debug, Clone)]
pub struct ImportedThreadInput {
    /// Thread id used when no thread exists yet for `external_session_id`.
    pub thread_id: String,
    pub folder: String,
    pub working_dir: Option<String>,
    pub title: String,
    pub source_agent: String,
    pub external_session_id: String,
    pub resume_cmd: Option<String>,
    pub subagent_count: usize,
    pub selection_reason: String,
    pub default_model_name: String,
    pub messages: Vec<ImportedMessageInput>,
    pub touched_files: Vec<String>,
    /// Explicit user import (file upload): ignore tombstones and Mirk-link checks of tombstones.
    pub force: bool,
    /// The other computer that has the session.
    pub computer: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportOutcome {
    /// Thread holding the session after the call (`None` when the import was skipped).
    pub thread_id: Option<String>,
    pub created: bool,
    pub appended: usize,
    pub updated: usize,
    /// `deleted` (tombstoned), `linked` (the session belongs to a Mirk thread).
    pub skipped_reason: Option<String>,
    /// Digest of the source as it is stored now, for [`MirkStore::unchanged_import`].
    #[serde(skip)]
    pub mark: Option<u64>,
}

impl ImportedThreadInput {
    /// Digest of all the source supplies. Message ids are random, so they are left out.
    fn source_digest(&self) -> u64 {
        let mut h = DefaultHasher::new();
        (
            &self.folder,
            &self.working_dir,
            &self.title,
            &self.resume_cmd,
            self.subagent_count,
            &self.touched_files,
        )
            .hash(&mut h);
        for m in &self.messages {
            (&m.key, &m.role, &m.content, &m.created_at).hash(&mut h);
        }
        h.finish()
    }
}

/// Of each tool that also notes the prompts of all sessions in one file: the tool, how the keys of
/// these prompts begin, and those of the messages in its transcripts. The importer uses the prompts
/// for a session whose transcript is gone or cannot be read.
const PROMPT_LISTS: [(&str, &str, &str); 2] = [
    ("claude_code", "h:", "cc:"),
    ("gemini_cli", "gmlog:", "gm:"),
];

/// What stands for tools whose answer is not there.
pub(crate) const TOOLS_RUN: &str = "Tools run: ";

/// If `input` has nothing but such prompts: how the keys of the messages in the transcript begin.
fn transcript_of_prompts(input: &ImportedThreadInput) -> Option<&'static str> {
    let list = PROMPT_LISTS
        .iter()
        .find(|list| input.source_agent == list.0);
    let (_, prompt, message) = list?;
    // The keys of a transcript without names begin like those of Claude's prompts.
    let is_prompt = |m: &ImportedMessageInput| {
        m.key.starts_with(prompt) && (m.role == "user" || *prompt != "h:")
    };
    let is_list = !input.messages.is_empty() && input.messages.iter().all(is_prompt);
    is_list.then_some(*message)
}

/// What this process last stored for an imported session, and how its chat looked then.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ImportMark {
    digest: u64,
    keyed_messages: i64,
    updated_at: String,
}

/// An [`ImportMark`] that outlives the process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportProof {
    mark: ImportMark,
    /// When the chat was last written from its source. No other database has the same time, not even
    /// an older copy of this one, unless the chat is the same there.
    imported_at: String,
}

/// By `(source_agent, external_session_id)`.
type ImportMarks = HashMap<(String, String), ImportMark>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeDiffSnippet {
    pub file_path: String,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffCardData {
    pub from_source: String,
    pub to_model_name: String,
    pub to_effort: String,
    pub raw_tokens: usize,
    pub capsule_tokens: usize,
    pub saved_tokens_pct: f64,
    pub touched_files: Vec<String>,
}

fn default_min_arbiter_gate() -> f64 {
    mirk_core::MIN_ARBITER_SCORE
}

/// What the `state` column holds. Its CHECK only knows the states of schema 1; the snapshot next to
/// it has the exact one, and a session that needs changes is over as well.
fn state_column(state: SessionState) -> &'static str {
    match state {
        SessionState::NeedsChanges => SessionState::Completed.as_str(),
        state => state.as_str(),
    }
}

/// The `selection_reason` of a message that the tool read while it worked on the one before it. It has
/// no answer of its own.
pub const READ_DURING_ANSWER: &str = "Read during the answer";

/// Status of a task whose answer is saved, but whose work was not accepted: it stays open.
pub const NEEDS_CHANGES: &str = "needs_changes";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PipelineStepSummary {
    pub step_index: usize,
    pub title: String,
    pub category: String,
    pub model_slug: String,
    pub model_name: String,
    pub effort: String,
    #[serde(default)]
    pub relay_tokens: usize,
    #[serde(default)]
    pub touched_files: Vec<String>,
    #[serde(default)]
    pub failover_from: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArbiterVerdictData {
    pub judge_model_slug: String,
    pub judge_model_name: String,
    /// `"approved"` | `"advisory"` | `"needs_changes"`
    pub verdict: String,
    pub score: f64,
    #[serde(default = "default_min_arbiter_gate")]
    pub min_required: f64,
    pub summary: String,
    #[serde(default)]
    pub issues: Vec<String>,
    #[serde(default)]
    pub role_reason: String,
    #[serde(default)]
    pub execution_score: Option<f64>,
    #[serde(default)]
    pub routing_score: Option<f64>,
    #[serde(default)]
    pub data_flow_score: Option<f64>,
    #[serde(default)]
    pub refinement_applied: bool,
    /// The rework is part of the session that the tool goes on with.
    #[serde(default)]
    pub refined_in_session: bool,
    #[serde(default)]
    pub pipeline_steps: Vec<PipelineStepSummary>,
    /// Rubric scores from the Judge model (empty for older records and run-checks-only turns).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub criteria: Vec<mirk_core::JudgeCriterion>,
    /// The Judge reviewed the reply but gave no usable score; `score` then holds the run checks
    /// only and must not be shown as the Judge's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub judge_unscored: bool,
    /// `issues` with severity and a suggested fix, when the Judge gave them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<mirk_core::JudgeFinding>,
    /// The Judge's score before Mirk's automatic refinement pass, when one ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_score: Option<f64>,
    /// What Mirk saw of the tests. `None`: there was nothing to test, or the answer is older.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<mirk_core::TestReport>,
    /// Failed tests are all that keeps the task open, so that it may close when they pass.
    #[serde(default)]
    pub only_tests_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub course: Option<AnswerCourse>,
}

/// What came of the check of an answer, when there is more to say than the Judge's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerCourse {
    /// The tests show that a small change works, so nobody else looked at it.
    TestsDecided,
    /// The remarks of the Judge were worked in and the tests pass. It did not look at it again.
    SettledByTests,
    /// The tests still fail after a correction.
    SentBack,
    /// The Judge was asked but did not answer.
    NoAnswer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessageRecord {
    pub message_id: String,
    pub thread_id: String,
    pub seq: u64,
    pub role: String,
    pub content: String,
    pub model_slug: Option<String>,
    pub model_name: Option<String>,
    pub effort: Option<String>,
    pub selection_reason: Option<String>,
    pub saved_tokens_pct: Option<f64>,
    pub code_diff: Option<CodeDiffSnippet>,
    pub handoff: Option<HandoffCardData>,
    #[serde(default)]
    pub arbiter: Option<ArbiterVerdictData>,
    /// The names of the pictures that go with the message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<String>,
    /// What was done for this answer. `None`: Mirk does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<AnswerWork>,
    /// What it has to do with a plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planning: Option<PlanMark>,
    /// What became of the plan. It follows from the messages after it, so it is never saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_state: Option<PlanState>,
    pub needs_approval: bool,
    pub created_at: String,
}

impl ChatMessageRecord {
    /// The message for a tool that only gets text.
    pub fn as_text(&self) -> String {
        let text = match &self.planning {
            // That can be the answer to a question about the plan.
            Some(PlanMark::Proposed { said: Some(said) }) => format!("{said}\n\n{}", self.content),
            _ => self.content.clone(),
        };
        match self.pictures.len() {
            0 => text,
            1 => format!("{text}\n[With a picture, which is not shown here.]"),
            n => format!("{text}\n[With {n} pictures, which are not shown here.]"),
        }
    }
}

/// The end of a chat, for a page that has the rest.
#[derive(Debug, Default)]
pub struct LastMessages {
    pub messages: Vec<ChatMessageRecord>,
    /// How many there are in the chat.
    pub all: usize,
    /// What became of each plan of the chat by now, also of those further up.
    pub plans: BTreeMap<String, PlanState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadTaskItem {
    pub task_id: String,
    pub thread_id: String,
    pub step_index: usize,
    pub title: String,
    pub status: String,
    pub model_name: String,
    pub effort: String,
}

/// Thread-safe ACID SQLite WAL persistence engine for `mirkd`.
#[derive(Clone)]
pub struct MirkStore {
    conn: Arc<Mutex<Connection>>,
    /// Only used while `conn` is locked.
    import_marks: Arc<Mutex<ImportMarks>>,
}

/// After deleting chat history, make sure the removed content does not linger on
/// disk: `secure_delete` zeroes freed pages, the checkpoint flushes and truncates
/// the WAL file (which may still hold old copies of the pages).
///
/// Failure is reported to the caller: a privacy-motivated delete must not claim success when the
/// old pages could not be purged.
fn purge_freed_pages(conn: &Connection) -> Result<()> {
    let busy: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .context("WAL checkpoint after delete failed; deleted content may remain on disk")?;
    if busy != 0 {
        anyhow::bail!(
            "WAL checkpoint could not complete (database busy); deleted content may remain in the WAL file until the next checkpoint"
        );
    }
    Ok(())
}

/// Applies a single schema migration, as a part of the transaction of [`migrate`].
fn apply_migration(tx: &Transaction<'_>, version: i64) -> Result<()> {
    match version {
        1 => {
            tx.execute_batch(SQLITE_SCHEMA)?;
            // Provider-side sessions (e.g. Claude Code session ids) created from Mirk threads,
            // so local-history discovery doesn't import them a second time.
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS linked_external_sessions (
                    external_session_id TEXT PRIMARY KEY,
                    thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
                    created_at TEXT NOT NULL
                 );",
            )?;
            // Pre-existing user DBs created before `working_dir` existed. Only a genuinely
            // missing column is added; any other error is surfaced instead of swallowed.
            if !column_exists(tx, "chat_threads", "working_dir")? {
                tx.execute(
                    "ALTER TABLE chat_threads ADD COLUMN working_dir TEXT NULL",
                    [],
                )?;
            }
            // One-time purge of legacy sample/seed threads from earlier builds.
            tx.execute_batch(
                "DELETE FROM chat_threads WHERE thread_id IN (
                    'th-win-bridge', 'th-devsly-mcp', 'th-cc-webhook', 'th-core-router', 'th-ag-sync-live'
                 );
                 DELETE FROM sessions WHERE session_id IN (
                    'sess-th-win-bridge', 'sess-th-devsly-mcp', 'sess-th-cc-webhook', 'sess-th-core-router', 'sess-th-ag-sync-live'
                 );",
            )?;
            let count: i64 =
                tx.query_row("SELECT COUNT(*) FROM connected_models", [], |r| r.get(0))?;
            if count == 0 {
                let now = Utc::now().to_rfc3339();
                for m in embedded_benchlm_catalog() {
                    tx.execute(
                        "INSERT INTO connected_models (slug, enabled, auth_source, updated_at) VALUES (?1, ?2, ?3, ?4)",
                        params![m.slug, 1, "sdk_or_cli", now],
                    )?;
                }
            }
        }
        2 => {
            // Concurrent writers could historically produce duplicate `(thread_id, seq)`;
            // Freeze the original order before updating any rows in the affected threads.
            tx.execute_batch(
                "WITH ranked AS MATERIALIZED (
                    SELECT rowid AS message_row, ROW_NUMBER() OVER (
                        PARTITION BY thread_id ORDER BY seq, rowid
                    ) AS new_seq
                    FROM chat_messages
                    WHERE thread_id IN (
                        SELECT thread_id FROM chat_messages
                        GROUP BY thread_id HAVING COUNT(*) <> COUNT(DISTINCT seq)
                    )
                 )
                 UPDATE chat_messages SET seq = ranked.new_seq
                 FROM ranked WHERE chat_messages.rowid = ranked.message_row;
                 CREATE UNIQUE INDEX IF NOT EXISTS idx_chat_messages_thread_seq_unique
                    ON chat_messages(thread_id, seq);",
            )?;
        }
        3 => {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_arbiter_audits_session ON arbiter_audits(session_id);",
            )?;
        }
        4 => {
            // Provider-discovered models share `connected_models` with the user's on/off
            // choice. Rows seeded from BenchLM keep provider_id NULL. Each column is added only
            // if missing so a half-applied or hand-patched database still migrates.
            for (col, ddl) in [
                ("provider_id", "provider_id TEXT NULL"),
                ("api_model_id", "api_model_id TEXT NULL"),
                ("display_name", "display_name TEXT NULL"),
                ("context_window", "context_window INTEGER NULL"),
                ("source", "source TEXT NULL"),
                ("runnable_via", "runnable_via TEXT NULL"),
                ("available", "available INTEGER NOT NULL DEFAULT 1"),
                ("discovered_at", "discovered_at TEXT NULL"),
                ("benchlm_match", "benchlm_match TEXT NULL"),
            ] {
                if !column_exists(tx, "connected_models", col)? {
                    tx.execute(
                        &format!("ALTER TABLE connected_models ADD COLUMN {ddl}"),
                        [],
                    )?;
                }
            }
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_connected_models_provider ON connected_models(provider_id);",
            )?;
        }
        5 => {
            // Idempotent chat-history import: a stable per-message key (so re-importing a grown
            // transcript appends only the new turns), a bookkeeping row per imported source
            // session, and tombstones so deleted history does not come back on the next Sync.
            if !column_exists(tx, "chat_messages", "external_message_key")? {
                tx.execute(
                    "ALTER TABLE chat_messages ADD COLUMN external_message_key TEXT NULL",
                    [],
                )?;
            }
            tx.execute_batch(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_chat_messages_ext_key
                    ON chat_messages(thread_id, external_message_key)
                    WHERE external_message_key IS NOT NULL;
                 CREATE TABLE IF NOT EXISTS imported_sources (
                    external_session_id TEXT PRIMARY KEY,
                    thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
                    source_agent TEXT NOT NULL,
                    imported_title TEXT NOT NULL,
                    last_imported_at TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS deleted_external_sessions (
                    external_session_id TEXT PRIMARY KEY,
                    deleted_at TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_chat_threads_updated ON chat_threads(updated_at DESC, thread_id DESC);
                 CREATE INDEX IF NOT EXISTS idx_chat_threads_external ON chat_threads(external_session_id);",
            )?;
        }
        6 => {
            if !column_exists(tx, "chat_threads", "dir_binding")? {
                tx.execute(
                    "ALTER TABLE chat_threads ADD COLUMN dir_binding TEXT
                     CHECK (dir_binding IN ('source', 'folder', 'thread'))",
                    [],
                )?;
            }
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS imported_thread_files (
                    thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
                    file_path TEXT NOT NULL,
                    PRIMARY KEY (thread_id, file_path)
                 );",
            )?;
        }
        7 => {
            if !column_exists(tx, "chat_messages", "arbiter_json")? {
                tx.execute(
                    "ALTER TABLE chat_messages ADD COLUMN arbiter_json TEXT NULL",
                    [],
                )?;
            }
        }
        8 => {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS router_outcomes (
                    model_slug TEXT NOT NULL,
                    category TEXT NOT NULL,
                    success REAL NOT NULL,
                    failure REAL NOT NULL,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (model_slug, category)
                 );",
            )?;
        }
        9 => {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS cloud_threads (
                    thread_id TEXT PRIMARY KEY
                        REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
                    engine TEXT NOT NULL,
                    repo TEXT NULL,
                    reference TEXT NOT NULL,
                    run_id TEXT NULL,
                    task_id TEXT NULL,
                    url TEXT NULL
                 );",
            )?;
        }
        10 => {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS agent_plans (
                    thread_id TEXT PRIMARY KEY
                        REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
                    plan_json TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS computers (
                    host TEXT PRIMARY KEY,
                    added_at TEXT NOT NULL
                 );",
            )?;
            for table in ["chat_threads", "project_folders"] {
                if !column_exists(tx, table, "computer")? {
                    tx.execute_batch(&format!(
                        "ALTER TABLE {table} ADD COLUMN computer TEXT NULL"
                    ))?;
                }
            }
        }
        11 => tx.execute_batch(token_use::TABLE)?,
        12 => {
            tx.execute_batch(chat_parts::TABLES)?;
            chat_parts::tidy(tx)?;
        }
        13 => {
            if !column_exists(tx, "connected_models", "default_on")? {
                // Without this: nobody noted whether the switch was moved by the person.
                tx.execute_batch(
                    "ALTER TABLE connected_models ADD COLUMN default_on INTEGER NULL",
                )?;
            }
            // Still with the time of the list that came with an early version, so nobody ever
            // touched the switch. That list had some of the best models off.
            tx.execute(
                "UPDATE connected_models SET default_on = 0
                 WHERE provider_id IS NOT NULL AND enabled = 0 AND updated_at IN
                    (SELECT updated_at FROM connected_models WHERE provider_id IS NULL)",
                [],
            )?;
        }
        14 => {
            if !column_exists(tx, "chat_messages", "pictures_json")? {
                tx.execute_batch("ALTER TABLE chat_messages ADD COLUMN pictures_json TEXT NULL")?;
            }
        }
        15 => tx.execute_batch(turn_facts::TABLE)?,
        16 => {
            if !column_exists(tx, "chat_messages", "work_json")? {
                tx.execute_batch("ALTER TABLE chat_messages ADD COLUMN work_json TEXT NULL")?;
            }
            tx.execute_batch(turn_steps::TABLE)?;
            tx.execute_batch(turn_files::TABLES)?;
        }
        17 => {
            if !column_exists(tx, "chat_messages", "planning_json")? {
                tx.execute_batch("ALTER TABLE chat_messages ADD COLUMN planning_json TEXT NULL")?;
            }
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS chat_messages_planning ON chat_messages (thread_id, seq)
                  WHERE planning_json IS NOT NULL",
            )?;
            tx.execute_batch(file_writes::TABLE)?;
            tx.execute_batch(&chat_versions::tables())?;
            tx.execute_batch(project_copies::TABLE)?;
            tx.execute_batch(pins::TABLES)?;
        }
        other => anyhow::bail!("unknown schema migration {other}"),
    }
    Ok(tx.pragma_update(None, "user_version", version)?)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for n in names {
        if n? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Brings the database up to [`LATEST_SCHEMA_VERSION`], refusing databases from newer builds.
/// It gets the new form as a whole or not at all, and a copy of the old form stays next to it.
fn migrate(conn: &mut Connection, copies: Option<&Copies<'_>>) -> Result<()> {
    let version_in = |conn: &Connection| {
        let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if current > LATEST_SCHEMA_VERSION {
            let copy = copies.and_then(|copies| copies.newest(LATEST_SCHEMA_VERSION));
            let copy = copy.map(|copy| {
                format!(
                    ", or go back to the copy from before that: {}",
                    copy.display()
                )
            });
            anyhow::bail!(
                "database schema version {current} is newer than this build supports ({LATEST_SCHEMA_VERSION}); upgrade Mirk{}",
                copy.unwrap_or_default()
            );
        }
        Ok(current)
    };
    if version_in(conn)? < LATEST_SCHEMA_VERSION {
        // With a large database it takes a while, and another Mirk may be at it.
        conn.busy_timeout(MIGRATION_LIMIT)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = version_in(&tx)?;
        let is_new = "SELECT NOT EXISTS (SELECT 1 FROM sqlite_master)";
        let copy = match copies {
            Some(copies)
                if current < LATEST_SCHEMA_VERSION
                    && !tx.query_row(is_new, [], |r| r.get::<_, bool>(0))? =>
            {
                Some(copies.start(current).map_err(|e| {
                    anyhow::anyhow!(
                        "Mirk saves a copy of your chats before it changes their database, and that failed, so nothing was changed. Check the free disk space and start Mirk again. ({e:#})"
                    )
                })?)
            }
            _ => None,
        };
        let new_form = || {
            for version in (current + 1)..=LATEST_SCHEMA_VERSION {
                apply_migration(&tx, version)
                    .with_context(|| format!("schema migration to version {version} failed"))?;
            }
            tx.commit().context("the new form could not be stored")
        };
        new_form().inspect_err(|_| copy.iter().for_each(|copy| backup::remove(copy)))?;
        conn.busy_timeout(BUSY_LIMIT)?;
    }
    if let Some(copies) = copies {
        copies.finish(LATEST_SCHEMA_VERSION);
    }
    Ok(())
}

/// Surfaces a corrupt JSON column as a SQL conversion error instead of silently dropping it.
fn json_column_error(idx: usize, err: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(err))
}

/// Serializes a unit-variant enum (e.g. `TaskCategory`, `ClientOrigin`) to its serde string,
/// failing loudly rather than falling back to a wrong default.
fn enum_to_string<T: Serialize>(value: &T) -> Result<String> {
    match serde_json::to_value(value).context("failed to serialize enum value")? {
        serde_json::Value::String(s) => Ok(s),
        other => anyhow::bail!("expected a string-valued enum, got {other}"),
    }
}

/// The text as a search compares it: without upper case, accents and the dots of the Turkish i.
pub fn folded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    fold_into(&mut out, text);
    out
}

/// [`folded`] in place of what is in `out`. Most text is plain, and that goes at once.
fn fold_into(out: &mut String, text: &str) {
    out.clear();
    let mut rest = text;
    loop {
        let plain = rest.bytes().position(|byte| !byte.is_ascii());
        let (ascii, other) = rest.split_at(plain.unwrap_or(rest.len()));
        let at = out.len();
        out.push_str(ascii);
        out[at..].make_ascii_lowercase();
        let mut signs = other.chars();
        let Some(sign) = signs.next() else { return };
        fold_char(sign, |c| out.push(c));
        rest = signs.as_str();
    }
}

/// What one sign becomes: one letter mostly, and nothing for an accent that stands by itself. The page
/// does the same with `foldText`.
fn fold_char(sign: char, mut add: impl FnMut(char)) {
    for c in sign.to_lowercase() {
        take_apart(c, &mut add);
    }
}

fn take_apart(sign: char, add: &mut impl FnMut(char)) {
    const LETTERS: CanonicalDecompositionBorrowed<'static> = CanonicalDecompositionBorrowed::new();
    match LETTERS.decompose(sign) {
        Decomposed::Expansion(letter, accent) => {
            take_apart(letter, add);
            take_apart(accent, add);
        }
        Decomposed::Singleton(other) => take_apart(other, add),
        Decomposed::Default => match sign {
            '\u{300}'..='\u{36f}' => {}
            'ı' => add('i'),
            // The same letter at the end of a Greek word.
            'ς' => add('σ'),
            _ => add(sign),
        },
    }
}

fn add_search_function(conn: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    Ok(conn.create_scalar_function("has_words", 2, flags, |ctx| {
        let text = folded(ctx.get_raw(0).as_str_or_null()?.unwrap_or_default());
        let words = ctx.get_raw(1).as_str_or_null()?.unwrap_or_default();
        Ok(words.split_whitespace().all(|word| text.contains(word)))
    })?)
}

/// The database holds private chat history: keep it readable by the current user only.
#[cfg(unix)]
fn restrict_db_permissions(path: &Path, created_parent: bool) {
    use std::os::unix::fs::PermissionsExt;
    if created_parent {
        if let Some(parent) = path.parent() {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let p = std::path::PathBuf::from(p);
        if p.exists() {
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// Creates the (empty) database file with 0600 permissions up front so there is no window in which
/// it exists with umask-derived (possibly world-readable) permissions. SQLite creates the `-wal`
/// and `-shm` side files with the main file's permissions.
#[cfg(unix)]
fn create_private_db_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if !path.exists() {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to create DB file {:?}", path))
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private_db_file(_path: &Path) -> Result<()> {
    Ok(())
}

/// On Windows the database lives in the user's profile, which is already
/// protected by per-user ACLs.
#[cfg(not(unix))]
fn restrict_db_permissions(_path: &Path, _created_parent: bool) {}

impl MirkStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut created_parent = false;
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                created_parent = !parent.exists();
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create DB directory {:?}", parent))?;
            }
        }
        let copies = Copies::of(path.as_ref());
        create_private_db_file(path.as_ref())?;
        let conn = Connection::open(path.as_ref())
            .with_context(|| format!("Failed to open SQLite database {:?}", path.as_ref()))?;
        let store = Self::init_conn(conn, Some(&copies))?;
        restrict_db_permissions(path.as_ref(), created_parent);
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("Failed to open in-memory SQLite DB")?;
        Self::init_conn(conn, None)
    }

    fn init_conn(mut conn: Connection, copies: Option<&Copies<'_>>) -> Result<Self> {
        conn.busy_timeout(BUSY_LIMIT)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA secure_delete = ON;",
        )?;
        add_search_function(&conn)?;
        migrate(&mut conn, copies)?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            import_marks: Arc::default(),
        };
        // Without it the lists show more rows, but every chat is there.
        let _ = store.refresh_chat_parts();
        Ok(store)
    }

    /// Schema version currently recorded in the database (`PRAGMA user_version`).
    pub fn schema_version(&self) -> Result<i64> {
        let guard = self.lock();
        Ok(guard.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// Locks the connection. A poisoned mutex is recovered: every multi-statement write runs in a
    /// transaction that rolls back when its guard unwinds, so the connection is still consistent.
    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_import_marks(&self) -> MutexGuard<'_, ImportMarks> {
        self.import_marks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Removes the copies from before an update that have been there for a month. A start does it
    /// too, but Mirk may run for longer than that.
    pub fn remove_old_copies(&self) {
        if let Some(db) = self.path() {
            Copies::of(&db).finish(LATEST_SCHEMA_VERSION);
        }
    }

    /// The file of the database. `None` when it is in memory only.
    pub fn path(&self) -> Option<PathBuf> {
        let guard = self.lock();
        let path = guard.path().filter(|path| !path.is_empty())?;
        Some(PathBuf::from(path))
    }

    pub fn provider_preferences(&self) -> Result<HashMap<String, bool>> {
        let guard = self.lock();
        let mut stmt = guard.prepare("SELECT provider_id, enabled FROM connected_providers")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)? != 0))
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let (k, v) = r?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// What tests, the Judge and the person taught the router, saved so that a restart does not
    /// forget it.
    pub fn router_outcomes(&self) -> Result<Vec<(String, TaskCategory, f64, f64)>> {
        let guard = self.lock();
        let mut stmt =
            guard.prepare("SELECT model_slug, category, success, failure FROM router_outcomes")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (slug, category, success, failure) = row?;
            // A category this build does not know (written by another version) is skipped.
            if let Ok(category) = serde_json::from_value(serde_json::Value::String(category)) {
                out.push((slug, category, success, failure));
            }
        }
        Ok(out)
    }

    pub fn save_router_outcome(
        &self,
        model_slug: &str,
        category: TaskCategory,
        (success, failure): (f64, f64),
    ) -> Result<()> {
        let category = serde_json::to_value(category)?;
        self.lock().execute(
            "INSERT INTO router_outcomes (model_slug, category, success, failure, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(model_slug, category) DO UPDATE SET success = excluded.success,
                failure = excluded.failure, updated_at = excluded.updated_at",
            params![
                model_slug,
                category.as_str(),
                success,
                failure,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn set_provider_enabled(&self, provider_id: &str, enabled: bool) -> Result<()> {
        let guard = self.lock();
        guard.execute(
            "INSERT INTO connected_providers (provider_id, enabled, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(provider_id) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at",
            params![provider_id, i32::from(enabled), Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn upsert_project_folder(
        &self,
        folder_name: &str,
        working_dir: Option<&str>,
    ) -> Result<ProjectFolderRecord> {
        let now = Utc::now().to_rfc3339();
        let guard = self.lock();
        guard.execute(
            "INSERT INTO project_folders (folder_name, working_dir, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(folder_name) DO UPDATE SET working_dir = COALESCE(excluded.working_dir, project_folders.working_dir)",
            params![folder_name, working_dir, now],
        )?;
        Ok(ProjectFolderRecord {
            folder_name: folder_name.to_string(),
            working_dir: working_dir.map(ToString::to_string),
            created_at: now,
            computer: None,
        })
    }

    /// The project for a folder of another computer. A name that is taken gets a number: the
    /// project "api" of one computer is not that of another.
    pub fn add_far_folder(
        &self,
        name: &str,
        dir: &str,
        computer: &str,
    ) -> Result<ProjectFolderRecord> {
        let now = Utc::now().to_rfc3339();
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let folder = Self::far_folder_in_tx(&tx, name, dir, computer, &now)?;
        tx.commit()?;
        Ok(folder)
    }

    fn far_folder_in_tx(
        tx: &Transaction<'_>,
        name: &str,
        dir: &str,
        computer: &str,
        now: &str,
    ) -> Result<ProjectFolderRecord> {
        let known = tx.query_row(
            "SELECT folder_name, working_dir, created_at, computer FROM project_folders
             WHERE computer = ?1 AND working_dir = ?2",
            params![computer, dir],
            read_folder,
        );
        if let Some(known) = known.optional()? {
            return Ok(known);
        }
        let is_taken = |name: &str| -> Result<bool> {
            let sql = "SELECT EXISTS (SELECT 1 FROM project_folders WHERE folder_name = ?1)
                       OR EXISTS (SELECT 1 FROM chat_threads WHERE folder = ?1)";
            Ok(tx.query_row(sql, [name], |row| row.get(0))?)
        };
        let base = format!("{name} · {computer}");
        let mut folder_name = base.clone();
        let mut number = 2;
        while is_taken(&folder_name)? {
            folder_name = format!("{base} ({number})");
            number += 1;
        }
        tx.execute(
            "INSERT INTO project_folders (folder_name, working_dir, created_at, computer)
             VALUES (?1, ?2, ?3, ?4)",
            params![folder_name, dir, now, computer],
        )?;
        Ok(ProjectFolderRecord {
            folder_name,
            working_dir: Some(dir.to_string()),
            created_at: now.to_string(),
            computer: Some(computer.to_string()),
        })
    }

    /// The other computers the person has connected, the oldest first.
    pub fn list_computers(&self) -> Result<Vec<String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare("SELECT host FROM computers ORDER BY added_at, host")?;
        let hosts = stmt.query_map([], |row| row.get(0))?;
        Ok(hosts.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_computer(&self, host: &str) -> Result<()> {
        self.lock().execute(
            "INSERT OR IGNORE INTO computers (host, added_at) VALUES (?1, ?2)",
            params![host, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Its chats and projects stay. `false`: it was not connected.
    pub fn remove_computer(&self, host: &str) -> Result<bool> {
        let removed = self
            .lock()
            .execute("DELETE FROM computers WHERE host = ?1", [host])?;
        Ok(removed > 0)
    }

    /// The project with this name.
    pub fn get_project_folder(&self, name: &str) -> Result<Option<ProjectFolderRecord>> {
        let guard = self.lock();
        let folder = guard.query_row(
            "SELECT folder_name, working_dir, created_at, computer FROM project_folders
             WHERE folder_name = ?1",
            [name],
            read_folder,
        );
        Ok(folder.optional()?)
    }

    /// Only an explicit folder attachment may move chats along with their project.
    pub fn attach_project_folder(
        &self,
        folder_name: &str,
        dir: &str,
    ) -> Result<ProjectFolderRecord> {
        let now = Utc::now().to_rfc3339();
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE chat_threads SET working_dir = ?2, dir_binding = 'folder'
             WHERE folder = ?1 AND dir_binding IS NOT 'thread'
             AND (working_dir IS NULL OR working_dir =
                 (SELECT working_dir FROM project_folders WHERE folder_name = ?1))",
            params![folder_name, dir],
        )?;
        tx.execute(
            "INSERT INTO project_folders (folder_name, working_dir, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(folder_name) DO UPDATE SET working_dir = excluded.working_dir, computer = NULL",
            params![folder_name, dir, now],
        )?;
        let folder = tx.query_row(
            "SELECT folder_name, working_dir, created_at, computer FROM project_folders
             WHERE folder_name = ?1",
            [folder_name],
            read_folder,
        )?;
        tx.commit()?;
        Ok(folder)
    }

    pub fn list_project_folders(&self) -> Result<Vec<ProjectFolderRecord>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT folder_name, working_dir, created_at, computer FROM project_folders
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], read_folder)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Drops a project from the list, but only while no chat still lives in it: removing a
    /// project must never take chats with it. The check and the delete share one transaction.
    pub fn remove_empty_project_folder(&self, folder_name: &str) -> Result<FolderRemoval> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let chats: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chat_threads WHERE folder = ?1",
            params![folder_name],
            |r| r.get(0),
        )?;
        if chats > 0 {
            return Ok(FolderRemoval::HasChats(chats as usize));
        }
        let removed = tx.execute(
            "DELETE FROM project_folders WHERE folder_name = ?1",
            params![folder_name],
        )?;
        tx.commit()?;
        Ok(if removed > 0 {
            FolderRemoval::Removed
        } else {
            FolderRemoval::NotFound
        })
    }

    pub fn get_folder_working_dir(&self, folder_name: &str) -> Result<Option<String>> {
        let guard = self.lock();
        let dir: Option<Option<String>> = guard
            .query_row(
                "SELECT working_dir FROM project_folders WHERE folder_name = ?1",
                params![folder_name],
                |row| row.get(0),
            )
            .optional()?;
        Ok(dir.flatten())
    }

    pub fn list_connected_models(&self) -> Result<Vec<ConnectedModelRecord>> {
        let guard = self.lock();
        let mut stmt = guard
            .prepare("SELECT slug, enabled, auth_source FROM connected_models ORDER BY slug ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok(ConnectedModelRecord {
                slug: row.get(0)?,
                enabled: row.get::<_, i32>(1)? != 0,
                auth_source: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn enabled_model_slugs(&self) -> Result<HashSet<String>> {
        let all = self.list_connected_models()?;
        Ok(all
            .into_iter()
            .filter(|m| m.enabled)
            .map(|m| m.slug)
            .collect())
    }

    pub fn set_model_connection(&self, slug: &str, enabled: bool) -> Result<()> {
        let guard = self.lock();
        guard.execute(
            "INSERT INTO connected_models (slug, enabled, auth_source, updated_at)
             VALUES (?1, ?2, 'sdk_or_cli', ?3)
             ON CONFLICT(slug) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at,
                default_on = 1",
            params![slug, i32::from(enabled), Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Records the result of a discovery run for `provider`: every model in `models` becomes
    /// (or stays) `available`, refreshing its metadata and `discovered_at`, while the user's
    /// `enabled` choice of existing rows is never touched. A model that is off only because it was
    /// off by default is no such choice: it goes on once its provider lists it as a main model. (The
    /// built-in list comes first and has all models of Claude off.) Rows of this provider that are NOT in
    /// `models` are marked unavailable (not deleted, so a later reconnect restores the choice).
    /// Callers must not pass a fallback/failed result here unless they want it to supersede the
    /// previous list; on a failed discovery simply do not call this.
    pub fn upsert_discovered_models(
        &self,
        provider: &str,
        models: &[DiscoveredModelInput],
    ) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        let mut seen: HashSet<&str> = HashSet::new();
        // Whoever wants none of the main models switches the provider off. Before `default_on` was
        // noted, all of them could end up off by themselves.
        let is_on = |slug: &str| -> Result<bool> {
            let found = tx
                .query_row(
                    "SELECT enabled FROM connected_models WHERE slug = ?1 AND provider_id = ?2",
                    params![slug, provider],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(found.unwrap_or(false))
        };
        let mut has_main_model = false;
        for m in models.iter().filter(|m| m.default_enabled) {
            has_main_model |= is_on(&m.slug)?;
        }
        for m in models {
            seen.insert(m.slug.as_str());
            tx.execute(
                "INSERT INTO connected_models
                    (slug, enabled, auth_source, updated_at, provider_id, api_model_id, display_name,
                     context_window, source, runnable_via, available, discovered_at, benchlm_match,
                     default_on)
                 VALUES (?1, ?2, 'provider_discovery', ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?3, ?10, ?2)
                 ON CONFLICT(slug) DO UPDATE SET
                    enabled = CASE
                        WHEN connected_models.provider_id IS NULL THEN excluded.enabled
                        WHEN COALESCE(connected_models.default_on, ?11) = 0
                            THEN MAX(connected_models.enabled, excluded.enabled)
                        ELSE connected_models.enabled
                    END,
                    default_on = CASE
                        WHEN connected_models.provider_id IS NULL OR excluded.default_on = 1
                            THEN excluded.default_on
                        ELSE connected_models.default_on
                    END,
                    auth_source = 'provider_discovery',
                    provider_id = excluded.provider_id,
                    api_model_id = excluded.api_model_id,
                    display_name = excluded.display_name,
                    context_window = excluded.context_window,
                    source = excluded.source,
                    runnable_via = excluded.runnable_via,
                    benchlm_match = excluded.benchlm_match,
                    available = 1,
                    discovered_at = excluded.discovered_at",
                params![
                    m.slug,
                    i32::from(m.default_enabled),
                    now,
                    provider,
                    m.api_model_id,
                    m.display_name,
                    m.context_window,
                    m.source,
                    m.runnable_via,
                    m.benchlm_match,
                    i32::from(has_main_model),
                ],
            )?;
        }
        let existing: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT slug FROM connected_models WHERE provider_id = ?1 AND available = 1",
            )?;
            let rows = stmt.query_map(params![provider], |r| r.get::<_, String>(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        for slug in existing {
            if !seen.contains(slug.as_str()) {
                tx.execute(
                    "UPDATE connected_models SET available = 0, updated_at = ?2 WHERE slug = ?1",
                    params![slug, now],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Marks every discovered model of `provider` unavailable (provider disconnected, CLI gone,
    /// API key removed). The user's `enabled` choice is kept for when it reconnects.
    pub fn mark_provider_models_unavailable(&self, provider: &str) -> Result<usize> {
        let guard = self.lock();
        let n = guard.execute(
            "UPDATE connected_models SET available = 0, updated_at = ?2
             WHERE provider_id = ?1 AND available = 1",
            params![provider, Utc::now().to_rfc3339()],
        )?;
        Ok(n)
    }

    /// Makes these models of `provider` available again (it was switched on, but its list could not
    /// be read anew). Nothing else about them changes.
    pub fn mark_provider_models_available(
        &self,
        provider: &str,
        slugs: &[String],
    ) -> Result<usize> {
        let mut guard = self.lock();
        let tx = guard.transaction()?;
        let now = Utc::now().to_rfc3339();
        let mut n = 0;
        for slug in slugs {
            n += tx.execute(
                "UPDATE connected_models SET available = 1, updated_at = ?3
                 WHERE provider_id = ?1 AND slug = ?2 AND available = 0",
                params![provider, slug, now],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Deletes discovered models not seen since `older_than` (RFC 3339). BenchLM-seeded rows
    /// (`provider_id IS NULL`) are never pruned. Returns the number of deleted rows.
    pub fn prune_stale_models(&self, older_than: &str) -> Result<usize> {
        let guard = self.lock();
        let n = guard.execute(
            "DELETE FROM connected_models
             WHERE provider_id IS NOT NULL AND available = 0
               AND COALESCE(discovered_at, updated_at) < ?1",
            params![older_than],
        )?;
        Ok(n)
    }

    /// Last stored discovery rows (optionally for one provider), e.g. to show a list at startup
    /// before any network call.
    pub fn list_discovered_models(
        &self,
        provider: Option<&str>,
    ) -> Result<Vec<DiscoveredModelRecord>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT slug, provider_id, COALESCE(api_model_id, slug), COALESCE(display_name, slug),
                    context_window, COALESCE(source, 'static'), COALESCE(runnable_via, 'cli'),
                    benchlm_match, enabled, available, COALESCE(discovered_at, updated_at)
             FROM connected_models
             WHERE provider_id IS NOT NULL AND (?1 IS NULL OR provider_id = ?1)
             ORDER BY provider_id ASC, slug ASC",
        )?;
        let rows = stmt.query_map(params![provider], |row| {
            Ok(DiscoveredModelRecord {
                slug: row.get(0)?,
                provider_id: row.get(1)?,
                api_model_id: row.get(2)?,
                display_name: row.get(3)?,
                context_window: row.get(4)?,
                source: row.get(5)?,
                runnable_via: row.get(6)?,
                benchlm_match: row.get(7)?,
                enabled: row.get::<_, i32>(8)? != 0,
                available: row.get::<_, i32>(9)? != 0,
                discovered_at: row.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Slugs of provider-discovered models the user enabled and that are currently available.
    /// Unlike [`Self::enabled_model_slugs`] this excludes BenchLM-seeded rows, so it lives in
    /// the same slug space as the router's live catalog.
    pub fn enabled_available_provider_model_slugs(&self) -> Result<HashSet<String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT slug FROM connected_models
             WHERE provider_id IS NOT NULL AND enabled = 1 AND available = 1",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = HashSet::new();
        for r in rows {
            out.insert(r?);
        }
        Ok(out)
    }

    pub fn ensure_catalog_connections_seeded(
        &self,
        models: &[mirk_core::BenchLmModelProfile],
    ) -> Result<()> {
        let guard = self.lock();
        let now = Utc::now().to_rfc3339();
        for (idx, m) in models.iter().enumerate() {
            let default_on = idx < 6 || (m.open_weight && m.input_price_per_m == 0.0);
            guard.execute(
                "INSERT OR IGNORE INTO connected_models (slug, enabled, auth_source, updated_at)
                 VALUES (?1, ?2, 'benchlm_sync', ?3)",
                params![m.slug, i32::from(default_on), now],
            )?;
        }
        Ok(())
    }

    /// First page (200 newest) of the thread list.
    pub fn list_threads(&self) -> Result<Vec<ChatThreadSummary>> {
        Ok(self.list_threads_page(200, None, None)?.threads)
    }

    /// Keyset-paginated thread list, newest `updated_at` first. `query` filters by a
    /// case-insensitive title / folder substring.
    pub fn list_threads_page(
        &self,
        limit: usize,
        after: Option<&ThreadCursor>,
        query: Option<&str>,
    ) -> Result<ThreadPage> {
        self.list_threads_page_by_origin(limit, after, query, None)
    }

    /// [`Self::list_threads_page`] limited to an origin, see [`ThreadFilter::origin`].
    pub fn list_threads_page_by_origin(
        &self,
        limit: usize,
        after: Option<&ThreadCursor>,
        query: Option<&str>,
        origin: Option<&str>,
    ) -> Result<ThreadPage> {
        let filter = ThreadFilter {
            query,
            origin,
            ..ThreadFilter::default()
        };
        self.list_chats(limit, after, filter)
    }

    /// One page of the chats, the newest first. A chat comes with its branches and earlier parts right
    /// after it. They do not count, and it stands where the newest of them all would. Among the
    /// remote ones each session is a row of its own. Copies are left out.
    pub fn list_chats(
        &self,
        limit: usize,
        after: Option<&ThreadCursor>,
        filter: ThreadFilter<'_>,
    ) -> Result<ThreadPage> {
        let limit = limit.clamp(1, 1000);
        let is_remote = filter.origin == Some("remote");
        let remote_sql = format!("({CLOUD_THREAD_SQL} OR {REMOTE_THREAD_SQL})");
        let origin_sql = match filter.origin {
            Some("cloud") => CLOUD_THREAD_SQL.to_string(),
            Some("local") => format!("NOT {CLOUD_THREAD_SQL}"),
            Some("remote") => remote_sql.clone(),
            _ => "1".to_string(),
        };
        let words = filter.query.map(|q| folded(q.trim()));
        let words = words.filter(|words| !words.is_empty());
        const MAIN_SQL: &str = "NOT EXISTS(SELECT 1 FROM chat_parts p
            WHERE p.thread_id = chat_threads.thread_id)";
        const SEARCH_SQL: &str = "(?5 IS NULL OR folder = ?5) AND (?1 IS NULL OR has_words(
                title || ' ' || folder || ' ' || replace(source_agent, '_', ' ') || ' ' || COALESCE(
                    (SELECT group_concat(u.title, ' ') FROM chat_parts p
                       JOIN chat_threads u ON u.thread_id = p.thread_id
                      WHERE p.main_id = chat_threads.thread_id AND p.part <> 'same'), ''), ?1))";
        const ACTIVE_SQL: &str = "MAX(updated_at, COALESCE(
            (SELECT MAX(u.updated_at) FROM chat_parts p JOIN chat_threads u ON u.thread_id = p.thread_id
              WHERE p.main_id = chat_threads.thread_id AND p.part <> 'same'), updated_at))";
        let shown_sql = if is_remote { NO_COPY_SQL } else { MAIN_SQL };
        let guard = self.lock();
        let count = |condition: &str| -> rusqlite::Result<usize> {
            let count: i64 = guard.query_row(
                &format!("SELECT COUNT(*) FROM chat_threads WHERE {SEARCH_SQL} AND {condition}"),
                params![words, None::<i64>, None::<i64>, None::<i64>, filter.folder],
                |r| r.get(0),
            )?;
            Ok(count.max(0) as usize)
        };
        let archived_sql = match filter.archived.filter(|_| !is_remote) {
            Some(true) => ARCHIVED_SQL.to_string(),
            Some(false) => format!("NOT {ARCHIVED_SQL}"),
            None => "1".to_string(),
        };
        let pinned_sql = match filter.pinned {
            true if is_remote => format!("{} IS NOT NULL", pins::PINNED_SQL),
            true => pins::FAMILY_SQL.to_string(),
            false => "1".to_string(),
        };
        let listed_sql =
            format!("{shown_sql} AND {origin_sql} AND {archived_sql} AND {pinned_sql}");
        let total = count(&listed_sql)?;
        let cloud_total = count(&format!(
            "{MAIN_SQL} AND {CLOUD_THREAD_SQL} AND {archived_sql}"
        ))?;
        let remote_total = count(&format!("{NO_COPY_SQL} AND {remote_sql}"))?;
        let archived_total = count(&format!("{MAIN_SQL} AND {origin_sql} AND {ARCHIVED_SQL}"))?;
        let (cur_updated, cur_id) = match after {
            Some(c) => (Some(c.updated_at.clone()), Some(c.thread_id.clone())),
            None => (None, None),
        };
        let columns = thread_columns();
        let active_sql = if is_remote { "updated_at" } else { ACTIVE_SQL };
        let mut stmt = guard.prepare(&format!(
            "SELECT * FROM (
                SELECT {columns}, {active_sql} AS active FROM chat_threads
                 WHERE {SEARCH_SQL} AND {listed_sql})
              WHERE ?2 IS NULL OR active < ?2 OR (active = ?2 AND thread_id < ?3)
              ORDER BY active DESC, thread_id DESC
              LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            params![
                words,
                cur_updated,
                cur_id,
                (limit + 1) as i64,
                filter.folder
            ],
            |row| Ok((read_thread(row)?, row.get::<_, String>("active")?)),
        )?;
        let mut mains = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let next_cursor = if mains.len() > limit {
            mains.truncate(limit);
            mains.last().map(|(t, active)| ThreadCursor {
                updated_at: active.clone(),
                thread_id: t.thread_id.clone(),
            })
        } else {
            None
        };
        let mut parts: HashMap<String, Vec<ChatThreadSummary>> = HashMap::new();
        if !is_remote {
            let mut stmt = guard.prepare(&format!(
                "SELECT {columns} FROM chat_threads WHERE thread_id IN
                    (SELECT thread_id FROM chat_parts WHERE part <> 'same')
                  ORDER BY updated_at DESC, thread_id DESC"
            ))?;
            for part in stmt.query_map([], read_thread)? {
                let part = part?;
                if let Some(main) = part.main_id.clone() {
                    parts.entry(main).or_default().push(part);
                }
            }
        }
        let mut threads = Vec::new();
        for (main, _) in mains {
            let parts = parts.remove(&main.thread_id);
            threads.push(main);
            threads.extend(parts.into_iter().flatten());
        }
        Ok(ThreadPage {
            threads,
            total,
            next_cursor,
            cloud_total,
            remote_total,
            archived_total,
        })
    }

    /// The chats of every project that has some. Those that are archived or stand under another chat
    /// do not count, so a project can have none that is shown.
    pub fn folder_chats(&self) -> Result<HashMap<String, FolderChats>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(&format!(
            "SELECT folder, SUM(is_shown), COALESCE(MAX(CASE WHEN is_shown THEN updated_at END), '')
               FROM (SELECT folder, updated_at,
                            NOT {CLOUD_THREAD_SQL} AND NOT {ARCHIVED_SQL}
                            AND NOT EXISTS(SELECT 1 FROM chat_parts p
                                            WHERE p.thread_id = chat_threads.thread_id) AS is_shown
                       FROM chat_threads)
              GROUP BY folder"
        ))?;
        let rows = stmt.query_map([], |r| {
            let chats = FolderChats {
                count: r.get::<_, i64>(1)?.max(0) as usize,
                updated_at: r.get(2)?,
            };
            Ok((r.get(0)?, chats))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether a chat of this project works in this directory.
    pub fn has_chat_in(&self, folder: &str, working_dir: &str) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_threads WHERE folder = ?1 AND working_dir = ?2)",
            [folder, working_dir],
            |r| r.get(0),
        )?)
    }

    /// The newest chat of this project and directory in which nothing was ever written.
    pub fn empty_chat(
        &self,
        folder: &str,
        working_dir: Option<&str>,
    ) -> Result<Option<ChatThreadSummary>> {
        let guard = self.lock();
        let found = guard.query_row(
            &format!(
                "SELECT {} FROM chat_threads
                  WHERE folder = ?1 AND working_dir IS ?2 AND {EMPTY_CHAT_SQL}
                    AND NOT {ARCHIVED_SQL}
                  ORDER BY created_at DESC LIMIT 1",
                thread_columns()
            ),
            params![folder, working_dir],
            read_thread,
        );
        Ok(found.optional()?)
    }

    pub fn create_thread(
        &self,
        thread_id: &str,
        folder: &str,
        title: &str,
    ) -> Result<ChatThreadSummary> {
        let known_dir = self.get_folder_working_dir(folder)?;
        self.create_thread_full(
            thread_id,
            folder,
            known_dir.as_deref(),
            title,
            "mirk",
            None,
            None,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread_with_source(
        &self,
        thread_id: &str,
        folder: &str,
        title: &str,
        source_agent: &str,
        external_session_id: Option<&str>,
        resume_cmd: Option<&str>,
        subagent_count: usize,
    ) -> Result<ChatThreadSummary> {
        let known_dir = self.get_folder_working_dir(folder)?;
        self.create_thread_full(
            thread_id,
            folder,
            known_dir.as_deref(),
            title,
            source_agent,
            external_session_id,
            resume_cmd,
            subagent_count,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread_full(
        &self,
        thread_id: &str,
        folder: &str,
        working_dir: Option<&str>,
        title: &str,
        source_agent: &str,
        external_session_id: Option<&str>,
        resume_cmd: Option<&str>,
        subagent_count: usize,
    ) -> Result<ChatThreadSummary> {
        let session_id = format!("sess-{thread_id}");
        let now = Utc::now().to_rfc3339();
        let mut guard = self.lock();
        // Session row, project folder and thread row are created atomically.
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::load_or_init_in_tx(&tx, &session_id)?;
        Self::upsert_project_folder_in_tx(&tx, folder, working_dir, &now)?;
        // The chats of a project work where the project is.
        let (computer, far_dir): (Option<String>, Option<String>) = tx.query_row(
            "SELECT computer, CASE WHEN computer IS NULL THEN NULL ELSE working_dir END
             FROM project_folders WHERE folder_name = ?1",
            [folder],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let working_dir = far_dir.as_deref().or(working_dir);
        tx.execute(
            "INSERT OR IGNORE INTO chat_threads (
                thread_id, folder, working_dir, title, session_id, source_agent,
                external_session_id, resume_cmd, subagent_count, created_at, updated_at,
                computer, dir_binding
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                CASE WHEN ?12 IS NULL THEN NULL ELSE 'thread' END)",
            params![
                thread_id,
                folder,
                working_dir,
                title,
                session_id,
                source_agent,
                external_session_id,
                resume_cmd,
                subagent_count as i64,
                now,
                now,
                computer
            ],
        )?;
        // Return what is actually stored: for an already existing thread this is the existing
        // row, not the (possibly different) values the caller passed in.
        let stored = Self::get_thread_in(&tx, thread_id)?
            .context("thread row missing right after insert")?;
        tx.commit()?;
        Ok(stored)
    }

    fn upsert_project_folder_in_tx(
        tx: &Transaction<'_>,
        folder_name: &str,
        working_dir: Option<&str>,
        now: &str,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO project_folders (folder_name, working_dir, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(folder_name) DO UPDATE SET working_dir = COALESCE(project_folders.working_dir, excluded.working_dir)",
            params![folder_name, working_dir, now],
        )?;
        Ok(())
    }

    fn get_thread_in(conn: &Connection, thread_id: &str) -> Result<Option<ChatThreadSummary>> {
        conn.query_row(
            &format!(
                "SELECT {} FROM chat_threads WHERE thread_id = ?1",
                thread_columns()
            ),
            params![thread_id],
            read_thread,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn mark_thread_handoff(&self, thread_id: &str, from_agent: &str) -> Result<()> {
        let guard = self.lock();
        guard.execute(
            "UPDATE chat_threads SET handoff_from = ?2, updated_at = ?3 WHERE thread_id = ?1",
            params![thread_id, from_agent, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn get_thread(&self, thread_id: &str) -> Result<Option<ChatThreadSummary>> {
        let guard = self.lock();
        Self::get_thread_in(&guard, thread_id)
    }

    /// The chat a session belongs to; `None` for sessions of remote agents.
    pub fn thread_id_of_session(&self, session_id: &str) -> Result<Option<String>> {
        let guard = self.lock();
        Ok(guard
            .query_row(
                "SELECT thread_id FROM chat_threads WHERE session_id = ?1 LIMIT 1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Gives the chat a name that its source does not change. It counts as new activity, unlike
    /// [`Self::rename_chat`].
    pub fn update_thread_title(&self, thread_id: &str, title: &str) -> Result<()> {
        let guard = self.lock();
        guard.execute(
            "UPDATE chat_threads SET title = ?2, updated_at = ?3 WHERE thread_id = ?1",
            params![thread_id, title, Utc::now().to_rfc3339()],
        )?;
        guard.execute(
            "INSERT INTO chat_choices (thread_id, named)
             SELECT thread_id, 1 FROM chat_threads WHERE thread_id = ?1
             ON CONFLICT(thread_id) DO UPDATE SET named = 1",
            params![thread_id],
        )?;
        Ok(())
    }

    pub fn set_thread_working_dir(&self, thread_id: &str, dir: &str) -> Result<bool> {
        let count = self.lock().execute(
            "UPDATE chat_threads SET working_dir = ?2, dir_binding = 'thread' WHERE thread_id = ?1",
            params![thread_id, dir],
        )?;
        Ok(count == 1)
    }

    /// Tags a Mirk-created chat thread as a Morse conversation (`source_agent = 'morse_api'`)
    /// and links its local Morse vault session id (`morse:<thread_id>`) so history sync never
    /// creates duplicate rows while allowing full recovery if the database is ever reset.
    pub fn tag_thread_morse_session(&self, thread_id: &str) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ext = format!("morse:{thread_id}");
        tx.execute(
            "UPDATE chat_threads
                SET source_agent = CASE WHEN source_agent = 'mirk' THEN 'morse_api' ELSE source_agent END,
                    external_session_id = COALESCE(external_session_id, ?2)
              WHERE thread_id = ?1",
            params![thread_id, ext],
        )?;
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chat_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )?;
        if exists > 0 {
            tx.execute(
                "INSERT INTO linked_external_sessions (external_session_id, thread_id, created_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(external_session_id) DO UPDATE SET thread_id = excluded.thread_id",
                params![ext, thread_id, Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// True when the user deleted the thread that held this provider session.
    pub fn is_external_session_tombstoned(&self, external_session_id: &str) -> Result<bool> {
        let guard = self.lock();
        Self::is_tombstoned_in(&guard, external_session_id)
    }

    fn is_tombstoned_in(conn: &Connection, external_session_id: &str) -> Result<bool> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM deleted_external_sessions WHERE external_session_id = ?1",
            params![external_session_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    fn skipped_import_in(
        conn: &Connection,
        external_session_id: &str,
    ) -> Result<Option<ImportOutcome>> {
        let reason = if Self::is_tombstoned_in(conn, external_session_id)? {
            "deleted"
        } else {
            let linked: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM linked_external_sessions WHERE external_session_id = ?1)",
                params![external_session_id],
                |r| r.get(0),
            )?;
            if !linked {
                return Ok(None);
            }
            "linked"
        };
        Ok(Some(ImportOutcome {
            skipped_reason: Some(reason.to_string()),
            ..Default::default()
        }))
    }

    fn import_mark_in(conn: &Connection, thread_id: &str, digest: u64) -> Result<ImportMark> {
        Ok(conn.query_row(
            "SELECT updated_at, (SELECT COUNT(*) FROM chat_messages
                WHERE thread_id = ?1 AND external_message_key IS NOT NULL)
               FROM chat_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| {
                Ok(ImportMark {
                    digest,
                    updated_at: r.get(0)?,
                    keyed_messages: r.get(1)?,
                })
            },
        )?)
    }

    /// What importing a session again would answer when its source did not change since it was
    /// stored with `mark` ([`ImportOutcome::mark`]). `None`: its chat is gone, or was touched or
    /// written from another copy since, so the source has to be read and imported again.
    pub fn unchanged_import(
        &self,
        source_agent: &str,
        external_session_id: &str,
        mark: Option<u64>,
    ) -> Result<Option<ImportOutcome>> {
        let guard = self.lock();
        if let Some(skipped) = Self::skipped_import_in(&guard, external_session_id)? {
            return Ok(Some(skipped));
        }
        let key = (source_agent.to_string(), external_session_id.to_string());
        let Some(stored) = self
            .lock_import_marks()
            .get(&key)
            .filter(|m| Some(m.digest) == mark)
            .cloned()
        else {
            return Ok(None);
        };
        let tid: Option<String> = guard
            .query_row(
                "SELECT thread_id FROM chat_threads
                  WHERE external_session_id = ?1 AND source_agent = ?2
                  ORDER BY thread_id <> COALESCE((SELECT s.thread_id FROM imported_sources s
                    WHERE s.external_session_id = ?1), ''), created_at LIMIT 1",
                params![external_session_id, source_agent],
                |r| r.get(0),
            )
            .optional()?;
        let Some(tid) = tid else { return Ok(None) };
        if Self::import_mark_in(&guard, &tid, stored.digest)? != stored {
            return Ok(None);
        }
        Ok(Some(ImportOutcome {
            thread_id: Some(tid),
            mark,
            ..Default::default()
        }))
    }

    fn import_proof_in(
        conn: &Connection,
        source_agent: &str,
        external_session_id: &str,
        digest: u64,
    ) -> Result<Option<ImportProof>> {
        let stored: Option<(String, String)> = conn
            .query_row(
                "SELECT t.thread_id, s.last_imported_at
                   FROM chat_threads t JOIN imported_sources s
                     ON s.external_session_id = ?1 AND s.thread_id = t.thread_id
                  WHERE t.external_session_id = ?1 AND t.source_agent = ?2
                  ORDER BY t.created_at ASC LIMIT 1",
                params![external_session_id, source_agent],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((thread_id, imported_at)) = stored else {
            return Ok(None);
        };
        Ok(Some(ImportProof {
            mark: Self::import_mark_in(conn, &thread_id, digest)?,
            imported_at,
        }))
    }

    /// With this the next run of Mirk knows the session again, see [`Self::restore_import`]. `None`:
    /// its chat is not as it was stored with `mark` ([`ImportOutcome::mark`]) any more.
    pub fn import_proof(
        &self,
        source_agent: &str,
        external_session_id: &str,
        mark: u64,
    ) -> Result<Option<ImportProof>> {
        let guard = self.lock();
        let proof = Self::import_proof_in(&guard, source_agent, external_session_id, mark)?;
        let key = (source_agent.to_string(), external_session_id.to_string());
        let marks = self.lock_import_marks();
        Ok(proof.filter(|proof| marks.get(&key) == Some(&proof.mark)))
    }

    /// Lets [`Self::unchanged_import`] accept what an earlier run of Mirk stored. Returns whether
    /// this database still has it.
    pub fn restore_import(
        &self,
        source_agent: &str,
        external_session_id: &str,
        proof: &ImportProof,
    ) -> Result<bool> {
        let guard = self.lock();
        let digest = proof.mark.digest;
        let now = Self::import_proof_in(&guard, source_agent, external_session_id, digest)?;
        if now.as_ref() != Some(proof) {
            return Ok(false);
        }
        let key = (source_agent.to_string(), external_session_id.to_string());
        self.lock_import_marks()
            .entry(key)
            .or_insert_with(|| proof.mark.clone());
        Ok(true)
    }

    /// Whether the chat has all these messages with the same text. `messages`: key and text.
    pub fn has_messages<'a>(
        &self,
        thread_id: &str,
        messages: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<bool> {
        Self::has_messages_in(&self.lock(), thread_id, messages)
    }

    fn has_messages_in<'a>(
        conn: &Connection,
        thread_id: &str,
        messages: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key = ?2 AND content = ?3)",
        )?;
        for (key, content) in messages {
            if !stmt.query_row(params![thread_id, key, content], |r| r.get(0))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What importing a session again would answer, when only its last messages were read. `None`: its
    /// chat does not have them as they are in `end`, so the whole source has to be read. Only the
    /// title is brought up to date, unless it is empty. Afterwards [`Self::unchanged_import`] knows the session by the mark.
    pub fn unchanged_end(&self, end: &ImportedThreadInput) -> Result<Option<ImportOutcome>> {
        let guard = self.lock();
        let ext = end.external_session_id.as_str();
        if let Some(skipped) = Self::skipped_import_in(&guard, ext)? {
            return Ok(Some(skipped));
        }
        let chat: Option<(String, i64, String)> = guard
            .query_row(
                "SELECT t.thread_id, t.subagent_count, s.imported_title
                   FROM chat_threads t JOIN imported_sources s
                     ON s.external_session_id = ?1 AND s.thread_id = t.thread_id
                  WHERE t.external_session_id = ?1 AND t.source_agent = ?2
                  ORDER BY t.created_at ASC LIMIT 1",
                params![ext, end.source_agent],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((thread_id, subagents, title)) = chat else {
            return Ok(None);
        };
        let messages = end.messages.iter();
        let messages = messages.map(|m| (m.key.as_str(), m.content.as_str()));
        if end.messages.is_empty()
            || subagents != end.subagent_count as i64
            || !Self::has_messages_in(&guard, &thread_id, messages)?
        {
            return Ok(None);
        }
        let is_renamed = !end.title.is_empty() && end.title != title;
        if is_renamed {
            Self::follow_source_title(&guard, &thread_id, ext, &end.title)?;
        }
        let digest = end.source_digest();
        let mark = Self::import_mark_in(&guard, &thread_id, digest)?;
        self.lock_import_marks()
            .insert((end.source_agent.clone(), ext.to_string()), mark);
        Ok(Some(ImportOutcome {
            thread_id: Some(thread_id),
            updated: usize::from(is_renamed),
            mark: Some(digest),
            ..Default::default()
        }))
    }

    /// The source calls the session something else now, and so does its chat unless the person gave it
    /// a name.
    fn follow_source_title(
        conn: &Connection,
        thread_id: &str,
        external_session_id: &str,
        title: &str,
    ) -> Result<()> {
        if !chat_parts::is_named_in(conn, thread_id)? {
            conn.execute(
                "UPDATE chat_threads SET title = ?2 WHERE thread_id = ?1",
                params![thread_id, title],
            )?;
        }
        conn.execute(
            "UPDATE imported_sources SET imported_title = ?2 WHERE external_session_id = ?1",
            params![external_session_id, title],
        )?;
        Ok(())
    }

    /// Adds the last messages of a session to its imported chat and brings those up to date that
    /// have grown. Nothing else changes: where the session works is not in the end of its source.
    /// `None`: the first of them is not in the chat, so some may be missing before it, and the whole
    /// source has to be read.
    pub fn add_imported_end(&self, end: &ImportedThreadInput) -> Result<Option<ImportOutcome>> {
        let digest = end.source_digest();
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ext = end.external_session_id.as_str();
        if let Some(skipped) = Self::skipped_import_in(&tx, ext)? {
            return Ok(Some(skipped));
        }
        let chat: Option<(String, String)> = tx
            .query_row(
                "SELECT t.thread_id, s.imported_title
                   FROM chat_threads t JOIN imported_sources s
                     ON s.external_session_id = ?1 AND s.thread_id = t.thread_id
                  WHERE t.external_session_id = ?1 AND t.source_agent = ?2
                  ORDER BY t.created_at ASC LIMIT 1",
                params![ext, end.source_agent],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((tid, imported_title)) = chat else {
            return Ok(None);
        };
        let stored = |key: &str| -> Result<Option<(String, String)>> {
            let mut stmt = tx.prepare_cached(
                "SELECT message_id, content FROM chat_messages
                  WHERE thread_id = ?1 AND external_message_key = ?2",
            )?;
            let found = stmt.query_row(params![tid, key], |r| Ok((r.get(0)?, r.get(1)?)));
            Ok(found.optional()?)
        };
        let is_joined = match end.messages.first() {
            Some(first) => stored(&first.key)?.is_some(),
            None => false,
        };
        if !is_joined {
            return Ok(None);
        }
        let mut outcome = ImportOutcome {
            thread_id: Some(tid.clone()),
            mark: Some(digest),
            ..Default::default()
        };
        let now = Utc::now().to_rfc3339();
        let mut next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_messages WHERE thread_id = ?1",
            params![tid],
            |r| r.get(0),
        )?;
        for m in &end.messages {
            match stored(&m.key)? {
                Some((_, content)) if content == m.content => {}
                Some((mid, _)) => {
                    tx.execute(
                        "UPDATE chat_messages SET content = ?2 WHERE message_id = ?1",
                        params![mid, m.content],
                    )?;
                    outcome.updated += 1;
                }
                None => {
                    Self::add_imported_message(&tx, &tid, next_seq, end, m, &now)?;
                    next_seq += 1;
                    outcome.appended += 1;
                }
            }
        }
        outcome.updated += Self::drop_vanished(&tx, &tid, &end.messages, None)?;
        if !end.title.is_empty() && end.title != imported_title {
            Self::follow_source_title(&tx, &tid, ext, &end.title)?;
            outcome.updated += 1;
        }
        let newest = end.messages.iter().filter_map(|m| m.created_at.as_ref());
        tx.execute(
            "UPDATE chat_threads
                SET updated_at = MAX(updated_at, COALESCE(?2, updated_at)), subagent_count = ?3
              WHERE thread_id = ?1",
            params![tid, newest.max(), end.subagent_count as i64],
        )?;
        for path in &end.touched_files {
            tx.execute(
                "INSERT OR IGNORE INTO imported_thread_files (thread_id, file_path) VALUES (?1, ?2)",
                params![tid, path],
            )?;
        }
        let mark = Self::import_mark_in(&tx, &tid, digest)?;
        tx.commit()?;
        self.lock_import_marks()
            .insert((end.source_agent.clone(), ext.to_string()), mark);
        Ok(Some(outcome))
    }

    /// Whether the chat has the message of its session with this key.
    pub fn has_message(&self, thread_id: &str, key: &str) -> Result<bool> {
        let guard = self.lock();
        let mut stmt = guard.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key = ?2)",
        )?;
        Ok(stmt.query_row(params![thread_id, key], |r| r.get(0))?)
    }

    fn add_imported_message(
        tx: &Transaction<'_>,
        thread_id: &str,
        seq: i64,
        input: &ImportedThreadInput,
        m: &ImportedMessageInput,
        now: &str,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO chat_messages (
                message_id, thread_id, seq, role, content, model_slug, model_name, effort,
                selection_reason, saved_tokens_pct, code_diff_json, handoff_json,
                needs_approval, created_at, external_message_key
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, NULL, ?7, NULL, NULL, NULL, 0, ?8, ?9)",
            params![
                m.message_id,
                thread_id,
                seq,
                m.role,
                m.content,
                m.model_name.as_ref().unwrap_or(&input.default_model_name),
                input.selection_reason,
                m.created_at.as_deref().unwrap_or(now),
                m.key,
            ],
        )?;
        Ok(())
    }

    /// Removes the messages that the source no longer has, see [`Self::upsert_imported_session`].
    /// `read`: what it has now. `only`: only those that are newer and have this reason, because the
    /// chat has messages of other sources too. Returns how many there were.
    fn drop_vanished(
        tx: &Transaction<'_>,
        thread_id: &str,
        read: &[ImportedMessageInput],
        only: Option<(DateTime<Utc>, &str)>,
    ) -> Result<usize> {
        let Some(span) = Span::of(read) else {
            return Ok(0);
        };
        let is_after = |at: &str| {
            let time = DateTime::parse_from_rfc3339(at).ok();
            only.is_none_or(|(after, _)| time.is_some_and(|time| time > after))
        };
        let keys: HashSet<&str> = read.iter().map(|m| m.key.as_str()).collect();
        let mut stmt = tx.prepare_cached(
            "SELECT message_id, external_message_key, created_at FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NOT NULL AND created_at >= ?2
                AND selection_reason LIKE 'Imported from %'
                AND selection_reason = COALESCE(?3, selection_reason)",
        )?;
        let reason = only.map(|(_, reason)| reason);
        let rows = stmt.query_map(params![thread_id, span.oldest, reason], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        let rows: Vec<(String, String, String)> = rows.collect::<rusqlite::Result<_>>()?;
        let mut dropped = 0;
        for (message_id, key, at) in &rows {
            if !keys.contains(key.as_str()) && span.has_lost(key, at) && is_after(at) {
                dropped += tx.execute(
                    "DELETE FROM chat_messages WHERE message_id = ?1",
                    params![message_id],
                )?;
            }
        }
        Ok(dropped)
    }

    /// Puts the messages into the order of the source. New ones were added at the end, but some can
    /// belong between those that were there: Mirk reads more of a source than it did before.
    /// `by_time`: the messages behind which the others stood are gone, so their time says where they
    /// belong.
    fn follow_source_order(
        tx: &Transaction<'_>,
        thread_id: &str,
        read: &[ImportedMessageInput],
        by_time: bool,
    ) -> Result<()> {
        let mut stmt = tx.prepare_cached(
            "SELECT message_id, external_message_key, created_at FROM chat_messages
              WHERE thread_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![thread_id], |r| {
            Ok((r.get(0)?, r.get(1)?, time_in(&r.get::<_, String>(2)?)))
        })?;
        let stored: Vec<(String, Option<String>, Option<DateTime<Utc>>)> =
            rows.collect::<rusqlite::Result<_>>()?;
        let place: HashMap<&str, usize> = stored
            .iter()
            .enumerate()
            .filter_map(|(i, (_, key, _))| Some((key.as_deref()?, i)))
            .collect();
        let read = read
            .iter()
            .filter_map(|m| Some((*place.get(m.key.as_str())?, m)));
        let read: Vec<(usize, &ImportedMessageInput)> = read.collect();
        let of_source: Vec<usize> = read.iter().map(|(i, _)| *i).collect();
        if of_source.is_sorted() && !by_time {
            return Ok(());
        }
        // The others stay behind all those of the source that they stand behind now.
        let in_source = of_source.iter().enumerate().map(|(nth, i)| (*i, nth));
        let in_source: HashMap<usize, usize> = in_source.collect();
        // How far the conversation is with each of them. One can have an earlier time than those
        // before it, such as that of its session.
        let mut newest = None;
        let times = read.iter().map(|(_, m)| {
            newest = newest.max(m.created_at.as_deref().and_then(time_in));
            newest
        });
        let times: Vec<Option<DateTime<Utc>>> = times.collect();
        let mut order = Vec::with_capacity(stored.len());
        let mut behind: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut last = None;
        for (i, (_, _, at)) in stored.iter().enumerate() {
            if let Some(nth) = in_source.get(&i) {
                last = last.max(Some(*nth));
                continue;
            }
            let after = match at.filter(|_| by_time) {
                Some(at) => times
                    .iter()
                    .rposition(|other| other.is_some_and(|other| other <= at)),
                None => last,
            };
            let after = after.map(|nth| of_source[nth]);
            match after {
                Some(after) => behind.entry(after).or_default().push(i),
                None => order.push(i),
            }
        }
        for i in of_source {
            order.push(i);
            order.extend(behind.remove(&i).into_iter().flatten());
        }
        if order.is_sorted() {
            return Ok(());
        }
        // Two messages never have the same place, not even for a moment.
        for sign in ["-", ""] {
            let mut stmt = tx.prepare_cached(&format!(
                "UPDATE chat_messages SET seq = {sign}?2 WHERE message_id = ?1"
            ))?;
            for (seq, i) in order.iter().enumerate() {
                stmt.execute(params![stored[*i].0, seq as i64 + 1])?;
            }
        }
        Ok(())
    }

    /// The outcome when [`Self::upsert_imported_session`] would leave every row as it is. Each
    /// check mirrors a write there; `None` whenever one of them could change something. The cheap
    /// thread facts come first, and messages are compared only when this process has not stored
    /// this very source before.
    fn unchanged_import_in(
        &self,
        conn: &Connection,
        input: &ImportedThreadInput,
        digest: u64,
    ) -> Result<Option<ImportOutcome>> {
        let ext = input.external_session_id.as_str();
        if let Some(skipped) = Self::skipped_import_in(conn, ext)? {
            return Ok(Some(skipped));
        }
        struct Stored {
            tid: String,
            updated_at: String,
            folder: String,
            working_dir: Option<String>,
            binding: Option<String>,
            resume_cmd: Option<String>,
            subagent_count: i64,
            imported_title: Option<String>,
        }
        let cur = conn
            .query_row(
                "SELECT t.thread_id, t.updated_at, t.folder, t.working_dir, t.dir_binding,
                        t.resume_cmd, t.subagent_count,
                        (SELECT s.imported_title FROM imported_sources s
                          WHERE s.external_session_id = ?1 AND s.thread_id = t.thread_id)
                   FROM chat_threads t
                  WHERE t.external_session_id = ?1 AND t.source_agent = ?2
                  ORDER BY t.thread_id <> COALESCE((SELECT s.thread_id FROM imported_sources s
                    WHERE s.external_session_id = ?1), ''), t.created_at LIMIT 1",
                params![ext, input.source_agent],
                |r| {
                    Ok(Stored {
                        tid: r.get(0)?,
                        updated_at: r.get(1)?,
                        folder: r.get(2)?,
                        working_dir: r.get(3)?,
                        binding: r.get(4)?,
                        resume_cmd: r.get(5)?,
                        subagent_count: r.get(6)?,
                        imported_title: r.get(7)?,
                    })
                },
            )
            .optional()?;
        let Some(cur) = cur else { return Ok(None) };
        let tid = cur.tid;
        let transcript = transcript_of_prompts(input);
        if transcript
            .map(|keys| Self::has_keys_of(conn, &tid, keys))
            .transpose()?
            == Some(true)
        {
            return Ok(Some(ImportOutcome {
                thread_id: Some(tid),
                ..Default::default()
            }));
        }
        if Self::has_only_the_prompts_of(conn, &tid, input)? {
            return Ok(Some(ImportOutcome {
                thread_id: Some(tid),
                ..Default::default()
            }));
        }

        // Same source title as last time: a renamed chat keeps its name, any other has this one.
        if cur.imported_title.as_ref() != Some(&input.title)
            || (input.resume_cmd.is_some() && input.resume_cmd != cur.resume_cmd)
            || cur.subagent_count != input.subagent_count as i64
            || (cur.binding.is_none() && input.working_dir.is_some())
        {
            return Ok(None);
        }
        let authored: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NULL
                AND (selection_reason IS NULL OR selection_reason NOT LIKE 'Imported from %'))",
            params![tid],
            |r| r.get(0),
        )?;
        let attached = matches!(cur.binding.as_deref(), Some("folder" | "thread"));
        if !attached {
            if input.working_dir.is_some() && input.working_dir != cur.working_dir {
                return Ok(None);
            }
            if !authored && input.folder != cur.folder {
                return Ok(None);
            }
        }
        let timestamps = || {
            input
                .messages
                .iter()
                .filter_map(|m| m.created_at.as_deref())
        };
        let current = cur.updated_at.as_str();
        let moves = |newest: &str| newest != current && !(authored && newest < current);
        if timestamps().max().is_some_and(moves) {
            let newest = Self::newest_time_in(conn, &tid, input)?;
            if newest.as_deref().is_some_and(moves) {
                return Ok(None);
            }
        }
        let folder_dir: Option<Option<String>> = conn
            .query_row(
                "SELECT working_dir FROM project_folders WHERE folder_name = ?1",
                params![cur.folder],
                |r| r.get(0),
            )
            .optional()?;
        match folder_dir {
            Some(dir) if dir.is_some() || cur.working_dir.is_none() => {}
            _ => return Ok(None),
        }
        let files: HashSet<String> = {
            let mut stmt =
                conn.prepare("SELECT file_path FROM imported_thread_files WHERE thread_id = ?1")?;
            let rows = stmt.query_map(params![tid], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let wanted: HashSet<&str> = input.touched_files.iter().map(String::as_str).collect();
        if files.len() != wanted.len() || !files.iter().all(|f| wanted.contains(f.as_str())) {
            return Ok(None);
        }

        let key = (input.source_agent.clone(), ext.to_string());
        let mark = Self::import_mark_in(conn, &tid, digest)?;
        let stored_before = self
            .lock_import_marks()
            .get(&key)
            .is_some_and(|m| m.digest == digest && m.keyed_messages == mark.keyed_messages);
        if !stored_before
            && (input.messages.is_empty() || !Self::has_same_messages(conn, &tid, input)?)
        {
            return Ok(None);
        }
        self.lock_import_marks().insert(key, mark);
        Ok(Some(ImportOutcome {
            thread_id: Some(tid),
            mark: Some(digest),
            ..Default::default()
        }))
    }

    /// When the newest message was written. One that the chat already has like that is not newer now:
    /// a source without times gives all of them that of its file, which changes for other reasons too.
    fn newest_time_in(
        conn: &Connection,
        thread_id: &str,
        input: &ImportedThreadInput,
    ) -> Result<Option<String>> {
        let mut stmt = conn.prepare(
            "SELECT external_message_key, content, created_at FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![thread_id], |r| {
            Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?)))
        })?;
        let stored = rows.collect::<rusqlite::Result<HashMap<_, (String, String)>>>()?;
        let time = |m: &ImportedMessageInput| {
            let time = m.created_at.clone()?;
            Some(match stored.get(&m.key) {
                Some((content, at)) if *content == m.content => time.min(at.clone()),
                _ => time,
            })
        };
        Ok(input.messages.iter().filter_map(time).max())
    }

    fn has_keys_of(conn: &Connection, thread_id: &str, beginning: &str) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key GLOB ?2 || '*')",
            params![thread_id, beginning],
            |r| r.get(0),
        )?)
    }

    /// The prompts that the chat got from the tool's list of prompts while the transcript could not
    /// be read. `input` is that transcript, so it has them all, with their answers and other keys.
    fn replaced_history_in(
        conn: &Connection,
        thread_id: &str,
        input: &ImportedThreadInput,
    ) -> Result<Vec<String>> {
        let is_there = |keys: &str| input.messages.iter().any(|m| m.key.starts_with(keys));
        let list = PROMPT_LISTS.iter().find(|(_, _, keys)| is_there(keys));
        let Some((_, prompts, _)) = list else {
            return Ok(Vec::new());
        };
        // The list has no answers. With one, these are the messages of an uploaded file.
        let mut stmt = conn.prepare(
            "SELECT message_id, external_message_key FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key GLOB ?2 || '*'
                AND selection_reason LIKE 'Imported from %'
                AND NOT EXISTS (SELECT 1 FROM chat_messages
                                 WHERE thread_id = ?1 AND external_message_key GLOB ?2 || '*'
                                   AND role <> 'user')",
        )?;
        let rows = stmt.query_map(params![thread_id, prompts], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut stored = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        // A transcript can have messages without a key of their own too.
        stored.retain(|(_, key)| !input.messages.iter().any(|m| m.key == *key));
        Ok(stored.into_iter().map(|(id, _)| id).collect())
    }

    /// Whether `input` is no transcript and has no answers, although an older build imported some
    /// for this chat. The transcript is gone then, so nothing else has these answers any more.
    fn has_only_the_prompts_of(
        conn: &Connection,
        thread_id: &str,
        input: &ImportedThreadInput,
    ) -> Result<bool> {
        let is_answered = |m: &ImportedMessageInput| m.role != "user" || Span::names_a_row(&m.key);
        if transcript_of_prompts(input).is_none() && input.messages.iter().any(is_answered) {
            return Ok(false);
        }
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NULL AND role <> 'user'
                AND selection_reason LIKE 'Imported from %')",
            params![thread_id],
            |r| r.get(0),
        )?)
    }

    /// The messages that an older build imported and that have no key yet, in their order.
    fn old_messages_in(conn: &Connection, thread_id: &str) -> Result<Vec<OldMessage>> {
        let mut stmt = conn.prepare(
            "SELECT message_id, seq, role, content, created_at FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NULL
                AND selection_reason LIKE 'Imported from %' ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![thread_id], |r| {
            Ok(OldMessage {
                id: r.get(0)?,
                seq: r.get(1)?,
                role: r.get(2)?,
                content: r.get(3)?,
                at: time_in(&r.get::<_, String>(4)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Which of those are in `input` too, in the form that they have now.
    fn older_form_in(
        conn: &Connection,
        thread_id: &str,
        input: &ImportedThreadInput,
    ) -> Result<OlderForm> {
        let mut found = OlderForm::default();
        let old = Self::old_messages_in(conn, thread_id)?;
        let Some(last_old) = old.last().map(|m| m.seq) else {
            return Ok(found);
        };
        if let Some(whole) = WholeSource::of(input) {
            let is_there = whole.has(&old);
            let both = old.into_iter().zip(is_there);
            found.gone = both
                .filter_map(|(m, is_there)| is_there.then_some(m))
                .collect();
            return Ok(found);
        }
        // The next import put them all behind the old ones.
        let mut stmt = conn.prepare(
            "SELECT message_id, external_message_key, role, content FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NOT NULL AND seq > ?2
                AND selection_reason LIKE 'Imported from %' ORDER BY seq DESC",
        )?;
        let rows = stmt.query_map(params![thread_id, last_old], |r| {
            let copy = Copied {
                old: String::new(),
                copy: r.get(0)?,
                key: r.get(1)?,
                content: r.get(3)?,
            };
            Ok((r.get::<_, String>(2)?, copy))
        })?;
        let read: HashSet<&str> = input.messages.iter().map(|m| m.key.as_str()).collect();
        let mut copies: HashMap<(String, String), Vec<Copied>> = HashMap::new();
        for row in rows {
            let (role, copy) = row?;
            if read.contains(copy.key.as_str()) {
                let text = (role, said_in(&copy.content));
                copies.entry(text).or_default().push(copy);
            }
        }
        for m in old {
            let text = (m.role, said_in(&m.content));
            if let Some(copy) = copies.get_mut(&text).and_then(Vec::pop) {
                found.copied.push(Copied { old: m.id, ..copy });
            }
        }
        Ok(found)
    }

    /// Every message of `input` is stored with the same text, and nothing is left that an import
    /// would drop: "Tools run" placeholders, prompts from Claude Code's history and messages in the
    /// form of an older build (see [`Self::upsert_imported_session`]).
    fn has_same_messages(
        conn: &Connection,
        thread_id: &str,
        input: &ImportedThreadInput,
    ) -> Result<bool> {
        if !Self::replaced_history_in(conn, thread_id, input)?.is_empty()
            || !Self::older_form_in(conn, thread_id, input)?.is_empty()
        {
            return Ok(false);
        }
        let mut wanted: HashMap<&str, &str> = HashMap::new();
        for m in &input.messages {
            if wanted
                .insert(&m.key, &m.content)
                .is_some_and(|c| c != m.content)
            {
                return Ok(false);
            }
        }
        let mut found = 0usize;
        let span = Span::of(&input.messages);
        let mut stmt = conn.prepare(
            "SELECT external_message_key, content, created_at,
                    COALESCE(selection_reason, '') LIKE 'Imported from %'
               FROM chat_messages
              WHERE thread_id = ?1 AND external_message_key IS NOT NULL",
        )?;
        let mut rows = stmt.query(params![thread_id])?;
        while let Some(row) = rows.next()? {
            let key = row.get_ref(0)?.as_str()?;
            match wanted.get(key) {
                Some(content) if row.get_ref(1)?.as_str()? == *content => found += 1,
                Some(_) => return Ok(false),
                None => {
                    let at = row.get_ref(2)?.as_str()?;
                    if row.get(3)? && span.as_ref().is_some_and(|span| span.has_lost(key, at)) {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(found == wanted.len())
    }

    /// Creates or updates the thread of an imported provider session in ONE transaction.
    ///
    /// * Idempotent: messages are matched by their stable key, so re-importing a transcript that
    ///   grew appends only the new turns (existing rows keep their `seq`); a changed turn
    ///   (e.g. an assistant reply that gained text) is updated in place. A turn that an earlier Mirk
    ///   left out gets its place between the others.
    /// * `updated_at` follows the session's real last message time, not the import time and not a
    ///   newer time that the source gives to messages which are here already.
    /// * Threads imported by an older build (no keys) are rebuilt when they hold only imported
    ///   messages and `input` has them all, otherwise their identical turns are matched by role and
    ///   content, and the others go only when the source has them in another form.
    /// * A Claude Code transcript takes the place of prompts that came from Claude's prompt history,
    ///   and that history changes nothing in a chat that has the transcript, or its answers from an
    ///   older build.
    /// * Deleted (tombstoned) and Mirk-linked sessions are skipped unless `force` is set.
    /// * An unchanged session is only read: no write lock, no write.
    /// * A session of a copy is one of its project.
    pub fn upsert_imported_session(&self, input: &ImportedThreadInput) -> Result<ImportOutcome> {
        let mut guard = self.lock();
        let of_copy = match (&input.working_dir, &input.computer) {
            (Some(dir), None) => project_copies::place_of_folder(&guard, dir)?,
            _ => None,
        };
        let of_copy = of_copy.map(|place| ImportedThreadInput {
            folder: place.project,
            working_dir: Some(place.here),
            ..input.clone()
        });
        let input = of_copy.as_ref().unwrap_or(input);
        let digest = input.source_digest();
        if !input.force {
            // Deferred: one consistent view, without taking the write lock.
            let view = guard.transaction()?;
            if let Some(outcome) = self.unchanged_import_in(&view, input, digest)? {
                return Ok(outcome);
            }
        }
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ext = input.external_session_id.as_str();
        let now = Utc::now().to_rfc3339();

        if input.force {
            tx.execute(
                "DELETE FROM deleted_external_sessions WHERE external_session_id = ?1",
                params![ext],
            )?;
        } else {
            if Self::is_tombstoned_in(&tx, ext)? {
                return Ok(ImportOutcome {
                    skipped_reason: Some("deleted".to_string()),
                    ..Default::default()
                });
            }
            let linked: i64 = tx.query_row(
                "SELECT COUNT(*) FROM linked_external_sessions WHERE external_session_id = ?1",
                params![ext],
                |r| r.get(0),
            )?;
            if linked > 0 {
                return Ok(ImportOutcome {
                    skipped_reason: Some("linked".to_string()),
                    ..Default::default()
                });
            }
        }

        // Existing thread for this provider session (also finds threads created by older
        // builds, whose ids were a truncated form of the session id).
        let existing_tid: Option<String> = tx
            .query_row(
                "SELECT thread_id FROM chat_threads
                  WHERE external_session_id = ?1 AND source_agent = ?2
                  ORDER BY thread_id <> COALESCE((SELECT s.thread_id FROM imported_sources s
                    WHERE s.external_session_id = ?1), ''), created_at LIMIT 1",
                params![ext, input.source_agent],
                |r| r.get(0),
            )
            .optional()?;
        // The person corrected a message there, so the session and the chat went different ways.
        if let Some(chat) = &existing_tid {
            let has_left: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM chat_versions JOIN linked_external_sessions l
                    USING (thread_id) WHERE thread_id = ?1 AND l.external_session_id = ?2)",
                params![chat, ext],
                |r| r.get(0),
            )?;
            if has_left {
                return Ok(ImportOutcome {
                    skipped_reason: Some("linked".to_string()),
                    ..Default::default()
                });
            }
        }
        let created = existing_tid.is_none();
        let tid = match existing_tid {
            Some(t) => t,
            None => {
                // Never adopt a foreign thread that happens to own the candidate id.
                let mut candidate = input.thread_id.clone();
                let mut n = 2;
                while Self::get_thread_in(&tx, &candidate)?.is_some() {
                    candidate = format!("{}-{n}", input.thread_id);
                    n += 1;
                }
                candidate
            }
        };

        let newest_ts = Self::newest_time_in(&tx, &tid, input)?;
        let valid_ts = input.messages.iter().filter_map(|m| m.created_at.as_ref());
        let oldest_ts = valid_ts.min().cloned();

        let mut outcome = ImportOutcome {
            thread_id: Some(tid.clone()),
            created,
            mark: Some(digest),
            ..Default::default()
        };

        if created {
            let session_id = format!("sess-{tid}");
            Self::load_or_init_in_tx(&tx, &session_id)?;
            let mut folder = input.folder.clone();
            if let (Some(computer), Some(dir)) = (&input.computer, &input.working_dir) {
                folder = Self::far_folder_in_tx(&tx, &folder, dir, computer, &now)?.folder_name;
            } else {
                let dir = input.working_dir.as_deref();
                Self::upsert_project_folder_in_tx(&tx, &folder, dir, &now)?;
            }
            tx.execute(
                "INSERT INTO chat_threads (
                    thread_id, folder, working_dir, title, session_id, source_agent,
                    external_session_id, resume_cmd, subagent_count, created_at, updated_at,
                    computer, dir_binding
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                    CASE WHEN ?12 IS NULL THEN 'source' ELSE 'thread' END)",
                params![
                    tid,
                    folder,
                    input.working_dir,
                    input.title,
                    session_id,
                    input.source_agent,
                    ext,
                    input.resume_cmd,
                    input.subagent_count as i64,
                    oldest_ts.clone().unwrap_or_else(|| now.clone()),
                    newest_ts.clone().unwrap_or_else(|| now.clone()),
                    input.computer,
                ],
            )?;
        } else if Self::has_only_the_prompts_of(&tx, &tid, input)? {
            tx.commit()?;
            return Ok(ImportOutcome {
                thread_id: Some(tid),
                ..Default::default()
            });
        } else {
            // Legacy (pre-key) imported rows.
            let old = Self::old_messages_in(&tx, &tid)?;
            let total: i64 = tx.query_row(
                "SELECT COUNT(*) FROM chat_messages WHERE thread_id = ?1",
                params![tid],
                |r| r.get(0),
            )?;
            if !old.is_empty() && old.len() as i64 == total && has_them_all(input, &old) {
                tx.execute(
                    "DELETE FROM chat_messages WHERE thread_id = ?1",
                    params![tid],
                )?;
            }
            // Before the new messages get their places, so that the conversation is in order.
            for mid in Self::replaced_history_in(&tx, &tid, input)? {
                outcome.updated += tx.execute(
                    "DELETE FROM chat_messages WHERE message_id = ?1",
                    params![mid],
                )?;
            }
        }

        // Of an old message that came once more, the old one stays: it has its place before what was
        // written in Mirk after it.
        let mut is_moved = false;
        if !created {
            for m in Self::older_form_in(&tx, &tid, input)?.copied {
                outcome.updated += tx.execute(
                    "DELETE FROM chat_messages WHERE message_id = ?1",
                    params![m.copy],
                )?;
                tx.execute(
                    "UPDATE chat_messages SET external_message_key = ?2, content = ?3
                      WHERE message_id = ?1",
                    params![m.old, m.key, m.content],
                )?;
                is_moved = true;
            }
        }

        // Existing keyed messages: key -> (message_id, content).
        let mut known: HashMap<String, (String, String)> = HashMap::new();
        // Unclaimed legacy imported messages: (role, content) -> messages in their order.
        let mut legacy: HashMap<(String, String), Vec<OldMessage>> = HashMap::new();
        let whole = WholeSource::of(input);
        if !created {
            let mut stmt = tx.prepare(
                "SELECT external_message_key, message_id, content FROM chat_messages
                  WHERE thread_id = ?1 AND external_message_key IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![tid], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
            known = rows.collect::<rusqlite::Result<_>>()?;
            for m in Self::old_messages_in(&tx, &tid)? {
                let text = (m.role.clone(), said_in(&m.content));
                legacy.entry(text).or_default().push(m);
            }
        }

        let mut next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_messages WHERE thread_id = ?1",
            params![tid],
            |r| r.get(0),
        )?;
        for m in &input.messages {
            if let Some((mid, content)) = known.get(&m.key) {
                if *content != m.content {
                    tx.execute(
                        "UPDATE chat_messages SET content = ?2 WHERE message_id = ?1",
                        params![mid, m.content],
                    )?;
                    outcome.updated += 1;
                }
                continue;
            }
            let same = match legacy.is_empty() {
                true => None,
                false => legacy.get_mut(&(m.role.clone(), said_in(&m.content))),
            };
            if let Some(old) = same {
                let at = m.created_at.as_deref().and_then(time_in);
                let place = match (&whole, at) {
                    // The same words can be there more than once. One of another time goes below.
                    (Some(_), Some(at)) => old.iter().position(|old| old.at == Some(at)),
                    _ => (!old.is_empty()).then_some(0),
                };
                if let Some(place) = place {
                    let mid = old.remove(place).id;
                    tx.execute(
                        "UPDATE chat_messages SET external_message_key = ?2, content = ?3
                          WHERE message_id = ?1",
                        params![mid, m.key, m.content],
                    )?;
                    known.insert(m.key.clone(), (mid, m.content.clone()));
                    continue;
                }
            }
            Self::add_imported_message(&tx, &tid, next_seq, input, m, &now)?;
            known.insert(m.key.clone(), (m.message_id.clone(), m.content.clone()));
            next_seq += 1;
            outcome.appended += 1;
        }

        // A session scanned mid-turn leaves a "Tools run" placeholder for tools whose answer had
        // not been written yet. Once the answer arrives the importer folds those tools into it and
        // the placeholder's key is gone from the source. The same happens to messages from which
        // the person went back in the tool to write something else. Only what lies inside the span
        // that was read is dropped: a source trimmed at the front never loses old turns.
        if !created {
            outcome.updated += Self::drop_vanished(&tx, &tid, &input.messages, None)?;
            let gone = Self::older_form_in(&tx, &tid, input)?.gone;
            for m in &gone {
                outcome.updated += tx.execute(
                    "DELETE FROM chat_messages WHERE message_id = ?1",
                    params![m.id],
                )?;
            }
            let by_time = !gone.is_empty();
            if outcome.appended > 0 || is_moved || by_time {
                Self::follow_source_order(&tx, &tid, &input.messages, by_time)?;
            }
        }

        if !created {
            let (cur_title, cur_updated, cur_folder, cur_dir, binding) = tx.query_row(
                "SELECT title, updated_at, folder, working_dir, dir_binding
                 FROM chat_threads WHERE thread_id = ?1",
                params![tid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )?;
            // The title follows the source (e.g. a later `ai-title`) unless the person gave it one.
            let title = match chat_parts::is_named_in(&tx, &tid)? {
                true => cur_title,
                false => input.title.clone(),
            };
            let authored: i64 = tx.query_row(
                "SELECT COUNT(*) FROM chat_messages
                  WHERE thread_id = ?1 AND external_message_key IS NULL
                    AND (selection_reason IS NULL OR selection_reason NOT LIKE 'Imported from %')",
                params![tid],
                |r| r.get(0),
            )?;
            let new_updated = match (&newest_ts, authored > 0) {
                (Some(ts), true) => ts.max(&cur_updated).clone(),
                (Some(ts), false) => ts.clone(),
                (None, _) if outcome.appended + outcome.updated > 0 && authored == 0 => now.clone(),
                (None, _) => cur_updated.clone(),
            };
            // Older databases did not record who selected the path. Preserve a local
            // choice when the first scan that supplies a path disagrees with it.
            let binding = match (
                binding.as_deref(),
                input.working_dir.as_deref(),
                cur_dir.as_deref(),
            ) {
                (None, Some(source), Some(stored)) if stored != source => {
                    let follows_folder: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM project_folders WHERE folder_name = ?1 AND working_dir = ?2)",
                        params![cur_folder, stored],
                        |row| row.get(0),
                    )?;
                    Some(if follows_folder { "folder" } else { "thread" })
                }
                (None, Some(_), _) => Some("source"),
                (known, _, _) => known,
            };
            let attached = matches!(binding, Some("folder" | "thread"));
            let working_dir = if attached {
                cur_dir.as_deref()
            } else {
                input.working_dir.as_deref().or(cur_dir.as_deref())
            };
            let folder = if authored == 0 && !attached {
                &input.folder
            } else {
                &cur_folder
            };
            Self::upsert_project_folder_in_tx(&tx, folder, working_dir, &now)?;
            tx.execute(
                "UPDATE chat_threads
                    SET title = ?2, updated_at = ?3, resume_cmd = COALESCE(?4, resume_cmd),
                        subagent_count = ?5, working_dir = ?6, folder = ?7, dir_binding = ?8
                  WHERE thread_id = ?1",
                params![
                    tid,
                    title,
                    new_updated,
                    input.resume_cmd,
                    input.subagent_count as i64,
                    working_dir,
                    folder,
                    binding,
                ],
            )?;
            tx.execute(
                "INSERT INTO imported_sources (external_session_id, thread_id, source_agent, imported_title, last_imported_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(external_session_id) DO UPDATE SET
                    thread_id = excluded.thread_id, imported_title = excluded.imported_title,
                    last_imported_at = excluded.last_imported_at",
                params![ext, tid, input.source_agent, input.title, now],
            )?;
        } else {
            tx.execute(
                "INSERT INTO imported_sources (external_session_id, thread_id, source_agent, imported_title, last_imported_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(external_session_id) DO UPDATE SET
                    thread_id = excluded.thread_id, imported_title = excluded.imported_title,
                    last_imported_at = excluded.last_imported_at",
                params![ext, tid, input.source_agent, input.title, now],
            )?;
        }
        // The parser supplies the files from the current source transcript. Replace this
        // snapshot on rescan, including when a provider discarded an abandoned branch.
        tx.execute(
            "DELETE FROM imported_thread_files WHERE thread_id = ?1",
            [&tid],
        )?;
        if !input.touched_files.is_empty() {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO imported_thread_files (thread_id, file_path) VALUES (?1, ?2)",
            )?;
            for path in &input.touched_files {
                insert.execute(params![tid, path])?;
            }
        }
        let mark = Self::import_mark_in(&tx, &tid, digest)?;
        tx.commit()?;
        self.lock_import_marks()
            .insert((input.source_agent.clone(), ext.to_string()), mark);
        Ok(outcome)
    }

    pub fn imported_thread_files(&self, thread_id: &str) -> Result<Vec<String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT file_path FROM imported_thread_files WHERE thread_id = ?1 ORDER BY file_path",
        )?;
        let rows = stmt.query_map([thread_id], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deletes a thread and EVERYTHING derived from it: messages, tasks and external links
    /// (via `ON DELETE CASCADE`) plus the thread's session snapshot (which embeds prompts),
    /// its FIFO queue, its state transitions and its Arbiter audits. All in one transaction.
    pub fn delete_thread(&self, thread_id: &str) -> Result<()> {
        self.delete_chats(&[thread_id.to_string()])
    }

    /// Removes a chat that never got a message. Its session is not marked as deleted. `false`: the
    /// chat has one, or is gone already.
    pub fn forget_empty_thread(&self, thread_id: &str) -> Result<bool> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_empty: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_threads WHERE thread_id = ?1)
                AND NOT EXISTS(SELECT 1 FROM chat_messages WHERE thread_id = ?1)",
            params![thread_id],
            |r| r.get(0),
        )?;
        if is_empty {
            pins::goes_back_to_session(&tx, thread_id)?;
            Self::delete_thread_in_tx(&tx, thread_id, false)?;
            tx.commit()?;
            drop(guard);
            self.refresh_chat_parts()?;
        }
        Ok(is_empty)
    }

    /// Removes the chat of an imported session that is no conversation, unless the person went on in
    /// it. The session is not marked as deleted. Returns whether there was one.
    pub fn forget_import(&self, source_agent: &str, external_session_id: &str) -> Result<bool> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let chat: Option<String> = tx
            .query_row(
                "SELECT thread_id FROM chat_threads t
                  WHERE external_session_id = ?1 AND source_agent = ?2
                    AND NOT EXISTS (SELECT 1 FROM chat_messages m
                                     WHERE m.thread_id = t.thread_id
                                       AND m.external_message_key IS NULL)",
                params![external_session_id, source_agent],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(thread_id) = &chat {
            Self::delete_thread_in_tx(&tx, thread_id, false)?;
        }
        tx.commit()?;
        Ok(chat.is_some())
    }

    /// `tombstone`: remember the provider-side session ids behind the thread so the next history
    /// scan does not import them again (a user deletion). Disconnecting a provider passes `false`
    /// (the scan is gated by the provider connection instead).
    fn delete_thread_in_tx(tx: &Transaction<'_>, thread_id: &str, tombstone: bool) -> Result<()> {
        if tombstone {
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "INSERT OR IGNORE INTO deleted_external_sessions (external_session_id, deleted_at)
                 SELECT external_session_id, ?2 FROM chat_threads
                  WHERE thread_id = ?1 AND external_session_id IS NOT NULL
                 UNION
                 SELECT external_session_id, ?2 FROM linked_external_sessions WHERE thread_id = ?1",
                params![thread_id, now],
            )?;
            agent_sessions::keep_remote_names(tx, thread_id, &now)?;
        }
        pins::stays_with_main_chat(tx, thread_id)?;
        let session_id: Option<String> = tx
            .query_row(
                "SELECT session_id FROM chat_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()?;
        tx.execute(
            "DELETE FROM chat_threads WHERE thread_id = ?1",
            params![thread_id],
        )?;
        if let Some(session_id) = session_id {
            // Never drop a session another thread still points at.
            let shared: i64 = tx.query_row(
                "SELECT COUNT(*) FROM chat_threads WHERE session_id = ?1",
                params![&session_id],
                |r| r.get(0),
            )?;
            if shared == 0 {
                tx.execute(
                    "DELETE FROM pending_queue WHERE session_id = ?1",
                    params![&session_id],
                )?;
                tx.execute(
                    "DELETE FROM state_transitions WHERE session_id = ?1",
                    params![&session_id],
                )?;
                tx.execute(
                    "DELETE FROM arbiter_audits WHERE session_id = ?1",
                    params![&session_id],
                )?;
                tx.execute(
                    "DELETE FROM sessions WHERE session_id = ?1",
                    params![&session_id],
                )?;
            }
        }
        Ok(())
    }

    /// The chats of these tools: each one's id and the id of its session.
    pub fn chats_by_sources(&self, sources: &[&str]) -> Result<Vec<(String, String)>> {
        let guard = self.lock();
        let mut stmt = guard
            .prepare("SELECT thread_id, session_id FROM chat_threads WHERE source_agent = ?1")?;
        let mut out = Vec::new();
        for src in sources {
            let rows = stmt.query_map(params![src], |r| Ok((r.get(0)?, r.get(1)?)))?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Every chat of these tools from another computer, also those that no list shows.
    pub fn chats_of_computers(&self, sources: &[&str]) -> Result<Vec<ChatThreadSummary>> {
        let ids: Vec<(String, String)> = {
            let guard = self.lock();
            let mut stmt = guard.prepare(
                "SELECT thread_id, source_agent FROM chat_threads WHERE computer IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut chats = Vec::new();
        for (id, source) in ids {
            if sources.contains(&source.as_str()) {
                chats.extend(self.get_thread(&id)?);
            }
        }
        Ok(chats)
    }

    /// Deletes every thread imported from the given source agents (e.g. `claude_code`),
    /// including all derived session data (see [`Self::delete_thread`]).
    /// Returns the number of threads removed.
    pub fn delete_threads_by_sources(&self, sources: &[&str]) -> Result<usize> {
        self.delete_threads_by_sources_but(sources, &HashSet::new())
    }

    /// The same, except for the chats in `keep`.
    pub fn delete_threads_by_sources_but(
        &self,
        sources: &[&str],
        keep: &HashSet<String>,
    ) -> Result<usize> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed = 0usize;
        for src in sources {
            let ids: Vec<String> = {
                let mut stmt =
                    tx.prepare("SELECT thread_id FROM chat_threads WHERE source_agent = ?1")?;
                let rows = stmt.query_map(params![src], |r| r.get::<_, String>(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            for id in ids.iter().filter(|id| !keep.contains(*id)) {
                Self::delete_thread_in_tx(&tx, id, false)?;
                removed += 1;
            }
        }
        tx.commit()?;
        if removed > 0 {
            purge_freed_pages(&guard)?;
            drop(guard);
            self.refresh_chat_parts()?;
        }
        Ok(removed)
    }

    pub fn append_message(&self, msg: &ChatMessageRecord) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::insert_message(&tx, msg)?;
        tx.commit()?;
        Ok(())
    }

    /// Saves the observable result of one chat turn and claims its successor atomically.
    pub fn commit_chat_step(
        &self,
        session_id: &str,
        task: &ThreadTaskItem,
        msg: &ChatMessageRecord,
        event: SessionEvent,
        evaluate: impl FnOnce(&SessionMachine) -> ArbiterReport,
    ) -> Result<ChatStepCommit> {
        self.commit_chat_step_with_key(session_id, task, msg, None, event, evaluate)
    }

    /// Like [`Self::commit_chat_step`], for an answer that is also read from the source of the
    /// chat. `key` is its name there: when the chat has it already, no second one is written.
    pub fn commit_chat_step_with_key(
        &self,
        session_id: &str,
        task: &ThreadTaskItem,
        msg: &ChatMessageRecord,
        key: Option<&str>,
        event: SessionEvent,
        evaluate: impl FnOnce(&SessionMachine) -> ArbiterReport,
    ) -> Result<ChatStepCommit> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let active_chat = machine
            .active_task
            .as_ref()
            .filter(|active| active.task_id == task.task_id)
            .and_then(|active| active.chat.as_ref());
        anyhow::ensure!(
            active_chat.is_some_and(|chat| chat.thread_id == task.thread_id)
                && msg.thread_id == task.thread_id,
            "This chat turn is no longer the active task"
        );
        if let Some(active) = &mut machine.active_task {
            active.unsaved_answer = None;
        }

        if !Self::has_message_with_key(&tx, &msg.thread_id, key)? {
            Self::insert_message(&tx, msg)?;
            tx.execute(
                "UPDATE chat_messages SET external_message_key = ?2 WHERE message_id = ?1",
                params![msg.message_id, key],
            )?;
        }
        Self::write_chat_task(&tx, task)?;
        let needs_verification = matches!(event, SessionEvent::ExecutionFinished { .. });
        let transition = Self::apply_and_settle_in_tx(&tx, machine, event)?;
        let verification = if needs_verification {
            let report = evaluate(&transition.session);
            Self::insert_arbiter_audit(&tx, session_id, &report)?;
            let verdict = if task.status == NEEDS_CHANGES {
                let known = msg.arbiter.as_ref().map(|verdict| verdict.summary.clone());
                SessionEvent::ChangesNeeded {
                    reason: known.unwrap_or_else(|| "the work was not accepted".into()),
                }
            } else {
                SessionEvent::VerificationPassed {
                    arbiter_score: report.total_score,
                    needs_human_approval: false,
                    summary:
                        "Provider reply received and saved; verified the session transition only"
                            .into(),
                }
            };
            let verified = Self::apply_and_settle_in_tx(&tx, transition.session.clone(), verdict)?;
            Some((report, verified))
        } else {
            None
        };
        let final_state = verification
            .as_ref()
            .map_or(transition.session.state, |(_, verified)| {
                verified.session.state
            });
        anyhow::ensure!(
            matches!(
                (task.status.as_str(), final_state),
                ("completed", SessionState::Completed)
                    | (NEEDS_CHANGES, SessionState::NeedsChanges)
                    | ("failed", SessionState::Failed)
                    | ("waiting_approval", SessionState::WaitingApproval)
            ),
            "Chat task status disagrees with the session outcome"
        );
        tx.commit()?;
        Ok(ChatStepCommit {
            transition,
            verification,
        })
    }

    fn insert_message(tx: &Transaction<'_>, msg: &ChatMessageRecord) -> Result<()> {
        // Serialize first: a JSON failure must abort the write, not silently store NULL.
        let diff_json = msg
            .code_diff
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("failed to serialize code_diff")?;
        let handoff_json = msg
            .handoff
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("failed to serialize handoff")?;
        let arbiter_json = msg
            .arbiter
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("failed to serialize arbiter")?;
        let pictures = (!msg.pictures.is_empty()).then(|| serde_json::to_string(&msg.pictures));
        let pictures_json = pictures
            .transpose()
            .context("failed to serialize pictures")?;
        // Whoever saves an answer only names its task. The numbers are counted here.
        let work = msg.work.as_ref();
        let work = work.map(|work| {
            let by_mirk = work.by_mirk.clone();
            turn_steps::count(tx, &msg.thread_id, &work.task)
                .map(|counted| AnswerWork { by_mirk, ..counted })
        });
        let work = work.transpose()?;
        let work_json = work.as_ref().map(serde_json::to_string).transpose()?;
        let planning = msg.planning.as_ref().map(serde_json::to_string);
        let planning_json = planning.transpose()?;

        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_messages WHERE thread_id = ?1",
            params![msg.thread_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO chat_messages (
                message_id, thread_id, seq, role, content, model_slug, model_name,
                effort, selection_reason, saved_tokens_pct, code_diff_json, handoff_json,
                arbiter_json, needs_approval, created_at, pictures_json, work_json, planning_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18)",
            params![
                msg.message_id,
                msg.thread_id,
                next_seq,
                msg.role,
                msg.content,
                msg.model_slug,
                msg.model_name,
                msg.effort,
                msg.selection_reason,
                msg.saved_tokens_pct,
                diff_json,
                handoff_json,
                arbiter_json,
                i32::from(msg.needs_approval),
                msg.created_at,
                pictures_json,
                work_json,
                planning_json,
            ],
        )?;
        if let Some(work) = &work {
            turn_files::tell_answer(tx, &msg.thread_id, &work.task)?;
        }
        tx.execute(
            "UPDATE chat_threads SET updated_at = ?2, handoff_from = COALESCE(?3, handoff_from)
             WHERE thread_id = ?1",
            params![
                msg.thread_id,
                Utc::now().to_rfc3339(),
                msg.handoff.as_ref().map(|h| h.from_source.as_str()),
            ],
        )?;
        Ok(())
    }

    pub fn list_messages(&self, thread_id: &str) -> Result<Vec<ChatMessageRecord>> {
        Self::messages_in(&self.lock(), thread_id, None)
    }

    /// The names of all pictures that a message of the chat names, sent or still waiting.
    pub fn pictures_in(&self, thread_id: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        // The waiting ones first: one that begins meanwhile is found among the sent ones.
        if let Some(thread) = self.get_thread(thread_id)? {
            let session = self.get_or_create_session(&thread.session_id)?;
            let active = session.active_task.and_then(|task| task.chat);
            let waiting = session
                .pending_queue
                .into_iter()
                .filter_map(|next| next.chat);
            names.extend(waiting.chain(active).flat_map(|chat| chat.pictures()));
        }
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT pictures_json FROM all_chat_messages
             WHERE thread_id = ?1 AND pictures_json IS NOT NULL",
        )?;
        let lists = stmt.query_map(params![thread_id], |r| r.get::<_, String>(0))?;
        for list in lists {
            names.extend(serde_json::from_str::<Vec<String>>(&list?)?);
        }
        Ok(names)
    }

    /// The last so many messages.
    pub fn last_messages(&self, thread_id: &str, count: usize) -> Result<LastMessages> {
        let mut guard = self.lock();
        let view = guard.transaction()?;
        let all: i64 = view.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )?;
        let mut messages = Self::messages_in(&view, thread_id, Some(count))?;
        let plans = Self::plans_of(&view, thread_id)?;
        for message in &mut messages {
            message.plan_state = plans.get(&message.message_id).copied();
        }
        Ok(LastMessages {
            messages,
            all: all as usize,
            plans,
        })
    }

    /// What became of each plan of the chat. Few chats have one.
    fn plans_of(conn: &Connection, thread_id: &str) -> Result<BTreeMap<String, PlanState>> {
        let first: Option<i64> = conn.query_row(
            "SELECT MIN(seq) FROM chat_messages WHERE thread_id = ?1 AND planning_json IS NOT NULL",
            [thread_id],
            |row| row.get(0),
        )?;
        let Some(first) = first else {
            return Ok(BTreeMap::new());
        };
        let mut stmt = conn.prepare_cached(
            "SELECT message_id, role, planning_json FROM chat_messages
              WHERE thread_id = ?1 AND seq >= ?2 AND selection_reason IS NOT ?3 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![thread_id, first, READ_DURING_ANSWER], |row| {
            let mark = row.get::<_, Option<String>>(2)?;
            let mark = mark.and_then(|mark| serde_json::from_str::<PlanMark>(&mark).ok());
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, mark))
        })?;
        let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let states = plan_states(rows.iter().map(|(id, role, mark)| Marked {
            id,
            is_person: role == "user",
            mark: mark.as_ref(),
        }));
        let states = states.into_iter();
        Ok(states.map(|(id, state)| (id.to_string(), state)).collect())
    }

    fn messages_in(
        conn: &Connection,
        thread_id: &str,
        last: Option<usize>,
    ) -> Result<Vec<ChatMessageRecord>> {
        // SQLite takes a negative limit for none.
        let limit = last.map_or(-1, |last| last as i64);
        Self::messages_from(
            conn,
            "chat_messages WHERE thread_id = ?1 ORDER BY seq DESC LIMIT ?2",
            params![thread_id, limit],
        )
    }

    /// `place`: a table like that of the messages, and which of its rows.
    fn messages_from(
        conn: &Connection,
        place: &str,
        values: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<ChatMessageRecord>> {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT * FROM (
                SELECT message_id, thread_id, seq, role, content, model_slug, model_name,
                    effort, selection_reason, saved_tokens_pct, code_diff_json, handoff_json,
                    arbiter_json, needs_approval, created_at, pictures_json, work_json,
                    planning_json
                FROM {place}
             ) ORDER BY seq ASC"
        ))?;
        let rows = stmt.query_map(values, |row| {
            let diff_str: Option<String> = row.get(10)?;
            let code_diff = diff_str
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| json_column_error(10, e))?;
            let handoff_str: Option<String> = row.get(11)?;
            let handoff = handoff_str
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| json_column_error(11, e))?;
            let arbiter_str: Option<String> = row.get(12)?;
            let arbiter = arbiter_str
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| json_column_error(12, e))?;
            let pictures = row.get::<_, Option<String>>(15)?;
            let pictures = pictures.map(|s| serde_json::from_str(&s)).transpose();
            let work = row.get::<_, Option<String>>(16)?;
            let work = work.map(|s| serde_json::from_str(&s)).transpose();
            let planning = row.get::<_, Option<String>>(17)?;
            let planning = planning.map(|s| serde_json::from_str(&s)).transpose();
            Ok(ChatMessageRecord {
                message_id: row.get(0)?,
                thread_id: row.get(1)?,
                seq: row.get::<_, i64>(2)? as u64,
                role: row.get(3)?,
                content: row.get(4)?,
                model_slug: row.get(5)?,
                model_name: row.get(6)?,
                effort: row.get(7)?,
                selection_reason: row.get(8)?,
                saved_tokens_pct: row.get(9)?,
                code_diff,
                handoff,
                arbiter,
                pictures: pictures
                    .map_err(|e| json_column_error(15, e))?
                    .unwrap_or_default(),
                work: work.map_err(|e| json_column_error(16, e))?,
                planning: planning.map_err(|e| json_column_error(17, e))?,
                plan_state: None,
                needs_approval: row.get::<_, i32>(13)? != 0,
                created_at: row.get(14)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Self::tell_plan_states(&mut out);
        Ok(out)
    }

    /// What became of the plans in these messages. The last ones may be missing.
    pub fn tell_plan_states(messages: &mut [ChatMessageRecord]) {
        let talk = messages.iter().filter(|message| {
            // It belongs to the message before it.
            message.selection_reason.as_deref() != Some(READ_DURING_ANSWER)
        });
        let states: HashMap<String, PlanState> = plan_states(talk.map(|message| Marked {
            id: &message.message_id,
            is_person: message.role == "user",
            mark: message.planning.as_ref(),
        }))
        .into_iter()
        .map(|(id, state)| (id.to_string(), state))
        .collect();
        for message in messages.iter_mut().filter(|_| !states.is_empty()) {
            message.plan_state = states.get(&message.message_id).copied();
        }
    }

    pub fn replace_thread_tasks(&self, thread_id: &str, tasks: &[ThreadTaskItem]) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM thread_tasks WHERE thread_id = ?1",
            params![thread_id],
        )?;
        for t in tasks {
            tx.execute(
                "INSERT INTO thread_tasks (task_id, thread_id, step_index, title, status, model_name, effort)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    t.task_id,
                    thread_id,
                    t.step_index as i64,
                    t.title,
                    t.status,
                    t.model_name,
                    t.effort,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Keeps a chat turn's task id and position stable across approval and execution.
    pub fn upsert_chat_task(&self, task: &ThreadTaskItem) -> Result<()> {
        Self::write_chat_task(&self.lock(), task)
    }

    fn write_chat_task(conn: &Connection, task: &ThreadTaskItem) -> Result<()> {
        conn.execute(
            "INSERT INTO thread_tasks (task_id, thread_id, step_index, title, status, model_name, effort)
             SELECT ?1, ?2, COALESCE(MAX(step_index), 0) + 1, ?3, ?4, ?5, ?6
             FROM thread_tasks WHERE thread_id = ?2
             ON CONFLICT(task_id) DO UPDATE SET status = excluded.status,
                 model_name = excluded.model_name, effort = excluded.effort",
            params![task.task_id, task.thread_id, task.title, task.status, task.model_name, task.effort],
        )?;
        Ok(())
    }

    fn resolve_chat_approval(tx: &Transaction<'_>, task_id: &str, status: &str) -> Result<()> {
        tx.execute(
            "UPDATE chat_messages SET needs_approval = 0 WHERE message_id = ?1",
            [format!("gate-{task_id}")],
        )?;
        tx.execute(
            "UPDATE thread_tasks SET status = ?2 WHERE task_id = ?1",
            params![task_id, status],
        )?;
        Ok(())
    }

    /// `false` when there is no such step (any more).
    pub fn update_task_status(&self, task_id: &str, status: &str) -> Result<bool> {
        let guard = self.lock();
        let changed = guard.execute(
            "UPDATE thread_tasks SET status = ?2 WHERE task_id = ?1",
            params![task_id, status],
        )?;
        Ok(changed == 1)
    }

    pub fn delete_task(&self, task_id: &str) -> Result<Option<String>> {
        let guard = self.lock();
        let thread_id: Option<String> = guard
            .query_row(
                "SELECT thread_id FROM thread_tasks WHERE task_id = ?1",
                params![task_id],
                |r| r.get(0),
            )
            .optional()?;
        if thread_id.is_some() {
            guard.execute(
                "DELETE FROM thread_tasks WHERE task_id = ?1",
                params![task_id],
            )?;
        }
        Ok(thread_id)
    }

    /// Removes every step nothing will happen to any more.
    pub fn clear_completed_tasks(&self, thread_id: &str) -> Result<usize> {
        let guard = self.lock();
        let deleted = guard.execute(
            "DELETE FROM thread_tasks WHERE thread_id = ?1
               AND status IN ('completed', 'failed', 'cancelled')",
            params![thread_id],
        )?;
        Ok(deleted)
    }

    pub fn list_thread_tasks(&self, thread_id: &str) -> Result<Vec<ThreadTaskItem>> {
        Self::thread_tasks_in(&self.lock(), thread_id)
    }

    fn thread_tasks_in(conn: &Connection, thread_id: &str) -> Result<Vec<ThreadTaskItem>> {
        let mut stmt = conn.prepare(
            "SELECT task_id, thread_id, step_index, title, status, model_name, effort
             FROM thread_tasks
             WHERE thread_id = ?1
             ORDER BY step_index ASC",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| {
            Ok(ThreadTaskItem {
                task_id: row.get(0)?,
                thread_id: row.get(1)?,
                step_index: row.get::<_, i64>(2)? as usize,
                title: row.get(3)?,
                status: row.get(4)?,
                model_name: row.get(5)?,
                effort: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_or_create_session(&self, session_id: &str) -> Result<SessionMachine> {
        let mut guard = self.lock();
        let existing: Option<String> = guard
            .query_row(
                "SELECT snapshot_json FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(json) = existing {
            return serde_json::from_str(&json)
                .with_context(|| format!("corrupt snapshot for session {session_id}"));
        }
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let machine = Self::load_or_init_in_tx(&tx, session_id)?;
        tx.commit()?;
        Ok(machine)
    }

    /// Lists the most recent sessions. A corrupt snapshot is skipped (and reported on stderr)
    /// instead of making the whole listing fail.
    pub fn list_sessions(&self) -> Result<Vec<SessionMachine>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT session_id, snapshot_json FROM sessions ORDER BY updated_at DESC LIMIT 100",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (id, json) = r?;
            match serde_json::from_str(&json) {
                Ok(machine) => out.push(machine),
                Err(e) => eprintln!("mirk-store: skipping corrupt snapshot for session {id}: {e}"),
            }
        }
        Ok(out)
    }

    pub fn submit_command(
        &self,
        session_id: &str,
        task_id: &str,
        prompt: &str,
        origin: ClientOrigin,
        requires_approval_on_commit: bool,
    ) -> Result<(SessionMachine, DispatchOutcome)> {
        self.submit_with_chat(
            session_id,
            task_id,
            prompt,
            origin,
            requires_approval_on_commit,
            None,
        )
    }

    /// Recovers sessions left locked or holding stale `pending_queue` commands after an application
    /// close, crash, or operating system reboot. Nothing of that runs now: the person may not want
    /// it any more, so the chat says what did not run.
    pub fn recover_interrupted_sessions_on_boot(&self) -> Result<usize> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT session_id, snapshot_json FROM sessions")?;
            let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            mapped.collect::<rusqlite::Result<_>>()?
        };
        turn_steps::end_lost(&tx)?;

        let mut recovered = 0usize;
        for (session_id, json) in rows {
            let Ok(mut machine) = serde_json::from_str::<SessionMachine>(&json) else {
                continue;
            };
            if !machine.state.is_locked() && machine.pending_queue.is_empty() {
                continue;
            }

            let prev_hist_len = machine.history.len();
            let from = machine.state;
            let cleared_queue = machine.pending_queue.len();

            tx.execute(
                "UPDATE chat_messages SET needs_approval = 0
                 WHERE needs_approval != 0
                   AND thread_id IN (SELECT thread_id FROM chat_threads WHERE session_id = ?1)",
                params![session_id],
            )?;
            tx.execute(
                "UPDATE thread_tasks
                 SET status = CASE WHEN status = 'waiting_approval' THEN 'cancelled' ELSE 'failed' END
                 WHERE status IN ('in_progress', 'pending', 'waiting_approval')
                   AND thread_id IN (SELECT thread_id FROM chat_threads WHERE session_id = ?1)",
                params![session_id],
            )?;

            Self::note_lost_chat_work(&tx, &machine)?;
            machine.active_task = None;
            machine.pending_queue.clear();
            machine.verification_attempts = 0;
            machine.unverified_escalation = false;
            machine.state = SessionState::Idle;
            machine.transition_seq += 1;
            machine.history.push(TransitionRecord {
                seq: machine.transition_seq,
                from,
                to: SessionState::Idle,
                event_name: "BootRecoveryReset".to_string(),
                note: format!(
                    "Recovered interrupted session ({}) and cleared {} stale queued command(s) after restart",
                    from.as_str(),
                    cleared_queue
                ),
                timestamp: Utc::now(),
            });

            Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
            recovered += 1;
        }

        tx.commit()?;
        Ok(recovered)
    }

    /// Writes into the chat what a restart interrupted: a running turn is never replayed (it may
    /// have changed files already), and queued messages would otherwise vanish with their text.
    fn note_lost_chat_work(tx: &Transaction<'_>, machine: &SessionMachine) -> Result<()> {
        let note = |mut note: ChatMessageRecord| {
            let id = note.message_id;
            // A message can be sent again under its old id and be interrupted once more.
            let (mut free, mut place) = (id.clone(), 1);
            while Self::is_taken(tx, &free)? {
                place += 1;
                free = format!("{id}-{place}");
            }
            note.message_id = free;
            Self::insert_message(tx, &note)
        };
        let thread_exists = |thread_id: &str| Self::has_thread(tx, thread_id);
        // A task that is over is only there because messages wait behind it.
        let lost = machine.active_task.as_ref();
        let lost = lost.filter(|_| !machine.state.is_terminal_cycle_end());
        if let Some((task, chat)) = lost.and_then(|t| t.chat.as_ref().map(|c| (t, c))) {
            if thread_exists(&chat.thread_id)? {
                // Taken from the queue while Mirk was closing, but not started.
                let never_started = machine.state == SessionState::Planning && !chat.claimed;
                // A turn that had begun may not have come to saving the message either.
                let has_begun = Self::has_prompt_of(tx, &task.task_id)?;
                if !has_begun {
                    let id = format!("restart-{}", task.task_id);
                    note(Self::prompt_of(chat, id, &task.prompt))?;
                }
                Self::start_was_cut(tx, &task.task_id)?;
                let unsaved = task.unsaved_answer.clone();
                let unsaved: Option<ChatMessageRecord> = unsaved
                    .and_then(|answer| serde_json::from_value(answer).ok())
                    .filter(|answer: &ChatMessageRecord| answer.thread_id == chat.thread_id);
                let handoff = chat.request["handoff"] == true;
                // `Some(true)`: the cloud agent has exactly this message. `Some(false)`: a cloud chat
                // whose message was still waiting here.
                let cloud_has_it: Option<bool> = tx
                    .query_row(
                        "SELECT run_id IS NOT NULL AND task_id IS ?2 FROM cloud_threads
                          WHERE thread_id = ?1",
                        params![chat.thread_id, task.task_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .filter(|_| !handoff);
                let is_remote = Self::get_thread_in(tx, &chat.thread_id)?
                    .is_some_and(|thread| thread.source_agent == CLAUDE_REMOTE);
                let may_have_work = has_begun
                    && !never_started
                    && cloud_has_it.is_none()
                    && machine.state != SessionState::WaitingApproval;
                let text = if never_started {
                    "Mirk was closed before this message was started, so it did not run. Send it again to run it."
                } else if machine.state == SessionState::WaitingApproval {
                    "Mirk was closed while this request was waiting for your approval, so it did not run. Send it again to run it."
                } else if cloud_has_it == Some(false) {
                    "Mirk was closed before this message reached the cloud agent. Send it again to run it."
                } else if cloud_has_it == Some(true) && is_remote {
                    "Mirk was closed before the answer came. Claude has probably received this message and goes on without Mirk, so do not send it again. The answer of a cloud session appears here as soon as it is written."
                } else if cloud_has_it == Some(true) {
                    "Mirk was closed before the cloud agent had answered. The task may still be running there, so do not send the message again. Check it on the agent's own page."
                } else {
                    "Mirk was closed while this reply was being written. Files may already have been changed. Send the request again to continue."
                };
                match unsaved {
                    // It says itself that Mirk was closed.
                    Some(answer) => Self::insert_message(tx, &answer)?,
                    None => note(ChatMessageRecord {
                        work: may_have_work.then(|| AnswerWork::of(&task.task_id)),
                        ..Self::note_of(
                            &chat.thread_id,
                            format!("error-restart-{}", task.task_id),
                            "assistant",
                            text.to_string(),
                        )
                    })?,
                }
            }
        }
        for queued in &machine.pending_queue {
            let Some(chat) = queued.chat.as_ref() else {
                continue;
            };
            if !thread_exists(&chat.thread_id)? {
                continue;
            }
            let id = format!("restart-{}", queued.task_id);
            note(Self::prompt_of(chat, id, &queued.prompt))?;
            note(Self::note_of(
                &chat.thread_id,
                format!("error-restart-{}", queued.task_id),
                "assistant",
                match queued.handed {
                    true => "Mirk was closed when the agent already had this message but had not read it yet. Look at the answer above before you send it again.",
                    false => "This message was still in the queue when Mirk was closed, so it did not run. Send it again to run it.",
                }
                .to_string(),
            ))?;
        }
        Ok(())
    }

    /// What the person wrote, with its pictures.
    fn prompt_of(chat: &ChatTurn, message_id: String, prompt: &str) -> ChatMessageRecord {
        ChatMessageRecord {
            pictures: chat.pictures(),
            // The person who sends it again still wants a plan first.
            planning: chat.plans().then_some(PlanMark::Asked),
            ..Self::note_of(&chat.thread_id, message_id, "user", prompt.to_string())
        }
    }

    /// A chat row without the details of a model's answer.
    pub fn note_of(
        thread_id: &str,
        message_id: String,
        role: &str,
        content: String,
    ) -> ChatMessageRecord {
        ChatMessageRecord {
            message_id,
            thread_id: thread_id.to_string(),
            seq: 0,
            role: role.to_string(),
            content,
            model_slug: None,
            model_name: (role == "assistant").then(|| "Mirk".to_string()),
            effort: None,
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: None,
            pictures: Vec::new(),
            work: None,
            planning: None,
            plan_state: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        }
    }

    fn has_thread(tx: &Transaction<'_>, thread_id: &str) -> Result<bool> {
        Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_threads WHERE thread_id = ?1)",
            params![thread_id],
            |r| r.get(0),
        )?)
    }

    fn is_taken(tx: &Transaction<'_>, message_id: &str) -> Result<bool> {
        Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM all_chat_messages WHERE message_id = ?1)",
            params![message_id],
            |r| r.get(0),
        )?)
    }

    /// Whether the chat has the message that this task answers.
    fn has_prompt_of(tx: &Transaction<'_>, task_id: &str) -> Result<bool> {
        Self::is_taken(tx, &format!("user-{task_id}"))
    }

    /// Whether the session works on this task, has it in the queue, or a chat has its message.
    pub fn knows_task(&self, session_id: &str, task_id: &str) -> Result<bool> {
        let mut guard = self.lock();
        let tx = guard.transaction()?;
        let machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let active = machine.active_task.iter().map(|task| &task.task_id);
        let mut known = active.chain(machine.pending_queue.iter().map(|next| &next.task_id));
        Ok(known.any(|id| id == task_id) || Self::has_prompt_of(&tx, task_id)?)
    }

    /// Cancels/unlocks the active turn on `session_id` (optionally clearing `pending_queue`),
    /// returning the updated machine and the next FIFO command if `clear_queue == false` and
    /// queued work was promoted into `PLANNING`.
    ///
    /// `answer`: a task and what it had written when it was stopped. It is saved only when that
    /// task has not saved its own answer in the meantime.
    pub fn force_reset_session(
        &self,
        session_id: &str,
        clear_queue: bool,
        reason: &str,
        answer: Option<(&str, &ChatMessageRecord)>,
    ) -> Result<(SessionMachine, Option<(PendingCommand, TransitionRecord)>)> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        Self::reset_in_tx(&tx, &mut machine, clear_queue, reason, answer)?;
        let promoted = machine.drain_next_queued_if_ready()?;
        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok((machine, promoted))
    }

    /// The person wants the messages to go on that waited for them. Nothing is stopped for it: while
    /// something runs they come after it.
    pub fn run_held(
        &self,
        session_id: &str,
    ) -> Result<(SessionMachine, Option<(PendingCommand, TransitionRecord)>)> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        machine.release_queue();
        let promoted = match machine.state.is_locked() {
            true => None,
            false => machine.drain_next_queued_if_ready()?,
        };
        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok((machine, promoted))
    }

    /// Stops what runs, and the messages that wait go on waiting until the person says so.
    pub fn stop_and_pause(
        &self,
        session_id: &str,
        reason: &str,
        answer: Option<(&str, &ChatMessageRecord)>,
    ) -> Result<SessionMachine> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        machine.hold_queue();
        Self::reset_in_tx(&tx, &mut machine, false, reason, answer)?;
        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok(machine)
    }

    /// Ends what runs in the session. Nothing of the queue begins.
    fn reset_in_tx(
        tx: &Transaction<'_>,
        machine: &mut SessionMachine,
        clear_queue: bool,
        reason: &str,
        answer: Option<(&str, &ChatMessageRecord)>,
    ) -> Result<()> {
        // Stopped so early that the turn has not saved the person's message yet.
        if let Some(task) = machine.active_task.as_ref() {
            if let Some(chat) = &task.chat {
                if Self::has_thread(tx, &chat.thread_id)?
                    && !Self::has_prompt_of(tx, &task.task_id)?
                {
                    let id = format!("user-{}", task.task_id);
                    Self::insert_message(tx, &Self::prompt_of(chat, id, &task.prompt))?;
                }
            }
        }
        let active = machine.active_task.as_ref();
        if let Some(active) = active.filter(|_| machine.state.is_locked()) {
            let chat = active.chat.as_ref();
            let is_of_chat = |message: &ChatMessageRecord| {
                chat.is_some_and(|chat| chat.thread_id == message.thread_id)
            };
            let given = answer.filter(|(task_id, _)| active.task_id == *task_id);
            let given = given.map(|(_, message)| message).cloned();
            let answer = match given.filter(is_of_chat) {
                Some(message) => Some(message),
                // Stopped before, for something that did not happen then.
                None => {
                    let unsaved = active.unsaved_answer.clone();
                    let unsaved = unsaved.map(serde_json::from_value).transpose()?;
                    unsaved.filter(is_of_chat)
                }
            };
            if let Some(message) = answer {
                Self::insert_message(tx, &message)?;
            }
        }
        if let Some(task) = machine.active_task.as_ref() {
            if machine.state.is_locked() {
                Self::start_was_cut(tx, &task.task_id)?;
            }
        }
        let session_id = &machine.session_id;
        tx.execute(
            "UPDATE chat_messages SET needs_approval = 0
             WHERE needs_approval != 0
               AND thread_id IN (SELECT thread_id FROM chat_threads WHERE session_id = ?1)",
            params![session_id],
        )?;
        if let Some(active) = &machine.active_task {
            let step_pattern = format!("{}-step-%", active.task_id);
            tx.execute(
                "UPDATE thread_tasks SET status = 'cancelled'
                 WHERE (task_id = ?1 OR task_id LIKE ?2)
                   AND status IN ('in_progress', 'pending', 'waiting_approval')",
                params![active.task_id, step_pattern],
            )?;
        }
        tx.execute(
            "UPDATE thread_tasks SET status = 'cancelled'
             WHERE status IN ('in_progress', 'waiting_approval')
               AND thread_id IN (SELECT thread_id FROM chat_threads WHERE session_id = ?1)",
            params![session_id],
        )?;

        if clear_queue {
            machine.pending_queue.clear();
        }
        let from = machine.state;
        if from != SessionState::Idle || machine.active_task.is_some() || clear_queue {
            machine.active_task = None;
            machine.verification_attempts = 0;
            machine.unverified_escalation = false;
            machine.state = SessionState::Idle;
            machine.transition_seq += 1;
            machine.history.push(TransitionRecord {
                seq: machine.transition_seq,
                from,
                to: SessionState::Idle,
                event_name: "SessionReset".to_string(),
                note: reason.to_string(),
                timestamp: Utc::now(),
            });
        }
        Ok(())
    }

    /// The work on a plan was cut off, so the plan can be started again.
    fn start_was_cut(tx: &Transaction<'_>, task_id: &str) -> Result<()> {
        tx.execute(
            "UPDATE chat_messages SET planning_json = json_set(planning_json, '$.cut', json('true'))
              WHERE message_id = ?1 AND json_extract(planning_json, '$.is') = 'started'",
            [format!("user-{task_id}")],
        )?;
        Ok(())
    }

    /// The same after the turn ended in a way that Mirk did not expect.
    pub fn note_cut_start(&self, task_id: &str) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::start_was_cut(&tx, task_id)?;
        Ok(tx.commit()?)
    }

    /// Keeps what the running answer of `task_id` has shown, so that the next start can write it into
    /// the chat if Mirk ends before the answer is saved. It is gone with the task.
    pub fn keep_unsaved_answer(
        &self,
        session_id: &str,
        task_id: &str,
        answer: &ChatMessageRecord,
    ) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let runs = machine.state.is_locked();
        let task = machine.active_task.as_mut();
        let Some(task) = task.filter(|task| runs && task.task_id == task_id) else {
            return Ok(());
        };
        task.unsaved_answer = Some(serde_json::to_value(answer)?);
        Self::persist_machine_and_deltas(&tx, &machine, machine.history.len())?;
        tx.commit()?;
        Ok(())
    }

    /// Changes the waiting messages of a session. `None`: `change` found nothing to do.
    fn change_queue(
        &self,
        session_id: &str,
        change: impl FnOnce(&Transaction<'_>, &mut VecDeque<PendingCommand>) -> Result<bool>,
    ) -> Result<Option<SessionMachine>> {
        self.change_session(session_id, |tx, machine| {
            change(tx, &mut machine.pending_queue)
        })
    }

    fn change_session(
        &self,
        session_id: &str,
        change: impl FnOnce(&Transaction<'_>, &mut SessionMachine) -> Result<bool>,
    ) -> Result<Option<SessionMachine>> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        if !change(&tx, &mut machine)? {
            return Ok(None);
        }
        Self::persist_machine_and_deltas(&tx, &machine, machine.history.len())?;
        tx.commit()?;
        Ok(Some(machine))
    }

    /// Notes whether the working tool has a waiting message. Those that it has come before all
    /// others. `None`: the message does not wait any more.
    pub fn set_handed(
        &self,
        session_id: &str,
        task_id: &str,
        handed: bool,
    ) -> Result<Option<SessionMachine>> {
        self.change_queue(session_id, |_, queue| {
            let at = queue.iter().position(|next| next.task_id == task_id);
            let Some(mut next) = at.and_then(|at| queue.remove(at)) else {
                return Ok(false);
            };
            next.handed = handed;
            let first = queue.iter().take_while(|next| next.handed).count();
            queue.insert(first, next);
            Ok(true)
        })
    }

    /// The tool is done, so nobody has the messages any more that it did not read. `None`: there is
    /// no such message.
    pub fn take_back_handed(&self, session_id: &str) -> Result<Option<SessionMachine>> {
        self.change_queue(session_id, |_, queue| {
            let mut handed = queue.iter_mut().filter(|next| next.handed).peekable();
            let is_any = handed.peek().is_some();
            handed.for_each(|next| next.handed = false);
            Ok(is_any)
        })
    }

    /// The working tool has read a waiting message, so it belongs to the running answer: it leaves
    /// the queue and stands in the chat, or neither. `None`: it does not wait any more, so it runs on
    /// its own or was taken out.
    pub fn waiting_message_was_read(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<Option<SessionMachine>> {
        self.change_queue(session_id, |tx, queue| {
            let Some(at) = queue.iter().position(|next| next.task_id == task_id) else {
                return Ok(false);
            };
            let Some(next) = queue.remove(at) else {
                return Ok(false);
            };
            let Some(chat) = &next.chat else {
                return Ok(false);
            };
            let message_id = format!("user-{task_id}");
            if !Self::is_taken(tx, &message_id)? {
                let mut message = Self::prompt_of(chat, message_id, &next.prompt);
                message.selection_reason = Some(READ_DURING_ANSWER.to_string());
                Self::insert_message(tx, &message)?;
            }
            Ok(true)
        })
    }

    /// The person wants the working tool to get this message at once, before all others that wait.
    /// `None`: it does not wait any more, or the tool has it already.
    pub fn send_waiting_now(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<Option<SessionMachine>> {
        self.change_session(session_id, |_, machine| {
            // Only what runs can take it, and no work slips into a plan.
            let listens = machine.state.is_locked().then(|| machine.plans());
            let queue = &mut machine.pending_queue;
            let at = queue.iter().position(|next| next.queue_id == queue_id);
            let Some(mut next) = at.and_then(|at| queue.remove(at)) else {
                return Ok(false);
            };
            if next.handed {
                return Ok(false);
            }
            if let Some(chat) = &mut next.chat {
                chat.request["now"] = true.into();
                next.held &= listens != Some(chat.plans());
            }
            let first = queue.iter().take_while(|next| next.handed).count();
            queue.insert(first, next);
            Ok(true)
        })
    }

    /// Removes a single queued command (`queue_id`) from `session_id`'s `pending_queue`, unless a
    /// tool has it already.
    pub fn remove_queued_command(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<(SessionMachine, bool)> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let before = machine.pending_queue.len();
        machine
            .pending_queue
            .retain(|cmd| cmd.queue_id != queue_id || cmd.handed);
        let removed = machine.pending_queue.len() != before;
        if removed {
            Self::persist_machine_and_deltas(&tx, &machine, machine.history.len())?;
        }
        tx.commit()?;
        Ok((machine, removed))
    }

    /// Chats whose turn starts only after the person approves it.
    pub fn chats_waiting_for_approval(&self) -> Result<Vec<String>> {
        let guard = self.lock();
        let mut stmt = guard.prepare(
            "SELECT t.thread_id FROM sessions s JOIN chat_threads t ON t.session_id = s.session_id
             WHERE s.state = 'WAITING_APPROVAL'",
        )?;
        let chats = stmt.query_map([], |row| row.get(0))?;
        Ok(chats.collect::<rusqlite::Result<_>>()?)
    }

    pub fn claim_chat_turn(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<Option<mirk_core::state_machine::ChatTurn>> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        if machine.state != mirk_core::SessionState::Planning {
            return Ok(None);
        }
        let Some(chat) = machine
            .active_task
            .as_mut()
            .filter(|task| task.task_id == task_id)
            .and_then(|task| task.chat.as_mut())
            .filter(|chat| !chat.claimed)
        else {
            return Ok(None);
        };
        chat.claimed = true;
        let claimed = chat.clone();
        Self::persist_machine_and_deltas(&tx, &machine, machine.history.len())?;
        tx.commit()?;
        Ok(Some(claimed))
    }

    /// The running turn asks the person itself, so its end needs no approval of its own.
    pub fn drop_final_approval(&self, session_id: &str, task_id: &str) -> Result<()> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let task = machine.active_task.as_mut();
        let Some(task) = task.filter(|t| t.task_id == task_id && t.requires_approval_on_commit)
        else {
            return Ok(());
        };
        task.requires_approval_on_commit = false;
        Self::persist_machine_and_deltas(&tx, &machine, machine.history.len())?;
        tx.commit()?;
        Ok(())
    }

    pub fn submit_with_chat(
        &self,
        session_id: &str,
        task_id: &str,
        prompt: &str,
        origin: ClientOrigin,
        requires_approval_on_commit: bool,
        chat: Option<mirk_core::state_machine::ChatTurn>,
    ) -> Result<(SessionMachine, DispatchOutcome)> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        let outcome =
            machine.submit_with_chat(task_id, prompt, origin, requires_approval_on_commit, chat)?;

        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok((machine, outcome))
    }

    pub fn apply_event(
        &self,
        session_id: &str,
        event: SessionEvent,
    ) -> Result<(SessionMachine, TransitionRecord)> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        let record = machine.apply_event(event)?;

        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok((machine, record))
    }

    pub fn drain_next_queued_if_ready(
        &self,
        session_id: &str,
    ) -> Result<(SessionMachine, Option<(PendingCommand, TransitionRecord)>)> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        let popped = machine.drain_next_queued_if_ready()?;

        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok((machine, popped))
    }

    /// Publish the terminal transition and claim the FIFO head in one write transaction.
    /// A concurrent submitter cannot reset the session and take over the drain.
    pub fn apply_event_and_settle(
        &self,
        session_id: &str,
        event: SessionEvent,
        expected_seq: Option<u64>,
    ) -> Result<SettledTransition> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let machine = Self::load_or_init_in_tx(&tx, session_id)?;
        if expected_seq.is_some_and(|seq| seq != machine.transition_seq) {
            anyhow::bail!("The session has moved on; fetch its current state");
        }
        let transition = Self::apply_and_settle_in_tx(&tx, machine, event)?;
        tx.commit()?;
        Ok(transition)
    }

    fn apply_and_settle_in_tx(
        tx: &Transaction<'_>,
        mut machine: SessionMachine,
        event: SessionEvent,
    ) -> Result<SettledTransition> {
        let prev_hist_len = machine.history.len();
        let record = machine.apply_event(event)?;
        if record.event_name == "LegacyChatNeedsResubmission" {
            for queued in &mut machine.pending_queue {
                if queued.chat.is_some() || queued.origin != ClientOrigin::DesktopStudio {
                    continue;
                }
                let chat_id = queued
                    .task_id
                    .strip_prefix("t-")
                    .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
                if !chat_id {
                    continue;
                }
                let thread_id: Option<String> = tx.query_row(
                    "SELECT t.thread_id FROM chat_threads t JOIN chat_messages m USING(thread_id)
                     WHERE t.session_id = ?1 AND m.role = 'user' AND m.content = ?2 LIMIT 1",
                    params![queued.session_id, queued.prompt],
                    |r| r.get(0),
                ).optional()?;
                if let Some(thread_id) = thread_id {
                    queued.chat = Some(mirk_core::state_machine::ChatTurn {
                        thread_id,
                        request: serde_json::json!({ "prompt": queued.prompt }),
                        approval: mirk_core::state_machine::ExecutionApproval::NotRequested,
                        claimed: false,
                        needs_resubmission: true,
                    });
                }
            }
        }
        if let Some(task) = machine
            .active_task
            .as_ref()
            .filter(|task| task.chat.is_some())
        {
            match record.event_name.as_str() {
                "ApproveExecution" => Self::resolve_chat_approval(tx, &task.task_id, "pending")?,
                "RejectAction" | "TriggerRollback" => {
                    Self::resolve_chat_approval(tx, &task.task_id, "cancelled")?
                }
                "TaskFailed" => Self::resolve_chat_approval(tx, &task.task_id, "failed")?,
                _ => {}
            }
        }
        let next = if machine.state.is_terminal_cycle_end() && !machine.pending_queue.is_empty() {
            let mut updated = machine.clone();
            let next = updated.drain_next_queued_if_ready()?;
            Self::persist_machine_and_deltas(tx, &updated, prev_hist_len)?;
            next.map(|(_, rec)| (updated, rec))
        } else {
            Self::persist_machine_and_deltas(tx, &machine, prev_hist_len)?;
            None
        };
        Ok(SettledTransition {
            session: machine,
            record,
            next,
        })
    }

    /// The task list the agent of a chat keeps for itself.
    pub fn agent_plan(&self, thread_id: &str) -> Result<Option<AgentPlan>> {
        let json: Option<String> = self
            .lock()
            .query_row(
                "SELECT plan_json FROM agent_plans WHERE thread_id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|json| serde_json::from_str(&json).context("corrupt agent plan"))
            .transpose()
    }

    pub fn save_agent_plan(&self, thread_id: &str, plan: &AgentPlan) -> Result<()> {
        self.lock().execute(
            "INSERT INTO agent_plans (thread_id, plan_json) VALUES (?1, ?2)
             ON CONFLICT(thread_id) DO UPDATE SET plan_json = excluded.plan_json",
            params![thread_id, serde_json::to_string(plan)?],
        )?;
        Ok(())
    }

    pub fn record_arbiter_audit(&self, session_id: &str, report: &ArbiterReport) -> Result<()> {
        Self::insert_arbiter_audit(&self.lock(), session_id, report)
    }

    fn insert_arbiter_audit(
        conn: &Connection,
        session_id: &str,
        report: &ArbiterReport,
    ) -> Result<()> {
        let json = serde_json::to_string(report)?;
        conn.execute(
            "INSERT INTO arbiter_audits (session_id, total_score, passed, report_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                report.total_score,
                i32::from(report.passed),
                json,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn record_skill_telemetry(
        &self,
        skill_id: &str,
        category: TaskCategory,
        succeeded: bool,
    ) -> Result<()> {
        let guard = self.lock();
        let cat_str = enum_to_string(&category)?;
        let (succ_inc, fail_inc) = if succeeded {
            (1i64, 0i64)
        } else {
            (0i64, 1i64)
        };
        guard.execute(
            "INSERT INTO skill_telemetry (skill_id, task_category, successes, failures, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(skill_id, task_category) DO UPDATE SET
                successes = successes + excluded.successes,
                failures = failures + excluded.failures,
                updated_at = excluded.updated_at",
            params![
                skill_id,
                cat_str,
                succ_inc,
                fail_inc,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    fn load_or_init_in_tx(tx: &Transaction<'_>, session_id: &str) -> Result<SessionMachine> {
        let existing: Option<String> = tx
            .query_row(
                "SELECT snapshot_json FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(json) = existing {
            serde_json::from_str(&json)
                .with_context(|| format!("corrupt snapshot for session {session_id}"))
        } else {
            let machine = SessionMachine::new(session_id);
            let json = serde_json::to_string(&machine)?;
            tx.execute(
                "INSERT INTO sessions (session_id, state, transition_seq, next_queue_seq, last_arbiter_score, snapshot_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    machine.session_id,
                    machine.state.as_str(),
                    machine.transition_seq as i64,
                    machine.next_queue_seq as i64,
                    machine.last_arbiter_score,
                    json,
                    Utc::now().to_rfc3339(),
                ],
            )?;
            Ok(machine)
        }
    }

    fn persist_machine_and_deltas(
        tx: &Transaction<'_>,
        machine: &SessionMachine,
        prev_hist_len: usize,
    ) -> Result<()> {
        let json = serde_json::to_string(machine)?;
        tx.execute(
            "UPDATE sessions
             SET state = ?2,
                 transition_seq = ?3,
                 next_queue_seq = ?4,
                 last_arbiter_score = ?5,
                 snapshot_json = ?6,
                 updated_at = ?7
             WHERE session_id = ?1",
            params![
                machine.session_id,
                state_column(machine.state),
                machine.transition_seq as i64,
                machine.next_queue_seq as i64,
                machine.last_arbiter_score,
                json,
                Utc::now().to_rfc3339(),
            ],
        )?;

        for rec in machine.history.iter().skip(prev_hist_len) {
            if rec.event_name == "LegacyChatNeedsResubmission" {
                tx.execute(
                    "UPDATE chat_messages SET needs_approval = 0, content = ?2 WHERE message_id = (
                        SELECT m.message_id FROM chat_messages m JOIN chat_threads t USING(thread_id)
                        WHERE t.session_id = ?1 AND m.needs_approval = 1 ORDER BY m.seq DESC LIMIT 1
                    )",
                    params![machine.session_id, rec.note],
                )?;
                tx.execute(
                    "UPDATE thread_tasks SET status = 'failed' WHERE status = 'waiting_approval'
                     AND thread_id IN (SELECT thread_id FROM chat_threads WHERE session_id = ?1)",
                    [&machine.session_id],
                )?;
            }
            tx.execute(
                "INSERT INTO state_transitions (session_id, seq, from_state, to_state, event_name, note, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    machine.session_id,
                    rec.seq as i64,
                    rec.from.as_str(),
                    rec.to.as_str(),
                    rec.event_name,
                    rec.note,
                    rec.timestamp.to_rfc3339(),
                ],
            )?;
        }

        tx.execute(
            "DELETE FROM pending_queue WHERE session_id = ?1",
            params![machine.session_id],
        )?;
        for cmd in &machine.pending_queue {
            let origin_str = enum_to_string(&cmd.origin)?;
            tx.execute(
                "INSERT INTO pending_queue (queue_id, session_id, seq_no, task_id, prompt, origin, requires_approval_on_commit, enqueued_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    cmd.queue_id,
                    cmd.session_id,
                    cmd.seq_no as i64,
                    cmd.task_id,
                    cmd.prompt,
                    origin_str,
                    i32::from(cmd.requires_approval_on_commit),
                    cmd.enqueued_at.to_rfc3339(),
                ],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_core::{EngineId, SessionState};

    fn imp_input(
        tid: &str,
        ext: &str,
        turns: &[(&str, &str, &str, Option<&str>)],
    ) -> ImportedThreadInput {
        ImportedThreadInput {
            thread_id: tid.to_string(),
            folder: "proj".to_string(),
            working_dir: Some("/w/proj".to_string()),
            title: "Imported title".to_string(),
            source_agent: "claude_code".to_string(),
            external_session_id: ext.to_string(),
            resume_cmd: Some(format!("claude --resume {ext}")),
            subagent_count: 0,
            selection_reason: "Imported from Claude Code local history".to_string(),
            default_model_name: "Claude Code".to_string(),
            touched_files: vec![],
            messages: turns
                .iter()
                .map(|(key, role, content, ts)| ImportedMessageInput {
                    message_id: format!("m-{tid}-{key}"),
                    key: key.to_string(),
                    role: role.to_string(),
                    content: content.to_string(),
                    model_name: None,
                    created_at: ts.map(ToString::to_string),
                })
                .collect(),
            force: false,
            computer: None,
        }
    }

    #[test]
    fn a_claude_transcript_replaces_the_prompts_from_the_history() {
        let store = MirkStore::open_in_memory().unwrap();
        let t = |s: u8| format!("2024-01-01T10:00:0{s}+00:00");
        let (t0, t1, t2, t3) = (t(0), t(1), t(2), t(3));
        let history = imp_input(
            "th",
            "sess",
            &[
                ("h:1:0", "user", "one", Some(&t0)),
                // The history shortens a pasted text.
                ("h:2:0", "user", "[Pasted text #1]", Some(&t2)),
            ],
        );
        let transcript = imp_input(
            "th",
            "sess",
            &[
                ("cc:u1", "user", "one", Some(&t0)),
                ("cc:a1", "assistant", "first answer", Some(&t1)),
                ("cc:u2", "user", "a long text", Some(&t2)),
                ("h:3:0", "user", "no key of its own", Some(&t3)),
            ],
        );
        let texts = || -> Vec<String> {
            let messages = store.list_messages("th").unwrap();
            messages.into_iter().map(|m| m.content).collect()
        };
        let whole = ["one", "first answer", "a long text", "no key of its own"];
        store.upsert_imported_session(&history).unwrap();
        assert_eq!(texts(), ["one", "[Pasted text #1]"]);
        store.upsert_imported_session(&transcript).unwrap();
        assert_eq!(texts(), whole);

        // Both are found when Claude has two folders. Neither changes the chat again.
        for input in [&history, &transcript, &history] {
            let again = store.upsert_imported_session(input).unwrap();
            assert_eq!((again.appended, again.updated), (0, 0));
        }
        assert_eq!(texts(), whole);

        // A chat that has everything twice from before is put right.
        let twice = ImportedThreadInput {
            force: true,
            ..history
        };
        assert_eq!(store.upsert_imported_session(&twice).unwrap().appended, 2);
        assert_eq!(
            store.upsert_imported_session(&transcript).unwrap().updated,
            2
        );
        assert_eq!(texts(), whole);
    }

    #[test]
    fn a_gemini_transcript_replaces_the_prompts_from_its_log() {
        let store = MirkStore::open_in_memory().unwrap();
        let of_gemini = |messages: &[(&str, &str, &str, Option<&str>)]| ImportedThreadInput {
            source_agent: "gemini_cli".into(),
            ..imp_input("th", "sess", messages)
        };
        let log = of_gemini(&[
            ("gmlog:0", "user", "one", None),
            ("gmlog:1", "user", "two", None),
        ]);
        let transcript = of_gemini(&[
            ("gm:u1", "user", "one", None),
            ("gm:a1", "assistant", "an answer", None),
            ("gm:u2", "user", "two", None),
        ]);
        for input in [&log, &transcript, &log, &transcript] {
            store.upsert_imported_session(input).unwrap();
        }
        let messages = store.list_messages("th").unwrap();
        let texts: Vec<_> = messages.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(texts, ["one", "an answer", "two"]);
    }

    #[test]
    fn an_uploaded_conversation_without_keys_is_not_taken_for_the_history() {
        let store = MirkStore::open_in_memory().unwrap();
        let uploaded = [
            ("h:1:0", "user", "one", None),
            ("h:2:0", "assistant", "an answer", None),
        ];
        let upload = imp_input("th", "sess", &uploaded);
        store.upsert_imported_session(&upload).unwrap();
        let transcript = imp_input("th", "sess", &[("cc:u2", "user", "two", None)]);
        store.upsert_imported_session(&transcript).unwrap();
        assert_eq!(store.list_messages("th").unwrap().len(), 3);
    }

    #[test]
    fn a_message_that_was_left_out_before_gets_its_place() {
        let store = MirkStore::open_in_memory().unwrap();
        let texts = |id: &str| -> Vec<String> {
            let messages = store.list_messages(id).unwrap();
            assert!(messages.windows(2).all(|two| two[0].seq < two[1].seq));
            messages.into_iter().map(|m| m.content).collect()
        };
        let old = [
            ("u1", "user", "one", None),
            ("a1", "assistant", "first answer", None),
            ("a2", "assistant", "second answer", None),
        ];
        let whole = [
            ("c0", "user", "/review", None),
            ("u1", "user", "one", None),
            ("a1", "assistant", "first answer", None),
            ("q1", "user", "and this", None),
            ("q2", "user", "and that", None),
            ("a2", "assistant", "second answer", None),
            ("u3", "user", "new", None),
        ];
        store
            .upsert_imported_session(&imp_input("th", "sess", &old))
            .unwrap();
        // What the person wrote here stays behind the answer that it followed.
        store
            .append_message(&ChatMessageRecord {
                message_id: "own".into(),
                thread_id: "th".into(),
                role: "user".into(),
                content: "asked in Mirk".into(),
                ..store.list_messages("th").unwrap()[0].clone()
            })
            .unwrap();
        let done = store.upsert_imported_session(&imp_input("th", "sess", &whole));
        assert_eq!(done.unwrap().appended, 4);
        assert_eq!(
            texts("th"),
            [
                "/review",
                "one",
                "first answer",
                "and this",
                "and that",
                "second answer",
                "asked in Mirk",
                "new"
            ]
        );
        let again = store.upsert_imported_session(&imp_input("th", "sess", &whole));
        assert_eq!(again.unwrap().appended, 0);
    }

    #[test]
    fn a_session_without_times_moves_up_only_with_something_new() {
        let store = MirkStore::open_in_memory().unwrap();
        // Its messages get the time of the file.
        let read = |second: u8, texts: &[&str]| {
            let time = format!("2024-01-01T10:00:0{second}+00:00");
            let turns: Vec<_> = texts
                .iter()
                .map(|text| (*text, "user", *text, Some(time.as_str())))
                .collect();
            let done = store.upsert_imported_session(&imp_input("th", "sess", &turns));
            let changed = done.unwrap();
            let chat = store.get_thread("th").unwrap().unwrap();
            let second = chat.updated_at[17..19].parse::<u8>().unwrap();
            (changed.appended, second)
        };
        assert_eq!(read(1, &["one"]), (1, 1));
        assert_eq!(read(5, &["one"]), (0, 1));
        assert_eq!(read(6, &["one", "two"]), (1, 6));
        assert_eq!(read(9, &["one", "two"]), (0, 6));
    }

    #[test]
    fn an_import_that_was_no_conversation_is_forgotten() {
        let store = MirkStore::open_in_memory().unwrap();
        let input = imp_input("th", "sess", &[("u1", "user", "one", None)]);
        store.upsert_imported_session(&input).unwrap();
        assert!(!store.forget_import("codex_cli", "sess").unwrap());
        assert!(store.forget_import("claude_code", "sess").unwrap());
        assert!(store.get_thread("th").unwrap().is_none());
        // It was not the person who deleted it.
        assert!(store.upsert_imported_session(&input).unwrap().created);

        let own = store.list_messages("th").unwrap().remove(0);
        store
            .append_message(&ChatMessageRecord {
                message_id: "own".into(),
                ..own
            })
            .unwrap();
        assert!(!store.forget_import("claude_code", "sess").unwrap());
        assert_eq!(store.list_messages("th").unwrap().len(), 2);
    }

    #[test]
    fn a_tools_placeholder_from_a_mid_turn_scan_goes_once_the_answer_lands() {
        let store = MirkStore::open_in_memory().unwrap();
        let t = |s: &str| format!("2024-01-01T10:00:{s}+00:00");
        let (t0, t1, t2, t3) = (t("00"), t("01"), t("02"), t("03"));
        // An older placeholder that the source has since trimmed away must survive.
        let old = imp_input(
            "th",
            "sess",
            &[(
                "old:tools",
                "assistant",
                "Tools run: Bash",
                Some("2023-12-31T09:00:00+00:00"),
            )],
        );
        store.upsert_imported_session(&old).unwrap();

        let mid_turn = imp_input(
            "th",
            "sess",
            &[
                ("u1", "user", "fix it", Some(&t0)),
                ("a1:tools", "assistant", "Tools run: Read", Some(&t1)),
            ],
        );
        store.upsert_imported_session(&mid_turn).unwrap();
        let later = imp_input(
            "th",
            "sess",
            &[
                ("u1", "user", "fix it", Some(&t0)),
                ("a2", "assistant", "Fixed.", Some(&t2)),
                ("u2", "user", "thanks", Some(&t3)),
            ],
        );
        store.upsert_imported_session(&later).unwrap();

        let contents: Vec<String> = store
            .list_messages("th")
            .unwrap()
            .into_iter()
            .map(|m| m.content)
            .collect();
        assert_eq!(contents, ["Tools run: Bash", "fix it", "Fixed.", "thanks"]);
    }

    #[test]
    fn a_project_is_removed_only_once_it_has_no_chats() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .upsert_project_folder("empty", Some("/w/empty"))
            .unwrap();
        store
            .upsert_imported_session(&imp_input("t1", "s1", &[("u", "user", "Hi", None)]))
            .unwrap();
        assert!(store
            .list_project_folders()
            .unwrap()
            .iter()
            .any(|f| f.folder_name == "proj"));

        assert_eq!(
            store.remove_empty_project_folder("proj").unwrap(),
            FolderRemoval::HasChats(1)
        );
        assert!(store.get_thread("t1").unwrap().is_some());

        assert_eq!(
            store.remove_empty_project_folder("empty").unwrap(),
            FolderRemoval::Removed
        );
        assert_eq!(
            store.remove_empty_project_folder("empty").unwrap(),
            FolderRemoval::NotFound
        );
        let left: Vec<_> = store
            .list_project_folders()
            .unwrap()
            .into_iter()
            .map(|f| f.folder_name)
            .collect();
        assert_eq!(left, ["proj"]);
    }

    #[test]
    fn rescan_refreshes_files_even_when_all_message_keys_already_exist() {
        let store = MirkStore::open_in_memory().unwrap();
        let mut import = imp_input("thread", "session", &[("u", "user", "Hello", None)]);
        store.upsert_imported_session(&import).unwrap();
        assert!(store.imported_thread_files("thread").unwrap().is_empty());

        import.touched_files = vec![
            "src/old.rs".into(),
            "src/main.rs".into(),
            "src/main.rs".into(),
        ];
        assert_eq!(store.upsert_imported_session(&import).unwrap().appended, 0);
        assert_eq!(
            store.imported_thread_files("thread").unwrap(),
            ["src/main.rs", "src/old.rs"]
        );
        import.touched_files = vec!["src/corrected.rs".into()];
        store.upsert_imported_session(&import).unwrap();
        assert_eq!(
            store.imported_thread_files("thread").unwrap(),
            ["src/corrected.rs"]
        );
        store.delete_thread("thread").unwrap();
        assert!(store.imported_thread_files("thread").unwrap().is_empty());
    }

    // Repro R10: a session that kept growing in the terminal is re-imported.
    #[test]
    fn reimport_appends_only_new_turns_and_updates_updated_at() {
        let store = MirkStore::open_in_memory().unwrap();
        let first = imp_input(
            "th-ext-1",
            "sess-1",
            &[
                ("u1", "user", "hello", Some("2024-01-01T10:00:00+00:00")),
                ("a1", "assistant", "hi", Some("2024-01-01T10:00:05+00:00")),
            ],
        );
        let out = store.upsert_imported_session(&first).unwrap();
        assert!(out.created);
        assert_eq!(out.appended, 2);
        let t = store.get_thread("th-ext-1").unwrap().unwrap();
        assert_eq!(t.updated_at, "2024-01-01T10:00:05+00:00");

        // Idempotent: nothing changes the second time.
        let out = store.upsert_imported_session(&first).unwrap();
        assert!(!out.created);
        assert_eq!((out.appended, out.updated), (0, 0));
        assert_eq!(store.list_messages("th-ext-1").unwrap().len(), 2);

        let grown = imp_input(
            "th-ext-1",
            "sess-1",
            &[
                ("u1", "user", "hello", Some("2024-01-01T10:00:00+00:00")),
                (
                    "a1",
                    "assistant",
                    "hi there",
                    Some("2024-01-01T10:00:05+00:00"),
                ),
                ("u2", "user", "more", Some("2024-01-02T09:00:00+00:00")),
                ("a2", "assistant", "done", Some("2024-01-02T09:00:30+00:00")),
            ],
        );
        let out = store.upsert_imported_session(&grown).unwrap();
        assert_eq!((out.appended, out.updated), (2, 1));
        let msgs = store.list_messages("th-ext-1").unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(
            msgs.iter().map(|m| m.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(msgs[1].content, "hi there");
        let t = store.get_thread("th-ext-1").unwrap().unwrap();
        assert_eq!(t.updated_at, "2024-01-02T09:00:30+00:00");
    }

    fn total_changes(store: &MirkStore) -> i64 {
        store
            .lock()
            .query_row("SELECT total_changes()", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn an_unchanged_session_is_not_written_again() {
        let path = temp_db_path("unchanged-import");
        let t0 = "2024-01-01T10:00:00+00:00";
        let mut a = imp_input(
            "th",
            "s",
            &[
                ("u1", "user", "hello", Some(t0)),
                ("a1", "assistant", "hi", Some("2024-01-01T10:00:05+00:00")),
                ("a2:tools", "assistant", "Tools run: Read", Some(t0)),
            ],
        );
        a.touched_files = vec!["b.rs".into(), "a.rs".into(), "a.rs".into()];
        let first = {
            let store = MirkStore::open(&path).unwrap();
            store.upsert_imported_session(&a).unwrap()
        };
        // Compared with the stored rows after a restart, by digest from then on.
        let store = MirkStore::open(&path).unwrap();
        let before = total_changes(&store);
        for _ in 0..2 {
            let again = store.upsert_imported_session(&a).unwrap();
            assert!(!again.created);
            assert_eq!((again.appended, again.updated), (0, 0));
            assert_eq!(again.thread_id.as_deref(), Some("th"));
            assert_eq!(again.mark, first.mark);
            assert_eq!(total_changes(&store), before);
        }
        // Renaming moves the chat to the top; the next import puts it back by its last message,
        // once.
        store.update_thread_title("th", "Mine").unwrap();
        let ask = || store.unchanged_import("claude_code", "s", first.mark);
        assert!(ask().unwrap().is_none());
        store.upsert_imported_session(&a).unwrap();
        assert!(ask().unwrap().is_some());
        let renamed = total_changes(&store);
        store.upsert_imported_session(&a).unwrap();
        assert_eq!(total_changes(&store), renamed);
        assert_eq!(store.get_thread("th").unwrap().unwrap().title, "Mine");
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_stored_session_is_known_after_a_restart_but_not_in_another_database() {
        let path = temp_db_path("import-proof");
        let copy = temp_db_path("import-proof-copy");
        let mut a = imp_input("th", "s", &[("u1", "user", "x", None)]);
        let open = || MirkStore::open(&path).unwrap();
        let store = open();
        assert_eq!(store.path().unwrap().file_name(), path.file_name());
        assert!(MirkStore::open_in_memory().unwrap().path().is_none());
        store.upsert_imported_session(&a).unwrap();
        let into = copy.to_string_lossy().to_string();
        store.lock().execute("VACUUM INTO ?1", [into]).unwrap();
        a.messages[0].content = "y".into();
        let mark = store.upsert_imported_session(&a).unwrap().mark.unwrap();
        let proof = |mark| store.import_proof("claude_code", "s", mark).unwrap();
        assert!(proof(mark + 1).is_none());
        let proof = proof(mark).unwrap();
        let json = serde_json::to_string(&proof).unwrap();
        let proof: ImportProof = serde_json::from_str(&json).unwrap();
        drop(store);

        let ask = |store: &MirkStore| {
            let holds = store.restore_import("claude_code", "s", &proof).unwrap();
            let same = store.unchanged_import("claude_code", "s", Some(mark));
            assert_eq!(same.unwrap().is_some(), holds);
            holds
        };
        assert!(ask(&open()));
        assert!(!ask(&MirkStore::open_in_memory().unwrap()));
        // The copy has the same chat with as many messages and the same time, but an older text.
        assert!(!ask(&MirkStore::open(&copy).unwrap()));
        let store = open();
        store.update_thread_title("th", "Mine").unwrap();
        assert!(!ask(&store));
        drop(store);
        for file in [path, copy] {
            std::fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn a_message_that_was_taken_back_in_the_tool_goes() {
        let store = MirkStore::open_in_memory().unwrap();
        let at = |minute: u32| format!("2026-12-20T10:{minute:02}:00+00:00");
        let times: Vec<String> = (0..10).map(at).collect();
        let read = |keys: &[(&str, usize)]| {
            let turns: Vec<_> = keys
                .iter()
                .map(|(key, minute)| (*key, "user", *key, Some(times[*minute].as_str())))
                .collect();
            store
                .upsert_imported_session(&imp_input("th", "s", &turns))
                .unwrap()
        };
        let keys = || {
            let all = store.list_messages("th").unwrap();
            all.into_iter().map(|m| m.content).collect::<Vec<_>>()
        };
        read(&[("cc:u1", 0), ("cc:a1", 1), ("cc:typo", 2), ("cc:half", 3)]);
        let own = msg("own", "th", "written in Mirk");
        store.append_message(&own).unwrap();
        read(&[("cc:u1", 0), ("cc:a1", 1), ("cc:u2", 4), ("cc:a2", 5)]);
        assert_eq!(
            keys(),
            ["cc:u1", "cc:a1", "written in Mirk", "cc:u2", "cc:a2"]
        );
        // A source that lost its beginning, and one whose keys do not name a row.
        read(&[("cc:u2", 4), ("cc:a2", 5), ("cc:u3", 6)]);
        assert_eq!(keys().len(), 6);
        read(&[("p:1", 0), ("p:2", 7)]);
        read(&[("cc:u1", 0), ("cc:u3", 6), ("p:3", 8)]);
        assert!(keys().contains(&"p:2".to_string()));
        assert!(!keys().contains(&"cc:u2".to_string()));
    }

    #[test]
    fn messages_that_were_left_out_before_come_to_their_place() {
        let store = MirkStore::open_in_memory().unwrap();
        let read = |keys: &[&str]| {
            let turns: Vec<_> = keys.iter().map(|key| (*key, "user", *key, None)).collect();
            store
                .upsert_imported_session(&imp_input("th", "s", &turns))
                .unwrap()
        };
        let keys = || {
            let all = store.list_messages("th").unwrap();
            assert!(all.windows(2).all(|two| two[0].seq < two[1].seq));
            all.into_iter().map(|m| m.content).collect::<Vec<_>>()
        };
        read(&["1", "3"]);
        store.append_message(&msg("own", "th", "own")).unwrap();
        read(&["1", "3", "5"]);
        assert_eq!(read(&["1", "2", "3", "4", "5"]).appended, 2);
        assert_eq!(keys(), ["1", "2", "3", "own", "4", "5"]);
        assert_eq!(read(&["1", "2", "3", "4", "5"]).appended, 0);
    }

    #[test]
    fn the_last_messages_show_that_a_session_is_stored() {
        let store = MirkStore::open_in_memory().unwrap();
        let whole = [
            ("u1", "user", "hello", None),
            ("a1", "assistant", "hi", None),
            ("u2", "user", "more", None),
            ("a2", "assistant", "done", None),
        ];
        let mut end = imp_input("th", "s", &whole[2..]);
        assert!(store.unchanged_end(&end).unwrap().is_none(), "no chat");
        store
            .upsert_imported_session(&imp_input("th", "s", &whole))
            .unwrap();
        let before = total_changes(&store);
        let title = std::mem::take(&mut end.title);
        let same = store.unchanged_end(&end).unwrap().unwrap();
        assert_eq!((same.appended, same.updated), (0, 0));
        let known = || store.unchanged_import("claude_code", "s", same.mark);
        assert_eq!(known().unwrap().unwrap().thread_id.as_deref(), Some("th"));
        assert!(store
            .import_proof("claude_code", "s", same.mark.unwrap())
            .unwrap()
            .is_some());
        end.title = title;
        assert!(store.unchanged_end(&end).unwrap().is_some());
        assert_eq!(total_changes(&store), before);

        type Edit = fn(&mut ImportedThreadInput);
        let edits: [Edit; 5] = [
            |i| i.messages[1].content = "done, really".into(),
            |i| i.messages[1].key = "a3".into(),
            |i| i.messages.clear(),
            |i| i.subagent_count = 3,
            |i| i.source_agent = "claude_app".into(),
        ];
        for edit in edits {
            let mut other = end.clone();
            edit(&mut other);
            assert!(store.unchanged_end(&other).unwrap().is_none());
        }
        // A new title needs no message.
        end.title = "Other".into();
        let updated = || store.unchanged_end(&end).unwrap().unwrap().updated;
        assert_eq!((updated(), updated()), (1, 0));
        assert_eq!(store.get_thread("th").unwrap().unwrap().title, "Other");
        store.delete_thread("th").unwrap();
        let gone = store.unchanged_end(&end).unwrap().unwrap();
        assert_eq!(gone.skipped_reason.as_deref(), Some("deleted"));
    }

    #[test]
    fn every_kind_of_change_in_the_source_is_still_written() {
        type Edit = fn(&mut ImportedThreadInput);
        let edits: [(&str, Edit); 9] = [
            ("text", |i| i.messages[0].content = "edited".into()),
            ("removed placeholder", |i| {
                i.messages.pop();
            }),
            ("newer message", |i| {
                let mut newer = i.messages[1].clone();
                newer.message_id = "m-a3".into();
                newer.key = "a3".into();
                newer.created_at = Some("2024-01-02T00:00:00+00:00".into());
                i.messages.push(newer);
            }),
            ("title", |i| i.title = "Other".into()),
            ("folder", |i| i.folder = "elsewhere".into()),
            ("directory", |i| i.working_dir = Some("/w/other".into())),
            ("resume", |i| i.resume_cmd = Some("other".into())),
            ("sub-agents", |i| i.subagent_count = 3),
            ("files", |i| i.touched_files = vec!["x.rs".into()]),
        ];
        for (what, edit) in edits {
            let store = MirkStore::open_in_memory().unwrap();
            let t0 = Some("2024-01-01T10:00:00+00:00");
            let mut a = imp_input(
                "th",
                "s",
                &[
                    ("u1", "user", "hello", t0),
                    ("a1", "assistant", "hi", t0),
                    ("a2:tools", "assistant", "Tools run: Read", t0),
                ],
            );
            store.upsert_imported_session(&a).unwrap();
            store.upsert_imported_session(&a).unwrap();
            let before = total_changes(&store);
            edit(&mut a);
            store.upsert_imported_session(&a).unwrap();
            assert!(total_changes(&store) > before, "{what} was not stored");
            let after = total_changes(&store);
            store.upsert_imported_session(&a).unwrap();
            assert_eq!(total_changes(&store), after, "{what} was stored twice");
        }
    }

    #[test]
    fn a_source_counts_as_unchanged_only_for_the_chat_it_was_stored_in() {
        let store = MirkStore::open_in_memory().unwrap();
        let a = imp_input("th", "s", &[("u1", "user", "x", None)]);
        let ask = |mark| store.unchanged_import("claude_code", "s", mark).unwrap();
        assert!(ask(None).is_none(), "never imported");
        let mark = store.upsert_imported_session(&a).unwrap().mark;
        assert!(mark.is_some());
        assert_eq!(ask(mark).unwrap().thread_id.as_deref(), Some("th"));
        assert!(ask(None).is_none());

        // Another copy of the session (an upload) was written over it.
        let mut other = a.clone();
        other.force = true;
        other.messages[0].content = "older text".into();
        store.upsert_imported_session(&other).unwrap();
        assert!(ask(mark).is_none());
        assert_eq!(store.upsert_imported_session(&a).unwrap().updated, 1);
        assert!(ask(mark).is_some());

        // History of a provider deleted: importing it again is allowed and needs the source.
        store.delete_threads_by_sources(&["claude_code"]).unwrap();
        assert!(ask(mark).is_none());
        // Deleted by the user: stays away, without reading the source.
        store.upsert_imported_session(&a).unwrap();
        store.delete_thread("th").unwrap();
        let gone = ask(mark).unwrap();
        assert_eq!(gone.skipped_reason.as_deref(), Some("deleted"));
        // Another database knows nothing about it.
        let empty = MirkStore::open_in_memory().unwrap();
        assert!(empty
            .unchanged_import("claude_code", "s", mark)
            .unwrap()
            .is_none());
    }

    #[test]
    fn explicit_project_and_thread_paths_survive_reopen_and_reimport() {
        let path = temp_db_path("reattach-rescan");
        let project = imp_input("inherited", "ext-1", &[("1", "user", "first", None)]);
        let mut individual = imp_input("individual", "ext-2", &[]);
        {
            let store = MirkStore::open(&path).unwrap();
            store.upsert_imported_session(&project).unwrap();
            store.upsert_imported_session(&individual).unwrap();
            // The individual attachment is explicit even when its path currently
            // coincides with the shared project path.
            store
                .set_thread_working_dir("individual", "/w/proj")
                .unwrap();
            store.attach_project_folder("proj", "/moved").unwrap();
        }
        {
            let store = MirkStore::open(&path).unwrap();
            let mut grown = imp_input(
                "inherited",
                "ext-1",
                &[("1", "user", "first", None), ("2", "user", "new", None)],
            );
            grown.folder = "stale-folder-name".into();
            individual.working_dir = Some("/stale".into());
            store.upsert_imported_session(&grown).unwrap();
            store.upsert_imported_session(&individual).unwrap();
            assert_eq!(store.list_messages("inherited").unwrap().len(), 2);
            let inherited = store.get_thread("inherited").unwrap().unwrap();
            assert_eq!(inherited.folder, "proj");
            assert_eq!(inherited.working_dir.as_deref(), Some("/moved"));
            assert_eq!(
                store.get_folder_working_dir("proj").unwrap().as_deref(),
                Some("/moved")
            );
            assert_eq!(
                store
                    .get_thread("individual")
                    .unwrap()
                    .unwrap()
                    .working_dir
                    .as_deref(),
                Some("/w/proj")
            );
            assert!(store
                .get_folder_working_dir("stale-folder-name")
                .unwrap()
                .is_none());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn unbound_imports_follow_the_source_and_legacy_overrides_are_preserved() {
        let path = temp_db_path("legacy-attachment");
        let mut source = imp_input("source", "source-id", &[]);
        let old = imp_input("legacy", "legacy-id", &[]);
        {
            let store = MirkStore::open(&path).unwrap();
            store.upsert_imported_session(&source).unwrap();
            store.upsert_imported_session(&old).unwrap();
            // Reproduce the v5 schema and a directory selected before binding provenance existed.
            store.lock().execute_batch(
                "ALTER TABLE chat_threads DROP COLUMN dir_binding;
                 DROP TABLE imported_thread_files;
                 UPDATE chat_threads SET working_dir = '/existing-attachment' WHERE thread_id = 'legacy';
                 PRAGMA user_version = 5;",
            ).unwrap();
        }
        let store = MirkStore::open(&path).unwrap();
        store.upsert_imported_session(&source).unwrap();
        source.working_dir = Some("/new-source".into());
        store.upsert_imported_session(&old).unwrap();
        store.upsert_imported_session(&source).unwrap();
        let legacy = store.get_thread("legacy").unwrap().unwrap();
        let tracked = store.get_thread("source").unwrap().unwrap();
        assert_eq!(legacy.working_dir.as_deref(), Some("/existing-attachment"));
        assert_eq!(tracked.working_dir.as_deref(), Some("/new-source"));
        drop(store);
        remove_database(&path);
    }

    #[test]
    fn user_rename_survives_reimport_but_source_title_changes_follow() {
        let store = MirkStore::open_in_memory().unwrap();
        let mut a = imp_input("th-ext-t", "s-t", &[("u1", "user", "x", None)]);
        store.upsert_imported_session(&a).unwrap();
        a.title = "AI title".to_string();
        store.upsert_imported_session(&a).unwrap();
        assert_eq!(
            store.get_thread("th-ext-t").unwrap().unwrap().title,
            "AI title"
        );
        store
            .update_thread_title("th-ext-t", "My own name")
            .unwrap();
        a.title = "Another AI title".to_string();
        store.upsert_imported_session(&a).unwrap();
        assert_eq!(
            store.get_thread("th-ext-t").unwrap().unwrap().title,
            "My own name"
        );
    }

    #[test]
    fn deleted_sessions_are_tombstoned_and_force_restores_them() {
        let store = MirkStore::open_in_memory().unwrap();
        let a = imp_input("th-ext-d", "s-d", &[("u1", "user", "x", None)]);
        store.upsert_imported_session(&a).unwrap();
        store.delete_thread("th-ext-d").unwrap();
        let out = store.upsert_imported_session(&a).unwrap();
        assert_eq!(out.skipped_reason.as_deref(), Some("deleted"));
        assert!(store.get_thread("th-ext-d").unwrap().is_none());
        let mut forced = a.clone();
        forced.force = true;
        let out = store.upsert_imported_session(&forced).unwrap();
        assert!(out.created);
        // Disconnecting a provider deletes history without tombstones.
        store.delete_threads_by_sources(&["claude_code"]).unwrap();
        assert!(store.upsert_imported_session(&a).unwrap().created);
    }

    #[test]
    fn legacy_threads_without_keys_are_rebuilt_or_matched() {
        let store = MirkStore::open_in_memory().unwrap();
        // Created the way the old importer did: truncated tid, no message keys.
        store
            .create_thread_full(
                "th-ext-old",
                "proj",
                None,
                "Caveat: junk",
                "claude_code",
                Some("sess-old"),
                None,
                0,
            )
            .unwrap();
        for (i, (role, c)) in [("user", "Caveat: junk"), ("user", "real question")]
            .iter()
            .enumerate()
        {
            store
                .append_message(&ChatMessageRecord {
                    message_id: format!("m-old-{i}"),
                    thread_id: "th-ext-old".into(),
                    seq: 0,
                    role: role.to_string(),
                    content: c.to_string(),
                    model_slug: None,
                    model_name: None,
                    effort: None,
                    selection_reason: Some("Imported from Claude Code local history".into()),
                    saved_tokens_pct: None,
                    code_diff: None,
                    handoff: None,
                    arbiter: None,
                    pictures: Vec::new(),
                    work: None,
                    planning: None,
                    plan_state: None,
                    needs_approval: false,
                    created_at: "2024-01-01T00:00:00+00:00".into(),
                })
                .unwrap();
        }
        let a = imp_input(
            "th-ext-NEWHASH",
            "sess-old",
            &[(
                "cc:u2",
                "user",
                "real question",
                Some("2024-01-01T00:00:00+00:00"),
            )],
        );
        let out = store.upsert_imported_session(&a).unwrap();
        // The legacy thread is reused (not a second thread) and rebuilt from the new parse.
        assert_eq!(out.thread_id.as_deref(), Some("th-ext-old"));
        let msgs = store.list_messages("th-ext-old").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "real question");
        assert_eq!(
            store.get_thread("th-ext-old").unwrap().unwrap().title,
            "Imported title"
        );
        assert!(store.get_thread("th-ext-NEWHASH").unwrap().is_none());
    }

    /// Adds messages the way the first versions did, which kept no names of them.
    fn add_old(store: &MirkStore, thread_id: &str, rows: &[(&str, &str, &str, Option<&str>)]) {
        let before = store.list_messages(thread_id).unwrap().len();
        for (i, (role, content, at, reason)) in rows.iter().enumerate() {
            let message = ChatMessageRecord {
                message_id: format!("old-{}", before + i),
                thread_id: thread_id.into(),
                seq: 0,
                role: role.to_string(),
                content: content.to_string(),
                model_slug: None,
                model_name: None,
                effort: None,
                selection_reason: reason.map(Into::into),
                saved_tokens_pct: None,
                code_diff: None,
                handoff: None,
                arbiter: None,
                pictures: Vec::new(),
                work: None,
                planning: None,
                plan_state: None,
                needs_approval: false,
                created_at: at.to_string(),
            };
            store.append_message(&message).unwrap();
        }
    }

    /// The migration, and a start after it.
    fn tidy(store: &MirkStore) {
        let mut guard = store.lock();
        let tx = guard.transaction().unwrap();
        chat_parts::tidy(&tx).unwrap();
        tx.commit().unwrap();
        drop(guard);
        store.lock_import_marks().clear();
    }

    fn texts_of(store: &MirkStore, thread_id: &str) -> Vec<String> {
        let messages = store.list_messages(thread_id).unwrap().into_iter();
        messages.map(|m| m.content).collect()
    }

    /// The first versions marked what they imported in Turkish, in two ways. The next import did not
    /// know these messages and put the whole conversation beside them.
    #[test]
    fn the_messages_of_the_first_versions_go_when_the_transcript_has_them() {
        for mark in ["içe aktarıldı", "aktarıldı"] {
            let store = MirkStore::open_in_memory().unwrap();
            let t = |s: u8| format!("2024-01-01T10:00:{s:02}+00:00");
            let (t0, t1, t2, t3, t5) = (t(0), t(1), t(2), t(3), t(5));
            let (t6, t7, t8, t9) = (t(6), t(7), t(8), t(9));
            let read = imp_input(
                "th",
                "sess",
                &[
                    ("cc:u1", "user", "one", Some(&t1)),
                    ("cc:a1", "assistant", "I look\n\nDone", Some(&t5)),
                    ("cc:u2", "user", "two", Some(&t6)),
                    ("cc:a2", "assistant", "Well\n\nThat is all", Some(&t7)),
                ],
            );
            store.upsert_imported_session(&read).unwrap();
            let old = format!("Claude Code yerel geçmişinden {mark}");
            let old = Some(old.as_str());
            add_old(
                &store,
                "th",
                &[
                    ("assistant", "of a part that is gone", &t0, old),
                    ("user", "one", &t1, old),
                    ("assistant", "I look", &t2, old),
                    ("assistant", "Araç çalıştırıldı: Bash", &t3, old),
                    ("assistant", "Done", &t5, old),
                    ("user", "two", &t6, old),
                    ("user", "said in Mirk", &t6, None),
                    ("assistant", "Araç çalıştırıldı: is a text", &t7, None),
                    ("assistant", "Well", &t7, old),
                    ("assistant", "That is all", &t8, old),
                    ("assistant", "Araç çalıştırıldı: Read", &t9, old),
                    ("user", "after the end of this copy", &t9, old),
                ],
            );
            tidy(&store);
            let again = store.upsert_imported_session(&read).unwrap();
            assert_eq!((again.appended, again.updated), (0, 8));
            // What stays has its place by its time.
            let left = [
                "of a part that is gone",
                "one",
                "I look\n\nDone",
                "two",
                "said in Mirk",
                "Well\n\nThat is all",
                "Araç çalıştırıldı: is a text",
                "after the end of this copy",
            ];
            assert_eq!(texts_of(&store, "th"), left);
            store.lock_import_marks().clear();
            let again = store.upsert_imported_session(&read).unwrap();
            assert_eq!((again.appended, again.updated), (0, 0));
            assert_eq!(texts_of(&store, "th"), left);
        }
    }

    /// The person can import an older copy of a transcript that is gone. It does not have what came
    /// after it, and the same words can be in both parts.
    #[test]
    fn a_shorter_copy_takes_nothing_away_from_an_old_chat() {
        let t = |s: u8| format!("2024-01-01T10:{s:02}:00+00:00");
        let (t1, t2, t3, t4, t5) = (t(1), t(2), t(3), t(4), t(5));
        let old = Some("Claude Code yerel geçmişinden aktarıldı");
        for (source, keys) in [("claude_code", "cc:"), ("codex_cli", "codex_cli:")] {
            for own in [None, Some("said in Mirk")] {
                let store = MirkStore::open_in_memory().unwrap();
                store
                    .create_thread_full("th", "proj", None, "x", source, Some("sess"), None, 0)
                    .unwrap();
                let rows = [
                    ("user", "go on", t1.as_str(), old),
                    ("assistant", "Done.", &t2, old),
                    ("user", "go on", &t3, old),
                    ("assistant", "Done.", &t4, old),
                ];
                add_old(&store, "th", &rows);
                let own = own.map(|own| ("user", own, t5.as_str(), None));
                add_old(&store, "th", own.as_slice());
                tidy(&store);
                let whole = texts_of(&store, "th");
                let (one, two) = (format!("{keys}1"), format!("{keys}2"));
                let three = format!("{keys}3");
                let mut copy = imp_input(
                    "th",
                    "sess",
                    &[
                        (&one, "user", "go on", Some(&t1)),
                        (&two, "assistant", "Done.", Some(&t2)),
                    ],
                );
                copy.source_agent = source.into();
                for force in [true, false, false] {
                    copy.force = force;
                    store.lock_import_marks().clear();
                    let read = store.upsert_imported_session(&copy).unwrap();
                    assert_eq!((read.appended, read.updated), (0, 0), "{source}");
                    assert_eq!(texts_of(&store, "th"), whole, "{source}");
                }
                assert!(store.message_keys("th").unwrap().contains_key(&two));

                // One that ends before the last answer, which has the words of the first one.
                let mut longer = imp_input(
                    "th",
                    "sess",
                    &[
                        (&one, "user", "go on", Some(&t1)),
                        (&two, "assistant", "Done.", Some(&t2)),
                        (&three, "user", "go on", Some(&t3)),
                    ],
                );
                longer.source_agent = source.into();
                let store = MirkStore::open_in_memory().unwrap();
                store
                    .create_thread_full("th", "proj", None, "x", source, Some("sess"), None, 0)
                    .unwrap();
                add_old(&store, "th", &rows);
                add_old(&store, "th", own.as_slice());
                tidy(&store);
                store.upsert_imported_session(&longer).unwrap();
                assert_eq!(texts_of(&store, "th"), whole, "{source}");
            }
        }
    }

    /// Tools whose messages have no times of their own: the old message gets the key of its copy, so
    /// that it stays before what was written in Mirk after it.
    #[test]
    fn a_copy_behind_the_old_message_gives_it_its_key() {
        let store = MirkStore::open_in_memory().unwrap();
        let old = Some("Codex CLI yerel geçmişinden aktarıldı");
        let at = "2024-01-01T10:00:00+00:00";
        store
            .create_thread_full("th", "proj", None, "x", "codex_cli", Some("sess"), None, 0)
            .unwrap();
        let rows = [
            ("user", "go on", at, old),
            ("assistant", "done", at, old),
            ("user", "go on", at, old),
            ("user", "said in Mirk", at, None),
        ];
        add_old(&store, "th", &rows);
        let mut read = imp_input(
            "th",
            "sess",
            &[
                ("codex_cli:1", "user", "go on", Some(at)),
                ("codex_cli:2", "assistant", "done", Some(at)),
                ("codex_cli:3", "user", "go on", Some(at)),
                ("codex_cli:4", "assistant", "all done", Some(at)),
            ],
        );
        read.source_agent = "codex_cli".into();
        // As the versions did that did not know the old mark.
        assert_eq!(store.upsert_imported_session(&read).unwrap().appended, 4);
        assert_eq!(texts_of(&store, "th").len(), 8);
        tidy(&store);
        let again = store.upsert_imported_session(&read).unwrap();
        assert_eq!((again.appended, again.updated), (0, 3));
        let left = ["go on", "done", "go on", "said in Mirk", "all done"];
        assert_eq!(texts_of(&store, "th"), left);
        store.lock_import_marks().clear();
        let again = store.upsert_imported_session(&read).unwrap();
        assert_eq!((again.appended, again.updated), (0, 0));
    }

    /// The same with a picture, whose marks are no longer part of the message.
    #[test]
    fn an_old_message_with_a_picture_is_there_once_and_in_its_place() {
        let t = |s: u8| format!("2024-01-01T10:00:{s:02}+00:00");
        let (t1, t2, t3, t4) = (t(1), t(2), t(3), t(4));
        let old = Some("Codex CLI yerel geçmişinden aktarıldı");
        let marked = "<image name=[Image #1]>\n</image>\nlook at this";
        let only = "<image name=[Image #1]>\n</image>";
        let notes = "# AGENTS.md instructions for /w\n\n<INSTRUCTIONS>\nx\n</INSTRUCTIONS>";
        let messages = |look: &'static str, only: &'static str| {
            let mut read = imp_input(
                "th",
                "sess",
                &[
                    ("codex_cli:1", "user", look, Some(&t1)),
                    ("codex_cli:2", "assistant", "done", Some(&t2)),
                    ("codex_cli:3", "user", only, Some(&t3)),
                    ("codex_cli:4", "assistant", "all done", Some(&t4)),
                ],
            );
            read.source_agent = "codex_cli".into();
            read
        };
        let shown = ["look at this", "done", "[Image]", "all done"];
        for (is_doubled, own) in [(false, None), (true, None), (true, Some("said in Mirk"))] {
            let store = MirkStore::open_in_memory().unwrap();
            store
                .create_thread_full("th", "proj", None, "x", "codex_cli", Some("sess"), None, 0)
                .unwrap();
            let rows = [
                ("user", notes, t1.as_str(), old),
                ("user", marked, &t1, old),
                ("assistant", "done", &t2, old),
                ("user", only, &t3, old),
                ("assistant", "all done", &t4, old),
            ];
            add_old(&store, "th", &rows);
            let row = own.map(|own| ("user", own, t4.as_str(), None));
            add_old(&store, "th", row.as_slice());
            if is_doubled {
                let read = store.upsert_imported_session(&messages(marked, only));
                assert_eq!(read.unwrap().appended, 4);
            }
            tidy(&store);
            let read = messages("look at this", "[Image]");
            store.upsert_imported_session(&read).unwrap();
            let left: Vec<_> = shown.into_iter().chain(own).collect();
            assert_eq!(texts_of(&store, "th"), left);
            store.lock_import_marks().clear();
            let again = store.upsert_imported_session(&read).unwrap();
            assert_eq!((again.appended, again.updated), (0, 0));
            assert_eq!(texts_of(&store, "th"), left);
        }
    }

    /// Versions up to 0.8.2 gave the last of the messages with the same words the first key.
    #[test]
    fn what_was_written_in_mirk_stays_behind_the_messages_before_it() {
        let t = |s: u8| format!("2024-01-01T10:{s:02}:00+00:00");
        let (t1, t2, t3, t4, t5, t9) = (t(1), t(2), t(3), t(4), t(5), t(9));
        for (source, keys) in [("claude_code", "cc:"), ("codex_cli", "codex_cli:")] {
            let key = |nth: u8| format!("{keys}{nth}");
            let (k1, k2, k3, k4) = (key(1), key(2), key(3), key(4));
            let whole = [
                (k1.as_str(), "user", "go on", Some(t1.as_str())),
                (&k2, "assistant", "done", Some(&t2)),
                (&k3, "user", "go on", Some(&t3)),
                (&k4, "assistant", "all done", Some(&t9)),
            ];
            let store = MirkStore::open_in_memory().unwrap();
            let import = |count: usize| {
                let mut read = imp_input("th", "sess", &whole[..count]);
                read.source_agent = source.into();
                store.upsert_imported_session(&read).unwrap()
            };
            import(3);
            for (from, to) in [(&k1, "x"), (&k3, &k1), (&"x".to_string(), &k3)] {
                let set = "UPDATE chat_messages SET external_message_key = ?2
                            WHERE external_message_key = ?1";
                store.lock().execute(set, [from.as_str(), to]).unwrap();
            }
            let own = [("user", "said in Mirk", t4.as_str(), None)];
            add_old(&store, "th", &own);
            assert_eq!(import(4).appended, 1);
            let left = ["go on", "done", "go on", "said in Mirk", "all done"];
            assert_eq!(texts_of(&store, "th"), left, "{source}");
        }

        // The same words later in the conversation are another message.
        let store = MirkStore::open_in_memory().unwrap();
        let first = [
            ("cc:1", "user", "go on", Some(t1.as_str())),
            ("cc:2", "assistant", "done", Some(&t2)),
        ];
        let read = imp_input("th", "sess", &first);
        store.upsert_imported_session(&read).unwrap();
        let old = Some("Claude Code yerel geçmişinden aktarıldı");
        let rows = [
            ("user", "go on", t1.as_str(), old),
            ("assistant", "done", &t2, old),
            ("user", "said in Mirk", &t4, None),
        ];
        add_old(&store, "th", &rows);
        tidy(&store);
        let more = [
            first[0],
            first[1],
            ("cc:3", "user", "go on", Some(&t5)),
            ("cc:4", "assistant", "all done", Some(&t9)),
        ];
        let read = imp_input("th", "sess", &more);
        assert_eq!(store.upsert_imported_session(&read).unwrap().appended, 2);
        let left = ["go on", "done", "said in Mirk", "go on", "all done"];
        assert_eq!(texts_of(&store, "th"), left);
        let messages = store.list_messages("th").unwrap();
        assert_eq!(messages[3].created_at, t5);
    }

    /// The same words come again in a session that went on, and a source can end with a message that
    /// has the time of its beginning.
    #[test]
    fn what_was_written_in_mirk_stays_before_what_came_later() {
        let t = |s: u8| format!("2024-01-01T10:{s:02}:00+00:00");
        let (t0, t1, t2, t4, t5, t6) = (t(0), t(1), t(2), t(4), t(5), t(6));
        for (source, keys) in [("codex_cli", "codex_cli:"), ("gemini_cli", "gm:")] {
            let key = |nth: u8| format!("{keys}{nth}");
            let (k1, k2, k3, k4) = (key(1), key(2), key(3), key(4));
            let all = [
                (k1.as_str(), "user", "go on", Some(t1.as_str())),
                (&k2, "assistant", "done", Some(&t2)),
                (&k3, "user", "go on", Some(&t5)),
                (&k4, "assistant", "all done", Some(&t6)),
                ("h:5", "assistant", "Tools run: Read", Some(&t0)),
            ];
            let import = |store: &MirkStore, count: usize| {
                let mut read = imp_input("th", "sess", &all[..count]);
                read.source_agent = source.into();
                store.lock_import_marks().clear();
                store.upsert_imported_session(&read).unwrap()
            };
            let store = MirkStore::open_in_memory().unwrap();
            store
                .create_thread_full("th", "proj", None, "x", source, Some("sess"), None, 0)
                .unwrap();
            let old = Some("Codex CLI yerel geçmişinden aktarıldı");
            let rows = [
                ("user", "go on", t1.as_str(), old),
                ("assistant", "done", &t2, old),
                ("user", "said in Mirk", &t4, None),
            ];
            add_old(&store, "th", &rows);
            assert_eq!(import(&store, 2).appended, 2);
            tidy(&store);
            import(&store, 5);
            let left = [
                "go on",
                "done",
                "said in Mirk",
                "go on",
                "all done",
                "Tools run: Read",
            ];
            assert_eq!(texts_of(&store, "th"), left, "{source}");
            let again = import(&store, 5);
            assert_eq!((again.appended, again.updated), (0, 0), "{source}");
        }
    }

    /// The tools keep their list of prompts longer than the transcripts.
    #[test]
    fn a_list_of_prompts_never_takes_the_answers_of_an_older_build_away() {
        let t = |s: u8| format!("2024-01-01T10:00:{s:02}+00:00");
        let (t1, t2, t3, t4, t9) = (t(1), t(2), t(3), t(4), t(9));
        for (source, key, reason) in [
            (
                "claude_code",
                "h:",
                "Claude Code yerel geçmişinden içe aktarıldı",
            ),
            (
                "claude_code",
                "h:",
                "Claude Code yerel geçmişinden aktarıldı",
            ),
            (
                "claude_code",
                "h:",
                "Imported from Claude Code local history",
            ),
            ("codex_cli", "h:", "Codex CLI yerel geçmişinden aktarıldı"),
            (
                "gemini_cli",
                "gmlog:",
                "Gemini CLI yerel geçmişinden aktarıldı",
            ),
        ] {
            let store = MirkStore::open_in_memory().unwrap();
            let (one, two, three) = (format!("{key}1"), format!("{key}2"), format!("{key}3"));
            let four = format!("{key}4");
            let mut prompts = imp_input(
                "th",
                "sess",
                &[
                    (&one, "user", "one", Some(&t1)),
                    (&two, "user", "two", Some(&t3)),
                ],
            );
            prompts.source_agent = source.into();
            let add_chat = |id: &str| {
                store
                    .create_thread_full(id, "proj", None, "one", source, Some("sess"), None, 0)
                    .unwrap();
                let old = Some(reason);
                let rows = [
                    ("user", "one", t1.as_str(), old),
                    ("assistant", "first answer", &t2, old),
                    ("user", "two", &t3, old),
                    ("assistant", "second answer", &t4, old),
                ];
                add_old(&store, id, &rows);
            };
            let whole = ["one", "first answer", "two", "second answer"];
            add_chat("th");
            tidy(&store);
            for force in [false, true] {
                prompts.force = force;
                let read = store.upsert_imported_session(&prompts).unwrap();
                assert_eq!((read.appended, read.updated), (0, 0), "{reason}");
                assert_eq!(read.thread_id.as_deref(), Some("th"));
                assert_eq!(texts_of(&store, "th"), whole, "{reason}");
            }
            // A build that did not know the old mark has put the prompts behind them.
            // One was sent while the tool worked, which they did not see: it is there once.
            let again = [
                (&one, "one", &t1),
                (&two, "two", &t3),
                (&four, "two", &t3),
                (&three, "two", &t9),
            ];
            for (key, text, at) in again {
                let reason = format!("Imported from {source} local history");
                add_old(&store, "th", &[("user", text, at, Some(&reason))]);
                let set = "UPDATE chat_messages SET external_message_key = ?1
                            WHERE seq = (SELECT MAX(seq) FROM chat_messages)";
                store.lock().execute(set, [key]).unwrap();
            }
            tidy(&store);
            prompts.force = false;
            store.upsert_imported_session(&prompts).unwrap();
            let left = [&whole[..], &["two", "two"]].concat();
            assert_eq!(texts_of(&store, "th"), left, "{reason}");

            // In a chat that goes on in Mirk, the old prompt itself got the key.
            let set = "UPDATE chat_messages SET content = 'go on',
                              external_message_key = CASE seq WHEN 3 THEN ?1 END
                        WHERE role = 'user' AND seq < 4";
            store.lock().execute(set, [&two]).unwrap();
            tidy(&store);
            let left = [
                "go on",
                "first answer",
                "go on",
                "second answer",
                "two",
                "two",
            ];
            assert_eq!(texts_of(&store, "th"), left, "{reason}");
        }
    }

    /// Two windows that start at the same time after an update.
    #[test]
    fn two_can_open_an_old_database_at_the_same_time() {
        let path = std::env::temp_dir().join(format!("mirk-both-{}.db", std::process::id()));
        drop(MirkStore::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION - 1)
            .unwrap();
        // The first one is at it. The other one waits and then has nothing to do.
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let other = {
            let path = path.clone();
            std::thread::spawn(move || MirkStore::open(path).unwrap().schema_version().unwrap())
        };
        std::thread::sleep(BUSY_LIMIT + Duration::from_secs(1));
        conn.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)
            .unwrap();
        conn.execute_batch("COMMIT").unwrap();
        assert_eq!(other.join().unwrap(), LATEST_SCHEMA_VERSION);
        drop(conn);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_chat_knows_the_pictures_of_its_messages() {
        let path = std::env::temp_dir().join(format!("mirk-seen-{}.db", std::process::id()));
        let store = MirkStore::open(&path).unwrap();
        let input = imp_input("th", "s", &[("u1", "user", "x", None)]);
        store.upsert_imported_session(&input).unwrap();
        let mut message = MirkStore::note_of("th", "with".into(), "user", "See".into());
        message.pictures = vec!["1.png".into(), "2.jpg".into()];
        store.append_message(&message).unwrap();
        assert_eq!(store.pictures_in("th").unwrap(), message.pictures);
        assert!(store.pictures_in("other").unwrap().is_empty());
        let kept = store.list_messages("th").unwrap();
        assert_eq!(kept.last().unwrap().pictures, message.pictures);
        assert!(kept[0].pictures.is_empty());
        let told = kept.last().unwrap().as_text();
        assert_eq!(told, "See\n[With 2 pictures, which are not shown here.]");
        drop(store);

        // A list from before pictures has none, and takes them after the update.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP VIEW all_chat_messages; ALTER TABLE chat_messages DROP COLUMN pictures_json",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 13).unwrap();
        drop(conn);
        let store = MirkStore::open(&path).unwrap();
        assert!(store.pictures_in("th").unwrap().is_empty());
        message.message_id = "again".into();
        store.append_message(&message).unwrap();
        assert_eq!(store.pictures_in("th").unwrap(), message.pictures);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn list_threads_paginates_past_200() {
        let store = MirkStore::open_in_memory().unwrap();
        for i in 0..231 {
            let a = imp_input(
                &format!("th-ext-{i:03}"),
                &format!("s-{i:03}"),
                &[(
                    "u1",
                    "user",
                    "x",
                    Some(&format!("2024-01-01T00:{:02}:{:02}+00:00", i / 60, i % 60)),
                )],
            );
            store.upsert_imported_session(&a).unwrap();
        }
        assert_eq!(store.list_threads().unwrap().len(), 200);
        let p1 = store.list_threads_page(200, None, None).unwrap();
        assert_eq!(p1.total, 231);
        assert_eq!(p1.threads[0].thread_id, "th-ext-230");
        let cur = p1.next_cursor.clone().expect("more pages");
        let p2 = store.list_threads_page(200, Some(&cur), None).unwrap();
        assert_eq!(p2.threads.len(), 31);
        assert!(p2.next_cursor.is_none());
        assert_eq!(p2.threads.last().unwrap().thread_id, "th-ext-000");
        let q = store.list_threads_page(10, None, Some("proj")).unwrap();
        assert_eq!(q.total, 231);
        let none = store.list_threads_page(10, None, Some("zzz%")).unwrap();
        assert_eq!(none.total, 0);
    }

    #[test]
    fn deletes_only_threads_of_disconnected_sources() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .create_thread_full(
                "th-ext-a",
                "proj",
                None,
                "A",
                "claude_code",
                Some("a"),
                None,
                0,
            )
            .unwrap();
        store
            .create_thread_full(
                "th-ext-b",
                "proj",
                None,
                "B",
                "codex_cli",
                Some("b"),
                None,
                0,
            )
            .unwrap();
        store.create_thread("th-native", "proj", "Native").unwrap();
        store
            .append_message(&ChatMessageRecord {
                message_id: "m-a".to_string(),
                thread_id: "th-ext-a".to_string(),
                seq: 0,
                role: "user".to_string(),
                content: "hi".to_string(),
                model_slug: None,
                model_name: None,
                effort: None,
                selection_reason: None,
                saved_tokens_pct: None,
                code_diff: None,
                handoff: None,
                arbiter: None,
                pictures: Vec::new(),
                work: None,
                planning: None,
                plan_state: None,
                needs_approval: false,
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();

        let removed = store.delete_threads_by_sources(&["claude_code"]).unwrap();
        assert_eq!(removed, 1);
        assert!(store.get_thread("th-ext-a").unwrap().is_none());
        assert!(store.list_messages("th-ext-a").unwrap().is_empty());
        assert!(store.get_thread("th-ext-b").unwrap().is_some());
        assert!(store.get_thread("th-native").unwrap().is_some());
    }

    #[test]
    fn persists_session_transitions_threads_and_connected_models() {
        let store = MirkStore::open_in_memory().unwrap();

        let enabled = store.enabled_model_slugs().unwrap();
        assert!(enabled.contains("claude-sonnet-5-5"));

        store
            .set_model_connection("claude-fable-5-2", false)
            .unwrap();
        assert!(!store
            .enabled_model_slugs()
            .unwrap()
            .contains("claude-fable-5-2"));

        let t = store
            .create_thread("th-1", "mirk-core", "Auth Refactor")
            .unwrap();
        assert_eq!(t.title, "Auth Refactor");
        assert_eq!(t.folder, "mirk-core");

        store
            .append_message(&ChatMessageRecord {
                message_id: "m1".to_string(),
                thread_id: "th-1".to_string(),
                seq: 0,
                role: "user".to_string(),
                content: "Hello".to_string(),
                model_slug: None,
                model_name: None,
                effort: None,
                selection_reason: None,
                saved_tokens_pct: None,
                code_diff: None,
                handoff: None,
                arbiter: None,
                pictures: Vec::new(),
                work: None,
                planning: None,
                plan_state: None,
                needs_approval: false,
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();
        assert_eq!(store.list_messages("th-1").unwrap().len(), 1);

        let (_, out1) = store
            .submit_command("s-db", "t1", "Initial build", ClientOrigin::Cli, false)
            .unwrap();
        assert!(matches!(out1, DispatchOutcome::Transitioned { .. }));

        store
            .apply_event(
                "s-db",
                SessionEvent::PlanReady {
                    selected_engine: EngineId::ClaudeCode,
                    recommended_skills: vec![],
                    skills_need_confirm: false,
                },
            )
            .unwrap();

        let (_, out2) = store
            .submit_command(
                "s-db",
                "t2",
                "Mobile follow-up",
                ClientOrigin::Mobile,
                false,
            )
            .unwrap();
        assert!(matches!(out2, DispatchOutcome::Queued { .. }));

        let reloaded = store.get_or_create_session("s-db").unwrap();
        assert_eq!(reloaded.state, SessionState::Executing);
        assert_eq!(reloaded.pending_queue.len(), 1);
    }

    // ----- helpers for the audit-fix tests -----

    fn msg(id: &str, thread: &str, content: &str) -> ChatMessageRecord {
        ChatMessageRecord {
            message_id: id.to_string(),
            thread_id: thread.to_string(),
            seq: 0,
            role: "user".to_string(),
            content: content.to_string(),
            model_slug: None,
            model_name: None,
            effort: None,
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: None,
            pictures: Vec::new(),
            work: None,
            planning: None,
            plan_state: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        }
    }

    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("mirk-store-{tag}-{}-{nanos}", std::process::id()))
    }

    /// Removes the database and everything that stands next to it.
    fn remove_database(path: &Path) {
        let name = path.file_name().unwrap().to_str().unwrap();
        for file in std::fs::read_dir(path.parent().unwrap()).unwrap().flatten() {
            if file.file_name().to_string_lossy().starts_with(name) {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }

    fn count(store: &MirkStore, sql: &str) -> i64 {
        store.lock().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn chat_result_commits_reply_task_audit_and_fifo_together() {
        let store = MirkStore::open_in_memory().unwrap();
        let thread = store.create_thread("chat", "project", "Test").unwrap();
        let sid = &thread.session_id;
        let chat = mirk_core::state_machine::ChatTurn {
            thread_id: thread.thread_id.clone(),
            request: serde_json::json!({"prompt": "First"}),
            approval: Default::default(),
            claimed: true,
            needs_resubmission: false,
        };
        store
            .submit_with_chat(sid, "first", "First", ClientOrigin::Cli, false, Some(chat))
            .unwrap();
        store
            .apply_event(
                sid,
                SessionEvent::PlanReady {
                    selected_engine: EngineId::Gemini,
                    recommended_skills: vec![],
                    skills_need_confirm: false,
                },
            )
            .unwrap();
        store
            .submit_command(sid, "second", "Second", ClientOrigin::Cli, false)
            .unwrap();
        let before = store.get_or_create_session(sid).unwrap();
        let task = ThreadTaskItem {
            task_id: "first".into(),
            thread_id: thread.thread_id.clone(),
            step_index: 0,
            title: "First".into(),
            status: "completed".into(),
            model_name: "Gemini".into(),
            effort: "Medium".into(),
        };
        let mut reply = msg("answer", &thread.thread_id, "Provider output");
        reply.role = "assistant".into();
        let commit = |score| {
            let event = SessionEvent::ExecutionFinished {
                exit_code: 0,
                output_digest: "digest".into(),
                touched_files: vec![],
            };
            store.commit_chat_step(sid, &task, &reply, event, |state| {
                assert_eq!(state.state, SessionState::Verifying);
                ArbiterReport {
                    total_score: score,
                    min_required: 95.0,
                    passed: score >= 95.0,
                    dimensions: vec![],
                    findings: vec![],
                }
            })
        };
        assert!(commit(101.0).is_err());
        let after = store.get_or_create_session(sid).unwrap();
        assert_eq!(after.transition_seq, before.transition_seq);
        assert_eq!(after.state, SessionState::Executing);
        assert_eq!(after.pending_queue.len(), 1);
        assert!(store.list_messages("chat").unwrap().is_empty());
        assert!(store.list_thread_tasks("chat").unwrap().is_empty());
        assert_eq!(count(&store, "SELECT COUNT(*) FROM arbiter_audits"), 0);

        let committed = commit(100.0).unwrap();
        let (_, done) = committed.verification.unwrap();
        assert_eq!(done.session.state, SessionState::Completed);
        assert_eq!(done.next.unwrap().0.active_task.unwrap().task_id, "second");
        assert_eq!(store.list_messages("chat").unwrap().len(), 1);
        assert_eq!(
            store.list_thread_tasks("chat").unwrap()[0].status,
            "completed"
        );
        assert_eq!(count(&store, "SELECT COUNT(*) FROM arbiter_audits"), 1);
        assert!(commit(100.0).is_err()); // a stale worker cannot complete the next task
    }

    #[test]
    fn an_open_task_survives_a_restart() {
        let store = MirkStore::open_in_memory().unwrap();
        let sid = "open";
        drive_to_verifying(&store, sid);
        let reason = "npm test failed".to_string();
        store
            .apply_event(sid, SessionEvent::ChangesNeeded { reason })
            .unwrap();
        let machine = store.get_or_create_session(sid).unwrap();
        assert_eq!(machine.state, SessionState::NeedsChanges);
        let column = "SELECT COUNT(*) FROM sessions WHERE state = 'COMPLETED'";
        assert_eq!(count(&store, column), 1);
    }

    fn drive_to_verifying(store: &MirkStore, sid: &str) {
        store
            .submit_command(sid, "t1", "secret prompt text", ClientOrigin::Cli, false)
            .unwrap();
        store
            .apply_event(
                sid,
                SessionEvent::PlanReady {
                    selected_engine: EngineId::ClaudeCode,
                    recommended_skills: vec![],
                    skills_need_confirm: false,
                },
            )
            .unwrap();
        store
            .apply_event(
                sid,
                SessionEvent::ExecutionFinished {
                    exit_code: 0,
                    output_digest: "d".to_string(),
                    touched_files: vec![],
                },
            )
            .unwrap();
    }

    #[test]
    fn a_restart_leaves_queued_messages_in_the_chat() {
        let store = MirkStore::open_in_memory().unwrap();
        let thread = store.create_thread("th-q", "proj", "Queue").unwrap();
        let sid = thread.session_id.clone();
        for (task, prompt) in [("t-1", "running"), ("t-2", "Kuyruktaki mesajım")] {
            store
                .submit_with_chat(
                    &sid,
                    task,
                    prompt,
                    ClientOrigin::DesktopStudio,
                    false,
                    Some(mirk_core::state_machine::ChatTurn {
                        thread_id: "th-q".to_string(),
                        request: serde_json::json!({ "prompt": prompt }),
                        approval: Default::default(),
                        claimed: true,
                        needs_resubmission: false,
                    }),
                )
                .unwrap();
        }
        assert_eq!(store.recover_interrupted_sessions_on_boot().unwrap(), 1);
        let messages = store.list_messages("th-q").unwrap();
        for prompt in ["running", "Kuyruktaki mesajım"] {
            let kept = messages.iter().filter(|m| m.content == prompt);
            assert_eq!(kept.count(), 1, "{prompt}");
        }
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.message_id.starts_with("error-restart-"))
                .count(),
            2
        );
        // A second start has nothing left to report.
        assert_eq!(store.recover_interrupted_sessions_on_boot().unwrap(), 0);
        assert_eq!(store.list_messages("th-q").unwrap().len(), messages.len());
    }

    fn waiting_chat(prompt: &str, pictures: &[&str]) -> Option<ChatTurn> {
        Some(ChatTurn {
            thread_id: "chat".to_string(),
            request: serde_json::json!({ "prompt": prompt, "pictures": pictures }),
            approval: Default::default(),
            claimed: true,
            needs_resubmission: false,
        })
    }

    #[test]
    fn messages_that_had_no_answer_keep_their_pictures() {
        let store = MirkStore::open_in_memory().unwrap();
        let sid = store.create_thread("chat", "proj", "").unwrap().session_id;
        let submit = |task: &str| {
            let chat = waiting_chat(task, &["1.png"]);
            let from = ClientOrigin::DesktopStudio;
            store
                .submit_with_chat(&sid, task, task, from, false, chat)
                .unwrap();
        };
        submit("t-1");
        submit("t-2");
        assert_eq!(store.recover_interrupted_sessions_on_boot().unwrap(), 1);
        submit("t-3");
        store
            .force_reset_session(&sid, false, "Stop", None)
            .unwrap();
        let messages = store.list_messages("chat").unwrap();
        let pictures = |prompt: &str| {
            let message = messages.iter().find(|m| m.content == prompt);
            message.map(|m| m.pictures.clone())
        };
        for prompt in ["t-1", "t-2", "t-3"] {
            assert_eq!(
                pictures(prompt),
                Some(vec!["1.png".to_string()]),
                "{prompt}"
            );
        }
    }

    #[test]
    fn what_the_tool_has_comes_before_what_waits() {
        let store = MirkStore::open_in_memory().unwrap();
        let sid = store.create_thread("chat", "proj", "").unwrap().session_id;
        for task in ["running", "later", "now", "now too"] {
            let from = ClientOrigin::DesktopStudio;
            store
                .submit_with_chat(&sid, task, task, from, false, waiting_chat(task, &[]))
                .unwrap();
        }
        let queue = || -> Vec<(String, bool)> {
            let queue = store.get_or_create_session(&sid).unwrap().pending_queue;
            queue
                .into_iter()
                .map(|next| (next.prompt, next.handed))
                .collect()
        };
        assert!(store.set_handed(&sid, "now", true).unwrap().is_some());
        assert!(store.set_handed(&sid, "now too", true).unwrap().is_some());
        let row = |prompt: &str, handed| (prompt.to_string(), handed);
        let all = [row("now", true), row("now too", true), row("later", false)];
        assert_eq!(queue(), all);
        // The tool did not take the second one after all: it runs next.
        store.set_handed(&sid, "now too", false).unwrap();
        let all = [row("now", true), row("now too", false), row("later", false)];
        assert_eq!(queue(), all);
        assert!(store.set_handed(&sid, "gone", true).unwrap().is_none());
    }

    /// The page sends a message that had no answer again under its old id.
    #[test]
    fn a_message_can_be_interrupted_twice() {
        let store = MirkStore::open_in_memory().unwrap();
        let sid = store.create_thread("chat", "proj", "").unwrap().session_id;
        for _ in 0..2 {
            for task in ["t-1", "t-2"] {
                assert!(!store.knows_task(&sid, task).unwrap());
                let chat = mirk_core::state_machine::ChatTurn {
                    thread_id: "chat".to_string(),
                    request: serde_json::json!({ "prompt": task }),
                    approval: Default::default(),
                    claimed: true,
                    needs_resubmission: false,
                };
                let from = ClientOrigin::DesktopStudio;
                store
                    .submit_with_chat(&sid, task, task, from, false, Some(chat))
                    .unwrap();
            }
            assert_eq!(store.recover_interrupted_sessions_on_boot().unwrap(), 1);
        }
        assert_eq!(store.list_messages("chat").unwrap().len(), 8);
    }

    #[test]
    fn a_restart_says_whether_the_cloud_agent_has_the_message() {
        for (asked_by, says) in [
            ("t-1", "do not send the message again"),
            ("t-0", "before this message reached"),
        ] {
            let store = MirkStore::open_in_memory().unwrap();
            let thread = store.create_thread("th-c", "proj", "Cloud").unwrap();
            store
                .save_cloud_thread(&CloudThread {
                    thread_id: "th-c".into(),
                    engine: "codex".into(),
                    repo: None,
                    reference: "{}".into(),
                    run_id: Some("r1".into()),
                    task_id: Some(asked_by.into()),
                    url: None,
                })
                .unwrap();
            let chat = mirk_core::state_machine::ChatTurn {
                thread_id: "th-c".to_string(),
                request: serde_json::json!({ "prompt": "hello" }),
                approval: Default::default(),
                claimed: true,
                needs_resubmission: false,
            };
            let from = ClientOrigin::DesktopStudio;
            store
                .submit_with_chat(&thread.session_id, "t-1", "hello", from, false, Some(chat))
                .unwrap();
            assert_eq!(store.recover_interrupted_sessions_on_boot().unwrap(), 1);
            let messages = store.list_messages("th-c").unwrap();
            assert!(messages.last().unwrap().content.contains(says), "{says}");
        }
    }

    #[test]
    fn a_restart_keeps_a_message_that_left_the_queue_but_never_ran() {
        // Alone it must not begin to work by itself either: it may be from another day.
        for count in [1, 2] {
            let store = MirkStore::open_in_memory().unwrap();
            let thread = store.create_thread("th-p", "proj", "Promoted").unwrap();
            let sent = [("t-1", "Başlamadan kapandı"), ("t-2", "Sıradaki")];
            let sent = &sent[..count];
            for (task, prompt) in sent {
                store
                    .submit_with_chat(
                        &thread.session_id,
                        task,
                        prompt,
                        ClientOrigin::DesktopStudio,
                        false,
                        Some(mirk_core::state_machine::ChatTurn {
                            thread_id: "th-p".to_string(),
                            request: serde_json::json!({ "prompt": prompt }),
                            approval: Default::default(),
                            claimed: false,
                            needs_resubmission: false,
                        }),
                    )
                    .unwrap();
            }
            assert_eq!(store.recover_interrupted_sessions_on_boot().unwrap(), 1);
            let messages = store.list_messages("th-p").unwrap();
            assert_eq!(messages.len(), 2 * count);
            for (pair, (_, prompt)) in messages.chunks(2).zip(sent) {
                assert_eq!(
                    (pair[0].role.as_str(), &*pair[0].content),
                    ("user", *prompt)
                );
                assert!(pair[1].content.contains("so it did not run"), "{pair:?}");
            }
            let session = store.get_or_create_session(&thread.session_id).unwrap();
            assert_eq!(session.state, SessionState::Idle);
            assert!(session.active_task.is_none() && session.pending_queue.is_empty());
        }
    }

    #[test]
    fn an_answer_that_was_not_saved_is_there_after_the_next_start() {
        let answer = |id: &str, text: &str| ChatMessageRecord {
            message_id: id.to_string(),
            thread_id: "th-u".to_string(),
            seq: 0,
            role: "assistant".to_string(),
            content: text.to_string(),
            model_slug: Some("claude-opus-4-8".to_string()),
            model_name: None,
            effort: None,
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: None,
            pictures: Vec::new(),
            work: None,
            planning: None,
            plan_state: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        };
        for is_saved in [false, true] {
            let store = MirkStore::open_in_memory().unwrap();
            let thread = store.create_thread("th-u", "proj", "Crash").unwrap();
            let sid = thread.session_id.as_str();
            let chat = mirk_core::state_machine::ChatTurn {
                thread_id: "th-u".to_string(),
                request: serde_json::json!({}),
                approval: Default::default(),
                claimed: true,
                needs_resubmission: false,
            };
            let from = ClientOrigin::DesktopStudio;
            store
                .submit_with_chat(sid, "t-1", "Write it", from, false, Some(chat))
                .unwrap();
            let ready = SessionEvent::PlanReady {
                selected_engine: EngineId::ClaudeCode,
                recommended_skills: vec![],
                skills_need_confirm: false,
            };
            store.apply_event(sid, ready).unwrap();
            let keep = |task: &str, id: &str, text: &str| {
                let answer = answer(id, text);
                store.keep_unsaved_answer(sid, task, &answer).unwrap();
            };
            keep("t-1", "m1", "One.");
            keep("t-1", "m2", "One. Two.");
            // A late sign of a task that is over.
            keep("t-0", "m3", "Old.");
            let mut expected = vec!["Write it", "One. Two."];
            if is_saved {
                let task = ThreadTaskItem {
                    task_id: "t-1".to_string(),
                    thread_id: "th-u".to_string(),
                    step_index: 0,
                    title: "Write it".to_string(),
                    status: "failed".to_string(),
                    model_name: String::new(),
                    effort: String::new(),
                };
                let reason = "limit".to_string();
                store
                    .commit_chat_step(
                        sid,
                        &task,
                        &answer("m4", "One. Two. Three."),
                        SessionEvent::TaskFailed { reason },
                        |_| unreachable!(),
                    )
                    .unwrap();
                let session = store.get_or_create_session(sid).unwrap();
                assert!(session.active_task.unwrap().unsaved_answer.is_none());
                expected = vec!["One. Two. Three."];
            }
            store.recover_interrupted_sessions_on_boot().unwrap();
            let messages = store.list_messages("th-u").unwrap();
            let texts: Vec<_> = messages.iter().map(|m| m.content.as_str()).collect();
            assert_eq!(texts, expected);
        }
    }

    #[test]
    fn router_outcomes_survive_a_reopen_and_skip_unknown_categories() {
        let path = temp_db_path("outcomes");
        {
            let store = MirkStore::open(&path).unwrap();
            assert!(store.router_outcomes().unwrap().is_empty());
            for v in [(1.0, 0.0), (1.9, 0.1)] {
                store
                    .save_router_outcome("claude-opus-5-5", TaskCategory::Algorithms, v)
                    .unwrap();
            }
            store
                .lock()
                .execute(
                    "INSERT INTO router_outcomes VALUES ('x', 'from_the_future', 1, 1, '')",
                    [],
                )
                .unwrap();
        }
        let store = MirkStore::open(&path).unwrap();
        assert_eq!(
            store.router_outcomes().unwrap(),
            [(
                "claude-opus-5-5".to_string(),
                TaskCategory::Algorithms,
                1.9,
                0.1
            )]
        );
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn migrations_set_user_version_and_are_idempotent() {
        let path = temp_db_path("ver");
        {
            let store = MirkStore::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
            store.create_thread("th-keep", "proj", "Keep").unwrap();
        }
        {
            // Re-opening must not re-run migrations / reseed / lose data.
            let store = MirkStore::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
            assert!(store.get_thread("th-keep").unwrap().is_some());
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn what_was_counted_before_the_answers_were_timed_stays() {
        let path = temp_db_path("v14to15");
        let store = MirkStore::open(&path).unwrap();
        store.create_thread("th", "proj", "Chat").unwrap();
        let used = TokenUse {
            thread_id: "th".into(),
            ..TokenUse::default()
        };
        store.add_token_use(&used).unwrap();
        store
            .save_router_outcome("opus", TaskCategory::Algorithms, (1.0, 0.5))
            .unwrap();
        drop(store);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE turn_facts; PRAGMA user_version = 14")
            .unwrap();
        drop(conn);

        let store = MirkStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM turn_facts"), 0);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM token_use"), 1);
        assert_eq!(store.router_outcomes().unwrap().len(), 1);
        {
            let guard = store.lock();
            let tx = guard.unchecked_transaction().unwrap();
            apply_migration(&tx, 15).unwrap();
            tx.commit().unwrap();
        }
        drop(store);
        let copy = format!(
            "{}.backup-v14-",
            path.file_name().unwrap().to_str().unwrap()
        );
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap().flatten();
        let mut names = files.map(|file| file.file_name().into_string().unwrap());
        assert!(names.any(|name| name.starts_with(&copy)));
        remove_database(&path);
    }

    fn input(slug: &str, default_enabled: bool) -> DiscoveredModelInput {
        DiscoveredModelInput {
            slug: slug.to_string(),
            api_model_id: format!("api-{slug}"),
            display_name: format!("Name {slug}"),
            context_window: Some(200_000),
            source: "live".to_string(),
            runnable_via: "api".to_string(),
            benchlm_match: None,
            default_enabled,
        }
    }

    #[test]
    fn models_that_nobody_switched_off_go_on() {
        let store = MirkStore::open_in_memory().unwrap();
        let models = ["m1", "m2", "m3"].map(|slug| input(slug, true));
        let list = || {
            store
                .upsert_discovered_models("claude_code", &models)
                .unwrap()
        };
        let enabled = || {
            let mut slugs: Vec<_> = store
                .enabled_available_provider_model_slugs()
                .unwrap()
                .into_iter()
                .collect();
            slugs.sort();
            slugs
        };
        let as_before = |sql: &str| {
            let sql = format!("UPDATE connected_models SET default_on = NULL WHERE provider_id IS NOT NULL; {sql}");
            store.lock().execute_batch(&sql).unwrap();
        };
        list();
        // An earlier version left all of them off.
        as_before("UPDATE connected_models SET enabled = 0 WHERE provider_id IS NOT NULL");
        list();
        assert_eq!(enabled(), ["m1", "m2", "m3"]);
        // One that is off among others can be the choice of the person.
        as_before("UPDATE connected_models SET enabled = 0, updated_at = 'x' WHERE slug = 'm2'");
        list();
        assert_eq!(enabled(), ["m1", "m3"]);
        // Also when the list that comes with Mirk is there first: it has no main models.
        as_before("");
        let built_in = ["m1", "m2", "m3"].map(|slug| input(slug, false));
        store
            .upsert_discovered_models("claude_code", &built_in)
            .unwrap();
        list();
        assert_eq!(enabled(), ["m1", "m3"]);
        // But not when it was never touched since the list that came with Mirk.
        as_before(
            "UPDATE connected_models SET enabled = 0, updated_at =
                (SELECT updated_at FROM connected_models WHERE provider_id IS NULL LIMIT 1)
             WHERE slug = 'm3'",
        );
        {
            let guard = store.lock();
            let tx = guard.unchecked_transaction().unwrap();
            apply_migration(&tx, 13).unwrap();
            tx.commit().unwrap();
        }
        list();
        assert_eq!(enabled(), ["m1", "m3"]);
    }

    #[test]
    fn a_model_that_was_switched_on_and_off_again_stays_off() {
        let store = MirkStore::open_in_memory().unwrap();
        let list = |is_main| {
            let models = [input("m1", true), input("m2", is_main)];
            store
                .upsert_discovered_models("claude_code", &models)
                .unwrap();
        };
        list(false);
        store.set_model_connection("m2", true).unwrap();
        store.set_model_connection("m2", false).unwrap();
        list(true);
        let enabled = store.enabled_available_provider_model_slugs().unwrap();
        assert!(enabled.contains("m1") && !enabled.contains("m2"));
    }

    #[test]
    fn discovered_models_keep_user_choice_and_track_availability() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .upsert_discovered_models("claude_code", &[input("m1", true), input("m2", false)])
            .unwrap();
        let list = store.list_discovered_models(Some("claude_code")).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|m| m.available));
        let enabled = store.enabled_available_provider_model_slugs().unwrap();
        assert!(enabled.contains("m1") && !enabled.contains("m2"));
        // BenchLM seeded rows stay out of the provider slug space.
        assert!(!enabled.contains("claude-sonnet-5-5"));

        // m2 was off by default, and is a main model now
        store
            .upsert_discovered_models("claude_code", &[input("m1", true), input("m2", true)])
            .unwrap();
        let enabled = || store.enabled_available_provider_model_slugs().unwrap();
        assert!(enabled().contains("m2"));
        // a shorter list for a while changes nothing, and neither does a choice made meanwhile
        store
            .upsert_discovered_models("claude_code", &[input("m1", true), input("m2", false)])
            .unwrap();
        assert!(enabled().contains("m2"));
        store.set_model_connection("m2", false).unwrap();
        store
            .upsert_discovered_models("claude_code", &[input("m1", true), input("m2", true)])
            .unwrap();
        assert!(!enabled().contains("m2"));

        // user turns m1 off
        store.set_model_connection("m1", false).unwrap();
        // disconnect -> unavailable, preference kept
        assert_eq!(
            store
                .mark_provider_models_unavailable("claude_code")
                .unwrap(),
            2
        );
        assert!(store
            .enabled_available_provider_model_slugs()
            .unwrap()
            .is_empty());
        // reconnect: m1 stays disabled even though the new default says enabled
        store
            .upsert_discovered_models("claude_code", &[input("m1", true)])
            .unwrap();
        let list = store.list_discovered_models(None).unwrap();
        let m1 = list.iter().find(|m| m.slug == "m1").unwrap();
        assert!(m1.available && !m1.enabled);
        // m2 vanished from the listing -> unavailable
        let m2 = list.iter().find(|m| m.slug == "m2").unwrap();
        assert!(!m2.available);
        // another provider is untouched by this provider's runs
        store
            .upsert_discovered_models("openai_codex", &[input("o1", true)])
            .unwrap();
        store.upsert_discovered_models("claude_code", &[]).unwrap();
        assert!(store
            .enabled_available_provider_model_slugs()
            .unwrap()
            .contains("o1"));

        // prune only removes stale unavailable provider rows
        let future = (Utc::now() + chrono::Duration::days(1)).to_rfc3339();
        let n = store.prune_stale_models(&future).unwrap();
        assert_eq!(n, 2); // m1 + m2
        assert!(store
            .enabled_model_slugs()
            .unwrap()
            .contains("claude-sonnet-5-5"));
        assert_eq!(store.list_discovered_models(None).unwrap().len(), 1);
    }

    #[test]
    fn migrates_v3_database_to_v4_keeping_rows() {
        let path = temp_db_path("v3to4");
        {
            let store = MirkStore::open(&path).unwrap();
            store.set_model_connection("legacy-slug", false).unwrap();
        }
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute("DROP INDEX IF EXISTS idx_connected_models_provider", [])
                .unwrap();
            for c in [
                "provider_id",
                "api_model_id",
                "display_name",
                "context_window",
                "source",
                "runnable_via",
                "available",
                "discovered_at",
                "benchlm_match",
            ] {
                conn.execute(&format!("ALTER TABLE connected_models DROP COLUMN {c}"), [])
                    .unwrap();
            }
            conn.pragma_update(None, "user_version", 3).unwrap();
        }
        let store = MirkStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        let all = store.list_connected_models().unwrap();
        let legacy = all.iter().find(|m| m.slug == "legacy-slug").unwrap();
        assert!(!legacy.enabled);
        assert!(store.list_discovered_models(None).unwrap().is_empty());
        // legacy rows still count for the old accessor
        assert!(store
            .enabled_model_slugs()
            .unwrap()
            .contains("claude-sonnet-5-5"));
        drop(store);
        remove_database(&path);
    }

    #[test]
    fn refuses_database_from_newer_build() {
        let path = temp_db_path("newer");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 5)
                .unwrap();
        }
        let err = MirkStore::open(&path).err().expect("must refuse");
        assert!(err.to_string().contains("newer"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn migrates_legacy_unversioned_db_and_dedupes_message_seq() {
        let path = temp_db_path("legacy");
        {
            // A pre-versioning database: base schema, no user_version, duplicate seq values.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SQLITE_SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO chat_threads (thread_id, title, session_id, created_at, updated_at)
                 VALUES ('t', 'T', 'sess-t', 'now', 'now'),
                        ('other', 'Other', 'sess-other', 'now', 'now')",
                [],
            )
            .unwrap();
            for (id, thread, seq) in [
                ("c", "t", 2),
                ("a", "t", 1),
                ("z", "other", 8),
                ("b", "t", 1),
                ("d", "t", 2),
            ] {
                conn.execute(
                    "INSERT INTO chat_messages (message_id, thread_id, seq, role, content, created_at)
                     VALUES (?1, ?2, ?3, 'user', ?1, 'now')",
                    params![id, thread, seq],
                )
                .unwrap();
            }
        }
        let store = MirkStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        let msgs = store.list_messages("t").unwrap();
        let seqs: Vec<u64> = msgs.iter().map(|m| m.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4]);
        assert_eq!(
            msgs.iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c", "d"]
        );
        assert_eq!(store.list_messages("other").unwrap()[0].seq, 8);
        drop(store);
        remove_database(&path);
    }

    #[test]
    fn chat_messages_enforce_unique_thread_seq() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t", "proj", "T").unwrap();
        store.append_message(&msg("m1", "t", "one")).unwrap();
        store.append_message(&msg("m2", "t", "two")).unwrap();
        let dup = store.lock().execute(
            "INSERT INTO chat_messages (message_id, thread_id, seq, role, content, created_at)
             VALUES ('x', 't', 1, 'user', 'dup', 'now')",
            [],
        );
        assert!(dup.is_err(), "duplicate (thread_id, seq) must be rejected");
        let seqs: Vec<u64> = store
            .list_messages("t")
            .unwrap()
            .iter()
            .map(|m| m.seq)
            .collect();
        assert_eq!(seqs, vec![1, 2]);
    }

    #[test]
    fn concurrent_writers_on_two_connections_do_not_hit_busy_or_duplicate_seq() {
        let path = temp_db_path("conc");
        let a = MirkStore::open(&path).unwrap();
        let b = MirkStore::open(&path).unwrap();
        a.create_thread("t", "proj", "T").unwrap();
        let mut handles = Vec::new();
        for (n, store) in [a.clone(), b.clone(), a.clone(), b.clone()]
            .into_iter()
            .enumerate()
        {
            handles.push(std::thread::spawn(move || {
                for i in 0..15 {
                    store
                        .append_message(&msg(&format!("m-{n}-{i}"), "t", "x"))
                        .unwrap();
                    store
                        .submit_command("s", &format!("t-{n}-{i}"), "p", ClientOrigin::Cli, false)
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let seqs: Vec<u64> = a
            .list_messages("t")
            .unwrap()
            .iter()
            .map(|m| m.seq)
            .collect();
        assert_eq!(seqs, (1..=60).collect::<Vec<u64>>());
        drop((a, b));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn delete_thread_removes_session_queue_transitions_and_audits() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("th-x", "proj", "X").unwrap();
        store.create_thread("th-keep", "proj", "Keep").unwrap();
        store.append_message(&msg("m1", "th-x", "hi")).unwrap();
        store
            .replace_thread_tasks(
                "th-x",
                &[ThreadTaskItem {
                    task_id: "task-1".into(),
                    thread_id: "th-x".into(),
                    step_index: 0,
                    title: "T".into(),
                    status: "pending".into(),
                    model_name: "m".into(),
                    effort: "low".into(),
                }],
            )
            .unwrap();
        store
            .link_agent_session(
                "th-x",
                "claude",
                "ext-1",
                Some("claude --resume ext-1"),
                false,
            )
            .unwrap();
        // Put prompts into the snapshot, the queue and the transition log of the thread's session.
        drive_to_verifying(&store, "sess-th-x");
        store
            .submit_command("sess-th-x", "t2", "queued secret", ClientOrigin::Cli, false)
            .unwrap();
        store
            .record_arbiter_audit(
                "sess-th-x",
                &ArbiterReport {
                    total_score: 96.0,
                    min_required: 95.0,
                    passed: true,
                    dimensions: vec![],
                    findings: vec![],
                },
            )
            .unwrap();
        drive_to_verifying(&store, "sess-th-keep");
        assert!(
            count(
                &store,
                "SELECT COUNT(*) FROM pending_queue WHERE session_id='sess-th-x'"
            ) > 0
        );

        store.delete_thread("th-x").unwrap();

        for table in [
            "sessions",
            "pending_queue",
            "state_transitions",
            "arbiter_audits",
        ] {
            assert_eq!(
                count(
                    &store,
                    &format!("SELECT COUNT(*) FROM {table} WHERE session_id='sess-th-x'")
                ),
                0,
                "{table} still holds data of the deleted thread"
            );
        }
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM chat_messages WHERE thread_id='th-x'"
            ),
            0
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM thread_tasks WHERE thread_id='th-x'"
            ),
            0
        );
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM linked_external_sessions"),
            0
        );
        // Other threads' data is untouched.
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM sessions WHERE session_id='sess-th-keep'"
            ),
            1
        );
        assert!(store.get_thread("th-keep").unwrap().is_some());
    }

    #[test]
    fn delete_by_sources_also_removes_session_data() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .create_thread_full("th-e", "p", None, "E", "claude_code", Some("e"), None, 0)
            .unwrap();
        drive_to_verifying(&store, "sess-th-e");
        assert_eq!(
            store.delete_threads_by_sources(&["claude_code"]).unwrap(),
            1
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM sessions WHERE session_id='sess-th-e'"
            ),
            0
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM state_transitions WHERE session_id='sess-th-e'"
            ),
            0
        );
    }

    #[test]
    fn corrupt_json_columns_are_reported_not_swallowed() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t", "p", "T").unwrap();
        store.append_message(&msg("m1", "t", "ok")).unwrap();
        store
            .lock()
            .execute(
                "UPDATE chat_messages SET code_diff_json = '{not json' WHERE message_id='m1'",
                [],
            )
            .unwrap();
        assert!(store.list_messages("t").is_err());

        // A corrupt session snapshot errors on direct load but does not break the listing.
        store.get_or_create_session("good").unwrap();
        store.get_or_create_session("bad").unwrap();
        store
            .lock()
            .execute(
                "UPDATE sessions SET snapshot_json='garbage' WHERE session_id='bad'",
                [],
            )
            .unwrap();
        assert!(store.get_or_create_session("bad").is_err());
        let listed = store.list_sessions().unwrap();
        assert!(listed.iter().any(|m| m.session_id == "good"));
        assert!(listed.iter().all(|m| m.session_id != "bad"));
    }

    #[test]
    fn append_message_persists_diff_and_handoff_json() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t", "p", "T").unwrap();
        let mut m = msg("m1", "t", "with diff");
        m.code_diff = Some(CodeDiffSnippet {
            file_path: "a.rs".into(),
            additions: 1,
            deletions: 2,
            lines: vec!["+x".into()],
        });
        store.append_message(&m).unwrap();
        let back = store.list_messages("t").unwrap();
        assert_eq!(back[0].code_diff.as_ref().unwrap().file_path, "a.rs");
    }

    #[test]
    fn a_project_of_another_computer_is_never_one_of_this_computer() {
        let store = MirkStore::open_in_memory().unwrap();
        store.attach_project_folder("api", "/here/api").unwrap();
        let far = store.add_far_folder("api", "/srv/api", "devbox").unwrap();
        assert_eq!(far.folder_name, "api · devbox");
        let same = store.add_far_folder("api", "/srv/api", "devbox").unwrap();
        assert_eq!(same.folder_name, far.folder_name);
        let other = store.add_far_folder("api", "/opt/api", "devbox").unwrap();
        assert_eq!(other.folder_name, "api · devbox (2)");

        let chat = |id: &str, folder: &str| {
            let dir = Some("/here/api");
            let made = store.create_thread_full(id, folder, dir, "Chat", "mirk", None, None, 0);
            made.unwrap()
        };
        let there = chat("there", "api · devbox");
        assert_eq!(there.computer.as_deref(), Some("devbox"));
        assert_eq!(there.working_dir.as_deref(), Some("/srv/api"));
        assert_eq!(chat("here", "api").computer, None);
        let listed = store.list_threads().unwrap();
        let listed = listed.iter().find(|t| t.thread_id == "there").unwrap();
        assert_eq!(listed.computer.as_deref(), Some("devbox"));
    }

    #[test]
    fn a_disconnected_computer_leaves_its_chats() {
        let store = MirkStore::open_in_memory().unwrap();
        store.add_computer("devbox").unwrap();
        store.add_computer("devbox").unwrap();
        assert_eq!(store.list_computers().unwrap(), ["devbox"]);
        let folder = store.add_far_folder("api", "/srv/api", "devbox").unwrap();
        let name = folder.folder_name.as_str();
        store.create_thread("t", name, "Chat").unwrap();
        store.create_thread("here", "p", "Chat").unwrap();
        let far = |sources: &[&str]| {
            let chats = store.chats_of_computers(sources).unwrap();
            chats.into_iter().map(|t| t.thread_id).collect::<Vec<_>>()
        };
        assert_eq!(far(&["mirk", "codex_cli"]), ["t"]);
        assert!(far(&["codex_cli"]).is_empty());
        assert!(store.remove_computer("devbox").unwrap());
        assert!(!store.remove_computer("devbox").unwrap());
        let chat = store.get_thread("t").unwrap().unwrap();
        assert_eq!(chat.computer.as_deref(), Some("devbox"));
    }

    #[test]
    fn create_thread_full_returns_existing_row_and_is_atomic() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .create_thread_full(
                "t",
                "folder-a",
                None,
                "Original",
                "claude_code",
                Some("e1"),
                None,
                3,
            )
            .unwrap();
        let again = store
            .create_thread_full("t", "folder-b", None, "Different", "mirk", None, None, 0)
            .unwrap();
        assert_eq!(again.title, "Original");
        assert_eq!(again.folder, "folder-a");
        assert_eq!(again.source_agent, "claude_code");
        assert_eq!(again.subagent_count, 3);
        assert!(
            count(
                &store,
                "SELECT COUNT(*) FROM sessions WHERE session_id='sess-t'"
            ) == 1
        );
    }

    #[test]
    fn external_session_belongs_to_a_single_thread() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t1", "p", "1").unwrap();
        store.create_thread("t2", "p", "2").unwrap();
        store
            .link_agent_session("t1", "claude", "ext", Some("resume 1"), false)
            .unwrap();
        store
            .link_agent_session("t2", "claude", "ext", Some("resume 2"), false)
            .unwrap();
        assert_eq!(
            store.get_thread("t1").unwrap().unwrap().external_session_id,
            None
        );
        assert_eq!(
            store
                .get_thread("t2")
                .unwrap()
                .unwrap()
                .external_session_id
                .as_deref(),
            Some("ext")
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM linked_external_sessions WHERE thread_id='t2'"
            ),
            2,
            "once by its own id and once as the session of the tool"
        );
        assert_eq!(
            store.thread_of_agent_session("ext").unwrap().as_deref(),
            Some("t2")
        );
    }

    #[test]
    fn store_rejects_invalid_arbiter_score_without_state_change() {
        let store = MirkStore::open_in_memory().unwrap();
        drive_to_verifying(&store, "s");
        for bad in [f64::NAN, 250.0, -3.0] {
            let res = store.apply_event(
                "s",
                SessionEvent::VerificationPassed {
                    arbiter_score: bad,
                    needs_human_approval: false,
                    summary: "x".into(),
                },
            );
            assert!(res.is_err());
        }
        assert_eq!(
            store.get_or_create_session("s").unwrap().state,
            SessionState::Verifying
        );
    }

    #[test]
    fn unverified_approval_override_is_audited_in_transition_log() {
        let store = MirkStore::open_in_memory().unwrap();
        drive_to_verifying(&store, "s");
        store
            .apply_event(
                "s",
                SessionEvent::VerificationFailed {
                    error_code: "E".into(),
                    error_message: "m".into(),
                    circuit_tripped: true,
                    escalate_to_approval: true,
                },
            )
            .unwrap();
        store
            .apply_event(
                "s",
                SessionEvent::ApproveAction {
                    approver: "me".into(),
                    origin: ClientOrigin::Cli,
                },
            )
            .unwrap();
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM state_transitions WHERE event_name='ApproveActionOverride'"
            ),
            1
        );
        assert!(
            store
                .get_or_create_session("s")
                .unwrap()
                .verification_overridden
        );
    }

    #[test]
    fn legacy_snapshot_without_new_fields_still_loads() {
        let store = MirkStore::open_in_memory().unwrap();
        let machine = SessionMachine::new("old");
        let mut v = serde_json::to_value(&machine).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("verification_attempts");
        obj.remove("unverified_escalation");
        obj.remove("verification_overridden");
        store
            .lock()
            .execute(
                "INSERT INTO sessions (session_id, state, transition_seq, next_queue_seq, snapshot_json, updated_at)
                 VALUES ('old', 'IDLE', 0, 1, ?1, 'now')",
                params![v.to_string()],
            )
            .unwrap();
        assert_eq!(
            store.get_or_create_session("old").unwrap().state,
            SessionState::Idle
        );
    }

    #[test]
    fn poisoned_mutex_is_recovered() {
        let store = MirkStore::open_in_memory().unwrap();
        let s2 = store.clone();
        let _ = std::thread::spawn(move || {
            let _g = s2.lock();
            panic!("poison the mutex");
        })
        .join();
        assert!(store.list_threads().is_ok());
    }

    #[test]
    fn boot_recovery_unlocks_interrupted_sessions_and_clears_stale_queue() {
        let store = MirkStore::open_in_memory().unwrap();
        let thread = store
            .create_thread("chat-reboot", "project", "Reboot Test")
            .unwrap();
        let sid = &thread.session_id;
        let chat = mirk_core::state_machine::ChatTurn {
            thread_id: thread.thread_id.clone(),
            request: serde_json::json!({"prompt": "Before shutdown"}),
            approval: Default::default(),
            claimed: true,
            needs_resubmission: false,
        };
        store
            .submit_with_chat(
                sid,
                "t-before-shutdown",
                "Before shutdown",
                ClientOrigin::DesktopStudio,
                false,
                Some(chat),
            )
            .unwrap();
        store
            .apply_event(
                sid,
                SessionEvent::PlanReady {
                    selected_engine: mirk_core::EngineId::ClaudeCode,
                    recommended_skills: vec![],
                    skills_need_confirm: false,
                },
            )
            .unwrap();
        // Simulate messages typed after reboot that got trapped in pending_queue
        store
            .submit_command(
                sid,
                "t-stuck-1",
                "Stuck after reboot 1",
                ClientOrigin::DesktopStudio,
                false,
            )
            .unwrap();
        store
            .submit_command(
                sid,
                "t-stuck-2",
                "Stuck after reboot 2",
                ClientOrigin::DesktopStudio,
                false,
            )
            .unwrap();
        assert_eq!(
            store.get_or_create_session(sid).unwrap().state,
            SessionState::Executing
        );
        assert_eq!(
            store
                .get_or_create_session(sid)
                .unwrap()
                .pending_queue
                .len(),
            2
        );

        let recovered = store.recover_interrupted_sessions_on_boot().unwrap();
        assert_eq!(recovered, 1);

        let after_boot = store.get_or_create_session(sid).unwrap();
        assert_eq!(after_boot.state, SessionState::Idle);
        assert!(after_boot.active_task.is_none());
        assert!(after_boot.pending_queue.is_empty());

        // Next user message transitions immediately instead of entering pending_queue!
        let (_, outcome) = store
            .submit_command(
                sid,
                "t-fresh",
                "Fresh message after reboot",
                ClientOrigin::DesktopStudio,
                false,
            )
            .unwrap();
        assert!(matches!(outcome, DispatchOutcome::Transitioned { .. }));

        // Queue item removal & force_reset_session promotion also work deterministically
        let (_, q1) = store
            .submit_command(sid, "t-q1", "Queue 1", ClientOrigin::DesktopStudio, false)
            .unwrap();
        let (_, q2) = store
            .submit_command(sid, "t-q2", "Queue 2", ClientOrigin::DesktopStudio, false)
            .unwrap();
        let DispatchOutcome::Queued { command: c1, .. } = q1 else {
            panic!("expected queued");
        };
        assert!(matches!(q2, DispatchOutcome::Queued { .. }));
        let (after_rm, removed) = store.remove_queued_command(sid, &c1.queue_id).unwrap();
        assert!(removed);
        assert_eq!(after_rm.pending_queue.len(), 1);

        let (promoted_machine, promoted) = store
            .force_reset_session(sid, false, "User clicked Run now", None)
            .unwrap();
        assert_eq!(promoted_machine.state, SessionState::Planning);
        assert_eq!(promoted.unwrap().0.task_id, "t-q2");
        assert!(promoted_machine.pending_queue.is_empty());
    }

    /// A chat in which a plan is made while work waits for it.
    fn planning_chat() -> (MirkStore, String) {
        let store = MirkStore::open_in_memory().unwrap();
        let sid = store.create_thread("chat", "proj", "").unwrap().session_id;
        for (task, plans) in [("t-1", true), ("t-2", false)] {
            let mut chat = waiting_chat(task, &[]);
            chat.as_mut().unwrap().request["plan_first"] = plans.into();
            let from = ClientOrigin::DesktopStudio;
            store
                .submit_with_chat(&sid, task, task, from, false, chat)
                .unwrap();
        }
        (store, sid)
    }

    fn ids(store: &MirkStore) -> Vec<String> {
        let messages = store.list_messages("chat").unwrap().into_iter();
        messages.map(|message| message.message_id).collect()
    }

    #[test]
    fn work_that_waits_for_a_plan_does_not_begin_when_it_is_stopped() {
        let (store, sid) = planning_chat();
        let stop = || {
            store
                .force_reset_session(&sid, false, "Stop", None)
                .unwrap()
        };
        // A Stop that comes late, or from a second window, starts nothing either.
        for _ in 0..2 {
            let (machine, next) = stop();
            assert!(next.is_none());
            assert_eq!(machine.pending_queue.len(), 1);
            assert_eq!(machine.state, SessionState::Idle);
            assert_eq!(ids(&store), ["user-t-1"]);
        }
        let run = || store.run_held(&sid).unwrap();
        assert_eq!(run().1.unwrap().0.task_id, "t-2");
        // The same click from a second window stops nothing.
        let (machine, next) = run();
        assert!(next.is_none());
        assert_eq!(machine.active_task.unwrap().task_id, "t-2");

        let (store, sid) = planning_chat();
        let (machine, next) = store.force_reset_session(&sid, true, "Stop", None).unwrap();
        assert!(next.is_none());
        assert_eq!(machine.state, SessionState::Idle);
        assert!(machine.pending_queue.is_empty());
    }

    #[test]
    fn a_plan_stays_after_a_restart_and_the_work_behind_it_is_named() {
        let (store, sid) = planning_chat();
        let mark = |id: &str, role: &str, mark: PlanMark| {
            let text = "1. A".to_string();
            let message = MirkStore::note_of("chat", id.to_string(), role, text);
            let planning = Some(mark);
            let message = ChatMessageRecord {
                planning,
                ..message
            };
            store.append_message(&message).unwrap();
        };
        mark("user-t-1", "user", PlanMark::Asked);
        mark("m-1", "assistant", PlanMark::Proposed { said: None });
        let state = |id: &str| {
            let messages = store.list_messages("chat").unwrap();
            let message = messages.into_iter().find(|m| m.message_id == id);
            message.unwrap().plan_state
        };
        assert_eq!(state("m-1"), Some(PlanState::Waiting));
        assert_eq!(state("user-t-1"), None);
        // What the tool read while it made the plan is a part of that.
        store
            .force_reset_session(&sid, true, "the plan is done", None)
            .unwrap();
        for (task, chat) in [("t-3", true), ("t-4", false)] {
            let mut turn = waiting_chat(task, &[]);
            turn.as_mut().unwrap().request["plan_first"] = chat.into();
            let from = ClientOrigin::DesktopStudio;
            store
                .submit_with_chat(&sid, task, task, from, false, turn)
                .unwrap();
        }
        mark("user-t-3", "user", PlanMark::Asked);
        mark("m-3", "assistant", PlanMark::Proposed { said: None });
        assert_eq!(state("m-1"), Some(PlanState::Changed));
        {
            let mut guard = store.lock();
            let tx = guard.transaction().unwrap();
            let mut machine = MirkStore::load_or_init_in_tx(&tx, &sid).unwrap();
            machine.state = SessionState::Completed;
            assert!(!machine.has_next());
            MirkStore::persist_machine_and_deltas(&tx, &machine, machine.history.len()).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(store.recover_interrupted_sessions_on_boot().unwrap(), 1);
        let ids = ids(&store);
        // Nothing is said about the plan: it was finished.
        assert!(!ids.iter().any(|id| id == "error-restart-t-3"), "{ids:?}");
        assert!(ids.iter().any(|id| id == "error-restart-t-4"), "{ids:?}");
        assert_eq!(state("m-3"), Some(PlanState::Left));
        let start = || PlanMark::Started {
            plan: "m-3".to_string(),
            cut: false,
        };
        mark("user-t-5", "user", start());
        assert_eq!(state("m-3"), Some(PlanState::Started));

        // Whoever stops the work can start the plan again, also after something was shown, and also
        // when Mirk was closed.
        let begin = |task: &str| {
            let mut turn = waiting_chat(task, &[]);
            turn.as_mut().unwrap().request["starts_plan"] = "m-3".into();
            let from = ClientOrigin::DesktopStudio;
            store
                .submit_with_chat(&sid, task, task, from, false, turn)
                .unwrap();
            mark(&format!("user-{task}"), "user", start());
        };
        for (task, shown) in [("t-6", false), ("t-7", true)] {
            begin(task);
            assert_eq!(state("m-3"), Some(PlanState::Started), "{task}");
            let text = "It begins.".to_string();
            let answer = MirkStore::note_of("chat", format!("m-{task}"), "assistant", text);
            let answer = shown.then_some((task, &answer));
            store
                .force_reset_session(&sid, false, "Stop", answer)
                .unwrap();
            assert_eq!(state("m-3"), Some(PlanState::Unfinished), "{task}");
        }
        begin("t-8");
        let text = "It begins.".to_string();
        let answer = MirkStore::note_of("chat", "m-8".to_string(), "assistant", text);
        store.keep_unsaved_answer(&sid, "t-8", &answer).unwrap();
        store.recover_interrupted_sessions_on_boot().unwrap();
        assert_eq!(state("m-3"), Some(PlanState::Unfinished));

        // A page that only asks for the last messages hears of it too.
        let end = store.last_messages("chat", 1).unwrap();
        assert_eq!(end.messages.len(), 1);
        assert!(end.all > 5 && end.messages[0].plan_state.is_none());
        let all = store.list_messages("chat").unwrap().into_iter();
        let plans = all.filter_map(|m| Some((m.message_id, m.plan_state?)));
        assert_eq!(end.plans, plans.collect());
        assert_eq!(end.plans.get("m-3"), Some(&PlanState::Unfinished));
    }

    #[test]
    fn a_held_message_can_be_handed_to_an_answer_of_its_kind() {
        let (store, sid) = planning_chat();
        let send = |task: &str| {
            let from = ClientOrigin::DesktopStudio;
            let chat = waiting_chat(task, &[]);
            store
                .submit_with_chat(&sid, task, task, from, false, chat)
                .unwrap();
        };
        let held = || {
            let machine = store.get_or_create_session(&sid).unwrap();
            let queue = machine.pending_queue.into_iter();
            queue
                .map(|next| (next.task_id, next.held))
                .collect::<Vec<_>>()
        };
        let id = {
            let machine = store.get_or_create_session(&sid).unwrap();
            machine.pending_queue[0].queue_id.clone()
        };
        // No work goes into a plan, nor to nobody.
        store.send_waiting_now(&sid, &id).unwrap().unwrap();
        assert_eq!(held(), [("t-2".to_string(), true)]);
        store
            .force_reset_session(&sid, false, "Stop", None)
            .unwrap();
        store.send_waiting_now(&sid, &id).unwrap().unwrap();
        assert_eq!(held(), [("t-2".to_string(), true)]);
        send("t-3");
        send("t-4");
        let (two, four) = ("t-2".to_string(), "t-4".to_string());
        assert_eq!(held(), [(two.clone(), true), (four.clone(), false)]);
        store.send_waiting_now(&sid, &id).unwrap().unwrap();
        assert_eq!(held(), [(two, false), (four, false)]);
    }

    #[test]
    fn a_stopped_answer_is_saved_only_while_its_task_runs() {
        let store = MirkStore::open_in_memory().unwrap();
        let chat = store.create_thread("t", "demo", "Stop").unwrap();
        let (sid, id) = (chat.session_id.as_str(), chat.thread_id.as_str());
        let submit = |task: &str| {
            let turn = mirk_core::state_machine::ChatTurn {
                thread_id: id.to_string(),
                request: serde_json::json!({}),
                approval: Default::default(),
                claimed: false,
                needs_resubmission: false,
            };
            store
                .submit_with_chat(sid, task, "q", ClientOrigin::Web, false, Some(turn))
                .unwrap();
        };
        let row = |message_id: &str| ChatMessageRecord {
            message_id: message_id.to_string(),
            thread_id: id.to_string(),
            seq: 0,
            role: "assistant".to_string(),
            content: "half".to_string(),
            model_slug: None,
            model_name: None,
            effort: None,
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: None,
            pictures: Vec::new(),
            work: None,
            planning: None,
            plan_state: None,
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        };
        let stop = |task: &str, answer: &ChatMessageRecord| {
            store
                .force_reset_session(sid, false, "Stop", Some((task, answer)))
                .unwrap();
            let messages = store.list_messages(id).unwrap();
            messages
                .into_iter()
                .map(|m| m.message_id)
                .collect::<Vec<_>>()
        };
        submit("one");
        submit("two");
        // The turn had not saved the person's message yet; it is never lost.
        assert_eq!(stop("one", &row("m1")), ["user-one", "m1"]);
        // "one" was over when this Stop came: the next task runs, or none.
        assert_eq!(stop("one", &row("m2")), ["user-one", "m1", "user-two"]);
        assert_eq!(stop("two", &row("m3")), ["user-one", "m1", "user-two"]);
    }
}
