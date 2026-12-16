CREATE TABLE jobs (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    usage_complete BOOLEAN NOT NULL DEFAULT TRUE,
    selected_count BIGINT CHECK (selected_count >= 0),
    cleanup_scan TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('scan', 'tag', 'archive_music', 'find_duplicates', 'refine', 'workflow', 'library_delete')),
    directory TEXT NOT NULL,
    archive_music TEXT,
    created_at BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'partially_completed', 'partially_failed', 'failed', 'cancelled', 'interrupted')),
    reason TEXT,
    updated BIGINT NOT NULL DEFAULT 0,
    unchanged BIGINT NOT NULL DEFAULT 0,
    skipped BIGINT NOT NULL DEFAULT 0,
    failed BIGINT NOT NULL DEFAULT 0,
    missing_tags BIGINT NOT NULL DEFAULT 0,
    root_key TEXT NOT NULL,
    tagging TEXT NOT NULL,
    selection TEXT,
    origin TEXT,
    duplicates TEXT,
    cancel_requested BIGINT NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    trigger TEXT NOT NULL DEFAULT 'manual' CHECK (trigger IN ('manual', 'automatic')),
    ended_at BIGINT,
    inputs_sealed BOOLEAN NOT NULL DEFAULT FALSE,
    revision BIGINT NOT NULL DEFAULT 0
);

CREATE INDEX jobs_recent ON jobs (created_at DESC, id DESC);
CREATE INDEX jobs_pending ON jobs (created_at, id) WHERE status IN ('queued', 'running');
CREATE INDEX jobs_expiry ON jobs (ended_at, id) WHERE ended_at IS NOT NULL;
CREATE INDEX jobs_root ON jobs (root_key, id);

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
    PRIMARY KEY (job_id, file_id)
);
CREATE INDEX inventory_scan_entries_file ON inventory_scan_entries (file_id);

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
        OR OLD.inputs_sealed IS DISTINCT FROM NEW.inputs_sealed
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
CREATE UNIQUE INDEX sources_root_directory ON sources (root_key, directory);

CREATE TABLE own_removals (
    root_key TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    file_id TEXT COLLATE "C" NOT NULL,
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    PRIMARY KEY (root_key, path)
);

CREATE INDEX own_removals_job ON own_removals (job_id);

CREATE TABLE managed_links (
    normalized_target TEXT NOT NULL,
    root_key TEXT COLLATE "C" NOT NULL,
    link_path TEXT COLLATE "C" NOT NULL,
    target_path TEXT COLLATE "C" NOT NULL,
    receipt TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (root_key, link_path)
);

CREATE INDEX managed_links_target ON managed_links (root_key, target_path);
CREATE INDEX managed_links_spelling ON managed_links (root_key, normalized_target);

CREATE TABLE album_directories (
    root_key TEXT COLLATE "C" NOT NULL,
    destination TEXT COLLATE "C" NOT NULL,
    release_key TEXT COLLATE "C" NOT NULL,
    directory TEXT NOT NULL,
    normalized_path TEXT COLLATE "C" NOT NULL,
    evidence TEXT,
    normalized_title TEXT,
    revision TEXT NOT NULL CHECK (revision <> ''),
    PRIMARY KEY (root_key, destination, release_key),
    UNIQUE (root_key, normalized_path)
);

CREATE INDEX album_directories_by_title
    ON album_directories (root_key, destination, normalized_title, release_key)
    WHERE normalized_title IS NOT NULL;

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
    run_id TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    source_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    trigger_id TEXT NOT NULL,
    step_id TEXT,
    rule_id TEXT,
    rule_version BIGINT,
    mode TEXT NOT NULL CHECK (mode IN ('incremental', 'whole_directory', 'imported', 'full', 'database', 'scan')),
    sealed BOOLEAN NOT NULL DEFAULT FALSE,
    CHECK ((rule_id IS NULL) = (rule_version IS NULL))
);

CREATE INDEX source_runs_parent ON source_runs (run_id);
CREATE INDEX source_runs_by_plan ON source_runs (source_id, plan_id, trigger_id) WHERE job_id = run_id;
CREATE INDEX source_runs_by_rule ON source_runs (rule_id, run_id) WHERE rule_id IS NOT NULL;

CREATE TABLE source_claims (
    job_id TEXT NOT NULL REFERENCES source_runs (job_id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);

CREATE TABLE source_step_seen (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    plan_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    job_id TEXT NOT NULL,
    PRIMARY KEY (source_id, plan_id, step_id, path)
);

CREATE INDEX source_step_seen_job ON source_step_seen (job_id);
CREATE INDEX source_step_seen_output ON source_step_seen (path, version);

CREATE TABLE source_trigger_ticks (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    plan_id TEXT NOT NULL,
    trigger_id TEXT NOT NULL,
    due BIGINT NOT NULL,
    PRIMARY KEY (source_id, plan_id, trigger_id)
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
    running_ms BIGINT NOT NULL DEFAULT 0,
    queued_ms BIGINT NOT NULL DEFAULT 0,
    running_since BIGINT,
    queued_since BIGINT,
    paused_at BIGINT,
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
    requests_started BIGINT NOT NULL DEFAULT 0,
    cache_hits BIGINT NOT NULL DEFAULT 0,
    shared_requests BIGINT NOT NULL DEFAULT 0,
    associations BIGINT NOT NULL DEFAULT 0,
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
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    input_key TEXT COLLATE "C" NOT NULL,
    original_path TEXT COLLATE "C" NOT NULL,
    root_key TEXT COLLATE "C" NOT NULL,
    source_key TEXT COLLATE "C",
    old_path TEXT COLLATE "C" NOT NULL,
    identity TEXT COLLATE "C" NOT NULL,
    actual_path TEXT COLLATE "C" NOT NULL,
    output_observation TEXT COLLATE "C",
    PRIMARY KEY (job_id, input_key),
    UNIQUE (root_key, source_key, identity)
);

CREATE TABLE job_path_identities (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    identity TEXT,
    PRIMARY KEY (job_id, path)
);

CREATE TABLE album_work (
    root_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    work_key TEXT NOT NULL,
    source_path TEXT NOT NULL,
    target_path TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (root_key, kind, work_key)
);

CREATE TABLE job_sidecars (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    directory_key TEXT NOT NULL,
    directory TEXT NOT NULL,
    snapshot TEXT NOT NULL,
    checkpoint TEXT,
    PRIMARY KEY (job_id, directory_key)
);

CREATE TABLE source_cache (
    kind TEXT COLLATE "C" NOT NULL CHECK (kind IN ('metadata', 'asset')),
    cache_key TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    revision TEXT COLLATE "C" NOT NULL,
    expires_at BIGINT NOT NULL,
    PRIMARY KEY (kind, cache_key)
);
CREATE INDEX source_cache_expiry ON source_cache (expires_at, kind, cache_key);

CREATE TABLE source_links (
    root_key TEXT COLLATE "C" NOT NULL,
    file_id TEXT COLLATE "C" NOT NULL REFERENCES inventory_files(id) ON DELETE CASCADE,
    catalog TEXT COLLATE "C" NOT NULL,
    album_id TEXT COLLATE "C" NOT NULL,
    slot BIGINT NOT NULL DEFAULT 0 CHECK (slot BETWEEN 0 AND 4294967295),
    album_key TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (file_id, catalog, album_id),
    UNIQUE (file_id, catalog, slot)
);
CREATE INDEX source_links_album_candidates
    ON source_links (root_key, catalog, album_key, file_id, album_id);

CREATE TABLE job_processed_albums (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    directory TEXT COLLATE "C" NOT NULL CHECK (directory <> ''),
    PRIMARY KEY (job_id, directory)
);

CREATE TABLE job_music_evidence (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    path TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (job_id, path)
);

CREATE TABLE archive_scope_targets (
    root_key TEXT COLLATE "C" NOT NULL,
    scope_key TEXT COLLATE "C" NOT NULL,
    input_id TEXT COLLATE "C" NOT NULL REFERENCES inventory_files(id) ON DELETE CASCADE,
    slot TEXT COLLATE "C" NOT NULL,
    input_path TEXT NOT NULL,
    input_revision BIGINT NOT NULL,
    input_identity TEXT NOT NULL,
    input_version TEXT NOT NULL,
    target_path TEXT NOT NULL,
    target_id TEXT COLLATE "C" REFERENCES inventory_files(id) ON DELETE CASCADE,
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

CREATE INDEX archive_scope_targets_by_input ON archive_scope_targets (input_id);
CREATE INDEX archive_scope_targets_by_target ON archive_scope_targets (target_id)
    WHERE target_id IS NOT NULL;

CREATE TABLE job_archive_checkpoints (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    stage TEXT COLLATE "C" NOT NULL,
    checkpoint_key TEXT COLLATE "C" NOT NULL,
    version TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (job_id, stage, checkpoint_key)
);

CREATE TABLE cleanup_candidates (
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    execution_status TEXT
        CHECK (execution_status IN ('pending', 'cleaned_automatically', 'cleaned_manually', 'invalidated', 'failed')),
    execution_reason TEXT,
    id TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    search_path TEXT COLLATE "C" NOT NULL,
    categories BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'needs_confirmation', 'scan_issue')),
    selectable BOOLEAN NOT NULL,
    bytes BIGINT CHECK (bytes >= 0),
    payload TEXT NOT NULL,
    stamp TEXT,
    PRIMARY KEY (job_id, id)
);

CREATE TABLE cleanup_members (
    job_id TEXT COLLATE "C" NOT NULL,
    execution_status TEXT
        CHECK (execution_status IN ('pending', 'cleaned_automatically', 'cleaned_manually', 'invalidated', 'failed')),
    execution_reason TEXT,
    candidate_id TEXT COLLATE "C" NOT NULL,
    id TEXT COLLATE "C" NOT NULL,
    path TEXT COLLATE "C" NOT NULL,
    payload TEXT NOT NULL,
    stamp TEXT,
    PRIMARY KEY (job_id, candidate_id, id),
    FOREIGN KEY (job_id, candidate_id) REFERENCES cleanup_candidates(job_id, id) ON DELETE CASCADE
);

CREATE TABLE cleanup_operations (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    job_id TEXT COLLATE "C" NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    position BIGINT,
    request_id TEXT COLLATE "C",
    request_hash TEXT,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
    created_at BIGINT NOT NULL,
    finished_at BIGINT,
    error TEXT,
    total BIGINT NOT NULL DEFAULT 0,
    processed BIGINT NOT NULL DEFAULT 0,
    cleaned BIGINT NOT NULL DEFAULT 0,
    failed BIGINT NOT NULL DEFAULT 0,
    invalidated BIGINT NOT NULL DEFAULT 0,
    deferred BIGINT NOT NULL DEFAULT 0,
    freed_bytes BIGINT NOT NULL DEFAULT 0,
    unknown_freed_bytes BIGINT NOT NULL DEFAULT 0,
    CHECK ((position IS NULL AND id = job_id AND request_id IS NULL AND request_hash IS NULL)
        OR (position IS NOT NULL AND id <> job_id AND request_id IS NOT NULL AND request_hash IS NOT NULL)),
    UNIQUE (job_id, id),
    UNIQUE (job_id, request_id)
);

CREATE UNIQUE INDEX cleanup_operations_running_job ON cleanup_operations (job_id)
    WHERE status = 'running';
CREATE UNIQUE INDEX cleanup_operations_admission ON cleanup_operations (position)
    WHERE position IS NOT NULL AND status IN ('queued', 'running');
CREATE INDEX cleanup_operations_history ON cleanup_operations (job_id, position DESC)
    WHERE position IS NOT NULL;

CREATE TABLE cleanup_targets (
    job_id TEXT COLLATE "C" NOT NULL,
    operation_id TEXT COLLATE "C" NOT NULL,
    ordinal BIGINT NOT NULL,
    candidate_id TEXT COLLATE "C" NOT NULL,
    member_id TEXT COLLATE "C",
    path TEXT COLLATE "C" NOT NULL,
    checkpoint TEXT,
    result TEXT,
    PRIMARY KEY (operation_id, ordinal),
    FOREIGN KEY (job_id, operation_id) REFERENCES cleanup_operations(job_id, id) ON DELETE CASCADE,
    FOREIGN KEY (job_id, candidate_id) REFERENCES cleanup_candidates(job_id, id) ON DELETE CASCADE,
    FOREIGN KEY (job_id, candidate_id, member_id) REFERENCES cleanup_members(job_id, candidate_id, id) ON DELETE CASCADE
);

CREATE INDEX cleanup_targets_entry ON cleanup_targets (job_id, candidate_id, member_id);
CREATE INDEX cleanup_targets_pending ON cleanup_targets (operation_id, ordinal) WHERE result IS NULL;
CREATE INDEX cleanup_targets_checkpoint ON cleanup_targets (job_id, operation_id, ordinal) WHERE checkpoint IS NOT NULL;
CREATE INDEX cleanup_targets_open_checkpoint ON cleanup_targets (operation_id, ordinal)
    WHERE checkpoint IS NOT NULL AND result IS NULL;

CREATE TABLE run_attempts (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    number BIGINT NOT NULL CHECK (number > 0),
    reason TEXT NOT NULL,
    started_at BIGINT,
    ended_at BIGINT,
    PRIMARY KEY (job_id, number)
);

CREATE UNIQUE INDEX run_attempts_open ON run_attempts (job_id) WHERE ended_at IS NULL;

CREATE FUNCTION finish_run_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE run_attempts SET ended_at = NEW.ended_at WHERE job_id = NEW.id AND ended_at IS NULL;
    RETURN NEW;
END;
$$;

CREATE TRIGGER run_attempts_end AFTER UPDATE OF status, ended_at ON jobs
FOR EACH ROW WHEN (NEW.ended_at IS NOT NULL AND (OLD.status <> NEW.status OR OLD.ended_at IS NULL)
    AND NEW.status IN ('completed', 'partially_completed', 'partially_failed', 'failed', 'cancelled', 'interrupted'))
EXECUTE FUNCTION finish_run_attempt();

CREATE TABLE library_delete_confirmations (
    job_id TEXT COLLATE "C" PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    reservation_paths TEXT NOT NULL
);

CREATE INDEX cleanup_members_cleaned_by_job_entry ON cleanup_members (job_id, id)
    WHERE execution_status = 'cleaned_manually' AND stamp IS NOT NULL;

CREATE TABLE task_rules (
    id TEXT COLLATE "C" PRIMARY KEY NOT NULL,
    version BIGINT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT COLLATE "C" NOT NULL CHECK (kind IN ('tag', 'archive_music', 'cleanup_scan')),
    config TEXT NOT NULL,
    UNIQUE (id, kind)
);

CREATE TABLE task_rule_references (
    source_id TEXT NOT NULL REFERENCES sources (id) ON DELETE CASCADE,
    directory TEXT COLLATE "C" NOT NULL,
    plan_id TEXT COLLATE "C" NOT NULL,
    step_id TEXT COLLATE "C" NOT NULL,
    rule_id TEXT COLLATE "C" NOT NULL,
    kind TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (source_id, plan_id, step_id),
    FOREIGN KEY (rule_id, kind) REFERENCES task_rules (id, kind) ON DELETE NO ACTION
);

CREATE INDEX task_rule_references_by_rule ON task_rule_references (rule_id, directory, plan_id, step_id);
