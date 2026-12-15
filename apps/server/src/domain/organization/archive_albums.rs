use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::domain::{refinement::Catalog, tagging::MatchMode};

use super::albums::{AlbumTags, join, valid_directory};
use super::release::{
    ReleaseConflict, ReleaseEvidence, ReleaseEvidenceError, ReleaseIdentity, normalized_artist,
    normalized_date, release_evidence,
};
use super::{
    MAX_COMPONENT_BYTES, MAX_PATH_BYTES, Part, parse, relative_component, sanitize, trim_component,
    unsafe_component_char,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ArchiveAlbumsOptions {
    /// An existing directory relative to the music root. Empty selects the root.
    pub destination: String,
    /// Slash-separated directory components using album, album_artist, or date.
    #[serde(default = "default_directory_template")]
    #[schema(default = "{album_artist}/{album}")]
    pub directory_template: String,
    /// Look up missing album artist or release date when the folder template needs it.
    /// Lookup values are used for folder naming only. Defaults to true.
    #[serde(default = "default_lookup_release_date")]
    pub lookup_release_date: bool,
    /// Match strictly first. Defaults to strict matching only.
    #[serde(default)]
    pub match_mode: MatchMode,
    /// Catalogs in priority order for album information lookups.
    #[serde(default = "default_catalogs")]
    pub catalogs: Vec<Catalog>,
    /// Read valid source cache entries first. Defaults to true.
    #[serde(default = "default_prefer_cache")]
    pub prefer_cache: bool,
    /// Keep CUE file references in sync with final paths. Defaults to true.
    #[serde(default = "super::update_cue_by_default")]
    pub update_cue: bool,
    /// Best permanently removes lower-ranked ordinary attachments after verification.
    #[serde(default)]
    pub attachment_policy: super::AttachmentPolicy,
}

const ALBUM_DATE_ARTIST: &str = "{album} ({date}) - {album_artist}";

impl ArchiveAlbumsOptions {
    pub fn lookup_enabled(&self) -> bool {
        self.lookup_release_date
            && (self.directory_template.contains("{date}")
                || self.directory_template.contains("{album_artist}"))
    }
}

fn default_lookup_release_date() -> bool {
    true
}

fn default_prefer_cache() -> bool {
    true
}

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

    pub fn disc_total(&self) -> Option<u32> {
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

#[derive(Debug, PartialEq, Eq)]
pub enum ArchiveAlbumsTarget {
    Directory {
        path: String,
        release_key: String,
    },
    DateConflict {
        first: (usize, String),
        other: (usize, String),
    },
    /// One list per input member, in input order. Empty lists identify blocked peers.
    Missing(Vec<Vec<String>>),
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

/// Checks relative path and template syntax. The filesystem checks destination existence.
pub fn valid_archive_albums_options(options: &ArchiveAlbumsOptions) -> bool {
    parse_template(&options.destination, &options.directory_template).is_some()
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
                .position(|entry| entry.identity.matches_key(key))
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

fn album_date(tracks: &[ArchiveReleaseTrack]) -> Result<Option<&str>, ArchiveAlbumsTarget> {
    let mut known: Option<(usize, &str, String)> = None;
    for (index, track) in tracks.iter().enumerate() {
        if track.date_ambiguous {
            return Err(ArchiveAlbumsTarget::Skipped(AMBIGUOUS));
        }
        let Some(date) = track.release.date() else {
            continue;
        };
        let Some(normalized) = normalized_date(date) else {
            continue;
        };
        if let Some((first, other, precision)) = &known {
            let Some(order) = crate::domain::quality::date_precision(precision, &normalized) else {
                return Err(ArchiveAlbumsTarget::DateConflict {
                    first: (*first, (*other).into()),
                    other: (index, date.into()),
                });
            };
            if !order.is_lt() {
                continue;
            }
        }
        known = Some((index, date, normalized));
    }
    Ok(known.map(|(_, value, _)| value))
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
    track_count: usize,
    artist_ambiguous: bool,
}

pub(crate) fn archive_album<'a>(
    tracks: &'a [ArchiveReleaseTrack],
    options: &ArchiveAlbumsOptions,
) -> Result<ArchiveAlbum<'a>, ArchiveAlbumsTarget> {
    use ArchiveAlbumsTarget::Skipped;
    let first = tracks.first().ok_or(Skipped(INVALID_NAME))?;
    let compatibility = ReleaseIdentity::compatibility(tracks.iter().map(|track| &track.release));
    if compatibility == Err(ReleaseConflict::Metadata) {
        return Err(Skipped("album_mixed_releases"));
    }
    let release_id = tracks.iter().find_map(ArchiveReleaseTrack::release_id);
    let date = match album_date(tracks) {
        Err(error) if compatibility.is_err() || options.directory_template.contains("{date}") => {
            return Err(error);
        }
        date => date.unwrap_or_default(),
    };
    let artist = album_artist(tracks);
    let artist_ambiguous = artist.is_err();
    let artist = artist.unwrap_or_default();
    Ok(ArchiveAlbum {
        title: first.release.title(),
        artist,
        date,
        release: first.release.summarize(release_id, artist, date),
        track_count: tracks.len(),
        artist_ambiguous,
    })
}

/// Online values can fill gaps in the proposal without changing the local key.
pub(crate) fn archive_albums_target(
    album: &ArchiveAlbum<'_>,
    options: &ArchiveAlbumsOptions,
    naming_date: Option<&str>,
    naming_artist: Option<&str>,
) -> ArchiveAlbumsTarget {
    use ArchiveAlbumsTarget::{Directory, Missing, Skipped};
    let date = naming_date.or(album.date);
    let template = options.directory_template.as_str();
    let artist = album.artist.or(naming_artist);
    match album_directory(
        &options.destination,
        template,
        false,
        album.title,
        date,
        artist,
    ) {
        Ok(path) => Directory {
            path,
            release_key: album.release.key(),
        },
        Err(ArchiveReleaseTrackError::Missing(missing)) => {
            if album.artist_ambiguous && missing.iter().any(|field| field == "album_artist") {
                return Skipped(AMBIGUOUS);
            }
            Missing(vec![missing; album.track_count])
        }
        Err(ArchiveReleaseTrackError::Skipped(reason)) => Skipped(reason),
    }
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
    use crate::domain::media::Media;
    use crate::domain::organization::{
        GroupAlbumsOptions, GroupAlbumsTarget, ReleaseMode, group_album_targets,
    };
    use serde_json::{from_value, json};

    const FIRST: &str = "5a271ed1-b8e4-4a9b-a568-5aa60f9c319a";
    const SECOND: &str = "1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1";

    fn options() -> ArchiveAlbumsOptions {
        from_value(json!({"destination": "Archive"})).unwrap()
    }

    #[test]
    fn source_rules_round_trip_cache_preferences_with_legacy_defaults() {
        use crate::domain::sources::SourceConfig;
        use utoipa::PartialSchema;

        let schema = serde_json::to_value(ArchiveAlbumsOptions::schema()).unwrap();
        assert!(
            schema["required"]
                .as_array()
                .is_none_or(|fields| !fields.iter().any(|field| field == "prefer_cache"))
        );
        assert_eq!(schema["properties"]["prefer_cache"]["type"], "boolean");
        assert!(
            schema["properties"]["prefer_cache"]
                .get("default")
                .is_none()
        );

        for (tag_preference, archive_preference) in [
            (None, None),
            (Some(false), Some(true)),
            (Some(true), Some(false)),
        ] {
            let mut tagging = json!({});
            let mut archive_albums = json!({"destination": "Archive"});
            if let Some(prefer_cache) = tag_preference {
                tagging["prefer_cache"] = json!(prefer_cache);
            }
            if let Some(prefer_cache) = archive_preference {
                archive_albums["prefer_cache"] = json!(prefer_cache);
            }
            let config: SourceConfig = from_value(json!({
                "directory": "Inbox",
                "watch": true,
                "actions": [
                    {"on_discovery": true, "action": {"kind": "tag", "tagging": tagging}},
                    {"schedules": [{"time": "02:15"}], "action": {
                        "kind": "archive_albums", "archive_albums": archive_albums
                    }}
                ]
            }))
            .unwrap();
            let encoded = serde_json::to_value(&config).unwrap();
            assert_eq!(
                encoded["actions"][0]["action"]["tagging"]["prefer_cache"],
                tag_preference.unwrap_or(true)
            );
            assert_eq!(
                encoded["actions"][1]["action"]["archive_albums"]["prefer_cache"],
                archive_preference.unwrap_or(true)
            );
            assert_eq!(from_value::<SourceConfig>(encoded).unwrap(), config);
        }
    }

    fn tags(album: &str, artist: &str, date: &str, id: &str) -> AlbumTags {
        AlbumTags {
            albums: vec![album.into()],
            album_artists: vec![artist.into()],
            dates: vec![date.into()],
            release_dates: Some(vec![date.into()]),
            release_ids: vec![id.into()],
            ..Default::default()
        }
    }

    fn release(tags: &AlbumTags) -> Result<ArchiveReleaseTrack, ArchiveReleaseTrackError> {
        archive_release_track("Inbox/Original/CD 02/File.FLAC", tags, None)
    }

    fn archive_albums_target(
        tracks: &[ArchiveReleaseTrack],
        options: &ArchiveAlbumsOptions,
    ) -> ArchiveAlbumsTarget {
        match archive_album(tracks, options) {
            Ok(album) => super::archive_albums_target(&album, options, None, None),
            Err(reason) => reason,
        }
    }

    fn directory(path: &str, release_key: String) -> ArchiveAlbumsTarget {
        ArchiveAlbumsTarget::Directory {
            path: path.into(),
            release_key,
        }
    }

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
    fn validates_album_only_templates_and_safe_destinations() {
        let mut options = options();
        assert_eq!(options.directory_template, "{album_artist}/{album}");
        assert!(from_value::<ArchiveAlbumsOptions>(json!({})).is_err());
        options.destination.clear();
        assert!(valid_archive_albums_options(&options));
        for template in [
            "",
            "…/{title}",
            "{track}",
            "Disc {disc}",
            "{artist}",
            "../{album}",
            "{album}//{date}",
            "/{date}",
            "{album}/",
            "A:B",
            "{album}\\{date}",
            "{{album}}",
        ] {
            options.directory_template = template.into();
            assert!(!valid_archive_albums_options(&options), "{template:?}");
        }
        options.directory_template = "{date}/{album_artist} - {album}".into();
        options.destination = "../Music".into();
        assert!(!valid_archive_albums_options(&options));
    }

    #[test]
    fn shares_musicbrainz_and_fallback_identities_with_grouping() {
        for tags in [
            tags("Album", "Artist", "2001", &FIRST.to_uppercase()),
            tags("Album", "Artist", "2001", "invalid"),
        ] {
            let GroupAlbumsTarget::Targets { primary, .. } = group_album_targets(
                "Album/Track.FLAC",
                &Media::default(),
                &tags,
                &GroupAlbumsOptions {
                    destination: "Archive".into(),
                    release_mode: ReleaseMode::First,
                    additional_directory: None,
                    update_cue: true,
                    attachment_policy: Default::default(),
                },
            ) else {
                panic!("expected grouping target")
            };
            assert_eq!(
                archive_albums_target(&[release(&tags).unwrap()], &options()),
                directory("Archive/Artist/Album", primary.release_key.unwrap()),
            );
        }

        let mut tags = tags("Album", "Artist", "2001", FIRST);
        tags.albums.push("Collection".into());
        tags.release_ids.push(SECOND.into());
        let secondary =
            archive_release_track("Album/Track.FLAC", &tags, Some(&format!("mb:{SECOND}")))
                .unwrap();
        assert_eq!(
            secondary.release_id(),
            Some(Uuid::parse_str(SECOND).unwrap())
        );
        assert_eq!(
            archive_albums_target(&[release(&tags).unwrap()], &options()),
            directory("Archive/Artist/Album", format!("mb:{FIRST}")),
        );
        tags.albums.pop();
        assert_eq!(
            release(&tags),
            Err(ArchiveReleaseTrackError::Skipped(AMBIGUOUS))
        );
        tags.albums.clear();
        assert_eq!(
            release(&tags),
            Err(ArchiveReleaseTrackError::Missing(vec!["album".into()]))
        );
    }

    #[test]
    fn requires_single_release_evidence_before_rendering() {
        let first = release(&tags("A/B", "Artist", "2001", "")).unwrap();
        let second = release(&tags("A_B", "Artist", "2001", "")).unwrap();
        assert_eq!(
            archive_albums_target(&[first, second], &options()),
            ArchiveAlbumsTarget::Skipped("album_mixed_releases")
        );

        let first = release(&tags("Album", "Artist", "2001", FIRST)).unwrap();
        let second = release(&tags("Album", "Artist", "2001", SECOND)).unwrap();
        assert_eq!(
            archive_albums_target(&[first, second], &options()),
            ArchiveAlbumsTarget::Skipped("album_mixed_releases")
        );
    }

    #[test]
    fn dated_presets_use_one_release_key_regardless_of_which_track_has_a_date() {
        let mut options = options();
        options.directory_template = "{album} ({date})".into();
        for (id, key) in [
            (FIRST, format!("mb:{FIRST}")),
            (
                "",
                release(&tags("Album", "Artist", "2001", ""))
                    .unwrap()
                    .release
                    .key(),
            ),
        ] {
            let mut tracks = [
                release(&tags("Album", "Artist", " ", id)).unwrap(),
                release(&tags("Album", "Artist", "2001", id)).unwrap(),
            ];
            let expected = directory("Archive/Album (2001)", key);
            assert_eq!(archive_albums_target(&tracks, &options), expected);
            tracks.reverse();
            assert_eq!(archive_albums_target(&tracks, &options), expected);
        }
    }

    #[test]
    fn album_artist_suffix_and_date_are_independent_of_track_metadata() {
        let options = ArchiveAlbumsOptions {
            directory_template: ALBUM_DATE_ARTIST.into(),
            ..options()
        };
        for (artist, date, expected) in [
            ("Album Artist", "2001", "Album (2001) - Album Artist"),
            ("Album Artist", "", "Album - Album Artist"),
            ("", "2001", "Album (2001)"),
            ("", "", "Album"),
        ] {
            let mut metadata = tags("Album", artist, date, "");
            metadata.track_artists = vec!["Performer".into()];
            metadata.dates = vec!["1989".into()];
            let track = archive_release_track("Inbox/Album/track.wav", &metadata, None).unwrap();
            let ArchiveAlbumsTarget::Directory { path, .. } =
                archive_albums_target(&[track], &options)
            else {
                panic!("expected {expected}");
            };
            assert_eq!(path, format!("Archive/{expected}"));
        }
    }

    #[test]
    fn optional_dates_do_not_merge_distinct_releases() {
        let mut options = options();
        options.directory_template = "{album_artist}/{album} ({date})".into();
        for (left, right) in [
            (
                tags("Album", "Artist", "", FIRST),
                tags("Album", "Artist", "2001", SECOND),
            ),
            (
                tags("Album", "Artist", "", ""),
                tags("Album", "Other", "2001", ""),
            ),
        ] {
            let tracks = [release(&left).unwrap(), release(&right).unwrap()];
            assert_eq!(
                archive_albums_target(&tracks, &options),
                ArchiveAlbumsTarget::Skipped("album_mixed_releases")
            );
        }
    }

    #[test]
    fn renders_sanitized_agreed_values_and_a_single_album_directory() {
        let tags = tags(" A/B ", "C:\\Performer", "2001/04", FIRST);
        let first = release(&tags).unwrap();
        let second = archive_release_track("Inbox/Original/CD1/Other.wav", &tags, None).unwrap();
        let mut options = options();
        options.directory_template = "{album_artist}/{album} [{date}]".into();
        assert_eq!(
            archive_albums_target(&[first, second], &options),
            directory("Archive/C__Performer/A_B [2001_04]", format!("mb:{FIRST}"))
        );
    }

    #[test]
    fn renders_custom_fields_from_consensus_and_reports_missing_required_fields() {
        let options = ArchiveAlbumsOptions {
            directory_template: "{date}/{album_artist}/{album} ({date})".into(),
            ..options()
        };
        let no_fields = || release(&tags("Album", "", "", FIRST)).unwrap();
        let known = release(&tags("Album", "Artist", "2001-06-07", FIRST)).unwrap();
        assert_eq!(
            archive_albums_target(&[no_fields(), known, no_fields()], &options),
            directory(
                "Archive/2001-06-07/Artist/Album (2001-06-07)",
                format!("mb:{FIRST}")
            )
        );
        assert_eq!(
            archive_albums_target(&[no_fields(), no_fields()], &options),
            ArchiveAlbumsTarget::Missing(vec![vec!["date".into(), "album_artist".into()]; 2])
        );
    }

    #[test]
    fn uses_local_artist_consensus_or_the_builtin_fallback() {
        let tracks = [
            release(&tags("Ａｌｂｕｍ", "Artist A / Artist B", "2001", FIRST)).unwrap(),
            release(&tags("Album", "artist a、artist b", "2001-06", "")).unwrap(),
            release(&tags(" Album ", "", "2001-06-07", "")).unwrap(),
        ];
        let options = ArchiveAlbumsOptions {
            directory_template: "{album_artist}/{album} ({date})".into(),
            ..options()
        };
        assert_eq!(
            archive_albums_target(&tracks, &options),
            directory(
                "Archive/Artist A _ Artist B/Ａｌｂｕｍ (2001-06-07)",
                format!("mb:{FIRST}")
            ),
        );

        let tracks = [
            release(&tags("Album", "Original", "2001", FIRST)).unwrap(),
            release(&tags("Retitled", "Other", "2001", FIRST)).unwrap(),
        ];
        let album = archive_album(&tracks, &options).unwrap();
        assert_eq!(album.artist, None);
        assert_eq!(album.date, Some("2001"));
        assert_eq!(album.release.date(), Some("2001"));
        assert!(album.release.usable());
        assert_eq!(
            archive_albums_target(&tracks, &options),
            directory(
                "Archive/Various Artists/Album (2001)",
                format!("mb:{FIRST}")
            )
        );
        let suffix = ArchiveAlbumsOptions {
            directory_template: ALBUM_DATE_ARTIST.into(),
            ..options
        };
        assert_eq!(
            archive_albums_target(&tracks, &suffix),
            directory("Archive/Album (2001)", format!("mb:{FIRST}"))
        );
        let custom = ArchiveAlbumsOptions {
            directory_template: "{album} [{album_artist}]".into(),
            ..suffix
        };
        assert_eq!(
            archive_albums_target(&tracks, &custom),
            ArchiveAlbumsTarget::Skipped(AMBIGUOUS)
        );
    }

    #[test]
    fn title_only_has_a_folder_proposal_but_no_release_identity_for_reuse() {
        let options = options();
        let title_only = || release(&tags("Greatest Hits", "", "", "")).unwrap();
        let tracks = [title_only()];
        let album = archive_album(&tracks, &options).unwrap();
        assert_eq!(album.artist, None);
        assert_eq!(album.date, None);
        assert!(!album.release.usable());
        assert!(!album.release.same_release(&album.release));
        assert_eq!(
            super::archive_albums_target(&album, &options, None, None),
            directory("Archive/Various Artists/Greatest Hits", album.release.key())
        );
        assert_eq!(
            archive_albums_target(&[title_only(), title_only()], &options),
            ArchiveAlbumsTarget::Skipped("album_mixed_releases")
        );

        let dated = [release(&tags("Greatest Hits", "", "2001", "")).unwrap()];
        let album = archive_album(&dated, &options).unwrap();
        assert_eq!(album.artist, None);
        assert_eq!(album.release.date(), Some("2001"));
        assert!(album.release.usable());
    }

    #[test]
    fn retains_diagnostics_for_conflicting_release_dates() {
        let tracks = [
            release(&tags("Album", "Artist", "2001", "")).unwrap(),
            release(&tags("Album", "Artist", "2001-06-07", "")).unwrap(),
            release(&tags("Album", "Artist", "", "")).unwrap(),
            release(&tags("Album", "Artist", "2001-06-08", "")).unwrap(),
        ];
        assert_eq!(
            archive_albums_target(&tracks, &options()),
            ArchiveAlbumsTarget::DateConflict {
                first: (1, "2001-06-07".into()),
                other: (3, "2001-06-08".into())
            }
        );
    }

    #[test]
    fn ambiguous_date_only_affects_templates_that_need_it_for_a_known_mbid() {
        let mut tags = tags("Album", "", "2001", FIRST);
        tags.release_dates.as_mut().unwrap().push("2002".into());
        let track = [release(&tags).unwrap()];
        let mut options = options();
        assert_eq!(
            archive_albums_target(&track, &options),
            directory("Archive/Various Artists/Album", format!("mb:{FIRST}"))
        );
        options.directory_template = "{date}/{album}".into();
        assert_eq!(
            archive_albums_target(&track, &options),
            ArchiveAlbumsTarget::Skipped(AMBIGUOUS)
        );
    }

    #[test]
    fn track_artist_fallback_identifies_unambiguous_non_compilation_tracks() {
        let tagged = |artist: &str| {
            let mut tags = tags("Greatest Hits", "", "", "");
            tags.track_artists = vec![artist.into()];
            tags
        };
        let first = release(&tagged(" Singer ")).unwrap();
        let second = release(&tagged("singer")).unwrap();
        assert_eq!(
            archive_albums_target(&[first, second], &options()),
            directory(
                "Archive/Various Artists/Greatest Hits",
                release(&tagged("Singer")).unwrap().release.key()
            )
        );
        for other in [
            tagged("Other Artist"),
            AlbumTags {
                compilation: true,
                ..tagged("Singer")
            },
        ] {
            let tracks = [
                release(&tagged("Singer")).unwrap(),
                release(&other).unwrap(),
            ];
            assert_eq!(
                archive_albums_target(&tracks, &options()),
                ArchiveAlbumsTarget::Skipped("album_mixed_releases")
            );
        }
    }

    #[test]
    fn validates_rendered_component_and_total_lengths() {
        let mut options = options();
        let track = release(&tags(&"海".repeat(86), "Artist", "", FIRST)).unwrap();
        assert_eq!(
            archive_albums_target(&[track], &options),
            ArchiveAlbumsTarget::Skipped(INVALID_NAME)
        );

        options.directory_template = ["{album}"; MAX_PATH_BYTES / 255 + 1].join("/");
        let track = release(&tags(&"a".repeat(255), "Artist", "", FIRST)).unwrap();
        assert!(valid_archive_albums_options(&options));
        assert_eq!(
            archive_albums_target(&[track], &options),
            ArchiveAlbumsTarget::Skipped(INVALID_NAME)
        );
    }
}
