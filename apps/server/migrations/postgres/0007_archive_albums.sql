ALTER TABLE jobs
    DROP CONSTRAINT jobs_kind_check,
    ADD CONSTRAINT jobs_kind_check CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums'));

ALTER TABLE jobs ADD COLUMN archive_albums TEXT;
ALTER TABLE jobs ADD COLUMN archive_inputs_sealed BIGINT NOT NULL DEFAULT 0 CHECK (archive_inputs_sealed IN (0, 1));

CREATE TABLE archive_album_groups (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    album_root TEXT COLLATE "C" NOT NULL,
    intent TEXT,
    PRIMARY KEY (job_id, album_root)
);

CREATE INDEX archive_album_repairs ON archive_album_groups (job_id, album_root) WHERE intent IS NOT NULL;

CREATE TABLE archive_album_inputs (
    job_id TEXT COLLATE "C" NOT NULL,
    album_root TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (job_id, album_root, path),
    FOREIGN KEY (job_id, album_root) REFERENCES archive_album_groups (job_id, album_root) ON DELETE CASCADE
);
