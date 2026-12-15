use super::*;

struct Atom {
    id: [u8; 4],
    start: u64,
    body: u64,
    end: u64,
}

impl Atom {
    fn read(file: &File, start: u64, limit: u64) -> Result<Self> {
        ensure!(limit - start >= 8, "truncated MP4 atom header");
        let header = read::<8>(file, start)?;
        let id = header[4..].try_into()?;
        let (size, header_len) = match u32::from_be_bytes(header[..4].try_into()?) {
            0 => (limit - start, 8),
            1 => {
                ensure!(limit - start >= 16, "truncated extended MP4 atom header");
                (u64::from_be_bytes(read(file, start + 8)?), 16)
            }
            size => (u64::from(size), 8),
        };
        let header_len = header_len + if &id == b"uuid" { 16 } else { 0 };
        ensure!(
            (header_len..=limit - start).contains(&size),
            "invalid MP4 atom size"
        );
        Ok(Self {
            id,
            start,
            body: start + header_len,
            end: start + size,
        })
    }

    fn children<'f>(&self, file: &'f File) -> impl Iterator<Item = Result<Atom>> + use<'f> {
        atoms(file, self.body..self.end)
    }
}

fn atoms(file: &File, range: Range<u64>) -> impl Iterator<Item = Result<Atom>> + '_ {
    let mut offset = range.start;
    std::iter::from_fn(move || {
        if offset == range.end {
            return None;
        }
        let atom = Atom::read(file, offset, range.end);
        offset = atom.as_ref().map_or(range.end, |atom| atom.end);
        Some(atom)
    })
}

pub(super) fn edits(file: &File, len: u64, edits: &mut Vec<Replacement>) -> Result<()> {
    for atom in atoms(file, 0..len) {
        let moov = atom?;
        if &moov.id != b"moov" {
            continue;
        }
        for atom in moov.children(file) {
            let udta = atom?;
            if &udta.id != b"udta" {
                continue;
            }
            for atom in udta.children(file) {
                let meta = atom?;
                if &meta.id == b"meta" {
                    meta_edits(file, &meta, edits)?;
                }
            }
        }
    }
    Ok(())
}

fn meta_edits(file: &File, meta: &Atom, edits: &mut Vec<Replacement>) -> Result<()> {
    if meta.end - meta.body < 8 {
        return Ok(());
    }
    let prefix = read::<8>(file, meta.body)?;
    let start = if prefix[..4] == [0; 4] {
        meta.body + 4 // Full box with version 0 and no flags.
    } else if matches!(
        &prefix[4..],
        b"hdlr" | b"ilst" | b"mhdr" | b"ctry" | b"lang"
    ) {
        meta.body // Older QuickTime metadata omits the version and flags.
    } else {
        return Ok(());
    };

    let mut lists = Vec::new();
    for atom in atoms(file, start..meta.end) {
        let atom = atom?;
        match &atom.id {
            b"keys" => return Ok(()), // Indexed metadata uses a separate key table.
            b"hdlr" if atom.end - atom.body < 12 || read::<4>(file, atom.body + 8)? != *b"mdir" => {
                return Ok(());
            }
            b"ilst" => lists.push(atom),
            _ => {}
        }
    }
    for list in lists {
        for atom in list.children(file) {
            let atom = atom?;
            if &atom.id == b"\xa9lyr" {
                edits.extend(lyric_atom_edit(file, &atom)?);
            }
        }
    }
    Ok(())
}

fn lyric_atom_edit(file: &File, lyric: &Atom) -> Result<Option<Replacement>> {
    let size = lyric.end - lyric.start;
    if lyric.body - lyric.start != 8 || size > MAX_EDIT_BYTES as u64 {
        return Ok(None);
    }
    let mut retained = Vec::new();
    let mut removed = 0;
    let mut free_space = 0;
    for atom in lyric.children(file) {
        let atom = atom?;
        if empty_text_atom(file, &atom)? {
            removed += 1;
            free_space += atom.end - atom.start;
        } else {
            retained.extend_from_slice(&read_bytes(file, atom.start..atom.end)?);
        }
    }
    if removed == 0 {
        return Ok(None);
    }

    let mut bytes = Vec::with_capacity(size as usize);
    if retained.is_empty() {
        free_space = size;
    } else {
        bytes.extend_from_slice(&u32::try_from(size - free_space)?.to_be_bytes());
        bytes.extend_from_slice(&lyric.id);
        bytes.extend_from_slice(&retained);
    }
    // Reserve the released space beside the lyric atom. This keeps the size
    // of ilst and all file offsets (including media sample offsets) fixed.
    bytes.extend_from_slice(&u32::try_from(free_space)?.to_be_bytes());
    bytes.extend_from_slice(b"free");
    bytes.resize(size as usize, 0);
    Ok(Some(Replacement {
        source: lyric.start..lyric.end,
        bytes,
        removed,
    }))
}

fn empty_text_atom(file: &File, atom: &Atom) -> Result<bool> {
    if &atom.id != b"data" || atom.end - atom.body < 8 {
        return Ok(false);
    }
    // The high byte denotes the type set. Only well-known text types have
    // a defined interpretation here. The next four bytes are the locale.
    let kind = u32::from_be_bytes(read(file, atom.body)?);
    if !matches!(kind, 1 | 2) {
        return Ok(false);
    }
    let bytes = read_bytes(file, atom.body + 8..atom.end)?;
    if kind == 1 {
        return Ok(
            std::str::from_utf8(&bytes).is_ok_and(|text| text_state(text) == LyricState::Empty)
        );
    }
    let (units, odd) = bytes.as_chunks::<2>();
    if !odd.is_empty() || units.first() == Some(&[0xff, 0xfe]) {
        return Ok(false);
    }
    let units: Vec<_> = units.iter().copied().map(u16::from_be_bytes).collect();
    Ok(String::from_utf16(&units).is_ok_and(|text| text_state(&text) == LyricState::Empty))
}
