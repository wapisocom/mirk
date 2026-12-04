-- Mirk Phase 1 PostgreSQL Schema (for mirkd --mode hub Cloud Deployments)

CREATE TABLE IF NOT EXISTS sessions (
    session_id VARCHAR(128) PRIMARY KEY,
    state VARCHAR(32) NOT NULL CHECK (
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
    transition_seq BIGINT NOT NULL DEFAULT 0,
    next_queue_seq BIGINT NOT NULL DEFAULT 1,
    last_arbiter_score DOUBLE PRECISION NULL,
    snapshot_json JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS state_transitions (
    id BIGSERIAL PRIMARY KEY,
    session_id VARCHAR(128) NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    seq BIGINT NOT NULL,
    from_state VARCHAR(32) NOT NULL,
    to_state VARCHAR(32) NOT NULL,
    event_name VARCHAR(64) NOT NULL,
    note TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT chk_forbid_direct_exec_complete CHECK (NOT (from_state = 'EXECUTING' AND to_state = 'COMPLETED')),
    UNIQUE (session_id, seq)
);

CREATE TABLE IF NOT EXISTS pending_queue (
    queue_id VARCHAR(160) PRIMARY KEY,
    session_id VARCHAR(128) NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    seq_no BIGINT NOT NULL,
    task_id VARCHAR(128) NOT NULL,
    prompt TEXT NOT NULL,
    origin VARCHAR(32) NOT NULL,
    requires_approval_on_commit BOOLEAN NOT NULL DEFAULT FALSE,
    enqueued_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (session_id, seq_no)
);

CREATE INDEX IF NOT EXISTS idx_pending_fifo_pg ON pending_queue(session_id, seq_no ASC);

CREATE TABLE IF NOT EXISTS skill_telemetry (
    skill_id VARCHAR(190) NOT NULL,
    task_category VARCHAR(64) NOT NULL,
    successes BIGINT NOT NULL DEFAULT 0,
    failures BIGINT NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (skill_id, task_category)
);

CREATE TABLE IF NOT EXISTS arbiter_audits (
    id BIGSERIAL PRIMARY KEY,
    session_id VARCHAR(128) NOT NULL,
    total_score DOUBLE PRECISION NOT NULL,
    passed BOOLEAN NOT NULL,
    report_json JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
