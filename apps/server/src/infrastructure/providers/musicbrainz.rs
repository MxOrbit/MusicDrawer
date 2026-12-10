use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, Error},
};
use uuid::Uuid;

use crate::domain::tagging::{
    AMBIGUOUS_MATCH, MatchCriteria, NO_MATCH, TagValues, text, unique_candidate,
};

use super::{Providers, http::Service};

mod catalog;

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
            let Some(release) = self.release(release_id).await? else {
                return Ok(Err(NO_MATCH));
            };
            return Ok(unique_candidate(
                release.matching_tracks(criteria, None).into_iter(),
            ));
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
        for recording in recordings {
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

        let mut matches = Vec::new();
        for (id, expected) in releases {
            let release = self
                .release(id)
                .await?
                .context("MusicBrainz release from recording search returned HTTP 404")?;
            matches.extend(release.matching_tracks(criteria, Some(&expected)));
            if matches.len() > 1 {
                return Ok(Err(AMBIGUOUS_MATCH));
            }
        }
        Ok(unique_candidate(matches.into_iter()))
    }

    async fn browse_releases(&self, recording_id: Uuid) -> Result<Option<Vec<ReleaseSummary>>> {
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

    async fn release(&self, release_id: Uuid) -> Result<Option<Release>> {
        let mut url = self
            .musicbrainz
            .join(&format!("/ws/2/release/{release_id}"))?;
        url.query_pairs_mut()
            .append_pair("inc", "recordings+artist-credits")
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

#[derive(Deserialize)]
struct ReleaseSummary {
    #[serde(deserialize_with = "deserialize_id")]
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

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Recording {
    #[serde(deserialize_with = "deserialize_id")]
    id: Uuid,
    title: String,
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<ArtistCredit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Release {
    #[serde(deserialize_with = "deserialize_id")]
    id: Uuid,
    title: String,
    date: Option<String>,
    #[serde(default)]
    artist_credit: Vec<ArtistCredit>,
    media: Vec<Medium>,
}

#[derive(Deserialize)]
struct Medium {
    position: u32,
    tracks: Vec<Track>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Track {
    position: u32,
    title: String,
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<ArtistCredit>,
    recording: Recording,
}

#[derive(Deserialize)]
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

pub(super) struct TrackMatch {
    pub release_id: Uuid,
    pub duration_ms: Option<u64>,
    pub tags: TagValues,
}

impl Release {
    fn matching_tracks(
        &self,
        criteria: &MatchCriteria<'_>,
        expected: Option<&BTreeMap<Uuid, &Recording>>,
    ) -> Vec<TrackMatch> {
        if !criteria.matches_album(&self.title) {
            return Vec::new();
        }

        let mut matches = Vec::new();
        for medium in &self.media {
            for track in &medium.tracks {
                if let Some(track_match) =
                    self.match_track(medium.position, track, criteria, expected)
                {
                    matches.push(track_match);
                }
            }
        }

        // With both known IDs, the stored position may distinguish two appearances
        // of the same recording. A stale position cannot override a unique ID pair.
        if criteria.recording_id.is_some()
            && criteria.release_id.is_some()
            && let Some(track) = criteria.track
            && matches
                .iter()
                .any(|candidate| candidate.tags.track == Some(track))
        {
            matches.retain(|candidate| candidate.tags.track == Some(track));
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
        if disc == 0 || track.position == 0 || !criteria.matches_track(track.position) {
            return None;
        }
        let recording = &track.recording;
        let search_recording = match expected {
            Some(expected) => Some(*expected.get(&recording.id)?),
            None => None,
        };
        let title = text(&track.title).or_else(|| text(&recording.title))?;
        let recording_artist = artist_name(&recording.artist_credit);
        let artist = artist_name(&track.artist_credit)
            .or_else(|| recording_artist.clone())
            .or_else(|| {
                search_recording.and_then(|candidate| artist_name(&candidate.artist_credit))
            });
        if expected.is_none()
            && !criteria.matches_recording(recording.id, title, artist.as_deref())
            && !criteria.matches_recording(
                recording.id,
                &recording.title,
                recording_artist.as_deref(),
            )
        {
            return None;
        }

        let duration_ms = [
            track.length,
            recording.length,
            search_recording.and_then(|r| r.length),
        ]
        .into_iter()
        .flatten()
        .find(|&duration| duration > 0);
        if !criteria.matches_duration(duration_ms)
            || (duration_ms.is_none() && criteria.requires_track_duration())
        {
            return None;
        }

        Some(TrackMatch {
            release_id: self.id,
            duration_ms,
            tags: TagValues {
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
            },
        })
    }
}
