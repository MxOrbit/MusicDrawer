-- Keep the parent table in place so cascading foreign keys retain their rows.
ALTER TABLE jobs ADD COLUMN kind_next TEXT NOT NULL DEFAULT 'scan'
    CHECK (kind_next IN ('scan', 'tag', 'archive_music', 'find_duplicates', 'refine', 'workflow', 'library_delete'));
UPDATE jobs SET kind_next = kind;
DROP INDEX jobs_watch_batch;
ALTER TABLE jobs DROP COLUMN kind;
ALTER TABLE jobs RENAME COLUMN kind_next TO kind;
CREATE INDEX jobs_watch_batch ON jobs (watch_batch_id, kind);

CREATE TABLE library_delete_confirmations (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    reservation_paths TEXT NOT NULL
);

CREATE INDEX cleanup_members_cleaned_by_job_entry ON cleanup_members (job_id, id)
    WHERE execution_status = 'cleaned_manually' AND stamp IS NOT NULL;
