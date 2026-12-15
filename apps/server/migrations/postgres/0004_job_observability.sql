ALTER TABLE jobs ADD COLUMN usage_complete BOOLEAN NOT NULL DEFAULT TRUE;

ALTER TABLE job_provider_statistics ADD COLUMN requests_started BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_provider_statistics ADD COLUMN cache_hits BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_provider_statistics ADD COLUMN shared_requests BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_provider_statistics ADD COLUMN associations BIGINT NOT NULL DEFAULT 0;

ALTER TABLE job_statistics ADD COLUMN running_ms BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_statistics ADD COLUMN queued_ms BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_statistics ADD COLUMN running_since BIGINT;
ALTER TABLE job_statistics ADD COLUMN queued_since BIGINT;
ALTER TABLE job_statistics ADD COLUMN paused_at BIGINT;

CREATE TABLE job_processed_albums (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    directory TEXT COLLATE "C" NOT NULL CHECK (directory <> ''),
    PRIMARY KEY (job_id, directory)
);
