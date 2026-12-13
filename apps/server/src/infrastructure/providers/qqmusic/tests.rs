use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;

const ALBUM: &str = "004cPHRr3nkmJe";
const OTHER: &str = "0024bjiL2aocxT";

struct Fixture {
    provider: QqMusic,
    http: Http,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn serve(handler: impl Fn(Url) -> Response + Clone + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = QqMusic::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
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

fn success(data: Value) -> Response {
    Json(json!({ "code": 0, "subcode": 0, "data": data })).into_response()
}

fn album_hit(mid: &str) -> Value {
    json!({
        "albumMID": mid,
        "albumName": "演唱会",
        "albumName_hilight": "<em>演唱会</em>",
        "singerName": "周杰伦",
        "singer_list": [{"name": "周杰伦"}, {"name": "温岚"}],
        "publicTime": "2008-01-30"
    })
}

#[tokio::test]
async fn searches_albums_and_deduplicates_releases_from_track_results() {
    let fixture = Fixture::serve(|url| {
        assert_eq!(url.path(), SEARCH_PATH);
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["w"], "夜曲 & 演唱会");
        assert_eq!(query["format"], "json");
        assert_eq!(query["p"], "1");
        assert_eq!(query["n"], SEARCH_LIMIT.to_string());
        match query["t"].as_ref() {
            "8" => success(json!({ "album": {
                "curpage": 1, "curnum": 3, "totalnum": 87,
                "list": [album_hit(ALBUM), album_hit("invalid"), album_hit(OTHER)]
            } })),
            "0" => success(json!({ "song": { "list": [
                { "albummid": ALBUM, "albumname": "演唱会", "singer": [{"name": "客串"}] },
                { "albummid": ALBUM, "albumname": "演唱会" },
                { "albummid": "", "albumname": "无专辑" },
                { "albummid": OTHER, "albumname": "十一月的萧邦" }
            ] } })),
            _ => panic!("unexpected search mode"),
        }
    })
    .await;
    let q = "夜曲 & 演唱会";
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
    assert_eq!(albums[0].source, Catalog::Qqmusic);
    assert_eq!(albums[0].title, "演唱会");
    assert_eq!(albums[0].artist.as_deref(), Some("周杰伦, 温岚"));
    assert_eq!(albums[0].date.as_deref(), Some("2008-01-30"));
    let tracks = fixture
        .provider
        .search(&fixture.http, SearchKind::Track, q)
        .await
        .unwrap();
    assert_eq!(
        tracks
            .iter()
            .map(|album| album.id.as_str())
            .collect::<Vec<_>>(),
        [ALBUM, OTHER]
    );
    assert_eq!(tracks[1].title, "十一月的萧邦");
    assert!(tracks[0].artist.is_none());
    assert!(tracks[0].date.is_none());
}

#[tokio::test]
async fn complete_search_requires_exact_counts_and_valid_distinct_releases() {
    let fixture = Fixture::serve(|url| {
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["t"], "8");
        let page = match query["w"].as_ref() {
            "exact" => json!({
                "curpage": 1, "curnum": 2, "totalnum": 2,
                "list": [album_hit(ALBUM), album_hit(OTHER)]
            }),
            "empty" => json!({ "curpage": 1, "curnum": 0, "totalnum": 0, "list": [] }),
            "more" => {
                json!({ "curpage": 1, "curnum": 1, "totalnum": 2, "list": [album_hit(ALBUM)] })
            }
            "duplicate" => json!({
                "curpage": 1, "curnum": 2, "totalnum": 2,
                "list": [album_hit(ALBUM), album_hit(ALBUM)]
            }),
            "invalid" => json!({
                "curpage": 1, "curnum": 2, "totalnum": 2,
                "list": [album_hit(ALBUM), {"albumMID": 123}]
            }),
            "uncounted" => json!({ "curpage": 1, "list": [] }),
            "missing" => json!({ "curpage": 1, "curnum": 0, "totalnum": 0 }),
            _ => panic!("unexpected search"),
        };
        success(json!({ "album": page }))
    })
    .await;
    let result = fixture
        .provider
        .complete_album_search(&fixture.http, "exact")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[1].id, OTHER);
    assert!(
        fixture
            .provider
            .complete_album_search(&fixture.http, "empty")
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    for query in ["more", "duplicate", "invalid", "uncounted", "missing"] {
        assert!(
            fixture
                .provider
                .complete_album_search(&fixture.http, query)
                .await
                .unwrap()
                .is_none()
        );
    }
}

fn track(title: &str, disc_index: u32, position: u32, singers: &[&str]) -> Value {
    json!({
        "songname": title,
        "cdIdx": disc_index,
        "belongCD": position,
        "singer": singers.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>()
    })
}

fn page(mid: &str, offset: usize, total: usize, songs: Vec<Value>) -> Response {
    success(json!({
        "mid": mid,
        "name": "2007世界巡回演唱会",
        "singername": "周杰伦",
        "aDate": "2008-01-30",
        "song_begin": offset,
        "cur_song_num": songs.len(),
        "total_song_num": total,
        "list": songs
    }))
}

#[tokio::test]
async fn detail_keeps_disc_order_across_pages_and_musicbrainz_ids_empty() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let fixture = Fixture::serve(move |url| {
        count.fetch_add(1, Ordering::SeqCst);
        assert_eq!(url.path(), ALBUM_PATH);
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["albummid"], ALBUM);
        assert_eq!(query["format"], "json");
        assert_eq!(query["song_num"], ALBUM_PAGE_SIZE.to_string());
        let mut first = track("黄金甲 (Live)", 0, 1, &["周杰伦"]);
        first["songid"] = json!("40");
        match query["song_begin"].as_ref() {
            "0" => page(
                ALBUM,
                0,
                4,
                vec![
                    first,
                    track("无双 (Live)", 0, 2, &["周杰伦"]),
                    track("本草纲目 (Live)", 1, 3, &["周杰伦", "客串"]),
                ],
            ),
            "3" => {
                let mut last = track("千里之外 (Live)", 1, 4, &["周杰伦"]);
                last["songmid"] = json!("003nZBqZ4XbBHx");
                last["songid"] = json!(41);
                page(ALBUM, 3, 4, vec![last])
            }
            _ => panic!("unexpected page offset"),
        }
    })
    .await;
    let mut providers = crate::infrastructure::providers::Providers::new().unwrap();
    let store = crate::infrastructure::storage::Store::connect("sqlite::memory:")
        .await
        .unwrap();
    providers.use_cache(store, std::env::temp_dir());
    let lookup = || fixture.provider.detail_with_ids(&fixture.http, ALBUM);
    let (first, _) = providers.lookup_scope(true, lookup()).await;
    let (second, usage) = providers.lookup_scope(true, lookup()).await;
    let (detail, ids) = second.unwrap().unwrap();
    assert_eq!(first.unwrap().unwrap(), (detail.clone(), ids.clone()));
    assert_eq!(
        ids,
        [Some("40".into()), None, None, Some("003nZBqZ4XbBHx".into())]
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(usage.cache_hits, 1);
    assert_eq!(detail.release.id, ALBUM);
    assert_eq!(detail.release.title, "2007世界巡回演唱会");
    let positions: Vec<_> = detail
        .tracks
        .iter()
        .map(|track| (track.disc, track.track))
        .collect();
    assert_eq!(
        positions,
        [
            (Some(1), Some(1)),
            (Some(1), Some(2)),
            (Some(2), Some(1)),
            (Some(2), Some(2))
        ]
    );
    let third = &detail.tracks[2];
    assert_eq!(third.title.as_deref(), Some("本草纲目 (Live)"));
    assert_eq!(third.artist.as_deref(), Some("周杰伦, 客串"));
    assert_eq!(third.album_artist.as_deref(), Some("周杰伦"));
    assert_eq!(third.album.as_deref(), Some("2007世界巡回演唱会"));
    assert_eq!(third.date.as_deref(), Some("2008-01-30"));
    assert!(
        detail
            .tracks
            .iter()
            .all(|track| track.recording_id.is_none() && track.release_id.is_none())
    );
}

#[tokio::test]
async fn rejects_repeated_song_numbers_and_mids_across_pages_and_cache_hits() -> Result<()> {
    use crate::infrastructure::{
        providers::Providers,
        storage::{SourceCacheKind, Store},
    };
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let fixture = Fixture::serve(move |url| {
        let pass = count.fetch_add(1, Ordering::SeqCst) / 2;
        let offset = url
            .query_pairs()
            .find(|(name, _)| name == "song_begin")
            .unwrap()
            .1
            .parse::<usize>()
            .unwrap();
        let mut row = track(
            if offset == 0 { "First" } else { "Second" },
            0,
            offset as u32 + 1,
            &[],
        );
        row["songid"] = if offset == 0 {
            json!(42)
        } else if pass == 1 {
            json!(43)
        } else {
            json!("42")
        };
        if pass != 0 {
            row["songmid"] = if pass == 1 || offset == 0 {
                json!(ALBUM)
            } else {
                json!(OTHER)
            };
        }
        page(ALBUM, offset, 2, vec![row])
    })
    .await;
    let store = Store::connect("sqlite::memory:").await?;
    let mut providers = Providers::new()?;
    providers.use_cache(store.clone(), std::env::temp_dir());
    let key = cache::key(&("qqmusic.album", fixture.provider.origin(), ALBUM));
    let release = summary(ALBUM.into(), "Album").unwrap();
    let tracks = ["First", "Second"].map(|title| EditableTags {
        title: Some(title.into()),
        album: Some(release.title.clone()),
        ..Default::default()
    });
    let detail = ReleaseDetail {
        release,
        tracks: tracks.into(),
    };
    let cached_ids = [
        json!(["42", "42"]),
        json!([{"mid": ALBUM, "number":42}, {"mid": ALBUM, "number":43}]),
        json!([{"mid": ALBUM, "number":42}, {"mid": OTHER, "number":42}]),
    ];
    for ids in cached_ids {
        store
            .source_cache_put(
                SourceCacheKind::Metadata,
                &key,
                &json!([detail, ids]),
                jiff::Timestamp::now().as_second(),
                1,
            )
            .await?;
        let (result, usage) = providers
            .lookup_scope(true, fixture.provider.detail(&fixture.http, ALBUM))
            .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("repeated a song ID")
        );
        assert_eq!(usage.cache_hits, 0);
        assert!(
            store
                .source_cache_get(SourceCacheKind::Metadata, &key, 0)
                .await?
                .is_none()
        );
    }
    assert_eq!(requests.load(Ordering::SeqCst), 6);
    Ok(())
}

#[tokio::test]
async fn missing_and_inconsistent_album_pages_are_distinct() {
    let fixture = Fixture::serve(|url| {
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        match query["albummid"].as_ref() {
            OTHER => Json(json!({ "code": 1101, "subcode": 1101, "message": "para error!" }))
                .into_response(),
            ALBUM => match query["song_begin"].as_ref() {
                "0" => page(ALBUM, 0, 2, vec![track("黄金甲 (Live)", 0, 1, &[])]),
                "1" => page(ALBUM, 0, 2, vec![track("黄金甲 (Live)", 0, 1, &[])]),
                _ => panic!("unexpected page offset"),
            },
            _ => panic!("unexpected MID"),
        }
    })
    .await;
    assert!(
        fixture
            .provider
            .detail(&fixture.http, "invalid")
            .await
            .is_err()
    );
    assert!(
        fixture
            .provider
            .detail(&fixture.http, OTHER)
            .await
            .unwrap()
            .is_none()
    );
    let error = fixture
        .provider
        .detail(&fixture.http, ALBUM)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("inconsistent album page"));
}

#[tokio::test]
async fn complete_track_search_checks_all_song_rows_before_deduplicating() {
    let fixture = Fixture::serve(|url| {
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["t"], "0");
        let mut rows = json!([
            { "songid": 1, "songname": "曲目一", "albummid": ALBUM, "albumname": "演唱会" },
            { "songid": 2, "songname": "曲目二", "albummid": ALBUM, "albumname": "演唱会" },
            { "songid": 3, "songname": "曲目三", "albummid": OTHER, "albumname": "十一月的萧邦" }
        ]);
        let total = match query["w"].as_ref() {
            "exact" => 3,
            "truncated" => 4,
            "grouped" => {
                rows[0]["grp"] = json!([{"songid": 4, "albummid": OTHER}]);
                3
            }
            "invalid" => {
                rows[1]["albummid"] = json!("");
                3
            }
            _ => panic!("unexpected query"),
        };
        success(json!({"song": {"curpage": 1, "curnum": 3, "totalnum": total, "list": rows}}))
    })
    .await;
    let releases = fixture
        .provider
        .complete_track_search(&fixture.http, "exact")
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
    for query in ["truncated", "grouped", "invalid"] {
        assert!(
            fixture
                .provider
                .complete_track_search(&fixture.http, query)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn honors_retry_after_across_search_and_detail() {
    let requests = Arc::new(AtomicUsize::new(0));
    let fixture = Fixture::serve({
        let requests = requests.clone();
        move |_| {
            requests.fetch_add(1, Ordering::SeqCst);
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]).into_response()
        }
    })
    .await;
    let search = fixture
        .provider
        .search(&fixture.http, SearchKind::Album, "夜曲")
        .await;
    let error = search.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<crate::domain::refinement::CatalogAccessError>(),
        Some(crate::domain::refinement::CatalogAccessError::RateLimited)
    ));
    let detail = fixture.provider.detail(&fixture.http, ALBUM).await;
    assert!(format!("{:#}", detail.unwrap_err()).contains("Retry-After"));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[test]
fn preserves_explicit_disc_local_positions_and_missing_metadata() {
    let album = summary(ALBUM.into(), "演唱会").unwrap();
    let mut tracks = [
        track("第一首", 0, 1, &[]),
        track("第二首", 0, 2, &[]),
        track("第三首", 1, 1, &[]),
        json!({ "songname": "第四首" }),
    ]
    .into_iter()
    .map(|row| {
        serde_json::from_value::<AlbumTrack>(row)
            .unwrap()
            .tags(&album)
            .unwrap()
    })
    .collect::<Vec<_>>();
    normalize_positions(&mut tracks);
    assert_eq!((tracks[2].disc, tracks[2].track), (Some(2), Some(1)));
    assert_eq!((tracks[3].disc, tracks[3].track), (None, None));
    assert!(tracks[3].artist.is_none());
    assert!(date(Some("2009-02-29")).is_none());
    assert_eq!(date(Some("2008-02-29")).as_deref(), Some("2008-02-29"));
    assert!(QqMusic::new("http://c.y.qq.com").is_err());
}
