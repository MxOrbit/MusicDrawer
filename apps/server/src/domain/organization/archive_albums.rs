use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::domain::refinement::Catalog;

use super::albums::{AlbumTags, join, valid_directory};
use super::release::{
    ReleaseConflict, ReleaseEvidence, ReleaseEvidenceError, ReleaseIdentity, normalized_artist,
    normalized_date, release_evidence,
};
use super::{
    MAX_COMPONENT_BYTES, MAX_PATH_BYTES, Part, parse, relative_component, sanitize, trim_component,
    unsafe_component_char,
};

const ALBUM_DATE_ARTIST: &str = "{album} ({date}) - {album_artist}";

pub(super) fn default_catalogs() -> Vec<Catalog> {
    vec![Catalog::Musicbrainz]
}

pub(super) fn default_directory_template() -> String {
    "{album_artist}/{album}".into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveReleaseTrack {
    release: ReleaseIdentity,
    pub(crate) slot: usize,
    disc: Option<u32>,
    disc_total: Option<u32>,
    track: Option<u32>,
    artist_ambiguous: bool,
    date_ambiguous: bool,
}

impl ArchiveReleaseTrack {
    fn from_slot(
        tags: &AlbumTags,
        slot: usize,
        selected: ReleaseEvidence,
    ) -> Result<Self, ArchiveReleaseTrackError> {
        if selected.ambiguous_identity() {
            return Err(ArchiveReleaseTrackError::Skipped(AMBIGUOUS));
        }
        let position = |values: &[Option<u32>]| {
            let value = match values {
                [value] if slot == 0 => *value,
                values if values.len() == tags.albums.len() => values[slot],
                [first, others @ ..]
                    if tags.albums.len() == 1 && others.iter().all(|other| other == first) =>
                {
                    *first
                }
                _ => None,
            };
            value.filter(|number| *number > 0)
        };
        Ok(Self {
            release: selected.identity,
            slot,
            disc: position(&tags.discs),
            disc_total: position(&tags.disc_totals),
            track: position(&tags.tracks),
            artist_ambiguous: selected.artist_ambiguous,
            date_ambiguous: selected.date_ambiguous,
        })
    }

    pub fn release(&self) -> &ReleaseIdentity {
        &self.release
    }

    pub fn slot(&self) -> usize {
        self.slot
    }

    pub fn disc(&self) -> Option<u32> {
        self.disc
    }

    #[cfg(test)]
    pub(crate) fn disc_total(&self) -> Option<u32> {
        self.disc_total
    }

    pub fn track(&self) -> Option<u32> {
        self.track
    }

    pub fn multi_disc(&self) -> bool {
        self.disc > Some(1) || self.disc_total > Some(1)
    }

    pub(crate) fn release_id(&self) -> Option<Uuid> {
        self.release.mbid()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ArchiveReleaseTrackError {
    Missing(Vec<String>),
    Skipped(&'static str),
}

const AMBIGUOUS: &str = "album_metadata_ambiguous";
const INVALID_NAME: &str = "invalid_filename";

pub(super) fn parse_template<'a>(
    destination: &str,
    template: &'a str,
) -> Option<Vec<Vec<Part<'a>>>> {
    if !valid_directory(destination) {
        return None;
    }
    let mut minimum_bytes = destination.len();
    template
        .split('/')
        .map(|component| {
            if component.chars().any(unsafe_component_char) {
                return None;
            }
            let parts = parse(component, |field| {
                matches!(field, "album" | "album_artist" | "date")
            })?;
            let shortest = parts
                .iter()
                .map(|part| match part {
                    Part::Literal(literal) => *literal,
                    Part::Field(_) => "x",
                })
                .collect::<String>();
            let shortest = trim_component(&shortest);
            if !relative_component(shortest) {
                return None;
            }
            minimum_bytes += usize::from(minimum_bytes > 0) + shortest.len();
            (minimum_bytes <= MAX_PATH_BYTES).then_some(parts)
        })
        .collect()
}

fn disc_directory(component: &str) -> bool {
    if component.eq_ignore_ascii_case("Unknown Disc") {
        return true;
    }
    ["cd", "disc", "disk"].iter().any(|prefix| {
        let Some((label, number)) = component.split_at_checked(prefix.len()) else {
            return false;
        };
        let number = number.trim_start_matches(' ');
        label.eq_ignore_ascii_case(prefix)
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && number.bytes().any(|byte| byte != b'0')
    })
}

/// Finds the album root of a discovered root-relative audio path.
pub fn album_root_for(path: &str) -> String {
    let Some((directory, _)) = path.rsplit_once('/') else {
        return String::new();
    };
    let (parent, basename) = directory.rsplit_once('/').unwrap_or(("", directory));
    if disc_directory(basename) {
        parent.into()
    } else {
        directory.into()
    }
}

/// Copies retain every original album tag. A folder can select a secondary
/// release only if that release is still present in the file's native tags.
pub fn archive_release_track(
    path: &str,
    tags: &AlbumTags,
    registered_release: Option<&str>,
) -> Result<ArchiveReleaseTrack, ArchiveReleaseTrackError> {
    if !path.split('/').all(relative_component) {
        return Err(ArchiveReleaseTrackError::Skipped(INVALID_NAME));
    }
    let evidence = release_evidence(tags).map_err(release_error)?;
    let index = registered_release
        .and_then(|key| {
            evidence
                .iter()
                .position(|entry| entry.identity.key() == key)
        })
        .unwrap_or(0);
    let selected = evidence
        .into_iter()
        .nth(index)
        .expect("at least one verified album");
    ArchiveReleaseTrack::from_slot(tags, index, selected)
}

fn release_error(error: ReleaseEvidenceError) -> ArchiveReleaseTrackError {
    match error {
        ReleaseEvidenceError::MissingAlbum => {
            ArchiveReleaseTrackError::Missing(vec!["album".into()])
        }
        ReleaseEvidenceError::Ambiguous => ArchiveReleaseTrackError::Skipped(AMBIGUOUS),
    }
}

pub fn music_releases(
    tags: &AlbumTags,
) -> Result<Vec<ArchiveReleaseTrack>, ArchiveReleaseTrackError> {
    let mut keys = HashSet::new();
    release_evidence(tags)
        .map_err(release_error)?
        .into_iter()
        .enumerate()
        .filter(|(_, entry)| keys.insert(entry.identity.key()))
        .map(|(slot, entry)| ArchiveReleaseTrack::from_slot(tags, slot, entry))
        .collect()
}

fn album_date(tracks: &[ArchiveReleaseTrack]) -> Result<Option<&str>, ArchiveReleaseTrackError> {
    let mut known: Option<(&str, String)> = None;
    for track in tracks {
        if track.date_ambiguous {
            return Err(ArchiveReleaseTrackError::Skipped(AMBIGUOUS));
        }
        let Some(date) = track.release.date() else {
            continue;
        };
        let Some(normalized) = normalized_date(date) else {
            continue;
        };
        if let Some((_, precision)) = &known {
            let Some(order) = crate::domain::quality::date_precision(precision, &normalized) else {
                return Err(ArchiveReleaseTrackError::Skipped("album_mixed_releases"));
            };
            if !order.is_lt() {
                continue;
            }
        }
        known = Some((date, normalized));
    }
    Ok(known.map(|(value, _)| value))
}

fn album_artist(tracks: &[ArchiveReleaseTrack]) -> Result<Option<&str>, ()> {
    let mut artist = None;
    for track in tracks {
        if track.artist_ambiguous {
            return Err(());
        }
        if let Some(value) = track.release.album_artist() {
            let comparison = normalized_artist(value);
            match &artist {
                Some((_, known)) if *known != comparison => return Err(()),
                Some(_) => {}
                None => artist = Some((value, comparison)),
            }
        }
    }
    Ok(artist.map(|(artist, _)| artist))
}

pub(crate) struct ArchiveAlbum<'a> {
    pub title: &'a str,
    pub artist: Option<&'a str>,
    pub date: Option<&'a str>,
    pub release: ReleaseIdentity,
}

pub(crate) fn archive_album(
    tracks: &[ArchiveReleaseTrack],
) -> Result<ArchiveAlbum<'_>, ArchiveReleaseTrackError> {
    use ArchiveReleaseTrackError::Skipped;
    let first = tracks.first().ok_or(Skipped(INVALID_NAME))?;
    let compatibility = ReleaseIdentity::compatibility(tracks.iter().map(|track| &track.release));
    if compatibility == Err(ReleaseConflict::Metadata) {
        return Err(Skipped("album_mixed_releases"));
    }
    let release_id = tracks.iter().find_map(ArchiveReleaseTrack::release_id);
    let date = match album_date(tracks) {
        Err(error) if compatibility.is_err() => return Err(error),
        date => date.unwrap_or_default(),
    };
    let artist = album_artist(tracks).unwrap_or_default();
    Ok(ArchiveAlbum {
        title: first.release.title(),
        artist,
        date,
        release: first.release.summarize(release_id, artist, date),
    })
}

pub(super) fn album_directory(
    destination: &str,
    template: &str,
    custom: bool,
    title: &str,
    date: Option<&str>,
    artist: Option<&str>,
) -> Result<String, ArchiveReleaseTrackError> {
    use ArchiveReleaseTrackError::{Missing, Skipped};
    let mut values = HashMap::new();
    let artist = match template {
        _ if custom => artist,
        "{album_artist}/{album}" | "{album_artist}/{album} ({date})" => {
            Some(artist.unwrap_or("Various Artists"))
        }
        _ => artist,
    };
    let template = match (template, date, artist) {
        _ if custom => template,
        ("{album_artist}/{album} ({date})", None, _) => "{album_artist}/{album}",
        ("{album} ({date})", None, _) | (ALBUM_DATE_ARTIST, None, None) => "{album}",
        (ALBUM_DATE_ARTIST, Some(_), None) => "{album} ({date})",
        (ALBUM_DATE_ARTIST, None, Some(_)) => "{album} - {album_artist}",
        _ => template,
    };
    let Some(components) = parse_template(destination, template) else {
        return Err(Skipped(INVALID_NAME));
    };
    let mut missing = Vec::new();
    for part in components.iter().flatten() {
        let Part::Field(field) = *part else { continue };
        if values.contains_key(field) {
            continue;
        }
        let value = match field {
            "album" => Some(title),
            "album_artist" => artist,
            "date" => date,
            _ => unreachable!(),
        };
        let value = value.map(sanitize).unwrap_or_default();
        let value = trim_component(&value);
        if value.len() > MAX_COMPONENT_BYTES {
            return Err(Skipped(INVALID_NAME));
        }
        if value.is_empty() {
            missing.push(field.into());
        }
        values.insert(field, value.to_owned());
    }
    if !missing.is_empty() {
        return Err(Missing(missing));
    }

    let mut target = destination.to_owned();
    for parts in components {
        let component: String = parts
            .into_iter()
            .map(|part| match part {
                Part::Literal(literal) => literal,
                Part::Field(field) => values[field].as_str(),
            })
            .collect();
        let component = trim_component(&component);
        if !relative_component(component) {
            return Err(Skipped(INVALID_NAME));
        }
        target = join(&target, component);
        if target.len() > MAX_PATH_BYTES {
            return Err(Skipped(INVALID_NAME));
        }
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_flat_and_immediate_disc_paths_to_the_album_root() {
        for (path, expected) in [
            ("track.wav", ""),
            ("CD1/track.wav", ""),
            ("Albums/Summer/track.wav", "Albums/Summer"),
            ("Albums/Summer/CD1/track.wav", "Albums/Summer"),
            ("Albums/Summer/CD 01/track.wav", "Albums/Summer"),
            ("Albums/Summer/Disc 2/track.wav", "Albums/Summer"),
            ("Albums/Summer/dIsK02/track.wav", "Albums/Summer"),
            ("Albums/CD1/CD2/track.wav", "Albums/CD1"),
            ("Albums/CD1/Live/track.wav", "Albums/CD1/Live"),
            ("Albums/Discography/track.wav", "Albums/Discography"),
            ("Albums/CD0/track.wav", "Albums/CD0"),
            ("Albums/Disc 2 Bonus/track.wav", "Albums/Disc 2 Bonus"),
            ("Albums/碟２/track.wav", "Albums/碟２"),
        ] {
            assert_eq!(album_root_for(path), expected, "{path}");
        }
    }

    #[test]
    fn consensus_keeps_the_most_precise_compatible_date_independent_of_member_order() {
        let release_id = "5a271ed1-b8e4-4a9b-a568-5aa60f9c319a";
        let track = |date: &str| {
            let tags = AlbumTags {
                albums: vec!["Album".into()],
                album_artists: vec!["Artist".into()],
                release_dates: Some(vec![date.into()]),
                release_ids: vec![release_id.into()],
                ..Default::default()
            };
            music_releases(&tags).unwrap().remove(0)
        };
        for tracks in [
            [track("2001"), track("2001-03-06")],
            [track("2001-03-06"), track("2001")],
        ] {
            let album = archive_album(&tracks).unwrap();
            assert_eq!(album.release.key(), format!("mb:{release_id}"));
            assert_eq!(album.date, Some("2001-03-06"));
        }
    }
}
