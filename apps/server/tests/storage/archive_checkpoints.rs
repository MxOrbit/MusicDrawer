use anyhow::Result;
use sqlx::{Connection, Row};

use super::Fixture;

pub(super) async fn contract(fixture: &mut Fixture) -> Result<()> {
    let (explain, plan_column, index) = match fixture {
        Fixture::Sqlite(_) => (
            "EXPLAIN QUERY PLAN",
            3,
            "sqlite_autoindex_job_archive_checkpoints_1",
        ),
        Fixture::Postgres(_) => ("EXPLAIN", 0, "job_archive_checkpoints_pkey"),
    };
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_archive_checkpoints")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(count, 0);

        sqlx::raw_sql(
            "INSERT INTO jobs (id, root_key, kind, directory, created_at, status, tagging) VALUES
                 ('checkpoint-history', 'checkpoints', 'archive_music', 'Inbox', 1, 'completed', '{}'),
                 ('checkpoint-active', 'checkpoints', 'archive_music', 'Other', 2, 'queued', '{}');
             WITH RECURSIVE sample(n) AS (
                 SELECT 10001 UNION ALL SELECT n + 1 FROM sample WHERE n < 14096
             )
             INSERT INTO job_archive_checkpoints (job_id, stage, checkpoint_key, version, payload)
             SELECT 'checkpoint-history', 'decision', CAST(n AS TEXT), 'v1', '{}' FROM sample;
             INSERT INTO job_archive_checkpoints (job_id, stage, checkpoint_key, version, payload)
             VALUES
                 ('checkpoint-history', 'publication', '14001', 'v1', '{}'),
                 ('checkpoint-active', 'decision', '14001', 'v1', '{}');
             ANALYZE job_archive_checkpoints",
        )
        .execute(&mut *tx)
        .await?;

        let mut explain_page = sqlx::QueryBuilder::new(explain);
        let plan = explain_page
            .push(
                " SELECT checkpoint_key, version, payload FROM job_archive_checkpoints
                  WHERE job_id = 'checkpoint-history' AND stage = 'decision' AND checkpoint_key > '14000'
                  ORDER BY checkpoint_key LIMIT 2",
            )
            .build()
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(|row| row.try_get::<String, _>(plan_column))
            .collect::<sqlx::Result<Vec<_>>>()?;
        assert!(plan.iter().any(|line| line.contains(index)), "{plan:?}");
        assert!(
            plan.iter().any(|line| {
                line.contains("job_id")
                    && line.contains("stage")
                    && line.contains("checkpoint_key")
                    && line.contains('>')
            }),
            "{plan:?}"
        );

        sqlx::query("DELETE FROM jobs WHERE id = 'checkpoint-history'")
            .execute(&mut *tx)
            .await?;
        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT job_id FROM job_archive_checkpoints")
                .fetch_all(&mut *tx)
                .await?;
        assert_eq!(remaining, ["checkpoint-active"]);
        tx.rollback().await?;
    });
    Ok(())
}
