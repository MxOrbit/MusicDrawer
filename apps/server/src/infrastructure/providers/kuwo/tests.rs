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

const ALBUM: &str = "29593612";
const OTHER_ALBUM: &str = "29593613";
const COVER: &str = "http://img1.kuwo.cn/star/albumcover/300/1.jpg";

struct Fixture {
    kuwo: Kuwo,
    http: Http,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn serve(handler: impl Fn(Url) -> Response + Clone + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kuwo = Kuwo::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let app = Router::new().fallback(move |request: Request| async move {
            assert_eq!(request.method(), Method::GET);
            for header in [
                header::AUTHORIZATION.as_str(),
                header::COOKIE.as_str(),
                "cross",
            ] {
                assert!(!request.headers().contains_key(header));
            }
            handler(Url::parse(&format!("http://fixture{}", request.uri())).unwrap())
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            kuwo,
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

fn success(data: Value) -> Response {
    Json(json!({"code": 200, "msg": "success", "data": data})).into_response()
}

fn album_hit(id: &str) -> Value {
    json!({
        "albumid": id,
        "album": "<em>跨时代</em>",
        "artist": "周杰伦",
        "releaseDate": "2010-05-18",
        "pic": COVER,
    })
}

fn song(rid: u64, album: &str, name: &str) -> Value {
    json!({ "rid": rid, "albumid": album, "album": "跨时代", "artist": "周杰伦", "name": name })
}

fn album_page(id: &str, total: usize, tracks: Vec<Value>) -> Value {
    let mut data = album_hit(id);
    data["total"] = json!(total.to_string());
    data["musicList"] = json!(tracks);
    data
}

#[tokio::test]
async fn searches_album_and_track_with_real_release_ids() {
    let fixture = Fixture::serve(|url| {
        let query = url.query_pairs().collect::<HashMap<_, _>>();
        assert_eq!(query["key"], "周杰伦 & 跨时代");
        assert_eq!(query["pn"], "1");
        assert_eq!(query["rn"], SEARCH_LIMIT.to_string());
        assert_eq!(query["httpsStatus"], "1");
        match url.path() {
            ALBUM_SEARCH => success(json!({"total": "1", "albumList": [album_hit(ALBUM)]})),
            TRACK_SEARCH => success(json!({"total": 3, "list": [
                song(440614, ALBUM, "跨时代"),
                song(440615, ALBUM, "超人不会飞"),
                song(440616, OTHER_ALBUM, "跨时代")
            ]})),
            _ => panic!("unexpected Kuwo request"),
        }
    })
    .await;
    let query = "周杰伦 & 跨时代";
    let albums = fixture
        .kuwo
        .complete_album_search(&fixture.http, query)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].source, Catalog::Kuwo);
    assert_eq!(albums[0].id, ALBUM);
    assert_eq!(albums[0].title, "跨时代");
    assert_eq!(albums[0].artist.as_deref(), Some("周杰伦"));
    assert_eq!(albums[0].date.as_deref(), Some("2010-05-18"));
    let tracks = fixture
        .kuwo
        .complete_track_search(&fixture.http, query)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tracks
            .iter()
            .map(|album| album.id.as_str())
            .collect::<Vec<_>>(),
        [ALBUM, OTHER_ALBUM]
    );
    assert!(
        tracks
            .iter()
            .all(|album| album.artist.is_none() && album.date.is_none())
    );
}

#[test]
fn complete_search_requires_counts_and_independent_raw_row_evidence() {
    let tracks = |value: Value, complete| {
        serde_json::from_value::<SearchPage>(value)
            .unwrap()
            .summaries(SearchKind::Track, complete)
    };
    let album = |value: Value| {
        serde_json::from_value::<SearchPage>(value)
            .unwrap()
            .summaries(SearchKind::Album, true)
    };
    let row = song(440614, ALBUM, "跨时代");
    let mut conflicting = song(440615, ALBUM, "超人不会飞");
    conflicting["album"] = json!("another album");
    for data in [
        json!({"total": 2, "list": [&row]}),
        json!({"list": [&row]}),
        json!({"total": 1, "pn": 2, "list": [&row]}),
        json!({"total": 1, "list": [song(440616, "0", "独立单曲")]}),
        json!({"total": 2, "list": [&row, &row]}),
        json!({"total": 2, "list": [&row, &conflicting]}),
        json!({"total": 2, "list": [&row, null]}),
    ] {
        assert_eq!(tracks(data, true), None);
    }
    assert_eq!(tracks(json!({"total": 0, "list": []}), true), Some(vec![]));
    assert_eq!(album(json!({"total": "0", "albumList": []})), Some(vec![]));
    assert_eq!(album(json!({"total": 0})), None);
    assert_eq!(
        album(json!({"total": 2, "albumList": [album_hit(ALBUM), album_hit(ALBUM)]})),
        None
    );
    let manual = tracks(json!({"total": 50, "list": [&row, null, &row]}), false).unwrap();
    assert_eq!(manual[0].id, ALBUM);
    assert_eq!(manual.len(), 1);
}

#[tokio::test]
async fn loads_album_detail_cover_and_id_backed_lyrics() {
    use crate::infrastructure::storage::SourceCacheKind;
    let fixture = Fixture::serve(|url| {
        let query = url.query_pairs().collect::<HashMap<_, _>>();
        match url.path() {
            ALBUM_DETAIL => {
                assert_eq!(query["albumId"], ALBUM);
                assert_eq!(query["pn"], "1");
                assert_eq!(query["rn"], "100");
                let mut track = song(440614, ALBUM, "给我一首歌的时间");
                track["track"] = json!("2");
                success(album_page(
                    ALBUM,
                    2,
                    vec![track, song(440615, ALBUM, "说好的幸福呢")],
                ))
            }
            SONG_LYRICS => {
                assert_eq!(query["musicId"], "440614");
                assert_eq!(query["mid"], "440614");
                assert_eq!(query["type"], "music");
                assert_eq!(query["plat"], "web_www");
                Json(json!({ "status": 200, "data": {
                    "songinfo": {"id": "440614"},
                    "lrclist": [
                        {"time": "3.2", "lineLyric": "曲：周杰伦"},
                        {"time": 77.729996, "lineLyric": "你送我的眼泪"}
                    ]
                }}))
                .into_response()
            }
            _ => panic!("unexpected Kuwo request"),
        }
    })
    .await;
    let mut providers = crate::infrastructure::providers::Providers::new().unwrap();
    let store = crate::infrastructure::storage::Store::connect("sqlite::memory:")
        .await
        .unwrap();
    providers.use_cache(store.clone(), std::env::temp_dir());
    let (result, _) = providers
        .lookup_scope(true, fixture.kuwo.detail_with_ids(&fixture.http, ALBUM))
        .await;
    let (detail, ids) = result.unwrap().unwrap();
    assert_eq!(ids, [Some("440614".into()), Some("440615".into())]);
    assert_eq!(detail.release.id, ALBUM);
    assert_eq!(detail.tracks.len(), 2);
    let track = &detail.tracks[0];
    assert_eq!(track.track, Some(2));
    assert_eq!(detail.tracks[1].track, None);
    assert_eq!(track.album_artist.as_deref(), Some("周杰伦"));
    assert_eq!(track.album.as_deref(), Some("跨时代"));
    assert_eq!(track.recording_id, None);
    assert_eq!(track.release_id, None);
    let (cover, usage) = providers
        .lookup_scope(true, fixture.kuwo.album_cover(&fixture.http, ALBUM))
        .await;
    assert_eq!(usage.cache_hits, 1);
    let cover = cover.unwrap().unwrap();
    assert_eq!(
        cover.as_str(),
        "https://img1.kuwo.cn/star/albumcover/300/1.jpg"
    );
    let (lyrics, usage) = providers
        .lookup_scope(
            true,
            fixture.kuwo.track_lyrics(&fixture.http, ALBUM, track, None),
        )
        .await;
    assert_eq!(usage.cache_hits, 1);
    let lyrics = lyrics.unwrap().unwrap();
    assert_eq!(lyrics, "[00:03.20]曲：周杰伦\n[01:17.73]你送我的眼泪\n");
    let key = cache::key(&("kuwo.album", fixture.kuwo.origin(), decimal(ALBUM).unwrap()));
    let mut entry = store
        .source_cache_get(SourceCacheKind::Metadata, &key, 0)
        .await
        .unwrap()
        .unwrap();
    entry.payload["tracks"][1][0] = json!(440614);
    store
        .source_cache_put(
            SourceCacheKind::Metadata,
            &key,
            &entry.payload,
            jiff::Timestamp::now().as_second(),
            1,
        )
        .await
        .unwrap();
    let (fresh, usage) = providers
        .lookup_scope(true, fixture.kuwo.detail_with_ids(&fixture.http, ALBUM))
        .await;
    assert_eq!(usage.cache_hits, 0);
    assert_eq!(fresh.unwrap().unwrap().1, ids);
}

#[tokio::test]
async fn confirmed_rid_requests_only_lyrics_and_checks_returned_identity() -> Result<()> {
    let fixture = Fixture::serve(|url| {
        assert_eq!(url.path(), SONG_LYRICS);
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["musicId"], query["mid"]);
        assert!(matches!(query["musicId"].as_ref(), "440614" | "440615"));
        Json(json!({"status":200, "data":{
            "songinfo":{"id":440614},
            "lrclist":[{"time":"1.25","lineLyric":"窗灯照水"}]
        }}))
        .into_response()
    })
    .await;
    let tags = EditableTags {
        title: Some("夜曲".into()),
        ..Default::default()
    };
    let lookup = |expected| {
        fixture
            .kuwo
            .track_lyrics(&fixture.http, ALBUM, &tags, Some(expected))
    };
    assert_eq!(
        lookup("440614").await?.as_deref(),
        Some("[00:01.25]窗灯照水\n")
    );
    let error = lookup("440615").await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("different or unidentified track")
    );
    assert!(lookup("0").await.is_err());
    Ok(())
}

#[tokio::test]
async fn refuses_partial_or_conflicting_album_detail() {
    let fixture = Fixture::serve(|url| {
        let query = url.query_pairs().collect::<HashMap<_, _>>();
        match query["albumId"].as_ref() {
            ALBUM => success(album_page(ALBUM, 2, vec![song(440614, ALBUM, "夜曲")])),
            OTHER_ALBUM => success(album_page(ALBUM, 1, vec![song(440614, ALBUM, "夜曲")])),
            "1" => success(album_page("1", 1, vec![song(440614, ALBUM, "夜曲")])),
            _ => panic!("invalid IDs must fail before HTTP"),
        }
    })
    .await;
    for id in [
        ALBUM,
        OTHER_ALBUM,
        "1",
        "0",
        "../x",
        "+1",
        "18446744073709551616",
    ] {
        assert!(
            fixture.kuwo.detail(&fixture.http, id).await.is_err(),
            "{id}"
        );
    }
}

#[tokio::test]
async fn assembles_exact_album_pages_and_rejects_ambiguous_lyrics() {
    let fixture = Fixture::serve(|url| {
        assert_eq!(
            url.path(),
            ALBUM_DETAIL,
            "ambiguous tracks must not request lyrics"
        );
        let query = url.query_pairs().collect::<HashMap<_, _>>();
        let rows = match query["pn"].as_ref() {
            "1" => (1..=100).map(|rid| song(rid, ALBUM, "夜曲")).collect(),
            "2" => vec![song(101, ALBUM, "夜曲")],
            _ => panic!("unexpected album page"),
        };
        success(album_page(ALBUM, 101, rows))
    })
    .await;
    let detail = fixture
        .kuwo
        .detail(&fixture.http, ALBUM)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.tracks.len(), 101);
    let lyrics = fixture
        .kuwo
        .track_lyrics(&fixture.http, ALBUM, &detail.tracks[0], None)
        .await
        .unwrap();
    assert_eq!(lyrics, None);
}

#[tokio::test]
async fn distinguishes_successful_empty_search_from_access_errors() {
    let fixture = Fixture::serve(|url| {
        if url.path() == ALBUM_DETAIL {
            return Json(json!({"success": false, "message": "The request is illegal!"}))
                .into_response();
        }
        let query = url.query_pairs().collect::<HashMap<_, _>>();
        match query["key"].as_ref() {
            "empty" => success(json!({"total": "0", "albumList": []})),
            "blocked" => (StatusCode::FORBIDDEN, "<html>403 Forbidden</html>").into_response(),
            "json-blocked" => Json(json!({"code": 403, "data": "verify"})).into_response(),
            "malformed" => Json(json!({"data": {"list": []}})).into_response(),
            _ => panic!("unexpected search"),
        }
    })
    .await;
    assert_eq!(
        fixture
            .kuwo
            .search(&fixture.http, SearchKind::Album, "empty")
            .await
            .unwrap(),
        vec![]
    );
    for query in ["blocked", "json-blocked", "malformed"] {
        let error = fixture
            .kuwo
            .complete_track_search(&fixture.http, query)
            .await
            .unwrap_err();
        if query == "json-blocked" {
            assert!(matches!(
                error.downcast_ref(),
                Some(CatalogAccessError::VerificationRequired)
            ));
        }
    }
    let error = fixture.kuwo.detail(&fixture.http, ALBUM).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(CatalogAccessError::VerificationRequired)
    ));
}

#[test]
fn rejects_mismatched_lyrics_and_untrusted_cover_urls() {
    let lyric: Lyrics = serde_json::from_value(json!({
        "songinfo": {"id": 440615},
        "lrclist": [{"time": "3.2", "lineLyric": "不一样"}]
    }))
    .unwrap();
    assert!(lyric.lrc(440614).is_err());
    for cover in [
        "http://127.0.0.1/star/albumcover/300/1.jpg",
        "https://img1.kuwo.cn.evil.test/star/albumcover/300/1.jpg",
        "https://img1.kuwo.cn@evil.test/star/albumcover/300/1.jpg",
        "https://user@img1.kuwo.cn/star/albumcover/300/1.jpg",
        "https://img1.kuwo.cn/star/audio/example.mp3",
    ] {
        assert_eq!(cover_url(cover), None, "{cover}");
    }
}
