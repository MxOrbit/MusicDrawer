ALTER TABLE jobs ADD COLUMN usage_complete BOOLEAN NOT NULL DEFAULT TRUE;
UPDATE jobs SET usage_complete = FALSE;

ALTER TABLE job_provider_statistics ADD COLUMN requests_started BIGINT NOT NULL DEFAULT 0;
UPDATE job_provider_statistics SET requests_started = requests;
ALTER TABLE job_provider_statistics ADD COLUMN cache_hits BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_provider_statistics ADD COLUMN shared_requests BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_provider_statistics ADD COLUMN associations BIGINT NOT NULL DEFAULT 0;

ALTER TABLE job_statistics ADD COLUMN running_ms BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_statistics ADD COLUMN queued_ms BIGINT NOT NULL DEFAULT 0;
ALTER TABLE job_statistics ADD COLUMN running_since BIGINT;
ALTER TABLE job_statistics ADD COLUMN queued_since BIGINT;
ALTER TABLE job_statistics ADD COLUMN paused_at BIGINT;

UPDATE job_statistics SET
    running_ms = CASE WHEN finished_at > started_at THEN finished_at - started_at ELSE 0 END,
    queued_ms = CASE WHEN COALESCE(started_at, finished_at) > jobs.created_at
        THEN COALESCE(started_at, finished_at) - jobs.created_at ELSE 0 END,
    running_since = CASE WHEN finished_at IS NULL THEN started_at END,
    paused_at = finished_at
FROM jobs WHERE jobs.id = job_statistics.job_id;

CREATE TABLE job_processed_albums (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    directory TEXT COLLATE "C" NOT NULL CHECK (directory <> ''),
    PRIMARY KEY (job_id, directory)
);
