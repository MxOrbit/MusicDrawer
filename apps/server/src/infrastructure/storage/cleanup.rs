use anyhow::{Result, ensure};
use sqlx::{QueryBuilder, Row};

use super::{Pool, Store};
use crate::domain::cleanup::{
    CleanupCandidate, CleanupCategory, CleanupEntry, CleanupFilter, CleanupMember,
    CleanupMemberPage, CleanupPage, CleanupRecord, CleanupStatus, CleanupSummary,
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

macro_rules! candidate_filter {
    () => {
        "(CAST($2 AS TEXT) IS NULL OR search_path LIKE $2 ESCAPE '!')
         AND (CAST($3 AS BIGINT) IS NULL OR (categories & $3) <> 0)
         AND (CAST($4 AS TEXT) IS NULL OR status = $4)"
    };
}

impl Store {
    pub(crate) async fn clear_cleanup_records(&self, job_id: &str) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            let running = sqlx::query(
                "UPDATE jobs SET revision = revision
                 WHERE id = $1 AND kind = 'scan' AND cleanup_scan IS NOT NULL
                   AND status = 'running' AND cancel_requested = 0",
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
                 WHERE id = $1 AND kind = 'scan' AND cleanup_scan IS NOT NULL",
            )
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
            ensure!(
                updated.rows_affected() == 1,
                "cleanup scan {job_id} does not exist"
            );

            for batch in records.chunks(WRITE_BATCH) {
                let payloads = batch
                    .iter()
                    .map(|record| {
                        let mut candidate = record.candidate.clone();
                        candidate.member_count = i64::try_from(record.members.len())?;
                        Ok(serde_json::to_string(&candidate)?)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let mut upsert = QueryBuilder::new(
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
                upsert.push(
                    " ON CONFLICT (job_id, id) DO UPDATE SET
                        path = excluded.path, search_path = excluded.search_path,
                        categories = excluded.categories, status = excluded.status, selectable = excluded.selectable,
                        bytes = excluded.bytes, payload = excluded.payload, stamp = excluded.stamp",
                );
                upsert.build().persistent(false).execute(&mut *tx).await?;

                let mut clear = QueryBuilder::new("DELETE FROM cleanup_members WHERE job_id = ");
                clear.push_bind(job_id).push(" AND candidate_id IN (");
                let mut ids = clear.separated(", ");
                for record in batch {
                    ids.push_bind(&record.candidate.entry.id);
                }
                ids.push_unseparated(")");
                clear.build().persistent(false).execute(&mut *tx).await?;
            }

            for record in records {
                for batch in record.members.chunks(WRITE_BATCH) {
                    let payloads = batch
                        .iter()
                        .map(|member| serde_json::to_string(&member.entry))
                        .collect::<serde_json::Result<Vec<_>>>()?;
                    let mut insert = QueryBuilder::new(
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
                    insert.build().persistent(false).execute(&mut *tx).await?;
                }
            }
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
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            // Only candidate rows contribute to the summary. Grouped candidates
            // carry their measured size on the parent entry.
            let counts = sqlx::query(concat!(
                "SELECT COUNT(*) FILTER (WHERE ", candidate_filter!(), ") AS total,
                        COUNT(*) FILTER (WHERE status = 'pending') AS pending,
                        COUNT(*) FILTER (WHERE status = 'needs_confirmation') AS needs_confirmation,
                        COUNT(*) FILTER (WHERE status = 'scan_issue') AS scan_issues,
                        CAST(COALESCE(SUM(bytes) FILTER (WHERE status <> 'scan_issue'), 0) AS BIGINT) AS bytes,
                        COUNT(*) FILTER (WHERE status <> 'scan_issue' AND bytes IS NULL) AS unknown_bytes
                 FROM cleanup_candidates WHERE job_id = $1",
            ))
            .bind(job_id)
            .bind(search.as_deref())
            .bind(category)
            .bind(status)
            .fetch_one(&mut *tx)
            .await?;
            let payloads: Vec<String> = sqlx::query_scalar(concat!(
                "SELECT payload FROM cleanup_candidates WHERE job_id = $1 AND ",
                candidate_filter!(),
                " ORDER BY path, id LIMIT $5 OFFSET $6",
            ))
            .bind(job_id)
            .bind(search.as_deref())
            .bind(category)
            .bind(status)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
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
            Some(CleanupStatus::ScanIssue) => return Ok(Vec::new()),
            Some(CleanupStatus::NeedsConfirmation) => "needs_confirmation",
            None | Some(CleanupStatus::Pending) => "pending",
        };
        let search = filter.search.as_deref().map(search_pattern);
        let category = filter.category.as_ref().map(category_bit);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let ids = sqlx::query_scalar(concat!(
                "SELECT id FROM cleanup_candidates WHERE job_id = $1 AND ",
                candidate_filter!(),
                " AND selectable ORDER BY path, id",
            ))
            .bind(job_id)
            .bind(search.as_deref())
            .bind(category)
            .bind(status)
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
    ) -> Result<CleanupMemberPage> {
        ensure!(offset >= 0 && limit >= 0, "invalid cleanup pagination");
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(self.cleanup_read_begin()).await?;
            let total = sqlx::query_scalar(
                "SELECT COUNT(*) FROM cleanup_members WHERE job_id = $1 AND candidate_id = $2",
            )
            .bind(job_id)
            .bind(candidate_id)
            .fetch_one(&mut *tx)
            .await?;
            let payloads: Vec<String> = sqlx::query_scalar(
                "SELECT payload FROM cleanup_members WHERE job_id = $1 AND candidate_id = $2
                 ORDER BY path, id LIMIT $3 OFFSET $4",
            )
            .bind(job_id)
            .bind(candidate_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(CleanupMemberPage {
                items: payloads
                    .iter()
                    .map(|payload| serde_json::from_str(payload))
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
                let row: Option<(String, Option<String>)> = sqlx::query_as(
                    "SELECT payload, stamp FROM cleanup_members
                     WHERE job_id = $1 AND candidate_id = $2 AND id = $3",
                )
                .bind(job_id)
                .bind(candidate_id)
                .bind(member_id)
                .fetch_optional(&mut *tx)
                .await?;
                row.map(|(payload, stamp)| -> Result<CleanupMember> {
                    let entry: CleanupEntry = serde_json::from_str(&payload)?;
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

#[cfg(test)]
mod tests;
