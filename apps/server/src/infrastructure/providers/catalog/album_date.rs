use std::collections::HashSet;

use anyhow::Result;
use jiff::civil::Date;
use uuid::Uuid;

use crate::domain::{
    media::Media,
    refinement::{Catalog, EditableTags, ReleaseSummary},
    tagging::{MatchMode, text},
};

use super::{MAX_RELEASE_TRACKS, Providers, search_query};

const MAX_EDITION_LOOKUPS: usize = 8;

impl Providers {
    pub(crate) async fn album_release_date(
        &self,
        source: Catalog,
        release_id: Option<Uuid>,
        album: &str,
        album_artist: Option<&str>,
        tracks: &[Media],
    ) -> Result<Option<String>> {
        let Ok(album) = search_query(album) else {
            return Ok(None);
        };
        let mode = MatchMode::Strict;
        if source == Catalog::Musicbrainz
            && let Some(id) = release_id
        {
            if id.is_nil() {
                return Ok(None);
            }
            let detail = self.musicbrainz_detail(id).await?;
            return Ok(detail
                .filter(|detail| mode.same_text(album, &detail.release.title))
                .and_then(|detail| release_date(detail.release)));
        }

        let album_artist = album_artist.and_then(text);
        if tracks.is_empty()
            || tracks.len() > MAX_RELEASE_TRACKS
            || tracks
                .iter()
                .any(|track| track.title.as_deref().and_then(text).is_none())
            || (tracks.len() == 1
                && album_artist.is_none()
                && tracks[0].artist.as_deref().and_then(text).is_none())
        {
            return Ok(None);
        }
        let releases = if source == Catalog::Musicbrainz {
            self.musicbrainz_date_search(album).await?
        } else {
            self.complete_album_search(source, album).await?
        };
        let Some(releases) = releases else {
            return Ok(None);
        };
        let editions: Vec<_> = releases
            .into_iter()
            .filter(|release| mode.same_text(album, &release.title))
            .collect();
        if editions.len() > MAX_EDITION_LOOKUPS {
            return Ok(None);
        }

        let mut matched = None;
        for edition in editions {
            let detail = if source == Catalog::Musicbrainz {
                self.musicbrainz_date_detail(Uuid::parse_str(&edition.id)?)
                    .await?
            } else {
                self.release_detail(source, &edition.id).await?
            };
            let Some(detail) = detail.filter(|detail| {
                detail.release.id == edition.id
                    && detail.release.source == source
                    && mode.same_text(album, &detail.release.title)
            }) else {
                return Ok(None);
            };
            let artist = detail.release.artist.as_deref().and_then(text);
            if album_artist
                .zip(artist)
                .is_some_and(|(local, remote)| !mode.same_text(local, remote))
            {
                continue;
            }
            match matching_tracks(tracks, &detail.tracks) {
                Some(false) => continue,
                None => return Ok(None),
                Some(true) => {}
            }
            if (album_artist.is_some() && artist.is_none())
                || (tracks.len() == 1
                    && album_artist.is_none()
                    && detail.tracks[0].artist.as_deref().and_then(text).is_none())
                || matched.is_some()
            {
                return Ok(None);
            }
            matched = Some(detail.release);
        }
        Ok(matched.and_then(release_date))
    }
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
            || track.track.is_some() && candidate.track.is_none()
            || track.disc.is_some() && candidate.disc.is_none()
        {
            return None;
        }
    }
    Some(true)
}

fn release_date(release: ReleaseSummary) -> Option<String> {
    let date = release.date?;
    let date = date.trim();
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
