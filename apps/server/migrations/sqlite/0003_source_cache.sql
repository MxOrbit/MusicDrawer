CREATE TABLE IF NOT EXISTS source_cache (
    kind TEXT NOT NULL CHECK (kind IN ('metadata', 'asset')),
    cache_key TEXT NOT NULL,
    payload TEXT NOT NULL,
    revision TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    PRIMARY KEY (kind, cache_key)
);
CREATE INDEX IF NOT EXISTS source_cache_expiry ON source_cache (expires_at, kind, cache_key);

CREATE TABLE IF NOT EXISTS source_links (
    root_key TEXT NOT NULL,
    file_id TEXT NOT NULL REFERENCES inventory_files(id) ON DELETE CASCADE,
    catalog TEXT NOT NULL,
    album_id TEXT NOT NULL,
    slot BIGINT NOT NULL DEFAULT 0 CHECK (slot BETWEEN 0 AND 4294967295),
    album_key TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (file_id, catalog, album_id),
    UNIQUE (file_id, catalog, slot)
);
CREATE INDEX IF NOT EXISTS source_links_album_candidates
    ON source_links (root_key, catalog, album_key, file_id, album_id);
