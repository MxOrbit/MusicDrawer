use std::num::NonZeroUsize;

use task_engine::{Clock, Dispatch, SystemClock};

use super::*;
use crate::domain::{
    admission::Scope,
    cleanup::{
        CleanupEntryKind, CleanupFinding, CleanupFindingKind, CleanupOptions, CleanupOutcome,
        CleanupPreviewKind, CleanupRequest, CleanupResult, CleanupTarget, CleanupTrigger, entry_id,
    },
    jobs::{Job, JobKind, JobRecovery, JobStatus, JobTrigger},
};

// Exercise the extended protocol even when the lookups return no rows.
// CI resets unnamed statements on every PgBouncer backend release.
#[tokio::test]
async fn tag_locks_and_recovery_lookups_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    let id = uuid::Uuid::new_v4().to_string();

    assert!(store.locked_fields(&root, &id).await?.is_empty());
    assert!(store.failed_album_source(&root, &id, &id).await?.is_none());
    assert!(
        store
            .archived_location(&root, &id, "song.flac")
            .await?
            .is_none()
    );
    assert!(
        store
            .cleanup_recovery_duplicate(&root, &id)
            .await?
            .is_none()
    );
    assert!(
        store
            .cleanup_recovery_task_status(&root, &id)
            .await?
            .is_none()
    );
    assert!(store.cleanup_recovery_workflow_step(&id).await?.is_none());
    Ok(())
}

async fn claim_cleanup_fixture(
    store: &Store,
    root: &str,
    operation: &str,
) -> Result<Option<String>> {
    let (parent, position): (String, i64) = with_pool!(&store.pool, pool, {
        let mut tx = pool.begin().await?;
        let row = sqlx::query_as("SELECT job_id, position FROM cleanup_operations WHERE id = $1")
            .bind(operation)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        row
    });
    let claim = store
        .claim_task(
            operation,
            position,
            root,
            SystemClock.now(),
            NonZeroUsize::MAX,
        )
        .await?;
    if let Dispatch::Claimed(claim) = claim {
        assert_eq!(claim.id().step, operation);
        Ok(Some(parent))
    } else {
        Ok(None)
    }
}

fn deletion_job() -> Job {
    let mut job = job(&uuid::Uuid::new_v4().to_string(), JobKind::LibraryDelete);
    job.status = JobStatus::Queued;
    job.selected_count = Some(1);
    job
}

#[tokio::test]
async fn library_delete_confirmation_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    let delete = deletion_job();
    let id = delete.id.as_str();
    let album = "Music/Album";
    let track = "Music/Album/Track.flac";
    let alias = "Links/Track.en.flac";
    let paths = [album.to_owned(), alias.to_owned()];
    let targets = [
        selection(alias, None),
        selection(album, Some(track)),
        selection(album, None),
    ];
    let group = || directory_group(album, CleanupStatus::Pending, vec![entry(track, Some(3))]);

    let mut existing = job(&uuid::Uuid::new_v4().to_string(), JobKind::Scan);
    existing.status = JobStatus::Queued;
    existing.directory = album.into();
    store.create_scoped(&existing, &root).await?;

    assert!(
        store
            .enqueue_library_delete(
                &delete,
                &root,
                "confirmed",
                &[group(), record(alias, Some(-1))],
                &targets,
                &paths
            )
            .await
            .is_err()
    );
    assert!(store.get(id).await?.is_none());
    assert_eq!(store.library_delete_confirmation(&root, id).await?, None);
    let records = [group(), record(alias, Some(3))];
    let (first, retried) = tokio::try_join!(
        store.enqueue_library_delete(&delete, &root, "confirmed", &records, &targets, &paths),
        store.enqueue_library_delete(&delete, &root, "confirmed", &records, &targets, &paths),
    )?;
    assert!(first && retried);
    assert!(
        store
            .enqueue_library_delete(&delete, &root, "confirmed", &[], &[], &[])
            .await?
    );
    assert!(
        !store
            .enqueue_library_delete(&delete, &root, "different", &[], &[], &[])
            .await?
    );
    assert!(
        !store
            .enqueue_library_delete(&delete, "other-root", "confirmed", &[], &[], &[])
            .await?
    );
    assert_eq!(
        store.library_delete_confirmation("other-root", id).await?,
        None
    );
    let queued = store.snapshot(id).await?.unwrap();
    assert_eq!(queued.kind, JobKind::LibraryDelete);
    assert_eq!(queued.status, JobStatus::Queued);
    assert_eq!(queued.selected_count, Some(1));
    assert!(queued.cleanup_scan.is_none());
    let operation = store.cleanup_operation(id, id).await?.unwrap();
    assert_eq!(
        (operation.status, operation.total, operation.processed),
        (JobStatus::Running, 3, 0)
    );
    assert_eq!(store.cleanup_operations(id, 0, 10).await?.total, 0);
    assert!(store.next_cleanup_target(id, None, false).await?.is_none());
    let page = store.cleanup_operation_items(id, id, 0, 10).await?;
    assert_eq!(
        page.items
            .iter()
            .map(|item| item.path.as_str())
            .collect::<Vec<_>>(),
        [alias, track, album]
    );

    drop(store);
    let store = Store::connect(&url).await?;
    assert_eq!(
        store
            .library_delete_confirmation(&root, id)
            .await?
            .as_deref(),
        Some("confirmed")
    );
    let entries: Vec<_> = store
        .admission_queue()
        .await?
        .into_iter()
        .filter(|entry| entry.root_key == root)
        .collect();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.job.id.as_str())
            .collect::<Vec<_>>(),
        [existing.id.as_str(), id]
    );
    let deletion = &entries[1];
    assert!(deletion.cleanup_operation.is_none());
    assert_eq!(deletion.paths.as_deref(), Some(paths.as_slice()));
    assert!(deletion.scope().conflict(&entries[0].scope()).is_some());
    assert!(
        deletion
            .scope()
            .conflict(&Scope::deletion(&[alias.into()]))
            .is_some()
    );
    assert!(
        deletion
            .scope()
            .conflict(&Scope::deletion(&["Links/Track.lrc".into()]))
            .is_none()
    );

    assert!(
        store
            .cancel_confirmed(id, &Default::default())
            .await?
            .is_some()
    );
    assert_eq!(
        store.snapshot(id).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(
        store.cleanup_operation(id, id).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert!(store.prune_job_history(i64::MAX, 500).await? > 0);
    assert!(store.get(id).await?.is_none());
    assert_eq!(store.library_delete_confirmation(&root, id).await?, None);
    Ok(())
}

#[tokio::test]
async fn library_delete_recovery_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    let delete = deletion_job();
    let missing = deletion_job();
    let unreadable = deletion_job();
    let id = delete.id.as_str();
    let paths = ["Album/C.flac", "Album/B.flac", "Album/A.flac"].map(str::to_owned);
    let records = [directory_group(
        "Album",
        CleanupStatus::Pending,
        paths.iter().map(|path| entry(path, Some(3))).collect(),
    )];
    let targets = paths.each_ref().map(|path| selection("Album", Some(path)));
    assert!(
        store
            .enqueue_library_delete(&delete, &root, "confirmed", &records, &targets, &paths)
            .await?
    );
    let bad_path = "Other/A.flac";
    for (deletion, path) in [(&missing, "Missing/A.flac"), (&unreadable, bad_path)] {
        assert!(
            store
                .enqueue_library_delete(
                    deletion,
                    &root,
                    "confirmed",
                    &[record(path, Some(3))],
                    &[selection(path, None)],
                    &[path.into()],
                )
                .await?
        );
    }
    let queue = store.admission_queue().await?;
    let position = queue
        .iter()
        .find(|entry| entry.job.id == *id)
        .unwrap()
        .position;
    for deletion in [&delete, &missing, &unreadable] {
        let entry = queue
            .iter()
            .find(|entry| entry.job.id == deletion.id)
            .unwrap();
        assert!(store.claim_dispatch(&deletion.id, entry.position).await?);
    }
    store.start_job_attempt(id).await?;
    let result = outcome(
        id,
        CleanupTrigger::Manual,
        CleanupOutcome::Cleaned,
        None,
        Some(3),
    );
    store
        .record_cleanup_result(id, id, 1, &result, false)
        .await?;
    let proof = r#"{"planned":1,"effects":[],"applied":0}"#;
    store.checkpoint_cleanup_target(id, 2, proof).await?;
    store
        .checkpoint_cleanup_target(&unreadable.id, 1, "unreadable")
        .await?;
    with_pool!(&store.pool, pool, {
        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM cleanup_operations WHERE id = $1")
            .bind(&missing.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    });

    drop(store);
    let store = Store::connect(&url).await?;
    store.recover_queue(&root, 5).await?;
    let queue = store.admission_queue().await?;
    let recovered = queue.iter().find(|entry| entry.job.id == *id).unwrap();
    assert_eq!(
        (recovered.job.status, recovered.position),
        (JobStatus::Queued, position)
    );
    assert_eq!(store.recovery_capability(id).await?, JobRecovery::Resume);
    assert_eq!(store.cleanup_operation(id, id).await?.unwrap().processed, 1);
    assert_eq!(
        store.cleanup_dependency_receipts(id, &paths).await?,
        [(paths[0].clone(), "member-proof".into(), false)]
    );
    for blocked in [&missing, &unreadable] {
        assert_eq!(
            store.snapshot(&blocked.id).await?.unwrap().status,
            JobStatus::Interrupted
        );
        assert_eq!(
            store.recovery_capability(&blocked.id).await?,
            JobRecovery::Unavailable
        );
        assert!(!store.resume(&blocked.id, &root).await?);
    }
    assert!(queue.iter().all(|entry| entry.job.id != missing.id));
    let fence = queue
        .iter()
        .find(|entry| entry.job.id == unreadable.id)
        .unwrap();
    assert_eq!(fence.job.status, JobStatus::Interrupted);
    assert!(fence.scope().conflict(&recovered.scope()).is_none());
    assert!(
        fence
            .scope()
            .conflict(&Scope::deletion(&[bad_path.into()]))
            .is_some()
    );
    assert!(!store.claim_dispatch(&unreadable.id, fence.position).await?);

    assert!(
        store
            .cancel_confirmed(id, &Default::default())
            .await?
            .is_some()
    );
    store.recover_queue(&root, 10).await?;
    assert_eq!(
        store.snapshot(id).await?.unwrap().status,
        JobStatus::Running
    );
    assert!(store.cancel_requested(id).await?);
    let replay = store.next_cleanup_target(id, None, true).await?.unwrap();
    assert_eq!(replay.ordinal, 2);
    assert_eq!(replay.checkpoint.as_deref(), Some(proof));
    assert!(
        store
            .next_cleanup_target(id, Some(2), false)
            .await?
            .is_none()
    );
    store
        .record_cleanup_result(id, id, replay.ordinal, &result, false)
        .await?;
    store
        .finish_cleanup_operation(id, JobStatus::Cancelled, None)
        .await?;
    store.set_status(id, JobStatus::Cancelled, None).await?;
    assert!(store.resume(id, &root).await?);
    let queue = store.admission_queue().await?;
    let resumed = queue.iter().find(|entry| entry.job.id == *id).unwrap();
    assert!(resumed.position > position);
    assert_eq!(resumed.paths.as_deref(), Some(paths.as_slice()));
    assert_eq!(store.cleanup_operation(id, id).await?.unwrap().processed, 2);
    assert!(store.claim_dispatch(id, resumed.position).await?);
    let last = store.next_cleanup_target(id, None, false).await?.unwrap();
    assert_eq!(last.ordinal, 3);
    store
        .record_cleanup_result(id, id, last.ordinal, &result, false)
        .await?;
    store
        .finish_cleanup_operation(id, JobStatus::Completed, None)
        .await?;
    store.set_status(id, JobStatus::Completed, None).await?;
    assert_eq!(
        store
            .job_attempts(id)
            .await?
            .iter()
            .map(|attempt| attempt.reason.as_str())
            .collect::<Vec<_>>(),
        ["initial", "service_restarted", "user_continued"]
    );
    // The business result can be durable before the scheduler acknowledges
    // the claim. Reopen through the same receipt compaction as the dispatcher.
    store
        .recover_queue(&root, jiff::Timestamp::now().as_millisecond())
        .await?;
    store.prune_job_history(i64::MAX, 500).await?;
    assert!(store.get(id).await?.is_none());
    assert!(store.get(&unreadable.id).await?.is_some());
    assert_eq!(
        store.pending_cleanup_checkpoints(&root, None).await?,
        [(unreadable.id, "unreadable".into())]
    );
    Ok(())
}

const JOB: &str = "cleanup-storage-primary";
const OTHER: &str = "cleanup-storage-other";
const ROOT: &str = "cleanup-storage-root";
const ORDINARY: &str = "cleanup-storage-ordinary-scan";

fn job(id: &str, kind: JobKind) -> Job {
    Job {
        id: id.into(),
        kind,
        directory: "Inbox".into(),
        tagging: Default::default(),
        duplicates: None,
        archive_music: None,
        cleanup_scan: None,
        origin: None,
        trigger: JobTrigger::Manual,
        can_resume: false,
        stages: Vec::new(),
        recovery: None,
        selected_count: None,
        revision: 0,
        selection: None,
        created_at: 1,
        run_status: JobStatus::Running.into(),
        status: JobStatus::Running,
        reason: None,
        failure: None,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
    }
}

fn entry(path: &str, bytes: Option<i64>) -> CleanupEntry {
    CleanupEntry {
        id: entry_id(path),
        path: path.into(),
        kind: CleanupEntryKind::File,
        selectable: true,
        bytes,
        modified_at: Some(123),
        preview: Some(CleanupPreviewKind::Lyrics),
        link: None,
        result: None,
    }
}

fn record(path: &str, bytes: Option<i64>) -> CleanupRecord {
    CleanupRecord {
        candidate: CleanupCandidate {
            entry: entry(path, bytes),
            categories: vec![
                CleanupCategory::OrphanLyrics,
                CleanupCategory::EmptySidecarLyrics,
            ],
            status: CleanupStatus::Pending,
            findings: Vec::new(),
            member_count: 0,
        },
        stamp: Some("candidate-stamp".into()),
        members: Vec::new(),
    }
}

async fn revision(store: &Store, job_id: &str) -> Result<i64> {
    Ok(store.snapshot(job_id).await?.unwrap().revision)
}

#[tokio::test]
async fn cleanup_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    store
        .create_scoped(&job(JOB, JobKind::CleanupScan), ROOT)
        .await?;
    store
        .create_scoped(&job(OTHER, JobKind::CleanupScan), ROOT)
        .await?;
    store
        .create_scoped(&job(ORDINARY, JobKind::Scan), ROOT)
        .await?;

    let start = revision(&store, JOB).await?;
    store.clear_cleanup_records(JOB).await?;
    store.save_cleanup_records(JOB, &[]).await?;
    assert_eq!(revision(&store, JOB).await?, start);

    let bulk: Vec<_> = (0..505)
        .map(|index| record(&format!("Älbum/Take%_!{index:03}.lrc"), Some(3)))
        .collect();
    assert!(
        store
            .save_cleanup_records(ORDINARY, &bulk[..1])
            .await
            .is_err()
    );
    store.save_cleanup_records(JOB, &bulk).await?;
    store.save_cleanup_records(JOB, &bulk[..1]).await?;
    assert_eq!(revision(&store, JOB).await?, start + 2);

    let mut group = record("Group", Some(11));
    group.candidate.entry.kind = CleanupEntryKind::Directory;
    group.candidate.entry.preview = None;
    group.candidate.status = CleanupStatus::NeedsConfirmation;
    group.candidate.categories = vec![CleanupCategory::OrphanAlbumAttachments];
    group.members = vec![
        CleanupMember {
            entry: entry("Group/Z.lrc", Some(7)),
            stamp: None,
        },
        CleanupMember {
            entry: entry("Group/A.lrc", Some(4)),
            stamp: Some("member-a".into()),
        },
    ];
    let group_id = group.candidate.entry.id.clone();
    let member_a = group.members[1].entry.id.clone();
    let member_z = group.members[0].entry.id.clone();
    let mut issue = record("Unreadable", Some(100));
    issue.candidate.status = CleanupStatus::ScanIssue;
    issue.candidate.categories.clear();
    issue.candidate.findings.push(CleanupFinding {
        kind: CleanupFindingKind::ReadError,
        path: "Unreadable".into(),
        detail: None,
    });
    let deep_path = format!("{}/Other.lrc", "nested/".repeat(500).trim_end_matches('/'));
    let decoy = record("Älbum/Takeabc!000.lrc", None);
    store
        .save_cleanup_records(JOB, &[group, issue, record(&deep_path, Some(5)), decoy])
        .await?;
    store
        .save_cleanup_records(OTHER, &[record("Group", Some(100))])
        .await?;
    drop(store);

    let store = Store::connect(&url).await?;
    let filter = CleanupFilter {
        category: Some(CleanupCategory::EmptySidecarLyrics),
        search: Some("ÄLBUM/tAKE%_!".into()),
        ..Default::default()
    };
    let page = store.cleanup_candidates(JOB, &filter, 504, 1).await?;
    assert_eq!(page.items, [bulk[504].candidate.clone()]);
    assert_eq!(page.total, 505);
    assert_eq!(page.summary.pending, 507);
    assert_eq!(page.summary.needs_confirmation, 1);
    assert_eq!(page.summary.scan_issues, 1);
    assert_eq!(page.summary.bytes, 505 * 3 + 11 + 5);
    assert_eq!(page.summary.unknown_bytes, 1);
    let empty_page = store.cleanup_candidates(JOB, &filter, 505, 1).await?;
    assert!(empty_page.items.is_empty());
    assert_eq!(empty_page.total, 505);
    assert_eq!(
        store.cleanup_selection(JOB, &filter).await?,
        bulk.iter()
            .map(|row| row.candidate.entry.id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        store
            .cleanup_selection(JOB, &CleanupFilter::default())
            .await?
            .len(),
        507
    );
    let needs_confirmation = CleanupFilter {
        status: Some(CleanupStatus::NeedsConfirmation),
        ..Default::default()
    };
    assert_eq!(
        store.cleanup_selection(JOB, &needs_confirmation).await?,
        std::slice::from_ref(&group_id)
    );
    let group_page = store
        .cleanup_candidates(JOB, &needs_confirmation, 0, 1)
        .await?;
    assert_eq!(group_page.items[0].member_count, 2);
    let scan_issue = CleanupFilter {
        status: Some(CleanupStatus::ScanIssue),
        ..Default::default()
    };
    assert!(store.cleanup_selection(JOB, &scan_issue).await?.is_empty());
    assert_eq!(
        store
            .cleanup_candidates(JOB, &scan_issue, 0, 1)
            .await?
            .items[0]
            .findings
            .len(),
        1
    );

    let members = store
        .cleanup_members(JOB, &group_id, 0, 1, &CleanupFilter::default())
        .await?;
    assert_eq!(members.total, 2);
    assert_eq!(members.items[0].id, member_a);
    assert_eq!(
        store
            .cleanup_members(JOB, &group_id, 1, 1, &CleanupFilter::default())
            .await?
            .items[0]
            .id,
        member_z
    );
    let candidate = store.cleanup_entry(JOB, &group_id, None).await?.unwrap();
    assert_eq!(candidate.entry.kind, CleanupEntryKind::Directory);
    assert_eq!(candidate.stamp.as_deref(), Some("candidate-stamp"));
    let member = store
        .cleanup_entry(JOB, &group_id, Some(&member_a))
        .await?
        .unwrap();
    assert_eq!(member.stamp.as_deref(), Some("member-a"));
    assert!(
        store
            .cleanup_entry(JOB, &bulk[0].candidate.entry.id, Some(&member_a))
            .await?
            .is_none()
    );
    assert!(
        store
            .cleanup_entry(OTHER, &group_id, Some(&member_a))
            .await?
            .is_none()
    );

    let mut replacement = CleanupRecord {
        candidate: group_page.items[0].clone(),
        stamp: None,
        members: vec![member.clone(), member],
    };
    let before = revision(&store, JOB).await?;
    assert!(
        store
            .save_cleanup_records(JOB, &[record("New.lrc", Some(1)), replacement])
            .await
            .is_err()
    );
    assert_eq!(revision(&store, JOB).await?, before);
    assert!(
        store
            .cleanup_entry(JOB, &entry_id("New.lrc"), None)
            .await?
            .is_none()
    );
    assert_eq!(
        store
            .cleanup_members(JOB, &group_id, 0, 3, &CleanupFilter::default())
            .await?
            .total,
        2
    );
    assert_eq!(
        store
            .cleanup_entry(JOB, &group_id, None)
            .await?
            .unwrap()
            .stamp,
        candidate.stamp
    );

    replacement = CleanupRecord {
        candidate: group_page.items[0].clone(),
        stamp: None,
        members: Vec::new(),
    };
    replacement.candidate.entry.selectable = false;
    store.save_cleanup_records(JOB, &[replacement]).await?;
    assert_eq!(
        store
            .cleanup_members(JOB, &group_id, 0, 3, &CleanupFilter::default())
            .await?
            .total,
        0
    );
    assert!(
        store
            .cleanup_selection(JOB, &needs_confirmation)
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .cleanup_candidates(JOB, &needs_confirmation, 0, 1)
            .await?
            .items[0]
            .member_count,
        0
    );

    let before_clear = revision(&store, OTHER).await?;
    store.clear_cleanup_records(OTHER).await?;
    assert_eq!(
        store
            .cleanup_candidates(OTHER, &filter, 0, 1)
            .await?
            .summary
            .pending,
        0
    );
    let cleared = revision(&store, OTHER).await?;
    assert_eq!(cleared, before_clear + 1);
    store.clear_cleanup_records(OTHER).await?;
    assert_eq!(revision(&store, OTHER).await?, cleared);

    // Attach a member again so pruning must cascade through both tables.
    let mut final_group = record("Group", Some(4));
    final_group.members = vec![CleanupMember {
        entry: entry("Group/A.lrc", Some(4)),
        stamp: None,
    }];
    store.save_cleanup_records(JOB, &[final_group]).await?;
    assert!(
        store
            .cancel_confirmed(JOB, &Default::default())
            .await?
            .is_some()
    );
    let cancelled_attempt = revision(&store, JOB).await?;
    store.clear_cleanup_records(JOB).await?;
    assert_eq!(revision(&store, JOB).await?, cancelled_attempt);
    assert_eq!(
        store
            .cleanup_members(JOB, &group_id, 0, 1, &CleanupFilter::default())
            .await?
            .total,
        1
    );
    store.recover_queue(ROOT, 10).await?;
    assert_eq!(
        store.snapshot(JOB).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(store.recovery_capability(JOB).await?, JobRecovery::Restart);
    store.clear_cleanup_records(JOB).await?;
    assert_eq!(
        store
            .cleanup_members(JOB, &group_id, 0, 1, &CleanupFilter::default())
            .await?
            .total,
        1
    );

    assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
    assert!(store.snapshot(JOB).await?.is_none());
    assert!(store.cleanup_entry(JOB, &group_id, None).await?.is_none());
    assert_eq!(
        store
            .cleanup_members(JOB, &group_id, 0, 1, &CleanupFilter::default())
            .await?
            .total,
        0
    );
    assert_eq!(
        store
            .cleanup_candidates(JOB, &CleanupFilter::default(), 0, 1)
            .await?
            .total,
        0
    );
    Ok(())
}

fn cleanup_job(auto_clean: Vec<CleanupCategory>) -> Job {
    let mut job = job(&uuid::Uuid::new_v4().to_string(), JobKind::CleanupScan);
    job.cleanup_scan = Some(CleanupOptions {
        auto_clean,
        ..Default::default()
    });
    job
}

fn selection(candidate: &str, member: Option<&str>) -> CleanupTarget {
    CleanupTarget {
        candidate_id: entry_id(candidate),
        member_id: member.map(entry_id),
    }
}

fn request(items: Vec<CleanupTarget>) -> CleanupRequest {
    CleanupRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        items,
    }
}

fn outcome(
    operation: &str,
    trigger: CleanupTrigger,
    outcome: CleanupOutcome,
    reason: Option<CleanupReason>,
    freed_bytes: Option<i64>,
) -> CleanupResult {
    CleanupResult {
        operation_id: operation.into(),
        trigger,
        outcome,
        reason,
        freed_bytes,
        detail: None,
        at: 1,
    }
}

#[tokio::test]
async fn cleanup_manual_operations_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    let job = cleanup_job(Vec::new());
    let id = job.id.as_str();
    store.create_scoped(&job, &root).await?;
    let album = "Inbox/Album";
    let disc = "Inbox/Album/Disc";
    let cover = "Inbox/Album/Disc/cover.jpg";
    let sibling = "Inbox/Album/Discography.jpg";
    let mut group = record(album, Some(10));
    group.candidate.entry.kind = CleanupEntryKind::Directory;
    group.candidate.categories = vec![CleanupCategory::OrphanAlbumAttachments];
    group.candidate.status = CleanupStatus::NeedsConfirmation;
    let mut directory = entry(disc, Some(6));
    directory.kind = CleanupEntryKind::Directory;
    group.members = [directory, entry(cover, Some(6)), entry(sibling, Some(4))]
        .into_iter()
        .map(|entry| CleanupMember {
            entry,
            stamp: Some("scan-proof".into()),
        })
        .collect();
    let case = "Inbox/Case.lrc";
    let other_case = "Inbox/case.lrc";
    store
        .save_cleanup_records(
            id,
            &[group, record(case, Some(5)), record(other_case, Some(6))],
        )
        .await?;
    let select = request(vec![
        selection(album, Some(cover)),
        selection(album, Some(disc)),
        selection(case, None),
    ]);
    assert!(store.enqueue_cleanup(id, &root, &select).await?.is_none());
    store.set_status(id, JobStatus::Completed, None).await?;
    assert!(
        store
            .enqueue_cleanup(id, "foreign-root", &select)
            .await?
            .is_none()
    );
    assert!(
        store
            .enqueue_cleanup(
                id,
                &root,
                &request(vec![selection(album, Some(other_case))])
            )
            .await?
            .is_none()
    );
    assert!(
        store
            .enqueue_cleanup(id, &root, &request(Vec::new()))
            .await?
            .is_none()
    );

    let earlier = cleanup_job(Vec::new());
    store.create_scoped(&earlier, &root).await?;
    let alias = crate::infrastructure::storage::ManagedLink {
        link_path: "Aliases/Case.lrc".into(),
        target_path: case.into(),
        receipt: "proof".into(),
    };
    assert!(store.save_managed_link(&root, &alias, None).await?);
    let (left, right) = tokio::join!(
        store.enqueue_cleanup(id, &root, &select),
        store.enqueue_cleanup(id, &root, &select)
    );
    let first = left?.unwrap();
    assert_eq!(right?.unwrap().id, first.id);
    assert_eq!(first.total, 2);
    let op = first.id.as_str();
    let mut reversed = CleanupRequest {
        request_id: select.request_id.clone(),
        items: select.items.clone(),
    };
    reversed.items.reverse();
    assert_eq!(
        store
            .enqueue_cleanup(id, &root, &reversed)
            .await?
            .unwrap()
            .id,
        op
    );
    reversed.items.pop();
    assert!(store.enqueue_cleanup(id, &root, &reversed).await?.is_none());
    assert!(
        store
            .enqueue_cleanup(id, &root, &request(vec![selection(case, None)]))
            .await?
            .is_none()
    );

    let later = cleanup_job(Vec::new());
    store.create_scoped(&later, &root).await?;
    let queue: Vec<_> = store
        .admission_queue()
        .await?
        .into_iter()
        .filter(|entry| entry.root_key == root)
        .collect();
    assert_eq!(
        queue
            .iter()
            .map(|entry| entry.job.id.as_str())
            .collect::<Vec<_>>(),
        [earlier.id.as_str(), id, later.id.as_str()]
    );
    let node = &queue[1];
    assert_eq!(node.cleanup_operation.as_deref(), Some(op));
    assert_eq!(node.deletion, None);
    assert_eq!(node.job.status, JobStatus::Queued);
    assert_eq!(node.paths, None);
    assert_eq!(node.extra_paths, ["Aliases/Case.lrc"]);
    store.prune_job_history(i64::MAX, 50).await?;
    assert!(store.snapshot(id).await?.is_some());

    assert_eq!(
        claim_cleanup_fixture(&store, &root, op).await?.as_deref(),
        Some(id)
    );
    let work = store.next_cleanup_target(op, None, false).await?.unwrap();
    assert_eq!(work.entry.entry.path, disc);
    assert_eq!(
        work.members
            .iter()
            .map(|member| member.entry.path.as_str())
            .collect::<Vec<_>>(),
        [cover, disc, sibling]
    );
    let cleaned = outcome(
        op,
        CleanupTrigger::Manual,
        CleanupOutcome::Cleaned,
        None,
        Some(6),
    );
    store
        .checkpoint_cleanup_target(op, work.ordinal, "directory-receipt")
        .await?;
    store
        .record_cleanup_result(id, op, work.ordinal, &cleaned, false)
        .await?;
    store
        .record_cleanup_result(id, op, work.ordinal, &cleaned, false)
        .await?;
    let work = store
        .next_cleanup_target(op, Some(work.ordinal), false)
        .await?
        .unwrap();
    assert_eq!(work.entry.entry.path, case);
    let changed = outcome(
        op,
        CleanupTrigger::Manual,
        CleanupOutcome::Invalidated,
        Some(CleanupReason::Changed),
        None,
    );
    store
        .record_cleanup_result(id, op, work.ordinal, &changed, false)
        .await?;
    store
        .finish_cleanup_operation(op, JobStatus::Completed, None)
        .await?;

    let page = store
        .cleanup_candidates(
            id,
            &CleanupFilter {
                reason: Some(CleanupReason::Changed),
                ..Default::default()
            },
            0,
            10,
        )
        .await?;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].status, CleanupStatus::Invalidated);
    assert!(!page.items[0].entry.selectable);
    assert_eq!(page.summary.cleaned_manually, 1);
    assert_eq!(page.summary.freed_bytes, 6);
    assert_eq!(
        store.cleanup_operations(id, 0, 1).await?.items[0].processed,
        2
    );
    let item = store.cleanup_operation_items(id, op, 1, 1).await?;
    assert_eq!(item.total, 2);
    assert_eq!(item.items[0].path, case);
    assert_eq!(item.items[0].result.as_ref(), Some(&changed));
    let members = store
        .cleanup_members(id, &entry_id(album), 0, 10, &CleanupFilter::default())
        .await?;
    assert!(
        members
            .items
            .iter()
            .find(|entry| entry.path == sibling)
            .unwrap()
            .selectable
    );
    assert!(
        !members
            .items
            .iter()
            .find(|entry| entry.path == cover)
            .unwrap()
            .selectable
    );
    assert!(
        store
            .enqueue_cleanup(id, &root, &request(vec![selection(album, Some(cover))]))
            .await?
            .is_none()
    );
    assert!(
        store
            .enqueue_cleanup(id, &root, &request(vec![selection(case, None)]))
            .await?
            .is_none()
    );

    let queued = store
        .enqueue_cleanup(id, &root, &request(vec![selection(other_case, None)]))
        .await?
        .unwrap();
    assert!(store.request_cleanup_cancel(&queued.id).await?);
    assert!(
        claim_cleanup_fixture(&store, &root, &queued.id)
            .await?
            .is_none()
    );
    assert_eq!(
        store.cleanup_operations(id, 0, 1).await?.items[0].status,
        JobStatus::Cancelled
    );
    let running = store
        .enqueue_cleanup(id, &root, &request(vec![selection(other_case, None)]))
        .await?
        .unwrap();
    assert_eq!(
        claim_cleanup_fixture(&store, &root, &running.id)
            .await?
            .as_deref(),
        Some(id)
    );
    let work = store
        .next_cleanup_target(&running.id, None, false)
        .await?
        .unwrap();
    store
        .checkpoint_cleanup_target(&running.id, work.ordinal, "repair-before-cancel")
        .await?;
    assert!(store.request_cleanup_cancel(&running.id).await?);
    store.recover_queue(&root, 10).await?;
    assert_eq!(
        claim_cleanup_fixture(&store, &root, &running.id)
            .await?
            .as_deref(),
        Some(id)
    );
    assert!(
        store
            .cleanup_operation(id, &running.id)
            .await?
            .unwrap()
            .cancel_requested
    );
    let work = store
        .next_cleanup_target(&running.id, None, true)
        .await?
        .unwrap();
    let deferred = outcome(
        &running.id,
        CleanupTrigger::Manual,
        CleanupOutcome::Deferred,
        Some(CleanupReason::Interrupted),
        None,
    );
    store
        .record_cleanup_result(id, &running.id, work.ordinal, &deferred, false)
        .await?;
    store
        .finish_cleanup_operation(&running.id, JobStatus::Cancelled, None)
        .await?;
    assert!(
        store
            .pending_cleanup_checkpoints(&root, None)
            .await?
            .is_empty()
    );
    let pending = store
        .cleanup_entry(id, &entry_id(other_case), None)
        .await?
        .unwrap()
        .entry;
    assert!(pending.selectable);
    assert_eq!(pending.result, Some(deferred));
    // This fixture stopped after the business receipts committed, before the
    // executor submitted the reports. Startup settles both durable claims.
    store.recover_queue(&root, 11).await?;
    store.prune_job_history(i64::MAX, 50).await?;
    assert!(store.cleanup_operation(id, op).await?.is_none());
    assert_eq!(store.cleanup_operation_items(id, op, 0, 1).await?.total, 0);
    Ok(())
}

#[tokio::test]
async fn cleanup_recovery_and_interrupted_proof_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    let automatic = CleanupCategory::OrphanLyrics;
    let jobs = std::array::from_fn::<_, 5, _>(|_| cleanup_job(vec![automatic]));
    let [open, idle, finished, unsealed, unreadable] = &jobs;
    let base = "Inbox/B.lrc";
    let deep = "Inbox/Nested/A.lrc";
    for job in &jobs {
        store.create_scoped(job, &root).await?;
        store
            .save_cleanup_records(&job.id, &[record(base, Some(7)), record(deep, Some(5))])
            .await?;
    }
    for job in [open, idle, finished, unreadable] {
        assert!(store.begin_cleanup_automatic(&job.id, &[automatic]).await?);
        store.clear_cleanup_records(&job.id).await?;
        assert!(
            store
                .save_cleanup_records(&job.id, &[record("Inbox/New.lrc", None)])
                .await
                .is_err()
        );
        assert_eq!(
            store
                .cleanup_operation(&job.id, &job.id)
                .await?
                .unwrap()
                .total,
            2
        );
        assert_eq!(store.cleanup_operations(&job.id, 0, 10).await?.total, 0);
    }
    let open_work = store
        .next_cleanup_target(&open.id, None, false)
        .await?
        .unwrap();
    assert_eq!(open_work.entry.entry.path, deep);
    let proof = serde_json::json!({
        "planned": 1,
        "effects": [{
            "path": deep,
            "old": { "device": 1, "inode": 2, "mode": 0o100644, "uid": 1000, "gid": 1000, "birth": [1, 0] },
            "freed": 3,
            "replacement": null,
        }],
        "active": null,
        "active_alias": null,
        "unapplied_alias": null,
        "retarget": null,
        "applied": 0,
    }).to_string();
    store
        .checkpoint_cleanup_target(&open.id, open_work.ordinal, &proof)
        .await?;
    assert_eq!(
        store.recovery_capability(&open.id).await?,
        JobRecovery::Resume
    );
    let unreadable_work = store
        .next_cleanup_target(&unreadable.id, None, false)
        .await?
        .unwrap();
    let unreadable_proof = "unreadable-delete-proof";
    store
        .checkpoint_cleanup_target(&unreadable.id, unreadable_work.ordinal, unreadable_proof)
        .await?;
    let cancel = crate::domain::jobs::CancelJob::default();
    assert!(store.cancel_confirmed(&open.id, &cancel).await?.is_some());
    assert!(store.cancel_confirmed(&idle.id, &cancel).await?.is_some());
    assert!(
        store
            .checkpoint_cleanup_target(&open.id, open_work.ordinal + 1, "new-after-cancel")
            .await
            .is_err()
    );
    store
        .finish_cleanup_operation(&finished.id, JobStatus::Interrupted, None)
        .await?;

    drop(store);
    let store = Store::connect(&url).await?;
    store.recover_queue(&root, 5).await?;
    assert_eq!(
        store.snapshot(&open.id).await?.unwrap().status,
        JobStatus::Running
    );
    assert!(store.cancel_requested(&open.id).await?);
    assert_eq!(
        store.snapshot(&idle.id).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(
        store
            .cleanup_operation(&idle.id, &idle.id)
            .await?
            .unwrap()
            .status,
        JobStatus::Cancelled
    );
    assert_eq!(
        store.snapshot(&unsealed.id).await?.unwrap().status,
        JobStatus::Queued
    );
    assert!(
        store
            .cleanup_operation(&unsealed.id, &unsealed.id)
            .await?
            .is_none()
    );
    assert_eq!(
        store.recovery_capability(&idle.id).await?,
        JobRecovery::Resume
    );
    assert!(store.resume(&idle.id, &root).await?);
    let resumed = store.cleanup_operation(&idle.id, &idle.id).await?.unwrap();
    assert_eq!((resumed.status, resumed.total), (JobStatus::Running, 2));
    for job in [finished, unreadable] {
        let interrupted = store.snapshot(&job.id).await?.unwrap();
        assert_eq!(interrupted.status, JobStatus::Interrupted);
        assert_eq!(
            store.recovery_capability(&job.id).await?,
            JobRecovery::Unavailable
        );
        assert!(!store.resume(&job.id, &root).await?);
    }
    let unsafe_operation = store
        .cleanup_operation(&unreadable.id, &unreadable.id)
        .await?
        .unwrap();
    assert_eq!(unsafe_operation.status, JobStatus::Interrupted);
    assert!(unsafe_operation.error.unwrap().contains(deep));
    assert_eq!(
        store
            .cleanup_operation(&finished.id, &finished.id)
            .await?
            .unwrap()
            .status,
        JobStatus::Interrupted
    );
    let queue = store.admission_queue().await?;
    let known = queue.iter().find(|entry| entry.job.id == open.id).unwrap();
    assert!(known.cleanup_operation.is_none());
    assert!(store.claim_dispatch(&open.id, known.position).await?);
    assert!(
        store
            .finish_cleanup_operation(&open.id, JobStatus::Interrupted, None)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .next_cleanup_target(&open.id, None, true)
            .await?
            .unwrap()
            .checkpoint
            .as_deref(),
        Some(proof.as_str())
    );

    let mut failed = outcome(
        &open.id,
        CleanupTrigger::Automatic,
        CleanupOutcome::Failed,
        Some(CleanupReason::Interrupted),
        Some(3),
    );
    failed.detail = Some("unexpected replacement".into());
    store
        .record_cleanup_result(&open.id, &open.id, open_work.ordinal, &failed, true)
        .await?;
    failed.detail = Some("retry must not overwrite".into());
    store
        .record_cleanup_result(&open.id, &open.id, open_work.ordinal, &failed, true)
        .await?;
    assert!(
        store
            .next_cleanup_target(&open.id, None, false)
            .await?
            .is_none()
    );
    assert!(
        store
            .finish_cleanup_operation(&open.id, JobStatus::Failed, None)
            .await
            .is_err()
    );
    store
        .finish_cleanup_operation(&open.id, JobStatus::Interrupted, None)
        .await?;
    let saved = store.cleanup_operation(&open.id, &open.id).await?.unwrap();
    assert_eq!(saved.error.as_deref(), Some("unexpected replacement"));
    assert_eq!(saved.status, JobStatus::Interrupted);
    assert_eq!((saved.failed, saved.freed_bytes), (1, 3));
    let mut pending = store.pending_cleanup_checkpoints(&root, None).await?;
    pending.sort_unstable();
    let mut expected = [
        (open.id.clone(), proof),
        (unreadable.id.clone(), unreadable_proof.into()),
    ];
    expected.sort_unstable();
    assert_eq!(pending, expected);
    store
        .set_status(&open.id, JobStatus::Cancelled, None)
        .await?;
    assert!(
        store
            .enqueue_cleanup(&open.id, &root, &request(vec![selection(base, None)]))
            .await?
            .is_none()
    );
    store.prune_job_history(i64::MAX, 50).await?;
    assert!(store.snapshot(&open.id).await?.is_some());
    assert!(store.snapshot(&unreadable.id).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn cleanup_automatic_force_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    for force in [false, true] {
        let category = CleanupCategory::InvalidSymlink;
        let authorization = [category, CleanupCategory::OrphanAlbumAttachments];
        let mut job = cleanup_job(authorization.to_vec());
        job.cleanup_scan.as_mut().unwrap().force_invalid_symlinks = force;
        store.create_scoped(&job, &root).await?;
        let path = "Inbox/broken";
        let mut link = record(path, None);
        link.candidate.entry.kind = CleanupEntryKind::Symlink;
        link.candidate.categories = vec![category];
        link.candidate.status = CleanupStatus::NeedsConfirmation;
        link.candidate.findings.push(CleanupFinding {
            kind: CleanupFindingKind::TargetParentMissing,
            path: path.into(),
            detail: None,
        });
        let mut group = record("Inbox/Protected", Some(1));
        group.candidate.entry.kind = CleanupEntryKind::Directory;
        group.candidate.categories = vec![CleanupCategory::OrphanAlbumAttachments];
        group.candidate.status = CleanupStatus::NeedsConfirmation;
        store.save_cleanup_records(&job.id, &[link, group]).await?;
        assert!(
            store
                .begin_cleanup_automatic(&job.id, &authorization)
                .await?
        );
        let operation = store.cleanup_operation(&job.id, &job.id).await?.unwrap();
        assert_eq!(operation.total, i64::from(force));
        let work = store.next_cleanup_target(&job.id, None, false).await?;
        assert_eq!(
            work.as_ref().map(|work| work.entry.entry.path.as_str()),
            force.then_some(path)
        );
        if let Some(work) = work {
            let cleaned = outcome(
                &job.id,
                CleanupTrigger::Automatic,
                CleanupOutcome::Cleaned,
                None,
                None,
            );
            store
                .record_cleanup_result(&job.id, &job.id, work.ordinal, &cleaned, false)
                .await?;
        }
        let stamps = store
            .cleanup_dependency_receipts(&job.id, &[path.into(), "Inbox/Broken".into()])
            .await?;
        assert_eq!(
            stamps,
            if force {
                vec![(path.into(), "candidate-stamp".into(), false)]
            } else {
                Vec::new()
            }
        );
    }
    Ok(())
}

fn directory_group(path: &str, status: CleanupStatus, entries: Vec<CleanupEntry>) -> CleanupRecord {
    let mut group = record(path, None);
    group.candidate.entry.kind = CleanupEntryKind::Directory;
    group.candidate.categories = vec![CleanupCategory::OrphanAlbumAttachments];
    group.candidate.status = status;
    group.members = entries
        .into_iter()
        .map(|entry| CleanupMember {
            entry,
            stamp: Some("member-proof".into()),
        })
        .collect();
    group
}

#[tokio::test]
async fn cleanup_member_result_filter_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    let job = cleanup_job(Vec::new());
    let id = job.id.as_str();
    store.create_scoped(&job, &root).await?;

    let review = "Inbox/Review";
    let disc = "Inbox/Review/Disc";
    let cover = "Inbox/Review/Disc/cover.jpg";
    let changed = "Inbox/Review/changed.lrc";
    let untouched = "Inbox/Review/untouched.lrc";
    let ordinary = "Inbox/Ordinary";
    let busy = "Inbox/Ordinary/busy.lrc";
    let mut directory = entry(disc, None);
    directory.kind = CleanupEntryKind::Directory;
    let group = directory_group(
        review,
        CleanupStatus::NeedsConfirmation,
        vec![
            directory,
            entry(cover, Some(2)),
            entry(changed, Some(1)),
            entry(untouched, Some(1)),
        ],
    );
    let other = directory_group(ordinary, CleanupStatus::Pending, vec![entry(busy, Some(1))]);
    store.save_cleanup_records(id, &[group, other]).await?;
    store.set_status(id, JobStatus::Completed, None).await?;
    let request = request(vec![
        selection(review, Some(disc)),
        selection(review, Some(changed)),
        selection(ordinary, Some(busy)),
    ]);
    let op = store
        .enqueue_cleanup(id, &root, &request)
        .await?
        .unwrap()
        .id;
    assert_eq!(
        claim_cleanup_fixture(&store, &root, &op).await?.as_deref(),
        Some(id)
    );
    let mut after = None;
    while let Some(work) = store.next_cleanup_target(&op, after, false).await? {
        let (result, reason) = match work.entry.entry.path.as_str() {
            path if path == disc => (CleanupOutcome::Cleaned, None),
            path if path == changed => (CleanupOutcome::Invalidated, Some(CleanupReason::Changed)),
            path if path == busy => (CleanupOutcome::Deferred, Some(CleanupReason::Busy)),
            path => panic!("unexpected target {path}"),
        };
        let result = outcome(&op, CleanupTrigger::Manual, result, reason, None);
        store
            .record_cleanup_result(id, &op, work.ordinal, &result, false)
            .await?;
        after = Some(work.ordinal);
    }
    store
        .finish_cleanup_operation(&op, JobStatus::Completed, None)
        .await?;
    let review_id = entry_id(review);
    let changed_filter = CleanupFilter {
        status: Some(CleanupStatus::Invalidated),
        reason: Some(CleanupReason::Changed),
        ..Default::default()
    };
    let page = store.cleanup_candidates(id, &changed_filter, 0, 1).await?;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].entry.id, review_id);
    assert_eq!(page.items[0].status, CleanupStatus::NeedsConfirmation);
    let members = store
        .cleanup_members(id, &review_id, 0, 1, &changed_filter)
        .await?;
    assert_eq!(members.total, 1);
    assert_eq!(members.items[0].path, changed);
    assert!(
        store
            .cleanup_selection(id, &changed_filter)
            .await?
            .is_empty()
    );

    let cleaned = CleanupFilter {
        status: Some(CleanupStatus::CleanedManually),
        ..Default::default()
    };
    let page = store.cleanup_candidates(id, &cleaned, 0, 1).await?;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].entry.id, review_id);
    let members = store
        .cleanup_members(id, &review_id, 1, 1, &cleaned)
        .await?;
    assert_eq!(members.total, 2);
    assert_eq!(members.items[0].path, cover);
    assert_eq!(
        store
            .cleanup_members(id, &review_id, 0, 1, &CleanupFilter::default())
            .await?
            .total,
        4
    );

    // Neither the parent status nor another child's outcome can be paired with this child's reason.
    for status in [
        CleanupStatus::CleanedManually,
        CleanupStatus::NeedsConfirmation,
    ] {
        let mixed = CleanupFilter {
            status: Some(status),
            reason: Some(CleanupReason::Changed),
            ..Default::default()
        };
        assert_eq!(store.cleanup_candidates(id, &mixed, 0, 1).await?.total, 0);
        assert_eq!(
            store
                .cleanup_members(id, &review_id, 0, 1, &mixed)
                .await?
                .total,
            0
        );
    }
    let busy_filter = CleanupFilter {
        reason: Some(CleanupReason::Busy),
        ..Default::default()
    };
    assert_eq!(
        store
            .cleanup_candidates(id, &busy_filter, 0, 1)
            .await?
            .items[0]
            .entry
            .path,
        ordinary
    );
    assert!(store.cleanup_selection(id, &busy_filter).await?.is_empty());
    assert_eq!(
        store
            .cleanup_selection(id, &CleanupFilter::default())
            .await?,
        [entry_id(ordinary)]
    );
    let explicit = CleanupFilter {
        status: Some(CleanupStatus::NeedsConfirmation),
        ..Default::default()
    };
    assert_eq!(store.cleanup_selection(id, &explicit).await?, [review_id]);
    Ok(())
}

#[tokio::test]
async fn cleanup_disjoint_queue_storage_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", temp.path().join("jobs.db").display()));
    let store = Store::connect(&url).await?;
    let root = uuid::Uuid::new_v4().to_string();
    let job = cleanup_job(Vec::new());
    let id = job.id.as_str();
    store.create_scoped(&job, &root).await?;

    let album = "Inbox/Album";
    let disc = "Inbox/Album/Disc";
    let cover = "Inbox/Album/Disc/cover.jpg";
    let sibling = "Inbox/Album/Discography.jpg";
    let separate = "Inbox/Other.lrc";
    let mut directory = entry(disc, None);
    directory.kind = CleanupEntryKind::Directory;
    let group = directory_group(
        album,
        CleanupStatus::NeedsConfirmation,
        vec![directory, entry(cover, Some(2)), entry(sibling, Some(1))],
    );
    store
        .save_cleanup_records(id, &[group, record(separate, Some(1))])
        .await?;
    store.set_status(id, JobStatus::Completed, None).await?;

    let first_request = request(vec![selection(album, Some(disc))]);
    let first = store
        .enqueue_cleanup(id, &root, &first_request)
        .await?
        .unwrap();
    let retried = store
        .enqueue_cleanup(id, &root, &first_request)
        .await?
        .unwrap();
    assert_eq!(retried.id, first.id);
    let overlapping = [
        selection(album, Some(disc)),
        selection(album, Some(cover)),
        selection(album, None),
    ];
    for target in overlapping {
        assert!(
            store
                .enqueue_cleanup(id, &root, &request(vec![target]))
                .await?
                .is_none()
        );
    }

    let second = store
        .enqueue_cleanup(id, &root, &request(vec![selection(album, Some(sibling))]))
        .await?
        .unwrap();
    assert_eq!(
        claim_cleanup_fixture(&store, &root, &first.id)
            .await?
            .as_deref(),
        Some(id)
    );
    let work = store
        .next_cleanup_target(&first.id, None, false)
        .await?
        .unwrap();
    store
        .checkpoint_cleanup_target(&first.id, work.ordinal, "live-checkpoint")
        .await?;
    let third = store
        .enqueue_cleanup(id, &root, &request(vec![selection(separate, None)]))
        .await?
        .unwrap();
    let active: Vec<_> = store
        .admission_queue()
        .await?
        .into_iter()
        .filter(|entry| entry.job.id == id)
        .map(|entry| (entry.cleanup_operation.unwrap(), entry.job.status))
        .collect();
    assert_eq!(
        active,
        [
            (first.id.clone(), JobStatus::Running),
            (second.id.clone(), JobStatus::Queued),
            (third.id.clone(), JobStatus::Queued),
        ]
    );
    assert!(
        claim_cleanup_fixture(&store, &root, &second.id)
            .await?
            .is_none()
    );
    assert!(
        claim_cleanup_fixture(&store, &root, &third.id)
            .await?
            .is_none()
    );

    let cleaned = outcome(
        &first.id,
        CleanupTrigger::Manual,
        CleanupOutcome::Cleaned,
        None,
        Some(2),
    );
    store
        .record_cleanup_result(id, &first.id, work.ordinal, &cleaned, false)
        .await?;
    store
        .finish_cleanup_operation(&first.id, JobStatus::Completed, None)
        .await?;
    assert_eq!(
        claim_cleanup_fixture(&store, &root, &second.id)
            .await?
            .as_deref(),
        Some(id)
    );
    assert!(
        claim_cleanup_fixture(&store, &root, &third.id)
            .await?
            .is_none()
    );
    store
        .finish_cleanup_operation(&second.id, JobStatus::Cancelled, None)
        .await?;
    assert_eq!(
        claim_cleanup_fixture(&store, &root, &third.id)
            .await?
            .as_deref(),
        Some(id)
    );
    store
        .finish_cleanup_operation(&third.id, JobStatus::Cancelled, None)
        .await?;
    Ok(())
}
