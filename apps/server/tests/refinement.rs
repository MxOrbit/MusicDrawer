use std::{fs, os::unix::fs::MetadataExt, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use lofty::{
    config::WriteOptions,
    picture::{Picture, PictureType},
    prelude::{Accessor, TagExt, TaggedFileExt},
    probe::Probe,
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::RunStatus;
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails},
        inventory::{FileRecord, JobFile},
        jobs::{ItemStatus, Job, JobKind, JobStatus},
        refinement::{Catalog, RefinementFile},
        source_cache::SourceLink,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "refinement/catalogs.rs"]
mod catalogs;
#[path = "refinement/lyrics.rs"]
mod lyrics;
#[path = "refinement/release.rs"]
mod release;

const JOBS: &str = "/api/refinement/jobs";
const PREVIEW: &str = "/api/refinement/preview";
const FIRST: &str = "Inbox/A & B.wav";
const SECOND: &str = "Inbox/Z.wav";

struct Fixture {
    root: tempfile::TempDir,
    router: Router,
    store: Store,
}

impl Fixture {
    async fn new(providers: Providers) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        fs::create_dir(path.join("Inbox"))?;
        let store = Store::connect("sqlite::memory:").await?;
        let app = Application::start(path.clone(), store.clone(), providers);
        Ok(Self {
            root,
            router: router(app, path.join("web")),
            store,
        })
    }

    async fn request(&self, method: &str, uri: &str, body: Value) -> Result<Response> {
        Ok(self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?)
    }

    async fn json(&self, method: &str, uri: &str, body: Value) -> Result<(StatusCode, Value)> {
        let response = self.request(method, uri, body).await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn file_id(&self, path: &str) -> Result<String> {
        let uri = format!("/api/library/files?{}", query(&[("q", path)]));
        let (status, body) = self.json("GET", &uri, Value::Null).await?;
        ensure!(status == StatusCode::OK, "inventory: {status} {body}");
        let records: Vec<FileRecord> = serde_json::from_value(body)?;
        Ok(records
            .into_iter()
            .find(|row| row.path == path)
            .context("missing inventory file")?
            .id)
    }

    async fn file_by_id(&self, id: &str) -> Result<RefinementFile> {
        let (status, body) = self.json("GET", &file_uri(id), Value::Null).await?;
        ensure!(status == StatusCode::OK, "inspect: {status} {body}");
        assert_eq!(body["file_id"], id);
        Ok(serde_json::from_value(body)?)
    }

    async fn file(&self, path: &str) -> Result<RefinementFile> {
        self.file_by_id(&self.file_id(path).await?).await
    }

    fn root_key(&self) -> Result<String> {
        let root = self.root.path().canonicalize()?;
        let metadata = fs::symlink_metadata(&root)?;
        Ok(format!(
            "{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            root.display()
        ))
    }

    async fn source_links(&self, id: &str, catalog: Catalog) -> Result<Vec<SourceLink>> {
        self.store
            .source_links(&self.root_key()?, id, catalog)
            .await
    }

    async fn scan(&self) -> Result<Job> {
        let (status, body) = self
            .json(
                "POST",
                "/api/jobs",
                json!({"kind":"scan","directory":"Inbox"}),
            )
            .await?;
        ensure!(status == StatusCode::ACCEPTED, "scan: {status} {body}");
        let accepted: Job = serde_json::from_value(body)?;
        self.wait_job_status(&accepted.id, JobStatus::Completed)
            .await
    }

    async fn preview(&self, edits: Value) -> Result<Value> {
        let (status, body) = self.json("POST", PREVIEW, edits).await?;
        ensure!(status == StatusCode::OK, "preview: {status} {body}");
        Ok(body)
    }

    async fn accept(&self, preview: &Value) -> Result<Job> {
        self.accept_with_memory(preview, None).await
    }

    async fn accept_with_memory(&self, preview: &Value, remember: Option<bool>) -> Result<Job> {
        let mut request = json!({"confirmation_id": preview["confirmation_id"]});
        if let Some(remember) = remember {
            request["remember_configuration"] = json!(remember);
        }
        let (status, body) = self.json("POST", JOBS, request).await?;
        ensure!(status == StatusCode::ACCEPTED, "accept: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }

    async fn refinement_preferences(&self, ids: &[&str]) -> Result<Value> {
        let (status, body) = self
            .json(
                "POST",
                "/api/jobs/preferences",
                json!({"kind":"refine","selection":{"mode":"files","ids":ids}}),
            )
            .await?;
        ensure!(
            status == StatusCode::OK,
            "refinement preferences: {status} {body}"
        );
        Ok(body)
    }

    async fn submit(&self, edits: Value) -> Result<(Job, Vec<JobFile>)> {
        let preview = self.preview(edits).await?;
        let accepted = self.accept(&preview).await?;
        assert_eq!(accepted.kind, JobKind::Refine);
        self.job_results(&accepted.id, JobStatus::Completed).await
    }

    async fn submit_job(
        &self,
        endpoint: &str,
        request: Value,
        kind: JobKind,
        expected: JobStatus,
    ) -> Result<(Job, Vec<musicdrawer::domain::inventory::FileResult>)> {
        let (status, body) = self.json("POST", endpoint, request).await?;
        ensure!(status == StatusCode::ACCEPTED, "submit: {status} {body}");
        let accepted: Job = serde_json::from_value(body)?;
        assert_eq!(accepted.kind, kind);
        assert!(accepted.origin.is_none());

        let (job, rows) = self.job_results(&accepted.id, expected).await?;
        Ok((job, rows.into_iter().map(|row| row.result).collect()))
    }

    async fn wait_job_status(&self, id: &str, expected: JobStatus) -> Result<Job> {
        let job = self.wait_terminal(id).await?;
        let expected_run = RunStatus::from(expected);
        ensure!(
            job.run_status.state == expected_run.state
                && (expected == JobStatus::Cancelled
                    || job.run_status.result == expected_run.result),
            "expected {expected:?}, got {job:?}"
        );
        Ok(job)
    }

    async fn wait_terminal(&self, id: &str) -> Result<Job> {
        let uri = format!("/api/jobs/{id}");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, body) = self.json("GET", &uri, Value::Null).await?;
                ensure!(status == StatusCode::OK, "job: {status} {body}");
                let job: Job = serde_json::from_value(body)?;
                if job.run_status.state.is_terminal() {
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }

    async fn job_results(&self, id: &str, expected: JobStatus) -> Result<(Job, Vec<JobFile>)> {
        let job = self.wait_job_status(id, expected).await?;
        let uri = format!("/api/jobs/{id}/items?include_unchanged=true");
        let (status, body) = self.json("GET", &uri, Value::Null).await?;
        ensure!(status == StatusCode::OK, "items: {status} {body}");
        Ok((job, serde_json::from_value(body)?))
    }

    async fn details(&self, job: &str, row: &JobFile) -> Result<JobFileDetails> {
        let uri = format!("/api/jobs/{job}/items/{}/details", row.id);
        let (status, body) = self.json("GET", &uri, Value::Null).await?;
        ensure!(status == StatusCode::OK, "details: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }
}

fn file_uri(id: &str) -> String {
    format!("/api/refinement/files?{}", query(&[("file_id", id)]))
}

fn cover_uri(id: &str, revision: &str) -> String {
    format!(
        "/api/refinement/cover?{}",
        query(&[("file_id", id), ("revision", revision)])
    )
}

fn query(params: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish()
}

fn write_wav(path: &Path, title: &str, cover: Option<&[u8]>) -> Result<()> {
    // Mono 8 kHz PCM with eight silent samples.
    fs::write(
        path,
        b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    )?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.to_owned());
    tag.set_artist("Original artist".into());
    tag.set_comment("Keep the comment".into());
    tag.insert_text(ItemKey::UnsyncLyrics, "Embedded lyrics".into());
    if let Some(mut data) = cover {
        let mut picture = Picture::from_reader(&mut data)?;
        picture.set_pic_type(PictureType::CoverFront);
        tag.push_picture(picture);
    }
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

#[tokio::test]
async fn editing_one_translation_preserves_original_and_adjacent_lyrics() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let path = fixture.root.path().join(FIRST);
    write_wav(&path, "Keep", None)?;
    let sidecar = path.with_extension("ja.lrc");
    let japanese = "[00:01.00]歌詞";
    fs::write(&sidecar, japanese)?;
    fixture.scan().await?;
    let id = fixture.file_id(FIRST).await?;
    let file = fixture.file_by_id(&id).await?;
    assert!(file.lyric_versions.iter().any(|v| v.path.is_some()
        && !v.editable
        && v.timed
        && v.text.as_deref() == Some(japanese)));
    let mut request = json!({"kind":"single_file","file_id":id,"revision":file.revision,
        "patch":{"lyric_edits":[{"language":"zho","kind":"translation","text":"[00:01.00]中文歌词"}]}});
    let (job, _) = fixture.submit(request.clone()).await?;
    assert_eq!(job.updated, 1);
    let after = fixture.file_by_id(&id).await?;
    let translation = after
        .lyric_versions
        .iter()
        .find(|v| v.kind == "translation")
        .context("translation")?;
    assert_eq!(translation.language.as_deref(), Some("zho"));
    assert!(translation.timed && translation.editable);
    request["revision"] = json!(after.revision);
    request["patch"]["lyric_edits"] = json!([{"id":translation.id,"kind":"translation"}]);
    let (job, _) = fixture.submit(request).await?;
    assert_eq!(job.updated, 1);
    let restored = fixture.file_by_id(&id).await?;
    assert_eq!(restored.tags, file.tags);
    assert_eq!(restored.lyric_versions.len(), file.lyric_versions.len());
    assert_eq!(fs::read_to_string(sidecar)?, japanese);
    Ok(())
}

#[tokio::test]
async fn file_locks_survive_manual_writes_and_guard_reviewed_edits() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    write_wav(&fixture.root.path().join(FIRST), "Original", None)?;
    fixture.scan().await?;
    let id = fixture.file_id(FIRST).await?;
    let file = fixture.file_by_id(&id).await?;
    let bulk = json!({"kind":"bulk_patch","file_ids":[id],
        "patch":{"set":{"title":"Imported", "album":"Album"}}});
    let preview = fixture.preview(bulk.clone()).await?;
    let locks = "/api/refinement/locks";
    let update = json!({"file_id":id,"revision":file.revision,
        "expected":[],"locked_fields":["artwork","title"]});
    let (status, fields) = fixture.json("POST", locks, update.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{fields}");
    assert_eq!(fields, json!(["title", "artwork"]));
    assert_eq!(
        fixture.json("POST", locks, update).await?.0,
        StatusCode::CONFLICT
    );

    let accepted = fixture.accept(&preview).await?;
    let (job, _) = fixture.job_results(&accepted.id, JobStatus::Failed).await?;
    assert_eq!(job.failed, 1);
    let (job, _) = fixture.submit(bulk).await?;
    assert_eq!(job.updated, 1);
    let after = fixture.file_by_id(&id).await?;
    assert_eq!(after.tags.title.as_deref(), Some("Original"));
    assert_eq!(after.tags.album.as_deref(), Some("Album"));
    fixture
        .submit(
            json!({"kind":"single_file","file_id":id,"revision":after.revision,
        "patch":{"set":{"title":"Manual"}}}),
        )
        .await?;
    let (_, saved) = fixture.json("GET", &file_uri(&id), Value::Null).await?;
    assert_eq!(saved["tags"]["title"], "Manual");
    assert_eq!(saved["locked_fields"], fields);
    let mut unlock =
        json!({"file_id":id,"revision":after.revision,"expected":fields,"locked_fields":[]});
    assert_eq!(
        fixture.json("POST", locks, unlock.clone()).await?.0,
        StatusCode::CONFLICT
    );
    unlock["revision"] = saved["revision"].clone();
    assert_eq!(
        fixture.json("POST", locks, unlock).await?,
        (StatusCode::OK, json!([]))
    );
    Ok(())
}

#[tokio::test]
async fn release_cover_can_be_reviewed_embedded_and_removed_without_tag_changes() -> Result<()> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2).write_to(&mut bytes, image::ImageFormat::Png)?;
    let png = bytes.into_inner();
    let id = uuid::Uuid::new_v4();
    let service = Router::new().route(
        &format!("/release/{id}/front-500"),
        axum::routing::get({
            let data = png.clone();
            move || async move { data }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let fixture = Fixture::new(Providers::with_endpoints(&base, &base, &base)?).await?;
    let response = fixture
        .request(
            "GET",
            &format!("/api/refinement/releases/musicbrainz/{id}/cover"),
            Value::Null,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(to_bytes(response.into_body(), 1024).await?, png);
    server.abort();

    write_wav(&fixture.root.path().join(FIRST), "Keep", None)?;
    fixture.scan().await?;
    let id = fixture.file_id(FIRST).await?;
    let file = fixture.file_by_id(&id).await?;
    let mut request = json!({"kind":"single_file","file_id":id,"revision":file.revision,
        "patch":{"cover":STANDARD.encode(&png[..20])}});
    assert_eq!(
        fixture.json("POST", PREVIEW, request.clone()).await?.0,
        StatusCode::BAD_REQUEST
    );
    request["patch"]["cover"] = json!(STANDARD.encode(&png));
    let (job, _) = fixture.submit(request.clone()).await?;
    assert_eq!(job.updated, 1);
    let saved = fixture.file_by_id(&id).await?;
    let cover = fixture
        .request("GET", &cover_uri(&id, &saved.revision), Value::Null)
        .await?;
    assert_eq!(to_bytes(cover.into_body(), 1024).await?, png);
    request["revision"] = json!(saved.revision);
    request["patch"]["cover"] = json!("");
    let (job, _) = fixture.submit(request).await?;
    assert_eq!(job.updated, 1);
    let cleared = fixture.file_by_id(&id).await?;
    assert!(!cleared.has_cover);
    assert_eq!(cleared.tags, file.tags);
    Ok(())
}

#[tokio::test]
async fn edits_a_single_viewer_file_and_preserves_cover_and_sidecar() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let png = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0",
        "lEQVR42mP8/x8AAwMCAO+aDZQAAAAASUVORK5CYII=",
    ))?;
    let disk = fixture.root.path().join(FIRST);
    write_wav(&disk, "Original title", Some(&png))?;
    let lrc = disk.with_extension("lrc");
    fs::write(&lrc, "[00:00.00]Sidecar lyrics")?;

    fixture.scan().await?;
    let id = fixture.file_id(FIRST).await?;
    let initial = fixture.file_by_id(&id).await?;
    assert_eq!(initial.path, FIRST);
    assert_eq!(initial.revision.len(), 64);
    assert!(initial.has_cover);
    assert_eq!(initial.tags.title.as_deref(), Some("Original title"));
    assert_eq!(initial.tags.lyrics.as_deref(), Some("Embedded lyrics"));

    let cover = fixture
        .request("GET", &cover_uri(&id, &initial.revision), Value::Null)
        .await?;
    assert_eq!(cover.status(), StatusCode::OK);
    assert_eq!(cover.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(cover.headers()[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(cover.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(to_bytes(cover.into_body(), 1024 * 1024).await?, png);

    let (job, rows) = fixture
        .submit(json!({
            "kind":"single_file","file_id":id,"revision":initial.revision,
            "patch":{"set":{"title":"Edited title","track":3},"clear":["artist","lyrics"]}
        }))
        .await?;
    assert_eq!((job.updated, job.skipped, job.failed), (1, 0, 0));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.actual_path, FIRST);
    assert_eq!(rows[0].result.status, ItemStatus::Updated);
    assert_eq!(rows[0].file_id.as_deref(), Some(id.as_str()));
    assert_eq!(rows[0].result.updated_fields.len(), 4);

    let edited = fixture.file_by_id(&id).await?;
    assert_ne!(edited.revision, initial.revision);
    assert_eq!(edited.tags.title.as_deref(), Some("Edited title"));
    assert_eq!(edited.tags.track, Some(3));
    assert_eq!(edited.tags.artist, None);
    assert_eq!(edited.tags.lyrics, None);
    assert!(edited.has_cover);
    assert_eq!(fs::read_to_string(lrc)?, "[00:00.00]Sidecar lyrics");
    let audio = Probe::open(&disk)?.read()?;
    let tag = audio.primary_tag().context("primary WAV tag")?;
    assert_eq!(tag.comment().as_deref(), Some("Keep the comment"));
    let cover = tag
        .get_picture_type(PictureType::CoverFront)
        .context("cover")?;
    assert_eq!(cover.data(), png);

    assert_eq!(
        fixture
            .json("GET", &cover_uri(&id, &initial.revision), Value::Null)
            .await?,
        (StatusCode::CONFLICT, json!({"code":"refinement_changed"})),
    );
    fs::remove_file(disk)?;
    assert_eq!(
        fixture.json("GET", &file_uri(&id), Value::Null).await?,
        (
            StatusCode::NOT_FOUND,
            json!({"code":"refinement_file_unavailable"})
        ),
    );
    Ok(())
}

fn change_tags(path: &Path, update: impl FnOnce(&mut Tag)) -> Result<()> {
    let inode = fs::metadata(path)?.ino();
    let audio = Probe::open(path)?.read()?;
    let mut tags = audio.primary_tag().context("primary WAV tag")?.clone();
    update(&mut tags);
    tags.save_to_path(path, WriteOptions::default())?;
    assert_eq!(
        fs::metadata(path)?.ino(),
        inode,
        "fixture changed physical file"
    );
    Ok(())
}

#[tokio::test]
async fn bulk_refinement_of_siblings_never_waits_for_its_own_file_locks() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let paths: Vec<_> = (0..16)
        .map(|index| format!("Inbox/Track {index:02}.wav"))
        .collect();
    for path in &paths {
        write_wav(&fixture.root.path().join(path), path, None)?;
    }
    fixture.scan().await?;
    let mut ids = Vec::with_capacity(paths.len());
    for path in &paths {
        ids.push(fixture.file_id(path).await?);
    }

    let (job, rows) = fixture
        .submit(json!({
            "kind":"bulk_patch", "file_ids":ids,
            "patch":{"set":{"album":"Reviewed album"}}
        }))
        .await?;
    assert_eq!(rows.len(), paths.len());
    assert!(
        rows.iter()
            .all(|row| row.result.status == ItemStatus::Updated)
    );
    let (status, stats) = fixture
        .json("GET", &format!("/api/jobs/{}/stats", job.id), Value::Null)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stats["stages"]["file_wait_ms"], 0);
    Ok(())
}

#[tokio::test]
async fn bulk_refinement_can_publish_in_an_independent_directory_while_one_is_locked() -> Result<()>
{
    use rustix::fs::{FlockOperation, flock};
    let fixture = Fixture::new(Providers::new()?).await?;
    let root = fixture.root.path();
    let free = "Inbox/Other/Free.wav";
    fs::create_dir(root.join("Inbox/Other"))?;
    write_wav(&root.join(FIRST), "Locked", None)?;
    write_wav(&root.join(free), "Free", None)?;
    fixture.scan().await?;
    let first = fixture.file_id(FIRST).await?;
    let second = fixture.file_id(free).await?;
    let preview = fixture
        .preview(json!({
            "kind":"bulk_patch", "file_ids":[first, second],
            "patch":{"set":{"album":"Reviewed album"}}
        }))
        .await?;
    let directory = fs::File::open(root.join("Inbox"))?;
    flock(&directory, FlockOperation::NonBlockingLockExclusive)?;

    let job = fixture.accept(&preview).await?;
    let endpoint = format!("/api/jobs/{}/items", job.id);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, body) = fixture.json("GET", &endpoint, Value::Null).await?;
            ensure!(status == StatusCode::OK, "job items: {status} {body}");
            let items: Vec<JobFile> = serde_json::from_value(body)?;
            if items
                .iter()
                .any(|item| item.result.path == free && item.result.status == ItemStatus::Updated)
            {
                assert!(items.iter().all(|item| item.result.path != FIRST));
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;

    flock(&directory, FlockOperation::Unlock)?;
    let (_, rows) = fixture.job_results(&job.id, JobStatus::Completed).await?;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row.result.status == ItemStatus::Updated)
    );
    Ok(())
}

#[tokio::test]
async fn uniform_patch_checks_only_its_fields_and_accepts_once() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};
    let fixture = Fixture::new(Providers::new()?).await?;
    let disk = fixture.root.path();
    let first = disk.join(FIRST);
    let second = disk.join(SECOND);
    write_wav(&first, "First", None)?;
    write_wav(&second, "Second", None)?;
    change_tags(&first, |tags| tags.set_album("First album".to_owned()))?;
    fixture.scan().await?;
    let first_id = fixture.file_id(FIRST).await?;
    let second_id = fixture.file_id(SECOND).await?;
    let gone_id = uuid::Uuid::new_v4().to_string();
    let preview = fixture
        .preview(json!({
            "kind":"bulk_patch","file_ids":[first_id,second_id,gone_id],
            "patch":{"set":{"album":"Unified","disc":2},"clear":["artist"]}
        }))
        .await?;
    assert_eq!(preview["selected_count"], 3);
    assert_eq!(preview["target_count"], 2);
    assert_eq!(preview["unavailable_file_ids"], json!([gone_id]));
    assert_eq!(
        preview["field_counts"],
        json!([
            {"field":"artist","count":2,"replaced_count":2},
            {"field":"album","count":2,"replaced_count":1},
            {"field":"disc","count":2,"replaced_count":0}
        ])
    );

    let first_lock = fs::File::open(&first)?;
    let second_lock = fs::File::open(&second)?;
    flock(&first_lock, FlockOperation::NonBlockingLockExclusive)?;
    flock(&second_lock, FlockOperation::NonBlockingLockExclusive)?;
    let (first_accept, second_accept) =
        tokio::join!(fixture.accept(&preview), fixture.accept(&preview));
    let accepted = first_accept?;
    assert_eq!(accepted.id, second_accept?.id);
    change_tags(&first, |tags| tags.set_title("Outside title edit".into()))?;
    change_tags(&second, |tags| tags.set_album("Outside album edit".into()))?;
    let unrelated = disk.join("Inbox/Unselected.wav");
    write_wav(&unrelated, "Unselected", None)?;
    let unrelated_bytes = fs::read(&unrelated)?;
    let conflict_bytes = fs::read(&second)?;
    flock(&first_lock, FlockOperation::Unlock)?;
    flock(&second_lock, FlockOperation::Unlock)?;

    let (job, rows) = fixture
        .job_results(&accepted.id, JobStatus::PartiallyFailed)
        .await?;
    assert_eq!((job.updated, job.failed), (1, 1), "{rows:?}");
    assert_eq!(rows.len(), 2);
    assert_eq!(fixture.accept(&preview).await?.id, accepted.id);
    let edited = fixture.file_by_id(&first_id).await?;
    assert_eq!(edited.tags.title.as_deref(), Some("Outside title edit"));
    assert_eq!(edited.tags.album.as_deref(), Some("Unified"));
    assert_eq!(edited.tags.disc, Some(2));
    assert_eq!(edited.tags.artist, None);
    assert_eq!(fs::read(second)?, conflict_bytes);
    assert_eq!(fs::read(unrelated)?, unrelated_bytes);
    let stale = rows
        .iter()
        .find(|row| row.file_id.as_deref() == Some(&second_id))
        .context("missing conflict for original file ID")?;
    assert_eq!(stale.result.reason.as_deref(), Some("refinement_changed"));
    Ok(())
}

#[tokio::test]
async fn accepted_stable_id_does_not_write_a_same_path_replacement() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let disk = fixture.root.path().join(FIRST);
    write_wav(&disk, "Old", None)?;
    fixture.scan().await?;
    let id = fixture.file_id(FIRST).await?;
    let preview = fixture
        .preview(json!({
            "kind":"bulk_patch","file_ids":[id],"patch":{"set":{"title":"Edit old"}}
        }))
        .await?;
    // Keep the original inode allocated to make replacement deterministic.
    let original = tempfile::tempdir()?;
    fs::rename(&disk, original.path().join("Old.wav"))?;
    write_wav(&disk, "New", None)?;
    let old_read = fixture.json("GET", &file_uri(&id), Value::Null).await?;
    assert_eq!(
        old_read,
        (StatusCode::CONFLICT, json!({"code":"refinement_changed"}))
    );
    fixture.scan().await?;
    let replacement = fixture.file_id(FIRST).await?;
    assert_ne!(id, replacement);
    let accepted = fixture.accept(&preview).await?;
    let (job, rows) = fixture.job_results(&accepted.id, JobStatus::Failed).await?;
    assert_eq!((job.updated, job.failed), (0, 1), "{rows:?}");
    assert_eq!(rows[0].file_id.as_deref(), Some(id.as_str()));
    assert_eq!(rows[0].result.reason.as_deref(), Some("refinement_changed"));
    let details = fixture.details(&job.id, &rows[0]).await?;
    assert_eq!(details.file_errors.len(), 1);
    assert_eq!(details.file_errors[0].stage, FileErrorStage::Verify);
    assert!(
        details.file_errors[0]
            .message
            .contains("replaced by another file")
    );
    assert_eq!(
        fixture
            .file_by_id(&replacement)
            .await?
            .tags
            .title
            .as_deref(),
        Some("New")
    );
    Ok(())
}

#[tokio::test]
async fn manual_read_and_planning_failures_explain_the_real_cause() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let root = fixture.root.path();
    let first = root.join(FIRST);
    let second = root.join(SECOND);
    write_wav(&first, "First", None)?;
    write_wav(&second, "Second", None)?;
    let mut secondary = Tag::new(TagType::RiffInfo);
    secondary.set_title("Secondary title".into());
    secondary.save_to_path(&second, WriteOptions::default())?;
    fixture.scan().await?;
    let first_id = fixture.file_id(FIRST).await?;
    let second_id = fixture.file_id(SECOND).await?;
    let preview = fixture
        .preview(json!({
            "kind":"bulk_patch","file_ids":[first_id,second_id],"patch":{"clear":["title"]}
        }))
        .await?;
    assert_eq!(preview["target_count"], 2);
    // Damage the reviewed inode in place, rather than replacing the inventory ID.
    fs::write(&first, b"corrupted audio")?;
    let second_bytes = fs::read(&second)?;
    let accepted = fixture.accept(&preview).await?;
    let (job, rows) = fixture.job_results(&accepted.id, JobStatus::Failed).await?;
    assert_eq!((job.failed, job.updated), (2, 0), "{rows:?}");
    for (id, path, stage, cause) in [
        (
            &first_id,
            FIRST,
            FileErrorStage::Read,
            "unsupported music format",
        ),
        (
            &second_id,
            SECOND,
            FileErrorStage::Plan,
            "tag clear is unsupported with a matching secondary tag",
        ),
    ] {
        let row = rows
            .iter()
            .find(|row| row.file_id.as_ref() == Some(id))
            .context("missing failed item")?;
        assert_eq!(row.result.reason.as_deref(), Some("tag_failed"));
        let details = fixture.details(&job.id, row).await?;
        assert!(details.sources.is_empty());
        assert_eq!(details.file_errors.len(), 1);
        let error = &details.file_errors[0];
        assert_eq!(error.stage, stage);
        assert!(
            error.message.contains(path) && error.message.contains(cause),
            "{}",
            error.message
        );
        assert!(!error.message.contains(root.to_str().unwrap()));
    }
    assert_eq!(fs::read(first)?, b"corrupted audio");
    assert_eq!(fs::read(second)?, second_bytes);
    Ok(())
}

#[tokio::test]
async fn reviewed_file_follows_a_verified_move_with_its_original_result_path() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let root = fixture.root.path();
    write_wav(&root.join(FIRST), "Old title", None)?;
    fixture.scan().await?;
    let id = fixture.file_id(FIRST).await?;
    let preview = fixture
        .preview(json!({
            "kind":"bulk_patch","file_ids":[id],"patch":{"set":{"title":"New title"}}
        }))
        .await?;
    fs::rename(root.join(FIRST), root.join(SECOND))?;
    fixture.scan().await?;
    assert_eq!(fixture.file_id(SECOND).await?, id);

    let accepted = fixture.accept(&preview).await?;
    let (job, rows) = fixture
        .job_results(&accepted.id, JobStatus::Completed)
        .await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    assert_eq!(rows[0].file_id.as_deref(), Some(id.as_str()));
    assert_eq!(rows[0].result.path, FIRST);
    assert_eq!(rows[0].result.actual_path, SECOND);
    let edited = fixture.file_by_id(&id).await?;
    assert_eq!(edited.path, SECOND);
    assert_eq!(edited.tags.title.as_deref(), Some("New title"));
    Ok(())
}

#[tokio::test]
async fn release_preferences_follow_live_reviewed_targets_and_new_acceptances() -> Result<()> {
    const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
    const MOVING: &str = "Inbox/Old/Moving.wav";
    const MOVED: &str = "Inbox/A/x/Moving.wav";
    const PEER: &str = "Inbox/A/y/Peer.wav";
    const REPLACED: &str = "Inbox/Old/Replaced.wav";
    const UNMATCHED: &str = "Inbox/AB/Unmatched.wav";
    const LATER: &str = "Inbox/Later/New.wav";

    let service = Router::new().route(
        &format!("/ws/2/release/{RELEASE}"),
        axum::routing::get(|| async {
            axum::Json(json!({
                "id":RELEASE,"title":"Reviewed release",
                "artist-credit":[{"name":"Release artist"}],
                "media":[{"position":1,"track-count":1,"tracks":[{
                    "title":"Catalog title","position":1,
                    "recording":{"id":"12345678-1234-4abc-8abc-123456789012","title":"Catalog title"}
                }]}]
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let fixture = Fixture::new(Providers::with_endpoints(&base, &base, &base)?).await?;
    let root = fixture.root.path();
    fs::create_dir_all(root.join("Inbox/A/x"))?;
    for path in [MOVING, PEER, REPLACED, UNMATCHED, LATER] {
        let audio = root.join(path);
        fs::create_dir_all(audio.parent().context("test audio parent")?)?;
        write_wav(&audio, "Local title", None)?;
    }
    fixture.scan().await?;
    let moved = fixture.file_id(MOVING).await?;
    let peer = fixture.file_id(PEER).await?;
    let retired = fixture.file_id(REPLACED).await?;
    let unmatched = fixture.file_id(UNMATCHED).await?;
    let later = fixture.file_id(LATER).await?;
    let (status, detail) = fixture
        .json(
            "GET",
            &format!("/api/refinement/releases/musicbrainz/{RELEASE}"),
            Value::Null,
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let release = |selected: &[&str], matched: &[&str], prefer_cache: bool| {
        let matches = matched
            .iter()
            .map(|file_id| json!({"file_id":file_id,"track_index":0}))
            .collect::<Vec<_>>();
        json!({
            "kind":"release","file_ids":selected,
            "release":{"source":"musicbrainz","id":RELEASE,"revision":detail["revision"]},
            "matches":matches,"scope":"matched","fields":["title"],"prefer_cache":prefer_cache
        })
    };
    let retired_only = fixture
        .preview(release(&[&retired], &[&retired], true))
        .await?;
    let replaced_before_scan = fixture
        .preview(release(&[&retired], &[&retired], false))
        .await?;
    let reviewed = fixture
        .preview(release(
            &[&moved, &peer, &retired, &unmatched],
            &[&moved, &peer, &retired],
            false,
        ))
        .await?;
    assert_eq!(reviewed["target_count"], 3);
    assert_eq!(
        fixture.refinement_preferences(&[&moved, &peer]).await?,
        json!({"config":null,"selection_directory":"Inbox"})
    );

    fs::rename(root.join(MOVING), root.join(MOVED))?;
    let original = tempfile::tempdir()?;
    fs::rename(root.join(REPLACED), original.path().join("Original.wav"))?;
    write_wav(&root.join(REPLACED), "Replacement title", None)?;
    let invalid = fixture
        .accept_with_memory(&replaced_before_scan, Some(true))
        .await?;
    fixture
        .wait_job_status(&invalid.id, JobStatus::Failed)
        .await?;
    assert_eq!(
        fixture.refinement_preferences(&[&peer]).await?,
        json!({"config":null,"selection_directory":"Inbox/A/y"})
    );
    fixture.scan().await?;
    assert_eq!(fixture.file_id(MOVED).await?, moved);
    let replacement = fixture.file_id(REPLACED).await?;
    assert_ne!(replacement, retired);

    let (accepted, duplicate) = tokio::join!(
        fixture.accept_with_memory(&reviewed, Some(true)),
        fixture.accept_with_memory(&reviewed, Some(true)),
    );
    let accepted = accepted?;
    assert_eq!(accepted.id, duplicate?.id);
    assert!(!accepted.tagging.prefer_cache);
    let (job, _) = fixture
        .job_results(&accepted.id, JobStatus::PartiallyFailed)
        .await?;
    assert_eq!((job.updated, job.failed), (2, 1));
    for (id, title) in [
        (&replacement, "Replacement title"),
        (&unmatched, "Local title"),
    ] {
        assert_eq!(
            fixture.file_by_id(id).await?.tags.title.as_deref(),
            Some(title)
        );
    }

    let saved = |source: &str, selected: &str, prefer_cache: bool| {
        json!({
            "config": {"kind":"refine", "prefer_cache":prefer_cache},
            "source_directory": source,
            "selection_directory": selected,
        })
    };
    let retired_job = fixture
        .accept_with_memory(&retired_only, Some(true))
        .await?;
    fixture
        .wait_job_status(&retired_job.id, JobStatus::Failed)
        .await?;
    let later_request = release(&[&later], &[&later], true);
    for remember in [None, Some(false)] {
        let preview = fixture.preview(later_request.clone()).await?;
        let accepted = fixture.accept_with_memory(&preview, remember).await?;
        assert!(accepted.tagging.prefer_cache);
        assert_eq!(
            fixture.accept_with_memory(&preview, Some(true)).await?.id,
            accepted.id
        );
        assert_eq!(
            fixture.refinement_preferences(&[&unmatched]).await?,
            saved("Inbox/A", "Inbox/AB", false)
        );
        fixture
            .wait_job_status(&accepted.id, JobStatus::Completed)
            .await?;
    }

    let latest = fixture.preview(later_request).await?;
    let latest = fixture.accept_with_memory(&latest, Some(true)).await?;
    fixture
        .wait_job_status(&latest.id, JobStatus::Completed)
        .await?;
    assert_eq!(
        fixture.accept_with_memory(&reviewed, Some(true)).await?.id,
        accepted.id
    );
    let patch = fixture
        .preview(json!({
            "kind":"bulk_patch","file_ids":[moved,peer],"patch":{"set":{"title":"Patched"}}
        }))
        .await?;
    let patch = fixture.accept_with_memory(&patch, Some(true)).await?;
    fixture
        .wait_job_status(&patch.id, JobStatus::Completed)
        .await?;
    assert_eq!(
        fixture.refinement_preferences(&[&moved, &peer]).await?,
        saved("Inbox/A", "Inbox/A", false)
    );
    let fallback_selections: &[(&[&str], &str)] = &[
        (&[&moved], "Inbox/A/x"),
        (&[&replacement], "Inbox/Old"),
        (&[&unmatched], "Inbox/AB"),
        (&[&unmatched, &later], "Inbox"),
    ];
    for (ids, directory) in fallback_selections {
        assert_eq!(
            fixture.refinement_preferences(ids).await?,
            saved("Inbox/Later", directory, true),
            "{ids:?}"
        );
    }

    server.abort();
    Ok(())
}

#[tokio::test]
async fn rejects_invalid_requests_and_other_refinement_entry_points() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    let file_id = uuid::Uuid::new_v4().to_string();
    for invalid in [
        json!({"kind":"bulk_patch","file_ids":[],"patch":{"set":{"track":1}}}),
        json!({"kind":"bulk_patch","file_ids":[file_id,file_id],"patch":{"set":{"track":1}}}),
        json!({"kind":"single_file","file_id":file_id,"revision":"not-a-hash","patch":{"set":{"title":"t"}}}),
        json!({"kind":"bulk_patch","file_ids":[file_id],"patch":{"set":{}}}),
        json!({"kind":"bulk_patch","file_ids":[file_id],"patch":{"set":{"track":"2"}}}),
        json!({"kind":"bulk_patch","file_ids":[file_id],"patch":{"set":{"track":1},"clear":["track"]}}),
        json!({"kind":"bulk_patch","file_ids":[file_id],"patch":{"clear":["unknown"]}}),
    ] {
        assert_eq!(
            fixture.json("POST", PREVIEW, invalid.clone()).await?,
            (
                StatusCode::BAD_REQUEST,
                json!({"code":"invalid_refinement"})
            ),
            "{invalid}"
        );
    }
    assert_eq!(
        fixture
            .json("POST", JOBS, json!({"confirmation_id":file_id}))
            .await?,
        (
            StatusCode::NOT_FOUND,
            json!({"code":"refinement_confirmation_unavailable"})
        )
    );
    for (uri, payload, code) in [
        ("/api/jobs", json!({"kind":"refine"}), "invalid_job"),
        (
            "/api/sources",
            json!({"directory":"Inbox","plans":[{"id":"edit","name":"Edit","steps":[{
                "id":"edit","mode":"whole_directory","task":{"kind":"inline","config":{"kind":"refine"}}
            }]}]}),
            "invalid_source",
        ),
    ] {
        assert_eq!(
            fixture.json("POST", uri, payload).await?,
            (StatusCode::BAD_REQUEST, json!({"code":code})),
        );
    }
    for uri in [
        "/api/refinement/files",
        "/api/refinement/releases?source=invalid&q=Title&kind=album",
        "/api/refinement/releases?source=musicbrainz&q=Title&kind=invalid",
        "/api/refinement/releases/invalid/release-id",
    ] {
        assert_eq!(
            fixture.json("GET", uri, Value::Null).await?,
            (
                StatusCode::BAD_REQUEST,
                json!({"code":"invalid_refinement"})
            ),
            "{uri}",
        );
    }
    assert_eq!(
        fixture.json("GET", "/api/jobs", Value::Null).await?,
        (StatusCode::OK, json!([])),
    );
    Ok(())
}

#[tokio::test]
async fn catalogs_list_configured_services_and_report_unavailable_catalogs() -> Result<()> {
    let fixture = Fixture::new(Providers::new()?).await?;
    assert_eq!(
        fixture
            .json("GET", "/api/refinement/catalogs", Value::Null)
            .await?,
        (
            StatusCode::OK,
            json!(["musicbrainz", "qqmusic", "netease", "kugou", "migu", "kuwo"])
        ),
    );
    for uri in [
        "/api/refinement/releases?source=discogs&q=An+album&kind=album",
        "/api/refinement/releases/discogs/123",
    ] {
        assert_eq!(
            fixture.json("GET", uri, Value::Null).await?,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code":"catalog_unavailable"})
            ),
        );
    }
    for (uri, body) in [
        (
            "/api/jobs",
            json!({"kind":"tag","tagging":{"catalogs":["discogs"]}}),
        ),
        (
            "/api/sources",
            json!({"directory":"Inbox","plans":[{"id":"tag","name":"Tag","steps":[{
                "id":"tag","mode":"incremental","task":{"kind":"inline",
                    "config":{"kind":"tag","tagging":{"catalogs":["discogs"]}}}
            }]}]}),
        ),
    ] {
        assert_eq!(
            fixture.json("POST", uri, body).await?,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code":"catalog_unavailable"})
            )
        );
    }
    Ok(())
}

#[tokio::test]
async fn ordered_tagging_fetches_only_pending_fields_and_reports_partial_updates() -> Result<()> {
    use axum::{Json, extract::Request, response::IntoResponse};
    use musicdrawer::domain::tagging::TagField;
    use std::sync::{Arc, Mutex};

    const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
    const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
    const LYRICS: &str = "Words from the first catalog";
    let requests = Arc::new(Mutex::new(Vec::new()));
    let calls = requests.clone();
    let service = Router::new().fallback(move |request: Request| {
        let calls = calls.clone();
        async move {
            let path = request.uri().path();
            calls.lock().unwrap().push(path.to_owned());
            let recording = json!({
                "id":RECORDING,"title":"Song","length":1,
                "artist-credit":[{"name":"Original artist"}],
                "releases":[{"id":RELEASE,"title":"Record"}]
            });
            match path {
                "/api/search/get" => Json(json!({"code":200,"result":{
                    "songCount":1,"hasMore":false,"songs":[{"id":91,"name":"Song",
                        "artists":[{"name":"Original artist"}],"album":{"id":12,"name":"Record"}}]
                }})).into_response(),
                "/api/album/12" => Json(json!({"code":200,"album":{
                    "id":12,"name":"Record","size":1,"songs":[{
                        "id":91,"name":"Song","no":4,"disc":"01","artists":[{"name":"Original artist"}]
                    }]
                }})).into_response(),
                "/api/song/lyric" => Json(json!({"code":200,"lrc":{"lyric":LYRICS}})).into_response(),
                "/ws/2/recording" => Json(json!({"count":1,"recordings":[recording]})).into_response(),
                "/ws/2/release" => Json(json!({
                    "release-count":1,"release-offset":0,"releases":[{"id":RELEASE,"title":"Record"}]
                })).into_response(),
                path if path == format!("/ws/2/release/{RELEASE}") =>
                    Json(json!({"id":RELEASE,"title":"Record","media":[{"position":1,"tracks":[{
                        "title":"Song","position":4,"length":1,"recording":recording
                    }]}]})).into_response(),
                path if path == format!("/release/{RELEASE}/front-500") =>
                    (&b"\x89PNG\r\n\x1a\nfixture"[..]).into_response(),
                "/api/get" => Json(json!({"plainLyrics":"Words from the second catalog"})).into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let providers = Providers::with_endpoints(&base, &base, &base)?
        .with_netease(&base)?
        .with_qqmusic(&base)?;
    let fixture = Fixture::new(providers).await?;
    let path = fixture.root.path().join(FIRST);
    write_wav(&path, "Song", None)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Song".into());
    tag.set_artist("Original artist".into());
    tag.set_comment("Keep this text".into());
    tag.save_to_path(&path, WriteOptions::default())?;

    let (_, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({
                "kind":"tag","directory":"Inbox","tagging":{
                    "catalogs":["netease","musicbrainz","qqmusic"],"fields":["lyrics","artwork"]
                }
            }),
            JobKind::Tag,
            JobStatus::Completed,
        )
        .await?;
    assert_eq!(items[0].status, ItemStatus::Updated);
    assert!(items[0].updated_fields.contains(&TagField::Lyrics));
    assert!(items[0].updated_fields.contains(&TagField::Artwork));
    assert!(items[0].missing.is_empty());
    let file = fixture.file(FIRST).await?;
    assert_eq!(file.tags.lyrics.as_deref(), Some(LYRICS));
    assert_eq!(file.tags.album, None);
    assert_eq!(file.tags.track, None);
    let calls = std::mem::take(&mut *requests.lock().unwrap());
    let lyric_index = calls
        .iter()
        .position(|call| call == "/api/song/lyric")
        .context("no first-source lyrics")?;
    let cover_index = calls
        .iter()
        .position(|call| call.ends_with("/front-500"))
        .context("no second-source cover")?;
    assert!(lyric_index < cover_index);
    assert!(
        !calls
            .iter()
            .any(|call| call == "/api/get" || call.contains("client_search_cp"))
    );

    let bytes = fs::read(&path)?;
    let (_, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({
                "kind":"tag","directory":"Inbox","tagging":{
                    "catalogs":["netease","musicbrainz"],"fields":["lyrics","artwork"]
                }
            }),
            JobKind::Tag,
            JobStatus::Completed,
        )
        .await?;
    assert_eq!(items[0].status, ItemStatus::Unchanged);
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(fs::read(&path)?, bytes);

    let (_, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({
                "kind":"tag","directory":"Inbox","tagging":{
                    "catalogs":["netease"],"fields":["track","date"]
                }
            }),
            JobKind::Tag,
            JobStatus::Completed,
        )
        .await?;
    assert_eq!(items[0].status, ItemStatus::Updated);
    assert_eq!(items[0].updated_fields, [TagField::Track]);
    assert_eq!(items[0].missing, ["date"]);
    assert_eq!(
        fixture.file(FIRST).await?.tags.lyrics.as_deref(),
        Some(LYRICS)
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn unattended_tagging_uses_a_unique_catalog_edition_and_skips_incomplete_searches()
-> Result<()> {
    use axum::{Json, extract::Query, routing::get};
    use std::collections::HashMap;
    let service = Router::new()
        .route("/database/search", get(|Query(query): Query<HashMap<String,String>>| async move {
            let album = &query["release_title"];
            let truncated = album == "Many editions";
            Json(json!({
                "pagination":{"page":1,"pages":if truncated {2} else {1},"items":if truncated {30} else {1},"per_page":25},
                "results":[{"id":17,"type":"release","title":format!("Artist - {album}")}]
            }))
        }))
        .route("/releases/17", get(|| async {
            Json(json!({
                "id":17, "title":"Studio album", "artists":[{"name":"Artist"}],
                "released":"2004-04-01","tracklist":[{"position":"1-03","type_":"track","title":"Song"}]
            }))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let providers =
        Providers::with_endpoints(&base, &base, &base)?.with_discogs(&base, "test-token".into())?;
    let fixture = Fixture::new(providers).await?;
    for (file, album) in [(FIRST, "Studio album"), (SECOND, "Many editions")] {
        let path = fixture.root.path().join(file);
        write_wav(&path, "Song", None)?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Song".to_owned());
        tag.set_album(album.to_owned());
        tag.set_artist("Artist".to_owned());
        tag.save_to_path(path, WriteOptions::default())?;
    }
    let unchanged = fs::read(fixture.root.path().join(SECOND))?;
    let (job, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox","tagging":{"catalogs":["discogs"]}}),
            JobKind::Tag,
            JobStatus::Completed,
        )
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 1, 0),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|i| i.path == SECOND && i.reason.as_deref() == Some("ambiguous_match"))
    );
    let tags = fixture.file(FIRST).await?.tags;
    assert_eq!(tags.date.as_deref(), Some("2004-04-01"));
    assert_eq!((tags.track, tags.disc), (Some(3), Some(1)));
    assert_eq!(tags.release_id, None);
    assert_eq!(fs::read(fixture.root.path().join(SECOND))?, unchanged);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn loose_track_search_can_fill_album_and_provider_lyrics() -> Result<()> {
    use axum::{Json, extract::Query, routing::get};
    use std::collections::HashMap;
    let service = Router::new()
        .route("/api/search/get", get(|Query(query): Query<HashMap<String,String>>| async move {
            assert_eq!(query["type"], "1");
            assert!(query["s"].contains("Original artist") && query["s"].contains("Loose song"));
            Json(json!({"code":200,"result":{"songCount":1,"hasMore":false,"songs":[{
                "id":91,"name":"Loose song","artists":[{"name":"Original artist"}],
                "album":{"id":12,"name":"Record"}
            }]}}))
        }))
        .route("/api/album/12", get(|| async {
            Json(json!({"code":200,"album":{"id":12,"name":"Record","size":1,
                "artist":{"name":"Various Artists"},"songs":[{
                    "id":91,"name":"Loose song","no":4,"disc":"01","artists":[{"name":"Original artist"}]
                }]}}))
        }))
        .route("/api/song/lyric", get(|Query(query): Query<HashMap<String,String>>| async move {
            assert_eq!(query["id"], "91");
            Json(json!({"code":200,"lrc":{"lyric":"Words for the selected recording"}}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let fixture =
        Fixture::new(Providers::with_endpoints(&base, &base, &base)?.with_netease(&base)?).await?;
    write_wav(&fixture.root.path().join(FIRST), "Loose song", None)?;
    let (job, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox",
        "tagging":{"catalogs":["netease"],"overwrite":true}}),
            JobKind::Tag,
            JobStatus::Completed,
        )
        .await?;
    assert_eq!(
        (job.updated, job.failed, job.skipped),
        (1, 0, 0),
        "{items:?}"
    );
    let tags = fixture.file(FIRST).await?.tags;
    assert_eq!(tags.album.as_deref(), Some("Record"));
    assert_eq!(tags.album_artist.as_deref(), Some("Various Artists"));
    assert_eq!(tags.track, Some(4));
    assert_eq!(
        tags.lyrics.as_deref(),
        Some("Words for the selected recording")
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn provider_access_errors_reach_manual_and_batch_users() -> Result<()> {
    use axum::{Json, routing::get};
    let service = Router::new()
        .route(
            "/api/search/get",
            get(|| async { Json(json!({"code":-462})) }),
        )
        .route(
            "/api/album/12",
            get(|| async { StatusCode::TOO_MANY_REQUESTS }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let fixture =
        Fixture::new(Providers::with_endpoints(&base, &base, &base)?.with_netease(&base)?).await?;
    let disk = fixture.root.path().join(FIRST);
    write_wav(&disk, "Loose song", None)?;
    let original = fs::read(&disk)?;
    let (job, items) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox",
        "tagging":{"catalogs":["netease"]}}),
            JobKind::Tag,
            JobStatus::Failed,
        )
        .await?;
    assert_eq!(job.failed, 1);
    assert_eq!(
        items[0].reason.as_deref(),
        Some("catalog_verification_required")
    );
    assert_eq!(fs::read(disk)?, original);
    for (route, status, code) in [
        (
            "/api/refinement/releases?source=netease&q=Song&kind=track",
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_verification_required",
        ),
        (
            "/api/refinement/releases/netease/12",
            StatusCode::TOO_MANY_REQUESTS,
            "catalog_rate_limited",
        ),
    ] {
        assert_eq!(
            fixture.json("GET", route, Value::Null).await?,
            (status, json!({"code":code}))
        );
    }
    server.abort();
    Ok(())
}
