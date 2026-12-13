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

const ALBUM: &str = "958909";
const HASH: &str = "1F7E7659B9FFF4FB6F71562A61BBC25F";

struct Fixture {
    provider: Kugou,
    http: Http,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn serve(handler: impl Fn(Url) -> Response + Clone + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = Kugou::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let app = Router::new().fallback(move |request: Request| async move {
            assert_eq!(request.method(), Method::GET);
            for header in [header::COOKIE, header::AUTHORIZATION, header::REFERER] {
                assert!(!request.headers().contains_key(header));
            }
            let url = Url::parse(&format!("http://fixture{}", request.uri())).unwrap();
            handler(url)
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            provider,
            http: Http::new().unwrap(),
            task,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn ok(data: Value) -> Response {
    Json(json!({"status":1,"errcode":0,"data":data,"error":""})).into_response()
}

fn album() -> Value {
    json!({
        "albumid":958909, "albumname":"十一月的萧邦", "singername":"周杰伦",
        "publishtime":"2005-11-01 00:00:00", "songcount":0,
        "imgurl":"http://imge.kugou.com/stdmusic/{size}/200506/cover.jpg"
    })
}

fn track(number: usize, hash: &str) -> Value {
    json!({
        "album_id":ALBUM, "hash":hash, "filename":"周杰伦、林迈可 - 发如雪",
        "album_audio_id":number, "trans_param":{"sort":number}
    })
}

fn song_hit(id: &str, hash: &str) -> Value {
    json!({
        "AlbumID":id, "AlbumName":"<em>十一月的萧邦</em>", "FileHash":hash,
        "SongName":"<em>发如雪</em>", "SingerName":"<em>周杰伦</em>"
    })
}

fn search_page(kind: SearchKind, rows: Vec<Value>, total: usize) -> Value {
    match kind {
        SearchKind::Album => json!({
            "total":total, "info":rows, "correctiontype":0, "correctionforce":0
        }),
        SearchKind::Track => json!({
            "page":1, "pagesize":SEARCH_LIMIT, "total":total, "lists":rows,
            "correctiontype":0, "correctionforce":0
        }),
    }
}

#[tokio::test]
async fn manual_and_complete_search_use_the_actual_catalog_modes() {
    let fixture = Fixture::serve(|url| {
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["page"], "1");
        assert_eq!(query["pagesize"], SEARCH_LIMIT.to_string());
        match (url.path(), query["keyword"].as_ref()) {
            (ALBUM_SEARCH_PATH, "十一月的萧邦 & 周杰伦") => {
                assert!(!query.contains_key("platform"));
                ok(search_page(SearchKind::Album, vec![album()], 70))
            }
            (ALBUM_SEARCH_PATH, "empty") => ok(search_page(SearchKind::Album, vec![], 0)),
            (TRACK_SEARCH_PATH, "周杰伦 发如雪") => {
                assert_eq!(query["platform"], "WebFilter");
                Json(json!({
                    "status":1,"error_code":0,
                    "data":search_page(SearchKind::Track, vec![
                        song_hit(ALBUM, HASH),
                        song_hit(ALBUM, "16C8AB298231370293D16BCF9E5FF9B6")
                    ], 2)
                }))
                .into_response()
            }
            _ => panic!("unexpected Kugou search"),
        }
    })
    .await;

    let releases = fixture
        .provider
        .search(&fixture.http, SearchKind::Album, "十一月的萧邦 & 周杰伦")
        .await
        .unwrap();
    assert_eq!(releases[0].id, ALBUM);
    assert_eq!(releases[0].artist.as_deref(), Some("周杰伦"));
    assert_eq!(releases[0].date.as_deref(), Some("2005-11-01"));

    let releases = fixture
        .provider
        .complete_track_search(&fixture.http, "周杰伦 发如雪")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].id, ALBUM);
    assert_eq!(releases[0].title, "十一月的萧邦");
    assert!(releases[0].artist.is_none());
    assert!(releases[0].date.is_none());

    assert_eq!(
        fixture
            .provider
            .complete_album_search(&fixture.http, "empty")
            .await
            .unwrap(),
        Some(vec![])
    );
}

#[test]
fn automatic_search_requires_complete_unmodified_raw_pages() {
    let kind = SearchKind::Track;
    let first = song_hit(ALBUM, HASH);
    let mut conflict = song_hit(ALBUM, "16C8AB298231370293D16BCF9E5FF9B6");
    conflict["AlbumName"] = json!("Other");
    let mut rewritten = search_page(kind, vec![first.clone()], 1);
    rewritten["correctionforce"] = json!(1);
    let mut missing = search_page(kind, vec![], 0);
    missing["lists"] = Value::Null;
    for data in [
        search_page(kind, vec![first.clone()], 2),
        search_page(kind, vec![first.clone(), conflict], 2),
        search_page(kind, vec![first.clone(), song_hit(ALBUM, "malformed")], 2),
        search_page(kind, vec![first, song_hit("", HASH)], 2),
        rewritten,
        missing,
    ] {
        let page: SearchPage = serde_json::from_value(data).unwrap();
        assert!(page.complete_releases(kind).is_none());
    }
    let page: SearchPage =
        serde_json::from_value(search_page(SearchKind::Album, vec![album()], 1)).unwrap();
    assert_eq!(
        page.complete_releases(SearchKind::Album).unwrap()[0].id,
        ALBUM
    );
}

#[tokio::test]
async fn exact_album_detail_reads_all_provider_pages_in_order() {
    let fixture = Fixture::serve(|url| match url.path() {
        ALBUM_INFO_PATH => {
            assert_eq!(
                url.query_pairs().collect::<HashMap<_, _>>()["albumid"],
                ALBUM
            );
            ok(album())
        }
        ALBUM_TRACKS_PATH => {
            let query: HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["albumid"], ALBUM);
            assert_eq!(query["pagesize"], ALBUM_PAGE_SIZE.to_string());
            let page: usize = query["page"].parse().unwrap();
            let rows: Vec<_> = match page {
                1 => (1..=ALBUM_PAGE_SIZE)
                    .map(|n| track(n, &format!("{n:032X}")))
                    .collect(),
                2 => vec![track(ALBUM_PAGE_SIZE + 1, HASH)],
                _ => panic!("too many pages"),
            };
            ok(json!({"total":ALBUM_PAGE_SIZE+1, "info": rows}))
        }
        _ => panic!("unexpected album endpoint"),
    })
    .await;
    let detail = fixture
        .provider
        .detail(&fixture.http, ALBUM)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.release.id, ALBUM);
    assert_eq!(detail.release.source, Catalog::Kugou);
    assert_eq!(detail.tracks.len(), ALBUM_PAGE_SIZE + 1);
    let track = detail.tracks.last().unwrap();
    assert_eq!(track.title.as_deref(), Some("发如雪"));
    assert_eq!(track.artist.as_deref(), Some("周杰伦, 林迈可"));
    assert_eq!(track.album.as_deref(), Some("十一月的萧邦"));
    assert_eq!(track.album_artist.as_deref(), Some("周杰伦"));
    assert_eq!(track.track, Some(ALBUM_PAGE_SIZE as u32 + 1));
    assert!(track.disc.is_none() && track.recording_id.is_none() && track.release_id.is_none());
}

#[tokio::test]
async fn not_found_differs_from_blocked_search_and_partial_tracklists() {
    let fixture = Fixture::serve(|url| match url.path() {
        ALBUM_SEARCH_PATH => {
            Json(json!({"status":0,"errcode":403,"data":{"info":[],"total":0}})).into_response()
        }
        TRACK_SEARCH_PATH => {
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "30")]).into_response()
        }
        ALBUM_INFO_PATH => {
            let query: HashMap<_, _> = url.query_pairs().collect();
            if query["albumid"] == "99" {
                ok(Value::Null)
            } else {
                ok(album())
            }
        }
        ALBUM_TRACKS_PATH => ok(json!({"total":2, "info":[track(1, HASH)]})),
        _ => panic!("unexpected endpoint"),
    })
    .await;
    assert!(
        fixture
            .provider
            .detail(&fixture.http, "99")
            .await
            .unwrap()
            .is_none()
    );
    assert!(fixture.provider.detail(&fixture.http, "98").await.is_err());
    assert!(fixture.provider.detail(&fixture.http, ALBUM).await.is_err());
    let blocked = fixture
        .provider
        .complete_album_search(&fixture.http, "blocked")
        .await
        .unwrap_err();
    assert!(matches!(
        blocked.downcast_ref(),
        Some(CatalogAccessError::VerificationRequired)
    ));
    let limited = fixture
        .provider
        .complete_track_search(&fixture.http, "limited")
        .await
        .unwrap_err();
    assert!(matches!(
        limited.downcast_ref(),
        Some(CatalogAccessError::RateLimited)
    ));
}

#[tokio::test]
async fn native_cover_and_lyrics_bind_to_album_and_exact_selected_track() {
    let fixture = Fixture::serve(|url| match url.path() {
        ALBUM_INFO_PATH => ok(album()),
        ALBUM_TRACKS_PATH => ok(json!({"total":1, "info":[track(1, HASH)]})),
        LYRICS_PATH => {
            let query: HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["cmd"], "100");
            assert_eq!(query["timelength"], "999999");
            assert_eq!(query["hash"], HASH);
            format!(
                "\u{feff}[hash:{}]\r\n[ti:发如雪]\r\n[00:01.23]歌词\r\n",
                HASH.to_ascii_lowercase()
            )
            .into_response()
        }
        _ => panic!("unexpected media endpoint"),
    })
    .await;
    let mut providers = crate::infrastructure::providers::Providers::new().unwrap();
    let store = crate::infrastructure::storage::Store::connect("sqlite::memory:")
        .await
        .unwrap();
    providers.use_cache(store, std::env::temp_dir());
    let (cover, _) = providers
        .lookup_scope(true, fixture.provider.album_cover(&fixture.http, ALBUM))
        .await;
    let cover = cover.unwrap().unwrap();
    assert_eq!(cover.origin(), fixture.provider.base.origin());
    assert_eq!(cover.path(), "/stdmusic/150/200506/cover.jpg");

    let release = serde_json::from_value::<AlbumMetadata>(album())
        .unwrap()
        .summary()
        .unwrap();
    let row = serde_json::from_value::<AlbumSong>(track(1, HASH))
        .unwrap()
        .into_track(ALBUM.parse().unwrap(), &release, 1)
        .unwrap();
    let (detail, usage) = providers
        .lookup_scope(true, fixture.provider.detail_with_ids(&fixture.http, ALBUM))
        .await;
    assert_eq!(usage.cache_hits, 1);
    assert_eq!(detail.unwrap().unwrap().1, [Some("1".into())]);
    let (lyric, usage) = providers
        .lookup_scope(
            true,
            fixture
                .provider
                .track_lyrics(&fixture.http, ALBUM, &row.tags, Some("1")),
        )
        .await;
    assert_eq!(usage.cache_hits, 2);
    let lyric = lyric.unwrap().unwrap();
    assert_eq!(lyric.lines().last(), Some("[00:01.23]歌词"));
    assert!(!lyric.contains(['\u{feff}', '\r']));
    assert!(
        fixture
            .provider
            .track_lyrics(&fixture.http, ALBUM, &EditableTags::default(), None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        native_lrc(
            b"[hash:00000000000000000000000000000001]\n[00:01.00]wrong\n",
            &row.hash,
            &row.tags,
        )
        .unwrap()
        .is_none()
    );
    assert!(cover_path("https://example.org/stdmusic/{size}/cover.jpg").is_none());
    assert!(cover_path("https://imge.kugou.com/stdmusic/{size}/cover.jpg?x=1").is_none());
}

#[tokio::test]
async fn refuses_contradictory_track_ids_and_hashes_from_cache_and_network() -> Result<()> {
    use crate::infrastructure::{
        providers::Providers,
        storage::{SourceCacheKind, Store},
    };
    let fixture = Fixture::serve(|url| match url.path() {
        ALBUM_INFO_PATH => ok(album()),
        ALBUM_TRACKS_PATH => {
            let mut second = track(2, &HASH.to_ascii_lowercase());
            second["songname"] = json!("Different title");
            ok(json!({"total":2,"info":[track(1,HASH),second]}))
        }
        _ => panic!("unexpected request"),
    })
    .await;
    let mut providers = Providers::new()?;
    let store = Store::connect("sqlite::memory:").await?;
    providers.use_cache(store.clone(), std::env::temp_dir());
    let release = serde_json::from_value::<AlbumMetadata>(album())?
        .summary()
        .unwrap();
    let key = cache::key(&("kugou.tracks", fixture.provider.origin(), &release));
    let first = serde_json::from_value::<AlbumSong>(track(1, HASH))?.into_track(
        ALBUM.parse()?,
        &release,
        1,
    )?;
    let mut second =
        serde_json::from_value::<AlbumSong>(track(2, "00000000000000000000000000000001"))?
            .into_track(ALBUM.parse()?, &release, 2)?;
    second.tags.title = Some("Different title".into());
    second.audio_id = first.audio_id;
    store
        .source_cache_put(
            SourceCacheKind::Metadata,
            &key,
            &json!([first, second]),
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
            .contains("repeated an album track identity")
    );
    assert_eq!(usage.cache_hits, 0);
    assert!(
        store
            .source_cache_get(SourceCacheKind::Metadata, &key, 0)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn confirmed_hash_requests_only_matching_native_lyrics() -> Result<()> {
    let fixture = Fixture::serve(|url| {
        assert_eq!(url.path(), LYRICS_PATH);
        assert_eq!(url.query_pairs().collect::<HashMap<_, _>>()["hash"], HASH);
        format!("[hash:{HASH}]\n[ti:发如雪]\n[00:01.23]歌词").into_response()
    })
    .await;
    let mut tags = EditableTags {
        title: Some("发如雪".into()),
        ..Default::default()
    };
    assert!(
        fixture
            .provider
            .track_lyrics(&fixture.http, ALBUM, &tags, Some(HASH))
            .await?
            .is_some()
    );
    tags.title = Some("另一首".into());
    assert!(
        fixture
            .provider
            .track_lyrics(&fixture.http, ALBUM, &tags, Some(HASH))
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn changed_audio_id_with_identical_tags_never_requests_the_new_hash() -> Result<()> {
    let fixture = Fixture::serve(|url| match url.path() {
        ALBUM_INFO_PATH => ok(album()),
        ALBUM_TRACKS_PATH => {
            let mut changed = track(1, HASH);
            changed["album_audio_id"] = json!(2);
            ok(json!({"total":1, "info":[changed]}))
        }
        _ => panic!("song ID mismatch must stop before requesting lyrics"),
    })
    .await;
    let release = serde_json::from_value::<AlbumMetadata>(album())?
        .summary()
        .unwrap();
    let original = serde_json::from_value::<AlbumSong>(track(1, HASH))?.into_track(
        ALBUM.parse()?,
        &release,
        1,
    )?;
    let lyrics = fixture
        .provider
        .track_lyrics(&fixture.http, ALBUM, &original.tags, Some("1"))
        .await?;
    assert_eq!(lyrics, None);
    Ok(())
}
