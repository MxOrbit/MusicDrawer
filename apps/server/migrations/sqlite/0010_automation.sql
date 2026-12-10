CREATE TABLE source_runs (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    source_id TEXT NOT NULL,
    action TEXT NOT NULL,
    mode TEXT NOT NULL,
    settings TEXT,
    grace_seconds BIGINT NOT NULL,
    wait_for TEXT,
    catch_up BOOLEAN NOT NULL DEFAULT FALSE,
    sealed BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX source_runs_schedule ON source_runs (source_id, action, settings);

CREATE TABLE source_action_seen (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    job_id TEXT NOT NULL,
    PRIMARY KEY (source_id, action, path)
);

CREATE TABLE source_schedule_ticks (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    due BIGINT NOT NULL,
    PRIMARY KEY (source_id, action)
);

CREATE TABLE source_scan_entries (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);

CREATE TABLE library_imports (
    root_key TEXT NOT NULL,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (root_key, path)
);

CREATE TABLE source_output_transitions (
    root_key TEXT NOT NULL,
    input_path TEXT NOT NULL,
    input_version TEXT NOT NULL,
    output_path TEXT NOT NULL,
    output_version TEXT NOT NULL,
    PRIMARY KEY (root_key, input_path, input_version, output_path, output_version)
);
