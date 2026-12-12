use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::domain::media::Media;

use super::albums::{
    AlbumTags, ReleaseEvidenceError, detail, join, release_evidence, tag_key,
    track_artist_fallback, valid_directory,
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
}

fn default_directory_template() -> String {
    "{album_artist}/{album}".into()
}

#[derive(Debug, PartialEq, Eq)]
pub struct ArchiveReleaseTrack {
    release_id: Option<Uuid>,
    album: String,
    album_artist: Result<Option<String>, ()>,
    date: Result<Option<String>, ()>,
}

impl ArchiveReleaseTrack {
    fn same_release(&self, other: &Self, optional_date: bool) -> bool {
        if self.release_id.is_some() || other.release_id.is_some() {
            return self.release_id == other.release_id;
        }
        self.album == other.album
            && self.album_artist == other.album_artist
            && (optional_date || self.date == other.date)
    }

    fn field(&self, field: &str) -> Result<Option<&str>, ()> {
        let value = match field {
            "album" => return Ok(Some(&self.album)),
            "album_artist" => &self.album_artist,
            "date" => &self.date,
            _ => unreachable!(),
        };
        match value {
            Ok(value) => Ok(value.as_deref()),
            Err(()) => Err(()),
        }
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

fn parse_template<'a>(destination: &str, template: &'a str) -> Option<Vec<Vec<Part<'a>>>> {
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

/// Uses the same primary release evidence as grouping. AlbumTags retains the
/// ordered native tag values that are flattened in the display Media snapshot.
pub fn archive_release_track(
    path: &str,
    _media: &Media,
    tags: &AlbumTags,
) -> Result<ArchiveReleaseTrack, ArchiveReleaseTrackError> {
    use ArchiveReleaseTrackError::{Missing, Skipped};
    if !path.split('/').all(relative_component) {
        return Err(Skipped(INVALID_NAME));
    }
    let (albums, ids) = release_evidence(tags).map_err(|error| match error {
        ReleaseEvidenceError::MissingAlbum => Missing(vec!["album".into()]),
        ReleaseEvidenceError::Ambiguous => Skipped(AMBIGUOUS),
    })?;
    let album = albums[0];
    let album_artist = match detail(&tags.album_artists, 0, albums.len()) {
        Ok(None) => track_artist_fallback(tags, albums.len()),
        artist => artist,
    };
    let date = detail(&tags.dates, 0, albums.len());
    let release_id = ids.first().copied();
    if release_id.is_none() {
        let (Ok(artist), Ok(_)) = (album_artist, date) else {
            return Err(Skipped(AMBIGUOUS));
        };
        if artist.is_none() {
            return Err(Missing(vec!["album_artist".into()]));
        }
    }
    Ok(ArchiveReleaseTrack {
        release_id,
        album: album.into(),
        album_artist: album_artist.map(|value| value.map(str::to_owned)),
        date: date.map(|value| value.map(str::to_owned)),
    })
}

// Resolve the date before computing the tag-based release key. The first
// track can be undated even when the rest of the album agrees on a date.
fn album_date(tracks: &[ArchiveReleaseTrack]) -> Result<Option<&str>, ArchiveAlbumsTarget> {
    let mut known = None;
    for (index, track) in tracks.iter().enumerate() {
        let Ok(date) = track.field("date") else {
            return Err(ArchiveAlbumsTarget::Skipped(AMBIGUOUS));
        };
        let Some(date) = date.filter(|date| !trim_component(date).is_empty()) else {
            continue;
        };
        let (first, value) = *known.get_or_insert((index, date));
        if value != date {
            return Err(ArchiveAlbumsTarget::DateConflict {
                first: (first, value.into()),
                other: (index, date.into()),
            });
        }
    }
    Ok(known.map(|(_, value)| value))
}

/// Resolves the common destination of all audio members of the album directory.
pub fn archive_albums_target(
    tracks: &[ArchiveReleaseTrack],
    options: &ArchiveAlbumsOptions,
) -> ArchiveAlbumsTarget {
    use ArchiveAlbumsTarget::{Directory, Missing, Skipped};
    let Some(first) = tracks.first() else {
        return Skipped(INVALID_NAME);
    };
    let template = options.directory_template.as_str();
    let undated_template = match template {
        "{album_artist}/{album} ({date})" => Some("{album_artist}/{album}"),
        "{album} ({date})" => Some("{album}"),
        _ => None,
    };
    if tracks
        .iter()
        .any(|track| !first.same_release(track, undated_template.is_some()))
    {
        return Skipped("album_mixed_releases");
    }
    let mut values = HashMap::new();
    let (template, date) = if let Some(undated) = undated_template {
        match album_date(tracks) {
            Ok(Some(date)) => {
                values.insert("date", trim_component(&sanitize(date)).to_owned());
                (template, Some(date))
            }
            Ok(None) => (undated, None),
            Err(reason) => return reason,
        }
    } else {
        (template, first.field("date").unwrap_or_default())
    };
    let Some(components) = parse_template(&options.destination, template) else {
        return Skipped(INVALID_NAME);
    };

    let mut missing = vec![Vec::new(); tracks.len()];
    for part in components.iter().flatten() {
        let Part::Field(field) = *part else { continue };
        if values.contains_key(field) {
            continue;
        }
        let mut consensus = None;
        for (track, fields) in tracks.iter().zip(&mut missing) {
            let Ok(value) = track.field(field) else {
                return Skipped(AMBIGUOUS);
            };
            if let Some(value) = value {
                if consensus.replace(value).is_some_and(|other| other != value) {
                    return Skipped(AMBIGUOUS);
                }
            } else {
                fields.push(field.into());
            }
        }
        let value = consensus.map(sanitize).unwrap_or_default();
        let value = trim_component(&value);
        if value.len() > MAX_COMPONENT_BYTES {
            return Skipped(INVALID_NAME);
        }
        if consensus.is_some() && value.is_empty() {
            for fields in &mut missing {
                if fields.last().is_none_or(|last| last != field) {
                    fields.push(field.into());
                }
            }
        }
        values.insert(field, value.to_owned());
    }
    if missing.iter().any(|fields| !fields.is_empty()) {
        return Missing(missing);
    }

    let mut target = options.destination.clone();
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
            return Skipped(INVALID_NAME);
        }
        target = join(&target, component);
        if target.len() > MAX_PATH_BYTES {
            return Skipped(INVALID_NAME);
        }
    }
    let release_key = match first.release_id {
        Some(id) => format!("mb:{id}"),
        None => {
            let Ok(Some(artist)) = first.field("album_artist") else {
                return Skipped(AMBIGUOUS);
            };
            tag_key(&first.album, artist, date)
        }
    };
    Directory {
        path: target,
        release_key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::organization::{
        GroupAlbumsOptions, GroupAlbumsTarget, ReleaseMode, group_album_targets,
    };
    use serde_json::{from_value, json};

    const FIRST: &str = "5a271ed1-b8e4-4a9b-a568-5aa60f9c319a";
    const SECOND: &str = "1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1";

    fn options() -> ArchiveAlbumsOptions {
        from_value(json!({"destination": "Archive"})).unwrap()
    }

    fn tags(album: &str, artist: &str, date: &str, id: &str) -> AlbumTags {
        AlbumTags {
            albums: vec![album.into()],
            album_artists: vec![artist.into()],
            dates: vec![date.into()],
            release_ids: vec![id.into()],
            ..Default::default()
        }
    }

    fn release(tags: &AlbumTags) -> Result<ArchiveReleaseTrack, ArchiveReleaseTrackError> {
        archive_release_track("Inbox/Original/CD 02/File.FLAC", &Media::default(), tags)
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
            ("", tag_key("Album", "Artist", Some("2001"))),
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
    fn optional_dates_do_not_merge_distinct_releases() {
        let mut options = options();
        options.directory_template = "{album_artist}/{album} ({date})".into();
        for (left, right) in [
            (
                tags("Album", "Artist", "", FIRST),
                tags("Album", "Artist", "2001", SECOND),
            ),
            (
                tags("Album", "Artist", "", FIRST),
                tags("Album", "Artist", "2001", ""),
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
        let second =
            archive_release_track("Inbox/Original/CD1/Other.wav", &Media::default(), &tags)
                .unwrap();
        let mut options = options();
        options.directory_template = "{album_artist}/{album} [{date}]".into();
        assert_eq!(
            archive_albums_target(&[first, second], &options),
            directory("Archive/C__Performer/A_B [2001_04]", format!("mb:{FIRST}"))
        );
    }

    #[test]
    fn reports_missing_template_fields_for_each_member_in_first_use_order() {
        let tracks = [
            release(&tags("Album", "", "", FIRST)).unwrap(),
            release(&tags("Album", "Artist", "2001", FIRST)).unwrap(),
            release(&tags("Album", "Artist", "", FIRST)).unwrap(),
        ];
        let mut options = options();
        options.directory_template = "{date}/{album_artist}/{album} ({date})".into();
        assert_eq!(
            archive_albums_target(&tracks, &options),
            ArchiveAlbumsTarget::Missing(vec![
                vec!["date".into(), "album_artist".into()],
                vec![],
                vec!["date".into()]
            ])
        );
        options.directory_template = "{album}".into();
        assert_eq!(
            archive_albums_target(&tracks, &options),
            directory("Archive/Album", format!("mb:{FIRST}"))
        );
    }

    #[test]
    fn skips_ambiguous_requested_fields_even_if_their_renderings_match() {
        let tracks = [
            release(&tags("A/B", "Artist", "2001", FIRST)).unwrap(),
            release(&tags("A_B", "Artist", "2001", FIRST)).unwrap(),
        ];
        assert_eq!(
            archive_albums_target(&tracks, &options()),
            ArchiveAlbumsTarget::Skipped(AMBIGUOUS)
        );

        let mut tags = tags("Album", "", "2001", FIRST);
        tags.dates.push("2002".into());
        tags.track_artists = vec!["One".into(), "Two".into()];
        let track = [release(&tags).unwrap()];
        let mut options = options();
        assert_eq!(
            archive_albums_target(&track, &options),
            ArchiveAlbumsTarget::Skipped(AMBIGUOUS)
        );
        options.directory_template = "{date}/{album}".into();
        assert_eq!(
            archive_albums_target(&track, &options),
            ArchiveAlbumsTarget::Skipped(AMBIGUOUS)
        );
        options.directory_template = "{album}".into();
        assert_eq!(
            archive_albums_target(&track, &options),
            directory("Archive/Album", format!("mb:{FIRST}"))
        );
    }

    #[test]
    fn track_artist_fallback_requires_single_album_non_compilation_evidence() {
        let explicit = release(&tags("Album", "Artist", "2001", "")).unwrap();
        let mut tags = tags("Album", "", "2001", "");
        tags.track_artists = vec![" Artist ".into(), "Artist".into()];
        let track = release(&tags).unwrap();
        assert_eq!(track, explicit);
        assert_eq!(
            archive_albums_target(&[track], &options()),
            directory(
                "Archive/Artist/Album",
                tag_key("Album", "Artist", Some("2001"))
            )
        );
        tags.compilation = true;
        assert_eq!(
            release(&tags),
            Err(ArchiveReleaseTrackError::Missing(vec![
                "album_artist".into()
            ]))
        );
        tags.compilation = false;
        tags.albums.push("Collection".into());
        assert_eq!(
            release(&tags),
            Err(ArchiveReleaseTrackError::Missing(vec![
                "album_artist".into()
            ]))
        );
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
