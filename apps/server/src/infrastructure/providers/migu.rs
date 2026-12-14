use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use url::Host;

use crate::domain::{
    refinement::{Catalog, EditableTags, ReleaseDetail, ReleaseSummary, SearchKind},
    stats::Provider,
};

use super::{
    cache,
    catalog::{edition_values, metadata_text},
    http::{Http, Service, endpoint},
};

pub const DEFAULT_MIGU: &str = "https://app.u.nf.migu.cn";
const ALBUM_ORIGIN: &str = "https://app.c.nf.migu.cn";
const ASSET_HOST: &str = "d.musicapp.migu.cn";
const ASSET_PREFIX: &str = "/data/oss/resource/";
const SEARCH_PATH: &str = "/pc/v1.0/content/search_all.do";
const ALBUM_PATH: &str = "/MIGUM2.0/v1.0/content/resourceinfo.do";
const TRACKS_PATH: &str = "/MIGUM2.0/v1.0/content/queryAlbumSong";
const SEARCH_PAGE_SIZE: usize = 20;
const ALBUM_PAGE_SIZE: usize = 50;
const MAX_ALBUM_PAGES: usize = 4;
const MAX_SEARCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_ALBUM_BYTES: usize = 4 * 1024 * 1024;
const MAX_LYRIC_BYTES: usize = 256 * 1024;
const ALBUM_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone)]
pub(super) struct Migu {
    search_origin: Url,
    album_origin: Url,
}

impl Migu {
    pub fn new(base: &str) -> Result<Self> {
        let search_origin = endpoint(base).map_err(|_| anyhow!("invalid Migu origin"))?;
        let loopback = match search_origin.host() {
            Some(Host::Ipv4(address)) => address.is_loopback(),
            Some(Host::Ipv6(address)) => address.is_loopback(),
            _ => false,
        };
        ensure!(
            search_origin.scheme() == "https" || loopback,
            "Migu requires HTTPS"
        );
        let album_origin = if search_origin == endpoint(DEFAULT_MIGU)? {
            endpoint(ALBUM_ORIGIN)?
        } else {
            search_origin.clone()
        };
        Ok(Self {
            search_origin,
            album_origin,
        })
    }

    pub(super) async fn search(
        &self,
        http: &Http,
        kind: SearchKind,
        q: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let page = self.search_page(http, kind, q).await?;
        Ok(page.summaries(kind, false).unwrap_or_default())
    }

    pub(super) async fn complete_album_search(
        &self,
        http: &Http,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        self.complete_search(http, SearchKind::Album, q).await
    }

    pub(super) async fn complete_track_search(
        &self,
        http: &Http,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        self.complete_search(http, SearchKind::Track, q).await
    }

    async fn complete_search(
        &self,
        http: &Http,
        kind: SearchKind,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let page = self.search_page(http, kind, q).await?;
        if !page.is_complete(kind) {
            return Ok(None);
        }
        Ok(page.summaries(kind, true))
    }

    async fn search_page(&self, http: &Http, kind: SearchKind, q: &str) -> Result<SearchPage> {
        let mut url = self.search_origin.join(SEARCH_PATH)?;
        url.query_pairs_mut()
            .append_pair("text", q)
            .append_pair("pageNo", "1")
            .append_pair("pageSize", &SEARCH_PAGE_SIZE.to_string())
            .append_pair(
                "searchSwitch",
                match kind {
                    SearchKind::Album => r#"{"album":1}"#,
                    SearchKind::Track => r#"{"song":1}"#,
                },
            );
        let response: SearchResponse = request(http, url, MAX_SEARCH_BYTES)
            .await?
            .context("Migu search returned not found")?;
        let page = match kind {
            SearchKind::Album => response.album_result_data,
            SearchKind::Track => response.song_result_data,
        }
        .context("Migu omitted search results")?;
        let total = page.total.as_ref().and_then(Number::value);
        let rows = match page.rows {
            Some(rows) => rows,
            None if total == Some(0) => Vec::new(),
            None => anyhow::bail!("Migu omitted result rows"),
        };
        Ok(SearchPage { total, rows })
    }

    pub(super) fn origin(&self) -> &str {
        self.search_origin.as_str()
    }

    #[cfg(test)]
    pub(super) async fn detail(&self, http: &Http, id: &str) -> Result<Option<ReleaseDetail>> {
        Ok(self
            .detail_with_ids(http, id)
            .await?
            .map(|(detail, _)| detail))
    }

    pub(super) async fn detail_with_ids(
        &self,
        http: &Http,
        id: &str,
    ) -> Result<Option<(ReleaseDetail, Vec<Option<String>>)>> {
        Ok(self.release(http, id).await?.map(|(release, rows)| {
            let (tracks, ids) = rows
                .into_iter()
                .map(|track| (track.tags, Some(track.copyright_id)))
                .unzip();
            (ReleaseDetail { release, tracks }, ids)
        }))
    }

    pub(super) async fn track_lyrics(
        &self,
        http: &Http,
        id: &str,
        selected: &EditableTags,
        expected_song: Option<&str>,
    ) -> Result<Option<String>> {
        let Some((_, tracks)) = self.release(http, id).await? else {
            return Ok(None);
        };
        let mut matches = tracks.into_iter().filter(|track| &track.tags == selected);
        let Some(track) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some()
            || expected_song.is_some_and(|expected| track.copyright_id != expected)
        {
            return Ok(None);
        }
        let Some(url) = track
            .lyric_url
            .as_deref()
            .and_then(|value| self.asset_url(value))
        else {
            return Ok(None);
        };
        let Some(bytes) = http.get(url, MAX_LYRIC_BYTES, Service::Migu).await? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes).context("invalid Migu lyric encoding")?;
        let text = text.trim_start_matches('\u{feff}');
        ensure!(
            !text.contains('\0') && !text.trim_start().starts_with('<'),
            "invalid Migu lyric text"
        );
        Ok((!text.trim().is_empty()).then(|| text.to_owned()))
    }

    pub(super) async fn cover_url(&self, http: &Http, id: &str) -> Result<Option<Url>> {
        Ok(self.album(http, id).await?.and_then(|album| {
            album
                .cover
                .as_deref()
                .and_then(|value| self.asset_url(value))
        }))
    }

    fn cover_location(&self, album: &Album) -> Option<String> {
        album.img_items.iter().find_map(|image| {
            let url = self.asset_url(&image.img)?;
            let filename = url.path().rsplit('/').next()?;
            let supported = filename.rsplit_once('.').is_none_or(|(_, ext)| {
                ["jpg", "jpeg", "png"]
                    .iter()
                    .any(|format| ext.eq_ignore_ascii_case(format))
            });
            supported.then(|| url.into())
        })
    }

    fn asset_url(&self, value: &str) -> Option<Url> {
        let url = Url::parse(value).ok()?;
        let path = url.path().strip_prefix(ASSET_PREFIX)?;
        let provider_asset =
            url.scheme() == "https" && url.host_str() == Some(ASSET_HOST) && url.port().is_none();
        let configured_asset =
            self.search_origin == self.album_origin && url.origin() == self.album_origin.origin();
        (url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (provider_asset || configured_asset)
            && !path.is_empty()
            && path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte)))
        .then_some(url)
    }

    async fn album(&self, http: &Http, id: &str) -> Result<Option<AlbumHeader>> {
        let number = album_id(id).context("invalid Migu album ID")?;
        let key = cache::key(&("migu.album", self.origin(), number));
        cache::metadata(
            Provider::Migu,
            &key,
            self.fetch_album(http, id, number),
            |album| {
                album.release.as_ref().is_some_and(|release| {
                    release.source == Catalog::Migu
                        && release.id == id
                        && metadata_text(&release.title).is_some()
                }) && album.total.is_some_and(|count| {
                    (1..=(ALBUM_PAGE_SIZE * MAX_ALBUM_PAGES) as u64).contains(&count)
                }) && album
                    .cover
                    .as_deref()
                    .is_none_or(|value| self.asset_url(value).is_some())
            },
        )
        .await
    }

    async fn fetch_album(&self, http: &Http, id: &str, number: u64) -> Result<Option<AlbumHeader>> {
        let mut url = self.album_origin.join(ALBUM_PATH)?;
        url.query_pairs_mut()
            .append_pair("needSimple", "00")
            .append_pair("resourceType", "2003")
            .append_pair("resourceId", id);
        let Some(response): Option<AlbumResponse> = request(http, url, MAX_ALBUM_BYTES).await?
        else {
            return Ok(None);
        };
        let mut resources = response.resource.into_iter();
        let Some(album) = resources.next() else {
            return Ok(None);
        };
        ensure!(
            resources.next().is_none()
                && album.album_id.as_ref().and_then(Number::album_id) == Some(number)
                && album.resource_type == "2003",
            "Migu returned a different album"
        );
        let release = metadata_text(&album.title).map(|title| {
            summary(
                id,
                title,
                &album.singer,
                metadata_text(&album.publish_date).unwrap_or(&album.publish_time),
            )
        });
        Ok(Some(AlbumHeader {
            release,
            total: album.total_count.as_ref().and_then(Number::value),
            cover: self.cover_location(&album),
        }))
    }

    async fn release(
        &self,
        http: &Http,
        id: &str,
    ) -> Result<Option<(ReleaseSummary, Vec<ReleaseTrack>)>> {
        let release = self.fetch_release(http, id);
        if crate::application::telemetry::tracked() {
            return release.await;
        }
        tokio::time::timeout(ALBUM_TIMEOUT, release)
            .await
            .context("Migu album lookup timed out")?
    }

    async fn fetch_release(
        &self,
        http: &Http,
        id: &str,
    ) -> Result<Option<(ReleaseSummary, Vec<ReleaseTrack>)>> {
        let Some(AlbumHeader { release, total, .. }) = self.album(http, id).await? else {
            return Ok(None);
        };
        let total = total.context("Migu omitted the album track count")?;
        ensure!(
            total <= (ALBUM_PAGE_SIZE * MAX_ALBUM_PAGES) as u64,
            "Migu album exceeds the track limit"
        );
        let total = total as usize;
        let release = release.context("Migu omitted the album title")?;
        let key = cache::key(&("migu.tracks", self.origin(), &release, total));
        let tracks = cache::metadata(
            Provider::Migu,
            &key,
            self.fetch_tracks(http, &release, total),
            |tracks| {
                !tracks.is_empty()
                    && tracks.len() == total
                    && distinct_tracks(tracks)
                    && tracks.iter().all(|track| {
                        valid_copyright_id(&track.copyright_id)
                            && track.tags.album.as_ref() == Some(&release.title)
                            && track
                                .tags
                                .title
                                .as_deref()
                                .and_then(metadata_text)
                                .is_some()
                            && track.tags.lyrics.is_none()
                            && track
                                .lyric_url
                                .as_deref()
                                .is_none_or(|value| self.asset_url(value).is_some())
                    })
            },
        )
        .await?;
        Ok(tracks.map(|tracks| (release, tracks)))
    }

    async fn fetch_tracks(
        &self,
        http: &Http,
        release: &ReleaseSummary,
        total: usize,
    ) -> Result<Option<Vec<ReleaseTrack>>> {
        let mut tracks = Vec::with_capacity(total);
        for page in 1..=total.div_ceil(ALBUM_PAGE_SIZE) {
            let mut url = self.album_origin.join(TRACKS_PATH)?;
            url.query_pairs_mut()
                .append_pair("albumId", &release.id)
                .append_pair("pageNo", &page.to_string())
                .append_pair("pageSize", &ALBUM_PAGE_SIZE.to_string());
            let response: AlbumTracksResponse = request(http, url, MAX_ALBUM_BYTES)
                .await?
                .context("Migu album disappeared while reading tracks")?;
            ensure!(
                response.data.total_count.value() == Some(total as u64)
                    && response.data.song_list.len() == (total - tracks.len()).min(ALBUM_PAGE_SIZE),
                "Migu returned an incomplete album page"
            );
            for song in response.data.song_list {
                let mut track = song.release_track(release)?;
                track.lyric_url = track
                    .lyric_url
                    .as_deref()
                    .and_then(|value| self.asset_url(value))
                    .map(String::from);
                tracks.push(track);
            }
        }
        ensure!(
            distinct_tracks(&tracks),
            "Migu returned duplicate copyright IDs or album positions"
        );
        Ok(Some(tracks))
    }
}

async fn request<T: DeserializeOwned>(http: &Http, url: Url, limit: usize) -> Result<Option<T>> {
    let Some(body) = http
        .get(url, limit, Service::Migu)
        .await
        .context("Migu request failed")?
    else {
        return Ok(None);
    };
    let status: ApiStatus = serde_json::from_slice(&body).context("invalid Migu status")?;
    ensure!(
        status.code == "000000",
        "Migu rejected the metadata request"
    );
    serde_json::from_slice(&body)
        .context("invalid Migu response")
        .map(Some)
}

fn album_id(id: &str) -> Option<u64> {
    if id.starts_with('0') {
        return None;
    }
    decimal(id).filter(|number| *number > 1)
}

fn decimal(value: &str) -> Option<u64> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn valid_copyright_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn summary(id: &str, title: &str, artist: &str, date: &str) -> ReleaseSummary {
    ReleaseSummary {
        source: Catalog::Migu,
        id: id.to_owned(),
        title: title.to_owned(),
        artist: metadata_text(artist).map(str::to_owned),
        date: date
            .parse::<jiff::civil::Date>()
            .ok()
            .map(|date| date.to_string()),
        country: None,
        catalog_number: None,
        format: None,
    }
}

#[derive(Deserialize)]
struct ApiStatus {
    code: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Integer(u64),
    Text(String),
}

impl Number {
    fn value(&self) -> Option<u64> {
        match self {
            Self::Integer(number) => Some(*number),
            Self::Text(text) => decimal(text),
        }
    }

    fn position(&self) -> Option<u32> {
        u32::try_from(self.value()?)
            .ok()
            .filter(|&number| number > 0)
    }

    fn disc(&self) -> Option<u32> {
        if let Self::Text(text) = self
            && let Some((label, number)) = text.trim().split_once(' ')
            && label.eq_ignore_ascii_case("disc")
        {
            return u32::try_from(decimal(number.trim())?)
                .ok()
                .filter(|&number| number > 0);
        }
        self.position()
    }

    fn album_id(&self) -> Option<u64> {
        match self {
            Self::Integer(number) => (*number > 1).then_some(*number),
            Self::Text(text) => album_id(text),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchResponse {
    album_result_data: Option<SearchResult>,
    song_result_data: Option<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(rename = "totalCount")]
    total: Option<Number>,
    #[serde(rename = "result")]
    rows: Option<Vec<Value>>,
}

struct SearchPage {
    total: Option<u64>,
    rows: Vec<Value>,
}

impl SearchPage {
    fn is_complete(&self, kind: SearchKind) -> bool {
        let count = self.rows.len();
        // Song search can fill an entire page with recommendations for an empty query.
        self.total == Some(count as u64)
            && count <= SEARCH_PAGE_SIZE
            && (kind == SearchKind::Album || count < SEARCH_PAGE_SIZE)
    }

    fn summaries(self, kind: SearchKind, complete: bool) -> Option<Vec<ReleaseSummary>> {
        let mut releases = Vec::new();
        let mut release_index: HashMap<String, usize> = HashMap::new();
        let mut tracks = HashSet::new();
        for row in self.rows.into_iter().take(SEARCH_PAGE_SIZE) {
            let albums = match kind {
                SearchKind::Album => serde_json::from_value::<AlbumHit>(row)
                    .ok()
                    .and_then(|album| album.release().map(|release| vec![release])),
                SearchKind::Track => {
                    serde_json::from_value::<TrackHit>(row)
                        .ok()
                        .and_then(|track| {
                            if complete && !tracks.insert(track.copyright_id.clone()) {
                                return None;
                            }
                            track.releases(complete)
                        })
                }
            };
            let Some(albums) = albums else {
                if complete {
                    return None;
                }
                continue;
            };
            for album in albums {
                if let Some(&index) = release_index.get(&album.id) {
                    if complete && (kind == SearchKind::Album || releases[index] != album) {
                        return None;
                    }
                } else if releases.len() == SEARCH_PAGE_SIZE {
                    return (!complete).then_some(releases);
                } else {
                    release_index.insert(album.id.clone(), releases.len());
                    releases.push(album);
                }
            }
        }
        Some(releases)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumHit {
    id: Number,
    resource_type: String,
    name: String,
    #[serde(default)]
    singer: String,
    #[serde(default)]
    publish_date: String,
}

impl AlbumHit {
    fn release(&self) -> Option<ReleaseSummary> {
        if self.resource_type != "2003" {
            return None;
        }
        let id = self.id.album_id()?.to_string();
        let title = metadata_text(&self.name)?;
        Some(summary(&id, title, &self.singer, &self.publish_date))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrackHit {
    copyright_id: String,
    name: String,
    singers: Vec<Artist>,
    albums: Vec<Value>,
}

impl TrackHit {
    fn releases(self, complete: bool) -> Option<Vec<ReleaseSummary>> {
        if !valid_copyright_id(&self.copyright_id)
            || metadata_text(&self.name).is_none()
            || (complete && self.singers.is_empty())
            || (complete
                && self
                    .singers
                    .iter()
                    .any(|artist| metadata_text(&artist.name).is_none()))
            || self.albums.is_empty()
        {
            return None;
        }
        let count = self.albums.len();
        let albums: Vec<_> = self
            .albums
            .into_iter()
            .filter_map(|album| {
                let album = serde_json::from_value::<TrackAlbum>(album).ok()?;
                let id = album.id.album_id()?.to_string();
                Some(summary(&id, metadata_text(&album.name)?, "", ""))
            })
            .collect();
        (!complete || albums.len() == count).then_some(albums)
    }
}

#[derive(Deserialize)]
struct TrackAlbum {
    id: Number,
    name: String,
}

#[derive(Deserialize)]
struct AlbumResponse {
    resource: Vec<Album>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Album {
    resource_type: String,
    album_id: Option<Number>,
    total_count: Option<Number>,
    title: String,
    #[serde(default)]
    singer: String,
    #[serde(default)]
    publish_date: String,
    #[serde(default)]
    publish_time: String,
    #[serde(default)]
    img_items: Vec<Image>,
}

#[derive(Deserialize)]
struct Image {
    img: String,
}

#[derive(Deserialize)]
struct AlbumTracksResponse {
    data: AlbumTracks,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumTracks {
    total_count: Number,
    song_list: Vec<AlbumSong>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumSong {
    album_id: Number,
    copyright_id: String,
    song_name: String,
    #[serde(default, alias = "singerName")]
    singer: String,
    #[serde(default)]
    artists: Vec<Artist>,
    track_number: Option<Number>,
    disc: Option<Number>,
    lrc_url: Option<String>,
}

#[derive(Deserialize)]
struct Artist {
    name: String,
}

#[derive(Serialize, Deserialize)]
struct AlbumHeader {
    release: Option<ReleaseSummary>,
    total: Option<u64>,
    cover: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct ReleaseTrack {
    copyright_id: String,
    tags: EditableTags,
    lyric_url: Option<String>,
}

fn distinct_tracks(tracks: &[ReleaseTrack]) -> bool {
    let mut positions = HashSet::new();
    let mut ids = HashSet::new();
    tracks.iter().all(|track| {
        ids.insert(track.copyright_id.as_str())
            && track
                .tags
                .track
                .is_none_or(|position| positions.insert((track.tags.disc, position)))
    })
}

impl AlbumSong {
    fn release_track(self, release: &ReleaseSummary) -> Result<ReleaseTrack> {
        ensure!(
            self.album_id.album_id() == album_id(&release.id)
                && valid_copyright_id(&self.copyright_id),
            "Migu returned a track without a matching album or track ID"
        );
        let title = metadata_text(&self.song_name).context("Migu omitted a track title")?;
        ensure!(
            self.artists
                .iter()
                .all(|artist| metadata_text(&artist.name).is_some()),
            "Migu returned an invalid track artist"
        );
        let artist = edition_values(self.artists.iter().map(|artist| artist.name.as_str()))
            .or_else(|| metadata_text(&self.singer).map(str::to_owned))
            .context("Migu omitted a track artist")?;
        Ok(ReleaseTrack {
            copyright_id: self.copyright_id,
            tags: EditableTags {
                title: Some(title.to_owned()),
                artist: Some(artist),
                album: Some(release.title.clone()),
                album_artist: release.artist.clone(),
                date: release.date.clone(),
                track: self.track_number.as_ref().and_then(Number::position),
                disc: self.disc.as_ref().and_then(Number::disc),
                ..Default::default()
            },
            lyric_url: self.lrc_url,
        })
    }
}

#[cfg(test)]
mod tests;
