CREATE TABLE jobs_v8 (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums', 'find_duplicates')),
    directory TEXT NOT NULL,
    options TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed')),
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
    archive_inputs_sealed BIGINT NOT NULL DEFAULT 0 CHECK (archive_inputs_sealed IN (0, 1))
);

INSERT INTO jobs_v8 (id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin, group_albums,
    archive_albums, archive_inputs_sealed)
SELECT id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin, group_albums,
    archive_albums, archive_inputs_sealed
FROM jobs;

-- The migration connection pauses foreign keys while the parent table is
-- replaced. Child foreign keys and triggers keep referencing jobs by name.
PRAGMA legacy_alter_table = ON;
DROP TABLE jobs;
ALTER TABLE jobs_v8 RENAME TO jobs;
PRAGMA legacy_alter_table = OFF;

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');

CREATE TABLE duplicate_groups (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    group_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('open', 'kept', 'deleting', 'resolved', 'conflict')),
    has_strict BIGINT NOT NULL CHECK (has_strict IN (0, 1)),
    has_weak BIGINT NOT NULL CHECK (has_weak IN (0, 1)),
    group_json TEXT NOT NULL,
    evidence TEXT NOT NULL,
    action TEXT,
    PRIMARY KEY (job_id, group_id),
    CHECK ((state = 'deleting' AND action IS NOT NULL) OR (state <> 'deleting' AND action IS NULL))
);

CREATE INDEX duplicate_groups_strict ON duplicate_groups (job_id, group_id) WHERE has_strict = 1;
CREATE INDEX duplicate_groups_weak ON duplicate_groups (job_id, group_id) WHERE has_weak = 1;
CREATE INDEX duplicate_groups_actions ON duplicate_groups (job_id, group_id) WHERE action IS NOT NULL;
