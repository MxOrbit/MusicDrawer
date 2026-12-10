CREATE TABLE jobs_v12 (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums', 'find_duplicates', 'refine')),
    directory TEXT NOT NULL,
    options TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled')),
    reason TEXT,
    updated BIGINT NOT NULL DEFAULT 0,
    unchanged BIGINT NOT NULL DEFAULT 0,
    skipped BIGINT NOT NULL DEFAULT 0,
    failed BIGINT NOT NULL DEFAULT 0,
    missing_tags BIGINT NOT NULL DEFAULT 0,
    root_key TEXT,
    tagging TEXT,
    selection TEXT,
    archive TEXT,
    origin TEXT,
    group_albums TEXT,
    archive_albums TEXT,
    duplicates TEXT,
    archive_inputs_sealed BIGINT NOT NULL DEFAULT 0 CHECK (archive_inputs_sealed IN (0, 1)),
    cancel_requested BIGINT NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1))
);

INSERT INTO jobs_v12 (id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin, group_albums,
    archive_albums, duplicates, archive_inputs_sealed)
SELECT id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin, group_albums,
    archive_albums, duplicates, archive_inputs_sealed
FROM jobs;

-- The migration connection pauses foreign keys while the parent table is
-- replaced. Child foreign keys and triggers keep referencing jobs by name.
PRAGMA legacy_alter_table = ON;
DROP TABLE jobs;
ALTER TABLE jobs_v12 RENAME TO jobs;
PRAGMA legacy_alter_table = OFF;

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');

ALTER TABLE job_items ADD COLUMN updated_fields TEXT NOT NULL DEFAULT '[]';

CREATE TABLE job_deferred_files (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    reason TEXT NOT NULL,
    retry_at BIGINT NOT NULL,
    delay_ms BIGINT NOT NULL CHECK (delay_ms >= 0),
    missing_fields TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (job_id, path)
);

CREATE INDEX job_deferred_files_due ON job_deferred_files (job_id, retry_at);

CREATE INDEX job_deferred_files_reason_path ON job_deferred_files (job_id, reason, path);

CREATE TABLE job_move_receipts (
    root_key TEXT NOT NULL,
    old_path TEXT NOT NULL,
    identity TEXT NOT NULL,
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    actual_path TEXT NOT NULL,
    output_version TEXT,
    output_observation TEXT,
    PRIMARY KEY (root_key, old_path, identity)
);

CREATE INDEX job_move_receipts_job ON job_move_receipts (job_id);
CREATE INDEX job_move_receipts_version ON job_move_receipts (root_key, old_path, output_version);

CREATE TABLE job_path_identities (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    identity TEXT,
    PRIMARY KEY (job_id, path)
);
