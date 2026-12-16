ALTER TABLE jobs
    DROP CONSTRAINT jobs_kind_check,
    ADD CONSTRAINT jobs_kind_check
        CHECK (kind IN ('scan', 'tag', 'archive_music', 'find_duplicates', 'refine', 'workflow', 'library_delete'));

CREATE TABLE library_delete_confirmations (
    job_id TEXT COLLATE "C" PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    reservation_paths TEXT NOT NULL
);

CREATE INDEX cleanup_members_cleaned_by_job_entry ON cleanup_members (job_id, id)
    WHERE execution_status = 'cleaned_manually' AND stamp IS NOT NULL;
