CREATE TABLE IF NOT EXISTS archive_scope_targets (
    root_key TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    input_id TEXT NOT NULL REFERENCES inventory_files(id) ON DELETE CASCADE,
    slot TEXT NOT NULL,
    input_path TEXT NOT NULL,
    input_revision BIGINT NOT NULL,
    input_identity TEXT NOT NULL,
    input_version TEXT NOT NULL,
    target_path TEXT NOT NULL,
    target_id TEXT REFERENCES inventory_files(id) ON DELETE CASCADE,
    target_revision BIGINT,
    target_identity TEXT,
    target_version TEXT,
    proof TEXT NOT NULL,
    verified_at BIGINT NOT NULL,
    PRIMARY KEY (root_key, scope_key, input_id, slot),
    CHECK (
        (target_id IS NULL AND target_revision IS NULL AND target_identity IS NULL AND target_version IS NULL)
        OR (target_id IS NOT NULL AND target_revision IS NOT NULL AND target_identity IS NOT NULL AND target_version IS NOT NULL)
    )
);

CREATE INDEX IF NOT EXISTS archive_scope_targets_by_input ON archive_scope_targets (input_id);
CREATE INDEX IF NOT EXISTS archive_scope_targets_by_target ON archive_scope_targets (target_id)
    WHERE target_id IS NOT NULL;
