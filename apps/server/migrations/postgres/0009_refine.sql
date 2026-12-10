ALTER TABLE jobs
    DROP CONSTRAINT jobs_kind_check,
    ADD CONSTRAINT jobs_kind_check CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums', 'find_duplicates', 'refine'));

CREATE TABLE refinement_inputs (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);
