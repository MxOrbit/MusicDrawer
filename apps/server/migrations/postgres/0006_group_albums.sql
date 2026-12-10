ALTER TABLE jobs
    DROP CONSTRAINT jobs_kind_check,
    ADD CONSTRAINT jobs_kind_check CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums'));

ALTER TABLE jobs ADD COLUMN group_albums TEXT;
ALTER TABLE job_items ADD COLUMN links TEXT NOT NULL DEFAULT '[]';

CREATE TABLE managed_links (
    root_key TEXT COLLATE "C" NOT NULL,
    link_path TEXT COLLATE "C" NOT NULL,
    target_path TEXT COLLATE "C" NOT NULL,
    receipt TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (root_key, link_path)
);

CREATE INDEX managed_links_target ON managed_links (root_key, target_path);

CREATE TABLE album_directories (
    root_key TEXT COLLATE "C" NOT NULL,
    destination TEXT COLLATE "C" NOT NULL,
    release_key TEXT COLLATE "C" NOT NULL,
    directory TEXT NOT NULL,
    normalized_path TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (root_key, destination, release_key),
    UNIQUE (root_key, normalized_path)
);
