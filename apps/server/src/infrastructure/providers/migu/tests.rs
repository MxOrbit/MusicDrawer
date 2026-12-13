use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;

const ALBUM: &str = "8592";
const OTHER: &str = "1125329686";
const LRC: &str = "[00:13.41]回忆里的那个夏天\n";

struct Fixture {
    provider: Migu,
    http: Http,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn serve(
        handler: impl Fn(Url, &str) -> Response + Clone + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let provider = Migu::new(&origin).unwrap();
        let app = Router::new().fallback(move |req: Request| async move {
            assert_eq!(req.method(), Method::GET);
            for header in [header::COOKIE, header::AUTHORIZATION, header::REFERER] {
                assert!(!req.headers().contains_key(header));
            }
            handler(
                Url::parse(&format!("{origin}{}", req.uri())).unwrap(),
                &origin,
            )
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

fn album_hit(id: &str, name: &str) -> Value {
    json!({
        "resourceType": "2003",
        "id": id,
        "name": name,
        "singer": "周杰伦",
        "publishDate": "2003-07-31",
        "highlightStr": "<em>专辑</em>"
    })
}

fn track_hit(id: &str, albums: Value) -> Value {
    json!({
        "copyrightId": id,
        "name": "晴天",
        "singers": [{"name": "周杰伦"}],
        "albums": albums
    })
}

fn album_ref(id: &str, name: &str) -> Value {
    json!({ "id": id, "name": name, "type": "1" })
}

#[tokio::test]
async fn searches_albums_and_complete_track_rows_by_real_release_id() {
    let fixture = Fixture::serve(|url, _| {
        assert_eq!(url.path(), SEARCH_PATH);
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["text"], "周杰伦 & 晴天");
        assert_eq!(query["pageNo"], "1");
        assert_eq!(query["pageSize"], "20");
        match query["searchSwitch"].as_ref() {
            r#"{"album":1}"# => Json(json!({
                "code": "000000",
                "albumResultData": {
                    "totalCount": "1",
                    "result": [album_hit(ALBUM, "叶惠美")]
                }
            }))
            .into_response(),
            r#"{"song":1}"# => Json(json!({
                "code": "000000",
                "songResultData": {
                    "totalCount": "2",
                    "result": [
                        track_hit("60054701923", json!([album_ref(ALBUM, "叶惠美")])),
                        track_hit("60054703X24", json!([
                            album_ref(ALBUM, "叶惠美"),
                            album_ref(OTHER, "地表最强世界巡回演唱会")
                        ]))
                    ]
                }
            }))
            .into_response(),
            _ => panic!("unexpected search mode"),
        }
    })
    .await;
    let q = "周杰伦 & 晴天";
    let albums = fixture
        .provider
        .complete_album_search(&fixture.http, q)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(albums[0].source, Catalog::Migu);
    assert_eq!(albums[0].id, ALBUM);
    assert_eq!(albums[0].title, "叶惠美");
    assert_eq!(albums[0].artist.as_deref(), Some("周杰伦"));
    assert_eq!(albums[0].date.as_deref(), Some("2003-07-31"));
    assert_eq!(
        fixture
            .provider
            .search(&fixture.http, SearchKind::Album, q)
            .await
            .unwrap(),
        albums
    );
    let releases = fixture
        .provider
        .complete_track_search(&fixture.http, q)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        releases
            .iter()
            .map(|album| album.id.as_str())
            .collect::<Vec<_>>(),
        [ALBUM, OTHER]
    );
    assert!(
        releases
            .iter()
            .all(|album| album.artist.is_none() && album.date.is_none())
    );
    assert_eq!(
        fixture
            .provider
            .search(&fixture.http, SearchKind::Track, q)
            .await
            .unwrap(),
        releases
    );
}

#[tokio::test]
async fn distinguishes_empty_results_from_missing_rows_and_truncated_search() {
    let fixture = Fixture::serve(|url, _| {
        let query: HashMap<_, _> = url.query_pairs().collect();
        let result = match query["text"].as_ref() {
            "empty" => json!({"totalCount": "0", "correct": []}),
            "missing" => json!({"totalCount": "1"}),
            "truncated" => json!({"totalCount": "35", "result": [album_hit(ALBUM, "叶惠美")]}),
            _ => panic!("unexpected query"),
        };
        Json(json!({"code": "000000", "albumResultData": result})).into_response()
    })
    .await;
    assert_eq!(
        fixture
            .provider
            .complete_album_search(&fixture.http, "empty")
            .await
            .unwrap(),
        Some(vec![])
    );
    assert!(
        fixture
            .provider
            .search(&fixture.http, SearchKind::Album, "missing")
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .provider
            .complete_album_search(&fixture.http, "truncated")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        fixture
            .provider
            .search(&fixture.http, SearchKind::Album, "truncated")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn complete_track_search_rejects_unknown_and_conflicting_references() {
    let valid = track_hit("60054701923", json!([album_ref(ALBUM, "叶惠美")]));
    for bad in [
        json!(null),
        valid.clone(),
        track_hit("60054703X24", json!([album_ref("1", "未收录")])),
        track_hit("60054703X24", json!([album_ref(ALBUM, "Different title")])),
        track_hit("60054703X24", json!([album_ref(OTHER, "Live"), {}])),
    ] {
        let page = SearchPage {
            total: Some(2),
            rows: vec![valid.clone(), bad],
        };
        assert!(page.summaries(SearchKind::Track, true).is_none());
    }
}

#[test]
fn a_full_song_page_is_inconclusive_even_if_the_counts_agree() {
    let page = SearchPage {
        total: Some(SEARCH_PAGE_SIZE as u64),
        rows: (0..SEARCH_PAGE_SIZE)
            .map(|index| {
                track_hit(
                    &format!("6005470{index}SX"),
                    json!([album_ref(ALBUM, "叶惠美")]),
                )
            })
            .collect(),
    };
    assert!(!page.is_complete(SearchKind::Track));
    assert_eq!(page.summaries(SearchKind::Track, false).unwrap().len(), 1);
}

fn album_resource(origin: &str, album: &str, count: usize) -> Value {
    json!({
        "resourceType": "2003",
        "albumId": album,
        "title": "叶惠美",
        "singer": "周杰伦",
        "totalCount": count.to_string(),
        "publishTime": "2003-07-31",
        "publishDate": "2003-07-31",
        "imgItems": [
            {"img": "https://other.example/data/oss/resource/cover.png"},
            {"img": format!("{origin}{ASSET_PREFIX}cover.webp")},
            {"img": format!("{origin}{ASSET_PREFIX}cover.jpg")}
        ]
    })
}

fn song(origin: &str, number: usize, album: &str) -> Value {
    json!({
        "albumId": album,
        "copyrightId": format!("600547{number}SX"),
        "songName": format!("第{number}首"),
        "artists": [{"name": "周杰伦"}, {"name": "温岚"}],
        "trackNumber": number.to_string(),
        "disc": "Disc 1",
        "lrcUrl": format!("{origin}{ASSET_PREFIX}lrc{number}"),
        "trcUrl": format!("{origin}{ASSET_PREFIX}translation")
    })
}

#[tokio::test]
async fn detail_and_asset_requests_use_exact_album_and_track_evidence() {
    let lyrics = Arc::new(AtomicUsize::new(0));
    let fixture = Fixture::serve({
        let lyrics = lyrics.clone();
        move |url, origin| {
            let query: HashMap<_, _> = url.query_pairs().collect();
            match url.path() {
                ALBUM_PATH => {
                    assert_eq!(query["resourceType"], "2003");
                    assert_eq!(query["needSimple"], "00");
                    assert_eq!(query["resourceId"], ALBUM);
                    Json(json!({"code": "000000", "resource": [album_resource(origin, ALBUM, 2)]}))
                        .into_response()
                }
                TRACKS_PATH => {
                    assert_eq!(query["albumId"], ALBUM);
                    assert_eq!(query["pageSize"], "50");
                    assert_eq!(query["pageNo"], "1");
                    Json(json!({"code": "000000", "data": {
                        "totalCount": 2,
                        "songList": [song(origin, 1, ALBUM), song(origin, 2, ALBUM)]
                    }}))
                    .into_response()
                }
                "/data/oss/resource/lrc2" => {
                    lyrics.fetch_add(1, Ordering::SeqCst);
                    format!("\u{feff}{LRC}").into_response()
                }
                _ => panic!("unexpected asset request"),
            }
        }
    })
    .await;
    let mut providers = crate::infrastructure::providers::Providers::new().unwrap();
    let store = crate::infrastructure::storage::Store::connect("sqlite::memory:")
        .await
        .unwrap();
    providers.use_cache(store, std::env::temp_dir());
    let (result, _) = providers
        .lookup_scope(true, fixture.provider.detail_with_ids(&fixture.http, ALBUM))
        .await;
    let (detail, ids) = result.unwrap().unwrap();
    assert_eq!(ids, [Some("6005471SX".into()), Some("6005472SX".into())]);
    assert_eq!(detail.tracks.len(), 2);
    let selected = &detail.tracks[1];
    assert_eq!(selected.title.as_deref(), Some("第2首"));
    assert_eq!(selected.artist.as_deref(), Some("周杰伦, 温岚"));
    assert_eq!(selected.album.as_deref(), Some("叶惠美"));
    assert_eq!(selected.album_artist.as_deref(), Some("周杰伦"));
    assert_eq!(selected.date.as_deref(), Some("2003-07-31"));
    assert_eq!((selected.disc, selected.track), (Some(1), Some(2)));
    assert!(selected.recording_id.is_none() && selected.release_id.is_none());
    let stale = EditableTags {
        title: Some("different title".into()),
        ..selected.clone()
    };
    assert_eq!(
        fixture
            .provider
            .track_lyrics(&fixture.http, ALBUM, &stale, None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(lyrics.load(Ordering::SeqCst), 0);
    let (changed, usage) = providers
        .lookup_scope(
            false,
            fixture
                .provider
                .track_lyrics(&fixture.http, ALBUM, selected, Some("6005479SX")),
        )
        .await;
    assert_eq!(changed.unwrap(), None);
    assert_eq!(usage.cache_hits, 0);
    assert_eq!(lyrics.load(Ordering::SeqCst), 0);
    let (text, usage) = providers
        .lookup_scope(
            true,
            fixture
                .provider
                .track_lyrics(&fixture.http, ALBUM, selected, ids[1].as_deref()),
        )
        .await;
    assert_eq!(usage.cache_hits, 2);
    assert_eq!(text.unwrap().as_deref(), Some(LRC));
    assert_eq!(lyrics.load(Ordering::SeqCst), 1);
    let (cover, usage) = providers
        .lookup_scope(true, fixture.provider.cover_url(&fixture.http, ALBUM))
        .await;
    assert_eq!(usage.cache_hits, 1);
    let cover = cover.unwrap().unwrap();
    assert_eq!(cover.path(), "/data/oss/resource/cover.jpg");
}

#[tokio::test]
async fn conflicting_copyright_id_blocks_detail_and_lyrics_even_from_persistent_cache() -> Result<()>
{
    use crate::infrastructure::{
        providers::Providers,
        storage::{SourceCacheKind, Store},
    };
    let pages = Arc::new(AtomicUsize::new(0));
    let count = pages.clone();
    let fixture = Fixture::serve(move |url, origin| match url.path() {
        ALBUM_PATH => Json(json!({"code":"000000", "resource":[album_resource(origin, ALBUM, 2)]})).into_response(),
        TRACKS_PATH => {
            count.fetch_add(1, Ordering::SeqCst);
            let mut second = song(origin, 2, ALBUM);
            second["copyrightId"] = json!("6005471SX");
            Json(json!({"code":"000000","data":{"totalCount":2,"songList":[song(origin, 1, ALBUM), second]}})).into_response()
        }
        _ => panic!("conflicting tracks must not request either lyric"),
    }).await;
    let store = Store::connect("sqlite::memory:").await?;
    let mut providers = Providers::new()?;
    providers.use_cache(store.clone(), std::env::temp_dir());
    let provider = &fixture.provider;
    let release = provider
        .album(&fixture.http, ALBUM)
        .await?
        .unwrap()
        .release
        .unwrap();
    let key = cache::key(&("migu.tracks", provider.origin(), &release, 2));
    let mut tracks = Vec::new();
    for number in 1..=2 {
        let mut row = song(provider.origin().trim_end_matches('/'), number, ALBUM);
        row["copyrightId"] = json!("6005471SX");
        tracks.push(serde_json::from_value::<AlbumSong>(row)?.release_track(&release)?);
    }
    store
        .source_cache_put(
            SourceCacheKind::Metadata,
            &key,
            &json!(tracks),
            jiff::Timestamp::now().as_second(),
            1,
        )
        .await?;
    let (detail, usage) = providers
        .lookup_scope(true, provider.detail(&fixture.http, ALBUM))
        .await;
    assert!(
        detail
            .unwrap_err()
            .to_string()
            .contains("duplicate copyright IDs")
    );
    assert_eq!(usage.cache_hits, 0);
    for track in tracks {
        let (lyrics, _) = providers
            .lookup_scope(
                true,
                provider.track_lyrics(&fixture.http, ALBUM, &track.tags, Some(&track.copyright_id)),
            )
            .await;
        assert!(
            lyrics
                .unwrap_err()
                .to_string()
                .contains("duplicate copyright IDs")
        );
    }
    assert_eq!(pages.load(Ordering::SeqCst), 3);
    assert!(
        store
            .source_cache_get(SourceCacheKind::Metadata, &key, 0)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn detail_requires_every_page_and_rejects_overlapping_positions() {
    let fixture = Fixture::serve(|url, origin| {
        let query: HashMap<_, _> = url.query_pairs().collect();
        match url.path() {
            ALBUM_PATH => Json(json!({"code": "000000", "resource": [album_resource(origin, &query["resourceId"], 51)]})).into_response(),
            TRACKS_PATH => {
                let album = query["albumId"].as_ref();
                let rows: Vec<_> = match (query["pageNo"].as_ref(), album) {
                    ("1", _) => (1..=50).map(|number| song(origin, number, album)).collect(),
                    ("2", ALBUM) => vec![song(origin, 51, album)],
                    ("2", OTHER) => {
                        let mut replacement = song(origin, 51, album);
                        replacement["trackNumber"] = json!("50");
                        vec![replacement]
                    }
                    _ => panic!("unexpected page"),
                };
                Json(json!({"code": "000000", "data": {"totalCount": 51, "songList": rows}})).into_response()
            }
            _ => panic!("unexpected request"),
        }
    }).await;
    assert_eq!(
        fixture
            .provider
            .detail(&fixture.http, ALBUM)
            .await
            .unwrap()
            .unwrap()
            .tracks
            .len(),
        51
    );
    assert!(
        fixture
            .provider
            .detail(&fixture.http, OTHER)
            .await
            .unwrap_err()
            .to_string()
            .contains("duplicate")
    );
}

#[tokio::test]
async fn verification_and_redirect_responses_fail_without_following_or_matching() {
    let fixture = Fixture::serve(|url, _| {
        let query: HashMap<_, _> = url.query_pairs().collect();
        match query["text"].as_ref() {
            "forbidden" => StatusCode::FORBIDDEN.into_response(),
            "challenge" => {
                Json(json!({"code": "000101", "info": "verification required"})).into_response()
            }
            "redirect" => (StatusCode::FOUND, [(header::LOCATION, "/challenge")]).into_response(),
            _ => panic!("redirect must not be followed"),
        }
    })
    .await;
    for query in ["forbidden", "challenge", "redirect"] {
        assert!(
            fixture
                .provider
                .complete_track_search(&fixture.http, query)
                .await
                .is_err()
        );
    }
}

#[test]
fn validates_album_ids_and_confines_asset_requests() {
    for id in [
        "",
        "0",
        "1",
        "08592",
        "+8592",
        "8592/other",
        "600547SX23",
        "18446744073709551616",
    ] {
        assert!(album_id(id).is_none());
    }
    assert_eq!(album_id(ALBUM), Some(8592));
    assert!(Migu::new("http://example.com").is_err());
    let provider = Migu::new(DEFAULT_MIGU).unwrap();
    assert_eq!(provider.album_origin.as_str(), "https://app.c.nf.migu.cn/");
    assert!(
        provider
            .asset_url("https://d.musicapp.migu.cn/data/oss/resource/00/lrc")
            .is_some()
    );
    for value in [
        "https://d.musicapp.migu.cn:444/data/oss/resource/lrc",
        "https://d.musicapp.migu.cn/data/oss/resource/lrc?next=/audio",
        "https://d.musicapp.migu.cn/data/oss/resource/%2faudio",
        "https://d.musicapp.migu.cn/audio/lrc",
        "https://d.musicapp.migu.cn@other.example/data/oss/resource/lrc",
        "https://d.musicapp.migu.cn.other.example/data/oss/resource/lrc",
        "http://127.0.0.1/data/oss/resource/lrc",
    ] {
        assert!(provider.asset_url(value).is_none(), "{value}");
    }
}
