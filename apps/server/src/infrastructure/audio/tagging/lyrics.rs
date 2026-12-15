use std::{collections::HashSet, fmt::Write, os::unix::fs::FileExt};

use crate::domain::lyrics::{LyricState, LyricTrack, analyze, classify};
use lofty::id3::v2::util::synchsafe::SynchsafeInteger;
use lofty::id3::v2::{FrameFlags, Id3v2Version, UnsynchronizedTextFrame};

use super::*;

#[derive(Default)]
pub(in crate::infrastructure::audio) struct EmbeddedLyrics<'a> {
    plain: Vec<&'a TagItem>,
    timed: Vec<SynchronizedTextFrame<'static>>,
    empty: usize,
    unknown: bool,
}

impl<'a> EmbeddedLyrics<'a> {
    pub(in crate::infrastructure::audio) fn read(file: &'a TaggedFile) -> Self {
        Self::from_tags(tags(file))
    }

    pub(in crate::infrastructure::audio) fn from_tags(
        tags: impl IntoIterator<Item = &'a Tag>,
    ) -> Self {
        let mut result = Self::default();
        for tag in tags {
            for item in tag
                .get_items(ItemKey::Lyrics)
                .chain(tag.get_items(ItemKey::UnsyncLyrics))
            {
                if tag.tag_type() == TagType::Id3v2
                    && !item.lang().iter().all(u8::is_ascii_alphabetic)
                {
                    result.unknown = true;
                    continue;
                }
                match item.value().text().map(text_state) {
                    Some(LyricState::Valid) => result.plain.push(item),
                    Some(LyricState::Empty) => result.empty += 1,
                    Some(LyricState::Unknown) | None => result.unknown = true,
                }
            }
            if tag.tag_type() == TagType::Id3v2 && tag.has_format_specific_items() {
                for frame in Id3v2Tag::from(tag.clone()) {
                    match frame {
                        Frame::Binary(binary) if binary.id() == &sync_id() => {
                            match parse_sync(&binary) {
                                Some((LyricState::Valid, timed)) => result.timed.push(timed),
                                Some((LyricState::Empty, _)) => result.empty += 1,
                                _ => result.unknown = true,
                            }
                        }
                        Frame::Binary(binary) if binary.id().as_str() == "USLT" => {
                            result.unknown = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        result
    }

    pub(in crate::infrastructure::audio) fn unknown(&self) -> bool {
        self.unknown
    }

    pub(in crate::infrastructure::audio) fn empty_count(&self) -> usize {
        self.empty
    }

    pub(super) fn protected(&self) -> bool {
        self.unknown || !self.plain.is_empty() || !self.timed.is_empty()
    }

    pub(in crate::infrastructure::audio) fn texts(&self) -> impl Iterator<Item = &str> {
        self.plain.iter().filter_map(|item| item.value().text())
    }

    pub(in crate::infrastructure::audio) fn into_timed(
        self,
    ) -> impl Iterator<Item = SynchronizedTextFrame<'static>> {
        self.timed.into_iter()
    }

    pub(in crate::infrastructure::audio) fn bytes(&self) -> u64 {
        self.count_bytes(None)
    }

    pub(in crate::infrastructure::audio) fn suitable_bytes(&self, track: LyricTrack<'_>) -> u64 {
        self.count_bytes(Some(track))
    }

    fn count_bytes(&self, track: Option<LyricTrack<'_>>) -> u64 {
        let mut total = self
            .texts()
            .filter(|text| track.is_none_or(|track| analyze(text, "lrc").suitable_for(track)))
            .map(|text| text.len() as u64)
            .sum::<u64>();
        for timed in &self.timed {
            if self.plain.iter().any(|item| mirrors(item, timed))
                || track.is_some_and(|track| !analyze(&render(timed), "lrc").suitable_for(track))
            {
                continue;
            }
            total += timed
                .content
                .iter()
                .map(|(_, line)| line.len() as u64)
                .sum::<u64>()
                + timed.content.len().saturating_sub(1) as u64;
        }
        total
    }

    pub(super) fn displayed(&self) -> Option<String> {
        if let Some(text) = self.texts().next() {
            return Some(text.to_owned());
        }
        self.timed.first().map(render)
    }
}

pub(super) fn render(timed: &SynchronizedTextFrame<'_>) -> String {
    let mut text = String::new();
    for (ms, line) in &timed.content {
        if !text.is_empty() {
            text.push('\n');
        }
        if timed.timestamp_format == TimestampFormat::MS {
            write!(
                text,
                "[{:02}:{:02}.{:03}]",
                ms / 60_000,
                ms / 1000 % 60,
                ms % 1000
            )
            .expect("write to string");
        }
        text.push_str(line);
    }
    text
}

fn mirrors(item: &TagItem, timed: &SynchronizedTextFrame<'_>) -> bool {
    let same_language = item.lang() == &timed.language
        || matches!(item.lang(), b"XXX" | b"und") && matches!(&timed.language, b"XXX" | b"und");
    same_language
        && item.description() == timed.description.as_deref().unwrap_or_default()
        && item.value().text().is_some_and(|text| {
            text.split('\n')
                .eq(timed.content.iter().map(|(_, line)| line.as_str()))
        })
}

pub(super) fn text_state(text: &str) -> LyricState {
    classify(text, "lrc")
}

pub(in crate::infrastructure::audio) fn parse_sync(
    binary: &BinaryFrame<'_>,
) -> Option<(LyricState, SynchronizedTextFrame<'static>)> {
    let data = &binary.data;
    let description = data.get(6..)?;
    if !terminated(data[0], description) {
        return None;
    }
    let timed = SynchronizedTextFrame::parse(data, binary.flags()).ok()?;
    if timed.content_type != SyncTextContentType::Lyrics {
        return None;
    }
    let mut state = LyricState::Empty;
    for (_, line) in &timed.content {
        match text_state(line) {
            LyricState::Unknown => return None,
            LyricState::Valid => state = LyricState::Valid,
            LyricState::Empty => {}
        }
    }
    Some((state, timed))
}

pub(super) fn id3_lyric_is_empty(id: &[u8], body: &[u8], version: Id3v2Version) -> bool {
    let sync = matches!(id, b"SYLT" | b"SLT");
    let Some(&encoding) = body.first() else {
        return false;
    };
    if version != Id3v2Version::V4 && encoding > 1 {
        return false;
    }
    let prefix = if sync { 6 } else { 4 };
    if matches!(encoding, 1 | 2)
        && !body
            .get(prefix..)
            .is_some_and(|text| unambiguous_utf16(text, encoding, sync))
    {
        return false;
    }
    if sync {
        parse_sync(&BinaryFrame::new(sync_id(), body.to_vec()))
            .is_some_and(|(state, _)| state == LyricState::Empty)
    } else {
        body.len() >= 5
            && parse_uslt(body, version).and_then(|item| item.value().text().map(text_state))
                == Some(LyricState::Empty)
    }
}

// Lofty strips both byte orders of the BOM even in the middle of a UTF-16
// string. Require unambiguous fields before using its decoded text to delete.
fn unambiguous_utf16(bytes: &[u8], encoding: u8, sync: bool) -> bool {
    fn cut(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
        let index = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .position(|unit| *unit == [0, 0])?
            * 2;
        Some((&bytes[..index], &bytes[index + 2..]))
    }

    let clean = |field: &[u8]| {
        let field = match (encoding, field) {
            (1, [0xff, 0xfe, rest @ ..]) | (_, [0xfe, 0xff, rest @ ..]) => rest,
            _ => field,
        };
        let (units, remainder) = field.as_chunks::<2>();
        remainder.is_empty()
            && !units
                .iter()
                .any(|unit| matches!(unit, [0xff, 0xfe] | [0xfe, 0xff]))
    };
    let Some((description, mut bytes)) = cut(bytes) else {
        return false;
    };
    if !clean(description) {
        return false;
    }
    if !sync {
        return clean(bytes);
    }
    // Subsequent strings are followed by four-byte timestamps.
    while !bytes.is_empty() {
        let Some((text, tail)) = cut(bytes) else {
            return false;
        };
        if !clean(text) {
            return false;
        }
        let Some(rest) = tail.get(4..) else {
            return false;
        };
        bytes = rest;
    }
    true
}

fn terminated(encoding: u8, description: &[u8]) -> bool {
    match encoding {
        0 | 3 => description.contains(&0),
        1 | 2 => {
            description.len().is_multiple_of(2) && description.as_chunks::<2>().0.contains(&[0, 0])
        }
        _ => false,
    }
}

pub(in crate::infrastructure::audio) fn restore_uslt(
    file: &File,
    tagged: &mut TaggedFile,
) -> Result<()> {
    let container = tagged.file_type();
    let Some(tag) = tagged.tag_mut(TagType::Id3v2) else {
        return Ok(());
    };
    if tag.get(ItemKey::UnsyncLyrics).is_none() {
        return Ok(());
    }
    let mut entries = Vec::new();
    let result = collect_uslt(file, container, &mut entries);
    if let Err(error) = result {
        if error.is::<std::io::Error>() {
            return Err(error);
        }
        tag.push_unchecked(opaque_uslt());
    } else if entries.is_empty() {
        tag.push_unchecked(opaque_uslt());
    } else {
        tag.remove_key(ItemKey::UnsyncLyrics);
        for entry in entries {
            tag.push_unchecked(entry);
        }
    }
    Ok(())
}

pub(super) fn ensure_writable(tagged: &TaggedFile, writing_lyrics: bool) -> Result<()> {
    let Some(tag) = tagged.tag(TagType::Id3v2) else {
        return Ok(());
    };
    let mut keys = HashSet::new();
    for item in tag.get_items(ItemKey::UnsyncLyrics) {
        ensure!(
            item.value().text().is_some(),
            "cannot safely rewrite malformed or unsupported USLT lyrics"
        );
        if !keys.insert((item.lang(), item.description())) {
            ensure!(
                writing_lyrics
                    && tagged.primary_tag_type() == TagType::Id3v2
                    && !EmbeddedLyrics::read(tagged).protected(),
                "cannot safely rewrite multiple USLT frames with the same language and description"
            );
            break;
        }
    }
    Ok(())
}

fn opaque_uslt() -> TagItem {
    TagItem::new(ItemKey::UnsyncLyrics, ItemValue::Binary(Vec::new()))
}

fn collect_uslt(file: &File, container: FileType, entries: &mut Vec<TagItem>) -> Result<()> {
    let len = file.metadata()?.len();
    if container == FileType::Wav {
        let mut offset = 12;
        while offset + 8 <= len {
            let mut chunk = [0; 8];
            file.read_exact_at(&mut chunk, offset)?;
            let size = u64::from(u32::from_le_bytes(chunk[4..].try_into()?));
            offset += 8;
            if matches!(&chunk[..4], b"ID3 " | b"id3 ") {
                collect_frames(file, offset, (offset + size).min(len), entries)?;
            }
            offset += size + size % 2;
        }
    } else {
        let mut offset = 0;
        while offset + 10 <= len {
            let mut magic = [0; 3];
            file.read_exact_at(&mut magic, offset)?;
            if &magic != b"ID3" {
                break;
            }
            offset = collect_frames(file, offset, len, entries)?;
        }
    }
    Ok(())
}

fn collect_frames(
    file: &File,
    mut offset: u64,
    limit: u64,
    entries: &mut Vec<TagItem>,
) -> Result<u64> {
    let mut header = [0; 10];
    file.read_exact_at(&mut header, offset)?;
    let version = match header[3] {
        2 => Id3v2Version::V2,
        3 => Id3v2Version::V3,
        4 => Id3v2Version::V4,
        _ => anyhow::bail!("unsupported ID3 version"),
    };
    ensure!(
        &header[..3] == b"ID3" && header[5] & 0x80 == 0,
        "unsupported ID3 header"
    );
    let flags = header[5];
    offset += 10;
    let end = offset + u64::from(u32::from_be_bytes(header[6..].try_into()?).unsynch());
    ensure!(end <= limit, "truncated ID3 tag");
    if flags & 0x40 != 0 {
        let mut size = [0; 4];
        file.read_exact_at(&mut size, offset)?;
        let size = u32::from_be_bytes(size);
        offset += match version {
            Id3v2Version::V3 => 4 + u64::from(size),
            Id3v2Version::V4 => u64::from(size.unsynch()),
            _ => anyhow::bail!("compressed ID3 tag"),
        };
        ensure!(offset <= end, "truncated ID3 extended header");
    }
    let header_size = if version == Id3v2Version::V2 { 6 } else { 10 };
    while offset + header_size <= end {
        file.read_exact_at(&mut header[..header_size as usize], offset)?;
        if header[0] == 0 {
            break;
        }
        offset += header_size;
        let (uslt, size) = if version == Id3v2Version::V2 {
            (
                &header[..3] == b"ULT",
                u32::from_be_bytes([0, header[3], header[4], header[5]]),
            )
        } else {
            let size = u32::from_be_bytes(header[4..8].try_into()?);
            (
                &header[..4] == b"USLT",
                if version == Id3v2Version::V4 {
                    size.unsynch()
                } else {
                    size
                },
            )
        };
        ensure!(offset + u64::from(size) <= end, "truncated ID3 frame");
        if uslt {
            let entry = if (5..=1024 * 1024).contains(&size)
                && (version == Id3v2Version::V2 || header[9] == 0)
            {
                let mut bytes = vec![0; size as usize];
                file.read_exact_at(&mut bytes, offset)?;
                parse_uslt(&bytes, version)
            } else {
                None
            };
            entries.push(entry.unwrap_or_else(opaque_uslt));
        }
        offset += u64::from(size);
    }
    Ok(if flags & 0x10 != 0 { end + 10 } else { end })
}

fn parse_uslt(bytes: &[u8], version: Id3v2Version) -> Option<TagItem> {
    if !terminated(bytes[0], &bytes[4..]) || !bytes[1..4].iter().all(u8::is_ascii_alphabetic) {
        return None;
    }
    let mut input = bytes;
    let frame =
        UnsynchronizedTextFrame::parse(&mut input, FrameFlags::default(), version).ok()??;
    if !input.is_empty() || frame.content.contains('\0') {
        return None;
    }
    let mut item = TagItem::new(
        ItemKey::UnsyncLyrics,
        ItemValue::Text(frame.content.into_owned()),
    );
    item.set_lang(frame.language);
    item.set_description(frame.description.into_owned());
    Some(item)
}
