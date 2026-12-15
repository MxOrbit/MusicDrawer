ALTER TABLE jobs ADD COLUMN archive_kind TEXT NOT NULL DEFAULT 'scan'
    CHECK (archive_kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums', 'archive_music', 'find_duplicates', 'refine'));
UPDATE jobs SET archive_kind = kind;
DROP INDEX jobs_watch_batch;
ALTER TABLE jobs DROP COLUMN kind;
ALTER TABLE jobs RENAME COLUMN archive_kind TO kind;
CREATE INDEX jobs_watch_batch ON jobs (watch_batch_id, kind);
