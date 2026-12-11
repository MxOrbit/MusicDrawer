CREATE TABLE jobs (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'rename', 'tag', 'archive_tracks', 'group_albums', 'archive_albums', 'find_duplicates', 'refine')),
    directory TEXT NOT NULL,
    options TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'waiting_for_writes', 'interrupted')),
    reason TEXT,
    updated BIGINT NOT NULL DEFAULT 0,
    unchanged BIGINT NOT NULL DEFAULT 0,
    skipped BIGINT NOT NULL DEFAULT 0,
    failed BIGINT NOT NULL DEFAULT 0,
    missing_tags BIGINT NOT NULL DEFAULT 0,
    root_key TEXT,
    tagging TEXT,
    selection TEXT,
    archive TEXT,
    origin TEXT,
    group_albums TEXT,
    archive_albums TEXT,
    duplicates TEXT,
    archive_inputs_sealed BIGINT NOT NULL DEFAULT 0 CHECK (archive_inputs_sealed IN (0, 1)),
    cancel_requested BIGINT NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    trigger TEXT NOT NULL DEFAULT 'manual' CHECK (trigger IN ('manual', 'automatic', 'watch')),
    watch_batch_id TEXT,
    watch_first_event_at BIGINT,
    watch_last_event_at BIGINT,
    watch_file_count BIGINT NOT NULL DEFAULT 0,
    ended_at BIGINT,
    inputs_sealed BOOLEAN NOT NULL DEFAULT FALSE,
    revision BIGINT NOT NULL DEFAULT 0
);

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');
CREATE INDEX jobs_expiry ON jobs (ended_at, id) WHERE ended_at IS NOT NULL;
CREATE INDEX jobs_root ON jobs (root_key, id);
CREATE INDEX jobs_watch_batch ON jobs (watch_batch_id, kind);

CREATE TABLE inventory_revisions (
    root_key TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    revision BIGINT NOT NULL
);

CREATE TABLE inventory_files (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    root_key TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    revision BIGINT NOT NULL,
    identity TEXT COLLATE "C",
    version TEXT,
    availability TEXT NOT NULL CHECK (availability IN ('available', 'unreadable', 'removed', 'replaced')),
    media TEXT,
    title TEXT COLLATE "C",
    artist TEXT COLLATE "C",
    album TEXT COLLATE "C",
    album_artist TEXT COLLATE "C",
    date TEXT COLLATE "C",
    disc BIGINT,
    track BIGINT,
    first_scan_job_id TEXT,
    CHECK (
        (availability IN ('available', 'unreadable') AND identity IS NOT NULL AND version IS NOT NULL AND media IS NOT NULL)
        OR (availability IN ('removed', 'replaced') AND identity IS NULL AND version IS NULL AND media IS NULL)
    )
);

CREATE UNIQUE INDEX inventory_active_path ON inventory_files (root_key, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_active_identity ON inventory_files (root_key, identity, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_tombstones ON inventory_files (id) WHERE availability IN ('removed', 'replaced');
CREATE INDEX inventory_title ON inventory_files (root_key, title, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_artist ON inventory_files (root_key, artist, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_album ON inventory_files (root_key, album, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_album_artist ON inventory_files (root_key, album_artist, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_date ON inventory_files (root_key, date, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_disc ON inventory_files (root_key, disc, path)
    WHERE availability IN ('available', 'unreadable');
CREATE INDEX inventory_track ON inventory_files (root_key, track, path)
    WHERE availability IN ('available', 'unreadable');

CREATE TABLE job_items (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    actual_path TEXT COLLATE "C" NOT NULL,
    file_id TEXT COLLATE "C" REFERENCES inventory_files (id),
    replaced_file_id TEXT COLLATE "C" REFERENCES inventory_files (id),
    observation TEXT CHECK (observation IN ('discovered', 'updated', 'moved', 'removed', 'replaced', 'unchanged', 'unreadable')),
    status TEXT NOT NULL CHECK (status IN ('updated', 'unchanged', 'skipped', 'failed')),
    reason TEXT COLLATE "C",
    missing TEXT NOT NULL,
    links TEXT NOT NULL DEFAULT '[]',
    updated_fields TEXT NOT NULL DEFAULT '[]',
    UNIQUE (job_id, file_id)
);

CREATE INDEX job_items_path ON job_items (job_id, path);
CREATE UNIQUE INDEX job_items_anonymous_path ON job_items (job_id, path) WHERE file_id IS NULL;
CREATE INDEX job_items_reason ON job_items (job_id, reason, path);
CREATE INDEX job_items_actual_path ON job_items (job_id, actual_path);
CREATE INDEX job_items_file ON job_items (file_id);
CREATE INDEX job_items_replaced_file ON job_items (replaced_file_id);

CREATE TABLE job_inventory_inputs (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    file_id TEXT COLLATE "C" NOT NULL REFERENCES inventory_files (id),
    path TEXT COLLATE "C" NOT NULL,
    file_revision BIGINT NOT NULL,
    identity TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);
CREATE INDEX job_inventory_inputs_file ON job_inventory_inputs (file_id);

CREATE TABLE inventory_scan_entries (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    file_id TEXT COLLATE "C" NOT NULL REFERENCES inventory_files (id),
    file_revision BIGINT NOT NULL,
    source_version TEXT,
    PRIMARY KEY (job_id, file_id)
);
CREATE INDEX inventory_scan_entries_file ON inventory_scan_entries (file_id);

CREATE TABLE watch_batch_paths (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    counted BOOLEAN NOT NULL,
    PRIMARY KEY (job_id, path)
);

CREATE FUNCTION update_job_counts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE jobs SET
        revision = revision + 1,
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

CREATE FUNCTION update_job_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.revision = NEW.revision AND (
        OLD.status IS DISTINCT FROM NEW.status
        OR OLD.reason IS DISTINCT FROM NEW.reason
        OR OLD.cancel_requested IS DISTINCT FROM NEW.cancel_requested
        OR OLD.watch_first_event_at IS DISTINCT FROM NEW.watch_first_event_at
        OR OLD.watch_last_event_at IS DISTINCT FROM NEW.watch_last_event_at
        OR OLD.watch_file_count IS DISTINCT FROM NEW.watch_file_count
        OR OLD.inputs_sealed IS DISTINCT FROM NEW.inputs_sealed
        OR OLD.archive_inputs_sealed IS DISTINCT FROM NEW.archive_inputs_sealed
        OR OLD.ended_at IS DISTINCT FROM NEW.ended_at
        OR OLD.updated IS DISTINCT FROM NEW.updated
        OR OLD.unchanged IS DISTINCT FROM NEW.unchanged
        OR OLD.skipped IS DISTINCT FROM NEW.skipped
        OR OLD.failed IS DISTINCT FROM NEW.failed
        OR OLD.missing_tags IS DISTINCT FROM NEW.missing_tags
    ) THEN
        NEW.revision = OLD.revision + 1;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER job_state_revision BEFORE UPDATE ON jobs
    FOR EACH ROW EXECUTE FUNCTION update_job_revision();

CREATE TABLE file_intents (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    inventory_source TEXT COLLATE "C",
    inventory_target TEXT COLLATE "C",
    PRIMARY KEY (job_id, path)
);

CREATE INDEX file_intents_inventory_source ON file_intents (inventory_source, job_id) WHERE inventory_source IS NOT NULL;
CREATE INDEX file_intents_inventory_target ON file_intents (inventory_target, job_id) WHERE inventory_target IS NOT NULL;

CREATE TABLE sources (
    id TEXT PRIMARY KEY NOT NULL,
    config TEXT NOT NULL,
    root_key TEXT NOT NULL,
    directory TEXT NOT NULL,
    revision BIGINT NOT NULL
);
CREATE INDEX sources_root ON sources (root_key);

CREATE TABLE source_claims (
    job_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);

CREATE TABLE own_outputs (
    root_key TEXT NOT NULL,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (root_key, path, version)
);

CREATE TABLE own_removals (
    root_key TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    file_id TEXT COLLATE "C" NOT NULL,
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    PRIMARY KEY (root_key, path)
);

CREATE INDEX own_removals_job ON own_removals (job_id);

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

CREATE TABLE archive_album_groups (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    album_root TEXT COLLATE "C" NOT NULL,
    intent TEXT,
    inventory_source TEXT COLLATE "C",
    inventory_target TEXT COLLATE "C",
    PRIMARY KEY (job_id, album_root)
);

CREATE INDEX archive_album_repairs ON archive_album_groups (job_id, album_root) WHERE intent IS NOT NULL;

CREATE INDEX archive_album_inventory_scope ON archive_album_groups (job_id) WHERE inventory_source IS NOT NULL OR inventory_target IS NOT NULL;

CREATE TABLE archive_album_inputs (
    job_id TEXT COLLATE "C" NOT NULL,
    album_root TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (job_id, album_root, path),
    FOREIGN KEY (job_id, album_root) REFERENCES archive_album_groups (job_id, album_root) ON DELETE CASCADE
);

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

CREATE TABLE refinement_inputs (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    file_id TEXT COLLATE "C" NOT NULL REFERENCES inventory_files (id),
    payload TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);

CREATE INDEX refinement_inputs_file ON refinement_inputs (file_id);

CREATE TABLE refinement_confirmations (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    root_key TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    job_id TEXT COLLATE "C" REFERENCES jobs (id) ON DELETE CASCADE UNIQUE
);
CREATE INDEX refinement_confirmations_expiry ON refinement_confirmations (expires_at);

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
CREATE INDEX source_runs_wait_for ON source_runs (wait_for) WHERE wait_for IS NOT NULL;

CREATE TABLE source_action_seen (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    job_id TEXT NOT NULL,
    PRIMARY KEY (source_id, action, path)
);

CREATE INDEX source_action_seen_job ON source_action_seen (job_id);

CREATE TABLE source_schedule_ticks (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    due BIGINT NOT NULL,
    PRIMARY KEY (source_id, action)
);

CREATE TABLE source_output_transitions (
    root_key TEXT NOT NULL,
    input_path TEXT NOT NULL,
    input_version TEXT NOT NULL,
    output_path TEXT NOT NULL,
    output_version TEXT NOT NULL,
    PRIMARY KEY (root_key, input_path, input_version, output_path, output_version)
);

CREATE TABLE job_statistics (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    started_at BIGINT,
    finished_at BIGINT,
    timed_files BIGINT NOT NULL DEFAULT 0,
    file_ms BIGINT NOT NULL DEFAULT 0,
    read_ms BIGINT NOT NULL DEFAULT 0,
    file_wait_ms BIGINT NOT NULL DEFAULT 0,
    write_ms BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE job_file_statistics (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    started_at BIGINT NOT NULL,
    finished_at BIGINT,
    waiting_since BIGINT,
    PRIMARY KEY (job_id, path)
);

CREATE INDEX job_file_statistics_waiting
ON job_file_statistics (job_id, path) WHERE waiting_since IS NOT NULL;

CREATE TABLE job_provider_statistics (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    requests BIGINT NOT NULL DEFAULT 0,
    failures BIGINT NOT NULL DEFAULT 0,
    consecutive_failures BIGINT NOT NULL DEFAULT 0,
    rate_limited BIGINT NOT NULL DEFAULT 0,
    request_ms BIGINT NOT NULL DEFAULT 0,
    rate_wait_ms BIGINT NOT NULL DEFAULT 0,
    last_reason TEXT,
    last_at BIGINT,
    last_path TEXT,
    failure_path_count BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, provider)
);

CREATE TABLE job_provider_failure_paths (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (job_id, provider, path)
);

CREATE TABLE provider_cooldowns (
    provider TEXT PRIMARY KEY NOT NULL,
    resume_at BIGINT NOT NULL
);

CREATE TABLE job_deferred_files (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    reason TEXT NOT NULL,
    retry_at BIGINT NOT NULL,
    delay_ms BIGINT NOT NULL CHECK (delay_ms >= 0),
    missing_fields TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (job_id, path)
);

CREATE INDEX job_deferred_files_due ON job_deferred_files (job_id, retry_at);

CREATE INDEX job_deferred_files_reason_path ON job_deferred_files (job_id, reason, path);

CREATE TABLE job_move_receipts (
    root_key TEXT COLLATE "C" NOT NULL,
    old_path TEXT COLLATE "C" NOT NULL,
    identity TEXT COLLATE "C" NOT NULL,
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    actual_path TEXT COLLATE "C" NOT NULL,
    output_version TEXT COLLATE "C",
    output_observation TEXT,
    PRIMARY KEY (root_key, old_path, identity)
);

CREATE INDEX job_move_receipts_job ON job_move_receipts (job_id);
CREATE INDEX job_move_receipts_version ON job_move_receipts (root_key, old_path, output_version);

CREATE TABLE job_path_identities (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    identity TEXT,
    PRIMARY KEY (job_id, path)
);
