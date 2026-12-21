//! Content evidence for lyrics belonging to a track. File ownership and mutation
//! authorization are separate checks the caller must perform.

mod encoding;
mod parse;
pub(crate) mod search;

#[cfg(test)]
mod tests;

use std::cmp::Ordering;

use super::organization::normalize;

pub const EXTENSIONS: [&str; 4] = ["lrc", "srt", "ass", "vtt"];

fn supported_extension(extension: &str) -> Result<&'static str, LyricIssue> {
    EXTENSIONS
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(extension))
        .ok_or(LyricIssue::UnsupportedFormat)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LyricState {
    Empty,
    Valid,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LyricIssue {
    UnsupportedFormat,
    Undecodable,
    AmbiguousEncoding,
    CorruptText,
    MalformedFormat,
    Truncated,
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum LyricTiming {
    #[default]
    Plain,
    Line,
    Word,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LyricCompleteness {
    pub lines: usize,
    pub distinct_lines: usize,
    pub distinct_characters: usize,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LyricCarrier {
    Embedded,
    Sidecar,
}

/// The role of the text, independent of its timing and file format.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize,
)]
pub enum LyricKind {
    #[default]
    Lyrics,
    Translation,
    Romanization,
    Subtitles,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LyricGroup {
    pub carrier: LyricCarrier,
    /// Normalized language code. An undeclared language is left unset.
    pub language: Option<String>,
    pub kind: LyricKind,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LyricTrack<'a> {
    pub title: Option<&'a str>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LyricTrackMatch {
    Unverified,
    Matches,
    Mismatch,
    ConflictingTitles,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LyricTimeline {
    Untimed,
    Unverified,
    WithinDuration,
    OutsideDuration,
    Inconsistent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LyricFit {
    pub track: LyricTrackMatch,
    pub timeline: LyricTimeline,
}

impl LyricFit {
    fn title_conflicts(self) -> bool {
        matches!(
            self.track,
            LyricTrackMatch::Mismatch | LyricTrackMatch::ConflictingTitles
        )
    }

    fn timeline_conflicts(self) -> bool {
        matches!(
            self.timeline,
            LyricTimeline::OutsideDuration | LyricTimeline::Inconsistent
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LyricAnalysis {
    pub state: LyricState,
    pub issue: Option<LyricIssue>,
    pub timing: LyricTiming,
    pub completeness: LyricCompleteness,
    title: Evidence<String>,
    language: Evidence<String>,
    kind: Evidence<LyricKind>,
    clock: parse::Clock,
    // Compare complete normalized bodies without retaining lyric text.
    body_digest: Option<blake3::Hash>,
}

impl LyricAnalysis {
    pub fn title(&self) -> Option<&str> {
        match &self.title {
            Evidence::Value(title) => Some(title),
            _ => None,
        }
    }

    /// Merge the document's declarations with filename or tag evidence supplied
    /// by the caller. Conflicting declarations leave the group undetermined.
    pub fn group(
        &self,
        carrier: LyricCarrier,
        language: Option<&str>,
        kind: Option<LyricKind>,
    ) -> Option<LyricGroup> {
        let supplied = language.map(language_code);
        let supplied = match supplied {
            Some(Evidence::Conflict) => return None,
            Some(Evidence::Value(code)) => Some(code),
            _ => None,
        };
        let language = match (&self.language, supplied) {
            (Evidence::Conflict, _) => return None,
            (Evidence::Value(found), Some(supplied)) => Some(shared_language(found, &supplied)?),
            (Evidence::Value(found), None) => Some(found.clone()),
            (_, supplied) => supplied,
        };
        let kind = match (&self.kind, kind) {
            (Evidence::Conflict, _) => return None,
            (Evidence::Value(found), Some(supplied)) if *found != supplied => return None,
            (Evidence::Value(found), _) => *found,
            (_, kind) => kind.unwrap_or_default(),
        };
        Some(LyricGroup {
            carrier,
            language,
            kind,
        })
    }

    pub fn fit(&self, track: LyricTrack<'_>) -> LyricFit {
        let title = track.title.map(normalize).filter(|title| !title.is_empty());
        let track_match = match (&self.title, title) {
            (Evidence::Conflict, _) => LyricTrackMatch::ConflictingTitles,
            (Evidence::Value(actual), Some(title)) if *actual == title => LyricTrackMatch::Matches,
            (Evidence::Value(_), Some(_)) => LyricTrackMatch::Mismatch,
            _ => LyricTrackMatch::Unverified,
        };
        LyricFit {
            track: track_match,
            timeline: self.clock.fit(track.duration_ms),
        }
    }

    /// A valid lyric is suitable when its title and timing do not contradict the track.
    pub fn suitable_for(&self, track: LyricTrack<'_>) -> bool {
        if self.state != LyricState::Valid {
            return false;
        }
        let fit = self.fit(track);
        !fit.title_conflicts() && !fit.timeline_conflicts()
    }

    fn unknown(issue: LyricIssue) -> Self {
        Self {
            state: LyricState::Unknown,
            issue: Some(issue),
            timing: LyricTiming::Plain,
            completeness: LyricCompleteness::default(),
            title: Evidence::Missing,
            language: Evidence::Missing,
            kind: Evidence::Missing,
            clock: parse::Clock::default(),
            body_digest: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum Evidence<T> {
    #[default]
    Missing,
    Value(T),
    Conflict,
}

impl<T: Eq> Evidence<T> {
    fn include(&mut self, value: Self) {
        match (&*self, &value) {
            (_, Self::Missing) | (Self::Conflict, _) => {}
            (Self::Missing, _) => *self = value,
            (Self::Value(old), Self::Value(new)) if old == new => {}
            _ => *self = Self::Conflict,
        }
    }
}

fn language_code(raw: &str) -> Evidence<String> {
    let code = normalize(raw).replace('_', "-");
    let canonical = match code.as_str() {
        "" | "und" => return Evidence::Missing,
        "中文" | "国语" | "國語" | "chinese" | "chi" | "zho" | "cmn" => "zh",
        "简体" | "簡體" | "简体中文" | "簡體中文" | "简中" | "簡中" | "chs" | "hans" | "zh-cn"
        | "zh-sg" => "zh-hans",
        "繁体" | "繁體" | "繁体中文" | "繁體中文" | "繁中" | "cht" | "hant" | "zh-tw" | "zh-hk" => {
            "zh-hant"
        }
        "粤语" | "粵語" => "yue",
        "中英" | "双语" | "雙語" => "mul",
        "english" | "英语" | "英文" | "eng" => "en",
        "japanese" | "日语" | "日文" | "日本語" | "jpn" | "jp" => "ja",
        "korean" | "韩语" | "韩文" | "韓文" | "한국어" | "kor" | "kr" => "ko",
        "fra" | "fre" => "fr",
        "deu" | "ger" => "de",
        "spa" => "es",
        "por" => "pt",
        "rus" => "ru",
        "ita" => "it",
        "nld" | "dut" => "nl",
        "pol" => "pl",
        "tur" => "tr",
        "hin" => "hi",
        "tha" => "th",
        "vie" => "vi",
        "ind" => "id",
        "ara" => "ar",
        _ => &code,
    };
    let mut parts = canonical.split('-');
    let valid = parts.next().is_some_and(|base| {
        (2..=3).contains(&base.len()) && base.bytes().all(|byte| byte.is_ascii_lowercase())
    }) && parts.all(|part| {
        (2..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    });
    if valid {
        Evidence::Value(canonical.into())
    } else {
        Evidence::Conflict
    }
}

// The domain groups equivalent language names together. The editor uses
// three-letter codes for imports, including on containers without ID3.
pub(crate) fn editor_language(code: &str) -> &str {
    match code {
        "zh" => "zho",
        "en" => "eng",
        "ja" => "jpn",
        "ko" => "kor",
        "fr" => "fra",
        "de" => "deu",
        "es" => "spa",
        "pt" => "por",
        "ru" => "rus",
        "it" => "ita",
        "nl" => "nld",
        "pl" => "pol",
        "tr" => "tur",
        "hi" => "hin",
        "th" => "tha",
        "vi" => "vie",
        "id" => "ind",
        "ar" => "ara",
        _ => code,
    }
}

fn shared_language(first: &str, second: &str) -> Option<String> {
    let (base, specific) = if first.len() <= second.len() {
        (first, second)
    } else {
        (second, first)
    };
    (base == specific
        || specific
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('-')))
    .then(|| specific.into())
}

/// Embedded text uses `"lrc"`, which also accepts untimed text.
pub fn classify(text: &str, extension: &str) -> LyricState {
    analyze(text, extension).state
}

/// Truncation can turn a timestamp such as `[00:12.00]` into apparent text
/// like `[00`. Only complete lines may supply positive evidence. A prefix
/// alone can never prove absence of lyrics beyond the read limit.
pub fn analyze_prefix(bytes: &[u8], extension: &str) -> LyricAnalysis {
    if let Some(prefix) = encoding::complete_line_prefix(bytes) {
        let analysis = analyze_bytes(prefix, extension);
        if analysis.state == LyricState::Valid {
            return analysis;
        }
    }
    LyricAnalysis::unknown(LyricIssue::Truncated)
}

pub fn analyze(text: &str, extension: &str) -> LyricAnalysis {
    parse::analyze(text, extension).unwrap_or_else(LyricAnalysis::unknown)
}

pub fn analyze_bytes(bytes: &[u8], extension: &str) -> LyricAnalysis {
    encoding::analyze(bytes, extension).unwrap_or_else(LyricAnalysis::unknown)
}

pub(crate) fn preview_text(bytes: &[u8], extension: &str) -> Result<String, LyricIssue> {
    encoding::preview_text(bytes, extension).map(std::borrow::Cow::into_owned)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LyricSide {
    Source,
    Target,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LyricReason {
    DifferentCarrier,
    DifferentLanguage,
    DifferentKind,
    UncertainGroup,
    UncertainLanguage,
    UnknownContent,
    ValidContent,
    TrackTitle,
    Timeline,
    TimingPrecision,
    Completeness,
    Equal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LyricComparison {
    pub preferred: Option<LyricSide>,
    pub reason: LyricReason,
    /// A usable version may be preferred for display while both originals need preservation.
    pub preserve_both: bool,
}

/// Compare lyrics only after the caller has independently established same-track ownership.
/// A quality preference never grants ownership or permission to discard an input.
pub fn compare(
    source: (&LyricAnalysis, Option<&LyricGroup>),
    target: (&LyricAnalysis, Option<&LyricGroup>),
    track: LyricTrack<'_>,
) -> LyricComparison {
    use LyricReason as Reason;
    use LyricSide::{Source, Target};
    use LyricState::{Empty, Unknown, Valid};

    let keep = |preferred, reason| LyricComparison {
        preferred,
        reason,
        preserve_both: true,
    };
    let prefer = |preferred, reason| LyricComparison {
        preferred: Some(preferred),
        reason,
        preserve_both: false,
    };
    let ((source, source_group), (target, target_group)) = (source, target);
    let (Some(source_group), Some(target_group)) = (source_group, target_group) else {
        return keep(None, Reason::UncertainGroup);
    };
    if source_group.carrier != target_group.carrier {
        return keep(None, Reason::DifferentCarrier);
    }
    if source_group.kind != target_group.kind {
        return keep(None, Reason::DifferentKind);
    }
    if source_group.language != target_group.language {
        let reason = if source_group.language.is_some() && target_group.language.is_some() {
            Reason::DifferentLanguage
        } else {
            Reason::UncertainLanguage
        };
        return keep(None, reason);
    }

    let source_fit = source.fit(track);
    let target_fit = target.fit(track);
    let direction = |ordering| match ordering {
        Ordering::Greater => Some(Source),
        Ordering::Less => Some(Target),
        Ordering::Equal => None,
    };
    let prefer_suitable = |reason| {
        keep(
            direction(source.suitable_for(track).cmp(&target.suitable_for(track))),
            reason,
        )
    };
    if source.state == Unknown || target.state == Unknown {
        return prefer_suitable(Reason::UnknownContent);
    }
    if source_fit.title_conflicts() || target_fit.title_conflicts() {
        return prefer_suitable(Reason::TrackTitle);
    }
    if source_fit.timeline_conflicts() || target_fit.timeline_conflicts() {
        return prefer_suitable(Reason::Timeline);
    }
    match (source.state, target.state) {
        (Valid, Empty) => return prefer(Source, Reason::ValidContent),
        (Empty, Valid) => return prefer(Target, Reason::ValidContent),
        (Empty, Empty) => return prefer(Target, Reason::Equal),
        _ => {}
    }
    // Shared interjections or a chorus alone do not establish a common language.
    if source_group.language.is_none() && source.body_digest != target.body_digest {
        return keep(None, Reason::UncertainLanguage);
    }
    let title_matches = |fit: LyricFit| fit.track == LyricTrackMatch::Matches;
    let completeness = |analysis: &LyricAnalysis| {
        (
            analysis.completeness.distinct_lines,
            analysis.completeness.distinct_characters,
        )
    };
    for (ordering, reason) in [
        (
            title_matches(source_fit).cmp(&title_matches(target_fit)),
            Reason::TrackTitle,
        ),
        (source.timing.cmp(&target.timing), Reason::TimingPrecision),
        (
            completeness(source).cmp(&completeness(target)),
            Reason::Completeness,
        ),
    ] {
        if let Some(side) = direction(ordering) {
            return prefer(side, reason);
        }
    }
    prefer(Target, Reason::Equal)
}
