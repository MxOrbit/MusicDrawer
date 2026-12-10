use anyhow::Result;

use super::{Pool, Store, postgres, sqlite};

const FIND_DIRECTORY: &str = "SELECT directory FROM album_directories
    WHERE root_key = $1 AND destination = $2 AND release_key = $3";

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
            sqlx::query(
                "INSERT INTO album_directories (root_key, destination, release_key, directory, normalized_path)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT DO NOTHING",
            )
            .bind(root_key)
            .bind(destination)
            .bind(release_key)
            .bind(proposed)
            .bind(normalized)
            .execute(&mut *tx)
            .await?;
            // A separate READ COMMITTED statement sees any winning reservation
            // that the insert had to wait for.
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
}
