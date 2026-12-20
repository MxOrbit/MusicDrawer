use std::collections::{HashMap, HashSet};

use super::*;
use crate::domain::{
    lyrics::{LyricCarrier, LyricKind, LyricState, LyricTiming, analyze},
    refinement::{LyricEdit, LyricVersion},
};

const MP4_LYRICS: AtomIdent<'static> = AtomIdent::Fourcc(*b"\xa9lyr");

fn lyric_key(key: &str) -> bool {
    ["LYRICS", "UNSYNCEDLYRICS", "UNSYNCLYRICS", "SYNCEDLYRICS"]
        .iter()
        .any(|alias| key.eq_ignore_ascii_case(alias))
}

fn lyric_atom(ident: &AtomIdent<'_>) -> bool {
    ident == &MP4_LYRICS
        || matches!(ident, AtomIdent::Freeform { mean, name }
            if mean == "com.apple.iTunes" && lyric_key(name))
}

fn kind_name(kind: LyricKind) -> &'static str {
    match kind {
        LyricKind::Lyrics => "lyrics",
        LyricKind::Translation => "translation",
        LyricKind::Romanization => "romanization",
        LyricKind::Subtitles => "subtitles",
    }
}

// The domain groups equivalent language names together. The editor uses
// three-letter codes for imports, including on containers without ID3.
fn editor_language(code: &str) -> &str {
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

fn version(
    hash: blake3::Hasher,
    text: Option<String>,
    language: Option<[u8; 3]>,
    description: &str,
    synchronized: bool,
) -> LyricVersion {
    let kind = match description.trim().to_ascii_lowercase().as_str() {
        "translated" | "translation" => Some(LyricKind::Translation),
        "romanization" | "romanized" => Some(LyricKind::Romanization),
        "subtitles" => Some(LyricKind::Subtitles),
        _ => None,
    };
    let language = language
        .as_ref()
        .filter(|code| !code.eq_ignore_ascii_case(b"XXX"));
    let analysis = analyze(text.as_deref().unwrap_or_default(), "lrc");
    let group = analysis.group(
        LyricCarrier::Embedded,
        language.and_then(|code| std::str::from_utf8(code).ok()),
        kind,
    );
    LyricVersion {
        id: hash.finalize().to_hex().to_string(),
        language: group
            .as_ref()
            .and_then(|g| g.language.as_deref())
            .map(|code| editor_language(code).to_owned()),
        kind: kind_name(
            group
                .as_ref()
                .map_or_else(|| kind.unwrap_or_default(), |g| g.kind),
        )
        .into(),
        timed: synchronized || analysis.timing != LyricTiming::Plain,
        editable: text.is_some()
            && group.is_some()
            && analysis.state != LyricState::Unknown
            && language.is_none_or(|code| code.iter().all(u8::is_ascii_alphabetic)),
        text,
        path: None,
    }
}

fn id3_version(frame: &Frame<'static>) -> Result<LyricVersion> {
    let flags = frame.flags();
    let mut hash = blake3::Hasher::new();
    hash.update(b"id3\0");
    hash.update(&flags.as_id3v24_bytes().to_le_bytes());
    hash_bytes(&mut hash, frame.id_str().as_bytes());
    let mut entry = match frame {
        Frame::UnsynchronizedText(uslt) => {
            hash_bytes(&mut hash, &uslt.language);
            hash_bytes(&mut hash, uslt.description.as_bytes());
            hash_bytes(&mut hash, uslt.content.as_bytes());
            version(
                hash,
                Some(uslt.content.to_string()),
                Some(uslt.language),
                &uslt.description,
                false,
            )
        }
        Frame::Binary(binary) => {
            // The LRC preview cannot represent every SYLT payload.
            hash_bytes(&mut hash, &binary.data);
            let sync = binary.id() == &sync_id();
            if sync
                && flags.encryption.is_none()
                && let Some((_, timed)) = lyrics::parse_sync(binary)
            {
                version(
                    hash,
                    (timed.timestamp_format == TimestampFormat::MS).then(|| lyrics::render(&timed)),
                    Some(timed.language),
                    timed.description.as_deref().unwrap_or_default(),
                    true,
                )
            } else {
                version(hash, None, None, "", sync)
            }
        }
        _ => {
            hash_id3_frame(&mut hash, frame)?;
            version(hash, None, None, "", frame.id_str() == "SYLT")
        }
    };
    entry.editable &= !flags.read_only && flags.encryption.is_none();
    Ok(entry)
}

// Locations are valid only within this snapshot. The second index addresses
// individual data values in a multi-valued MP4 atom.
type Location = (usize, usize);

fn entries(native: &ManualEdit) -> Result<Vec<(Location, LyricVersion)>> {
    let mut result = Vec::new();
    match native {
        ManualEdit::Id3(tag) => {
            for (index, frame) in tag.into_iter().enumerate() {
                if matches!(frame.id_str(), "USLT" | "SYLT") {
                    result.push(((index, 0), id3_version(frame)?));
                }
            }
        }
        ManualEdit::Vorbis(tag) => {
            for (index, (key, value)) in tag.items().enumerate() {
                if lyric_key(key) {
                    let mut hash = blake3::Hasher::new();
                    hash.update(b"vorbis\0");
                    hash_bytes(&mut hash, key.as_bytes());
                    hash_bytes(&mut hash, value.as_bytes());
                    result.push((
                        (index, 0),
                        version(hash, Some(value.into()), None, "", false),
                    ));
                }
            }
        }
        ManualEdit::Mp4(tag) => {
            for (index, atom) in tag.into_iter().enumerate() {
                if !lyric_atom(atom.ident()) {
                    continue;
                }
                for (part, data) in atom.data().enumerate() {
                    let mut hash = blake3::Hasher::new();
                    hash.update(b"mp4\0");
                    hash_atom(
                        &mut hash,
                        Atom::new(atom.ident().clone().into_owned(), data.clone()),
                    )?;
                    let text = match data {
                        AtomData::UTF8(value) | AtomData::UTF16(value) => Some(value.clone()),
                        _ => None,
                    };
                    result.push(((index, part), version(hash, text, None, "", false)));
                }
            }
        }
    }
    // Invalidate all IDs of identical copies if their multiplicity changes.
    // Unrelated insertions and reordering leave unique IDs stable.
    let mut counts = HashMap::new();
    for (_, entry) in &result {
        *counts.entry(entry.id.clone()).or_insert(0_u64) += 1;
    }
    let mut seen = HashMap::new();
    for (_, entry) in &mut result {
        let total = counts[&entry.id];
        if total > 1 {
            let occurrence = seen.entry(entry.id.clone()).or_insert(0_u64);
            let mut hash = blake3::Hasher::new();
            hash.update(entry.id.as_bytes());
            hash.update(&total.to_le_bytes());
            hash.update(&occurrence.to_le_bytes());
            entry.id = hash.finalize().to_hex().to_string();
            *occurrence += 1;
        }
    }
    Ok(result)
}

pub(super) fn list(native: &ManualEdit) -> Result<Vec<LyricVersion>> {
    Ok(entries(native)?
        .into_iter()
        .map(|(_, entry)| entry)
        .collect())
}

struct Import {
    language: [u8; 3],
    description: String,
    text: String,
}

fn import(edit: &LyricEdit, text: &str, id3: bool) -> Result<Import> {
    let kind = match edit.kind.as_str() {
        "lyrics" => LyricKind::Lyrics,
        "translation" => LyricKind::Translation,
        "romanization" => LyricKind::Romanization,
        "subtitles" => LyricKind::Subtitles,
        _ => anyhow::bail!("invalid lyric kind"),
    };
    let language = match edit.language.as_deref() {
        Some(code) => {
            ensure!(
                code.bytes().all(|b| b.is_ascii_lowercase()),
                "invalid lyric language"
            );
            code.as_bytes()
                .try_into()
                .context("invalid lyric language")?
        }
        None => *b"XXX",
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let analysis = analyze(text, "lrc");
    ensure!(
        analysis.state == LyricState::Valid && !text.contains('\0'),
        "invalid LRC lyrics"
    );
    let group = analysis
        .group(LyricCarrier::Embedded, edit.language.as_deref(), Some(kind))
        .context("conflicting LRC language or kind")?;
    let declared = analysis
        .group(LyricCarrier::Embedded, None, None)
        .context("ambiguous LRC metadata")?;
    let mut content = String::new();
    if !id3 {
        if declared.language != group.language
            && let Some(code) = &edit.language
        {
            content.push_str(&format!("[la:{code}]\n"));
        }
        if declared.kind != kind {
            content.push_str(&format!("[type:{}]\n", edit.kind));
        }
    }
    content.push_str(text);
    let description = if kind == LyricKind::Lyrics {
        String::new()
    } else {
        edit.kind.clone()
    };
    Ok(Import {
        language,
        description,
        text: content,
    })
}

pub(super) fn apply(native: &mut ManualEdit, edits: &[LyricEdit]) -> Result<()> {
    if edits.is_empty() {
        return Ok(());
    }
    let mut available = HashMap::new();
    if edits.iter().any(|edit| edit.id.is_some()) {
        for (location, entry) in entries(native)? {
            available.insert(entry.id, (location, entry.editable));
        }
    }
    let mut removed = HashSet::new();
    let mut imports = Vec::new();
    for edit in edits {
        if let Some(id) = &edit.id {
            let (location, editable) = available.remove(id).context(RevisionChanged)?;
            ensure!(editable, "read-only lyric version");
            removed.insert(location);
        } else {
            ensure!(edit.text.is_some(), "missing lyric version to remove");
        }
        if let Some(text) = &edit.text {
            imports.push(import(edit, text, matches!(native, ManualEdit::Id3(_)))?);
        }
    }

    match native {
        ManualEdit::Id3(tag) => {
            let mut next = tag.clone();
            let mut index = 0;
            next.retain(|_| {
                let keep = !removed.contains(&(index, 0));
                index += 1;
                keep
            });
            // Store the complete LRC in USLT to preserve offsets, repeated
            // timestamps and word timing. Lofty keys USLT by language + description.
            for mut item in imports {
                while (&next).into_iter().any(|frame| {
                    matches!(frame,
                    Frame::UnsynchronizedText(old) if old.language == item.language
                        && old.description == item.description)
                }) {
                    item.description.push(' ');
                }
                let frame = UnsynchronizedTextFrame::new(
                    TextEncoding::UTF8,
                    item.language,
                    item.description,
                    item.text,
                );
                ensure!(
                    next.insert(Frame::UnsynchronizedText(frame)).is_none(),
                    "lyric would overwrite an unrelated ID3 frame"
                );
            }
            *tag = next;
        }
        ManualEdit::Vorbis(tag) => {
            if !removed.is_empty() {
                let mut next = tag.clone();
                let items = next.take_items();
                let expected = items.len() - removed.len();
                for (index, (key, value)) in items.enumerate() {
                    if !removed.contains(&(index, 0)) {
                        next.push(key, value);
                    }
                }
                ensure!(
                    next.items().len() == expected,
                    "cannot preserve Vorbis comments"
                );
                *tag = next;
            }
            for item in imports {
                tag.push("LYRICS".into(), item.text);
            }
        }
        ManualEdit::Mp4(tag) => {
            let touched: HashSet<_> = removed.iter().map(|&(index, _)| index).collect();
            let mut retained = Vec::new();
            let mut index = 0;
            tag.retain(|atom| {
                let current = index;
                index += 1;
                if !touched.contains(&current) {
                    return true;
                }
                let data = atom
                    .data()
                    .enumerate()
                    .filter(|(part, _)| !removed.contains(&(current, *part)))
                    .map(|(_, value)| value.clone())
                    .collect();
                retained.extend(Atom::from_collection(
                    atom.ident().clone().into_owned(),
                    data,
                ));
                false
            });
            for atom in retained {
                tag.insert(atom);
            }
            for item in imports {
                tag.insert(Atom::new(MP4_LYRICS, AtomData::UTF8(item.text)));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::audio::tests::write_wav;

    fn add(language: &str, kind: &str, text: &str) -> LyricEdit {
        LyricEdit {
            id: None,
            language: Some(language.into()),
            kind: kind.into(),
            text: Some(text.into()),
        }
    }

    fn remove(entry: &LyricVersion) -> LyricEdit {
        LyricEdit {
            id: Some(entry.id.clone()),
            language: entry.language.clone(),
            kind: entry.kind.clone(),
            text: None,
        }
    }

    #[test]
    fn imports_roles_and_replaces_only_the_selected_language() -> Result<()> {
        for mut native in [
            ManualEdit::Id3(Id3v2Tag::new()),
            ManualEdit::Vorbis(VorbisComments::new()),
            ManualEdit::Mp4(Ilst::new()),
        ] {
            let edits = [
                add("jpn", "lyrics", "[offset:30]\n[00:01.00]歌"),
                add("zho", "translation", "[00:01.00]歌声"),
                add("jpn", "romanization", "[00:01.00]uta"),
                add("eng", "subtitles", "[00:01.00]Song"),
            ];
            apply(&mut native, &edits)?;
            let before = list(&native)?;
            assert_eq!(before.len(), edits.len());
            for (entry, edit) in before.iter().zip(&edits) {
                assert_eq!(entry.language, edit.language);
                assert_eq!(entry.kind, edit.kind);
                assert!(entry.timed && entry.editable && entry.path.is_none());
                assert!(
                    entry
                        .text
                        .as_ref()
                        .unwrap()
                        .ends_with(edit.text.as_deref().unwrap())
                );
            }
            let mut replacement = add("fra", "translation", "[00:01.01]Chanson");
            replacement.id = Some(before[1].id.clone());
            apply(&mut native, &[remove(&before[3]), replacement])?;
            let after = list(&native)?;
            assert_eq!(after.len(), 3);
            for index in [0, 2] {
                assert!(
                    after
                        .iter()
                        .any(|v| v.id == before[index].id && v.text == before[index].text)
                );
            }
            assert!(after.iter().any(|v| v.language.as_deref() == Some("fra")
                && v.kind == "translation"
                && v.timed));
            let stale = apply(&mut native, &[remove(&before[1])]).unwrap_err();
            assert!(stale.is::<RevisionChanged>());
        }
        Ok(())
    }

    fn sylt(format: TimestampFormat) -> Result<Frame<'static>> {
        let frame = SynchronizedTextFrame::new(
            TextEncoding::UTF8,
            *b"eng",
            format,
            SyncTextContentType::Lyrics,
            Some("translation".into()),
            vec![(1234, "Hello".into())],
        );
        Ok(Frame::Binary(BinaryFrame::new(
            sync_id(),
            frame.as_bytes(WriteOptions::default())?,
        )))
    }

    #[test]
    fn id3_keeps_same_language_uslt_and_sylt_independent_on_disk() -> Result<()> {
        let mut tag = Id3v2Tag::new();
        tag.insert(sylt(TimestampFormat::MS)?);
        tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            *b"eng",
            "translation",
            "Hello",
        )));
        tag.set_title("Preserve me".into());
        let mut native = ManualEdit::Id3(tag);
        let sync = list(&native)?.remove(0);
        assert_eq!(sync.text.as_deref(), Some("[00:01.234]Hello"));
        assert_eq!(sync.kind, "translation");
        assert!(sync.editable && sync.timed);
        apply(
            &mut native,
            &[add("eng", "translation", "[00:01.23]Another")],
        )?;
        let ManualEdit::Id3(tag) = &native else {
            unreachable!()
        };
        let file = tempfile::Builder::new().suffix(".wav").tempfile()?;
        write_wav(file.path())?;
        tag.save_to_path(file.path(), WriteOptions::default())?;
        let mut wav = lofty::iff::wav::WavFile::read_from(
            &mut File::open(file.path())?,
            ParseOptions::new().parsing_mode(ParsingMode::Strict),
        )?;
        let mut read = ManualEdit::Id3(wav.remove_id3v2().unwrap());
        assert_eq!(list(&read)?.len(), 3);
        apply(&mut read, &[remove(&sync)])?;
        let kept = list(&read)?;
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|v| v.kind == "translation"));
        assert!(kept.iter().any(|v| v.text.as_deref() == Some("Hello")));
        let ManualEdit::Id3(tag) = read else {
            unreachable!()
        };
        assert_eq!(tag.title().as_deref(), Some("Preserve me"));
        Ok(())
    }

    #[test]
    fn unsupported_sylt_is_read_only_and_invalid_batch_is_atomic() -> Result<()> {
        for frame in [
            sylt(TimestampFormat::MPEG)?,
            Frame::Binary(BinaryFrame::new(sync_id(), vec![3, 0])),
        ] {
            let mut tag = Id3v2Tag::new();
            tag.insert(frame);
            let mut native = ManualEdit::Id3(tag);
            apply(&mut native, &[add("eng", "lyrics", "[00:01]First")])?;
            let before = list(&native)?;
            assert!(before[0].timed && before[0].text.is_none() && !before[0].editable);
            let valid = &before[1];
            for rejected in [
                remove(&before[0]),
                remove(valid),
                add("jpn", "lyrics", "[la:eng]\n[00:01]Conflicting"),
                add("eng", "translation", "[type:lyrics]\n[00:01]Conflicting"),
                add("eng", "lyrics", "[00:01]"),
                add("eng", "lyrics", "[00:01]bad\0text"),
            ] {
                assert!(apply(&mut native, &[remove(valid), rejected]).is_err());
                assert_eq!(list(&native)?[1].id, valid.id);
            }
            apply(&mut native, &[remove(valid)])?;
            assert_eq!(list(&native)?[0].id, before[0].id);
        }
        Ok(())
    }

    #[test]
    fn vorbis_preserves_mixed_case_aliases_order_and_identical_copies() -> Result<()> {
        let mut tag = VorbisComments::new();
        tag.set_vendor("vendor".into());
        let pairs = [
            ("Artist", "one"),
            ("Lyrics", "same"),
            ("ARTIST", "two"),
            ("Lyrics", "same"),
            ("UNSYNCLYRICS", "[lang:ja]\n別"),
            ("syncedlyrics", "[00:01]Timed"),
            ("UNSYNCEDLYRICS", "other"),
        ];
        for (key, value) in pairs {
            tag.push(key.into(), value.into());
        }
        let mut native = ManualEdit::Vorbis(tag);
        let before = list(&native)?;
        assert_eq!(before.len(), 5);
        assert_ne!(before[0].id, before[1].id);
        assert_eq!(before[2].language.as_deref(), Some("jpn"));
        apply(&mut native, &[remove(&before[0])])?;
        assert!(apply(&mut native, &[remove(&before[0])]).is_err());
        let ManualEdit::Vorbis(tag) = native else {
            unreachable!()
        };
        assert_eq!(tag.vendor(), "vendor");
        let mut expected = pairs.to_vec();
        expected.remove(1);
        assert!(tag.items().eq(expected));
        Ok(())
    }

    #[test]
    fn mp4_preserves_sibling_data_types_and_unrelated_atoms() -> Result<()> {
        let mut tag = Ilst::new();
        tag.set_artist("Artist".into());
        let opaque = AtomData::UnsignedInteger(42);
        let first = AtomData::UTF16("First".into());
        tag.insert(
            Atom::from_collection(
                MP4_LYRICS,
                vec![
                    first.clone(),
                    AtomData::UTF8("Second".into()),
                    opaque.clone(),
                ],
            )
            .unwrap(),
        );
        let mut native = ManualEdit::Mp4(tag);
        let before = list(&native)?;
        assert!(!before[2].editable);
        assert!(apply(&mut native, &[remove(&before[2])]).is_err());
        apply(&mut native, &[remove(&before[1])])?;
        let ManualEdit::Mp4(tag) = native else {
            unreachable!()
        };
        assert_eq!(tag.artist().as_deref(), Some("Artist"));
        assert!(tag.get(&MP4_LYRICS).unwrap().data().eq([&first, &opaque]));
        Ok(())
    }
}
