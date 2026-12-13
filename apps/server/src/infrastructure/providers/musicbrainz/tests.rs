use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::Request,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use crate::{
    domain::{
        refinement::Catalog,
        source_cache::Confidence,
        tagging::{MatchMode, SearchHints},
    },
    infrastructure::{providers::AlbumQuery, storage::Store},
};

use super::*;

const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";

struct Fixture {
    origin: String,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn start(
        handler: impl Fn(Url) -> Response + Clone + Send + Sync + 'static,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let router = Router::new().fallback(move |request: Request| async move {
            handler(Url::parse(&format!("http://fixture{}", request.uri())).unwrap())
        });
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Ok(Self { origin, server })
    }

    fn providers(&self) -> Result<Providers> {
        Providers::with_endpoints(&self.origin, &self.origin, &self.origin)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn recording() -> Value {
    json!({"id": RECORDING, "title": "Song", "length": 178000, "artist-credit": [{"name": "Artist"}]})
}

fn release(date: &str, count: usize) -> Value {
    json!({
        "id": RELEASE, "title": "Album", "date": date, "country": "JP",
        "artist-credit": [{"name": "Album Artist"}], "label-info": [{"catalog-number":"CAT-1"}],
        "media": [{"position": 1, "format": "CD", "track-count": count, "tracks": [{
            "position": 1, "title": "Song", "length": 180000, "recording": recording()
        }]}],
        "unrecognized": {"discard": true}
    })
}

fn hints() -> SearchHints {
    SearchHints {
        title: Some("Song".into()),
        artist: Some("Artist".into()),
        album: Some("Album".into()),
        duration_ms: Some(181_000),
        ..Default::default()
    }
}

#[test]
fn release_cache_validation_requires_verified_track_data() -> Result<()> {
    let complete = release("2001-03", 1);
    let parsed: Release = serde_json::from_value(complete.clone())?;
    assert!(parsed.cacheable());
    assert!(serde_json::to_value(parsed)?.get("unrecognized").is_none());
    let mut without_count = complete.clone();
    without_count["media"][0]
        .as_object_mut()
        .unwrap()
        .remove("track-count");
    assert!(serde_json::from_value::<Release>(without_count)?.cacheable());

    for (pointer, replacement) in [
        ("/date", json!("2002-02-29")),
        ("/title", json!("Album\u{0000}")),
        ("/media/0/track-count", json!(2)),
        ("/media/0/track-count", json!(usize::MAX)),
        ("/media/0/tracks/0/position", json!(0)),
        (
            "/media/0/tracks/0/recording/artist-credit/0/name",
            json!(" "),
        ),
    ] {
        let mut malformed = complete.clone();
        *malformed.pointer_mut(pointer).unwrap() = replacement;
        assert!(
            !serde_json::from_value::<Release>(malformed)?.cacheable(),
            "{pointer}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn complete_release_cache_is_shared_across_tagging_manual_and_date_details() -> Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let fixture = Fixture::start(move |url| {
        assert_eq!(url.path(), format!("/ws/2/release/{RELEASE}"));
        assert!(
            url.query_pairs().any(|(name, value)| {
                name == "inc" && value == "recordings+artist-credits+labels"
            })
        );
        match count.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Json(json!({"id": RELEASE, "title": "Album", "date": "2000"})).into_response(),
            2 => Json(release("2000", 2)).into_response(),
            3 => Json(release("2001", 1)).into_response(),
            4 => Json(release("2002", 1)).into_response(),
            5 => "invalid JSON".into_response(),
            _ => panic!("unexpected release request"),
        }
    })
    .await?;
    let temp = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        temp.path().join("cache.sqlite").display()
    );
    let mut providers = fixture.providers()?;
    providers.use_cache(Store::connect(&url).await?, temp.path().to_owned());
    let id = Uuid::parse_str(RELEASE)?;

    let (manual, usage) = providers
        .lookup_scope(true, providers.musicbrainz_detail(id))
        .await;
    assert!(manual?.unwrap().tracks.is_empty());
    assert_eq!(usage.cache_hits, 0);
    let known = BTreeMap::from([(RELEASE.into(), false)]);
    let (date, usage) = providers
        .lookup_scope(
            true,
            providers.album_info(
                Catalog::Musicbrainz,
                AlbumQuery {
                    title: "Album",
                    artist: None,
                    date: None,
                    tracks: &[],
                    verified: Some((RELEASE, Confidence::Strict)),
                    native_release: true,
                    hints: &known,
                    mode: MatchMode::Strict,
                },
            ),
        )
        .await;
    assert_eq!(date?.unwrap().date.as_deref(), Some("2000"));
    assert_eq!(usage.cache_hits, 0);
    let (incomplete, usage) = providers
        .lookup_scope(true, providers.musicbrainz_date_detail(id))
        .await;
    assert!(incomplete?.is_none());
    assert_eq!(usage.cache_hits, 0);

    let hints = SearchHints {
        release_id: Some(RELEASE.into()),
        ..hints()
    };
    let criteria = MatchCriteria::new(&hints, MatchMode::Strict).unwrap();
    let (matched, usage) = providers
        .lookup_scope(true, providers.musicbrainz_match(&criteria))
        .await;
    assert_eq!(matched?.unwrap().tags.date.as_deref(), Some("2001"));
    assert_eq!(requests.load(Ordering::Relaxed), 4);
    assert_eq!(usage.cache_hits, 0);

    drop(providers);
    let mut providers = fixture.providers()?;
    providers.use_cache(Store::connect(&url).await?, temp.path().to_owned());
    let (manual, usage) = providers
        .lookup_scope(true, providers.musicbrainz_detail(id))
        .await;
    let manual = manual?.unwrap();
    assert_eq!(manual.release.catalog_number.as_deref(), Some("CAT-1"));
    assert_eq!(manual.release.format.as_deref(), Some("CD"));
    assert_eq!(manual.tracks[0].recording_id.as_deref(), Some(RECORDING));
    assert_eq!(usage.cache_hits, 1);
    let (date, usage) = providers
        .lookup_scope(true, providers.musicbrainz_date_detail(id))
        .await;
    assert_eq!(date?.unwrap().release.date.as_deref(), Some("2001"));
    assert_eq!(usage.cache_hits, 1);

    let (fresh, usage) = providers
        .lookup_scope(false, providers.musicbrainz_detail(id))
        .await;
    assert_eq!(fresh?.unwrap().release.date.as_deref(), Some("2002"));
    assert_eq!(usage.cache_hits, 0);
    let (error, _) = providers
        .lookup_scope(false, providers.musicbrainz_detail(id))
        .await;
    assert!(error.is_err());
    let (matched, usage) = providers
        .lookup_scope(true, providers.musicbrainz_match(&criteria))
        .await;
    assert_eq!(matched?.unwrap().tags.date.as_deref(), Some("2002"));
    assert_eq!(usage.cache_hits, 1);

    let wrong = SearchHints {
        artist: Some("Other Artist".into()),
        ..hints
    };
    let criteria = MatchCriteria::new(&wrong, MatchMode::Strict).unwrap();
    let (matched, usage) = providers
        .lookup_scope(true, providers.musicbrainz_match(&criteria))
        .await;
    assert_eq!(matched?.err(), Some(NO_MATCH));
    assert_eq!(usage.cache_hits, 1);
    assert_eq!(requests.load(Ordering::Relaxed), 6);
    Ok(())
}

#[tokio::test]
async fn only_complete_recording_browse_is_reused_while_keyword_search_stays_fresh() -> Result<()> {
    let searches = Arc::new(AtomicUsize::new(0));
    let browses = Arc::new(AtomicUsize::new(0));
    let details = Arc::new(AtomicUsize::new(0));
    let (search, browse, detail) = (searches.clone(), browses.clone(), details.clone());
    let fixture = Fixture::start(move |url| match url.path() {
        "/ws/2/recording" => {
            search.fetch_add(1, Ordering::Relaxed);
            assert!(url.query_pairs().any(|(name, _)| name == "query"));
            Json(json!({"count": 1, "recordings": [recording()]})).into_response()
        }
        "/ws/2/release" => {
            assert!(
                url.query_pairs()
                    .any(|(name, value)| name == "recording" && value == RECORDING)
            );
            let count = if browse.fetch_add(1, Ordering::Relaxed) == 0 {
                2
            } else {
                1
            };
            Json(json!({"release-count": count, "release-offset": 0,
                "releases": [{"id": RELEASE, "title": "Album"}]}))
            .into_response()
        }
        path if path == format!("/ws/2/release/{RELEASE}") => {
            detail.fetch_add(1, Ordering::Relaxed);
            Json(release("2001", 1)).into_response()
        }
        path => panic!("unexpected fixture request {path}"),
    })
    .await?;
    let temp = tempfile::tempdir()?;
    let mut providers = fixture.providers()?;
    providers.use_cache(
        Store::connect("sqlite::memory:").await?,
        temp.path().to_owned(),
    );
    let hints = hints();
    let criteria = MatchCriteria::new(&hints, MatchMode::Strict).unwrap();
    let (partial, _) = providers
        .lookup_scope(true, providers.musicbrainz_match(&criteria))
        .await;
    assert_eq!(partial?.err(), Some(AMBIGUOUS_MATCH));
    for hits in [0, 2] {
        let (matched, usage) = providers
            .lookup_scope(true, providers.musicbrainz_match(&criteria))
            .await;
        assert_eq!(matched?.unwrap().duration_ms, Some(180_000));
        assert_eq!(usage.cache_hits, hits);
    }
    assert_eq!(searches.load(Ordering::Relaxed), 3);
    assert_eq!(browses.load(Ordering::Relaxed), 2);
    assert_eq!(details.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn a_valid_release_hit_does_not_wait_for_provider_cooldown() -> Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let fixture = Fixture::start(move |_| {
        if count.fetch_add(1, Ordering::Relaxed) == 0 {
            Json(release("2001", 1)).into_response()
        } else {
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "600")],
            )
                .into_response()
        }
    })
    .await?;
    let temp = tempfile::tempdir()?;
    let mut providers = fixture.providers()?;
    providers.use_cache(
        Store::connect("sqlite::memory:").await?,
        temp.path().to_owned(),
    );
    let release = Uuid::parse_str(RELEASE)?;
    let request = |prefer| providers.lookup_scope(prefer, providers.musicbrainz_detail(release));
    assert!(request(true).await.0?.is_some());
    assert!(request(false).await.0.is_err());
    let (detail, usage) =
        tokio::time::timeout(std::time::Duration::from_secs(2), request(true)).await?;
    assert_eq!(detail?.unwrap().release.date.as_deref(), Some("2001"));
    assert_eq!((usage.cache_hits, usage.network_requests), (1, 0));
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    Ok(())
}
