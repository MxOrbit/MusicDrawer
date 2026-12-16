use std::{error::Error, fmt};

use anyhow::{Context, Result, ensure};

use super::{Pool, Store, kind_name};
use crate::domain::{
    jobs::JobKind,
    rules::{RuleConfig, RuleReference, TaskRule},
};

#[derive(Debug)]
pub struct RuleConflict;

impl fmt::Display for RuleConflict {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("task rule conflicts with the stored id, version, or kind")
    }
}

impl Error for RuleConflict {}

#[derive(Debug)]
pub struct RuleInUse {
    pub references: Vec<RuleReference>,
}

impl fmt::Display for RuleInUse {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("task rule is referenced by plan steps")
    }
}

impl Error for RuleInUse {}

type RuleRow = (String, i64, String, String, String);

fn rule_kind_name(config: &RuleConfig) -> &'static str {
    match config.kind() {
        JobKind::CleanupScan => "cleanup_scan",
        kind => kind_name(kind),
    }
}

fn decode_rule((id, version, name, kind, config): RuleRow) -> Result<TaskRule> {
    let config =
        serde_json::from_str(&config).with_context(|| format!("decoding task rule {id}"))?;
    ensure!(
        kind == rule_kind_name(&config),
        "mismatched kind for task rule {id}"
    );
    Ok(TaskRule {
        id,
        version,
        name,
        config,
    })
}

macro_rules! read_rule_references {
    ($conn:expr, $id:expr) => {{
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT directory, plan_id, step_id FROM task_rule_references
             WHERE rule_id = $1 ORDER BY directory, plan_id, step_id",
        )
        .bind($id)
        .fetch_all($conn)
        .await?
        .into_iter()
        .map(|(directory, plan_id, step_id)| RuleReference {
            directory,
            plan_id,
            step_id,
        })
        .collect::<Vec<_>>()
    }};
}

impl Store {
    pub async fn task_rules(&self) -> Result<Vec<TaskRule>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let rows = sqlx::query_as::<_, RuleRow>(
                "SELECT id, version, name, kind, config FROM task_rules ORDER BY id",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            rows.into_iter().map(decode_rule).collect()
        })
    }

    pub async fn task_rule(&self, id: &str) -> Result<Option<TaskRule>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let row = sqlx::query_as::<_, RuleRow>(
                "SELECT id, version, name, kind, config FROM task_rules WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            row.map(decode_rule).transpose()
        })
    }

    pub async fn create_task_rule(&self, rule: &TaskRule) -> Result<()> {
        let config = serde_json::to_string(&rule.config)?;
        begin_write!(&self.pool, pool, tx, {
            let result = sqlx::query(
                "INSERT INTO task_rules (id, version, name, kind, config) VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&rule.id)
            .bind(rule.version)
            .bind(&rule.name)
            .bind(rule_kind_name(&rule.config))
            .bind(&config)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            if result.rows_affected() == 0 {
                return Err(RuleConflict.into());
            }
            Ok(())
        })
    }

    /// Save the next version of a rule while preserving its kind.
    pub async fn update_task_rule(&self, rule: &TaskRule) -> Result<()> {
        let previous = rule.version.checked_sub(1).ok_or(RuleConflict)?;
        let config = serde_json::to_string(&rule.config)?;
        begin_write!(&self.pool, pool, tx, {
            let result = sqlx::query(
                "UPDATE task_rules SET version = $1, name = $2, config = $3
                 WHERE id = $4 AND version = $5 AND kind = $6",
            )
            .bind(rule.version)
            .bind(&rule.name)
            .bind(&config)
            .bind(&rule.id)
            .bind(previous)
            .bind(rule_kind_name(&rule.config))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            if result.rows_affected() == 0 {
                return Err(RuleConflict.into());
            }
            Ok(())
        })
    }

    pub async fn delete_task_rule(&self, id: &str, version: i64) -> Result<()> {
        // FOR UPDATE conflicts with the key-share lock taken by FK inserts.
        // SQLite's BEGIN IMMEDIATE already serializes writers.
        let lock_rule = if matches!(&self.pool, Pool::Postgres(_)) {
            "SELECT version FROM task_rules WHERE id = $1 AND version = $2 FOR UPDATE"
        } else {
            "SELECT version FROM task_rules WHERE id = $1 AND version = $2"
        };
        begin_write!(&self.pool, pool, tx, {
            let current: Option<i64> = sqlx::query_scalar(lock_rule)
                .bind(id)
                .bind(version)
                .fetch_optional(&mut *tx)
                .await?;
            if current.is_none() {
                tx.rollback().await?;
                return Err(RuleConflict.into());
            }

            let references = read_rule_references!(&mut *tx, id);
            if !references.is_empty() {
                tx.rollback().await?;
                return Err(RuleInUse { references }.into());
            }

            sqlx::query("DELETE FROM task_rules WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    pub async fn task_rule_references(&self, id: &str) -> Result<Vec<RuleReference>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let references = read_rule_references!(&mut *tx, id);
            tx.commit().await?;
            Ok(references)
        })
    }
}
