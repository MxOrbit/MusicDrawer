CREATE TABLE jobs_v6 (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums')),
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
    group_albums TEXT
);

INSERT INTO jobs_v6 (id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin)
SELECT id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin
FROM jobs;

-- The migration connection pauses foreign keys while the parent table is
-- replaced. Child foreign keys and triggers keep referencing jobs by name.
PRAGMA legacy_alter_table = ON;
DROP TABLE jobs;
ALTER TABLE jobs_v6 RENAME TO jobs;
PRAGMA legacy_alter_table = OFF;

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');

ALTER TABLE job_items ADD COLUMN links TEXT NOT NULL DEFAULT '[]';

CREATE TABLE managed_links (
    root_key TEXT NOT NULL,
    link_path TEXT NOT NULL,
    target_path TEXT NOT NULL,
    receipt TEXT NOT NULL,
    PRIMARY KEY (root_key, link_path)
);

CREATE INDEX managed_links_target ON managed_links (root_key, target_path);

CREATE TABLE album_directories (
    root_key TEXT NOT NULL,
    destination TEXT NOT NULL,
    release_key TEXT NOT NULL,
    directory TEXT NOT NULL,
    normalized_path TEXT NOT NULL,
    PRIMARY KEY (root_key, destination, release_key),
    UNIQUE (root_key, normalized_path)
);
