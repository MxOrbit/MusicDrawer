use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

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
    pub release_key: String,
    album: String,
    album_artist: Result<Option<String>, ()>,
    date: Result<Option<String>, ()>,
}

impl ArchiveReleaseTrack {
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
    Directory(String),
    /// One list per input member, in input order. Empty lists identify blocked peers.
    Missing(Vec<Vec<String>>),
    Skipped(&'static str),
}

const AMBIGUOUS: &str = "album_metadata_ambiguous";
const INVALID_NAME: &str = "invalid_filename";

fn parse_template(options: &ArchiveAlbumsOptions) -> Option<Vec<Vec<Part<'_>>>> {
    if !valid_directory(&options.destination) {
        return None;
    }
    let mut minimum_bytes = options.destination.len();
    options
        .directory_template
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
    parse_template(options).is_some()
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
    let release_key = if let Some(id) = ids.first() {
        format!("mb:{id}")
    } else {
        let (Ok(album_artist), Ok(date)) = (album_artist, date) else {
            return Err(Skipped(AMBIGUOUS));
        };
        let album_artist = album_artist.ok_or_else(|| Missing(vec!["album_artist".into()]))?;
        tag_key(album, album_artist, date)
    };
    Ok(ArchiveReleaseTrack {
        release_key,
        album: album.into(),
        album_artist: album_artist.map(|value| value.map(str::to_owned)),
        date: date.map(|value| value.map(str::to_owned)),
    })
}

/// Resolves the common destination of all audio members of the album directory.
pub fn archive_albums_target(
    tracks: &[ArchiveReleaseTrack],
    options: &ArchiveAlbumsOptions,
) -> ArchiveAlbumsTarget {
    use ArchiveAlbumsTarget::{Directory, Missing, Skipped};
    let (Some(first), Some(components)) = (tracks.first(), parse_template(options)) else {
        return Skipped(INVALID_NAME);
    };
    if tracks
        .iter()
        .any(|track| track.release_key != first.release_key)
    {
        return Skipped("album_mixed_releases");
    }

    let mut values = HashMap::new();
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
    Directory(target)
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
                Some(release(&tags).unwrap().release_key),
                primary.release_key
            );
        }

        let mut tags = tags("Album", "Artist", "2001", FIRST);
        tags.albums.push("Collection".into());
        tags.release_ids.push(SECOND.into());
        assert_eq!(release(&tags).unwrap().release_key, format!("mb:{FIRST}"));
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
            ArchiveAlbumsTarget::Directory("Archive/C__Performer/A_B [2001_04]".into())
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
            ArchiveAlbumsTarget::Directory("Archive/Album".into())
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
            ArchiveAlbumsTarget::Directory("Archive/Album".into())
        );
    }

    #[test]
    fn track_artist_fallback_requires_single_album_non_compilation_evidence() {
        let explicit = release(&tags("Album", "Artist", "2001", "")).unwrap();
        let mut tags = tags("Album", "", "2001", "");
        tags.track_artists = vec![" Artist ".into(), "Artist".into()];
        let track = release(&tags).unwrap();
        assert_eq!(track.release_key, explicit.release_key);
        assert_eq!(
            archive_albums_target(&[track], &options()),
            ArchiveAlbumsTarget::Directory("Archive/Artist/Album".into())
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
