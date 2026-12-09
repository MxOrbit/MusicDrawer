CREATE TABLE jobs_v4 (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks')),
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
    archive TEXT
);

INSERT INTO jobs_v4 (id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection)
SELECT id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection
FROM jobs;

-- The migration connection pauses foreign keys while the parent table is
-- replaced. Child foreign keys and triggers keep referencing jobs by name.
PRAGMA legacy_alter_table = ON;
DROP TABLE jobs;
ALTER TABLE jobs_v4 RENAME TO jobs;
PRAGMA legacy_alter_table = OFF;

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');
