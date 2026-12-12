use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use uuid::Uuid;

use crate::domain::refinement::{Catalog, EditableTags, ReleaseDetail, ReleaseSummary, SearchKind};

use super::super::catalog::{MAX_RELEASE_TRACKS, SEARCH_LIMIT, edition_values, metadata_text};
use super::{ArtistCredit, Providers, Recording, artist_name, deserialize_id, escape_query};

const ALBUM_DATE_SEARCH_LIMIT: usize = 100;

impl Providers {
    pub(in super::super) async fn musicbrainz_search(
        &self,
        kind: SearchKind,
        query: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let field = match kind {
            SearchKind::Album => "release",
            SearchKind::Track => "recording",
        };
        let mut url = self.musicbrainz.join(&format!("/ws/2/{field}"))?;
        url.query_pairs_mut()
            .append_pair("query", &format!("{field}:\"{}\"", escape_query(query)))
            .append_pair("fmt", "json")
            .append_pair("limit", &SEARCH_LIMIT.to_string());

        let response: SearchResponse = self
            .musicbrainz_json(url)
            .await?
            .context("MusicBrainz release search returned HTTP 404")?;
        let (releases, recordings) = match kind {
            SearchKind::Album => (
                response.releases.context("missing release results")?,
                Vec::new(),
            ),
            SearchKind::Track => (
                Vec::new(),
                response.recordings.context("missing recording results")?,
            ),
        };
        let editions = releases.into_iter().chain(
            recordings
                .into_iter()
                .flat_map(|recording| recording.releases),
        );
        let mut results: Vec<ReleaseSummary> = Vec::new();
        for edition in editions.filter_map(|edition| edition.summary()) {
            if let Some(existing) = results.iter_mut().find(|result| result.id == edition.id) {
                existing.artist = existing.artist.take().or(edition.artist);
                existing.date = existing.date.take().or(edition.date);
                existing.country = existing.country.take().or(edition.country);
                existing.catalog_number = existing.catalog_number.take().or(edition.catalog_number);
                existing.format = existing.format.take().or(edition.format);
            } else if results.len() < SEARCH_LIMIT {
                results.push(edition);
            }
        }
        Ok(results)
    }

    pub(in super::super) async fn musicbrainz_date_search(
        &self,
        album: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let mut url = self.musicbrainz.join("/ws/2/release")?;
        url.query_pairs_mut()
            .append_pair("query", &format!("release:\"{}\"", escape_query(album)))
            .append_pair("fmt", "json")
            .append_pair("limit", &ALBUM_DATE_SEARCH_LIMIT.to_string())
            .append_pair("offset", "0");
        let Some(body) = self.musicbrainz_json::<serde_json::Value>(url).await? else {
            return Ok(None);
        };
        let Ok(result) = serde_json::from_value::<AlbumDateSearch>(body) else {
            return Ok(None);
        };
        // The search limit covers one page. A truncated search cannot establish uniqueness.
        if result.offset != 0
            || result.count > ALBUM_DATE_SEARCH_LIMIT
            || result.count != result.releases.len()
        {
            return Ok(None);
        }
        let mut seen = HashSet::new();
        Ok(result
            .releases
            .iter()
            .map(|release| {
                release
                    .summary()
                    .filter(|summary| seen.insert(summary.id.clone()))
            })
            .collect())
    }

    pub(in super::super) async fn musicbrainz_detail(
        &self,
        id: Uuid,
    ) -> Result<Option<ReleaseDetail>> {
        self.musicbrainz_edition_detail(id, false).await
    }

    pub(in super::super) async fn musicbrainz_date_detail(
        &self,
        id: Uuid,
    ) -> Result<Option<ReleaseDetail>> {
        self.musicbrainz_edition_detail(id, true).await
    }

    async fn musicbrainz_edition_detail(
        &self,
        id: Uuid,
        require_complete_tracks: bool,
    ) -> Result<Option<ReleaseDetail>> {
        let mut url = self.musicbrainz.join(&format!("/ws/2/release/{id}"))?;
        url.query_pairs_mut()
            .append_pair("inc", "recordings+artist-credits+labels")
            .append_pair("fmt", "json");
        let Some(edition): Option<Edition> = self.musicbrainz_json(url).await? else {
            return Ok(None);
        };
        ensure!(
            edition.id == id,
            "MusicBrainz returned an unexpected release ID"
        );
        if require_complete_tracks && !edition.complete_tracks() {
            return Ok(None);
        }
        let release = edition
            .summary()
            .context("invalid MusicBrainz release title")?;
        let mut tracks = Vec::new();
        for medium in edition.media.into_iter().flatten() {
            let disc = medium.position.filter(|&position| position > 0);
            for track in medium.tracks.into_iter().flatten() {
                ensure!(
                    tracks.len() < MAX_RELEASE_TRACKS,
                    "MusicBrainz release has too many tracks"
                );
                let title =
                    metadata_text(&track.title).or_else(|| metadata_text(&track.recording.title));
                let artist =
                    credit(&track.artist_credit).or_else(|| credit(&track.recording.artist_credit));
                tracks.push(EditableTags {
                    title: title.map(str::to_owned),
                    artist,
                    album: Some(release.title.clone()),
                    album_artist: release.artist.clone(),
                    date: release.date.clone(),
                    recording_id: Some(track.recording.id.to_string()),
                    release_id: Some(release.id.clone()),
                    track: (track.position > 0).then_some(track.position),
                    disc,
                    ..Default::default()
                });
            }
        }
        Ok(Some(ReleaseDetail { release, tracks }))
    }
}

#[derive(Deserialize)]
struct AlbumDateSearch {
    count: usize,
    offset: usize,
    releases: Vec<Edition>,
}

#[derive(Deserialize)]
struct SearchResponse {
    releases: Option<Vec<Edition>>,
    recordings: Option<Vec<RecordingResult>>,
}

#[derive(Deserialize)]
struct RecordingResult {
    #[serde(default)]
    releases: Vec<Edition>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Edition {
    #[serde(deserialize_with = "deserialize_id")]
    id: Uuid,
    title: String,
    date: Option<String>,
    country: Option<String>,
    #[serde(default)]
    artist_credit: Vec<ArtistCredit>,
    #[serde(default)]
    label_info: Vec<LabelInfo>,
    media: Option<Vec<Medium>>,
}

impl Edition {
    fn complete_tracks(&self) -> bool {
        let Some(media) = self.media.as_ref().filter(|media| !media.is_empty()) else {
            return false;
        };
        let mut discs = HashSet::new();
        media.iter().all(|medium| {
            medium
                .position
                .is_some_and(|disc| disc > 0 && discs.insert(disc))
                && medium.tracks.as_ref().is_some_and(|tracks| {
                    let mut positions = HashSet::new();
                    !tracks.is_empty()
                        && medium.track_count.is_none_or(|count| count == tracks.len())
                        && tracks.iter().all(|track| positions.insert(track.position))
                })
        })
    }

    fn summary(&self) -> Option<ReleaseSummary> {
        Some(ReleaseSummary {
            source: Catalog::Musicbrainz,
            id: self.id.to_string(),
            title: metadata_text(&self.title)?.to_owned(),
            artist: credit(&self.artist_credit),
            date: self
                .date
                .as_deref()
                .and_then(metadata_text)
                .map(str::to_owned),
            country: self
                .country
                .as_deref()
                .and_then(metadata_text)
                .map(str::to_owned),
            catalog_number: edition_values(
                self.label_info
                    .iter()
                    .filter_map(|label| label.catalog_number.as_deref()),
            ),
            format: edition_values(
                self.media
                    .iter()
                    .flatten()
                    .filter_map(|medium| medium.format.as_deref()),
            ),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct LabelInfo {
    catalog_number: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Medium {
    position: Option<u32>,
    format: Option<String>,
    track_count: Option<usize>,
    tracks: Option<Vec<Track>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Track {
    position: u32,
    title: String,
    #[serde(default)]
    artist_credit: Vec<ArtistCredit>,
    recording: Recording,
}

fn credit(credits: &[ArtistCredit]) -> Option<String> {
    artist_name(credits).filter(|value| metadata_text(value).is_some())
}
