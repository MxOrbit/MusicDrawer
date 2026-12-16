use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, ensure};

use super::targets;
use crate::{
    domain::{
        admission::{Scope, normalized_path},
        cleanup::{CleanupRecord, CleanupTarget},
        jobs::{Job, JobKind, JobStatus},
    },
    infrastructure::storage::{Pool, Store},
};

impl Store {
    pub(crate) async fn library_delete_confirmation(
        &self,
        root: &str,
        job_id: &str,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let fingerprint = sqlx::query_scalar(
                "SELECT c.fingerprint FROM library_delete_confirmations c JOIN jobs j ON j.id = c.job_id
                 WHERE j.root_key = $1 AND j.id = $2 AND j.kind = 'library_delete'",
            )
            .bind(root)
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(fingerprint)
        })
    }

    pub(crate) async fn enqueue_library_delete(
        &self,
        job: &Job,
        root: &str,
        fingerprint: &str,
        records: &[CleanupRecord],
        targets: &[CleanupTarget],
        reservation_paths: &[String],
    ) -> Result<bool> {
        let id = job.id.as_str();
        begin_write!(&self.pool, pool, tx, {
            lock_queue!(&mut *tx);
            let existing: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT j.root_key, c.fingerprint FROM jobs j
                 LEFT JOIN library_delete_confirmations c ON c.job_id = j.id AND j.kind = 'library_delete'
                 WHERE j.id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((existing_root, existing_fingerprint)) = existing {
                tx.rollback().await?;
                return Ok(existing_root.as_deref() == Some(root)
                    && existing_fingerprint.as_deref() == Some(fingerprint));
            }
            ensure!(
                job.kind == JobKind::LibraryDelete && job.status == JobStatus::Queued,
                "expected a queued library deletion job"
            );
            let selected = deletion_targets(records, targets, reservation_paths)?;
            let total = i64::try_from(selected.len())?;
            let reservation = serde_json::to_string(reservation_paths)?;
            let scope = Scope::library_delete(reservation_paths);

            insert_job_unchecked_barrier!(&mut *tx, job, Some(root));
            sqlx::query(
                "INSERT INTO library_delete_confirmations (job_id, fingerprint, reservation_paths)
                 VALUES ($1, $2, $3)",
            )
            .bind(id)
            .bind(fingerprint)
            .bind(reservation)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO cleanup_operations (id, job_id, status, created_at, total)
                 VALUES ($1, $1, 'running', $2, $3)",
            )
            .bind(id)
            .bind(job.created_at)
            .bind(total)
            .execute(&mut *tx)
            .await?;
            write_cleanup_records!(&mut *tx, id, records, false);
            targets::insert_selection!(&mut *tx, id, id, selected);
            close_merge_barriers!(&mut *tx, root, &scope);
            tx.commit().await?;
            Ok(true)
        })
    }
}

fn deletion_targets<'a>(
    records: &'a [CleanupRecord],
    targets: &'a [CleanupTarget],
    reservation_paths: &[String],
) -> Result<Vec<(&'a CleanupTarget, &'a str)>> {
    ensure!(!targets.is_empty(), "empty library deletion");
    ensure!(
        reservation_paths
            .iter()
            .all(|path| path.is_empty() || targets::relative_entry("", path)),
        "invalid library deletion reservation path"
    );
    let reserved: BTreeSet<_> = reservation_paths
        .iter()
        .map(|path| normalized_path(path))
        .collect();
    let mut entries = HashMap::new();
    for record in records {
        let entry = &record.candidate.entry;
        entries.insert((entry.id.as_str(), None), (entry, record.stamp.as_deref()));
        for member in &record.members {
            entries.insert(
                (entry.id.as_str(), Some(member.entry.id.as_str())),
                (&member.entry, member.stamp.as_deref()),
            );
        }
    }
    targets
        .iter()
        .map(|target| {
            let (entry, stamp) = entries
                .get(&(target.candidate_id.as_str(), target.member_id.as_deref()))
                .context("library deletion target has no cleanup entry")?;
            let path = entry.path.as_str();
            ensure!(
                entry.selectable && stamp.is_some() && targets::relative_entry("", path),
                "invalid library deletion cleanup entry {path:?}"
            );
            ensure!(
                normalized_path(path)
                    .ancestors()
                    .any(|path| reserved.contains(path)),
                "library deletion target {path:?} has no reservation"
            );
            Ok((target, path))
        })
        .collect()
}
