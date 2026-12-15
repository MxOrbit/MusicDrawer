use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::FileErrorStage,
        inventory::FileFilter,
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, TagSelection},
        refinement::RevisionChanged,
        tagging::TagValues,
    },
    http::router,
    infrastructure::{
        audio::tagging,
        filesystem::{identity, links::Receipt},
        providers::Providers,
        storage::{ManagedLink, Store},
    },
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::runtime::Builder;
use tower::ServiceExt;

const LYRICS: &[u8] = b"[00:01.00]Test lyrics";

struct Library {
    _temp: tempfile::TempDir,
    root: PathBuf,
    url: String,
}

impl Library {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let root = parent.join("music");
        for directory in ["Inbox", "Albums", "Extras"] {
            fs::create_dir_all(root.join(directory))?;
        }
        let source = root.join("Inbox/track.wav");
        fs::write(
            &source,
            b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
              data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        )?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Song".into());
        tag.set_artist("Artist".into());
        tag.set_album("Album".into());
        tag.insert_text(ItemKey::AlbumArtist, "Artist".into());
        tag.set_track(1);
        tag.save_to_path(&source, WriteOptions::default())?;
        fs::write(source.with_extension("lrc"), LYRICS)?;
        let url = format!("sqlite://{}", parent.join("jobs.db").display());
        Ok(Self {
            _temp: temp,
            root,
            url,
        })
    }

    // Application workers are owned by this runtime. Dropping it stops them
    // before a new instance opens the same database and music directory.
    fn run<T>(&self, body: impl Future<Output = Result<T>>) -> Result<T> {
        Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(body)
    }

    fn start(&self, store: &Store) -> Result<Router> {
        Ok(router(
            Application::start(self.root.clone(), store.clone(), Providers::new()?),
            self.root.join("web"),
        ))
    }

    async fn sql(&self, statement: &'static str) -> Result<()> {
        let mut connection = SqliteConnection::connect(&self.url).await?;
        sqlx::query(statement).execute(&mut connection).await?;
        connection.close().await?;
        Ok(())
    }

    fn group_track(&self) -> Result<GroupedTrack> {
        self.run(async {
            let store = Store::connect(&self.url).await?;
            let app = self.start(&store)?;
            let id = submit(&app, group_request("Inbox/track.wav")).await?;
            let (job, item) = completed(&store, &id).await?;
            assert_eq!((job.updated, job.failed), (1, 0), "{item:?}");
            ensure!(
                item.links.len() == 1,
                "expected one managed alias: {item:?}"
            );
            Ok(GroupedTrack {
                primary: item.actual_path,
                alias: item.links[0].clone(),
                scope: store.root_key(&id).await?.context("job root scope")?,
            })
        })
    }
}

struct GroupedTrack {
    primary: String,
    alias: String,
    scope: String,
}

impl GroupedTrack {
    async fn managed_link(&self, store: &Store) -> Result<ManagedLink> {
        store
            .managed_link(&self.scope, &self.alias)
            .await?
            .context("managed alias row")
    }

    fn renamed_path(&self) -> PathBuf {
        Path::new(&self.primary).with_file_name("Renamed - Song.wav")
    }

    fn rename_request() -> Value {
        json!({
            "kind":"rename", "directory":"Albums",
            "options":{"album_template":"Renamed - {title}","loose_template":"{title}"}
        })
    }
}

fn group_request(path: &str) -> Value {
    let directory = Path::new(path)
        .parent()
        .and_then(Path::to_str)
        .unwrap_or_default();
    json!({
        "kind":"group_albums",
        "group_albums":{
            "destination":"Albums", "release_mode":"link", "additional_directory":"Extras"
        },
        "directory":directory
    })
}

async fn submit(app: &Router, body: Value) -> Result<String> {
    submit_at(app, "/api/jobs", body).await
}

async fn submit_at(app: &Router, endpoint: &str, body: Value) -> Result<String> {
    let body = post(app, endpoint, body, StatusCode::ACCEPTED).await?;
    Ok(serde_json::from_value::<Job>(body)?.id)
}

async fn post(app: &Router, endpoint: &str, body: Value, expected: StatusCode) -> Result<Value> {
    let response = app
        .clone()
        .oneshot(
            Request::post(endpoint)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))?,
        )
        .await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 64 * 1024).await?;
    ensure!(
        status == expected,
        "submit failed: {status} {}",
        String::from_utf8_lossy(&body)
    );
    Ok(serde_json::from_slice(&body)?)
}

async fn wait_for<T>(
    condition: &str,
    mut check: impl AsyncFnMut() -> Result<Option<T>>,
) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(observed) = check().await? {
                return Ok(observed);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {condition}"))?
}

async fn completed(store: &Store, id: &str) -> Result<(Job, JobItem)> {
    let job = wait_for("terminal job", async || {
        Ok(store
            .snapshot(id)
            .await?
            .filter(|job| job.status.is_terminal()))
    })
    .await?;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let rows = store.items(id, 0, 10, None).await?;
    ensure!(rows.len() == 1, "expected one terminal result: {rows:?}");
    assert_eq!(store.next_intent(id, None).await?, None);
    Ok((job, rows.into_iter().next().unwrap()))
}

#[test]
fn restart_confirms_the_published_group_folder_after_registry_write_fails() -> Result<()> {
    const SOURCE: &str = "Inbox/track.wav";
    const FOLDER: &str = "Albums/Album - Artist";
    let library = Library::new()?;
    let source = library.root.join(SOURCE);
    let folder = library.root.join(FOLDER);
    fs::create_dir(&folder)?;
    let occupied = folder.join("01 - Song.wav");
    fs::copy(&source, &occupied)?;
    let occupied_inode = fs::metadata(&occupied)?.ino();
    let target = folder.join("01 - Song (2).wav");
    let cue = library.root.join("Inbox/Album.cue");
    let cue_bytes = b"FILE \"track.wav\" WAVE\r\n  TRACK 01 AUDIO\r\n";
    fs::write(&cue, cue_bytes)?;
    let original = fs::read(&source)?;
    let inode = fs::metadata(&source)?.ino();
    let (id, scope) = library.run(async {
        let store = Store::connect(&library.url).await?;
        library
            .sql(
                "CREATE TRIGGER interrupt_album_registration BEFORE INSERT ON album_directories
             BEGIN SELECT RAISE(ABORT, 'interrupt verified album registration'); END",
            )
            .await?;
        let id = submit(&library.start(&store)?, group_request(SOURCE)).await?;
        wait_for(
            "published audio with deferred registry acknowledgement",
            async || {
                Ok((target.is_file() && store.deferred_file(&id, SOURCE).await?).then_some(()))
            },
        )
        .await?;
        assert_eq!(fs::metadata(&target)?.ino(), inode);
        assert_eq!(fs::read(&target)?, original);
        assert_eq!(fs::read(target.with_extension("lrc"))?, LYRICS);
        assert!(!source.exists());
        assert_eq!(fs::read(&cue)?, cue_bytes);
        assert!(store.items(&id, 0, 10, None).await?.is_empty());
        let Some((_, payload)) = store.next_intent(&id, None).await? else {
            anyhow::bail!("published group lost its intent");
        };
        let checkpoint: Value = serde_json::from_str(&payload)?;
        assert!(checkpoint.to_string().contains(FOLDER));
        let scope = store.root_key(&id).await?.context("job root scope")?;
        let mut connection = SqliteConnection::connect(&library.url).await?;
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM album_directories WHERE root_key = $1")
                .bind(&scope)
                .fetch_one(&mut connection)
                .await?;
        assert_eq!(count, 0);
        Ok((id, scope))
    })?;
    library.run(async {
        let store = Store::connect(&library.url).await?;
        library
            .sql("DROP TRIGGER interrupt_album_registration")
            .await?;
        let _app = library.start(&store)?;
        let (job, item) = completed(&store, &id).await?;
        assert_eq!((job.updated, job.failed), (1, 0));
        assert_eq!(fs::metadata(&target)?.ino(), inode);
        assert_eq!(fs::read(&target)?, original);
        assert_eq!(fs::read(target.with_extension("lrc"))?, LYRICS);
        assert_eq!(fs::metadata(&occupied)?.ino(), occupied_inode);
        assert_eq!(fs::read(&occupied)?, original);
        assert!(!folder.join("01 - Song (3).wav").exists());
        assert_eq!(
            fs::read(folder.join("Album.cue"))?,
            b"FILE \"01 - Song (2).wav\" WAVE\r\n  TRACK 01 AUDIO\r\n"
        );
        assert_eq!(item.links.len(), 1);
        assert_eq!(fs::canonicalize(library.root.join(&item.links[0]))?, target);
        let mut connection = SqliteConnection::connect(&library.url).await?;
        let directories: Vec<String> =
            sqlx::query_scalar("SELECT directory FROM album_directories WHERE root_key = $1")
                .bind(&scope)
                .fetch_all(&mut connection)
                .await?;
        assert_eq!(directories, [FOLDER]);
        Ok(())
    })
}

#[test]
fn group_input_evidence_survives_failed_promotion_cancellation_restart_and_history_expiry()
-> Result<()> {
    let library = Library::new()?;
    let album = library.root.join("Albums/Album - Artist");
    let song = album.join("01 - Song.wav");
    fs::write(
        library.root.join("Inbox/list.cue"),
        b"FILE track.wav WAVE\n",
    )?;
    fs::write(library.root.join("Inbox/notes.txt"), b"original note")?;
    let (id, inode) = library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("CREATE TRIGGER fail_promotion BEFORE INSERT ON album_work WHEN NEW.kind='group_albums'
            BEGIN SELECT RAISE(ABORT, 'failed promotion'); END").await?;
        let app = library.start(&store)?;
        let id = submit(&app, group_request("Inbox/track.wav")).await?;
        wait_for("promotion failed after audio publication", async || {
            let job = store.snapshot(&id).await?.context("job")?;
            Ok((job.updated == 1 && job.failure.is_some_and(|failure| failure.message.contains("failed promotion"))).then_some(()))
        }).await?;
        post(&app, &format!("/api/jobs/{id}/cancel"), Value::Null, StatusCode::ACCEPTED).await?;
        wait_for("cancel after failed promotion", async || {
            Ok((store.snapshot(&id).await?.context("job")?.status == JobStatus::Cancelled).then_some(()))
        }).await?;
        let key = store.root_key(&id).await?.context("job root")?;
        assert!(store.album_work(&key, "group_inputs", "Inbox", "Albums").await?.is_some());
        assert!(store.next_album_work(&key, "group_albums", None).await?.is_none());
        library.sql("DROP TRIGGER fail_promotion").await?;
        Ok((id, fs::metadata(&song)?.ino()))
    })?;
    library.run(async {
        let store = Store::connect(&library.url).await?;
        let mut connection = SqliteConnection::connect(&library.url).await?;
        sqlx::query("DELETE FROM jobs WHERE id = $1")
            .bind(&id)
            .execute(&mut connection)
            .await?;
        assert!(store.snapshot(&id).await?.is_none());
        let app = library.start(&store)?;
        let retry = submit(&app, group_request("Inbox/track.wav")).await?;
        let (job, item) = completed(&store, &retry).await?;
        assert_eq!((job.updated, job.failed), (1, 0));
        assert_eq!(item.reason.as_deref(), Some("album_attachments_recovered"));
        assert_eq!(fs::metadata(&song)?.ino(), inode);
        assert_eq!(
            fs::read(album.join("list.cue"))?,
            b"FILE \"01 - Song.wav\" WAVE\n"
        );
        assert_eq!(fs::read(album.join("notes.txt"))?, b"original note");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM album_work")
                .fetch_one(&mut connection)
                .await?,
            0
        );
        Ok(())
    })
}

#[test]
fn group_replays_a_published_sheet_after_losing_its_database_acknowledgement() -> Result<()> {
    let library = Library::new()?;
    let cue = library.root.join("Inbox/list.cue");
    fs::write(&cue, b"FILE \"track.wav\" WAVE\n")?;
    let album = library.root.join("Albums/Album - Artist");
    let published = album.join("list.cue");
    let (id, inode) = library.run(async {
        let store = Store::connect(&library.url).await?;
        library
            .sql(
                "CREATE TRIGGER lose_cue_ack BEFORE UPDATE ON album_work
                 WHEN OLD.kind = 'group_albums' AND instr(NEW.payload, '\"Published\"') > 0
                 BEGIN SELECT RAISE(ABORT, 'interrupt CUE publication'); END",
            )
            .await?;
        let id = submit(&library.start(&store)?, group_request("Inbox/track.wav")).await?;
        wait_for("publication followed by SQLite rollback", async || {
            let job = store.snapshot(&id).await?.context("job")?;
            Ok((published.exists() && job.failure.is_some()).then_some(()))
        })
        .await?;
        assert!(cue.is_file());
        assert_eq!(fs::read(&published)?, b"FILE \"01 - Song.wav\" WAVE\n");
        Ok((id, fs::metadata(&published)?.ino()))
    })?;
    library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("DROP TRIGGER lose_cue_ack").await?;
        let _app = library.start(&store)?;
        let (job, item) = completed(&store, &id).await?;
        assert_eq!((job.updated, job.failed), (1, 0));
        assert_eq!(item.links.len(), 1);
        assert!(!cue.exists());
        assert_eq!(fs::metadata(&published)?.ino(), inode);
        assert_eq!(fs::read(&published)?, b"FILE \"01 - Song.wav\" WAVE\n");
        assert_eq!(fs::read_dir(&album)?.count(), 3);
        assert_eq!(fs::read_dir(library.root.join("Inbox"))?.count(), 0);
        let key = store.root_key(&id).await?.context("root key")?;
        assert!(
            store
                .next_album_work(&key, "group_albums", None)
                .await?
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn restart_rechecks_unstarted_secondaries_and_replays_a_published_copy() -> Result<()> {
    const SOURCE: &str = "Inbox/track.wav";
    const PRIMARY: &str = "Albums/Album/01 - Song.wav";
    const SECONDARY: &str = "Albums/Collection/Song.wav";
    for (mode, published, reason, stage) in [
        ("link", false, "album_link_conflict", FileErrorStage::Link),
        ("copy", false, "album_copy_conflict", FileErrorStage::Copy),
        ("copy", true, "", FileErrorStage::Copy),
    ] {
        let library = Library::new()?;
        let mut tags = Id3v2Tag::new();
        tags.set_title("Song".into());
        tags.set_album("Album\0Collection".into());
        tags.set_track(1);
        tags.insert_user_text(
            "MusicBrainz Album Id".into(),
            [
                "00000000-0000-4000-8000-000000000001",
                "00000000-0000-4000-8000-000000000002",
            ]
            .join("\0"),
        );
        tags.save_to_path(library.root.join(SOURCE), WriteOptions::default())?;
        let original = fs::read(library.root.join(SOURCE))?;
        let primary = library.root.join(PRIMARY);
        let secondary = library.root.join(SECONDARY);
        let inode = fs::metadata(library.root.join(SOURCE))?.ino();
        let (id, copy_inode) = library.run(async {
            let store = Store::connect(&library.url).await?;
            library
                .sql(if published {
                    "CREATE TRIGGER reject_primary_album_ack BEFORE INSERT ON album_directories
                     WHEN NEW.release_key = 'mb:00000000-0000-4000-8000-000000000002'
                     BEGIN SELECT RAISE(ABORT, 'interrupt after the copy'); END"
                } else {
                    "CREATE TRIGGER reject_primary_album_ack BEFORE INSERT ON album_directories
                     BEGIN SELECT RAISE(ABORT, 'interrupt before the secondary'); END"
                })
                .await?;
            let id = submit(
                &library.start(&store)?,
                json!({"kind":"group_albums","directory":"Inbox",
                    "group_albums":{"destination":"Albums","release_mode":mode}}),
            )
            .await?;
            wait_for(
                "moved primary and unacknowledged album registration",
                async || {
                    Ok(
                        (primary.is_file() && store.deferred_file(&id, SOURCE).await?)
                            .then_some(()),
                    )
                },
            )
            .await?;
            assert_eq!(secondary.exists(), published);
            let copy_inode = published
                .then(|| fs::metadata(&secondary).map(|meta| meta.ino()))
                .transpose()?;
            assert!(store.next_intent(&id, None).await?.is_some());
            Ok((id, copy_inode))
        })?;

        let occupied = secondary.parent().context("secondary folder")?;
        fs::create_dir_all(occupied)?;
        let foreign = occupied.join("other track.wav");
        fs::write(&foreign, &original)?;
        let mut tags = Id3v2Tag::new();
        tags.set_title("Other track".into());
        tags.set_album("Collection".into());
        tags.insert_user_text(
            "MusicBrainz Album Id".into(),
            "00000000-0000-4000-8000-000000000003".into(),
        );
        tags.save_to_path(&foreign, WriteOptions::default())?;
        let foreign_bytes = fs::read(&foreign)?;

        library.run(async {
            let store = Store::connect(&library.url).await?;
            library.sql("DROP TRIGGER reject_primary_album_ack").await?;
            let _app = library.start(&store)?;
            let (job, item) = completed(&store, &id).await?;
            assert_eq!(item.actual_path, PRIMARY);
            let scope = store.root_key(&id).await?.context("job root scope")?;
            let rows = store
                .job_files(&scope, &id, &FileFilter::default(), 0, 10)
                .await?;
            let details = store
                .job_file_details(&scope, &id, &rows[0].id)
                .await?
                .context("secondary details")?;
            assert!(item.links.is_empty());
            if let Some(copy_inode) = copy_inode {
                assert_eq!((job.updated, job.failed), (1, 0), "{item:?}");
                assert!(details.file_errors.is_empty());
                assert_eq!(details.copies, [SECONDARY]);
                assert_eq!(fs::metadata(&secondary)?.ino(), copy_inode);
                assert_eq!(fs::read(&secondary)?, original);
                assert_eq!(fs::read(secondary.with_extension("lrc"))?, LYRICS);
                assert_eq!(fs::read_dir(occupied)?.count(), 3);
            } else {
                assert_eq!((job.updated, job.failed), (0, 1), "{item:?}");
                assert_eq!(item.reason.as_deref(), Some(reason));
                assert_eq!(details.file_errors[0].stage, stage);
                assert!(details.file_errors[0].message.contains("Album folder"));
                assert!(details.copies.is_empty());
                assert_eq!(fs::read_dir(occupied)?.count(), 1);
            }
            assert_eq!(fs::metadata(&primary)?.ino(), inode);
            assert_eq!(fs::read(&primary)?, original);
            assert_eq!(fs::read(primary.with_extension("lrc"))?, LYRICS);
            assert_eq!(fs::read(&foreign)?, foreign_bytes);
            assert_eq!(fs::read_dir(library.root.join("Albums"))?.count(), 2);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn cancellation_does_not_claim_an_identical_external_file_before_copy_starts() -> Result<()> {
    const SOURCE: &str = "Inbox/track.wav";
    const PRIMARY: &str = "Albums/Album/01 - Song.wav";
    const COPY: &str = "Albums/Collection/Song.wav";
    let library = Library::new()?;
    let mut tags = Id3v2Tag::new();
    tags.set_title("Song".into());
    tags.set_album("Album\0Collection".into());
    tags.set_track(1);
    tags.insert_user_text(
        "MusicBrainz Album Id".into(),
        [
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-000000000002",
        ]
        .join("\0"),
    );
    tags.save_to_path(library.root.join(SOURCE), WriteOptions::default())?;
    let primary = library.root.join(PRIMARY);
    let foreign = library.root.join(COPY);
    let (id, inode) = library.run(async {
        let store = Store::connect(&library.url).await?;
        library
            .sql(
                "CREATE TRIGGER stop_before_copy BEFORE INSERT ON album_directories
             WHEN NEW.directory = 'Albums/Album'
             BEGIN SELECT RAISE(ABORT, 'pause primary registration before copying'); END",
            )
            .await?;
        let app = library.start(&store)?;
        let id = submit(
            &app,
            json!({
                "kind":"group_albums","directory":"Inbox",
                "group_albums":{"destination":"Albums","release_mode":"copy"}
            }),
        )
        .await?;
        wait_for("paused primary registration", async || {
            Ok((primary.is_file() && store.deferred_file(&id, SOURCE).await?).then_some(()))
        })
        .await?;
        assert!(!foreign.parent().unwrap().exists());
        fs::create_dir(foreign.parent().unwrap())?;
        fs::copy(&primary, &foreign)?;
        fs::copy(primary.with_extension("lrc"), foreign.with_extension("lrc"))?;
        let inode = fs::metadata(&foreign)?.ino();
        post(
            &app,
            &format!("/api/jobs/{id}/cancel"),
            json!({}),
            StatusCode::ACCEPTED,
        )
        .await?;
        wait_for("cancelled before starting copy", async || {
            Ok(store
                .snapshot(&id)
                .await?
                .filter(|job| job.status == JobStatus::Cancelled))
        })
        .await?;
        assert!(store.next_intent(&id, None).await?.is_some());
        Ok((id, inode))
    })?;
    library.run(async {
        library.sql("DROP TRIGGER stop_before_copy").await?;
        let store = Store::connect(&library.url).await?;
        let _app = library.start(&store)?;
        wait_for("primary registration repair", async || {
            Ok(store.next_intent(&id, None).await?.is_none().then_some(()))
        })
        .await?;
        let scope = store.root_key(&id).await?.context("job root scope")?;
        let rows = store
            .job_files(&scope, &id, &FileFilter::default(), 0, 10)
            .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].result.actual_path, PRIMARY);
        assert!(rows[0].result.copies.is_empty());
        assert!(store.inventory_path(&scope, COPY).await?.is_none());
        assert!(
            store
                .album_by_path(&scope, "albums/collection")
                .await?
                .is_none()
        );
        assert_eq!(fs::metadata(&foreign)?.ino(), inode);
        assert_eq!(fs::read(&foreign)?, fs::read(&primary)?);
        assert_eq!(fs::read(foreign.with_extension("lrc"))?, LYRICS);
        Ok(())
    })
}

#[test]
fn cancelled_group_recovers_a_published_copy_without_creating_missing_copies() -> Result<()> {
    const PRIMARY: &str = "Albums/Album/01 - Song.wav";
    const COPY: &str = "Albums/Collection/Song.wav";
    const COPY_ID: &str = "mb:00000000-0000-4000-8000-000000000002";
    for in_place in [false, true] {
        let library = Library::new()?;
        let source = library.root.join("Inbox/track.wav");
        let mut tags = Id3v2Tag::new();
        tags.set_title("Song".into());
        tags.set_album("Album\0Collection\0Third".into());
        tags.set_track(1);
        tags.insert_user_text(
            "MusicBrainz Album Id".into(),
            [
                "00000000-0000-4000-8000-000000000001",
                "00000000-0000-4000-8000-000000000002",
                "00000000-0000-4000-8000-000000000003",
            ]
            .join("\0"),
        );
        tags.save_to_path(&source, WriteOptions::default())?;
        let original = fs::read(&source)?;
        let primary_inode = fs::metadata(&source)?.ino();
        let copy = library.root.join(COPY);
        let unstarted = library.root.join("Albums/Third");
        let (id, copy_inode, lyric_inode) = library.run(async {
            let store = Store::connect(&library.url).await?;
            let app = library.start(&store)?;
            if in_place {
                let first = submit(
                    &app,
                    json!({"kind":"group_albums","directory":"Inbox",
                           "group_albums":{"destination":"Albums","release_mode":"first"}}),
                )
                .await?;
                assert_eq!(completed(&store, &first).await?.1.actual_path, PRIMARY);
            }
            library.sql(
                "CREATE TRIGGER interrupt_copy_inventory BEFORE INSERT ON inventory_files
                 WHEN NEW.path = 'Albums/Collection/Song.wav'
                 BEGIN SELECT RAISE(ABORT, 'interrupt published copy inventory acknowledgement'); END",
            ).await?;
            let id = submit(
                &app,
                json!({"kind":"group_albums",
                       "directory":if in_place { "Albums/Album" } else { "Inbox" },
                       "group_albums":{"destination":"Albums","release_mode":"copy"}}),
            ).await?;
            let input = if in_place { PRIMARY } else { "Inbox/track.wav" };
            wait_for("published copy and failed inventory acknowledgement", async || {
                Ok((copy.is_file() && store.deferred_file(&id, input).await?).then_some(()))
            }).await?;
            let copy_inode = fs::metadata(&copy)?.ino();
            let lyric_inode = fs::metadata(copy.with_extension("lrc"))?.ino();
            assert!(!unstarted.exists());

            post(&app, &format!("/api/jobs/{id}/cancel"), json!({}), StatusCode::ACCEPTED).await?;
            wait_for("cancelled job", async || {
                Ok(store.snapshot(&id).await?.filter(|job| job.status == JobStatus::Cancelled))
            }).await?;
            assert!(store.next_intent(&id, None).await?.is_some());
            assert!(!unstarted.exists());
            Ok((id, copy_inode, lyric_inode))
        })?;
        library.run(async {
            let store = Store::connect(&library.url).await?;
            library.sql("DROP TRIGGER interrupt_copy_inventory").await?;
            let _app = library.start(&store)?;
            wait_for("terminal copy receipt", async || {
                Ok(store.next_intent(&id, None).await?.is_none().then_some(()))
            })
            .await?;
            let job = store.snapshot(&id).await?.context("cancelled job")?;
            assert_eq!(job.status, JobStatus::Cancelled);
            assert_eq!((job.updated, job.failed), (1, 0));
            let scope = store.root_key(&id).await?.context("job root scope")?;
            let rows = store
                .job_files(&scope, &id, &FileFilter::default(), 0, 10)
                .await?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].result.actual_path, PRIMARY);
            assert_eq!(rows[0].result.copies, [COPY]);
            let copy_record = store
                .inventory_path(&scope, COPY)
                .await?
                .context("published copy in inventory")?;
            assert_ne!(rows[0].file_id.as_deref(), Some(copy_record.id.as_str()));
            let registration = store
                .album_by_key(&scope, "Albums", COPY_ID)
                .await?
                .context("secondary copy registry receipt")?;
            assert_eq!(registration.directory, "Albums/Collection");
            assert_eq!(
                fs::metadata(library.root.join(PRIMARY))?.ino(),
                primary_inode
            );
            assert_eq!(fs::symlink_metadata(&copy)?.ino(), copy_inode);
            assert_eq!(fs::metadata(copy.with_extension("lrc"))?.ino(), lyric_inode);
            assert_eq!(fs::read(&copy)?, original);
            assert_eq!(fs::read(copy.with_extension("lrc"))?, LYRICS);
            assert!(!unstarted.exists());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn restart_acknowledges_published_manual_edits_without_rewriting_the_album_track() -> Result<()> {
    let library = Library::new()?;
    let track = library.group_track()?;
    let primary = library.root.join(&track.primary);
    let alias = library.root.join(&track.alias);
    let alias_inode = fs::symlink_metadata(&alias)?.ino();
    let (id, inode, file_id) = library.run(async {
        let store = Store::connect(&library.url).await?;
        let app = library.start(&store)?;
        let before = tagging::inspect_edit(&library.root, &track.primary)?;
        let file_id = store
            .inventory_path(&track.scope, &track.primary)
            .await?
            .context("inventory file before edit")?
            .id;
        let preview = post(
            &app,
            "/api/refinement/preview",
            json!({
                "kind":"single_file", "file_id":file_id, "revision":before.revision,
                "patch":{"set":{"title":"Edited title"},"clear":["artist"]}
            }),
            StatusCode::OK,
        )
        .await?;
        library
            .sql(
                "CREATE TRIGGER interrupt_edit_ack BEFORE INSERT ON job_items
            WHEN (SELECT kind FROM jobs WHERE id = NEW.job_id) = 'refine'
            BEGIN SELECT RAISE(ABORT, 'interrupt after tag replacement'); END",
            )
            .await?;
        let id = submit_at(
            &app,
            "/api/refinement/jobs",
            json!({"confirmation_id":preview["confirmation_id"]}),
        )
        .await?;
        let inode = wait_for("published tag replacement", async || {
            let live = match tagging::inspect_edit(&library.root, &track.primary) {
                Ok(live) => live,
                Err(error) if error.is::<RevisionChanged>() => return Ok(None),
                Err(error) => return Err(error),
            };
            Ok(
                (live.tags.title.as_deref() == Some("Edited title") && live.tags.artist.is_none())
                    .then_some(fs::metadata(&primary)?.ino()),
            )
        })
        .await?;
        assert!(store.file_intent(&id, &track.primary).await?.is_some());
        assert!(store.items(&id, 0, 10, None).await?.is_empty());
        Ok((id, inode, file_id))
    })?;
    library.run(async {
        library.sql("DROP TRIGGER interrupt_edit_ack").await?;
        let store = Store::connect(&library.url).await?;
        let _app = library.start(&store)?;
        let (job, item) = completed(&store, &id).await?;
        assert_eq!(
            (job.updated, job.failed, job.skipped),
            (1, 0, 0),
            "{item:?}"
        );
        assert_eq!(item.actual_path, track.primary);
        assert_eq!(fs::metadata(&alias)?.ino(), inode);
        assert_eq!(fs::symlink_metadata(&alias)?.ino(), alias_inode);
        assert_eq!(fs::read(primary.with_extension("lrc"))?, LYRICS);
        let record = store
            .inventory_file(&track.scope, &file_id)
            .await?
            .context("inventory file after replay")?;
        assert_eq!(record.path, track.primary);
        let media = record.media.context("live tags")?;
        assert_eq!(media.title.as_deref(), Some("Edited title"));
        assert!(media.artist.is_none());
        Ok(())
    })
}

#[test]
fn tag_replacement_preserves_alias_inode_and_regroup_refreshes_receipt() -> Result<()> {
    let library = Library::new()?;
    let track = library.group_track()?;
    let primary = library.root.join(&track.primary);
    let alias = library.root.join(&track.alias);
    let old_target_inode = fs::metadata(&primary)?.ino();
    let alias_inode = fs::symlink_metadata(&alias)?.ino();
    let alias_target = fs::read_link(&alias)?;

    library.run(async {
        let store = Store::connect(&library.url).await?;
        // Seed the production checkpoint created after provider lookup. The
        // reopened worker performs the real tag write without a network fixture.
        let job = Job {
            id: "prepared-tag".into(),
            kind: JobKind::Tag,
            directory: "Albums".into(),
            options: Default::default(),
            tagging: Default::default(),
            archive: None,
            duplicates: None,
            archive_albums: None,
            archive_music: None,
            group_albums: None,
            origin: None,
            trigger: Default::default(),
            watch_batch: None,
            trigger_count: 1,
            can_resume: false,
            selected_count: Some(1),
            revision: 0,
            selection: Some(TagSelection::Paths {
                paths: vec![track.primary.clone()],
            }),
            created_at: 1,
            status: JobStatus::Running,
            updated: 0,
            unchanged: 0,
            skipped: 0,
            failed: 0,
            missing_tags: 0,
            reason: None,
            failure: None,
        };
        let values = TagValues {
            recording_id: Some("12345678-1234-4234-8234-1234567890ab".into()),
            ..Default::default()
        };
        let expected = identity(&library.root, &track.primary)?;
        let tagging::Plan::Write(intent) =
            tagging::plan(&library.root, &track.primary, &expected, &values, false)?
        else {
            anyhow::bail!("expected a planned tag write");
        };
        let file = store
            .inventory_path(&track.scope, &track.primary)
            .await?
            .context("tag fixture inventory")?;
        store
            .create_inventory_job(&job, &track.scope, &[file.id])
            .await?;
        store
            .save_intent(&job.id, &track.primary, &serde_json::to_string(&intent)?)
            .await?;

        let app = library.start(&store)?;
        let (_, tagged) = completed(&store, &job.id).await?;
        assert_eq!(tagged.status, ItemStatus::Updated, "{tagged:?}");
        assert_ne!(fs::metadata(&primary)?.ino(), old_target_inode);
        assert_eq!(fs::symlink_metadata(&alias)?.ino(), alias_inode);
        assert_eq!(fs::read_link(&alias)?, alias_target);
        assert_eq!(fs::read(&alias)?, fs::read(&primary)?);
        assert_eq!(fs::read(primary.with_extension("lrc"))?, LYRICS);

        let id = submit(&app, group_request(&track.primary)).await?;
        let (_, item) = completed(&store, &id).await?;
        assert_eq!(item.status, ItemStatus::Unchanged, "{item:?}");
        assert_eq!(item.links, std::slice::from_ref(&track.alias));
        assert_eq!(fs::symlink_metadata(&alias)?.ino(), alias_inode);
        let receipt: Receipt = serde_json::from_str(&track.managed_link(&store).await?.receipt)?;
        assert_eq!(
            receipt.target_identity(),
            &identity(&library.root, &track.primary)?
        );
        Ok(())
    })
}

#[test]
fn moving_primary_preserves_and_reports_a_user_file_at_the_managed_alias() -> Result<()> {
    let library = Library::new()?;
    let track = library.group_track()?;
    let primary = library.root.join(&track.primary);
    let alias = library.root.join(&track.alias);
    let original = fs::read(&primary)?;
    fs::remove_file(&alias)?;
    fs::write(&alias, b"user audio at the former alias path")?;
    let foreign_inode = fs::symlink_metadata(&alias)?.ino();

    library.run(async {
        let store = Store::connect(&library.url).await?;
        track.managed_link(&store).await?;
        let id = submit(&library.start(&store)?, GroupedTrack::rename_request()).await?;
        let (job, item) = completed(&store, &id).await?;
        assert_eq!((job.updated, job.failed), (0, 1), "{item:?}");
        assert_eq!(item.reason.as_deref(), Some("album_link_conflict"));
        assert_eq!(Path::new(&item.actual_path), track.renamed_path());
        assert!(item.links.is_empty());
        assert!(!primary.exists());
        let renamed = library.root.join(track.renamed_path());
        assert_eq!(fs::read(&renamed)?, original);
        assert_eq!(fs::read(renamed.with_extension("lrc"))?, LYRICS);
        assert_eq!(fs::read(&alias)?, b"user audio at the former alias path");
        let metadata = fs::symlink_metadata(&alias)?;
        assert!(metadata.is_file());
        assert_eq!(metadata.ino(), foreign_inode);
        assert!(
            store
                .managed_link(&track.scope, &track.alias)
                .await?
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn restart_repairs_terminal_job_after_retarget_was_published_before_receipt() -> Result<()> {
    let library = Library::new()?;
    let track = library.group_track()?;
    let primary = library.root.join(&track.primary);
    let alias = library.root.join(&track.alias);
    let renamed = library.root.join(track.renamed_path());
    let original = fs::read(&primary)?;
    let old_relative = fs::read_link(&alias)?;

    let id = library.run(async {
        let store = Store::connect(&library.url).await?;
        // Leave the physical rename intent in SQLite after moving audio and LRC.
        library
            .sql(
                "CREATE TRIGGER interrupt_checkpoint BEFORE UPDATE OF payload ON file_intents
                     WHEN NEW.payload IS DISTINCT FROM OLD.payload
                     BEGIN SELECT RAISE(ABORT, 'interrupt after physical move'); END",
            )
            .await?;
        let id = submit(&library.start(&store)?, GroupedTrack::rename_request()).await?;
        wait_for("audio and LRC move", async || {
            Ok((renamed.is_file() && renamed.with_extension("lrc").is_file()).then_some(()))
        })
        .await?;
        assert_eq!(fs::read_link(&alias)?, old_relative);
        assert!(
            !alias.exists(),
            "old link should be dangling at the checkpoint"
        );
        assert!(store.next_intent(&id, None).await?.is_some());
        assert!(store.items(&id, 0, 10, None).await?.is_empty());
        Ok(id)
    })?;

    let published_inode = library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("DROP TRIGGER interrupt_checkpoint").await?;
        // Permit the exchange, then fail the DB update that would adopt its receipt.
        library
            .sql(
                "CREATE TRIGGER interrupt_receipt BEFORE UPDATE ON managed_links
                     BEGIN SELECT RAISE(ABORT, 'interrupt after link exchange'); END",
            )
            .await?;
        let _app = library.start(&store)?;
        wait_for("published retarget", async || {
            Ok((alias.canonicalize().ok().as_ref() == Some(&renamed)).then_some(()))
        })
        .await?;
        assert_eq!(track.managed_link(&store).await?.target_path, track.primary);
        assert!(store.next_intent(&id, None).await?.is_some());
        assert!(store.items(&id, 0, 10, None).await?.is_empty());
        Ok(fs::symlink_metadata(&alias)?.ino())
    })?;

    library.run(async {
        let store = Store::connect(&library.url).await?;
        let pending = JobItem {
            actual_path: track.renamed_path().to_string_lossy().into_owned(),
            ..JobItem::failed(track.primary.clone(), "album_link_pending")
        }
        .with_file_error(
            FileErrorStage::Link,
            "Fixture: link reconciliation pending".into(),
        );
        // Persist the outcome of a prolonged link I/O failure using the real
        // checkpoint from the interrupted publication above.
        store
            .put_item_observed_retaining_intent(&id, &pending, None)
            .await?;
        store.set_status(&id, JobStatus::Completed, None).await?;
        let checkpoint = store
            .next_intent(&id, None)
            .await?
            .context("pending link intent")?;
        assert_eq!(checkpoint.0, track.primary);

        // The trigger still denies adoption of this link but leaves this
        // independent queued scan and its item writes available.
        fs::write(library.root.join("Inbox/independent.wav"), &original)?;
        let scan = submit(
            &library.start(&store)?,
            json!({"kind":"scan","directory":"Inbox"}),
        )
        .await?;
        let (scan_job, scanned) = completed(&store, &scan).await?;
        assert_eq!((scan_job.updated, scan_job.failed), (1, 0), "{scanned:?}");
        assert_eq!(scanned.path, "Inbox/independent.wav");
        let job = store.snapshot(&id).await?.context("pending job")?;
        assert_eq!(job.status, JobStatus::Completed);
        assert_eq!((job.updated, job.failed), (0, 1));
        let items = store.items(&id, 0, 10, None).await?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, pending.path);
        assert_eq!(items[0].actual_path, pending.actual_path);
        assert_eq!(items[0].status, pending.status);
        assert_eq!(items[0].reason, pending.reason);
        let rows = store
            .job_files(&track.scope, &id, &FileFilter::default(), 0, 10)
            .await?;
        let details = store
            .job_file_details(&track.scope, &id, &rows[0].id)
            .await?;
        assert_eq!(
            details.as_ref().map(|details| &details.file_errors),
            pending.details.as_ref().map(|details| &details.file_errors)
        );
        assert_eq!(store.next_intent(&id, None).await?, Some(checkpoint));
        assert_eq!(track.managed_link(&store).await?.target_path, track.primary);
        Ok(())
    })?;

    library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("DROP TRIGGER interrupt_receipt").await?;
        let _app = library.start(&store)?;
        wait_for("startup repair to clear terminal link intent", async || {
            Ok(store.next_intent(&id, None).await?.is_none().then_some(()))
        })
        .await?;
        let (job, item) = completed(&store, &id).await?;
        assert_eq!(
            (job.updated, job.unchanged, job.skipped, job.failed),
            (1, 0, 0, 0)
        );
        assert_eq!(item.path, track.primary);
        assert_eq!(Path::new(&item.actual_path), track.renamed_path());
        assert_eq!(item.reason, None);
        assert_eq!(item.links, std::slice::from_ref(&track.alias));
        let rows = store
            .job_files(
                &track.scope,
                &id,
                &FileFilter {
                    include_normal: true,
                    ..FileFilter::default()
                },
                0,
                10,
            )
            .await?;
        let details = store
            .job_file_details(&track.scope, &id, &rows[0].id)
            .await?;
        assert!(
            details
                .context("reconciled link row")?
                .file_errors
                .is_empty()
        );
        assert!(!primary.exists());
        assert!(!primary.with_extension("lrc").exists());
        assert_eq!(fs::read(&renamed)?, original);
        assert_eq!(fs::read(renamed.with_extension("lrc"))?, LYRICS);
        assert_eq!(fs::symlink_metadata(&alias)?.ino(), published_inode);
        assert!(fs::read_link(&alias)?.is_relative());
        assert_eq!(alias.canonicalize()?, renamed);
        let row = track.managed_link(&store).await?;
        assert_eq!(row.target_path, item.actual_path);
        let receipt: Receipt = serde_json::from_str(&row.receipt)?;
        assert_eq!(
            receipt.target_identity(),
            &identity(&library.root, &row.target_path)?
        );
        assert_eq!(fs::read_dir(library.root.join("Extras"))?.count(), 1);
        Ok(())
    })
}
