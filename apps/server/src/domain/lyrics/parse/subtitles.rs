use super::{
    Document, MALFORMED, Parsed, TimeFormat, lines, number, text, timestamp, timestamp_like,
};

pub(super) fn srt(input: &str, document: &mut Document) -> Parsed<()> {
    cues(lines(input), document, TimeFormat::Srt)
}

pub(super) fn vtt(input: &str, document: &mut Document) -> Parsed<()> {
    let mut lines = lines(input);
    let header = lines.next().ok_or(MALFORMED)?;
    if !header
        .strip_prefix("WEBVTT")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
        || header.contains("-->")
    {
        return Err(MALFORMED);
    }
    for line in lines.by_ref().take_while(|line| !line.is_empty()) {
        if line.contains("-->") || !vtt_header_metadata(line) {
            return Err(MALFORMED);
        }
        metadata(document, line);
    }
    cues(lines, document, TimeFormat::Vtt)
}

fn cues<'a>(
    mut lines: impl Iterator<Item = &'a str>,
    document: &mut Document,
    format: TimeFormat,
) -> Parsed<()> {
    let vtt = matches!(format, TimeFormat::Vtt);
    let style = if vtt {
        text::Style::Vtt
    } else {
        text::Style::Srt
    };
    while let Some(first) = lines.find(|line| !line.is_empty()) {
        if vtt && vtt_comment(first) {
            if first.contains("-->") {
                return Err(MALFORMED);
            }
            for line in lines.by_ref().take_while(|line| !line.is_empty()) {
                if line.contains("-->") {
                    return Err(MALFORMED);
                }
            }
            continue;
        }
        let timing = if first.contains("-->") {
            first
        } else if vtt || number(first).is_some() {
            lines.next().ok_or(MALFORMED)?
        } else {
            return Err(MALFORMED);
        };
        let (start, end) = cue_range(timing, format)?;
        let mut has_body = false;
        let mut previous_word = start;
        for line in lines.by_ref().take_while(|line| !line.is_empty()) {
            if line
                .split_once("-->")
                .is_some_and(|(start, _)| vtt || timestamp_like(start.trim()))
            {
                return Err(MALFORMED);
            }
            let body = text::body(line, style)?;
            has_body |= document.line(&body, true);
            if let (Some(first), Some(last)) = (body.first_word, body.last_word) {
                document.clock.inconsistent |=
                    body.disordered || first < previous_word || last > end;
                previous_word = last;
            }
        }
        if has_body {
            document.clock.add(start, end, true);
        }
    }
    Ok(())
}

fn vtt_comment(line: &str) -> bool {
    matches!(line, "NOTE" | "STYLE" | "REGION")
        || line
            .strip_prefix("NOTE")
            .is_some_and(|rest| rest.starts_with([' ', '\t']))
}

fn cue_range(line: &str, format: TimeFormat) -> Parsed<(u64, u64)> {
    let (start, end) = line.split_once("-->").ok_or(MALFORMED)?;
    let start = timestamp(start.trim(), format).ok_or(MALFORMED)?;
    let mut tail = end.split_ascii_whitespace();
    let end = tail
        .next()
        .and_then(|end| timestamp(end, format))
        .ok_or(MALFORMED)?;
    if start > end || (start == end && matches!(format, TimeFormat::Vtt)) {
        return Err(MALFORMED);
    }
    let mut seen = 0;
    for setting in tail {
        let (key, value) = setting.split_once(':').ok_or(MALFORMED)?;
        let field = match format {
            TimeFormat::Srt => srt_coordinate(key, value),
            TimeFormat::Vtt => vtt_setting(key, value),
            _ => None,
        }
        .ok_or(MALFORMED)?;
        let bit = 1 << field;
        if seen & bit != 0 {
            return Err(MALFORMED);
        }
        seen |= bit;
    }
    Ok((start, end))
}

fn srt_coordinate(key: &str, value: &str) -> Option<u8> {
    value.parse::<i32>().ok()?;
    match key {
        "X1" => Some(0),
        "X2" => Some(1),
        "Y1" => Some(2),
        "Y2" => Some(3),
        _ => None,
    }
}

fn vtt_setting(key: &str, value: &str) -> Option<u8> {
    let (value, alignment) = value
        .split_once(',')
        .map_or((value, None), |(value, part)| (value, Some(part)));
    let percentage = |value: &str| {
        value.strip_suffix('%').is_some_and(|digits| {
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
                && digits
                    .parse::<f64>()
                    .is_ok_and(|percent| (0.0..=100.0).contains(&percent))
        })
    };
    match key {
        "vertical" if alignment.is_none() && matches!(value, "rl" | "lr") => Some(0),
        "line"
            if (value == "auto" || value.parse::<i32>().is_ok() || percentage(value))
                && alignment.is_none_or(|part| matches!(part, "start" | "center" | "end")) =>
        {
            Some(1)
        }
        "position"
            if (value == "auto" || percentage(value))
                && alignment.is_none_or(|part| {
                    matches!(part, "line-left" | "center" | "line-right" | "auto")
                }) =>
        {
            Some(2)
        }
        "size" if alignment.is_none() && percentage(value) => Some(3),
        "align"
            if alignment.is_none()
                && matches!(
                    value,
                    "start" | "center" | "middle" | "end" | "left" | "right"
                ) =>
        {
            Some(4)
        }
        "region" if alignment.is_none() && !value.is_empty() => Some(5),
        _ => None,
    }
}

fn vtt_header_metadata(line: &str) -> bool {
    if let Some(mapping) = line.strip_prefix("X-TIMESTAMP-MAP=") {
        let Some((first, second)) = mapping.split_once(',') else {
            return false;
        };
        let valid_mapping = |local: &str, media: &str| {
            local
                .strip_prefix("LOCAL:")
                .and_then(|value| timestamp(value, TimeFormat::Vtt))
                .is_some()
                && media
                    .strip_prefix("MPEGTS:")
                    .and_then(number)
                    .is_some_and(|tick| tick < 1 << 33)
        };
        return valid_mapping(first, second) || valid_mapping(second, first);
    }
    line.split_once(':').is_some_and(|(key, _)| {
        matches!(
            key.trim().to_ascii_lowercase().as_str(),
            "title" | "kind" | "language" | "lang" | "type" | "encoding" | "charset"
        )
    })
}

fn metadata(document: &mut Document, line: &str) {
    let Some((key, value)) = line.split_once(':') else {
        return;
    };
    match key.trim().to_ascii_lowercase().as_str() {
        "title" => document.set_title(value),
        "language" | "lang" => document.set_language(value),
        "kind" | "type" => document.set_kind(value),
        _ => {}
    }
}

pub(super) fn ass(input: &str, document: &mut Document) -> Parsed<()> {
    let mut section = AssSection::None;
    let mut layout = EventFormat {
        start: 1,
        end: 2,
        text: 9,
    };
    for line in lines(input).filter(|line| !line.is_empty() && !line.starts_with(';')) {
        if let Some(name) = line.strip_prefix('[') {
            let name = name.strip_suffix(']').ok_or(MALFORMED)?;
            section = match name.to_ascii_lowercase().as_str() {
                "script info" => AssSection::Info,
                "events" => AssSection::Events,
                "v4 styles" | "v4+ styles" | "v4++ styles" | "aegisub project garbage" => {
                    AssSection::Headers
                }
                // Binary resource blocks aren't empty lyrics.
                _ => return Err(MALFORMED),
            };
            continue;
        }
        let (key, value) = line.split_once(':').ok_or(MALFORMED)?;
        let key = key.trim().to_ascii_lowercase();
        if !matches!(section, AssSection::Events)
            && matches!(
                key.as_str(),
                "dialogue" | "comment" | "picture" | "sound" | "movie" | "command"
            )
        {
            return Err(MALFORMED);
        }
        match section {
            AssSection::None => return Err(MALFORMED),
            AssSection::Info => metadata(document, line),
            AssSection::Headers => {}
            AssSection::Events => match key.as_str() {
                "format" => layout = EventFormat::parse(value)?,
                "comment" => {}
                "dialogue" => layout.dialogue(value, document)?,
                _ => return Err(MALFORMED),
            },
        }
    }
    if matches!(section, AssSection::None) {
        Err(MALFORMED)
    } else {
        Ok(())
    }
}

enum AssSection {
    None,
    Info,
    Headers,
    Events,
}

struct EventFormat {
    start: usize,
    end: usize,
    text: usize,
}

impl EventFormat {
    fn parse(value: &str) -> Parsed<Self> {
        let fields: Vec<_> = value.split(',').map(str::trim).collect();
        let index = |name: &str| {
            let mut hits = fields
                .iter()
                .enumerate()
                .filter(|(_, field)| field.eq_ignore_ascii_case(name));
            let (index, _) = hits.next()?;
            hits.next().is_none().then_some(index)
        };
        let start = index("start").ok_or(MALFORMED)?;
        let end = index("end").ok_or(MALFORMED)?;
        let text = index("text").ok_or(MALFORMED)?;
        if text + 1 != fields.len() {
            return Err(MALFORMED);
        }
        Ok(Self { start, end, text })
    }

    fn dialogue(&self, value: &str, document: &mut Document) -> Parsed<()> {
        let mut start = None;
        let mut end = None;
        let mut payload = None;
        for (index, field) in value.splitn(self.text + 1, ',').enumerate() {
            match index {
                index if index == self.start => start = timestamp(field.trim(), TimeFormat::Ass),
                index if index == self.end => end = timestamp(field.trim(), TimeFormat::Ass),
                index if index == self.text => payload = Some(field),
                _ => {}
            }
        }
        let (start, end) = start
            .zip(end)
            .filter(|(start, end)| start <= end)
            .ok_or(MALFORMED)?;
        let body = text::body(payload.ok_or(MALFORMED)?, text::Style::Ass)?;
        if document.line(&body, true) {
            document.clock.add(start, end, false);
            document.clock.inconsistent |= body.karaoke_ms > end - start;
        }
        Ok(())
    }
}
