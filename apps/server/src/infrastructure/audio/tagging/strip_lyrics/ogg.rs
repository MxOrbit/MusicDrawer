use super::*;

const CONTINUED: u8 = 1;
const FIRST: u8 = 2;
const LAST: u8 = 4;

struct Page {
    start: u64,
    body: u64,
    end: u64,
    header: [u8; 27],
    laces: Vec<u8>,
}

impl Page {
    fn read(file: &File, start: u64, len: u64) -> Result<Self> {
        ensure!(len - start >= 27, "truncated Ogg page header");
        let header = read::<27>(file, start)?;
        ensure!(
            &header[..5] == b"OggS\0" && header[5] & !7 == 0,
            "invalid Ogg page header"
        );
        let body = start + 27 + u64::from(header[26]);
        ensure!(body <= len, "truncated Ogg page lacing table");
        let laces = read_bytes(file, start + 27..body)?;
        ensure!(
            !(header[5] & CONTINUED != 0 && laces.is_empty()
                || header[5] & LAST != 0 && laces.last() == Some(&255)),
            "incomplete Ogg packet"
        );
        let end = body + lace_bytes(&laces) as u64;
        ensure!(end <= len, "truncated Ogg page body");
        Ok(Self {
            start,
            body,
            end,
            header,
            laces,
        })
    }

    fn flags(&self) -> u8 {
        self.header[5]
    }

    fn continues(&self) -> bool {
        self.laces.last() == Some(&255)
    }

    fn next(&self, file: &File, len: u64) -> Result<Option<Self>> {
        if self.end == len || self.flags() & LAST != 0 {
            return Ok(None);
        }
        let next = Self::read(file, self.end, len)?;
        if self.header[14..18] != next.header[14..18] || next.flags() & FIRST != 0 {
            return Ok(None);
        }
        let sequence = |page: &Self| -> Result<u32> {
            Ok(u32::from_le_bytes(page.header[18..22].try_into()?))
        };
        ensure!(
            sequence(self)?.wrapping_add(1) == sequence(&next)?
                && self.continues() == (next.flags() & CONTINUED != 0),
            "discontinuous Ogg stream"
        );
        Ok(Some(next))
    }

    fn replace_comment_fragment(
        &self,
        file: &File,
        old_lace_count: usize,
        new_laces: &[u8],
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let mut raw = read_bytes(file, self.start..self.end)?;
        let crc = u32::from_le_bytes(raw[22..26].try_into()?);
        raw[22..26].fill(0);
        ensure!(crc == ogg_crc(&raw), "invalid Ogg header page checksum");

        let start = out.len();
        let tail_laces = &self.laces[old_lace_count..];
        raw[26] = u8::try_from(new_laces.len() + tail_laces.len())?;
        out.extend_from_slice(&raw[..27]);
        out.extend_from_slice(new_laces);
        out.extend_from_slice(tail_laces);
        out.extend_from_slice(data);
        let old_fragment_end = 27 + self.laces.len() + lace_bytes(&self.laces[..old_lace_count]);
        out.extend_from_slice(&raw[old_fragment_end..]);
        let crc = ogg_crc(&out[start..]);
        out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
        Ok(())
    }
}

pub(super) fn edit(
    file: &File,
    kind: FileType,
    len: u64,
    opaque_comments: &mut bool,
) -> Result<Option<Replacement>> {
    let (signature, framed) = match kind {
        FileType::Vorbis => (b"\x03vorbis".as_slice(), true),
        FileType::Opus => (b"OpusTags".as_slice(), false),
        FileType::Speex => (b"".as_slice(), false),
        _ => return Ok(None),
    };
    let first = Page::read(file, 0, len)?;
    // The identification packet occupies its own beginning-of-stream page.
    if first.flags() != FIRST
        || first.continues()
        || first.laces.iter().filter(|&&length| length < 255).count() != 1
    {
        return Ok(None);
    }
    let Some(mut page) = first.next(file, len)? else {
        return Ok(None);
    };
    let start = page.start;
    let mut pages = Vec::new();
    let mut packet = Vec::new();
    loop {
        let terminator = page.laces.iter().position(|&length| length < 255);
        let laces = terminator.map_or(page.laces.len(), |index| index + 1);
        let size = lace_bytes(&page.laces[..laces]);
        if laces == 0 || packet.len() + size > MAX_EDIT_BYTES {
            return Ok(None);
        }
        packet.extend_from_slice(&read_bytes(file, page.body..page.body + size as u64)?);
        if terminator.is_some() {
            pages.push((page, laces));
            break;
        }
        let Some(next) = page.next(file, len)? else {
            return Ok(None);
        };
        pages.push((page, laces));
        page = next;
    }

    let Some((edited, removed)) = strip_comments(&packet, signature, framed, opaque_comments)?
    else {
        return Ok(None);
    };
    let mut laces = vec![255; edited.len() / 255];
    laces.push((edited.len() % 255) as u8);
    if laces.len() < pages.len() {
        return Ok(None);
    }

    let last = &pages.last().context("missing Ogg comment page")?.0;
    let end = last.end;
    // Keep all page sequence numbers and granule positions. A multiplexed or
    // chained stream can include offsets into following pages, so verify the
    // rest of the file is part of this one logical stream before moving bytes.
    let mut tail = last.next(file, len)?;
    let mut last_end = end;
    let mut last_flags = last.flags();
    while let Some(page) = tail {
        last_end = page.end;
        last_flags = page.flags();
        tail = page.next(file, len)?;
    }
    if last_end != len || last_flags & LAST == 0 {
        return Ok(None);
    }

    let mut bytes = Vec::new();
    let mut lace_offset = 0;
    let mut data_offset = 0;
    for (index, (page, old_laces)) in pages.iter().enumerate() {
        // Use at most the old number of segments per page and leave at least
        // one for each remaining continuation page. Preserve later packets
        // sharing the last page, including any setup or audio packets.
        let later = pages.len() - index - 1;
        let count = (*old_laces).min(laces.len() - lace_offset - later);
        let fragment = &laces[lace_offset..lace_offset + count];
        let size = lace_bytes(fragment);
        page.replace_comment_fragment(
            file,
            *old_laces,
            fragment,
            &edited[data_offset..data_offset + size],
            &mut bytes,
        )?;
        data_offset += size;
        lace_offset += count;
    }
    ensure!(
        data_offset == edited.len() && lace_offset == laces.len(),
        "could not fit Ogg comment packet"
    );
    Ok(Some(Replacement {
        source: start..end,
        bytes,
        removed,
    }))
}

fn lace_bytes(laces: &[u8]) -> usize {
    laces.iter().map(|&lace| usize::from(lace)).sum()
}

pub(super) fn ogg_crc(data: &[u8]) -> u32 {
    let mut crc = 0_u32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            let high = crc & (1 << 31) != 0;
            crc <<= 1;
            if high {
                crc ^= 0x04c1_1db7;
            }
        }
    }
    crc
}
