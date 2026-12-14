use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use jiff::civil::Date;
use reqwest::Url;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use url::Host;

use crate::domain::{
    refinement::{
        Catalog, CatalogAccessError, EditableTags, ReleaseDetail, ReleaseSummary, SearchKind,
    },
    stats::Provider,
    tagging::MatchMode,
};

use super::{
    LYRICS_BYTES, cache,
    catalog::{SEARCH_LIMIT, metadata_text},
    http::{Http, Service, endpoint},
};

pub const DEFAULT_KUGOU: &str = "https://songsearch.kugou.com";
const ALBUM_ORIGIN: &str = "http://mobilecdn.kugou.com";
const LYRICS_ORIGIN: &str = "https://m.kugou.com";
const COVER_ORIGIN: &str = "https://imge.kugou.com";
const TRACK_SEARCH_PATH: &str = "/song_search_v2";
const ALBUM_SEARCH_PATH: &str = "/api/v3/search/album";
const ALBUM_INFO_PATH: &str = "/api/v3/album/info";
const ALBUM_TRACKS_PATH: &str = "/api/v3/album/song";
const LYRICS_PATH: &str = "/app/i/krc.php";
const SEARCH_BYTES: usize = 512 * 1024;
const ALBUM_BYTES: usize = 4 * 1024 * 1024;
const ALBUM_PAGE_SIZE: usize = 100;
const MAX_ALBUM_PAGES: usize = 4;

#[derive(Clone)]
pub(super) struct Kugou {
    base: Url,
    album_origin: Url,
    lyrics_origin: Url,
    cover_origin: Url,
}

impl Kugou {
    pub(super) fn new(base: &str) -> Result<Self> {
        let base = endpoint(base).map_err(|_| anyhow!("invalid Kugou origin"))?;
        let loopback = match base.host() {
            Some(Host::Ipv4(addr)) => addr.is_loopback(),
            Some(Host::Ipv6(addr)) => addr.is_loopback(),
            _ => false,
        };
        ensure!(base.scheme() == "https" || loopback, "Kugou requires HTTPS");
        let (album_origin, lyrics_origin, cover_origin) = if base == endpoint(DEFAULT_KUGOU)? {
            (
                endpoint(ALBUM_ORIGIN)?,
                endpoint(LYRICS_ORIGIN)?,
                endpoint(COVER_ORIGIN)?,
            )
        } else {
            (base.clone(), base.clone(), base.clone())
        };
        Ok(Self {
            base,
            album_origin,
            lyrics_origin,
            cover_origin,
        })
    }

    pub(super) async fn search(
        &self,
        http: &Http,
        kind: SearchKind,
        q: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let rows = self
            .search_page(http, kind, q)
            .await?
            .rows(kind)
            .context("Kugou omitted search results")?;
        let mut seen = HashSet::new();
        Ok(rows
            .into_iter()
            .take(SEARCH_LIMIT)
            .filter_map(|row| release_from_result(row, kind).ok().flatten())
            .filter(|release| seen.insert(release.id.clone()))
            .collect())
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
        Ok(self
            .search_page(http, kind, q)
            .await?
            .complete_releases(kind))
    }

    async fn search_page(&self, http: &Http, kind: SearchKind, q: &str) -> Result<SearchPage> {
        let mut url = match kind {
            SearchKind::Album => self.album_origin.join(ALBUM_SEARCH_PATH)?,
            SearchKind::Track => self.base.join(TRACK_SEARCH_PATH)?,
        };
        url.query_pairs_mut()
            .append_pair("keyword", q)
            .append_pair("page", "1")
            .append_pair("pagesize", &SEARCH_LIMIT.to_string());
        if kind == SearchKind::Track {
            url.query_pairs_mut().append_pair("platform", "WebFilter");
        }
        request(http, url, SEARCH_BYTES)
            .await?
            .context("Kugou omitted search data")
    }

    pub(super) fn origin(&self) -> &str {
        self.base.as_str()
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
        Ok(self.album(http, id).await?.map(|(release, rows)| {
            let (tracks, ids) = rows
                .into_iter()
                .map(|track| {
                    let id = track
                        .audio_id
                        .map(|id| id.to_string())
                        .unwrap_or(track.hash);
                    (track.tags, Some(id))
                })
                .unzip();
            (ReleaseDetail { release, tracks }, ids)
        }))
    }

    pub(super) async fn album_cover(&self, http: &Http, id: &str) -> Result<Option<Url>> {
        let Some(album) = self.metadata(http, id).await? else {
            return Ok(None);
        };
        let Some(path) = album.cover else {
            return Ok(None);
        };
        let mut url = self.cover_origin.clone();
        url.set_path(&path);
        Ok(Some(url))
    }

    pub(super) async fn track_lyrics(
        &self,
        http: &Http,
        id: &str,
        selected: &EditableTags,
        expected_song: Option<&str>,
    ) -> Result<Option<String>> {
        let hash = if let Some(hash) = expected_song.filter(|song| valid_hash(song)) {
            album_id(id).context("invalid Kugou album ID")?;
            hash.to_ascii_uppercase()
        } else {
            let Some((_, tracks)) = self.album(http, id).await? else {
                return Ok(None);
            };
            let mut matches = tracks.into_iter().filter(|track| &track.tags == selected);
            let Some(track) = matches.next() else {
                return Ok(None);
            };
            if matches.next().is_some()
                || expected_song.is_some_and(|expected| {
                    track.audio_id.is_none_or(|id| id.to_string() != expected)
                })
            {
                return Ok(None);
            }
            track.hash
        };
        let mut url = self.lyrics_origin.join(LYRICS_PATH)?;
        url.query_pairs_mut()
            .append_pair("cmd", "100")
            .append_pair("timelength", "999999")
            .append_pair("hash", &hash);
        let Some(body) = http.get(url, LYRICS_BYTES, Service::Kugou).await? else {
            return Ok(None);
        };
        native_lrc(&body, &hash, selected)
    }

    async fn metadata(&self, http: &Http, id: &str) -> Result<Option<AlbumHeader>> {
        let expected = album_id(id).context("invalid Kugou album ID")?;
        let key = cache::key(&("kugou.album", self.origin(), expected));
        cache::metadata(
            Provider::Kugou,
            &key,
            self.fetch_metadata(http, id, expected),
            |header| {
                header.release.as_ref().is_some_and(|release| {
                    release.source == Catalog::Kugou
                        && release.id == expected.to_string()
                        && metadata_text(&release.title).is_some()
                }) && header.cover.as_ref().is_none_or(|path| {
                    cover_path(&format!("{COVER_ORIGIN}{path}")).as_ref() == Some(path)
                })
            },
        )
        .await
    }

    async fn fetch_metadata(
        &self,
        http: &Http,
        id: &str,
        expected: u64,
    ) -> Result<Option<AlbumHeader>> {
        let mut url = self.album_origin.join(ALBUM_INFO_PATH)?;
        url.query_pairs_mut().append_pair("albumid", id);
        let Some(album): Option<AlbumMetadata> = request(http, url, ALBUM_BYTES).await? else {
            return Ok(None);
        };
        ensure!(
            album.albumid.positive() == Some(expected),
            "Kugou returned an unexpected album ID"
        );
        Ok(Some(AlbumHeader {
            release: album.summary(),
            cover: album.imgurl.as_deref().and_then(cover_path),
        }))
    }

    async fn album(
        &self,
        http: &Http,
        id: &str,
    ) -> Result<Option<(ReleaseSummary, Vec<AlbumTrack>)>> {
        let album = self.fetch_album(http, id);
        if crate::application::telemetry::tracked() {
            return album.await;
        }
        tokio::time::timeout(Duration::from_secs(12), album)
            .await
            .context("Kugou album lookup timed out")?
    }

    async fn fetch_album(
        &self,
        http: &Http,
        id: &str,
    ) -> Result<Option<(ReleaseSummary, Vec<AlbumTrack>)>> {
        let Some(album) = self.metadata(http, id).await? else {
            return Ok(None);
        };
        let release = album.release.context("invalid Kugou album metadata")?;
        let key = cache::key(&("kugou.tracks", self.origin(), &release));
        let tracks = cache::metadata(
            Provider::Kugou,
            &key,
            self.fetch_tracks(http, &release),
            |tracks| {
                !tracks.is_empty()
                    && tracks.len() <= ALBUM_PAGE_SIZE * MAX_ALBUM_PAGES
                    && distinct_tracks(tracks)
                    && tracks.iter().all(|track| {
                        valid_hash(&track.hash)
                            && track.audio_id != Some(0)
                            && track.tags.album.as_ref() == Some(&release.title)
                            && track
                                .tags
                                .title
                                .as_deref()
                                .and_then(metadata_text)
                                .is_some()
                            && track.tags.lyrics.is_none()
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
    ) -> Result<Option<Vec<AlbumTrack>>> {
        let id = &release.id;
        let album_id = album_id(id).context("invalid Kugou album ID")?;
        let mut tracks = Vec::new();
        let mut known_total = None;
        for page in 1..=MAX_ALBUM_PAGES {
            let mut url = self.album_origin.join(ALBUM_TRACKS_PATH)?;
            url.query_pairs_mut()
                .append_pair("albumid", id)
                .append_pair("page", &page.to_string())
                .append_pair("pagesize", &ALBUM_PAGE_SIZE.to_string());
            let result: AlbumPage = request(http, url, ALBUM_BYTES)
                .await?
                .context("Kugou omitted the album track list")?;
            let total = result.total;
            ensure!(
                total <= ALBUM_PAGE_SIZE * MAX_ALBUM_PAGES
                    && known_total.is_none_or(|previous| previous == total)
                    && result.info.len() == total.saturating_sub(tracks.len()).min(ALBUM_PAGE_SIZE),
                "Kugou returned an incomplete or inconsistent album page"
            );
            known_total = Some(total);
            for row in result.info {
                let position = tracks.len() as u32 + 1;
                tracks.push(row.into_track(album_id, release, position)?);
            }
            if tracks.len() == total {
                ensure!(
                    distinct_tracks(&tracks),
                    "Kugou repeated an album track identity"
                );
                if tracks.iter().any(|track| track.tags.track.is_none()) {
                    for track in &mut tracks {
                        track.tags.track = None;
                    }
                }
                return Ok(Some(tracks));
            }
        }
        bail!("Kugou album exceeds the request limit")
    }
}

async fn request<T: DeserializeOwned>(http: &Http, url: Url, limit: usize) -> Result<Option<T>> {
    let Some(body) = http
        .get(url, limit, Service::Kugou)
        .await
        .context("Kugou request failed")?
    else {
        return Ok(None);
    };
    let response: Envelope = serde_json::from_slice(&body).context("invalid Kugou response")?;
    match (response.status, response.code) {
        (1, 0) => response
            .data
            .map(serde_json::from_value)
            .transpose()
            .context("invalid Kugou data"),
        (_, 429) => Err(CatalogAccessError::RateLimited.into()),
        (_, 403) => Err(CatalogAccessError::VerificationRequired.into()),
        (status, code) => bail!("Kugou returned status {status}/{code}"),
    }
}

#[derive(Deserialize)]
struct Envelope {
    status: i32,
    #[serde(rename = "errcode", alias = "error_code")]
    code: i32,
    data: Option<Value>,
}

#[derive(Deserialize)]
struct SearchPage {
    page: Option<usize>,
    pagesize: Option<usize>,
    total: Option<usize>,
    correctiontype: Option<u32>,
    correctionforce: Option<u32>,
    lists: Option<Vec<Value>>,
    info: Option<Vec<Value>>,
}

impl SearchPage {
    fn rows(self, kind: SearchKind) -> Option<Vec<Value>> {
        match kind {
            SearchKind::Album => self.info,
            SearchKind::Track => self.lists,
        }
    }

    fn complete_releases(self, kind: SearchKind) -> Option<Vec<ReleaseSummary>> {
        let total = self.total?;
        if total > SEARCH_LIMIT
            || self.correctiontype != Some(0)
            || self.correctionforce != Some(0)
            || (kind == SearchKind::Track
                && (self.page != Some(1) || self.pagesize != Some(SEARCH_LIMIT)))
        {
            return None;
        }
        let rows = self.rows(kind)?;
        if rows.len() != total {
            return None;
        }
        let mut seen = HashMap::new();
        let mut releases = Vec::new();
        for row in rows {
            let release = release_from_result(row, kind).ok()??;
            match seen.get(&release.id) {
                Some(previous) if previous != &release => return None,
                Some(_) => {}
                None => {
                    seen.insert(release.id.clone(), release.clone());
                    releases.push(release);
                }
            }
        }
        Some(releases)
    }
}

fn release_from_result(row: Value, kind: SearchKind) -> Result<Option<ReleaseSummary>> {
    match kind {
        SearchKind::Album => Ok(serde_json::from_value::<AlbumMetadata>(row)?.summary()),
        SearchKind::Track => {
            let row: TrackHit = serde_json::from_value(row)?;
            ensure!(
                valid_hash(&row.file_hash)
                    && clean(&row.song_name).is_some()
                    && credit(&row.singer_name).is_some(),
                "invalid Kugou song search row"
            );
            Ok(row
                .album_id
                .and_then(|id| id.positive())
                .zip(row.album_name.as_deref().and_then(clean))
                .map(|(id, title)| release_summary(id, title, None, None)))
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TrackHit {
    file_hash: String,
    song_name: String,
    singer_name: String,
    #[serde(rename = "AlbumID")]
    album_id: Option<ProviderId>,
    album_name: Option<String>,
}

#[derive(Deserialize)]
struct AlbumMetadata {
    albumid: ProviderId,
    albumname: String,
    singername: Option<String>,
    publishtime: Option<String>,
    imgurl: Option<String>,
}

impl AlbumMetadata {
    fn summary(&self) -> Option<ReleaseSummary> {
        Some(release_summary(
            self.albumid.positive()?,
            clean(&self.albumname)?,
            self.singername.as_deref().and_then(credit),
            self.publishtime.as_deref().and_then(date),
        ))
    }
}

fn release_summary(
    id: u64,
    title: String,
    artist: Option<String>,
    date: Option<String>,
) -> ReleaseSummary {
    ReleaseSummary {
        source: Catalog::Kugou,
        id: id.to_string(),
        title,
        artist,
        date,
        country: None,
        catalog_number: None,
        format: None,
    }
}

#[derive(Deserialize)]
struct AlbumPage {
    total: usize,
    info: Vec<AlbumSong>,
}

#[derive(Deserialize)]
struct AlbumSong {
    hash: String,
    album_id: ProviderId,
    album_audio_id: Option<u64>,
    filename: String,
    songname: Option<String>,
    singername: Option<String>,
    trans_param: Option<TrackOrder>,
}

#[derive(Deserialize)]
struct TrackOrder {
    sort: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct AlbumHeader {
    release: Option<ReleaseSummary>,
    cover: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct AlbumTrack {
    audio_id: Option<u64>,
    hash: String,
    tags: EditableTags,
}

fn distinct_tracks(tracks: &[AlbumTrack]) -> bool {
    let mut ids = HashSet::new();
    let mut hashes = HashSet::new();
    tracks.iter().all(|track| {
        track.audio_id.is_none_or(|id| ids.insert(id))
            && hashes.insert(track.hash.to_ascii_uppercase())
    })
}

impl AlbumSong {
    fn into_track(self, album: u64, release: &ReleaseSummary, position: u32) -> Result<AlbumTrack> {
        ensure!(
            self.album_id.positive() == Some(album) && valid_hash(&self.hash),
            "invalid Kugou album track identity"
        );
        let (from_artist, from_title) = self.filename.split_once(" - ").unzip();
        let title = self
            .songname
            .as_deref()
            .and_then(clean)
            .or_else(|| from_title.and_then(clean))
            .context("Kugou omitted the track title")?;
        let artist = self
            .singername
            .as_deref()
            .and_then(credit)
            .or_else(|| from_artist.and_then(credit))
            .context("Kugou omitted the track artist")?;
        let track = self
            .trans_param
            .and_then(|value| value.sort)
            .filter(|&sort| sort == position);
        Ok(AlbumTrack {
            audio_id: self.album_audio_id.filter(|id| *id > 0),
            hash: self.hash.to_ascii_uppercase(),
            tags: EditableTags {
                title: Some(title),
                artist: Some(artist),
                album: Some(release.title.clone()),
                album_artist: release.artist.clone(),
                date: release.date.clone(),
                track,
                ..Default::default()
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ProviderId {
    Number(u64),
    Text(String),
}

impl ProviderId {
    fn positive(&self) -> Option<u64> {
        match self {
            Self::Number(id) => Some(*id).filter(|&id| id > 0),
            Self::Text(id) => album_id(id),
        }
    }
}

fn clean(raw: &str) -> Option<String> {
    let value = raw.replace("<em>", "").replace("</em>", "");
    metadata_text(&value)
        .filter(|value| !value.chars().any(char::is_control))
        .map(str::to_owned)
}

fn credit(raw: &str) -> Option<String> {
    clean(&raw.replace('、', ", "))
}

fn date(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let value = raw.split_once(' ').map_or(raw, |(date, _)| date);
    let valid = match value.len() {
        4 => value.bytes().all(|byte| byte.is_ascii_digit()) && value != "0000",
        7 => format!("{value}-01").parse::<Date>().is_ok(),
        10 => value.parse::<Date>().is_ok(),
        _ => false,
    };
    valid.then(|| value.to_owned())
}

fn album_id(raw: &str) -> Option<u64> {
    if !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok().filter(|&id| id > 0)
}

fn valid_hash(id: &str) -> bool {
    id.len() == 32
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && id.bytes().any(|byte| byte != b'0')
}

fn cover_path(raw: &str) -> Option<String> {
    let url = Url::parse(&raw.replace("{size}", "150")).ok()?;
    let path = url.path();
    (matches!(url.scheme(), "http" | "https")
        && url.host_str() == Some("imge.kugou.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && path.starts_with("/stdmusic/")
        && path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/_.-".contains(&byte)))
    .then(|| path.to_owned())
}

fn native_lrc(body: &[u8], expected_hash: &str, selected: &EditableTags) -> Result<Option<String>> {
    let text = std::str::from_utf8(body).context("invalid Kugou lyric encoding")?;
    let text = text.trim_start_matches('\u{feff}').trim();
    ensure!(!text.contains('\0'), "invalid Kugou lyric text");
    let mut hashes = text.lines().filter_map(|line| tag(line, "[hash:"));
    if !hashes
        .next()
        .is_some_and(|hash| hash.eq_ignore_ascii_case(expected_hash))
        || hashes.next().is_some()
        || text
            .lines()
            .filter_map(|line| tag(line, "[ti:"))
            .any(|actual| {
                selected
                    .title
                    .as_deref()
                    .is_some_and(|title| !MatchMode::Strict.same_text(title, actual))
            })
        || !text.lines().any(timed_line)
    {
        return Ok(None);
    }
    Ok(Some(text.replace("\r\n", "\n")))
}

fn tag<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.trim().strip_prefix(prefix)?.strip_suffix(']')
}

fn timed_line(line: &str) -> bool {
    let Some((timestamp, lyric)) = line
        .trim()
        .strip_prefix('[')
        .and_then(|line| line.split_once(']'))
    else {
        return false;
    };
    let Some((minutes, seconds)) = timestamp.split_once(':') else {
        return false;
    };
    !minutes.is_empty()
        && minutes.bytes().all(|byte| byte.is_ascii_digit())
        && seconds
            .split_once('.')
            .map_or(seconds, |(whole, _)| whole)
            .len()
            == 2
        && seconds
            .parse::<f32>()
            .is_ok_and(|seconds| (0.0..60.0).contains(&seconds))
        && !lyric.trim().is_empty()
}

#[cfg(test)]
mod tests;
