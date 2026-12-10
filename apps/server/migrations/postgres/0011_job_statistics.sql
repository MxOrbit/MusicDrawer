CREATE TABLE job_statistics (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    started_at BIGINT,
    finished_at BIGINT,
    timed_files BIGINT NOT NULL DEFAULT 0,
    file_ms BIGINT NOT NULL DEFAULT 0,
    read_ms BIGINT NOT NULL DEFAULT 0,
    file_wait_ms BIGINT NOT NULL DEFAULT 0,
    write_ms BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE job_file_statistics (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    started_at BIGINT NOT NULL,
    finished_at BIGINT,
    waiting_since BIGINT,
    PRIMARY KEY (job_id, path)
);

CREATE INDEX job_file_statistics_waiting
ON job_file_statistics (job_id, path) WHERE waiting_since IS NOT NULL;

CREATE TABLE job_provider_statistics (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    requests BIGINT NOT NULL DEFAULT 0,
    failures BIGINT NOT NULL DEFAULT 0,
    consecutive_failures BIGINT NOT NULL DEFAULT 0,
    rate_limited BIGINT NOT NULL DEFAULT 0,
    request_ms BIGINT NOT NULL DEFAULT 0,
    rate_wait_ms BIGINT NOT NULL DEFAULT 0,
    last_reason TEXT,
    last_at BIGINT,
    last_path TEXT,
    failure_path_count BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, provider)
);

CREATE TABLE job_provider_failure_paths (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (job_id, provider, path)
);

CREATE TABLE provider_cooldowns (
    provider TEXT PRIMARY KEY NOT NULL,
    resume_at BIGINT NOT NULL
);
