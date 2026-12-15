ALTER TABLE jobs ADD COLUMN cleanup_scan TEXT;

CREATE TABLE cleanup_candidates (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    id TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    search_path TEXT COLLATE "C" NOT NULL,
    categories BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'needs_confirmation', 'scan_issue')),
    selectable BOOLEAN NOT NULL,
    bytes BIGINT CHECK (bytes >= 0),
    payload TEXT NOT NULL,
    stamp TEXT,
    PRIMARY KEY (job_id, id)
);

CREATE TABLE cleanup_members (
    job_id TEXT COLLATE "C" NOT NULL,
    candidate_id TEXT COLLATE "C" NOT NULL,
    id TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    stamp TEXT,
    PRIMARY KEY (job_id, candidate_id, id),
    FOREIGN KEY (job_id, candidate_id) REFERENCES cleanup_candidates(job_id, id) ON DELETE CASCADE
);
