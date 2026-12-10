//! The PostgreSQL CI cells supply a fresh, dedicated database through the URL
//! under test. Fixture DDL also goes through that URL, including in pooler cells.
use std::{env, sync::Arc};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        duplicates::{
            DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateOptions, DuplicatePair,
            DuplicateState,
        },
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions, TagSelection},
        media::Media,
        organization::{ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions},
        refinement::Catalog,
        sources::{
            DailySchedule, JobOrigin, Source, SourceAction, SourceConfig, SourceRule,
            SourceRunMode, Trigger,
        },
        tagging::{MatchMode, TagField, TaggingOptions},
    },
    infrastructure::{
        filesystem::observe_identity,
        storage::{ManagedLink, Store},
    },
};
use sqlx::{Connection, PgConnection, SqliteConnection, postgres::PgConnectOptions};
use tokio::{sync::Barrier, task::JoinSet};

#[path = "storage_statistics/contract.rs"]
mod statistics;

enum Fixture {
    Sqlite(SqliteConnection),
    Postgres(PgConnection),
}

macro_rules! with_fixture {
    ($fixture:expr, $conn:ident, $body:block) => {
        match $fixture {
            Fixture::Sqlite($conn) => $body,
            Fixture::Postgres($conn) => $body,
        }
    };
}

impl Fixture {
    async fn execute(&mut self, script: &'static str) -> Result<()> {
        with_fixture!(self, conn, {
            sqlx::raw_sql(script).execute(conn).await?;
        });
        Ok(())
    }
}

fn job(id: &str, created_at: i64) -> Job {
    Job {
        id: id.into(),
        created_at,
        kind: JobKind::Rename,
        directory: "live/现场".into(),
        options: RenameOptions::default(),
        tagging: TaggingOptions::default(),
        selection: None,
        archive: None,
        group_albums: None,
        archive_albums: None,
        duplicates: None,
        origin: None,
        status: JobStatus::Queued,
        reason: None,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
    }
}

fn item(path: &str) -> JobItem {
    JobItem {
        path: path.into(),
        actual_path: path.into(),
        status: ItemStatus::Skipped,
        reason: Some("missing_tags".into()),
        missing: vec!["title".into(), "artist".into()],
        media: Some(Media {
            album: Some("现场'录音".into()),
            has_cover: true,
            ..Default::default()
        }),
        links: Vec::new(),
        updated_fields: Vec::new(),
    }
}

async fn competing_starters(url: &str) -> Result<Store> {
    let mut starters = JoinSet::new();
    let barrier = Arc::new(Barrier::new(8));
    for _ in 0..8 {
        let barrier = barrier.clone();
        let url = url.to_owned();
        starters.spawn(async move {
            barrier.wait().await;
            Store::connect(&url).await
        });
    }
    let first = starters.join_next().await.unwrap()??;
    while let Some(store) = starters.join_next().await {
        store??;
    }
    Ok(first)
}

async fn migration_contract(url: &str, fixture: &mut Fixture) -> Result<Store> {
    // Obstruct a late statement in the actual first-install migration chain.
    fixture
        .execute("CREATE TABLE job_move_receipts (obstruction TEXT)")
        .await?;
    let err = Store::connect(url)
        .await
        .err()
        .context("obstructed first install should fail")?;
    assert!(
        format!("{err:#}").contains("applying migration 12"),
        "{err:#}"
    );

    // These names can only be created if the schema, migration history and
    // earlier statements of the failing migration were all rolled back.
    with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(
            "CREATE TABLE musicdrawer_migrations (probe TEXT);
             CREATE TABLE jobs (probe TEXT);
             CREATE TABLE job_deferred_files (probe TEXT)",
        )
        .execute(&mut *tx)
        .await?;
        tx.rollback().await?;
    });
    fixture.execute("DROP TABLE job_move_receipts").await?;
    let store = competing_starters(url).await?;
    assert!(store.list().await?.is_empty());
    Ok(store)
}

async fn tag_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let id = "tag-paths";
    let mut by_path = job(id, 50);
    by_path.kind = JobKind::Tag;
    by_path.tagging = TaggingOptions {
        match_mode: MatchMode::Relaxed,
        overwrite: true,
        catalogs: vec![Catalog::Qqmusic, Catalog::Musicbrainz],
        fields: vec![TagField::Lyrics, TagField::Artwork],
    };
    by_path.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&by_path, "tag-root").await?;
    let mut by_missing = job("tag-missing", 49);
    by_missing.kind = JobKind::Tag;
    by_missing.selection = Some(TagSelection::MissingTags {
        job_id: "unrelated-job".into(),
    });
    store.create(&by_missing).await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(by_path.clone()));
    assert_eq!(reopened.pending_ids().await?, [by_missing.id.as_str(), id]);
    assert_eq!(
        reopened.get(&by_missing.id).await?,
        Some(by_missing.clone())
    );
    by_path.selection = None;
    by_missing.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(by_path.clone()));
    assert_eq!(reopened.snapshot("absent").await?, None);
    let recent = reopened.list().await?;
    assert_eq!(recent[..2], [by_path, by_missing]);

    assert_eq!(reopened.root_key(id).await?.as_deref(), Some("tag-root"));
    let tagged = JobItem {
        status: ItemStatus::Updated,
        reason: None,
        missing: vec!["artwork".into()],
        updated_fields: vec![TagField::Lyrics, TagField::AlbumArtist],
        ..item("early.flac")
    };
    store.put_item(id, &tagged).await?;
    assert_eq!(reopened.items(id, 0, 1, None).await?, [tagged]);
    store.save_intent(id, "é.flac", "later payload").await?;
    store
        .save_intent(id, "early.flac", "retained payload")
        .await?;
    assert_eq!(
        reopened.next_intent(id, None).await?,
        Some(("early.flac".into(), "retained payload".into()))
    );
    assert_eq!(
        reopened.next_intent(id, Some("early.flac")).await?,
        Some(("é.flac".into(), "later payload".into()))
    );
    assert_eq!(reopened.next_intent(id, Some("é.flac")).await?, None);

    fixture
        .execute("DELETE FROM jobs WHERE kind = 'tag'")
        .await?;
    assert_eq!(reopened.next_intent(id, None).await?, None);
    assert!(reopened.items(id, 0, 1, None).await?.is_empty());
    assert!(
        reopened
            .save_intent(id, "orphan.flac", "orphan")
            .await
            .is_err()
    );
    Ok(())
}

async fn refinement_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let mut refine = job("refine-'現場", 51);
    refine.kind = JobKind::Refine;
    let edit = candidate("live/音楽.flac", "{\"lyrics\":\"[00:01]L'été 现场\"}\n");
    let interrupted = candidate("live/pending.mp3", "second edit");
    let other = candidate("live/next.wav", "third edit");
    let inputs = [edit.clone(), interrupted.clone(), other.clone()];
    refine.selection = Some(TagSelection::Paths {
        paths: inputs.iter().map(|(path, _)| path.clone()).collect(),
    });
    let id = refine.id.as_str();
    let root = "refine-root";
    assert!(
        store
            .create_refinement(&refine, root, &[edit.clone(), edit.clone()])
            .await
            .is_err()
    );
    assert_eq!(store.get(id).await?, None);
    assert_eq!(store.refinement_input(id, &edit.0).await?, None);

    store.create_refinement(&refine, root, &inputs).await?;
    let reopened = Store::connect(url).await?;
    assert!(reopened.pending_ids().await?.contains(&refine.id));
    assert_eq!(reopened.root_key(id).await?.as_deref(), Some(root));
    assert_eq!(
        reopened.refinement_input("unrelated-job", &edit.0).await?,
        None
    );
    assert_eq!(reopened.refinement_input(id, "Live/音楽.flac").await?, None);

    store.set_status(id, JobStatus::Running, None).await?;
    let mut finished = item(&edit.0);
    finished.actual_path = other.0.clone();
    store.save_intent(id, &edit.0, "applied checkpoint").await?;
    store.complete_intent(id, &finished).await?;
    store
        .save_intent(id, &interrupted.0, "pending checkpoint")
        .await?;
    store.put_item(id, &item(&interrupted.0)).await?;

    let (block_cleanup, unblock_cleanup) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_refinement_cleanup BEFORE DELETE ON refinement_inputs
             BEGIN SELECT RAISE(ABORT, 'refinement cleanup blocked'); END;",
            "DROP TRIGGER block_refinement_cleanup",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_refinement_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'refinement cleanup blocked'; END;
             $$;
             CREATE TRIGGER block_refinement_cleanup BEFORE DELETE ON refinement_inputs
             FOR EACH ROW EXECUTE FUNCTION block_refinement_cleanup();",
            "DROP TRIGGER block_refinement_cleanup ON refinement_inputs;
             DROP FUNCTION block_refinement_cleanup()",
        ),
    };
    fixture.execute(block_cleanup).await?;
    assert!(
        store
            .set_status(id, JobStatus::Completed, None)
            .await
            .is_err()
    );
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Running
    );
    for (path, payload) in &inputs {
        assert_eq!(
            reopened.refinement_input(id, path).await?,
            Some(payload.clone())
        );
    }
    fixture.execute(unblock_cleanup).await?;

    store.set_status(id, JobStatus::Completed, None).await?;
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Completed
    );
    assert_eq!(reopened.refinement_input(id, &edit.0).await?, None);
    for (path, payload) in [&interrupted, &other] {
        assert_eq!(
            reopened.refinement_input(id, path).await?,
            Some(payload.clone())
        );
    }
    assert_eq!(
        reopened.file_intent(id, &interrupted.0).await?.as_deref(),
        Some("pending checkpoint")
    );

    reopened.complete_intent(id, &item(&interrupted.0)).await?;
    reopened.put_item(id, &item(&other.0)).await?;
    reopened.set_status(id, JobStatus::Completed, None).await?;
    for (path, _) in &inputs {
        assert_eq!(store.refinement_input(id, path).await?, None);
    }
    assert_eq!(store.get(id).await?.unwrap().selection, refine.selection);
    assert_eq!(store.items(id, 0, 10, None).await?.len(), inputs.len());
    Ok(())
}

async fn archive_contract(url: &str, store: &Store) -> Result<()> {
    let mut archive = job("archive'一", 75);
    archive.kind = JobKind::ArchiveTracks;
    archive.archive = Some(ArchiveOptions {
        destination: "Archive/现场's Records".into(),
        directory_template: "{album_artist}/{album}".into(),
        filename_template: Some("{track} - {title}".into()),
        include_album_tracks: true,
    });
    archive.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&archive, "archive-root").await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(&archive.id).await?, Some(archive.clone()));
    assert_eq!(reopened.pending_ids().await?, [archive.id.as_str()]);
    assert_eq!(
        reopened.root_key(&archive.id).await?.as_deref(),
        Some("archive-root")
    );
    archive.selection = None;
    assert_eq!(reopened.snapshot(&archive.id).await?, Some(archive.clone()));
    assert_eq!(reopened.list().await?.first(), Some(&archive));
    reopened
        .set_status(&archive.id, JobStatus::Completed, None)
        .await?;
    Ok(())
}

async fn group_albums_contract(url: &str, store: &Store) -> Result<()> {
    let mut group = job("group'一", 80);
    group.kind = JobKind::GroupAlbums;
    group.group_albums = Some(GroupAlbumsOptions {
        destination: "Albums/现场's Records".into(),
        link_other_releases: true,
        additional_directory: Some("Compilations/精选".into()),
    });
    group.selection = Some(TagSelection::Paths {
        paths: vec!["现场'录音.flac".into(), "b.flac".into()],
    });
    store.create_scoped(&group, "group-root").await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(&group.id).await?, Some(group.clone()));
    assert_eq!(reopened.pending_ids().await?, [group.id.as_str()]);
    assert_eq!(
        reopened.root_key(&group.id).await?.as_deref(),
        Some("group-root")
    );
    group.selection = None;
    assert_eq!(reopened.snapshot(&group.id).await?, Some(group.clone()));
    assert_eq!(reopened.list().await?.first(), Some(&group));
    reopened
        .set_status(&group.id, JobStatus::Completed, None)
        .await?;
    Ok(())
}

async fn archive_albums_contract(url: &str, store: &Store) -> Result<()> {
    let root = "album-archive-root";
    let mut archive = job("album-archive'一", 81);
    archive.kind = JobKind::ArchiveAlbums;
    archive.archive_albums = Some(ArchiveAlbumsOptions {
        destination: "Archive/现场's Records".into(),
        directory_template: "{date}/{album}".into(),
    });
    archive.selection = Some(TagSelection::Paths {
        paths: vec!["root.flac".into(), "Album/CD1/a.flac".into()],
    });
    let id = archive.id.as_str();
    store.create_scoped(&archive, root).await?;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(archive.clone()));
    assert_eq!(reopened.pending_ids().await?, [archive.id.as_str()]);
    archive.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(archive.clone()));
    assert_eq!(reopened.list().await?.first(), Some(&archive));
    assert!(!reopened.archive_inputs_sealed(id).await?);
    assert!(store.seal_archive_inputs("unrelated-job").await.is_err());

    let (left, right) = tokio::join!(
        async {
            store
                .add_archive_inputs(
                    id,
                    &[
                        candidate("Album", "Album/CD2/é.flac"),
                        candidate("", "root.flac"),
                        candidate("Album", "Album/CD1/a.flac"),
                    ],
                )
                .await
        },
        async {
            reopened
                .add_archive_inputs(
                    id,
                    &[
                        candidate("现场'02", "现场'02/現場.flac"),
                        candidate("Album", "Album/CD1/a.flac"),
                    ],
                )
                .await
        },
    );
    left?;
    right?;
    assert_eq!(reopened.next_archive_group(id, None).await?, None);
    assert!(
        reopened
            .save_archive_group_intent(id, "", "unsealed")
            .await
            .is_err()
    );
    store.seal_archive_inputs(id).await?;
    reopened.seal_archive_inputs(id).await?;
    assert!(reopened.archive_inputs_sealed(id).await?);
    assert!(
        store
            .add_archive_inputs(id, &[candidate("new", "new/song.flac")])
            .await
            .is_err()
    );
    assert_eq!(
        reopened.next_archive_group(id, None).await?.as_deref(),
        Some("")
    );
    assert_eq!(
        reopened.next_archive_group(id, Some("")).await?.as_deref(),
        Some("Album")
    );
    assert_eq!(
        reopened
            .next_archive_group(id, Some("Album"))
            .await?
            .as_deref(),
        Some("现场'02")
    );
    assert_eq!(
        reopened.next_archive_group(id, Some("现场'02")).await?,
        None
    );
    assert_eq!(
        reopened.archive_group_paths(id, "Album").await?,
        ["Album/CD1/a.flac", "Album/CD2/é.flac"]
    );
    store
        .save_archive_group_intent(id, "Album", "planned")
        .await?;
    store
        .save_archive_group_intent(id, "Album", "renamed")
        .await?;
    store
        .save_archive_group_intent(id, "", "root group")
        .await?;
    store
        .save_intent(id, "Album", "distinct alias intent")
        .await?;

    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted
            .archive_group_intent(id, "Album")
            .await?
            .as_deref(),
        Some("renamed")
    );
    assert_eq!(restarted.next_archive_repair(root, None).await?, None);
    store.set_status(id, JobStatus::Running, None).await?;
    assert_eq!(restarted.next_archive_repair(root, None).await?, None);
    assert!(store.request_cancel(id).await?);
    store.set_status(id, JobStatus::Cancelled, None).await?;
    assert_eq!(
        restarted.next_archive_repair("other-root", None).await?,
        None
    );
    assert_eq!(
        restarted.next_archive_repair(root, None).await?,
        Some((id.into(), "".into(), "root group".into()))
    );
    assert_eq!(
        restarted.next_archive_repair(root, Some((id, ""))).await?,
        Some((id.into(), "Album".into(), "renamed".into()))
    );
    assert_eq!(
        restarted
            .next_archive_repair(root, Some((id, "Album")))
            .await?,
        None
    );

    let path = "Album/CD1/a.flac";
    let mut pending = JobItem::failed(path.into(), "album_archive_pending");
    pending.actual_path = "Archive/Album/CD1/a.flac".into();
    store.put_item(id, &pending).await?;
    assert!(!restarted.has_final_archive_item(id, path).await?);
    pending.reason = Some("album_link_pending".into());
    store.put_item(id, &pending).await?;
    assert!(restarted.has_final_archive_item(id, path).await?);
    assert!(
        !restarted
            .has_final_archive_item(id, &pending.actual_path)
            .await?
    );
    pending.reason = None;
    pending.status = ItemStatus::Updated;
    store.put_item(id, &pending).await?;
    assert!(restarted.has_final_archive_item(id, path).await?);

    restarted.finish_archive_group(id, "Album").await?;
    restarted.finish_archive_group(id, "Album").await?;
    assert!(store.archive_group_paths(id, "Album").await?.is_empty());
    assert_eq!(store.archive_group_intent(id, "Album").await?, None);
    assert!(
        store
            .save_archive_group_intent(id, "Album", "late")
            .await
            .is_err()
    );
    assert_eq!(
        store.next_intent(id, None).await?,
        Some(("Album".into(), "distinct alias intent".into()))
    );
    assert_eq!(
        restarted.file_intent(id, "Album").await?.as_deref(),
        Some("distinct alias intent")
    );
    assert_eq!(restarted.file_intent(id, "album").await?, None);
    assert_eq!(restarted.file_intent("unrelated-job", "Album").await?, None);
    assert_eq!(store.archive_group_paths(id, "").await?, ["root.flac"]);
    store.finish_archive_group(id, "").await?;
    store.finish_archive_group(id, "现场'02").await?;
    assert_eq!(restarted.next_archive_group(id, None).await?, None);
    assert_eq!(restarted.next_archive_repair(root, None).await?, None);
    assert!(restarted.archive_inputs_sealed(id).await?);

    let mut raced = archive;
    raced.id = "archive-seal-race".into();
    raced.status = JobStatus::Completed;
    store.create_scoped(&raced, root).await?;
    let (added, sealed) = tokio::join!(
        async {
            store
                .add_archive_inputs(&raced.id, &[candidate("", "raced.flac")])
                .await
        },
        reopened.seal_archive_inputs(&raced.id),
    );
    sealed?;
    assert_eq!(
        restarted
            .next_archive_group(&raced.id, None)
            .await?
            .is_some(),
        added.is_ok()
    );
    Ok(())
}

fn duplicate_group(id: &str, evidence: &[DuplicateEvidence]) -> (DuplicateGroup, String) {
    let files = (0..=evidence.len())
        .map(|index| DuplicateFile {
            path: format!("音楽/{id}-{index}.flac"),
            media: Media::default(),
            codec: Some("FLAC".into()),
            lossless: Some(true),
            duration_ms: Some(1_500),
            bitrate_kbps: Some(1_000),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            size: 200_000,
            modified_ms: 1_700_000_000_000,
        })
        .collect::<Vec<_>>();
    let pairs = evidence
        .iter()
        .enumerate()
        .map(|(index, &evidence)| DuplicatePair {
            left: files[0].path.clone(),
            right: files[index + 1].path.clone(),
            evidence,
        })
        .collect();
    (
        DuplicateGroup {
            id: id.into(),
            recommended: files[0].path.clone(),
            files,
            pairs,
            state: DuplicateState::Open,
            deleted: Vec::new(),
        },
        serde_json::json!({ "hash": format!("scan evidence for {id}") }).to_string(),
    )
}

async fn duplicate_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    use DuplicateEvidence::{IdenticalFile, IdenticalPcm, SimilarAudio};

    let root = "duplicate-root";
    let mut scan = job("duplicates-'一", 90);
    scan.kind = JobKind::FindDuplicates;
    scan.duplicates = Some(DuplicateOptions { include_weak: true });
    scan.selection = Some(TagSelection::Paths {
        paths: vec!["音楽/some.flac".into()],
    });
    let id = scan.id.as_str();
    store.create_scoped(&scan, root).await?;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.get(id).await?, Some(scan.clone()));
    assert!(reopened.pending_ids().await?.contains(&scan.id));
    let mut snapshot = scan.clone();
    snapshot.selection = None;
    assert_eq!(reopened.snapshot(id).await?, Some(snapshot.clone()));
    assert!(reopened.list().await?.contains(&snapshot));
    assert!(store.reset_duplicate_scan(id).await.is_err());
    assert!(store.reset_duplicate_scan("unrelated-job").await.is_err());
    assert!(store.publish_duplicate_groups(id, &[]).await.is_err());
    store
        .set_status(id, JobStatus::Running, Some("interrupted"))
        .await?;
    store.put_item(id, &item("partial.flac")).await?;
    assert_eq!(reopened.snapshot(id).await?.unwrap().missing_tags, 1);
    store.reset_duplicate_scan(id).await?;
    assert!(reopened.items(id, 0, 10, None).await?.is_empty());
    snapshot.status = JobStatus::Running;
    assert_eq!(reopened.snapshot(id).await?, Some(snapshot.clone()));

    let strict = duplicate_group("a'strict", &[IdenticalFile, IdenticalPcm]);
    let weak = duplicate_group("b-weak", &[SimilarAudio]);
    let mixed = duplicate_group("現場", &[IdenticalPcm, SimilarAudio]);
    store.put_item(id, &item(&strict.0.files[0].path)).await?;
    let mut first_removed = item(&strict.0.files[1].path);
    first_removed.status = ItemStatus::Unchanged;
    first_removed.reason = None;
    first_removed.missing.clear();
    let mut last_removed = item(&strict.0.files[2].path);
    last_removed.status = ItemStatus::Failed;
    last_removed.reason = Some("audio_metadata_unavailable".into());
    last_removed.missing.clear();
    for candidate in [&first_removed, &last_removed] {
        store.put_item(id, candidate).await?;
    }
    assert!(
        store
            .publish_duplicate_groups(id, &[strict.clone(), strict.clone()])
            .await
            .is_err()
    );
    assert_eq!(
        reopened.snapshot(id).await?.unwrap().status,
        JobStatus::Running
    );
    assert!(reopened.duplicate_groups(id, None, 0, 10).await?.is_empty());
    store
        .publish_duplicate_groups(id, &[mixed.clone(), weak.clone(), strict.clone()])
        .await?;
    let done = reopened.snapshot(id).await?.unwrap();
    assert_eq!(done.status, JobStatus::Completed);
    assert_eq!(done.skipped, 1);
    assert!(store.reset_duplicate_scan(id).await.is_err());
    assert!(store.publish_duplicate_groups(id, &[]).await.is_err());
    assert_eq!(
        reopened.duplicate_group(id, &strict.0.id).await?,
        Some(strict.clone())
    );
    assert_eq!(
        reopened.duplicate_groups(id, None, 1, 1).await?,
        std::slice::from_ref(&weak.0)
    );
    assert_eq!(
        reopened.duplicate_groups(id, Some(true), 0, 1).await?,
        std::slice::from_ref(&weak.0)
    );
    assert_eq!(
        reopened.duplicate_groups(id, Some(false), 0, 1).await?,
        std::slice::from_ref(&strict.0)
    );
    for filter in [false, true] {
        assert_eq!(
            reopened.duplicate_groups(id, Some(filter), 1, 1).await?,
            std::slice::from_ref(&mixed.0)
        );
    }
    assert!(reopened.duplicate_groups(id, None, 3, 1).await?.is_empty());
    assert_eq!(
        reopened
            .duplicate_group("unrelated-job", &strict.0.id)
            .await?,
        None
    );

    let mut kept = weak.0.clone();
    kept.state = DuplicateState::Kept;
    assert!(
        store
            .begin_duplicate_action(id, &kept.id, &kept, None)
            .await?
    );
    assert!(
        !store
            .begin_duplicate_action(id, &kept.id, &kept, None)
            .await?
    );
    assert!(
        store
            .save_duplicate_action(id, &kept.id, "late", None)
            .await
            .is_err()
    );
    assert_eq!(
        reopened.duplicate_group(id, &kept.id).await?,
        Some((kept, weak.1))
    );
    assert_eq!(reopened.next_duplicate_action(root, None).await?, None);

    let mut deleting = strict.0;
    deleting.state = DuplicateState::Deleting;
    let (left, right) = tokio::join!(
        store.begin_duplicate_action(id, &deleting.id, &deleting, Some("left")),
        reopened.begin_duplicate_action(id, &deleting.id, &deleting, Some("right")),
    );
    let (left, right) = (left?, right?);
    assert_ne!(left, right);
    let winning_payload = if left { "left" } else { "right" };
    assert_eq!(
        reopened.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), winning_payload.into()))
    );
    let mut progress = deleting.clone();
    progress.deleted.push(first_removed.path.clone());
    let (block_items, unblock_items) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_duplicate_item BEFORE UPDATE OF actual_path ON job_items
             WHEN NEW.reason = 'duplicate_deleted' BEGIN
                SELECT RAISE(ABORT, 'duplicate item update blocked');
             END;",
            "DROP TRIGGER block_duplicate_item",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_duplicate_item() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                RAISE EXCEPTION 'duplicate item update blocked';
             END;
             $$;
             CREATE TRIGGER block_duplicate_item BEFORE UPDATE OF actual_path ON job_items
             FOR EACH ROW WHEN (NEW.reason = 'duplicate_deleted') EXECUTE FUNCTION block_duplicate_item();",
            "DROP TRIGGER block_duplicate_item ON job_items; DROP FUNCTION block_duplicate_item()",
        ),
    };
    fixture.execute(block_items).await?;
    assert!(
        store
            .save_duplicate_action(id, &deleting.id, "checkpoint", Some(&progress))
            .await
            .is_err()
    );
    assert_eq!(
        reopened.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), winning_payload.into()))
    );
    assert_eq!(
        reopened.duplicate_group(id, &deleting.id).await?,
        Some((deleting.clone(), strict.1.clone()))
    );
    assert_eq!(reopened.snapshot(id).await?, Some(done));
    assert_eq!(
        reopened.items(id, 1, 1, None).await?,
        std::slice::from_ref(&first_removed)
    );
    fixture.execute(unblock_items).await?;
    store
        .save_duplicate_action(id, &deleting.id, "checkpoint", Some(&progress))
        .await?;
    store
        .save_duplicate_action(id, &deleting.id, "checkpoint", None)
        .await?;
    assert_eq!(
        reopened.duplicate_group(id, &deleting.id).await?,
        Some((progress.clone(), strict.1.clone()))
    );
    let first_deleted_item = JobItem {
        status: ItemStatus::Updated,
        actual_path: String::new(),
        reason: Some("duplicate_deleted".into()),
        ..first_removed
    };
    assert_eq!(
        reopened.items(id, 0, 10, Some("duplicate_deleted")).await?,
        std::slice::from_ref(&first_deleted_item)
    );
    let checkpoint_snapshot = reopened.snapshot(id).await?.unwrap();
    assert_eq!(
        (
            checkpoint_snapshot.updated,
            checkpoint_snapshot.unchanged,
            checkpoint_snapshot.skipped,
            checkpoint_snapshot.failed,
            checkpoint_snapshot.missing_tags,
        ),
        (1, 0, 1, 1, 1)
    );
    let mut deleting_mixed = mixed.0;
    deleting_mixed.state = DuplicateState::Deleting;
    assert!(
        store
            .begin_duplicate_action(id, &deleting_mixed.id, &deleting_mixed, Some("mixed"))
            .await?
    );

    let mut another_scan = scan.clone();
    another_scan.id = "duplicates-z".into();
    another_scan.status = JobStatus::Running;
    store.create_scoped(&another_scan, root).await?;
    let repeated_group = duplicate_group(&deleting.id, &[IdenticalFile, IdenticalPcm]);
    store.put_item(&another_scan.id, &last_removed).await?;
    store
        .publish_duplicate_groups(&another_scan.id, &[repeated_group])
        .await?;
    assert!(
        store
            .begin_duplicate_action(&another_scan.id, &deleting.id, &deleting, Some("other job"))
            .await?
    );
    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted.next_duplicate_action("other-root", None).await?,
        None
    );
    assert_eq!(
        restarted.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), "checkpoint".into()))
    );
    assert_eq!(
        restarted
            .next_duplicate_action(root, Some((id, &deleting.id)))
            .await?,
        Some((id.into(), deleting_mixed.id.clone(), "mixed".into()))
    );
    assert_eq!(
        restarted
            .next_duplicate_action(root, Some((id, &deleting_mixed.id)))
            .await?,
        Some((
            another_scan.id.clone(),
            deleting.id.clone(),
            "other job".into()
        ))
    );
    assert_eq!(
        restarted
            .next_duplicate_action(root, Some((&another_scan.id, &deleting.id)))
            .await?,
        None
    );

    let removed = &deleting.files[1].path;
    for (link_root, alias, target) in [
        (root, "alias.flac", removed.as_str()),
        (root, "retained.flac", deleting.recommended.as_str()),
        ("other-root", "alias.flac", removed.as_str()),
    ] {
        assert!(
            store
                .save_managed_link(
                    link_root,
                    &ManagedLink {
                        link_path: alias.into(),
                        target_path: target.into(),
                        receipt: "receipt".into()
                    },
                    None,
                )
                .await?
        );
    }
    let mut final_group = progress.clone();
    final_group.deleted.push(last_removed.path.clone());
    final_group.state = DuplicateState::Conflict;
    // A late registry failure rolls back both the group and newly updated items.
    fixture
        .execute(
            "CREATE TABLE duplicate_link_obstruction (
            root_key TEXT NOT NULL, link_path TEXT NOT NULL,
            FOREIGN KEY (root_key, link_path) REFERENCES managed_links (root_key, link_path)
         );
         INSERT INTO duplicate_link_obstruction VALUES ('duplicate-root', 'alias.flac');",
        )
        .await?;
    assert!(
        store
            .finish_duplicate_action(id, &final_group)
            .await
            .is_err()
    );
    assert_eq!(
        restarted.duplicate_group(id, &deleting.id).await?,
        Some((progress, strict.1.clone()))
    );
    assert_eq!(
        restarted.next_duplicate_action(root, None).await?,
        Some((id.into(), deleting.id.clone(), "checkpoint".into()))
    );
    assert_eq!(restarted.snapshot(id).await?, Some(checkpoint_snapshot));
    assert_eq!(
        restarted.items(id, 2, 1, None).await?,
        std::slice::from_ref(&last_removed)
    );
    fixture
        .execute("DROP TABLE duplicate_link_obstruction")
        .await?;
    restarted.finish_duplicate_action(id, &final_group).await?;
    restarted.finish_duplicate_action(id, &final_group).await?;
    assert_eq!(
        restarted.items(&another_scan.id, 0, 10, None).await?,
        std::slice::from_ref(&last_removed)
    );
    assert_eq!(
        restarted
            .items(id, 0, 10, Some("duplicate_deleted"))
            .await?,
        [
            first_deleted_item,
            JobItem {
                status: ItemStatus::Updated,
                actual_path: String::new(),
                reason: Some("duplicate_deleted".into()),
                ..last_removed
            }
        ]
    );
    let completed = restarted.snapshot(id).await?.unwrap();
    assert_eq!(
        (
            completed.updated,
            completed.unchanged,
            completed.skipped,
            completed.failed,
            completed.missing_tags,
        ),
        (2, 0, 1, 0, 1)
    );
    assert!(store.managed_link(root, "alias.flac").await?.is_none());
    assert!(store.managed_link(root, "retained.flac").await?.is_some());
    assert!(
        store
            .managed_link("other-root", "alias.flac")
            .await?
            .is_some()
    );
    assert_eq!(
        store.duplicate_group(id, &deleting.id).await?,
        Some((final_group, strict.1))
    );
    assert!(
        store
            .save_duplicate_action(id, &deleting.id, "late", None)
            .await
            .is_err()
    );
    deleting_mixed.state = DuplicateState::Resolved;
    restarted
        .finish_duplicate_action(id, &deleting_mixed)
        .await?;
    assert_eq!(
        store.next_duplicate_action(root, None).await?,
        Some((
            another_scan.id.clone(),
            deleting.id.clone(),
            "other job".into()
        ))
    );
    // The group and pending deletion cascade with their job.
    fixture
        .execute("DELETE FROM jobs WHERE id = 'duplicates-z'")
        .await?;
    assert_eq!(
        store
            .duplicate_group(&another_scan.id, &deleting.id)
            .await?,
        None
    );
    assert_eq!(store.next_duplicate_action(root, None).await?, None);
    Ok(())
}

async fn managed_links_contract(url: &str, store: &Store) -> Result<()> {
    let root = "link-root";
    let first = ManagedLink {
        link_path: "Compilations/a'一.flac".into(),
        target_path: "Studio/现场.flac".into(),
        receipt: r#"{"inode":1,"target":"../Studio/现场.flac"}"#.into(),
    };
    let sibling = ManagedLink {
        link_path: "Compilations/é.flac".into(),
        ..first.clone()
    };
    let moved = ManagedLink {
        target_path: "Moved/现场.flac".into(),
        receipt: r#"{"inode":2,"target":"../Moved/现场.flac"}"#.into(),
        ..first.clone()
    };
    assert!(!store.save_managed_link(root, &moved, Some(&first)).await?);
    assert!(store.save_managed_link(root, &sibling, None).await?);
    assert!(store.save_managed_link(root, &first, None).await?);
    assert!(store.save_managed_link(root, &first, None).await?);
    assert!(!store.save_managed_link(root, &moved, None).await?);
    assert!(
        store
            .save_managed_link("another-root", &first, None)
            .await?
    );

    let reopened = Store::connect(url).await?;
    assert_eq!(
        reopened.managed_links(root, &first.target_path).await?,
        vec![first.clone(), sibling.clone()]
    );
    assert_eq!(
        reopened.managed_link(root, &first.link_path).await?,
        Some(first.clone())
    );
    assert_eq!(
        reopened
            .managed_link("absent-root", &first.link_path)
            .await?,
        None
    );
    let wrong_receipt = ManagedLink {
        receipt: "{}".into(),
        ..first.clone()
    };
    assert!(
        !reopened
            .save_managed_link(root, &moved, Some(&wrong_receipt))
            .await?
    );
    assert!(
        !reopened
            .save_managed_link(root, &moved, Some(&sibling))
            .await?
    );

    let alternative = ManagedLink {
        receipt: r#"{"inode":3}"#.into(),
        ..moved.clone()
    };
    let (updated, competing) = tokio::join!(
        store.save_managed_link(root, &moved, Some(&first)),
        reopened.save_managed_link(root, &alternative, Some(&first)),
    );
    let updated = updated?;
    assert_ne!(updated, competing?);
    let (winner, loser) = if updated {
        (moved, alternative)
    } else {
        (alternative, moved)
    };
    assert!(
        reopened
            .save_managed_link(root, &winner, Some(&first))
            .await?
    );
    assert!(
        !reopened
            .save_managed_link(root, &loser, Some(&first))
            .await?
    );
    assert_eq!(
        reopened.managed_links(root, &first.target_path).await?,
        vec![sibling]
    );
    assert_eq!(
        reopened.managed_links(root, &winner.target_path).await?,
        vec![winner]
    );
    assert_eq!(
        reopened
            .managed_link("another-root", &first.link_path)
            .await?,
        Some(first)
    );
    Ok(())
}

async fn album_directory_contract(url: &str, store: &Store) -> Result<()> {
    let root = "album-root";
    let reopened = Store::connect(url).await?;
    assert_eq!(
        store
            .existing_album_directory(root, "Albums", "release-a")
            .await?,
        None
    );
    let (first, second) = tokio::join!(
        store.album_directory(
            root,
            "Albums",
            "release-a",
            "Albums/现场's Live",
            "albums/现场's live"
        ),
        reopened.album_directory(
            root,
            "Albums",
            "release-a",
            "Albums/现场'S LIVE",
            "albums/现场's live"
        ),
    );
    let first = first?.context("one directory should be reserved")?;
    assert_eq!(second?, Some(first.clone()));
    assert!(["Albums/现场's Live", "Albums/现场'S LIVE"].contains(&first.as_str()));

    let restarted = Store::connect(url).await?;
    assert_eq!(
        restarted
            .existing_album_directory(root, "Albums", "release-a")
            .await?,
        Some(first.clone())
    );
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Albums",
                "release-b",
                "Albums/现场'S LIVE",
                "albums/现场's live"
            )
            .await?,
        None
    );
    let suffixed = "Albums/现场's Live (release-b)";
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Albums",
                "release-b",
                suffixed,
                "albums/现场's live (release-b)"
            )
            .await?
            .as_deref(),
        Some(suffixed)
    );
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Albums",
                "release-a",
                suffixed,
                "albums/现场's live (release-b)"
            )
            .await?,
        Some(first)
    );
    assert_eq!(
        restarted
            .album_directory(
                root,
                "Compilations",
                "release-a",
                "Compilations/Live",
                "compilations/live"
            )
            .await?
            .as_deref(),
        Some("Compilations/Live")
    );
    assert_eq!(
        restarted
            .album_directory(
                "another-root",
                "Albums",
                "release-c",
                "Albums/现场'S LIVE",
                "albums/现场's live"
            )
            .await?
            .as_deref(),
        Some("Albums/现场'S LIVE")
    );
    Ok(())
}

async fn album_directory_relocation_contract(store: &Store) -> Result<()> {
    let root = "relocation-root";
    let release = "release-live";
    let old = "Albums/Live";
    let target = "Archive/Artist/Live";
    let normalized = "archive/artist/live";

    // An ordinary archive neither needs nor creates a grouping reservation.
    assert!(
        store
            .can_relocate_album_directory(root, old, "Archive", release, target, normalized)
            .await?
    );
    assert!(
        store
            .relocate_album_directory(root, old, "Archive", release, target, normalized)
            .await?
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Archive", release)
            .await?,
        None
    );

    for (destination, key, directory, normalized_path) in [
        ("Albums", release, old, "albums/live"),
        ("Other", release, "Other/Live", "other/live"),
        ("Blocked", release, "Blocked/Elsewhere", "blocked/elsewhere"),
        ("Foreign", "foreign-release", "Foreign/Live", "foreign/live"),
    ] {
        assert_eq!(
            store
                .album_directory(root, destination, key, directory, normalized_path)
                .await?
                .as_deref(),
            Some(directory)
        );
    }
    // A reservation under either unique key blocks preflight and relocation.
    for (destination, directory, normalized_path) in [
        ("Blocked", "Blocked/Live", "blocked/live"),
        ("Foreign", "Foreign/LIVE", "foreign/live"),
    ] {
        for prior in [old, "Plain/Live"] {
            assert!(
                !store
                    .can_relocate_album_directory(
                        root,
                        prior,
                        destination,
                        release,
                        directory,
                        normalized_path
                    )
                    .await?
            );
            assert!(
                !store
                    .relocate_album_directory(
                        root,
                        prior,
                        destination,
                        release,
                        directory,
                        normalized_path
                    )
                    .await?
            );
        }
    }
    assert_eq!(
        store
            .existing_album_directory(root, "Albums", release)
            .await?
            .as_deref(),
        Some(old)
    );
    for _ in 0..2 {
        assert!(
            store
                .can_relocate_album_directory(root, old, "Archive", release, target, normalized)
                .await?
        );
        assert!(
            store
                .relocate_album_directory(root, old, "Archive", release, target, normalized)
                .await?
        );
    }
    assert_eq!(
        store
            .existing_album_directory(root, "Albums", release)
            .await?,
        None
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Other", release)
            .await?
            .as_deref(),
        Some("Other/Live")
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Archive", release)
            .await?
            .as_deref(),
        Some(target)
    );
    assert_eq!(
        store
            .album_directory(root, "Albums", "new-release", old, "albums/live")
            .await?
            .as_deref(),
        Some(old)
    );

    let moved_within_destination = "Archive/New Artist/Live";
    assert!(
        store
            .relocate_album_directory(
                root,
                target,
                "Archive",
                release,
                moved_within_destination,
                "archive/new artist/live",
            )
            .await?
    );
    assert_eq!(
        store
            .existing_album_directory(root, "Archive", release)
            .await?
            .as_deref(),
        Some(moved_within_destination)
    );
    Ok(())
}

async fn item_contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let j = job("job'一", 100);
    let id = &j.id;
    store.create_scoped(&j, "device:inode:现场").await?;
    assert!(store.create_scoped(&j, "replacement").await.is_err());
    assert_eq!(
        store.root_key(id).await?.as_deref(),
        Some("device:inode:现场")
    );
    assert_eq!(store.get(id).await?, Some(j.clone()));
    assert_eq!(store.get("absent").await?, None);
    assert!(
        store
            .set_status("absent", JobStatus::Failed, None)
            .await
            .is_err()
    );
    assert_eq!(store.pending_ids().await?, [id.as_str()]);
    // The source query uses $2 and $3 before $1.
    store
        .set_status(id, JobStatus::Running, Some("resuming"))
        .await?;
    assert_eq!(store.pending_ids().await?, [id.as_str()]);
    let running = store.get(id).await?.unwrap();
    assert_eq!(running.status, JobStatus::Running);
    assert_eq!(running.reason.as_deref(), Some("resuming"));

    let mut first = item("a'一.flac");
    first.links = vec!["Compilations/old.flac".into()];
    let media = first.media.as_mut().unwrap();
    media.title = Some("Track 50%_!".into());
    media.artist = Some("Only Artist".into());
    let mut next = item("c.flac");
    let after = item("é.flac");
    for result in [&after, &next, &first] {
        store.put_item(id, result).await?;
    }
    assert_eq!(store.items(id, 0, 0, None).await?, vec![]);
    assert_eq!(
        store.items(id, 1, 1, Some("missing_tags")).await?,
        vec![next.clone()]
    );
    assert_eq!(store.items(id, 0, 2, Some("other")).await?, vec![]);
    assert_eq!(
        store
            .search_items(id, 1, 1, Some("missing_tags"), " 录音 ")
            .await?,
        [next.clone()]
    );
    for query in ["A'一", "TRACK 50%_!", "ONLY ARTIST", "%", "_", "!"] {
        assert_eq!(
            store.search_items(id, 0, 10, None, query).await?,
            [first.clone()]
        );
    }
    assert!(store.search_items(id, 0, 10, None, "%_x").await?.is_empty());
    next.status = ItemStatus::Failed;
    next.reason = Some("decode_failed".into());
    next.missing.clear();
    next.media = None;
    store.put_item(id, &next).await?;
    let mut moved = first.clone();
    moved.actual_path = "moved/现场.flac".into();
    moved.reason = None;
    moved.missing.clear();
    moved.status = ItemStatus::Updated;
    moved.links = vec!["Compilations/a'一.flac".into(), "Highlights/é.flac".into()];

    store.save_intent(id, &first.path, "old").await?;
    store.save_intent(id, &first.path, "new'payload").await?;
    let reopened = Store::connect(url).await?;
    let expected_intent = Some((first.path.clone(), "new'payload".into()));
    assert_eq!(reopened.next_intent(id, None).await?, expected_intent);

    // Force the second half of completion to fail. The previous item, counts
    // and the intent must all survive the transaction rollback.
    fixture
        .execute(
            "CREATE TABLE hold_intent (job_id TEXT, path TEXT,
             FOREIGN KEY (job_id, path) REFERENCES file_intents (job_id, path));
         INSERT INTO hold_intent SELECT job_id, path FROM file_intents",
        )
        .await?;
    assert!(reopened.complete_intent(id, &moved).await.is_err());
    assert_eq!(reopened.items(id, 0, 1, None).await?, vec![first]);
    assert_eq!(reopened.next_intent(id, None).await?, expected_intent);
    assert_eq!(reopened.get(id).await?.unwrap().updated, 0);
    fixture.execute("DROP TABLE hold_intent").await?;
    for _ in 0..2 {
        reopened.complete_intent(id, &moved).await?;
    }
    assert_eq!(store.items(id, 0, 1, None).await?, vec![moved.clone()]);
    assert_eq!(
        store.search_items(id, 0, 5, None, "MOVED/现场").await?,
        [moved.clone()]
    );
    assert!(
        store
            .search_items(id, 0, 5, Some("missing_tags"), "MOVED/现场")
            .await?
            .is_empty()
    );
    assert_eq!(store.next_intent(id, None).await?, None);
    assert!(store.has_item(id, &moved.path).await?);
    assert!(store.has_item(id, &moved.actual_path).await?);
    assert!(!store.has_item("unrelated-job", &moved.actual_path).await?);
    assert_eq!(
        store.items(id, 1, 2, None).await?,
        vec![next, after.clone()]
    );
    assert_eq!(
        store.items(id, 0, 10, Some("missing_tags")).await?,
        vec![after]
    );
    let result = store.get(id).await?.unwrap();
    assert_eq!(
        (
            result.updated,
            result.unchanged,
            result.skipped,
            result.failed,
            result.missing_tags
        ),
        (1, 0, 1, 1, 1)
    );
    store.set_status(id, JobStatus::Completed, None).await?;
    assert!(store.pending_ids().await?.is_empty());
    assert_eq!(store.get(id).await?.unwrap().reason, None);
    Ok(())
}

async fn concurrency_contract(store: &Store) -> Result<()> {
    let mut shared = job("parallel", 200);
    shared.kind = JobKind::Scan;
    store.create(&shared).await?;
    let mut clients = JoinSet::new();
    for client in 0..16 {
        let store = store.clone();
        clients.spawn(async move {
            for turn in 0..4 {
                let mut output = item(&format!("file-{client}-{turn}"));
                output.status = ItemStatus::Unchanged;
                store.put_item("parallel", &output).await?;
                assert!(store.has_item("parallel", &output.path).await?);
                // Writers contend on both a common path and the job counters.
                output.path = "common".into();
                store.put_item("parallel", &output).await?;
                let snapshot = store.get("parallel").await?.unwrap();
                assert_eq!(snapshot.unchanged, snapshot.missing_tags);
            }
            anyhow::Ok(())
        });
    }
    while let Some(done) = clients.join_next().await {
        done??;
    }
    assert_eq!(store.get("parallel").await?.unwrap().unchanged, 65);

    for n in 0..101 {
        let mut recent = job(&format!("recent-{n:03}"), 201 + n / 2);
        recent.status = JobStatus::Completed;
        store.create(&recent).await?;
    }
    let list = store.list().await?;
    assert_eq!(list.len(), 101);
    assert_eq!(list[0].id, "recent-100");
    assert_eq!(list[99].id, "recent-001");
    assert_eq!(list[100].id, shared.id);
    assert_eq!(store.pending_ids().await?, [shared.id]);
    Ok(())
}

async fn queue_contract(url: &str, store: &Store) -> Result<()> {
    let queued = "queue-idle";
    assert!(!store.request_cancel("missing-queue-job").await?);
    assert!(!store.cancel_requested("missing-queue-job").await?);
    store.create(&job(queued, 1)).await?;
    store
        .defer_file(queued, "waiting.flac", "grace_period", 1)
        .await?;
    assert!(store.request_cancel(queued).await?);
    assert!(store.request_cancel(queued).await?);
    store.set_status(queued, JobStatus::Running, None).await?;
    assert_eq!(
        store.snapshot(queued).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert!(!store.pending_ids().await?.iter().any(|id| id == queued));
    assert_eq!(store.earliest_deferred(queued).await?, None);

    let start_race = "queue-start-cas";
    store.create(&job(start_race, 2)).await?;
    let (requested, started) = tokio::join!(
        store.request_cancel(start_race),
        store.set_status(start_race, JobStatus::Running, None)
    );
    assert!(requested?);
    started?;
    assert!(store.cancel_requested(start_race).await?);
    assert!(matches!(
        store.snapshot(start_race).await?.unwrap().status,
        JobStatus::Running | JobStatus::Cancelled
    ));
    store
        .set_status(start_race, JobStatus::Failed, None)
        .await?;
    assert_eq!(
        store.snapshot(start_race).await?.unwrap().status,
        JobStatus::Cancelled
    );

    let running = "queue-with-checkpoint";
    store.create(&job(running, 2)).await?;
    store
        .save_intent(running, "held.flac", "durable write")
        .await?;
    // Even a queued job with a saved write remains dispatchable until replay.
    assert!(store.request_cancel(running).await?);
    assert_eq!(
        store.snapshot(running).await?.unwrap().status,
        JobStatus::Queued
    );
    store.set_status(running, JobStatus::Running, None).await?;
    for delay in [45_000, 60_000, 60_000] {
        let before = jiff::Timestamp::now().as_millisecond();
        store
            .defer_file(running, "held.flac", "file_busy", 45_000)
            .await?;
        let after = jiff::Timestamp::now().as_millisecond();
        let ready = store.earliest_deferred(running).await?.unwrap();
        assert!((before + delay..=after + delay).contains(&ready));
    }
    store
        .defer_file(running, "a.flac", "grace_period", 0)
        .await?;
    store
        .defer_file(running, "b.flac", "waiting_for_tags", 0)
        .await?;
    store
        .defer_file(running, "z.flac", "grace_period", 0)
        .await?;
    let reopened = Store::connect(url).await?;
    let now = jiff::Timestamp::now().as_millisecond();
    assert!(reopened.cancel_requested(running).await?);
    assert!(reopened.deferred_file(running, "a.flac").await?);
    assert!(!reopened.deferred_file(running, "A.flac").await?);
    assert_eq!(
        reopened.next_deferred(running, None, now, 1).await?,
        ["a.flac"]
    );
    assert_eq!(
        reopened
            .next_deferred(running, Some("a.flac"), now, 2)
            .await?,
        ["b.flac", "z.flac"]
    );
    reopened
        .save_intent(running, "a.flac", "acknowledge this write")
        .await?;
    reopened.complete_intent(running, &item("a.flac")).await?;
    assert_eq!(reopened.file_intent(running, "a.flac").await?, None);
    assert!(!reopened.deferred_file(running, "a.flac").await?);
    reopened
        .defer_file(running, "a.flac", "file_busy", 1)
        .await?;
    assert!(!reopened.deferred_file(running, "a.flac").await?);
    reopened.clear_deferred(running, "b.flac").await?;
    assert_eq!(
        reopened.next_deferred(running, None, now, 3).await?,
        ["z.flac"]
    );
    reopened
        .set_status(running, JobStatus::Completed, None)
        .await?;
    assert_eq!(
        reopened.snapshot(running).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(reopened.earliest_deferred(running).await?, None);
    assert_eq!(
        reopened.file_intent(running, "held.flac").await?.as_deref(),
        Some("durable write")
    );
    reopened.clear_intent(running, "held.flac").await?;
    reopened.clear_intent(running, "held.flac").await?;
    assert_eq!(reopened.file_intent(running, "held.flac").await?, None);

    let duplicate = duplicate_group("cancel-publication", &[DuplicateEvidence::IdenticalFile]);
    for (id, find_duplicates) in [
        ("queue-completion-cas", false),
        ("queue-cancel-publish", true),
    ] {
        let mut candidate = job(id, 3);
        if find_duplicates {
            candidate.kind = JobKind::FindDuplicates;
        }
        store.create(&candidate).await?;
        store.set_status(id, JobStatus::Running, None).await?;
        let finish = async {
            if find_duplicates {
                store
                    .publish_duplicate_groups(id, std::slice::from_ref(&duplicate))
                    .await
            } else {
                store.set_status(id, JobStatus::Completed, None).await
            }
        };
        let (accepted, finished) = tokio::join!(reopened.request_cancel(id), finish);
        finished?;
        let accepted = accepted?;
        let status = store.snapshot(id).await?.unwrap().status;
        assert_eq!(
            status,
            if accepted {
                JobStatus::Cancelled
            } else {
                JobStatus::Completed
            }
        );
        assert_eq!(store.request_cancel(id).await?, accepted);
        if find_duplicates {
            assert_eq!(
                store.duplicate_group(id, &duplicate.0.id).await?.is_some(),
                !accepted
            );
        }
    }

    let duplicate_cancelled = "queue-cancel-before-publication";
    let mut candidate = job(duplicate_cancelled, 4);
    candidate.kind = JobKind::FindDuplicates;
    store.create(&candidate).await?;
    store
        .set_status(duplicate_cancelled, JobStatus::Running, None)
        .await?;
    assert!(store.request_cancel(duplicate_cancelled).await?);
    store
        .publish_duplicate_groups(duplicate_cancelled, &[duplicate])
        .await?;
    assert_eq!(
        store.snapshot(duplicate_cancelled).await?.unwrap().status,
        JobStatus::Cancelled
    );
    assert!(
        store
            .duplicate_groups(duplicate_cancelled, None, 0, 10)
            .await?
            .is_empty()
    );
    Ok(())
}

async fn move_receipt_contract(url: &str, store: &Store) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let music = directory.path().canonicalize()?;
    let original = music.join("original.flac");
    let actual = music.join("actual.flac");
    let root = "root-without-configured-sources";
    let waiting = "move-receipt-consumer";
    store.create_scoped(&job(waiting, 1), root).await?;
    std::fs::write(&original, b"original file")?;
    let observed = observe_identity(&music, "original.flac")?;
    let identity = &observed.identity;
    assert_eq!(
        store.bound_file_identity(waiting, "original.flac").await?,
        None
    );
    let saved = store
        .bind_file_observation(waiting, "original.flac", &observed)
        .await?
        .context("missing input binding")?;
    assert_eq!(&saved.identity, identity);
    assert_eq!(saved.birth, observed.birth);
    std::fs::rename(&original, &actual)?;
    assert_eq!(&observe_identity(&music, "actual.flac")?.identity, identity);
    std::fs::write(&original, b"new occupant")?;
    let replacement = observe_identity(&music, "original.flac")?;

    let id = "move-receipt";
    store.create_scoped(&job(id, 1), root).await?;
    store
        .save_intent(id, "original.flac", "physical move checkpoint")
        .await?;
    let result = JobItem {
        actual_path: "actual.flac".into(),
        status: ItemStatus::Updated,
        reason: None,
        missing: Vec::new(),
        ..item("original.flac")
    };
    store
        .put_item_observed_move_from_retaining_intent(id, &result, None, "original.flac", identity)
        .await?;
    assert!(store.file_intent(id, "original.flac").await?.is_some());
    let reopened = Store::connect(url).await?;
    let expected = reopened
        .bound_file_identity(waiting, "original.flac")
        .await?
        .unwrap();
    assert_eq!(&expected, identity);
    assert_ne!(expected, replacement.identity);
    let saved = reopened
        .bind_file_observation(waiting, "original.flac", &replacement)
        .await?
        .context("lost input binding after reopen")?;
    assert_eq!(saved.identity, expected);
    assert_eq!(saved.birth, observed.birth);
    assert_eq!(
        reopened
            .bound_file_identity(waiting, "Original.flac")
            .await?,
        None
    );
    assert_eq!(
        reopened.bound_file_identity(id, "original.flac").await?,
        None
    );
    let (first, second) = tokio::join!(
        store.bind_file_observation(waiting, "race.flac", &observed),
        reopened.bind_file_observation(waiting, "race.flac", &replacement)
    );
    let winner = first?.context("missing winning binding")?;
    let replay = second?.context("missing binding on replay")?;
    assert_eq!(winner.identity, replay.identity);
    assert_eq!(winner.birth, replay.birth);
    assert_eq!(
        reopened.bound_file_identity(waiting, "race.flac").await?,
        Some(winner.identity)
    );
    let (path, replacement_receipt) = reopened
        .file_transition(root, "original.flac", &expected)
        .await?
        .context("missing move receipt")?;
    assert_eq!(path, "actual.flac");
    assert!(replacement_receipt.is_none());
    for (root, path, identity) in [
        (root, "original.flac", &replacement.identity),
        (root, "Original.flac", identity),
        ("another-root", "original.flac", identity),
    ] {
        assert!(
            reopened
                .file_transition(root, path, identity)
                .await?
                .is_none()
        );
    }
    reopened
        .complete_intent_observed_move_from(id, &result, Some("version"), "original.flac", identity)
        .await?;
    assert_eq!(store.file_intent(id, "original.flac").await?, None);
    assert_eq!(store.items(id, 0, 1, None).await?, [result]);
    assert!(!store.is_own_output(root, "actual.flac", "version").await?);
    Ok(())
}

async fn statistics_rollback_contract(store: &Store, fixture: &mut Fixture) -> Result<()> {
    use musicdrawer::application::telemetry::Telemetry;

    let running = "statistics-rollback-running";
    let queued = "statistics-rollback-queued";
    let duplicate = "statistics-rollback-duplicates";
    let mut scan = job(duplicate, 0);
    scan.kind = JobKind::FindDuplicates;
    store.create(&job(running, 0)).await?;
    store.create(&job(queued, 0)).await?;
    store.create(&scan).await?;
    store.set_status(running, JobStatus::Running, None).await?;
    store
        .set_status(duplicate, JobStatus::Running, None)
        .await?;
    let group = duplicate_group(
        "statistics-rollback-group",
        &[DuplicateEvidence::IdenticalFile],
    );
    let groups = std::slice::from_ref(&group);
    let (block, unblock) = match fixture {
        Fixture::Sqlite(_) => (
            "CREATE TRIGGER block_statistics_finish BEFORE INSERT ON job_statistics
             WHEN NEW.finished_at IS NOT NULL BEGIN
                 SELECT RAISE(ABORT, 'statistics finish blocked');
             END;",
            "DROP TRIGGER block_statistics_finish",
        ),
        Fixture::Postgres(_) => (
            "CREATE FUNCTION block_statistics_finish() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'statistics finish blocked'; END;
             $$;
             CREATE TRIGGER block_statistics_finish BEFORE INSERT ON job_statistics
             FOR EACH ROW WHEN (NEW.finished_at IS NOT NULL) EXECUTE FUNCTION block_statistics_finish();",
            "DROP TRIGGER block_statistics_finish ON job_statistics;
             DROP FUNCTION block_statistics_finish()",
        ),
    };
    fixture.execute(block).await?;
    let outcomes = [
        store
            .set_status(running, JobStatus::Failed, Some("probe"))
            .await,
        store.request_cancel(queued).await.map(|_| ()),
        store.publish_duplicate_groups(duplicate, groups).await,
    ];
    fixture.execute(unblock).await?;
    for outcome in outcomes {
        let error = outcome.expect_err("a failed stats write must roll back the job change");
        assert!(format!("{error:#}").contains("statistics finish blocked"));
    }
    let metrics = Telemetry::new(store.clone());
    for (id, status) in [
        (running, JobStatus::Running),
        (queued, JobStatus::Queued),
        (duplicate, JobStatus::Running),
    ] {
        assert_eq!(store.snapshot(id).await?.unwrap().status, status);
        assert_eq!(metrics.snapshot(id).await?.unwrap().finished_at, None);
    }
    assert!(!store.cancel_requested(queued).await?);
    assert_eq!(store.duplicate_group(duplicate, &group.0.id).await?, None);

    store
        .set_status(running, JobStatus::Failed, Some("probe"))
        .await?;
    assert!(store.request_cancel(queued).await?);
    store.publish_duplicate_groups(duplicate, groups).await?;
    for id in [running, queued, duplicate] {
        assert!(metrics.snapshot(id).await?.unwrap().finished_at.is_some());
    }
    assert_eq!(
        store.duplicate_group(duplicate, &group.0.id).await?,
        Some(group)
    );
    Ok(())
}

fn source(id: &str, root_key: &str, directory: &str) -> Source {
    Source {
        id: id.into(),
        config: SourceConfig {
            directory: directory.into(),
            watch: true,
            actions: vec![SourceRule {
                action: SourceAction::Rename {
                    options: RenameOptions::default(),
                },
                enabled: true,
                schedules: vec![DailySchedule {
                    time: "07:30".into(),
                    timezone: "Asia/Shanghai".into(),
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        root_key: root_key.into(),
        revision: 1,
    }
}

fn source_job(id: &str, source: &Source, trigger: Trigger) -> Job {
    let mut queued = job(id, 500);
    queued.kind = JobKind::Scan;
    queued.directory = source.config.directory.clone();
    queued.origin = Some(JobOrigin {
        source_id: source.id.clone(),
        trigger,
    });
    queued
}

fn candidate(path: &str, version: &str) -> (String, String) {
    (path.into(), version.into())
}

async fn source_queue_contract(url: &str, store: &Store) -> Result<()> {
    let mut original = source("original", "library", "incoming/现场");
    let independent = source("independent", "another-library", "incoming/现场");
    let duplicate = source("duplicate", "library", "incoming/现场");
    let reopened = Store::connect(url).await?;
    assert!(store.create_folder_automation(&original).await?);
    assert!(!reopened.create_folder_automation(&duplicate).await?);
    assert!(store.create_folder_automation(&independent).await?);
    assert_eq!(store.sources_for_root("library").await?, [original.clone()]);

    let first = source("folder-race-a", "folder-race", "Inbox");
    let second = source("folder-race-b", "folder-race", "Inbox");
    let (left, right) = tokio::try_join!(
        store.create_folder_automation(&first),
        reopened.create_folder_automation(&second)
    )?;
    assert_ne!(left, right);
    assert_eq!(
        reopened.sources_for_root("folder-race").await?,
        [if left { first } else { second }]
    );

    let id = "first-watch";
    let same_path = "incoming/现场/a.flac";
    let inputs = [candidate(same_path, "old"), candidate(same_path, "v1")];
    let queued = source_job(id, &original, Trigger::Watch);
    assert!(
        store
            .enqueue_watch_scan(&original, &queued, &inputs)
            .await?
    );
    assert_eq!(store.root_key(id).await?.as_deref(), Some("library"));
    assert_eq!(reopened.get(id).await?, Some(queued.clone()));
    assert_eq!(reopened.snapshot(id).await?.unwrap().origin, queued.origin);
    assert_eq!(
        reopened.unprocessed_source_paths(id, None, 10).await?,
        [same_path]
    );
    assert_eq!(
        reopened.source_version(id, same_path).await?.as_deref(),
        Some("v1")
    );
    assert!(
        reopened
            .claim_source_page(&queued, "library", &[candidate("late.flac", "v1")])
            .await?
            .is_empty()
    );

    let stale = original.clone();
    original.config.actions = vec![SourceRule {
        action: SourceAction::Scan,
        enabled: true,
        ..Default::default()
    }];
    assert!(store.update_source(&original).await?);
    assert!(!store.update_source(&stale).await?);
    original.revision += 1;
    assert_eq!(reopened.source(&original.id).await?, Some(original.clone()));

    let post_edit = source_job("after-edit", &original, Trigger::Watch);
    assert!(
        !store
            .enqueue_watch_scan(&original, &post_edit, &inputs)
            .await?
    );
    let v2 = [candidate(same_path, "v2")];
    let mut wrong_root = original.clone();
    wrong_root.root_key = "other".into();
    for invalid in [&stale, &wrong_root] {
        assert!(!store.enqueue_watch_scan(invalid, &post_edit, &v2).await?);
        assert!(
            !store
                .start_automation(invalid, &post_edit, SourceRunMode::Incremental)
                .await?
        );
    }

    // The job insert fails after claiming v2. A fresh ID can still claim it.
    assert!(
        store
            .enqueue_watch_scan(&original, &queued, &v2)
            .await
            .is_err()
    );
    assert!(
        reopened
            .enqueue_watch_scan(&original, &post_edit, &v2)
            .await?
    );
    assert_eq!(
        store.source_version(id, same_path).await?.as_deref(),
        Some("v1")
    );
    assert_eq!(
        store
            .source_version(&post_edit.id, same_path)
            .await?
            .as_deref(),
        Some("v2")
    );

    let alternate = source_job("independent-watch", &independent, Trigger::Watch);
    assert!(
        store
            .enqueue_watch_scan(&independent, &alternate, &v2)
            .await?
    );
    let empty = source_job("empty-watch", &original, Trigger::Watch);
    assert!(!store.enqueue_watch_scan(&original, &empty, &[]).await?);
    assert!(reopened.get(&empty.id).await?.is_none());

    let stale = original.clone();
    original.config.actions[0].enabled = false;
    assert!(store.update_source(&original).await?);
    original.revision += 1;
    assert_eq!(reopened.source(&original.id).await?, Some(original.clone()));
    let disabled = source_job("disabled-watch", &original, Trigger::Watch);
    for settings in [&stale, &original] {
        assert!(
            !store
                .enqueue_watch_scan(settings, &disabled, &[candidate(same_path, "v3")])
                .await?
        );
    }
    assert!(store.get(&disabled.id).await?.is_none());
    Ok(())
}

async fn source_scan_contract(url: &str, store: &Store) -> Result<()> {
    let mut source = source("paged", "library", "");
    assert!(store.create_folder_automation(&source).await?);
    let scan = source_job("paged-scan", &source, Trigger::Manual);
    assert!(
        store
            .start_automation(&source, &scan, SourceRunMode::Incremental)
            .await?
    );
    assert_eq!(store.get(&scan.id).await?, Some(scan.clone()));

    let watch = source_job("paged-watch", &source, Trigger::Watch);
    let contested = [candidate("contested.flac", "v1")];
    let contender = Store::connect(url).await?;
    let (watch_claim, scan_claim) = tokio::join!(
        contender.enqueue_watch_scan(&source, &watch, &contested),
        store.claim_source_page(&scan, "library", &contested)
    );
    assert_eq!(watch_claim?, scan_claim?.is_empty());
    // The job retains its submitted options after an edit, and can still claim pages.
    source.config.actions[0].action = SourceAction::Scan;
    assert!(store.update_source(&source).await?);
    assert_eq!(store.get(&scan.id).await?, Some(scan.clone()));
    if store
        .source_version(&scan.id, "contested.flac")
        .await?
        .is_some()
    {
        store.put_item(&scan.id, &item("contested.flac")).await?;
    }
    let page = [candidate("z.flac", "Z"), candidate("a.flac", "A")];
    assert!(
        store
            .claim_source_page(&scan, "wrong-root", &page)
            .await?
            .is_empty()
    );
    let mut never_queued = scan.clone();
    never_queued.id = "never-queued".into();
    assert!(
        store
            .claim_source_page(&never_queued, "library", &page)
            .await?
            .is_empty()
    );
    assert_eq!(
        store.claim_source_page(&scan, "library", &page).await?,
        ["a.flac", "z.flac"]
    );
    store
        .put_item(&scan.id, &item("already-terminal.flac"))
        .await?;
    assert!(
        store
            .claim_source_page(&scan, "library", &[candidate("already-terminal.flac", "T")])
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .source_version(&scan.id, "already-terminal.flac")
            .await?,
        None
    );
    assert_eq!(
        store
            .claim_source_page(&scan, "library", &[candidate("b.flac", "B")])
            .await?,
        ["b.flac"]
    );
    let mut moved = item("a.flac");
    moved.actual_path = "z.flac".into();
    store.put_item(&scan.id, &moved).await?;
    let reopened = Store::connect(url).await?;
    assert!(reopened.has_source_item(&scan.id, "a.flac").await?);
    assert!(reopened.has_item(&scan.id, "z.flac").await?);
    assert!(!reopened.has_source_item(&scan.id, "z.flac").await?);
    assert_eq!(
        reopened.unprocessed_source_paths(&scan.id, None, 1).await?,
        ["b.flac"]
    );
    assert_eq!(
        reopened
            .unprocessed_source_paths(&scan.id, Some("b.flac"), 1)
            .await?,
        ["z.flac"]
    );
    assert!(
        reopened
            .unprocessed_source_paths(&scan.id, Some("z.flac"), 1)
            .await?
            .is_empty()
    );
    assert_eq!(
        reopened.claim_source_page(&scan, "library", &page).await?,
        ["z.flac"]
    );
    assert!(
        reopened
            .claim_source_page(&scan, "library", &[candidate("z.flac", "changed")])
            .await?
            .is_empty()
    );
    assert_eq!(
        reopened
            .source_version(&scan.id, "z.flac")
            .await?
            .as_deref(),
        Some("Z")
    );

    store.seal_automation(&scan.id).await?;
    assert!(store.delete_source(&source.id).await?);
    assert!(!store.delete_source(&source.id).await?);
    assert!(reopened.source(&source.id).await?.is_none());
    assert_eq!(
        reopened
            .claim_source_page(
                &scan,
                "library",
                &[candidate("z.flac", "Z"), candidate("new.flac", "N")]
            )
            .await?,
        ["z.flac"]
    );
    assert_eq!(reopened.get(&scan.id).await?.unwrap().origin, scan.origin);
    assert_eq!(reopened.source_version(&scan.id, "new.flac").await?, None);
    assert!(store.create_folder_automation(&source).await?);
    let reset = source_job("recreated-source", &source, Trigger::Watch);
    assert!(reopened.enqueue_watch_scan(&source, &reset, &page).await?);
    Ok(())
}

async fn own_output_contract(url: &str, store: &Store) -> Result<()> {
    let target = source("target", "output-root", "target/现场%_");
    let other_root = source("different-root", "other-output-root", "");
    assert!(store.create_folder_automation(&target).await?);
    assert!(store.create_folder_automation(&other_root).await?);
    let mover = job("output-origin", 600);
    store.create_scoped(&mover, &target.root_key).await?;
    let input = "elsewhere/source.flac";
    let output = "target/现场%_/out.flac";
    let mut moved = item(input);
    moved.actual_path = output.into();
    // A failed item can still have a verified move output.
    moved.status = ItemStatus::Failed;
    store.save_intent(&mover.id, input, "active").await?;
    store
        .complete_intent_observed(&mover.id, &moved, Some("recorded"))
        .await?;
    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.next_intent(&mover.id, None).await?, None);
    assert_eq!(reopened.items(&mover.id, 0, 10, None).await?, [moved]);
    assert!(
        reopened
            .is_own_output(&target.root_key, output, "recorded")
            .await?
    );
    assert!(
        !reopened
            .is_own_output(&target.root_key, input, "recorded")
            .await?
    );
    assert!(
        !reopened
            .is_own_output(&other_root.root_key, output, "recorded")
            .await?
    );
    let notification = source_job("output-notification", &target, Trigger::Watch);
    assert!(
        !reopened
            .enqueue_watch_scan(&target, &notification, &[candidate(output, "recorded")])
            .await?
    );
    assert!(
        reopened
            .enqueue_watch_scan(
                &target,
                &notification,
                &[candidate(output, "external-edit")]
            )
            .await?
    );

    for outside in [
        "target/现场%_X/wrong.flac",
        "target/现场XY/wrong.flac",
        "target/现场%_",
    ] {
        let mut move_out = item(outside);
        move_out.status = ItemStatus::Updated;
        store
            .complete_intent_observed(&mover.id, &move_out, Some("outside"))
            .await?;
        assert!(
            !reopened
                .is_own_output(&target.root_key, outside, "outside")
                .await?
        );
    }
    let old = job("unscoped-output", 601);
    store.create(&old).await?;
    store
        .complete_intent_observed(&old.id, &item(output), Some("unscoped"))
        .await?;
    assert!(
        !reopened
            .is_own_output(&target.root_key, output, "unscoped")
            .await?
    );

    let root_level = "root-level.flac";
    let root_job = job("root-output", 602);
    store.create_scoped(&root_job, &other_root.root_key).await?;
    let mut updated = item(root_level);
    updated.status = ItemStatus::Updated;
    store
        .complete_intent_observed(&root_job.id, &updated, Some("root"))
        .await?;
    assert!(
        reopened
            .is_own_output(&other_root.root_key, root_level, "root")
            .await?
    );
    let scan = source_job("root-watch", &other_root, Trigger::Watch);
    assert!(
        !store
            .enqueue_watch_scan(&other_root, &scan, &[candidate(root_level, "root")])
            .await?
    );
    Ok(())
}

async fn link_repair_contract(url: &str, store: &Store) -> Result<()> {
    let watched = source("repair-source", "repair-root", "Albums");
    let root = &watched.root_key;
    assert!(store.create_folder_automation(&watched).await?);
    let earlier = job("repair-a'一", 700);
    let later = job("repair-b", 701);
    let other = job("repair-0", 702);
    store.create_scoped(&earlier, root).await?;
    store.create_scoped(&later, root).await?;
    store.create_scoped(&other, "other-repair-root").await?;

    let mut pending = JobItem::failed("inbox/a.flac".into(), "album_link_pending");
    pending.actual_path = "Albums/a.flac".into();
    let second = JobItem::failed("inbox/é.flac".into(), "album_link_pending");
    for (job, item, payload, version) in [
        (&earlier, &pending, "first payload", Some("published")),
        (&earlier, &second, "second payload", None),
        (&later, &pending, "later job payload", None),
        (&other, &pending, "other root payload", None),
    ] {
        store.save_intent(&job.id, &item.path, payload).await?;
        store
            .put_item_observed_retaining_intent(&job.id, item, version)
            .await?;
    }
    let mismatch = JobItem {
        path: "inbox/without-intent.flac".into(),
        actual_path: "inbox/without-item.flac".into(),
        ..pending.clone()
    };
    store.put_item(&earlier.id, &mismatch).await?;
    store
        .save_intent(&earlier.id, &mismatch.actual_path, "unrelated intent")
        .await?;
    let failed = JobItem::failed("inbox/z.flac".into(), "album_link_failed");
    store
        .save_intent(&earlier.id, &failed.path, "different failure")
        .await?;
    store.put_item(&earlier.id, &failed).await?;

    let reopened = Store::connect(url).await?;
    assert_eq!(reopened.next_link_repair(root, None).await?, None);
    assert_eq!(
        reopened.next_intent(&earlier.id, None).await?,
        Some((pending.path.clone(), "first payload".into()))
    );
    assert_eq!(
        reopened.items(&earlier.id, 0, 1, None).await?,
        [pending.clone()]
    );
    assert!(
        reopened
            .is_own_output(root, &pending.actual_path, "published")
            .await?
    );

    store
        .set_status(&earlier.id, JobStatus::Completed, None)
        .await?;
    store
        .set_status(&later.id, JobStatus::Cancelled, None)
        .await?;
    store
        .set_status(&other.id, JobStatus::Completed, None)
        .await?;

    let mut after = None;
    for (job, path, payload) in [
        (&earlier, &pending.path, "first payload"),
        (&earlier, &second.path, "second payload"),
        (&later, &pending.path, "later job payload"),
    ] {
        assert_eq!(
            reopened.next_link_repair(root, after).await?,
            Some((job.id.clone(), path.clone(), payload.into()))
        );
        after = Some((job.id.as_str(), path.as_str()));
    }
    assert_eq!(reopened.next_link_repair(root, after).await?, None);

    let repaired = JobItem {
        status: ItemStatus::Updated,
        reason: None,
        links: vec!["Highlights/a.flac".into()],
        ..pending
    };
    let before = store.snapshot(&earlier.id).await?.unwrap();
    reopened
        .complete_intent_observed(&earlier.id, &repaired, Some("published"))
        .await?;
    assert_eq!(store.items(&earlier.id, 0, 1, None).await?, [repaired]);
    assert_eq!(
        store.next_intent(&earlier.id, None).await?,
        Some((mismatch.actual_path, "unrelated intent".into()))
    );
    let after = store.snapshot(&earlier.id).await?.unwrap();
    assert_eq!(
        (after.failed, after.updated),
        (before.failed - 1, before.updated + 1)
    );
    assert_eq!(
        store.next_link_repair(root, None).await?,
        Some((earlier.id, second.path, "second payload".into()))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_contract() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let pg_url = env::var("MUSICDRAWER_TEST_POSTGRES_URL").ok();
    let sqlite_url = format!("sqlite://{}?mode=rwc", tmp.path().join("jobs.db").display());
    let url = pg_url.as_deref().unwrap_or(&sqlite_url);
    let mut fixture = match pg_url {
        Some(_) => {
            // Keep fixture DDL on the same URL as the app, including for PgBouncer.
            let options = url.parse::<PgConnectOptions>()?.extra_float_digits(None);
            Fixture::Postgres(PgConnection::connect_with(&options).await?)
        }
        None => Fixture::Sqlite(SqliteConnection::connect(url).await?),
    };
    let store = migration_contract(url, &mut fixture).await?;
    if let Fixture::Sqlite(conn) = &mut fixture {
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(conn)
            .await?;
        assert_eq!(mode, "wal");
    }
    let mut unrelated = job("unrelated-job", -1);
    unrelated.status = JobStatus::Completed;
    store.create(&unrelated).await?;
    tag_contract(url, &store, &mut fixture).await?;
    refinement_contract(url, &store, &mut fixture).await?;
    archive_contract(url, &store).await?;
    group_albums_contract(url, &store).await?;
    archive_albums_contract(url, &store).await?;
    duplicate_contract(url, &store, &mut fixture).await?;
    managed_links_contract(url, &store).await?;
    album_directory_contract(url, &store).await?;
    album_directory_relocation_contract(&store).await?;
    item_contract(url, &store, &mut fixture).await?;
    concurrency_contract(&store).await?;
    source_queue_contract(url, &store).await?;
    source_scan_contract(url, &store).await?;
    own_output_contract(url, &store).await?;
    link_repair_contract(url, &store).await?;
    queue_contract(url, &store).await?;
    move_receipt_contract(url, &store).await?;
    statistics::contract(url, &store).await?;
    statistics_rollback_contract(&store, &mut fixture).await?;
    fixture
        .execute("UPDATE musicdrawer_migrations SET checksum = 'tampered' WHERE version = 1")
        .await?;
    let err = Store::connect(url)
        .await
        .err()
        .context("changed checksum should fail")?;
    assert!(
        format!("{err:#}").contains("migration history mismatch"),
        "{err:#}"
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_default_creation_and_memory() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let url = format!("sqlite://{}", tmp.path().join("new.db").display());
    for url in [url.as_str(), "sqlite::memory:"] {
        let store = Store::connect(url).await?;
        store.create(&job("job", 1)).await?;
        assert_eq!(store.get("job").await?.unwrap().id, "job");
    }
    Ok(())
}

#[tokio::test]
async fn postgres_startup_omits_extra_float_digits() -> Result<()> {
    use std::time::Duration;

    use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!(
        "postgres://fixture@{}/musicdrawer?sslmode=disable&application_name=storage-test",
        listener.local_addr()?
    );
    let client = tokio::spawn(async move { Store::connect(&url).await });
    let packet = timeout(Duration::from_secs(5), async {
        let (mut stream, _) = listener.accept().await?;
        let length = stream.read_u32().await?;
        assert!((9..4096).contains(&length));
        let protocol = stream.read_u32().await?;
        assert_eq!(protocol, 0x0003_0000);
        let mut params = vec![0; (length - 8) as usize];
        stream.read_exact(&mut params).await?;
        std::io::Result::Ok(params)
    })
    .await;
    client.abort();
    assert!(matches!(client.await, Err(err) if err.is_cancelled()));

    let packet = packet??;
    let params = std::str::from_utf8(&packet)?
        .strip_suffix("\0\0")
        .context("expected a terminated startup parameter list")?
        .split('\0')
        .collect::<Vec<_>>();
    assert_eq!(params.len() % 2, 0);
    let params = params
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[key, value]| (key, value))
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(params.get("user"), Some(&"fixture"));
    assert_eq!(params.get("database"), Some(&"musicdrawer"));
    assert_eq!(params.get("application_name"), Some(&"storage-test"));
    assert!(!params.contains_key("extra_float_digits"), "{params:?}");
    Ok(())
}
