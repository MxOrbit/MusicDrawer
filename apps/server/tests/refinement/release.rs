use super::*;
use axum::{Json, routing::get};
use lofty::id3::v2::Id3v2Tag;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";

#[tokio::test]
async fn release_scopes_and_source_values_are_fixed_at_confirmation() -> Result<()> {
    let provider_changed = Arc::new(AtomicBool::new(false));
    let release_id = format!("/ws/2/release/{RELEASE}");
    let service = Router::new().route(
        &release_id,
        get({
            let provider_changed = provider_changed.clone();
            move || {
                let provider_changed = provider_changed.clone();
                async move {
                    let altered = provider_changed.load(Ordering::Relaxed);
                    Json(json!({
                        "id":RELEASE,"title":if altered {"Altered edition"} else {"Reviewed edition"},
                        "artist-credit":[{"name":"Release artist"}],
                        "media":[{"position":2,"tracks":[{
                            "title":"Catalog track","position":3,
                            "recording":{"id":RECORDING,"title":"Catalog track"}
                        }]}]
                    }))
                }
            }
        }),
    );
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
    change_tags(&fixture.root.path().join(SECOND), |tag| {
        tag.insert_text(ItemKey::AlbumArtist, "Release artist".into());
        tag.insert_text(ItemKey::RecordingDate, "2001".into());
    })?;
    fixture.scan().await?;
    let matched = fixture.file_id(FIRST).await?;
    let unmatched = fixture.file_id(SECOND).await?;
    assert_eq!(
        fixture
            .file_by_id(&matched)
            .await?
            .tags
            .album_artist
            .as_deref(),
        Some("Release artist")
    );
    let (status, detail) = fixture
        .json(
            "GET",
            &format!("/api/refinement/releases/musicbrainz/{RELEASE}"),
            Value::Null,
        )
        .await?;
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
    let all = fixture.preview(request("all")).await?;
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

    provider_changed.store(true, Ordering::Relaxed);
    assert_eq!(
        fixture.json("POST", PREVIEW, request("all")).await?,
        (
            StatusCode::CONFLICT,
            json!({"code":"refinement_release_changed"})
        )
    );

    let accepted = fixture.accept(&all).await?;
    let (job, rows) = fixture.job_results(&accepted.id).await?;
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
    server.abort();
    Ok(())
}
