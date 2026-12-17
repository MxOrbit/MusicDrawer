use super::*;
use sqlx::SqlitePool;
use task_engine::{RetryClass, Work};

#[tokio::test]
async fn archive_naming_reopens_the_same_upstream_budget_and_deadline() -> Result<()> {
    let server = CatalogServer::bind(|uri, attempt| async move {
        if request_path(&uri) != mb_path(EDITION) {
            return StatusCode::NOT_FOUND.into_response();
        }
        if attempt <= 2 {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        edition(EDITION, true)
    })
    .await?;
    let mut fixture = Fixture::new(&server).await?;
    let [first, second] = write_group(&fixture)?;
    let db = SqlitePool::connect(&fixture.database_url()).await?;
    let job = enqueue(&fixture, "Inbox", false).await?;
    let upstream = |count| {
        let db = &db;
        let job_id = &job.id;
        eventually("saved archive lookup retry", move || async move {
            let row: Option<(i64, i64, String)> = sqlx::query_as(
                "SELECT retry_at, delay_ms, payload FROM task_file_work
                 WHERE job_id = ? AND stage = 'archive_album_lookup'",
            )
            .bind(job_id)
            .fetch_optional(db)
            .await?;
            let Some((at, delay, payload)) = row else {
                return Ok(None);
            };
            let work: Work = serde_json::from_str(&payload)?;
            Ok((work.retry_budget().used(RetryClass::Upstream) == count)
                .then_some((at, delay, work)))
        })
    };
    let (first_at, first_delay, first_work) = upstream(1).await?;
    assert!((5_000..=5_500).contains(&first_delay));
    assert!(fixture.items(&job.id).await?.is_empty());
    fixture.restart(&server).await?;
    let (resumed_at, _, resumed_work) = upstream(1).await?;
    assert_eq!(first_at, resumed_at);
    assert_eq!(first_work.spec().id, resumed_work.spec().id);
    assert_eq!(server.requests().len(), 1);
    let (_, second_delay, second_work) = upstream(2).await?;
    assert!((15_000..=16_500).contains(&second_delay));
    assert_eq!(first_work.spec().id, second_work.spec().id);

    let finished = fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(finished.updated, 2);
    assert_eq!(server.requests().len(), 3);
    assert_audio(&fixture, &first, &format!("{ORIGINAL_FOLDER}/CD1/one.wav"))?;
    assert_audio(
        &fixture,
        &second,
        &format!("{ORIGINAL_FOLDER}/Unknown Disc/two.wav"),
    )?;
    for row in fixture.items(&job.id).await? {
        let details = fixture.details(&job.id, &row).await?;
        assert_eq!(details.sources[0].usage.network_requests, 3);
        assert_eq!(details.sources[0].outcome, LookupOutcome::Found);
    }
    let waits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_file_work WHERE job_id = ?")
        .bind(&job.id)
        .fetch_one(&db)
        .await?;
    assert_eq!(waits, 0);
    Ok(())
}

#[tokio::test]
async fn online_merge_retries_503_and_publishes_an_independent_group_first() -> Result<()> {
    let first = Arc::new(std::sync::OnceLock::new());
    let second = Arc::new(std::sync::OnceLock::new());
    let server = CatalogServer::bind({
        let first = first.clone();
        let second = second.clone();
        move |uri, attempt| {
            let first = first.clone();
            let second = second.clone();
            async move {
                if request_path(&uri) == mb_path(REISSUE) {
                    return if attempt == 1 {
                        StatusCode::BAD_GATEWAY.into_response()
                    } else {
                        mb_release(REISSUE, "Other Record", "Other Artist", Some(DATE))
                    };
                }
                if request_path(&uri) != mb_path(EDITION) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                if attempt == 1 {
                    first.set(std::time::Instant::now()).unwrap();
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                if attempt == 2 {
                    second.set(std::time::Instant::now()).unwrap();
                }
                mb_release(EDITION, "Record", ALBUM_ARTIST, Some(DATE))
            }
        }
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    track(
        &fixture.root.join(FIRST),
        "Record",
        None,
        None,
        Some(EDITION),
    )?;
    track(
        &fixture.root.join(SECOND),
        "Other Record",
        Some("Other Artist"),
        None,
        Some(REISSUE),
    )?;
    const SINGLE: &str = "Inbox/Independent.wav";
    const SINGLE_OUTPUT: &str = "Singles/Track Artist/Independent.wav";
    let independent = write_single(&fixture, SINGLE, "Independent", TRACK_ARTIST)?;
    fs::create_dir(fixture.root.join("Singles"))?;
    let job: Job = fixture
        .request(Method::POST, "/api/jobs", Some(json!({
            "kind": "archive_music", "directory": "Inbox",
            "archive_music": {
                "albums": {
                    "destination": "Library", "directory_template": "{album_artist}/{album} ({date})",
                    "lookup_release_date": true, "catalogs": ["musicbrainz"], "prefer_cache": false,
                    "unify_album_metadata": true, "album_metadata_preference": "online",
                    "unit_selection": {"strategy": "merge"}
                },
                "tracks": {"destination": "Singles", "filename_template": "{title}"}
            }
        })), StatusCode::ACCEPTED)
        .await?;
    let db = SqlitePool::connect(&fixture.database_url()).await?;
    let active = eventually(
        "independent receipt during an upstream retry wait",
        || async {
            let rows = fixture.items(&job.id).await?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis() as i64;
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM task_file_work
                 WHERE job_id = ? AND stage = 'archive_album_lookup' AND retry_at > ?)",
            )
            .bind(&job.id)
            .bind(now)
            .fetch_one(&db)
            .await?;
            Ok((waiting
                && first.get().is_some()
                && rows
                    .iter()
                    .any(|row| row.result.actual_path == SINGLE_OUTPUT))
            .then_some(fixture.job(&job.id).await?))
        },
    )
    .await?;
    assert!(second.get().is_none());
    assert!(fixture.root.join(FIRST).exists());
    assert!(fixture.root.join(SECOND).exists());
    assert_audio(&fixture, &independent, SINGLE_OUTPUT)?;
    assert_eq!(active.updated, 1);
    assert!(active.stages.iter().any(|stage| stage.phase
        == musicdrawer::domain::jobs::JobPhase::Executing
        && stage.completed == Some(1)));
    let stats = fixture.stats(&job.id).await?;
    assert!(stats.work_waiting.is_empty());
    assert!(
        stats.providers[0]
            .failure_paths
            .iter()
            .all(|path| path == FIRST || path == SECOND)
    );

    assert_eq!(
        fixture.finish(&job.id, JobStatus::Completed).await?.updated,
        3
    );
    assert!(
        second
            .get()
            .context("second provider request")?
            .duration_since(*first.get().unwrap())
            >= Duration::from_secs(5)
    );
    assert_eq!(server.requests().len(), 4);
    let rows = fixture.items(&job.id).await?;
    let album = rows
        .iter()
        .find(|row| row.result.path == FIRST)
        .context("archived album")?;
    assert_eq!(
        album.result.actual_path,
        format!("{ORIGINAL_FOLDER}/one.wav")
    );
    let media = album
        .current
        .as_ref()
        .and_then(|current| current.media.as_ref())
        .context("merged tags")?;
    assert_eq!(media.date.as_deref(), Some(DATE));
    assert_eq!(media.album_artist.as_deref(), Some(ALBUM_ARTIST));
    let attempts: Vec<serde_json::Value> = fixture
        .request(
            Method::GET,
            &format!("/api/jobs/{}/attempts", job.id),
            None,
            StatusCode::OK,
        )
        .await?;
    assert_eq!(attempts.len(), 1);
    Ok(())
}

#[tokio::test]
async fn shared_cooldown_in_online_merge_leaves_a_task_slot_for_an_independent_scan() -> Result<()>
{
    let server = CatalogServer::bind(|_, _| async {
        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")]).into_response()
    })
    .await?;
    let fixture = Fixture::new(&server).await?;
    let mut archives = Vec::new();
    for index in 0..4 {
        let inbox = format!("Inbox-{index}");
        let library = format!("Library-{index}");
        let path = format!("{inbox}/album.wav");
        fs::create_dir(fixture.root.join(&library))?;
        track(
            &fixture.root.join(&path),
            "Record",
            None,
            None,
            Some(EDITION),
        )?;
        let job: Job = fixture
            .request(
                Method::POST,
                "/api/jobs",
                Some(json!({
                    "kind": "archive_music", "directory": inbox,
                    "archive_music": {"albums": {
                        "destination": library, "directory_template": "{album} ({date})",
                        "lookup_release_date": true, "catalogs": ["musicbrainz"], "unify_album_metadata": true,
                        "album_metadata_preference": "online",
                        "unit_selection": {"strategy": "merge"}
                    }}
                })),
                StatusCode::ACCEPTED,
            )
            .await?;
        archives.push((job.id, path));
    }
    let mut deadlines = Vec::new();
    for (job, path) in &archives {
        let resumed_at = eventually(
            "provider cooldown reported on the actual archive input",
            || async {
                let stats = fixture.stats(job).await?;
                let Some(wait) = stats.provider_waiting.into_iter().next() else {
                    return Ok(None);
                };
                assert_eq!(wait.paths.as_slice(), std::slice::from_ref(path));
                Ok(Some(wait.resume_at))
            },
        )
        .await?;
        deadlines.push(resumed_at);
    }
    assert!(deadlines.windows(2).all(|times| times[0] == times[1]));

    track(
        &fixture.root.join("Inbox/Independent.wav"),
        "Single",
        None,
        None,
        None,
    )?;
    let scan: Job = fixture
        .request(
            Method::POST,
            "/api/jobs",
            Some(json!({
                "kind": "scan", "directory": "Inbox"
            })),
            StatusCode::ACCEPTED,
        )
        .await?;
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.finish(&scan.id, JobStatus::Completed),
    )
    .await??;
    assert_eq!(server.requests().len(), 1);
    let db = SqlitePool::connect(&fixture.database_url()).await?;
    let retries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_file_work WHERE stage = 'archive_album_lookup'",
    )
    .fetch_one(&db)
    .await?;
    assert_eq!(retries, 0);
    for (job, path) in archives {
        assert!(fixture.items(&job).await?.is_empty());
        assert!(fixture.root.join(path).exists());
    }
    Ok(())
}
