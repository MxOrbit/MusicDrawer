use std::collections::{BTreeMap, HashSet};

use anyhow::Result;
use jiff::civil::Date;
use uuid::Uuid;

use crate::domain::{
    media::Media,
    refinement::{Catalog, EditableTags, ReleaseDetail, ReleaseSummary},
    tagging::{MatchMode, text},
};

use super::super::association_used;
use super::{MAX_RELEASE_TRACKS, Providers, search_query};

const MAX_EDITION_LOOKUPS: usize = 8;

pub(crate) struct AlbumDateMatch {
    pub album_id: String,
    pub date: Option<String>,
}

enum EditionMatch {
    Confirmed(ReleaseSummary),
    Different,
    Uncertain,
}

struct AlbumEvidence<'a> {
    title: &'a str,
    artist: Option<&'a str>,
    tracks: &'a [Media],
}

impl Providers {
    // Hints are distinct provider release IDs. The value marks IDs from
    // persisted associations for lookup diagnostics.
    pub(crate) async fn album_release_date(
        &self,
        source: Catalog,
        album: &str,
        album_artist: Option<&str>,
        tracks: &[Media],
        verified_id: Option<&str>,
        hints: &BTreeMap<String, bool>,
    ) -> Result<Option<AlbumDateMatch>> {
        let Ok(title) = search_query(album) else {
            return Ok(None);
        };
        let evidence = AlbumEvidence {
            title,
            artist: album_artist.and_then(text),
            tracks,
        };
        if hints.len() > MAX_EDITION_LOOKUPS {
            return Ok(None);
        }

        let mut prior = None;
        let mut matched = None;
        let mut uncertain = false;
        for (id, associated) in hints {
            if *associated {
                association_used();
            }
            // A single ID already backed by every member can identify a release
            // with partial provider metadata. Competing IDs need full track evidence.
            let trusted = hints.len() == 1 && verified_id == Some(id.as_str());
            match self
                .check_album_edition(source, id, &evidence, trusted)
                .await?
            {
                EditionMatch::Confirmed(release) => {
                    if matched.replace(release).is_some() {
                        return Ok(None);
                    }
                }
                EditionMatch::Different => prior = Some((id.as_str(), false)),
                EditionMatch::Uncertain => {
                    prior = Some((id.as_str(), true));
                    uncertain = true;
                }
            }
        }
        if hints.len() > 1 || matched.is_some() {
            return Ok(match_result(matched.filter(|_| !uncertain)));
        }

        if !evidence.can_match_tracks() {
            return Ok(None);
        }
        let releases = if source == Catalog::Musicbrainz {
            self.musicbrainz_date_search(title).await?
        } else {
            self.complete_album_search(source, title).await?
        };
        let Some(releases) = releases else {
            return Ok(None);
        };
        let editions = releases
            .into_iter()
            .filter(|release| MatchMode::Strict.same_text(title, &release.title))
            .collect::<Vec<_>>();
        if editions.len() > MAX_EDITION_LOOKUPS {
            return Ok(None);
        }

        for edition in editions {
            // Revalidation already tried this ID, even on cache bypass.
            if let Some((id, uncertain)) = prior
                && id == edition.id
            {
                if uncertain {
                    return Ok(None);
                }
                continue;
            }
            match self
                .check_album_edition(source, &edition.id, &evidence, false)
                .await?
            {
                EditionMatch::Different => {}
                EditionMatch::Uncertain => return Ok(None),
                EditionMatch::Confirmed(release) => {
                    if matched.replace(release).is_some() {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(match_result(matched))
    }

    async fn check_album_edition(
        &self,
        source: Catalog,
        id: &str,
        evidence: &AlbumEvidence<'_>,
        trusted: bool,
    ) -> Result<EditionMatch> {
        let detail = if source == Catalog::Musicbrainz && !trusted {
            self.musicbrainz_date_detail(Uuid::parse_str(id)?).await?
        } else {
            self.release_detail(source, id).await?
        };
        let Some(detail) = detail else {
            return Ok(EditionMatch::Uncertain);
        };
        Ok(evidence.check(detail, source, id, trusted))
    }
}

impl AlbumEvidence<'_> {
    fn can_match_tracks(&self) -> bool {
        !self.tracks.is_empty()
            && self.tracks.len() <= MAX_RELEASE_TRACKS
            && self
                .tracks
                .iter()
                .all(|track| track.title.as_deref().and_then(text).is_some())
            && (self.tracks.len() > 1
                || self.artist.is_some()
                || self.tracks[0].artist.as_deref().and_then(text).is_some())
    }

    fn check(
        &self,
        detail: ReleaseDetail,
        source: Catalog,
        id: &str,
        trusted: bool,
    ) -> EditionMatch {
        let mode = MatchMode::Strict;
        if detail.release.id != id || detail.release.source != source {
            return EditionMatch::Uncertain;
        }
        if !mode.same_text(self.title, &detail.release.title) {
            return EditionMatch::Different;
        }
        if trusted {
            return EditionMatch::Confirmed(detail.release);
        }
        let artist = detail.release.artist.as_deref().and_then(text);
        if self
            .artist
            .zip(artist)
            .is_some_and(|(local, remote)| !mode.same_text(local, remote))
        {
            return EditionMatch::Different;
        }
        if !self.can_match_tracks() {
            return EditionMatch::Uncertain;
        }
        match matching_tracks(self.tracks, &detail.tracks) {
            Some(false) => EditionMatch::Different,
            Some(true) if self.artist.is_none() || artist.is_some() => {
                EditionMatch::Confirmed(detail.release)
            }
            _ => EditionMatch::Uncertain,
        }
    }
}

fn match_result(matched: Option<ReleaseSummary>) -> Option<AlbumDateMatch> {
    let release = matched?;
    let date = release_date(release.date.as_deref());
    Some(AlbumDateMatch {
        album_id: release.id,
        date,
    })
}

// None means a plausible edition could not be confirmed or excluded.
fn matching_tracks(local: &[Media], remote: &[EditableTags]) -> Option<bool> {
    if remote.is_empty() {
        return None;
    }
    if local.len() != remote.len() {
        return Some(false);
    }
    let mode = MatchMode::Strict;
    let mut used = HashSet::new();
    for track in local {
        let title = track.title.as_deref()?;
        let artist = track.artist.as_deref().and_then(text);
        let mut candidates = remote.iter().enumerate().filter(|(_, candidate)| {
            track.track.zip(candidate.track).is_none_or(|(a, b)| a == b)
                && track.disc.zip(candidate.disc).is_none_or(|(a, b)| a == b)
                && candidate
                    .title
                    .as_deref()
                    .and_then(text)
                    .is_none_or(|name| mode.same_text(title, name))
                && artist
                    .zip(candidate.artist.as_deref().and_then(text))
                    .is_none_or(|(a, b)| mode.same_text(a, b))
        });
        let Some((index, candidate)) = candidates.next() else {
            return Some(false);
        };
        if candidates.next().is_some()
            || !used.insert(index)
            || candidate.title.as_deref().and_then(text).is_none()
            || artist.is_some() && candidate.artist.as_deref().and_then(text).is_none()
            || track.track.is_some() && candidate.track.is_none()
            || track.disc.is_some() && candidate.disc.is_none()
        {
            return None;
        }
    }
    Some(true)
}

fn release_date(date: Option<&str>) -> Option<String> {
    let date = date?.trim();
    if date.get(..4)? == "0000" {
        return None;
    }
    let valid = match date.len() {
        4 => date.bytes().all(|byte| byte.is_ascii_digit()),
        7 => valid_full_date(&format!("{date}-01")),
        10 => valid_full_date(date),
        _ => false,
    };
    valid.then(|| date.to_owned())
}

fn valid_full_date(date: &str) -> bool {
    date.parse::<Date>()
        .is_ok_and(|parsed| parsed.to_string() == date)
}
