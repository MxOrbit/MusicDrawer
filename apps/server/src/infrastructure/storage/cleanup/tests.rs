use super::*;
use crate::domain::{
    cleanup::{CleanupEntryKind, CleanupFinding, CleanupFindingKind, CleanupPreviewKind, entry_id},
    jobs::{Job, JobKind, JobStatus, JobTrigger},
};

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
        trigger_count: 1,
        watch_batch: None,
        can_resume: false,
        selected_count: None,
        revision: 0,
        selection: None,
        created_at: 1,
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
    store.create(&job(OTHER, JobKind::CleanupScan)).await?;
    store.create(&job(ORDINARY, JobKind::Scan)).await?;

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

    let members = store.cleanup_members(JOB, &group_id, 0, 1).await?;
    assert_eq!(members.total, 2);
    assert_eq!(members.items[0].id, member_a);
    assert_eq!(
        store.cleanup_members(JOB, &group_id, 1, 1).await?.items[0].id,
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
    assert_eq!(store.cleanup_members(JOB, &group_id, 0, 3).await?.total, 2);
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
    assert_eq!(store.cleanup_members(JOB, &group_id, 0, 3).await?.total, 0);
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
    assert!(store.request_cancel(JOB).await?);
    let cancelled_attempt = revision(&store, JOB).await?;
    store.clear_cleanup_records(JOB).await?;
    assert_eq!(revision(&store, JOB).await?, cancelled_attempt);
    assert_eq!(store.cleanup_members(JOB, &group_id, 0, 1).await?.total, 1);
    store.recover_queue(ROOT, 10).await?;
    assert_eq!(
        store.snapshot(JOB).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert!(!store.resume(JOB, ROOT).await?);
    store.clear_cleanup_records(JOB).await?;
    assert_eq!(store.cleanup_members(JOB, &group_id, 0, 1).await?.total, 1);

    assert_eq!(store.prune_job_history(11, 1).await?, 1);
    assert!(store.snapshot(JOB).await?.is_none());
    assert!(store.cleanup_entry(JOB, &group_id, None).await?.is_none());
    assert_eq!(store.cleanup_members(JOB, &group_id, 0, 1).await?.total, 0);
    assert_eq!(
        store
            .cleanup_candidates(JOB, &CleanupFilter::default(), 0, 1)
            .await?
            .total,
        0
    );
    Ok(())
}
