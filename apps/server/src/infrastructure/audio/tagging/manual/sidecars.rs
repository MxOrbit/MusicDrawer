use std::io::Read;

use super::*;
use crate::{
    domain::{
        lyrics::{LyricCarrier, LyricKind, LyricTiming, analyze_bytes, preview_text},
        music_unit::lyric_suffix,
        refinement::LyricVersion,
    },
    infrastructure::filesystem::lyrics::observed_names,
};

pub(super) fn append(input: &Input<'_>, versions: &mut Vec<LyricVersion>) -> Result<()> {
    let audio = input.path.rsplit('/').next().unwrap_or(input.path);
    let mut remaining = 2 * 1024 * 1024;
    for name in observed_names(&input.directory, audio)? {
        let Some(suffix) = lyric_suffix(audio, &name) else {
            continue;
        };
        let Ok(file) = open_regular_file(&input.directory, &name) else {
            continue;
        };
        let (language, extension) = suffix[1..]
            .rsplit_once('.')
            .map_or((None, &suffix[1..]), |(lang, ext)| (Some(lang), ext));
        let mut version = LyricVersion {
            id: format!("sidecar:{}", blake3::hash(name.as_bytes())),
            language: language.map(str::to_owned),
            kind: "lyrics".into(),
            timed: false,
            text: None,
            editable: false,
            path: Some(name.clone()),
        };
        // Keep large and unreadable files visible without returning partial text.
        let limit = remaining.min(256 * 1024);
        let mut bytes = Vec::new();
        if limit > 0
            && file.take(limit + 1).read_to_end(&mut bytes).is_ok()
            && bytes.len() as u64 <= limit
        {
            remaining -= bytes.len() as u64;
            let analysis = analyze_bytes(&bytes, extension);
            version.timed = analysis.timing != LyricTiming::Plain;
            version.text = preview_text(&bytes, extension).ok();
            if let Some(group) = analysis.group(LyricCarrier::Sidecar, language, None) {
                version.language = group.language;
                version.kind = match group.kind {
                    LyricKind::Lyrics => "lyrics",
                    LyricKind::Translation => "translation",
                    LyricKind::Romanization => "romanization",
                    LyricKind::Subtitles => "subtitles",
                }
                .into();
            }
        }
        versions.push(version);
    }
    Ok(())
}
