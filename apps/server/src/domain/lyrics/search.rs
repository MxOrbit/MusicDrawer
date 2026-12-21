use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use whatlang::Lang;

use super::{
    LyricAnalysis, LyricCarrier, LyricKind, LyricState, LyricTiming, LyricTrack, analyze, parse,
};
use crate::domain::{
    matching::same_artist,
    refinement::{LyricEdit, LyricVersion},
    tagging::MatchMode,
};

#[derive(Serialize, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(crate) struct LyricSearch {
    pub title: String,
    pub artist: Option<String>,
    /// ISO 639-2/T language (e.g. zho or eng). Omit for all languages, including unknown.
    pub language: Option<String>,
}

impl LyricSearch {
    pub fn valid(&self) -> bool {
        let valid = |field: &str| {
            !field.trim().is_empty()
                && field.chars().count() <= 512
                && !field.chars().any(char::is_control)
        };
        valid(&self.title)
            && self.artist.as_deref().is_none_or(valid)
            && self
                .language
                .as_deref()
                .is_none_or(|code| supported(code).is_some())
    }
}

#[derive(Serialize, ToSchema)]
pub(crate) struct LyricCandidate {
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub language: Option<String>,
    pub timed: bool,
    pub text: String,
    #[serde(skip)]
    #[schema(ignore)]
    analysis: LyricAnalysis,
}

// Keep language evidence separate from the title, artist, and other LRC headers.
// Running the unrestricted detector avoids treating every Latin song as English.
fn detect(body: &str) -> Option<&'static str> {
    let info = whatlang::detect(body).filter(|info| info.is_reliable())?;
    let minimum = if info.lang() == Lang::Cmn { 4 } else { 3 };
    (body
        .chars()
        .filter(|c| c.is_alphabetic())
        .take(minimum)
        .count()
        == minimum)
        .then(|| iso_code(info.lang()))
}

fn iso_code(language: Lang) -> &'static str {
    match language {
        Lang::Cmn => "zho",
        Lang::Pes => "fas",
        _ => language.code(),
    }
}

fn supported(code: &str) -> Option<&'static str> {
    Lang::all()
        .iter()
        .map(|&lang| iso_code(lang))
        .find(|&lang| lang == code)
}

fn language_code(code: &str) -> Option<&'static str> {
    supported(super::editor_language(code.split('-').next()?))
}

fn inspect(text: &str) -> Option<(LyricAnalysis, Option<&'static str>)> {
    let mut body = String::new();
    let analysis = parse::analyze_with_lines(text, "lrc", |line| {
        body.push_str(line);
        body.push('\n');
    })
    .ok()?;
    if analysis.state != LyricState::Valid {
        return None;
    }
    let group = analysis.group(LyricCarrier::Embedded, None, Some(LyricKind::Lyrics))?;
    let detected = detect(&body);
    let language = match group.language.as_deref() {
        Some(code) => {
            let declared = language_code(code);
            if declared.is_some() && detected.is_some() && declared != detected {
                return None;
            }
            declared
        }
        None => detected,
    };
    Some((analysis, language))
}

impl LyricCandidate {
    pub fn new(
        source: &'static str,
        source_url: Option<String>,
        title: String,
        artist: Option<String>,
        album: Option<String>,
        duration_ms: Option<u64>,
        text: &str,
    ) -> Option<Self> {
        let text = text.trim();
        let (analysis, language) = inspect(text)?;
        Some(Self {
            source,
            source_url,
            title,
            artist,
            album,
            duration_ms,
            language: language.map(str::to_owned),
            timed: analysis.timing != LyricTiming::Plain,
            text: text.to_owned(),
            analysis,
        })
    }

    pub fn already_present(&self, existing: &LyricVersion) -> bool {
        let language = existing.language.as_deref().and_then(language_code);
        if existing.kind == "lyrics" && language.is_some() && language == self.language.as_deref() {
            return true;
        }
        let Some(text) = existing.text.as_deref() else {
            return false;
        };
        let extension = existing
            .path
            .as_deref()
            .and_then(|path| path.rsplit_once('.'))
            .map_or("lrc", |(_, ext)| ext);
        if analyze(text, extension).body_digest == self.analysis.body_digest {
            return true;
        }
        existing.kind == "lyrics"
            && existing.language.is_none()
            && self.language.is_some()
            && inspect(text).and_then(|(_, code)| code) == self.language.as_deref()
    }

    pub fn into_edit(self) -> LyricEdit {
        LyricEdit {
            id: None,
            kind: "lyrics".into(),
            language: self.language,
            text: Some(self.text),
        }
    }
}

pub(crate) fn deduplicate(candidates: &mut Vec<LyricCandidate>) {
    // The parsed body excludes timing and metadata. Prefer the synchronized copy.
    candidates.sort_by_key(|candidate| !candidate.timed);
    let mut seen = HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.analysis.body_digest));
}

pub(crate) fn select(
    mut candidates: Vec<LyricCandidate>,
    query: &LyricSearch,
    album: Option<&str>,
    duration_ms: u64,
) -> Option<LyricCandidate> {
    let artist = query.artist.as_deref()?;
    let track = LyricTrack {
        title: Some(&query.title),
        duration_ms: Some(duration_ms),
    };
    // Check identity before deduplication: an edition with identical words can
    // have a different timeline. Never resolve an ambiguous tie by provider order.
    candidates.retain(|candidate| {
        MatchMode::Strict.same_text(&candidate.title, &query.title)
            && candidate
                .artist
                .as_deref()
                .is_some_and(|name| same_artist(name, artist, MatchMode::Strict))
            && candidate
                .duration_ms
                .is_some_and(|ms| ms.abs_diff(duration_ms) <= 2_000)
            && candidate.analysis.suitable_for(track)
    });
    if let Some(album) = album {
        candidates.retain(|candidate| {
            candidate
                .album
                .as_deref()
                .is_none_or(|name| MatchMode::Strict.same_text(name, album))
        });
    }
    deduplicate(&mut candidates);
    let mut choices = candidates.into_iter();
    let best = choices.next()?;
    if choices.next().is_some_and(|next| next.timed == best.timed) {
        return None;
    }
    Some(best)
}
