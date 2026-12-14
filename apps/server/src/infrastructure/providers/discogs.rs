use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{Url, header::HeaderValue};
use serde::{Deserialize, de::DeserializeOwned};
use url::Host;

use crate::domain::{
    refinement::{Catalog, EditableTags, ReleaseDetail, ReleaseSummary, SearchKind},
    stats::Provider,
};

use super::{
    cache,
    catalog::{MAX_RELEASE_TRACKS, SEARCH_LIMIT, edition_values, metadata_text},
    http::{Http, Service, endpoint},
};

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOKEN_BYTES: usize = 512;

#[derive(Clone)]
pub(super) struct Discogs {
    base: Url,
    authorization: HeaderValue,
}

impl Discogs {
    pub fn new(base: &str, token: String) -> Result<Self> {
        let token = token.trim();
        ensure!(
            !token.is_empty()
                && token.len() <= MAX_TOKEN_BYTES
                && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "invalid Discogs token"
        );
        // Avoid reflecting malformed operator configuration, including any credentials in it.
        let base = endpoint(base).map_err(|_| anyhow!("invalid Discogs origin"))?;
        let loopback = match base.host() {
            Some(Host::Ipv4(addr)) => addr.is_loopback(),
            Some(Host::Ipv6(addr)) => addr.is_loopback(),
            _ => false,
        };
        ensure!(
            base.scheme() == "https" || loopback,
            "Discogs requires HTTPS"
        );
        let mut authorization = HeaderValue::from_str(&format!("Discogs token={token}"))
            .map_err(|_| anyhow!("invalid Discogs token"))?;
        authorization.set_sensitive(true);
        Ok(Self {
            base,
            authorization,
        })
    }

    pub async fn search(
        &self,
        http: &Http,
        kind: SearchKind,
        query: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let search: Search = self
            .json(http, self.search_url(kind, query))
            .await?
            .context("Discogs search returned HTTP 404")?;
        let mut seen = HashSet::new();
        Ok(search
            .results
            .into_iter()
            .filter_map(SearchResult::summary)
            .filter(|edition| seen.insert(edition.id.clone()))
            .take(SEARCH_LIMIT)
            .collect())
    }

    pub async fn complete_search(
        &self,
        http: &Http,
        kind: SearchKind,
        query: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let url = self.search_url(kind, query);
        let Some(body) = self.get(http, url).await? else {
            return Ok(None);
        };
        let Ok(search) = serde_json::from_slice::<Search>(&body) else {
            return Ok(None);
        };
        let count = search.results.len();
        let Some(page) = search.pagination else {
            return Ok(None);
        };
        if count > SEARCH_LIMIT
            || page.page != 1
            || page.items != count
            || !(page.pages == 1 || count == 0 && page.pages == 0)
            || page.per_page.is_some_and(|per_page| per_page < count)
        {
            return Ok(None);
        }
        let mut seen = HashSet::new();
        Ok(search
            .results
            .into_iter()
            .map(|result| {
                result
                    .complete_summary()
                    .filter(|edition| seen.insert(edition.id.clone()))
            })
            .collect())
    }

    fn search_url(&self, kind: SearchKind, query: &str) -> Url {
        let field = match kind {
            SearchKind::Album => "release_title",
            SearchKind::Track => "track",
        };
        let mut url = self.base.clone();
        url.set_path("/database/search");
        url.query_pairs_mut()
            .append_pair("type", "release")
            .append_pair(field, query)
            .append_pair("page", "1")
            .append_pair("per_page", &SEARCH_LIMIT.to_string());
        url
    }

    fn detail_key(&self, id: u64) -> String {
        let partition = blake3::hash(self.authorization.as_bytes());
        cache::key(&(
            "discogs.release",
            self.base.as_str(),
            id,
            partition.as_bytes(),
        ))
    }

    pub async fn detail(&self, http: &Http, id: u64) -> Result<Option<ReleaseDetail>> {
        ensure!(id > 0, "invalid Discogs release ID");
        cache::metadata(
            Provider::Discogs,
            &self.detail_key(id),
            self.fetch_detail(http, id),
            |detail| {
                detail.release.source == Catalog::Discogs
                    && detail.release.id == id.to_string()
                    && metadata_text(&detail.release.title).is_some()
                    && !detail.tracks.is_empty()
                    && detail.tracks.len() <= MAX_RELEASE_TRACKS
                    && detail.tracks.iter().all(|track| {
                        track.title.as_deref().and_then(metadata_text).is_some()
                            && track.recording_id.is_none()
                            && track.release_id.is_none()
                            && track.lyrics.is_none()
                    })
            },
        )
        .await
    }

    async fn fetch_detail(&self, http: &Http, id: u64) -> Result<Option<ReleaseDetail>> {
        let mut url = self.base.clone();
        url.set_path(&format!("/releases/{id}"));
        let Some(edition): Option<Edition> = self.json(http, url).await? else {
            return Ok(None);
        };
        ensure!(
            edition.id == id,
            "Discogs returned an unexpected release ID"
        );
        Ok(Some(edition.detail()?))
    }

    async fn json<T: DeserializeOwned>(&self, http: &Http, url: Url) -> Result<Option<T>> {
        self.get(http, url)
            .await?
            .map(|body| {
                serde_json::from_slice(&body).map_err(|_| anyhow!("invalid Discogs response"))
            })
            .transpose()
    }

    async fn get(&self, http: &Http, url: Url) -> Result<Option<Vec<u8>>> {
        http.get(url, MAX_BODY_BYTES, Service::Discogs(&self.authorization))
            .await
            .context("Discogs request failed")
    }
}

#[derive(Deserialize)]
struct Search {
    results: Vec<SearchResult>,
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
struct Pagination {
    page: usize,
    pages: usize,
    items: usize,
    per_page: Option<usize>,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(rename = "type")]
    kind: String,
    id: u64,
    title: String,
    country: Option<String>,
    year: Option<Year>,
    catno: Option<String>,
    #[serde(default)]
    format: Vec<String>,
}

impl SearchResult {
    fn complete_summary(self) -> Option<ReleaseSummary> {
        // The search response does not provide separate release and artist names. If the display
        // title has multiple separators, its release title cannot safely exclude this candidate.
        let (artist, title) = self.title.split_once(" - ")?;
        metadata_text(artist)?;
        if title.contains(" - ") {
            return None;
        }
        self.summary()
    }

    fn summary(self) -> Option<ReleaseSummary> {
        if self.kind != "release" || self.id == 0 {
            return None;
        }
        // Discogs search displays release results as "artist - release".
        let (artist, title) = match self.title.split_once(" - ") {
            Some((artist, title)) => (metadata_text(artist).map(str::to_owned), title),
            None => (None, self.title.as_str()),
        };
        Some(ReleaseSummary {
            source: Catalog::Discogs,
            id: self.id.to_string(),
            title: metadata_text(title)?.to_owned(),
            artist,
            date: year(self.year.as_ref()),
            country: self
                .country
                .as_deref()
                .and_then(metadata_text)
                .map(str::to_owned),
            catalog_number: self
                .catno
                .as_deref()
                .and_then(catalog_number)
                .map(str::to_owned),
            format: edition_values(self.format.iter().map(String::as_str)),
        })
    }
}

#[derive(Deserialize)]
struct Edition {
    id: u64,
    title: String,
    country: Option<String>,
    released: Option<String>,
    year: Option<Year>,
    #[serde(default)]
    artists: Vec<Artist>,
    #[serde(default)]
    labels: Vec<Label>,
    #[serde(default)]
    formats: Vec<Format>,
    tracklist: Vec<Track>,
}

impl Edition {
    fn detail(self) -> Result<ReleaseDetail> {
        let formats: Vec<_> = self
            .formats
            .iter()
            .filter_map(Format::description)
            .collect();
        let release = ReleaseSummary {
            source: Catalog::Discogs,
            id: self.id.to_string(),
            title: metadata_text(&self.title)
                .context("invalid Discogs release title")?
                .to_owned(),
            artist: credit(&self.artists),
            date: self
                .released
                .as_deref()
                .map(|value| value.trim().trim_end_matches("-00"))
                .filter(|value| !value.starts_with("0000"))
                .and_then(metadata_text)
                .map(str::to_owned)
                .or_else(|| year(self.year.as_ref())),
            country: self
                .country
                .as_deref()
                .and_then(metadata_text)
                .map(str::to_owned),
            catalog_number: edition_values(
                self.labels
                    .iter()
                    .filter_map(|label| catalog_number(&label.catno)),
            ),
            format: edition_values(formats.iter().map(String::as_str)),
        };
        let mut tracks = Vec::new();
        let mut sides = HashMap::new();
        append_tracks(&release, &self.tracklist, &mut tracks, &mut sides)?;
        Ok(ReleaseDetail { release, tracks })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Year {
    Text(String),
    Number(u16),
}

fn year(value: Option<&Year>) -> Option<String> {
    let number = match value? {
        Year::Number(value) => *value,
        Year::Text(value) => value.parse().ok()?,
    };
    (number > 0 && number <= 9999).then(|| format!("{number:04}"))
}

fn catalog_number(value: &str) -> Option<&str> {
    metadata_text(value).filter(|value| !value.eq_ignore_ascii_case("none"))
}

#[derive(Deserialize)]
struct Label {
    catno: String,
}

#[derive(Deserialize)]
struct Format {
    name: String,
    qty: Option<String>,
    #[serde(default)]
    descriptions: Vec<String>,
}

impl Format {
    fn description(&self) -> Option<String> {
        let name = metadata_text(&self.name)?;
        let mut description = match self.qty.as_deref().and_then(positive) {
            Some(quantity) if quantity > 1 => format!("{quantity}x {name}"),
            _ => name.to_owned(),
        };
        if let Some(evidence) = edition_values(self.descriptions.iter().map(String::as_str)) {
            description.push_str(", ");
            description.push_str(&evidence);
        }
        Some(description)
    }
}

#[derive(Deserialize)]
struct Artist {
    name: String,
    anv: Option<String>,
    join: Option<String>,
}

fn credit(artists: &[Artist]) -> Option<String> {
    let mut names = artists
        .iter()
        .filter_map(|artist| {
            let name = artist.anv.as_deref().and_then(metadata_text).or_else(|| {
                // Discogs appends an instance number to disambiguate identical names.
                let name = artist
                    .name
                    .rsplit_once(" (")
                    .filter(|(_, suffix)| suffix.strip_suffix(')').and_then(positive).is_some())
                    .map_or(artist.name.as_str(), |(name, _)| name);
                metadata_text(name)
            })?;
            Some((name, artist.join.as_deref().and_then(metadata_text)))
        })
        .peekable();
    let mut result = String::new();
    while let Some((name, join)) = names.next() {
        result.push_str(name);
        if names.peek().is_some() {
            match join.unwrap_or(",") {
                separator @ ("," | ";") => result.push_str(separator),
                separator => {
                    result.push(' ');
                    result.push_str(separator);
                }
            }
            result.push(' ');
        }
    }
    metadata_text(&result).map(str::to_owned)
}

#[derive(Deserialize)]
struct Track {
    #[serde(rename = "type_")]
    kind: String,
    title: String,
    position: Option<String>,
    #[serde(default)]
    artists: Vec<Artist>,
    #[serde(default)]
    sub_tracks: Vec<Track>,
}

fn append_tracks(
    release: &ReleaseSummary,
    tracklist: &[Track],
    tags: &mut Vec<EditableTags>,
    sides: &mut HashMap<u32, u32>,
) -> Result<()> {
    for track in tracklist {
        if !track.sub_tracks.is_empty() {
            append_tracks(release, &track.sub_tracks, tags, sides)?;
        } else if track.kind == "track" {
            ensure!(
                tags.len() < MAX_RELEASE_TRACKS,
                "Discogs release has too many tracks"
            );
            let (disc, position) =
                track_position(track.position.as_deref().unwrap_or_default(), sides);
            let artist = credit(&track.artists).or_else(|| {
                release.artist.clone().filter(|name| {
                    !name.eq_ignore_ascii_case("Various")
                        && !name.eq_ignore_ascii_case("Various Artists")
                })
            });
            tags.push(EditableTags {
                title: metadata_text(&track.title).map(str::to_owned),
                artist,
                album: Some(release.title.clone()),
                album_artist: release.artist.clone(),
                date: release.date.clone(),
                track: position,
                disc,
                ..Default::default()
            });
        }
    }
    Ok(())
}

fn track_position(value: &str, sides: &mut HashMap<u32, u32>) -> (Option<u32>, Option<u32>) {
    let value = value.trim();
    if let Some(position) = positive(value) {
        return (Some(1), Some(position));
    }
    if let Some((prefix, number)) = value.split_once('-') {
        let disc = match prefix.get(..2) {
            Some(cd) if cd.eq_ignore_ascii_case("cd") => {
                if prefix.len() == 2 {
                    Some(1)
                } else {
                    positive(&prefix[2..])
                }
            }
            _ => positive(prefix),
        };
        if disc.is_some() {
            return (disc, positive(number));
        }
    }
    // A and B are sides of disc 1, C and D sides of disc 2, and so on.
    if let Some((&side, number)) = value.as_bytes().split_first()
        && side.is_ascii_alphabetic()
        && let Some(number) = if number.is_empty() {
            Some(1)
        } else {
            positive(&value[1..])
        }
    {
        let side = u32::from(side.to_ascii_uppercase() - b'A');
        let disc = Some(side / 2 + 1);
        let length = sides.entry(side).or_default();
        *length = (*length).max(number);
        let position = if side % 2 == 0 {
            Some(number)
        } else {
            sides
                .get(&(side - 1))
                .and_then(|length| length.checked_add(number))
        };
        return (disc, position);
    }
    (None, None)
}

fn positive(value: &str) -> Option<u32> {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| value.parse::<u32>().ok())
        .flatten()
        .filter(|&number| number > 0)
}

#[cfg(test)]
mod tests;
