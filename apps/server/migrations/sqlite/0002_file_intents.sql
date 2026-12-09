ALTER TABLE jobs ADD COLUMN root_key TEXT;

CREATE TABLE file_intents (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);
