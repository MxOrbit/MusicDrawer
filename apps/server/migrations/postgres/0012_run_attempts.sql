CREATE TABLE IF NOT EXISTS run_attempts (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    number BIGINT NOT NULL CHECK (number > 0),
    reason TEXT NOT NULL,
    started_at BIGINT,
    ended_at BIGINT,
    PRIMARY KEY (job_id, number)
);

CREATE UNIQUE INDEX IF NOT EXISTS run_attempts_open ON run_attempts (job_id) WHERE ended_at IS NULL;

CREATE OR REPLACE FUNCTION finish_run_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE run_attempts SET ended_at = NEW.ended_at WHERE job_id = NEW.id AND ended_at IS NULL;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER run_attempts_end AFTER UPDATE OF status, ended_at ON jobs
FOR EACH ROW WHEN (NEW.ended_at IS NOT NULL AND (OLD.status <> NEW.status OR OLD.ended_at IS NULL)
    AND NEW.status IN ('completed', 'partially_completed', 'partially_failed', 'failed', 'cancelled', 'interrupted'))
EXECUTE FUNCTION finish_run_attempt();
