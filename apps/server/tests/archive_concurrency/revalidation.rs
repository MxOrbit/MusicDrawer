use std::{
    fs,
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use axum::{
    http::{Method, StatusCode},
    response::IntoResponse,
};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::{
    inventory::FileScanResult,
    jobs::{ItemStatus, Job, JobStatus},
    refinement::RefinementFile,
    stats::Provider,
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, sqlite::SqliteConnectOptions};
use tokio::sync::Semaphore;

use super::{DATE_TEMPLATE, OTHER_RELEASE, RELEASE, fixture::*, row};

const INPUT: &str = "Inbox/Source/song.wav";
const PEER: &str = "Library/Record (2004-03-15)/other.wav";
const NEW_DATE: &str = "2012-07-12";

struct Lookup {
    server: CatalogServer,
    resume: Arc<Semaphore>,
}

impl Lookup {
    async fn start(new_title: &'static str) -> Result<Self> {
        let resume = Arc::new(Semaphore::new(0));
        let server = CatalogServer::bind({
            let resume = resume.clone();
            move |uri, attempt| {
                let resume = resume.clone();
                async move {
                    let path = request_path(&uri);
                    if path == mb_path(RELEASE) {
                        if attempt == 1 {
                            return cooldown("2");
                        }
                        resume.acquire().await.unwrap().forget();
                        return mb_release(RELEASE, "Record", ALBUM_ARTIST, Some(DATE));
                    }
                    if path == mb_path(OTHER_RELEASE) {
                        return mb_release(OTHER_RELEASE, new_title, ALBUM_ARTIST, Some(NEW_DATE));
                    }
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        })
        .await?;
        Ok(Self { server, resume })
    }

    async fn park_archive(&self, fixture: &Fixture) -> Result<Job> {
        let job = fixture
            .enqueue("Inbox", "Library", DATE_TEMPLATE, &["musicbrainz"])
            .await?;
        eventually("archive's MusicBrainz cooldown", || async {
            let stats = fixture.stats(&job.id).await?;
            ensure!(
                stats.finished_at.is_none(),
                "archive ended early: {stats:?}"
            );
            Ok(stats
                .provider_waiting
                .iter()
                .any(|wait| wait.provider == Provider::Musicbrainz && wait.count == 1)
                .then_some(()))
        })
        .await?;
        Ok(job)
    }

    fn queried_new_release(&self) -> bool {
        self.server
            .requests()
            .iter()
            .any(|uri| request_path(uri) == mb_path(OTHER_RELEASE))
    }
}

fn replace_release_in_place(path: &Path) -> Result<Audio> {
    let file = fs::OpenOptions::new().write(true).open(path)?;
    let before = file.metadata()?;
    let bytes = fs::read(path)?;
    let offset = bytes
        .windows(RELEASE.len())
        .position(|slice| slice == RELEASE.as_bytes())
        .context("missing MusicBrainz Album Id in the native WAV tag")?;
    file.write_all_at(OTHER_RELEASE.as_bytes(), offset as u64)?;
    file.set_modified(before.modified()?)?;
    let after = file.metadata()?;
    assert_eq!(before.ino(), after.ino());
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified()?, after.modified()?);
    assert_ne!(
        (before.ctime(), before.ctime_nsec()),
        (after.ctime(), after.ctime_nsec())
    );
    drop(file);
    Audio::read(path)
}

async fn locked_merge(fixture: &Fixture, first: &str) -> Result<(fs::File, Job, Value)> {
    let mut db = SqliteConnectOptions::new()
        .filename(fixture.root.with_file_name("jobs.sqlite"))
        .read_only(true)
        .connect()
        .await?;

    let lock = fs::File::open(fixture.root.join("Library/Record"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = fixture
        .enqueue("Inbox", "Library", "{album}", &["musicbrainz"])
        .await?;
    eventually("merge waiting on the locked destination", || async {
        let stats = fixture.stats(&job.id).await?;
        ensure!(
            stats.finished_at.is_none(),
            "archive ended early: {stats:?}"
        );
        Ok((stats.file_waiting.count > 0 || !stats.work_waiting.is_empty()).then_some(()))
    })
    .await?;
    let payload: String = sqlx::query_scalar(
        "SELECT payload FROM album_work WHERE kind = 'archive_albums'
         AND source_path = 'Inbox/Source' AND target_path = 'Library/Record'",
    )
    .fetch_one(&mut db)
    .await?;
    let journal: Value = serde_json::from_str(&payload)?;
    assert_eq!(journal["owner"], job.id);
    let intent = &journal["audio"][first]["intent"];
    assert!(intent.is_object(), "{journal}");
    Ok((lock, job, intent.clone()))
}

#[tokio::test]
async fn unpublished_first_move_rechecks_the_only_release_id_on_the_second_track() -> Result<()> {
    const FIRST: &str = "Inbox/Source/01.wav";
    const SECOND: &str = "Inbox/Source/02.wav";
    let server =
        CatalogServer::bind(|_, _| async { StatusCode::NOT_FOUND.into_response() }).await?;
    let fixture = Fixture::new(&server).await?;
    let first = fixture.root.join(FIRST);
    let second = fixture.root.join(SECOND);
    let destination = fixture.root.join("Library/Record");
    let peer = destination.join("peer.wav");
    let original = track(&first, "Record", Some(ALBUM_ARTIST), Some(DATE), None)?;
    let with_id = |path: &Path| {
        track(
            path,
            "Record",
            Some(ALBUM_ARTIST),
            Some(DATE),
            Some(RELEASE),
        )
    };
    let second_before = with_id(&second)?;
    let original_peer = with_id(&peer)?;
    let (lock, job, _) = locked_merge(&fixture, FIRST).await?;
    assert_eq!(Audio::read(&first)?, original);
    assert_eq!(Audio::read(&second)?, second_before);
    assert_eq!(fs::read_dir(&destination)?.count(), 1);
    let edited = replace_release_in_place(&second)?;
    flock(&lock, FlockOperation::Unlock)?;

    let finished = fixture.finish(&job.id, JobStatus::Completed).await?;
    let rows = fixture.items(&job.id).await?;
    assert_eq!(Audio::read(&peer)?, original_peer);
    assert_eq!(fs::read_dir(&destination)?.count(), 1, "{rows:?}");
    assert_eq!(finished.updated, 2, "{rows:?}");
    assert_eq!(rows.len(), 2);
    for (source, name, audio) in [(FIRST, "01.wav", original), (SECOND, "02.wav", edited)] {
        let result = &row(&rows, source)?.result;
        let target = format!("Library/Record - Album Artist/{name}");
        assert_eq!(result.status, ItemStatus::Updated);
        assert_eq!(result.actual_path, target);
        assert_eq!(Audio::read(&fixture.root.join(&target))?, audio);
        assert!(!fixture.root.join(source).exists());
    }
    assert!(server.requests().is_empty());
    Ok(())
}

fn mp3_track(path: &Path, release: Option<&str>) -> Result<Audio> {
    let mut frame = [0u8; 104];
    frame[..28].copy_from_slice(&[
        0xff, 0xfb, 0x10, 0xc4, 0, 3, 0xc0, 0, 1, 0xa4, 0, 0, 0, 0x20, 0, 0, 0x34, 0x80, 0, 0, 4,
        b'L', b'A', b'M', b'E', b'4', b'.', b'1',
    ]);
    fs::write(path, frame.repeat(10))?;
    let mut tags = Tag::new(TagType::Id3v2);
    tags.set_title("Song".into());
    tags.set_artist(TRACK_ARTIST.into());
    tags.set_album("Record".into());
    tags.insert_text(ItemKey::AlbumArtist, ALBUM_ARTIST.into());
    tags.set_track(1);
    tags.set_disk(1);
    let mut id3 = Id3v2Tag::from(tags);
    if let Some(release) = release {
        id3.insert_user_text("MusicBrainz Album Id".into(), release.into());
    }
    id3.save_to_path(path, WriteOptions::default())?;
    Audio::read(path)
}

enum ChangedRelease {
    SecondTrack,
    DestinationPeer,
}

#[tokio::test]
async fn private_shared_lyric_stage_rechecks_the_second_tracks_only_release_id() -> Result<()> {
    staged_shared_lyrics(ChangedRelease::SecondTrack).await
}

#[tokio::test]
async fn private_shared_lyric_stage_rechecks_the_destination_release() -> Result<()> {
    staged_shared_lyrics(ChangedRelease::DestinationPeer).await
}

async fn staged_shared_lyrics(change: ChangedRelease) -> Result<()> {
    const FIRST: &str = "Inbox/Source/01.mp3";
    const SECOND: &str = "Inbox/Source/01.wav";
    const LYRICS: &[u8] = b"[00:00.00]shared";
    let server =
        CatalogServer::bind(|_, _| async { StatusCode::NOT_FOUND.into_response() }).await?;
    let fixture = Fixture::new(&server).await?;
    let source = fixture.root.join("Inbox/Source");
    let destination = fixture.root.join("Library/Record");
    let peer = destination.join("peer.wav");
    let first = fixture.root.join(FIRST);
    let second = fixture.root.join(SECOND);
    let mut second_audio = track(&second, "Record", Some(ALBUM_ARTIST), None, Some(RELEASE))?;
    let mut peer_audio = track(&peer, "Record", Some(ALBUM_ARTIST), None, Some(RELEASE))?;
    let first_release = match change {
        ChangedRelease::SecondTrack => None,
        ChangedRelease::DestinationPeer => Some(RELEASE),
    };
    let first_audio = mp3_track(&first, first_release)?;
    let original_lrc = source.join("01.lrc");
    fs::write(&original_lrc, LYRICS)?;

    let (lock, job, intent) = locked_merge(&fixture, FIRST).await?;
    let merge = &intent["movement"]["merge"];
    let stage_name = merge["shared"]["stage"]
        .as_str()
        .context("shared lyric stage")?;
    assert!(stage_name.starts_with(".musicdrawer-merge-"));
    let stage = source.join(stage_name);
    let stage_inode = fs::metadata(&stage)?.ino();
    assert_eq!(merge["proof"]["identity"]["inode"], stage_inode);
    assert_ne!(stage_inode, fs::metadata(&original_lrc)?.ino());
    assert_eq!(fs::read(&stage)?, LYRICS);
    assert_eq!(fs::read(&original_lrc)?, LYRICS);
    assert_eq!(Audio::read(&first)?, first_audio);
    assert_eq!(Audio::read(&second)?, second_audio);
    assert_eq!(fs::read_dir(&destination)?.count(), 1);
    match change {
        ChangedRelease::SecondTrack => second_audio = replace_release_in_place(&second)?,
        ChangedRelease::DestinationPeer => peer_audio = replace_release_in_place(&peer)?,
    }
    flock(&lock, FlockOperation::Unlock)?;

    let finished = fixture.finish(&job.id, JobStatus::Completed).await?;
    let rows = fixture.items(&job.id).await?;
    assert_eq!(Audio::read(&peer)?, peer_audio);
    assert_eq!(fs::read_dir(&destination)?.count(), 1, "{rows:?}");
    assert_eq!(finished.updated, 2, "{rows:?}");
    assert_eq!(rows.len(), 2);
    let new_folder = fixture.root.join("Library/Record - Album Artist");
    for (input, expected) in [(FIRST, first_audio), (SECOND, second_audio)] {
        let result = &row(&rows, input)?.result;
        assert_eq!(result.status, ItemStatus::Updated);
        let audio = fixture.root.join(&result.actual_path);
        assert_eq!(audio.parent(), Some(new_folder.as_path()), "{result:?}");
        assert_eq!(Audio::read(&audio)?, expected);
        assert_eq!(fs::read(audio.with_extension("lrc"))?, LYRICS);
        assert!(!fixture.root.join(input).exists());
    }
    assert!(!stage.try_exists()?);
    assert!(!new_folder.join(stage_name).try_exists()?);
    assert!(!original_lrc.try_exists()?);
    assert!(server.requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn restored_mtime_edit_during_cooldown_cannot_merge_into_the_old_release() -> Result<()> {
    let lookup = Lookup::start("Record").await?;
    let fixture = Fixture::new(&lookup.server).await?;
    let path = fixture.root.join(INPUT);
    track(&path, "Record", Some(ALBUM_ARTIST), None, Some(RELEASE))?;
    let peer = fixture.root.join(PEER);
    let original_peer = track(
        &peer,
        "Record",
        Some(ALBUM_ARTIST),
        Some(DATE),
        Some(RELEASE),
    )?;
    let job = lookup.park_archive(&fixture).await?;
    let edited = replace_release_in_place(&path)?;
    lookup.resume.add_permits(1);

    fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(Audio::read(&peer)?, original_peer);
    assert_eq!(fs::read_dir(peer.parent().unwrap())?.count(), 1);
    let rows = fixture.items(&job.id).await?;
    let result = &row(&rows, INPUT)?.result;
    if result.status == ItemStatus::Updated {
        assert!(
            lookup.queried_new_release(),
            "{:?}",
            lookup.server.requests()
        );
        assert_eq!(result.actual_path, "Library/Record (2012-07-12)/song.wav");
        assert_eq!(
            Audio::read(&fixture.root.join(&result.actual_path))?,
            edited
        );
        assert!(!path.exists());
    } else {
        assert!(matches!(
            result.status,
            ItemStatus::Skipped | ItemStatus::Failed
        ));
        assert!(result.reason.is_some(), "{result:?}");
        assert_eq!(Audio::read(&path)?, edited);
    }
    Ok(())
}

async fn editor_file(fixture: &Fixture, id: &str) -> Result<RefinementFile> {
    fixture
        .request(
            Method::GET,
            &format!("/api/refinement/files?file_id={id}"),
            None,
            StatusCode::OK,
        )
        .await
}

#[tokio::test]
async fn single_file_edit_finishes_during_lookup_and_archive_uses_the_edited_release() -> Result<()>
{
    const TITLE: &str = "Edited Album";
    const TARGET: &str = "Library/Edited Album (2012-07-12)/song.wav";
    let lookup = Lookup::start(TITLE).await?;
    let fixture = Fixture::new(&lookup.server).await?;
    let path = fixture.root.join(INPUT);
    let before = track(&path, "Record", Some(ALBUM_ARTIST), None, Some(RELEASE))?;
    let scan: FileScanResult = fixture
        .request(
            Method::POST,
            "/api/library/scan-file",
            Some(json!({"path": INPUT})),
            StatusCode::OK,
        )
        .await?;
    let id = scan
        .file
        .context("scan did not return an inventory row")?
        .id;
    let archive = lookup.park_archive(&fixture).await?;
    let current = editor_file(&fixture, &id).await?;
    let preview: Value = fixture
        .request(
            Method::POST,
            "/api/refinement/preview",
            Some(json!({
                "kind": "single_file", "file_id": id, "revision": current.revision,
                "patch": {"set": {"album": TITLE, "release_id": OTHER_RELEASE}}
            })),
            StatusCode::OK,
        )
        .await?;
    assert_eq!(preview["target_count"], 1);
    let manual: Job = fixture
        .request(
            Method::POST,
            "/api/refinement/jobs",
            Some(json!({"confirmation_id": preview["confirmation_id"]})),
            StatusCode::ACCEPTED,
        )
        .await?;
    let finished = eventually("single-file edit before releasing the lookup", || async {
        let status = fixture.job(&archive.id).await?.status;
        ensure!(
            status == JobStatus::Running,
            "archive ended first: {status:?}"
        );
        let editor = fixture.job(&manual.id).await?;
        Ok(editor.status.is_terminal().then_some(editor))
    })
    .await?;
    assert_eq!(finished.status, JobStatus::Completed);
    assert_eq!(finished.updated, 1);
    let edited = Audio::read(&path)?;
    assert_ne!(edited, before);
    let current = editor_file(&fixture, &id).await?;
    assert_eq!(current.path, INPUT);
    assert_eq!(current.tags.album.as_deref(), Some(TITLE));
    assert_eq!(current.tags.release_id.as_deref(), Some(OTHER_RELEASE));
    let live = fixture.stats(&archive.id).await?;
    assert!(live.finished_at.is_none());
    assert!(live.providers.iter().any(|provider| {
        provider.provider == Provider::Musicbrainz
            && provider.rate_limited == 1
            && provider.failures == 0
    }));
    lookup.resume.add_permits(1);

    let finished = fixture.finish(&archive.id, JobStatus::Completed).await?;
    let rows = fixture.items(&archive.id).await?;
    assert_eq!(finished.updated, 1, "{rows:?}");
    let archived = row(&rows, INPUT)?;
    assert_eq!(archived.file_id.as_deref(), Some(id.as_str()));
    assert_eq!(archived.result.actual_path, TARGET);
    assert!(
        lookup.queried_new_release(),
        "{:?}",
        lookup.server.requests()
    );
    assert_eq!(Audio::read(&fixture.root.join(TARGET))?, edited);
    assert_eq!(editor_file(&fixture, &id).await?.path, TARGET);
    assert!(!path.exists());
    Ok(())
}
