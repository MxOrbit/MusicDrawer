mod subtitles;
mod text;

use std::collections::HashSet;

use super::{
    Evidence, LyricAnalysis, LyricCompleteness, LyricIssue, LyricKind, LyricState, LyricTimeline,
    LyricTiming, language_code, normalize, shared_language, supported_extension,
};

type Parsed<T> = Result<T, LyricIssue>;
const MALFORMED: LyricIssue = LyricIssue::MalformedFormat;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Clock {
    last: Option<u64>,
    previous: Option<u64>,
    offset: i32,
    inconsistent: bool,
}

impl Clock {
    fn add(&mut self, start: u64, end: u64, ordered: bool) {
        self.inconsistent |= ordered && self.previous.is_some_and(|previous| previous > start);
        self.previous = Some(start);
        self.last = Some(self.last.unwrap_or_default().max(end));
    }

    pub(super) fn fit(&self, duration_ms: Option<u64>) -> LyricTimeline {
        let Some(last) = self.last else {
            return LyricTimeline::Untimed;
        };
        if self.inconsistent {
            return LyricTimeline::Inconsistent;
        }
        let adjusted = i128::from(last) + i128::from(self.offset);
        if adjusted < 0 {
            return LyricTimeline::OutsideDuration;
        }
        match duration_ms.filter(|duration| *duration > 0) {
            // Subtitle encoders commonly round the last cue beyond the audio end.
            Some(duration) if adjusted > i128::from(duration) + 2_000 => {
                LyricTimeline::OutsideDuration
            }
            Some(_) => LyricTimeline::WithinDuration,
            None => LyricTimeline::Unverified,
        }
    }
}

#[derive(Default)]
struct Document {
    title: Evidence<String>,
    language: Evidence<String>,
    kind: Evidence<LyricKind>,
    offset: Option<i32>,
    clock: Clock,
    completeness: LyricCompleteness,
    body: HashSet<blake3::Hash>,
    body_digest: blake3::Hasher,
    timed_lines: usize,
    word_lines: usize,
}

impl Document {
    fn set_title(&mut self, value: &str) {
        let value = normalize(value);
        if !value.is_empty() {
            self.title.include(Evidence::Value(value));
        }
    }

    fn set_language(&mut self, value: &str) {
        let value = language_code(value);
        if let (Evidence::Value(old), Evidence::Value(new)) = (&self.language, &value)
            && let Some(language) = shared_language(old, new)
        {
            self.language = Evidence::Value(language);
        } else {
            self.language.include(value);
        }
    }

    fn set_kind(&mut self, value: &str) {
        let kind = match normalize(value).as_str() {
            "" => Evidence::Missing,
            "lyrics" | "lyric" | "original" | "captions" => Evidence::Value(LyricKind::Lyrics),
            "translation" | "translated" | "trans" | "翻译" | "翻譯" => {
                Evidence::Value(LyricKind::Translation)
            }
            "romanization" | "romaji" | "pinyin" | "transliteration" => {
                Evidence::Value(LyricKind::Romanization)
            }
            "subtitle" | "subtitles" => Evidence::Value(LyricKind::Subtitles),
            _ => Evidence::Conflict,
        };
        self.kind.include(kind);
    }

    fn line(&mut self, body: &text::Body, timed: bool) -> bool {
        let Some((hash, characters)) = body.summary() else {
            return false;
        };
        self.completeness.lines += 1;
        self.timed_lines += usize::from(timed);
        self.word_lines += usize::from(timed && body.word_segments >= 2);
        self.body_digest.update(hash.as_bytes());
        if self.body.insert(hash) {
            self.completeness.distinct_lines += 1;
            self.completeness.distinct_characters += characters;
        }
        true
    }

    fn finish(mut self) -> LyricAnalysis {
        self.clock.offset = self.offset.unwrap_or_default();
        let state = if self.completeness.lines == 0 {
            LyricState::Empty
        } else {
            LyricState::Valid
        };
        let timing = if self.timed_lines == 0 {
            LyricTiming::Plain
        } else if self.word_lines >= self.completeness.lines.div_ceil(2) {
            LyricTiming::Word
        } else {
            LyricTiming::Line
        };
        LyricAnalysis {
            state,
            issue: None,
            timing,
            completeness: self.completeness,
            title: self.title,
            language: self.language,
            kind: self.kind,
            clock: self.clock,
            body_digest: (state == LyricState::Valid).then(|| self.body_digest.finalize()),
        }
    }
}

pub(super) fn analyze(input: &str, extension: &str) -> Parsed<LyricAnalysis> {
    analyze_with_lines(input, extension, |_| {})
}

pub(super) fn analyze_with_lines(
    input: &str,
    extension: &str,
    on_line: impl FnMut(&str),
) -> Parsed<LyricAnalysis> {
    let extension = supported_extension(extension)?;
    if input.chars().any(text::corrupt) || super::encoding::mojibake(input) {
        return Err(LyricIssue::CorruptText);
    }
    let mut document = Document::default();
    let input = input.trim_matches(text::blank);
    if !input.is_empty() {
        match extension {
            "lrc" => lrc(input, &mut document, on_line)?,
            "srt" => subtitles::srt(input, &mut document)?,
            "ass" => subtitles::ass(input, &mut document)?,
            "vtt" => subtitles::vtt(input, &mut document)?,
            _ => unreachable!(),
        }
    }
    Ok(document.finish())
}

fn lines(input: &str) -> impl Iterator<Item = &str> {
    input
        .split('\n')
        .flat_map(|line| line.strip_suffix('\r').unwrap_or(line).split('\r'))
        .map(|line| line.trim_matches(text::blank))
}

fn lrc(input: &str, document: &mut Document, mut on_line: impl FnMut(&str)) -> Parsed<()> {
    let mut previous_word_end = None;
    for mut line in lines(input) {
        let mut first = None;
        let mut last = None::<u64>;
        while let Some(tag) = line.strip_prefix('[') {
            let Some((tag, rest)) = tag.split_once(']') else {
                if timestamp_like(tag) || lrc_metadata(tag) {
                    return Err(MALFORMED);
                }
                break;
            };
            if timestamp_like(tag) {
                let time = timestamp(tag, TimeFormat::Lrc).ok_or(MALFORMED)?;
                first.get_or_insert(time);
                last = Some(last.unwrap_or_default().max(time));
            } else if let Some((name, value)) = tag.split_once(':').filter(|_| lrc_metadata(tag)) {
                let value = value.trim();
                match name.trim().to_ascii_lowercase().as_str() {
                    "ti" | "title" => document.set_title(value),
                    "la" | "lang" | "language" => document.set_language(value),
                    "type" | "kind" => document.set_kind(value),
                    "offset" if !value.is_empty() => {
                        let offset = value.parse().map_err(|_| MALFORMED)?;
                        if document.offset.is_some_and(|old| old != offset) {
                            document.clock.inconsistent = true;
                        }
                        document.offset = Some(offset);
                    }
                    _ => {}
                }
            } else {
                break;
            }
            line = rest.trim_start_matches(text::blank);
        }
        let body = text::body(line, text::Style::Lrc)?;
        on_line(line);
        let timed = first.or(body.first_word);
        if document.line(&body, timed.is_some())
            && let Some(start) = timed
        {
            let earliest_word = body.first_word.unwrap_or(start);
            let end = last.unwrap_or(start).max(body.last_word.unwrap_or(start));
            document.clock.inconsistent |= body.disordered
                || earliest_word < start
                || previous_word_end.is_some_and(|end| end > start);
            previous_word_end = body.last_word;
            document.clock.add(start, end, true);
        }
    }
    Ok(())
}

fn lrc_metadata(tag: &str) -> bool {
    tag.split_once(':').is_some_and(|(name, _)| {
        matches!(
            name.trim().to_ascii_lowercase().as_str(),
            "ti" | "title"
                | "ar"
                | "artist"
                | "al"
                | "album"
                | "au"
                | "author"
                | "ly"
                | "lyricist"
                | "composer"
                | "by"
                | "offset"
                | "length"
                | "re"
                | "ve"
                | "id"
                | "la"
                | "lang"
                | "language"
                | "type"
                | "kind"
                | "encoding"
                | "charset"
                | "tool"
                | "editor"
        )
    })
}

#[derive(Clone, Copy)]
enum TimeFormat {
    Lrc,
    Srt,
    Vtt,
    Ass,
}

fn timestamp_like(text: &str) -> bool {
    text.as_bytes().first().is_some_and(u8::is_ascii_digit) && text.contains(':')
}

fn timestamp(raw: &str, format: TimeFormat) -> Option<u64> {
    let mut fields = raw.split(':');
    let first = fields.next()?;
    let second = fields.next()?;
    let third = fields.next();
    if fields.next().is_some() {
        return None;
    }
    let (hours, minutes, seconds) = match (format, third) {
        (TimeFormat::Srt | TimeFormat::Ass, None) => return None,
        (TimeFormat::Lrc, Some(fraction)) => {
            let seconds = number(second)?;
            let precision = fraction.len();
            if seconds >= 60 || second.len() != 2 || !(1..=3).contains(&precision) {
                return None;
            }
            return number(first)?
                .checked_mul(60)?
                .checked_add(seconds)?
                .checked_mul(1_000)?
                .checked_add(number(fraction)? * 10_u64.pow(3 - precision as u32));
        }
        (_, Some(seconds)) if second.len() == 2 && number(second)? < 60 => {
            (number(first)?, number(second)?, seconds)
        }
        (_, Some(_)) => return None,
        (_, None) => (0, number(first)?, second),
    };
    let parts = match format {
        TimeFormat::Srt => seconds.split_once([',', '.']),
        _ => seconds.split_once('.'),
    };
    let (seconds, milliseconds) = if let Some((seconds, ms)) = parts {
        let max_precision = match format {
            TimeFormat::Ass => 2,
            _ => 3,
        };
        if ms.len() > max_precision
            || matches!(format, TimeFormat::Srt | TimeFormat::Vtt) && ms.len() != 3
        {
            return None;
        }
        (seconds, number(ms)? * 10_u64.pow(3 - ms.len() as u32))
    } else if matches!(format, TimeFormat::Lrc) {
        (seconds, 0)
    } else {
        return None;
    };
    let value = number(seconds)?;
    if value >= 60 || seconds.len() != 2 {
        return None;
    }
    hours
        .checked_mul(60)?
        .checked_add(minutes)?
        .checked_mul(60)?
        .checked_add(value)?
        .checked_mul(1_000)?
        .checked_add(milliseconds)
}

fn number(raw: &str) -> Option<u64> {
    (!raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| raw.parse().ok())
        .flatten()
}
