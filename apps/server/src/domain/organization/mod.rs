use std::path::Path;

use crate::domain::media::Media;

pub use crate::domain::jobs::RenameOptions;

enum Part<'a> {
    Literal(&'a str),
    Field(&'a str),
}

fn parse(template: &str) -> Option<Vec<Part<'_>>> {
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
        if literal.contains('}') || !matches!(field, "title" | "artist" | "album" | "track") {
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

pub fn valid_template(template: &str) -> bool {
    parse(template).is_some()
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
    let Some(parts) = parse(template) else {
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

    let sanitized: String = rendered
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let stem = sanitized.trim_matches(|c: char| c.is_whitespace() || c == '.');
    let Some(extension) = Path::new(name).extension().and_then(|ext| ext.to_str()) else {
        return RenameName::InvalidFilename;
    };
    if stem.is_empty() || extension.is_empty() {
        return RenameName::InvalidFilename;
    }
    // Leave room for both the original extension and a possible .lrc sidecar.
    let max_stem_bytes = 255usize.saturating_sub(1 + extension.len().max(3));
    let stem = stem[..stem.floor_char_boundary(max_stem_bytes)]
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    if stem.is_empty() {
        return RenameName::InvalidFilename;
    }
    RenameName::Filename(format!("{stem}.{extension}"))
}
