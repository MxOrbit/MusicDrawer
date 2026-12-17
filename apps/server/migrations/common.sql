CREATE TABLE queue_clock (
    singleton INTEGER NOT NULL PRIMARY KEY CHECK (singleton = 1),
    last_position BIGINT NOT NULL CHECK (last_position >= 0)
);
CREATE TABLE queue_entries (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    position BIGINT NOT NULL UNIQUE CHECK (position > 0),
    single_edit BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE TABLE duplicate_queue (
    id TEXT PRIMARY KEY NOT NULL,
    position BIGINT NOT NULL UNIQUE,
    job_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    paths TEXT NOT NULL,
    request TEXT NOT NULL,
    started BOOLEAN NOT NULL DEFAULT FALSE,
    busy_wait TEXT,
    UNIQUE (job_id, group_id),
    FOREIGN KEY (job_id, group_id) REFERENCES duplicate_groups(job_id, group_id) ON DELETE CASCADE
);
CREATE INDEX jobs_admission ON jobs (root_key, id)
    WHERE status IN ('queued', 'running');
INSERT INTO queue_clock (singleton, last_position) VALUES (1, 0);
CREATE TABLE workflow_steps (
    run_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    step_id TEXT NOT NULL UNIQUE REFERENCES jobs(id) ON DELETE CASCADE,
    ordinal BIGINT NOT NULL CHECK (ordinal > 0),
    step_key TEXT NOT NULL,
    cancelled_with_run BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (run_id, ordinal),
    UNIQUE (run_id, step_key)
);
CREATE TABLE task_work (
    step_id TEXT PRIMARY KEY NOT NULL,
    run_id TEXT NOT NULL,
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    queue_id TEXT REFERENCES queue_entries(job_id) ON DELETE CASCADE,
    cleanup_id TEXT REFERENCES cleanup_operations(id) ON DELETE CASCADE,
    duplicate_id TEXT REFERENCES duplicate_queue(id) ON DELETE CASCADE,
    payload TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'running', 'waiting', 'finished', 'cancelled')),
    wake_at BIGINT,
    claim_token TEXT,
    CHECK (
        (queue_id IS NOT NULL AND queue_id = run_id AND job_id = step_id
            AND cleanup_id IS NULL AND duplicate_id IS NULL)
        OR (queue_id IS NULL AND run_id = step_id AND (
            (cleanup_id IS NOT NULL AND cleanup_id = step_id AND duplicate_id IS NULL)
            OR (duplicate_id IS NOT NULL AND duplicate_id = step_id AND cleanup_id IS NULL)
        ))
    ),
    CHECK ((state = 'running') = (claim_token IS NOT NULL)),
    CHECK ((state = 'waiting') = (wake_at IS NOT NULL))
);
CREATE INDEX task_work_run ON task_work (run_id);
CREATE INDEX task_work_jobs ON task_work (job_id);
CREATE UNIQUE INDEX task_work_in_flight ON task_work (run_id) WHERE state = 'running';
CREATE INDEX task_work_wake ON task_work (wake_at) WHERE state = 'waiting';
CREATE TABLE job_stage_progress (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    stages TEXT NOT NULL
);
CREATE TABLE listener_batches (
    run_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    source_id TEXT NOT NULL,
    scan_id TEXT,
    input_count BIGINT NOT NULL CHECK (input_count > 0),
    ordinal BIGINT NOT NULL
);
CREATE UNIQUE INDEX listener_batches_by_source
    ON listener_batches (source_id, ordinal DESC);
CREATE TABLE listener_incidents (
    source_id TEXT PRIMARY KEY NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
    incident_id TEXT NOT NULL,
    message TEXT NOT NULL
);

CREATE TABLE job_frozen_files (
    job_id TEXT NOT NULL,
    path TEXT NOT NULL,
    physical_id TEXT NOT NULL,
    version TEXT,
    PRIMARY KEY (job_id, path),
    FOREIGN KEY (job_id, path) REFERENCES job_path_identities(job_id, path) ON DELETE CASCADE
);

CREATE TABLE job_file_details (
    result_id TEXT NOT NULL PRIMARY KEY REFERENCES job_items(id) ON DELETE CASCADE,
    details TEXT NOT NULL
);
CREATE TABLE job_album_actions (
    result_id TEXT NOT NULL REFERENCES job_items(id) ON DELETE CASCADE,
    reason TEXT NOT NULL,
    PRIMARY KEY (result_id, reason)
);
CREATE TABLE album_copy_proofs (
    job_id TEXT NOT NULL,
    path TEXT NOT NULL,
    target TEXT NOT NULL,
    proof TEXT NOT NULL,
    PRIMARY KEY (job_id, path, target),
    FOREIGN KEY (job_id, path) REFERENCES file_intents(job_id, path) ON DELETE CASCADE
);
CREATE INDEX album_copy_targets ON album_copy_proofs (target, job_id, path);

CREATE TABLE archive_outputs (
    root_key TEXT NOT NULL,
    target_key TEXT NOT NULL,
    request_key TEXT NOT NULL,
    source TEXT NOT NULL,
    proposed TEXT NOT NULL,
    target TEXT NOT NULL,
    proof TEXT NOT NULL,
    PRIMARY KEY (root_key, target_key)
);
CREATE INDEX archive_outputs_by_source
    ON archive_outputs (root_key, request_key);
CREATE TABLE archive_disposition_work (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    root_key TEXT NOT NULL,
    winner_key TEXT NOT NULL,
    winner TEXT NOT NULL,
    payload TEXT NOT NULL,
    recovering BOOLEAN NOT NULL,
    PRIMARY KEY (job_id, winner_key)
);

CREATE TABLE job_failures (
    job_id TEXT NOT NULL PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
    failure TEXT NOT NULL
);
CREATE TABLE task_file_work (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    stage TEXT NOT NULL,
    path TEXT NOT NULL,
    payload TEXT NOT NULL,
    reason TEXT NOT NULL,
    retry_at BIGINT NOT NULL,
    delay_ms BIGINT NOT NULL CHECK (delay_ms >= 0),
    wait_started_at BIGINT,
    missing_fields TEXT NOT NULL DEFAULT '[]',
    diagnostic TEXT,
    PRIMARY KEY (job_id, stage, path)
);
CREATE INDEX task_file_work_due ON task_file_work (job_id, stage, retry_at, path);
CREATE INDEX task_file_work_reason_path ON task_file_work (job_id, reason, path);

CREATE TABLE manual_job_configs (
    root_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    directory TEXT NOT NULL,
    config TEXT NOT NULL,
    position BIGINT NOT NULL,
    PRIMARY KEY (root_key, kind, directory)
);
CREATE INDEX manual_job_configs_latest ON manual_job_configs (root_key, kind, position DESC);
