ALTER TABLE jobs
    DROP CONSTRAINT jobs_status_check,
    ADD CONSTRAINT jobs_status_check CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled')),
    ADD COLUMN cancel_requested BIGINT NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1));

ALTER TABLE job_items ADD COLUMN updated_fields TEXT NOT NULL DEFAULT '[]';

CREATE TABLE job_deferred_files (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    reason TEXT NOT NULL,
    retry_at BIGINT NOT NULL,
    delay_ms BIGINT NOT NULL CHECK (delay_ms >= 0),
    missing_fields TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (job_id, path)
);

CREATE INDEX job_deferred_files_due ON job_deferred_files (job_id, retry_at);

CREATE INDEX job_deferred_files_reason_path ON job_deferred_files (job_id, reason, path);

CREATE TABLE job_move_receipts (
    root_key TEXT COLLATE "C" NOT NULL,
    old_path TEXT COLLATE "C" NOT NULL,
    identity TEXT COLLATE "C" NOT NULL,
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    actual_path TEXT COLLATE "C" NOT NULL,
    output_version TEXT COLLATE "C",
    output_observation TEXT,
    PRIMARY KEY (root_key, old_path, identity)
);

CREATE INDEX job_move_receipts_job ON job_move_receipts (job_id);
CREATE INDEX job_move_receipts_version ON job_move_receipts (root_key, old_path, output_version);

CREATE TABLE job_path_identities (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    identity TEXT,
    PRIMARY KEY (job_id, path)
);
