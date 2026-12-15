ALTER TABLE jobs ADD COLUMN cleanup_scan TEXT;

CREATE TABLE cleanup_candidates (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    path TEXT NOT NULL,
    search_path TEXT NOT NULL,
    categories BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'needs_confirmation', 'scan_issue')),
    selectable BOOLEAN NOT NULL,
    bytes BIGINT CHECK (bytes >= 0),
    payload TEXT NOT NULL,
    stamp TEXT,
    PRIMARY KEY (job_id, id)
);

CREATE TABLE cleanup_members (
    job_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    id TEXT NOT NULL,
    path TEXT NOT NULL,
    payload TEXT NOT NULL,
    stamp TEXT,
    PRIMARY KEY (job_id, candidate_id, id),
    FOREIGN KEY (job_id, candidate_id) REFERENCES cleanup_candidates(job_id, id) ON DELETE CASCADE
);
