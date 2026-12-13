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
use reqwest::Url;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle, time::Instant};

use crate::domain::refinement::CatalogAccessError;

use super::*;

mod album_date;

const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
const OTHER_RELEASE: &str = "87654321-1234-4abc-8abc-123456789013";
const TOKEN: &str = "private-fixture-token";

struct Fixture {
    origin: String,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn serve(handler: impl Fn(Request) -> Response + Clone + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(move |request| async move { handler(request) });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { origin, server }
    }

    fn providers(&self) -> Providers {
        Providers::with_endpoints(&self.origin, &self.origin, &self.origin).unwrap()
    }

    fn authenticated(&self) -> Providers {
        self.providers()
            .with_discogs(&self.origin, TOKEN.into())
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn url(request: &Request) -> Url {
    Url::parse(&format!("http://fixture{}", request.uri())).unwrap()
}

fn mb_edition(id: &str) -> Value {
    json!({
        "id": id,
        "title": "Catalog Collection",
        "artist-credit": [{"name": "Various Artists"}],
        "country": "JP",
        "date": "2002-02-03",
        "label-info": [{"catalog-number": "JPN-001"}, {"catalog-number": null}],
        "media": [{"format": "CD"}, {"format": "CD"}]
    })
}

#[tokio::test]
async fn musicbrainz_searches_editions_by_album_or_recording_and_reads_exact_tracks() {
    let fixture = Fixture::serve(|request| {
        assert!(!request.headers().contains_key(header::AUTHORIZATION));
        let url = url(&request);
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["fmt"], "json");
        match url.path() {
            "/ws/2/release" => {
                assert_eq!(query["query"], r#"release:"Catalog \"Collection\"""#);
                assert_eq!(query["limit"], SEARCH_LIMIT.to_string());
                Json(json!({"releases": [mb_edition(RELEASE), mb_edition(OTHER_RELEASE)]})).into_response()
            }
            "/ws/2/recording" => {
                assert_eq!(query["query"], r#"recording:"Live & Loud""#);
                Json(json!({"recordings": [
                    {"releases": [{"id": RELEASE, "title": "Catalog Collection"}]},
                    {"releases": [mb_edition(RELEASE), mb_edition(OTHER_RELEASE)]},
                    {}
                ]})).into_response()
            }
            path if path == format!("/ws/2/release/{RELEASE}") => {
                assert_eq!(query["inc"], "recordings+artist-credits+labels");
                let mut edition = mb_edition(RELEASE);
                edition["media"] = json!([
                    {"position": 1, "format": "CD", "tracks": [{
                        "title": "Live & Loud", "position": 3,
                        "artist-credit": [{"name": "Act", "joinphrase": " feat. "}, {"name": "Guest"}],
                        "recording": {"id": RECORDING, "title": "Studio Name", "artist-credit": [{"name": "Act"}]}
                    }]},
                    {"position": 2, "format": "CD", "tracks": [{
                        "title": "Another", "position": 1,
                        "recording": {"id": RECORDING, "title": "Another", "artist-credit": [{"name": "Different Artist"}]}
                    }]}
                ]);
                Json(edition).into_response()
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }).await;

    let providers = fixture.authenticated();
    let albums = providers
        .search_releases(
            Catalog::Musicbrainz,
            SearchKind::Album,
            " Catalog \"Collection\" ",
        )
        .await
        .unwrap();
    assert_eq!(albums.len(), 2);
    assert_eq!(albums[0].id, RELEASE);
    assert_eq!(albums[0].catalog_number.as_deref(), Some("JPN-001"));
    assert_eq!(albums[0].country.as_deref(), Some("JP"));
    assert_eq!(albums[0].format.as_deref(), Some("CD"));
    let tracks = providers
        .search_releases(Catalog::Musicbrainz, SearchKind::Track, "Live & Loud")
        .await
        .unwrap();
    assert_eq!(tracks, albums);
    let detail = providers
        .release_detail(Catalog::Musicbrainz, RELEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.release, albums[0]);
    assert_eq!(detail.tracks.len(), 2);
    let first = &detail.tracks[0];
    let second = &detail.tracks[1];
    assert_eq!((first.disc, first.track), (Some(1), Some(3)));
    assert_eq!((second.disc, second.track), (Some(2), Some(1)));
    assert_eq!(first.artist.as_deref(), Some("Act feat. Guest"));
    assert_eq!(second.artist.as_deref(), Some("Different Artist"));
    assert_eq!(first.album_artist.as_deref(), Some("Various Artists"));
    assert_eq!(first.recording_id.as_deref(), Some(RECORDING));
    assert_eq!(first.release_id.as_deref(), Some(RELEASE));
    assert_eq!(first.date.as_deref(), Some("2002-02-03"));
}

#[tokio::test]
async fn discogs_searches_and_reads_compilation_with_authenticated_edition_evidence() {
    let fixture = Fixture::serve(|request| {
        let url = url(&request);
        assert_eq!(request.headers()[header::AUTHORIZATION], format!("Discogs token={TOKEN}"));
        assert!(!request.uri().to_string().contains(TOKEN));
        match url.path() {
            "/database/search" => {
                let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
                assert_eq!(query["type"], "release");
                assert_eq!(query["per_page"], SEARCH_LIMIT.to_string());
                if let Some(album) = query.get("release_title") {
                    assert_eq!(album, "Catalog & Collection");
                    assert!(!query.contains_key("track"));
                } else {
                    assert_eq!(query["track"], "First / Last");
                }
                Json(json!({"results": [
                    {"id": 410, "type": "master", "title": "Ignore master"},
                    {"id": 42, "type": "release", "title": "Various - Catalog & Collection", "year": "2002", "country": "Japan", "catno": "JP-42", "format": ["CD", "Compilation"]}
                ]})).into_response()
            }
            "/releases/42" => Json(json!({
                "id": 42, "title": "Catalog & Collection", "country": "Japan",
                "released": "2002-06-00", "year": 2002,
                "artists": [{"name": "Various"}],
                "labels": [{"catno": "JP-42"}, {"catno": "none"}],
                "formats": [{"name": "CD", "qty": "2", "descriptions": ["Compilation"]}],
                "tracklist": [
                    {"type_": "heading", "title": "Disc One", "position": ""},
                    {"type_": "track", "title": "First / Last", "position": "1-01", "artists": [{"name": "Performer (7)", "join": "&"}, {"name": "Guest", "anv": "Guest MC"}]},
                    {"type_": "index", "title": "Disc Two", "position": "", "sub_tracks": [
                        {"type_": "track", "title": "Last", "position": "CD2-03", "artists": [{"name": "Other Act"}]}
                    ]}
                ]
            })).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }).await;

    let mut expected = vec![
        Catalog::Musicbrainz,
        Catalog::Qqmusic,
        Catalog::Netease,
        Catalog::Kugou,
        Catalog::Migu,
        Catalog::Kuwo,
    ];
    assert_eq!(fixture.providers().catalogs(), expected);
    let providers = fixture.authenticated();
    expected.push(Catalog::Discogs);
    assert_eq!(providers.catalogs(), expected);
    let before = Instant::now();
    let albums = providers
        .search_releases(Catalog::Discogs, SearchKind::Album, "Catalog & Collection")
        .await
        .unwrap();
    let from_tracks = providers
        .clone()
        .search_releases(Catalog::Discogs, SearchKind::Track, "First / Last")
        .await
        .unwrap();
    assert!(before.elapsed() >= Duration::from_secs(1));
    assert_eq!(albums, from_tracks);
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].id, "42");
    assert_eq!(albums[0].artist.as_deref(), Some("Various"));
    assert_eq!(albums[0].catalog_number.as_deref(), Some("JP-42"));
    assert_eq!(albums[0].date.as_deref(), Some("2002"));
    let detail = providers
        .release_detail(Catalog::Discogs, "42")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.release.format.as_deref(), Some("2x CD, Compilation"));
    assert_eq!(detail.release.date.as_deref(), Some("2002-06"));
    assert_eq!(detail.release.country.as_deref(), Some("Japan"));
    assert_eq!(detail.tracks.len(), 2);
    let first = &detail.tracks[0];
    let last = &detail.tracks[1];
    assert_eq!((first.disc, first.track), (Some(1), Some(1)));
    assert_eq!((last.disc, last.track), (Some(2), Some(3)));
    assert_eq!(first.artist.as_deref(), Some("Performer & Guest MC"));
    assert_eq!(last.artist.as_deref(), Some("Other Act"));
    assert_eq!(first.album_artist.as_deref(), Some("Various"));
    assert!(
        detail
            .tracks
            .iter()
            .all(|row| row.recording_id.is_none() && row.release_id.is_none())
    );
}

#[tokio::test]
async fn discogs_requires_complete_and_clean_evidence_for_unattended_search() {
    let fixture = Fixture::serve(|request| {
        let url = url(&request);
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(url.path(), "/database/search");
        assert_eq!(query["page"], "1");
        let valid = json!({"id": 42, "type": "release", "title": "Act - Album"});
        let page = |pages, items| json!({"page": 1, "pages": pages, "items": items, "per_page": 25});
        let term = if let Some(track) = query.get("track") {
            assert_eq!(track, "Complete track");
            assert!(!query.contains_key("artist") && !query.contains_key("release_title"));
            track
        } else {
            &query["release_title"]
        };
        let payload = match term.as_ref() {
            "Complete" | "Complete track" => json!({"pagination": page(1, 1), "results": [valid]}),
            "Empty" => json!({"pagination": page(0, 0), "results": []}),
            "Missing totals" => json!({"results": [valid]}),
            "Truncated" => json!({"pagination": page(1, 2), "results": [valid]}),
            "More pages" => json!({"pagination": page(2, 1), "results": [valid]}),
            "Ignored" => json!({"pagination": page(1, 2), "results": [valid, {"type": "master", "id": 45, "title": "Other"}]}),
            "Duplicate" => json!({"pagination": page(1, 2), "results": [valid, valid]}),
            "Malformed" => json!({"pagination": page(1, 1), "results": [{"type": "release", "id": "wrong", "title": "Album"}]}),
            "Ambiguous display title" => json!({"pagination": page(1, 1), "results": [{"type": "release", "id": 42, "title": "Act - Album - EP"}]}),
            _ => panic!("unexpected query"),
        };
        Json(payload).into_response()
    }).await;
    let providers = fixture.authenticated();
    let complete = providers
        .complete_album_search(Catalog::Discogs, "Complete")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(complete.len(), 1);
    assert_eq!(complete[0].id, "42");
    assert_eq!(
        providers
            .complete_track_search(Catalog::Discogs, "Complete track", "Act")
            .await
            .unwrap(),
        Some(complete)
    );
    assert_eq!(
        providers
            .complete_album_search(Catalog::Discogs, "Empty")
            .await
            .unwrap(),
        Some(Vec::new())
    );
    for query in [
        "Missing totals",
        "Truncated",
        "More pages",
        "Ignored",
        "Duplicate",
        "Malformed",
        "Ambiguous display title",
    ] {
        assert!(
            providers
                .complete_album_search(Catalog::Discogs, query)
                .await
                .unwrap()
                .is_none(),
            "{query}"
        );
    }
    assert!(
        fixture
            .providers()
            .complete_album_search(Catalog::Discogs, "Complete")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn qqmusic_artwork_uses_exact_album_mid_and_no_credentials() {
    const MID: &str = "000AbCdEfGhIjK";
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0fixture";
    let fixture = Fixture::serve(|request| {
        assert!(!request.headers().contains_key(header::AUTHORIZATION));
        assert!(request.uri().query().is_none());
        match request.uri().path() {
            path if path == format!("/music/photo_new/T002R500x500M000{MID}.jpg") => {
                JPEG.into_response()
            }
            "/music/photo_new/T002R500x500M000000AbCdEfGhIjL.jpg" => {
                StatusCode::NOT_FOUND.into_response()
            }
            path => panic!("unexpected fixture request {path}"),
        }
    })
    .await;
    let providers = fixture
        .authenticated()
        .with_qqmusic(&fixture.origin)
        .unwrap();
    let art = providers
        .catalog_artwork(Catalog::Qqmusic, MID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(art.mime, "image/jpeg");
    assert_eq!(art.data, JPEG);
    assert!(
        providers
            .catalog_artwork(Catalog::Qqmusic, "000AbCdEfGhIjL")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        providers
            .catalog_artwork(Catalog::Qqmusic, "../unrelated")
            .await
            .is_err()
    );
    assert!(
        providers
            .catalog_artwork(Catalog::Discogs, "42")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn netease_artwork_and_lyrics_use_the_selected_release_and_track() {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";
    const LRC: &str = "[00:01.23]The song";
    let fixture = Fixture::serve(|request| {
        assert!(!request.headers().contains_key(header::AUTHORIZATION));
        match request.uri().path() {
            "/api/album/42" => {
                let host = request.headers()[header::HOST].to_str().unwrap();
                Json(json!({
                    "code": 200,
                    "album": { "id": 42, "name": "Album", "size": 1, "picUrl": format!("http://{host}/cover/42") },
                    "songs": [{"id": 77, "name": "Song", "no": 1, "cd": "1", "artists": [{"name": "Act"}]}],
                })).into_response()
            }
            "/cover/42" => PNG.into_response(),
            "/api/song/lyric" => {
                assert!(url(&request).query_pairs().any(|(key, value)| key == "id" && value == "77"));
                Json(json!({"code": 200, "lrc": {"lyric": LRC}})).into_response()
            }
            path => panic!("unexpected fixture request {path}"),
        }
    }).await;
    let providers = fixture
        .authenticated()
        .with_netease(&fixture.origin)
        .unwrap();
    let source = Catalog::Netease;
    let (detail, ids) = providers
        .release_detail_with_ids(source, "42")
        .await
        .unwrap()
        .unwrap();
    let selected = detail.tracks.first().unwrap();
    assert_eq!(ids[0].as_deref(), Some("77"));
    let (art, lyrics) = tokio::join!(
        providers.catalog_artwork(source, "42"),
        providers.catalog_lyrics(source, "42", selected, ids[0].as_deref()),
    );
    let art = art.unwrap().unwrap();
    assert_eq!(art.mime, "image/png");
    assert_eq!(art.data, PNG);
    assert_eq!(lyrics.unwrap().as_deref(), Some(LRC));
}

#[tokio::test]
async fn catalog_validates_input_and_distinguishes_not_found_from_wrong_release() {
    let requests = Arc::new(AtomicUsize::new(0));
    let fixture = Fixture::serve({
        let requests = requests.clone();
        move |request| {
            requests.fetch_add(1, Ordering::Relaxed);
            match request.uri().path() {
                "/releases/1" => {
                    Json(json!({"id": 2, "title": "Wrong", "tracklist": []})).into_response()
                }
                path if path == format!("/ws/2/release/{RELEASE}") => {
                    Json(mb_edition(OTHER_RELEASE)).into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    })
    .await;
    let providers = fixture.authenticated();
    for (source, id) in [
        (Catalog::Discogs, "0"),
        (Catalog::Discogs, "1?key=2"),
        (Catalog::Musicbrainz, "1"),
        (Catalog::Musicbrainz, "00000000-0000-0000-0000-000000000000"),
    ] {
        assert!(providers.release_detail(source, id).await.is_err());
    }
    assert!(
        providers
            .search_releases(Catalog::Musicbrainz, SearchKind::Album, " ")
            .await
            .is_err()
    );
    assert!(
        fixture
            .providers()
            .release_detail(Catalog::Discogs, "1")
            .await
            .is_err()
    );
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    assert!(
        providers
            .release_detail(Catalog::Discogs, "1")
            .await
            .is_err()
    );
    assert!(
        providers
            .release_detail(Catalog::Musicbrainz, RELEASE)
            .await
            .is_err()
    );
    assert!(
        providers
            .release_detail(Catalog::Discogs, "404")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        providers
            .release_detail(Catalog::Musicbrainz, OTHER_RELEASE)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(requests.load(Ordering::Relaxed), 4);
}

#[tokio::test]
async fn discogs_bounds_and_redacts_http_and_configuration_failures() {
    let redirects = Arc::new(AtomicUsize::new(0));
    let foreign = Fixture::serve({
        let redirects = redirects.clone();
        move |_| {
            redirects.fetch_add(1, Ordering::Relaxed);
            StatusCode::OK.into_response()
        }
    })
    .await;
    let redirected_url = format!("{}/?token={TOKEN}", foreign.origin);
    let fixture = Fixture::serve(move |request| match request.uri().path() {
        "/releases/1" => (
            StatusCode::FOUND,
            [(header::LOCATION, redirected_url.clone())],
        )
            .into_response(),
        "/releases/2" => (StatusCode::UNAUTHORIZED, TOKEN).into_response(),
        "/releases/3" => {
            let chunks = async_stream::stream! {
                for _ in 0..5 {
                    yield Ok::<_, std::io::Error>(vec![0; 1024 * 1024]);
                }
            };
            Body::from_stream(chunks).into_response()
        }
        _ => Json(json!({"id": TOKEN})).into_response(),
    })
    .await;
    let providers = fixture.authenticated();
    for (id, message) in [
        ("1", "redirected"),
        ("2", "401"),
        ("3", "exceeds"),
        ("4", "invalid Discogs response"),
    ] {
        let error = providers
            .release_detail(Catalog::Discogs, id)
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains(message), "{error}");
        assert!(!error.contains(TOKEN));
    }
    assert_eq!(redirects.load(Ordering::Relaxed), 0);
    for (base, token) in [
        (format!("https://{TOKEN}@api.discogs.com"), TOKEN.to_owned()),
        ("http://api.discogs.com".into(), TOKEN.to_owned()),
        ("https://api.discogs.com/path".into(), TOKEN.to_owned()),
        (fixture.origin.clone(), format!("{TOKEN}\r\nInjected: bad")),
        (fixture.origin.clone(), " ".into()),
    ] {
        let error = fixture
            .providers()
            .with_discogs(&base, token)
            .err()
            .unwrap();
        assert!(!format!("{error:#}").contains(TOKEN));
    }
}

#[tokio::test]
async fn catalog_rate_limit_is_typed_across_requests() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let fixture = Fixture::serve({
        let attempts = attempts.clone();
        move |_| {
            attempts.fetch_add(1, Ordering::Relaxed);
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]).into_response()
        }
    })
    .await;
    let providers = fixture.authenticated();
    let source = Catalog::Discogs;
    let response = providers
        .search_releases(source, SearchKind::Album, "Album")
        .await
        .unwrap_err();
    let cooldown = providers.release_detail(source, "42").await.unwrap_err();
    for error in [response, cooldown] {
        assert!(matches!(
            error.downcast_ref::<CatalogAccessError>(),
            Some(CatalogAccessError::RateLimited)
        ));
    }
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}
