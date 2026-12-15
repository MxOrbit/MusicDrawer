use crate::domain::media::Media;

use super::{
    MAX_PATH_BYTES, Part, parse, relative_component, sanitize, tag, trim_component,
    unsafe_component_char,
};

pub(super) fn default_directory_template() -> String {
    "{artist}".into()
}

fn path_components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(move |_| !path.is_empty())
}

pub(super) fn parse_component(template: &str) -> Option<Vec<Part<'_>>> {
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

pub(super) fn parse_directories<'a>(
    destination: &str,
    template: &'a str,
) -> Option<Vec<Vec<Part<'a>>>> {
    if !super::albums::valid_directory(destination) {
        return None;
    }
    let directories: Vec<_> = path_components(template)
        .map(parse_component)
        .collect::<Option<_>>()?;
    let mut minimum_directory_bytes = destination.len();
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
    Some(directories)
}

pub(super) fn render_component(
    parts: Vec<Part<'_>>,
    media: &Media,
    missing: &mut Vec<String>,
) -> String {
    let disc = media
        .disc
        .filter(|disc| *disc != 0)
        .map(|disc| disc.to_string());
    let track = media
        .track
        .filter(|track| *track != 0)
        .map(|track| format!("{track:02}"));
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
}
