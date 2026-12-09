CREATE TABLE jobs (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename')),
    directory TEXT NOT NULL,
    options TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed')),
    reason TEXT,
    updated BIGINT NOT NULL DEFAULT 0,
    unchanged BIGINT NOT NULL DEFAULT 0,
    skipped BIGINT NOT NULL DEFAULT 0,
    failed BIGINT NOT NULL DEFAULT 0,
    missing_tags BIGINT NOT NULL DEFAULT 0
);

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');

CREATE TABLE job_items (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    actual_path TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('updated', 'unchanged', 'skipped', 'failed')),
    reason TEXT,
    missing TEXT NOT NULL,
    media TEXT,
    PRIMARY KEY (job_id, path)
);

CREATE INDEX job_items_reason ON job_items (job_id, reason, path);
CREATE INDEX job_items_actual_path ON job_items (job_id, actual_path);

CREATE TRIGGER job_item_insert AFTER INSERT ON job_items
BEGIN
    UPDATE jobs SET
        updated = updated + (NEW.status = 'updated'),
        unchanged = unchanged + (NEW.status = 'unchanged'),
        skipped = skipped + (NEW.status = 'skipped'),
        failed = failed + (NEW.status = 'failed'),
        missing_tags = missing_tags + (NEW.missing <> '[]')
    WHERE id = NEW.job_id;
END;

CREATE TRIGGER job_item_update AFTER UPDATE ON job_items
BEGIN
    UPDATE jobs SET
        updated = updated + (NEW.status = 'updated') - (OLD.status = 'updated'),
        unchanged = unchanged + (NEW.status = 'unchanged') - (OLD.status = 'unchanged'),
        skipped = skipped + (NEW.status = 'skipped') - (OLD.status = 'skipped'),
        failed = failed + (NEW.status = 'failed') - (OLD.status = 'failed'),
        missing_tags = missing_tags + (NEW.missing <> '[]') - (OLD.missing <> '[]')
    WHERE id = NEW.job_id;
END;
