ALTER TABLE jobs ADD COLUMN root_key TEXT;

CREATE TABLE file_intents (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);
