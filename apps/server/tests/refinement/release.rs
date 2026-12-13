use super::*;
use axum::{Json, routing::get};
use lofty::id3::v2::Id3v2Tag;
use musicdrawer::domain::source_cache::{Confidence, MatchedSource};
use rustix::fs::{FlockOperation, flock};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
const PREVIOUS_RECORDING: &str = "12345678-1234-4abc-8abc-123456789013";

#[tokio::test]
async fn release_scopes_and_source_values_are_fixed_at_confirmation() -> Result<()> {
    const ALREADY_MATCHING: &str = "Inbox/Already matching.wav";
    let provider_changed = Arc::new(AtomicBool::new(false));
    let details = Arc::new(AtomicUsize::new(0));
    let unexpected = Arc::new(AtomicUsize::new(0));
    let detail_uri = format!("/api/refinement/releases/musicbrainz/{RELEASE}");
    let release_id = format!("/ws/2/release/{RELEASE}");
    let service = Router::new()
        .route(
            &release_id,
            get({
                let provider_changed = provider_changed.clone();
                let details = details.clone();
                move || async move {
                    details.fetch_add(1, Ordering::Relaxed);
                    let title = if provider_changed.load(Ordering::Relaxed) {
                        "Altered edition"
                    } else {
                        "Reviewed edition"
                    };
                    Json(json!({
                        "id":RELEASE,"title":title,
                        "artist-credit":[{"name":"Release artist"}],
                        "media":[{"position":2,"track-count":1,"tracks":[{
                            "title":"Catalog track","position":3,
                            "recording":{"id":RECORDING,"title":"Catalog track"}
                        }]}]
                    }))
                }
            }),
        )
        .fallback({
            let unexpected = unexpected.clone();
            move || async move {
                unexpected.fetch_add(1, Ordering::Relaxed);
                StatusCode::NOT_FOUND
            }
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, service).await });
    let fixture = Fixture::new(Providers::with_endpoints(&base, &base, &base)?).await?;
    let first = fixture.root.path().join(FIRST);
    write_wav(&first, "First local title", None)?;
    let tagged = Probe::open(&first)?.read()?;
    let mut primary = tagged.primary_tag().context("primary WAV tag")?.clone();
    primary.insert_text(ItemKey::AlbumArtist, "Release artist".into());
    let mut native = Id3v2Tag::from(primary);
    native.insert_user_text("ALBUM_ARTIST".into(), "Another artist".into());
    native.save_to_path(&first, WriteOptions::default())?;
    write_wav(
        &fixture.root.path().join(SECOND),
        "Second local title",
        None,
    )?;
    let unchanged_disk = fixture.root.path().join(ALREADY_MATCHING);
    write_wav(&unchanged_disk, "Indexed title", None)?;
    // A single native title frame also matches the writer's frame ordering.
    let mut native = Id3v2Tag::new();
    native.set_title("Indexed title".into());
    native.save_to_path(&unchanged_disk, WriteOptions::default())?;
    change_tags(&fixture.root.path().join(SECOND), |tag| {
        tag.insert_text(ItemKey::AlbumArtist, "Release artist".into());
        tag.insert_text(ItemKey::RecordingDate, "2001".into());
    })?;
    fixture.scan().await?;
    let matched = fixture.file_id(FIRST).await?;
    let unmatched = fixture.file_id(SECOND).await?;
    let unchanged = fixture.file_id(ALREADY_MATCHING).await?;
    assert_eq!(
        fixture
            .file_by_id(&matched)
            .await?
            .tags
            .album_artist
            .as_deref(),
        Some("Release artist")
    );
    let (status, detail) = fixture.json("GET", &detail_uri, Value::Null).await?;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let request = |scope: &str| {
        json!({
            "kind":"release","file_ids":[matched,unmatched],
            "release":{"source":"musicbrainz","id":RELEASE,"revision":detail["revision"]},
            "matches":[{"file_id":matched,"track_index":0}],"scope":scope,
            "fields":["title","album","album_artist","date","disc","track"]
        })
    };

    let only_matched = fixture.preview(request("matched")).await?;
    assert_eq!(only_matched["target_count"], 1);
    assert_eq!(only_matched["matched_count"], 1);
    assert_eq!(details.load(Ordering::Relaxed), 1);
    let mut refresh = request("all");
    refresh["prefer_cache"] = json!(false);
    let all = fixture.preview(refresh.clone()).await?;
    assert_eq!(all["target_count"], 2);
    assert_eq!(all["matched_count"], 1);
    assert_eq!(
        all["field_counts"],
        json!([
            {"field":"title","count":1,"replaced_count":1},
            {"field":"album","count":2,"replaced_count":0},
            {"field":"album_artist","count":2,"replaced_count":1},
            {"field":"track","count":1,"replaced_count":0},
            {"field":"disc","count":1,"replaced_count":0}
        ])
    );
    assert_eq!(details.load(Ordering::Relaxed), 2);
    assert!(
        fixture
            .source_links(&matched, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );

    provider_changed.store(true, Ordering::Relaxed);
    assert_eq!(
        fixture.json("GET", &detail_uri, Value::Null).await?,
        (StatusCode::OK, detail.clone())
    );
    assert_eq!(details.load(Ordering::Relaxed), 2);
    assert_eq!(
        fixture.json("POST", PREVIEW, refresh).await?,
        (
            StatusCode::CONFLICT,
            json!({"code":"refinement_release_changed"})
        )
    );
    assert_eq!(details.load(Ordering::Relaxed), 3);
    let (status, fresh) = fixture
        .json(
            "GET",
            &format!("{detail_uri}?prefer_cache=false"),
            Value::Null,
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_ne!(fresh["revision"], detail["revision"]);
    assert_eq!(details.load(Ordering::Relaxed), 4);
    assert_eq!(
        fixture
            .json(
                "GET",
                &format!("{detail_uri}?prefer_cache=maybe"),
                Value::Null
            )
            .await?,
        (
            StatusCode::BAD_REQUEST,
            json!({"code":"invalid_refinement"})
        )
    );

    let lock = fs::File::open(fixture.root.path().join("Inbox"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let accepted = fixture.accept(&all).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if fixture.store.deferred_file(&accepted.id, FIRST).await? {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let checkpoint: Value = serde_json::from_str(
        &fixture
            .store
            .file_intent(&accepted.id, FIRST)
            .await?
            .context("expected a deferred manual tag intent")?,
    )?;
    assert_eq!(checkpoint["source_links"][0]["track_id"], RECORDING);
    assert!(
        fixture
            .source_links(&matched, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );
    let (status, body) = fixture
        .json(
            "POST",
            &format!("/api/jobs/{}/cancel", accepted.id),
            Value::Null,
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let cancelled = fixture
        .wait_job_status(&accepted.id, JobStatus::Cancelled)
        .await?;
    assert!(!cancelled.tagging.prefer_cache);
    assert!(
        fixture
            .source_links(&matched, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );
    flock(&lock, FlockOperation::Unlock)?;
    let (status, body) = fixture
        .json(
            "POST",
            &format!("/api/jobs/{}/resume", accepted.id),
            Value::Null,
        )
        .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["tagging"]["prefer_cache"], false);
    let (job, rows) = fixture.job_results(&accepted.id).await?;
    assert!(!accepted.tagging.prefer_cache);
    assert!(!job.tagging.prefer_cache);
    assert_eq!(job.tagging.catalogs, [Catalog::Musicbrainz]);
    assert_eq!((job.updated, job.failed), (2, 0), "{rows:?}");
    let left = fixture.file_by_id(&matched).await?.tags;
    let right = fixture.file_by_id(&unmatched).await?.tags;
    assert_eq!(left.title.as_deref(), Some("Catalog track"));
    assert_eq!((left.disc, left.track), (Some(2), Some(3)));
    assert_eq!(right.title.as_deref(), Some("Second local title"));
    assert_eq!((right.disc, right.track), (None, None));
    assert_eq!(right.date.as_deref(), Some("2001"));
    for tags in [left, right] {
        assert_eq!(tags.album.as_deref(), Some("Reviewed edition"));
        assert_eq!(tags.album_artist.as_deref(), Some("Release artist"));
        assert_eq!(tags.artist.as_deref(), Some("Original artist"));
        assert!(tags.release_id.is_none());
    }
    let recorded = fixture.source_links(&matched, Catalog::Musicbrainz).await?;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].matched.confidence, Confidence::Manual);
    assert_eq!(recorded[0].matched.album_id, RELEASE);
    assert_eq!(recorded[0].matched.track_id.as_deref(), Some(RECORDING));
    assert!(
        fixture
            .source_links(&unmatched, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );

    let title_only = |id: &str| {
        json!({
            "kind":"release","file_ids":[id],
            "release":{"source":"musicbrainz","id":RELEASE,"revision":fresh["revision"]},
            "matches":[{"file_id":id,"track_index":0}],"scope":"matched","fields":["title"]
        })
    };
    let key = fixture.root_key()?;
    let (indexed, version) = fixture
        .store
        .inventory_target(&key, &unchanged)
        .await?
        .context("expected indexed no-op fixture")?;
    let indexed = indexed.media.context("missing indexed metadata")?;
    assert_eq!(indexed.title.as_deref(), Some("Indexed title"));
    let previous = SourceLink::new(
        MatchedSource {
            catalog: Catalog::Musicbrainz,
            album_id: RELEASE.into(),
            track_id: Some(PREVIOUS_RECORDING.into()),
            confidence: Confidence::Strict,
        },
        &indexed,
    );
    assert!(
        fixture
            .store
            .save_source_link(&key, &version, &previous)
            .await?
    );
    let inode = fs::metadata(&unchanged_disk)?.ino();
    native.set_title("Catalog track".into());
    native.save_to_path(&unchanged_disk, WriteOptions::default())?;
    assert_eq!(fs::metadata(&unchanged_disk)?.ino(), inode);
    let unchanged_bytes = fs::read(&unchanged_disk)?;
    let noop = fixture.preview(title_only(&unchanged)).await?;
    assert_eq!(
        fixture
            .source_links(&unchanged, Catalog::Musicbrainz)
            .await?,
        [previous]
    );
    let noop = fixture.accept(&noop).await?;
    let (job, rows) = fixture.job_results(&noop.id).await?;
    assert_eq!(
        (job.updated, job.unchanged, job.failed),
        (0, 1, 0),
        "{rows:?}"
    );
    assert!(job.tagging.prefer_cache);
    let recorded = fixture
        .source_links(&unchanged, Catalog::Musicbrainz)
        .await?;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].matched.confidence, Confidence::Manual);
    assert_eq!(recorded[0].matched.track_id.as_deref(), Some(RECORDING));
    assert!(!recorded[0].track_current(&indexed));
    let mut on_disk = indexed;
    on_disk.title = Some("Catalog track".into());
    assert!(recorded[0].track_current(&on_disk));
    assert_eq!(fs::read(&unchanged_disk)?, unchanged_bytes);

    let stale = fixture.preview(title_only(&unmatched)).await?;
    change_tags(&fixture.root.path().join(SECOND), |tag| {
        tag.set_title("Changed after review".into());
    })?;
    let stale = fixture.accept(&stale).await?;
    let (job, rows) = fixture.job_results(&stale.id).await?;
    assert_eq!((job.updated, job.failed), (0, 1), "{rows:?}");
    assert!(
        fixture
            .source_links(&unmatched, Catalog::Musicbrainz)
            .await?
            .is_empty()
    );
    assert_eq!(details.load(Ordering::Relaxed), 4);
    assert_eq!(unexpected.load(Ordering::Relaxed), 0);

    server.abort();
    Ok(())
}
