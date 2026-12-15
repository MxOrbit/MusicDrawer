use std::{collections::BTreeMap, fs::File, future::Future};

use axum::http::StatusCode;
use musicdrawer::{
    application::Application,
    domain::diagnostics::JobFileDetails,
    infrastructure::{providers::Providers, storage::Store},
};
use rustix::fs::{FlockOperation, flock};
use sqlx::{Connection, SqliteConnection, SqlitePool};
use tokio::runtime::Builder;

use super::{
    ArchiveOutput, Context, Entry, FIRST, Job, JobStatus, Library, OutputConflict, Path, Result,
    SECOND, Song, Value, add_sidecars, albums, archive, assert_absent, assert_absent_unit,
    assert_current, copied, fixture::until, fs, json, row, run, tracks, unit,
};

fn session<T>(body: impl Future<Output = Result<T>>) -> Result<T> {
    // Destroy the worker runtime before reopening the same SQLite and music roots.
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(body)
}

fn names(path: &Path) -> Result<Vec<String>> {
    let mut names = fs::read_dir(path)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    names.sort_unstable();
    Ok(names)
}

async fn prune_history(library: &Library, job: &Job) -> Result<()> {
    let mut db = SqliteConnection::connect(&library.database).await?;
    assert_eq!(
        sqlx::query("UPDATE jobs SET ended_at = 1 WHERE id = ? AND status = 'completed'")
            .bind(&job.id)
            .execute(&mut db)
            .await?
            .rows_affected(),
        1
    );
    db.close().await?;
    let store = Store::connect(&library.database).await?;
    const OFFLINE: &str = "http://127.0.0.1:0";
    Application::start(
        library.root.clone(),
        store.clone(),
        Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?,
    )
    .spawn_history_cleanup(1);
    until("completed copy job to be pruned", || async {
        Ok(store.snapshot(&job.id).await?.is_none().then_some(()))
    })
    .await
}

#[test]
fn cancelled_primary_copy_recovers_without_starting_the_second_release() -> Result<()> {
    const SOURCE: &str = "Inbox/source.wav";
    const DESTINATION: &str = "Inbox/Archived";
    const PRIMARY: &str = "Inbox/Archived/Original/source.wav";
    const SECONDARY: &str = "Inbox/Archived/Collection/source.wav";
    const ATTACHMENTS: [&str; 2] = ["cover.jpg", "source.cue"];
    let library = super::library()?;
    let ids = format!("{FIRST}\0{SECOND}");
    Song {
        release: Some(&ids),
        ..Song::album("Original\0Collection", "Song")
    }
    .write(&library, SOURCE)?;
    let source = library.root.join(SOURCE);
    let primary = library.root.join(PRIMARY);
    let secondary = library.root.join(SECONDARY);
    let source_dir = source.parent().context("source directory")?;
    let primary_dir = primary.parent().context("primary directory")?;
    let secondary_dir = secondary.parent().context("secondary directory")?;
    fs::create_dir(library.root.join(DESTINATION))?;
    add_sidecars(&source)?;
    fs::write(source_dir.join("cover.jpg"), b"source cover")?;
    fs::write(source_dir.join("source.cue"), b"FILE \"source.wav\" WAVE\n")?;
    let attachments = |dir: &Path| -> Result<[Entry; 2]> {
        let [cover, cue] = ATTACHMENTS;
        Ok([Entry::read(&dir.join(cover))?, Entry::read(&dir.join(cue))?])
    };
    let before = unit(&source)?;
    let original_attachments = attachments(source_dir)?;
    let mut rule = albums(ArchiveOutput::Copy);
    rule["destination"] = json!(DESTINATION);
    rule["conflict"] = json!(OutputConflict::KeepBoth);
    let request = archive(json!({"albums":rule}));

    let (cancelled, source_id, published) = session(async {
        let app = library.start().await?;
        app.scan("Inbox").await?;
        let source_id = app.file(SOURCE).await?.id;
        let store = Store::connect(&library.database).await?;
        let db = SqlitePool::connect(&library.database).await?;
        sqlx::query(
            "CREATE TRIGGER reject_primary_inventory BEFORE INSERT ON inventory_files
             WHEN NEW.path = 'Inbox/Archived/Original/source.wav'
             BEGIN SELECT RAISE(ABORT, 'test lost primary copy acknowledgement'); END",
        )
        .execute(&db)
        .await?;
        let job = app.submit(request.clone()).await?;
        let root = store.root_key(&job.id).await?.context("job music root")?;
        until(
            "published primary copy with aborted inventory acknowledgement",
            || async {
                let diagnostic: Option<String> = sqlx::query_scalar(
                "SELECT diagnostic FROM job_reconciliation_details WHERE job_id = ? AND path = ?",
            )
            .bind(&job.id)
            .bind(SOURCE)
            .fetch_optional(&db)
            .await?;
                Ok(diagnostic
                    .filter(|detail| detail.contains("test lost primary copy acknowledgement")))
            },
        )
        .await?;
        db.close().await;
        let published = copied(&before, &primary)?;
        assert_eq!(unit(&source)?, before);
        assert_absent(secondary_dir);
        assert!(store.inventory_path(&root, PRIMARY).await?.is_none());
        assert!(store.archive_output(&root, PRIMARY).await?.is_none());

        let _: Job = app
            .post(
                &format!("/api/jobs/{}/cancel", job.id),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        let cancelled = app.finished(&job, JobStatus::Cancelled).await?;
        assert!(cancelled.can_resume);
        assert!(store.next_intent(&job.id, None).await?.is_some());
        assert_absent(secondary_dir);
        Ok((cancelled, source_id, published))
    })?;

    let (completed, root, primary_id, secondary_id, secondary_copy, output_attachments) =
        session(async {
            let mut db = SqliteConnection::connect(&library.database).await?;
            sqlx::query("DROP TRIGGER reject_primary_inventory")
                .execute(&mut db)
                .await?;
            db.close().await?;
            let app = library.start().await?;
            let store = Store::connect(&library.database).await?;
            let job = until(
                "terminal repair to acknowledge the primary copy",
                || async {
                    let job = app.job(&cancelled.id).await?;
                    Ok((job.updated > 0).then_some(job))
                },
            )
            .await?;
            assert_eq!(
                (job.status, job.updated, job.failed),
                (JobStatus::Cancelled, 1, 0)
            );
            let rows = app.items(&job, &[]).await?;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_current(&rows[0], SOURCE)?;
            assert_eq!(rows[0].file_id.as_deref(), Some(source_id.as_str()));
            assert_eq!(rows[0].result.copies, [PRIMARY]);
            assert!(rows[0].result.links.is_empty());
            let primary_id = app.file(PRIMARY).await?.id;
            assert_ne!(primary_id, source_id);
            let root = store.root_key(&job.id).await?.context("job music root")?;
            let receipt = store
                .archive_output(&root, PRIMARY)
                .await?
                .context("primary output receipt")?;
            assert_eq!(
                (receipt.source.as_str(), receipt.proposed.as_str()),
                (SOURCE, PRIMARY)
            );
            assert!(store.archive_output(&root, SECONDARY).await?.is_none());
            assert!(store.inventory_path(&root, SECONDARY).await?.is_none());
            assert_eq!(unit(&source)?, before);
            assert_eq!(unit(&primary)?, published);
            assert_absent(secondary_dir);
            assert_eq!(
                names(primary_dir)?,
                ["source.en.lrc", "source.srt", "source.wav"]
            );
            assert!(job.can_resume);
            let (path, _) = store
                .next_intent(&job.id, None)
                .await?
                .context("terminal repair must retain the unfinished copy intent")?;
            assert_eq!(path, SOURCE);

            let resumed: Job = app
                .post(
                    &format!("/api/jobs/{}/resume", job.id),
                    Value::Null,
                    StatusCode::ACCEPTED,
                )
                .await?;
            assert_eq!(resumed.id, job.id);
            let completed = app.finished(&resumed, JobStatus::Completed).await?;
            let rows = app.items(&completed, &[]).await?;
            assert_eq!(
                (
                    completed.updated,
                    completed.skipped,
                    completed.failed,
                    rows.len()
                ),
                (1, 0, 0, 1),
                "{rows:?}"
            );
            assert_current(&rows[0], SOURCE)?;
            assert_eq!(rows[0].file_id.as_deref(), Some(source_id.as_str()));
            let mut copies = rows[0].result.copies.clone();
            copies.sort_unstable();
            assert_eq!(copies, [SECONDARY, PRIMARY]);
            assert!(rows[0].result.links.is_empty());
            assert_eq!(unit(&primary)?, published);
            assert_eq!(app.file(PRIMARY).await?.id, primary_id);
            let secondary_copy = copied(&before, &secondary)?;
            for (primary, secondary) in published.iter().zip(&secondary_copy) {
                assert_ne!(primary.id, secondary.id);
            }
            let secondary_id = app.file(SECONDARY).await?.id;
            assert_ne!(secondary_id, source_id);
            assert_ne!(secondary_id, primary_id);

            let output_attachments = [attachments(primary_dir)?, attachments(secondary_dir)?];
            for files in &output_attachments {
                for (original, copy) in original_attachments.iter().zip(files) {
                    assert_eq!(copy.bytes, original.bytes);
                    assert_ne!(copy.id, original.id);
                    assert!(copy.alias.is_none());
                }
            }
            for (primary, secondary) in output_attachments[0].iter().zip(&output_attachments[1]) {
                assert_ne!(primary.id, secondary.id);
            }
            Ok((
                completed,
                root,
                primary_id,
                secondary_id,
                secondary_copy,
                output_attachments,
            ))
        })?;

    session(prune_history(&library, &completed))?;

    session(async {
        let app = library.start().await?;
        let store = Store::connect(&library.database).await?;
        assert!(store.archive_output(&root, PRIMARY).await?.is_some());
        assert!(store.archive_output(&root, SECONDARY).await?.is_some());
        for _ in 0..2 {
            let (again, rows) = run(&app, request.clone()).await?;
            assert_eq!((again.updated, again.skipped), (0, 0), "{rows:?}");
            assert_current(row(&rows, SOURCE)?, SOURCE)?;
            assert_eq!(unit(&source)?, before);
            assert_eq!(attachments(source_dir)?, original_attachments);
            assert_eq!(unit(&primary)?, published);
            assert_eq!(unit(&secondary)?, secondary_copy);
            assert_eq!(app.file(SOURCE).await?.id, source_id);
            assert_eq!(app.file(PRIMARY).await?.id, primary_id);
            assert_eq!(app.file(SECONDARY).await?.id, secondary_id);
            assert_eq!(
                names(&library.root.join(DESTINATION))?,
                ["Collection", "Original"]
            );
            for (dir, expected) in [primary_dir, secondary_dir]
                .into_iter()
                .zip(&output_attachments)
            {
                assert_eq!(&attachments(dir)?, expected);
                assert_eq!(
                    names(dir)?,
                    [
                        "cover.jpg",
                        "source.cue",
                        "source.en.lrc",
                        "source.srt",
                        "source.wav"
                    ]
                );
            }
        }
        Ok(())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_keep_both_copies_keep_each_sources_numbered_unit_on_rerun() -> Result<()> {
    const SOURCES: [&str; 2] = ["Inbox/A/Twin.wav", "Inbox/B/Twin.wav"];
    const TARGETS: [&str; 2] = ["Singles/Twin.wav", "Singles/Twin (2).wav"];
    let library = super::library()?;
    let app = library.start().await?;
    let store = Store::connect(&library.database).await?;
    let mut originals = BTreeMap::new();
    for (index, input) in SOURCES.into_iter().enumerate() {
        Song::loose("Twin").write(&library, input)?;
        let path = library.root.join(input);
        add_sidecars(&path)?;
        // Keep the title and basename equal while changing the decoded PCM.
        let mut bytes = fs::read(&path)?;
        assert_eq!(&bytes[36..40], b"data");
        bytes[44] = (index + 1) as u8;
        fs::write(&path, bytes)?;
        fs::write(
            path.with_extension("en.lrc"),
            format!("[00:01.00]Take {index}\n"),
        )?;
        originals.insert(input, unit(&path)?);
    }

    let request = archive(json!({"tracks":tracks(ArchiveOutput::Copy, OutputConflict::KeepBoth)}));
    let target_lock = File::open(library.root.join("Singles"))?;
    flock(&target_lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = app.submit(request.clone()).await?;
    until(
        "both same-name workers to reach the locked destination",
        || async {
            Ok((store.deferred_file(&job.id, SOURCES[0]).await?
                && store.deferred_file(&job.id, SOURCES[1]).await?)
                .then_some(()))
        },
    )
    .await?;
    assert!(names(&library.root.join("Singles"))?.is_empty());
    flock(&target_lock, FlockOperation::Unlock)?;

    let job = app.finished(&job, JobStatus::Completed).await?;
    let rows = app.items(&job, &[]).await?;
    let mut details = Vec::new();
    for row in &rows {
        let detail: JobFileDetails = app
            .get(&format!("/api/jobs/{}/items/{}/details", job.id, row.id))
            .await?;
        details.push((row.result.path.as_str(), detail.file_errors));
    }
    assert_eq!(
        (job.updated, job.skipped, job.failed, rows.len()),
        (2, 0, 0, 2),
        "{rows:?}\n{details:?}"
    );
    let root = store.root_key(&job.id).await?.context("job music root")?;
    let mut outputs: BTreeMap<String, (Vec<Entry>, String)> = BTreeMap::new();
    for input in SOURCES {
        let result = row(&rows, input)?;
        assert_current(result, input)?;
        let [target] = result.result.copies.as_slice() else {
            anyhow::bail!("Expected one copy for {input}: {result:?}");
        };
        assert!(TARGETS.contains(&target.as_str()), "{result:?}");
        let snapshot = copied(&originals[input], &library.root.join(target))?;
        assert!(
            outputs
                .insert(target.clone(), (snapshot, app.file(target).await?.id))
                .is_none()
        );
    }

    let (again, rows) = run(&app, request).await?;
    assert_eq!(
        (again.updated, again.skipped, again.unchanged, rows.len()),
        (0, 0, 2, 2),
        "{rows:?}"
    );
    for input in SOURCES {
        let receipts = store.archive_outputs(&root, input, TARGETS[0]).await?;
        let [receipt] = receipts.as_slice() else {
            anyhow::bail!("Expected one durable output for {input}: {receipts:?}");
        };
        assert_current(row(&rows, input)?, input)?;
        assert!(outputs.contains_key(&receipt.target));
        assert_eq!(
            outputs[&receipt.target].0[0].bytes,
            originals[input][0].bytes
        );
    }
    for (target, (before, id)) in outputs {
        assert_eq!(unit(&library.root.join(&target))?, before);
        assert_eq!(app.file(&target).await?.id, id);
    }
    for (input, before) in originals {
        assert_eq!(unit(&library.root.join(input))?, before);
    }
    assert_absent_unit(&library.root.join("Singles/Twin (3).wav"));
    assert_eq!(names(&library.root.join("Singles"))?.len(), 6);
    Ok(())
}
