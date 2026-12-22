//! Google Jules cloud sessions through the official Jules REST API
//! (`https://jules.googleapis.com/v1alpha`, `X-Goog-Api-Key` header).
//!
//! Mirk lists the user's Jules sessions and their activities read-only and imports them as
//! cloud chats. The key lives in `~/.mirk/credentials.json` (or `JULES_API_KEY` /
//! `MIRK_JULES_API_KEY`) and is only ever sent in the request header.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::Value;

use crate::morse_agent::{load_stored_credentials, validate_api_key_input};
use crate::session_importer::{
    dedup_keep_order, is_safe_resume_id, last_path_segment, redact_sensitive_text, title_from_text,
    ExternalAgentSource, ImportedAgentSession, ImportedTurn,
};

pub const JULES_API_BASE: &str = "https://jules.googleapis.com/v1alpha";
/// Where a user creates a Jules API key.
pub const JULES_KEY_PAGE: &str = "https://jules.google.com/settings#api";
/// Folder used for sessions without a GitHub repository.
pub const JULES_FOLDER: &str = "Jules";

const KEY_ENV_VARS: [&str; 2] = ["MIRK_JULES_API_KEY", "JULES_API_KEY"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Most sessions read per sync (one page of the list).
const MAX_SESSIONS: usize = 30;
/// Most activity pages read per session (100 activities each).
const MAX_ACTIVITY_PAGES: usize = 3;
/// Most progress titles kept on one reply.
const MAX_PROGRESS_STEPS: usize = 12;

// ---------------------------------------------------------------------------------------------
// API key

/// The key from the environment, else from `~/.mirk/credentials.json`.
pub fn jules_api_key(home: &Path) -> Option<String> {
    jules_key_from_env().or_else(|| load_stored_credentials(home).jules_api_key)
}

fn jules_key_from_env() -> Option<String> {
    KEY_ENV_VARS
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `"environment"`, `"settings"` or `"none"`: where the key comes from, without revealing it.
pub fn jules_key_source(home: &Path) -> &'static str {
    if jules_key_from_env().is_some() {
        "environment"
    } else if load_stored_credentials(home).jules_api_key.is_some() {
        "settings"
    } else {
        "none"
    }
}

pub fn save_jules_api_key(home: &Path, api_key: &str) -> Result<()> {
    let key = validate_api_key_input(api_key)?;
    let mut creds = crate::morse_agent::credentials_to_change(home)?;
    creds.jules_api_key = Some(key);
    crate::morse_agent::write_stored_credentials(home, &creds)
}

pub fn clear_jules_api_key(home: &Path) -> Result<()> {
    let mut creds = crate::morse_agent::credentials_to_change(home)?;
    if creds.jules_api_key.take().is_none() {
        return Ok(());
    }
    crate::morse_agent::write_stored_credentials(home, &creds)
}

// ---------------------------------------------------------------------------------------------
// Last sync (shown in the Cloud tab)

/// Outcome of the latest Jules sync in this process.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct JulesSyncState {
    /// RFC 3339 time of the latest sync attempt.
    pub at: Option<String>,
    /// Sessions read by that sync.
    pub sessions: usize,
    /// Why it failed (never contains the key).
    pub error: Option<String>,
}

fn sync_state() -> &'static std::sync::Mutex<JulesSyncState> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<JulesSyncState>> =
        std::sync::OnceLock::new();
    STATE.get_or_init(Default::default)
}

pub fn record_jules_sync(result: Result<usize, String>) {
    if let Ok(mut s) = sync_state().lock() {
        s.at = Some(chrono::Utc::now().to_rfc3339());
        match result {
            Ok(n) => {
                s.sessions = n;
                s.error = None;
            }
            Err(e) => s.error = Some(e),
        }
    }
}

/// True when no sync ran in the last `min_gap` (background syncs must not hammer the API).
pub fn jules_sync_due(min_gap: Duration) -> bool {
    let Some(at) = last_jules_sync().at else {
        return true;
    };
    chrono::DateTime::parse_from_rfc3339(&at)
        .map(|t| {
            let age = chrono::Utc::now().signed_duration_since(t);
            age.to_std().map_or(true, |age| age >= min_gap)
        })
        .unwrap_or(true)
}

pub fn last_jules_sync() -> JulesSyncState {
    sync_state().lock().map(|s| s.clone()).unwrap_or_default()
}

pub fn forget_jules_sync() {
    if let Ok(mut s) = sync_state().lock() {
        *s = JulesSyncState::default();
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP

async fn get_json(http: &reqwest::Client, url: &str, key: &str) -> Result<Value> {
    let resp = http
        .get(url)
        .header("X-Goog-Api-Key", key)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            anyhow!(
                "Could not reach Jules ({}).",
                if e.is_timeout() {
                    "timed out"
                } else {
                    "network error"
                }
            )
        })?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!(
            "Jules rejected this API key. Create a new one in Jules settings."
        ));
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(anyhow!(
            "Jules is rate limiting requests. Try again in a minute."
        ));
    }
    if !status.is_success() {
        return Err(anyhow!("Jules answered HTTP {}.", status.as_u16()));
    }
    resp.json::<Value>()
        .await
        .map_err(|_| anyhow!("Jules sent a reply Mirk could not read."))
}

/// One cheap call that proves the key works.
pub async fn verify_jules_key(http: &reqwest::Client, base: &str, key: &str) -> Result<()> {
    let base = base.trim_end_matches('/');
    get_json(http, &format!("{base}/sessions?pageSize=1"), key)
        .await
        .map(|_| ())
}

/// Reads the newest sessions and their activities.
pub async fn fetch_jules_sessions(
    http: &reqwest::Client,
    base: &str,
    key: &str,
) -> Result<Vec<ImportedAgentSession>> {
    use futures_util::StreamExt;

    let base = base.trim_end_matches('/');
    let list = get_json(
        http,
        &format!("{base}/sessions?pageSize={MAX_SESSIONS}"),
        key,
    )
    .await?;
    let sessions: Vec<Value> = list
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let imported: Vec<Option<ImportedAgentSession>> = futures_util::stream::iter(sessions)
        .map(|session| async move {
            let id = session_id(&session)?;
            let mut activities = Vec::new();
            let mut token: Option<String> = None;
            for _ in 0..MAX_ACTIVITY_PAGES {
                let mut url = format!("{base}/sessions/{id}/activities?pageSize=100");
                if let Some(t) = &token {
                    url.push_str("&pageToken=");
                    url.push_str(&urlencode(t));
                }
                // A session whose activities fail still shows its prompt.
                let Ok(page) = get_json(http, &url, key).await else {
                    break;
                };
                if let Some(items) = page.get("activities").and_then(Value::as_array) {
                    activities.extend(items.iter().cloned());
                }
                token = page
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                if token.is_none() {
                    break;
                }
            }
            jules_session_to_imported(&session, &activities)
        })
        .buffer_unordered(4)
        .collect()
        .await;

    Ok(imported.into_iter().flatten().collect())
}

pub(crate) fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Conversion

pub(crate) fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for k in path {
        cur = cur.get(*k)?;
    }
    cur.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// The session id: `id`, else the last part of `name` (`sessions/{id}`).
pub(crate) fn session_id(session: &Value) -> Option<String> {
    str_at(session, &["id"])
        .map(ToString::to_string)
        .or_else(|| {
            str_at(session, &["name"]).and_then(|n| n.rsplit('/').next().map(ToString::to_string))
        })
        .filter(|id| is_safe_resume_id(id))
}

/// `sources/github/owner/repo` -> `repo`.
fn repo_folder(session: &Value) -> String {
    str_at(session, &["sourceContext", "source"])
        .filter(|s| s.split('/').count() >= 3)
        .and_then(last_path_segment)
        .unwrap_or_else(|| JULES_FOLDER.to_string())
}

pub(crate) fn pull_requests(session: &Value) -> Vec<(String, String)> {
    session
        .get("outputs")
        .and_then(Value::as_array)
        .map(|outs| {
            outs.iter()
                .filter_map(|o| {
                    let url = str_at(o, &["pullRequest", "url"])?.to_string();
                    let title = str_at(o, &["pullRequest", "title"])
                        .unwrap_or("Pull request")
                        .to_string();
                    Some((title, url))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn plan_text(plan: &Value) -> Option<String> {
    let mut steps: Vec<(i64, String)> = plan
        .get("steps")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|s| {
            let title = str_at(s, &["title"])?;
            let index = s.get("index").and_then(Value::as_i64).unwrap_or(i64::MAX);
            Some((index, title.to_string()))
        })
        .collect();
    if steps.is_empty() {
        return None;
    }
    steps.sort_by_key(|(i, _)| *i);
    let lines: Vec<String> = steps
        .iter()
        .enumerate()
        .map(|(n, (_, t))| format!("{}. {t}", n + 1))
        .collect();
    Some(format!("Plan:\n{}", lines.join("\n")))
}

pub(crate) fn patch_paths(patch: &str, out: &mut BTreeSet<String>) {
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            let path = path.trim();
            if !path.is_empty() {
                out.insert(path.to_string());
            }
        }
    }
}

/// Turns one Jules session and its activities into a Mirk chat. Pure, for tests.
pub fn jules_session_to_imported(
    session: &Value,
    activities: &[Value],
) -> Option<ImportedAgentSession> {
    let id = session_id(session)?;
    let created = str_at(session, &["createTime"]).map(ToString::to_string);
    let prompt = str_at(session, &["prompt"]).map(ToString::to_string);

    let mut turns: Vec<ImportedTurn> = Vec::new();
    let mut touched = BTreeSet::new();
    let mut pending: Vec<String> = Vec::new();

    let assistant =
        |content: String, ts: Option<String>, key: String, tools: Vec<String>| ImportedTurn {
            role: "assistant".to_string(),
            content: redact_sensitive_text(&content),
            model_hint: Some("Jules".to_string()),
            tool_actions: tools,
            timestamp: ts,
            key: Some(key),
        };

    if let Some(p) = &prompt {
        turns.push(ImportedTurn {
            role: "user".to_string(),
            content: redact_sensitive_text(p),
            model_hint: None,
            tool_actions: Vec::new(),
            timestamp: created.clone(),
            key: Some(format!("jules:{id}:prompt")),
        });
    }

    let mut ordered: Vec<&Value> = activities.iter().collect();
    ordered.sort_by(|a, b| {
        str_at(a, &["createTime"])
            .unwrap_or("")
            .cmp(str_at(b, &["createTime"]).unwrap_or(""))
    });

    for (n, act) in ordered.into_iter().enumerate() {
        let ts = str_at(act, &["createTime"]).map(ToString::to_string);
        let key = format!(
            "jules:{id}:{}",
            str_at(act, &["id"])
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("n{n}"))
        );
        if let Some(arts) = act.get("artifacts").and_then(Value::as_array) {
            for a in arts {
                if let Some(p) = str_at(a, &["changeSet", "gitPatch", "unidiffPatch"]) {
                    patch_paths(p, &mut touched);
                }
            }
        }

        if let Some(msg) = str_at(act, &["userMessaged", "userMessage"]) {
            // Jules repeats the starting prompt as its first user message.
            if prompt.as_deref() == Some(msg) {
                continue;
            }
            pending.clear();
            turns.push(ImportedTurn {
                role: "user".to_string(),
                content: redact_sensitive_text(msg),
                model_hint: None,
                tool_actions: Vec::new(),
                timestamp: ts,
                key: Some(key),
            });
        } else if let Some(msg) = str_at(act, &["agentMessaged", "agentMessage"]) {
            let tools = dedup_keep_order(std::mem::take(&mut pending));
            turns.push(assistant(msg.to_string(), ts, key, tools));
        } else if let Some(plan) = act.get("planGenerated").and_then(|p| p.get("plan")) {
            if let Some(text) = plan_text(plan) {
                turns.push(assistant(text, ts, key, Vec::new()));
            }
        } else if let Some(progress) = act.get("progressUpdated") {
            if let Some(title) = str_at(progress, &["title"]) {
                if pending.len() < MAX_PROGRESS_STEPS {
                    pending.push(title.to_string());
                }
            }
        } else if let Some(failed) = act.get("sessionFailed") {
            let reason = str_at(failed, &["reason"]).unwrap_or("no reason given");
            let tools = dedup_keep_order(std::mem::take(&mut pending));
            turns.push(assistant(
                format!("Jules could not finish: {reason}"),
                ts,
                key,
                tools,
            ));
        }
    }

    // Work still in progress: show what Jules is doing now.
    if !pending.is_empty() {
        let tools = dedup_keep_order(std::mem::take(&mut pending));
        let last = tools.last().cloned().unwrap_or_default();
        turns.push(assistant(
            format!("Working: {last}"),
            str_at(session, &["updateTime"]).map(ToString::to_string),
            format!("jules:{id}:progress"),
            tools,
        ));
    }

    for (title, url) in pull_requests(session) {
        if turns.iter().any(|t| t.content.contains(&url)) {
            continue;
        }
        turns.push(assistant(
            format!("Opened a pull request: {title}\n{url}"),
            str_at(session, &["updateTime"]).map(ToString::to_string),
            format!("jules:{id}:pr:{url}"),
            Vec::new(),
        ));
    }

    if turns.is_empty() {
        return None;
    }

    let title = str_at(session, &["title"])
        .map(|t| t.chars().take(72).collect::<String>())
        .or_else(|| prompt.as_deref().map(title_from_text))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "Jules session".to_string());

    Some(ImportedAgentSession {
        source: ExternalAgentSource::JulesCloud,
        external_session_id: format!("jules-{id}"),
        folder: repo_folder(session),
        working_dir: None,
        title,
        resume_cmd: None,
        subagent_count: 0,
        touched_files: touched.into_iter().collect(),
        turns,
        transcript_path: str_at(session, &["url"])
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("jules://sessions/{id}")),
        bad_lines: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session() -> Value {
        json!({
            "name": "sessions/123abc",
            "id": "123abc",
            "title": "Fix the login redirect",
            "prompt": "Fix the login redirect loop",
            "sourceContext": {
                "source": "sources/github/wapisocom/mirk",
                "githubRepoContext": { "startingBranch": "main" }
            },
            "state": "COMPLETED",
            "url": "https://jules.google.com/session/123abc",
            "createTime": "2026-12-20T10:00:00Z",
            "updateTime": "2026-12-20T10:20:00Z",
            "outputs": [{ "pullRequest": {
                "url": "https://github.com/wapisocom/mirk/pull/9",
                "title": "Fix login redirect loop"
            }}]
        })
    }

    #[test]
    fn a_finished_session_becomes_a_cloud_chat() {
        let activities = vec![
            json!({"id": "a4", "createTime": "2026-12-20T10:15:00Z", "originator": "agent",
                   "agentMessaged": {"agentMessage": "Fixed: the cookie path was wrong."},
                   "artifacts": [{"changeSet": {"gitPatch": {"unidiffPatch":
                       "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1 +1 @@\n-a\n+b\n"}}}]}),
            json!({"id": "a1", "createTime": "2026-12-20T10:00:01Z", "originator": "user",
                   "userMessaged": {"userMessage": "Fix the login redirect loop"}}),
            json!({"id": "a2", "createTime": "2026-12-20T10:01:00Z", "originator": "agent",
                   "planGenerated": {"plan": {"steps": [
                       {"title": "Write a test", "index": 1},
                       {"title": "Read the auth code", "index": 0}]}}}),
            json!({"id": "a3", "createTime": "2026-12-20T10:05:00Z", "originator": "agent",
                   "progressUpdated": {"title": "Running tests"}}),
            json!({"id": "a5", "createTime": "2026-12-20T10:16:00Z", "originator": "system",
                   "sessionCompleted": {}}),
        ];
        let s = jules_session_to_imported(&session(), &activities).unwrap();
        assert_eq!(s.source, ExternalAgentSource::JulesCloud);
        assert_eq!(s.external_session_id, "jules-123abc");
        assert_eq!(s.folder, "mirk");
        assert_eq!(s.title, "Fix the login redirect");
        assert_eq!(s.transcript_path, "https://jules.google.com/session/123abc");
        assert_eq!(s.touched_files, vec!["src/auth.rs".to_string()]);

        let roles: Vec<&str> = s.turns.iter().map(|t| t.role.as_str()).collect();
        // prompt (the repeated first user message is dropped), plan, reply, pull request
        assert_eq!(roles, ["user", "assistant", "assistant", "assistant"]);
        assert_eq!(
            s.turns[1].content,
            "Plan:\n1. Read the auth code\n2. Write a test"
        );
        assert_eq!(s.turns[2].tool_actions, vec!["Running tests".to_string()]);
        assert!(s.turns[3].content.contains("/pull/9"));
        let keys: BTreeSet<_> = s.turns.iter().filter_map(|t| t.key.clone()).collect();
        assert_eq!(keys.len(), s.turns.len(), "every turn has its own key");
    }

    #[test]
    fn a_running_session_shows_its_current_step() {
        let mut sess = session();
        sess["outputs"] = json!([]);
        sess["sourceContext"] = json!({});
        let activities = vec![json!({"id": "p1", "createTime": "2026-12-20T10:05:00Z",
            "progressUpdated": {"title": "Installing dependencies"}})];
        let s = jules_session_to_imported(&sess, &activities).unwrap();
        assert_eq!(s.folder, JULES_FOLDER);
        let last = s.turns.last().unwrap();
        assert_eq!(last.content, "Working: Installing dependencies");
    }

    #[test]
    fn unsafe_or_empty_sessions_are_skipped() {
        assert!(jules_session_to_imported(&json!({"id": "../../etc"}), &[]).is_none());
        assert!(jules_session_to_imported(&json!({"id": "ok1"}), &[]).is_none());
        let failed = vec![json!({"id": "f", "sessionFailed": {"reason": "tests failed"}})];
        let s = jules_session_to_imported(&json!({"name": "sessions/ok1"}), &failed).unwrap();
        assert_eq!(s.title, "Jules session");
        assert_eq!(s.turns[0].content, "Jules could not finish: tests failed");
    }

    #[test]
    fn page_tokens_are_url_encoded() {
        assert_eq!(urlencode("a b/c=="), "a%20b%2Fc%3D%3D");
    }
}
