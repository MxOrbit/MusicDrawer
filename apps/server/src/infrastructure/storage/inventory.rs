use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sqlx::{
    ColumnIndex, Database, Decode, Encode, Executor, IntoArguments, QueryBuilder, Row, Transaction,
    Type,
};

use super::{Pool, Store, enum_value, item_status_name};
use crate::domain::{
    diagnostics::{ArchiveDeletionPreview, ArchiveRootCause, JobDiagnostic, JobFileDetails},
    inventory::{
        CachedMedia, FileFilter, FileRecord, FileResult, FileScanResult, FileVersion,
        InventoryChange, InventoryInput, InventoryObservation, JobFile, JobOutcome,
        JobOutcomeCount, MissingTag, MissingTagCounts, ObservationChange, Publish,
        RetrySelectionError, SelectionReview,
    },
    jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, ManualJobConfig},
    media::{Media, MediaCache},
    organization::AlbumTags,
};
use crate::infrastructure::audio::duplicates::ComparisonCache;

pub(super) const ACTIVE: &str = "availability IN ('available', 'unreadable')";
const ACTIVE_PATH: &str =
    "SELECT id, path, revision, identity, version, availability, media FROM inventory_files
     WHERE root_key = $1 AND path = $2 AND availability IN ('available', 'unreadable')";
const ACTIVE_COMPARISON_PATH: &str =
    "SELECT f.id, f.path, f.revision, f.identity, f.version, f.availability, f.media, a.payload
     FROM inventory_files f LEFT JOIN duplicate_audio_analysis a
       ON a.file_id = f.id AND a.identity = f.identity AND a.version = f.version
     WHERE f.root_key = $1 AND f.path = $2 AND f.availability IN ('available', 'unreadable')";

#[derive(Default)]
pub(crate) struct InventoryRead {
    pub(crate) file: Option<FileVersion>,
    pub(crate) media: Option<CachedMedia>,
    pub(crate) pending: bool,
    pub(crate) analysis: Option<ComparisonCache>,
}

// Keep additional tag evidence in the same inventory row. Serializing Media
// elsewhere (including API responses and job checkpoints) omits this field.
#[derive(Serialize)]
struct StoredMedia<'a> {
    #[serde(flatten)]
    media: &'a Media,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache: Option<&'a MediaCache>,
}

fn encode_media(media: &Media) -> serde_json::Result<String> {
    serde_json::to_string(&StoredMedia {
        media,
        cache: media.cache.as_deref(),
    })
}

fn cached_media(json: &str, file: &FileVersion) -> Option<CachedMedia> {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(flatten)]
        media: Media,
        cache: Box<MediaCache>,
    }
    let mut entry: Entry = serde_json::from_str(json).ok()?;
    entry.media.cache = Some(entry.cache);
    Some(CachedMedia {
        identity: file.identity.clone(),
        version: file.version.clone(),
        media: entry.media,
    })
}

#[derive(Debug)]
pub struct InventorySelectionChanged;

pub(crate) struct SelectionMemory {
    pub(crate) inputs: Vec<InventoryInput>,
    pub(crate) directory: String,
}

macro_rules! selected_inventory_ids {
    ($postgres:expr) => {
        if $postgres {
            "SELECT DISTINCT value AS id FROM jsonb_array_elements_text(CAST($2 AS jsonb))"
        } else {
            "SELECT DISTINCT value AS id FROM json_each($2)"
        }
    };
}

macro_rules! active_selected_inputs {
    ($conn:expr, $postgres:expr, $root:expr, $ids:expr, $max_revision:expr) => {{
        let mut query = sqlx::QueryBuilder::new(
            "SELECT f.path, f.id, f.revision, f.identity, f.version FROM inventory_files f JOIN (",
        );
        query
            .push($crate::infrastructure::storage::inventory::selected_inventory_ids!($postgres))
            .push(") s ON s.id = f.id WHERE f.root_key = $1 AND f.")
            .push($crate::infrastructure::storage::inventory::ACTIVE);
        let max_revision: Option<i64> = $max_revision;
        if max_revision.is_some() {
            query.push(" AND f.availability = 'available' AND f.revision <= $3");
        }
        query.push(" ORDER BY f.path, f.id");
        let mut selected = query.build().bind($root).bind($ids);
        if let Some(limit) = max_revision {
            selected = selected.bind(limit);
        }
        let rows = selected.fetch_all($conn).await?;
        rows.iter()
            .map($crate::infrastructure::storage::inventory::decode_input)
            .collect::<anyhow::Result<Vec<_>>>()?
    }};
}

macro_rules! resolve_selected_job {
    ($conn:expr, $postgres:expr, $root:expr, $job:expr, $ids:expr, $max_revision:expr) => {{
        let job = $job;
        let count = $ids.iter().collect::<std::collections::HashSet<_>>().len();
        let ids = serde_json::to_string($ids)?;
        let current = $crate::infrastructure::storage::inventory::active_selected_inputs!(
            $conn,
            $postgres,
            $root,
            &ids,
            $max_revision
        );
        if count == 0
            || current.len() != count
            || current.iter().any(|input| {
                !$crate::infrastructure::storage::inventory::path_in_directory(
                    &input.path,
                    &job.directory,
                )
            })
        {
            return Err($crate::infrastructure::storage::InventorySelectionChanged.into());
        }
        let mut frozen = job.clone();
        frozen.selected_count = Some(i64::try_from(current.len())?);
        let paths = current.iter().map(|input| input.path.clone()).collect();
        frozen.selection = Some($crate::domain::jobs::TagSelection::Paths { paths });
        (frozen, ids, current)
    }};
}

macro_rules! save_selected_inputs {
    ($conn:expr, $postgres:expr, $root:expr, $job:expr, $ids:expr) => {{
        let job = $job;
        let mut query = sqlx::QueryBuilder::new(
            "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
             SELECT $3, f.id, f.path, 0, '', '' FROM inventory_files f JOIN (",
        );
        query
            .push($crate::infrastructure::storage::inventory::selected_inventory_ids!($postgres))
            .push(") s ON s.id = f.id WHERE f.root_key = $1 AND f.")
            .push($crate::infrastructure::storage::inventory::ACTIVE);
        let saved = query.build().bind($root).bind($ids).bind(&job.id).execute($conn).await?;
        anyhow::ensure!(i64::try_from(saved.rows_affected())? == job.selected_count.unwrap_or_default(),
            "inventory changed during job creation");
        sqlx::query("UPDATE jobs SET inputs_sealed = TRUE WHERE id = $1")
            .bind(&job.id).execute($conn).await?;
    }};
}

pub(super) use {
    active_selected_inputs, resolve_selected_job, save_selected_inputs, selected_inventory_ids,
};

impl std::fmt::Display for InventorySelectionChanged {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(
            "one or more selected files are no longer available in the submitted directory",
        )
    }
}

impl std::error::Error for InventorySelectionChanged {}

pub(super) fn change_name(change: InventoryChange) -> &'static str {
    match change {
        InventoryChange::Discovered => "discovered",
        InventoryChange::Updated => "updated",
        InventoryChange::Moved => "moved",
        InventoryChange::Removed => "removed",
        InventoryChange::Replaced => "replaced",
        InventoryChange::Unchanged => "unchanged",
        InventoryChange::Unreadable => "unreadable",
    }
}

fn normalized(value: &str) -> String {
    value.trim().to_lowercase()
}

pub(super) fn path_in_directory(path: &str, directory: &str) -> bool {
    directory.is_empty()
        || path
            .strip_prefix(directory)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

pub(super) fn same_selected_inputs(
    expected: &[InventoryInput],
    current: &[InventoryInput],
) -> bool {
    expected.len() == current.len()
        && expected.iter().zip(current).all(|(expected, current)| {
            expected.path == current.path
                && expected.file.id == current.file.id
                && expected.file.identity == current.file.identity
                && (!expected.file.identity.ends_with(":-")
                    || expected.file.version == current.file.version)
        })
}

pub(crate) fn common_parent_directory<'a>(paths: impl IntoIterator<Item = &'a str>) -> String {
    common_directory(
        paths
            .into_iter()
            .map(|path| path.rsplit_once('/').map_or("", |(parent, _)| parent)),
    )
}

pub(crate) fn common_directory<'a>(directories: impl IntoIterator<Item = &'a str>) -> String {
    let mut directories = directories.into_iter();
    let Some(first) = directories.next() else {
        return String::new();
    };
    let mut common: Vec<_> = first.split_terminator('/').collect();
    for parent in directories {
        let shared = common
            .iter()
            .copied()
            .zip(parent.split_terminator('/'))
            .take_while(|(left, right)| left == right)
            .count();
        common.truncate(shared);
        if common.is_empty() {
            break;
        }
    }
    common.join("/")
}

fn valid_path(path: &str) -> bool {
    !path.contains('\0') && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn decode_record<R: Row>(row: &R) -> Result<FileRecord>
where
    for<'a> &'a str: ColumnIndex<R>,
    for<'a> &'a str: Decode<'a, R::Database> + Type<R::Database>,
    for<'a> String: Decode<'a, R::Database> + Type<R::Database>,
    for<'a> i64: Decode<'a, R::Database> + Type<R::Database>,
{
    let media: Option<&str> = row.try_get("media")?;
    Ok(FileRecord {
        id: row.try_get("id")?,
        path: row.try_get("path")?,
        revision: row.try_get("revision")?,
        availability: enum_value(row.try_get("availability")?)?,
        media: media.map(serde_json::from_str).transpose()?,
    })
}

fn decode_album_track<R: Row>(row: &R) -> Result<(FileRecord, Option<AlbumTags>)>
where
    for<'a> &'a str: ColumnIndex<R>,
    for<'a> &'a str: Decode<'a, R::Database> + Type<R::Database>,
    for<'a> String: Decode<'a, R::Database> + Type<R::Database>,
    for<'a> i64: Decode<'a, R::Database> + Type<R::Database>,
{
    #[derive(Deserialize)]
    struct AlbumCache {
        albums: AlbumTags,
    }
    #[derive(Deserialize)]
    struct Evidence {
        cache: Option<AlbumCache>,
    }
    let media: Option<&str> = row.try_get("media")?;
    let album_tags = media
        .and_then(|json| serde_json::from_str::<Evidence>(json).ok())
        .and_then(|evidence| evidence.cache.map(|cache| cache.albums));
    Ok((decode_record(row)?, album_tags))
}

pub(super) fn decode_input<R: Row>(row: &R) -> Result<InventoryInput>
where
    for<'a> &'a str: ColumnIndex<R>,
    for<'a> String: Decode<'a, R::Database> + Type<R::Database>,
    for<'a> i64: Decode<'a, R::Database> + Type<R::Database>,
{
    Ok(InventoryInput {
        path: row.try_get("path")?,
        file: FileVersion {
            id: row.try_get("id")?,
            revision: row.try_get("revision")?,
            identity: row.try_get("identity")?,
            version: row.try_get("version")?,
        },
    })
}

fn decode_job_diagnostic<R: Row>(row: &R) -> Result<JobDiagnostic>
where
    for<'a> &'a str: ColumnIndex<R>,
    for<'a> &'a str: Decode<'a, R::Database> + Type<R::Database>,
    for<'a> String: Decode<'a, R::Database> + Type<R::Database>,
    for<'a> i64: Decode<'a, R::Database> + Type<R::Database>,
{
    let file_id: Option<&str> = row.try_get("result_file_id")?;
    let current = row
        .try_get::<Option<&str>, _>("id")?
        .map(|_| decode_record(row))
        .transpose()?;
    let reason: Option<String> = row.try_get("reason")?;
    let mut details = row
        .try_get::<Option<&str>, _>("saved_details")?
        .map(serde_json::from_str::<JobFileDetails>)
        .transpose()?
        .unwrap_or_default();
    let is_archive = row.try_get::<&str, _>("job_kind")? == "archive_music";
    let mut other_reasons: Vec<_> = if is_archive {
        details
            .album_reasons()
            .filter(|extra| Some(*extra) != reason.as_deref())
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };
    if row.try_get::<Option<&str>, _>("archive_missing")?.is_some()
        && reason.as_deref() != Some("missing_tags")
    {
        other_reasons.push("missing_tags".into());
    }
    if let Some(scan_reason) = row.try_get::<Option<&str>, _>("duplicate_scan_reason")? {
        other_reasons.push(scan_reason.to_owned());
    }
    let file = JobFile {
        id: row.try_get("row_id")?,
        file_id: file_id.map(str::to_owned),
        current,
        result: FileResult {
            path: row.try_get("result_path")?,
            actual_path: row.try_get("actual_path")?,
            status: enum_value(row.try_get("status")?)?,
            outcome: enum_value(row.try_get("outcome")?)?,
            reason,
            other_reasons,
            missing: serde_json::from_str(row.try_get("missing")?)?,
            updated_fields: serde_json::from_str(row.try_get("updated_fields")?)?,
            links: serde_json::from_str(row.try_get("links")?)?,
            copies: if is_archive {
                details.copies.clone()
            } else {
                Vec::new()
            },
            replaced_file_id: row.try_get("replaced_file_id")?,
            observation: row
                .try_get::<Option<&str>, _>("observation")?
                .map(enum_value)
                .transpose()?,
        },
    };
    if row.try_get::<&str, _>("job_kind")? == "cleanup_scan"
        && file.result.reason.as_deref() == Some("recovery_unavailable")
        && details.recovery_sources.is_empty()
    {
        let prefix = format!(
            "Unresolved file changes at {:?} from task ",
            file.result.path
        );
        details
            .recovery_sources
            .extend(details.file_errors.iter().filter_map(|error| {
                let id = error.message.strip_prefix(&prefix)?;
                (error.stage == crate::domain::diagnostics::FileErrorStage::Verify
                    && uuid::Uuid::parse_str(id).is_ok())
                .then(|| id.to_owned())
            }));
    }
    Ok(JobDiagnostic { file, details })
}

/// The caller holds the root lock for this transaction. SQL never makes a
/// physical identity claim by inspecting a path; only the observed CAS can
/// alter its active record. Do not use for unverified file adapter output.
pub(super) async fn publish<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    root: &str,
    observation: &InventoryObservation,
) -> Result<Publish>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: ColumnIndex<DB::Row> + Encode<'a, DB> + Decode<'a, DB> + Type<DB>,
    for<'a> String: Encode<'a, DB> + Decode<'a, DB> + Type<DB>,
    for<'a> i64: Encode<'a, DB> + Decode<'a, DB> + Type<DB>,
    for<'a> Option<String>: Encode<'a, DB> + Type<DB>,
    for<'a> Option<i64>: Encode<'a, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    use InventoryChange as Changed;
    use ObservationChange as Observed;

    let path = observation.path.as_str();
    ensure!(valid_path(path), "invalid inventory path");
    let before = sqlx::query(ACTIVE_PATH)
        .bind(root)
        .bind(path)
        .fetch_optional(&mut **tx)
        .await?;
    let current = before.as_ref().map(decode_input).transpose()?;
    let current = current.as_ref().map(|entry| &entry.file);
    if current != observation.expected.as_ref() {
        return Ok(Publish::Stale);
    }

    let (identity, version, media, file_id, change, retired) = match &observation.change {
        Observed::Missing => {
            if let Some(file) = current {
                let revision = bump_revision(tx, root).await?;
                retire(tx, &file.id, revision, "removed").await?;
            }
            return Ok(applied(
                current.map(|file| file.id.clone()),
                Changed::Removed,
                None,
            ));
        }
        Observed::Unreadable { identity } => {
            if identity.is_some() {
                clear_own_removal(tx, root, path).await?;
            }
            if let (Some(file), Some(identity)) = (current, identity)
                && file.identity != *identity
            {
                let revision = bump_revision(tx, root).await?;
                retire(tx, &file.id, revision, "replaced").await?;
                return Ok(applied(None, Changed::Replaced, Some(file.id.clone())));
            }
            let matching = current.filter(|file| identity.as_ref() == Some(&file.identity));
            if let Some(file) = matching {
                let available: &str = before.as_ref().unwrap().try_get("availability")?;
                if available != "unreadable" {
                    let revision = bump_revision(tx, root).await?;
                    sqlx::query("UPDATE inventory_files SET revision = $2, availability = 'unreadable' WHERE id = $1")
                        .bind(&file.id)
                        .bind(revision)
                        .execute(&mut **tx)
                        .await?;
                }
            }
            return Ok(applied(
                matching.map(|file| file.id.clone()),
                Changed::Unreadable,
                None,
            ));
        }
        Observed::Read {
            identity,
            version,
            media,
        } => match current {
            Some(file) if file.identity == *identity => {
                let row = before.as_ref().unwrap();
                if file.version == *version
                    && row.try_get::<&str, _>("availability")? == "available"
                {
                    let old: &str = row.try_get("media")?;
                    let encoded = encode_media(media)?;
                    if old == encoded {
                        return Ok(applied(Some(file.id.clone()), Changed::Unchanged, None));
                    }
                    let mut previous: Media = serde_json::from_str(old)?;
                    previous.cache.clone_from(&media.cache);
                    if &previous == media {
                        // Filling or refreshing private evidence isn't a user-visible update.
                        if media.cache.is_some() {
                            sqlx::query("UPDATE inventory_files SET media = $1 WHERE id = $2")
                                .bind(encoded)
                                .bind(&file.id)
                                .execute(&mut **tx)
                                .await?;
                        }
                        return Ok(applied(Some(file.id.clone()), Changed::Unchanged, None));
                    }
                }
                (
                    identity,
                    version,
                    media,
                    file.id.clone(),
                    Changed::Updated,
                    None,
                )
            }
            Some(file) => (
                identity,
                version,
                media,
                new_id(),
                Changed::Replaced,
                Some(file.id.clone()),
            ),
            None => (
                identity,
                version,
                media,
                new_id(),
                Changed::Discovered,
                None,
            ),
        },
        Observed::Write {
            identity,
            version,
            media,
        } => (
            identity,
            version,
            media,
            current.map_or_else(new_id, |file| file.id.clone()),
            if current.is_some() {
                Changed::Updated
            } else {
                Changed::Discovered
            },
            None,
        ),
        Observed::Move {
            source,
            prior,
            identity,
            version,
            media,
        }
        | Observed::MoveAndWrite {
            source,
            prior,
            identity,
            version,
            media,
        } => {
            ensure!(
                valid_path(source) && source != path,
                "invalid inventory move"
            );
            let preserves_identity = matches!(observation.change, Observed::Move { .. });
            if current.is_some_and(|file| file.identity == *identity)
                || preserves_identity != (prior.identity == *identity)
            {
                return Ok(Publish::Stale);
            }
            let from = sqlx::query(ACTIVE_PATH)
                .bind(root)
                .bind(source)
                .fetch_optional(&mut **tx)
                .await?;
            if from
                .as_ref()
                .map(decode_input)
                .transpose()?
                .as_ref()
                .map(|entry| &entry.file)
                != Some(prior)
            {
                return Ok(Publish::Stale);
            }
            (
                identity,
                version,
                media,
                prior.id.clone(),
                Changed::Moved,
                current.map(|file| file.id.clone()),
            )
        }
    };

    ensure!(
        !identity.is_empty() && !version.is_empty(),
        "missing verified inventory evidence"
    );
    let revision = bump_revision(tx, root).await?;
    if let Some(old) = &retired {
        retire(tx, old, revision, "replaced").await?;
    }
    sqlx::query(
        "INSERT INTO inventory_files
            (id, root_key, path, revision, identity, version, availability, media,
             title, artist, album, album_artist, date, disc, track)
         VALUES ($1, $2, $3, $4, $5, $6, 'available', $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (id) DO UPDATE SET
            path = excluded.path, revision = excluded.revision, identity = excluded.identity,
            version = excluded.version, availability = excluded.availability, media = excluded.media,
            title = excluded.title, artist = excluded.artist, album = excluded.album,
            album_artist = excluded.album_artist, date = excluded.date,
            disc = excluded.disc, track = excluded.track",
    )
    .bind(&file_id)
    .bind(root)
    .bind(path)
    .bind(revision)
    .bind(identity)
    .bind(version)
    .bind(encode_media(media)?)
    .bind(media.title.as_deref().map(normalized))
    .bind(media.artist.as_deref().map(normalized))
    .bind(media.album.as_deref().map(normalized))
    .bind(media.album_artist.as_deref().map(normalized))
    .bind(media.date.as_deref().map(normalized))
    .bind(media.disc.map(i64::from))
    .bind(media.track.map(i64::from))
    .execute(&mut **tx)
    .await?;
    clear_own_removal(tx, root, path).await?;
    Ok(applied(Some(file_id), change, retired))
}

async fn clear_own_removal<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    root: &str,
    path: &str,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: Encode<'a, DB> + Type<DB>,
{
    sqlx::query("DELETE FROM own_removals WHERE root_key = $1 AND path = $2")
        .bind(root)
        .bind(path)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn applied(
    file_id: Option<String>,
    change: InventoryChange,
    replaced_file_id: Option<String>,
) -> Publish {
    Publish::Applied {
        file_id,
        change,
        replaced_file_id,
    }
}

async fn bump_revision<DB: Database>(tx: &mut Transaction<'_, DB>, root: &str) -> Result<i64>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: Encode<'a, DB> + Type<DB>,
    for<'a> i64: Decode<'a, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    Ok(sqlx::query_scalar(
        "INSERT INTO inventory_revisions (root_key, revision) VALUES ($1, 1)
         ON CONFLICT (root_key) DO UPDATE SET revision = inventory_revisions.revision + 1
         RETURNING revision",
    )
    .bind(root)
    .fetch_one(&mut **tx)
    .await?)
}

async fn retire<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    id: &str,
    revision: i64,
    availability: &str,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: Encode<'a, DB> + Type<DB>,
    for<'a> i64: Encode<'a, DB> + Type<DB>,
{
    // Retired rows remain for history. Their provider links must retire with them.
    sqlx::query("DELETE FROM source_links WHERE file_id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    super::archive_scope::invalidate_retired_archive_target!(&mut **tx, id);
    sqlx::query(
        "UPDATE inventory_files SET revision = $2, availability = $3,
            identity = NULL, version = NULL, media = NULL, title = NULL, artist = NULL,
            album = NULL, album_artist = NULL, date = NULL, disc = NULL, track = NULL,
            first_scan_job_id = NULL
         WHERE id = $1",
    )
    .bind(id)
    .bind(revision)
    .bind(availability)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

const RECORD_COLUMNS: &str =
    "f.id, f.path, f.revision, f.identity, f.version, f.availability, f.media";
const RESULT_COLUMNS: &str =
    "i.id AS row_id, i.file_id AS result_file_id, i.path AS result_path, i.actual_path,
     i.kind AS job_kind, i.status, i.outcome, i.reason, i.missing, i.archive_missing,
     i.updated_fields, i.links, i.replaced_file_id, i.observation,
     CASE WHEN i.reason = 'duplicate_deleted' THEN
         (SELECT reason FROM job_album_actions WHERE result_id = i.id
          AND reason IN ('fingerprint_unavailable_for_file', 'lyrics_unverified') LIMIT 1)
     END AS duplicate_scan_reason";
const LIST_DETAILS: &str =
    ", CASE WHEN i.kind = 'archive_music' THEN d.details END AS saved_details";

fn json_values(postgres: bool, parameter: &str) -> String {
    if postgres {
        format!("SELECT value FROM jsonb_array_elements_text(CAST({parameter} AS jsonb))")
    } else {
        format!("SELECT value FROM json_each({parameter})")
    }
}

fn snapshot_begin(postgres: bool) -> &'static str {
    if postgres {
        "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY"
    } else {
        "BEGIN"
    }
}

enum DiagnosticRows<'a> {
    Page(&'a FileFilter, u32, u32),
    One(&'a str),
}

pub(crate) struct JobDiagnosticsPage {
    pub(crate) rows: Vec<JobDiagnostic>,
    pub(crate) snapshot: String,
}

#[derive(Deserialize)]
struct DeletionPreviews {
    #[serde(default)]
    deletion_previews: BTreeMap<String, ArchiveDeletionPreview>,
}

/// Resolve paths against failure rows only. A repeated historical path may
/// refer to different files, so only unambiguous matches get an ID.
macro_rules! archive_root_causes {
    ($conn:expr, $pg:expr, $job:expr, $paths:expr) => {{
        let paths = $paths;
        let mut causes = BTreeMap::new();
        if !paths.is_empty() {
            let mut query = QueryBuilder::new("WITH paths AS (");
            query.push(json_values($pg, "$2")).push(
                ") SELECT p.value, i.id, i.file_id FROM paths p
                 JOIN job_items i ON p.value IN (i.path, i.actual_path)
                 WHERE i.job_id = $1 AND (i.status = 'failed' OR i.reason = 'archive_dependency_failed')",
            );
            let rows: Vec<(String, String, Option<String>)> = query
                .build_query_as()
                .bind($job)
                .bind(serde_json::to_string(&paths)?)
                .fetch_all($conn)
                .await?;
            for (path, row_id, file_id) in rows {
                causes
                    .entry(path)
                    .and_modify(|cause| *cause = None)
                    .or_insert(Some((row_id, file_id)));
            }
        }
        causes
    }};
}

macro_rules! enrich_diagnostics {
    ($conn:expr, $pg:expr, $root:expr, $job:expr, $rows:ident) => {{
        let paths: BTreeSet<_> = $rows
            .iter()
            .flat_map(|row| &row.details.archive_blocked_by)
            .collect();
        let causes = archive_root_causes!($conn, $pg, $job, paths);
        let winners: BTreeSet<_> = $rows.iter().filter_map(disposition_winner).collect();
        let mut previews = BTreeMap::new();
        if !winners.is_empty() {
            let mut query = QueryBuilder::new(
                "SELECT winner, payload FROM archive_disposition_work
                 WHERE root_key = $1 AND job_id = $2 AND winner IN (",
            );
            query.push(json_values($pg, "$3")).push(")");
            let saved: Vec<(String, String)> = query
                .build_query_as()
                .bind($root)
                .bind($job)
                .bind(serde_json::to_string(&winners)?)
                .fetch_all($conn)
                .await?;
            for (winner, payload) in saved {
                let saved: DeletionPreviews = serde_json::from_str(&payload)?;
                previews.insert(winner, saved.deletion_previews);
            }
        }
        for row in &mut $rows {
            row.details.archive_root_causes = row
                .details
                .archive_blocked_by
                .iter()
                .map(|path| {
                    let cause = causes.get(path).and_then(Option::as_ref);
                    ArchiveRootCause {
                        path: path.clone(),
                        row_id: cause.map(|(row, _)| row.clone()),
                        file_id: cause.and_then(|(_, file)| file.clone()),
                    }
                })
                .collect();
            if let Some(winner) = disposition_winner(row) {
                row.details.archive_deletion_previews =
                    previews.get(winner).map_or_else(Vec::new, |saved| {
                        if row.file.result.path == winner {
                            saved.values().cloned().collect()
                        } else {
                            saved
                                .get(&row.file.result.actual_path)
                                .cloned()
                                .into_iter()
                                .collect()
                        }
                    });
            }
        }
    }};
}

fn disposition_winner(row: &JobDiagnostic) -> Option<&str> {
    let selection = row.details.archive_selection.as_ref()?;
    let path = &row.file.result.path;
    (path == &selection.winner || selection.candidates.iter().any(|peer| &peer.path == path))
        .then_some(selection.winner.as_str())
}

// Project the same outcome for result rows, selections and counts without rewriting job history.
macro_rules! job_outcome_scope {
    ($query:ident, $root:expr, $job:expr) => {{
        $query
            .push(
                " FROM (
                    SELECT i.*, j.root_key,
                        CASE WHEN j.kind = 'scan' AND j.cleanup_scan IS NOT NULL
                             THEN 'cleanup_scan' ELSE j.kind END AS kind,
                        CASE WHEN j.kind = 'archive_music' AND i.missing <> '[]' THEN 'missing_tags' END AS archive_missing,
                        CASE
                            WHEN i.reason = 'archive_dependency_failed' THEN 'blocked'
                            WHEN i.reason = 'recovery_unavailable' THEN 'needs_review'
                            WHEN j.kind = 'scan' AND i.observation IS NOT NULL THEN i.observation
                            WHEN i.status IN ('failed', 'updated') THEN i.status
                            WHEN i.reason = 'missing_tags' THEN 'missing_tags'
                            WHEN j.kind = 'tag' AND i.reason IN ('tag_no_data', 'no_match')
                                THEN 'no_data'
                            WHEN j.kind = 'tag' AND i.status = 'unchanged' AND i.missing <> '[]' THEN 'no_data'
                            ELSE i.status
                        END AS outcome
                    FROM job_items i JOIN jobs j ON j.id = i.job_id
                    WHERE j.root_key = ",
            )
            .push_bind($root)
            .push(" AND i.job_id = ")
            .push_bind($job)
            .push(") i");
    }};
}

struct RetryRow {
    id: String,
    outcome: JobOutcome,
    dependencies: Vec<String>,
}

fn retry_rows_are_closed(
    rows: &[RetryRow],
    causes: &BTreeMap<String, Option<(String, Option<String>)>>,
) -> bool {
    let failed: BTreeSet<_> = rows
        .iter()
        .filter(|row| row.outcome == JobOutcome::Failed)
        .map(|row| &row.id)
        .collect();
    rows.iter()
        .filter(|row| row.outcome == JobOutcome::Blocked)
        .all(|row| {
            !row.dependencies.is_empty()
                && row.dependencies.iter().all(|path| {
                    causes
                        .get(path)
                        .and_then(Option::as_ref)
                        .and_then(|(_, id)| id.as_ref())
                        .is_some_and(|id| failed.contains(id))
                })
        })
}

macro_rules! review_retry_selection {
    ($conn:expr, $pg:expr, $root:expr, $source:expr, $ids:expr, $target:expr) => {{
        let source: &str = $source;
        let root: &str = $root;
        let ids: &[String] = $ids;
        let target: Option<JobKind> = $target;
        let sql = if $pg && target.is_some() {
            "SELECT kind, status FROM jobs WHERE root_key = $1 AND id = $2 FOR UPDATE"
        } else {
            "SELECT kind, status FROM jobs WHERE root_key = $1 AND id = $2"
        };
        let job: Option<(String, String)> =
            sqlx::query_as(sql).bind(root).bind(source).fetch_optional($conn).await?;
        let Some((kind, status)) = job else {
            return Err(RetrySelectionError::JobNotFound.into());
        };
        let kind = enum_value::<JobKind>(&kind)?;
        if ids.is_empty()
            || !matches!(kind, JobKind::Tag | JobKind::ArchiveMusic | JobKind::FindDuplicates)
            || target.is_some_and(|target| target != kind)
            || !enum_value::<JobStatus>(&status)?.is_terminal()
        {
            return Err(RetrySelectionError::SelectionChanged.into());
        }

        let mut query = QueryBuilder::new("SELECT i.file_id, i.outcome, d.details");
        job_outcome_scope!(query, root, source);
        query.push(
            " JOIN inventory_files f ON f.id = i.file_id AND f.root_key = i.root_key
              LEFT JOIN job_file_details d ON d.result_id = i.id
              WHERE f.availability = 'available' AND i.outcome IN ('failed', 'blocked')
                AND i.actual_path <> '' AND i.links = '[]' AND i.updated_fields = '[]'
                AND COALESCE(i.observation, '') NOT IN ('updated', 'moved', 'removed', 'replaced')
                AND NOT EXISTS (SELECT 1 FROM file_intents p JOIN jobs j ON j.id = p.job_id
                    WHERE j.root_key = i.root_key AND (
                        (p.job_id = i.job_id AND p.path IN (i.path, i.actual_path, f.path))
                        OR p.inventory_source = f.path OR p.inventory_target = f.path
                    ))
                AND NOT EXISTS (SELECT 1 FROM album_copy_proofs c JOIN jobs j ON j.id = c.job_id
                    JOIN file_intents p ON p.job_id = c.job_id AND p.path = c.path
                    WHERE j.root_key = i.root_key AND c.target = f.path
                        AND p.inventory_source IS NOT NULL)
                AND NOT EXISTS (SELECT 1 FROM task_file_work w
                    WHERE w.job_id = i.job_id AND w.path = i.path)
                AND NOT EXISTS (SELECT 1 FROM job_move_receipts r
                    WHERE r.job_id = i.job_id AND r.original_path IN (i.path, i.actual_path, f.path))
                AND NOT EXISTS (SELECT 1 FROM own_removals r
                    WHERE r.job_id = i.job_id AND r.root_key = i.root_key
                    AND (r.file_id = f.id OR r.path IN (i.path, i.actual_path, f.path)))
                AND NOT EXISTS (SELECT 1 FROM archive_disposition_work w
                    WHERE w.job_id = i.job_id AND w.root_key = i.root_key
                    AND (
                        w.winner IN (i.path, i.actual_path, f.path)
                        OR (w.recovering AND w.winner = ",
        );
        query.push(if $pg {
            "CAST(d.details AS jsonb) -> 'archive_selection' ->> 'winner'"
        } else {
            "json_extract(d.details, '$.archive_selection.winner')"
        });
        query.push(")))");
        if kind == JobKind::FindDuplicates {
            query.push(
                " AND NOT EXISTS (SELECT 1 FROM duplicate_groups g, ",
            );
            if $pg {
                query.push("jsonb_array_elements(CAST(g.group_json AS jsonb) -> 'files') AS member(value)
                    WHERE (member.value ->> 'file_id' = f.id
                        OR member.value ->> 'path' IN (i.path, i.actual_path, f.path))");
            } else {
                query.push("json_each(g.group_json, '$.files') AS member
                    WHERE (json_extract(member.value, '$.file_id') = f.id
                        OR json_extract(member.value, '$.path') IN (i.path, i.actual_path, f.path))");
            }
            query.push(" AND g.job_id = i.job_id)");
        }
        query.push(" AND i.file_id IN (").push(json_values($pg, "$3")).push(")");
        let eligible: Vec<(String, String, Option<String>)> = query.build_query_as()
            .bind(serde_json::to_string(ids)?)
            .fetch_all($conn).await?;
        if eligible.len() != ids.len() {
            return Err(RetrySelectionError::SelectionChanged.into());
        }
        let mut rows = Vec::with_capacity(eligible.len());
        for (id, outcome, saved) in eligible {
            let details: JobFileDetails = saved.as_deref().map(serde_json::from_str)
                .transpose()?.unwrap_or_default();
            if !details.copies.is_empty() || !details.archive_deletion_previews.is_empty() {
                return Err(RetrySelectionError::SelectionChanged.into());
            }
            rows.push(RetryRow {
                id,
                outcome: enum_value(&outcome)?,
                dependencies: details.archive_blocked_by,
            });
        }
        let paths = rows.iter().filter(|row| row.outcome == JobOutcome::Blocked)
            .flat_map(|row| &row.dependencies).collect::<BTreeSet<_>>();
        let causes = archive_root_causes!($conn, $pg, source, paths);
        if !retry_rows_are_closed(&rows, &causes) {
            return Err(RetrySelectionError::SelectionChanged.into());
        }
    }};
}

// Text columns are already trimmed at publication. Media is stored as JSON text.
fn missing_predicate(pool: &Pool, tag: MissingTag) -> &'static str {
    match (tag, pool) {
        (MissingTag::Title, _) => "COALESCE(f.title, '') = ''",
        (MissingTag::Artist, _) => "COALESCE(f.artist, '') = ''",
        (MissingTag::Album, _) => "COALESCE(f.album, '') = ''",
        (MissingTag::Artwork, Pool::Sqlite(_)) => "json_extract(f.media, '$.has_cover') = 0",
        (MissingTag::Artwork, Pool::Postgres(_)) => "NOT flags.has_cover",
        (MissingTag::Lyrics, Pool::Sqlite(_)) => {
            "COALESCE(json_extract(f.media, '$.lyrics_bytes'), 0) = 0
             AND COALESCE(json_extract(f.media, '$.lyrics_unknown'), 0) = 0"
        }
        (MissingTag::Lyrics, Pool::Postgres(_)) => {
            "COALESCE(flags.lyrics_bytes, 0) = 0 AND NOT COALESCE(flags.lyrics_unknown, false)"
        }
    }
}

macro_rules! list_scope {
    ($pool:expr, $query:ident, $root:expr, $job:expr, $filter:expr) => {
        list_scope!($pool, $query, $root, $job, $filter, false)
    };
    ($pool:expr, $query:ident, $root:expr, $job:expr, $filter:expr, $count_missing:expr) => {{
        let filter = $filter;
        // Decode the JSON text once per file, including when counting all five fields together.
        let needs_flags = $count_missing || matches!(filter.missing, Some(MissingTag::Artwork | MissingTag::Lyrics));
        let flags = if needs_flags && matches!($pool, Pool::Postgres(_)) {
            " CROSS JOIN LATERAL json_to_record(f.media::json)
              AS flags(has_cover boolean, lyrics_bytes numeric, lyrics_unknown boolean)"
        } else {
            ""
        };
        if let Some(job) = $job {
            job_outcome_scope!($query, $root, job);
            $query.push(
                " LEFT JOIN inventory_files f ON f.id = i.file_id AND f.root_key = i.root_key
                  LEFT JOIN job_file_details d ON d.result_id = i.id",
            ).push(flags).push(" WHERE TRUE");
            if filter.reason.as_deref() == Some("missing_tags") {
                $query.push(" AND (i.reason = 'missing_tags' OR i.archive_missing IS NOT NULL)");
            } else if let Some(
                reason @ ("album_joined" | "album_disambiguated" | "album_merged"
                | "album_collision_kept" | "album_partial" | "fingerprint_unavailable_for_file"
                | "lyrics_unverified" | "archive_fingerprint_unavailable" | "archive_units_combined"),
            ) = filter.reason.as_deref() {
                $query.push(" AND (i.reason = ").push_bind(reason)
                    .push(" OR EXISTS (SELECT 1 FROM job_album_actions a WHERE a.result_id = i.id AND a.reason = ")
                    .push_bind(reason).push("))");
            } else if let Some(reason) = filter.reason.as_deref() {
                $query.push(" AND i.reason = ").push_bind(reason);
            }
            if let Some(status) = filter.status {
                $query
                    .push(" AND i.status = ")
                    .push_bind(item_status_name(status));
            }
            if let Some(change) = filter.observation {
                $query
                    .push(" AND i.observation = ")
                    .push_bind(change_name(change));
            }
            if let Some(outcomes) = filter.outcomes.as_deref() {
                if outcomes.is_empty() {
                    $query.push(" AND FALSE");
                } else {
                    $query.push(" AND (i.outcome IN (");
                    let mut selected = $query.separated(", ");
                    for outcome in outcomes {
                        selected.push_bind(outcome.as_str());
                    }
                    selected.push_unseparated(")");
                    if outcomes.contains(&JobOutcome::MissingTags) {
                        $query.push(" OR i.archive_missing IS NOT NULL");
                    }
                    $query.push(")");
                }
            } else if !filter.include_normal
                && filter.reason.is_none()
                && filter.observation.is_none()
                && filter.status.is_none()
            {
                $query.push(" AND i.outcome <> 'unchanged'");
            }
        } else {
            $query
                .push(" FROM inventory_files f")
                .push(flags)
                .push(" WHERE f.root_key = ")
                .push_bind($root)
                .push(" AND f.")
                .push(ACTIVE);
        }
        if let Some(tag) = filter.missing {
            $query.push(" AND f.availability = 'available' AND ").push(missing_predicate($pool, tag));
        }
        if let Some(directory) = filter
            .directory
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            // A component prefix fits an indexed range in both SQL collations.
            let expression = if $job.is_some() {
                "COALESCE(f.path, i.path)"
            } else {
                "f.path"
            };
            $query
                .push(" AND ")
                .push(expression)
                .push(" >= ")
                .push_bind(format!("{directory}/"))
                .push(" AND ")
                .push(expression)
                .push(" < ")
                .push_bind(format!("{directory}0"));
        }
        if let Some(search) = filter
            .q
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let pattern = super::like_pattern(search);
            $query
                .push(" AND (lower(f.path) LIKE lower(")
                .push_bind(pattern.clone())
                .push(") ESCAPE '!'");
            if $job.is_some() {
                $query
                    .push(" OR lower(i.path) LIKE lower(")
                    .push_bind(pattern.clone())
                    .push(") ESCAPE '!'")
                    .push(" OR lower(i.actual_path) LIKE lower(")
                    .push_bind(pattern)
                    .push(") ESCAPE '!'");
            }
            // Current tags are normalized in Rust for both library and job rows.
            let pattern = super::like_pattern(&normalized(search));
            for column in ["f.title", "f.artist", "f.album", "f.album_artist"] {
                $query.push(" OR ").push(column).push(" LIKE ")
                    .push_bind(pattern.clone()).push(" ESCAPE '!'");
            }
            $query.push(")");
        }
        let tags = &filter.tags;
        for (column, value) in [
            ("f.title", &tags.title),
            ("f.artist", &tags.artist),
            ("f.album", &tags.album),
            ("f.album_artist", &tags.album_artist),
            ("f.date", &tags.date),
        ] {
            if let Some(value) = value {
                $query
                    .push(" AND ")
                    .push(column)
                    .push(" = ")
                    .push_bind(normalized(value));
            }
        }
        for (column, value) in [("f.disc", tags.disc), ("f.track", tags.track)] {
            if let Some(value) = value {
                $query
                    .push(" AND ")
                    .push(column)
                    .push(" = ")
                    .push_bind(i64::from(value));
            }
        }
    }};
}

impl Store {
    pub(crate) async fn selected_archive_paths(
        &self,
        job_id: &str,
        root_key: &str,
    ) -> Result<BTreeMap<String, String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let paths: Vec<(String, String)> = sqlx::query_as(
                "SELECT i.path, f.path FROM job_inventory_inputs i
                 JOIN inventory_files f ON f.id = i.file_id
                 WHERE i.job_id = $1 AND f.root_key = $2
                   AND f.availability IN ('available', 'unreadable')",
            )
            .bind(job_id)
            .bind(root_key)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(paths.into_iter().collect())
        })
    }

    /// Fetch the cache for one bounded page of a destination's actual audio.
    /// The caller verifies every hit against the open file before using it.
    pub(crate) async fn album_media_cache(
        &self,
        root: &str,
        paths: &[&str],
    ) -> Result<std::collections::HashMap<String, CachedMedia>> {
        let mut cached = std::collections::HashMap::new();
        if paths.is_empty() {
            return Ok(cached);
        }
        with_pool!(&self.pool, pool, {
            let mut query = QueryBuilder::new(
                "SELECT id, path, revision, identity, version, media FROM inventory_files
                 WHERE availability = 'available' AND root_key = ",
            );
            query.push_bind(root).push(" AND path IN (");
            let mut list = query.separated(", ");
            for path in paths {
                list.push_bind(*path);
            }
            query.push(")");
            let mut tx = pool.begin().await?;
            let rows = query.build().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            for row in rows {
                let input = decode_input(&row)?;
                if let Some(entry) = cached_media(row.try_get("media")?, &input.file) {
                    cached.insert(input.path, entry);
                }
            }
            Ok(cached)
        })
    }

    pub(crate) async fn inventory_read(
        &self,
        root: &str,
        path: &str,
    ) -> Result<(Option<FileVersion>, Option<CachedMedia>)> {
        let read = self.inventory_read_status(root, path, false, false).await?;
        Ok((read.file, read.media))
    }

    pub(crate) async fn inventory_read_with_pending(
        &self,
        root: &str,
        path: &str,
    ) -> Result<(Option<FileVersion>, Option<CachedMedia>, bool)> {
        let read = self.inventory_read_status(root, path, true, false).await?;
        Ok((read.file, read.media, read.pending))
    }

    pub(crate) async fn inventory_read_for_comparison(
        &self,
        root: &str,
        path: &str,
    ) -> Result<InventoryRead> {
        self.inventory_read_status(root, path, true, true).await
    }

    async fn inventory_read_status(
        &self,
        root: &str,
        path: &str,
        check_pending: bool,
        comparison: bool,
    ) -> Result<InventoryRead> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(if comparison {
                ACTIVE_COMPARISON_PATH
            } else {
                ACTIVE_PATH
            })
            .bind(root)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            let pending = check_pending && inventory_path_pending(&mut tx, root, path).await?;
            tx.commit().await?;
            let Some(row) = row else {
                return Ok(InventoryRead {
                    pending,
                    ..InventoryRead::default()
                });
            };
            let file = decode_input(&row)?.file;
            let cached = if row.try_get::<&str, _>("availability")? == "available" {
                cached_media(row.try_get("media")?, &file)
            } else {
                None
            };
            let analysis = if comparison {
                let payload: Option<&str> = row.try_get("payload")?;
                payload.and_then(|payload| serde_json::from_str(payload).ok())
            } else {
                None
            };
            Ok(InventoryRead {
                file: Some(file),
                media: cached,
                pending,
                analysis,
            })
        })
    }

    pub async fn inventory_path(&self, root: &str, path: &str) -> Result<Option<FileVersion>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(
                "SELECT id, path, revision, identity, version FROM inventory_files
                 WHERE root_key = $1 AND path = $2 AND availability IN ('available', 'unreadable')",
            )
            .bind(root)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(row
                .as_ref()
                .map(decode_input)
                .transpose()?
                .map(|entry| entry.file))
        })
    }

    pub async fn inventory_file(&self, root: &str, id: &str) -> Result<Option<FileRecord>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(
                "SELECT id, path, revision, availability, media FROM inventory_files WHERE root_key = $1 AND id = $2",
            ).bind(root).bind(id).fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            row.as_ref().map(decode_record).transpose()
        })
    }

    pub(crate) async fn inventory_album_track(
        &self,
        root: &str,
        id: &str,
    ) -> Result<Option<(FileRecord, Option<AlbumTags>)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(
                "SELECT id, path, revision, availability, media FROM inventory_files
                 WHERE root_key = $1 AND id = $2 AND availability IN ('available', 'unreadable')",
            )
            .bind(root)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row.as_ref().map(decode_album_track).transpose()
        })
    }

    /// Read a physical album's candidate paths together with their native tag evidence.
    pub(crate) async fn inventory_album_tracks(
        &self,
        root: &str,
        directory: &str,
        discs: &BTreeSet<String>,
    ) -> Result<Vec<(FileRecord, Option<AlbumTags>)>> {
        ensure!(valid_path(directory), "invalid album directory");
        let suffix_position = i64::try_from(directory.chars().count())? + 2;
        with_pool!(&self.pool, pool, {
            let mut query = QueryBuilder::new(
                "SELECT id, path, revision, availability, media FROM inventory_files WHERE root_key = ",
            );
            query
                .push_bind(root)
                .push(" AND ")
                .push(ACTIVE)
                .push(" AND path >= ")
                .push_bind(format!("{directory}/"))
                .push(" AND path < ")
                .push_bind(format!("{directory}0"))
                .push(" AND (substr(path, CAST(")
                .push_bind(suffix_position)
                .push(" AS INTEGER)) NOT LIKE '%/%/%'");
            for disc in discs
                .iter()
                .filter(|disc| valid_path(disc) && disc.contains('/'))
            {
                let parent = format!("{directory}/{disc}");
                let suffix_position = i64::try_from(parent.chars().count())? + 2;
                query
                    .push(" OR (path >= ")
                    .push_bind(format!("{parent}/"))
                    .push(" AND path < ")
                    .push_bind(format!("{parent}0"))
                    .push(" AND substr(path, CAST(")
                    .push_bind(suffix_position)
                    .push(" AS INTEGER)) NOT LIKE '%/%')");
            }
            query.push(")");
            let mut tx = pool.begin().await?;
            let rows = query.build().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter().map(decode_album_track).collect()
        })
    }

    pub async fn inventory_target(
        &self,
        root: &str,
        id: &str,
    ) -> Result<Option<(FileRecord, FileVersion)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(
                "SELECT id, path, revision, identity, version, availability, media FROM inventory_files
                 WHERE root_key = $1 AND id = $2 AND availability IN ('available', 'unreadable')",
            ).bind(root).bind(id).fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            row.as_ref()
                .map(|row| Ok((decode_record(row)?, decode_input(row)?.file)))
                .transpose()
        })
    }

    pub async fn inventory_input(&self, root: &str, id: &str) -> Result<Option<InventoryInput>> {
        Ok(self
            .inventory_target(root, id)
            .await?
            .map(|(record, file)| InventoryInput {
                path: record.path,
                file,
            }))
    }

    pub async fn inventory_identity(
        &self,
        root: &str,
        identity: &str,
    ) -> Result<Vec<(String, FileVersion)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(
                "SELECT id, path, revision, identity, version FROM inventory_files
                 WHERE root_key = $1 AND identity = $2 AND availability IN ('available', 'unreadable')
                 ORDER BY path",
            ).bind(root).bind(identity).fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter()
                .map(|row| {
                    let entry = decode_input(row)?;
                    Ok((entry.path, entry.file))
                })
                .collect()
        })
    }

    pub async fn inventory_descendants(
        &self,
        root: &str,
        directory: &str,
        recursive: bool,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<InventoryInput>> {
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let end = (!directory.is_empty()).then(|| format!("{directory}0"));
        let suffix_position = i64::try_from(prefix.chars().count())? + 1;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new(
                "SELECT id, path, revision, identity, version FROM inventory_files WHERE root_key = ",
            );
            query
                .push_bind(root)
                .push(" AND ")
                .push(ACTIVE)
                .push(" AND path > ")
                .push_bind(after.unwrap_or(""));
            if let Some(end) = end.as_ref() {
                query
                    .push(" AND path >= ")
                    .push_bind(&prefix)
                    .push(" AND path < ")
                    .push_bind(end);
            }
            if !recursive {
                query
                    .push(" AND substr(path, CAST(")
                    .push_bind(suffix_position)
                    .push(" AS INTEGER)) NOT LIKE '%/%'");
            }
            query
                .push(" ORDER BY path LIMIT ")
                .push_bind(i64::from(limit));
            let rows = query.build().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter().map(decode_input).collect()
        })
    }

    pub async fn observe_file(
        &self,
        root: &str,
        observation: &InventoryObservation,
    ) -> Result<Publish> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            let result = publish(&mut tx, root, observation).await?;
            tx.commit().await?;
            Ok(result)
        })
    }

    pub(crate) async fn record_file_scan(
        &self,
        root: &str,
        observation: &InventoryObservation,
    ) -> Result<Option<FileScanResult>> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            if scan_observation_pending(&mut tx, root, observation).await? {
                tx.commit().await?;
                return Ok(None);
            }
            let Publish::Applied {
                file_id,
                change,
                replaced_file_id,
            } = publish(&mut tx, root, observation).await?
            else {
                tx.commit().await?;
                return Ok(None);
            };
            let file = if let Some(id) = file_id {
                if matches!(
                    &observation.change,
                    ObservationChange::Read { .. } | ObservationChange::Move { .. }
                ) {
                    // A single-file refresh makes this file available to imported
                    // mode. The first directory scan still owns event publication.
                    sqlx::query("UPDATE inventory_files SET first_scan_job_id = '' WHERE id = $1 AND first_scan_job_id IS NULL")
                        .bind(&id)
                        .execute(&mut *tx)
                        .await?;
                }
                sqlx::query(
                    "SELECT id, path, revision, availability, media FROM inventory_files
                     WHERE id = $1 AND availability IN ('available', 'unreadable')",
                )
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?
                .as_ref()
                .map(decode_record)
                .transpose()?
            } else {
                None
            };
            tx.commit().await?;
            Ok(Some(FileScanResult {
                change,
                file,
                replaced_file_id,
            }))
        })
    }

    /// A directory worker has read a file successfully and may later fail
    /// before writing any output. Bind the job's original input now so such
    /// a result still refers to the verified file. Keep existing freezes.
    pub async fn observe_job_file(
        &self,
        root: &str,
        job_id: &str,
        original: &str,
        observation: &InventoryObservation,
    ) -> Result<Publish> {
        let ObservationChange::Read { identity, .. } = &observation.change else {
            anyhow::bail!("job input binding requires a verified file read");
        };
        ensure!(valid_path(original), "invalid job inventory input path");
        with_inventory_write!(&self.pool, tx, pg, root, {
            let valid_job: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND root_key = $2)",
            )
            .bind(job_id)
            .bind(root)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(valid_job, "job belongs to a different music root");
            let bound: Option<String> = sqlx::query_scalar(
                "SELECT file_id FROM job_inventory_inputs WHERE job_id = $1 AND path = $2",
            )
            .bind(job_id)
            .bind(original)
            .fetch_optional(&mut *tx)
            .await?;
            if bound.as_ref().is_some_and(|bound| {
                observation
                    .expected
                    .as_ref()
                    .is_none_or(|expected| expected.id != *bound || expected.identity != *identity)
            }) || inventory_path_pending(&mut tx, root, &observation.path).await?
            {
                tx.commit().await?;
                return Ok(Publish::Stale);
            }
            let receipt = publish(&mut tx, root, observation).await?;
            if bound.is_none()
                && let Publish::Applied {
                    file_id: Some(id), ..
                } = &receipt
            {
                sqlx::query(
                    "INSERT INTO job_inventory_inputs (job_id, file_id, path, file_revision, identity, version)
                     VALUES ($1, $2, $3, 0, '', '')",
                ).bind(job_id).bind(id).bind(original).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok(receipt)
        })
    }

    pub async fn record_scan_observation(
        &self,
        root: &str,
        job_id: &str,
        observation: &InventoryObservation,
        item: &JobItem,
    ) -> Result<Publish> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            let correct_root: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND root_key = $2)",
            )
            .bind(job_id)
            .bind(root)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(correct_root, "job belongs to a different music root");
            if scan_observation_pending(&mut tx, root, observation).await? {
                tx.commit().await?;
                return Ok(Publish::Stale);
            }
            let receipt = if observation.path.is_empty()
                && matches!(
                    observation.change,
                    ObservationChange::Unreadable { identity: None }
                ) {
                applied(None, InventoryChange::Unreadable, None)
            } else {
                publish(&mut tx, root, observation).await?
            };
            if let Publish::Applied {
                file_id,
                change,
                replaced_file_id,
            } = &receipt
            {
                let mut item = item.clone();
                item.status = match (&observation.change, change) {
                    (ObservationChange::Unreadable { .. }, _) => ItemStatus::Failed,
                    (_, InventoryChange::Unchanged) => ItemStatus::Unchanged,
                    _ => ItemStatus::Updated,
                };
                write_file_item!(
                    &mut *tx,
                    job_id,
                    &item,
                    file_id.as_deref(),
                    replaced_file_id.as_deref(),
                    Some(*change)
                );
                sqlx::query(
                    "DELETE FROM task_file_work
                     WHERE job_id = $1 AND stage = 'library_scan' AND path = $2",
                )
                .bind(job_id)
                .bind(&observation.path)
                .execute(&mut *tx)
                .await?;
                if matches!(
                    observation.change,
                    ObservationChange::Read { .. } | ObservationChange::Move { .. }
                ) {
                    sqlx::query(
                        "INSERT INTO inventory_scan_entries (job_id, file_id, file_revision)
                         SELECT $1, id, revision FROM inventory_files
                         WHERE id = $2 AND (first_scan_job_id IS NULL OR first_scan_job_id = '')
                         ON CONFLICT (job_id, file_id) DO UPDATE SET
                            file_revision = excluded.file_revision",
                    )
                    .bind(job_id)
                    .bind(file_id.as_deref())
                    .execute(&mut *tx)
                    .await?;
                }
            }
            tx.commit().await?;
            Ok(receipt)
        })
    }

    pub async fn inventory_revision(&self, root: &str) -> Result<i64> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let revision =
                sqlx::query_scalar("SELECT revision FROM inventory_revisions WHERE root_key = $1")
                    .bind(root)
                    .fetch_optional(&mut *tx)
                    .await?
                    .unwrap_or(0);
            tx.commit().await?;
            Ok(revision)
        })
    }

    pub async fn missing_tag_counts(
        &self,
        root: &str,
        filter: &FileFilter,
    ) -> Result<MissingTagCounts> {
        let mut scope = filter.clone();
        scope.missing = None;
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT COALESCE(MAX(f.revision), 0), COUNT(*)");
            for tag in [
                MissingTag::Title,
                MissingTag::Artist,
                MissingTag::Album,
                MissingTag::Artwork,
                MissingTag::Lyrics,
            ] {
                query
                    .push(", COUNT(*) FILTER (WHERE f.availability = 'available' AND ")
                    .push(missing_predicate(&self.pool, tag))
                    .push(")");
            }
            list_scope!(&self.pool, query, root, None::<&str>, &scope, true);
            let (max_revision, total, title, artist, album, artwork, lyrics) = query
                .build_query_as::<(i64, i64, i64, i64, i64, i64, i64)>()
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(MissingTagCounts {
                max_revision,
                total,
                title,
                artist,
                album,
                artwork,
                lyrics,
            })
        })
    }

    pub async fn inventory_files(
        &self,
        root: &str,
        filter: &FileFilter,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<FileRecord>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT ");
            query.push(RECORD_COLUMNS);
            list_scope!(&self.pool, query, root, None::<&str>, filter);
            query
                .push(" ORDER BY f.path LIMIT ")
                .push_bind(i64::from(limit))
                .push(" OFFSET ")
                .push_bind(i64::from(offset));
            let rows = query.build().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter().map(decode_record).collect()
        })
    }

    pub async fn job_files(
        &self,
        root: &str,
        job_id: &str,
        filter: &FileFilter,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<JobFile>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT ");
            query
                .push(RECORD_COLUMNS)
                .push(", ")
                .push(RESULT_COLUMNS)
                .push(LIST_DETAILS);
            list_scope!(&self.pool, query, root, Some(job_id), filter);
            query
                .push(" ORDER BY i.path, i.id LIMIT ")
                .push_bind(i64::from(limit))
                .push(" OFFSET ")
                .push_bind(i64::from(offset));
            let rows = query.build().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter()
                .map(|row| Ok(decode_job_diagnostic(row)?.file))
                .collect()
        })
    }

    pub(crate) async fn job_diagnostics(
        &self,
        root: &str,
        job_id: &str,
        filter: &FileFilter,
        offset: u32,
        limit: u32,
    ) -> Result<Option<JobDiagnosticsPage>> {
        self.read_job_diagnostics(root, job_id, DiagnosticRows::Page(filter, offset, limit))
            .await
    }

    pub(crate) async fn review_job_retry_selection(
        &self,
        root: &str,
        source: &str,
        ids: &[String],
    ) -> Result<()> {
        let pg = matches!(&self.pool, Pool::Postgres(_));
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(snapshot_begin(pg)).await?;
            review_retry_selection!(&mut *tx, pg, root, source, ids, None);
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn job_file_details(
        &self,
        root: &str,
        job_id: &str,
        row_id: &str,
    ) -> Result<Option<JobFileDetails>> {
        Ok(self
            .read_job_diagnostics(root, job_id, DiagnosticRows::One(row_id))
            .await?
            .and_then(|mut page| page.rows.pop())
            .map(|row| row.details))
    }

    async fn read_job_diagnostics(
        &self,
        root: &str,
        job_id: &str,
        selection: DiagnosticRows<'_>,
    ) -> Result<Option<JobDiagnosticsPage>> {
        let pg = matches!(&self.pool, Pool::Postgres(_));
        let include_all = FileFilter {
            include_normal: true,
            ..FileFilter::default()
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(snapshot_begin(pg)).await?;
            let revisions: Option<(i64, i64)> = sqlx::query_as(
                "SELECT j.revision, COALESCE(r.revision, 0) FROM jobs j
                 LEFT JOIN inventory_revisions r ON r.root_key = j.root_key
                 WHERE j.root_key = $1 AND j.id = $2",
            )
            .bind(root)
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((job_revision, inventory_revision)) = revisions else {
                tx.commit().await?;
                return Ok(None);
            };
            let mut query = QueryBuilder::new("SELECT ");
            query
                .push(RECORD_COLUMNS)
                .push(", ")
                .push(RESULT_COLUMNS)
                .push(", d.details AS saved_details");
            let filter = match selection {
                DiagnosticRows::Page(filter, ..) => filter,
                DiagnosticRows::One(_) => &include_all,
            };
            list_scope!(&self.pool, query, root, Some(job_id), filter);
            match selection {
                DiagnosticRows::Page(_, offset, limit) => {
                    query
                        .push(" ORDER BY i.path, i.id LIMIT ")
                        .push_bind(i64::from(limit))
                        .push(" OFFSET ")
                        .push_bind(i64::from(offset));
                }
                DiagnosticRows::One(row) => {
                    query.push(" AND i.id = ").push_bind(row);
                }
            }
            let rows = query.build().fetch_all(&mut *tx).await?;
            let mut rows = rows
                .iter()
                .map(decode_job_diagnostic)
                .collect::<Result<Vec<_>>>()?;
            enrich_diagnostics!(&mut *tx, pg, root, job_id, rows);
            tx.commit().await?;
            Ok(Some(JobDiagnosticsPage {
                rows,
                snapshot: format!("{job_revision}:{inventory_revision}"),
            }))
        })
    }

    pub async fn job_records(
        &self,
        root: &str,
        job_id: &str,
        ids: &[String],
    ) -> Result<Vec<JobFile>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let input = serde_json::to_string(ids)?;
        let (ids_table, close) = match &self.pool {
            Pool::Sqlite(_) => ("json_each(", ")"),
            Pool::Postgres(_) => ("jsonb_array_elements_text(CAST(", " AS jsonb))"),
        };
        let filter = FileFilter {
            include_normal: true,
            ..FileFilter::default()
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT ");
            query
                .push(RECORD_COLUMNS)
                .push(", ")
                .push(RESULT_COLUMNS)
                .push(LIST_DETAILS);
            list_scope!(&self.pool, query, root, Some(job_id), &filter);
            query
                .push(" AND i.file_id IN (SELECT value FROM ")
                .push(ids_table)
                .push_bind(&input)
                .push(close)
                .push(") ORDER BY i.path, i.id");
            let rows = query.build().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            rows.iter()
                .map(|row| Ok(decode_job_diagnostic(row)?.file))
                .collect()
        })
    }

    pub async fn reason_counts(&self, id: &str) -> Result<BTreeMap<String, i64>> {
        self.job_reason_counts(id, None).await
    }

    pub(crate) async fn job_reason_counts(
        &self,
        id: &str,
        scope: Option<(&str, &FileFilter)>,
    ) -> Result<BTreeMap<String, i64>> {
        use crate::domain::organization::album_root_for;
        use futures_util::TryStreamExt;
        use std::collections::HashSet;

        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut counts = BTreeMap::new();
            let mut folders = HashSet::new();
            {
                let mut query = QueryBuilder::new(
                    "WITH scoped AS (SELECT i.id, i.reason, i.actual_path, i.missing",
                );
                if let Some((root, filter)) = scope {
                    list_scope!(&self.pool, query, root, Some(id), filter);
                } else {
                    query
                        .push(" FROM job_items i WHERE i.job_id = ")
                        .push_bind(id);
                }
                query
                    .push(
                        ") SELECT reason, COUNT(*), CASE WHEN reason = 'album_mixed_releases'
                        THEN actual_path END AS mixed_path
                     FROM scoped WHERE reason IS NOT NULL GROUP BY reason, mixed_path
                     UNION ALL
                     SELECT a.reason, COUNT(*), NULL FROM job_album_actions a
                     JOIN scoped i ON i.id = a.result_id
                     WHERE i.reason IS DISTINCT FROM a.reason GROUP BY a.reason
                     UNION ALL
                     SELECT 'missing_tags', COUNT(*), NULL FROM scoped i
                     WHERE i.reason IS DISTINCT FROM 'missing_tags' AND i.missing <> '[]'
                       AND EXISTS (SELECT 1 FROM jobs WHERE id = ",
                    )
                    .push_bind(id)
                    .push(" AND kind = 'archive_music') HAVING COUNT(*) > 0");
                let mut rows = query
                    .build_query_as::<(String, i64, Option<String>)>()
                    .fetch(&mut *tx);
                while let Some((reason, count, path)) = rows.try_next().await? {
                    *counts.entry(reason).or_insert(0) += count;
                    if let Some(path) = path {
                        folders.insert(album_root_for(&path));
                    }
                }
            }
            if !folders.is_empty() {
                counts.insert("album_mixed_directories".into(), folders.len() as i64);
            }
            tx.commit().await?;
            Ok(counts)
        })
    }

    pub async fn job_outcome_counts(
        &self,
        root: &str,
        job_id: &str,
    ) -> Result<Vec<JobOutcomeCount>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT i.outcome, COUNT(*)");
            job_outcome_scope!(query, root, job_id);
            query.push(" GROUP BY i.outcome ORDER BY i.outcome");
            let counts: Vec<(String, i64)> = query.build_query_as().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            counts
                .into_iter()
                .map(|(outcome, count)| {
                    Ok(JobOutcomeCount {
                        outcome: enum_value::<JobOutcome>(&outcome)?,
                        count,
                    })
                })
                .collect()
        })
    }

    pub async fn matching_file_ids(
        &self,
        root: &str,
        job_id: Option<&str>,
        filter: &FileFilter,
    ) -> Result<Vec<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT f.id");
            list_scope!(&self.pool, query, root, job_id, filter);
            if job_id.is_some() {
                query.push(" AND f.").push(ACTIVE);
            }
            query.push(" ORDER BY f.path, f.id");
            let ids = query.build_query_scalar().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            Ok(ids)
        })
    }

    pub async fn inventory_records(&self, root: &str, ids: &[String]) -> Result<Vec<FileRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let input = serde_json::to_string(ids)?;
        let from = match &self.pool {
            Pool::Sqlite(_) => "SELECT DISTINCT value AS id FROM json_each($2)",
            Pool::Postgres(_) => {
                "SELECT DISTINCT value AS id FROM jsonb_array_elements_text(CAST($2 AS jsonb))"
            }
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT ");
            query
                .push(RECORD_COLUMNS)
                .push(" FROM inventory_files f JOIN (")
                .push(from)
                .push(") s ON s.id = f.id WHERE f.root_key = $1 ORDER BY f.path, f.id");
            let rows = query
                .build()
                .bind(root)
                .bind(input)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            rows.iter().map(decode_record).collect()
        })
    }

    /// Resolve both membership and selection availability from one SQL snapshot.
    pub async fn selection_review(
        &self,
        root: &str,
        job_id: Option<&str>,
        filter: &FileFilter,
        ids: &[String],
    ) -> Result<SelectionReview> {
        let ids = serde_json::to_string(ids)?;
        let selected = match &self.pool {
            Pool::Sqlite(_) => "SELECT DISTINCT value AS id FROM json_each(",
            Pool::Postgres(_) => "SELECT DISTINCT value AS id FROM jsonb_array_elements_text(CAST(",
        };
        let end = match &self.pool {
            Pool::Sqlite(_) => ")",
            Pool::Postgres(_) => " AS jsonb))",
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("WITH matched AS (SELECT f.id");
            list_scope!(&self.pool, query, root, job_id, filter);
            if job_id.is_some() {
                query.push(" AND f.").push(ACTIVE);
            }
            query
                .push("), selected AS (")
                .push(selected)
                .push_bind(ids)
                .push(end)
                .push(
                    ") SELECT s.id, CAST(CASE WHEN f.id IS NULL THEN 0 ELSE 1 END AS BIGINT),
                               CAST(CASE WHEN m.id IS NULL THEN 0 ELSE 1 END AS BIGINT),
                               (SELECT COUNT(*) FROM matched)
                       FROM selected s
                       LEFT JOIN inventory_files f ON f.id = s.id AND f.root_key = ",
                )
                .push_bind(root)
                .push(" AND f.")
                .push(ACTIVE)
                .push(
                    " LEFT JOIN matched m ON m.id = s.id
                        UNION ALL SELECT NULL, 0, 0, (SELECT COUNT(*) FROM matched)",
                );
            let rows: Vec<(Option<String>, i64, i64, i64)> =
                query.build_query_as().fetch_all(&mut *tx).await?;
            tx.commit().await?;
            let mut result = SelectionReview::default();
            for (id, available, matched, matching) in rows {
                result.matching = matching;
                if let Some(id) = id {
                    result.total += 1;
                    if available == 0 {
                        result.unavailable += 1;
                        result.unavailable_ids.push(id);
                    } else if matched == 0 {
                        result.hidden += 1;
                        result.hidden_ids.push(id);
                    }
                }
            }
            // Only a checked header needs the hidden IDs to deselect locally.
            // Avoid echoing large selections while searching for new matches.
            if result.matching == 0
                || result.total - result.hidden - result.unavailable != result.matching
            {
                result.hidden_ids.clear();
            } else {
                result.hidden_ids.sort_unstable();
            }
            result.unavailable_ids.sort_unstable();
            Ok(result)
        })
    }

    #[cfg(test)]
    pub(crate) async fn create_inventory_job(
        &self,
        job: &Job,
        root: &str,
        ids: &[String],
    ) -> Result<()> {
        self.create_selected_job(job, root, ids, None, None, None)
            .await
    }

    /// Freeze the ID and its current path before the job is visible to a worker.
    pub async fn create_inventory_job_with_preferences(
        &self,
        job: &Job,
        root: &str,
        ids: &[String],
        remember_configuration: bool,
    ) -> Result<()> {
        let memory = if remember_configuration {
            let inputs = self.active_selection(root, ids).await?;
            let directory = common_parent_directory(inputs.iter().map(|input| input.path.as_str()));
            Some(SelectionMemory { inputs, directory })
        } else {
            None
        };
        self.create_selected_job(job, root, ids, None, None, memory)
            .await
    }

    pub(crate) async fn active_selection(
        &self,
        root: &str,
        ids: &[String],
    ) -> Result<Vec<InventoryInput>> {
        let ids = serde_json::to_string(ids)?;
        with_pool!(&self.pool, pool, {
            let pg = matches!(self.pool, Pool::Postgres(_));
            let mut tx = pool.begin().await?;
            let inputs = active_selected_inputs!(&mut *tx, pg, root, &ids, None);
            tx.commit().await?;
            Ok(inputs)
        })
    }

    pub(crate) async fn create_selected_job(
        &self,
        job: &Job,
        root: &str,
        ids: &[String],
        retry_source: Option<&str>,
        max_revision: Option<i64>,
        memory: Option<SelectionMemory>,
    ) -> Result<()> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            if let Some(source) = retry_source {
                // Resume and duplicate actions use this lock. Inventory
                // identity and path remain protected until the IDs are sealed.
                lock_queue!(&mut *tx);
                review_retry_selection!(&mut *tx, pg, root, source, ids, Some(job.kind));
            }
            let (frozen, ids, current) =
                resolve_selected_job!(&mut *tx, pg, root, job, ids, max_revision);
            let position = insert_job!(&mut *tx, &frozen, root);
            save_selected_inputs!(&mut *tx, pg, root, &frozen, &ids);
            if retry_source.is_none()
                && let Some(memory) = memory
                && same_selected_inputs(&memory.inputs, &current)
                && let Some(config) = ManualJobConfig::from_job(&frozen)
            {
                super::preferences::save_configuration!(
                    &mut *tx,
                    root,
                    &memory.directory,
                    &config,
                    position
                );
            }
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn frozen_input_count(&self, id: &str) -> Result<i64> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let count =
                sqlx::query_scalar("SELECT COUNT(*) FROM job_path_identities WHERE job_id = $1")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            tx.commit().await?;
            Ok(count)
        })
    }

    #[cfg(test)]
    pub(crate) async fn job_inventory_inputs(
        &self,
        job_id: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<InventoryInput>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query(
                "SELECT file_id AS id, path, file_revision AS revision, identity, version
                 FROM job_inventory_inputs WHERE job_id = $1 AND path > $2 ORDER BY path LIMIT $3",
            )
            .bind(job_id)
            .bind(after.unwrap_or(""))
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.iter().map(decode_input).collect()
        })
    }

    pub async fn job_inventory_input(
        &self,
        job_id: &str,
        path: &str,
    ) -> Result<Option<InventoryInput>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query(
                "SELECT file_id AS id, path, file_revision AS revision, identity, version
                 FROM job_inventory_inputs WHERE job_id = $1 AND path = $2",
            )
            .bind(job_id)
            .bind(path)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row.as_ref().map(decode_input).transpose()
        })
    }

    pub async fn put_file_item(
        &self,
        job_id: &str,
        file_id: Option<&str>,
        item: &JobItem,
    ) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            write_file_item!(&mut *tx, job_id, item, file_id, None, None);
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn prune_inventory(&self, limit: u32) -> Result<u64> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let result = sqlx::query(
                "DELETE FROM inventory_files WHERE id IN (
                    SELECT f.id FROM inventory_files f
                    WHERE f.availability IN ('removed', 'replaced')
                      AND NOT EXISTS (SELECT 1 FROM job_items i WHERE i.file_id = f.id)
                      AND NOT EXISTS (SELECT 1 FROM job_items i WHERE i.replaced_file_id = f.id)
                      AND NOT EXISTS (SELECT 1 FROM job_inventory_inputs i WHERE i.file_id = f.id)
                      AND NOT EXISTS (SELECT 1 FROM inventory_scan_entries i WHERE i.file_id = f.id)
                      AND NOT EXISTS (SELECT 1 FROM refinement_inputs i WHERE i.file_id = f.id)
                      AND NOT EXISTS (
                          SELECT 1 FROM jobs j JOIN file_intents i ON i.job_id = j.id
                          WHERE j.root_key = f.root_key AND
                            (i.path = f.path OR i.inventory_source = f.path OR i.inventory_target = f.path)
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM jobs j JOIN job_path_identities i ON i.job_id = j.id
                          WHERE j.root_key = f.root_key AND i.path = f.path
                      )
                    ORDER BY f.id LIMIT $1
                 )",
            )
            .bind(i64::from(limit))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected())
        })
    }
}

async fn scan_observation_pending<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    root: &str,
    observation: &InventoryObservation,
) -> Result<bool>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: Encode<'a, DB> + Type<DB>,
    for<'a> bool: Decode<'a, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    if inventory_path_pending(tx, root, &observation.path).await? {
        return Ok(true);
    }
    match &observation.change {
        ObservationChange::Move { source, .. } | ObservationChange::MoveAndWrite { source, .. } => {
            inventory_path_pending(tx, root, source).await
        }
        _ => Ok(false),
    }
}

async fn inventory_path_pending<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    root: &str,
    path: &str,
) -> Result<bool>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: Encode<'a, DB> + Type<DB>,
    for<'a> bool: Decode<'a, DB> + Type<DB>,
    usize: ColumnIndex<DB::Row>,
{
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM file_intents i JOIN jobs j ON j.id = i.job_id
             WHERE j.root_key = $1 AND i.inventory_source = $2
            UNION ALL
            SELECT 1 FROM file_intents i JOIN jobs j ON j.id = i.job_id
             WHERE j.root_key = $1 AND i.inventory_target = $2
            UNION ALL
            SELECT 1 FROM album_copy_proofs c JOIN jobs j ON j.id = c.job_id
             JOIN file_intents i ON i.job_id = c.job_id AND i.path = c.path
             WHERE j.root_key = $1 AND c.target = $2 AND i.inventory_source IS NOT NULL
         )",
    )
    .bind(root)
    .bind(path)
    .fetch_one(&mut **tx)
    .await?)
}

impl Store {
    /// A resumed planner may mark the same scope again. A different scope
    /// requires dropping the previous unpublished intent first.
    pub async fn mark_file_inventory_scope(
        &self,
        job_id: &str,
        key: &str,
        source: &str,
        target: &str,
    ) -> Result<()> {
        ensure!(
            valid_path(source) && valid_path(target),
            "invalid file inventory scope"
        );
        begin_write!(&self.pool, pool, tx, {
            let pg = matches!(&self.pool, Pool::Postgres(_));
            let root: String = sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                .bind(job_id)
                .fetch_one(&mut *tx)
                .await?;
            lock_inventory_root!(tx, pg, &root);
            let written = sqlx::query(
                "UPDATE file_intents SET inventory_source = $3, inventory_target = $4
                 WHERE job_id = $1 AND path = $2
                   AND (inventory_source IS NULL OR inventory_source = $3)
                   AND (inventory_target IS NULL OR inventory_target = $4)",
            )
            .bind(job_id)
            .bind(key)
            .bind(source)
            .bind(target)
            .execute(&mut *tx)
            .await?;
            ensure!(
                written.rows_affected() == 1,
                "missing or changed file inventory scope"
            );
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn inventory_path_pending(&self, root: &str, path: &str) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let pending = inventory_path_pending(&mut tx, root, path).await?;
            tx.commit().await?;
            Ok(pending)
        })
    }
}

impl Store {
    pub async fn clear_file_inventory_scope(&self, job_id: &str, key: &str) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            let pg = matches!(&self.pool, Pool::Postgres(_));
            let root: Option<String> =
                sqlx::query_scalar("SELECT root_key FROM jobs WHERE id = $1")
                    .bind(job_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(root) = root {
                lock_inventory_root!(tx, pg, &root);
                sqlx::query(
                    "UPDATE file_intents SET inventory_source = NULL, inventory_target = NULL
                     WHERE job_id = $1 AND path = $2",
                )
                .bind(job_id)
                .bind(key)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }
}
