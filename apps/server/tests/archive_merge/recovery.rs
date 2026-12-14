use super::*;

fn inode_at(path: &Path) -> Result<(u64, u64)> {
    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(super) fn has_reason(row: &FileResult, reason: &str) -> bool {
    row.reason.as_deref() == Some(reason) || row.other_reasons.iter().any(|other| other == reason)
}

fn merge_job(directory: &str) -> Value {
    let mut options = archive_options();
    options["lookup_release_date"] = json!(false);
    json!({"kind":"archive_albums", "directory":directory, "archive_albums":options})
}

async fn run_merge(app: &Router, directory: &str) -> Result<(Job, Vec<FileResult>)> {
    let queued = submit(app, merge_job(directory)).await?;
    completed(app, &queued.id).await
}

#[tokio::test]
async fn a_second_disc_waits_only_for_its_current_directory_lock() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let library = Library::new()?;
    library.seed_multidisc()?;
    let target = library.root.join(ARCHIVED);
    write_track(&target.join("Existing.wav"), "Existing", 1)?;
    fs::create_dir(target.join("Disc 2"))?;
    let destination = fs::File::open(target.join("Disc 2"))?;
    let source = fs::File::open(library.root.join(MULTIDISC).join("Disc 2"))?;
    flock(&destination, FlockOperation::NonBlockingLockExclusive)?;
    let store = Store::connect(&library.url).await?;
    let app = router(
        Application::start_with_file_busy_timeout(
            library.root.clone(),
            store.clone(),
            Providers::new()?,
            Duration::from_secs(1),
        ),
        library.root.join("web"),
    );
    let job = submit(&app, merge_job("Inbox/Imports")).await?;
    let stats_path = format!("/api/jobs/{}/stats", job.id);
    let first_retry = wait_for("second disc blocked after moving the first", async || {
        let stats: JobStatistics =
            request(&app, "GET", &stats_path, Value::Null, StatusCode::OK).await?;
        if stats.totals.updated == 1 && stats.file_waiting.count > 0 {
            assert_eq!(stats.file_waiting.paths, [DISC_TWO]);
            return store.earliest_deferred(&job.id).await;
        }
        Ok(None)
    })
    .await?;
    // Switch blockers before the first retry. At the old deadline the new
    // lock has to receive its own window instead of losing the second track.
    flock(&source, FlockOperation::NonBlockingLockExclusive)?;
    flock(&destination, FlockOperation::Unlock)?;
    wait_for("new timer for the source directory", async || {
        let retry = store.earliest_deferred(&job.id).await?;
        Ok(retry.filter(|at| *at >= first_retry + 500))
    })
    .await?;
    flock(&source, FlockOperation::Unlock)?;
    let (finished, rows) = completed(&app, &job.id).await?;
    assert_eq!((finished.updated, finished.skipped), (2, 0), "{rows:?}");
    assert!(target.join("CD1/one.wav").is_file());
    assert!(target.join("Disc 2/two.wav").is_file());
    assert!(store.earliest_deferred(&job.id).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn failed_disc_move_leaves_common_attachments_until_a_retry_moves_the_remaining_audio()
-> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let library = Library::new()?;
    library.seed_multidisc()?;
    let source = library.root.join(MULTIDISC);
    let target = library.root.join(ARCHIVED);
    let blocked = target.join("Disc 2");
    let attachment = source.join("booklet.pdf");
    fs::write(&attachment, b"common album booklet")?;
    fs::write(source.join("CD1/one.lrc"), b"[00:00.01]One")?;
    fs::write(source.join("Disc 2/two.lrc"), b"[00:00.02]Two")?;
    write_track(&target.join("Existing.wav"), "Existing", 1)?;
    fs::create_dir(&blocked)?;
    let original_first = inode_at(&library.root.join(DISC_ONE))?;
    let original_second = inode_at(&library.root.join(DISC_TWO))?;
    let app = library.start(&Store::connect(&library.url).await?)?;

    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o555))?;
    let result = run_merge(&app, "Inbox/Imports").await;
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755))?;
    let (job, rows) = result?;
    assert_eq!((job.updated, job.failed), (1, 1), "{rows:?}");
    let first = rows
        .iter()
        .find(|row| row.path == DISC_ONE)
        .context("successful disc")?;
    let second = rows
        .iter()
        .find(|row| row.path == DISC_TWO)
        .context("failed disc")?;
    assert_eq!(first.actual_path, format!("{ARCHIVED}/CD1/one.wav"));
    assert_eq!(second.status, ItemStatus::Failed);
    assert_eq!(second.actual_path, DISC_TWO);
    assert!(
        rows.iter().any(|row| has_reason(row, "album_partial")),
        "{rows:?}"
    );
    let (_, failed_details) = job_item_details_json(&app, &job.id, DISC_TWO).await?;
    assert_eq!(failed_details["partial_album"], true, "{failed_details:#}");
    let errors = failed_details["file_errors"].to_string();
    assert!(
        errors.contains("Permission denied") && errors.contains("Disc 2"),
        "{failed_details:#}"
    );
    assert_eq!(inode_at(&target.join("CD1/one.wav"))?, original_first);
    assert_eq!(inode_at(&library.root.join(DISC_TWO))?, original_second);
    assert_eq!(fs::read(target.join("CD1/one.lrc"))?, b"[00:00.01]One");
    assert_eq!(fs::read(source.join("Disc 2/two.lrc"))?, b"[00:00.02]Two");
    assert_eq!(fs::read(&attachment)?, b"common album booklet");
    assert!(!target.join("booklet.pdf").exists());

    let (retry, rows) = run_merge(&app, "Inbox/Imports").await?;
    assert_eq!((retry.updated, retry.failed), (1, 0), "{rows:?}");
    assert_eq!(inode_at(&target.join("CD1/one.wav"))?, original_first);
    assert_eq!(inode_at(&target.join("Disc 2/two.wav"))?, original_second);
    assert_eq!(fs::read(target.join("Disc 2/two.lrc"))?, b"[00:00.02]Two");
    assert_eq!(
        fs::read(target.join("booklet.pdf"))?,
        b"common album booklet"
    );
    assert_eq!(fs::read_dir(target.join("CD1"))?.count(), 2);
    assert!(!source.exists());
    Ok(())
}

#[tokio::test]
async fn sql_ack_failure_retries_published_audio_and_lyrics_without_another_collision_suffix()
-> Result<()> {
    let library = Library::new()?;
    let source = library.root.join(MULTIDISC);
    let target = library.root.join(ARCHIVED);
    write_track(&library.root.join(DISC_ONE), "Incoming", 1)?;
    write_track(&target.join("CD1/one.wav"), "Already present", 1)?;
    fs::write(source.join("CD1/one.lrc"), b"[00:00.01]Incoming")?;
    let original = inode_at(&library.root.join(DISC_ONE))?;
    let store = Store::connect(&library.url).await?;
    library
        .sql(
            "CREATE TRIGGER block_merge_ack BEFORE INSERT ON job_items
         WHEN NEW.path = 'Inbox/Imports/Unsorted Release/CD1/one.wav'
         BEGIN SELECT RAISE(ABORT, 'block merge acknowledgment'); END;",
        )
        .await?;
    let app = library.start(&store)?;
    let queued = submit(&app, merge_job("Inbox/Imports")).await?;
    let published = target.join("CD1/one (2).wav");
    let lyric = target.join("CD1/one (2).lrc");
    let url = format!("/api/jobs/{}", queued.id);
    wait_for(
        "published collision pair and SQLite acknowledgment failure",
        async || {
            if !published.is_file() || !lyric.is_file() {
                return Ok(None);
            }
            let job: Job = request(&app, "GET", &url, Value::Null, StatusCode::OK).await?;
            let denied = |error: &musicdrawer::domain::diagnostics::FileError| {
                error.message.contains("block merge acknowledgment")
            };
            if job.failure.as_ref().is_some_and(denied) {
                return Ok(Some(()));
            }
            let stats: JobStatistics = request(
                &app,
                "GET",
                &format!("{url}/stats"),
                Value::Null,
                StatusCode::OK,
            )
            .await?;
            Ok(stats
                .work_waiting
                .iter()
                .flat_map(|wait| &wait.paths)
                .filter_map(|path| path.diagnostic.as_ref())
                .any(denied)
                .then_some(()))
        },
    )
    .await?;
    assert_eq!(inode_at(&published)?, original);
    let lyric_id = inode_at(&lyric)?;
    assert!(job_items(&app, &queued.id).await?.is_empty());
    assert!(!library.root.join(DISC_ONE).exists());
    library.sql("DROP TRIGGER block_merge_ack").await?;

    let (job, rows) = completed(&app, &queued.id).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let [row] = rows.as_slice() else {
        anyhow::bail!("one input expected: {rows:?}")
    };
    assert_eq!(row.actual_path, format!("{ARCHIVED}/CD1/one (2).wav"));
    assert!(has_reason(row, "album_collision_kept"), "{row:?}");
    assert_eq!(inode_at(&published)?, original);
    assert_eq!(inode_at(&lyric)?, lyric_id);
    assert_eq!(fs::read(&lyric)?, b"[00:00.01]Incoming");
    assert_eq!(fs::read_dir(target.join("CD1"))?.count(), 3);
    assert!(!source.exists());
    Ok(())
}

const BOOKLET: &[u8] = b"booklet pending until destination is writable";

fn leave_attachment_after_audio(library: &Library) -> Result<String> {
    let source = library.root.join(MULTIDISC);
    let target = library.root.join(ARCHIVED);
    write_track(&library.root.join(DISC_ONE), "Incoming", 1)?;
    write_track(&target.join("Existing.wav"), "Already present", 1)?;
    fs::create_dir(source.join("Artwork"))?;
    fs::create_dir(target.join("Artwork"))?;
    let pending = source.join("Artwork/booklet.pdf");
    fs::write(&pending, BOOKLET)?;
    let pending_inode = inode_at(&pending)?;
    let original_audio = inode_at(&library.root.join(DISC_ONE))?;

    let target_artwork = target.join("Artwork");
    fs::set_permissions(&target_artwork, fs::Permissions::from_mode(0o555))?;
    let result = library.run(async {
        let app = library.start(&Store::connect(&library.url).await?)?;
        let (job, rows) = run_merge(&app, "Inbox/Imports").await?;
        let [row] = rows.as_slice() else {
            anyhow::bail!("one input expected: {rows:?}")
        };
        assert!(has_reason(row, "album_partial"), "{row:?}");
        let (_, details) = job_item_details_json(&app, &job.id, DISC_ONE).await?;
        assert_eq!(details["partial_album"], true, "{details:#}");
        let failure = details["attachments"]
            .as_array()
            .and_then(|attachments| {
                attachments
                    .iter()
                    .find(|attachment| attachment["action"] == "failed")
            })
            .with_context(|| format!("missing failed attachment: {details:#}"))?;
        assert_eq!(
            failure["source"],
            format!("{MULTIDISC}/Artwork/booklet.pdf")
        );
        let message = failure["message"]
            .as_str()
            .context("attachment failure message")?;
        assert!(message.contains("Permission denied"), "{failure:#}");
        Ok(job.id)
    });
    fs::set_permissions(&target_artwork, fs::Permissions::from_mode(0o755))?;
    let job_id = result?;
    assert_eq!(inode_at(&target.join("CD1/one.wav"))?, original_audio);
    assert!(!library.root.join(DISC_ONE).exists());
    assert_eq!(inode_at(&pending)?, pending_inode);
    assert!(!target_artwork.join("booklet.pdf").exists());
    Ok(job_id)
}

#[test]
fn attachment_only_pending_work_survives_history_pruning_and_recovers_only_in_scope() -> Result<()>
{
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let library = Library::new()?;
    let source = library.root.join(MULTIDISC);
    let target = library.root.join(ARCHIVED);
    let target_artwork = target.join("Artwork");
    let pending = source.join("Artwork/booklet.pdf");
    let job_id = leave_attachment_after_audio(&library)?;
    let pending_inode = inode_at(&pending)?;
    let audio = target.join("CD1/one.wav");
    let original_audio = inode_at(&audio)?;

    fs::create_dir_all(library.root.join("Inbox/Elsewhere"))?;
    fs::create_dir_all(library.root.join("OtherDestination"))?;
    library.run(async {
        let store = Store::connect(&library.url).await?;
        let mut connection = SqliteConnection::connect(&library.url).await?;
        assert_eq!(
            sqlx::query("UPDATE jobs SET ended_at = 1 WHERE id = ?")
                .bind(&job_id)
                .execute(&mut connection)
                .await?
                .rows_affected(),
            1
        );
        connection.close().await?;
        let application =
            Application::start(library.root.clone(), store.clone(), Providers::new()?);
        application.spawn_history_cleanup(30);
        let app = router(application, library.root.join("web"));
        wait_for("original job pruned by retention", async || {
            Ok(store.snapshot(&job_id).await?.is_none().then_some(()))
        })
        .await?;

        let (_, rows) = run_merge(&app, "Inbox/Elsewhere").await?;
        assert!(rows.is_empty(), "{rows:?}");
        let mut other_destination = merge_job("Inbox/Imports");
        other_destination["archive_albums"]["destination"] = json!("OtherDestination");
        let queued = submit(&app, other_destination).await?;
        let (_, rows) = completed(&app, &queued.id).await?;
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(inode_at(&pending)?, pending_inode);
        assert!(!target_artwork.join("booklet.pdf").exists());
        Ok(())
    })?;

    // The same textual paths in another music root share the database and must not
    // inherit the original root's attachment work.
    let foreign_root = library
        .root
        .parent()
        .context("fixture parent")?
        .join("other-music");
    let foreign_pending = foreign_root.join(MULTIDISC).join("Artwork/booklet.pdf");
    fs::create_dir_all(
        foreign_pending
            .parent()
            .context("foreign attachment directory")?,
    )?;
    fs::write(&foreign_pending, fs::read(&pending)?)?;
    fs::create_dir_all(foreign_root.join(ARCHIVED).join("Artwork"))?;
    library.run(async {
        let store = Store::connect(&library.url).await?;
        let app = router(
            Application::start(foreign_root.clone(), store, Providers::new()?),
            foreign_root.join("web"),
        );
        let (_, rows) = run_merge(&app, "Inbox/Imports").await?;
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(fs::read(&foreign_pending)?, fs::read(&pending)?);
        assert!(
            !foreign_root
                .join(ARCHIVED)
                .join("Artwork/booklet.pdf")
                .exists()
        );
        assert_eq!(inode_at(&pending)?, pending_inode);
        Ok(())
    })?;

    library.run(async {
        let store = Store::connect(&library.url).await?;
        let app = library.start(&store)?;
        assert!(store.snapshot(&job_id).await?.is_none());
        let (recovery, rows) = run_merge(&app, "Inbox/Imports").await?;
        let [row] = rows.as_slice() else {
            anyhow::bail!("expected one attachment recovery result: {rows:?}")
        };
        assert_eq!(row.status, ItemStatus::Updated);
        assert_eq!(row.path, MULTIDISC);
        assert_eq!(row.actual_path, ARCHIVED);
        let stats: JobStatistics = request(
            &app,
            "GET",
            &format!("/api/jobs/{}/stats", recovery.id),
            Value::Null,
            StatusCode::OK,
        )
        .await?;
        assert_eq!(
            (stats.processed_files, stats.processed_albums),
            (0, Some(1))
        );
        assert_eq!(stats.totals.updated, 1);
        let (_, details) = job_item_details_json(&app, &recovery.id, MULTIDISC).await?;
        assert!(
            details["attachments"]
                .as_array()
                .is_some_and(|attachments| {
                    attachments.iter().any(|entry| {
                        entry["source"] == format!("{MULTIDISC}/Artwork/booklet.pdf")
                            && entry["target"] == format!("{ARCHIVED}/Artwork/booklet.pdf")
                            && entry["action"] == "moved"
                    })
                }),
            "{details:#}"
        );
        assert_eq!(
            inode_at(&target_artwork.join("booklet.pdf"))?,
            pending_inode
        );
        assert_eq!(fs::read(target_artwork.join("booklet.pdf"))?, BOOKLET);
        assert_eq!(inode_at(&audio)?, original_audio);
        assert_eq!(fs::read_dir(target.join("CD1"))?.count(), 1);
        assert!(!source.exists());
        let (_, rows) = run_merge(&app, "Inbox/Imports").await?;
        assert!(rows.is_empty(), "{rows:?}");
        Ok(())
    })
}

#[test]
fn attachment_recovery_refuses_replaced_source_file_or_target_directory() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    for replace_target in [false, true] {
        let library = Library::new()?;
        leave_attachment_after_audio(&library)?;
        let pending = library.root.join(MULTIDISC).join("Artwork/booklet.pdf");
        let target = library.root.join(ARCHIVED);
        if replace_target {
            fs::rename(&target, library.root.join("Extras/Original target"))?;
            write_track(&target.join("Existing.wav"), "Already present", 1)?;
            fs::create_dir(target.join("Artwork"))?;
        } else {
            fs::rename(&pending, library.root.join("Extras/original booklet.pdf"))?;
            fs::write(&pending, BOOKLET)?;
        }
        let pending_inode = inode_at(&pending)?;
        let target_inode = inode_at(&target)?;
        let foreign_audio = fs::read(target.join("Existing.wav"))?;
        library.run(async {
            let app = library.start(&Store::connect(&library.url).await?)?;
            run_merge(&app, "Inbox/Imports").await?;
            Ok(())
        })?;
        assert_eq!(
            inode_at(&pending)?,
            pending_inode,
            "replace_target={replace_target}"
        );
        assert_eq!(fs::read(&pending)?, BOOKLET);
        assert_eq!(inode_at(&target)?, target_inode);
        assert_eq!(fs::read(target.join("Existing.wav"))?, foreign_audio);
        assert!(!target.join("Artwork/booklet.pdf").exists());
    }
    Ok(())
}
