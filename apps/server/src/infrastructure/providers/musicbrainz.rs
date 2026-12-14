use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, ensure};
use jiff::civil::Date;
use reqwest::Url;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, Error},
};
use uuid::Uuid;

use crate::domain::{
    matching::TrackTable,
    organization::normalized_artist,
    stats::Provider,
    tagging::{
        AMBIGUOUS_MATCH, MatchCriteria, NO_MATCH, TagValues, TrackChoices, TrackGrade, text,
    },
};

use super::{
    Providers, cache,
    catalog::{MAX_RELEASE_TRACKS, metadata_text},
    http::Service,
};

mod catalog;
#[cfg(test)]
mod tests;

const METADATA_BYTES: usize = 4 * 1024 * 1024;
const SEARCH_PAGE_SIZE: usize = 100;
const MAX_SEARCH_PAGES: usize = 3;
const MAX_RECORDING_BROWSES: usize = 8;
const MAX_RELEASE_LOOKUPS: usize = 8;

impl Providers {
    pub(super) async fn musicbrainz_match(
        &self,
        criteria: &MatchCriteria<'_>,
    ) -> Result<Result<TrackMatch, &'static str>> {
        if let Some(release_id) = criteria.release_id {
            let Some(release) = self.musicbrainz_release(release_id).await? else {
                return Ok(Err(NO_MATCH));
            };
            release.require_tagging_tracks()?;
            let mut choices = TrackChoices::new();
            for track in release.matching_tracks(criteria, None) {
                choices.consider(track.grade, track);
            }
            return Ok(choices.finish());
        }

        let query = recording_query(criteria);
        let mut recordings = Vec::new();
        let mut count = None;
        for page in 0..MAX_SEARCH_PAGES {
            let offset = page * SEARCH_PAGE_SIZE;
            let mut url = self.musicbrainz.join("/ws/2/recording")?;
            url.query_pairs_mut()
                .append_pair("query", &query)
                .append_pair("fmt", "json")
                .append_pair("limit", &SEARCH_PAGE_SIZE.to_string())
                .append_pair("offset", &offset.to_string());
            let found: RecordingSearch = self
                .musicbrainz_json(url)
                .await?
                .context("MusicBrainz recording search returned HTTP 404")?;
            if found.offset.is_some_and(|actual| actual != offset)
                || count.is_some_and(|total| total != found.count)
                || found.count > SEARCH_PAGE_SIZE * MAX_SEARCH_PAGES
                || found.recordings.len() > SEARCH_PAGE_SIZE
            {
                break;
            }
            count = Some(found.count);
            let page_len = found.recordings.len();
            recordings.extend(found.recordings);
            if found.count == recordings.len() {
                return self.match_search(criteria, &recordings).await;
            }
            if page_len != SEARCH_PAGE_SIZE {
                break;
            }
        }
        // An unexamined page could contain another recording or release.
        Ok(Err(AMBIGUOUS_MATCH))
    }

    async fn match_search(
        &self,
        criteria: &MatchCriteria<'_>,
        recordings: &[Recording],
    ) -> Result<Result<TrackMatch, &'static str>> {
        let mut eligible_recordings = BTreeMap::new();
        let mut seen = HashSet::new();
        for recording in recordings {
            if !seen.insert(recording.id) {
                return Ok(Err(AMBIGUOUS_MATCH));
            }
            let artist = artist_name(&recording.artist_credit);
            if criteria.matches_recording(recording.id, &recording.title, artist.as_deref()) {
                eligible_recordings.insert(recording.id, recording);
            }
        }
        if eligible_recordings.len() > MAX_RECORDING_BROWSES {
            return Ok(Err(AMBIGUOUS_MATCH));
        }

        let mut releases: BTreeMap<Uuid, BTreeMap<Uuid, &Recording>> = BTreeMap::new();
        for (recording_id, recording) in eligible_recordings {
            // Indexed recording results can include an incomplete list of releases.
            // Browse the recording's linked releases before trusting a unique result.
            let Some(linked_releases) = self.browse_releases(recording_id).await? else {
                return Ok(Err(AMBIGUOUS_MATCH));
            };
            for release in linked_releases {
                if criteria.matches_album(&release.title) {
                    releases
                        .entry(release.id)
                        .or_default()
                        .insert(recording_id, recording);
                    if releases.len() > MAX_RELEASE_LOOKUPS {
                        return Ok(Err(AMBIGUOUS_MATCH));
                    }
                }
            }
        }

        let mut choices = TrackChoices::new();
        for (id, expected) in releases {
            let release = self
                .musicbrainz_release(id)
                .await?
                .context("MusicBrainz release from recording search returned HTTP 404")?;
            release.require_tagging_tracks()?;
            for track in release.matching_tracks(criteria, Some(&expected)) {
                choices.consider(track.grade, track);
            }
        }
        Ok(choices.finish())
    }

    async fn browse_releases(&self, recording_id: Uuid) -> Result<Option<Vec<ReleaseSummary>>> {
        let key = cache::key(&(
            "musicbrainz-recording-releases-v1",
            self.musicbrainz.as_str(),
            recording_id.to_string(),
        ));
        cache::metadata(
            Provider::Musicbrainz,
            &key,
            self.fetch_recording_releases(recording_id),
            |rows| {
                !rows.is_empty()
                    && rows.len() <= SEARCH_PAGE_SIZE * MAX_SEARCH_PAGES
                    && rows.iter().all(|row| valid_title(&row.title))
                    && rows.windows(2).all(|pair| pair[0].id < pair[1].id)
            },
        )
        .await
    }

    async fn fetch_recording_releases(
        &self,
        recording_id: Uuid,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let mut releases = Vec::new();
        let mut count = None;
        for page in 0..MAX_SEARCH_PAGES {
            let offset = page * SEARCH_PAGE_SIZE;
            let mut url = self.musicbrainz.join("/ws/2/release")?;
            url.query_pairs_mut()
                .append_pair("recording", &recording_id.to_string())
                .append_pair("fmt", "json")
                .append_pair("limit", &SEARCH_PAGE_SIZE.to_string())
                .append_pair("offset", &offset.to_string());
            let found: ReleaseBrowse = self
                .musicbrainz_json(url)
                .await?
                .context("MusicBrainz release browse returned HTTP 404")?;
            if found.release_offset != offset
                || count.is_some_and(|total| total != found.release_count)
                || found.release_count > SEARCH_PAGE_SIZE * MAX_SEARCH_PAGES
                || found.releases.len() > SEARCH_PAGE_SIZE
            {
                return Ok(None);
            }
            count = Some(found.release_count);
            let page_len = found.releases.len();
            releases.extend(found.releases);
            if found.release_count == releases.len() {
                releases.sort_unstable_by_key(|release| release.id);
                if releases.windows(2).any(|pair| pair[0].id == pair[1].id) {
                    return Ok(None);
                }
                return Ok(Some(releases));
            }
            if releases.len() > found.release_count || page_len != SEARCH_PAGE_SIZE {
                break;
            }
        }
        Ok(None)
    }

    async fn musicbrainz_release(&self, release_id: Uuid) -> Result<Option<Release>> {
        let key = cache::key(&(
            "musicbrainz-release-with-recordings-credits-labels-v1",
            self.musicbrainz.as_str(),
            release_id.to_string(),
        ));
        cache::metadata(
            Provider::Musicbrainz,
            &key,
            self.fetch_release(release_id),
            |release| release.id == release_id && release.cacheable(),
        )
        .await
    }

    async fn fetch_release(&self, release_id: Uuid) -> Result<Option<Release>> {
        let mut url = self
            .musicbrainz
            .join(&format!("/ws/2/release/{release_id}"))?;
        url.query_pairs_mut()
            .append_pair("inc", "recordings+artist-credits+labels")
            .append_pair("fmt", "json");
        let release: Option<Release> = self.musicbrainz_json(url).await?;
        if let Some(release) = &release {
            ensure!(
                release.id == release_id,
                "MusicBrainz returned an unexpected release ID"
            );
        }
        Ok(release)
    }

    async fn musicbrainz_json<T: DeserializeOwned>(&self, url: Url) -> Result<Option<T>> {
        self.http
            .get(url, METADATA_BYTES, Service::MusicBrainz)
            .await
            .context("MusicBrainz request failed")?
            .map(|body| serde_json::from_slice(&body).context("invalid MusicBrainz response"))
            .transpose()
    }
}

fn recording_query(criteria: &MatchCriteria<'_>) -> String {
    if let Some(id) = criteria.recording_id {
        return format!("rid:{id}");
    }
    let mut terms = Vec::new();
    for (field, value) in [
        ("recording", criteria.title),
        ("artist", criteria.artist),
        ("release", criteria.album),
    ] {
        if let Some(value) = value {
            terms.push(format!("{field}:\"{}\"", escape_query(value)));
        }
    }
    terms.join(" AND ")
}

fn escape_query(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '"') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[derive(Deserialize)]
struct RecordingSearch {
    count: usize,
    offset: Option<usize>,
    recordings: Vec<Recording>,
}

#[derive(Deserialize, Serialize)]
struct ReleaseSummary {
    #[serde(deserialize_with = "deserialize_id", serialize_with = "serialize_id")]
    id: Uuid,
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ReleaseBrowse {
    release_count: usize,
    release_offset: usize,
    releases: Vec<ReleaseSummary>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Recording {
    #[serde(deserialize_with = "deserialize_id", serialize_with = "serialize_id")]
    id: Uuid,
    title: String,
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<ArtistCredit>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Release {
    #[serde(deserialize_with = "deserialize_id", serialize_with = "serialize_id")]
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

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct LabelInfo {
    catalog_number: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Medium {
    position: Option<u32>,
    format: Option<String>,
    track_count: Option<usize>,
    tracks: Option<Vec<Track>>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Track {
    position: u32,
    title: String,
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<ArtistCredit>,
    recording: Recording,
}

#[derive(Deserialize, Serialize)]
struct ArtistCredit {
    name: String,
    #[serde(default)]
    joinphrase: String,
}

fn artist_name(credits: &[ArtistCredit]) -> Option<String> {
    let name = credits
        .iter()
        .flat_map(|credit| [credit.name.as_str(), credit.joinphrase.as_str()])
        .collect::<String>();
    text(&name).map(str::to_owned)
}

fn deserialize_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
    let id = std::borrow::Cow::<str>::deserialize(deserializer)?;
    let id = Uuid::parse_str(&id).map_err(D::Error::custom)?;
    if id.is_nil() {
        return Err(D::Error::custom("nil MusicBrainz ID"));
    }
    Ok(id)
}

fn serialize_id<S: Serializer>(id: &Uuid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(id)
}

fn valid_metadata(value: &str) -> bool {
    (value.trim().is_empty() || metadata_text(value).is_some())
        && !value.chars().any(char::is_control)
}

fn valid_title(value: &str) -> bool {
    !value.trim().is_empty() && valid_metadata(value)
}

fn valid_credits(credits: &[ArtistCredit]) -> bool {
    credits
        .iter()
        .all(|credit| valid_title(&credit.name) && valid_metadata(&credit.joinphrase))
        && artist_name(credits).is_none_or(|name| valid_metadata(&name))
}

fn valid_date(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return true;
    }
    let full_date = match value.len() {
        4 => format!("{value}-01-01"),
        7 => format!("{value}-01"),
        10 => value.to_owned(),
        _ => return false,
    };
    !full_date.starts_with("0000-")
        && full_date
            .parse::<Date>()
            .is_ok_and(|date| date.to_string() == full_date)
}

pub(super) struct TrackMatch {
    pub release_id: Uuid,
    pub table: Option<TrackTable>,
    pub grade: TrackGrade,
    pub duration_ms: Option<u64>,
    pub tags: TagValues,
}

impl Release {
    fn track_table(&self) -> Option<TrackTable> {
        TrackTable::from_rows(self.media.as_ref()?.iter().flat_map(|medium| {
            medium.tracks.iter().flatten().map(move |track| {
                let title = text(&track.title).or_else(|| text(&track.recording.title));
                let credit = artist_name(&track.artist_credit)
                    .or_else(|| artist_name(&track.recording.artist_credit));
                (
                    medium.position,
                    Some(track.position),
                    title,
                    credit.as_deref().map(normalized_artist),
                )
            })
        }))
    }

    fn require_tagging_tracks(&self) -> Result<()> {
        ensure!(
            self.complete_tracks() && valid_title(&self.title),
            "invalid MusicBrainz response: incomplete release or invalid track positions"
        );
        Ok(())
    }

    fn cacheable(&self) -> bool {
        let Some(media) = &self.media else {
            return false;
        };
        valid_title(&self.title)
            && self
                .date
                .as_deref()
                .is_none_or(|date| valid_metadata(date) && valid_date(date))
            && self.country.as_deref().is_none_or(valid_metadata)
            && valid_credits(&self.artist_credit)
            && self
                .label_info
                .iter()
                .all(|label| label.catalog_number.as_deref().is_none_or(valid_metadata))
            && self.complete_tracks()
            && media
                .iter()
                .flat_map(|medium| medium.tracks.iter().flatten())
                .nth(MAX_RELEASE_TRACKS)
                .is_none()
            && media.iter().all(|medium| {
                medium.format.as_deref().is_none_or(valid_metadata)
                    && medium.tracks.iter().flatten().all(Track::cacheable)
            })
    }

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
                        && tracks
                            .iter()
                            .all(|track| track.position > 0 && positions.insert(track.position))
                })
        })
    }

    fn matching_tracks(
        &self,
        criteria: &MatchCriteria<'_>,
        expected: Option<&BTreeMap<Uuid, &Recording>>,
    ) -> Vec<TrackMatch> {
        if !criteria.matches_album(&self.title) {
            return Vec::new();
        }

        let mut matches = Vec::new();
        for medium in self.media.iter().flatten() {
            for track in medium.tracks.iter().flatten() {
                if let Some(track_match) = medium
                    .position
                    .and_then(|disc| self.match_track(disc, track, criteria, expected))
                {
                    matches.push(track_match);
                }
            }
        }

        // With both known IDs, the stored position may distinguish two appearances
        // of the same recording. A stale position cannot override a unique ID pair.
        if criteria.recording_id.is_some() && criteria.release_id.is_some() && matches.len() > 1 {
            matches.retain(|candidate| {
                criteria
                    .track
                    .is_none_or(|track| candidate.tags.track == Some(track))
                    && criteria
                        .disc
                        .is_none_or(|disc| candidate.tags.disc == Some(disc))
            });
        }
        if !matches.is_empty() {
            let table = self.track_table();
            for candidate in &mut matches {
                candidate.table.clone_from(&table);
            }
        }
        matches
    }

    fn match_track(
        &self,
        disc: u32,
        track: &Track,
        criteria: &MatchCriteria<'_>,
        expected: Option<&BTreeMap<Uuid, &Recording>>,
    ) -> Option<TrackMatch> {
        let recording = &track.recording;
        if criteria.recording_id.is_some_and(|id| recording.id != id) {
            return None;
        }
        let search_recording = match expected {
            Some(expected) => Some(*expected.get(&recording.id)?),
            None => None,
        };
        let title = text(&track.title).or_else(|| text(&recording.title))?;
        let artist = artist_name(&track.artist_credit)
            .or_else(|| artist_name(&recording.artist_credit))
            .or_else(|| {
                search_recording.and_then(|candidate| artist_name(&candidate.artist_credit))
            });
        let duration_ms = [
            track.length,
            recording.length,
            search_recording.and_then(|r| r.length),
        ]
        .into_iter()
        .flatten()
        .find(|&duration| duration > 0);
        let tags = TagValues {
            title: Some(title.to_owned()),
            artist,
            album: text(&self.title).map(str::to_owned),
            album_artist: artist_name(&self.artist_credit),
            date: self.date.as_deref().and_then(text).map(str::to_owned),
            recording_id: Some(recording.id.to_string()),
            release_id: Some(self.id.to_string()),
            track: Some(track.position),
            disc: Some(disc),
            ..Default::default()
        };
        let grade = criteria.grade(
            &tags,
            duration_ms,
            criteria.release_id.is_some(),
            criteria.recording_id.is_some(),
        )?;
        Some(TrackMatch {
            release_id: self.id,
            table: None,
            duration_ms,
            tags,
            grade,
        })
    }
}

impl Track {
    fn cacheable(&self) -> bool {
        self.position > 0
            && valid_metadata(&self.title)
            && valid_metadata(&self.recording.title)
            && (valid_title(&self.title) || valid_title(&self.recording.title))
            && valid_credits(&self.artist_credit)
            && valid_credits(&self.recording.artist_credit)
    }
}
