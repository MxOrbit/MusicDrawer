CREATE TABLE jobs_v3 (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename', 'tag')),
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
    selection TEXT
);

INSERT INTO jobs_v3 (id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key)
SELECT id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key
FROM jobs;

-- Foreign keys are paused on the migration connection. The child tables,
-- triggers and views already reference the final name of the parent table.
PRAGMA legacy_alter_table = ON;
DROP TABLE jobs;
ALTER TABLE jobs_v3 RENAME TO jobs;
PRAGMA legacy_alter_table = OFF;

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');
