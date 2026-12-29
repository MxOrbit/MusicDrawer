use std::{fs as disk, num::NonZeroUsize};

use task_engine::{Clock, Dispatch, SystemClock};

use super::*;
use crate::{
    application::{
        cleanup::scan::{CleanupDependency, ScanProof},
        queued,
    },
    domain::{
        cleanup::{
            CleanupCandidate, CleanupCategory, CleanupEntry, CleanupMember, CleanupOptions,
            CleanupRecord, CleanupRequest, CleanupStatus, CleanupTarget, entry_id,
        },
        jobs::JobStatus,
        media::Media,
    },
    infrastructure::{
        filesystem::{identity, lyrics},
        providers::Providers,
        storage::Store,
    },
};

async fn isolated_app(path: &Path) -> Result<Application> {
    let mut app = Application::start(
        path.canonicalize()?,
        Store::connect("sqlite::memory:").await?,
        Providers::new()?,
    );
    app.queue.wait_ready().await;
    app.store = Store::connect("sqlite::memory:").await?;
    Ok(app)
}

async fn register_audio(app: &Application, path: &str) -> Result<FileVersion> {
    let key = app.inventory_root_key()?;
    let file = identity(&app.root, path)?;
    let observed = discovery::observe_file(&app.root, path, &file)?;
    app.store
        .observe_file(
            key,
            &InventoryObservation {
                path: path.into(),
                expected: app.store.inventory_path(key, path).await?,
                change: ObservationChange::Read {
                    identity: observed.identity,
                    version: observed.version,
                    media: Media::default(),
                },
            },
        )
        .await?;
    app.store
        .inventory_path(key, path)
        .await?
        .context("audio row")
}

fn snapshot(root: &Path, path: &str, kind: CleanupEntryKind) -> Result<(CleanupMember, ScanProof)> {
    let (parent, name) = open_parent(root, path)?;
    let mut proof = ScanProof::capture(
        &read_entry(&parent, name)?.context("test entry")?,
        &parent.ancestors,
    );
    if kind == CleanupEntryKind::File && crate::infrastructure::audio::is_music(Path::new(path)) {
        let mut names = lyrics::observed_names(&parent, name)?;
        names.sort_unstable();
        proof.library_lyrics = Some(names);
    }
    Ok((
        CleanupMember {
            entry: CleanupEntry {
                id: entry_id(path),
                path: path.into(),
                kind,
                selectable: true,
                bytes: None,
                modified_at: None,
                preview: None,
                link: None,
                result: None,
            },
            stamp: None,
        },
        proof,
    ))
}

fn with_proof(mut member: CleanupMember, proof: &ScanProof) -> CleanupMember {
    member.stamp = Some(proof.encode());
    member
}

async fn automatic_empty_directories(app: &Application, paths: &[&str]) -> Result<Job> {
    let key = app.inventory_root_key()?;
    let mut job = queued(JobKind::CleanupScan, String::new())?;
    job.status = JobStatus::Running;
    job.cleanup_scan = Some(CleanupOptions {
        grace_hours: 0,
        auto_clean: vec![CleanupCategory::EmptyDirectory],
        ..Default::default()
    });
    let mut records = Vec::new();
    for &path in paths {
        disk::create_dir(app.root.join(path))?;
        let (entry, proof) = snapshot(&app.root, path, CleanupEntryKind::Directory)?;
        records.push(record(
            with_proof(entry, &proof),
            vec![CleanupCategory::EmptyDirectory],
            Vec::new(),
        ));
    }
    app.store.create_scoped(&job, key).await?;
    app.store.save_cleanup_records(&job.id, &records).await?;
    assert!(
        app.store
            .begin_cleanup_automatic(&job.id, &[CleanupCategory::EmptyDirectory])
            .await?
    );
    Ok(job)
}

#[tokio::test]
async fn automatic_lyric_cleanup_rechecks_locks_after_the_scan() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let key = app.inventory_root_key()?;
    let path = "locked.wav";
    disk::write(app.root.join(path), b"audio")?;
    let file = register_audio(&app, path).await?;
    let (entry, proof) = snapshot(&app.root, path, CleanupEntryKind::File)?;
    let category = CleanupCategory::EmptyEmbeddedLyrics;
    let mut job = queued(JobKind::CleanupScan, String::new())?;
    job.status = JobStatus::Running;
    job.cleanup_scan = Some(CleanupOptions {
        grace_hours: 0,
        auto_clean: vec![category],
        ..Default::default()
    });
    app.store.create_scoped(&job, key).await?;
    let candidate = record(with_proof(entry, &proof), vec![category], Vec::new());
    app.store
        .save_cleanup_records(&job.id, &[candidate])
        .await?;
    assert!(
        app.store
            .begin_cleanup_automatic(&job.id, &[category])
            .await?
    );
    let input = app.store.inventory_input(key, &file.id).await?.unwrap();
    assert!(
        app.store
            .update_tag_locks(key, &input, &[], &[TagField::Lyrics])
            .await?
    );
    app.run_automatic_cleanup(&job).await?;
    let page = app
        .store
        .cleanup_candidates(&job.id, &Default::default(), 0, 1)
        .await?;
    let result = page.items[0].entry.result.as_ref().unwrap();
    assert_eq!(result.reason, Some(CleanupReason::Protected));
    assert_eq!(disk::read(app.root.join(path))?, b"audio");
    Ok(())
}

#[tokio::test]
async fn root_empty_directory_batch_commits_the_results_together() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let key = app.inventory_root_key()?;
    let job = automatic_empty_directories(&app, &["a", "b", "c"]).await?;
    let revision = app.store.get(&job.id).await?.unwrap().revision;
    app.run_automatic_cleanup(&job).await?;
    assert_eq!(disk::read_dir(app.root.as_path())?.count(), 0);
    assert_eq!(
        app.store.get(&job.id).await?.unwrap().revision,
        revision + 3 // one batch, the operation ending, and the parent job ending
    );
    let operation = app
        .store
        .cleanup_operation(&job.id, &job.id)
        .await?
        .unwrap();
    assert_eq!((operation.processed, operation.cleaned), (3, 3));
    assert!(
        app.store
            .pending_cleanup_checkpoints(key, None)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn cancelling_a_partially_unlinked_directory_batch_only_counts_the_removed_member()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let job = automatic_empty_directories(&app, &["a", "b"]).await?;
    let mut checkpoints = Vec::new();
    for (ordinal, path) in [(1, "a"), (2, "b")] {
        let (parent, name) = open_parent(&app.root, path)?;
        let prepared = Stage::prepare(
            &app.root,
            path,
            CleanupEntryKind::Directory,
            &read_entry(&parent, name)?.context("empty test directory")?,
            false,
            &parent.ancestors,
        )?;
        let advance = |stage: &Stage| stage.step(&app.root, false, |_, _| Ok(()), |_, _, _| Ok(()));
        let Step::Moved(moved) = advance(&prepared)? else {
            anyhow::bail!("directory was not moved");
        };
        let Step::Moved(authorized) = advance(&moved)? else {
            anyhow::bail!("unlink was not authorized");
        };
        let checkpoint = serde_json::to_string(&Journal {
            planned: 1,
            active: Some(authorized),
            ..Journal::default()
        })?;
        checkpoints.push((ordinal, checkpoint, moved.workspace_path()));
    }
    let saved: Vec<_> = checkpoints
        .iter()
        .map(|(ordinal, checkpoint, _)| (*ordinal, checkpoint.as_str()))
        .collect();
    app.store
        .checkpoint_cleanup_targets(&job.id, &saved)
        .await?;
    disk::remove_dir(app.root.join(&checkpoints[0].2).join("entry"))?;
    app.cancel_automatic_cleanup(&job).await?;
    assert!(!app.root.join("a").exists());
    assert!(app.root.join("b").is_dir());
    assert_eq!(disk::read_dir(app.root.as_path())?.count(), 1);
    let operation = app
        .store
        .cleanup_operation(&job.id, &job.id)
        .await?
        .unwrap();
    assert_eq!(
        (operation.processed, operation.cleaned, operation.deferred),
        (2, 1, 1)
    );
    Ok(())
}

fn record(
    member: CleanupMember,
    categories: Vec<CleanupCategory>,
    members: Vec<CleanupMember>,
) -> CleanupRecord {
    CleanupRecord {
        candidate: CleanupCandidate {
            entry: member.entry,
            categories,
            status: CleanupStatus::Pending,
            findings: Vec::new(),
            member_count: members.len() as i64,
        },
        stamp: member.stamp,
        members,
    }
}

fn target(path: &str, group: Option<&str>) -> CleanupTarget {
    CleanupTarget {
        candidate_id: entry_id(group.unwrap_or(path)),
        member_id: group.map(|_| entry_id(path)),
    }
}

async fn enqueue(
    app: &Application,
    directory: &str,
    records: &[CleanupRecord],
    targets: &[CleanupTarget],
) -> Result<Job> {
    let job = queued(JobKind::LibraryDelete, directory.into())?;
    assert!(
        app.store
            .enqueue_library_delete(
                &job,
                app.inventory_root_key()?,
                "confirmed",
                records,
                targets,
                &[String::new()],
            )
            .await?
    );
    let position = app.store.admission_queue().await?[0].position;
    assert!(app.store.claim_dispatch(&job.id, position).await?);
    app.store.get(&job.id).await?.context("claimed library job")
}

fn authorized_unlink(root: &Path, path: &str) -> Result<Box<Stage>> {
    let (parent, name) = open_parent(root, path)?;
    let prepared = Stage::prepare(
        root,
        path,
        CleanupEntryKind::File,
        &read_entry(&parent, name)?.context("original file")?,
        false,
        &parent.ancestors,
    )?;
    let advance = |stage: &Stage| stage.step(root, false, |_, _| Ok(()), |_, _, _| Ok(()));
    let Step::Moved(moved) = advance(&prepared)? else {
        panic!("expected staged file");
    };
    let Step::Moved(authorized) = advance(&moved)? else {
        panic!("expected unlink authorization");
    };
    Ok(authorized)
}

async fn library_audio_snapshot(
    app: &Application,
    path: &str,
) -> Result<(CleanupMember, ScanProof)> {
    let (entry, mut proof) = snapshot(&app.root, path, CleanupEntryKind::File)?;
    proof.inventory = Some(register_audio(app, path).await?);
    Ok((entry, proof))
}

#[tokio::test]
async fn library_delete_publishes_an_independent_target_before_the_other_workers_receipt()
-> Result<()> {
    use crate::application::cleanup::operations::PAUSE_TARGET;
    use tokio::{
        sync::Notify,
        time::{Duration, sleep, timeout},
    };

    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let first = "A/Track.wav";
    let independent = "B/Track.wav";
    let lyric = "A/Track.lrc";
    let cue = "C/Track.cue";
    for path in ["A", "B", "C"] {
        disk::create_dir(app.root.join(path))?;
    }
    for path in [first, independent, lyric, cue] {
        disk::write(app.root.join(path), b"synthetic contents")?;
    }
    let (track, proof) = library_audio_snapshot(&app, first).await?;
    let (other, other_proof) = library_audio_snapshot(&app, independent).await?;
    let dependency = CleanupDependency {
        path: first.into(),
        stamp: proof.version.exact.clone(),
    };
    let (lyrics, mut lyrics_proof) = snapshot(&app.root, lyric, CleanupEntryKind::File)?;
    let (sheet, mut sheet_proof) = snapshot(&app.root, cue, CleanupEntryKind::File)?;
    lyrics_proof.dependencies.push(dependency.clone());
    sheet_proof.dependencies.push(dependency);
    let records = [
        record(with_proof(track, &proof), vec![], vec![]),
        record(with_proof(other, &other_proof), vec![], vec![]),
        record(
            with_proof(lyrics, &lyrics_proof),
            vec![CleanupCategory::OrphanLyrics],
            vec![],
        ),
        record(with_proof(sheet, &sheet_proof), vec![], vec![]),
    ];
    let targets = [first, independent, lyric, cue].map(|path| target(path, None));
    let job = enqueue(&app, "", &records, &targets).await?;
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let running = {
        let (app, job) = (app.clone(), job.clone());
        let pause = (1, entered.clone(), release.clone());
        tokio::spawn(async move {
            PAUSE_TARGET
                .scope(pause, app.run_library_delete(&job))
                .await
        })
    };
    let progress = timeout(Duration::from_secs(5), async {
        entered.notified().await;
        loop {
            let results = app
                .store
                .cleanup_operation_items(&job.id, &job.id, 0, 4)
                .await?;
            if results.items[1]
                .result
                .as_ref()
                .is_some_and(|result| result.outcome == CleanupOutcome::Cleaned)
            {
                ensure!(
                    results
                        .items
                        .iter()
                        .enumerate()
                        .all(|(index, item)| index == 1 || item.result.is_none()),
                    "a dependent target started before the first audio receipt",
                );
                ensure!(
                    app.root.join(first).is_file()
                        && app.root.join(lyric).is_file()
                        && app.root.join(cue).is_file(),
                    "the paused target and its dependencies must remain present"
                );
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    release.notify_one();
    running.await??;
    progress??;
    let operation = app
        .store
        .cleanup_operation(&job.id, &job.id)
        .await?
        .unwrap();
    assert_eq!((operation.processed, operation.cleaned), (4, 4));
    assert!(
        [first, independent, lyric, cue]
            .iter()
            .all(|path| !app.root.join(path).exists())
    );
    Ok(())
}

#[tokio::test]
async fn library_delete_settles_multiple_saved_checkpoints_after_an_interruption() -> Result<()> {
    for cancel in [false, true] {
        let temp = tempfile::tempdir()?;
        let app = isolated_app(temp.path()).await?;
        let first = "A/Track.wav";
        let second = "B/Track.wav";
        let third = "C/Track.wav";
        let paths = [first, second, third];
        let mut records = Vec::new();
        let mut versions = Vec::new();
        for path in paths {
            disk::create_dir_all(app.root.join(path).parent().unwrap())?;
            disk::write(app.root.join(path), b"synthetic audio")?;
            let (entry, proof) = library_audio_snapshot(&app, path).await?;
            versions.push(proof.inventory.clone().unwrap());
            records.push(record(with_proof(entry, &proof), vec![], vec![]));
        }
        let targets = paths.map(|path| target(path, None));
        let job = enqueue(&app, "", &records, &targets).await?;
        for (index, path) in [first, second].into_iter().enumerate() {
            let stage = authorized_unlink(&app.root, path)?;
            let workspace = app.root.join(stage.workspace_path());
            app.save_cleanup_checkpoint(
                &job.id,
                (index + 1) as i64,
                &Journal {
                    planned: 1,
                    active: Some(stage),
                    library_inventory: Some(versions[index].clone()),
                    ..Journal::default()
                },
            )
            .await?;
            if index == 0 {
                // The process stopped after the unlink but before the result
                // or workspace retirement was recorded.
                disk::remove_file(workspace.join(stage::SLOT))?;
            }
        }
        if cancel {
            app.finish_cancelled(&job, false).await?;
        } else {
            app.run_library_delete(&job).await?;
        }
        let key = app.inventory_root_key()?;
        for (index, path) in paths.into_iter().enumerate() {
            let untouched = cancel && index > 0;
            assert_eq!(app.root.join(path).is_file(), untouched);
            assert_eq!(
                app.store.inventory_path(key, path).await?.is_some(),
                untouched
            );
            assert_eq!(
                disk::read_dir(app.root.join(path).parent().unwrap())?.count(),
                usize::from(untouched)
            );
        }
        let operation = app
            .store
            .cleanup_operation(&job.id, &job.id)
            .await?
            .unwrap();
        if cancel {
            assert_eq!(operation.status, JobStatus::Cancelled);
            assert_eq!(
                (operation.processed, operation.cleaned, operation.deferred),
                (2, 1, 1)
            );
        } else {
            assert_eq!(operation.status, JobStatus::Completed);
            assert_eq!((operation.processed, operation.cleaned), (3, 3));
        }
        assert!(
            app.store
                .pending_cleanup_checkpoints(key, None)
                .await?
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test]
async fn resumed_confirmed_member_requires_the_same_outer_album() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let scope = "Album/ordinary";
    let path = "Album/ordinary/stale.lrc";
    let cover = app.root.join("Album/cover.jpg");
    disk::create_dir_all(app.root.join(scope))?;
    disk::write(&cover, b"original")?;
    let key = app.inventory_root_key()?;
    for changed in [false, true] {
        disk::write(app.root.join(path), b"content")?;
        let mut job = queued(JobKind::CleanupScan, scope.into())?;
        job.status = JobStatus::Running;
        job.cleanup_scan = Some(CleanupOptions::default());
        app.store.create_scoped(&job, key).await?;
        app.run_cleanup_scan(&job).await?;
        let request = CleanupRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            items: vec![target(path, Some(scope))],
        };
        let operation = app
            .store
            .enqueue_cleanup(&job.id, key, &request)
            .await?
            .context("confirmed member")?;
        let id = &operation.id;
        let position = app.store.admission_queue().await?[0].position;
        let Dispatch::Claimed(claim) = app
            .store
            .claim_task(id, position, key, SystemClock.now(), NonZeroUsize::MAX)
            .await?
        else {
            panic!("confirmed cleanup was not claimable");
        };
        assert_eq!(claim.id().step, *id);
        let journal = Journal {
            planned: 1,
            active: Some(authorized_unlink(&app.root, path)?),
            ..Journal::default()
        };
        app.save_cleanup_checkpoint(id, 1, &journal).await?;
        if changed {
            disk::write(&cover, b"new cover")?;
        }
        app.run_manual_cleanup(&job.id, id).await?;
        let results = app.store.cleanup_operation_items(&job.id, id, 0, 1).await?;
        let result = results.items[0]
            .result
            .as_ref()
            .context("replayed member")?;
        if changed {
            assert_eq!(result.outcome, CleanupOutcome::Invalidated);
            assert_eq!(result.reason, Some(CleanupReason::Protected));
            assert_eq!(result.freed_bytes, Some(0));
            assert_eq!(disk::read(app.root.join(path))?, b"content");
        } else {
            assert_eq!(result.outcome, CleanupOutcome::Cleaned);
            assert!(!app.root.join(path).exists());
        }
        assert!(
            app.store
                .pending_cleanup_checkpoints(key, None)
                .await?
                .is_empty()
        );
        assert_eq!(
            disk::read_dir(app.root.join(scope))?.count(),
            usize::from(changed)
        );
    }
    Ok(())
}

#[tokio::test]
async fn ambiguous_cleanup_target_retains_its_checkpoint_and_allows_disjoint_work() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let scope = "Inbox";
    let ambiguous = "Inbox/A/one.lrc";
    let independent = "Inbox/Z/two.lrc";
    for path in [ambiguous, independent] {
        let path = app.root.join(path);
        disk::create_dir_all(path.parent().context("fixture parent")?)?;
        disk::write(path, b"original")?;
    }
    let key = app.inventory_root_key()?;
    let mut job = queued(JobKind::CleanupScan, scope.into())?;
    job.status = JobStatus::Running;
    job.cleanup_scan = Some(CleanupOptions::default());
    app.store.create_scoped(&job, key).await?;
    app.run_cleanup_scan(&job).await?;
    let operation = app
        .store
        .enqueue_cleanup(
            &job.id,
            key,
            &CleanupRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                items: vec![target(ambiguous, None), target(independent, None)],
            },
        )
        .await?
        .context("confirmed targets")?;
    let position = app.store.admission_queue().await?[0].position;
    assert!(matches!(
        app.store
            .claim_task(
                &operation.id,
                position,
                key,
                SystemClock.now(),
                NonZeroUsize::MIN
            )
            .await?,
        Dispatch::Claimed(_)
    ));
    let stage = authorized_unlink(&app.root, ambiguous)?;
    let held = app.root.join(stage.workspace_path()).join(stage::SLOT);
    let journal = Journal {
        planned: 1,
        active: Some(stage),
        ..Journal::default()
    };
    app.save_cleanup_checkpoint(&operation.id, 1, &journal)
        .await?;
    disk::write(app.root.join(ambiguous), b"replacement")?;

    app.run_manual_cleanup(&job.id, &operation.id).await?;
    let result = app
        .store
        .cleanup_operation(&job.id, &operation.id)
        .await?
        .context("cleanup result")?;
    assert_eq!(result.status, JobStatus::Interrupted);
    assert_eq!((result.failed, result.cleaned, result.processed), (1, 1, 2));
    assert_eq!(disk::read(&held)?, b"original");
    assert_eq!(disk::read(app.root.join(ambiguous))?, b"replacement");
    assert!(!app.root.join(independent).exists());
    assert_eq!(
        app.store
            .pending_cleanup_checkpoints(key, None)
            .await?
            .len(),
        1
    );
    app.store.recover_queue(key, SystemClock.now()).await?;
    let mut pending = queued(JobKind::CleanupScan, scope.into())?;
    pending.cleanup_scan = Some(CleanupOptions::default());
    let pending = app.submit_manual(pending, None, None, None, false).await?;
    let queue = app.queue_snapshot().await?;
    let old = queue
        .iter()
        .find(|node| node.id == operation.id)
        .context("review record")?;
    assert_eq!(old.run_status.reminders.needs_review, 1);
    let scan = queue
        .iter()
        .find(|node| node.id == pending.id)
        .context("pending scan")?;
    assert!(scan.blockers.is_empty());
    assert_eq!(scan.recovery_conflicts[0].id, operation.id);
    assert_eq!(scan.recovery_conflicts[0].blocking_path, ambiguous);

    let unrelated = "Inbox/Z/new-orphan.lrc";
    disk::write(app.root.join(unrelated), b"new orphan")?;
    assert!(app.store.claim_dispatch(&pending.id, scan.position).await?);
    app.run(&pending).await?;
    let processed = app.store.snapshot(&pending.id).await?.unwrap();
    assert!(processed.status.is_terminal());
    assert!(
        app.cleanup_preview(&pending, &entry_id(unrelated), None)
            .await
            .is_ok()
    );
    assert!(
        app.cleanup_preview(&pending, &entry_id(ambiguous), None)
            .await
            .is_err()
    );
    assert_eq!(disk::read(&held)?, b"original");

    let mut archive = queued(JobKind::ArchiveMusic, scope.into())?;
    archive.archive_music = Some(crate::domain::organization::MusicArchiveOptions::default());
    let archive = app.submit_manual(archive, None, None, None, false).await?;
    let queue = app.queue_snapshot().await?;
    let archive_node = queue.iter().find(|node| node.id == archive.id).unwrap();
    assert!(archive_node.blockers.is_empty());
    assert!(
        app.store
            .claim_dispatch(&archive.id, archive_node.position)
            .await?
    );
    app.run(&archive).await?;
    let archive = app.store.snapshot(&archive.id).await?.unwrap();
    assert_eq!(archive.status, JobStatus::Failed);
    assert_eq!(archive.reason.as_deref(), Some("recovery_conflict"));

    let router = crate::http::router(app.clone(), temp.path().to_path_buf());
    let request = |method: axum::http::Method| {
        use tower::ServiceExt;
        router.clone().oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(format!(
                    "/api/jobs/{}/cleanup/operations/{}/review",
                    job.id, operation.id
                ))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
    };
    let get_check = || async {
        let response = request(axum::http::Method::GET).await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 16_384).await?;
        Ok::<_, anyhow::Error>(serde_json::from_slice::<serde_json::Value>(&body)?)
    };
    let source_state = || async {
        use tower::ServiceExt;
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::get(format!(
                    "/api/jobs/{}/cleanup/recovery/{}?path=Inbox%2FA%2Fone.lrc",
                    job.id, operation.id,
                ))
                .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 16_384).await?;
        Ok::<_, anyhow::Error>(serde_json::from_slice::<serde_json::Value>(&body)?)
    };
    let source = source_state().await?;
    assert_eq!(source["kind"], "manual_cleanup");
    assert_eq!(source["job_id"], job.id);
    assert_eq!(source["operation_id"], operation.id);
    assert_eq!(source["state"], "needs_review");

    let inspection = get_check().await?;
    assert_eq!(inspection[0]["state"], "destination_occupied");
    assert_eq!(inspection[0]["path"], ambiguous);
    assert_eq!(
        request(axum::http::Method::POST).await?.status(),
        axum::http::StatusCode::CONFLICT
    );
    let unchanged = app
        .store
        .cleanup_operation(&job.id, &operation.id)
        .await?
        .unwrap();
    assert_eq!(unchanged.status, JobStatus::Interrupted);
    assert_eq!((unchanged.failed, unchanged.processed), (1, 2));
    assert_eq!(disk::read(&held)?, b"original");
    assert_eq!(disk::read(app.root.join(ambiguous))?, b"replacement");

    disk::rename(app.root.join(ambiguous), app.root.join("replacement.lrc"))?;
    assert_eq!(get_check().await?[0]["state"], "ready");
    assert_eq!(
        request(axum::http::Method::POST).await?.status(),
        axum::http::StatusCode::ACCEPTED
    );
    assert_eq!(
        request(axum::http::Method::POST).await?.status(),
        axum::http::StatusCode::CONFLICT
    );
    assert_eq!(source_state().await?["state"], "pending");
    app.store.recover_queue(key, SystemClock.now()).await?;
    assert!(matches!(
        app.store
            .claim_task(
                &operation.id,
                position,
                key,
                SystemClock.now(),
                NonZeroUsize::MIN
            )
            .await?,
        Dispatch::Claimed(_)
    ));
    app.run_manual_cleanup(&job.id, &operation.id).await?;
    let result = app
        .store
        .cleanup_operation(&job.id, &operation.id)
        .await?
        .unwrap();
    assert_eq!(result.status, JobStatus::Cancelled);
    assert_eq!(source_state().await?["state"], "resolved");
    assert_eq!((result.cleaned, result.processed, result.failed), (1, 2, 0));
    assert_eq!(disk::read(app.root.join(ambiguous))?, b"original");
    assert_eq!(
        disk::read(app.root.join("replacement.lrc"))?,
        b"replacement"
    );
    assert!(
        app.store
            .pending_cleanup_checkpoints(key, None)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn manual_review_releases_a_restored_directory_after_container_replacement() -> Result<()> {
    use crate::domain::cleanup::CleanupReviewState;

    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let key = app.inventory_root_key()?;
    let path = "Album/CD1";
    disk::create_dir_all(app.root.join(path))?;
    disk::create_dir(app.root.join("Album/CD2"))?;
    disk::create_dir(app.root.join("Album/CD3"))?;
    let mut job = queued(JobKind::CleanupScan, String::new())?;
    job.status = JobStatus::Running;
    job.cleanup_scan = Some(CleanupOptions::default());
    app.store.create_scoped(&job, key).await?;
    app.run_cleanup_scan(&job).await?;
    let operation = app
        .store
        .enqueue_cleanup(
            &job.id,
            key,
            &CleanupRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                items: vec![target("Album", None)],
            },
        )
        .await?
        .context("directory cleanup")?;
    let position = app.store.admission_queue().await?[0].position;
    let claim = || {
        app.store.claim_task(
            &operation.id,
            position,
            key,
            SystemClock.now(),
            NonZeroUsize::MIN,
        )
    };
    assert!(matches!(claim().await?, Dispatch::Claimed(_)));
    let (parent, name) = open_parent(&app.root, path)?;
    let original = read_entry(&parent, name)?.context("original")?;
    let stage = Stage::prepare(
        &app.root,
        path,
        CleanupEntryKind::Directory,
        &original,
        false,
        &parent.ancestors,
    )?;
    let workspace = app.root.join(stage.workspace_path());
    let slot = workspace.join(stage::SLOT);
    disk::rename(app.root.join(path), &slot)?;
    disk::rename(&slot, app.root.join(path))?;
    let mut saved = serde_json::to_value(stage)?;
    saved["parents"][0]["inode"] = serde_json::json!(0);
    let journal = Journal {
        planned: 4,
        active: Some(Box::new(serde_json::from_value(saved.clone())?)),
        ..Journal::default()
    };
    app.save_cleanup_checkpoint(&operation.id, 1, &journal)
        .await?;
    app.run_manual_cleanup(&job.id, &operation.id).await?;
    app.store.recover_queue(key, SystemClock.now()).await?;

    // A different library root or a newly occupied workspace must stay protected.
    saved["parents"][app.root.components().count() - 1]["inode"] = serde_json::json!(0);
    let wrong_root: Stage = serde_json::from_value(saved)?;
    assert!(wrong_root.review(&app.root)? == CleanupReviewState::Unverified);
    disk::write(&slot, b"unrelated")?;
    assert!(!app.review_cleanup_operation(&job.id, &operation.id).await?);
    assert_eq!(disk::read(&slot)?, b"unrelated");
    disk::remove_file(&slot)?;
    let checks = app
        .inspect_cleanup_operation(&job.id, &operation.id)
        .await?;
    assert_eq!(checks.len(), 1);
    assert!(checks[0].state == CleanupReviewState::Ready);
    assert!(workspace.exists());
    assert!(app.review_cleanup_operation(&job.id, &operation.id).await?);
    app.store.recover_queue(key, SystemClock.now()).await?;
    assert!(matches!(claim().await?, Dispatch::Claimed(_)));
    app.run_manual_cleanup(&job.id, &operation.id).await?;
    assert!(!workspace.exists());
    assert_eq!(read_entry(&parent, name)?.unwrap().st_ino, original.st_ino);
    assert!(
        app.store
            .pending_cleanup_checkpoints(key, None)
            .await?
            .is_empty()
    );
    let mut next = queued(JobKind::CleanupScan, String::new())?;
    next.cleanup_scan = Some(CleanupOptions::default());
    let next = app.submit_manual(next, None, None, None, false).await?;
    let queue = app.queue_snapshot().await?;
    let scan = queue.iter().find(|node| node.id == next.id).unwrap();
    assert!(scan.recovery_conflicts.is_empty());
    assert!(app.store.claim_dispatch(&next.id, scan.position).await?);
    app.run(&next).await?;
    assert!(
        app.store
            .items(&next.id, 0, 1, Some("recovery_unavailable"))
            .await?
            .is_empty()
    );
    let album = app
        .store
        .cleanup_entry(&next.id, &entry_id("Album"), None)
        .await?
        .context("restored album is discoverable again")?;
    assert!(album.entry.selectable);
    Ok(())
}

#[tokio::test]
async fn startup_retires_only_the_already_restored_automatic_cleanup_directory() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let key = app.inventory_root_key()?;
    let restored = "a-restored";
    let staged = "b-staged";
    let category = CleanupCategory::EmptyDirectory;
    let mut records = Vec::new();
    for path in [restored, staged] {
        disk::create_dir(app.root.join(path))?;
        let (member, proof) = snapshot(&app.root, path, CleanupEntryKind::Directory)?;
        records.push(record(with_proof(member, &proof), vec![category], vec![]));
    }
    let mut job = queued(JobKind::CleanupScan, String::new())?;
    job.status = JobStatus::Running;
    job.cleanup_scan = Some(CleanupOptions {
        grace_hours: 0,
        auto_clean: vec![category],
        ..Default::default()
    });
    app.store.create_scoped(&job, key).await?;
    app.store.save_cleanup_records(&job.id, &records).await?;
    assert!(
        app.store
            .begin_cleanup_automatic(&job.id, &[category])
            .await?
    );

    let failure = "Could not reconcile cleanup evidence";
    let mut workspaces = Vec::new();
    for (ordinal, path) in [(1, restored), (2, staged)] {
        let (parent, name) = open_parent(&app.root, path)?;
        let stage = Stage::prepare(
            &app.root,
            path,
            CleanupEntryKind::Directory,
            &read_entry(&parent, name)?.context("original directory")?,
            false,
            &parent.ancestors,
        )?;
        let workspace = app.root.join(stage.workspace_path());
        let slot = workspace.join("entry");
        disk::rename(app.root.join(path), &slot)?;
        if path == restored {
            disk::rename(&slot, app.root.join(path))?;
        }
        workspaces.push(workspace);
        let mut receipt = serde_json::to_value(stage)?;
        // Simulate the root filesystem of a previous container above the library mount.
        receipt["parents"][0]["inode"] = serde_json::json!(0);
        let journal = Journal {
            planned: 1,
            active: Some(Box::new(serde_json::from_value(receipt)?)),
            ..Journal::default()
        };
        app.save_cleanup_checkpoint(&job.id, ordinal, &journal)
            .await?;
        app.store
            .record_cleanup_result(
                &job.id,
                &job.id,
                ordinal,
                &CleanupResult {
                    operation_id: job.id.clone(),
                    trigger: CleanupTrigger::Automatic,
                    outcome: CleanupOutcome::Failed,
                    reason: Some(CleanupReason::Interrupted),
                    detail: Some(failure.into()),
                    at: now_ms(),
                    freed_bytes: None,
                },
                true,
            )
            .await?;
    }
    app.store
        .finish_cleanup_operation(&job.id, JobStatus::Interrupted, Some(failure))
        .await?;
    app.store
        .interrupt_job(
            &job.id,
            "cleanup_conflict",
            &crate::domain::diagnostics::FileError {
                stage: crate::domain::diagnostics::FileErrorStage::Verify,
                message: failure.into(),
            },
        )
        .await?;

    let restarted =
        Application::start(app.root.to_path_buf(), app.store.clone(), Providers::new()?);
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        restarted.queue.wait_ready(),
    )
    .await?;
    restarted.shutdown().await;
    assert!(app.root.join(restored).is_dir());
    assert!(!workspaces[0].exists());
    assert!(!app.root.join(staged).exists());
    assert!(workspaces[1].join("entry").is_dir());
    assert!(
        app.store
            .cleanup_target_checkpoint(&job.id, 1)
            .await?
            .is_none()
    );
    assert!(
        app.store
            .cleanup_target_checkpoint(&job.id, 2)
            .await?
            .is_some()
    );
    let operation = app
        .store
        .cleanup_operation(&job.id, &job.id)
        .await?
        .unwrap();
    assert_eq!(operation.status, JobStatus::Interrupted);
    let recovery = |path| app.cleanup_recovery_source(&job.id, &job.id, path);
    let restored = serde_json::to_value(recovery(restored).await?)?;
    let staged = serde_json::to_value(recovery(staged).await?)?;
    assert_eq!(restored["kind"], "automatic_cleanup");
    assert_eq!(restored["state"], "resolved");
    assert_eq!(staged["state"], "needs_review");
    assert_eq!(
        serde_json::to_value(recovery("").await?)?["state"],
        "needs_review"
    );
    assert_eq!(
        (operation.failed, operation.cleaned, operation.processed),
        (2, 0, 2)
    );
    Ok(())
}

#[tokio::test]
async fn resumed_album_rechecks_outer_protection_before_authorized_unlink() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let album = "Inbox/Outer/Inner";
    let path = "Inbox/Outer/Inner/rip.log";
    let bytes = b"Exact Audio Copy V1.6\n";
    disk::create_dir_all(app.root.join(album))?;
    disk::write(app.root.join(path), bytes)?;
    let (entry, proof) = snapshot(&app.root, album, CleanupEntryKind::Directory)?;
    let (log, log_proof) = snapshot(&app.root, path, CleanupEntryKind::File)?;
    let category = CleanupCategory::OrphanAlbumAttachments;
    let group = record(
        with_proof(entry, &proof),
        vec![category],
        vec![with_proof(log, &log_proof)],
    );
    let mut job = queued(JobKind::CleanupScan, "Inbox".into())?;
    job.status = JobStatus::Running;
    job.cleanup_scan = Some(CleanupOptions {
        grace_hours: 0,
        auto_clean: vec![category],
        ..Default::default()
    });
    app.store
        .create_scoped(&job, app.inventory_root_key()?)
        .await?;
    app.store.save_cleanup_records(&job.id, &[group]).await?;
    assert!(
        app.store
            .begin_cleanup_automatic(&job.id, &[category])
            .await?
    );

    let journal = Journal {
        planned: 2,
        active: Some(authorized_unlink(&app.root, path)?),
        ..Default::default()
    };
    app.save_cleanup_checkpoint(&job.id, 1, &journal).await?;
    assert!(!app.root.join(path).exists());
    disk::write(app.root.join("Inbox/Outer/cover.jpg"), b"cover")?;
    app.run_cleanup_scan(&job).await?;
    let results = app
        .store
        .cleanup_operation_items(&job.id, &job.id, 0, 1)
        .await?;
    let result = results.items[0].result.as_ref().context("replayed group")?;
    assert_eq!(result.outcome, CleanupOutcome::Invalidated);
    assert_eq!(result.reason, Some(CleanupReason::Protected));
    let status = app.public_job_snapshot(&job.id).await?.unwrap().run_status;
    assert_eq!(status.reminders.related_incomplete, 0);
    assert_eq!(result.freed_bytes, Some(0));
    assert_eq!(disk::read(app.root.join(path))?, bytes);
    assert_eq!(disk::read_dir(app.root.join(album))?.count(), 1);
    assert!(
        app.store
            .pending_cleanup_checkpoints(app.inventory_root_key()?, None)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn exclusive_album_checks_its_manifest_and_removes_one_path_per_target() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let album = "Album";
    let disc = "Album/Disc 1";
    let audio = "Album/Disc 1/Track.flac";
    let lyric = "Album/Disc 1/Track.lrc";
    let cue = "Album/Disc 1/Disc.cue";
    disk::create_dir_all(app.root.join(disc))?;
    disk::write(app.root.join(audio), "synthetic audio")?;
    disk::write(app.root.join(lyric), "synthetic lyrics")?;
    disk::write(app.root.join(cue), "synthetic cue")?;
    let inventory = register_audio(&app, audio).await?;
    let (track, mut track_proof) = snapshot(&app.root, audio, CleanupEntryKind::File)?;
    track_proof.inventory = Some(inventory.clone());
    let (sidecar, sidecar_proof) = snapshot(&app.root, lyric, CleanupEntryKind::File)?;
    let (cue_member, mut cue_proof) = snapshot(&app.root, cue, CleanupEntryKind::File)?;
    cue_proof.dependencies.push(CleanupDependency {
        path: audio.into(),
        stamp: track_proof.version.exact.clone(),
    });
    let (disc_member, disc_proof) = snapshot(&app.root, disc, CleanupEntryKind::Directory)?;
    let (album_member, album_proof) = snapshot(&app.root, album, CleanupEntryKind::Directory)?;
    let records = [record(
        with_proof(album_member, &album_proof),
        vec![],
        vec![
            with_proof(track, &track_proof),
            with_proof(sidecar, &sidecar_proof),
            with_proof(cue_member, &cue_proof),
            with_proof(disc_member, &disc_proof),
        ],
    )];
    let targets = [
        target(audio, Some(album)),
        target(lyric, Some(album)),
        target(cue, Some(album)),
        target(disc, Some(album)),
        target(album, None),
    ];
    let job = enqueue(&app, album, &records, &targets).await?;
    app.run_library_delete(&job).await?;
    let operation = app
        .store
        .cleanup_operation(&job.id, &job.id)
        .await?
        .unwrap();
    assert_eq!(
        operation.status,
        JobStatus::Completed,
        "{:?}",
        app.store
            .cleanup_operation_items(&job.id, &job.id, 0, 5)
            .await?
            .items
    );
    assert!(!app.root.join(album).exists());
    assert_eq!(operation.cleaned, 5);
    assert!(
        app.store
            .inventory_input(app.inventory_root_key()?, &inventory.id)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn sidecars_require_verified_owner_removal_and_a_fresh_ownership_check() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let audio = "Track.flac";
    let lyric = "Track.lrc";
    let added = "Track.en.lrc";
    disk::write(app.root.join(audio), "synthetic audio")?;
    disk::write(app.root.join(lyric), "synthetic lyrics")?;
    let inventory = register_audio(&app, audio).await?;
    let (track, mut track_proof) = snapshot(&app.root, audio, CleanupEntryKind::File)?;
    track_proof.inventory = Some(inventory.clone());
    let (sidecar, mut sidecar_proof) = snapshot(&app.root, lyric, CleanupEntryKind::File)?;
    sidecar_proof.dependencies.push(CleanupDependency {
        path: audio.into(),
        stamp: track_proof.version.exact.clone(),
    });
    let records = [
        record(with_proof(track, &track_proof), vec![], vec![]),
        record(
            with_proof(sidecar, &sidecar_proof),
            vec![CleanupCategory::OrphanLyrics],
            vec![],
        ),
    ];
    let targets = [target(audio, None), target(lyric, None)];
    let job = enqueue(&app, "", &records, &targets).await?;
    disk::write(app.root.join(added), "new lyrics")?;
    app.run_library_delete(&job).await?;
    let items = app
        .store
        .cleanup_operation_items(&job.id, &job.id, 0, 2)
        .await?;
    assert_eq!(
        items.items[0].result.as_ref().unwrap().reason,
        Some(CleanupReason::NewContents)
    );
    assert_eq!(
        items.items[1].result.as_ref().unwrap().reason,
        Some(CleanupReason::DependencyBlocked)
    );
    assert_eq!(
        items.items[1].result.as_ref().unwrap().detail.as_deref(),
        Some("No verified cleanup result for Track.flac")
    );
    let status = app.public_job_snapshot(&job.id).await?.unwrap().run_status;
    assert_eq!(status.reminders.related_incomplete, 1);
    assert!(
        app.root.join(audio).exists()
            && app.root.join(lyric).exists()
            && app.root.join(added).exists()
    );
    assert_eq!(
        app.store
            .inventory_path(app.inventory_root_key()?, audio)
            .await?,
        Some(inventory)
    );

    let job = enqueue(&app, "", &records, &targets).await?;
    disk::remove_file(app.root.join(audio))?;
    app.run_library_delete(&job).await?;
    let items = app
        .store
        .cleanup_operation_items(&job.id, &job.id, 0, 2)
        .await?;
    assert_eq!(
        items.items[0].result.as_ref().unwrap().reason,
        Some(CleanupReason::Missing)
    );
    assert_eq!(
        items.items[1].result.as_ref().unwrap().reason,
        Some(CleanupReason::DependencyBlocked)
    );
    assert!(app.root.join(lyric).exists() && app.root.join(added).exists());

    disk::remove_file(app.root.join(added))?;
    disk::write(app.root.join(audio), "synthetic audio")?;
    let inventory = register_audio(&app, audio).await?;
    let (track, mut track_proof) = snapshot(&app.root, audio, CleanupEntryKind::File)?;
    track_proof.inventory = Some(inventory);
    let (sidecar, mut sidecar_proof) = snapshot(&app.root, lyric, CleanupEntryKind::File)?;
    sidecar_proof.dependencies.push(CleanupDependency {
        path: audio.into(),
        stamp: track_proof.version.exact.clone(),
    });
    let records = [
        record(with_proof(track, &track_proof), vec![], vec![]),
        record(
            with_proof(sidecar, &sidecar_proof),
            vec![CleanupCategory::OrphanLyrics],
            vec![],
        ),
    ];
    let job = enqueue(&app, "", &records, &targets).await?;
    let first = app
        .store
        .next_cleanup_target(&job.id, None, false)
        .await?
        .unwrap();
    let ordinal = first.ordinal;
    let removed = app
        .execute_cleanup_target(&job, &job.id, CleanupTrigger::Manual, first, false)
        .await?;
    assert_eq!(removed.outcome, CleanupOutcome::Cleaned);
    app.store
        .record_cleanup_result(&job.id, &job.id, ordinal, &removed, false)
        .await?;
    disk::write(app.root.join("Track.ogg"), "new owner")?;
    app.run_library_delete(&job).await?;
    let items = app
        .store
        .cleanup_operation_items(&job.id, &job.id, 0, 2)
        .await?;
    assert_eq!(
        items.items[1].result.as_ref().unwrap().reason,
        Some(CleanupReason::Associated)
    );
    let status = app.public_job_snapshot(&job.id).await?.unwrap().run_status;
    assert_eq!(status.reminders.related_incomplete, 0);
    assert!(app.root.join(lyric).exists());
    Ok(())
}

#[tokio::test]
async fn cancelled_replay_retires_the_old_audio_with_or_without_an_indexed_replacement()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = isolated_app(temp.path()).await?;
    let key = app.inventory_root_key()?;
    for (audio, index_replacement) in [("First.flac", false), ("Second.flac", true)] {
        disk::write(app.root.join(audio), "synthetic original")?;
        let original = register_audio(&app, audio).await?;
        let (entry, mut proof) = snapshot(&app.root, audio, CleanupEntryKind::File)?;
        proof.inventory = Some(original.clone());
        let job = enqueue(
            &app,
            "",
            &[record(with_proof(entry, &proof), vec![], vec![])],
            &[target(audio, None)],
        )
        .await?;
        let (parent, name) = open_parent(&app.root, audio)?;
        let prepared = Stage::prepare(
            &app.root,
            audio,
            CleanupEntryKind::File,
            &read_entry(&parent, name)?.context("original audio")?,
            false,
            &parent.ancestors,
        )?;
        let advance = |stage: &Stage| stage.step(&app.root, false, |_, _| Ok(()), |_, _, _| Ok(()));
        let Step::Moved(moved) = advance(&prepared)? else {
            panic!("expected staged audio")
        };
        let Step::Moved(authorized) = advance(&moved)? else {
            panic!("expected unlink authorization")
        };
        let journal = Journal {
            planned: 1,
            active: Some(authorized.clone()),
            library_inventory: Some(original.clone()),
            ..Journal::default()
        };
        app.save_cleanup_checkpoint(&job.id, 1, &journal).await?;
        assert!(matches!(advance(&authorized)?, Step::Finished(_)));
        // Simulate the process restarting with the pre-unlink checkpoint.
        disk::write(app.root.join(audio), "different audio")?;
        let replacement = if index_replacement {
            Some(register_audio(&app, audio).await?)
        } else {
            None
        };
        app.finish_cancelled(&job, false).await?;
        assert_eq!(app.store.inventory_path(key, audio).await?, replacement);
        assert!(
            app.store
                .inventory_input(key, &original.id)
                .await?
                .is_none()
        );
        assert_eq!(disk::read(app.root.join(audio))?, b"different audio");
        let operation = app
            .store
            .cleanup_operation(&job.id, &job.id)
            .await?
            .unwrap();
        assert_eq!(operation.status, JobStatus::Cancelled);
        assert_eq!(operation.cleaned, 1);
    }
    Ok(())
}
