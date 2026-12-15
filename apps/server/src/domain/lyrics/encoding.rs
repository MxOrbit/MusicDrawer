use std::{borrow::Cow, str};

use encoding_rs::{
    BIG5, EUC_JP, EUC_KR, Encoding, GB18030, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252,
};

use super::{LyricAnalysis, LyricIssue, LyricState, parse, supported_extension};

const UNDECODABLE: LyricIssue = LyricIssue::Undecodable;

pub(super) fn analyze(bytes: &[u8], extension: &str) -> Result<LyricAnalysis, LyricIssue> {
    analyze_with_text(bytes, extension).map(|(_, analysis)| analysis)
}

pub(super) fn preview_text<'a>(
    bytes: &'a [u8],
    extension: &str,
) -> Result<Cow<'a, str>, LyricIssue> {
    if let Some(text) = unicode_text(bytes) {
        return text;
    }
    analyze_with_text(bytes, extension).map(|(text, _)| text)
}

fn unicode_text(bytes: &[u8]) -> Option<Result<Cow<'_, str>, LyricIssue>> {
    for (bom, little_endian) in [(&b"\xff\xfe\0\0"[..], true), (&b"\0\0\xfe\xff"[..], false)] {
        if let Some(body) = bytes.strip_prefix(bom) {
            return Some(utf32(body, little_endian).map(Cow::Owned));
        }
    }
    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        let body = &bytes[bom_len..];
        if encoding == UTF_8 {
            return Some(
                str::from_utf8(body)
                    .map(Cow::Borrowed)
                    .map_err(|_| UNDECODABLE),
            );
        }
        return Some(utf16(body, encoding == UTF_16LE).map(Cow::Owned));
    }
    if let Ok(text) = str::from_utf8(bytes)
        && !text.contains('\0')
    {
        return Some(Ok(Cow::Borrowed(text)));
    }
    if let Some(little_endian) = unmarked_utf16(bytes) {
        return Some(utf16(bytes, little_endian).map(Cow::Owned));
    }
    None
}

fn analyze_with_text<'a>(
    bytes: &'a [u8],
    extension: &str,
) -> Result<(Cow<'a, str>, LyricAnalysis), LyricIssue> {
    let extension = supported_extension(extension)?;
    if let Some(text) = unicode_text(bytes) {
        let text = text?;
        let analysis = parse::analyze(&text, extension)?;
        return Ok((text, analysis));
    }
    if let Some(label) = declared_encoding(bytes, extension) {
        let encoding = Encoding::for_label_no_replacement(label).ok_or(UNDECODABLE)?;
        if encoding == UTF_8 || encoding == UTF_16LE || encoding == UTF_16BE {
            return Err(UNDECODABLE);
        }
        let text = encoding
            .decode_without_bom_handling_and_without_replacement(bytes)
            .ok_or(UNDECODABLE)?;
        let analysis = parse::analyze(&text, extension)?;
        return Ok((text, analysis));
    }
    let mut accepted = None;
    for encoding in [GB18030, BIG5, SHIFT_JIS, EUC_JP, EUC_KR, WINDOWS_1252] {
        let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(bytes) else {
            continue;
        };
        if !resembles_text(&text, encoding) {
            continue;
        }
        let (encoded, _, replaced) = encoding.encode(&text);
        if replaced || encoded != bytes {
            continue;
        }
        if let Some(first) = &accepted {
            if first != &text {
                return Err(LyricIssue::AmbiguousEncoding);
            }
        } else {
            accepted = Some(text);
        }
    }
    let text = accepted.ok_or(UNDECODABLE)?;
    let analysis = parse::analyze(&text, extension)?;
    // A guess at a BOM-less legacy encoding can establish a visible body.
    // Metadata decoded by guesswork is insufficient evidence for empty cleanup.
    if analysis.state == LyricState::Empty {
        Err(LyricIssue::AmbiguousEncoding)
    } else {
        Ok((text, analysis))
    }
}

fn utf16(bytes: &[u8], little_endian: bool) -> Result<String, LyricIssue> {
    let (words, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() {
        return Err(UNDECODABLE);
    }
    let words = words.iter().copied().map(if little_endian {
        u16::from_le_bytes as fn([u8; 2]) -> u16
    } else {
        u16::from_be_bytes
    });
    char::decode_utf16(words)
        .collect::<Result<String, _>>()
        .map_err(|_| UNDECODABLE)
}

fn utf32(bytes: &[u8], little_endian: bool) -> Result<String, LyricIssue> {
    let (words, tail) = bytes.as_chunks::<4>();
    if !tail.is_empty() {
        return Err(UNDECODABLE);
    }
    let decode = if little_endian {
        u32::from_le_bytes as fn([u8; 4]) -> u32
    } else {
        u32::from_be_bytes
    };
    words
        .iter()
        .copied()
        .map(|word| char::from_u32(decode(word)).ok_or(UNDECODABLE))
        .collect()
}

pub(super) fn complete_line_prefix(bytes: &[u8]) -> Option<&[u8]> {
    let (width, little_endian) = match bytes {
        [0xff, 0xfe, 0, 0, ..] => (4, true),
        [0, 0, 0xfe, 0xff, ..] => (4, false),
        [0xff, 0xfe, ..] => (2, true),
        [0xfe, 0xff, ..] => (2, false),
        _ => unmarked_utf16(&bytes[..bytes.len() & !1]).map_or((1, true), |little| (2, little)),
    };
    let newline = |word: &[u8]| {
        let (letter, padding) = if little_endian {
            word.split_first()
        } else {
            word.split_last()
        }?;
        (matches!(letter, b'\r' | b'\n') && padding.iter().all(|byte| *byte == 0)).then_some(())
    };
    let index = bytes
        .chunks_exact(width)
        .rposition(|word| newline(word).is_some())?;
    let end = (index + 1) * width;
    Some(&bytes[..end])
}

fn unmarked_utf16(bytes: &[u8]) -> Option<bool> {
    let (words, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() {
        return None;
    }
    let mut little = 0;
    let mut big = 0;
    for &[low, high] in words {
        let ascii_text =
            |byte: u8| byte.is_ascii_graphic() || matches!(byte, b' ' | b'\r' | b'\n' | b'\t');
        match (low, high) {
            (low, 0) if ascii_text(low) => little += 1,
            (0, high) if ascii_text(high) => big += 1,
            _ => {}
        }
    }
    if big == 0 && little >= 2 {
        Some(true)
    } else if little == 0 && big >= 2 {
        Some(false)
    } else {
        None
    }
}

fn declared_encoding<'a>(bytes: &'a [u8], extension: &str) -> Option<&'a [u8]> {
    for line in bytes.split(|byte| matches!(byte, b'\r' | b'\n')).take(32) {
        let line = line.trim_ascii();
        let line = if extension == "lrc" {
            let Some(inner) = line
                .strip_prefix(b"[")
                .and_then(|line| line.strip_suffix(b"]"))
            else {
                continue;
            };
            inner
        } else {
            line
        };
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let (key, value) = line.split_at(colon);
        if key.eq_ignore_ascii_case(b"encoding") || key.eq_ignore_ascii_case(b"charset") {
            return Some(value[1..].trim_ascii());
        }
    }
    None
}

fn resembles_text(text: &str, encoding: &'static Encoding) -> bool {
    let hiragana_or_katakana = |c: char| matches!(c, '\u{3041}'..='\u{30fa}');
    let hangul = |c: char| matches!(c, '\u{ac00}'..='\u{d7a3}');
    if encoding == SHIFT_JIS || encoding == EUC_JP {
        return text.chars().any(hiragana_or_katakana) && !text.chars().any(hangul);
    }
    if encoding == EUC_KR {
        return text.chars().any(hangul) && !text.chars().any(hiragana_or_katakana);
    }
    if encoding == WINDOWS_1252 {
        return text.split(|c: char| !c.is_alphabetic()).any(|word| {
            word.chars().any(|c| c.is_ascii_alphabetic())
                && word.chars().any(|c| matches!(c, '\u{c0}'..='\u{24f}'))
        });
    }
    text.chars()
        .any(|c| matches!(c, '\u{3400}'..='\u{9fff}' | '\u{20000}'..='\u{3134a}'))
        && !text.chars().any(hangul)
        && !text.chars().any(hiragana_or_katakana)
}

/// Detect text that losslessly undoes a common UTF-8-as-Windows-1252 decoding.
pub(super) fn mojibake(text: &str) -> bool {
    if !text.contains(['Ã', 'Â', 'â', 'ð', 'ï']) {
        return false;
    }
    let (bytes, _, replaced) = WINDOWS_1252.encode(text);
    !replaced && bytes != text.as_bytes() && str::from_utf8(&bytes).is_ok()
}
