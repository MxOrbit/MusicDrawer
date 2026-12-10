CREATE TABLE jobs_v7 (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums')),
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
    archive_inputs_sealed BIGINT NOT NULL DEFAULT 0 CHECK (archive_inputs_sealed IN (0, 1))
);

INSERT INTO jobs_v7 (id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin, group_albums)
SELECT id, kind, directory, options, created_at, status, reason,
    updated, unchanged, skipped, failed, missing_tags, root_key, tagging, selection, archive, origin, group_albums
FROM jobs;

-- The migration connection pauses foreign keys while the parent table is
-- replaced. Child foreign keys and triggers keep referencing jobs by name.
PRAGMA legacy_alter_table = ON;
DROP TABLE jobs;
ALTER TABLE jobs_v7 RENAME TO jobs;
PRAGMA legacy_alter_table = OFF;

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');

CREATE TABLE archive_album_groups (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    album_root TEXT NOT NULL,
    intent TEXT,
    PRIMARY KEY (job_id, album_root)
);

CREATE INDEX archive_album_repairs ON archive_album_groups (job_id, album_root) WHERE intent IS NOT NULL;

CREATE TABLE archive_album_inputs (
    job_id TEXT NOT NULL,
    album_root TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (job_id, album_root, path),
    FOREIGN KEY (job_id, album_root) REFERENCES archive_album_groups (job_id, album_root) ON DELETE CASCADE
);
