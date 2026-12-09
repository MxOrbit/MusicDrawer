CREATE TABLE jobs (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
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
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    actual_path TEXT COLLATE "C" NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('updated', 'unchanged', 'skipped', 'failed')),
    reason TEXT COLLATE "C",
    missing TEXT NOT NULL,
    media TEXT,
    PRIMARY KEY (job_id, path)
);

CREATE INDEX job_items_reason ON job_items (job_id, reason, path);
CREATE INDEX job_items_actual_path ON job_items (job_id, actual_path);

CREATE FUNCTION update_job_counts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE jobs SET
        updated = updated + (NEW.status = 'updated')::int - COALESCE((OLD.status = 'updated')::int, 0),
        unchanged = unchanged + (NEW.status = 'unchanged')::int - COALESCE((OLD.status = 'unchanged')::int, 0),
        skipped = skipped + (NEW.status = 'skipped')::int - COALESCE((OLD.status = 'skipped')::int, 0),
        failed = failed + (NEW.status = 'failed')::int - COALESCE((OLD.status = 'failed')::int, 0),
        missing_tags = missing_tags + (NEW.missing <> '[]')::int - COALESCE((OLD.missing <> '[]')::int, 0)
    WHERE id = NEW.job_id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER job_item_counts AFTER INSERT OR UPDATE ON job_items
    FOR EACH ROW EXECUTE FUNCTION update_job_counts();
