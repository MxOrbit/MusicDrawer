//! Stage surgical edits to the on-disk tag structures. A whole-tag round trip
//! through Lofty can normalize or discard data that cleanup must preserve.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::unix::fs::{FileExt, MetadataExt};

use anyhow::{Context, Result, ensure};
use lofty::file::FileType;
use lofty::id3::v2::{Id3v2Version, util::synchsafe::SynchsafeInteger};
use lofty::probe::Probe;

use super::lyrics::{id3_lyric_is_empty, text_state};
use crate::domain::lyrics::LyricState;

mod mp4;
mod ogg;
#[cfg(test)]
mod tests;

// Bound memory use when buffering an ID3 tag, an MP4 lyric atom, or an Ogg packet.
const MAX_EDIT_BYTES: usize = 16 * 1024 * 1024;

struct Replacement {
    source: Range<u64>,
    bytes: Vec<u8>,
    removed: usize,
}

/// Stage removal from a pinned, locked input into a new readable/writable temp file.
/// `Ok(true)` authorizes use of the staged bytes. `Ok(false)` leaves the temp
/// empty. On error the caller discards the temp, which may be partially written.
pub(crate) fn strip_empty_embedded_lyrics(file: &File, edited: &mut File) -> Result<bool> {
    let source = file.metadata()?;
    let temp = edited.metadata()?;
    ensure!(
        source.is_file()
            && temp.is_file()
            && temp.len() == 0
            && temp.nlink() <= 1
            && (source.dev(), source.ino()) != (temp.dev(), temp.ino()),
        "embedded lyric cleanup requires a separate empty staging file"
    );
    let Some(kind) = container(file)? else {
        return Ok(false);
    };
    let (edits, _) = replacements(file, kind, source.len()).context("inspect embedded lyrics")?;
    if edits.is_empty() {
        return Ok(false);
    }

    let mut input = file;
    edited.rewind()?;
    let mut offset = 0;
    for replacement in &edits {
        ensure!(
            (offset..=replacement.source.end).contains(&replacement.source.start)
                && replacement.source.end <= source.len(),
            "overlapping or out-of-bounds embedded lyric edit"
        );
        copy_range(&mut input, edited, offset..replacement.source.start)?;
        edited.write_all(&replacement.bytes)?;
        offset = replacement.source.end;
    }
    copy_range(&mut input, edited, offset..source.len())?;

    verify(file, edited, source.len(), &edits).context("verify staged lyric cleanup")?;
    ensure!(
        container(edited)? == Some(kind) && removable_lyric_evidence(edited, kind)?.0 == 0,
        "staged audio did not round-trip after stripping empty lyrics"
    );
    let current = file.metadata()?;
    ensure!(
        (source.len(), source.ctime(), source.ctime_nsec())
            == (current.len(), current.ctime(), current.ctime_nsec()),
        "source audio changed while stripping empty lyrics"
    );
    edited.rewind()?;
    Ok(true)
}

fn container(file: &File) -> Result<Option<FileType>> {
    let mut reader = BufReader::new(file);
    reader.rewind()?;
    Ok(Probe::new(reader).guess_file_type()?.file_type())
}

pub(in crate::infrastructure::audio) fn removable_lyric_evidence(
    file: &File,
    kind: FileType,
) -> Result<(usize, bool)> {
    let (edits, opaque_comments) = replacements(file, kind, file.metadata()?.len())?;
    Ok((edits.iter().map(|edit| edit.removed).sum(), opaque_comments))
}

fn replacements(file: &File, kind: FileType, len: u64) -> Result<(Vec<Replacement>, bool)> {
    let mut edits = Vec::new();
    let mut opaque_comments = false;
    match kind {
        FileType::Mpeg => {
            leading_id3(file, len, &mut edits, &mut opaque_comments)?;
        }
        FileType::Wav => wave_edits(file, len, &mut edits, &mut opaque_comments)?,
        FileType::Flac => {
            let start = leading_id3(file, len, &mut edits, &mut opaque_comments)?;
            flac_edits(file, start, len, &mut edits, &mut opaque_comments)?;
        }
        FileType::Mp4 => mp4::edits(file, len, &mut edits)?,
        FileType::Vorbis | FileType::Opus | FileType::Speex => {
            edits.extend(ogg::edit(file, kind, len, &mut opaque_comments)?);
        }
        _ => {}
    }
    Ok((edits, opaque_comments))
}

fn copy_range(source: &mut &File, edited: &mut File, range: Range<u64>) -> Result<()> {
    source.seek(SeekFrom::Start(range.start))?;
    let len = range.end - range.start;
    ensure!(
        io::copy(&mut source.take(len), edited)? == len,
        "truncated source audio"
    );
    Ok(())
}

fn verify(file: &File, edited: &File, len: u64, edits: &[Replacement]) -> Result<()> {
    let mut staged = BufReader::new(edited);
    staged.rewind()?;
    let mut data = [0; 64 * 1024];
    let mut expected = [0; 64 * 1024];
    let mut offset = 0;
    // Read back every retained byte, including audio packets, unrelated metadata,
    // and container bytes the tag library cannot represent.
    for edit in edits.iter().map(Some).chain([None]) {
        let start = edit.map_or(len, |edit| edit.source.start);
        while offset < start {
            let n = (start - offset).min(data.len() as u64) as usize;
            file.read_exact_at(&mut expected[..n], offset)?;
            staged.read_exact(&mut data[..n])?;
            ensure!(
                data[..n] == expected[..n],
                "retained audio or metadata changed"
            );
            offset += n as u64;
        }
        if let Some(edit) = edit {
            for chunk in edit.bytes.chunks(data.len()) {
                let actual = &mut data[..chunk.len()];
                staged.read_exact(actual)?;
                ensure!(actual == chunk, "staged metadata edit changed");
            }
            offset = edit.source.end;
        }
    }
    ensure!(
        staged.read(&mut data[..1])? == 0,
        "extra bytes in staged audio"
    );
    Ok(())
}

fn read<const N: usize>(file: &File, offset: u64) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    file.read_exact_at(&mut bytes, offset)?;
    Ok(bytes)
}

fn read_bytes(file: &File, range: Range<u64>) -> Result<Vec<u8>> {
    let mut bytes = vec![0; usize::try_from(range.end - range.start)?];
    file.read_exact_at(&mut bytes, range.start)?;
    Ok(bytes)
}

fn leading_id3(
    file: &File,
    len: u64,
    edits: &mut Vec<Replacement>,
    unverifiable: &mut bool,
) -> Result<u64> {
    let mut offset = 0;
    while len - offset >= 3 && read::<3>(file, offset)? == *b"ID3" {
        offset = id3_edit(file, offset, len, edits, unverifiable)?;
    }
    Ok(offset)
}

fn wave_edits(
    file: &File,
    len: u64,
    edits: &mut Vec<Replacement>,
    unverifiable: &mut bool,
) -> Result<()> {
    let riff = read::<12>(file, 0)?;
    if &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
        return Ok(());
    }
    let end = 8 + u64::from(u32::from_le_bytes(riff[4..8].try_into()?));
    ensure!((12..=len).contains(&end), "truncated RIFF container");
    let mut offset = 12;
    while offset < end {
        ensure!(end - offset >= 8, "truncated RIFF chunk header");
        let header = read::<8>(file, offset)?;
        let size = u64::from(u32::from_le_bytes(header[4..].try_into()?));
        let body = offset + 8;
        offset = body + size + size % 2;
        ensure!(offset <= end, "truncated RIFF chunk");
        if matches!(&header[..4], b"id3 " | b"ID3 ") {
            id3_edit(file, body, body + size, edits, unverifiable)?;
        }
    }
    Ok(())
}

fn id3_edit(
    file: &File,
    start: u64,
    limit: u64,
    edits: &mut Vec<Replacement>,
    unverifiable: &mut bool,
) -> Result<u64> {
    ensure!(limit - start >= 10, "truncated ID3 header");
    let header = read::<10>(file, start)?;
    ensure!(&header[..3] == b"ID3", "missing ID3 header");
    let version = match header[3] {
        2 => Id3v2Version::V2,
        3 => Id3v2Version::V3,
        4 => Id3v2Version::V4,
        _ => anyhow::bail!("unsupported ID3 version"),
    };
    let size = syncsafe_size(header[6..].try_into()?)?;
    let body = start + 10;
    let end = body + u64::from(size);
    let next = end + u64::from(version == Id3v2Version::V4 && header[5] & 0x10 != 0) * 10;
    ensure!(next <= limit, "truncated ID3 tag");
    // Tag-wide transformations, extended headers and footers can affect
    // frame boundaries or checksums. Only compact ordinary frame sequences.
    let extended_v3 = version == Id3v2Version::V3 && header[5] == 0x40;
    if header[4] != 0 || (header[5] != 0 && !extended_v3) || size as usize > MAX_EDIT_BYTES {
        return Ok(next);
    }
    let bytes = read_bytes(file, body..end)?;
    let mut retained = Vec::new();
    let mut rest = bytes.as_slice();
    if extended_v3 {
        let (length, remainder) = rest
            .split_first_chunk::<4>()
            .context("truncated ID3 extended header")?;
        let length = u32::from_be_bytes(*length) as usize;
        ensure!(length >= 6, "invalid ID3 extended header length");
        rest = remainder
            .get(length..)
            .context("truncated ID3 extended header")?;
    }
    let mut removed = 0;
    let id_len = if version == Id3v2Version::V2 { 3 } else { 4 };
    let header_len = if version == Id3v2Version::V2 { 6 } else { 10 };
    while let Some(&first) = rest.first() {
        if first == 0 {
            if rest.iter().any(|&byte| byte != 0) {
                return Ok(next);
            }
            break;
        }
        ensure!(rest.len() >= header_len, "truncated ID3 frame header");
        let id = &rest[..id_len];
        ensure!(
            id.iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
            "invalid ID3 frame ID"
        );
        let length = match version {
            Id3v2Version::V2 => u32::from_be_bytes([0, rest[3], rest[4], rest[5]]),
            Id3v2Version::V3 => u32::from_be_bytes(rest[4..8].try_into()?),
            Id3v2Version::V4 => syncsafe_size(rest[4..8].try_into()?)?,
        } as usize;
        ensure!(length <= rest.len() - header_len, "truncated ID3 frame");
        let (frame, tail) = rest.split_at(header_len + length);
        let lyric = matches!(id, b"ULT" | b"USLT" | b"SLT" | b"SYLT");
        let unflagged = version == Id3v2Version::V2 || rest[8..10] == [0, 0];
        let empty = lyric && unflagged && id3_lyric_is_empty(id, &frame[header_len..], version);
        if empty && extended_v3 {
            // The extended header can describe a checksum or other metadata
            // tied to the tag body. Report the empty frame without editing it.
            *unverifiable = true;
        } else if empty {
            if removed == 0 {
                retained.extend_from_slice(&bytes[..bytes.len() - rest.len()]);
            }
            removed += 1;
        } else if removed > 0 {
            retained.extend_from_slice(frame);
        }
        rest = tail;
    }
    if removed > 0 {
        // Keep the tag span and all subsequent file offsets fixed.
        retained.resize(bytes.len(), 0);
        edits.push(Replacement {
            source: body..end,
            bytes: retained,
            removed,
        });
    }
    Ok(next)
}

fn syncsafe_size(bytes: [u8; 4]) -> Result<u32> {
    ensure!(
        bytes.iter().all(|b| b & 0x80 == 0),
        "invalid ID3 syncsafe size"
    );
    Ok(u32::from_be_bytes(bytes).unsynch())
}

fn flac_edits(
    file: &File,
    start: u64,
    len: u64,
    edits: &mut Vec<Replacement>,
    opaque_comments: &mut bool,
) -> Result<()> {
    ensure!(read::<4>(file, start)? == *b"fLaC", "missing FLAC marker");
    let mut offset = start + 4;
    let stream_info = read::<4>(file, offset)?;
    ensure!(
        stream_info[0] & 0x7f == 0 && stream_info[1..] == [0, 0, 34],
        "missing or invalid FLAC stream information"
    );
    loop {
        let header = read::<4>(file, offset)?;
        let body = offset + 4;
        let size = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        let end = body + u64::from(size);
        ensure!(end <= len, "truncated FLAC metadata block");
        let kind = header[0] & 0x7f;
        let last = header[0] & 0x80;
        if kind == 4 {
            let original = read_bytes(file, body..end)?;
            if let Some((comment, removed)) =
                strip_comments(&original, b"", false, opaque_comments)?
            {
                // A removed comment frees room for a padding block. Keep the
                // audio offset and all other metadata block boundaries fixed.
                let mut bytes = Vec::with_capacity(size as usize + 4);
                let padding = size - u32::try_from(comment.len())? - 4;
                bytes.extend_from_slice(
                    &(0x0400_0000 | u32::try_from(comment.len())?).to_be_bytes(),
                );
                bytes.extend_from_slice(&comment);
                bytes.extend_from_slice(&(u32::from(1 | last) << 24 | padding).to_be_bytes());
                bytes.resize(size as usize + 4, 0);
                edits.push(Replacement {
                    source: offset..end,
                    bytes,
                    removed,
                });
            }
        }
        if last != 0 {
            break;
        }
        offset = end;
    }
    Ok(())
}

fn strip_comments(
    original: &[u8],
    prefix: &[u8],
    framed: bool,
    opaque_comments: &mut bool,
) -> Result<Option<(Vec<u8>, usize)>> {
    fn field(input: &mut &[u8]) -> Result<u32> {
        let (number, tail) = input
            .split_first_chunk::<4>()
            .context("truncated Vorbis comment length")?;
        *input = tail;
        Ok(u32::from_le_bytes(*number))
    }
    fn item<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
        let length = field(input)? as usize;
        let (value, tail) = input
            .split_at_checked(length)
            .context("truncated Vorbis comment")?;
        *input = tail;
        Ok(value)
    }

    let mut rest = original
        .strip_prefix(prefix)
        .context("invalid comment packet signature")?;
    item(&mut rest)?; // Vendor string.
    let count_offset = original.len() - rest.len();
    let count = field(&mut rest)?;
    ensure!(
        count as usize <= rest.len() / 4,
        "invalid Vorbis comment count"
    );
    let mut output = Vec::new();
    let mut removed = 0;
    for _ in 0..count {
        let before = rest;
        let entry = item(&mut rest)?;
        let state = entry.iter().position(|&b| b == b'=').and_then(|equals| {
            let key = &entry[..equals];
            (key.eq_ignore_ascii_case(b"LYRICS") || key.eq_ignore_ascii_case(b"UNSYNCEDLYRICS"))
                .then(|| {
                    std::str::from_utf8(&entry[equals + 1..])
                        .map_or(LyricState::Unknown, text_state)
                })
        });
        *opaque_comments |= state == Some(LyricState::Unknown);
        if state == Some(LyricState::Empty) {
            if removed == 0 {
                output.extend_from_slice(&original[..original.len() - before.len()]);
            }
            removed += 1;
        } else if removed > 0 {
            output.extend_from_slice(&before[..before.len() - rest.len()]);
        }
    }
    if framed {
        ensure!(
            rest.first().is_some_and(|&byte| byte & 1 == 1),
            "missing Vorbis comment framing bit"
        );
    }
    if removed == 0 {
        return Ok(None);
    }
    // Preserve trailing packet bytes, including OpusTags binary suffixes.
    output.extend_from_slice(rest);
    output[count_offset..count_offset + 4].copy_from_slice(&(count - removed).to_le_bytes());
    Ok(Some((output, removed as usize)))
}
