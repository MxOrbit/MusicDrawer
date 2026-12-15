use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Deserialize;
use sqlx::QueryBuilder;

use crate::domain::inventory::{FileVersion, InventoryInput};

use super::{ManagedLink, Pool, Store};

/// An observed input and one of its verified outputs under a fixed rule/scope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveScopeTarget {
    pub input: InventoryInput,
    /// Stable output role, independent of the resolved target's spelling.
    pub slot: String,
    pub target_path: String,
    /// Physical outputs have a canonical inventory ID. Symlinks carry only proof.
    pub target_file: Option<FileVersion>,
    /// Application-verified output and companion evidence.
    pub proof: String,
}

type StoredTarget = (
    String,
    String,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    String,
);

// JSON receipts escape this character, so the stored proof can carry an exact
// receipt snapshot while returning the original application proof to callers.
const LINK_RECEIPT_SEPARATOR: char = '\u{001e}';

#[derive(Deserialize)]
struct LinkReceipt {
    link_path: String,
    target: LinkReceiptTarget,
}

#[derive(Deserialize)]
struct LinkReceiptTarget {
    path: String,
    identity: LinkReceiptIdentity,
    born: Option<(i64, i64)>,
}

#[derive(Deserialize)]
struct LinkReceiptIdentity {
    device: u64,
    inode: u64,
}

impl LinkReceipt {
    fn matches(&self, record: &ArchiveScopeTarget) -> bool {
        let LinkReceiptIdentity { device, inode } = self.target.identity;
        let identity = match self.target.born {
            Some((seconds, nanos)) => format!("{device}:{inode}:{seconds}:{nanos}"),
            None => format!("{device}:{inode}:-"),
        };
        self.link_path == record.target_path
            && self.target.path == record.input.path
            && identity == record.input.file.identity
    }
}

impl From<StoredTarget> for ArchiveScopeTarget {
    fn from(row: StoredTarget) -> Self {
        let (
            id,
            path,
            revision,
            identity,
            version,
            slot,
            target_path,
            target_id,
            target_revision,
            target_identity,
            target_version,
            proof,
        ) = row;
        let target_file = match (target_id, target_revision, target_identity, target_version) {
            (Some(id), Some(revision), Some(identity), Some(version)) => Some(FileVersion {
                id,
                revision,
                identity,
                version,
            }),
            _ => None, // The database checks that the four columns are set together.
        };
        let proof = if let (None, Some((_, body))) =
            (&target_file, proof.split_once(LINK_RECEIPT_SEPARATOR))
        {
            body.to_owned()
        } else {
            proof
        };
        Self {
            input: InventoryInput {
                path,
                file: FileVersion {
                    id,
                    revision,
                    identity,
                    version,
                },
            },
            slot,
            target_path,
            target_file,
            proof,
        }
    }
}

const TARGET_COLUMNS: &str =
    "SELECT m.input_id, m.input_path, m.input_revision, m.input_identity, m.input_version,
            m.slot, m.target_path, m.target_id, m.target_revision, m.target_identity,
            m.target_version, m.proof
     FROM archive_scope_targets m WHERE m.root_key = ";

// Keep live relationships across content edits so consumers can compare the
// captured version. A different inode, path, or retired ID invalidates it.
const ACTIVE_INPUT: &str = "EXISTS (SELECT 1 FROM inventory_files i
        WHERE i.id = m.input_id AND i.root_key = m.root_key AND i.path = m.input_path
          AND i.identity = m.input_identity AND i.availability IN ('available', 'unreadable'))";
const ACTIVE_TARGET: &str = "(EXISTS (SELECT 1 FROM inventory_files t
        WHERE t.id = m.target_id AND t.root_key = m.root_key AND t.path = m.target_path
          AND t.identity = m.target_identity AND t.availability IN ('available', 'unreadable'))
    OR (m.target_id IS NULL AND EXISTS (SELECT 1 FROM managed_links l
        WHERE l.root_key = m.root_key AND l.link_path = m.target_path
          AND (m.slot LIKE 'lyric-%' OR l.target_path = m.input_path)
          AND substr(m.proof, 1, length(l.receipt) + 1) = l.receipt || '\u{001e}')))";

impl Store {
    /// Changed sources in the directory and changed physical outputs still
    /// owned by this scope, ordered by current path. The caller supplies any
    /// additional source exclusions for overlapping destinations.
    pub async fn archive_scope_changes(
        &self,
        root: &str,
        scope: &str,
        directory: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<InventoryInput>> {
        let after = after.unwrap_or("");
        let limit = i64::from(limit);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new(
                "WITH sources AS (
                    SELECT f.id, f.path, f.revision, f.identity, f.version
                    FROM inventory_files f
                    WHERE f.availability IN ('available', 'unreadable') AND f.root_key = ",
            );
            query
                .push_bind(root)
                .push(" AND f.path > ")
                .push_bind(after);
            if !directory.is_empty() {
                query
                    .push(" AND f.path >= ")
                    .push_bind(format!("{directory}/"))
                    .push(" AND f.path < ")
                    .push_bind(format!("{directory}0"));
            }
            // All recorded outputs in this set must still be valid and
            // agree with the current inventory observation.
            query
                .push(
                    " AND NOT EXISTS (
                    SELECT 1 FROM archive_scope_targets m
                    WHERE m.root_key = f.root_key AND m.input_id = f.id AND m.scope_key = ",
                )
                .push_bind(scope)
                .push(
                    " AND m.input_path = f.path AND m.input_identity = f.identity
                    GROUP BY m.input_id
                    HAVING MIN(CASE WHEN m.input_version = f.version
                        AND m.input_revision = f.revision AND ",
                )
                .push(ACTIVE_TARGET)
                .push(
                    " THEN 1 ELSE 0 END) = 1
                )
                AND NOT EXISTS (
                    SELECT 1 FROM archive_scope_targets m
                    WHERE m.root_key = f.root_key AND m.target_id = f.id
                      AND m.input_id <> f.id AND m.scope_key = ",
                )
                .push_bind(scope)
                .push(" AND m.target_path = f.path AND m.target_identity = f.identity AND ")
                .push(ACTIVE_INPUT)
                .push(") ORDER BY f.path LIMIT ")
                .push_bind(limit)
                .push(
                    "
                ), targets AS (
                    SELECT DISTINCT t.id, t.path, t.revision, t.identity, t.version
                    FROM archive_scope_targets m
                    JOIN inventory_files t ON t.id = m.target_id
                        AND t.root_key = m.root_key AND t.path = m.target_path
                        AND t.identity = m.target_identity
                    WHERE t.availability IN ('available', 'unreadable')
                      AND (t.revision <> m.target_revision OR t.version <> m.target_version)
                      AND m.root_key = ",
                )
                .push_bind(root)
                .push(" AND m.scope_key = ")
                .push_bind(scope)
                .push(" AND t.path > ")
                .push_bind(after)
                .push(" AND ")
                .push(ACTIVE_INPUT)
                // A successful later archive of this exact output settles
                // its change without overwriting the incoming ownership.
                .push(
                    " AND NOT EXISTS (
                    SELECT 1 FROM archive_scope_targets m
                    WHERE m.root_key = t.root_key AND m.input_id = t.id AND m.scope_key = ",
                )
                .push_bind(scope)
                .push(
                    " AND m.input_path = t.path AND m.input_identity = t.identity
                    GROUP BY m.input_id
                    HAVING MIN(CASE WHEN m.input_revision = t.revision
                        AND m.input_version = t.version AND ",
                )
                .push(ACTIVE_TARGET)
                .push(" THEN 1 ELSE 0 END) = 1) ORDER BY t.path LIMIT ")
                .push_bind(limit)
                .push(
                    "
                )
                SELECT id, path, revision, identity, version FROM sources
                UNION
                SELECT id, path, revision, identity, version FROM targets
                ORDER BY path LIMIT ",
                )
                .push_bind(limit);
            let rows: Vec<(String, String, i64, String, String)> =
                query.build_query_as().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            Ok(rows
                .into_iter()
                .map(|(id, path, revision, identity, version)| InventoryInput {
                    path,
                    file: FileVersion {
                        id,
                        revision,
                        identity,
                        version,
                    },
                })
                .collect())
        })
    }

    pub async fn archive_scope_targets(
        &self,
        root: &str,
        scope: &str,
        input_id: &str,
    ) -> Result<Vec<ArchiveScopeTarget>> {
        self.read_archive_scope_targets(root, scope, Some(input_id), None, None)
            .await
    }

    /// Keyset page ordered by the captured input ID and output slot.
    pub async fn archive_scope_target_page(
        &self,
        root: &str,
        scope: &str,
        after: Option<(&str, &str)>,
        limit: u32,
    ) -> Result<Vec<ArchiveScopeTarget>> {
        self.read_archive_scope_targets(root, scope, None, after, Some(limit))
            .await
    }

    async fn read_archive_scope_targets(
        &self,
        root: &str,
        scope: &str,
        input_id: Option<&str>,
        after: Option<(&str, &str)>,
        limit: Option<u32>,
    ) -> Result<Vec<ArchiveScopeTarget>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new(TARGET_COLUMNS);
            query
                .push_bind(root)
                .push(" AND m.scope_key = ")
                .push_bind(scope);
            if let Some(input_id) = input_id {
                query.push(" AND m.input_id = ").push_bind(input_id);
            }
            if let Some((id, slot)) = after {
                query
                    .push(" AND (m.input_id, m.slot) > (")
                    .push_bind(id)
                    .push(", ")
                    .push_bind(slot)
                    .push(")");
            }
            query
                .push(" AND m.slot NOT LIKE 'lyric-%' AND ")
                .push(ACTIVE_INPUT)
                .push(" AND ")
                .push(ACTIVE_TARGET)
                .push(" ORDER BY m.input_id, m.slot");
            if let Some(limit) = limit {
                query.push(" LIMIT ").push_bind(i64::from(limit));
            }
            let rows: Vec<StoredTarget> = query.build_query_as().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            Ok(rows.into_iter().map(ArchiveScopeTarget::from).collect())
        })
    }

    /// Publish only for the exact current inventory versions. For a move,
    /// input and target may be the same stable ID at its verified new path.
    pub async fn save_archive_scope_target(
        &self,
        root: &str,
        scope: &str,
        record: &ArchiveScopeTarget,
    ) -> Result<bool> {
        self.save_archive_scope_mapping(root, scope, record, None)
            .await
    }

    /// Record a verified attachment of the audio input's output link. The
    /// exact managed receipt makes losing only the lyric detectable.
    pub async fn save_archive_scope_companion(
        &self,
        root: &str,
        scope: &str,
        input: &InventoryInput,
        link: &ManagedLink,
    ) -> Result<bool> {
        let record = ArchiveScopeTarget {
            input: input.clone(),
            slot: format!("lyric-{}", blake3::hash(link.link_path.as_bytes()).to_hex()),
            target_path: link.link_path.clone(),
            target_file: None,
            proof: String::new(),
        };
        self.save_archive_scope_mapping(root, scope, &record, Some(link))
            .await
    }

    async fn save_archive_scope_mapping(
        &self,
        root: &str,
        scope: &str,
        record: &ArchiveScopeTarget,
        companion: Option<&ManagedLink>,
    ) -> Result<bool> {
        let input = &record.input;
        let target = record.target_file.as_ref();
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        with_inventory_write!(&self.pool, tx, is_postgres, root, {
            let mut endpoints = [
                (input.path.as_str(), Some(&input.file)),
                (record.target_path.as_str(), target),
            ]
            .into_iter()
            .filter_map(|(path, file)| file.map(|file| (path, file)));
            for (path, file) in &mut endpoints {
                let current: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM inventory_files
                     WHERE id = $1 AND root_key = $2 AND path = $3 AND revision = $4
                       AND identity = $5 AND version = $6 AND availability = 'available')",
                )
                .bind(&file.id)
                .bind(root)
                .bind(path)
                .bind(file.revision)
                .bind(&file.identity)
                .bind(&file.version)
                .fetch_one(&mut *tx)
                .await?;
                if !current {
                    tx.rollback().await?;
                    return Ok(false);
                }
            }
            let proof = if target.is_none() {
                let receipt: Option<String> = sqlx::query_scalar(
                    "SELECT receipt FROM managed_links
                     WHERE root_key = $1 AND link_path = $2 AND target_path = $3",
                )
                .bind(root)
                .bind(&record.target_path)
                .bind(companion.map_or(input.path.as_str(), |link| &link.target_path))
                .fetch_optional(&mut *tx)
                .await?;
                let Some(receipt) = receipt.filter(|raw| {
                    serde_json::from_str::<LinkReceipt>(raw).is_ok_and(|parsed| match companion {
                        Some(link) => {
                            raw == &link.receipt
                                && parsed.link_path == link.link_path
                                && parsed.target.path == link.target_path
                        }
                        None => parsed.matches(record),
                    })
                }) else {
                    tx.rollback().await?;
                    return Ok(false);
                };
                format!("{receipt}{LINK_RECEIPT_SEPARATOR}{}", record.proof)
            } else {
                record.proof.clone()
            };
            sqlx::query(
                "INSERT INTO archive_scope_targets (
                    root_key, scope_key, input_id, slot, input_path, input_revision,
                    input_identity, input_version, target_path, target_id, target_revision,
                    target_identity, target_version, proof, verified_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
                 ON CONFLICT (root_key, scope_key, input_id, slot) DO UPDATE SET
                     input_path = excluded.input_path, input_revision = excluded.input_revision,
                     input_identity = excluded.input_identity, input_version = excluded.input_version,
                     target_path = excluded.target_path, target_id = excluded.target_id,
                     target_revision = excluded.target_revision, target_identity = excluded.target_identity,
                     target_version = excluded.target_version, proof = excluded.proof,
                     verified_at = excluded.verified_at",
            )
            .bind(root)
            .bind(scope)
            .bind(&input.file.id)
            .bind(&record.slot)
            .bind(&input.path)
            .bind(input.file.revision)
            .bind(&input.file.identity)
            .bind(&input.file.version)
            .bind(&record.target_path)
            .bind(target.map(|file| file.id.as_str()))
            .bind(target.map(|file| file.revision))
            .bind(target.map(|file| file.identity.as_str()))
            .bind(target.map(|file| file.version.as_str()))
            .bind(proof)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    /// Sweep a bounded page of old or invalid records. Pass the last examined
    /// key back until None, even if that key was removed in this page.
    pub async fn prune_archive_scope_targets(
        &self,
        root: &str,
        expired_before: i64,
        after: Option<(&str, &str, &str)>,
        limit: u32,
    ) -> Result<Option<(String, String, String)>> {
        with_inventory_write!(&self.pool, tx, is_postgres, root, {
            let mut page = QueryBuilder::new(
                "SELECT m.scope_key, m.input_id, m.slot FROM archive_scope_targets m
                 WHERE m.root_key = ",
            );
            page.push_bind(root);
            if let Some((scope, input, slot)) = after {
                page.push(" AND (m.scope_key, m.input_id, m.slot) > (")
                    .push_bind(scope)
                    .push(", ")
                    .push_bind(input)
                    .push(", ")
                    .push_bind(slot)
                    .push(")");
            }
            page.push(" ORDER BY m.scope_key, m.input_id, m.slot LIMIT ")
                .push_bind(i64::from(limit));
            let rows: Vec<(String, String, String)> =
                page.build_query_as().fetch_all(&mut *tx).await?;
            if let Some((scope, input, slot)) = rows.last() {
                let (first_scope, first_input, first_slot) = &rows[0];
                let mut delete =
                    QueryBuilder::new("DELETE FROM archive_scope_targets AS m WHERE m.root_key = ");
                delete
                    .push_bind(root)
                    .push(" AND (m.scope_key, m.input_id, m.slot) >= (")
                    .push_bind(first_scope)
                    .push(", ")
                    .push_bind(first_input)
                    .push(", ")
                    .push_bind(first_slot)
                    .push(") AND (m.scope_key, m.input_id, m.slot) <= (")
                    .push_bind(scope)
                    .push(", ")
                    .push_bind(input)
                    .push(", ")
                    .push_bind(slot)
                    .push(") AND (m.verified_at < ")
                    .push_bind(expired_before)
                    .push(" OR NOT (")
                    .push(ACTIVE_INPUT)
                    .push(" AND ")
                    .push(ACTIVE_TARGET)
                    .push("))");
                delete.push(" RETURNING scope_key, input_id");
                let mut retired: Vec<(String, String)> =
                    delete.build_query_as().fetch_all(&mut *tx).await?;
                retired.sort_unstable();
                retired.dedup();
                if !retired.is_empty() {
                    let mut invalidate = QueryBuilder::new(
                        "UPDATE archive_scope_targets SET input_revision = -1 WHERE root_key = ",
                    );
                    invalidate
                        .push_bind(root)
                        .push(" AND (scope_key, input_id) IN (");
                    let mut keys = invalidate.separated(", ");
                    for (scope, input) in &retired {
                        keys.push("(")
                            .push_bind_unseparated(scope)
                            .push_unseparated(", ")
                            .push_bind_unseparated(input)
                            .push_unseparated(")");
                    }
                    invalidate.push(")");
                    invalidate.build().execute(&mut *tx).await?;
                }
            }
            tx.commit().await?;
            Ok(rows.into_iter().last())
        })
    }
}

// Use the inventory row written by the same transaction, including its new
// revision. A move keeps the original stable ID as both mapping endpoints.
macro_rules! record_primary_archive_scope {
    ($tx:expr, $root:expr, $scope:expr, $file_id:expr, $path:expr, $proof:expr) => {{
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
        )?;
        sqlx::query(
            "INSERT INTO archive_scope_targets (
                root_key, scope_key, input_id, slot, input_path, input_revision,
                input_identity, input_version, target_path, target_id, target_revision,
                target_identity, target_version, proof, verified_at
             )
             SELECT root_key, $2, id, 'primary', path, revision,
                    identity, version, path, id, revision, identity, version, $5, $6
             FROM inventory_files
             WHERE root_key = $1 AND id = $3 AND path = $4 AND availability = 'available'
             ON CONFLICT (root_key, scope_key, input_id, slot) DO UPDATE SET
                 input_path = excluded.input_path, input_revision = excluded.input_revision,
                 input_identity = excluded.input_identity, input_version = excluded.input_version,
                 target_path = excluded.target_path, target_id = excluded.target_id,
                 target_revision = excluded.target_revision, target_identity = excluded.target_identity,
                 target_version = excluded.target_version, proof = excluded.proof,
                 verified_at = excluded.verified_at",
        )
        .bind($root)
        .bind($scope)
        .bind($file_id)
        .bind($path)
        .bind($proof)
        .bind(now)
        .execute($tx)
        .await?;
    }};
}

pub(super) use record_primary_archive_scope;

// Keep surviving ownership receipts while forcing an explicit rerun to
// reevaluate the whole set. Inventory GC may soon cascade the lost slot.
macro_rules! invalidate_retired_archive_target {
    ($conn:expr, $id:expr) => {{
        sqlx::query(
            "UPDATE archive_scope_targets AS sibling SET input_revision = -1
             WHERE sibling.root_key = (SELECT root_key FROM inventory_files WHERE id = $1)
               AND sibling.input_revision >= 0
               AND (sibling.scope_key, sibling.input_id) IN (
                   SELECT m.scope_key, m.input_id FROM archive_scope_targets m
                   WHERE m.root_key = sibling.root_key AND m.target_id = $1
               )",
        )
        .bind($id)
        .execute($conn)
        .await?;
    }};
}

pub(super) use invalidate_retired_archive_target;

macro_rules! invalidate_forgotten_archive_link {
    ($conn:expr, $root:expr, $link:expr) => {{
        sqlx::query(
            "UPDATE archive_scope_targets AS sibling SET input_revision = -1
             WHERE sibling.root_key = $1 AND sibling.input_revision >= 0
               AND (sibling.scope_key, sibling.input_id) IN (
                   SELECT m.scope_key, m.input_id FROM archive_scope_targets m
                   WHERE m.root_key = $1 AND m.target_path = $2 AND m.target_id IS NULL
                     AND substr(m.proof, 1, length($3) + 1) = $3 || '\u{001e}'
               )",
        )
        .bind($root)
        .bind(&$link.link_path)
        .bind(&$link.receipt)
        .execute($conn)
        .await?;
    }};
}

pub(super) use invalidate_forgotten_archive_link;
