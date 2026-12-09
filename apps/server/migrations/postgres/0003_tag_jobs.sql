ALTER TABLE jobs
    DROP CONSTRAINT jobs_kind_check,
    ADD CONSTRAINT jobs_kind_check CHECK (kind IN ('scan', 'rename', 'tag'));

ALTER TABLE jobs ADD COLUMN tagging TEXT, ADD COLUMN selection TEXT;
