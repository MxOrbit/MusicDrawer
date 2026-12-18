use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
};

use anyhow::{Result, ensure};
use task_engine::Failure;

use super::{operations::lock_parent, reason_name, status_name};
use crate::{
    domain::cleanup::{
        CleanupCandidate, CleanupCategory, CleanupEntry, CleanupEntryKind, CleanupMember,
        CleanupOperationItem, CleanupOperationItemPage, CleanupOutcome, CleanupReason,
        CleanupResult, CleanupStatus, CleanupTarget, CleanupTrigger, CleanupWork, entry_id,
    },
    infrastructure::storage::{Pool, Store},
};

pub(super) fn canonical_request(items: &[CleanupTarget]) -> Option<(Vec<&CleanupTarget>, String)> {
    let valid_id = |id: &str| {
        id.len() == 64
            && id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    if items.is_empty()
        || items.iter().any(|item| {
            !valid_id(&item.candidate_id)
                || item.member_id.as_deref().is_some_and(|id| !valid_id(id))
        })
    {
        return None;
    }
    let items: Vec<_> = items.iter().collect::<BTreeSet<_>>().into_iter().collect();
    let mut digest = blake3::Hasher::new();
    for item in &items {
        digest.update(item.candidate_id.as_bytes());
        if let Some(member) = &item.member_id {
            digest.update(&[1]);
            digest.update(member.as_bytes());
        } else {
            digest.update(&[0]);
        }
    }
    Some((items, digest.finalize().to_hex().to_string()))
}

pub(super) struct Selected {
    pub(super) target: CleanupTarget,
    pub(super) path: String,
    covers_members: bool,
}

pub(super) type SelectionRow = (String, Option<String>, String, String, Option<String>);
type WorkRow = (
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

pub(crate) struct RetainedTarget {
    pub(crate) path: String,
    pub(crate) candidate_id: String,
    pub(crate) checkpoint: String,
    pub(crate) stamp: Option<String>,
}

pub(super) fn overlaps_pending_selection(selected: &[Selected], pending: &[String]) -> bool {
    let pending: BTreeSet<&Path> = pending.iter().map(Path::new).collect();
    selected.iter().any(|item| {
        let path = Path::new(&item.path);
        path.ancestors().any(|ancestor| pending.contains(ancestor))
            || pending
                .range(path..)
                .next()
                .is_some_and(|other| other.starts_with(path))
    })
}

pub(super) fn relative_entry(directory: &str, path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\0'))
        && Path::new(path).starts_with(directory)
}

fn verified_target(directory: &str, row: SelectionRow) -> Result<Option<Selected>> {
    let (candidate_id, member_id, path, candidate, member) = row;
    let candidate: CleanupCandidate = serde_json::from_str(&candidate)?;
    if candidate.entry.id != candidate_id || candidate_id != entry_id(&candidate.entry.path) {
        return Ok(None);
    }
    let entry = match member {
        Some(payload) => {
            let entry: CleanupEntry = serde_json::from_str(&payload)?;
            if candidate.entry.kind != CleanupEntryKind::Directory
                || entry.id != member_id.as_deref().unwrap_or_default()
                || !Path::new(&path).starts_with(&candidate.entry.path)
                || path == candidate.entry.path
                || entry
                    .result
                    .as_ref()
                    .is_some_and(|result| result.outcome != CleanupOutcome::Deferred)
            {
                return Ok(None);
            }
            entry
        }
        None => candidate.entry,
    };
    if !relative_entry(directory, &path)
        || !entry.selectable
        || entry.path != path
        || entry.id != entry_id(&path)
        || (entry.kind == CleanupEntryKind::Directory && Path::new(&path) == Path::new(directory))
    {
        return Ok(None);
    }
    let covers_members = entry.kind == CleanupEntryKind::Directory
        && (member_id.is_some()
            || candidate.categories.iter().any(|category| {
                matches!(
                    category,
                    CleanupCategory::OrphanAlbumAttachments | CleanupCategory::TemporaryArtifact
                )
            }));
    Ok(Some(Selected {
        target: CleanupTarget {
            candidate_id,
            member_id,
        },
        path,
        covers_members,
    }))
}

pub(super) fn select_targets(
    directory: &str,
    rows: Vec<SelectionRow>,
) -> Result<Option<Vec<Selected>>> {
    let mut selected = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(target) = verified_target(directory, row)? else {
            return Ok(None);
        };
        selected.push(target);
    }
    selected.sort_unstable_by(|a, b| Path::new(&a.path).cmp(Path::new(&b.path)));
    let mut paths = HashSet::new();
    let mut directories = HashSet::new();
    let mut retained = Vec::with_capacity(selected.len());
    for row in &selected {
        let path = Path::new(&row.path);
        let candidate_id = row.target.candidate_id.as_str();
        if path
            .ancestors()
            .skip(1)
            .any(|ancestor| directories.contains(&(candidate_id, ancestor)))
        {
            continue;
        }
        if !paths.insert(path) {
            return Ok(None);
        }
        if row.covers_members {
            directories.insert((candidate_id, path));
        }
        retained.push(row);
    }
    retained.sort_unstable_by(|a, b| {
        let order = |row: &Selected| Reverse(row.path.bytes().filter(|&byte| byte == b'/').count());
        order(a).cmp(&order(b)).then_with(|| a.path.cmp(&b.path))
    });
    Ok(Some(
        retained
            .into_iter()
            .map(|row| Selected {
                target: row.target.clone(),
                path: row.path.clone(),
                covers_members: row.covers_members,
            })
            .collect(),
    ))
}

macro_rules! verify_selection {
    ($tx:expr, $pool:expr, $job_id:expr, $directory:expr, $items:expr) => {{
        macro_rules! selection_query {
            ($source:literal) => {concat!(
            "WITH requested AS (SELECT value ->> 0 AS candidate_id, value ->> 1 AS member_id FROM ", $source, ")
             SELECT c.id, requested.member_id, COALESCE(m.path, c.path), c.payload, m.payload
             FROM requested
             JOIN cleanup_candidates c ON c.job_id = $1 AND c.id = requested.candidate_id
             LEFT JOIN cleanup_members m ON m.job_id = c.job_id AND m.candidate_id = c.id
                                        AND m.id = requested.member_id
             WHERE COALESCE(c.execution_status, c.status) IN ('pending', 'needs_confirmation')
               AND ((requested.member_id IS NULL AND c.selectable AND c.stamp IS NOT NULL)
                    OR m.stamp IS NOT NULL)"
            )};
        }
        let query = match $pool {
            Pool::Sqlite(_) => selection_query!("json_each($2)"),
            Pool::Postgres(_) => selection_query!("jsonb_array_elements(CAST($2 AS jsonb))"),
        };
        let mut rows = Vec::<targets::SelectionRow>::with_capacity($items.len());
        for page in $items.chunks(256) {
            let requested = page.iter()
                .map(|item| (item.candidate_id.as_str(), item.member_id.as_deref()))
                .collect::<Vec<_>>();
            let mut found = sqlx::query_as(query)
                .bind($job_id)
                .bind(serde_json::to_string(&requested)?)
                .fetch_all($tx)
                .await?;
            if found.len() != page.len() {
                return Ok(None);
            }
            rows.append(&mut found);
        }
        targets::select_targets($directory, rows)?
    }};
}
pub(super) use verify_selection;

macro_rules! insert_selection {
    ($tx:expr, $job_id:expr, $operation_id:expr, $selected:expr) => {{
        let mut first = 1;
        for page in $selected.chunks(super::WRITE_BATCH) {
            let mut insert = sqlx::QueryBuilder::new(
                "INSERT INTO cleanup_targets (job_id, operation_id, ordinal, candidate_id, member_id, path) ",
            );
            insert.push_values((first..).zip(page), |mut row, (ordinal, (target, path))| {
                row.push_bind($job_id)
                    .push_bind($operation_id)
                    .push_bind(ordinal)
                    .push_bind(&target.candidate_id)
                    .push_bind(target.member_id.as_deref())
                    .push_bind(*path);
            });
            insert.build().persistent(false).execute($tx).await?;
            first += i64::try_from(page.len())?;
        }
    }};
}
pub(super) use insert_selection;

macro_rules! overlay_members {
    ($tx:ident, $job_id:expr, $candidate:expr, $path:expr, $payload:expr, $status:expr, $reason:expr, $pool:expr) => {{
        macro_rules! overlay_query {
            ($update:literal) => {concat!(
            "UPDATE cleanup_members SET payload = ", $update, ", execution_status = $5, execution_reason = $6
             WHERE job_id = $1 AND candidate_id = $2
               AND SUBSTR(path, 1, LENGTH($3) + 1) = ($3 || '/')
               AND COALESCE(execution_status, '') NOT IN ('cleaned_automatically', 'cleaned_manually')"
            )};
        }
        let query = match $pool {
            Pool::Sqlite(_) => overlay_query!("json_set(payload, '$.selectable', json('false'), '$.result', json($4))"),
            Pool::Postgres(_) => overlay_query!(
                "CAST(jsonb_set(jsonb_set(CAST(payload AS jsonb), '{selectable}', 'false'::jsonb), '{result}', CAST($4 AS jsonb)) AS TEXT)"
            ),
        };
        sqlx::query(query)
            .bind($job_id)
            .bind($candidate)
            .bind($path)
            .bind($payload)
            .bind($status)
            .bind($reason)
            .execute(&mut *$tx)
            .await?;
    }};
}

fn update_entry(entry: &mut CleanupEntry, result: &CleanupResult) {
    entry.selectable &= result.outcome == CleanupOutcome::Deferred;
    entry.result = Some(result.clone());
}

fn decode_member(payload: &str, stamp: Option<String>) -> Result<CleanupMember> {
    Ok(CleanupMember {
        entry: serde_json::from_str(payload)?,
        stamp,
    })
}

impl Store {
    pub(in crate::infrastructure::storage) fn cleanup_target_stage(operation: &str) -> String {
        format!("cleanup_execute:{operation}")
    }

    pub(crate) async fn cleanup_target_waits(
        &self,
        job: &str,
        operation: &str,
    ) -> Result<HashMap<i64, i64>> {
        self.file_waits(job, &Self::cleanup_target_stage(operation))
            .await?
            .into_iter()
            .map(|(ordinal, wake)| Ok((ordinal.parse()?, wake)))
            .collect()
    }

    pub(crate) async fn cleanup_target_retry_failure(
        &self,
        job: &str,
        operation: &str,
        ordinal: i64,
    ) -> Result<Option<Failure>> {
        self.file_retry_failure(
            job,
            &Self::cleanup_target_stage(operation),
            &ordinal.to_string(),
        )
        .await
    }

    pub(crate) async fn retained_cleanup_targets(
        &self,
        operation: &str,
    ) -> Result<Vec<RetainedTarget>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
                "SELECT t.path, t.candidate_id, t.checkpoint,
                        CASE WHEN t.member_id IS NULL THEN c.stamp ELSE m.stamp END
                 FROM cleanup_targets t
                 LEFT JOIN cleanup_candidates c ON c.job_id = t.job_id AND c.id = t.candidate_id
                 LEFT JOIN cleanup_members m ON m.job_id = t.job_id AND m.candidate_id = t.candidate_id
                                            AND m.id = t.member_id
                 WHERE t.operation_id = $1 AND t.checkpoint IS NOT NULL AND t.result IS NOT NULL",
            )
            .bind(operation)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows
                .into_iter()
                .map(|(path, candidate_id, checkpoint, stamp)| RetainedTarget {
                    path,
                    candidate_id,
                    checkpoint,
                    stamp,
                })
                .collect())
        })
    }

    pub(crate) async fn cleanup_operation_items(
        &self,
        job_id: &str,
        operation_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<CleanupOperationItemPage> {
        ensure!(
            offset >= 0 && limit >= 0,
            "invalid cleanup operation item pagination"
        );
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            let total: Option<i64> = sqlx::query_scalar(
                "SELECT total FROM cleanup_operations WHERE job_id = $1 AND id = $2",
            )
            .bind(job_id)
            .bind(operation_id)
            .fetch_optional(&mut *tx)
            .await?;
            let rows: Vec<(String, Option<String>, String, Option<String>)> = sqlx::query_as(
                "SELECT candidate_id, member_id, path, result FROM cleanup_targets
                 WHERE job_id = $1 AND operation_id = $2 ORDER BY ordinal LIMIT $3 OFFSET $4",
            )
            .bind(job_id)
            .bind(operation_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            let items = rows
                .into_iter()
                .map(|(candidate_id, member_id, path, result)| {
                    Ok(CleanupOperationItem {
                        target: CleanupTarget {
                            candidate_id,
                            member_id,
                        },
                        path,
                        result: result.as_deref().map(serde_json::from_str).transpose()?,
                    })
                })
                .collect::<Result<_>>()?;
            Ok(CleanupOperationItemPage {
                total: total.unwrap_or(0),
                items,
            })
        })
    }

    pub(crate) async fn next_cleanup_target(
        &self,
        operation_id: &str,
        after: Option<i64>,
        checkpoint_only: bool,
    ) -> Result<Option<CleanupWork>> {
        Ok(self
            .next_cleanup_targets(operation_id, after, checkpoint_only, 1)
            .await?
            .pop())
    }

    pub(crate) async fn next_cleanup_targets(
        &self,
        operation_id: &str,
        after: Option<i64>,
        checkpoint_only: bool,
        limit: i64,
    ) -> Result<Vec<CleanupWork>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            let targets: Vec<WorkRow> = sqlx::query_as(
                "SELECT t.ordinal, t.job_id, t.candidate_id, t.member_id, t.checkpoint, c.payload,
                        c.stamp, m.payload, m.stamp
                 FROM cleanup_targets t JOIN cleanup_operations o ON o.id = t.operation_id
                 JOIN jobs j ON j.id = t.job_id
                 JOIN cleanup_candidates c ON c.job_id = t.job_id AND c.id = t.candidate_id
                 LEFT JOIN cleanup_members m ON m.job_id = t.job_id AND m.candidate_id = t.candidate_id
                                            AND m.id = t.member_id
                 WHERE t.operation_id = $1 AND t.result IS NULL AND o.status = 'running'
                   AND (CAST($2 AS BIGINT) IS NULL OR t.ordinal > $2)
                   AND (t.checkpoint IS NOT NULL OR (NOT $3 AND NOT o.cancel_requested
                        AND (o.position IS NOT NULL OR j.cancel_requested = 0)
                        AND (j.kind <> 'library_delete' OR j.status = 'running')))
                 ORDER BY t.ordinal LIMIT $4",
            )
            .bind(operation_id)
            .bind(after)
            .bind(checkpoint_only)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await?;
            let mut work = Vec::with_capacity(targets.len());
            for (
                ordinal,
                job_id,
                candidate_id,
                member_id,
                checkpoint,
                candidate,
                stamp,
                member,
                member_stamp,
            ) in targets
            {
                let candidate: CleanupCandidate = serde_json::from_str(&candidate)?;
                let entry = match member {
                    Some(payload) => decode_member(&payload, member_stamp)?,
                    None => CleanupMember {
                        entry: candidate.entry.clone(),
                        stamp,
                    },
                };
                let mut members = Vec::new();
                if candidate.member_count != 0 {
                    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                        "SELECT payload, stamp FROM cleanup_members
                     WHERE job_id = $1 AND candidate_id = $2
                     ORDER BY LENGTH(path) - LENGTH(REPLACE(path, '/', '')) DESC, path, id",
                    )
                    .bind(&job_id)
                    .bind(&candidate_id)
                    .fetch_all(&mut *tx)
                    .await?;
                    members = rows
                        .into_iter()
                        .map(|(payload, stamp)| decode_member(&payload, stamp))
                        .collect::<Result<_>>()?;
                }
                work.push(CleanupWork {
                    ordinal,
                    target: CleanupTarget {
                        candidate_id,
                        member_id,
                    },
                    entry,
                    candidate,
                    members,
                    checkpoint,
                });
            }
            tx.commit().await?;
            Ok(work)
        })
    }

    pub(crate) async fn cleanup_review_checkpoints(
        &self,
        job_id: &str,
        operation_id: &str,
    ) -> Result<Vec<(String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as(
                "SELECT t.path, t.checkpoint FROM cleanup_targets t JOIN cleanup_operations o ON o.id = t.operation_id
                 WHERE o.job_id = $1 AND o.id = $2 AND o.position IS NOT NULL AND o.status = 'interrupted'
                   AND t.checkpoint IS NOT NULL ORDER BY t.ordinal",
            )
            .bind(job_id)
            .bind(operation_id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows)
        })
    }

    #[cfg(test)]
    pub(crate) async fn pending_cleanup_checkpoints(
        &self,
        root: &str,
        except_open_operation: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        Ok(self
            .cleanup_checkpoints(root, except_open_operation)
            .await?
            .into_iter()
            .map(|(owner, _, checkpoint)| (owner, checkpoint))
            .collect())
    }

    pub(crate) async fn cleanup_checkpoints(
        &self,
        root: &str,
        except_open_operation: Option<&str>,
    ) -> Result<Vec<(String, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as(
                "SELECT t.operation_id, t.path, t.checkpoint FROM cleanup_targets t JOIN jobs j ON j.id = t.job_id
                 WHERE j.root_key = $1 AND t.checkpoint IS NOT NULL
                   AND (CAST($2 AS TEXT) IS NULL OR t.operation_id <> $2 OR t.result IS NOT NULL)
                 ORDER BY t.operation_id, t.ordinal",
            )
            .bind(root)
            .bind(except_open_operation)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows)
        })
    }

    pub(crate) async fn interrupted_automatic_cleanup_checkpoints(
        &self,
        root: &str,
    ) -> Result<Vec<(String, i64, String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as(
                "SELECT t.operation_id, t.ordinal, t.path, t.checkpoint FROM cleanup_targets t
                 JOIN cleanup_operations o ON o.id = t.operation_id JOIN jobs j ON j.id = o.job_id
                 WHERE j.root_key = $1 AND j.kind = 'scan' AND j.cleanup_scan IS NOT NULL
                   AND j.status = 'interrupted' AND o.position IS NULL AND o.status = 'interrupted'
                   AND t.checkpoint IS NOT NULL AND t.result IS NOT NULL
                 ORDER BY t.operation_id, t.ordinal",
            )
            .bind(root)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(rows)
        })
    }

    pub(crate) async fn clear_interrupted_automatic_cleanup_checkpoint(
        &self,
        operation: &str,
        ordinal: i64,
        payload: &str,
    ) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            let Some(job) = lock_parent!(tx, operation) else {
                return Ok(());
            };
            let cleared = sqlx::query(
                "UPDATE cleanup_targets SET checkpoint = NULL
                 WHERE operation_id = $1 AND ordinal = $2 AND checkpoint = $3 AND result IS NOT NULL
                   AND EXISTS (SELECT 1 FROM cleanup_operations o JOIN jobs j ON j.id = o.job_id
                       WHERE o.id = $1 AND o.position IS NULL AND o.status = 'interrupted'
                         AND j.kind = 'scan' AND j.cleanup_scan IS NOT NULL AND j.status = 'interrupted')",
            )
            .bind(operation)
            .bind(ordinal)
            .bind(payload)
            .execute(&mut *tx)
            .await?;
            if cleared.rows_affected() != 0 {
                sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                    .bind(job)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn cleanup_target_checkpoint(
        &self,
        operation: &str,
        ordinal: i64,
    ) -> Result<Option<String>> {
        begin_write!(&self.pool, pool, tx, {
            // The writer takes this lock before changing the checkpoint. A
            // missing row can be trusted once its transaction has resolved.
            let _parent = lock_parent!(tx, operation);
            let saved = sqlx::query_scalar(
                "SELECT checkpoint FROM cleanup_targets
                 WHERE operation_id = $1 AND ordinal = $2 AND checkpoint IS NOT NULL",
            )
            .bind(operation)
            .bind(ordinal)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(saved)
        })
    }

    pub(crate) async fn checkpoint_cleanup_target(
        &self,
        operation_id: &str,
        ordinal: i64,
        checkpoint: &str,
    ) -> Result<()> {
        self.checkpoint_cleanup_targets(operation_id, &[(ordinal, checkpoint)])
            .await
    }

    pub(crate) async fn checkpoint_cleanup_targets(
        &self,
        operation_id: &str,
        checkpoints: &[(i64, &str)],
    ) -> Result<()> {
        if checkpoints.is_empty() {
            return Ok(());
        }
        begin_write!(&self.pool, pool, tx, {
            let parent = lock_parent!(tx, operation_id);
            ensure!(
                parent.is_some(),
                "cleanup operation {operation_id} does not exist"
            );
            for &(ordinal, checkpoint) in checkpoints {
                ensure!(!checkpoint.is_empty(), "empty cleanup checkpoint");
                let saved = sqlx::query(
                "UPDATE cleanup_targets SET checkpoint = $3 WHERE operation_id = $1 AND ordinal = $2
                   AND result IS NULL AND EXISTS (
                       SELECT 1 FROM cleanup_operations o JOIN jobs j ON j.id = o.job_id
                       WHERE o.id = $1 AND o.status = 'running'
                         AND (cleanup_targets.checkpoint IS NOT NULL OR
                             (NOT o.cancel_requested
                              AND (o.position IS NOT NULL OR (j.status = 'running' AND j.cancel_requested = 0)))))",
            )
            .bind(operation_id)
            .bind(ordinal)
            .bind(checkpoint)
            .execute(&mut *tx)
            .await?;
                ensure!(
                    saved.rows_affected() == 1,
                    "cleanup target {operation_id}/{ordinal} cannot start a checkpoint"
                );
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn record_cleanup_result(
        &self,
        job_id: &str,
        operation_id: &str,
        ordinal: i64,
        result: &CleanupResult,
        retain_checkpoint: bool,
    ) -> Result<()> {
        self.record_cleanup_results(
            job_id,
            operation_id,
            &[(ordinal, result, retain_checkpoint)],
        )
        .await
    }

    pub(crate) async fn record_cleanup_results(
        &self,
        job_id: &str,
        operation_id: &str,
        results: &[(i64, &CleanupResult, bool)],
    ) -> Result<()> {
        if results.is_empty() {
            return Ok(());
        }
        begin_write!(&self.pool, pool, tx, {
            let parent: Option<(String, String, String)> =
                lock_parent!(tx, operation_id, "id, kind, status");
            let Some((_, kind, status)) = parent.filter(|(id, _, _)| id == job_id) else {
                anyhow::bail!("cleanup operation {operation_id} does not belong to job {job_id}");
            };
            let library_delete = kind == "library_delete";
            let trigger = if job_id == operation_id && !library_delete {
                CleanupTrigger::Automatic
            } else {
                CleanupTrigger::Manual
            };
            let mut applied_results = false;
            for &(ordinal, result, retain_checkpoint) in results {
                ensure!(
                    result.operation_id == operation_id,
                    "cleanup result references a different operation"
                );
                ensure!(
                    result.freed_bytes.is_none_or(|bytes| bytes >= 0),
                    "negative freed cleanup bytes"
                );
                ensure!(
                    !retain_checkpoint
                        || result.outcome == CleanupOutcome::Failed
                            && result.reason == Some(CleanupReason::Interrupted),
                    "only an unresolved cleanup failure may retain its checkpoint"
                );
                let result_json = serde_json::to_string(result)?;
                ensure!(
                    result.trigger == trigger,
                    "cleanup result references a different trigger"
                );
                let target: Option<(String, Option<String>, String)> = sqlx::query_as(
                    "UPDATE cleanup_targets SET result = $4, checkpoint = CASE WHEN $5 THEN checkpoint ELSE NULL END
                     WHERE job_id = $1 AND operation_id = $2 AND ordinal = $3 AND result IS NULL
                       AND $6
                       AND EXISTS (SELECT 1 FROM cleanup_operations WHERE id = $2 AND status = 'running')
                     RETURNING candidate_id, member_id, path",
                )
                .bind(job_id)
                .bind(operation_id)
                .bind(ordinal)
                .bind(&result_json)
                .bind(retain_checkpoint)
                .bind(!library_delete || status == "running")
                .fetch_optional(&mut *tx)
                .await?;
                let Some((candidate, member, path)) = target else {
                    let recorded: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM cleanup_targets WHERE operation_id = $1 AND ordinal = $2
                                        AND result IS NOT NULL)",
                    )
                    .bind(operation_id)
                    .bind(ordinal)
                    .fetch_one(&mut *tx)
                    .await?;
                    ensure!(
                        recorded,
                        "cleanup target {operation_id}/{ordinal} is not running"
                    );
                    continue;
                };
                applied_results = true;

                sqlx::query(
                    "DELETE FROM task_file_work WHERE job_id = $1 AND stage = $2 AND path = $3",
                )
                .bind(job_id)
                .bind(Self::cleanup_target_stage(operation_id))
                .bind(ordinal.to_string())
                .execute(&mut *tx)
                .await?;

                let cleaned = result.outcome == CleanupOutcome::Cleaned;
                let status = match result.outcome {
                    CleanupOutcome::Cleaned if result.trigger == CleanupTrigger::Automatic => {
                        CleanupStatus::CleanedAutomatically
                    }
                    CleanupOutcome::Cleaned => CleanupStatus::CleanedManually,
                    CleanupOutcome::Deferred => CleanupStatus::Pending,
                    CleanupOutcome::Invalidated => CleanupStatus::Invalidated,
                    CleanupOutcome::Failed => CleanupStatus::Failed,
                };
                let execution_status = status_name(&status);
                let reason = result.reason.map(reason_name);
                let directory = if let Some(member) = &member {
                    let payload: String = sqlx::query_scalar(
                        "SELECT payload FROM cleanup_members WHERE job_id = $1 AND candidate_id = $2 AND id = $3",
                    )
                    .bind(job_id)
                    .bind(&candidate)
                    .bind(member)
                    .fetch_one(&mut *tx)
                    .await?;
                    let mut entry: CleanupEntry = serde_json::from_str(&payload)?;
                    update_entry(&mut entry, result);
                    sqlx::query(
                        "UPDATE cleanup_members SET payload = $4, execution_status = $5, execution_reason = $6
                         WHERE job_id = $1 AND candidate_id = $2 AND id = $3",
                    )
                    .bind(job_id)
                    .bind(&candidate)
                    .bind(member)
                    .bind(serde_json::to_string(&entry)?)
                    .bind(execution_status)
                    .bind(reason)
                    .execute(&mut *tx)
                    .await?;
                    entry.kind == CleanupEntryKind::Directory
                } else {
                    let payload: String = sqlx::query_scalar(
                        "SELECT payload FROM cleanup_candidates WHERE job_id = $1 AND id = $2",
                    )
                    .bind(job_id)
                    .bind(&candidate)
                    .fetch_one(&mut *tx)
                    .await?;
                    let mut entry: CleanupCandidate = serde_json::from_str(&payload)?;
                    let applied = result.outcome != CleanupOutcome::Deferred;
                    if applied {
                        entry.status = status;
                    }
                    update_entry(&mut entry.entry, result);
                    sqlx::query(
                        "UPDATE cleanup_candidates SET payload = $3, execution_status = $4,
                            execution_reason = $5, selectable = $6
                         WHERE job_id = $1 AND id = $2",
                    )
                    .bind(job_id)
                    .bind(&candidate)
                    .bind(serde_json::to_string(&entry)?)
                    .bind(applied.then_some(execution_status))
                    .bind(reason)
                    .bind(entry.entry.selectable)
                    .execute(&mut *tx)
                    .await?;
                    entry.entry.kind == CleanupEntryKind::Directory
                };
                // T07 directory targets report their recursive effects through the
                // parent. Library deletion records each confirmed member separately.
                if cleaned && directory && !library_delete {
                    let mut covered = result.clone();
                    covered.freed_bytes = None;
                    let covered = serde_json::to_string(&covered)?;
                    overlay_members!(
                        tx,
                        job_id,
                        &candidate,
                        &path,
                        &covered,
                        execution_status,
                        reason,
                        &self.pool
                    );
                }

                sqlx::query(
                    "UPDATE cleanup_operations SET processed = processed + 1, cleaned = cleaned + $2, failed = failed + $3,
                        invalidated = invalidated + $4, deferred = deferred + $5, freed_bytes = freed_bytes + $6,
                        unknown_freed_bytes = unknown_freed_bytes + $7, error = COALESCE(error, $8)
                     WHERE id = $1",
                )
                .bind(operation_id)
                .bind(i64::from(cleaned))
                .bind(i64::from(result.outcome == CleanupOutcome::Failed))
                .bind(i64::from(result.outcome == CleanupOutcome::Invalidated))
                .bind(i64::from(result.outcome == CleanupOutcome::Deferred))
                .bind(result.freed_bytes.unwrap_or(0))
                .bind(i64::from(cleaned && result.freed_bytes.is_none()))
                .bind(retain_checkpoint.then(|| result.detail.as_deref().filter(|detail| !detail.is_empty())
                                                    .unwrap_or("unresolved cleanup checkpoint")))
                .execute(&mut *tx)
                .await?;
            }
            if applied_results {
                sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                    .bind(job_id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }
}
