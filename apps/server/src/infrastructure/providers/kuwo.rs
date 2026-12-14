use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use url::Host;

use crate::domain::{
    refinement::{
        Catalog, CatalogAccessError, EditableTags, ReleaseDetail, ReleaseSummary, SearchKind,
    },
    stats::Provider,
};

use super::{
    cache,
    catalog::{SEARCH_LIMIT, metadata_text},
    http::{Http, Service, endpoint},
};

pub const DEFAULT_KUWO: &str = "https://www.kuwo.cn";
const TRACK_SEARCH: &str = "/api/www/search/searchMusicBykeyWord";
const ALBUM_SEARCH: &str = "/api/www/search/searchAlbumBykeyWord";
const ALBUM_DETAIL: &str = "/api/www/album/albumInfo";
const SONG_LYRICS: &str = "/newh5/singles/songinfoandlrc";
const SEARCH_BYTES: usize = 512 * 1024;
const ALBUM_BYTES: usize = 4 * 1024 * 1024;
const LYRIC_BYTES: usize = 256 * 1024;
const ALBUM_PAGE_SIZE: usize = 100;
const ALBUM_PAGE_LIMIT: usize = 4;

#[derive(Clone)]
pub(super) struct Kuwo {
    base: Url,
}

impl Kuwo {
    pub fn new(base: &str) -> Result<Self> {
        let base = endpoint(base).context("invalid Kuwo origin")?;
        let loopback = match base.host() {
            Some(Host::Ipv4(addr)) => addr.is_loopback(),
            Some(Host::Ipv6(addr)) => addr.is_loopback(),
            _ => false,
        };
        ensure!(base.scheme() == "https" || loopback, "Kuwo requires HTTPS");
        Ok(Self { base })
    }

    pub async fn search(
        &self,
        http: &Http,
        kind: SearchKind,
        q: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let page = self.search_page(http, kind, q).await?;
        page.summaries(kind, false)
            .context("Kuwo omitted search results")
    }

    pub async fn complete_album_search(
        &self,
        http: &Http,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        self.complete_search(http, SearchKind::Album, q).await
    }

    pub async fn complete_track_search(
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
        Ok(page.summaries(kind, true))
    }

    async fn search_page(&self, http: &Http, kind: SearchKind, q: &str) -> Result<SearchPage> {
        let mut url = self.url(match kind {
            SearchKind::Album => ALBUM_SEARCH,
            SearchKind::Track => TRACK_SEARCH,
        });
        url.query_pairs_mut()
            .append_pair("key", q)
            .append_pair("pn", "1")
            .append_pair("rn", &SEARCH_LIMIT.to_string())
            .append_pair("httpsStatus", "1");
        request(http, url, SEARCH_BYTES)
            .await?
            .context("Kuwo search was not found")
    }

    pub(super) fn origin(&self) -> &str {
        self.base.as_str()
    }

    #[cfg(test)]
    pub async fn detail(&self, http: &Http, id: &str) -> Result<Option<ReleaseDetail>> {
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
        Ok(self.album(http, id).await?.map(|album| {
            let (tracks, ids) = album
                .tracks
                .into_iter()
                .map(|(rid, tags)| (tags, Some(rid.to_string())))
                .unzip();
            (
                ReleaseDetail {
                    release: album.release,
                    tracks,
                },
                ids,
            )
        }))
    }

    pub async fn track_lyrics(
        &self,
        http: &Http,
        id: &str,
        selected: &EditableTags,
        expected_song: Option<&str>,
    ) -> Result<Option<String>> {
        let rid = if let Some(expected) = expected_song {
            decimal(id)
                .filter(|id| *id != 0)
                .context("invalid Kuwo album ID")?;
            decimal(expected)
                .filter(|id| *id != 0)
                .context("invalid Kuwo track RID")?
        } else {
            let Some(album) = self.album(http, id).await? else {
                return Ok(None);
            };
            let mut matches = album.tracks.iter().filter(|(_, tags)| tags == selected);
            let Some((rid, _)) = matches.next() else {
                return Ok(None);
            };
            if matches.next().is_some() {
                return Ok(None);
            }
            *rid
        };
        let mut url = self.url(SONG_LYRICS);
        let music_id = rid.to_string();
        url.query_pairs_mut()
            .append_pair("musicId", &music_id)
            .append_pair("mid", &music_id)
            .append_pair("type", "music")
            .append_pair("httpsStatus", "1")
            .append_pair("plat", "web_www");
        request::<Lyrics>(http, url, LYRIC_BYTES)
            .await?
            .map(|lyrics| lyrics.lrc(rid))
            .transpose()
            .map(Option::flatten)
    }

    pub async fn album_cover(&self, http: &Http, id: &str) -> Result<Option<Url>> {
        Ok(self
            .album(http, id)
            .await?
            .and_then(|album| album.cover.as_deref().and_then(cover_url)))
    }

    async fn album(&self, http: &Http, id: &str) -> Result<Option<Album>> {
        let parsed = decimal(id)
            .filter(|n| *n != 0)
            .context("invalid Kuwo album ID")?;
        let key = cache::key(&("kuwo.album", self.origin(), parsed));
        cache::metadata(
            Provider::Kuwo,
            &key,
            async {
                let album = self.fetch_album(http, parsed);
                if crate::application::telemetry::tracked() {
                    return album.await;
                }
                tokio::time::timeout(Duration::from_secs(15), album)
                    .await
                    .context("Kuwo album lookup timed out")?
            },
            |album| {
                let mut seen = HashSet::new();
                album.release.source == Catalog::Kuwo
                    && album.release.id == parsed.to_string()
                    && metadata_text(&album.release.title).is_some()
                    && !album.tracks.is_empty()
                    && album.tracks.len() <= ALBUM_PAGE_SIZE * ALBUM_PAGE_LIMIT
                    && album.tracks.iter().all(|(rid, tags)| {
                        *rid != 0
                            && seen.insert(*rid)
                            && tags.album.as_ref() == Some(&album.release.title)
                            && tags.title.as_deref().and_then(metadata_text).is_some()
                            && tags.lyrics.is_none()
                    })
            },
        )
        .await
    }

    async fn fetch_album(&self, http: &Http, id: u64) -> Result<Option<Album>> {
        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        let mut previous = None;
        for page_number in 1..=ALBUM_PAGE_LIMIT {
            let mut url = self.url(ALBUM_DETAIL);
            url.query_pairs_mut()
                .append_pair("albumId", &id.to_string())
                .append_pair("pn", &page_number.to_string())
                .append_pair("rn", &ALBUM_PAGE_SIZE.to_string())
                .append_pair("httpsStatus", "1");
            let Some(page): Option<AlbumPage> = request(http, url, ALBUM_BYTES).await? else {
                ensure!(
                    page_number == 1,
                    "Kuwo album disappeared while reading its tracks"
                );
                return Ok(None);
            };
            let count = page
                .count()
                .context("Kuwo album omitted a consistent track count")?;
            ensure!(
                count <= ALBUM_PAGE_SIZE * ALBUM_PAGE_LIMIT
                    && page
                        .page
                        .is_none_or(|n| n.get() == Some(page_number as u64))
                    && tracks.len() <= count
                    && page.tracks.len() == (count - tracks.len()).min(ALBUM_PAGE_SIZE),
                "Kuwo returned an incomplete album page"
            );
            let album_id = page.album.id();
            ensure!(
                match album_id {
                    Some(album_id) => album_id == id,
                    None => page.album.ids_missing() && !page.tracks.is_empty(),
                },
                "Kuwo returned an unexpected album ID"
            );
            let release = page
                .album
                .summary(id)
                .context("invalid Kuwo album metadata")?;
            let cover = page.pic.as_deref().and_then(cover_url).map(String::from);
            if let Some((previous_release, previous_count)) = &previous {
                ensure!(
                    previous_release == &release && *previous_count == count,
                    "Kuwo album changed while reading its tracks"
                );
            }
            for track in page.tracks {
                ensure!(
                    track
                        .album_id
                        .as_ref()
                        .is_none_or(|value| value.get() == Some(id))
                        && (album_id.is_some() || track.album_id.is_some()),
                    "Kuwo returned a track from a different album"
                );
                let rid = track.rid().context("invalid Kuwo track RID")?;
                ensure!(seen.insert(rid), "Kuwo repeated a track RID in an album");
                tracks.push((
                    rid,
                    track
                        .tags(&release)
                        .context("invalid Kuwo track metadata")?,
                ));
            }
            if tracks.len() == count {
                return Ok(Some(Album {
                    release,
                    tracks,
                    cover,
                }));
            }
            previous = Some((release, count));
        }
        bail!("Kuwo album exceeds the page limit")
    }

    fn url(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(path);
        url
    }
}

async fn request<T: DeserializeOwned>(http: &Http, url: Url, limit: usize) -> Result<Option<T>> {
    let Some(body) = http
        .get(url, limit, Service::Kuwo)
        .await
        .context("Kuwo request failed")?
    else {
        return Ok(None);
    };
    let envelope: Envelope = serde_json::from_slice(&body).context("invalid Kuwo response")?;
    let status = envelope.code.or(envelope.status);
    ensure!(
        envelope
            .code
            .zip(envelope.status)
            .is_none_or(|(code, status)| code == status),
        "inconsistent Kuwo response status"
    );
    match status {
        Some(401 | 403) => Err(CatalogAccessError::VerificationRequired.into()),
        Some(429) => Err(CatalogAccessError::RateLimited.into()),
        Some(404) => Ok(None),
        Some(301) if envelope.data.is_none() => Ok(None),
        Some(200) if envelope.success != Some(false) => {
            serde_json::from_value(envelope.data.context("Kuwo omitted response data")?)
                .context("invalid Kuwo response data")
                .map(Some)
        }
        None if envelope.success == Some(false)
            && envelope.message.as_deref() == Some("The request is illegal!") =>
        {
            Err(CatalogAccessError::VerificationRequired.into())
        }
        _ => bail!("Kuwo rejected the request"),
    }
}

#[derive(Deserialize)]
struct Envelope {
    code: Option<u16>,
    status: Option<u16>,
    success: Option<bool>,
    message: Option<String>,
    data: Option<Value>,
}

#[derive(Deserialize)]
struct SearchPage {
    total: Option<Number>,
    #[serde(rename = "pn")]
    page: Option<Number>,
    #[serde(rename = "albumList")]
    albums: Option<Vec<Value>>,
    list: Option<Vec<Value>>,
}

impl SearchPage {
    fn summaries(self, kind: SearchKind, complete: bool) -> Option<Vec<ReleaseSummary>> {
        let rows = match kind {
            SearchKind::Album => match (self.albums, self.list) {
                (Some(albums), Some(list)) if complete && albums != list => return None,
                (albums, list) => albums.or(list)?,
            },
            SearchKind::Track => self.list?,
        };
        if complete
            && (rows.len() > SEARCH_LIMIT
                || self.total.and_then(|n| n.get()) != Some(rows.len() as u64)
                || self.page.is_some_and(|n| n.get() != Some(1)))
        {
            return None;
        }
        let mut releases = Vec::<ReleaseSummary>::new();
        let mut by_id = HashMap::<String, usize>::new();
        let mut rids = HashSet::new();
        for row in rows.into_iter().take(SEARCH_LIMIT) {
            let summary = match kind {
                SearchKind::Album => serde_json::from_value::<AlbumMetadata>(row)
                    .ok()
                    .and_then(|album| album.summary(album.id()?)),
                SearchKind::Track => serde_json::from_value::<Track>(row).ok().and_then(|track| {
                    let rid = track.rid()?;
                    if complete {
                        clean_metadata(track.name.as_deref()?)?;
                        clean_metadata(track.artist.as_deref()?)?;
                        if !rids.insert(rid) {
                            return None;
                        }
                    }
                    track.release()
                }),
            };
            let Some(summary) = summary else {
                if complete {
                    return None;
                }
                continue;
            };
            if let Some(&index) = by_id.get(&summary.id) {
                if complete && (kind == SearchKind::Album || releases[index] != summary) {
                    return None;
                }
                continue;
            }
            by_id.insert(summary.id.clone(), releases.len());
            releases.push(summary);
        }
        Some(releases)
    }
}

#[derive(Serialize, Deserialize)]
struct Album {
    release: ReleaseSummary,
    tracks: Vec<(u64, EditableTags)>,
    cover: Option<String>,
}

#[derive(Deserialize)]
struct AlbumPage {
    #[serde(flatten)]
    album: AlbumMetadata,
    #[serde(rename = "songNum", alias = "songnum")]
    song_count: Option<Number>,
    total: Option<Number>,
    #[serde(rename = "pn")]
    page: Option<Number>,
    pic: Option<String>,
    #[serde(rename = "musicList")]
    tracks: Vec<Track>,
}

impl AlbumPage {
    fn count(&self) -> Option<usize> {
        let count = match (&self.song_count, &self.total) {
            (Some(songs), Some(total)) if songs.get()? != total.get()? => return None,
            (Some(songs), _) | (_, Some(songs)) => songs.get()?,
            _ => return None,
        };
        usize::try_from(count).ok()
    }
}

#[derive(Deserialize)]
struct AlbumMetadata {
    #[serde(rename = "albumid", alias = "albumId")]
    album_id: Option<Number>,
    id: Option<Number>,
    album: Option<String>,
    name: Option<String>,
    artist: Option<String>,
    #[serde(rename = "releaseDate")]
    date: Option<String>,
}

impl AlbumMetadata {
    fn id(&self) -> Option<u64> {
        match (&self.album_id, &self.id) {
            (Some(album), Some(id)) if album.get()? != id.get()? => None,
            (Some(id), _) | (_, Some(id)) => id.positive(),
            _ => None,
        }
    }

    fn ids_missing(&self) -> bool {
        self.album_id.is_none() && self.id.is_none()
    }

    fn summary(&self, id: u64) -> Option<ReleaseSummary> {
        let title = self
            .album
            .as_deref()
            .or(self.name.as_deref())
            .and_then(clean_metadata)?;
        let mut release = release_summary(id, title);
        release.artist = self.artist.as_deref().and_then(clean_metadata);
        release.date = self.date.as_deref().and_then(date);
        Some(release)
    }
}

#[derive(Deserialize)]
struct Track {
    rid: Option<Number>,
    #[serde(rename = "albumid", alias = "albumId")]
    album_id: Option<Number>,
    album: Option<String>,
    name: Option<String>,
    artist: Option<String>,
    track: Option<Number>,
    disc: Option<Number>,
}

impl Track {
    fn rid(&self) -> Option<u64> {
        self.rid.as_ref()?.positive()
    }

    fn release(&self) -> Option<ReleaseSummary> {
        let id = self.album_id.as_ref()?.positive()?;
        let title = clean_metadata(self.album.as_deref()?)?;
        Some(release_summary(id, title))
    }

    fn tags(&self, release: &ReleaseSummary) -> Option<EditableTags> {
        Some(EditableTags {
            title: Some(clean_metadata(self.name.as_deref()?)?),
            artist: Some(clean_metadata(self.artist.as_deref()?)?),
            album: Some(release.title.clone()),
            album_artist: release.artist.clone(),
            date: release.date.clone(),
            track: self.track.as_ref().and_then(Number::position),
            disc: self.disc.as_ref().and_then(Number::position),
            ..Default::default()
        })
    }
}

fn release_summary(id: u64, title: String) -> ReleaseSummary {
    ReleaseSummary {
        source: Catalog::Kuwo,
        id: id.to_string(),
        title,
        artist: None,
        date: None,
        country: None,
        catalog_number: None,
        format: None,
    }
}

fn clean_metadata(text: &str) -> Option<String> {
    let text = text
        .replace("<em>", "")
        .replace("</em>", "")
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    metadata_text(&text).map(str::to_owned)
}

fn date(value: &str) -> Option<String> {
    let value = value.trim();
    if let Ok(date) = value.parse::<jiff::civil::Date>() {
        return Some(date.to_string());
    }
    (value.len() == 4 && decimal(value).is_some_and(|year| year > 0)).then(|| value.to_owned())
}

fn cover_url(value: &str) -> Option<Url> {
    let mut url = Url::parse(value).ok()?;
    let host = url.host_str()?;
    let cdn = [".kuwo.cn", ".kwcdn.kuwo.cn"].into_iter().any(|suffix| {
        host.strip_suffix(suffix).is_some_and(|prefix| {
            prefix
                .strip_prefix("img")
                .or_else(|| prefix.strip_prefix("kwimg"))
                .is_some_and(|number| number.len() == 1 && decimal(number).is_some())
        })
    });
    if !cdn
        || !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.path().starts_with("/star/albumcover/")
    {
        return None;
    }
    url.set_scheme("https").ok()?;
    Some(url)
}

fn decimal(text: &str) -> Option<u64> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Integer(u64),
    String(String),
}

impl Number {
    fn get(&self) -> Option<u64> {
        match self {
            Self::Integer(value) => Some(*value),
            Self::String(value) => decimal(value),
        }
    }

    fn positive(&self) -> Option<u64> {
        self.get().filter(|n| *n != 0)
    }

    fn position(&self) -> Option<u32> {
        self.positive().and_then(|n| u32::try_from(n).ok())
    }
}

#[derive(Deserialize)]
struct Lyrics {
    songinfo: Option<SongInfo>,
    lrclist: Vec<LyricLine>,
}

#[derive(Deserialize)]
struct SongInfo {
    id: Number,
}

#[derive(Deserialize)]
struct LyricLine {
    time: Seconds,
    #[serde(rename = "lineLyric")]
    text: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Seconds {
    Number(f64),
    String(String),
}

impl Lyrics {
    fn lrc(self, rid: u64) -> Result<Option<String>> {
        if self.lrclist.is_empty() {
            return Ok(None);
        }
        ensure!(
            self.songinfo.as_ref().and_then(|song| song.id.positive()) == Some(rid),
            "Kuwo lyrics belonged to a different or unidentified track"
        );
        let mut lrc = String::new();
        let mut has_text = false;
        for line in self.lrclist {
            let seconds = match line.time {
                Seconds::Number(value) => value,
                Seconds::String(value) => value.parse().context("invalid Kuwo lyric timestamp")?,
            };
            ensure!(
                (0.0..86_400.0).contains(&seconds) && !line.text.contains(['\r', '\n', '\0']),
                "invalid Kuwo lyric line"
            );
            let time = (seconds * 100.0).round() as u64;
            writeln!(
                lrc,
                "[{:02}:{:02}.{:02}]{}",
                time / 6000,
                time / 100 % 60,
                time % 100,
                line.text
            )?;
            has_text |= !line.text.trim().is_empty();
            ensure!(
                lrc.len() <= LYRIC_BYTES,
                "Kuwo lyrics exceed the size limit"
            );
        }
        Ok(has_text.then_some(lrc))
    }
}

#[cfg(test)]
mod tests;
