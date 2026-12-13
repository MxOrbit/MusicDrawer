CREATE TABLE IF NOT EXISTS album_work (
    root_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    work_key TEXT NOT NULL,
    source_path TEXT NOT NULL,
    target_path TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (root_key, kind, work_key)
);

CREATE TABLE IF NOT EXISTS job_file_moves (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    input_key TEXT NOT NULL,
    original_path TEXT NOT NULL,
    source_path TEXT NOT NULL,
    target_path TEXT NOT NULL,
    identity TEXT NOT NULL,
    PRIMARY KEY (job_id, input_key)
);

CREATE TABLE IF NOT EXISTS job_sidecars (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    directory_key TEXT NOT NULL,
    directory TEXT NOT NULL,
    snapshot TEXT NOT NULL,
    checkpoint TEXT,
    PRIMARY KEY (job_id, directory_key)
);
