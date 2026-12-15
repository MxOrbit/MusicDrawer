CREATE TABLE IF NOT EXISTS job_music_evidence (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);
