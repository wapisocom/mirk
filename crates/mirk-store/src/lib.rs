use anyhow::{Context, Result};
use chrono::Utc;
use mirk_core::{
    embedded_benchlm_catalog, ArbiterReport, ClientOrigin, DispatchOutcome, PendingCommand,
    SessionEvent, SessionMachine, TaskCategory, TransitionRecord,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

const SQLITE_SCHEMA: &str = include_str!("../migrations/001_init_sqlite.sql");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectedModelRecord {
    pub slug: String,
    pub enabled: bool,
    pub auth_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectFolderRecord {
    pub folder_name: String,
    pub working_dir: Option<String>,
    pub created_at: String,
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
}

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
    pub needs_approval: bool,
    pub created_at: String,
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
}

/// After deleting chat history, make sure the removed content does not linger on
/// disk: `secure_delete` zeroes freed pages, the checkpoint flushes and truncates
/// the WAL file (which may still hold old copies of the pages).
fn purge_freed_pages(conn: &Connection) {
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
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
        let conn = Connection::open(path.as_ref())
            .with_context(|| format!("Failed to open SQLite database {:?}", path.as_ref()))?;
        let store = Self::init_conn(conn)?;
        restrict_db_permissions(path.as_ref(), created_parent);
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("Failed to open in-memory SQLite DB")?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA secure_delete = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        conn.execute_batch(SQLITE_SCHEMA)?;
        // Provider-side sessions (e.g. Claude Code session ids) created from Mirk threads,
        // so local-history discovery doesn't import them a second time.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS linked_external_sessions (
                external_session_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
                created_at TEXT NOT NULL
             );",
        )?;

        // Seamless in-place column upgrade for pre-existing user SQLite DBs
        let _ = conn.execute(
            "ALTER TABLE chat_threads ADD COLUMN working_dir TEXT NULL",
            [],
        );

        // Automatically purge legacy sample/seed threads from earlier builds if present
        conn.execute_batch(
            "DELETE FROM chat_threads WHERE thread_id IN (
                'th-win-bridge', 'th-devsly-mcp', 'th-cc-webhook', 'th-core-router', 'th-ag-sync-live'
             );
             DELETE FROM sessions WHERE session_id IN (
                'sess-th-win-bridge', 'sess-th-devsly-mcp', 'sess-th-cc-webhook', 'sess-th-core-router', 'sess-th-ag-sync-live'
             );",
        )?;

        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM connected_models", [], |r| r.get(0))?;
        if count == 0 {
            let now = Utc::now().to_rfc3339();
            for m in embedded_benchlm_catalog() {
                conn.execute(
                    "INSERT INTO connected_models (slug, enabled, auth_source, updated_at) VALUES (?1, ?2, ?3, ?4)",
                    params![m.slug, 1, "sdk_or_cli", now],
                )?;
            }
        }

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn provider_preferences(&self) -> Result<HashMap<String, bool>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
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

    pub fn set_provider_enabled(&self, provider_id: &str, enabled: bool) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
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
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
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
        })
    }

    pub fn list_project_folders(&self) -> Result<Vec<ProjectFolderRecord>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut stmt = guard.prepare(
            "SELECT folder_name, working_dir, created_at FROM project_folders ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ProjectFolderRecord {
                folder_name: row.get(0)?,
                working_dir: row.get(1)?,
                created_at: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_folder_working_dir(&self, folder_name: &str) -> Result<Option<String>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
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
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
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
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard.execute(
            "INSERT INTO connected_models (slug, enabled, auth_source, updated_at)
             VALUES (?1, ?2, 'sdk_or_cli', ?3)
             ON CONFLICT(slug) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at",
            params![slug, i32::from(enabled), Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn ensure_catalog_connections_seeded(
        &self,
        models: &[mirk_core::BenchLmModelProfile],
    ) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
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

    pub fn list_threads(&self) -> Result<Vec<ChatThreadSummary>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut stmt = guard.prepare(
            "SELECT thread_id, folder, working_dir, title, session_id, source_agent, external_session_id,
                    resume_cmd, subagent_count, handoff_from, created_at, updated_at
             FROM chat_threads
             ORDER BY updated_at DESC
             LIMIT 200",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ChatThreadSummary {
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
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn create_thread(
        &self,
        thread_id: &str,
        folder: &str,
        title: &str,
    ) -> Result<ChatThreadSummary> {
        let known_dir = self.get_folder_working_dir(folder).ok().flatten();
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
        let known_dir = self.get_folder_working_dir(folder).ok().flatten();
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
        let _ = self.get_or_create_session(&session_id)?;
        let _ = self.upsert_project_folder(folder, working_dir);

        let now = Utc::now().to_rfc3339();
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard.execute(
            "INSERT OR IGNORE INTO chat_threads (
                thread_id, folder, working_dir, title, session_id, source_agent,
                external_session_id, resume_cmd, subagent_count, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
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
                now
            ],
        )?;

        Ok(ChatThreadSummary {
            thread_id: thread_id.to_string(),
            folder: folder.to_string(),
            working_dir: working_dir.map(ToString::to_string),
            title: title.to_string(),
            session_id,
            source_agent: source_agent.to_string(),
            external_session_id: external_session_id.map(ToString::to_string),
            resume_cmd: resume_cmd.map(ToString::to_string),
            subagent_count,
            handoff_from: None,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn mark_thread_handoff(&self, thread_id: &str, from_agent: &str) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard.execute(
            "UPDATE chat_threads SET handoff_from = ?2, updated_at = ?3 WHERE thread_id = ?1",
            params![thread_id, from_agent, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn get_thread(&self, thread_id: &str) -> Result<Option<ChatThreadSummary>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard
            .query_row(
                "SELECT thread_id, folder, working_dir, title, session_id, source_agent, external_session_id,
                        resume_cmd, subagent_count, handoff_from, created_at, updated_at
                 FROM chat_threads WHERE thread_id = ?1",
                params![thread_id],
                |row| {
                    Ok(ChatThreadSummary {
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
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn update_thread_title(&self, thread_id: &str, title: &str) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard.execute(
            "UPDATE chat_threads SET title = ?2, updated_at = ?3 WHERE thread_id = ?1",
            params![thread_id, title, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Remembers the provider-side session behind a thread (and its resume command).
    pub fn link_thread_external_session(
        &self,
        thread_id: &str,
        external_session_id: &str,
        resume_cmd: &str,
    ) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard.execute(
            "UPDATE chat_threads SET external_session_id = ?2, resume_cmd = ?3 WHERE thread_id = ?1",
            params![thread_id, external_session_id, resume_cmd],
        )?;
        guard.execute(
            "INSERT OR IGNORE INTO linked_external_sessions (external_session_id, thread_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![external_session_id, thread_id, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// True when a provider session already belongs to a Mirk thread.
    pub fn is_external_session_linked(&self, external_session_id: &str) -> Result<bool> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let n: i64 = guard.query_row(
            "SELECT (SELECT COUNT(*) FROM linked_external_sessions WHERE external_session_id = ?1)",
            params![external_session_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn delete_thread(&self, thread_id: &str) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard.execute(
            "DELETE FROM chat_threads WHERE thread_id = ?1",
            params![thread_id],
        )?;
        purge_freed_pages(&guard);
        Ok(())
    }

    /// Deletes every thread imported from the given source agents (e.g. `claude_code`).
    /// Messages and tasks are removed via `ON DELETE CASCADE`. Returns the number of threads removed.
    pub fn delete_threads_by_sources(&self, sources: &[&str]) -> Result<usize> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut removed = 0usize;
        for src in sources {
            removed += guard.execute(
                "DELETE FROM chat_threads WHERE source_agent = ?1",
                params![src],
            )?;
        }
        if removed > 0 {
            purge_freed_pages(&guard);
        }
        Ok(removed)
    }

    pub fn append_message(&self, msg: &ChatMessageRecord) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let next_seq: i64 = guard.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_messages WHERE thread_id = ?1",
            params![msg.thread_id],
            |r| r.get(0),
        )?;
        let diff_json = msg
            .code_diff
            .as_ref()
            .and_then(|d| serde_json::to_string(d).ok());
        let handoff_json = msg
            .handoff
            .as_ref()
            .and_then(|h| serde_json::to_string(h).ok());
        guard.execute(
            "INSERT INTO chat_messages (
                message_id, thread_id, seq, role, content, model_slug, model_name,
                effort, selection_reason, saved_tokens_pct, code_diff_json, handoff_json, needs_approval, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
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
                i32::from(msg.needs_approval),
                msg.created_at,
            ],
        )?;
        guard.execute(
            "UPDATE chat_threads SET updated_at = ?2 WHERE thread_id = ?1",
            params![msg.thread_id, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn list_messages(&self, thread_id: &str) -> Result<Vec<ChatMessageRecord>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut stmt = guard.prepare(
            "SELECT message_id, thread_id, seq, role, content, model_slug, model_name,
                    effort, selection_reason, saved_tokens_pct, code_diff_json, handoff_json, needs_approval, created_at
             FROM chat_messages
             WHERE thread_id = ?1
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| {
            let diff_str: Option<String> = row.get(10)?;
            let code_diff = diff_str.and_then(|s| serde_json::from_str(&s).ok());
            let handoff_str: Option<String> = row.get(11)?;
            let handoff = handoff_str.and_then(|s| serde_json::from_str(&s).ok());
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
                needs_approval: row.get::<_, i32>(12)? != 0,
                created_at: row.get(13)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn replace_thread_tasks(&self, thread_id: &str, tasks: &[ThreadTaskItem]) -> Result<()> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let tx = guard.transaction()?;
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

    pub fn update_task_status(&self, task_id: &str, status: &str) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        guard.execute(
            "UPDATE thread_tasks SET status = ?2 WHERE task_id = ?1",
            params![task_id, status],
        )?;
        Ok(())
    }

    pub fn list_thread_tasks(&self, thread_id: &str) -> Result<Vec<ThreadTaskItem>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut stmt = guard.prepare(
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
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;

        let existing: Option<String> = guard
            .query_row(
                "SELECT snapshot_json FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(json) = existing {
            let machine: SessionMachine = serde_json::from_str(&json)?;
            return Ok(machine);
        }

        let machine = SessionMachine::new(session_id);
        let json = serde_json::to_string(&machine)?;
        guard.execute(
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

    pub fn list_sessions(&self) -> Result<Vec<SessionMachine>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut stmt = guard
            .prepare("SELECT snapshot_json FROM sessions ORDER BY updated_at DESC LIMIT 100")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let json = r?;
            out.push(serde_json::from_str(&json)?);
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
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let tx = guard.transaction()?;

        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        let outcome =
            machine.submit_command(task_id, prompt, origin, requires_approval_on_commit)?;

        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok((machine, outcome))
    }

    pub fn apply_event(
        &self,
        session_id: &str,
        event: SessionEvent,
    ) -> Result<(SessionMachine, TransitionRecord)> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let tx = guard.transaction()?;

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
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let tx = guard.transaction()?;

        let mut machine = Self::load_or_init_in_tx(&tx, session_id)?;
        let prev_hist_len = machine.history.len();
        let popped = machine.drain_next_queued_if_ready()?;

        Self::persist_machine_and_deltas(&tx, &machine, prev_hist_len)?;
        tx.commit()?;
        Ok((machine, popped))
    }

    pub fn record_arbiter_audit(&self, session_id: &str, report: &ArbiterReport) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let json = serde_json::to_string(report)?;
        guard.execute(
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
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let cat_str = serde_json::to_value(category)?
            .as_str()
            .unwrap_or("complex_code")
            .to_string();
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

    fn load_or_init_in_tx(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
    ) -> Result<SessionMachine> {
        let existing: Option<String> = tx
            .query_row(
                "SELECT snapshot_json FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(json) = existing {
            Ok(serde_json::from_str(&json)?)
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
        tx: &rusqlite::Transaction<'_>,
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
                machine.state.as_str(),
                machine.transition_seq as i64,
                machine.next_queue_seq as i64,
                machine.last_arbiter_score,
                json,
                Utc::now().to_rfc3339(),
            ],
        )?;

        for rec in machine.history.iter().skip(prev_hist_len) {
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
            let origin_str = serde_json::to_value(cmd.origin)?
                .as_str()
                .unwrap_or("cli")
                .to_string();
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
}
