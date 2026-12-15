mod albums;
mod archive;
mod archive_albums;
mod music_archive;
mod release;

use std::path::Path;

use crate::domain::media::Media;

pub use crate::domain::jobs::RenameOptions;
pub use albums::{
    AlbumPlacement, AlbumTags, GroupAlbumsOptions, GroupAlbumsTarget, ReleaseMode,
    group_album_targets, valid_group_albums_options,
};
pub use archive::{ArchiveOptions, ArchiveTarget, archive_target, valid_archive_options};
pub(crate) use archive_albums::{ArchiveAlbum, archive_album, archive_albums_target};
pub use archive_albums::{
    ArchiveAlbumsOptions, ArchiveAlbumsTarget, ArchiveReleaseTrack, ArchiveReleaseTrackError,
    album_root_for, archive_release_track, music_releases, valid_archive_albums_options,
};
pub use music_archive::{
    AlbumRule, ArchiveOutput, DiscMode, MusicArchiveOptions, MusicBranch, MusicTarget,
    OutputConflict, TrackRule, valid_music_archive_options,
};

pub use release::{ReleaseIdentity, album_candidate, release_identities};
pub(crate) use release::{normalize, normalized_artist, normalized_date};

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentPolicy {
    #[default]
    Best,
    KeepAll,
}

pub(crate) fn update_cue_by_default() -> bool {
    true
}

pub(crate) const MAX_COMPONENT_BYTES: usize = 255;

// Discovery uses absolute paths, including the root prefix, and the OS limit
// includes the terminating NUL. Templates and final paths share this budget.
#[cfg(target_vendor = "apple")]
pub(crate) const MAX_PATH_BYTES: usize = 1023;
#[cfg(not(target_vendor = "apple"))]
pub(crate) const MAX_PATH_BYTES: usize = 4095;

fn relative_component(component: &str) -> bool {
    !component.is_empty()
        && component.len() <= MAX_COMPONENT_BYTES
        && !matches!(component, "." | "..")
        && !component.contains(['/', '\\', '\0'])
        && !matches!(component.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
}

enum Part<'a> {
    Literal(&'a str),
    Field(&'a str),
}

fn parse(template: &str, valid_field: fn(&str) -> bool) -> Option<Vec<Part<'_>>> {
    if template
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .is_empty()
        || template.contains(['/', '\\', '\0'])
    {
        return None;
    }
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some((literal, field_and_rest)) = rest.split_once('{') {
        let (field, after) = field_and_rest.split_once('}')?;
        if literal.contains('}') || !valid_field(field) {
            return None;
        }
        parts.push(Part::Literal(literal));
        parts.push(Part::Field(field));
        rest = after;
    }
    if rest.contains('}') {
        return None;
    }
    parts.push(Part::Literal(rest));
    Some(parts)
}

fn parse_rename(template: &str) -> Option<Vec<Part<'_>>> {
    parse(template, |field| {
        matches!(field, "title" | "artist" | "album" | "track")
    })
}

pub fn valid_template(template: &str) -> bool {
    parse_rename(template).is_some()
}

pub(crate) enum RenameName {
    Filename(String),
    Missing(Vec<String>),
    InvalidTemplate,
    InvalidFilename,
}

fn tag(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(crate) fn rename_name(name: &str, media: &Media, options: &RenameOptions) -> RenameName {
    let template = if tag(&media.album).is_some() {
        &options.album_template
    } else {
        &options.loose_template
    };
    let Some(parts) = parse_rename(template) else {
        return RenameName::InvalidTemplate;
    };
    let track = media
        .track
        .filter(|track| *track != 0)
        .map(|track| format!("{track:02}"));
    let mut missing = Vec::new();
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
            "title" => tag(&media.title),
            "artist" => tag(&media.artist),
            "album" => tag(&media.album),
            "track" => track.as_deref(),
            _ => unreachable!(),
        };
        if let Some(value) = value {
            rendered.push_str(value);
        } else if !missing.iter().any(|name| name == field) {
            missing.push(field.to_owned());
        }
    }
    if !missing.is_empty() {
        return RenameName::Missing(missing);
    }

    let sanitized = sanitize(&rendered);
    filename_with_extension(name, &sanitized)
        .map_or(RenameName::InvalidFilename, RenameName::Filename)
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| if unsafe_component_char(c) { '_' } else { c })
        .collect()
}

fn unsafe_component_char(c: char) -> bool {
    c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

fn trim_component(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '.')
}

fn filename_with_extension(name: &str, stem: &str) -> Option<String> {
    let stem = trim_component(stem);
    let extension = Path::new(name).extension()?.to_str()?;
    if stem.is_empty() || extension.is_empty() {
        return None;
    }
    // Leave room for both the original extension and a possible .lrc sidecar.
    let max_stem_bytes = MAX_COMPONENT_BYTES.saturating_sub(1 + extension.len().max(3));
    let stem = stem[..stem.floor_char_boundary(max_stem_bytes)]
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    if stem.is_empty() {
        return None;
    }
    Some(format!("{stem}.{extension}"))
}
