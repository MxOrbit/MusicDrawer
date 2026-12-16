use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use sqlx::{ColumnIndex, Decode, Row, Type};

use super::{Pool, Store, decode_job, queue::cleanup_checkpoint_pending};
use crate::{
    domain::{
        admission::{Scope, normalized_path},
        jobs::{Job, JobKind, JobStatus, TagSelection},
        music_unit::{is_lyric, language_base, stem},
        organization::{ArchiveOutput, album_root_for},
        sources::contains_path,
    },
    infrastructure::{audio::is_music, filesystem::attachments},
};

#[derive(Debug)]
pub struct AdmissionEntry {
    pub job: Job,
    pub position: i64,
    pub root_key: Option<String>,
    pub single_edit: bool,
    pub paths: Option<Vec<String>>,
    pub extra_paths: Vec<String>,
    pub companion_folders: Vec<String>,
    pub wait_for: Option<String>,
    pub deletion: Option<String>,
    pub cleanup_operation: Option<String>,
    pub(crate) steps: Vec<AdmissionStep>,
}

#[derive(Debug)]
pub(crate) struct AdmissionStep {
    pub(crate) id: String,
    pub(crate) kind: JobKind,
    pub(crate) status: JobStatus,
    pub(crate) ordinal: i64,
    pub(crate) total: i64,
    pub(crate) processed: i64,
    pub(crate) scope: Scope,
}

impl AdmissionEntry {
    pub(crate) fn scope(&self) -> Scope {
        if self.deletion.is_some() {
            Scope::deletion(self.paths.as_deref().expect("deletion paths"))
        } else if self.cleanup_operation.is_some() {
            Scope::cleanup(&self.job.directory, &self.extra_paths)
        } else {
            Scope::for_job(&self.job, self.single_edit, self.paths.as_deref())
                .with_extra_paths(&self.extra_paths)
                .with_companion_folders(&self.companion_folders)
        }
    }
}

#[derive(Default)]
struct Aliases {
    targets: BTreeMap<PathBuf, Vec<String>>,
    lyrics: HashMap<PathBuf, Vec<String>>,
}

impl Aliases {
    fn insert(&mut self, target: &str, link: String) {
        let path = normalized_path(target);
        if is_lyric(target) {
            let stem = stem(target);
            for stem in std::iter::once(stem).chain(language_base(stem)) {
                self.lyrics
                    .entry(normalized_path(
                        &Path::new(target).with_file_name(stem).to_string_lossy(),
                    ))
                    .or_default()
                    .push(link.clone());
            }
        }
        self.targets.entry(path).or_default().push(link);
    }

    fn within(&self, directory: &Path) -> impl Iterator<Item = (&Path, &[String])> {
        self.targets
            .range(directory.to_path_buf()..)
            .take_while(move |(path, _)| path.starts_with(directory))
            .map(|(path, links)| (path.as_path(), links.as_slice()))
    }
}

#[derive(serde::Deserialize)]
struct DiscEvidence {
    discs: Vec<String>,
}

#[derive(Default)]
struct DiscFolders {
    ancestors: BTreeSet<PathBuf>,
    registered: HashMap<PathBuf, String>,
}

impl DiscFolders {
    fn collect(&mut self, paths: &[String]) {
        for path in paths {
            let Some(parent) = Path::new(path).parent() else {
                continue;
            };
            for ancestor in parent.ancestors().skip(1) {
                if !ancestor.as_os_str().is_empty() {
                    self.ancestors
                        .insert(normalized_path(&ancestor.to_string_lossy()));
                }
            }
        }
    }

    async fn load<C: sqlx::Connection>(&mut self, conn: &mut C, root: &str) -> Result<()>
    where
        for<'c> &'c mut C: sqlx::Executor<'c, Database = C::Database>,
        <C::Database as sqlx::Database>::Arguments: sqlx::IntoArguments<C::Database>,
        for<'a> &'a str: ColumnIndex<<C::Database as sqlx::Database>::Row>
            + sqlx::Encode<'a, C::Database>
            + Decode<'a, C::Database>
            + Type<C::Database>,
    {
        let ancestors = std::mem::take(&mut self.ancestors)
            .into_iter()
            .collect::<Vec<_>>();
        for page in ancestors.chunks(256) {
            let mut query = sqlx::QueryBuilder::new(
                "SELECT directory, evidence FROM album_directories
                 WHERE revision <> '' AND evidence IS NOT NULL AND root_key = ",
            );
            query.push_bind(root).push(" AND normalized_path IN (");
            let mut list = query.separated(", ");
            for path in page {
                list.push_bind(path.to_str().expect("normalized UTF-8 path"));
            }
            query.push(")");
            for row in query.build().fetch_all(&mut *conn).await? {
                let directory: &str = row.try_get("directory")?;
                let evidence: &str = row.try_get("evidence")?;
                if let Ok(members) = serde_json::from_str::<DiscEvidence>(evidence) {
                    for disc in members.discs {
                        let folder = normalized_path(&format!("{directory}/{disc}"));
                        self.registered
                            .entry(folder)
                            .and_modify(|owner| {
                                if owner.len() < directory.len() {
                                    directory.clone_into(owner);
                                }
                            })
                            .or_insert_with(|| directory.to_owned());
                    }
                }
            }
        }
        Ok(())
    }

    fn extend(&self, directories: &mut Vec<String>, selected: &[String], relocated: &[String]) {
        directories.extend(relocated.iter().map(|path| album_root_for(path)));
        for path in selected.iter().chain(relocated) {
            if let Some((parent, _)) = path.rsplit_once('/')
                && let Some(directory) = self.registered.get(&normalized_path(parent))
            {
                directories.push(directory.clone());
            }
        }
        directories.sort_unstable();
        directories.dedup();
    }
}

fn moves_files(job: &Job) -> bool {
    job.kind == JobKind::ArchiveMusic
        && job.archive_music.as_ref().is_some_and(|options| {
            options.albums.as_ref().is_some_and(|rule| {
                rule.destination.is_none() || rule.output == ArchiveOutput::Move
            }) || options.tracks.as_ref().is_some_and(|rule| {
                rule.destination.is_none() || rule.output == ArchiveOutput::Move
            })
        })
}

fn updates_aliases(job: &Job) -> bool {
    matches!(job.kind, JobKind::Tag | JobKind::Refine) || moves_files(job)
}

fn cleanup_writes(job: &Job) -> bool {
    job.cleanup_scan
        .as_ref()
        .is_some_and(|options| !options.auto_clean.is_empty())
}

pub(super) fn cleanup_alias_paths(directory: &str, links: &[(String, String)]) -> Vec<String> {
    let directory = normalized_path(directory);
    let mut paths = Vec::new();
    for (target, link) in links {
        let target_in = normalized_path(target).starts_with(&directory);
        let link_in = normalized_path(link).starts_with(&directory);
        match (target_in, link_in) {
            (true, false) => paths.push(link.clone()),
            (false, true) => paths.push(target.clone()),
            _ => {}
        }
    }
    paths.sort_unstable();
    paths.dedup();
    paths
}

fn extra_paths(
    job: &Job,
    selected: Option<&[String]>,
    relocated: Vec<String>,
    aliases: Option<&Aliases>,
    companion_folders: &[String],
) -> Vec<String> {
    let mut extra = Vec::new();
    for path in &relocated {
        extra.push(path.clone());
        extra.push(
            Path::new(path)
                .with_extension("lrc")
                .to_string_lossy()
                .into_owned(),
        );
    }
    if let Some(aliases) = aliases.filter(|_| updates_aliases(job)) {
        let moves = moves_files(job);
        let sheets = moves && job.uses_shared_sheets();
        let album_move = job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
            .filter(|rule| rule.output == ArchiveOutput::Move && rule.destination.is_some());
        let ordinary = album_move.is_some();
        let shared = |path: &Path| {
            let cue = path.extension().is_some_and(|ext| ext == "cue");
            (sheets && cue) || (ordinary && attachments::ordinary(&path.to_string_lossy()))
        };
        let mut directories = Vec::new();
        if selected.is_none() {
            directories.push(normalized_path(&job.directory));
            if let Some(rule) = album_move
                && let Some(destination) = rule.destination.as_deref()
            {
                directories.push(normalized_path(destination));
            }
        }
        for path in selected.unwrap_or_default().iter().chain(&relocated) {
            if let Some(links) = aliases.targets.get(&normalized_path(path)) {
                extra.extend_from_slice(links);
            }
            if moves {
                let key = Path::new(path).with_file_name(stem(path));
                if let Some(links) = aliases.lyrics.get(&normalized_path(&key.to_string_lossy())) {
                    extra.extend_from_slice(links);
                }
            }
        }
        directories.sort_unstable();
        directories.dedup();
        for directory in directories {
            for (target, links) in aliases.within(&directory) {
                if is_music(target)
                    || (moves && (is_lyric(&target.to_string_lossy()) || shared(target)))
                {
                    extra.extend_from_slice(links);
                }
            }
        }
        if sheets || ordinary {
            let sources = selected.unwrap_or_default().iter().chain(&relocated);
            let folders: BTreeSet<_> = sources
                .map(|path| normalized_path(&album_root_for(path)))
                .chain(companion_folders.iter().map(|path| normalized_path(path)))
                .collect();
            for folder in folders {
                for (target, links) in aliases.within(&folder) {
                    if shared(target) {
                        extra.extend_from_slice(links);
                    }
                }
            }
        }
    }
    extra.sort_unstable();
    extra.dedup();
    extra
}

pub(super) enum Barrier<'a> {
    Known(&'a Scope),
    Job(&'a Job, Option<&'a [String]>, Vec<String>),
}

pub(super) async fn close_merges<C: sqlx::Connection>(
    conn: &mut C,
    root: &str,
    barrier: Barrier<'_>,
) -> Result<()>
where
    for<'c> &'c mut C: sqlx::Executor<'c, Database = C::Database>,
    <C::Database as sqlx::Database>::Arguments: sqlx::IntoArguments<C::Database>,
    for<'a> &'a str: ColumnIndex<<C::Database as sqlx::Database>::Row>
        + sqlx::Encode<'a, C::Database>
        + Decode<'a, C::Database>
        + Type<C::Database>,
    for<'a> Option<&'a str>: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> String: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> Option<String>: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> i64: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> bool: Decode<'a, C::Database> + Type<C::Database>,
{
    let candidates = sqlx::query(
        "SELECT j.*, q.trigger_count, CAST(NULL AS TEXT) AS failure
         FROM jobs j JOIN queue_entries q ON q.job_id = j.id
         JOIN source_runs r ON r.job_id = j.id
         WHERE j.root_key = $1 AND j.status IN ('waiting_for_writes', 'queued')
           AND r.settings IS NOT NULL AND NOT q.merge_closed",
    )
    .bind(root)
    .fetch_all(&mut *conn)
    .await?;
    if candidates.is_empty() {
        return Ok(());
    }
    let jobs = candidates
        .iter()
        .map(decode_job)
        .collect::<Result<Vec<_>>>()?;
    let mut aliases = Aliases::default();
    let mut cleanup_links = Vec::new();
    let cleanup = matches!(&barrier, Barrier::Job(job, ..) if cleanup_writes(job));
    if cleanup
        || matches!(&barrier, Barrier::Job(job, ..) if updates_aliases(job))
        || jobs.iter().any(updates_aliases)
    {
        let links =
            sqlx::query("SELECT target_path, link_path FROM managed_links WHERE root_key = $1")
                .bind(root)
                .fetch_all(&mut *conn)
                .await?;
        for row in links {
            let target: String = row.try_get("target_path")?;
            let link: String = row.try_get("link_path")?;
            aliases.insert(&target, link.clone());
            if cleanup {
                cleanup_links.push((target, link));
            }
        }
    }
    let expanded;
    let scope = match barrier {
        Barrier::Known(scope) => scope,
        Barrier::Job(job, ..) if cleanup => {
            expanded = Scope::cleanup(
                &job.directory,
                &cleanup_alias_paths(&job.directory, &cleanup_links),
            );
            &expanded
        }
        Barrier::Job(job, paths, relocated) => {
            let mut companions = Vec::new();
            if job.uses_shared_sheets() {
                let selected = paths.unwrap_or_default();
                let mut discs = DiscFolders::default();
                discs.collect(selected);
                discs.collect(&relocated);
                discs.load(conn, root).await?;
                for row in sqlx::query("SELECT directory FROM job_sidecars WHERE job_id = $1")
                    .bind(job.id.as_str())
                    .fetch_all(&mut *conn)
                    .await?
                {
                    companions.push(row.try_get("directory")?);
                }
                discs.extend(&mut companions, selected, &relocated);
            }
            let extra = extra_paths(job, paths, relocated, Some(&aliases), &companions);
            expanded = Scope::for_job(job, false, paths)
                .with_extra_paths(&extra)
                .with_companion_folders(&companions);
            &expanded
        }
    };
    for earlier in jobs {
        let extra = extra_paths(&earlier, None, Vec::new(), Some(&aliases), &[]);
        let earlier_scope = Scope::for_job(&earlier, false, None).with_extra_paths(&extra);
        if scope.conflict(&earlier_scope).is_some() {
            sqlx::query("UPDATE queue_entries SET merge_closed = TRUE WHERE job_id = $1")
                .bind(earlier.id.as_str())
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

fn selected_paths(job: &mut Job) -> Option<Vec<String>> {
    if job.origin.is_some() {
        return None;
    }
    match job.selection.take() {
        Some(TagSelection::Paths { paths }) => Some(paths),
        None if job.kind == JobKind::Refine => Some(Vec::new()),
        None => None,
    }
}

fn add_bound_path(
    job: &Job,
    selected: &mut Option<Vec<String>>,
    relocated: &mut Vec<String>,
    original: String,
    current: String,
) {
    if let Some(paths) = selected {
        paths.push(original);
        paths.push(current);
    } else if job.origin.is_none() && !contains_path(&job.directory, &current) {
        relocated.push(current);
    }
}

/// Call inside the queue write transaction after binding any inventory inputs.
pub(super) async fn close_workflow_step_barriers<C: sqlx::Connection>(
    conn: &mut C,
    root: &str,
    job: &Job,
) -> Result<()>
where
    for<'c> &'c mut C: sqlx::Executor<'c, Database = C::Database>,
    <C::Database as sqlx::Database>::Arguments: sqlx::IntoArguments<C::Database>,
    for<'a> &'a str: ColumnIndex<<C::Database as sqlx::Database>::Row>
        + sqlx::Encode<'a, C::Database>
        + Decode<'a, C::Database>
        + Type<C::Database>,
    for<'a> Option<&'a str>: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> String: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> Option<String>: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> i64: Decode<'a, C::Database> + Type<C::Database>,
    for<'a> bool: Decode<'a, C::Database> + Type<C::Database> + sqlx::Encode<'a, C::Database>,
{
    let mut paths = match &job.selection {
        Some(TagSelection::Paths { paths }) if job.origin.is_none() => Some(paths.clone()),
        None if job.origin.is_none() && job.kind == JobKind::Refine => Some(Vec::new()),
        _ => None,
    };
    let mut relocated = Vec::new();
    let inputs = sqlx::query(
        "SELECT i.path AS original, f.path AS current FROM job_inventory_inputs i
         JOIN inventory_files f ON f.id = i.file_id
         WHERE i.job_id = $1 AND f.root_key = $2
           AND (i.path <> f.path OR $3)",
    )
    .bind(job.id.as_str())
    .bind(root)
    .bind(job.kind == JobKind::Refine)
    .fetch_all(&mut *conn)
    .await?;
    for row in inputs {
        add_bound_path(
            job,
            &mut paths,
            &mut relocated,
            row.try_get("original")?,
            row.try_get("current")?,
        );
    }
    close_merges(conn, root, Barrier::Job(job, paths.as_deref(), relocated)).await
}

macro_rules! close_bound_barriers {
    ($conn:expr, $id:expr, $root:expr) => {{
        let row = sqlx::query(
            "SELECT j.*, q.trigger_count, q.single_edit, CAST(NULL AS TEXT) AS failure, c.reservation_paths
             FROM jobs j JOIN queue_entries q ON q.job_id = j.id
             LEFT JOIN library_delete_confirmations c ON c.job_id = j.id WHERE j.id = $1",
        )
        .bind($id)
        .fetch_one($conn)
        .await?;
        let job = super::decode_job(&row)?;
        let single_edit: bool = sqlx::Row::try_get(&row, "single_edit")?;
        if job.kind == crate::domain::jobs::JobKind::LibraryDelete {
            let paths: Vec<String> = serde_json::from_str(sqlx::Row::try_get(&row, "reservation_paths")?)?;
            let scope = crate::domain::admission::Scope::library_delete(&paths);
            close_merge_barriers!($conn, $root, &scope);
        } else if !single_edit {
            Box::pin(super::admission::close_workflow_step_barriers(
                $conn, $root, &job,
            ))
            .await?;
        }
    }};
}
pub(super) use close_bound_barriers;

macro_rules! admission_claims {
    () => {
        "WITH interrupted_steps AS (
            SELECT s.run_id, s.step_id FROM workflow_steps s JOIN jobs j ON j.id = s.step_id
            WHERE j.status = 'interrupted' AND (
                EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = j.id
                        AND (f.inventory_source IS NOT NULL OR f.inventory_target IS NOT NULL))
                OR EXISTS (SELECT 1 FROM archive_disposition_work d WHERE d.job_id = j.id AND d.recovering)
                OR EXISTS (SELECT 1 FROM cleanup_targets t WHERE t.operation_id = j.id
                            AND t.checkpoint IS NOT NULL AND t.result IS NULL)
            )
         ), active_runs AS (
            SELECT j.id AS job_id, j.kind, q.position, q.single_edit, q.trigger_count,
                   j.status = 'interrupted' AS fenced
            FROM jobs j JOIN queue_entries q ON q.job_id = j.id
            WHERE j.status IN ('waiting_for_writes', 'queued', 'running')
               OR (j.status = 'interrupted' AND EXISTS (SELECT 1 FROM interrupted_steps s WHERE s.run_id = j.id))
               OR (j.kind = 'library_delete' AND EXISTS (
                   SELECT 1 FROM cleanup_targets t WHERE t.job_id = j.id AND t.checkpoint IS NOT NULL
               ))
         ),
         workflow_steps_in_queue AS (
            SELECT s.run_id, s.step_id, s.ordinal, r.position, r.fenced,
                   COUNT(*) OVER (PARTITION BY s.run_id) AS step_total
            FROM active_runs r JOIN workflow_steps s ON s.run_id = r.job_id
            WHERE r.kind = 'workflow'
         ),
         file_claims AS (
            SELECT job_id, position, single_edit, trigger_count, CAST(NULL AS TEXT) AS run_id,
                   CAST(NULL AS BIGINT) AS ordinal, CAST(NULL AS BIGINT) AS step_total
            FROM active_runs
            UNION ALL
            SELECT s.step_id, s.position, FALSE, 1, s.run_id, s.ordinal, s.step_total
            FROM workflow_steps_in_queue s JOIN jobs j ON j.id = s.step_id
            WHERE (NOT s.fenced AND j.status IN ('waiting_for_writes', 'queued', 'running', 'interrupted'))
               OR (s.fenced AND EXISTS (SELECT 1 FROM interrupted_steps i WHERE i.step_id = s.step_id))
         )"
    };
}

impl Store {
    pub async fn admission_queue(&self) -> Result<Vec<AdmissionEntry>> {
        let begin = match &self.pool {
            Pool::Postgres(_) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
            Pool::Sqlite(_) => "BEGIN",
        };
        with_pool!(&self.pool, pool, {
            // Read statuses and paths together so a verified move transfers the
            // claim to a still-selected file when its archive step ends.
            let mut tx = pool.begin_with(begin).await?;
            let rows = sqlx::query(concat!(
                admission_claims!(),
                ", active AS (
                    SELECT f.*,
                           CAST(NULL AS TEXT) AS deletion, CAST(NULL AS TEXT) AS paths, FALSE AS started,
                           CAST(NULL AS TEXT) AS cleanup_operation
                    FROM file_claims f
                    UNION ALL
                    SELECT job_id, position, FALSE, 1, NULL, NULL, NULL, id, paths, started, NULL
                    FROM duplicate_queue
                    UNION ALL
                    SELECT job_id, position, FALSE, 1, NULL, NULL, NULL, NULL, NULL, status = 'running', id
                    FROM cleanup_operations WHERE position IS NOT NULL AND status IN ('queued', 'running')
                 )
                 SELECT j.*, a.position, a.single_edit, a.trigger_count, a.deletion, a.paths, a.started,
                        a.cleanup_operation, r.wait_for, e.failure, a.run_id, a.ordinal, a.step_total, c.reservation_paths
                 FROM active a JOIN jobs j ON j.id = a.job_id
                 LEFT JOIN source_runs r ON r.job_id = j.id
                 LEFT JOIN job_failures e ON e.job_id = j.id
                 LEFT JOIN library_delete_confirmations c ON c.job_id = j.id
                 ORDER BY a.position, COALESCE(a.ordinal, 0)"
            ))
            .fetch_all(&mut *tx)
            .await?;
            let mut queue = Vec::with_capacity(rows.len());
            let mut step_order = HashMap::new();
            let mut bound_jobs = HashMap::new();
            for row in rows {
                let mut job = decode_job(&row)?;
                if let Some(run_id) = row.try_get::<Option<String>, _>("run_id")? {
                    step_order.insert(
                        queue.len(),
                        (run_id, row.try_get("ordinal")?, row.try_get("step_total")?),
                    );
                }
                let deletion: Option<String> = row.try_get("deletion")?;
                let cleanup_operation: Option<String> = row.try_get("cleanup_operation")?;
                let child = deletion.is_some() || cleanup_operation.is_some();
                let paths = if child {
                    job.status = if row.try_get("started")? {
                        JobStatus::Running
                    } else {
                        JobStatus::Queued
                    };
                    job.selection = None;
                    if deletion.is_some() {
                        Some(serde_json::from_str(row.try_get("paths")?)?)
                    } else {
                        None
                    }
                } else if job.kind == JobKind::Workflow {
                    None
                } else if job.kind == JobKind::LibraryDelete {
                    let reservation: Option<&str> = row.try_get("reservation_paths")?;
                    // An unresolved checkpoint with missing authorization data
                    // still fences writes until the saved state can be inspected.
                    Some(
                        reservation
                            .map(serde_json::from_str)
                            .transpose()?
                            .unwrap_or_else(|| vec![String::new()]),
                    )
                } else {
                    let paths = selected_paths(&mut job);
                    if paths.is_some()
                        || (job.origin.is_none()
                            && !job.directory.is_empty()
                            && row.try_get::<bool, _>("inputs_sealed")?)
                    {
                        bound_jobs.insert(job.id.clone(), queue.len());
                    }
                    paths
                };
                queue.push(AdmissionEntry {
                    job,
                    position: row.try_get("position")?,
                    root_key: row.try_get("root_key")?,
                    single_edit: row.try_get("single_edit")?,
                    paths,
                    extra_paths: Vec::new(),
                    companion_folders: Vec::new(),
                    wait_for: if child {
                        None
                    } else {
                        row.try_get("wait_for")?
                    },
                    deletion,
                    cleanup_operation,
                    steps: Vec::new(),
                });
            }
            if !bound_jobs.is_empty() {
                let inputs: Vec<(String, String, String)> = sqlx::query_as(concat!(
                    admission_claims!(),
                    " SELECT i.job_id, i.path, f.path FROM file_claims a JOIN jobs j ON j.id = a.job_id
                     JOIN job_inventory_inputs i ON i.job_id = j.id
                     JOIN inventory_files f ON f.id = i.file_id AND f.root_key = j.root_key
                     WHERE j.origin IS NULL AND (j.selection IS NOT NULL OR j.kind = 'refine'
                            OR (j.inputs_sealed AND j.directory <> ''))
                       AND (j.kind = 'refine' OR i.path <> f.path)"
                ))
                .fetch_all(&mut *tx)
                .await?;
                for (id, original, current) in inputs {
                    let Some(&index) = bound_jobs.get(&id) else {
                        continue;
                    };
                    let entry = &mut queue[index];
                    add_bound_path(
                        &entry.job,
                        &mut entry.paths,
                        &mut entry.extra_paths,
                        original,
                        current,
                    );
                }
                for &index in bound_jobs.values() {
                    if let Some(paths) = &mut queue[index].paths {
                        paths.sort_unstable();
                        paths.dedup();
                    }
                }
            }
            let mut discs = HashMap::<String, DiscFolders>::new();
            for entry in &queue {
                if entry.job.uses_shared_sheets()
                    && let Some(root) = &entry.root_key
                    && (entry.paths.is_some() || !entry.extra_paths.is_empty())
                {
                    let folders = discs.entry(root.clone()).or_default();
                    folders.collect(entry.paths.as_deref().unwrap_or_default());
                    folders.collect(&entry.extra_paths);
                }
            }
            for (root, folders) in &mut discs {
                folders.load(&mut *tx, root).await?;
            }
            if !discs.is_empty() {
                let captured: Vec<(String, String)> = sqlx::query_as(concat!(
                    admission_claims!(),
                    " SELECT s.job_id, s.directory FROM file_claims a JOIN jobs j ON j.id = a.job_id
                     JOIN job_sidecars s ON s.job_id = j.id
                     WHERE (j.status IN ('queued', 'running') OR a.run_id IS NOT NULL)
                       AND j.kind = 'archive_music' AND j.origin IS NULL AND j.selection IS NOT NULL"
                ))
                .fetch_all(&mut *tx)
                .await?;
                for (id, directory) in captured {
                    if let Some(&index) = bound_jobs.get(&id) {
                        queue[index].companion_folders.push(directory);
                    }
                }
            }
            let mut aliases = HashMap::<String, Aliases>::new();
            let mut cleanup_aliases = HashMap::<String, Vec<(String, String)>>::new();
            let cleanup_roots: BTreeSet<_> = queue
                .iter()
                .filter(|entry| entry.cleanup_operation.is_some() || cleanup_writes(&entry.job))
                .filter_map(|entry| entry.root_key.as_deref())
                .collect();
            let alias_roots: BTreeSet<_> = queue
                .iter()
                .filter(|entry| !entry.single_edit && updates_aliases(&entry.job))
                .filter_map(|entry| entry.root_key.as_deref())
                .chain(cleanup_roots.iter().copied())
                .collect();
            let alias_roots = alias_roots.into_iter().collect::<Vec<_>>();
            for roots in alias_roots.chunks(256) {
                let mut query = sqlx::QueryBuilder::new(
                    "SELECT root_key, target_path, link_path FROM managed_links WHERE root_key IN (",
                );
                let mut list = query.separated(", ");
                for root in roots {
                    list.push_bind(*root);
                }
                query.push(")");
                let links: Vec<(String, String, String)> =
                    query.build_query_as().fetch_all(&mut *tx).await?;
                for (root, target, link) in links {
                    if cleanup_roots.contains(root.as_str()) {
                        cleanup_aliases
                            .entry(root.clone())
                            .or_default()
                            .push((target.clone(), link.clone()));
                    }
                    aliases.entry(root).or_default().insert(&target, link);
                }
            }
            tx.commit().await?;
            for entry in &mut queue {
                if matches!(entry.job.kind, JobKind::Workflow | JobKind::LibraryDelete) {
                    continue;
                }
                if entry.job.uses_shared_sheets()
                    && let Some(folders) = entry.root_key.as_ref().and_then(|root| discs.get(root))
                {
                    folders.extend(
                        &mut entry.companion_folders,
                        entry.paths.as_deref().unwrap_or_default(),
                        &entry.extra_paths,
                    );
                }
                let links = entry
                    .root_key
                    .as_ref()
                    .filter(|_| !entry.single_edit)
                    .and_then(|key| aliases.get(key));
                entry.extra_paths = extra_paths(
                    &entry.job,
                    entry.paths.as_deref(),
                    std::mem::take(&mut entry.extra_paths),
                    links,
                    &entry.companion_folders,
                );
                if (entry.cleanup_operation.is_some() || cleanup_writes(&entry.job))
                    && let Some(links) = entry
                        .root_key
                        .as_ref()
                        .and_then(|root| cleanup_aliases.get(root))
                {
                    entry
                        .extra_paths
                        .extend(cleanup_alias_paths(&entry.job.directory, links));
                }
            }
            let mut runs = Vec::<AdmissionEntry>::with_capacity(queue.len() - step_order.len());
            for (index, entry) in queue.into_iter().enumerate() {
                if let Some((run_id, ordinal, total)) = step_order.remove(&index) {
                    let scope = entry.scope();
                    let parent = runs
                        .last_mut()
                        .filter(|parent| parent.job.id == run_id)
                        .context("workflow claim missing its queue entry")?;
                    let processed = entry.job.processed();
                    parent.steps.push(AdmissionStep {
                        id: entry.job.id,
                        kind: entry.job.kind,
                        status: entry.job.status,
                        ordinal,
                        total,
                        processed,
                        scope,
                    });
                } else {
                    runs.push(entry);
                }
            }
            Ok(runs)
        })
    }

    pub async fn claim_dispatch(&self, id: &str, position: i64) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let claimed = sqlx::query(concat!(
                "UPDATE jobs SET status = 'running'
                 WHERE id = $1 AND status IN ('queued', 'running')
                   AND EXISTS (SELECT 1 FROM queue_entries WHERE job_id = $1 AND position = $2)
                   AND (kind <> 'library_delete' OR EXISTS (
                       SELECT 1 FROM library_delete_confirmations c
                       JOIN cleanup_operations o ON o.id = c.job_id AND o.position IS NULL
                       WHERE c.job_id = $1
                   ))
                   AND (cancel_requested = 0 OR status = 'running' OR ",
                pending_publication!(),
                " OR ",
                cleanup_checkpoint_pending!(),
                ")"
            ))
            .bind(id)
            .bind(position)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if claimed {
                sqlx::query("UPDATE queue_entries SET merge_closed = TRUE WHERE job_id = $1 AND NOT merge_closed")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                super::statistics::start_job_statistics!(
                    &mut *tx,
                    id,
                    jiff::Timestamp::now().as_millisecond()
                );
            }
            tx.commit().await?;
            Ok(claimed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            inventory::{InventoryObservation, ObservationChange},
            jobs::WorkflowStep,
            media::Media,
        },
        infrastructure::storage::ManagedLink,
    };

    #[tokio::test]
    async fn pending_workflow_selection_claims_a_verified_move_and_its_alias() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "music";
        let source = "Inbox/song.flac";
        let target = "Library/song.flac";
        store
            .observe_file(
                root,
                &InventoryObservation {
                    path: source.into(),
                    expected: None,
                    change: ObservationChange::Read {
                        identity: "physical".into(),
                        version: "v1".into(),
                        media: Media::default(),
                    },
                },
            )
            .await?;
        let prior = store.inventory_path(root, source).await?.unwrap();
        let input = store.inventory_input(root, &prior.id).await?.unwrap();
        let run = queued(JobKind::Workflow, String::new())?;
        let mut archive = queued(JobKind::ArchiveMusic, "Inbox".into())?;
        archive.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"destination":"Library"}}"#,
        )?);
        let mut tag = queued(JobKind::Tag, "Inbox".into())?;
        tag.selection = Some(TagSelection::Paths {
            paths: vec![source.into()],
        });
        let steps = [
            WorkflowStep {
                key: "archive".into(),
                job: archive,
                files: None,
            },
            WorkflowStep {
                key: "tag".into(),
                job: tag,
                files: None,
            },
        ];
        store.create_workflow(&run, root, &steps).await?;
        let selected = &steps[1].job.id;
        with_pool!(&store.pool, pool, {
            let mut tx = pool.begin().await?;
            insert_inventory_input!(&mut *tx, selected, &input);
            tx.commit().await?;
        });

        // Publication records the current path before the archive claim can be released.
        let position = store.admission_queue().await?[0].position;
        assert!(store.claim_dispatch(&run.id, position).await?);
        let claimed = store.claim_workflow_step(&run.id).await?.unwrap();
        assert_eq!(claimed.id, steps[0].job.id);
        store
            .observe_file(
                root,
                &InventoryObservation {
                    path: target.into(),
                    expected: None,
                    change: ObservationChange::Move {
                        source: source.into(),
                        prior,
                        identity: "physical".into(),
                        version: "v2".into(),
                        media: Media::default(),
                    },
                },
            )
            .await?;
        assert!(
            store
                .save_managed_link(
                    root,
                    &ManagedLink {
                        target_path: target.into(),
                        link_path: "Aliases/song.flac".into(),
                        receipt: "receipt".into(),
                    },
                    None
                )
                .await?
        );
        store
            .set_status(&claimed.id, JobStatus::Completed, None)
            .await?;

        let queue = store.admission_queue().await?;
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].steps.len(), 1);
        let claim = &queue[0].steps[0];
        assert_eq!(&claim.id, selected);
        for directory in ["Library", "Aliases", "Inbox"] {
            let scan = queued(JobKind::Scan, directory.into())?;
            assert!(
                claim
                    .scope
                    .conflict(&Scope::for_job(&scan, false, None))
                    .is_some(),
                "{directory}"
            );
        }
        let unrelated = queued(JobKind::Scan, "LibraryOther".into())?;
        assert!(
            claim
                .scope
                .conflict(&Scope::for_job(&unrelated, false, None))
                .is_none()
        );
        Ok(())
    }
}
