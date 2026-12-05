-- Mirk SQLite WAL Schema: Authoritative State Machine, Connected Models, Chat Threads & Tasks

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

CREATE TABLE IF NOT EXISTS connected_models (
    slug TEXT PRIMARY KEY,
    enabled INTEGER NOT NULL DEFAULT 1,
    auth_source TEXT NOT NULL DEFAULT 'sdk_or_cli',
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS connected_providers (
    provider_id TEXT PRIMARY KEY,
    enabled INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS project_folders (
    folder_name TEXT PRIMARY KEY,
    working_dir TEXT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS chat_threads (
    thread_id TEXT PRIMARY KEY,
    folder TEXT NOT NULL DEFAULT 'genel',
    working_dir TEXT NULL,
    title TEXT NOT NULL,
    session_id TEXT NOT NULL,
    source_agent TEXT NOT NULL DEFAULT 'mirk',
    external_session_id TEXT NULL,
    resume_cmd TEXT NULL,
    subagent_count INTEGER NOT NULL DEFAULT 0,
    handoff_from TEXT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS chat_messages (
    message_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    model_slug TEXT NULL,
    model_name TEXT NULL,
    effort TEXT NULL,
    selection_reason TEXT NULL,
    saved_tokens_pct REAL NULL,
    code_diff_json TEXT NULL,
    handoff_json TEXT NULL,
    needs_approval INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_messages_thread ON chat_messages(thread_id, seq ASC);

CREATE TABLE IF NOT EXISTS thread_tasks (
    task_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
    step_index INTEGER NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    model_name TEXT NOT NULL,
    effort TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_thread_tasks_order ON thread_tasks(thread_id, step_index ASC);
