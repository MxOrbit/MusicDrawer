use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
    tag::{Tag, TagType},
};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::{JobFileDetails, LookupOutcome},
        inventory::{FileRecord, JobFile},
        jobs::{ItemStatus, Job, RunResult},
        refinement::{
            Catalog::{self, Musicbrainz, Netease, Qqmusic},
            EditableTags,
        },
        source_cache::{Confidence, SourceLink},
        stats::JobStatistics,
        tagging::TagField::{self, AlbumArtist, Date},
    },
    http::router,
    infrastructure::{audio::tagging::inspect_edit, providers::Providers, storage::Store},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};
use tower::ServiceExt;

pub const ALBUM: &str = "Northern Lights – First Press";
pub const NEAR_ALBUM: &str = "Northern Lights - First Press";
pub const PRIORITY_ARTIST: &str = "Priority Release Artist";
pub const DATE: &str = "2004-03-15";
pub const QQ_DATE: &str = "2008-04-16";
pub const MB_DATE: &str = "2010-05-17";
pub const ARCHIVE_TEMPLATE: &str = "{album_artist}/{album} ({date})";
pub const DIRECTORY: &str = "Inbox/Pressing";
const TRACK_ARTIST: &str = "Fixture Performer";
pub const TITLES: &[&str] = &["First Lantern", "Second Lantern", "Last Lantern"];
pub const SWAPPED_TRACKS: &[&str] = &[TITLES[0], TITLES[2], TITLES[1]];
const FILENAMES: &[&str] = &["first.wav", "second.wav", "last.wav"];

#[derive(Clone, Copy)]
pub struct Edition {
    pub catalog: Catalog,
    pub id: &'static str,
    pub title: &'static str,
    pub artist: Option<&'static str>,
    pub date: Option<&'static str>,
    /// The index is the provider's track position, irrespective of the title.
    pub tracks: &'static [&'static str],
}

impl Edition {
    pub fn netease(artist: Option<&'static str>) -> Self {
        Self::new(Netease, "91", artist, None)
    }

    pub fn qq(artist: Option<&'static str>, date: Option<&'static str>) -> Self {
        Self::new(Qqmusic, "004cPHRr3nkmJe", artist, date)
    }

    pub fn musicbrainz(artist: Option<&'static str>, date: Option<&'static str>) -> Self {
        Self::new(
            Musicbrainz,
            "10000000-0000-4000-8000-000000000001",
            artist,
            date,
        )
    }

    fn new(
        catalog: Catalog,
        id: &'static str,
        artist: Option<&'static str>,
        date: Option<&'static str>,
    ) -> Self {
        Self {
            catalog,
            id,
            title: ALBUM,
            artist,
            date,
            tracks: TITLES,
        }
    }

    pub fn track_id(self, n: usize) -> String {
        match self.catalog {
            Musicbrainz => format!("20000000-0000-4000-8000-{n:012}"),
            Netease => (900 + n).to_string(),
            Qqmusic => (800 + n).to_string(),
            _ => unreachable!(),
        }
    }

    fn recording(self, n: usize, title: &str) -> Value {
        json!({"id":self.track_id(n),"title":title,"length":1000,
            "artist-credit":[{"name":TRACK_ARTIST}]})
    }

    pub fn detail(self) -> Value {
        let count = self.tracks.len();
        let tracks = self
            .tracks
            .iter()
            .enumerate()
            .map(|(i, title)| {
                let n = i + 1;
                match self.catalog {
                    Netease => json!({"id":self.track_id(n).parse::<u32>().unwrap(),"name":title,
                    "no":n,"disc":"01","duration":1000,"artists":[{"name":TRACK_ARTIST}]}),
                    Qqmusic => json!({"songid":self.track_id(n),"songname":title,"cdIdx":0,
                    "belongCD":n,"singer":[{"name":TRACK_ARTIST}]}),
                    Musicbrainz => json!({"title":title,"position":n,"length":1000,
                    "recording":self.recording(n, title)}),
                    _ => unreachable!(),
                }
            })
            .collect::<Vec<_>>();
        match self.catalog {
            Netease => json!({"code":200,"album":{
                "id":self.id.parse::<u32>().unwrap(),"name":self.title,"size":count,
                "artist":self.artist.map(|name| json!({"name":name})),"songs":tracks
            }}),
            Qqmusic => qq(
                json!({"mid":self.id,"name":self.title,"singername":self.artist,
                "aDate":self.date,"song_begin":0,"cur_song_num":count,"total_song_num":count,"list":tracks}),
            ),
            Musicbrainz => json!({"id":self.id,"title":self.title,"date":self.date,
                "artist-credit":self.artist.iter().map(|name| json!({"name":name})).collect::<Vec<_>>(),
                "media":[{"position":1,"track-count":count,"tracks":tracks}]}),
            _ => unreachable!(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Search(Catalog),
    Detail(Catalog, String),
    BrowseMusicbrainz,
    Unexpected(String),
}

struct Catalogs {
    calls: Arc<Mutex<Vec<Call>>>,
    responses: Arc<Mutex<Responses>>,
    server: JoinHandle<std::io::Result<()>>,
}

#[derive(Default)]
struct Responses {
    listings: Vec<Edition>,
    details: BTreeMap<&'static str, (Catalog, Option<Value>)>,
    cooldown: Option<(&'static str, &'static str)>,
}

impl Responses {
    fn publish(&mut self, editions: &[Edition]) {
        self.listings = editions.to_vec();
        for edition in editions {
            self.details
                .insert(edition.id, (edition.catalog, Some(edition.detail())));
        }
    }
}

impl Catalogs {
    async fn start(editions: &[Edition]) -> Result<(Self, Providers)> {
        let responses = Arc::new(Mutex::new(Responses::default()));
        responses.lock().unwrap().publish(editions);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fixture = Router::new().fallback({
            let calls = calls.clone();
            let responses = responses.clone();
            move |request: Request| {
                let (call, body) = provider_reply(&request, &mut responses.lock().unwrap());
                calls.lock().unwrap().push(call);
                async move { body }
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let providers = Providers::with_endpoints(&origin, &origin, &origin)?
            .with_netease(&origin)?
            .with_qqmusic(&origin)?
            .with_kugou(&origin)?
            .with_kuwo(&origin)?
            .with_migu(&origin)?;
        let server = tokio::spawn(async move { axum::serve(listener, fixture).await });
        Ok((
            Self {
                calls,
                responses,
                server,
            },
            providers,
        ))
    }

    fn assert_requests(&self, workflow: Workflow, editions: &[Edition], result: Expected<'_>) {
        let mut expected = Vec::new();
        let mut previous = None;
        for &i in result.visits {
            let edition = editions[i];
            if previous != Some(edition.catalog) {
                expected.push(Call::Search(edition.catalog));
                if matches!(workflow, Workflow::Tag) && edition.catalog == Musicbrainz {
                    expected.push(Call::BrowseMusicbrainz);
                }
            }
            if !result.search_only.contains(&i) {
                expected.push(Call::Detail(edition.catalog, edition.id.into()));
            }
            previous = Some(edition.catalog);
        }
        assert_eq!(*self.calls.lock().unwrap(), expected, "{workflow:?}");
    }
}

impl Drop for Catalogs {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn qq(data: Value) -> Value {
    json!({"code":0,"subcode":0,"data":data})
}

fn provider_reply(request: &Request, responses: &mut Responses) -> (Call, Response) {
    let uri = request.uri();
    let query: BTreeMap<_, _> =
        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).collect();
    let param = |key| query.get(key).map(|value| value.as_ref());
    let rows = |catalog| {
        responses
            .listings
            .iter()
            .copied()
            .filter(move |edition| edition.catalog == catalog)
    };
    let search = |catalog, body: Value| (Call::Search(catalog), Json(body).into_response());
    let unexpected = || {
        (
            Call::Unexpected(format!("{} {uri}", request.method())),
            StatusCode::BAD_REQUEST.into_response(),
        )
    };
    if request.method() != Method::GET {
        return unexpected();
    }
    match uri.path() {
        "/api/search/get" if param("type") == Some("10") && param("s") == Some(ALBUM) => {
            let hits: Vec<_> = rows(Netease)
                .map(|e| json!({"id":e.id.parse::<u32>().unwrap(),"name":e.title}))
                .collect();
            return search(
                Netease,
                json!({"code":200,"result":{"albumCount":hits.len(),"hasMore":false,"albums":hits}}),
            );
        }
        "/soso/fcgi-bin/client_search_cp"
            if param("t") == Some("8") && param("w") == Some(ALBUM) =>
        {
            let hits: Vec<_> = rows(Qqmusic)
                .map(|e| json!({"albumMID":e.id,"albumName":e.title}))
                .collect();
            return search(
                Qqmusic,
                qq(
                    json!({"album":{"curpage":1,"curnum":hits.len(),"totalnum":hits.len(),"list":hits}}),
                ),
            );
        }
        "/ws/2/recording"
            if param("query").is_some_and(|query| {
                query.contains("recording:\"First Lantern\"") && query.contains(ALBUM)
            }) =>
        {
            let hits: Vec<_> = rows(Musicbrainz)
                .map(|e| e.recording(1, e.tracks[0]))
                .collect();
            return search(
                Musicbrainz,
                json!({"count":hits.len(),"offset":0,"recordings":hits}),
            );
        }
        "/ws/2/release" => {
            let hits: Vec<_> = rows(Musicbrainz)
                .map(|e| json!({"id":e.id,"title":e.title}))
                .collect();
            if param("recording").is_some_and(|id| rows(Musicbrainz).any(|e| id == e.track_id(1))) {
                return (
                    Call::BrowseMusicbrainz,
                    Json(json!({"release-count":hits.len(),"release-offset":0,"releases":hits}))
                        .into_response(),
                );
            }
            if param("query") == Some(format!("release:\"{ALBUM}\"").as_str()) {
                return search(
                    Musicbrainz,
                    json!({"count":hits.len(),"offset":0,"releases":hits}),
                );
            }
        }
        _ => {}
    }
    let candidate = if let Some(id) = uri.path().strip_prefix("/api/album/") {
        Some((Netease, id))
    } else if let Some(id) = uri.path().strip_prefix("/ws/2/release/") {
        Some((Musicbrainz, id))
    } else if uri.path() == "/v8/fcg-bin/fcg_v8_album_info_cp.fcg"
        && param("song_begin") == Some("0")
    {
        param("albummid").map(|id| (Qqmusic, id))
    } else {
        None
    };
    if let Some((catalog, id)) = candidate
        && let Some((source, detail)) = responses.details.get(id)
        && *source == catalog
    {
        let call = Call::Detail(catalog, id.to_owned());
        if let Some((limited, seconds)) = responses.cooldown
            && id == limited
        {
            responses.cooldown = None;
            return (
                call,
                (StatusCode::TOO_MANY_REQUESTS, [("retry-after", seconds)]).into_response(),
            );
        }
        return (
            call,
            match detail {
                Some(body) => Json(body.clone()).into_response(),
                // An unavailable edition is a permanent access failure here.
                None => StatusCode::FORBIDDEN.into_response(),
            },
        );
    }
    unexpected()
}

#[derive(Debug, Clone, Copy)]
pub enum Workflow {
    Tag,
    Archive,
}

#[derive(Clone, Copy)]
pub struct Expected<'a> {
    artist: Option<&'a str>,
    date: Option<&'a str>,
    visits: &'a [usize],
    search_only: &'a [usize],
    without_links: &'a [usize],
    noncontributor: Option<(
        usize,
        LookupOutcome,
        Option<&'static str>,
        Option<Confidence>,
    )>,
    online: bool,
}

impl<'a> Expected<'a> {
    pub fn new(artist: Option<&'a str>, date: Option<&'a str>, visits: &'a [usize]) -> Self {
        Self {
            artist,
            date,
            visits,
            search_only: &[],
            without_links: &[],
            noncontributor: None,
            online: true,
        }
    }

    pub fn without_links(mut self, indices: &'a [usize]) -> Self {
        self.without_links = indices;
        self
    }

    pub fn search_only(mut self, indices: &'a [usize]) -> Self {
        self.search_only = indices;
        self
    }

    pub fn noncontributor(
        mut self,
        index: usize,
        outcome: LookupOutcome,
        reason: Option<&'static str>,
        confidence: Option<Confidence>,
    ) -> Self {
        self.noncontributor = Some((index, outcome, reason, confidence));
        self
    }

    pub fn offline(mut self) -> Self {
        self.online = false;
        self
    }
}

pub type Contribution = (usize, Confidence, &'static [TagField]);

pub fn found(index: usize, confidence: Confidence, fields: &'static [TagField]) -> Contribution {
    (index, confidence, fields)
}

pub async fn check_both(
    editions: &[Edition],
    mode: Option<&str>,
    expected: Expected<'_>,
    found: &[Contribution],
) -> Result<()> {
    let order = editions.iter().fold(Vec::new(), |mut catalogs, edition| {
        if !catalogs.contains(&edition.catalog) {
            catalogs.push(edition.catalog);
        }
        catalogs
    });
    for workflow in [Workflow::Tag, Workflow::Archive] {
        let fixture = Fixture::new(editions, workflow).await?;
        fixture
            .check(&order, mode, ARCHIVE_TEMPLATE, expected, found)
            .await?;
    }
    Ok(())
}

pub struct Fixture<'a> {
    _temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
    store: Store,
    catalogs: Catalogs,
    editions: &'a [Edition],
    workflow: Workflow,
}

impl<'a> Fixture<'a> {
    pub async fn new(editions: &'a [Edition], workflow: Workflow) -> Result<Self> {
        let (catalogs, providers) = Catalogs::start(editions).await?;
        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let root = parent.join("Music");
        fs::create_dir_all(root.join(DIRECTORY))?;
        fs::create_dir(root.join("Library"))?;
        for (i, name) in filenames(workflow).iter().enumerate() {
            write_wav(&root.join(DIRECTORY).join(name), TITLES[i], i as u32 + 1)?;
        }
        let store = Store::connect(&format!(
            "sqlite://{}",
            parent.join("matching.db").display()
        ))
        .await?;
        let app = router(
            Application::start(root.clone(), store.clone(), providers),
            parent.join("web"),
        );
        Ok(Self {
            _temp: temp,
            root,
            app,
            store,
            catalogs,
            editions,
            workflow,
        })
    }

    pub fn tags(&self, path: &str) -> Result<EditableTags> {
        Ok(inspect_edit(&self.root, path)?.tags)
    }

    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.catalogs.calls.lock().unwrap())
    }

    pub fn publish(&self, editions: &[Edition]) {
        self.catalogs.responses.lock().unwrap().publish(editions);
    }

    pub fn limit_detail_once(&self, edition: Edition, seconds: &'static str) {
        self.catalogs.responses.lock().unwrap().cooldown = Some((edition.id, seconds));
    }

    pub fn set_detail(&self, edition: Edition, detail: Option<Value>) {
        self.catalogs
            .responses
            .lock()
            .unwrap()
            .details
            .insert(edition.id, (edition.catalog, detail));
    }

    pub async fn archive(
        &self,
        directory: &str,
        catalogs: &[Catalog],
        mode: &str,
    ) -> Result<(Job, Vec<JobFile>)> {
        let job = self
            .run(json!({
                "kind": "archive_music", "directory": directory,
                "archive_music": {"albums": {
                    "lookup_release_date": true,
                    "catalogs": catalogs, "match_mode": mode, "prefer_cache": false,
                    "destination": "Library", "directory_template": ARCHIVE_TEMPLATE
                }}
            }))
            .await?;
        let rows: Vec<JobFile> = self.items(&job).await?;
        assert_eq!(rows.len(), TITLES.len());
        assert_eq!((job.failed, job.skipped), (0, 0));
        Ok((job, rows))
    }

    pub async fn tag_one(
        &self,
        order: &[Catalog],
        fields: &[TagField],
        mode: &str,
    ) -> Result<(Job, [JobFile; 1])> {
        self.tag_with_cache(order, fields, mode, None).await
    }

    pub async fn tag_with_cache(
        &self,
        order: &[Catalog],
        fields: &[TagField],
        mode: &str,
        prefer_cache: Option<bool>,
    ) -> Result<(Job, [JobFile; 1])> {
        let mut tagging = json!({"catalogs":order, "fields":fields, "match_mode":mode});
        if let Some(prefer_cache) = prefer_cache {
            tagging["prefer_cache"] = json!(prefer_cache);
        }
        let job = self
            .run(json!({"kind":"tag", "directory":DIRECTORY, "tagging":tagging}))
            .await?;
        let items = self.items(&job).await?;
        Ok((job, items))
    }

    async fn items<T: DeserializeOwned>(&self, job: &Job) -> Result<T> {
        self.request(
            Method::GET,
            &format!("/api/jobs/{}/items?include_unchanged=true", job.id),
            StatusCode::OK,
            Value::Null,
        )
        .await
    }

    pub async fn details(&self, job: &Job, row: &JobFile) -> Result<JobFileDetails> {
        self.request(
            Method::GET,
            &format!("/api/jobs/{}/items/{}/details", job.id, row.id),
            StatusCode::OK,
            Value::Null,
        )
        .await
    }

    pub async fn stats(&self, job: &Job) -> Result<JobStatistics> {
        self.request(
            Method::GET,
            &format!("/api/jobs/{}/stats", job.id),
            StatusCode::OK,
            Value::Null,
        )
        .await
    }

    pub async fn links(
        &self,
        job: &Job,
        row: &JobFile,
        catalog: Catalog,
    ) -> Result<Vec<SourceLink>> {
        let root = self
            .store
            .root_key(&job.id)
            .await?
            .context("missing job root")?;
        self.store
            .source_links(
                &root,
                row.file_id.as_deref().context("missing stable ID")?,
                catalog,
            )
            .await
    }

    pub async fn check(
        &self,
        order: &[Catalog],
        mode: Option<&str>,
        template: &str,
        expected: Expected<'_>,
        found: &[Contribution],
    ) -> Result<()> {
        let scan = self
            .run(json!({"kind":"scan","directory":DIRECTORY}))
            .await?;
        let names = filenames(self.workflow);
        assert_eq!(scan.failed, 0);
        let originals: Vec<FileRecord> = self
            .request(
                Method::GET,
                "/api/library/files",
                StatusCode::OK,
                Value::Null,
            )
            .await?;
        assert_eq!(originals.len(), names.len());
        let tag = matches!(self.workflow, Workflow::Tag);
        let mut options = if tag {
            json!({"catalogs":order,"fields":[AlbumArtist,Date]})
        } else {
            json!({"catalogs":order,"destination":"Library","directory_template":template,"lookup_release_date":expected.online})
        };
        if let Some(mode) = mode {
            options["match_mode"] = json!(mode);
        }
        let kind = if tag { "tag" } else { "archive_music" };
        let mut request = json!({"kind":kind,"directory":DIRECTORY});
        if tag {
            request["tagging"] = options;
        } else {
            request["archive_music"] = json!({"albums": options});
        }
        let before = names
            .iter()
            .map(|name| {
                let source = self.root.join(DIRECTORY).join(name);
                Ok((fs::read(&source)?, fs::metadata(source)?.ino()))
            })
            .collect::<Result<Vec<_>>>()?;
        let job = self.run(request).await?;
        let rows: Vec<JobFile> = self.items(&job).await?;
        assert_eq!(
            (job.updated, job.unchanged, job.skipped, job.failed),
            (names.len() as i64, 0, 0, 0)
        );
        assert_eq!(rows.len(), names.len());
        for (i, name) in names.iter().enumerate() {
            let source = format!("{DIRECTORY}/{name}");
            let row = rows
                .iter()
                .find(|row| row.result.path == source)
                .context("missing matching job row")?;
            let id = row.file_id.as_deref().context("missing stable ID")?;
            let original = originals
                .iter()
                .find(|record| record.path == source)
                .context("missing scanned track")?;
            assert_eq!(id, original.id);
            assert_eq!(row.result.status, ItemStatus::Updated, "{:?}", row.result);
            let path = if tag {
                source.clone()
            } else {
                archive_path(name, expected)
            };
            assert_eq!(
                row.current
                    .as_ref()
                    .context("missing current inventory")?
                    .path,
                path
            );
            let actual = self.tags(&path)?;
            assert_eq!(actual.album.as_deref(), Some(ALBUM));
            assert_eq!(actual.title.as_deref(), Some(TITLES[i]));
            assert_eq!(actual.artist.as_deref(), Some(TRACK_ARTIST));
            assert_eq!((actual.track, actual.disc), (Some(i as u32 + 1), Some(1)));
            assert_eq!(
                (actual.album_artist.as_deref(), actual.date.as_deref()),
                if tag {
                    (expected.artist, expected.date)
                } else {
                    (None, None)
                },
                "{path}"
            );
            if tag {
                let fields = [(AlbumArtist, expected.artist), (Date, expected.date)];
                let updated: Vec<_> = fields.iter().filter_map(|&(f, v)| v.map(|_| f)).collect();
                let missing: Vec<_> = fields
                    .iter()
                    .filter(|(_, value)| value.is_none())
                    .map(|(field, _)| field.as_str())
                    .collect();
                assert_eq!(row.result.updated_fields, updated);
                assert_eq!(row.result.missing, missing);
            } else {
                let target = self.root.join(&path);
                assert_eq!(row.result.actual_path, path);
                assert!(!self.root.join(&source).exists());
                assert_eq!(fs::read(&target)?, before[i].0, "{path} bytes changed");
                assert_eq!(
                    fs::metadata(&target)?.ino(),
                    before[i].1,
                    "{path} inode changed"
                );
                assert!(row.result.updated_fields.is_empty());
            }
            self.check_sources(&job, row, i + 1, expected, found)
                .await?;
        }
        self.catalogs
            .assert_requests(self.workflow, self.editions, expected);
        Ok(())
    }

    async fn check_sources(
        &self,
        job: &Job,
        row: &JobFile,
        position: usize,
        expected: Expected<'_>,
        found: &[Contribution],
    ) -> Result<()> {
        let detail = self.details(job, row).await?;
        assert!(detail.file_errors.is_empty(), "{detail:?}");
        let observed: Vec<_> = detail
            .sources
            .iter()
            .filter(|source| !source.fields.is_empty())
            .map(|source| (source.catalog, source.fields.as_slice()))
            .collect();
        let contributed: Vec<_> = found
            .iter()
            .map(|&(index, _, fields)| (self.editions[index].catalog, fields))
            .collect();
        assert_eq!(observed, contributed, "{:?}: {detail:?}", self.workflow);
        if let Some((index, outcome, reason, confidence)) = expected.noncontributor {
            let catalog = self.editions[index].catalog;
            let source = detail
                .sources
                .iter()
                .find(|source| source.catalog == catalog)
                .context("missing noncontributing source diagnostic")?;
            assert_eq!(
                (source.outcome, source.confidence),
                (outcome, confidence),
                "{source:?}"
            );
            if let Some(reason) = reason {
                assert_eq!(source.reason.as_deref(), Some(reason));
            }
        }
        for &(index, confidence, _) in found {
            let edition = self.editions[index];
            let source = detail
                .sources
                .iter()
                .find(|source| source.catalog == edition.catalog)
                .context("missing source diagnostic")?;
            assert_eq!(source.outcome, LookupOutcome::Found);
            assert_eq!(source.confidence, Some(confidence), "{source:?}");
            let links = self.links(job, row, edition.catalog).await?;
            assert_eq!(links.len(), 1, "{links:?}");
            assert_eq!(links[0].matched.album_id, edition.id);
            assert_eq!(links[0].matched.confidence, confidence);
            if matches!(self.workflow, Workflow::Tag) {
                assert_eq!(
                    links[0].matched.track_id.as_deref(),
                    Some(edition.track_id(position).as_str())
                );
            }
        }
        for &index in expected.without_links {
            let edition = self.editions[index];
            let links = self.links(job, row, edition.catalog).await?;
            assert!(
                links.is_empty(),
                "unexpected adoption of {edition_id}: {links:?}",
                edition_id = edition.id
            );
        }
        Ok(())
    }

    async fn run(&self, body: Value) -> Result<Job> {
        let job: Job = self
            .request(Method::POST, "/api/jobs", StatusCode::ACCEPTED, body)
            .await?;
        let uri = format!("/api/jobs/{}", job.id);
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let job: Job = self
                    .request(Method::GET, &uri, StatusCode::OK, Value::Null)
                    .await?;
                if job.run_status.state.is_terminal() {
                    assert_eq!(job.run_status.result, Some(RunResult::Succeeded), "{job:?}");
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .with_context(|| format!("waiting for {uri}"))?
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        uri: &str,
        expected: StatusCode,
        body: Value,
    ) -> Result<T> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let payload = to_bytes(response.into_body(), 1024 * 1024).await?;
        ensure!(
            status == expected,
            "{method} {uri}: {status} {}",
            String::from_utf8_lossy(&payload)
        );
        Ok(serde_json::from_slice(&payload)?)
    }
}

fn filenames(workflow: Workflow) -> &'static [&'static str] {
    match workflow {
        Workflow::Tag => &FILENAMES[..1],
        Workflow::Archive => FILENAMES,
    }
}

fn archive_path(name: &str, expected: Expected<'_>) -> String {
    let artist = expected.artist.unwrap_or("Various Artists");
    let date = expected
        .date
        .map_or_else(String::new, |date| format!(" ({date})"));
    format!("Library/{artist}/{ALBUM}{date}/{name}")
}

fn write_wav(path: &Path, title: &str, position: u32) -> Result<()> {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&16036u32.to_le_bytes());
    bytes.extend_from_slice(
        b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x80\x3e\0\0",
    );
    bytes.resize(16044, position as u8);
    fs::write(path, bytes)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.to_owned());
    tag.set_artist(TRACK_ARTIST.to_owned());
    tag.set_album(ALBUM.to_owned());
    tag.set_track(position);
    tag.set_disk(1);
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}
