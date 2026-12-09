use std::path::Path;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::domain::media::Media;

use super::{
    MAX_COMPONENT_BYTES, MAX_PATH_BYTES, Part, filename_with_extension, parse, sanitize, tag,
    trim_component, unsafe_component_char,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ArchiveOptions {
    /// An existing directory relative to the music root. Empty selects the root.
    pub destination: String,
    /// Slash-separated template components. Empty places files directly in destination.
    #[serde(default = "default_directory_template")]
    pub directory_template: String,
    /// A single filename stem template. Omit to retain the original filename.
    #[serde(default)]
    pub filename_template: Option<String>,
    #[serde(default)]
    pub include_album_tracks: bool,
}

fn default_directory_template() -> String {
    "{artist}".into()
}

#[derive(Debug, PartialEq, Eq)]
pub enum ArchiveTarget {
    Path(String),
    Missing(Vec<String>),
    Skipped(&'static str),
}

fn relative_component(component: &str) -> bool {
    !component.is_empty()
        && component.len() <= MAX_COMPONENT_BYTES
        && !matches!(component, "." | "..")
        && !component.contains(['/', '\\', '\0'])
        && !matches!(component.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
}

fn path_components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(move |_| !path.is_empty())
}

fn parse_component(template: &str) -> Option<Vec<Part<'_>>> {
    if template.chars().any(unsafe_component_char) {
        return None;
    }
    parse(template, |field| {
        matches!(
            field,
            "artist" | "album_artist" | "album" | "date" | "disc" | "track" | "title"
        )
    })
}

struct Templates<'a> {
    directories: Vec<Vec<Part<'a>>>,
    filename: Option<Vec<Part<'a>>>,
}

fn templates(options: &ArchiveOptions) -> Option<Templates<'_>> {
    if options.destination.len() > MAX_PATH_BYTES
        || !path_components(&options.destination).all(relative_component)
    {
        return None;
    }
    let directories: Vec<_> = path_components(&options.directory_template)
        .map(parse_component)
        .collect::<Option<_>>()?;
    let mut minimum_directory_bytes = options.destination.len();
    for parts in &directories {
        let mut shortest = String::new();
        for part in parts {
            match part {
                Part::Literal(literal) => shortest.push_str(literal),
                Part::Field(field) => shortest.push_str(if *field == "track" { "01" } else { "x" }),
            }
        }
        let shortest = trim_component(&shortest);
        if !relative_component(shortest) {
            return None;
        }
        minimum_directory_bytes += shortest.len() + 1;
    }
    // Even the shortest usable name needs one byte.
    if minimum_directory_bytes >= MAX_PATH_BYTES {
        return None;
    }
    let filename = match options.filename_template.as_deref() {
        Some(template) => Some(parse_component(template)?),
        None => None,
    };
    Some(Templates {
        directories,
        filename,
    })
}

/// Checks relative path and template syntax. The filesystem checks destination existence.
pub fn valid_archive_options(options: &ArchiveOptions) -> bool {
    templates(options).is_some()
}

/// Resolves a root-relative target. An already archived file can resolve to its source path.
pub fn archive_target(path: &str, media: &Media, options: &ArchiveOptions) -> ArchiveTarget {
    let Some(templates) = templates(options) else {
        return ArchiveTarget::Skipped("invalid_filename");
    };
    if !options.include_album_tracks && tag(&media.album).is_some() {
        return ArchiveTarget::Skipped("album_track_excluded");
    }
    if !path.split('/').all(relative_component) {
        return ArchiveTarget::Skipped("invalid_filename");
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    if Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("lrc"))
    {
        return ArchiveTarget::Skipped("invalid_filename");
    }
    let disc = media
        .disc
        .filter(|disc| *disc != 0)
        .map(|disc| disc.to_string());
    let track = media
        .track
        .filter(|track| *track != 0)
        .map(|track| format!("{track:02}"));
    let mut missing = Vec::new();
    let mut render = |parts: Vec<Part<'_>>| {
        let mut rendered = String::new();
        for part in parts {
            let field = match part {
                Part::Literal(literal) => {
                    rendered.push_str(literal);
                    continue;
                }
                Part::Field(field) => field,
            };
            let value = match field {
                "artist" => tag(&media.artist),
                "album_artist" => tag(&media.album_artist),
                "album" => tag(&media.album),
                "date" => tag(&media.date),
                "disc" => disc.as_deref(),
                "track" => track.as_deref(),
                "title" => tag(&media.title),
                _ => unreachable!(),
            };
            if let Some(value) = value {
                let sanitized = sanitize(value);
                let component = trim_component(&sanitized);
                if !component.is_empty() {
                    rendered.push_str(component);
                    continue;
                }
            }
            if !missing.iter().any(|name| name == field) {
                missing.push(field.to_owned());
            }
        }
        rendered
    };
    let directories: Vec<_> = templates.directories.into_iter().map(&mut render).collect();
    let stem = templates.filename.map(render);
    if !missing.is_empty() {
        return ArchiveTarget::Missing(missing);
    }
    let filename = match stem {
        Some(stem) => filename_with_extension(name, &stem),
        None => Some(name.to_owned()),
    };
    let Some(filename) = filename.filter(|name| relative_component(name)) else {
        return ArchiveTarget::Skipped("invalid_filename");
    };
    let lyric_name_len = Path::new(&filename)
        .file_stem()
        .map_or(0, |stem| stem.len() + ".lrc".len());
    if lyric_name_len > MAX_COMPONENT_BYTES {
        return ArchiveTarget::Skipped("invalid_filename");
    }
    let directories = directories.iter().map(|dir| trim_component(dir));
    if !directories.clone().all(relative_component) {
        return ArchiveTarget::Skipped("invalid_filename");
    }
    let components: Vec<_> = path_components(&options.destination)
        .chain(directories)
        .chain(std::iter::once(filename.as_str()))
        .collect();
    let target = components.join("/");
    let directory_bytes = target.len() - filename.len();
    if directory_bytes + filename.len().max(lyric_name_len) > MAX_PATH_BYTES {
        return ArchiveTarget::Skipped("invalid_filename");
    }
    ArchiveTarget::Path(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::organization::{RenameName, RenameOptions, rename_name, valid_template};
    use serde_json::{from_value, json};

    fn options() -> ArchiveOptions {
        from_value(json!({"destination": "Archived/Loose"})).unwrap()
    }

    #[test]
    fn defaults_require_a_destination_and_keep_the_exact_filename() {
        assert!(from_value::<ArchiveOptions>(json!({})).is_err());
        let mut options = options();
        assert_eq!(options.directory_template, "{artist}");
        assert_eq!(options.filename_template, None);
        assert!(!options.include_album_tracks);
        let media = Media {
            artist: Some("Artist".into()),
            ..Media::default()
        };
        assert_eq!(
            archive_target("Inbox/01. Title.FLAC", &media, &options),
            ArchiveTarget::Path("Archived/Loose/Artist/01. Title.FLAC".into())
        );
        options.destination.clear();
        options.directory_template.clear();
        assert_eq!(
            archive_target("01. Title.FLAC", &Media::default(), &options),
            ArchiveTarget::Path("01. Title.FLAC".into())
        );
    }

    #[test]
    fn rejects_invalid_relative_paths_and_templates() {
        let base = options();
        for path in [
            "/a", "a//b", "a/", "a/./b", "a/../b", "C:/a", "C:a", r"a\b", "a\0b",
        ] {
            assert!(
                !valid_archive_options(&ArchiveOptions {
                    destination: path.into(),
                    ..base.clone()
                }),
                "{path:?}"
            );
            assert!(
                !valid_archive_options(&ArchiveOptions {
                    directory_template: path.into(),
                    ..base.clone()
                }),
                "{path:?}"
            );
        }
        for template in [
            "{unknown}",
            "{artist",
            "artist}",
            "{{artist}}",
            "{artist/album}",
        ] {
            assert!(
                !valid_archive_options(&ArchiveOptions {
                    directory_template: template.into(),
                    ..base.clone()
                }),
                "{template:?}"
            );
        }
        for template in ["", " . ", "a/b", r"a\b", "{artist}.}"] {
            assert!(
                !valid_archive_options(&ArchiveOptions {
                    filename_template: Some(template.into()),
                    ..base.clone()
                }),
                "{template:?}"
            );
        }
        assert_eq!(
            archive_target("../file.mp3", &Media::default(), &base),
            ArchiveTarget::Skipped("invalid_filename")
        );
    }

    #[test]
    fn rejects_overlong_directories_and_keeps_audio_and_lyric_names_within_limits() {
        let mut options = ArchiveOptions {
            destination: "x".repeat(MAX_COMPONENT_BYTES + 1),
            ..options()
        };
        assert!(!valid_archive_options(&options));
        options.destination.clear();
        options.directory_template = format!("{}{{track}}", "a".repeat(MAX_COMPONENT_BYTES - 1));
        assert!(!valid_archive_options(&options));

        let media = Media {
            artist: Some("界".repeat(86)),
            title: Some("界".repeat(100)),
            ..Media::default()
        };
        options.directory_template = "{artist}".into();
        assert!(valid_archive_options(&options));
        assert_eq!(
            archive_target("original.MP3", &media, &options),
            ArchiveTarget::Skipped("invalid_filename")
        );

        options.directory_template = ["{title}"; MAX_PATH_BYTES / 250 + 1].join("/");
        let long_media = Media {
            title: Some("a".repeat(MAX_COMPONENT_BYTES)),
            ..Media::default()
        };
        assert!(valid_archive_options(&options));
        assert_eq!(
            archive_target("original.MP3", &long_media, &options),
            ArchiveTarget::Skipped("invalid_filename")
        );

        options.directory_template.clear();
        assert_eq!(
            archive_target("original.LrC", &media, &options),
            ArchiveTarget::Skipped("invalid_filename")
        );
        assert_eq!(
            archive_target(&format!("{}.x", "a".repeat(252)), &media, &options),
            ArchiveTarget::Skipped("invalid_filename")
        );
        options.filename_template = Some("{title}".into());
        assert_eq!(
            archive_target("original.MP3", &media, &options),
            ArchiveTarget::Path(format!("{}.MP3", "界".repeat(83)))
        );
    }

    #[test]
    fn renders_nested_components_and_sanitizes_each_tag() {
        let options = ArchiveOptions {
            directory_template: "{album_artist}/{date}/{artist} - {album}/Disc {disc}".into(),
            filename_template: Some("{track} - {title}".into()),
            include_album_tracks: true,
            ..options()
        };
        let media = Media {
            artist: Some(" ../A/B... ".into()),
            album_artist: Some(r"C:\Artist".into()),
            album: Some(" Album ".into()),
            date: Some("2024/06/01".into()),
            disc: Some(2),
            track: Some(3),
            title: Some("Song\n<live>?".into()),
            ..Media::default()
        };
        assert!(valid_archive_options(&options));
        assert_eq!(
            archive_target("Inbox/original.M4A", &media, &options),
            ArchiveTarget::Path(
                "Archived/Loose/C__Artist/2024_06_01/_A_B - Album/Disc 2/03 - Song__live__.M4A"
                    .into()
            )
        );
        assert_eq!(
            archive_target("original", &media, &options),
            ArchiveTarget::Skipped("invalid_filename")
        );
    }

    #[test]
    fn returns_all_missing_fields_in_template_order() {
        let options = ArchiveOptions {
            directory_template: "{artist}/{album_artist} - {artist}".into(),
            filename_template: Some("{disc}-{track} {title} {album_artist}".into()),
            ..options()
        };
        let media = Media {
            artist: Some(" .. ".into()),
            track: Some(0),
            title: Some(" ".into()),
            ..Media::default()
        };
        assert_eq!(
            archive_target("file.mp3", &media, &options),
            ArchiveTarget::Missing(
                ["artist", "album_artist", "disc", "track", "title"]
                    .map(str::to_owned)
                    .into()
            )
        );
    }

    #[test]
    fn excludes_tracks_with_an_album_by_default() {
        let mut options = options();
        let mut media = Media {
            album: Some("Album".into()),
            ..Media::default()
        };
        assert_eq!(
            archive_target("file.mp3", &media, &options),
            ArchiveTarget::Skipped("album_track_excluded")
        );
        options.include_album_tracks = true;
        assert!(valid_archive_options(&options));
        assert_eq!(
            archive_target("file.mp3", &media, &options),
            ArchiveTarget::Missing(vec!["artist".into()])
        );
        options.include_album_tracks = false;
        media.album = Some(" ".into());
        media.artist = Some("Artist".into());
        assert_eq!(
            archive_target("file.mp3", &media, &options),
            ArchiveTarget::Path("Archived/Loose/Artist/file.mp3".into())
        );
    }

    #[test]
    fn rename_retains_its_fields_and_full_stem_sanitization() {
        for field in ["{album_artist}", "{date}", "{disc}"] {
            assert!(!valid_template(field));
        }
        let options = RenameOptions::default();
        let mut media = Media {
            artist: Some(" A/... ".into()),
            title: Some(" ...Title ".into()),
            ..Media::default()
        };
        assert!(matches!(
            rename_name("original.MP3", &media, &options),
            RenameName::Filename(name) if name == "A_... - ...Title.MP3"
        ));
        media.album = Some("Album".into());
        media.track = Some(3);
        assert!(matches!(
            rename_name("original.MP3", &media, &options),
            RenameName::Filename(name) if name == "03 - ...Title.MP3"
        ));
    }
}
