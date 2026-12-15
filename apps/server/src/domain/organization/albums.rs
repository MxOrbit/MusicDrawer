use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;

use crate::domain::media::Media;

use super::release::{ReleaseEvidenceError, ReleaseIdentity, release_evidence};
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
    /// Keep CUE file references in sync with final paths. Defaults to true.
    #[serde(default = "super::update_cue_by_default")]
    pub update_cue: bool,
    /// Best permanently removes lower-ranked ordinary attachments after verification.
    #[serde(default)]
    pub attachment_policy: super::AttachmentPolicy,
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
    #[serde(default)]
    pub(crate) disc_totals: Vec<Option<u32>>,
    pub(crate) tracks: Vec<Option<u32>>,
    pub(crate) compilation: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AlbumPlacement {
    pub path: String,
    /// Key for looking up a release folder. A user-chosen folder has no release key.
    pub release_key: Option<String>,
    pub release: Option<ReleaseIdentity>,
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

fn unanimous<T: Copy + Eq>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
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

pub(super) fn placement(
    directory: &str,
    name: &str,
    release: Option<ReleaseIdentity>,
) -> Option<AlbumPlacement> {
    let extension = Path::new(name).extension()?.to_str()?;
    let lyric_name_bytes = name.len() - extension.len() + 3;
    if !relative_component(name)
        || crate::domain::music_unit::is_lyric(name)
        || lyric_name_bytes > MAX_COMPONENT_BYTES
    {
        return None;
    }
    let path = join(directory, name);
    if path.len() - name.len() + name.len().max(lyric_name_bytes) > MAX_PATH_BYTES {
        return None;
    }
    let release_key = release.as_ref().map(ReleaseIdentity::key);
    Some(AlbumPlacement {
        path,
        release_key,
        release,
    })
}

/// Propose paths and release evidence for the planner to compare with observed
/// directories before moving, linking or copying the file.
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
    let releases = match release_evidence(tags) {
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
    for (index, evidence) in releases.into_iter().enumerate() {
        if index > 0 && options.release_mode == ReleaseMode::First {
            break;
        }
        if evidence.ambiguous_identity() {
            return AMBIGUOUS;
        }
        let release = evidence.identity;
        if !release.usable() {
            return GroupAlbumsTarget::Missing(vec!["album_artist".into()]);
        }
        if !keys.insert(release.key()) {
            continue;
        }
        let artist = release.album_artist().or_else(|| {
            release
                .mbid()
                .is_none()
                .then(|| release.track_artist())
                .flatten()
        });
        let directory = join(
            &options.destination,
            &proposed_folder(release.title(), artist, release.date()),
        );
        let filename = if index == 0 {
            &primary_name
        } else {
            &unnumbered_name
        };
        let Some(target) = placement(&directory, filename, Some(release)) else {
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
    fn caches_before_native_disc_totals_are_readable_but_require_a_fresh_snapshot() {
        let changed = (1, 0);
        let tags = AlbumTags {
            albums: vec!["Set".into()],
            discs: vec![Some(1)],
            disc_totals: vec![Some(2)],
            ..Default::default()
        };
        let mut saved = json!(MediaCache::new(tags, changed, vec![], "wav", None));
        let current: MediaCache = from_value(saved.clone()).unwrap();
        assert!(current.matches(changed, "wav", None));
        assert_eq!(current.albums.disc_totals, [Some(2)]);
        saved.as_object_mut().unwrap().remove("album_version");
        saved["albums"]
            .as_object_mut()
            .unwrap()
            .remove("disc_totals");
        let legacy: MediaCache = from_value(saved).unwrap();
        assert!(!legacy.matches(changed, "wav", None));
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
                let release = alternate.release.as_ref().unwrap();
                assert_eq!(release.key(), format!("mb:{second}"));
                assert_eq!(release, &super::super::release_identities(&tags)[1]);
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
    fn fallback_keys_normalize_spelling_without_using_sanitized_folder_names() {
        let tags = |title: &str, artist: &str, date: &str| AlbumTags {
            albums: vec![title.into()],
            album_artists: vec![artist.into()],
            dates: vec![date.into()],
            release_dates: Some(vec![date.into()]),
            release_ids: vec!["invalid".into()],
            ..Default::default()
        };
        let initial = primary(&tags("A/B", "Artist", "2001"));
        assert_eq!(initial.path, "Library/A_B - Artist (2001)/Keep Me.FLAC");
        let colliding = primary(&tags("A_B", "Artist", "2001"));
        assert_eq!(initial.path, colliding.path);
        assert_ne!(initial.release_key, colliding.release_key);
        for tags in [tags("a/b", "Artist", "2001"), tags("A/B", "artist", "2001")] {
            assert_eq!(initial.release_key, primary(&tags).release_key);
        }
        for tags in [tags("A/B", "Artist", "2002"), tags("A/B", "Artist", "")] {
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
        assert_eq!(others[1].release, None);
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
