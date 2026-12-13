use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::Request,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle, time::Instant};

use super::*;
use crate::domain::source_cache::Confidence;

const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
const OTHER_RELEASE: &str = "87654321-1234-4abc-8abc-123456789013";
const COVER: &[u8] = b"\x89PNG\r\n\x1a\nfixture";

struct Fixture {
    providers: Providers,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn start(handler: impl Fn(Url) -> Response + Clone + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let providers = Providers::with_endpoints(&origin, &origin, &origin).unwrap();
        let app = Router::new().fallback(move |request: Request| async move {
            assert!(
                request.headers()[header::USER_AGENT]
                    .to_str()
                    .unwrap()
                    .starts_with("MusicDrawer/")
            );
            let url = Url::parse(&format!("http://fixture{}", request.uri())).unwrap();
            handler(url)
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { providers, server }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn hints() -> SearchHints {
    SearchHints {
        title: Some("La \"Lune\"".into()),
        artist: Some("Artist & Guest".into()),
        album: Some("Album".into()),
        track: Some(2),
        duration_ms: Some(180_100),
        ..Default::default()
    }
}

fn recording(release_ids: &[&str]) -> Value {
    let releases: Vec<_> = release_ids
        .iter()
        .map(|id| json!({"id": id, "title": "Album"}))
        .collect();
    json!({
        "id": RECORDING,
        "title": "La \"Lune\"",
        "length": 180_000,
        "artist-credit": [{"name": "Artist", "joinphrase": " & "}, {"name": "Guest"}],
        "releases": releases
    })
}

fn search(release_ids: &[&str]) -> Response {
    Json(json!({"count": 1, "recordings": [recording(release_ids)]})).into_response()
}

fn browse(url: &Url, release_ids: &[&str]) -> Response {
    assert!(
        url.query_pairs()
            .any(|(key, value)| key == "recording" && value == RECORDING)
    );
    let releases: Vec<_> = release_ids
        .iter()
        .map(|id| json!({"id": id, "title": "Album"}))
        .collect();
    Json(json!({
        "release-count": releases.len(),
        "release-offset": 0,
        "releases": releases,
    }))
    .into_response()
}

fn release(id: &str, duplicate: bool, length: u64) -> Response {
    let track = json!({
        "title": "La \"Lune\"",
        "position": 2,
        "length": length,
        "recording": recording(&[])
    });
    let mut media = vec![json!({"position": 2, "tracks": [track]})];
    if duplicate {
        media.push(json!({"position": 3, "tracks": [track]}));
    }
    Json(json!({
        "id": id,
        "title": "Album",
        "date": "2020-01-01",
        "artist-credit": [{"name": "Various Artists"}],
        "media": media
    }))
    .into_response()
}

#[tokio::test]
async fn verifies_release_and_fetches_requested_artwork_and_timed_lyrics() {
    let fixture = Fixture::start(|url| match url.path() {
        "/ws/2/recording" => {
            let query = url.query_pairs().find(|(key, _)| key == "query").unwrap().1;
            assert_eq!(
                query,
                r#"recording:"La \"Lune\"" AND artist:"Artist & Guest" AND release:"Album""#
            );
            search(&[RELEASE])
        }
        "/ws/2/release" => browse(&url, &[RELEASE]),
        path if path == format!("/ws/2/release/{RELEASE}") => {
            assert!(
                url.query_pairs()
                    .any(|(key, value)| key == "inc" && value == "recordings+artist-credits+labels")
            );
            release(RELEASE, false, 180_000)
        }
        path if path == format!("/release/{RELEASE}/front-500") => {
            (StatusCode::FOUND, [(header::LOCATION, "/cover")]).into_response()
        }
        "/cover" => COVER.into_response(),
        "/api/get" => {
            let pairs: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
            assert_eq!(pairs["track_name"], "La \"Lune\"");
            assert_eq!(pairs["artist_name"], "Artist & Guest");
            assert_eq!(pairs["album_name"], "Album");
            assert_eq!(pairs["duration"], "180");
            Json(json!({"syncedLyrics": "[00:01.00]Test", "plainLyrics": "Test"})).into_response()
        }
        path => panic!("unexpected fixture request {path}"),
    })
    .await;

    let lookup = fixture
        .providers
        .lookup_fields(&hints(), MatchMode::Strict, &TagField::ALL)
        .await
        .unwrap()
        .unwrap();
    assert!(lookup.asset_errors.is_empty());
    let tags = lookup.values;
    assert_eq!(tags.album_artist.as_deref(), Some("Various Artists"));
    assert_eq!(tags.artist.as_deref(), Some("Artist & Guest"));
    assert_eq!(tags.recording_id.as_deref(), Some(RECORDING));
    assert_eq!(tags.release_id.as_deref(), Some(RELEASE));
    assert_eq!(tags.date.as_deref(), Some("2020-01-01"));
    assert_eq!((tags.disc, tags.track), (Some(2), Some(2)));
    assert_eq!(tags.lyrics.as_deref(), Some("[00:01.00]Test"));
    assert_eq!(
        tags.artwork.unwrap(),
        Artwork {
            mime: "image/png".into(),
            data: COVER.into()
        }
    );
}

#[tokio::test]
async fn identical_releases_are_ambiguous_in_relaxed_mode() {
    let fixture = Fixture::start(|url| match url.path() {
        "/ws/2/recording" => search(&[RELEASE]),
        "/ws/2/release" => browse(&url, &[RELEASE, OTHER_RELEASE]),
        path if path == format!("/ws/2/release/{RELEASE}") => release(RELEASE, false, 180_000),
        path if path == format!("/ws/2/release/{OTHER_RELEASE}") => {
            release(OTHER_RELEASE, false, 180_000)
        }
        _ => panic!("optional lookup before a unique match"),
    })
    .await;
    assert_eq!(
        fixture
            .providers
            .lookup_fields(&hints(), MatchMode::Relaxed, &TagField::ALL)
            .await
            .unwrap()
            .unwrap_err(),
        "ambiguous_match",
    );
}

#[tokio::test]
async fn relaxed_permission_still_prefers_strict_over_a_nearby_edition() {
    let fixture = Fixture::start(|url| match url.path() {
        "/ws/2/recording" => search(&[RELEASE]),
        "/ws/2/release" => browse(&url, &[RELEASE, OTHER_RELEASE]),
        path if path == format!("/ws/2/release/{RELEASE}") => release(RELEASE, false, 184_000),
        path if path == format!("/ws/2/release/{OTHER_RELEASE}") => {
            release(OTHER_RELEASE, false, 180_000)
        }
        _ => panic!("date lookup requested an asset"),
    })
    .await;
    let result = fixture
        .providers
        .lookup_fields(&hints(), MatchMode::Relaxed, &[TagField::Date])
        .await
        .unwrap()
        .unwrap();
    let matched = result.matched.unwrap();
    assert_eq!(matched.album_id, OTHER_RELEASE);
    assert_eq!(matched.confidence, Confidence::Strict);
}

#[tokio::test]
async fn recording_search_cannot_authorize_a_different_release_track_or_disc() {
    let fixture = Fixture::start(|url| match url.path() {
        "/ws/2/recording" => search(&[RELEASE]),
        "/ws/2/release" => browse(&url, &[RELEASE, OTHER_RELEASE]),
        path if path == format!("/ws/2/release/{RELEASE}") => Json(json!({
            "id":RELEASE, "title":"Album", "media":[{"position":1, "tracks":[{
                "title":"La \"Lune\" (Live)", "position":2, "recording":recording(&[])
            }]}]
        }))
        .into_response(),
        path if path == format!("/ws/2/release/{OTHER_RELEASE}") => {
            release(OTHER_RELEASE, false, 180_000)
        }
        _ => panic!("requested assets for an unrelated track"),
    })
    .await;
    let hints = hints();
    let mut criteria = MatchCriteria::new(&hints, MatchMode::Relaxed).unwrap();
    criteria.disc = Some(1);
    assert_eq!(
        fixture
            .providers
            .lookup_recording(
                Ok(criteria),
                &TagField::ALL,
                &Contributions::default(),
                |_| panic!("unmatched release")
            )
            .await
            .unwrap()
            .unwrap_err(),
        "no_match"
    );
}

#[tokio::test]
async fn incompatible_edition_and_relaxed_track_do_not_request_assets() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let fixture = Fixture::start(move |url| {
        count.fetch_add(1, Ordering::SeqCst);
        assert_eq!(url.path(), format!("/ws/2/release/{RELEASE}"));
        release(RELEASE, false, 180_000)
    })
    .await;
    let mut prior = Contributions::default();
    prior
        .take_fields(
            Confidence::Strict,
            TagValues {
                album: Some("Album".into()),
                date: Some("2010".into()),
                ..Default::default()
            },
            None,
            &mut TagValues::default(),
            &mut vec![TagField::Date],
        )
        .unwrap();
    for (artist, reason) in [
        ("Artist & Guest", "different_release"),
        ("Artist", "strict_match_required"),
    ] {
        let hints = SearchHints {
            release_id: Some(RELEASE.into()),
            artist: Some(artist.into()),
            ..hints()
        };
        let result = fixture
            .providers
            .lookup_recording(
                MatchCriteria::new(&hints, MatchMode::Relaxed),
                &[TagField::Artwork, TagField::Lyrics],
                &prior,
                |_| panic!("shared an incompatible edition"),
            )
            .await
            .unwrap();
        assert_eq!(result.unwrap_err(), reason);
    }
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn release_duration_disambiguates_even_when_search_lengths_agree() {
    let fixture = Fixture::start(|url| match url.path() {
        "/ws/2/recording" => search(&[RELEASE, OTHER_RELEASE]),
        "/ws/2/release" => browse(&url, &[RELEASE, OTHER_RELEASE]),
        path if path == format!("/ws/2/release/{RELEASE}") => release(RELEASE, false, 180_000),
        path if path == format!("/ws/2/release/{OTHER_RELEASE}") => {
            release(OTHER_RELEASE, false, 195_000)
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    })
    .await;
    let tags = fixture
        .providers
        .lookup_fields(&hints(), MatchMode::Strict, &TagField::ALL)
        .await
        .unwrap()
        .unwrap()
        .values;
    assert_eq!(tags.release_id.as_deref(), Some(RELEASE));
}

#[tokio::test]
async fn known_ids_skip_search_but_still_require_a_unique_position() {
    let fixture = Fixture::start(|url| match url.path() {
        path if path == format!("/ws/2/release/{RELEASE}") => release(RELEASE, true, 180_000),
        _ => panic!("unexpected search or optional lookup"),
    })
    .await;
    let known = SearchHints {
        recording_id: Some(RECORDING.into()),
        release_id: Some(RELEASE.into()),
        ..Default::default()
    };
    assert_eq!(
        fixture
            .providers
            .lookup_fields(&known, MatchMode::Strict, &TagField::ALL)
            .await
            .unwrap()
            .unwrap_err(),
        "ambiguous_match"
    );
}

#[tokio::test]
async fn optional_failure_and_oversized_chunked_image_leave_core_tags() {
    let fixture = Fixture::start(|url| match url.path() {
        path if path == format!("/ws/2/release/{RELEASE}") => release(RELEASE, false, 180_000),
        path if path == format!("/release/{RELEASE}/front-500") => {
            let chunks = async_stream::stream! {
                for _ in 0..6 {
                    yield Ok::<_, std::io::Error>(vec![0; 1024 * 1024]);
                }
            };
            Body::from_stream(chunks).into_response()
        }
        "/api/get" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        path => panic!("unexpected fixture request {path}"),
    })
    .await;
    let known = SearchHints {
        recording_id: Some(RECORDING.into()),
        release_id: Some(RELEASE.into()),
        ..Default::default()
    };
    let lookup = fixture
        .providers
        .lookup_fields(&known, MatchMode::Strict, &TagField::ALL)
        .await
        .unwrap()
        .unwrap();
    let tags = lookup.values;
    assert_eq!(tags.track, Some(2));
    assert!(tags.artwork.is_none());
    assert!(tags.lyrics.is_none());
    let failed_fields: Vec<_> = lookup
        .asset_errors
        .iter()
        .map(|(field, _)| *field)
        .collect();
    assert_eq!(failed_fields, [TagField::Artwork, TagField::Lyrics]);
}

#[tokio::test]
async fn mandatory_http_failure_and_empty_search_are_distinct() {
    let fixture = Fixture::start(|url| {
        if url
            .query_pairs()
            .any(|(key, value)| key == "query" && value.contains("Missing"))
        {
            Json(json!({"count": 0, "recordings": []})).into_response()
        } else {
            StatusCode::BAD_GATEWAY.into_response()
        }
    })
    .await;
    assert_eq!(
        fixture
            .providers
            .lookup_fields(&SearchHints::default(), MatchMode::Strict, &TagField::ALL)
            .await
            .unwrap()
            .unwrap_err(),
        "insufficient_evidence",
    );
    assert!(
        fixture
            .providers
            .lookup_fields(&hints(), MatchMode::Strict, &TagField::ALL)
            .await
            .is_err()
    );
    let missing = SearchHints {
        title: Some("Missing".into()),
        ..hints()
    };
    assert_eq!(
        fixture
            .providers
            .lookup_fields(&missing, MatchMode::Strict, &TagField::ALL)
            .await
            .unwrap()
            .unwrap_err(),
        "no_match"
    );
}

#[tokio::test]
async fn incomplete_release_browse_cannot_confirm_a_unique_match() {
    let fixture = Fixture::start(|url| match url.path() {
        "/ws/2/recording" => search(&[RELEASE]),
        "/ws/2/release" => Json(json!({
            "release-count": 2,
            "release-offset": 0,
            "releases": [{"id": RELEASE, "title": "Album"}],
        }))
        .into_response(),
        _ => panic!("lookup with incomplete release browse"),
    })
    .await;
    assert_eq!(
        fixture
            .providers
            .lookup_fields(&hints(), MatchMode::Strict, &TagField::ALL)
            .await
            .unwrap()
            .unwrap_err(),
        "ambiguous_match",
    );
}

#[tokio::test]
async fn retries_musicbrainz_once_after_a_short_503_retry_after() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let fixture = Fixture::start({
        let attempts = attempts.clone();
        move |url| {
            assert_eq!(url.path(), "/ws/2/recording");
            match attempts.fetch_add(1, Ordering::Relaxed) {
                0 => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "2")],
                )
                    .into_response(),
                _ => (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "1")]).into_response(),
            }
        }
    })
    .await;
    let before = Instant::now();
    assert!(
        fixture
            .providers
            .lookup_fields(&hints(), MatchMode::Strict, &TagField::ALL)
            .await
            .is_err()
    );
    assert!(before.elapsed() >= Duration::from_secs(2));
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn manual_musicbrainz_calls_return_during_a_shared_429_cooldown() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let fixture = Fixture::start({
        let attempts = attempts.clone();
        move |_| {
            attempts.fetch_add(1, Ordering::Relaxed);
            let retry_after =
                httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(60));
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, retry_after)],
            )
                .into_response()
        }
    })
    .await;
    for _ in 0..2 {
        assert!(
            fixture
                .providers
                .lookup_fields(&hints(), MatchMode::Strict, &TagField::ALL)
                .await
                .is_err()
        );
    }
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn instrumental_response_is_not_a_source_of_lyrics() -> Result<()> {
    let fixture = Fixture::start(|_| {
        Json(json!({
            "instrumental":true,"plainLyrics":"unexpected","syncedLyrics":"[00:01.00]unexpected"
        }))
        .into_response()
    })
    .await;
    let values = TagValues {
        title: Some("Song".into()),
        artist: Some("Artist".into()),
        album: Some("Album".into()),
        ..Default::default()
    };
    assert!(
        fixture
            .providers
            .lyrics(&values, Some(180_000))
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn lyrics_require_consistent_identity_and_a_track_scoped_cache_key() -> Result<()> {
    use crate::domain::{
        refinement::Catalog,
        source_cache::{Confidence, MatchedSource},
    };
    let requests = Arc::new(AtomicUsize::new(0));
    let calls = requests.clone();
    let fixture = Fixture::start(move |_| {
        let mut body = json!({"trackName":"Song", "artistName":"Artist", "albumName":"Album", "duration":180, "plainLyrics":"Words"});
        if let Some(field) = ["trackName", "artistName", "albumName"].get(calls.fetch_add(1, Ordering::SeqCst)) {
            body[*field] = json!("Other");
        }
        Json(body).into_response()
    }).await;
    let mut keys = Vec::new();
    for (index, (album, song)) in [
        (RELEASE, Some(RECORDING)),
        (RELEASE, Some(RECORDING)),
        (RELEASE, Some(RECORDING)),
        (RELEASE, Some(RECORDING)),
        (OTHER_RELEASE, Some(RECORDING)),
        (RELEASE, Some("12345678-1234-4abc-8abc-123456789013")),
        (RELEASE, None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut lookup = TagLookup {
            values: TagValues {
                title: Some("Song".into()),
                artist: Some("Artist".into()),
                album: Some("Album".into()),
                ..Default::default()
            },
            matched: Some(MatchedSource {
                catalog: Catalog::Musicbrainz,
                album_id: album.into(),
                track_id: song.map(String::from),
                confidence: Confidence::Strict,
            }),
            ..Default::default()
        };
        fixture
            .providers
            .enrich(&mut lookup, None, &[TagField::Lyrics], Some(180_000))
            .await;
        if index < 3 {
            assert_eq!(lookup.asset_errors.len(), 1);
            assert!(lookup.values.lyrics.is_none());
            assert!(lookup.assets.lyrics.is_none());
        } else {
            assert_eq!(lookup.values.lyrics.as_deref(), Some("Words"));
            assert_eq!(lookup.assets.lyrics.is_some(), song.is_some());
            keys.extend(lookup.assets.lyrics);
        }
    }
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 3);
    Ok(())
}
