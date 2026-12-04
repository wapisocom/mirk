use anyhow::{Context, Result};
use chrono::Utc;
use mirk_core::{
    ArbiterReport, ClientOrigin, DispatchOutcome, PendingCommand, SessionEvent, SessionMachine,
    TaskCategory, TransitionRecord,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Mutex};

const SQLITE_SCHEMA: &str = include_str!("../migrations/001_init_sqlite.sql");

/// Thread-safe ACID SQLite WAL persistence engine for `mirkd`.
#[derive(Clone)]
pub struct MirkStore {
    conn: Arc<Mutex<Connection>>,
}

impl MirkStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create DB directory {:?}", parent))?;
            }
        }
        let conn = Connection::open(path.as_ref())
            .with_context(|| format!("Failed to open SQLite database {:?}", path.as_ref()))?;
        Self::init_conn(conn)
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
             PRAGMA busy_timeout = 5000;",
        )?;
        conn.execute_batch(SQLITE_SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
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
        let mut stmt =
            guard.prepare("SELECT snapshot_json FROM sessions ORDER BY updated_at DESC LIMIT 100")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let json = r?;
            out.push(serde_json::from_str(&json)?);
        }
        Ok(out)
    }

    /// Atomically submits a task or appends it to `pending_queue` in strict FIFO order.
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

    /// Atomically applies a state transition event and persists audit + FIFO queue sync.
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

    /// Atomically drains the oldest command from `pending_queue` when session finishes a run.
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
        let (succ_inc, fail_inc) = if succeeded { (1i64, 0i64) } else { (0i64, 1i64) };
        guard.execute(
            "INSERT INTO skill_telemetry (skill_id, task_category, successes, failures, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(skill_id, task_category) DO UPDATE SET
                successes = successes + excluded.successes,
                failures = failures + excluded.failures,
                updated_at = excluded.updated_at",
            params![skill_id, cat_str, succ_inc, fail_inc, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    fn load_or_init_in_tx(tx: &rusqlite::Transaction<'_>, session_id: &str) -> Result<SessionMachine> {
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

        // Mirror authoritative FIFO pending_queue table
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
    fn persists_session_transitions_and_fifo_queue_atomically() {
        let store = MirkStore::open_in_memory().unwrap();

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

        // Enqueue while EXECUTING
        let (_, out2) = store
            .submit_command("s-db", "t2", "Mobile follow-up", ClientOrigin::Mobile, false)
            .unwrap();
        assert!(matches!(out2, DispatchOutcome::Queued { .. }));

        let reloaded = store.get_or_create_session("s-db").unwrap();
        assert_eq!(reloaded.state, SessionState::Executing);
        assert_eq!(reloaded.pending_queue.len(), 1);
        assert_eq!(reloaded.pending_queue[0].task_id, "t2");
    }
}
