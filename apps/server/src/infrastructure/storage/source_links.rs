use std::collections::HashMap;

use anyhow::{Result, ensure};
use sqlx::{Database, Decode, Encode, Executor, IntoArguments, QueryBuilder, Transaction, Type};

use super::{Pool, Store};
use crate::domain::{
    inventory::FileVersion, media::Media, refinement::Catalog, source_cache::SourceLink,
};

#[derive(Clone, Debug)]
pub struct SourceAlbumCandidate {
    pub file_id: String,
    pub link: SourceLink,
    pub media: Media,
}

impl Store {
    pub async fn source_links(
        &self,
        root: &str,
        file_id: &str,
        catalog: Catalog,
    ) -> Result<Vec<SourceLink>> {
        let catalog = catalog_name(catalog)?;
        let rows: Vec<String> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_scalar(
                "SELECT link.payload FROM source_links link
                 JOIN inventory_files file ON file.id = link.file_id AND file.root_key = link.root_key
                 WHERE link.root_key = $1 AND link.file_id = $2 AND link.catalog = $3
                    AND file.availability IN ('available', 'unreadable')
                 ORDER BY link.slot",
            )
            .bind(root)
            .bind(file_id)
            .bind(catalog)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows
        });
        rows.iter()
            .map(|payload| Ok(serde_json::from_str(payload)?))
            .collect()
    }

    pub async fn source_links_for_files(
        &self,
        root: &str,
        ids: &[String],
        catalog: Catalog,
    ) -> Result<HashMap<String, Vec<SourceLink>>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let input = serde_json::to_string(ids)?;
        let catalog = catalog_name(catalog)?;
        let ids_query = match &self.pool {
            Pool::Sqlite(_) => "SELECT DISTINCT value AS id FROM json_each($2)",
            Pool::Postgres(_) => {
                "SELECT DISTINCT value AS id FROM jsonb_array_elements_text(CAST($2 AS jsonb))"
            }
        };
        let rows: Vec<(String, String)> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let mut query = QueryBuilder::new("SELECT link.file_id, link.payload FROM (");
            query.push(ids_query).push(
                ") wanted
                 JOIN source_links link ON link.file_id = wanted.id
                 JOIN inventory_files file ON file.id = link.file_id AND file.root_key = link.root_key
                 WHERE link.root_key = $1 AND link.catalog = $3
                    AND file.availability IN ('available', 'unreadable')
                 ORDER BY link.file_id, link.slot",
            );
            let rows = query
                .build_query_as()
                .bind(root)
                .bind(input)
                .bind(catalog)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            rows
        });
        let mut links: HashMap<String, Vec<SourceLink>> = HashMap::new();
        for (id, payload) in rows {
            links
                .entry(id)
                .or_default()
                .push(serde_json::from_str(&payload)?);
        }
        Ok(links)
    }

    /// Use the returned row's file ID and album ID as the next cursor.
    pub async fn source_album_candidates(
        &self,
        root: &str,
        catalog: Catalog,
        album_key: &str,
        after: Option<(&str, &str)>,
        limit: u32,
    ) -> Result<Vec<SourceAlbumCandidate>> {
        if album_key.is_empty() {
            return Ok(Vec::new());
        }
        let catalog = catalog_name(catalog)?;
        // Inventory IDs are nonempty UUIDs, so this cursor includes every row.
        let (after_file, after_album) = after.unwrap_or(("", ""));
        let rows: Vec<(String, String, String)> = with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as(
                "SELECT link.file_id, link.payload, file.media FROM source_links link
                 JOIN inventory_files file ON file.id = link.file_id AND file.root_key = link.root_key
                 WHERE link.root_key = $1 AND link.catalog = $2 AND link.album_key = $3
                    AND (link.file_id, link.album_id) > ($4, $5) AND file.availability = 'available'
                 ORDER BY link.file_id, link.album_id LIMIT $6",
            )
            .bind(root)
            .bind(catalog)
            .bind(album_key)
            .bind(after_file)
            .bind(after_album)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows
        });
        rows.into_iter()
            .map(|(file_id, link, media)| {
                Ok(SourceAlbumCandidate {
                    file_id,
                    link: serde_json::from_str(&link)?,
                    media: serde_json::from_str(&media)?,
                })
            })
            .collect()
    }

    /// Guard the write with the current inventory record under the root write lock.
    /// The caller supplies the version corresponding to its verified evidence.
    pub async fn save_source_link(
        &self,
        root: &str,
        expected: &FileVersion,
        link: &SourceLink,
    ) -> Result<bool> {
        with_inventory_write!(&self.pool, tx, pg, root, {
            if !current(&mut tx, root, expected).await? {
                tx.rollback().await?;
                return Ok(false);
            }
            upsert(&mut tx, root, &expected.id, link).await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    /// Clear a single edition association. True means the guarded clear
    /// succeeded, including when that association was already absent.
    pub async fn delete_source_link(
        &self,
        root: &str,
        expected: &FileVersion,
        catalog: Catalog,
        album_id: &str,
    ) -> Result<bool> {
        let catalog = catalog_name(catalog)?;
        with_inventory_write!(&self.pool, tx, pg, root, {
            if !current(&mut tx, root, expected).await? {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query(
                "DELETE FROM source_links
                 WHERE root_key = $1 AND file_id = $2 AND catalog = $3 AND album_id = $4",
            )
            .bind(root)
            .bind(&expected.id)
            .bind(catalog)
            .bind(album_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(true)
        })
    }
}

pub(super) async fn upsert<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    root: &str,
    file_id: &str,
    link: &SourceLink,
) -> Result<()>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: Encode<'a, DB> + Type<DB>,
    for<'a> i64: Encode<'a, DB> + Type<DB>,
{
    let catalog = catalog_name(link.matched.catalog)?;
    let album_id = &link.matched.album_id;
    ensure!(!album_id.is_empty(), "source link album ID is empty");
    let payload = serde_json::to_string(link)?;
    let slot = i64::from(link.slot);
    sqlx::query(
        "DELETE FROM source_links
         WHERE file_id = $1 AND catalog = $2 AND slot = $3 AND album_id <> $4",
    )
    .bind(file_id)
    .bind(catalog.as_str())
    .bind(slot)
    .bind(album_id.as_str())
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO source_links (root_key, file_id, catalog, album_id, slot, album_key, payload)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (file_id, catalog, album_id) DO UPDATE
            SET slot = excluded.slot, album_key = excluded.album_key, payload = excluded.payload
         WHERE source_links.slot IS DISTINCT FROM excluded.slot
            OR source_links.album_key IS DISTINCT FROM excluded.album_key
            OR source_links.payload IS DISTINCT FROM excluded.payload",
    )
    .bind(root)
    .bind(file_id)
    .bind(catalog.as_str())
    .bind(album_id.as_str())
    .bind(slot)
    .bind(link.album_key.as_str())
    .bind(payload.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn catalog_name(catalog: Catalog) -> Result<String> {
    // Use the domain's persisted names instead of a second catalog mapping.
    Ok(serde_json::to_value(catalog)?
        .as_str()
        .expect("catalog serializes as a string")
        .to_owned())
}

async fn current<DB: Database>(
    tx: &mut Transaction<'_, DB>,
    root: &str,
    expected: &FileVersion,
) -> Result<bool>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'a> &'a str: Encode<'a, DB> + Type<DB>,
    for<'a> i64: Encode<'a, DB> + Type<DB>,
    for<'a> bool: Decode<'a, DB> + Type<DB>,
    usize: sqlx::ColumnIndex<DB::Row>,
{
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM inventory_files WHERE root_key = $1 AND id = $2 AND revision = $3
                AND identity = $4 AND version = $5 AND availability = 'available'
         )",
    )
    .bind(root)
    .bind(expected.id.as_str())
    .bind(expected.revision)
    .bind(expected.identity.as_str())
    .bind(expected.version.as_str())
    .fetch_one(&mut **tx)
    .await?)
}
