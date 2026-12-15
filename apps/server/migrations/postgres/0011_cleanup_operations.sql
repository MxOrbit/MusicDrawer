ALTER TABLE cleanup_candidates ADD COLUMN execution_status TEXT
    CHECK (execution_status IN ('pending', 'cleaned_automatically', 'cleaned_manually', 'invalidated', 'failed'));
ALTER TABLE cleanup_candidates ADD COLUMN execution_reason TEXT;
ALTER TABLE cleanup_members ADD COLUMN execution_status TEXT
    CHECK (execution_status IN ('pending', 'cleaned_automatically', 'cleaned_manually', 'invalidated', 'failed'));
ALTER TABLE cleanup_members ADD COLUMN execution_reason TEXT;

CREATE TABLE cleanup_operations (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    position BIGINT,
    request_id TEXT COLLATE "C",
    request_hash TEXT,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
    created_at BIGINT NOT NULL,
    finished_at BIGINT,
    error TEXT,
    total BIGINT NOT NULL DEFAULT 0,
    processed BIGINT NOT NULL DEFAULT 0,
    cleaned BIGINT NOT NULL DEFAULT 0,
    failed BIGINT NOT NULL DEFAULT 0,
    invalidated BIGINT NOT NULL DEFAULT 0,
    deferred BIGINT NOT NULL DEFAULT 0,
    freed_bytes BIGINT NOT NULL DEFAULT 0,
    unknown_freed_bytes BIGINT NOT NULL DEFAULT 0,
    CHECK ((position IS NULL AND id = job_id AND request_id IS NULL AND request_hash IS NULL)
        OR (position IS NOT NULL AND id <> job_id AND request_id IS NOT NULL AND request_hash IS NOT NULL)),
    UNIQUE (job_id, id),
    UNIQUE (job_id, request_id)
);

CREATE UNIQUE INDEX cleanup_operations_running_job ON cleanup_operations (job_id)
    WHERE status = 'running';
CREATE UNIQUE INDEX cleanup_operations_admission ON cleanup_operations (position)
    WHERE position IS NOT NULL AND status IN ('queued', 'running');
CREATE INDEX cleanup_operations_history ON cleanup_operations (job_id, position DESC)
    WHERE position IS NOT NULL;

CREATE TABLE cleanup_targets (
    job_id TEXT COLLATE "C" NOT NULL,
    operation_id TEXT COLLATE "C" NOT NULL,
    ordinal BIGINT NOT NULL,
    candidate_id TEXT COLLATE "C" NOT NULL,
    member_id TEXT COLLATE "C",
    path TEXT COLLATE "C" NOT NULL,
    checkpoint TEXT,
    result TEXT,
    PRIMARY KEY (operation_id, ordinal),
    FOREIGN KEY (job_id, operation_id) REFERENCES cleanup_operations(job_id, id) ON DELETE CASCADE,
    FOREIGN KEY (job_id, candidate_id) REFERENCES cleanup_candidates(job_id, id) ON DELETE CASCADE,
    FOREIGN KEY (job_id, candidate_id, member_id) REFERENCES cleanup_members(job_id, candidate_id, id) ON DELETE CASCADE
);

CREATE INDEX cleanup_targets_entry ON cleanup_targets (job_id, candidate_id, member_id);
CREATE INDEX cleanup_targets_pending ON cleanup_targets (operation_id, ordinal) WHERE result IS NULL;
CREATE INDEX cleanup_targets_checkpoint ON cleanup_targets (job_id, operation_id, ordinal) WHERE checkpoint IS NOT NULL;
CREATE INDEX cleanup_targets_open_checkpoint ON cleanup_targets (operation_id, ordinal)
    WHERE checkpoint IS NOT NULL AND result IS NULL;
