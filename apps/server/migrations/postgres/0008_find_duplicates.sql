ALTER TABLE jobs
    DROP CONSTRAINT jobs_kind_check,
    ADD CONSTRAINT jobs_kind_check CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums', 'find_duplicates'));

ALTER TABLE jobs ADD COLUMN duplicates TEXT;

CREATE TABLE duplicate_groups (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    group_id TEXT COLLATE "C" NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('open', 'kept', 'deleting', 'resolved', 'conflict')),
    has_strict BIGINT NOT NULL CHECK (has_strict IN (0, 1)),
    has_weak BIGINT NOT NULL CHECK (has_weak IN (0, 1)),
    group_json TEXT NOT NULL,
    evidence TEXT NOT NULL,
    action TEXT,
    PRIMARY KEY (job_id, group_id),
    CHECK ((state = 'deleting' AND action IS NOT NULL) OR (state <> 'deleting' AND action IS NULL))
);

CREATE INDEX duplicate_groups_strict ON duplicate_groups (job_id, group_id) WHERE has_strict = 1;
CREATE INDEX duplicate_groups_weak ON duplicate_groups (job_id, group_id) WHERE has_weak = 1;
CREATE INDEX duplicate_groups_actions ON duplicate_groups (job_id, group_id) WHERE action IS NOT NULL;
