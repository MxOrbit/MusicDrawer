use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use futures_util::TryStreamExt;
use sqlx::{ColumnIndex, Decode, Row, Type};

use super::{Pool, Store, decode_job};
use crate::{
    application::cleanup::{add_cleanup_recovery_scope, add_cleanup_target_scope},
    domain::{
        admission::{Scope, normalized_path},
        cleanup::{CleanupCandidate, CleanupRecoveryStatus},
        jobs::{Job, JobKind, JobStatus, TagSelection},
        music_unit::{is_lyric, language_base, stem},
        organization::{ArchiveOutput, album_root_for},
        sources::{FileScope, contains_path},
    },
    infrastructure::{audio::is_music, filesystem::attachments},
};

type RecoveryPublicationRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
);

#[derive(Debug)]
pub struct AdmissionEntry {
    pub job: Job,
    pub position: i64,
    pub root_key: String,
    pub single_edit: bool,
    pub paths: Option<Vec<String>>,
    pub extra_paths: Vec<String>,
    pub companion_folders: Vec<String>,
    pub deletion: Option<String>,
    pub cleanup_operation: Option<String>,
    cleanup_scope: Option<Scope>,
    recovery_scope: Option<Scope>,
    pub(crate) steps: Vec<AdmissionStep>,
}

#[derive(Debug)]
pub(crate) struct AdmissionStep {
    pub(crate) id: String,
    pub(crate) kind: JobKind,
    pub(crate) status: JobStatus,
    pub(crate) needs_review: bool,
    pub(crate) ordinal: i64,
    pub(crate) total: i64,
    pub(crate) processed: i64,
    pub(crate) scope: Scope,
}

impl AdmissionEntry {
    pub(crate) fn scope(&self) -> Scope {
        if let Some(scope) = &self.recovery_scope {
            return scope.clone();
        }
        if self.deletion.is_some() {
            Scope::deletion(self.paths.as_deref().expect("deletion paths"))
        } else if let Some(scope) = &self.cleanup_scope {
            scope.clone()
        } else if self.cleanup_operation.is_some() && self.job.event_scope().is_some() {
            Scope::cleanup_event(&self.job, &self.extra_paths)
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
    crossing_aliases(links, |path| normalized_path(path).starts_with(&directory))
}

fn crossing_aliases(links: &[(String, String)], inside: impl Fn(&str) -> bool) -> Vec<String> {
    let mut paths = Vec::new();
    for (target, link) in links {
        let target_in = inside(target);
        let link_in = inside(link);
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
        let ordinary = album_move.is_some() && job.event_scope() != Some(FileScope::Unit);
        let shared = |path: &Path| {
            let cue = path.extension().is_some_and(|ext| ext == "cue");
            (sheets && cue) || (ordinary && attachments::ordinary(&path.to_string_lossy()))
        };
        let mut directories = Vec::new();
        let direct = job.event_scope() == Some(FileScope::Folder);
        if selected.is_none() {
            if let Some((_, roots)) = job.event_roots() {
                directories.extend(roots.iter().map(|root| normalized_path(root)));
            } else {
                directories.push(normalized_path(&job.directory));
                if let Some(rule) = album_move
                    && let Some(destination) = rule.destination.as_deref()
                {
                    directories.push(normalized_path(destination));
                }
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
                if direct && target.parent() != Some(directory.as_path()) {
                    continue;
                }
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

fn selected_paths(job: &mut Job) -> Option<Vec<String>> {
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

macro_rules! admission_claims {
    () => {
        "WITH interrupted_publications AS (
            SELECT s.run_id, j.id AS job_id FROM jobs j
            LEFT JOIN workflow_steps s ON s.step_id = j.id
            WHERE j.status NOT IN ('queued', 'running') AND (
                EXISTS (SELECT 1 FROM file_intents f WHERE f.job_id = j.id
                        AND (f.inventory_source IS NOT NULL OR f.inventory_target IS NOT NULL))
                OR EXISTS (SELECT 1 FROM archive_disposition_work d WHERE d.job_id = j.id AND d.recovering)
                OR EXISTS (SELECT 1 FROM cleanup_targets t WHERE t.operation_id = j.id
                            AND t.checkpoint IS NOT NULL)
            )
         ), active_runs AS (
            SELECT j.id AS job_id, j.kind, q.position, q.single_edit,
                   j.status NOT IN ('queued', 'running') AS fenced
            FROM jobs j JOIN queue_entries q ON q.job_id = j.id
            WHERE j.status IN ('queued', 'running')
               OR (j.status NOT IN ('queued', 'running') AND EXISTS (
                   SELECT 1 FROM interrupted_publications p WHERE p.run_id = j.id OR p.job_id = j.id
               ))
         ),
         workflow_steps_in_queue AS (
            SELECT s.run_id, s.step_id, s.ordinal, r.position, r.fenced,
                   COUNT(*) OVER (PARTITION BY s.run_id) AS step_total
            FROM active_runs r JOIN workflow_steps s ON s.run_id = r.job_id
            WHERE r.kind = 'workflow'
         ),
         file_claims AS (
            SELECT job_id, position, single_edit, CAST(NULL AS TEXT) AS run_id,
                   CAST(NULL AS BIGINT) AS ordinal, CAST(NULL AS BIGINT) AS step_total
            FROM active_runs
            UNION ALL
            SELECT s.step_id, s.position, FALSE, s.run_id, s.ordinal, s.step_total
            FROM workflow_steps_in_queue s JOIN jobs j ON j.id = s.step_id
            WHERE (NOT s.fenced AND j.status IN ('queued', 'running', 'interrupted'))
               OR EXISTS (SELECT 1 FROM interrupted_publications p WHERE p.job_id = s.step_id)
         )"
    };
}

impl Store {
    pub(crate) async fn cleanup_recovery_duplicate(
        &self,
        root: &str,
        id: &str,
    ) -> Result<Option<crate::domain::cleanup::CleanupRecoverySource>> {
        use crate::domain::cleanup::CleanupRecoverySource;

        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let operation: Option<(String, String, Option<String>, String)> = sqlx::query_as(
                "SELECT g.job_id, g.group_id, d.paths, g.state FROM duplicate_groups g
                 JOIN jobs j ON j.id = g.job_id
                 LEFT JOIN duplicate_queue d ON d.job_id = g.job_id AND d.group_id = g.group_id AND d.id = $2
                 WHERE j.root_key = $1 AND (d.id IS NOT NULL OR g.completed_operation = $2)",
            )
            .bind(root)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            operation
                .map(|(job_id, group_id, paths, state)| {
                    let paths: Vec<String> = paths
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()?
                        .unwrap_or_default();
                    let state = match state.as_str() {
                        "resolved" => CleanupRecoveryStatus::Resolved,
                        "deleting" => CleanupRecoveryStatus::NeedsReview,
                        _ => CleanupRecoveryStatus::Unavailable,
                    };
                    Ok(CleanupRecoverySource::DuplicateDeletion {
                        job_id,
                        operation_id: id.to_owned(),
                        group_id,
                        paths,
                        state,
                    })
                })
                .transpose()
        })
    }

    pub(crate) async fn cleanup_recovery_task_status(
        &self,
        root: &str,
        id: &str,
    ) -> Result<Option<CleanupRecoveryStatus>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let completed: Option<bool> = sqlx::query_scalar(concat!(
                admission_claims!(),
                " SELECT j.status IN ('completed', 'partially_completed')
                        AND NOT EXISTS (SELECT 1 FROM interrupted_publications p
                                        WHERE p.job_id = j.id OR p.run_id = j.id)
                  FROM jobs j WHERE j.root_key = $1 AND j.id = $2",
            ))
            .bind(root)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(completed.map(|completed| {
                if completed {
                    CleanupRecoveryStatus::Resolved
                } else {
                    CleanupRecoveryStatus::Unavailable
                }
            }))
        })
    }

    pub(crate) async fn cleanup_recovery_workflow_step(
        &self,
        id: &str,
    ) -> Result<Option<crate::domain::cleanup::CleanupRecoveryWorkflowStep>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let step: Option<(String, i64)> =
                sqlx::query_as("SELECT run_id, ordinal FROM workflow_steps WHERE step_id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(step.map(
                |(run_id, ordinal)| crate::domain::cleanup::CleanupRecoveryWorkflowStep {
                    run_id,
                    ordinal,
                },
            ))
        })
    }

    pub(crate) async fn cleanup_recovery_operation(
        &self,
        root: &str,
        source: &str,
        path: &str,
    ) -> Result<Option<(String, bool, bool, CleanupRecoveryStatus)>> {
        use CleanupRecoveryStatus as Status;

        let begin = match &self.pool {
            Pool::Postgres(_) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
            Pool::Sqlite(_) => "BEGIN",
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(begin).await?;
            let operation: Option<(String, bool, bool, String)> = sqlx::query_as(
                "SELECT o.job_id, o.position IS NOT NULL, j.kind = 'library_delete', o.status
                 FROM cleanup_operations o JOIN jobs j ON j.id = o.job_id
                 WHERE j.root_key = $1 AND o.id = $2",
            )
            .bind(root)
            .bind(source)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((job, manual, library_delete, status)) = operation else {
                tx.commit().await?;
                return Ok(None);
            };
            if matches!(status.as_str(), "queued" | "running") {
                tx.commit().await?;
                return Ok(Some((job, manual, library_delete, Status::Pending)));
            }

            let checkpoints: Vec<(String, String)> = sqlx::query_as(
                "SELECT path, checkpoint FROM cleanup_targets
                 WHERE operation_id = $1 AND checkpoint IS NOT NULL",
            )
            .bind(source)
            .fetch_all(&mut *tx)
            .await?;
            let mut observed = Scope::cleanup_targets();
            observed.add_cleanup_path(path, true);
            let mut retained = Scope::cleanup_targets();
            for (target, checkpoint) in &checkpoints {
                add_cleanup_recovery_scope(&mut retained, target, checkpoint);
            }
            retained.compact();
            let mut protected = observed.recovery_conflict(&retained).is_some();
            if !protected && !checkpoints.is_empty() {
                // Admission protects both endpoints of a managed link. Only
                // look for an alias when the retained operands do not match.
                let mut links = sqlx::query_as::<_, (String, String)>(
                    "SELECT target_path, link_path FROM managed_links WHERE root_key = $1",
                )
                .bind(root)
                .fetch(&mut *tx);
                while let Some((target, link)) = links.try_next().await? {
                    let alias = match (retained.covers(&target), retained.covers(&link)) {
                        (true, false) => link,
                        (false, true) => target,
                        _ => continue,
                    };
                    let mut operand = Scope::cleanup_targets();
                    operand.add_cleanup_path(&alias, false);
                    if observed.recovery_conflict(&operand).is_some() {
                        protected = true;
                        break;
                    }
                }
            }
            let state = match (status.as_str(), protected) {
                ("interrupted", true) => Status::NeedsReview,
                ("completed" | "partially_completed" | "cancelled", false) => Status::Resolved,
                ("interrupted", false) => {
                    // Startup can retire an individual restored checkpoint
                    // while preserving the interrupted operation and results.
                    let mut results = sqlx::query_scalar::<_, String>(
                        "SELECT path FROM cleanup_targets
                         WHERE operation_id = $1 AND result IS NOT NULL AND checkpoint IS NULL",
                    )
                    .bind(source)
                    .fetch(&mut *tx);
                    let mut state = Status::Unavailable;
                    while let Some(target) = results.try_next().await? {
                        let mut completed = Scope::cleanup_targets();
                        completed.add_cleanup_path(&target, true);
                        if observed.recovery_conflict(&completed).is_some() {
                            state = Status::Resolved;
                            break;
                        }
                    }
                    state
                }
                _ => Status::Unavailable,
            };
            tx.commit().await?;
            Ok(Some((job, manual, library_delete, state)))
        })
    }

    pub async fn admission_queue(&self) -> Result<Vec<AdmissionEntry>> {
        self.read_admission_queue(true).await
    }

    pub(crate) async fn admission_for_cleanup_revalidation(&self) -> Result<Vec<AdmissionEntry>> {
        // Revalidation uses other writers' ranges and reads cleanup journals
        // separately. Avoid rebuilding every unfinished scope for each target.
        self.read_admission_queue(false).await
    }

    async fn read_admission_queue(&self, load_cleanup_scopes: bool) -> Result<Vec<AdmissionEntry>> {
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
                           CAST(NULL AS TEXT) AS cleanup_operation, FALSE AS needs_review, FALSE AS reconciling
                    FROM file_claims f
                    UNION ALL
                    SELECT d.job_id, d.position, FALSE, NULL, NULL, NULL, d.id, d.paths, d.started, NULL,
                           w.state IN ('finished', 'cancelled'), FALSE
                    FROM duplicate_queue d JOIN task_work w ON w.step_id = d.id
                    JOIN duplicate_groups g ON g.job_id = d.job_id AND g.group_id = d.group_id
                    WHERE w.state IN ('pending', 'waiting', 'running')
                       OR g.action IS NOT NULL
                    UNION ALL
                    SELECT o.job_id, o.position, FALSE, NULL, NULL, NULL, NULL, NULL,
                           o.status = 'running', o.id, o.status = 'interrupted', o.cancel_requested
                    FROM cleanup_operations o JOIN task_work w ON w.step_id = o.id
                    WHERE o.position IS NOT NULL AND (
                        (o.status IN ('queued', 'running') AND w.state IN ('pending', 'waiting', 'running'))
                        OR (o.status = 'interrupted' AND EXISTS (
                            SELECT 1 FROM cleanup_targets t WHERE t.operation_id = o.id AND t.checkpoint IS NOT NULL
                        ))
                    )
                 )
                 SELECT j.*, a.position, a.single_edit, a.deletion, a.paths, a.started,
                        a.cleanup_operation, a.needs_review, a.reconciling, e.failure, a.run_id, a.ordinal, a.step_total,
                        c.reservation_paths,
                        EXISTS (SELECT 1 FROM interrupted_publications p WHERE p.job_id = j.id) AS interrupted_publication,
                        COALESCE(a.cleanup_operation, auto.id) AS cleanup_scope_id
                 FROM active a JOIN jobs j ON j.id = a.job_id
                 LEFT JOIN job_failures e ON e.job_id = j.id
                 LEFT JOIN library_delete_confirmations c ON c.job_id = j.id
                 LEFT JOIN cleanup_operations auto ON auto.id = j.id AND auto.position IS NULL
                      AND (j.kind = 'scan' AND j.cleanup_scan IS NOT NULL
                           OR j.kind = 'library_delete' AND j.status NOT IN ('queued', 'running'))
                 ORDER BY a.position, COALESCE(a.ordinal, 0)"
            ))
            .fetch_all(&mut *tx)
            .await?;
            let mut queue = Vec::with_capacity(rows.len());
            let mut step_order = HashMap::new();
            let mut bound_jobs = HashMap::new();
            let mut scoped_cleanup = HashMap::new();
            let mut expanding_run = None;
            for row in rows {
                let mut job = decode_job(&row)?;
                let mut may_expand = false;
                if let Some(run_id) = row.try_get::<Option<String>, _>("run_id")? {
                    // Until the scan commits its new IDs, reserve its input
                    // range for downstream steps that may gain selections.
                    if job.kind == JobKind::Scan
                        && job
                            .origin
                            .as_ref()
                            .is_some_and(|origin| origin.trigger.is_listener())
                    {
                        expanding_run = Some(run_id.clone());
                    }
                    may_expand = expanding_run.as_ref() == Some(&run_id);
                    step_order.insert(
                        queue.len(),
                        (
                            run_id,
                            row.try_get("ordinal")?,
                            row.try_get("step_total")?,
                            row.try_get("interrupted_publication")?,
                        ),
                    );
                }
                let deletion: Option<String> = row.try_get("deletion")?;
                let cleanup_operation: Option<String> = row.try_get("cleanup_operation")?;
                let child = deletion.is_some() || cleanup_operation.is_some();
                let paths = if child {
                    job.status = if row.try_get("needs_review")? {
                        JobStatus::Interrupted
                    } else if row.try_get("started")? {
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
                    let mut paths = if may_expand {
                        None
                    } else {
                        selected_paths(&mut job)
                    };
                    if paths.is_none() && job.event_scope() == Some(FileScope::Unit) {
                        paths = job.event_roots().map(|(_, roots)| roots);
                    }
                    if paths.is_some()
                        || (job.origin.is_none()
                            && !job.directory.is_empty()
                            && row.try_get::<bool, _>("inputs_sealed")?)
                    {
                        bound_jobs.insert(job.id.clone(), queue.len());
                    }
                    paths
                };
                // Initial manual admission and automatic discovery keep their
                // FIFO claims. A started manual operation or a sealed automatic
                // operation keeps its target scope across yields and reclaim.
                let reconciling: bool = row.try_get("reconciling")?;
                let cleanup_scope = row
                    .try_get::<Option<String>, _>("cleanup_scope_id")?
                    .filter(|_| {
                        load_cleanup_scopes
                            && deletion.is_none()
                            && (!child || job.status != JobStatus::Queued || reconciling)
                    })
                    .map(|id| {
                        scoped_cleanup.insert(id, queue.len());
                        Scope::cleanup_targets()
                    });
                queue.push(AdmissionEntry {
                    job,
                    position: row.try_get("position")?,
                    root_key: row.try_get("root_key")?,
                    single_edit: row.try_get("single_edit")?,
                    paths,
                    extra_paths: Vec::new(),
                    companion_folders: Vec::new(),
                    deletion,
                    cleanup_operation,
                    cleanup_scope,
                    recovery_scope: None,
                    steps: Vec::new(),
                });
            }
            let operations: Vec<_> = scoped_cleanup.keys().collect();
            for operations in operations.chunks(256) {
                let mut query = sqlx::QueryBuilder::new(
                    "SELECT t.operation_id, t.path, t.checkpoint,
                            o.status = 'interrupted' OR o.cancel_requested AS recovery_only,
                            c.payload AS candidate, c.stamp AS candidate_stamp,
                            m.payload AS member, m.stamp AS member_stamp
                     FROM cleanup_targets t JOIN cleanup_operations o ON o.id = t.operation_id
                     JOIN cleanup_candidates c ON c.job_id = t.job_id AND c.id = t.candidate_id
                     LEFT JOIN cleanup_members m ON m.job_id = t.job_id AND m.candidate_id = t.candidate_id
                                                AND m.id = t.member_id
                     WHERE (t.checkpoint IS NOT NULL OR (o.status = 'running' AND NOT o.cancel_requested AND t.result IS NULL))
                       AND t.operation_id IN (",
                );
                let mut list = query.separated(", ");
                for id in operations {
                    list.push_bind(id.as_str());
                }
                query.push(")");
                let mut operands = query.build().persistent(false).fetch(&mut *tx);
                while let Some(row) = operands.try_next().await? {
                    let id: &str = row.try_get("operation_id")?;
                    let scope = queue[scoped_cleanup[id]]
                        .cleanup_scope
                        .as_mut()
                        .expect("scoped cleanup operation");
                    let checkpoint: Option<&str> = row.try_get("checkpoint")?;
                    if row.try_get::<bool, _>("recovery_only")?
                        && let Some(checkpoint) = checkpoint
                    {
                        add_cleanup_recovery_scope(scope, row.try_get("path")?, checkpoint);
                        continue;
                    }
                    let candidate: CleanupCandidate =
                        serde_json::from_str(row.try_get("candidate")?)?;
                    if let Some(member) = row.try_get::<Option<&str>, _>("member")? {
                        add_cleanup_target_scope(
                            scope,
                            &serde_json::from_str(member)?,
                            row.try_get("member_stamp")?,
                            Some(&candidate),
                            checkpoint,
                        );
                    } else {
                        add_cleanup_target_scope(
                            scope,
                            &candidate.entry,
                            row.try_get("candidate_stamp")?,
                            None,
                            checkpoint,
                        );
                    }
                }
            }
            if load_cleanup_scopes && queue.iter().any(|entry| entry.job.status.is_terminal()) {
                let rows: Vec<RecoveryPublicationRow> =
                    sqlx::query_as(concat!(
                        admission_claims!(),
                        " SELECT f.job_id, f.path, f.inventory_source, f.inventory_target, j.kind, f.payload
                          FROM interrupted_publications p JOIN file_intents f ON f.job_id = p.job_id
                          JOIN jobs j ON j.id = f.job_id
                          WHERE f.inventory_source IS NOT NULL OR f.inventory_target IS NOT NULL
                          UNION ALL
                          SELECT d.job_id, d.winner, NULL, NULL, 'archive_disposition', d.payload
                          FROM interrupted_publications p JOIN archive_disposition_work d
                            ON d.job_id = p.job_id WHERE d.recovering"
                    ))
                    .fetch_all(&mut *tx)
                    .await?;
                let mut recovery = HashMap::<String, Scope>::new();
                for (job, path, source, target, kind, payload) in rows {
                    let scope = recovery.entry(job).or_insert_with(Scope::cleanup_targets);
                    for path in [Some(path), source, target].into_iter().flatten() {
                        scope.add_cleanup_path(&path, false);
                    }
                    crate::application::cleanup::add_publication_recovery_scope(
                        scope, &kind, &payload,
                    );
                }
                for entry in &mut queue {
                    if entry.deletion.is_none()
                        && entry.cleanup_operation.is_none()
                        && entry.cleanup_scope.is_none()
                        && let Some(mut scope) = recovery.remove(&entry.job.id)
                    {
                        scope.compact();
                        entry.recovery_scope = Some(scope);
                    }
                }
            }
            if !bound_jobs.is_empty() {
                let inputs: Vec<(String, String, String)> = sqlx::query_as(concat!(
                    admission_claims!(),
                    " SELECT i.job_id, i.path, f.path FROM file_claims a JOIN jobs j ON j.id = a.job_id
                     JOIN job_inventory_inputs i ON i.job_id = j.id
                     JOIN inventory_files f ON f.id = i.file_id AND f.root_key = j.root_key
                     WHERE (j.selection IS NOT NULL OR j.kind = 'refine'
                            OR (j.origin IS NULL AND j.inputs_sealed AND j.directory <> ''))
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
                    let entry = &mut queue[index];
                    if let Some(paths) = &mut entry.paths {
                        if entry.job.event_scope().is_some() {
                            let ignored = entry.job.automation_ignore();
                            paths.retain(|path| !ignored(path));
                        }
                        paths.sort_unstable();
                        paths.dedup();
                    }
                }
            }
            let mut discs = HashMap::<String, DiscFolders>::new();
            for entry in &queue {
                if entry.job.uses_shared_sheets()
                    && (entry.paths.is_some() || !entry.extra_paths.is_empty())
                {
                    let folders = discs.entry(entry.root_key.clone()).or_default();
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
                       AND j.kind = 'archive_music' AND j.selection IS NOT NULL"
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
                .filter(|entry| {
                    load_cleanup_scopes
                        && (entry.cleanup_operation.is_some()
                            || entry.recovery_scope.is_some()
                            || cleanup_writes(&entry.job))
                })
                .map(|entry| entry.root_key.as_str())
                .collect();
            let alias_roots: BTreeSet<_> = queue
                .iter()
                .filter(|entry| !entry.single_edit && updates_aliases(&entry.job))
                .map(|entry| entry.root_key.as_str())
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
                if let Some(scope) = entry
                    .recovery_scope
                    .as_mut()
                    .or(entry.cleanup_scope.as_mut())
                {
                    scope.compact();
                    if let Some(links) = cleanup_aliases.get(&entry.root_key) {
                        scope.add_cleanup_aliases(links);
                    }
                    continue;
                }
                if entry.job.uses_shared_sheets()
                    && let Some(folders) = discs.get(&entry.root_key)
                {
                    folders.extend(
                        &mut entry.companion_folders,
                        entry.paths.as_deref().unwrap_or_default(),
                        &entry.extra_paths,
                    );
                }
                let links = aliases.get(&entry.root_key).filter(|_| !entry.single_edit);
                entry.extra_paths = extra_paths(
                    &entry.job,
                    entry.paths.as_deref(),
                    std::mem::take(&mut entry.extra_paths),
                    links,
                    &entry.companion_folders,
                );
                if (entry.cleanup_operation.is_some() || cleanup_writes(&entry.job))
                    && let Some(links) = cleanup_aliases.get(&entry.root_key)
                {
                    let paths = if entry.job.event_scope().is_some() {
                        let ignored = entry.job.automation_ignore();
                        crossing_aliases(links, |path| !ignored(path))
                    } else {
                        cleanup_alias_paths(&entry.job.directory, links)
                    };
                    entry.extra_paths.extend(paths);
                }
            }
            let mut runs = Vec::<AdmissionEntry>::with_capacity(queue.len() - step_order.len());
            for (index, entry) in queue.into_iter().enumerate() {
                if let Some((run_id, ordinal, total, needs_review)) = step_order.remove(&index) {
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
                        needs_review,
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

    #[cfg(test)]
    pub(crate) async fn claim_dispatch(&self, id: &str, position: i64) -> Result<bool> {
        let Some(root) = self.root_key(id).await? else {
            return Ok(false);
        };
        Ok(matches!(
            self.claim_task(
                id,
                position,
                &root,
                jiff::Timestamp::now().as_millisecond(),
                std::num::NonZeroUsize::MAX
            )
            .await?,
            task_engine::Dispatch::Claimed(_)
        ))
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
