use anyhow::Result;

use super::{Pool, Store, kind_name};
use crate::domain::jobs::{JobKind, ManualJobConfig};

pub(super) fn configuration_kind(kind: JobKind) -> &'static str {
    match kind {
        // The jobs table encodes both scans as "scan". Memory keys use the action kind.
        JobKind::CleanupScan => "cleanup_scan",
        _ => kind_name(kind),
    }
}

// The enqueue transaction holds the queue clock lock through this write and commit.
macro_rules! save_configuration {
    ($conn:expr, $root:expr, $directory:expr, $config:expr, $position:expr) => {{
        let config = $config;
        sqlx::query(
            "INSERT INTO manual_job_configs (root_key, kind, directory, config, position)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (root_key, kind, directory) DO UPDATE
             SET config = excluded.config, position = excluded.position",
        )
        .bind($root)
        .bind($crate::infrastructure::storage::preferences::configuration_kind(config.kind()))
        .bind($directory)
        .bind(serde_json::to_string(config)?)
        .bind($position)
        .execute($conn)
        .await?;
    }};
}

pub(super) use save_configuration;

impl Store {
    /// Read the configuration for a normalized directory, falling back to the latest for the kind.
    pub async fn manual_job_config(
        &self,
        root: &str,
        kind: JobKind,
        directory: &str,
    ) -> Result<Option<ManualJobConfig>> {
        Ok(self
            .manual_job_config_with_source(root, kind, directory)
            .await?
            .map(|(_, config)| config))
    }

    pub(crate) async fn manual_job_config_with_source(
        &self,
        root: &str,
        kind: JobKind,
        directory: &str,
    ) -> Result<Option<(String, ManualJobConfig)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let saved: Option<(String, String)> = sqlx::query_as(
                "SELECT directory, config FROM manual_job_configs
                 WHERE root_key = $1 AND kind = $2
                 ORDER BY (directory = $3) DESC, position DESC LIMIT 1",
            )
            .bind(root)
            .bind(configuration_kind(kind))
            .bind(directory)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            saved
                .map(|(source, config)| Ok((source, serde_json::from_str(&config)?)))
                .transpose()
        })
    }
}
