use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;

const ALBUM: &str = "136681729";
const OTHER: &str = "18875";
const SONG: u64 = 1_898_581_232;
const LYRICS: &str = "[00:00.00]夜色落在街灯上\n[00:10.00]雨点敲窗\n";

struct Fixture {
    provider: NetEase,
    http: Http,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn serve(handler: impl Fn(Url) -> Response + Clone + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = NetEase::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let app = Router::new().fallback(move |request: Request| async move {
            assert_eq!(request.method(), Method::GET);
            for forbidden in [header::AUTHORIZATION, header::COOKIE, header::REFERER] {
                assert!(!request.headers().contains_key(forbidden));
            }
            handler(Url::parse(&format!("http://fixture{}", request.uri())).unwrap())
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            provider,
            http: Http::new().unwrap(),
            server,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn album(id: &str) -> Value {
    json!({
        "id": id,
        "name": "十一月的萧邦",
        "artists": [{"name": "周杰伦"}],
        "publishTime": 1130774400000_i64
    })
}

fn old_album() -> Value {
    let mut album = album(ALBUM);
    album["size"] = json!(2);
    album["picUrl"] = json!("http://p1.music.126.net/public/cover.jpg");
    album["songs"] = json!([
        {"id": SONG, "name": "夜曲", "artists": [{"name": "周杰伦"}], "disc": "01", "no": 1},
        {"id": 200, "name": "珊瑚海", "artists": [{"name": "周杰伦"}, {"name": "梁心颐"}], "disc": "01", "no": 10}
    ]);
    json!({"code": 200, "album": album})
}

#[tokio::test]
async fn manual_search_accepts_partial_pages_in_both_modes() {
    let fixture = Fixture::serve(|url| {
        assert_eq!(url.path(), SEARCH_PATH);
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["s"], "周杰伦 & 夜曲");
        assert_eq!(query["limit"], SEARCH_LIMIT.to_string());
        assert_eq!(query["offset"], "0");
        let result = match query["type"].as_ref() {
            "10" => json!({"albumCount": 50, "albums": [album(ALBUM),album("0"),album(OTHER)]}),
            "1" => json!({"songCount": 40, "hasMore": true, "songs": [
                {"id": SONG, "name": "夜曲", "album": album(ALBUM)},
                {"id": 200, "name": "珊瑚海", "al": album(ALBUM)},
                {"id": 300, "name": "夜曲", "al": album(OTHER)}
            ]}),
            _ => panic!("unexpected search type"),
        };
        Json(json!({"code": 200, "result": result})).into_response()
    })
    .await;
    let q = "周杰伦 & 夜曲";
    let albums = fixture
        .provider
        .search(&fixture.http, SearchKind::Album, q)
        .await
        .unwrap();
    assert_eq!(
        albums
            .iter()
            .map(|album| album.id.as_str())
            .collect::<Vec<_>>(),
        [ALBUM, OTHER]
    );
    assert_eq!(albums[0].source, Catalog::Netease);
    assert_eq!(albums[0].artist.as_deref(), Some("周杰伦"));
    assert_eq!(albums[0].date.as_deref(), Some("2005-11-01"));
    let songs = fixture
        .provider
        .search(&fixture.http, SearchKind::Track, q)
        .await
        .unwrap();
    assert_eq!(songs, albums);
}

#[tokio::test]
async fn complete_album_search_requires_exact_distinct_release_rows() {
    let fixture = Fixture::serve(|url| {
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["type"], "10");
        let result = match query["s"].as_ref() {
            "exact" => json!({"albumCount": 1, "albums": [album(ALBUM)]}),
            "empty" => json!({"albumCount": 0, "albums": []}),
            "truncated" => json!({"albumCount": 2, "albums": [album(ALBUM)]}),
            "duplicate" => json!({"albumCount": 2, "albums": [album(ALBUM), album(ALBUM)]}),
            "invalid" => json!({"albumCount": 1, "albums": [album("0")]}),
            _ => panic!("unexpected query"),
        };
        Json(json!({"code": 200, "result": result})).into_response()
    })
    .await;
    let result = fixture
        .provider
        .complete_album_search(&fixture.http, "exact")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result[0].id, ALBUM);
    assert!(
        fixture
            .provider
            .complete_album_search(&fixture.http, "empty")
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    for q in ["truncated", "duplicate", "invalid"] {
        assert!(
            fixture
                .provider
                .complete_album_search(&fixture.http, q)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn complete_track_search_verifies_rows_before_deduplicating_releases() {
    let fixture = Fixture::serve(|url| {
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["type"], "1");
        let songs = json!([
            {"id": SONG, "name": "夜曲", "album": album(ALBUM)},
            {"id": 200, "name": "珊瑚海", "al": album(ALBUM)},
            {"id": 300, "name": "夜曲", "al": album(OTHER)}
        ]);
        let result = match query["s"].as_ref() {
            "exact" => json!({"songCount": 3, "hasMore": false, "songs": songs}),
            "more" => json!({"songCount": 3, "hasMore": true, "songs": songs}),
            "truncated" => json!({"songCount": 4, "hasMore": false, "songs": songs}),
            "no-album" => json!({"songCount": 1, "songs": [{"id": SONG, "name": "夜曲"}]}),
            "no-song" => {
                json!({"songCount": 1, "songs": [{"name": "夜曲", "album": album(ALBUM)}]})
            }
            _ => panic!("unexpected query"),
        };
        Json(json!({"code": 200, "result": result})).into_response()
    })
    .await;
    let result = fixture
        .provider
        .complete_track_search(&fixture.http, "exact")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        result
            .iter()
            .map(|album| album.id.as_str())
            .collect::<Vec<_>>(),
        [ALBUM, OTHER]
    );
    for q in ["more", "truncated", "no-album", "no-song"] {
        assert!(
            fixture
                .provider
                .complete_track_search(&fixture.http, q)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn reads_legacy_and_newer_details_and_uses_exact_song_id_for_lyrics() {
    let fixture = Fixture::serve(|url| match url.path() {
        "/api/album/136681729" => Json(old_album()).into_response(),
        "/api/album/18875" => Json(json!({
            "code": 200,
            "album": album(OTHER),
            "songs": [
                {"id": 500, "name": "蓝色风暴", "ar": [{"name": "周杰伦"}], "cd": "02", "no": 2},
                {"id": 501, "name": "枫", "ar": [{"name": "周杰伦"}], "cd": 2, "no": 3}
            ]
        }))
        .into_response(),
        LYRICS_PATH => {
            let query: HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["id"], SONG.to_string());
            assert_eq!(query["lv"], "-1");
            Json(json!({"code": 200, "lrc": {"lyric": LYRICS}})).into_response()
        }
        path => panic!("unexpected path {path}"),
    })
    .await;
    let old = fixture
        .provider
        .detail(&fixture.http, ALBUM)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.release.id, ALBUM);
    assert_eq!(old.tracks[1].artist.as_deref(), Some("周杰伦, 梁心颐"));
    assert_eq!(
        (old.tracks[1].disc, old.tracks[1].track),
        (Some(1), Some(10))
    );
    let new = fixture
        .provider
        .detail(&fixture.http, OTHER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (new.tracks[0].disc, new.tracks[0].track),
        (Some(2), Some(2))
    );
    assert_eq!(new.tracks[0].title.as_deref(), Some("蓝色风暴"));
    assert_eq!(new.tracks[0].album_artist.as_deref(), Some("周杰伦"));
    assert!(new.tracks[0].recording_id.is_none() && new.tracks[0].release_id.is_none());
    let cover = fixture
        .provider
        .cover_url(&fixture.http, ALBUM)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cover.as_str(), "https://p1.music.126.net/public/cover.jpg");
    let lyric = fixture
        .provider
        .track_lyrics(&fixture.http, ALBUM, &old.tracks[0])
        .await
        .unwrap();
    assert_eq!(lyric.as_deref(), Some(LYRICS));
    let mut unrelated = old.tracks[0].clone();
    unrelated.title = Some("另一首歌".into());
    assert!(
        fixture
            .provider
            .track_lyrics(&fixture.http, ALBUM, &unrelated)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn keeps_verification_rate_limits_and_incomplete_albums_distinct() {
    let fixture = Fixture::serve(|url| match url.path() {
        "/api/album/1" => Json(json!({"code": -462, "data": {"verifyType": 50}})).into_response(),
        "/api/album/2" => Json(json!({"code": 429})).into_response(),
        "/api/album/3" => Json(json!({"code": 200, "album": {
            "id": 3, "name": "不完整", "size": 3, "songs": []
        }}))
        .into_response(),
        "/api/album/4" => StatusCode::NOT_FOUND.into_response(),
        "/api/album/5" => {
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]).into_response()
        }
        path => panic!("unexpected path {path}"),
    })
    .await;
    for (id, code) in [
        ("1", "catalog_verification_required"),
        ("2", "catalog_rate_limited"),
    ] {
        let error = fixture
            .provider
            .detail(&fixture.http, id)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<CatalogAccessError>().unwrap().code(),
            code
        );
    }
    assert!(fixture.provider.detail(&fixture.http, "3").await.is_err());
    assert!(
        fixture
            .provider
            .detail(&fixture.http, "4")
            .await
            .unwrap()
            .is_none()
    );
    for id in ["5", "1"] {
        let error = fixture
            .provider
            .detail(&fixture.http, id)
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CatalogAccessError>(),
            Some(CatalogAccessError::RateLimited)
        ));
    }
}

#[test]
fn validates_ids_and_cover_origins() {
    assert_eq!(parse_id("136681729"), Some(136_681_729));
    for bad in [
        "0",
        "+1",
        "-1",
        "1/2",
        "1?a=2",
        "1.2",
        "１３",
        "18446744073709551616",
    ] {
        assert!(parse_id(bad).is_none());
    }
    let provider = NetEase::new("http://127.0.0.1:12345").unwrap();
    assert!(
        provider
            .cover_location("http://127.0.0.1:12345/art")
            .is_some()
    );
    for bad in [
        "http://127.0.0.1:12346/art",
        "http://localhost:12345/art",
        "https://p1.music.126.net.example.org/art",
        "https://credentials@p1.music.126.net/art",
        "https://p1.music.126.net:8443/art",
        "https://p1.music.126.net/art#fragment",
    ] {
        assert!(provider.cover_location(bad).is_none());
    }
}
