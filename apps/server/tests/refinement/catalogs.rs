use std::collections::HashMap;

use axum::{Json, extract::Query, routing::get};
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::domain::{
    refinement::{EditableTags, ReleaseDetail, ReleaseSummary},
    source_cache::Confidence,
    sources::Source,
};
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;

#[path = "../sources/plans.rs"]
mod source_plans;
use source_plans::{inline_step, plan, run_path, source_config};

const ARTIST: &str = "林岚";
const TITLE: &str = "夜渡";
const ALBUM: &str = "江上灯";
const DATE: &str = "2022-04-03";
const LYRIC: &str = "[00:01.25]窗灯照水\n";
const ASSET: &str = "/data/oss/resource/test/lyric.lrc";
const MIGU_ID: &str = "701";
const KUWO_ID: &str = "801";
const KUGOU_ID: &str = "901";
const KUGOU_HASH: &str = "1F7E7659B9FFF4FB6F71562A61BBC25F";

struct CatalogFixture {
    fixture: Fixture,
    service: JoinHandle<std::io::Result<()>>,
}

impl CatalogFixture {
    async fn start(
        routes: impl FnOnce(&str) -> Router,
        configure: impl FnOnce(Providers, &str) -> Result<Providers>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let providers = configure(Providers::with_endpoints(&base, &base, &base)?, &base)?;
        let router = routes(&base);
        let fixture = Fixture::new(providers).await?;
        let service = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self { fixture, service })
    }
}

impl Drop for CatalogFixture {
    fn drop(&mut self) {
        self.service.abort();
    }
}

#[tokio::test]
async fn release_search_reports_when_the_source_can_be_retried() -> Result<()> {
    let catalog = CatalogFixture::start(
        |_| Router::new().fallback(|| async { StatusCode::BAD_GATEWAY }),
        |providers, _| Ok(providers),
    )
    .await?;
    let uri = "/api/refinement/releases?source=musicbrainz&q=%2317&kind=album";
    for _ in 0..4 {
        let response = catalog.fixture.request("GET", uri, Value::Null).await?;
        if response.status() == StatusCode::SERVICE_UNAVAILABLE {
            let seconds = response.headers()[header::RETRY_AFTER]
                .to_str()?
                .parse::<u64>()?;
            assert!(seconds > 0);
            let body = to_bytes(response.into_body(), 1024).await?;
            assert_eq!(
                serde_json::from_slice::<Value>(&body)?,
                json!({"code":"catalog_paused"})
            );
            return Ok(());
        }
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    anyhow::bail!("search did not surface the provider backoff")
}

fn seed(fixture: &Fixture, path: &str, artist: &str) -> Result<()> {
    let path = fixture.root.path().join(path);
    write_wav(&path, TITLE, None)?;
    let audio = Probe::open(&path)?.read()?;
    let mut tag = audio.primary_tag().context("missing WAV tag")?.clone();
    tag.set_artist(artist.into());
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn assert_tags(tags: &EditableTags, position: (Option<u32>, Option<u32>)) {
    assert_eq!(tags.title.as_deref(), Some(TITLE));
    assert_eq!(tags.artist.as_deref(), Some(ARTIST));
    assert_eq!(tags.album.as_deref(), Some(ALBUM));
    assert_eq!(tags.date.as_deref(), Some(DATE));
    assert_eq!((tags.disc, tags.track), position);
    assert!(tags.recording_id.is_none() && tags.release_id.is_none());
}

async fn select_release(
    fixture: &Fixture,
    catalog: &str,
    id: &str,
    track_id: &str,
    position: (Option<u32>, Option<u32>),
) -> Result<()> {
    let uri = format!(
        "/api/refinement/releases?{}",
        query(&[("source", catalog), ("kind", "album"), ("q", ALBUM)]),
    );
    let (status, body) = fixture.json("GET", &uri, Value::Null).await?;
    ensure!(status == StatusCode::OK, "catalog search: {status} {body}");
    let releases: Vec<ReleaseSummary> = serde_json::from_value(body)?;
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].id, id);
    let source = releases[0].source;
    let uri = format!("/api/refinement/releases/{catalog}/{}", releases[0].id);
    let (status, body) = fixture.json("GET", &uri, Value::Null).await?;
    ensure!(status == StatusCode::OK, "catalog detail: {status} {body}");
    let revision = body["revision"].clone();
    let detail: ReleaseDetail = serde_json::from_value(body)?;
    assert_eq!(detail.release, releases[0]);
    assert_eq!(detail.tracks.len(), 1);
    let tags = &detail.tracks[0];
    assert_tags(tags, position);
    fixture.scan().await?;
    let file_id = fixture.file_id(SECOND).await?;
    let params = query(&[
        ("file_id", &file_id),
        ("revision", revision.as_str().context("release revision")?),
        ("track_index", "0"),
    ]);
    let (status, lyrics) = fixture
        .json("GET", &format!("{uri}/lyrics?{params}"), Value::Null)
        .await?;
    assert_eq!(status, StatusCode::OK, "{lyrics}");
    assert!(
        lyrics
            .as_str()
            .is_some_and(|text| text.contains("窗灯照水")),
        "{lyrics}"
    );
    let (job, rows) = fixture
        .submit(json!({
            "kind":"release","file_ids":[file_id],
            "release":{"source":catalog,"id":id,"revision":revision},
            "matches":[{"file_id":file_id,"track_index":0}],
            "scope":"matched","fields":["album","album_artist","date","title","artist","disc","track"]
        }))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    assert_tags(&fixture.file(SECOND).await?.tags, position);
    assert!(job.tagging.prefer_cache);
    assert_eq!(job.tagging.catalogs, [source]);
    let links = fixture.source_links(&file_id, source).await?;
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].matched.confidence, Confidence::Manual);
    assert_eq!(links[0].matched.album_id, id);
    assert_eq!(links[0].matched.track_id.as_deref(), Some(track_id));
    Ok(())
}

async fn run_source(fixture: &Fixture, catalog: &str) -> Result<Job> {
    let (status, source) = fixture
        .json(
            "POST",
            "/api/sources",
            source_config(
                "Inbox",
                0,
                [plan(
                    "tag",
                    [inline_step(
                        "tag",
                        json!({"kind":"tag","tagging":{"catalogs":[catalog],"overwrite":true}}),
                        "incremental",
                    )],
                )],
            ),
        )
        .await?;
    ensure!(
        status == StatusCode::CREATED,
        "source create: {status} {source}"
    );
    let source: Source = serde_json::from_value(source)?;
    let (status, accepted) = fixture
        .json("POST", &run_path(&source, "tag", "daily"), Value::Null)
        .await?;
    ensure!(
        status == StatusCode::ACCEPTED,
        "source trigger: {status} {accepted}"
    );
    let accepted: Job = serde_json::from_value(accepted)?;
    assert_eq!(accepted.kind, JobKind::Tag);
    assert_eq!(
        accepted
            .origin
            .as_ref()
            .map(|origin| origin.source_id.as_str()),
        Some(source.id.as_str())
    );
    let uri = format!("/api/jobs/{}", accepted.id);
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, body) = fixture.json("GET", &uri, Value::Null).await?;
            ensure!(status == StatusCode::OK, "source job: {status} {body}");
            let job: Job = serde_json::from_value(body)?;
            if job.run_status.state.is_terminal() {
                assert_eq!(job.run_status.result, Some(RunResult::Succeeded), "{job:?}");
                return Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

fn migu_routes(base: &str) -> Router {
    let lyric_url = format!("{base}{ASSET}");
    Router::new()
        .route("/pc/v1.0/content/search_all.do", get(|Query(params): Query<HashMap<String, String>>| async move {
            let result = match params["searchSwitch"].as_str() {
                r#"{"album":1}"# => {
                    assert_eq!(params["text"], ALBUM);
                    json!({"albumResultData":{"totalCount":"1","result":[
                        {"id":MIGU_ID,"name":ALBUM,"singer":ARTIST,"publishDate":DATE,"resourceType":"2003"}
                    ]}})
                }
                r#"{"song":1}"# => {
                    assert!(params["text"].contains(TITLE) && params["text"].contains(ARTIST));
                    json!({"songResultData":{"totalCount":"1","result":[
                        {"copyrightId":"MiguSong701","name":TITLE,"singers":[{"name":ARTIST}],
                         "albums":[{"id":MIGU_ID,"name":ALBUM}]}
                    ]}})
                }
                value => panic!("unexpected search mode {value}"),
            };
            let mut body = result;
            body["code"] = json!("000000");
            Json(body)
        }))
        .route("/MIGUM2.0/v1.0/content/resourceinfo.do", get(|Query(params): Query<HashMap<String, String>>| async move {
            assert_eq!(params["resourceId"], MIGU_ID);
            Json(json!({"code":"000000","resource":[
                {"resourceType":"2003","albumId":MIGU_ID,"totalCount":1,"title":ALBUM,"singer":ARTIST,"publishDate":DATE}
            ]}))
        }))
        .route("/MIGUM2.0/v1.0/content/queryAlbumSong", get(move |Query(params): Query<HashMap<String, String>>| {
            let lyric_url = lyric_url.clone();
            async move {
                assert_eq!(params["albumId"], MIGU_ID);
                Json(json!({"code":"000000","data":{"totalCount":1,"songList":[
                    {"albumId":MIGU_ID,"copyrightId":"MiguSong701","songName":TITLE,"singer":ARTIST,
                     "trackNumber":"3","disc":"1","lrcUrl":lyric_url}
                ]}}))
            }
        }))
        .route(ASSET, get(|| async { LYRIC }))
}

#[tokio::test]
async fn migu_source_tags_a_loose_wav_and_manual_selection_can_be_applied() -> Result<()> {
    let catalog = CatalogFixture::start(migu_routes, Providers::with_migu).await?;
    let fixture = &catalog.fixture;
    seed(fixture, FIRST, ARTIST)?;
    let job = run_source(fixture, "migu").await?;
    assert_eq!((job.updated, job.skipped, job.failed), (1, 0, 0), "{job:?}");
    let tags = fixture.file(FIRST).await?.tags;
    assert_tags(&tags, (Some(1), Some(3)));
    assert!(
        tags.lyrics
            .as_deref()
            .is_some_and(|lyrics| lyrics.contains("窗灯照水"))
    );
    seed(fixture, SECOND, "未选定")?;
    select_release(fixture, "migu", MIGU_ID, "MiguSong701", (Some(1), Some(3))).await
}

fn kuwo_routes(_base: &str) -> Router {
    Router::new()
        .route("/api/www/search/searchAlbumBykeyWord", get(|| async {
            Json(json!({"code":200,"data":{"total":"1","pn":"1","albumList":[
                {"albumid":KUWO_ID,"album":ALBUM,"artist":ARTIST,"releaseDate":DATE}
            ]}}))
        }))
        .route("/api/www/search/searchMusicBykeyWord", get(|| async {
            Json(json!({"code":200,"data":{"total":"1","pn":"1","list":[
                {"rid":"901","albumId":KUWO_ID,"album":ALBUM,"name":TITLE,"artist":ARTIST}
            ]}}))
        }))
        .route("/api/www/album/albumInfo", get(|Query(params): Query<HashMap<String, String>>| async move {
            assert_eq!(params["albumId"], KUWO_ID);
            Json(json!({"code":200,"data":{"albumId":KUWO_ID,"name":ALBUM,"artist":ARTIST,
                "releaseDate":DATE,"songNum":1,"total":1,"musicList":[
                    {"rid":"901","albumId":KUWO_ID,"name":TITLE,"artist":ARTIST,"track":5,"disc":2}
                ]
            }}))
        }))
        .route("/newh5/singles/songinfoandlrc", get(|Query(params): Query<HashMap<String, String>>| async move {
            assert_eq!(params["musicId"], "901");
            Json(json!({"status":200,"data":{"songinfo":{"id":901},
                "lrclist":[{"time":"1.25","lineLyric":"窗灯照水"}]
            }}))
        }))
}

#[tokio::test]
async fn kuwo_tags_an_exact_track_and_preserves_a_nonmatch_until_manually_selected() -> Result<()> {
    let catalog = CatalogFixture::start(kuwo_routes, Providers::with_kuwo).await?;
    let fixture = &catalog.fixture;
    seed(fixture, FIRST, ARTIST)?;
    seed(fixture, SECOND, "另一位歌手")?;
    let rejected = fixture.root.path().join(SECOND);
    let before = fs::read(&rejected)?;
    let (job, rows) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox",
            "tagging":{"catalogs":["kuwo"],"overwrite":true}}),
            JobKind::Tag,
            JobStatus::Completed,
        )
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 1, 0),
        "{rows:?}"
    );
    let skipped = rows
        .iter()
        .find(|row| row.path == SECOND)
        .context("missing nonmatch")?;
    assert_eq!(skipped.reason.as_deref(), Some("no_match"));
    assert_eq!(fs::read(rejected)?, before);
    let tags = fixture.file(FIRST).await?.tags;
    assert_tags(&tags, (Some(2), Some(5)));
    assert!(
        tags.lyrics
            .as_deref()
            .is_some_and(|lyrics| lyrics.contains("窗灯照水"))
    );
    select_release(fixture, "kuwo", KUWO_ID, "901", (Some(2), Some(5))).await
}

fn kugou(data: Value) -> Json<Value> {
    Json(json!({"status":1,"errcode":0,"data":data}))
}

fn kugou_album() -> Value {
    json!({"albumid":KUGOU_ID,"albumname":ALBUM,"singername":ARTIST,"publishtime":DATE})
}

fn kugou_routes(_base: &str) -> Router {
    Router::new()
        .route(
            "/song_search_v2",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params["keyword"], format!("{ARTIST} {TITLE}"));
                kugou(json!({
                    "page":1,"pagesize":params["pagesize"].parse::<usize>().unwrap(),
                    "total":1,"correctiontype":0,"correctionforce":0,"lists":[
                        {"AlbumID":KUGOU_ID,"AlbumName":ALBUM,"FileHash":KUGOU_HASH,
                         "SongName":TITLE,"SingerName":ARTIST}
                    ]
                }))
            }),
        )
        .route(
            "/api/v3/search/album",
            get(|| async { kugou(json!({"total":1,"info":[kugou_album()]})) }),
        )
        .route(
            "/api/v3/album/info",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params["albumid"], KUGOU_ID);
                kugou(kugou_album())
            }),
        )
        .route(
            "/api/v3/album/song",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params["albumid"], KUGOU_ID);
                kugou(json!({"total":1,"info":[
                    {"hash":KUGOU_HASH,"album_id":KUGOU_ID,"album_audio_id":19,
                     "filename":format!("{ARTIST} - {TITLE}"),"trans_param":{"sort":1}}
                ]}))
            }),
        )
        .route(
            "/app/i/krc.php",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params["hash"], KUGOU_HASH);
                format!("[hash:{KUGOU_HASH}]\n[ti:{TITLE}]\n{LYRIC}")
            }),
        )
}

#[tokio::test]
async fn kugou_tags_a_loose_wav_and_exposes_the_same_album_for_manual_selection() -> Result<()> {
    let catalog = CatalogFixture::start(kugou_routes, Providers::with_kugou).await?;
    let fixture = &catalog.fixture;
    seed(fixture, FIRST, ARTIST)?;
    let (job, rows) = fixture
        .submit_job(
            "/api/jobs",
            json!({"kind":"tag","directory":"Inbox",
            "tagging":{"catalogs":["kugou"],"overwrite":true}}),
            JobKind::Tag,
            JobStatus::Completed,
        )
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let tags = fixture.file(FIRST).await?.tags;
    assert_tags(&tags, (None, Some(1)));
    assert!(
        tags.lyrics
            .as_deref()
            .is_some_and(|lyrics| lyrics.contains("窗灯照水"))
    );
    seed(fixture, SECOND, "未选定")?;
    select_release(fixture, "kugou", KUGOU_ID, "19", (None, Some(1))).await
}
