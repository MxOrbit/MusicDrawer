use super::*;
use crate::infrastructure::audio::{embedded_lyric_evidence, tests::write_wav};
use std::fs;

fn rewrite(input: &[u8]) -> Result<File> {
    let original = tempfile::NamedTempFile::new()?;
    fs::write(original.path(), input)?;
    let source = File::open(original.path())?;
    let mut staged = tempfile::tempfile()?;
    assert!(strip_empty_embedded_lyrics(&source, &mut staged)?);
    assert_eq!(fs::read(original.path())?, input);
    let mut next = tempfile::tempfile()?;
    assert!(!strip_empty_embedded_lyrics(&staged, &mut next)?);
    assert_eq!(next.metadata()?.len(), 0);
    Ok(staged)
}

fn frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 128);
    [id.as_slice(), &[0, 0, 0, body.len() as u8, 0, 0], body].concat()
}

fn id3(frames: &[&[u8]], padding: usize) -> Vec<u8> {
    let mut bytes = b"ID3\x04\0\0\0\0\0\0".to_vec();
    for frame in frames {
        bytes.extend_from_slice(frame);
    }
    bytes.resize(bytes.len() + padding, 0);
    let size = bytes.len() - 10;
    assert!(size < 16_384);
    bytes[8] = (size >> 7) as u8;
    bytes[9] = (size & 0x7f) as u8;
    bytes
}

fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut bytes = [id.as_slice(), &(body.len() as u32).to_le_bytes(), body].concat();
    if !body.len().is_multiple_of(2) {
        bytes.push(0);
    }
    bytes
}

#[test]
fn strips_individual_same_key_id3_lyrics_and_keeps_all_other_bytes() -> Result<()> {
    let empty = frame(b"USLT", b"\x03engsame\0[ti:Track]\n[00:03.00]");
    let valid = frame(b"USLT", "\x03engsame\0纯音乐，请欣赏".as_bytes());
    let unknown = frame(b"USLT", b"\x03engsame\0\xff");
    let sync_empty = frame(b"SYLT", b"\x03eng\x02\x01same\0 \0\0\0\0\x0a");
    let sync_valid = frame(b"SYLT", b"\x03eng\x02\x01same\0Words\0\0\0\0\x0a");
    let sync_truncated = frame(b"SYLT", b"\x03eng\x02\x01same\0 \0\0\x0a");
    let odd_utf16 = frame(b"USLT", b"\x02eng\0\0\0 \0");
    let reversed_bom = frame(b"USLT", b"\x02eng\0\0\xff\xfe");
    let mut flagged = frame(b"USLT", b"\x03engsame\0 ");
    flagged[9] = 4; // Frame encryption flag.
    let cover = frame(b"APIC", b"\0image/png\0\x03front\0\x89PNG\r\n\x1a\n");
    let private = frame(b"PRIV", b"vendor\0opaque\0\xff");
    let before = id3(
        &[
            &empty,
            &valid,
            &unknown,
            &sync_empty,
            &sync_valid,
            &sync_truncated,
            &odd_utf16,
            &reversed_bom,
            &flagged,
            &cover,
            &private,
        ],
        1,
    );
    let after = id3(
        &[
            &valid,
            &unknown,
            &sync_valid,
            &sync_truncated,
            &odd_utf16,
            &reversed_bom,
            &flagged,
            &cover,
            &private,
        ],
        1 + empty.len() + sync_empty.len(),
    );
    assert_eq!(before.len(), after.len());

    let (audio, _) = super::super::tests::fixture("audio.mp3");
    let mut id3v1 = [0; 128];
    id3v1[..9].copy_from_slice(b"TAGLegacy");
    let mp3 = [&before, &audio[..], &id3v1].concat();
    let mut staged = rewrite(&mp3)?;
    let mut actual = Vec::new();
    staged.read_to_end(&mut actual)?;
    assert_eq!(actual, [&after, &audio[..], &id3v1].concat());

    let wav = tempfile::NamedTempFile::new()?;
    write_wav(wav.path())?;
    let mut pcm = fs::read(wav.path())?;
    pcm[44..48].copy_from_slice(&[0x34, 0x12, 0x98, 0xfe]);
    let wav_with_tag = |id3| {
        let info = chunk(b"LIST", b"INFOINAM\x06\0\0\0title\0");
        let junk = chunk(b"JUNK", b"odd");
        let mut wave = [pcm.as_slice(), &info, &chunk(b"id3 ", id3), &junk].concat();
        let size = (wave.len() - 8) as u32;
        wave[4..8].copy_from_slice(&size.to_le_bytes());
        wave
    };
    let mut staged = rewrite(&wav_with_tag(&before))?;
    actual.clear();
    staged.read_to_end(&mut actual)?;
    assert_eq!(actual, wav_with_tag(&after));
    Ok(())
}

#[test]
fn no_op_and_invalid_staging_leave_original_safe() -> Result<()> {
    let (audio, _) = super::super::tests::fixture("audio.mp3");
    let unknown = frame(b"SYLT", b"\x03eng\x02\x01malformed");
    let good = frame(b"USLT", b"\x03eng\0Words");
    let data = [id3(&[&good, &unknown], 0), audio].concat();
    let source = tempfile::NamedTempFile::new()?;
    fs::write(source.path(), &data)?;
    let file = File::open(source.path())?;
    let mut staged = tempfile::tempfile()?;
    assert!(!strip_empty_embedded_lyrics(&file, &mut staged)?);
    assert_eq!(staged.metadata()?.len(), 0);
    staged.write_all(b"existing")?;
    assert!(strip_empty_embedded_lyrics(&file, &mut staged).is_err());
    assert!(strip_empty_embedded_lyrics(&file, &mut file.try_clone()?).is_err());
    assert_eq!(fs::read(source.path())?, data);
    Ok(())
}

fn comment(prefix: &[u8], entries: &[&[u8]], suffix: &[u8]) -> Vec<u8> {
    let mut bytes = [prefix, b"\x06\0\0\0vendor"].concat();
    bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        bytes.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        bytes.extend_from_slice(entry);
    }
    bytes.extend_from_slice(suffix);
    bytes
}

fn flac_block(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut header = (body.len() as u32).to_be_bytes();
    header[0] = kind;
    [header.as_slice(), body].concat()
}

#[test]
fn flac_keeps_raw_comments_picture_application_and_frames() -> Result<()> {
    let (fixture, frames) = super::super::tests::fixture("audio.flac");
    let keep: [&[u8]; 5] = [
        b"TITLE=",
        b"LYRICS=Real words",
        b"LYRICS=\xff",
        b"UnSyNcEdLyRiCs=[00:xx]",
        b"NAME=Other=value",
    ];
    let mut mixed = keep.to_vec();
    mixed.insert(1, b"lyrics=\xEF\xBB\xBF[ti:Track]\n[00:02.00]");
    mixed.push(b"UNSYNCEDLYRICS=");
    let old = comment(b"", &mixed, b"");
    let new = comment(b"", &keep, b"");
    let app = flac_block(2, b"abcdopaque data\0");
    let picture = flac_block(0x86, b"raw picture block preserved exactly");
    let body = |tags: Vec<u8>| [&fixture[..42], &app, &tags, &picture, &frames].concat();
    let mut expected = flac_block(4, &new);
    expected.extend(flac_block(1, &vec![0; old.len() - new.len() - 4]));
    let original = body(flac_block(4, &old));
    let mut file = tempfile::tempfile()?;
    file.write_all(&original)?;
    assert_eq!(removable_lyric_evidence(&file, FileType::Flac)?, (2, true));
    let mut edited = rewrite(&original)?;
    assert_eq!(
        removable_lyric_evidence(&edited, FileType::Flac)?,
        (0, true)
    );
    let mut actual = Vec::new();
    edited.read_to_end(&mut actual)?;
    assert_eq!(actual, body(expected));
    Ok(())
}

fn atom(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&((body.len() + 8) as u32).to_be_bytes()[..], id, body].concat()
}

fn atom_value(kind: u32, locale: u32, bytes: &[u8]) -> Vec<u8> {
    atom(
        b"data",
        &[&kind.to_be_bytes(), &locale.to_be_bytes(), bytes].concat(),
    )
}

#[test]
fn mp4_keeps_locale_unknown_atoms_artwork_and_sample_offsets() -> Result<()> {
    let zero = atom_value(1, 0, b"");
    let empty_utf16 = atom_value(2, 15, b"\xfe\xff\0 \0\t");
    let good = atom_value(1, 8, b"Actual words");
    let unknown = atom_value(77, 99, b"\xff\x01opaque");
    let malformed = atom_value(2, 3, b"\0 \0");
    let old = atom(
        b"\xa9lyr",
        &[zero.as_slice(), &good, &empty_utf16, &unknown, &malformed].concat(),
    );
    let keep = atom(
        b"\xa9lyr",
        &[good.as_slice(), &unknown, &malformed].concat(),
    );
    let padding = atom(b"free", &vec![0; zero.len() + empty_utf16.len() - 8]);
    let only_empty = atom(b"\xa9lyr", &zero);
    let full_padding = atom(b"free", &vec![0; only_empty.len() - 8]);
    let shape = |lyrics: &[u8], second: &[u8]| {
        let cover = atom(b"covr", &atom_value(14, 0, b"\x89PNG\r\n\x1a\nartwork"));
        let title = atom(b"\xa9nam", &atom_value(1, 0, b"Title"));
        let list = atom(b"ilst", &[&cover[..], lyrics, &title, second].concat());
        let handler = atom(b"hdlr", b"\0\0\0\0\0\0\0\0mdir");
        let meta = atom(b"meta", &[&[0; 4][..], &handler, &list].concat());
        let udta = atom(b"udta", &meta);
        let trak = atom(b"trak", &atom(b"stco", b"opaque sample offset table"));
        let moov = atom(b"moov", &[trak, udta].concat());
        [
            atom(b"ftyp", b"M4A \0\0\0\0M4A "),
            moov,
            atom(b"mdat", b"audio media packets"),
        ]
        .concat()
    };
    let mp4 = tempfile::NamedTempFile::new()?;
    fs::write(mp4.path(), shape(&only_empty, b""))?;
    assert_eq!(
        embedded_lyric_evidence(mp4.as_file(), "track.m4a")?,
        (1, false)
    );

    let mut staged = rewrite(&shape(&old, &only_empty))?;
    let mut actual = Vec::new();
    staged.read_to_end(&mut actual)?;
    assert_eq!(actual, shape(&[keep, padding].concat(), &full_padding));
    Ok(())
}

fn ogg_page(flags: u8, seq: u32, granule: u64, laces: &[u8], data: &[u8]) -> Vec<u8> {
    assert_eq!(
        data.len(),
        laces.iter().map(|&lace| usize::from(lace)).sum::<usize>()
    );
    let mut header = *b"OggS\0\0\0\0\0\0\0\0\0\0test\0\0\0\0\0\0\0\0\0";
    header[5] = flags;
    header[6..14].copy_from_slice(&granule.to_le_bytes());
    header[18..22].copy_from_slice(&seq.to_le_bytes());
    header[26] = laces.len() as u8;
    let mut page = [header.as_slice(), laces, data].concat();
    let crc = ogg::ogg_crc(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    page
}

#[test]
fn ogg_preserves_opaque_suffix_and_other_packets_across_comment_pages() -> Result<()> {
    assert_eq!(ogg::ogg_crc(b"123456789"), 0x89a1_897f);
    let large = [b"METADATA_BLOCK_PICTURE=".as_slice(), &[b'A'; 250]].concat();
    for (head, prefix, suffix) in [
        (
            b"OpusHead\x01\x01\0\0\x80\xbb\0\0\0\0\0".as_slice(),
            b"OpusTags".as_slice(),
            b"\x01unknown suffix".as_slice(),
        ),
        (
            b"\x01vorbis\0\0\0\0\x01\x80\xbb\0\0\0\0\0\0\0\0\0\0\0\0\0\0\xb8\x01",
            b"\x03vorbis",
            b"\x01",
        ),
        (b"Speex   ", b"", b""),
    ] {
        let keep = [
            b"LYRICS=Words".as_slice(),
            &large,
            b"TITLE=",
            b"LYRICS=\xff",
        ];
        let new = comment(prefix, &keep, suffix);
        let old = comment(
            prefix,
            &[&keep[..], &[b"UNSYNCEDLYRICS=[00:01.10]".as_slice()]].concat(),
            suffix,
        );
        let stream = |comments: &[u8]| {
            let (a, b) = comments.split_at(255);
            let shared = b"setup or audio packet";
            [
                ogg_page(2, 1, 0, &[head.len() as u8], head),
                ogg_page(0, 2, u64::MAX, &[255], a),
                ogg_page(
                    1,
                    3,
                    720,
                    &[b.len() as u8, shared.len() as u8],
                    &[b, shared].concat(),
                ),
                ogg_page(4, 4, 960, &[3], b"end"),
            ]
            .concat()
        };
        let mut staged = rewrite(&stream(&old))?;
        let mut actual = Vec::new();
        staged.read_to_end(&mut actual)?;
        assert_eq!(actual, stream(&new));
    }
    Ok(())
}

#[test]
fn ogg_declines_chained_streams_and_rejects_corrupt_comment_pages() -> Result<()> {
    let first = ogg_page(2, 1, 0, &[8], b"OpusHead");
    let comment = comment(b"OpusTags", &[b"LYRICS="], b"");
    let mut page = ogg_page(0, 2, 0, &[comment.len() as u8], &comment);
    let end = ogg_page(4, 3, 960, &[3], b"end");
    let original = tempfile::NamedTempFile::new()?;
    let mut staged = tempfile::tempfile()?;
    let chained = [&first[..], &page, &end, &first, &page, &end].concat();
    fs::write(original.path(), &chained)?;
    assert!(!strip_empty_embedded_lyrics(
        original.as_file(),
        &mut staged
    )?);
    assert_eq!(staged.metadata()?.len(), 0);

    page[22] ^= 1;
    let corrupt = [&first[..], &page, &end].concat();
    fs::write(original.path(), &corrupt)?;
    let error = strip_empty_embedded_lyrics(original.as_file(), &mut staged).unwrap_err();
    assert!(format!("{error:#}").contains("invalid Ogg header page checksum"));
    assert_eq!(staged.metadata()?.len(), 0);
    assert_eq!(fs::read(original.path())?, corrupt);
    Ok(())
}

#[test]
fn wav_readback_reports_valid_and_unknown_lyrics_after_cleanup() -> Result<()> {
    let wav = tempfile::NamedTempFile::new()?;
    write_wav(wav.path())?;
    let empty = frame(b"USLT", b"\x03eng\0[00:12]");
    let good = frame(b"USLT", b"\x03eng\0Words");
    let unknown = frame(b"SYLT", b"\x03eng\x02\x01unterminated");
    let mut audio = fs::read(wav.path())?;
    audio.extend(chunk(b"ID3 ", &id3(&[&empty, &good, &unknown], 0)));
    let size = (audio.len() - 8) as u32;
    audio[4..8].copy_from_slice(&size.to_le_bytes());
    fs::write(wav.path(), &audio)?;
    assert_eq!(
        embedded_lyric_evidence(wav.as_file(), "track.wav")?,
        (1, true)
    );
    let staged = rewrite(&audio)?;
    assert_eq!(embedded_lyric_evidence(&staged, "track.wav")?, (0, true));
    let parsed = super::super::parse(&staged, "track.wav")?;
    assert_eq!(
        super::super::EmbeddedLyrics::read(&parsed)
            .texts()
            .collect::<Vec<_>>(),
        ["Words"]
    );
    Ok(())
}

#[test]
fn reports_empty_lyrics_in_an_id3v23_extended_tag_without_rewriting_it() -> Result<()> {
    let wav = tempfile::NamedTempFile::new()?;
    write_wav(wav.path())?;
    let lyrics = frame(b"USLT", b"\x00eng\0[00:12]");
    let mut tag = id3(&[&lyrics], 0);
    tag[3] = 3;
    tag[5] = 0x40;
    tag.splice(10..10, [0, 0, 0, 6, 0, 0, 0, 0, 0, 0]);
    let size = u32::try_from(tag.len() - 10)?.synch()?;
    tag[6..10].copy_from_slice(&size.to_be_bytes());
    let mut original = fs::read(wav.path())?;
    original.extend(chunk(b"ID3 ", &tag));
    let size = (original.len() - 8) as u32;
    original[4..8].copy_from_slice(&size.to_le_bytes());
    fs::write(wav.path(), &original)?;

    assert_eq!(
        embedded_lyric_evidence(wav.as_file(), "track.wav")?,
        (0, true)
    );
    let mut staged = tempfile::tempfile()?;
    assert!(!strip_empty_embedded_lyrics(wav.as_file(), &mut staged)?);
    assert_eq!(staged.metadata()?.len(), 0);
    assert_eq!(fs::read(wav.path())?, original);
    Ok(())
}
