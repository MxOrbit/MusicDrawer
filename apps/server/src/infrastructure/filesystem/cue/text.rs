use std::{borrow::Cow, collections::BTreeMap, ops::Range};

use anyhow::{Context, Result, anyhow, bail, ensure};
use encoding_rs::{BIG5, Encoding, GB18030, SHIFT_JIS, WINDOWS_1252};

use super::split_path;

#[derive(Clone, Copy)]
enum Codec {
    Utf8,
    Utf16 { little_endian: bool },
    Legacy(&'static Encoding),
}

struct Document<'a> {
    text: Cow<'a, str>,
    bom: &'a [u8],
    codec: Codec,
}

fn documents(bytes: &[u8]) -> Result<Vec<Document<'_>>> {
    for (bom, little_endian) in [
        (b"\xff\xfe".as_slice(), true),
        (b"\xfe\xff".as_slice(), false),
    ] {
        if let Some(body) = bytes.strip_prefix(bom) {
            let (words, remainder) = body.as_chunks::<2>();
            ensure!(remainder.is_empty(), "Truncated UTF-16 CUE");
            let words = words.iter().copied().map(if little_endian {
                u16::from_le_bytes as fn([u8; 2]) -> u16
            } else {
                u16::from_be_bytes
            });
            let text = char::decode_utf16(words).collect::<Result<String, _>>()?;
            return Ok(vec![Document {
                text: text.into(),
                bom,
                codec: Codec::Utf16 { little_endian },
            }]);
        }
    }
    let (bom, body) = bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .map_or((&[][..], bytes), |body| (&bytes[..3], body));
    if let Ok(text) = std::str::from_utf8(body) {
        return Ok(vec![Document {
            text: text.into(),
            bom,
            codec: Codec::Utf8,
        }]);
    }
    ensure!(bom.is_empty(), "Invalid UTF-8 CUE with BOM");

    // Unmarked legacy encodings overlap. Try only byte-preserving decodes and
    // let the caller's exact path map disambiguate their FILE arguments.
    let mut candidates = Vec::new();
    for encoding in [GB18030, BIG5, SHIFT_JIS, WINDOWS_1252] {
        if let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(body) {
            let (encoded, _, replaced) = encoding.encode(&text);
            if !replaced && encoded == body {
                candidates.push(Document {
                    text,
                    bom,
                    codec: Codec::Legacy(encoding),
                });
            }
        }
    }
    ensure!(!candidates.is_empty(), "Unrecognized CUE encoding");
    Ok(candidates)
}

impl Document<'_> {
    fn encode(&self, text: &str) -> Result<Vec<u8>> {
        let mut bytes = self.bom.to_vec();
        match self.codec {
            Codec::Utf8 => bytes.extend_from_slice(text.as_bytes()),
            Codec::Utf16 { little_endian } => {
                for word in text.encode_utf16() {
                    bytes.extend(if little_endian {
                        word.to_le_bytes()
                    } else {
                        word.to_be_bytes()
                    });
                }
            }
            Codec::Legacy(encoding) => {
                let (body, _, replaced) = encoding.encode(text);
                ensure!(
                    !replaced,
                    "New FILE argument cannot be represented in the CUE encoding"
                );
                bytes.extend_from_slice(&body);
            }
        }
        Ok(bytes)
    }
}

struct FileDirective<'a> {
    argument: &'a str,
    span: Range<usize>,
    line: usize,
    quoted: bool,
}

impl FileDirective<'_> {
    fn resolve(&self, parent: &str) -> Result<String> {
        resolve(parent, self.argument).with_context(|| format!("CUE FILE on line {}", self.line))
    }
}

fn cue_lines(text: &str) -> impl Iterator<Item = (&str, usize, usize)> {
    let mut offset = 0;
    let mut line_number = 1;
    let mut after_cr = false;
    text.split_inclusive(['\r', '\n']).filter_map(move |line| {
        let start = offset;
        offset += line.len();
        let skip = after_cr && line == "\n";
        after_cr = line.ends_with('\r');
        if skip {
            return None;
        }
        let number = line_number;
        line_number += 1;
        Some((line, start, number))
    })
}

fn references_in<'a>(text: &'a str, parent: &str) -> Result<Vec<(FileDirective<'a>, String)>> {
    ensure!(!text.contains('\0'), "CUE contains NUL characters");
    let mut references = Vec::new();
    for (line, offset, number) in cue_lines(text) {
        if let Some(file) = parse_file(line, offset, number)? {
            let source = file.resolve(parent)?;
            references.push((file, source));
        }
    }
    ensure!(!references.is_empty(), "CUE has no FILE directives");
    Ok(references)
}

fn parse_file(line: &str, offset: usize, number: usize) -> Result<Option<FileDirective<'_>>> {
    let content = line.trim_ascii_start();
    let (keyword, rest) = first_word(content);
    ensure!(
        !keyword
            .as_bytes()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"FILE\"")),
        "Malformed CUE FILE directive on line {number}"
    );
    if !keyword.eq_ignore_ascii_case("FILE") {
        return Ok(None);
    }
    let argument = rest.trim_ascii_start();
    let invalid = || anyhow!("Malformed CUE FILE directive on line {number}");
    let (name, tail, quoted) = if let Some(inner) = argument.strip_prefix('"') {
        let (name, tail) = inner.split_once('"').ok_or_else(invalid)?;
        (name, tail, true)
    } else {
        let (name, tail) = first_word(argument);
        (name, tail, false)
    };
    let (kind, trailer) = first_word(tail.trim_ascii_start());
    ensure!(
        !name.is_empty()
            && tail.starts_with(|c: char| c.is_ascii_whitespace())
            && !kind.is_empty()
            && kind
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            && trailer.trim_ascii().is_empty(),
        invalid()
    );
    let start = offset + line.len() - argument.len();
    let end = start + name.len() + if quoted { 2 } else { 0 };
    Ok(Some(FileDirective {
        argument: name,
        span: start..end,
        line: number,
        quoted,
    }))
}

fn first_word(text: &str) -> (&str, &str) {
    text.split_at(
        text.find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(text.len()),
    )
}

fn resolve(parent: &str, name: &str) -> Result<String> {
    ensure!(
        !name.starts_with(['/', '\\'])
            && !name.contains(['"', ':'])
            && !name.chars().any(char::is_control),
        "Unsafe absolute or invalid CUE reference {name:?}"
    );
    let mut parts: Vec<_> = parent.split('/').filter(|part| !part.is_empty()).collect();
    let mut input = name.split(['/', '\\']).peekable();
    let mut named = false;
    while let Some(part) = input.next() {
        match part {
            "" if input.peek().is_some() => {}
            "" => bail!("CUE FILE references a directory {name:?}"),
            "." | ".." if input.peek().is_none() => {
                bail!("CUE FILE references a directory {name:?}")
            }
            "." => {}
            ".." => {
                ensure!(!named, "Ambiguous CUE FILE directory traversal {name:?}");
                ensure!(
                    parts.pop().is_some(),
                    "CUE FILE escapes the music root {name:?}"
                );
            }
            _ => {
                parts.push(part);
                named = true;
            }
        }
    }
    Ok(parts.join("/"))
}

fn relative_path(parent: &str, target: &str, separator: char) -> String {
    let base = parent.split('/').filter(|part| !part.is_empty());
    let dest: Vec<_> = target.split('/').collect();
    // The final component of `target` is always the filename.
    let common = base
        .clone()
        .zip(&dest[..dest.len() - 1])
        .take_while(|(left, right)| left == *right)
        .count();
    let mut path = String::new();
    for _ in common..base.count() {
        path.push_str("..");
        path.push(separator);
    }
    for part in &dest[common..] {
        if !path.is_empty() && !path.ends_with(separator) {
            path.push(separator);
        }
        path.push_str(part);
    }
    path
}

fn choose<T: Eq>(
    bytes: &[u8],
    mut use_document: impl FnMut(&Document<'_>) -> Result<T>,
) -> Result<T> {
    let mut accepted = None;
    let mut failure = None;
    for document in documents(bytes)? {
        match use_document(&document) {
            Ok(value) => {
                ensure!(
                    accepted.as_ref().is_none_or(|other| other == &value),
                    "Ambiguous CUE encoding or FILE references"
                );
                accepted = Some(value);
            }
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    accepted.ok_or_else(|| failure.unwrap_or_else(|| anyhow!("Unrecognized CUE encoding")))
}

pub(super) fn references(bytes: &[u8], parent: &str) -> Result<Vec<String>> {
    choose(bytes, |doc| {
        Ok(references_in(&doc.text, parent)?
            .into_iter()
            .map(|(_, source)| source)
            .collect())
    })
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct AudioSheet {
    pub(crate) references: Vec<String>,
    pub(crate) issue: Option<String>,
}

/// Observe album evidence from captured CUE bytes without opening referenced paths.
pub(crate) fn inspect_audio(bytes: &[u8], parent: &str) -> Option<AudioSheet> {
    let mut candidates = documents(bytes)
        .ok()?
        .into_iter()
        .filter_map(|doc| inspect_audio_document(&doc.text, parent));
    let sheet = candidates.next()?;
    if candidates.any(|other| other != sheet) {
        return Some(AudioSheet {
            issue: Some("Ambiguous CUE encoding or FILE references".into()),
            ..AudioSheet::default()
        });
    }
    Some(sheet)
}

fn inspect_audio_document(text: &str, parent: &str) -> Option<AudioSheet> {
    let mut sheet = AudioSheet::default();
    let mut has_file = false;
    let mut has_audio = false;
    for (line, offset, number) in cue_lines(text) {
        let issue = match parse_file(line, offset, number) {
            Ok(Some(file)) => match file.resolve(parent) {
                Ok(path) => {
                    sheet.references.push(path);
                    None
                }
                Err(_) => Some("has an unsafe or invalid reference"),
            },
            Ok(None) => {
                has_audio |= is_audio_track(line);
                continue;
            }
            Err(_) => Some("cannot be parsed"),
        };
        has_file = true;
        if let Some(issue) = issue {
            sheet
                .issue
                .get_or_insert_with(|| format!("CUE FILE on line {number} {issue}"));
        }
    }
    if text.contains('\0') {
        sheet
            .issue
            .get_or_insert_with(|| "CUE contains NUL characters".into());
    }
    (has_file && has_audio).then_some(sheet)
}

fn is_audio_track(line: &str) -> bool {
    let mut words = line.split_ascii_whitespace();
    let (Some(track), Some(number), Some(kind)) = (words.next(), words.next(), words.next()) else {
        return false;
    };
    track.eq_ignore_ascii_case("TRACK")
        && number.parse::<u8>().is_ok_and(|number| number > 0)
        && kind.eq_ignore_ascii_case("AUDIO")
        && words.next().is_none()
}

pub(super) fn rewrite(
    bytes: &[u8],
    source_parent: &str,
    target_parent: &str,
    paths: &BTreeMap<String, String>,
) -> Result<Vec<u8>> {
    let (_, rewritten) = choose(bytes, |doc| {
        let references = references_in(&doc.text, source_parent)?;
        let mut rewritten = String::with_capacity(doc.text.len());
        let mut position = 0;
        for (reference, source) in &references {
            let target = paths.get(source).with_context(|| {
                format!(
                    "No confirmed final path for CUE FILE {:?} on line {}",
                    source, reference.line
                )
            })?;
            ensure!(
                split_path(target).is_some()
                    && !target.contains(['"', ':'])
                    && !target.chars().any(char::is_control),
                "Unsafe final path for CUE FILE {:?} on line {}",
                source,
                reference.line
            );
            if resolve(target_parent, reference.argument).as_ref().ok() == Some(target) {
                continue;
            }
            let separator = reference
                .argument
                .chars()
                .find(|c| matches!(c, '/' | '\\'))
                .unwrap_or('/');
            let replacement = relative_path(target_parent, target, separator);
            let quote = reference.quoted || replacement.contains(char::is_whitespace);
            rewritten.push_str(&doc.text[position..reference.span.start]);
            if quote {
                rewritten.push('"');
            }
            rewritten.push_str(&replacement);
            if quote {
                rewritten.push('"');
            }
            position = reference.span.end;
        }
        let output = if position == 0 {
            bytes.to_vec()
        } else {
            rewritten.push_str(&doc.text[position..]);
            doc.encode(&rewritten)?
        };
        Ok((
            references
                .into_iter()
                .map(|(_, source)| source)
                .collect::<Vec<_>>(),
            output,
        ))
    })?;
    Ok(rewritten)
}
