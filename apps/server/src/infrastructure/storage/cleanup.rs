macro_rules! write_cleanup_records {
    ($conn:expr, $job_id:expr, $records:expr, $replace:expr) => {{
        use $crate::infrastructure::storage::cleanup::{WRITE_BATCH, category_bit, status_name};
        let job_id = $job_id;
        let records = $records;
        for batch in records.chunks(WRITE_BATCH) {
            let payloads = batch
                .iter()
                .map(|record| {
                    let mut candidate = record.candidate.clone();
                    candidate.member_count = i64::try_from(record.members.len())?;
                    Ok(serde_json::to_string(&candidate)?)
                })
                .collect::<Result<Vec<_>>>()?;
            let mut upsert = sqlx::QueryBuilder::new(
                "INSERT INTO cleanup_candidates
                    (job_id, id, path, search_path, categories, status, selectable, bytes, payload, stamp) ",
            );
            upsert.push_values(batch.iter().zip(&payloads), |mut row, (record, payload)| {
                let candidate = &record.candidate;
                let entry = &candidate.entry;
                let categories = candidate
                    .categories
                    .iter()
                    .fold(0, |mask, category| mask | category_bit(category));
                row.push_bind(job_id)
                    .push_bind(&entry.id)
                    .push_bind(&entry.path)
                    .push_bind(entry.path.to_lowercase())
                    .push_bind(categories)
                    .push_bind(status_name(&candidate.status))
                    .push_bind(entry.selectable)
                    .push_bind(entry.bytes)
                    .push_bind(payload)
                    .push_bind(record.stamp.as_deref());
            });
            if $replace {
                upsert.push(
                    " ON CONFLICT (job_id, id) DO UPDATE SET
                        path = excluded.path, search_path = excluded.search_path,
                        categories = excluded.categories, status = excluded.status, selectable = excluded.selectable,
                        bytes = excluded.bytes, payload = excluded.payload, stamp = excluded.stamp",
                );
            }
            upsert.build().persistent(false).execute($conn).await?;
            if $replace {
                let mut clear = sqlx::QueryBuilder::new("DELETE FROM cleanup_members WHERE job_id = ");
                clear.push_bind(job_id).push(" AND candidate_id IN (");
                let mut ids = clear.separated(", ");
                for record in batch {
                    ids.push_bind(&record.candidate.entry.id);
                }
                ids.push_unseparated(")");
                clear.build().persistent(false).execute($conn).await?;
            }
        }

        for record in records {
            for batch in record.members.chunks(WRITE_BATCH) {
                let payloads = batch
                    .iter()
                    .map(|member| serde_json::to_string(&member.entry))
                    .collect::<serde_json::Result<Vec<_>>>()?;
                let mut insert = sqlx::QueryBuilder::new(
                    "INSERT INTO cleanup_members (job_id, candidate_id, id, path, payload, stamp)
                    ",
                );
                insert.push_values(
                    batch.iter().zip(&payloads),
                    |mut row, (member, payload)| {
                        row.push_bind(job_id)
                            .push_bind(&record.candidate.entry.id)
                            .push_bind(&member.entry.id)
                            .push_bind(&member.entry.path)
                            .push_bind(payload)
                            .push_bind(member.stamp.as_deref());
                    },
                );
                insert.build().persistent(false).execute($conn).await?;
            }
        }
    }};
}

// Workers normally finish the operation before the job. An idle cancellation
// or a fatal worker exit also closes the primary operation when it can be closed safely.
macro_rules! finish_stopped_primary_cleanup {
    ($conn:expr, $id:expr, $status:expr, $now:expr, $error:expr) => {{
        sqlx::query(
            "UPDATE cleanup_operations SET
                status = CASE WHEN error IS NOT NULL OR $2 = 'interrupted' THEN 'interrupted' ELSE $2 END,
                cancel_requested = cancel_requested OR $2 = 'cancelled', finished_at = $3,
                error = COALESCE(error, $4)
             WHERE id = $1 AND position IS NULL AND status = 'running'
               AND EXISTS (SELECT 1 FROM jobs WHERE id = $1
                           AND (kind = 'library_delete' OR (kind = 'scan' AND cleanup_scan IS NOT NULL)))
               AND NOT EXISTS (SELECT 1 FROM cleanup_targets WHERE operation_id = $1
                               AND checkpoint IS NOT NULL AND result IS NULL)",
        )
        .bind($id)
        .bind($status)
        .bind($now)
        .bind($error)
        .execute($conn)
        .await?;
    }};
}
pub(super) use finish_stopped_primary_cleanup;

mod library_delete;

mod operations;
mod targets;

use anyhow::{Result, ensure};
use sqlx::{QueryBuilder, Row};

use super::{Pool, Store};
use crate::domain::cleanup::{
    CleanupCandidate, CleanupCategory, CleanupEntry, CleanupFilter, CleanupMember,
    CleanupMemberPage, CleanupPage, CleanupReason, CleanupRecord, CleanupStatus, CleanupSummary,
    entry_id,
};

// Ten parameters per candidate, below SQLite's 999-parameter limit.
const WRITE_BATCH: usize = 96;

// These bit positions are persisted in the cleanup candidate rows.
fn category_bit(category: &CleanupCategory) -> i64 {
    match category {
        CleanupCategory::EmptyDirectory => 1 << 0,
        CleanupCategory::InvalidSymlink => 1 << 1,
        CleanupCategory::TemporaryArtifact => 1 << 2,
        CleanupCategory::OrphanLyrics => 1 << 3,
        CleanupCategory::OrphanAlbumAttachments => 1 << 4,
        CleanupCategory::SystemClutter => 1 << 5,
        CleanupCategory::EmptySidecarLyrics => 1 << 6,
        CleanupCategory::EmptyEmbeddedLyrics => 1 << 7,
    }
}

fn status_name(status: &CleanupStatus) -> &'static str {
    match status {
        CleanupStatus::Pending => "pending",
        CleanupStatus::NeedsConfirmation => "needs_confirmation",
        CleanupStatus::ScanIssue => "scan_issue",
        CleanupStatus::CleanedAutomatically => "cleaned_automatically",
        CleanupStatus::CleanedManually => "cleaned_manually",
        CleanupStatus::Invalidated => "invalidated",
        CleanupStatus::Failed => "failed",
    }
}

fn reason_name(reason: CleanupReason) -> &'static str {
    match reason {
        CleanupReason::GracePeriod => "grace_period",
        CleanupReason::Missing => "missing",
        CleanupReason::Changed => "changed",
        CleanupReason::Associated => "associated",
        CleanupReason::LinkRestored => "link_restored",
        CleanupReason::LinkUnverifiable => "link_unverifiable",
        CleanupReason::LinkParentMissing => "link_parent_missing",
        CleanupReason::NewContents => "new_contents",
        CleanupReason::Protected => "protected",
        CleanupReason::DependencyBlocked => "dependency_blocked",
        CleanupReason::Busy => "busy",
        CleanupReason::Io => "io",
        CleanupReason::Interrupted => "interrupted",
    }
}

fn search_pattern(search: &str) -> String {
    let mut pattern = String::from("%");
    for ch in search.to_lowercase().chars() {
        if matches!(ch, '%' | '_' | '!') {
            pattern.push('!');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

macro_rules! candidate_scope_filter {
    () => {
        "(CAST($2 AS TEXT) IS NULL OR search_path LIKE $2 ESCAPE '!')
         AND (CAST($3 AS BIGINT) IS NULL OR (categories & $3) <> 0)"
    };
}

macro_rules! result_filter {
    ($status:literal, $reason:literal, $status_param:literal, $reason_param:literal) => {
        concat!(
            "(CAST(",
            $status_param,
            " AS TEXT) IS NULL OR ",
            $status,
            " = ",
            $status_param,
            ")",
            " AND (CAST(",
            $reason_param,
            " AS TEXT) IS NULL OR ",
            $reason,
            " = ",
            $reason_param,
            ")",
        )
    };
}

macro_rules! candidate_result_filter {
    () => {
        result_filter!(
            "COALESCE(execution_status, status)",
            "execution_reason",
            "$4",
            "$5"
        )
    };
}

macro_rules! candidate_filter {
    () => {
        concat!(
            candidate_scope_filter!(),
            " AND ((", candidate_result_filter!(), ") OR EXISTS (
                SELECT 1 FROM cleanup_members m
                WHERE m.job_id = cleanup_candidates.job_id AND m.candidate_id = cleanup_candidates.id
                  AND m.execution_status IS NOT NULL AND ",
                result_filter!("m.execution_status", "m.execution_reason", "$4", "$5"),
            "))",
        )
    };
}

macro_rules! member_filter {
    () => {
        result_filter!("m.execution_status", "m.execution_reason", "$3", "$4")
    };
}

impl Store {
    /// Read dependency paths, frozen stamps and whether removal was deferred by grace.
    pub(crate) async fn cleanup_dependency_receipts(
        &self,
        job_id: &str,
        paths: &[String],
    ) -> Result<Vec<(String, String, bool)>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            let mut receipts = Vec::new();
            for page in paths.chunks(256) {
                let mut query = QueryBuilder::new("WITH requested(id) AS (");
                query.push_values(page, |mut row, path| {
                    row.push_bind(entry_id(path));
                });
                query.push(
                    "), owner AS (SELECT id, kind FROM jobs WHERE id = ",
                ).push_bind(job_id).push(
                    ") SELECT c.path, c.stamp, COALESCE(c.execution_reason = 'grace_period', FALSE)
                       FROM owner j JOIN cleanup_candidates c ON c.job_id = j.id
                        WHERE c.id IN (SELECT id FROM requested) AND c.stamp IS NOT NULL
                          AND (c.execution_status IN ('cleaned_automatically', 'cleaned_manually')
                            OR c.execution_reason = 'grace_period')
                       UNION ALL
                       SELECT m.path, m.stamp, FALSE FROM owner j JOIN cleanup_members m ON m.job_id = j.id
                        WHERE j.kind = 'library_delete' AND m.id IN (SELECT id FROM requested)
                          AND m.execution_status = 'cleaned_manually' AND m.stamp IS NOT NULL",
                );
                receipts.extend(
                    query
                        .build_query_as::<(String, String, bool)>()
                        .persistent(false)
                        .fetch_all(&mut *tx)
                        .await?,
                );
            }
            tx.commit().await?;
            receipts.sort_unstable();
            receipts.dedup();
            Ok(receipts)
        })
    }

    pub(crate) async fn clear_cleanup_records(&self, job_id: &str) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            let running = sqlx::query(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND kind = 'scan' AND cleanup_scan IS NOT NULL
                   AND status = 'running' AND cancel_requested = 0
                   AND NOT EXISTS (SELECT 1 FROM cleanup_operations o WHERE o.job_id = jobs.id)",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            if running.rows_affected() != 0 {
                let removed = sqlx::query("DELETE FROM cleanup_candidates WHERE job_id = $1")
                    .bind(job_id)
                    .execute(&mut *tx)
                    .await?;
                if removed.rows_affected() != 0 {
                    sqlx::query("UPDATE jobs SET revision = revision + 1 WHERE id = $1")
                        .bind(job_id)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn save_cleanup_records(
        &self,
        job_id: &str,
        records: &[CleanupRecord],
    ) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        begin_write!(&self.pool, pool, tx, {
            // Lock the parent before changing children to serialize competing
            // batches and keep the revision in the same commit as the records.
            let updated = sqlx::query(
                "UPDATE jobs SET revision = revision + 1
                 WHERE id = $1 AND kind = 'scan' AND cleanup_scan IS NOT NULL AND status = 'running'
                   AND NOT EXISTS (SELECT 1 FROM cleanup_operations o WHERE o.job_id = jobs.id)",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            ensure!(
                updated.rows_affected() == 1,
                "cleanup scan {job_id} is unavailable for snapshot writes"
            );

            write_cleanup_records!(&mut *tx, job_id, records, true);
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn cleanup_candidates(
        &self,
        job_id: &str,
        filter: &CleanupFilter,
        offset: i64,
        limit: i64,
    ) -> Result<CleanupPage> {
        ensure!(offset >= 0 && limit >= 0, "invalid cleanup pagination");
        let search = filter.search.as_deref().map(search_pattern);
        let category = filter.category.as_ref().map(category_bit);
        let status = filter.status.as_ref().map(status_name);
        let reason = filter.reason.map(reason_name);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            // Only candidate rows contribute to the summary. Grouped candidates
            // carry their measured size on the parent entry.
            let counts = sqlx::query(concat!(
                "SELECT COUNT(*) FILTER (WHERE ", candidate_filter!(), ") AS total,
                        COUNT(*) FILTER (WHERE COALESCE(execution_status, status) = 'pending') AS pending,
                        COUNT(*) FILTER (WHERE COALESCE(execution_status, status) = 'needs_confirmation') AS needs_confirmation,
                        COUNT(*) FILTER (WHERE status = 'scan_issue') AS scan_issues,
                        COUNT(*) FILTER (WHERE status <> 'scan_issue') AS found,
                        CAST(COALESCE(SUM(bytes) FILTER (WHERE status <> 'scan_issue'), 0) AS BIGINT) AS bytes,
                        COUNT(*) FILTER (WHERE status <> 'scan_issue' AND bytes IS NULL) AS unknown_bytes
                 FROM cleanup_candidates WHERE job_id = $1",
            ))
            .bind(job_id)
            .bind(search.as_deref())
            .bind(category)
            .bind(status)
            .bind(reason)
            .fetch_one(&mut *tx)
            .await?;
            let payloads: Vec<String> = sqlx::query_scalar(concat!(
                "SELECT payload FROM cleanup_candidates WHERE job_id = $1 AND ",
                candidate_filter!(),
                " ORDER BY path, id LIMIT $6 OFFSET $7",
            ))
            .bind(job_id)
            .bind(search.as_deref())
            .bind(category)
            .bind(status)
            .bind(reason)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            let effects = sqlx::query(
                "SELECT CAST(COALESCE(SUM(cleaned) FILTER (WHERE position IS NULL), 0) AS BIGINT) AS automatic,
                        CAST(COALESCE(SUM(cleaned) FILTER (WHERE position IS NOT NULL), 0) AS BIGINT) AS manual,
                        CAST(COALESCE(SUM(invalidated), 0) AS BIGINT) AS invalidated,
                        CAST(COALESCE(SUM(failed), 0) AS BIGINT) AS failed,
                        CAST(COALESCE(SUM(freed_bytes), 0) AS BIGINT) AS freed_bytes,
                        CAST(COALESCE(SUM(unknown_freed_bytes), 0) AS BIGINT) AS unknown_freed_bytes
                 FROM cleanup_operations WHERE job_id = $1",
            )
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;
            let automatic = sqlx::query_as(operations::AUTOMATIC_OPERATION)
                .bind(job_id)
                .fetch_optional(&mut *tx)
                .await?
                .map(operations::decode_operation)
                .transpose()?;
            tx.commit().await?;
            Ok(CleanupPage {
                items: payloads
                    .iter()
                    .map(|payload| serde_json::from_str(payload))
                    .collect::<serde_json::Result<_>>()?,
                total: counts.try_get("total")?,
                summary: CleanupSummary {
                    pending: counts.try_get("pending")?,
                    needs_confirmation: counts.try_get("needs_confirmation")?,
                    scan_issues: counts.try_get("scan_issues")?,
                    bytes: counts.try_get("bytes")?,
                    unknown_bytes: counts.try_get("unknown_bytes")?,
                    found: counts.try_get("found")?,
                    cleaned_automatically: effects.try_get("automatic")?,
                    cleaned_manually: effects.try_get("manual")?,
                    invalidated: effects.try_get("invalidated")?,
                    failed: effects.try_get("failed")?,
                    freed_bytes: effects.try_get("freed_bytes")?,
                    unknown_freed_bytes: effects.try_get("unknown_freed_bytes")?,
                    automatic,
                },
            })
        })
    }

    pub(crate) async fn cleanup_selection(
        &self,
        job_id: &str,
        filter: &CleanupFilter,
    ) -> Result<Vec<String>> {
        let status = match filter.status.as_ref() {
            Some(CleanupStatus::NeedsConfirmation) => "needs_confirmation",
            None | Some(CleanupStatus::Pending) => "pending",
            _ => return Ok(Vec::new()),
        };
        let search = filter.search.as_deref().map(search_pattern);
        let category = filter.category.as_ref().map(category_bit);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            // A matching member can reveal its group in the list. Confirming
            // that group still requires the parent itself to match the filter.
            let ids = sqlx::query_scalar(concat!(
                "SELECT id FROM cleanup_candidates WHERE job_id = $1 AND ",
                candidate_scope_filter!(),
                " AND ",
                candidate_result_filter!(),
                " AND selectable ORDER BY path, id",
            ))
            .bind(job_id)
            .bind(search.as_deref())
            .bind(category)
            .bind(status)
            .bind(filter.reason.map(reason_name))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(ids)
        })
    }

    pub(crate) async fn cleanup_members(
        &self,
        job_id: &str,
        candidate_id: &str,
        offset: i64,
        limit: i64,
        filter: &CleanupFilter,
    ) -> Result<CleanupMemberPage> {
        ensure!(offset >= 0 && limit >= 0, "invalid cleanup pagination");
        let status = filter.status.as_ref().map(status_name);
        let reason = filter.reason.map(reason_name);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            let total = sqlx::query_scalar(concat!(
                "SELECT COUNT(*) FROM cleanup_members m WHERE m.job_id = $1 AND m.candidate_id = $2 AND ",
                member_filter!(),
            ))
            .bind(job_id)
            .bind(candidate_id)
            .bind(status)
            .bind(reason)
            .fetch_one(&mut *tx)
            .await?;
            let payloads: Vec<(String, bool)> = sqlx::query_as(concat!(
                "SELECT m.payload, COALESCE(c.execution_status, c.status) IN ('pending', 'needs_confirmation')
                 FROM cleanup_members m JOIN cleanup_candidates c ON c.job_id = m.job_id AND c.id = m.candidate_id
                 WHERE m.job_id = $1 AND m.candidate_id = $2 AND ",
                member_filter!(), " ORDER BY m.path, m.id LIMIT $5 OFFSET $6",
            ))
            .bind(job_id)
            .bind(candidate_id)
            .bind(status)
            .bind(reason)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(CleanupMemberPage {
                items: payloads
                    .iter()
                    .map(|(payload, selectable)| member_entry(payload, *selectable))
                    .collect::<serde_json::Result<_>>()?,
                total,
            })
        })
    }

    pub(crate) async fn cleanup_entry(
        &self,
        job_id: &str,
        candidate_id: &str,
        member_id: Option<&str>,
    ) -> Result<Option<CleanupMember>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let entry = if let Some(member_id) = member_id {
                let row: Option<(String, Option<String>, bool)> = sqlx::query_as(
                    "SELECT m.payload, m.stamp, COALESCE(c.execution_status, c.status) IN ('pending', 'needs_confirmation')
                     FROM cleanup_members m JOIN cleanup_candidates c ON c.job_id = m.job_id AND c.id = m.candidate_id
                     WHERE m.job_id = $1 AND m.candidate_id = $2 AND m.id = $3",
                )
                .bind(job_id)
                .bind(candidate_id)
                .bind(member_id)
                .fetch_optional(&mut *tx)
                .await?;
                row.map(|(payload, stamp, selectable)| -> Result<CleanupMember> {
                    let entry = member_entry(&payload, selectable)?;
                    Ok(CleanupMember { entry, stamp })
                })
                .transpose()?
            } else {
                let row: Option<(String, Option<String>)> = sqlx::query_as(
                    "SELECT payload, stamp FROM cleanup_candidates WHERE job_id = $1 AND id = $2",
                )
                .bind(job_id)
                .bind(candidate_id)
                .fetch_optional(&mut *tx)
                .await?;
                row.map(|(payload, stamp)| -> Result<CleanupMember> {
                    let candidate: CleanupCandidate = serde_json::from_str(&payload)?;
                    Ok(CleanupMember {
                        entry: candidate.entry,
                        stamp,
                    })
                })
                .transpose()?
            };
            tx.commit().await?;
            Ok(entry)
        })
    }

    fn cleanup_read_begin(&self) -> &'static str {
        match &self.pool {
            Pool::Sqlite(_) => "BEGIN",
            Pool::Postgres(_) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        }
    }
}

fn member_entry(payload: &str, parent_selectable: bool) -> serde_json::Result<CleanupEntry> {
    let mut entry: CleanupEntry = serde_json::from_str(payload)?;
    entry.selectable &= parent_selectable;
    Ok(entry)
}

#[cfg(test)]
mod tests;
