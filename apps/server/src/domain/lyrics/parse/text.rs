use unicode_normalization::UnicodeNormalization;

use super::{MALFORMED, Parsed, TimeFormat, number, timestamp, timestamp_like};

pub(super) fn blank(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{feff}' | '\u{200b}'..='\u{200f}' | '\u{2060}')
}

pub(super) fn corrupt(c: char) -> bool {
    (c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
        || matches!(c, '\u{fffd}' | '\u{fdd0}'..='\u{fdef}')
        || (c as u32 & 0xffff) >= 0xfffe
}

#[derive(Clone, Copy)]
pub(super) enum Style {
    Lrc,
    Srt,
    Ass,
    Vtt,
}

#[derive(Default)]
pub(super) struct Body {
    hash: blake3::Hasher,
    symbols: blake3::Hasher,
    characters: usize,
    visible: usize,
    separator: bool,
    pub(super) first_word: Option<u64>,
    pub(super) last_word: Option<u64>,
    pub(super) disordered: bool,
    pub(super) word_segments: usize,
    pub(super) karaoke_ms: u64,
    starts_segment: bool,
    drawing: bool,
    drawn: bool,
}

impl Body {
    fn append(&mut self, value: &str) {
        if self.drawing {
            self.drawn |= !value.chars().all(blank);
            return;
        }
        for c in value.nfkc().flat_map(char::to_lowercase) {
            if blank(c) {
                self.separator = self.characters > 0;
                continue;
            }
            self.visible += 1;
            if self.starts_segment {
                self.word_segments += 1;
                self.starts_segment = false;
            }
            let mut buf = [0; 4];
            let bytes = c.encode_utf8(&mut buf).as_bytes();
            self.symbols.update(bytes);
            if c.is_alphanumeric() {
                if self.separator {
                    self.hash.update(b" ");
                    self.separator = false;
                }
                self.hash.update(bytes);
                self.characters += 1;
            }
        }
    }

    fn word(&mut self, time: u64) {
        self.disordered |= self.last_word.is_some_and(|last| last > time);
        self.first_word.get_or_insert(time);
        self.starts_segment |= self.last_word != Some(time);
        self.last_word = Some(time);
    }

    pub(super) fn summary(&self) -> Option<(blake3::Hash, usize)> {
        if self.characters > 0 {
            Some((self.hash.finalize(), self.characters))
        } else if self.visible > 0 {
            Some((self.symbols.finalize(), 1))
        } else {
            None
        }
    }
}

pub(super) fn body(mut input: &str, style: Style) -> Parsed<Body> {
    let mut body = Body::default();
    let ass = matches!(style, Style::Ass);
    let markers: &[_] = if ass { &['{', '\\'] } else { &['<', '&'] };
    while let Some(index) = input.find(markers) {
        body.append(&input[..index]);
        let raw = &input[index..];
        if let Some(rest) = markup(raw, style, &mut body)? {
            input = rest;
        } else {
            body.append(&raw[..1]);
            input = &raw[1..];
        }
    }
    body.append(input);
    if body.drawn && body.visible == 0 {
        return Err(MALFORMED);
    }
    Ok(body)
}

fn markup<'a>(raw: &'a str, style: Style, body: &mut Body) -> Parsed<Option<&'a str>> {
    if matches!(style, Style::Ass) {
        return ass_markup(raw, body);
    }
    if let Some(raw) = raw.strip_prefix('&')
        && let Some((entity, rest)) = bounded_tag(raw, b';', 12)
        && let Some(c) = entity_char(entity)
    {
        if corrupt(c) {
            return Err(MALFORMED);
        }
        body.append(c.encode_utf8(&mut [0; 4]));
        return Ok(Some(rest));
    }
    let Some(raw) = raw.strip_prefix('<') else {
        return Ok(None);
    };
    let time_style = match style {
        Style::Lrc => Some(TimeFormat::Lrc),
        Style::Vtt => Some(TimeFormat::Vtt),
        _ => None,
    };
    let Some((tag, rest)) = bounded_tag(raw, b'>', 256) else {
        return if time_style.is_some() && looks_like_word_time(raw) {
            Err(MALFORMED)
        } else {
            Ok(None)
        };
    };
    if let Some(format) = time_style
        && timestamp_like(tag)
    {
        body.word(timestamp(tag, format).ok_or(MALFORMED)?);
        return Ok(Some(rest));
    }
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let name = tag.split([' ', '\t', '.', '/']).next().unwrap_or_default();
    if name.eq_ignore_ascii_case("br") {
        body.append(" ");
        return Ok(Some(rest));
    }
    Ok(matches!(
        name.to_ascii_lowercase().as_str(),
        "b" | "i" | "u" | "s" | "font" | "c" | "v" | "lang" | "ruby" | "rt"
    )
    .then_some(rest))
}

fn bounded_tag(raw: &str, end: u8, max_len: usize) -> Option<(&str, &str)> {
    let index = raw
        .bytes()
        .take(max_len + 1)
        .take_while(|byte| *byte != b'<')
        .position(|byte| byte == end)?;
    Some((&raw[..index], &raw[index + 1..]))
}

fn looks_like_word_time(raw: &str) -> bool {
    let mut prefix = raw.bytes().take(12).peekable();
    prefix.peek().is_some_and(u8::is_ascii_digit)
        && prefix.find(|byte| !byte.is_ascii_digit()) == Some(b':')
}

fn ass_markup<'a>(raw: &'a str, body: &mut Body) -> Parsed<Option<&'a str>> {
    if let Some(rest) = raw
        .strip_prefix("\\N")
        .or_else(|| raw.strip_prefix("\\n"))
        .or_else(|| raw.strip_prefix("\\h"))
    {
        body.append(" ");
        return Ok(Some(rest));
    }
    let Some(tags) = raw.strip_prefix("{\\") else {
        return Ok(None);
    };
    let (tags, rest) = tags.split_once('}').ok_or(MALFORMED)?;
    for tag in tags.split('\\') {
        let name = tag.trim_end_matches(|c: char| c.is_ascii_digit());
        if matches!(name, "k" | "K" | "kf" | "ko") {
            let duration = number(&tag[name.len()..]).ok_or(MALFORMED)?;
            if duration > 0 {
                let ms = duration.checked_mul(10).ok_or(MALFORMED)?;
                body.karaoke_ms = body.karaoke_ms.checked_add(ms).ok_or(MALFORMED)?;
                body.starts_segment = true;
            }
        } else if name == "p" {
            body.drawing = number(&tag[name.len()..]).ok_or(MALFORMED)? != 0;
        }
    }
    Ok(Some(rest))
}

fn entity_char(entity: &str) -> Option<char> {
    Some(match entity {
        "nbsp" => '\u{a0}',
        "lrm" => '\u{200e}',
        "rlm" => '\u{200f}',
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let digits = entity.strip_prefix('#')?;
            let value = if let Some(hex) = digits.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                digits.parse().ok()?
            };
            char::from_u32(value)?
        }
    })
}
