use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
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
    catalog::{SEARCH_LIMIT, edition_values, metadata_text},
    http::{Http, Service, endpoint},
};

pub const DEFAULT_QQMUSIC: &str = "https://c.y.qq.com";
const SEARCH_PATH: &str = "/soso/fcgi-bin/client_search_cp";
const ALBUM_PATH: &str = "/v8/fcg-bin/fcg_v8_album_info_cp.fcg";
const MAX_SEARCH_BYTES: usize = 512 * 1024;
const MAX_ALBUM_PAGE_BYTES: usize = 4 * 1024 * 1024;
const ALBUM_PAGE_SIZE: usize = 100;
const MAX_ALBUM_REQUESTS: usize = 4;
const ALBUM_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone)]
pub(super) struct QqMusic {
    base: Url,
}

impl QqMusic {
    pub fn new(base: &str) -> Result<Self> {
        let base = endpoint(base).map_err(|_| anyhow!("invalid QQ Music origin"))?;
        let loopback = match base.host() {
            Some(Host::Ipv4(addr)) => addr.is_loopback(),
            Some(Host::Ipv6(addr)) => addr.is_loopback(),
            _ => false,
        };
        ensure!(
            base.scheme() == "https" || loopback,
            "QQ Music requires HTTPS"
        );
        Ok(Self { base })
    }

    pub async fn search(
        &self,
        http: &Http,
        kind: SearchKind,
        q: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let response = self.search_page(http, kind, q).await?;
        match kind {
            SearchKind::Album => response
                .album
                .and_then(|page| page.summaries(AlbumHit::summary))
                .context("QQ Music omitted album results"),
            SearchKind::Track => response
                .song
                .and_then(|page| page.summaries(TrackHit::summary))
                .context("QQ Music omitted track results"),
        }
    }

    pub(super) async fn complete_album_search(
        &self,
        http: &Http,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let response = self.search_page(http, SearchKind::Album, q).await?;
        let Some(page) = response.album else {
            return Ok(None);
        };
        let Some(rows) = page.complete_rows() else {
            return Ok(None);
        };
        let count = rows.len();
        let releases = summaries(rows, AlbumHit::summary);
        Ok((releases.len() == count).then_some(releases))
    }

    pub(super) async fn complete_track_search(
        &self,
        http: &Http,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let response = self.search_page(http, SearchKind::Track, q).await?;
        let Some(rows) = response.song.and_then(SearchPage::complete_rows) else {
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

    async fn search_page(&self, http: &Http, kind: SearchKind, q: &str) -> Result<Search> {
        let mut url = self.base.clone();
        url.set_path(SEARCH_PATH);
        url.query_pairs_mut()
            .append_pair("w", q)
            .append_pair("format", "json")
            .append_pair("p", "1")
            .append_pair("n", &SEARCH_LIMIT.to_string())
            .append_pair(
                "t",
                match kind {
                    SearchKind::Album => "8",
                    SearchKind::Track => "0",
                },
            );
        request(http, url, MAX_SEARCH_BYTES)
            .await?
            .context("QQ Music search returned HTTP 404")?
            .data()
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
        ensure!(valid_mid(id), "invalid QQ Music album MID");
        let key = cache::key(&("qqmusic.album", self.origin(), id));
        let album = cache::metadata(
            Provider::Qqmusic,
            &key,
            async {
                let album = self.fetch_album(http, id);
                if crate::application::telemetry::tracked() {
                    return album.await;
                }
                tokio::time::timeout(ALBUM_TIMEOUT, album)
                    .await
                    .context("QQ Music album lookup timed out")?
            },
            |(detail, ids)| {
                detail.release.source == Catalog::Qqmusic
                    && detail.release.id == id
                    && metadata_text(&detail.release.title).is_some()
                    && !detail.tracks.is_empty()
                    && detail.tracks.len() <= ALBUM_PAGE_SIZE * MAX_ALBUM_REQUESTS
                    && detail.tracks.len() == ids.len()
                    && detail.tracks.iter().all(|track| {
                        track.title.as_deref().and_then(metadata_text).is_some()
                            && track.lyrics.is_none()
                    })
                    && valid_song_ids(ids)
            },
        )
        .await?;
        Ok(album.map(|(detail, ids)| {
            let ids = ids.into_iter().map(SongIds::preferred).collect();
            (detail, ids)
        }))
    }

    async fn fetch_album(
        &self,
        http: &Http,
        id: &str,
    ) -> Result<Option<(ReleaseDetail, Vec<SongIds>)>> {
        let mut tracks = Vec::new();
        let mut ids = Vec::new();
        let mut album = None;
        for _ in 0..MAX_ALBUM_REQUESTS {
            let offset = tracks.len();
            let Some(page) = self.album_page(http, id, offset).await? else {
                ensure!(
                    offset == 0,
                    "QQ Music album disappeared while reading tracks"
                );
                return Ok(None);
            };
            let total = page.total_song_num;
            ensure!(
                total <= ALBUM_PAGE_SIZE * MAX_ALBUM_REQUESTS,
                "QQ Music album exceeds the track limit"
            );
            ensure!(
                page.mid == id
                    && page.song_begin == offset
                    && page.cur_song_num == page.list.len()
                    && page.list.len() <= ALBUM_PAGE_SIZE
                    && offset + page.list.len() <= total
                    && (total == 0 || !page.list.is_empty()),
                "QQ Music returned an inconsistent album page"
            );
            let release = page.summary()?;
            if let Some((previous_release, previous_total)) = &album {
                ensure!(
                    previous_release == &release && *previous_total == total,
                    "QQ Music album changed while reading tracks"
                );
            }
            for track in page.list {
                ids.push(track.song_ids());
                tracks.push(track.tags(&release)?);
            }
            if tracks.len() == total {
                ensure!(
                    valid_song_ids(&ids),
                    "QQ Music repeated a song ID in an album"
                );
                normalize_positions(&mut tracks);
                return Ok(Some((ReleaseDetail { release, tracks }, ids)));
            }
            album = Some((release, total));
        }
        bail!("QQ Music album exceeds the request limit")
    }

    async fn album_page(&self, http: &Http, id: &str, offset: usize) -> Result<Option<AlbumPage>> {
        let mut url = self.base.clone();
        url.set_path(ALBUM_PATH);
        url.query_pairs_mut()
            .append_pair("albummid", id)
            .append_pair("format", "json")
            .append_pair("song_begin", &offset.to_string())
            .append_pair("song_num", &ALBUM_PAGE_SIZE.to_string());
        let Some(response) = request(http, url, MAX_ALBUM_PAGE_BYTES).await? else {
            return Ok(None);
        };
        if (response.code, response.subcode) == (1101, 1101) && response.data.is_none() {
            return Ok(None);
        }
        response.data().map(Some)
    }
}

async fn request<T: DeserializeOwned>(
    http: &Http,
    url: Url,
    limit: usize,
) -> Result<Option<Response<T>>> {
    http.get(url, limit, Service::QqMusic)
        .await
        .context("QQ Music request failed")?
        .map(|body| serde_json::from_slice(&body).map_err(|_| anyhow!("invalid QQ Music response")))
        .transpose()
}

#[derive(Deserialize)]
struct Response<T> {
    code: i32,
    subcode: i32,
    data: Option<T>,
}

impl<T> Response<T> {
    fn data(self) -> Result<T> {
        ensure!(
            self.code == 0 && self.subcode == 0,
            "QQ Music returned status {}/{}",
            self.code,
            self.subcode
        );
        self.data.context("QQ Music returned no data")
    }
}

#[derive(Deserialize)]
struct Search {
    album: Option<SearchPage>,
    song: Option<SearchPage>,
}

#[derive(Deserialize)]
struct SearchPage {
    curpage: Option<usize>,
    curnum: Option<usize>,
    totalnum: Option<usize>,
    list: Option<Vec<Value>>,
}

impl SearchPage {
    fn summaries<T: DeserializeOwned>(
        self,
        into_summary: impl Fn(T) -> Option<ReleaseSummary>,
    ) -> Option<Vec<ReleaseSummary>> {
        Some(summaries(self.list?, into_summary))
    }

    fn complete_rows(self) -> Option<Vec<Value>> {
        let rows = self.list?;
        let count = rows.len();
        (count <= SEARCH_LIMIT
            && self.curpage == Some(1)
            && self.curnum == Some(count)
            && self.totalnum == Some(count))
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
struct AlbumHit {
    #[serde(rename = "albumMID")]
    mid: String,
    #[serde(rename = "albumName")]
    title: String,
    #[serde(rename = "singerName")]
    singer: Option<String>,
    #[serde(default)]
    singer_list: Vec<Artist>,
    #[serde(rename = "publicTime")]
    date: Option<String>,
}

impl AlbumHit {
    fn summary(self) -> Option<ReleaseSummary> {
        let mut release = summary(self.mid, &self.title)?;
        release.artist = credit(&self.singer_list).or_else(|| owned_text(self.singer.as_deref()));
        release.date = date(self.date.as_deref());
        Some(release)
    }
}

#[derive(Deserialize)]
struct TrackHit {
    songid: Option<u64>,
    songmid: Option<String>,
    songname: Option<String>,
    grp: Option<Vec<Value>>,
    albummid: String,
    albumname: String,
}

impl TrackHit {
    fn summary(self) -> Option<ReleaseSummary> {
        // A track credit and publication time do not identify the release's credit or date.
        summary(self.albummid, &self.albumname)
    }

    fn verified_summary(self) -> Option<ReleaseSummary> {
        let known_song =
            self.songid.is_some_and(|id| id > 0) || self.songmid.as_deref().is_some_and(valid_mid);
        // A grouped response can hide further release associations outside the reported row count.
        if !known_song || self.grp.as_ref().is_some_and(|group| !group.is_empty()) {
            return None;
        }
        metadata_text(self.songname.as_deref()?)?;
        self.summary()
    }
}

#[derive(Deserialize)]
struct AlbumPage {
    mid: String,
    name: String,
    singername: Option<String>,
    #[serde(rename = "aDate")]
    date: Option<String>,
    song_begin: usize,
    cur_song_num: usize,
    total_song_num: usize,
    list: Vec<AlbumTrack>,
}

impl AlbumPage {
    fn summary(&self) -> Result<ReleaseSummary> {
        let mut release =
            summary(self.mid.clone(), &self.name).context("invalid QQ Music album")?;
        release.artist = owned_text(self.singername.as_deref());
        release.date = date(self.date.as_deref());
        Ok(release)
    }
}

#[derive(Deserialize)]
struct AlbumTrack {
    #[serde(default)]
    songmid: Value,
    #[serde(default)]
    songid: Value,
    songname: String,
    #[serde(default)]
    singer: Vec<Artist>,
    #[serde(rename = "cdIdx")]
    disc_index: Option<u32>,
    #[serde(rename = "belongCD")]
    position: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct SongIds {
    mid: Option<String>,
    number: Option<u64>,
}

impl SongIds {
    fn preferred(self) -> Option<String> {
        self.mid
            .or_else(|| self.number.map(|number| number.to_string()))
    }
}

fn valid_song_ids(ids: &[SongIds]) -> bool {
    let mut seen = HashSet::new();
    ids.iter().all(|song| {
        song.mid
            .as_ref()
            .is_none_or(|mid| valid_mid(mid) && seen.insert(mid.clone()))
            && song.number.is_none_or(|number| {
                let value = number.to_string();
                number != 0 && (song.mid.as_ref() == Some(&value) || seen.insert(value))
            })
    })
}

impl AlbumTrack {
    fn song_ids(&self) -> SongIds {
        let number = match &self.songid {
            Value::Number(value) => value.as_u64(),
            Value::String(value) if value.bytes().all(|digit| digit.is_ascii_digit()) => {
                value.parse().ok()
            }
            _ => None,
        };
        SongIds {
            mid: self
                .songmid
                .as_str()
                .filter(|id| valid_mid(id))
                .map(str::to_owned),
            number: number.filter(|id| *id > 0),
        }
    }

    fn tags(self, album: &ReleaseSummary) -> Result<EditableTags> {
        let title = metadata_text(&self.songname).context("invalid QQ Music track title")?;
        Ok(EditableTags {
            title: Some(title.to_owned()),
            artist: credit(&self.singer),
            album: Some(album.title.clone()),
            album_artist: album.artist.clone(),
            date: album.date.clone(),
            disc: self.disc_index.and_then(|index| index.checked_add(1)),
            track: self.position.filter(|number| *number > 0),
            ..Default::default()
        })
    }
}

#[derive(Deserialize)]
struct Artist {
    name: String,
}

fn valid_mid(id: &str) -> bool {
    id.len() == 14 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn summary(mid: String, title: &str) -> Option<ReleaseSummary> {
    valid_mid(&mid).then_some(())?;
    Some(ReleaseSummary {
        source: Catalog::Qqmusic,
        id: mid,
        title: metadata_text(title)?.to_owned(),
        artist: None,
        date: None,
        country: None,
        catalog_number: None,
        format: None,
    })
}

fn credit(artists: &[Artist]) -> Option<String> {
    edition_values(artists.iter().map(|artist| artist.name.as_str()))
}

fn owned_text(value: Option<&str>) -> Option<String> {
    metadata_text(value?).map(str::to_owned)
}

fn date(value: Option<&str>) -> Option<String> {
    let value = metadata_text(value?)?;
    let mut parts = value.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || [year.len(), month.len(), day.len()] != [4, 2, 2]
        || ![year, month, day]
            .into_iter()
            .flat_map(str::bytes)
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let (year, month, day): (u16, u8, u8) =
        (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?);
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        2 => 28 + u8::from(leap),
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    (year > 0 && (1..=days).contains(&day)).then(|| value.to_owned())
}

fn normalize_positions(tracks: &mut [EditableTags]) {
    // QQ Music can number a multidisc album across all its discs. Only convert
    // when the complete track list confirms contiguous album-wide numbering.
    if !tracks
        .iter()
        .zip(1..)
        .all(|(track, index)| track.track == Some(index) && track.disc.is_some())
        || !tracks.is_sorted_by_key(|track| track.disc)
    {
        return;
    }
    let mut disc = None;
    let mut disc_start = 0;
    for (track, index) in tracks.iter_mut().zip(1..) {
        if disc != track.disc {
            disc = track.disc;
            disc_start = index - 1;
        }
        track.track = Some(index - disc_start);
    }
}

#[cfg(test)]
mod tests;
