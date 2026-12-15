use std::{
    fs::{self, File},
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
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::{
    application::Application,
    domain::jobs::{ItemStatus, Job, JobStatus},
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tower::ServiceExt;

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    store: Store,
    app: Router,
}

impl Fixture {
    async fn new(limit: Duration) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let parent = directory.path().canonicalize()?;
        let root = parent.join("Music");
        fs::create_dir_all(root.join("Inbox"))?;
        fs::create_dir_all(root.join("Library"))?;
        let store =
            Store::connect(&format!("sqlite://{}", parent.join("jobs.db").display())).await?;
        let local = "http://127.0.0.1:9";
        let providers = Providers::with_endpoints(local, local, local)?;
        let app = Application::start_with_file_busy_timeout(
            root.clone(),
            store.clone(),
            providers,
            limit,
        );
        Ok(Self {
            _directory: directory,
            root,
            store,
            app: router(app, parent.join("web")),
        })
    }

    async fn post(&self, url: &str, body: Value, status: StatusCode) -> Result<Value> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::post(url)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let actual = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await?;
        ensure!(actual == status, "{actual} {bytes:?}");
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn submit(&self, body: Value) -> Result<Job> {
        Ok(serde_json::from_value(
            self.post("/api/jobs", body, StatusCode::ACCEPTED).await?,
        )?)
    }

    async fn edit(&self, request: Value) -> Result<Job> {
        let preview = self
            .post("/api/refinement/preview", request, StatusCode::OK)
            .await?;
        let job = self
            .post(
                "/api/refinement/jobs",
                json!({"confirmation_id":preview["confirmation_id"]}),
                StatusCode::ACCEPTED,
            )
            .await?;
        Ok(serde_json::from_value(job)?)
    }

    async fn single_edit(&self, id: &str, title: &str) -> Result<Job> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::get(format!("/api/refinement/files?file_id={id}")).body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let original: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await?)?;
        self.edit(json!({
            "kind":"single_file","file_id":id,"revision":original["revision"],
            "patch":{"set":{"title":title}}
        }))
        .await
    }

    async fn wait(&self, job: &Job, condition: impl Fn(&Job) -> bool) -> Result<Job> {
        timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = self.store.snapshot(&job.id).await?.context("task")?;
                if condition(&snapshot) {
                    return Ok(snapshot);
                }
                ensure!(
                    !snapshot.status.is_terminal(),
                    "unexpected end: {snapshot:?}"
                );
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }

    async fn finished(&self, job: &Job) -> Result<Job> {
        let done = self
            .wait(job, |snapshot| snapshot.status == JobStatus::Completed)
            .await?;
        assert_eq!(done.failed, 0);
        assert_eq!(self.store.earliest_deferred(&job.id).await?, None);
        Ok(done)
    }

    async fn stats(&self, job: &Job) -> Result<Value> {
        let response = self
            .app
            .clone()
            .oneshot(Request::get(format!("/api/jobs/{}/stats", job.id)).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(serde_json::from_slice(
            &to_bytes(response.into_body(), 1 << 20).await?,
        )?)
    }

    async fn grace(&self, seconds: u64) -> Result<()> {
        self.post(
            "/api/sources",
            json!({"directory":"Inbox","watch":false,"grace_seconds":seconds,"actions":[]}),
            StatusCode::CREATED,
        )
        .await?;
        Ok(())
    }

    fn audio(&self, path: &str, album: &str) -> Result<PathBuf> {
        let full = self.root.join(path);
        fs::create_dir_all(full.parent().context("audio parent")?)?;
        fs::write(
            &full,
            b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        )?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Title".into());
        tag.set_artist("Artist".into());
        tag.set_album(album.into());
        tag.insert_text(ItemKey::AlbumArtist, "Artist".into());
        tag.save_to_path(&full, WriteOptions::default())?;
        Ok(full)
    }
}

#[tokio::test]
async fn blocked_single_and_bulk_edits_yield_and_time_out_before_exchange() -> Result<()> {
    let fixture = Fixture::new(Duration::from_secs(2)).await?;
    let single_path = "Inbox/Locked/one.wav";
    let bulk_path = "Inbox/Bulk/two.wav";
    let ready_path = "Inbox/Bulk/three.wav";
    let other_path = "Inbox/Other/four.wav";
    let single = fixture.audio(single_path, "Album")?;
    let bulk = fixture.audio(bulk_path, "Album")?;
    fixture.audio(ready_path, "Album")?;
    fixture.audio(other_path, "Album")?;
    let scan = fixture
        .submit(json!({"kind":"scan","directory":"Inbox"}))
        .await?;
    fixture.finished(&scan).await?;
    let root = fixture
        .store
        .root_key(&scan.id)
        .await?
        .context("music root")?;
    let file_id = async |path: &str| {
        Ok::<_, anyhow::Error>(
            fixture
                .store
                .inventory_path(&root, path)
                .await?
                .context("file")?
                .id,
        )
    };
    let before = fs::read(&single)?;
    let _directory = locked(single.parent().unwrap())?;
    let _audio = locked(&bulk)?;
    let manual = fixture
        .single_edit(&file_id(single_path).await?, "Locked")
        .await?;
    timeout(Duration::from_secs(1), async {
        while !fixture.store.deferred_file(&manual.id, single_path).await? {
            sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let saved = fixture
        .store
        .file_intent(&manual.id, single_path)
        .await?
        .context("planned edit")?;
    assert_eq!(serde_json::from_str::<Value>(&saved)?["phase"], "Planned");
    let bulk_job = fixture
        .edit(json!({
            "kind":"bulk_patch","file_ids":[file_id(bulk_path).await?,file_id(ready_path).await?],
            "patch":{"set":{"title":"Bulk edit"}}
        }))
        .await?;
    let independent = fixture
        .single_edit(&file_id(other_path).await?, "Independent")
        .await?;
    assert_eq!(fixture.finished(&independent).await?.updated, 1);
    let live = fixture.wait(&bulk_job, |job| job.updated == 1).await?;
    assert_eq!(live.status, JobStatus::Running);
    assert_eq!(
        fixture.store.snapshot(&manual.id).await?.unwrap().status,
        JobStatus::Running
    );
    for (job, path) in [(&manual, single_path), (&bulk_job, bulk_path)] {
        assert_eq!(fixture.finished(job).await?.skipped, 1);
        assert_eq!(
            fixture
                .store
                .items(&job.id, 0, 10, Some("file_busy_timeout"))
                .await?[0]
                .path,
            path
        );
        assert!(fixture.store.file_intent(&job.id, path).await?.is_none());
    }
    assert_eq!(fs::read(single)?, before);
    for (path, title) in [
        (ready_path, "Bulk edit"),
        (other_path, "Independent"),
        (bulk_path, "Title"),
    ] {
        let (media, _) =
            musicdrawer::infrastructure::audio::read_with_identity(&fixture.root, path)?;
        assert_eq!(media.title.as_deref(), Some(title));
    }
    Ok(())
}

fn locked(path: &Path) -> Result<File> {
    let file = File::open(path)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

fn tag_request() -> Value {
    json!({"kind":"tag","directory":"Inbox","tagging":{"catalogs":["musicbrainz"],"fields":["title"]}})
}

fn rename_request() -> Value {
    json!({"kind":"archive_music","directory":"Inbox",
        "archive_music":{"tracks":{"filename_template":"{title}","include_album_tracks":true}}
    })
}

#[tokio::test]
async fn timeout_leaves_locked_input_intact_and_ready_sibling_runs_before_deadline() -> Result<()> {
    let fixture = Fixture::new(Duration::from_millis(1200)).await?;
    let path = "Inbox/a.wav";
    let audio = fixture.audio(path, "Album")?;
    let before = fs::read(&audio)?;
    fixture.audio("Inbox/b.wav", "Album")?;
    let writer = locked(&audio)?;
    let job = fixture.submit(tag_request()).await?;
    let live = fixture
        .wait(&job, |snapshot| snapshot.unchanged == 1)
        .await?;
    assert_eq!(live.status, JobStatus::Running);
    let done = fixture.finished(&job).await?;
    assert_eq!((done.unchanged, done.skipped), (1, 1));
    let filtered = fixture
        .store
        .items(&job.id, 0, 10, Some("file_busy_timeout"))
        .await?;
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].path, path);
    assert_eq!(filtered[0].status, ItemStatus::Skipped);
    assert_eq!(fs::read(audio)?, before);
    flock(writer, FlockOperation::Unlock)?;
    let retry = fixture.submit(tag_request()).await?;
    assert_eq!(fixture.finished(&retry).await?.unchanged, 2);
    Ok(())
}

#[tokio::test]
async fn unlimited_wait_resumes_on_release() -> Result<()> {
    let fixture = Fixture::new(Duration::ZERO).await?;
    let audio = fixture.audio("Inbox/a.wav", "Album")?;
    let writer = locked(&audio)?;
    let job = fixture.submit(rename_request()).await?;
    sleep(Duration::from_millis(1400)).await;
    assert!(fixture.store.deferred_file(&job.id, "Inbox/a.wav").await?);
    assert!(audio.exists());
    flock(writer, FlockOperation::Unlock)?;
    assert_eq!(fixture.finished(&job).await?.updated, 1);
    assert!(fixture.root.join("Inbox/Title.wav").exists());
    Ok(())
}

#[tokio::test]
async fn album_companion_lock_skips_only_its_album() -> Result<()> {
    let fixture = Fixture::new(Duration::from_millis(1100)).await?;
    let first = fixture.audio("Inbox/A/1.wav", "One")?;
    let second = fixture.audio("Inbox/A/2.wav", "One")?;
    fixture.audio("Inbox/B/3.wav", "Two")?;
    let companion = fixture.root.join("Inbox/A/booklet.txt");
    fs::write(&companion, "notes")?;
    let _writer = locked(&companion)?;
    let job = fixture
        .submit(json!({
            "kind":"archive_albums","directory":"Inbox",
            "archive_albums":{"destination":"Library","directory_template":"{album}"}
        }))
        .await?;
    let live = fixture.wait(&job, |snapshot| snapshot.updated == 1).await?;
    assert_eq!(live.status, JobStatus::Running);
    assert!(fixture.root.join("Library/Two/3.wav").exists());
    let done = fixture.finished(&job).await?;
    assert_eq!((done.updated, done.skipped), (1, 2));
    assert_eq!(
        fixture
            .store
            .items(&job.id, 0, 10, Some("file_busy_timeout"))
            .await?
            .len(),
        2
    );
    assert!(first.exists() && second.exists() && companion.exists());
    assert!(
        fixture
            .store
            .next_archive_group(&job.id, None)
            .await?
            .is_none()
    );
    Ok(())
}

fn write_mp3(first: &Path) -> Result<()> {
    let mut frame = [0u8; 104];
    frame[..28].copy_from_slice(&[
        0xff, 0xfb, 0x10, 0xc4, 0, 3, 0xc0, 0, 1, 0xa4, 0, 0, 0, 0x20, 0, 0, 0x34, 0x80, 0, 0, 4,
        b'L', b'A', b'M', b'E', b'4', b'.', b'1',
    ]);
    fs::write(first, frame.repeat(10))?;
    let mut tags = Tag::new(TagType::Id3v2);
    tags.set_title("First".into());
    tags.set_artist("Artist".into());
    tags.set_album("Record".into());
    tags.insert_text(ItemKey::AlbumArtist, "Artist".into());
    tags.save_to_path(first, WriteOptions::default())?;
    Ok(())
}

fn merge_request() -> Value {
    json!({
        "kind":"archive_albums","directory":"Inbox",
        "archive_albums":{"destination":"Library","directory_template":"{album}","lookup_release_date":false}
    })
}

#[tokio::test]
async fn shared_lyric_stage_waits_for_locked_merge_target_then_times_out() -> Result<()> {
    let fixture = Fixture::new(Duration::from_millis(1500)).await?;
    let second = fixture.audio("Inbox/Source/01.wav", "Record")?;
    let first = second.with_extension("mp3");
    write_mp3(&first)?;
    let lyrics = first.with_extension("lrc");
    fs::write(&lyrics, b"[00:00.00]shared")?;
    let peer = fixture.audio("Library/Record/peer.wav", "Record")?;
    let target = peer.parent().unwrap();
    let source = first.parent().unwrap();
    let foreign = source.join(".musicdrawer-merge-b21acff9-12e6-4da7-908f-1299798ca410.tmp");
    fs::copy(&lyrics, &foreign)?;
    let originals = [&first, &second, &lyrics, &peer, &foreign]
        .into_iter()
        .map(|path| anyhow::Ok((path, fs::metadata(path)?.ino(), fs::read(path)?)))
        .collect::<Result<Vec<_>>>()?;
    let _writer = locked(target)?;
    let job = fixture.submit(merge_request()).await?;
    let root = fixture.store.root_key(&job.id).await?.context("root")?;
    let work = || {
        fixture
            .store
            .album_work(&root, "archive_albums", "Inbox/Source", "Library/Record")
    };
    timeout(Duration::from_secs(4), async {
        loop {
            let stats = fixture.stats(&job).await?;
            if stats["file_waiting"]["count"].as_u64().unwrap_or_default() > 0 {
                break;
            }
            ensure!(stats["finished_at"].is_null(), "{stats}");
            ensure!(stats["work_waiting"] == json!([]), "{stats}");
            sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let journal: Value = serde_json::from_str(&work().await?.context("live merge")?)?;
    let staged = &journal["audio"]["Inbox/Source/01.mp3"]["intent"]["movement"]["merge"];
    let stage = source.join(staged["shared"]["stage"].as_str().context("lyric stage")?);
    assert_eq!(
        staged["proof"]["identity"]["inode"],
        fs::metadata(&stage)?.ino()
    );
    assert_eq!(fs::read(&stage)?, fs::read(&lyrics)?);
    let done = fixture.finished(&job).await?;
    assert_eq!((done.updated, done.skipped), (0, 2));
    let rows = fixture
        .store
        .items(&job.id, 0, 10, Some("file_busy_timeout"))
        .await?;
    assert_eq!(rows.len(), 2);
    for path in ["Inbox/Source/01.mp3", "Inbox/Source/01.wav"] {
        assert!(
            rows.iter()
                .any(|row| row.path == path && row.actual_path == path)
        );
    }
    let stats = fixture.stats(&job).await?;
    assert_eq!(stats["file_waiting"]["count"], 0);
    assert_eq!(stats["timed_files"], 2);
    assert!(
        fixture
            .store
            .next_archive_group(&job.id, None)
            .await?
            .is_none()
    );
    assert!(work().await?.is_none());
    assert!(!stage.try_exists()?);
    assert_eq!(fs::read_dir(source)?.count(), 4);
    assert_eq!(fs::read_dir(target)?.count(), 1);
    for (path, inode, bytes) in originals {
        assert_eq!(fs::metadata(path)?.ino(), inode);
        assert_eq!(fs::read(path)?, bytes);
    }
    Ok(())
}

#[tokio::test]
async fn shared_lyric_timeout_preserves_the_published_disc_across_retry() -> Result<()> {
    let fixture = Fixture::new(Duration::from_millis(1100)).await?;
    let published = fixture.audio("Inbox/Source/CD1/first.wav", "Record")?;
    let published_inode = fs::metadata(&published)?.ino();
    let second = fixture.audio("Inbox/Source/CD2/01.wav", "Record")?;
    let first = second.with_extension("mp3");
    write_mp3(&first)?;
    let lyrics = first.with_extension("lrc");
    fs::write(&lyrics, b"[00:00.00]shared")?;
    let booklet = fixture.root.join("Inbox/Source/booklet.pdf");
    fs::write(&booklet, b"booklet")?;
    let peer = fixture.audio("Library/Record/peer.wav", "Record")?;
    let target = peer.parent().unwrap();
    let blocked = target.join("CD2");
    fs::create_dir(&blocked)?;
    let writer = locked(&blocked)?;
    let job = fixture.submit(merge_request()).await?;
    let done = fixture.finished(&job).await?;
    assert_eq!((done.updated, done.skipped), (1, 2));
    assert_eq!(fixture.stats(&job).await?["timed_files"], 3);
    let moved = target.join("CD1/first.wav");
    assert_eq!(fs::metadata(&moved)?.ino(), published_inode);
    assert_eq!(fs::read_dir(&blocked)?.count(), 0);
    assert_eq!(fs::read_dir(second.parent().unwrap())?.count(), 3);
    assert_eq!(fs::read(&booklet)?, b"booklet");
    let root = fixture.store.root_key(&job.id).await?.context("root")?;
    let work = fixture
        .store
        .album_work(&root, "archive_albums", "Inbox/Source", "Library/Record")
        .await?
        .context("partial album receipt")?;
    let journal: Value = serde_json::from_str(&work)?;
    let tracks = &journal["audio"];
    assert_eq!(
        tracks["Inbox/Source/CD1/first.wav"]["output"],
        "Library/Record/CD1/first.wav"
    );
    assert!(tracks["Inbox/Source/CD2/01.mp3"]["intent"].is_null());
    flock(writer, FlockOperation::Unlock)?;
    let retry = fixture.submit(merge_request()).await?;
    let done = fixture.finished(&retry).await?;
    assert_eq!((done.updated, done.skipped), (2, 0));
    assert_eq!(fs::metadata(moved)?.ino(), published_inode);
    assert_eq!(fs::read_dir(target.join("CD1"))?.count(), 1);
    assert_eq!(fs::read_dir(&blocked)?.count(), 4);
    assert_eq!(fs::read(blocked.join("01.lrc"))?, b"[00:00.00]shared");
    assert_eq!(fs::read(blocked.join("01 (2).lrc"))?, b"[00:00.00]shared");
    assert_eq!(fs::read(target.join("booklet.pdf"))?, b"booklet");
    Ok(())
}

#[tokio::test]
async fn normal_write_grace_can_exceed_the_busy_limit() -> Result<()> {
    let fixture = Fixture::new(Duration::from_millis(250)).await?;
    fixture.grace(1).await?;
    fixture.audio("Inbox/old.wav", "Album")?;
    let job = fixture.submit(rename_request()).await?;
    assert_eq!(fixture.finished(&job).await?.updated, 1);
    Ok(())
}

#[tokio::test]
async fn continuously_rewritten_sidecar_expires_while_in_grace() -> Result<()> {
    let fixture = Fixture::new(Duration::from_millis(500)).await?;
    fixture.grace(1).await?;
    let audio = fixture.audio("Inbox/old.wav", "Album")?;
    let lyrics = audio.with_extension("lrc");
    let job = fixture.submit(rename_request()).await?;
    let finished = fixture.finished(&job);
    tokio::pin!(finished);
    let mut counter = 0;
    loop {
        counter += 1;
        fs::write(&lyrics, counter.to_string())?;
        tokio::select! {
            _ = sleep(Duration::from_millis(35)) => {},
            result = &mut finished => {
                assert_eq!(result?.skipped, 1);
                break;
            },
        }
    }
    assert_eq!(
        fixture
            .store
            .items(&job.id, 0, 10, Some("file_busy_timeout"))
            .await?
            .len(),
        1
    );
    assert!(audio.exists() && lyrics.exists());
    Ok(())
}
