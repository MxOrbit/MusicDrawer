use anyhow::Result;

use super::{Pool, Store, postgres, sqlite};

const FIND_DIRECTORY: &str = "SELECT directory FROM album_directories
    WHERE root_key = $1 AND destination = $2 AND release_key = $3";
const RESERVE_DIRECTORY: &str = "
    INSERT INTO album_directories (root_key, destination, release_key, directory, normalized_path)
    VALUES ($1, $2, $3, $4, $5)
    ON CONFLICT DO NOTHING";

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

macro_rules! relocation_conflict {
    ($tx:expr, $root:expr, $old:expr, $destination:expr, $release:expr, $target:expr, $normalized:expr) => {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM album_directories WHERE root_key = $1 AND (
                    (destination = $3 AND release_key = $4 AND directory <> $2
                        AND (directory <> $5 OR normalized_path <> $6))
                    OR (normalized_path = $6 AND NOT (
                        release_key = $4 AND (directory = $2 OR (destination = $3 AND directory = $5))
                    ))
                )
            )",
        )
        .bind($root)
        .bind($old)
        .bind($destination)
        .bind($release)
        .bind($target)
        .bind($normalized)
        .fetch_one($tx)
        .await?
    };
}

impl Store {
    pub async fn existing_album_directory(
        &self,
        root_key: &str,
        destination: &str,
        release_key: &str,
    ) -> Result<Option<String>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let directory = sqlx::query_scalar(FIND_DIRECTORY)
                .bind(root_key)
                .bind(destination)
                .bind(release_key)
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(directory)
        })
    }

    /// Return the existing reservation or reserve the proposed directory. A
    /// normalized path already held by a different key leaves no reservation.
    pub async fn album_directory(
        &self,
        root_key: &str,
        destination: &str,
        release_key: &str,
        proposed: &str,
        normalized: &str,
    ) -> Result<Option<String>> {
        let begin = match &self.pool {
            Pool::Sqlite(_) => sqlite::WRITE_BEGIN,
            Pool::Postgres(_) => postgres::WRITE_BEGIN,
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(begin).await?;
            lock_album_directories!(self, &mut *tx, root_key);
            sqlx::query(RESERVE_DIRECTORY)
                .bind(root_key)
                .bind(destination)
                .bind(release_key)
                .bind(proposed)
                .bind(normalized)
                .execute(&mut *tx)
                .await?;
            let directory = sqlx::query_scalar(FIND_DIRECTORY)
                .bind(root_key)
                .bind(destination)
                .bind(release_key)
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(directory)
        })
    }

    /// Check registry conflicts before attempting the no-replace filesystem move.
    pub async fn can_relocate_album_directory(
        &self,
        root_key: &str,
        old_exact: &str,
        destination: &str,
        release_key: &str,
        target: &str,
        normalized_target: &str,
    ) -> Result<bool> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let conflict: bool = relocation_conflict!(
                &mut *tx,
                root_key,
                old_exact,
                destination,
                release_key,
                target,
                normalized_target
            );
            tx.commit().await?;
            Ok(!conflict)
        })
    }

    /// Update the registry after the caller verifies that the exact old folder moved.
    /// If no grouping reservation matched the old folder, leave the registry as-is.
    pub async fn relocate_album_directory(
        &self,
        root_key: &str,
        old_exact: &str,
        destination: &str,
        release_key: &str,
        target: &str,
        normalized_target: &str,
    ) -> Result<bool> {
        let begin = match &self.pool {
            Pool::Sqlite(_) => sqlite::WRITE_BEGIN,
            Pool::Postgres(_) => postgres::WRITE_BEGIN,
        };
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin_with(begin).await?;
            lock_album_directories!(self, &mut *tx, root_key);
            let conflict: bool = relocation_conflict!(
                &mut *tx,
                root_key,
                old_exact,
                destination,
                release_key,
                target,
                normalized_target
            );
            if !conflict && old_exact != target {
                let removed = sqlx::query(
                    "DELETE FROM album_directories
                     WHERE root_key = $1 AND release_key = $2 AND directory = $3",
                )
                .bind(root_key)
                .bind(release_key)
                .bind(old_exact)
                .execute(&mut *tx)
                .await?;
                if removed.rows_affected() != 0 {
                    sqlx::query(RESERVE_DIRECTORY)
                        .bind(root_key)
                        .bind(destination)
                        .bind(release_key)
                        .bind(target)
                        .bind(normalized_target)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            tx.commit().await?;
            Ok(!conflict)
        })
    }
}
