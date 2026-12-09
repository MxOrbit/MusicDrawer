ALTER TABLE jobs ADD COLUMN origin TEXT;

CREATE TABLE sources (
    id TEXT PRIMARY KEY NOT NULL,
    config TEXT NOT NULL,
    root_key TEXT NOT NULL,
    directory TEXT NOT NULL,
    revision BIGINT NOT NULL
);
CREATE INDEX sources_root ON sources (root_key);

CREATE TABLE source_seen (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (source_id, path)
);

CREATE TABLE source_claims (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);

CREATE TABLE own_outputs (
    root_key TEXT NOT NULL,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (root_key, path, version)
);
