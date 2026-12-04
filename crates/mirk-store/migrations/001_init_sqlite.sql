-- Mirk Phase 1 SQLite WAL Schema
-- Enforces state validity and forbids direct EXECUTING -> COMPLETED transitions at DB level.

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    state TEXT NOT NULL CHECK (
        state IN (
            'IDLE',
            'PLANNING',
            'WAITING_SKILL_CONFIRM',
            'EXECUTING',
            'VERIFYING',
            'WAITING_APPROVAL',
            'COMPLETED',
            'FAILED',
            'ROLLED_BACK'
        )
    ),
    transition_seq INTEGER NOT NULL DEFAULT 0,
    next_queue_seq INTEGER NOT NULL DEFAULT 1,
    last_arbiter_score REAL NULL,
    snapshot_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS state_transitions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    from_state TEXT NOT NULL,
    to_state TEXT NOT NULL,
    event_name TEXT NOT NULL,
    note TEXT NOT NULL,
    created_at TEXT NOT NULL,
    CHECK (NOT (from_state = 'EXECUTING' AND to_state = 'COMPLETED')),
    UNIQUE (session_id, seq)
);

CREATE TABLE IF NOT EXISTS pending_queue (
    queue_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    seq_no INTEGER NOT NULL,
    task_id TEXT NOT NULL,
    prompt TEXT NOT NULL,
    origin TEXT NOT NULL,
    requires_approval_on_commit INTEGER NOT NULL DEFAULT 0,
    enqueued_at TEXT NOT NULL,
    UNIQUE (session_id, seq_no)
);

CREATE INDEX IF NOT EXISTS idx_pending_fifo ON pending_queue(session_id, seq_no ASC);

CREATE TABLE IF NOT EXISTS skill_telemetry (
    skill_id TEXT NOT NULL,
    task_category TEXT NOT NULL,
    successes INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (skill_id, task_category)
);

CREATE TABLE IF NOT EXISTS arbiter_audits (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    total_score REAL NOT NULL,
    passed INTEGER NOT NULL,
    report_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);
