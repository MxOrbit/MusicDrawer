use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{Pool, Store, postgres};

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AlbumDirectory {
    pub destination: String,
    pub release_key: String,
    pub directory: String,
    pub normalized_path: String,
    /// Serialized release and naming evidence supplied by the planner.
    pub evidence: Option<String>,
    pub normalized_title: Option<String>,
    /// CAS token. Rows created by the old registry have an empty token.
    pub revision: String,
}

#[derive(Deserialize)]
struct DirectoryScope {
    container: Option<String>,
}

fn registry_key(release: &str, container: Option<&str>) -> String {
    match container {
        Some(id) => format!("set:{}:{release}", blake3::hash(id.as_bytes())),
        None => release.to_owned(),
    }
}

impl AlbumDirectory {
    fn registry_key(&self) -> String {
        let container = self
            .evidence
            .as_deref()
            .and_then(|json| serde_json::from_str::<DirectoryScope>(json).ok())
            .and_then(|scope| scope.container);
        registry_key(&self.release_key, container.as_deref())
    }
}

const ALBUM_BY_KEY: &str = "SELECT destination, release_key, directory, normalized_path,
    evidence, normalized_title, revision FROM album_directories
    WHERE root_key = $1 AND destination = $2 AND release_key = $3";
const ALBUM_BY_PATH: &str = "SELECT destination, release_key, directory, normalized_path,
    evidence, normalized_title, revision FROM album_directories
    WHERE root_key = $1 AND normalized_path = $2";
const ALBUM_CANDIDATES: &str = "SELECT destination, release_key, directory, normalized_path,
    evidence, normalized_title, revision FROM album_directories
    WHERE root_key = $1 AND destination = $2 AND normalized_title = $3 ORDER BY release_key";
const CONFIRM_DIRECTORY: &str = "INSERT INTO album_directories
    (root_key, destination, release_key, directory, normalized_path, evidence, normalized_title, revision)
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING";
const RELEASE_DIRECTORY: &str = "DELETE FROM album_directories
    WHERE root_key = $1 AND destination = $2 AND release_key = $3
        AND directory = $4 AND normalized_path = $5
        AND evidence IS NOT DISTINCT FROM $6 AND normalized_title IS NOT DISTINCT FROM $7
        AND revision = $8";

macro_rules! lock_album_directories {
    ($store:expr, $tx:expr, $root_key:expr) => {
        if matches!(&$store.pool, Pool::Postgres(_)) {
            sqlx::query(postgres::LOCK_ALBUM_DIRECTORIES)
                .bind($root_key)
                .execute($tx)
                .await?;
        }
    };
}

macro_rules! album_by_key {
    ($tx:expr, $root:expr, $destination:expr, $release:expr) => {
        sqlx::query_as(ALBUM_BY_KEY)
            .bind($root)
            .bind($destination)
            .bind($release)
            .fetch_optional($tx)
            .await?
    };
}

macro_rules! release_directory {
    ($tx:expr, $root:expr, $mapping:expr) => {
        sqlx::query(RELEASE_DIRECTORY)
            .bind($root)
            .bind(&$mapping.destination)
            .bind($mapping.registry_key())
            .bind(&$mapping.directory)
            .bind(&$mapping.normalized_path)
            .bind($mapping.evidence.as_deref())
            .bind($mapping.normalized_title.as_deref())
            .bind(&$mapping.revision)
            .execute($tx)
            .await?
            .rows_affected()
            == 1
    };
}

impl Store {
    /// Bind the private staging inodes to this input before either rename.
    /// The parent intent owns the lifetime of every secondary's evidence.
    pub(crate) async fn save_copy_proof(
        &self,
        job_id: &str,
        path: &str,
        target: &str,
        proof: &str,
    ) -> Result<()> {
        begin_write!(&self.pool, pool, tx, {
            let result = sqlx::query(
                "INSERT INTO album_copy_proofs (job_id, path, target, proof)
                 SELECT job_id, path, CAST($3 AS TEXT), CAST($4 AS TEXT)
                 FROM file_intents WHERE job_id = $1 AND path = $2 AND inventory_source IS NOT NULL
                 ON CONFLICT (job_id, path, target) DO UPDATE SET proof = excluded.proof",
            )
            .bind(job_id)
            .bind(path)
            .bind(target)
            .bind(proof)
            .execute(&mut *tx)
            .await?;
            anyhow::ensure!(result.rows_affected() == 1, "Missing album copy intent");
            tx.commit().await?;
            Ok(())
        })
    }

    pub(crate) async fn copy_proof(
        &self,
        job_id: &str,
        path: &str,
        target: &str,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let proof = sqlx::query_scalar(
                "SELECT proof FROM album_copy_proofs WHERE job_id = $1 AND path = $2 AND target = $3",
            )
            .bind(job_id)
            .bind(path)
            .bind(target)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(proof)
        })
    }

    pub async fn album_by_key(
        &self,
        root_key: &str,
        destination: &str,
        release_key: &str,
    ) -> Result<Option<AlbumDirectory>> {
        self.album_by_container(root_key, destination, release_key, None)
            .await
    }

    pub async fn album_by_container(
        &self,
        root_key: &str,
        destination: &str,
        release_key: &str,
        container: Option<&str>,
    ) -> Result<Option<AlbumDirectory>> {
        let key = registry_key(release_key, container);
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<AlbumDirectoryRow> =
                album_by_key!(&mut *tx, root_key, destination, &key);
            tx.commit().await?;
            Ok(row.map(AlbumDirectory::from))
        })
    }

    pub async fn album_by_path(
        &self,
        root_key: &str,
        normalized_full_path: &str,
    ) -> Result<Option<AlbumDirectory>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row: Option<AlbumDirectoryRow> = sqlx::query_as(ALBUM_BY_PATH)
                .bind(root_key)
                .bind(normalized_full_path)
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(row.map(AlbumDirectory::from))
        })
    }

    pub(crate) async fn album_ancestors(
        &self,
        root_key: &str,
        normalized_paths: &[String],
    ) -> Result<Vec<AlbumDirectory>> {
        if normalized_paths.is_empty() {
            return Ok(Vec::new());
        }
        with_pool!(&self.pool, pool, {
            let mut query = sqlx::QueryBuilder::new(
                "SELECT destination, release_key, directory, normalized_path,
                 evidence, normalized_title, revision FROM album_directories WHERE root_key = ",
            );
            query.push_bind(root_key).push(" AND normalized_path IN (");
            let mut list = query.separated(", ");
            for path in normalized_paths {
                list.push_bind(path);
            }
            query.push(") ORDER BY length(directory) DESC");
            let mut tx = pool.begin().await?;
            let rows = query
                .build_query_as::<AlbumDirectoryRow>()
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(rows.into_iter().map(AlbumDirectory::from).collect())
        })
    }

    /// Find candidates by title for the caller to verify against release evidence and disk.
    pub async fn album_candidates(
        &self,
        root_key: &str,
        destination: &str,
        normalized_title: &str,
    ) -> Result<Vec<AlbumDirectory>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows: Vec<AlbumDirectoryRow> = sqlx::query_as(ALBUM_CANDIDATES)
                .bind(root_key)
                .bind(destination)
                .bind(normalized_title)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(rows.into_iter().map(AlbumDirectory::from).collect())
        })
    }

    /// Release a mapping after the caller verifies that it is no longer valid.
    pub async fn release_album_directory(
        &self,
        root_key: &str,
        observed: &AlbumDirectory,
    ) -> Result<bool> {
        begin_write!(&self.pool, pool, tx, {
            lock_album_directories!(self, &mut *tx, root_key);
            let released = release_directory!(&mut *tx, root_key, observed);
            tx.commit().await?;
            Ok(released)
        })
    }

    /// Acknowledge a verified output and retire only the exact prior mappings.
    /// Use a fresh revision for a new output and keep it with the durable intent
    /// for replay. An identical committed output acknowledges replay without
    /// touching any prior row, which may since have been reused by another job.
    pub async fn confirm_album_directory(
        &self,
        root_key: &str,
        output: &AlbumDirectory,
        previous: &[AlbumDirectory],
    ) -> Result<bool> {
        anyhow::ensure!(
            !output.revision.is_empty(),
            "missing album directory revision"
        );
        let key = output.registry_key();
        begin_write!(&self.pool, pool, tx, {
            lock_album_directories!(self, &mut *tx, root_key);
            let existing: Option<AlbumDirectoryRow> =
                album_by_key!(&mut *tx, root_key, &output.destination, &key);
            if let Some(existing) = existing.map(AlbumDirectory::from)
                && existing.revision == output.revision
            {
                tx.commit().await?;
                return Ok(existing == *output);
            }
            for (index, observed) in previous.iter().enumerate() {
                if !previous[..index].contains(observed)
                    && !release_directory!(&mut *tx, root_key, observed)
                {
                    tx.rollback().await?;
                    return Ok(false);
                }
            }
            let confirmed = sqlx::query(CONFIRM_DIRECTORY)
                .bind(root_key)
                .bind(&output.destination)
                .bind(&key)
                .bind(&output.directory)
                .bind(&output.normalized_path)
                .bind(output.evidence.as_deref())
                .bind(output.normalized_title.as_deref())
                .bind(&output.revision)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 1;
            if confirmed {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            Ok(confirmed)
        })
    }
}

type AlbumDirectoryRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

impl From<AlbumDirectoryRow> for AlbumDirectory {
    fn from(
        (
            destination,
            release_key,
            directory,
            normalized_path,
            evidence,
            normalized_title,
            revision,
        ): AlbumDirectoryRow,
    ) -> Self {
        let release_key = match release_key
            .strip_prefix("set:")
            .and_then(|key| key.split_once(':'))
        {
            Some((digest, release)) if blake3::Hash::from_hex(digest).is_ok() => release.to_owned(),
            _ => release_key,
        };
        Self {
            destination,
            release_key,
            directory,
            normalized_path,
            evidence,
            normalized_title,
            revision,
        }
    }
}
