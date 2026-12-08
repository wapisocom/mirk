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

CREATE TABLE IF NOT EXISTS connected_models (
    slug VARCHAR(128) PRIMARY KEY,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    auth_source VARCHAR(64) NOT NULL DEFAULT 'sdk_or_cli',
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- schema v4: provider-discovered models (NULL provider_id = BenchLM-seeded row)
    provider_id VARCHAR(64) NULL,
    api_model_id VARCHAR(256) NULL,
    display_name VARCHAR(256) NULL,
    context_window BIGINT NULL,
    source VARCHAR(32) NULL,
    runnable_via VARCHAR(16) NULL,
    available BOOLEAN NOT NULL DEFAULT TRUE,
    discovered_at TIMESTAMPTZ NULL,
    benchlm_match VARCHAR(128) NULL
);

CREATE TABLE IF NOT EXISTS chat_threads (
    thread_id VARCHAR(128) PRIMARY KEY,
    folder VARCHAR(128) NOT NULL DEFAULT 'mirk-core',
    title TEXT NOT NULL,
    session_id VARCHAR(128) NOT NULL,
    source_agent VARCHAR(64) NOT NULL DEFAULT 'mirk',
    external_session_id VARCHAR(190) NULL,
    resume_cmd TEXT NULL,
    subagent_count INTEGER NOT NULL DEFAULT 0,
    handoff_from VARCHAR(64) NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS chat_messages (
    message_id VARCHAR(128) PRIMARY KEY,
    thread_id VARCHAR(128) NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
    seq BIGINT NOT NULL,
    role VARCHAR(32) NOT NULL,
    content TEXT NOT NULL,
    model_slug VARCHAR(128) NULL,
    model_name VARCHAR(128) NULL,
    effort VARCHAR(32) NULL,
    selection_reason TEXT NULL,
    saved_tokens_pct DOUBLE PRECISION NULL,
    code_diff_json JSONB NULL,
    handoff_json JSONB NULL,
    arbiter_json JSONB NULL,
    needs_approval BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS thread_tasks (
    task_id VARCHAR(128) PRIMARY KEY,
    thread_id VARCHAR(128) NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
    step_index INTEGER NOT NULL,
    title TEXT NOT NULL,
    status VARCHAR(32) NOT NULL,
    model_name VARCHAR(128) NOT NULL,
    effort VARCHAR(32) NOT NULL
);
