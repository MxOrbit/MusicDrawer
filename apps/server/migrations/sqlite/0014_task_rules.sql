CREATE TABLE task_rules (
    id TEXT PRIMARY KEY NOT NULL,
    version BIGINT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('tag', 'archive_music', 'cleanup_scan')),
    config TEXT NOT NULL,
    UNIQUE (id, kind)
);

CREATE TABLE task_rule_references (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    directory TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    rule_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY (source_id, plan_id, step_id),
    FOREIGN KEY (rule_id, kind) REFERENCES task_rules (id, kind) ON DELETE NO ACTION
);

CREATE INDEX task_rule_references_by_rule ON task_rule_references (rule_id, directory, plan_id, step_id);
