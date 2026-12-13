use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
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
        diagnostics::{FileErrorStage, JobFileDetails},
        inventory::{FileResult, JobFile},
        jobs::{ItemStatus, Job, JobKind, JobStatus},
        sources::{JobOrigin, Source, Trigger},
        stats::{JobStatistics, WorkWaitReason},
    },
    http::router,
    infrastructure::{
        filesystem::{identity, links},
        monitor,
        providers::Providers,
        storage::Store,
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::{runtime::Builder, time::Instant};
use tower::ServiceExt;

#[path = "archive_merge/recovery.rs"]
mod archive_merge;

const RELEASE_ID: &str = "87654321-1234-4abc-8abc-123456789012";
const RELEASE_KEY: &str = "mb:87654321-1234-4abc-8abc-123456789012";
const MULTIDISC: &str = "Inbox/Imports/Unsorted Release";
const DISC_ONE: &str = "Inbox/Imports/Unsorted Release/CD1/one.wav";
const DISC_TWO: &str = "Inbox/Imports/Unsorted Release/Disc 2/two.wav";
const ARCHIVED: &str = "Inbox/Archived/Album Artist/Record";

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
        for directory in ["Inbox/Archived", "Grouped", "Extras"] {
            fs::create_dir_all(root.join(directory))?;
        }
        let url = format!("sqlite://{}", parent.join("jobs.db").display());
        Ok(Self {
            _temp: temp,
            root,
            url,
        })
    }

    fn start(&self, store: &Store) -> Result<Router> {
        Ok(router(
            Application::start(self.root.clone(), store.clone(), Providers::new()?),
            self.root.join("web"),
        ))
    }

    fn run<T>(&self, body: impl Future<Output = Result<T>>) -> Result<T> {
        // Shutting down the runtime stops the worker before SQLite is reopened.
        Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(body)
    }

    async fn sql(&self, statement: &'static str) -> Result<()> {
        let mut connection = SqliteConnection::connect(&self.url).await?;
        sqlx::raw_sql(statement).execute(&mut connection).await?;
        connection.close().await?;
        Ok(())
    }

    fn seed_multidisc(&self) -> Result<()> {
        write_track(&self.root.join(DISC_ONE), "One", 1)?;
        write_track(&self.root.join(DISC_TWO), "Two", 2)?;
        Ok(())
    }
}

fn write_track(path: &Path, title: &str, disc: u32) -> Result<()> {
    // RIFF PCM, mono at 8 kHz with eight silent samples.
    const WAV: &[u8; 60] =
        b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
        data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    fs::create_dir_all(path.parent().context("track parent")?)?;
    fs::write(path, WAV)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist("Track Artist".into());
    tag.set_album("Record".into());
    tag.insert_text(ItemKey::AlbumArtist, "Album Artist".into());
    tag.set_disk(disc);
    tag.set_track(1);
    let mut id3 = Id3v2Tag::from(tag);
    id3.insert_user_text("MusicBrainz Album Id".into(), RELEASE_ID.into());
    id3.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn archive_options() -> Value {
    json!({"destination":"Inbox/Archived", "directory_template":"{album_artist}/{album}"})
}

fn archive_action() -> Value {
    json!({"kind":"archive_albums", "archive_albums":archive_options()})
}

async fn request<T: DeserializeOwned>(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    expected: StatusCode,
) -> Result<T> {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))?,
        )
        .await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    ensure!(
        status == expected,
        "{method} {path}: {status} {}",
        String::from_utf8_lossy(&bytes)
    );
    if bytes.is_empty() {
        return Ok(serde_json::from_value(Value::Null)?);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn submit(app: &Router, body: Value) -> Result<Job> {
    request(app, "POST", "/api/jobs", body, StatusCode::ACCEPTED).await
}

async fn wait_for<T>(
    description: &str,
    mut check: impl AsyncFnMut() -> Result<Option<T>>,
) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(value) = check().await? {
                return Ok(value);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {description}"))?
}

async fn job_items(app: &Router, id: &str) -> Result<Vec<FileResult>> {
    let rows: Vec<JobFile> = request(
        app,
        "GET",
        &format!("/api/jobs/{id}/items?include_unchanged=true"),
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    Ok(rows.into_iter().map(|row| row.result).collect())
}

async fn job_item_details(app: &Router, id: &str, path: &str) -> Result<(String, JobFileDetails)> {
    let (row_id, details) = job_item_details_json(app, id, path).await?;
    Ok((row_id, serde_json::from_value(details)?))
}

async fn job_item_details_json(app: &Router, id: &str, path: &str) -> Result<(String, Value)> {
    let url = format!("/api/jobs/{id}/items");
    let rows: Vec<JobFile> = request(
        app,
        "GET",
        &format!("{url}?include_unchanged=true"),
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    let row = rows
        .iter()
        .find(|row| row.result.path == path)
        .context("archive result row")?;
    let details = request(
        app,
        "GET",
        &format!("{url}/{}/details", row.id),
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    Ok((row.id.clone(), details))
}

async fn completed(app: &Router, id: &str) -> Result<(Job, Vec<FileResult>)> {
    let path = format!("/api/jobs/{id}");
    let job: Job = wait_for("completed job", async || {
        let job: Job = request(app, "GET", &path, Value::Null, StatusCode::OK).await?;
        Ok(job.status.is_terminal().then_some(job))
    })
    .await?;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    Ok((job, job_items(app, id).await?))
}

async fn source_run(
    app: &Router,
    source: &Source,
    operation: &str,
) -> Result<(Job, Vec<FileResult>)> {
    let path = format!("/api/sources/{}/{operation}", source.id);
    let queued: Job = request(app, "POST", &path, Value::Null, StatusCode::ACCEPTED).await?;
    assert_eq!(
        queued.origin,
        Some(JobOrigin {
            source_id: source.id.clone(),
            trigger: Trigger::Manual,
            batch_id: None,
        })
    );
    completed(app, &queued.id).await
}

fn assert_updated(job: &Job, items: &[FileResult], expected: &[(&str, &str)]) {
    assert_eq!(job.kind, JobKind::ArchiveAlbums);
    assert_eq!(
        (job.updated as usize, job.unchanged, job.skipped, job.failed),
        (expected.len(), 0, 0, 0),
        "{items:?}"
    );
    assert_eq!(items.len(), expected.len(), "{items:?}");
    for (path, actual_path) in expected {
        let item = items
            .iter()
            .find(|item| item.path == *path)
            .expect("result for each album member");
        assert_eq!(item.actual_path, *actual_path);
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(item.reason, None);
    }
}

#[tokio::test]
async fn active_archive_retries_the_published_alias_checkpoint_until_receipt_is_saved() -> Result<()>
{
    let library = Library::new()?;
    write_track(&library.root.join("Inbox/input.wav"), "One", 1)?;
    let store = Store::connect(&library.url).await?;
    let app = library.start(&store)?;
    let grouped = submit(
        &app,
        json!({
            "kind":"group_albums", "directory":"Inbox",
            "group_albums":{"destination":"Grouped", "release_mode":"link", "additional_directory":"Extras"}
        }),
    ).await?;
    let (grouped, items) = completed(&app, &grouped.id).await?;
    assert_eq!((grouped.updated, grouped.failed), (1, 0), "{items:?}");
    let [item] = items.as_slice() else {
        anyhow::bail!("expected one grouped track: {items:?}");
    };
    let [alias] = item.links.as_slice() else {
        anyhow::bail!("expected one managed alias: {item:?}");
    };
    let old_track = &item.actual_path;
    let (album, filename) = old_track
        .rsplit_once('/')
        .context("grouped album directory")?;
    let target = format!("{ARCHIVED}/{filename}");
    let alias_path = library.root.join(alias);
    let target_path = library.root.join(&target);
    let key = store.root_key(&grouped.id).await?.context("root scope")?;
    let prior = store
        .managed_link(&key, alias)
        .await?
        .context("initial alias receipt")?;
    assert_eq!(prior.target_path, *old_track);

    library
        .sql(
            "CREATE TRIGGER block_active_archive_receipt BEFORE UPDATE ON managed_links
         WHEN NEW.target_path LIKE 'Inbox/Archived/%'
         BEGIN SELECT RAISE(ABORT, 'block active archive receipt'); END;",
        )
        .await?;
    let queued = submit(
        &app,
        json!({"kind":"archive_albums", "directory":"Grouped", "archive_albums":archive_options()}),
    )
    .await?;
    let stats_path = format!("/api/jobs/{}/stats", queued.id);
    let (deadline, diagnostic) = wait_for("active album reconciliation", async || {
        let stats: JobStatistics =
            request(&app, "GET", &stats_path, Value::Null, StatusCode::OK).await?;
        let Some(wait) = stats
            .work_waiting
            .iter()
            .find(|wait| wait.reason == WorkWaitReason::Reconciling)
        else {
            return Ok(None);
        };
        assert_eq!(wait.count, 1);
        let [path] = wait.paths.as_slice() else {
            anyhow::bail!("expected exactly one waiting album: {wait:?}");
        };
        assert_eq!(path.path, album);
        let diagnostic = path
            .diagnostic
            .clone()
            .context("missing reconciliation diagnostic for archive")?;
        Ok(store
            .earliest_deferred(&queued.id)
            .await?
            .map(|due| (due, diagnostic)))
    })
    .await?;
    assert_eq!(diagnostic.stage, FileErrorStage::Link);
    assert!(diagnostic.message.contains(alias), "{diagnostic:?}");
    assert!(diagnostic.message.contains(&target), "{diagnostic:?}");
    assert!(
        diagnostic.message.contains("block active archive receipt"),
        "{diagnostic:?}"
    );
    assert_eq!(alias_path.canonicalize()?, target_path);
    let alias_inode = fs::symlink_metadata(&alias_path)?.ino();
    let checkpoint = store
        .file_intent(&queued.id, old_track)
        .await?
        .context("saved member link checkpoint")?;
    let payload: Value = serde_json::from_str(&checkpoint)?;
    let intent: links::Intent = serde_json::from_value(payload["album_links"]["current"].clone())?;
    assert!(intent.may_have_published());

    // Observe a second scheduled attempt while the receipt remains blocked.
    wait_for(
        "retry of the blocked receipt while the task is active",
        async || {
            let job = store
                .snapshot(&queued.id)
                .await?
                .context("queued archive job")?;
            assert_eq!(job.status, JobStatus::Running, "{job:?}");
            Ok(store
                .earliest_deferred(&queued.id)
                .await?
                .filter(|next| *next > deadline))
        },
    )
    .await?;
    assert_eq!(
        store.file_intent(&queued.id, old_track).await?.as_deref(),
        Some(checkpoint.as_str())
    );
    assert_eq!(store.managed_link(&key, alias).await?, Some(prior));
    assert_eq!(fs::symlink_metadata(&alias_path)?.ino(), alias_inode);
    assert!(job_items(&app, &queued.id).await?.is_empty());

    library
        .sql("DROP TRIGGER block_active_archive_receipt")
        .await?;
    let (job, rows) = completed(&app, &queued.id).await?;
    assert_updated(&job, &rows, &[(old_track, &target)]);
    assert_eq!(rows[0].links, item.links);
    assert!(
        job_item_details(&app, &job.id, old_track)
            .await?
            .1
            .file_errors
            .is_empty()
    );
    assert_eq!(alias_path.canonicalize()?, target_path);
    assert_eq!(fs::symlink_metadata(&alias_path)?.ino(), alias_inode);
    let saved = store
        .managed_link(&key, alias)
        .await?
        .context("recovered alias receipt")?;
    assert_eq!(saved.target_path, target);
    assert!(links::verify(
        &library.root,
        &serde_json::from_str(&saved.receipt)?,
        &target,
        &identity(&library.root, &target)?
    )?);
    assert_eq!(store.next_intent(&job.id, None).await?, None);
    assert_eq!(store.next_archive_group(&job.id, None).await?, None);
    let stats: JobStatistics =
        request(&app, "GET", &stats_path, Value::Null, StatusCode::OK).await?;
    assert!(stats.work_waiting.is_empty(), "{stats:?}");
    Ok(())
}

#[test]
fn restart_acknowledges_directory_rename_and_managed_alias_once() -> Result<()> {
    let library = Library::new()?;
    let input = "Inbox/input.wav";
    write_track(&library.root.join(input), "One", 1)?;

    let (old_track, alias, root_key) = library.run(async {
        let store = Store::connect(&library.url).await?;
        let app = library.start(&store)?;
        let grouping = submit(&app, json!({
            "kind":"group_albums", "directory":"Inbox",
            "group_albums":{"destination":"Grouped", "release_mode":"link", "additional_directory":"Extras"}
        })).await?;
        let (job, items) = completed(&app, &grouping.id).await?;
        assert_eq!((job.updated, job.failed), (1, 0), "{items:?}");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].links.len(), 1);
        Ok((items[0].actual_path.clone(), items[0].links[0].clone(), store.root_key(&job.id).await?.context("root scope")?))
    })?;
    let old_album = Path::new(&old_track)
        .parent()
        .context("grouped album directory")?;
    let old_album_path = library.root.join(old_album);
    let second_track = old_album.join("extra.wav");
    write_track(&library.root.join(&second_track), "Two", 1)?;
    fs::write(
        library.root.join(&old_track).with_extension("lrc"),
        b"[00:01.00]One",
    )?;
    fs::write(old_album_path.join("booklet.txt"), b"original booklet")?;
    let album_inode = fs::metadata(&old_album_path)?.ino();
    let new_album_path = library.root.join(ARCHIVED);
    let target_neighbor = new_album_path.with_file_name("User Collection");
    fs::create_dir_all(&target_neighbor)?;
    fs::write(
        target_neighbor.join("keep.txt"),
        b"foreign destination sibling",
    )?;
    let target_neighbor_inode = fs::metadata(&target_neighbor)?.ino();
    let new_track = Path::new(ARCHIVED).join(
        Path::new(&old_track)
            .file_name()
            .context("grouped basename")?,
    );
    let new_second_track = Path::new(ARCHIVED).join("extra.wav");
    let original_first = fs::read(library.root.join(&old_track))?;
    let original_second = fs::read(library.root.join(&second_track))?;
    let old_album = old_album.to_str().context("grouped relative path")?;

    let alias_path = library.root.join(&alias);
    let full_new_track = library.root.join(&new_track);
    let (id, published_alias_inode) = library.run(async {
        let store = Store::connect(&library.url).await?;
        let previous = store.managed_link(&root_key, &alias).await?.context("initial alias receipt")?;
        library.sql(
            "CREATE TRIGGER fail_archive_item BEFORE INSERT ON job_items
             WHEN (SELECT kind FROM jobs WHERE id = NEW.job_id) = 'archive_albums'
             BEGIN SELECT RAISE(ABORT, 'interrupt archive item acknowledgment'); END;
             CREATE TRIGGER fail_archive_receipt BEFORE UPDATE ON managed_links
             BEGIN SELECT RAISE(ABORT, 'interrupt archive link acknowledgment'); END;"
        ).await?;
        let app = library.start(&store)?;
        let queued = submit(&app, json!({"kind":"archive_albums", "directory":"Grouped", "archive_albums":archive_options()})).await?;
        wait_for("directory rename and published alias awaiting acknowledgment", async || {
            Ok((alias_path.canonicalize().ok().as_ref() == Some(&full_new_track)).then_some(()))
        }).await?;
        assert!(!old_album_path.exists());
        assert!(store.archive_group_intent(&queued.id, old_album).await?.is_some());
        assert!(store.next_intent(&queued.id, None).await?.is_some());
        assert!(store.archive_inputs_sealed(&queued.id).await?);
        assert!(job_items(&app, &queued.id).await?.is_empty());
        assert_eq!(store.managed_link(&root_key, &alias).await?, Some(previous));
        assert_eq!(fs::metadata(&new_album_path)?.ino(), album_inode);
        assert_eq!(fs::read(library.root.join(&new_track))?, original_first);
        assert_eq!(fs::read(library.root.join(&new_second_track))?, original_second);
        assert_eq!(fs::read(new_album_path.join("booklet.txt"))?, b"original booklet");
        Ok((queued.id, fs::symlink_metadata(&alias_path)?.ino()))
    })?;

    // Another process can reuse the exact old directory while the worker is down.
    fs::create_dir(&old_album_path)?;
    fs::write(
        library.root.join(&old_track),
        b"foreign replacement at original track path",
    )?;
    let foreign_source_inode = fs::metadata(&old_album_path)?.ino();
    library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("DROP TRIGGER fail_archive_receipt").await?;
        let app = library.start(&store)?;
        wait_for(
            "alias receipt recorded while item writes remain blocked",
            async || {
                Ok(store
                    .managed_link(&root_key, &alias)
                    .await?
                    .filter(|link| Path::new(&link.target_path) == new_track))
            },
        )
        .await?;
        assert!(job_items(&app, &id).await?.is_empty());
        assert!(store.archive_group_intent(&id, old_album).await?.is_some());
        assert_eq!(
            fs::symlink_metadata(&alias_path)?.ino(),
            published_alias_inode
        );
        Ok(())
    })?;

    let settled = library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("DROP TRIGGER fail_archive_item").await?;
        let app = library.start(&store)?;
        let (job, items) = completed(&app, &id).await?;
        assert_updated(
            &job,
            &items,
            &[
                (&old_track, new_track.to_str().context("new track path")?),
                (
                    second_track.to_str().context("second source path")?,
                    new_second_track.to_str().context("second target path")?,
                ),
            ],
        );
        assert_eq!(store.next_archive_group(&id, None).await?, None);
        assert_eq!(store.next_intent(&id, None).await?, None);
        assert_eq!(
            store
                .album_by_key(&root_key, "Grouped", RELEASE_KEY)
                .await?,
            None
        );
        assert_eq!(
            store
                .album_by_key(&root_key, "Inbox/Archived", RELEASE_KEY)
                .await?
                .map(|album| album.directory)
                .as_deref(),
            Some(ARCHIVED)
        );
        let link = store
            .managed_link(&root_key, &alias)
            .await?
            .context("recovered alias receipt")?;
        assert_eq!(Path::new(&link.target_path), new_track);
        let receipt: musicdrawer::infrastructure::filesystem::links::Receipt =
            serde_json::from_str(&link.receipt)?;
        assert_eq!(
            receipt.target_identity(),
            &identity(&library.root, &link.target_path)?
        );
        assert!(fs::read_link(&alias_path)?.is_relative());
        assert_eq!(alias_path.canonicalize()?, full_new_track);
        Ok((job, items))
    })?;

    library.run(async {
        let store = Store::connect(&library.url).await?;
        let app = library.start(&store)?;
        let scan = submit(&app, json!({"kind":"scan", "directory":ARCHIVED})).await?;
        let (scan, _) = completed(&app, &scan.id).await?;
        assert_eq!((scan.unchanged, scan.failed), (2, 0));
        assert_eq!(completed(&app, &id).await?, settled);
        assert_eq!(store.next_archive_group(&id, None).await?, None);
        assert_eq!(fs::metadata(&new_album_path)?.ino(), album_inode);
        assert_eq!(fs::metadata(&old_album_path)?.ino(), foreign_source_inode);
        assert_eq!(fs::metadata(&target_neighbor)?.ino(), target_neighbor_inode);
        assert_eq!(
            fs::read(library.root.join(&old_track))?,
            b"foreign replacement at original track path"
        );
        assert_eq!(
            fs::read(target_neighbor.join("keep.txt"))?,
            b"foreign destination sibling"
        );
        assert_eq!(fs::read(library.root.join(&new_track))?, original_first);
        assert_eq!(
            fs::read(library.root.join(&new_second_track))?,
            original_second
        );
        assert_eq!(
            fs::read(library.root.join(new_track.with_extension("lrc")))?,
            b"[00:01.00]One"
        );
        assert_eq!(
            fs::symlink_metadata(&alias_path)?.ino(),
            published_alias_inode
        );
        Ok(())
    })
}

#[tokio::test]
async fn source_sweep_moves_complete_nested_release_but_preserves_discs_outside_scope() -> Result<()>
{
    let library = Library::new()?;
    library.seed_multidisc()?;
    let store = Store::connect(&library.url).await?;
    let app = library.start(&store)?;
    let original = [
        fs::read(library.root.join(DISC_ONE))?,
        fs::read(library.root.join(DISC_TWO))?,
    ];
    let scoped: Source = request(
        &app,
        "POST",
        "/api/sources",
        json!({
            "directory":format!("{MULTIDISC}/CD1"), "grace_seconds":0,
            "actions":[{"action":archive_action()}],
        }),
        StatusCode::CREATED,
    )
    .await?;
    let (job, rows) = source_run(&app, &scoped, "run/archive_albums").await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (0, 1, 0),
        "{rows:?}"
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, DISC_ONE);
    assert_eq!(rows[0].status, ItemStatus::Skipped);
    assert_eq!(rows[0].reason.as_deref(), Some("album_partial_selection"));
    assert_eq!(fs::read(library.root.join(DISC_ONE))?, original[0]);
    assert_eq!(fs::read(library.root.join(DISC_TWO))?, original[1]);
    assert!(!library.root.join(ARCHIVED).exists());

    let full: Source = request(
        &app,
        "POST",
        "/api/sources",
        json!({
            "directory":"Inbox/Imports", "grace_seconds":0,
            "actions":[{"action":archive_action()}],
        }),
        StatusCode::CREATED,
    )
    .await?;
    let (job, rows) = source_run(&app, &full, "run/archive_albums").await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (0, 1, 0),
        "{rows:?}"
    );
    assert_eq!(rows[0].path, DISC_TWO);
    assert_eq!(rows[0].reason.as_deref(), Some("album_partial_selection"));
    assert!(!library.root.join(ARCHIVED).exists());
    request::<()>(
        &app,
        "DELETE",
        &format!("/api/sources/{}", scoped.id),
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    let (job, rows) = source_run(&app, &full, "run/archive_albums").await?;
    let first = format!("{ARCHIVED}/CD1/one.wav");
    let second = format!("{ARCHIVED}/Disc 2/two.wav");
    assert_updated(&job, &rows, &[(DISC_ONE, &first), (DISC_TWO, &second)]);
    assert!(!library.root.join(MULTIDISC).exists());
    assert_eq!(fs::read(library.root.join(first))?, original[0]);
    assert_eq!(fs::read(library.root.join(second))?, original[1]);
    Ok(())
}

fn unacknowledged_archive(library: &Library) -> Result<String> {
    let album = library.root.join(MULTIDISC);
    let target = library.root.join(ARCHIVED);
    library.run(async {
        let store = Store::connect(&library.url).await?;
        library
            .sql(
                "CREATE TRIGGER block_archive_ack BEFORE INSERT ON job_items
             WHEN (SELECT kind FROM jobs WHERE id = NEW.job_id) = 'archive_albums'
             BEGIN SELECT RAISE(ABORT, 'block archive acknowledgment'); END;",
            )
            .await?;
        let app = library.start(&store)?;
        let queued = submit(&app, json!({
            "kind":"archive_albums", "directory":"Inbox/Imports", "archive_albums":archive_options()
        })).await?;
        wait_for("published archive awaiting acknowledgment", async || {
            Ok((target.is_dir() && !album.exists()).then_some(()))
        })
        .await?;
        assert!(
            store
                .archive_group_intent(&queued.id, MULTIDISC)
                .await?
                .is_some()
        );
        Ok(queued.id)
    })
}

#[test]
fn restart_replaces_pending_verification_error_after_access_is_restored() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let library = Library::new()?;
    library.seed_multidisc()?;
    let inode = fs::metadata(library.root.join(MULTIDISC))?.ino();
    let id = unacknowledged_archive(&library)?;
    let parent = library.root.join("Inbox/Archived");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o000))?;
    let result = library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("DROP TRIGGER block_archive_ack").await?;
        let app = library.start(&store)?;
        let (job, rows) = completed(&app, &id).await?;
        assert_eq!((job.updated, job.failed), (0, 2), "{rows:?}");
        assert!(store.archive_group_intent(&id, MULTIDISC).await?.is_some());
        let mut pending = Vec::new();
        for path in [DISC_ONE, DISC_TWO] {
            let row = rows
                .iter()
                .find(|row| row.path == path)
                .context("pending archive member")?;
            assert_eq!(row.reason.as_deref(), Some("album_archive_pending"));
            assert!(row.actual_path.is_empty());
            let (row_id, details) = job_item_details(&app, &id, path).await?;
            let [error] = details.file_errors.as_slice() else {
                anyhow::bail!("expected pending archive diagnostic: {details:?}");
            };
            assert_eq!(error.stage, FileErrorStage::Verify);
            assert!(error.message.contains(MULTIDISC), "{error:?}");
            assert!(error.message.contains(ARCHIVED), "{error:?}");
            assert!(error.message.contains("Permission denied"), "{error:?}");
            pending.push((path, row_id));
        }
        Ok(pending)
    });
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755))?;
    let pending = result?;

    library.run(async {
        let store = Store::connect(&library.url).await?;
        let app = library.start(&store)?;
        wait_for("successful archive reconciliation", async || {
            let job: Job = request(
                &app,
                "GET",
                &format!("/api/jobs/{id}"),
                Value::Null,
                StatusCode::OK,
            )
            .await?;
            Ok((job.updated == 2
                && job.failed == 0
                && store.archive_group_intent(&id, MULTIDISC).await?.is_none())
            .then_some(()))
        })
        .await?;
        for (path, previous) in pending {
            let (row, details) = job_item_details(&app, &id, path).await?;
            assert_eq!(row, previous);
            assert!(details.file_errors.is_empty(), "{details:?}");
        }
        assert!(store.archive_group_intent(&id, MULTIDISC).await?.is_none());
        assert_eq!(fs::metadata(library.root.join(ARCHIVED))?.ino(), inode);
        Ok(())
    })
}

#[test]
fn restart_reports_changed_attachment_at_the_verified_archive_target() -> Result<()> {
    let library = Library::new()?;
    library.seed_multidisc()?;
    let target = library.root.join(ARCHIVED);
    let inode = fs::metadata(library.root.join(MULTIDISC))?.ino();
    let id = unacknowledged_archive(&library)?;

    let foreign = format!("{ARCHIVED}/foreign.bin");
    fs::write(library.root.join(&foreign), b"arrived after rename")?;
    library.run(async {
        let store = Store::connect(&library.url).await?;
        library.sql("DROP TRIGGER block_archive_ack").await?;
        let app = library.start(&store)?;
        let (job, rows) = completed(&app, &id).await?;
        assert_eq!((job.updated, job.failed), (0, 2), "{rows:?}");
        for (path, target_path) in [
            (DISC_ONE, format!("{ARCHIVED}/CD1/one.wav")),
            (DISC_TWO, format!("{ARCHIVED}/Disc 2/two.wav")),
        ] {
            let row = rows
                .iter()
                .find(|row| row.path == path)
                .context("archived member row")?;
            assert_eq!(row.reason.as_deref(), Some("album_archive_conflict"));
            assert_eq!(row.actual_path, target_path);
            let (_, details) = job_item_details(&app, &id, path).await?;
            let [error] = details.file_errors.as_slice() else {
                anyhow::bail!("expected archive verification diagnostic: {details:?}");
            };
            assert_eq!(error.stage, FileErrorStage::Verify);
            assert!(error.message.contains(MULTIDISC), "{error:?}");
            assert!(error.message.contains(ARCHIVED), "{error:?}");
            assert!(error.message.contains(&foreign), "{error:?}");
        }
        assert_eq!(fs::metadata(&target)?.ino(), inode);
        assert_eq!(
            fs::read(library.root.join(&foreign))?,
            b"arrived after rename"
        );
        Ok(())
    })
}

#[tokio::test]
async fn occupied_archive_destination_merges_discs_without_replacing_the_target_directory()
-> Result<()> {
    let library = Library::new()?;
    library.seed_multidisc()?;
    let source = library.root.join(MULTIDISC);
    let before = [
        fs::read(library.root.join(DISC_ONE))?,
        fs::read(library.root.join(DISC_TWO))?,
    ];
    let target = library.root.join(ARCHIVED);
    fs::create_dir_all(target.join("CD1"))?;
    let occupied = target.join("CD1/one.wav");
    write_track(&occupied, "Already present", 1)?;
    let occupied_bytes = fs::read(&occupied)?;
    let target_inode = fs::metadata(&target)?.ino();
    let app = library.start(&Store::connect(&library.url).await?)?;
    let queued = submit(&app, json!({
        "kind":"archive_albums", "directory":"Inbox/Imports", "archive_albums":archive_options(),
    })).await?;
    let (job, rows) = completed(&app, &queued.id).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    assert_eq!(rows.len(), 2);
    for (path, actual, bytes) in [
        (DISC_ONE, "CD1/one (2).wav", &before[0]),
        (DISC_TWO, "Disc 2/two.wav", &before[1]),
    ] {
        let row = rows
            .iter()
            .find(|row| row.path == path)
            .context("disc result")?;
        assert_eq!(row.status, ItemStatus::Updated);
        assert_eq!(row.actual_path, format!("{ARCHIVED}/{actual}"));
        assert!(archive_merge::has_reason(row, "album_merged"), "{row:?}");
        let (_, details) = job_item_details_json(&app, &job.id, path).await?;
        assert_eq!(details["file_errors"], json!([]), "{details}");
        let plan = &details["album_plan"];
        assert_eq!(plan["source"], MULTIDISC, "{details}");
        assert_eq!(plan["proposed"], ARCHIVED, "{details}");
        assert_eq!(plan["target"], ARCHIVED, "{details}");
        assert_eq!(plan["action"], "merge", "{details}");
        assert_eq!(plan["cause"], "same_release", "{details}");
        assert_eq!(&fs::read(target.join(actual))?, bytes);
    }
    assert!(!source.exists());
    assert_eq!(fs::metadata(&target)?.ino(), target_inode);
    assert_eq!(fs::read(occupied)?, occupied_bytes);
    Ok(())
}

#[tokio::test]
async fn watch_archives_stable_sibling_after_one_track_changes_without_feedback() -> Result<()> {
    let library = Library::new()?;
    library.seed_multidisc()?;
    let unrelated = library.root.join("Inbox/Imports/Untouched/other.wav");
    write_track(&unrelated, "Other", 1)?;
    let original_unrelated = fs::read(&unrelated)?;
    let store = Store::connect(&library.url).await?;
    let app = library.start(&store)?;
    fs::remove_file(library.root.join(DISC_ONE))?;
    let source: Source = request(
        &app,
        "POST",
        "/api/sources",
        json!({"directory":"Inbox"}),
        StatusCode::CREATED,
    )
    .await?;
    let (baseline, rows) = source_run(&app, &source, "scan").await?;
    assert_eq!((baseline.updated, baseline.failed), (2, 0), "{rows:?}");
    let _: Source = request(
        &app,
        "PUT",
        &format!("/api/sources/{}", source.id),
        json!({
            "directory":"Inbox", "watch":true, "grace_seconds":0, "watch_quiet_seconds":1,
            "actions":[{"action":archive_action(),"enabled":true,"on_discovery":true}],
        }),
        StatusCode::OK,
    )
    .await?;
    let stable_sibling = fs::read(library.root.join(DISC_TWO))?;
    write_track(&library.root.join(DISC_ONE), "Externally revised one", 1)?;
    let externally_revised = fs::read(library.root.join(DISC_ONE))?;
    let watched = wait_for("archive job from the native watch event", async || {
        let jobs: Vec<Job> = request(&app, "GET", "/api/jobs", Value::Null, StatusCode::OK).await?;
        Ok(jobs.into_iter().find(|job| {
            job.kind == JobKind::ArchiveAlbums
                && job.origin.as_ref().is_some_and(|origin| {
                    origin.source_id == source.id
                        && origin.trigger == Trigger::Discovery
                        && origin.batch_id.is_some()
                })
        }))
    })
    .await?;
    let (job, rows) = completed(&app, &watched.id).await?;
    let first = format!("{ARCHIVED}/CD1/one.wav");
    let second = format!("{ARCHIVED}/Disc 2/two.wav");
    assert_updated(&job, &rows, &[(DISC_ONE, &first), (DISC_TWO, &second)]);
    assert!(store.source_version(&job.id, DISC_ONE).await?.is_some());
    assert!(store.source_version(&job.id, DISC_TWO).await?.is_none());
    assert_eq!(fs::read(library.root.join(&first))?, externally_revised);
    assert_eq!(fs::read(library.root.join(&second))?, stable_sibling);
    assert_eq!(fs::read(unrelated)?, original_unrelated);
    assert!(!library.root.join(MULTIDISC).exists());

    let key = store.root_key(&job.id).await?.context("watch root scope")?;
    for path in [&first, &second] {
        let version = monitor::version(&library.root, path)?;
        assert!(store.is_own_output(&key, path, &version).await?, "{path}");
    }
    // Both destinations are still inside the watched Inbox. Allow an event and
    // a complete quiet period for the rename to produce any feedback job.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let jobs: Vec<Job> = request(&app, "GET", "/api/jobs", Value::Null, StatusCode::OK).await?;
        assert_eq!(jobs.len(), 3, "unexpected watch feedback: {jobs:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}
