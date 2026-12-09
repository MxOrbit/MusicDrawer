ALTER TABLE jobs
    DROP CONSTRAINT jobs_kind_check,
    ADD CONSTRAINT jobs_kind_check CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks'));

ALTER TABLE jobs ADD COLUMN archive TEXT;
