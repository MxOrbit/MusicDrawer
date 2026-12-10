use std::collections::HashSet;

use anyhow::{Context, Result, anyhow, bail, ensure};
use jiff::{Timestamp, tz::TimeZone};
use reqwest::Url;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use url::Host;

use crate::domain::refinement::{
    Catalog, CatalogAccessError, EditableTags, ReleaseDetail, ReleaseSummary, SearchKind,
};

use super::{
    catalog::{MAX_RELEASE_TRACKS, SEARCH_LIMIT, edition_values, metadata_text},
    http::{Http, Service, endpoint},
};

pub const DEFAULT_NETEASE: &str = "https://music.163.com";
const SEARCH_PATH: &str = "/api/search/get";
const LYRICS_PATH: &str = "/api/song/lyric";
const MAX_SEARCH_BYTES: usize = 512 * 1024;
const MAX_ALBUM_BYTES: usize = 4 * 1024 * 1024;
const MAX_LYRIC_BYTES: usize = 256 * 1024;

#[derive(Clone)]
pub(super) struct NetEase {
    base: Url,
}

impl NetEase {
    pub fn new(base: &str) -> Result<Self> {
        let base = endpoint(base).map_err(|_| anyhow!("invalid NetEase origin"))?;
        ensure!(
            base.scheme() == "https" || literal_loopback(&base),
            "NetEase requires HTTPS"
        );
        Ok(Self { base })
    }

    pub async fn search(
        &self,
        http: &Http,
        kind: SearchKind,
        q: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let result = self.search_page(http, kind, q).await?;
        match kind {
            SearchKind::Album => Ok(summaries(
                result.albums.context("NetEase omitted album results")?,
                AlbumMetadata::summary,
            )),
            SearchKind::Track => Ok(summaries(
                result.songs.context("NetEase omitted track results")?,
                TrackHit::summary,
            )),
        }
    }

    pub(super) async fn complete_album_search(
        &self,
        http: &Http,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let result = self.search_page(http, SearchKind::Album, q).await?;
        let Some(rows) = result.complete_rows(SearchKind::Album) else {
            return Ok(None);
        };
        let count = rows.len();
        let releases = summaries(rows, AlbumMetadata::summary);
        Ok((releases.len() == count).then_some(releases))
    }

    pub(super) async fn complete_track_search(
        &self,
        http: &Http,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let result = self.search_page(http, SearchKind::Track, q).await?;
        let Some(rows) = result.complete_rows(SearchKind::Track) else {
            return Ok(None);
        };
        let verified = rows
            .into_iter()
            .map(|row| {
                serde_json::from_value::<TrackHit>(row)
                    .ok()?
                    .verified_summary()
            })
            .collect::<Option<Vec<_>>>();
        Ok(verified.map(|releases| distinct_releases(releases.into_iter())))
    }

    async fn search_page(&self, http: &Http, kind: SearchKind, q: &str) -> Result<SearchResult> {
        let mut url = self.url(SEARCH_PATH);
        url.query_pairs_mut()
            .append_pair("s", q)
            .append_pair(
                "type",
                match kind {
                    SearchKind::Album => "10",
                    SearchKind::Track => "1",
                },
            )
            .append_pair("limit", &SEARCH_LIMIT.to_string())
            .append_pair("offset", "0");
        let search: SearchResponse = request(http, url, MAX_SEARCH_BYTES)
            .await?
            .context("NetEase search returned not found")?;
        Ok(search.result)
    }

    pub async fn detail(&self, http: &Http, id: &str) -> Result<Option<ReleaseDetail>> {
        Ok(self.album(http, id).await?.map(|album| ReleaseDetail {
            release: album.release,
            tracks: album.tracks.into_iter().map(|track| track.tags).collect(),
        }))
    }

    pub(super) async fn cover_url(&self, http: &Http, id: &str) -> Result<Option<Url>> {
        let Some(album) = self.fetch_album(http, id).await? else {
            return Ok(None);
        };
        Ok(album
            .album
            .pic_url
            .as_deref()
            .and_then(|value| self.cover_location(value)))
    }

    pub(super) async fn track_lyrics(
        &self,
        http: &Http,
        album_id: &str,
        selected: &EditableTags,
    ) -> Result<Option<String>> {
        let Some(album) = self.album(http, album_id).await? else {
            return Ok(None);
        };
        // Verify that the selected tags still identify one row within this exact edition.
        let mut matches = album
            .tracks
            .into_iter()
            .filter(|track| &track.tags == selected);
        let Some(track) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Ok(None);
        }
        let mut url = self.url(LYRICS_PATH);
        url.query_pairs_mut()
            .append_pair("id", &track.id.to_string())
            .append_pair("lv", "-1")
            .append_pair("kv", "-1")
            .append_pair("tv", "-1");
        let Some(lyrics): Option<LyricsResponse> = request(http, url, MAX_LYRIC_BYTES).await?
        else {
            return Ok(None);
        };
        if lyrics.nolyric || lyrics.uncollected {
            return Ok(None);
        }
        let lyric = lyrics.lrc.and_then(|lrc| lrc.lyric);
        ensure!(
            lyric.as_deref().is_none_or(|text| !text.contains('\0')),
            "invalid NetEase lyric text"
        );
        Ok(lyric.filter(|text| !text.trim().is_empty()))
    }

    async fn album(&self, http: &Http, id: &str) -> Result<Option<AlbumDetail>> {
        self.fetch_album(http, id)
            .await?
            .map(AlbumResponse::detail)
            .transpose()
    }

    async fn fetch_album(&self, http: &Http, id: &str) -> Result<Option<AlbumResponse>> {
        let id = parse_id(id).context("invalid NetEase album ID")?;
        let album: Option<AlbumResponse> =
            request(http, self.url(&format!("/api/album/{id}")), MAX_ALBUM_BYTES).await?;
        ensure!(
            album
                .as_ref()
                .is_none_or(|album| album.album.metadata.id.positive() == Some(id)),
            "NetEase returned an unexpected album ID"
        );
        Ok(album)
    }

    fn cover_location(&self, value: &str) -> Option<Url> {
        let mut url = Url::parse(value).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        if literal_loopback(&self.base) && url.origin() == self.base.origin() {
            return Some(url);
        }
        if url.port().is_some()
            || !matches!(
                url.host_str(),
                Some(
                    "p1.music.126.net"
                        | "p2.music.126.net"
                        | "p3.music.126.net"
                        | "p4.music.126.net"
                )
            )
        {
            return None;
        }
        url.set_scheme("https").ok()?;
        Some(url)
    }

    fn url(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(path);
        url
    }
}

fn literal_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(addr)) => addr.is_loopback(),
        Some(Host::Ipv6(addr)) => addr.is_loopback(),
        _ => false,
    }
}

async fn request<T: DeserializeOwned>(http: &Http, url: Url, limit: usize) -> Result<Option<T>> {
    let Some(body) = http
        .get(url, limit, Service::Netease)
        .await
        .context("NetEase request failed")?
    else {
        return Ok(None);
    };
    let status: ApiStatus = serde_json::from_slice(&body).context("invalid NetEase status")?;
    match status.code {
        200 => serde_json::from_slice(&body)
            .context("invalid NetEase response")
            .map(Some),
        404 => Ok(None),
        -462 => Err(CatalogAccessError::VerificationRequired.into()),
        429 => Err(CatalogAccessError::RateLimited.into()),
        code => bail!("NetEase returned status {code}"),
    }
}

#[derive(Deserialize)]
struct ApiStatus {
    code: i32,
}

#[derive(Deserialize)]
struct SearchResponse {
    result: SearchResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    albums: Option<Vec<Value>>,
    songs: Option<Vec<Value>>,
    album_count: Option<usize>,
    song_count: Option<usize>,
    has_more: Option<bool>,
}

impl SearchResult {
    fn complete_rows(self, kind: SearchKind) -> Option<Vec<Value>> {
        let (rows, total) = match kind {
            SearchKind::Album => (self.albums?, self.album_count?),
            SearchKind::Track => (self.songs?, self.song_count?),
        };
        (self.has_more != Some(true) && total == rows.len() && total <= SEARCH_LIMIT)
            .then_some(rows)
    }
}

fn summaries<T: DeserializeOwned>(
    rows: Vec<Value>,
    into_summary: impl Fn(T) -> Option<ReleaseSummary>,
) -> Vec<ReleaseSummary> {
    distinct_releases(
        rows.into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .filter_map(into_summary),
    )
}

fn distinct_releases(releases: impl Iterator<Item = ReleaseSummary>) -> Vec<ReleaseSummary> {
    let mut seen = HashSet::new();
    releases
        .filter(|release| seen.insert(release.id.clone()))
        .take(SEARCH_LIMIT)
        .collect()
}

#[derive(Deserialize)]
struct TrackHit {
    id: Option<Number>,
    name: Option<String>,
    album: Option<AlbumMetadata>,
    al: Option<AlbumMetadata>,
}

impl TrackHit {
    fn summary(self) -> Option<ReleaseSummary> {
        let album = self.album.and_then(AlbumMetadata::summary);
        let al = self.al.and_then(AlbumMetadata::summary);
        if let (Some(album), Some(al)) = (&album, &al)
            && album.id != al.id
        {
            return None;
        }
        album.or(al)
    }

    fn verified_summary(self) -> Option<ReleaseSummary> {
        self.id.as_ref()?.positive()?;
        metadata_text(self.name.as_deref()?)?;
        self.summary()
    }
}

#[derive(Deserialize)]
struct AlbumMetadata {
    id: Number,
    name: String,
    #[serde(rename = "publishTime")]
    publish_time: Option<i64>,
    artist: Option<Artist>,
    artists: Option<Vec<Artist>>,
}

impl AlbumMetadata {
    fn summary(self) -> Option<ReleaseSummary> {
        let id = self.id.positive()?;
        let title = metadata_text(&self.name)?.to_owned();
        let artist = self.artists.as_deref().and_then(credit).or_else(|| {
            self.artist
                .as_ref()
                .and_then(|artist| artist.name.as_deref())
                .and_then(metadata_text)
                .map(str::to_owned)
        });
        Some(ReleaseSummary {
            source: Catalog::Netease,
            id: id.to_string(),
            title,
            artist,
            date: self.publish_time.and_then(release_date),
            country: None,
            catalog_number: None,
            format: None,
        })
    }
}

#[derive(Deserialize)]
struct AlbumResponse {
    album: Album,
    songs: Option<Vec<Song>>,
}

#[derive(Deserialize)]
struct Album {
    #[serde(flatten)]
    metadata: AlbumMetadata,
    size: Option<usize>,
    #[serde(rename = "picUrl")]
    pic_url: Option<String>,
    songs: Option<Vec<Song>>,
}

impl AlbumResponse {
    fn detail(self) -> Result<AlbumDetail> {
        let release = self
            .album
            .metadata
            .summary()
            .context("invalid NetEase album metadata")?;
        let top = self.songs.filter(|songs| !songs.is_empty());
        let embedded = self.album.songs.filter(|songs| !songs.is_empty());
        if let (Some(top), Some(embedded)) = (&top, &embedded) {
            ensure!(
                top.len() == embedded.len()
                    && top
                        .iter()
                        .zip(embedded)
                        .all(|(a, b)| a.id.positive() == b.id.positive()),
                "NetEase album returned conflicting track lists"
            );
        }
        let songs = top
            .or(embedded)
            .context("NetEase album omitted its track list")?;
        ensure!(
            songs.len() <= MAX_RELEASE_TRACKS
                && self.album.size.is_none_or(|size| size == songs.len()),
            "NetEase album returned an incomplete or oversized track list"
        );
        let tracks = songs
            .into_iter()
            .map(|song| song.tags(&release))
            .collect::<Result<Vec<_>>>()?;
        Ok(AlbumDetail { release, tracks })
    }
}

struct AlbumDetail {
    release: ReleaseSummary,
    tracks: Vec<AlbumTrack>,
}

struct AlbumTrack {
    id: u64,
    tags: EditableTags,
}

#[derive(Deserialize)]
struct Song {
    id: Number,
    name: String,
    artists: Option<Vec<Artist>>,
    ar: Option<Vec<Artist>>,
    disc: Option<Number>,
    cd: Option<Number>,
    no: Option<Number>,
}

impl Song {
    fn tags(self, album: &ReleaseSummary) -> Result<AlbumTrack> {
        let track_id = self.id.positive().context("invalid NetEase track ID")?;
        let title = metadata_text(&self.name).context("invalid NetEase track title")?;
        let disc = self.disc.and_then(|disc| disc.position());
        let cd = self.cd.and_then(|disc| disc.position());
        ensure!(
            disc.is_none() || cd.is_none() || disc == cd,
            "conflicting NetEase disc positions"
        );
        let artist = self
            .artists
            .as_deref()
            .and_then(credit)
            .or_else(|| self.ar.as_deref().and_then(credit));
        Ok(AlbumTrack {
            id: track_id,
            tags: EditableTags {
                title: Some(title.to_owned()),
                artist,
                album: Some(album.title.clone()),
                album_artist: album.artist.clone(),
                date: album.date.clone(),
                disc: disc.or(cd),
                track: self.no.and_then(|number| number.position()),
                ..Default::default()
            },
        })
    }
}

#[derive(Deserialize)]
struct Artist {
    name: Option<String>,
}

fn credit(artists: &[Artist]) -> Option<String> {
    edition_values(artists.iter().filter_map(|artist| artist.name.as_deref()))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Integer(u64),
    Text(String),
}

impl Number {
    fn positive(&self) -> Option<u64> {
        match self {
            Self::Integer(value) => (*value > 0).then_some(*value),
            Self::Text(value) => parse_id(value),
        }
    }

    fn position(&self) -> Option<u32> {
        self.positive()?.try_into().ok()
    }
}

fn parse_id(value: &str) -> Option<u64> {
    if value.len() > 20 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok().filter(|id| *id > 0)
}

fn release_date(epoch_millis: i64) -> Option<String> {
    if epoch_millis == 0 {
        return None;
    }
    let timestamp = Timestamp::from_millisecond(epoch_millis).ok()?;
    let day = TimeZone::get("Asia/Shanghai")
        .ok()?
        .to_datetime(timestamp)
        .date();
    (day.year() > 0).then(|| day.to_string())
}

#[derive(Deserialize)]
struct LyricsResponse {
    #[serde(default)]
    nolyric: bool,
    #[serde(default)]
    uncollected: bool,
    lrc: Option<Lrc>,
}

#[derive(Deserialize)]
struct Lrc {
    lyric: Option<String>,
}

#[cfg(test)]
mod tests;
