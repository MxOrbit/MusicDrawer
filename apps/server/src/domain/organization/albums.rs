use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::domain::media::Media;

use super::{
    MAX_COMPONENT_BYTES, MAX_PATH_BYTES, filename_with_extension, relative_component, sanitize,
    tag, trim_component,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseMode {
    #[default]
    First,
    Link,
    Copy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupAlbumsOptions {
    /// An existing directory relative to the music root. Empty selects the root.
    pub destination: String,
    #[serde(
        default,
        alias = "link_other_releases",
        deserialize_with = "deserialize_release_mode"
    )]
    #[schema(default = ReleaseMode::default)]
    pub release_mode: ReleaseMode,
    /// An existing root-relative folder for extra links in Link mode. Empty selects the root.
    #[serde(default)]
    pub additional_directory: Option<String>,
}

fn deserialize_release_mode<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ReleaseMode, D::Error> {
    // Stored jobs and source rules used a boolean for alternate release links.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredReleaseMode {
        Mode(ReleaseMode),
        LinkOtherReleases(bool),
    }

    Ok(match StoredReleaseMode::deserialize(deserializer)? {
        StoredReleaseMode::Mode(mode) => mode,
        StoredReleaseMode::LinkOtherReleases(true) => ReleaseMode::Link,
        StoredReleaseMode::LinkOtherReleases(false) => ReleaseMode::First,
    })
}

/// Ordered embedded values from a single tag format, before correlating releases.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumTags {
    pub(crate) albums: Vec<String>,
    pub(crate) release_ids: Vec<String>,
    pub(crate) album_artists: Vec<String>,
    pub(crate) track_artists: Vec<String>,
    pub(crate) dates: Vec<String>,
    /// Explicit release dates from a tag that has been checked.
    #[serde(default)]
    pub(crate) release_dates: Option<Vec<String>>,
    pub(crate) discs: Vec<Option<u32>>,
    pub(crate) tracks: Vec<Option<u32>>,
    pub(crate) compilation: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AlbumPlacement {
    pub path: String,
    /// Key for reserving a release folder. A user-chosen folder has no release key.
    pub release_key: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GroupAlbumsTarget {
    Targets {
        primary: AlbumPlacement,
        others: Vec<AlbumPlacement>,
    },
    Missing(Vec<String>),
    Skipped(&'static str),
}

const AMBIGUOUS: GroupAlbumsTarget = GroupAlbumsTarget::Skipped("album_metadata_ambiguous");
const INVALID_NAME: GroupAlbumsTarget = GroupAlbumsTarget::Skipped("invalid_filename");

pub(super) fn valid_directory(directory: &str) -> bool {
    directory.len() < MAX_PATH_BYTES
        && (directory.is_empty() || directory.split('/').all(relative_component))
}

pub fn valid_group_albums_options(options: &GroupAlbumsOptions) -> bool {
    valid_directory(&options.destination)
        && options
            .additional_directory
            .as_deref()
            .is_none_or(|directory| {
                options.release_mode == ReleaseMode::Link && valid_directory(directory)
            })
}

fn clean(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

fn unanimous<T: Copy + Eq>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

// Companion fields can describe the first album alone or supply one value per
// album. Shorter or longer lists with several values leave their association unclear.
pub(super) fn detail(values: &[String], index: usize, count: usize) -> Result<Option<&str>, ()> {
    match values {
        [] => Ok(None),
        [value] => Ok((index == 0).then(|| clean(value)).flatten()),
        values if values.len() == count => Ok(clean(&values[index])),
        _ if count == 1 => unanimous(values.iter().filter_map(|value| clean(value)))
            .map(Some)
            .ok_or(()),
        _ => Err(()),
    }
}

fn release_ids(albums: &[&str], values: &[String]) -> Result<Vec<Uuid>, ()> {
    let ids: Vec<_> = values
        .iter()
        .map(|value| Uuid::try_parse(value.trim()).ok().filter(|id| !id.is_nil()))
        .collect();
    if ids.iter().all(Option::is_none) {
        return Ok(Vec::new());
    }
    // Repeated identical IDs on a single-album file don't imply a second release.
    if albums.len() == 1 {
        return unanimous(ids.into_iter())
            .flatten()
            .map(|id| vec![id])
            .ok_or(());
    }
    if ids.len() != albums.len() {
        return Err(());
    }
    let ids: Vec<_> = ids.into_iter().collect::<Option<_>>().ok_or(())?;
    let mut names_by_id = HashMap::new();
    for (&id, &name) in ids.iter().zip(albums) {
        if names_by_id
            .insert(id, name)
            .is_some_and(|previous| previous != name)
        {
            return Err(());
        }
    }
    Ok(ids)
}

pub(super) fn tag_key(album: &str, artist: &str, date: Option<&str>) -> String {
    let mut digest = blake3::Hasher::new();
    for value in [album, artist, date.unwrap_or_default()] {
        digest.update(&(value.len() as u64).to_le_bytes());
        digest.update(value.as_bytes());
    }
    format!("tags:{}", digest.finalize().to_hex())
}

pub(super) enum ReleaseEvidenceError {
    MissingAlbum,
    Ambiguous,
}

pub(super) fn release_evidence(
    tags: &AlbumTags,
) -> Result<(Vec<&str>, Vec<Uuid>), ReleaseEvidenceError> {
    let albums: Vec<_> = tags.albums.iter().map(|value| clean(value)).collect();
    if albums.iter().all(Option::is_none) {
        return Err(ReleaseEvidenceError::MissingAlbum);
    }
    let albums: Vec<_> = albums
        .into_iter()
        .collect::<Option<_>>()
        .ok_or(ReleaseEvidenceError::Ambiguous)?;
    let ids =
        release_ids(&albums, &tags.release_ids).map_err(|()| ReleaseEvidenceError::Ambiguous)?;
    Ok((albums, ids))
}

pub(super) fn track_artist_fallback(
    tags: &AlbumTags,
    album_count: usize,
) -> Result<Option<&str>, ()> {
    if album_count != 1 || tags.compilation {
        return Ok(None);
    }
    let mut artists = tags.track_artists.iter().filter_map(|value| clean(value));
    let first = artists.next();
    artists
        .all(|artist| Some(artist) == first)
        .then_some(first)
        .ok_or(())
}

fn proposed_folder(album: &str, artist: Option<&str>, date: Option<&str>) -> String {
    let mut label = album.to_owned();
    if let Some(artist) = artist {
        label.push_str(" - ");
        label.push_str(artist);
    }
    if let Some(date) = date {
        label.push_str(" (");
        label.push_str(date);
        label.push(')');
    }
    let sanitized = sanitize(&label);
    let sanitized = trim_component(&sanitized);
    let folder = trim_component(&sanitized[..sanitized.floor_char_boundary(MAX_COMPONENT_BYTES)]);
    if folder.is_empty() {
        return "Album".into();
    }
    folder.to_owned()
}

fn track_filename(name: &str, media: &Media, disc: Option<u32>, track: Option<u32>) -> String {
    let Some(title) = tag(&media.title) else {
        return name.to_owned();
    };
    let sanitized = sanitize(title);
    let title = trim_component(&sanitized);
    if title.is_empty() {
        return name.to_owned();
    }
    let stem = match (disc, track) {
        (Some(disc), Some(track)) => format!("{disc}-{track:02} - {title}"),
        (None, Some(track)) => format!("{track:02} - {title}"),
        (_, None) => title.to_owned(),
    };
    filename_with_extension(name, &stem).unwrap_or_else(|| name.to_owned())
}

pub(super) fn join(directory: &str, component: &str) -> String {
    if directory.is_empty() {
        component.to_owned()
    } else {
        format!("{directory}/{component}")
    }
}

fn placement(directory: &str, name: &str, release_key: Option<String>) -> Option<AlbumPlacement> {
    let extension = Path::new(name).extension()?.to_str()?;
    let lyric_name_bytes = name.len() - extension.len() + 3;
    if !relative_component(name)
        || extension.eq_ignore_ascii_case("lrc")
        || lyric_name_bytes > MAX_COMPONENT_BYTES
    {
        return None;
    }
    let path = join(directory, name);
    if path.len() - name.len() + name.len().max(lyric_name_bytes) > MAX_PATH_BYTES {
        return None;
    }
    Some(AlbumPlacement { path, release_key })
}

/// Resolve paths from embedded release evidence. The caller reserves the actual
/// album directory by release key before moving, linking or copying the file.
pub fn group_album_targets(
    path: &str,
    media: &Media,
    tags: &AlbumTags,
    options: &GroupAlbumsOptions,
) -> GroupAlbumsTarget {
    if !valid_group_albums_options(options) || !path.split('/').all(relative_component) {
        return INVALID_NAME;
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    let (albums, ids) = match release_evidence(tags) {
        Ok(evidence) => evidence,
        Err(ReleaseEvidenceError::MissingAlbum) => {
            return GroupAlbumsTarget::Missing(vec!["album".into()]);
        }
        Err(ReleaseEvidenceError::Ambiguous) => return AMBIGUOUS,
    };

    let track = unanimous(tags.tracks.iter().copied()).flatten();
    let disc = unanimous(tags.discs.iter().copied()).flatten();
    let primary_name = track_filename(name, media, disc, track);
    // Ordinary track/disc tags describe the primary release. They carry no
    // position association for the other releases or the user-chosen folder.
    let unnumbered_name = track_filename(name, media, None, None);
    let mut placements = Vec::new();
    let mut keys = HashSet::new();
    for (index, album) in albums.iter().copied().enumerate() {
        if index > 0 && options.release_mode == ReleaseMode::First {
            break;
        }
        let artist = detail(&tags.album_artists, index, albums.len());
        let date = detail(&tags.dates, index, albums.len());
        let (key, artist, date) = if let Some(id) = ids.get(index) {
            (
                format!("mb:{id}"),
                artist.unwrap_or_default(),
                date.unwrap_or_default(),
            )
        } else {
            let (Ok(mut artist), Ok(date)) = (artist, date) else {
                return AMBIGUOUS;
            };
            if artist.is_none() && index == 0 {
                artist = track_artist_fallback(tags, albums.len()).unwrap_or_default();
            }
            let Some(artist) = artist else {
                return GroupAlbumsTarget::Missing(vec!["album_artist".into()]);
            };
            (tag_key(album, artist, date), Some(artist), date)
        };
        if !keys.insert(key.clone()) {
            continue;
        }
        let directory = join(&options.destination, &proposed_folder(album, artist, date));
        let filename = if index == 0 {
            &primary_name
        } else {
            &unnumbered_name
        };
        let Some(target) = placement(&directory, filename, Some(key)) else {
            return INVALID_NAME;
        };
        placements.push(target);
    }

    let mut placements = placements.into_iter();
    let primary = placements.next().expect("there is at least one album");
    let mut others: Vec<_> = placements.collect();
    if let Some(directory) = &options.additional_directory {
        let Some(target) = placement(directory, &unnumbered_name, None) else {
            return INVALID_NAME;
        };
        others.push(target);
    }
    GroupAlbumsTarget::Targets { primary, others }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::media::MediaCache;
    use serde_json::{from_value, json};

    const MBID: &str = "ce8bc458-d683-4ae3-a1f1-e0a17b0f07d8";

    fn options() -> GroupAlbumsOptions {
        from_value(json!({ "destination": "Library" })).unwrap()
    }

    fn target(tags: &AlbumTags) -> GroupAlbumsTarget {
        group_album_targets("Inbox/Keep Me.FLAC", &Media::default(), tags, &options())
    }

    fn primary(tags: &AlbumTags) -> AlbumPlacement {
        let GroupAlbumsTarget::Targets { primary, .. } = target(tags) else {
            panic!("expected target for {tags:?}");
        };
        primary
    }

    #[test]
    fn legacy_cache_requires_a_release_date_check_only_when_it_has_dates() {
        let changed = (1, 0);
        let matches = |tags| {
            MediaCache::new(tags, changed, vec![], "wav", None).matches(changed, "wav", None)
        };
        let mut legacy = json!(AlbumTags {
            dates: vec!["2001".into()],
            ..Default::default()
        });
        legacy.as_object_mut().unwrap().remove("release_dates");
        let mut tags: AlbumTags = from_value(legacy).unwrap();
        assert!(!matches(tags.clone()));
        tags.release_dates = Some(vec![]);
        assert!(matches(tags));
        assert!(matches(AlbumTags::default()));
    }

    #[test]
    fn validates_root_relative_existing_folder_options() {
        let mut options = options();
        assert_eq!(options.release_mode, ReleaseMode::First);
        assert!(options.additional_directory.is_none());
        assert!(valid_group_albums_options(&options));
        options.destination.clear();
        assert!(valid_group_albums_options(&options));
        options.additional_directory = Some("Extras/Album".into());
        assert!(!valid_group_albums_options(&options));
        options.release_mode = ReleaseMode::Link;
        assert!(valid_group_albums_options(&options));
        options.additional_directory = Some(String::new());
        assert!(valid_group_albums_options(&options));
        for path in [
            "/Extra",
            "../Extra",
            "Extra/../Album",
            "Extra//Album",
            "C:\\Extra",
        ] {
            options.additional_directory = Some(path.into());
            assert!(!valid_group_albums_options(&options), "{path:?}");
        }
        options.release_mode = ReleaseMode::Copy;
        options.additional_directory = Some(String::new());
        assert!(!valid_group_albums_options(&options));
        options.additional_directory = None;
        assert!(valid_group_albums_options(&options));
    }

    #[test]
    fn serializes_release_modes_and_reads_stored_group_options() {
        for (mode, wire) in [
            (ReleaseMode::First, "first"),
            (ReleaseMode::Link, "link"),
            (ReleaseMode::Copy, "copy"),
        ] {
            let mut options = options();
            options.release_mode = mode;
            let value = serde_json::to_value(&options).unwrap();
            assert_eq!(value["release_mode"], wire);
            assert!(value.get("link_other_releases").is_none());
            assert_eq!(from_value::<GroupAlbumsOptions>(value).unwrap(), options);
        }
        for (legacy, expected) in [(false, ReleaseMode::First), (true, ReleaseMode::Link)] {
            let options: GroupAlbumsOptions = from_value(json!({
                "destination": "Library",
                "link_other_releases": legacy,
                "additional_directory": legacy.then(String::new),
            }))
            .unwrap();
            assert_eq!(options.release_mode, expected);
            assert!(valid_group_albums_options(&options));
        }
    }

    #[test]
    fn release_modes_share_ordered_and_deduplicated_alternate_placements() {
        let second = "1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1";
        let tags = AlbumTags {
            albums: ["Original", "Collection", "Original", "Collection"]
                .map(String::from)
                .to_vec(),
            release_ids: [MBID, second, MBID, second].map(String::from).to_vec(),
            discs: vec![Some(2)],
            tracks: vec![Some(4)],
            ..Default::default()
        };
        let media = Media {
            title: Some("The Song".into()),
            ..Default::default()
        };
        for mode in [ReleaseMode::First, ReleaseMode::Link, ReleaseMode::Copy] {
            let mut options = options();
            options.release_mode = mode;
            let GroupAlbumsTarget::Targets { primary, others } =
                group_album_targets("Inbox/Keep Me.FLAC", &media, &tags, &options)
            else {
                panic!("expected targets for {mode:?}");
            };
            assert_eq!(primary.path, "Library/Original/2-04 - The Song.FLAC");
            assert_eq!(primary.release_key, Some(format!("mb:{MBID}")));
            if mode == ReleaseMode::First {
                assert!(others.is_empty());
            } else {
                let [alternate] = others.as_slice() else {
                    panic!("expected one alternate for {mode:?}: {others:?}");
                };
                assert_eq!(alternate.path, "Library/Collection/The Song.FLAC");
                assert_eq!(alternate.release_key, Some(format!("mb:{second}")));
            }
        }
    }

    #[test]
    fn a_single_album_works_in_every_release_mode() {
        let tags = AlbumTags {
            albums: vec!["Album".into()],
            track_artists: vec!["Artist".into()],
            ..Default::default()
        };
        let expected = target(&tags);
        assert!(
            matches!(&expected, GroupAlbumsTarget::Targets { others, .. } if others.is_empty())
        );
        for mode in [ReleaseMode::Link, ReleaseMode::Copy] {
            let mut options = options();
            options.release_mode = mode;
            assert_eq!(
                group_album_targets("Inbox/Keep Me.FLAC", &Media::default(), &tags, &options),
                expected
            );
        }
    }

    #[test]
    fn retains_key_across_musicbrainz_spelling_differences() {
        let first = primary(&AlbumTags {
            albums: vec!["宇多田ヒカル".into()],
            release_ids: vec![MBID.to_uppercase()],
            ..Default::default()
        });
        let second = primary(&AlbumTags {
            albums: vec!["Hikaru Utada".into()],
            release_ids: vec![MBID.into()],
            dates: vec!["2026".into()],
            ..Default::default()
        });
        assert_eq!(first.release_key, Some(format!("mb:{MBID}")));
        assert_eq!(first.release_key, second.release_key);
        assert_ne!(first.path, second.path);
    }

    #[test]
    fn fallback_keys_preserve_titles_case_artist_and_date_before_sanitizing() {
        let tags = |title: &str, artist: &str, date: &str| AlbumTags {
            albums: vec![title.into()],
            album_artists: vec![artist.into()],
            dates: vec![date.into()],
            release_ids: vec!["invalid".into()],
            ..Default::default()
        };
        let initial = primary(&tags("A/B", "Artist", "2001"));
        assert_eq!(initial.path, "Library/A_B - Artist (2001)/Keep Me.FLAC");
        let colliding = primary(&tags("A_B", "Artist", "2001"));
        assert_eq!(initial.path, colliding.path);
        assert_ne!(initial.release_key, colliding.release_key);
        for tags in [
            tags("a/b", "Artist", "2001"),
            tags("A/B", "artist", "2001"),
            tags("A/B", "Artist", "2002"),
            tags("A/B", "Artist", ""),
        ] {
            assert_ne!(initial.release_key, primary(&tags).release_key);
        }
    }

    #[test]
    fn only_uses_an_unambiguous_track_artist_on_a_single_release() {
        let mut tags = AlbumTags {
            albums: vec!["Album".into()],
            track_artists: vec!["AC/DC".into()],
            ..Default::default()
        };
        assert_eq!(primary(&tags).path, "Library/Album - AC_DC/Keep Me.FLAC");
        tags.compilation = true;
        let missing = GroupAlbumsTarget::Missing(vec!["album_artist".into()]);
        assert_eq!(target(&tags), missing);
        tags.compilation = false;
        tags.track_artists.push("Guest".into());
        assert_eq!(target(&tags), missing);
        tags.track_artists.pop();
        tags.albums.push("Other".into());
        assert_eq!(target(&tags), missing);
        tags.albums.clear();
        assert_eq!(
            target(&tags),
            GroupAlbumsTarget::Missing(vec!["album".into()])
        );
    }

    #[test]
    fn distinct_keys_keep_alternates_even_when_their_paths_sanitize_to_the_same_name() {
        let mut options = options();
        options.release_mode = ReleaseMode::Link;
        options.additional_directory = Some("Extra".into());
        let tags = AlbumTags {
            albums: vec!["A/B".into(), "A_B".into()],
            album_artists: vec!["Artist".into(), "Artist".into()],
            ..Default::default()
        };
        let GroupAlbumsTarget::Targets { primary, others } =
            group_album_targets("Inbox/Keep Me.FLAC", &Media::default(), &tags, &options)
        else {
            panic!("expected target");
        };
        assert_eq!(primary.path, others[0].path);
        assert_ne!(primary.release_key, others[0].release_key);
        assert_eq!(others[1].path, "Extra/Keep Me.FLAC");
        assert_eq!(others[1].release_key, None);
    }

    #[test]
    fn preserves_utf8_at_component_limits_with_room_for_lyrics() {
        let title = format!("...{}", "海".repeat(100));
        let tags = AlbumTags {
            albums: vec![title.clone()],
            release_ids: vec![MBID.into()],
            tracks: vec![Some(5)],
            ..Default::default()
        };
        let media = Media {
            title: Some(title),
            ..Default::default()
        };
        let GroupAlbumsTarget::Targets { primary, .. } =
            group_album_targets("a.MP3", &media, &tags, &options())
        else {
            panic!("expected target");
        };
        let parts: Vec<_> = primary.path.split('/').collect();
        assert!(parts.iter().all(|part| part.len() <= MAX_COMPONENT_BYTES));
        assert!(parts[2].starts_with("05 - 海"));
        assert!(parts[2].ends_with(".MP3"));

        let long_name = format!("{}.OG", "a".repeat(252));
        assert_eq!(
            target(&AlbumTags::default()),
            GroupAlbumsTarget::Missing(vec!["album".into()])
        );
        assert_eq!(
            group_album_targets(&long_name, &Media::default(), &tags, &options()),
            INVALID_NAME
        );
    }
}
