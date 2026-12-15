use lofty::id3::v2::UnsynchronizedTextFrame;

use super::*;
use crate::domain::{
    lyrics::LyricTrack,
    refinement::{EditableTags, TagPatch},
};
use crate::infrastructure::audio::{read, viewer::OpenedAudio};

fn lyrics_only() -> TaggingOptions {
    TaggingOptions {
        fields: vec![TagField::Lyrics],
        ..Default::default()
    }
}

fn incoming() -> TagValues {
    TagValues {
        lyrics: Some("[00:01.00]Provider".into()),
        ..Default::default()
    }
}

fn plain(language: [u8; 3], text: &'static str) -> Frame<'static> {
    Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
        TextEncoding::UTF8,
        language,
        "",
        text,
    ))
}

fn timed(language: [u8; 3], text: &str) -> Result<Frame<'static>> {
    let frame = SynchronizedTextFrame::new(
        TextEncoding::UTF8,
        language,
        TimestampFormat::MS,
        SyncTextContentType::Lyrics,
        None,
        vec![(200, text.to_owned())],
    );
    Ok(Frame::Binary(BinaryFrame::new(
        sync_id(),
        frame.as_bytes(WriteOptions::default())?,
    )))
}

#[test]
fn archive_assembly_replays_tags_and_preserves_other_embedded_languages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let output = root.join("winner.wav");
    let source = root.join("source.wav");
    write_wav(&output)?;
    write_wav(&source)?;
    let english = plain(*b"eng", "Short lyric");
    let chinese = plain(*b"zho", "歌词");
    let mut winner = Id3v2Tag::default();
    winner.insert(english.clone());
    winner.insert(chinese.clone());
    winner.save_to_path(&output, WriteOptions::default())?;
    let timed_english = timed(*b"eng", "Timed lyric")?;
    let mut donor = Id3v2Tag::default();
    donor.insert(timed_english.clone());
    donor.save_to_path(&source, WriteOptions::default())?;
    let original = disk::read(&source)?;

    let file = File::open(&output)?;
    let identity = FileIdentity::from_file(&file)?;
    let local = archive::read(&root, "winner.wav", &identity)?;
    let input = archive::read(
        &root,
        "source.wav",
        &FileIdentity::from_file(&File::open(&source)?)?,
    )?;
    let (_, group) = input.lyrics[0].analyze();
    let group = group.context("missing lyric group")?;
    let patch = archive::Patch {
        tags: TagPatch {
            set: EditableTags {
                artist: Some("Selected artist".into()),
                ..Default::default()
            },
            clear: Vec::new(),
        },
        lyrics: vec![archive::LyricChange {
            selected: input.lyrics[0].clone(),
            replaced: local
                .lyrics
                .into_iter()
                .filter(|lyric| lyric.analyze().1.as_ref() == Some(&group))
                .collect(),
            language: group.language,
            kind: group.kind,
        }],
        ..Default::default()
    };
    let planned = archive::plan(&root, "winner.wav", &identity, change_time(&file)?, &patch)?;
    let staged = checkpoint(&root, &checkpoint(&root, &planned)?)?;
    let preflight = archive::advance(&root, &staged, false, &|| {
        Err(crate::infrastructure::discovery::ReadChanged.into())
    });
    assert!(
        preflight
            .unwrap_err()
            .is::<crate::infrastructure::discovery::ReadChanged>()
    );
    assert_eq!(FileIdentity::from_file(&File::open(&output)?)?, identity);
    let (parent, name) = open_parent(&root, "winner.wav")?;
    let temp_name = format!(".musicdrawer-{}.tmp", staged.token);
    fs::renameat_with(
        &parent,
        temp_name.as_str(),
        &parent,
        name,
        RenameFlags::EXCHANGE,
    )?;

    let Step::Done(item) = archive::advance(&root, &staged, true, &|| {
        anyhow::bail!("replay called the pre-publication check")
    })?
    else {
        anyhow::bail!("missing reconciled archive tag result");
    };
    assert_eq!(item.status, ItemStatus::Updated);
    assert_eq!(
        item.media.unwrap().artist.as_deref(),
        Some("Selected artist")
    );
    let after = read_id3(&File::open(&output)?, FileType::Wav)?;
    assert!((&after).into_iter().any(|frame| frame == &chinese));
    assert!((&after).into_iter().any(|frame| frame == &timed_english));
    assert!(!(&after).into_iter().any(|frame| frame == &english));
    assert!(!root.join(temp_name).exists());
    assert_eq!(disk::read(&source)?, original);
    Ok(())
}

#[test]
fn valid_native_tracks_survive_empty_peers_and_matching_timed_copies_count_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "mixed.wav";
    let path = root.join(name);
    write_wav(&path)?;
    let mut native = Id3v2Tag::default();
    native.insert(plain(*b"jpn", "[ti:曲]\n[00:00.12]"));
    native.insert(plain(*b"eng", "Original"));
    native.insert(timed(*b"eng", "Original")?);
    native.insert(timed(*b"jpn", "[00:00.00]")?);
    native.insert(timed(*b"zho", "翻译")?);
    native.save_to_path(&path, WriteOptions::default())?;
    let size = Some("Original翻译".len() as u64);
    let original = disk::read(&path)?;
    assert_eq!(read(&root, name)?.lyrics_bytes, size);
    let editor = inspect_edit(&root, name)?;
    assert_eq!(editor.tags.lyrics.as_deref(), Some("Original"));
    assert_eq!(editor.lyrics_bytes, size);
    let viewer = OpenedAudio::open(&root, name)?;
    assert_eq!(viewer.details(&root, name)?.0.lyrics_bytes, size);
    let options = lyrics_only();
    let inspected = inspect_current(&root, name, &options)?;
    assert!(inspected.pending(&options).is_empty());
    let Plan::Done(item) = plan_selected(&root, name, &inspected, &incoming(), &options, None)?
    else {
        anyhow::bail!("fill cannot replace local lyrics")
    };
    assert_eq!(item.status, ItemStatus::Unchanged);
    assert_eq!(disk::read(&path)?, original);
    let intent = ready(
        &root,
        name,
        &TagValues {
            artist: Some("Artist".into()),
            ..incoming()
        },
        false,
    )?;
    assert_eq!(done(&root, &intent)?.media.unwrap().lyrics_bytes, size);
    let after = read_id3(&File::open(&path)?, FileType::Wav)?;
    for frame in &native {
        assert!((&after).into_iter().any(|entry| entry == frame));
    }
    Ok(())
}

#[test]
fn empty_uslt_does_not_hide_a_valid_second_sylt() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "track.wav";
    let path = root.join(name);
    write_wav(&path)?;
    let mut native = Id3v2Tag::default();
    native.insert(plain(*b"eng", "[ar:Artist]"));
    native.insert(timed(*b"eng", "   ")?);
    native.insert(timed(*b"zho", "纯音乐，请欣赏")?);
    native.save_to_path(&path, WriteOptions::default())?;
    assert_eq!(
        read(&root, name)?.lyrics_bytes,
        Some("纯音乐，请欣赏".len() as u64)
    );
    assert_eq!(
        inspect_edit(&root, name)?.tags.lyrics.as_deref(),
        Some("[00:00.200]纯音乐，请欣赏")
    );
    assert!(
        inspect_current(&root, name, &lyrics_only())?
            .pending(&lyrics_only())
            .is_empty()
    );
    Ok(())
}

#[test]
fn only_proven_empty_lyrics_are_fillable_and_legacy_cache_is_ignored() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "empty.wav";
    let path = root.join(name);
    write_wav(&path)?;
    let mut native = Id3v2Tag::default();
    native.insert(plain(*b"eng", "[ar:Artist]\n[00:01.22]"));
    native.insert(plain(*b"fra", ""));
    native.insert(timed(*b"zho", "\u{feff}  ")?);
    native.save_to_path(&path, WriteOptions::default())?;
    let options = lyrics_only();
    let id = FileIdentity::from_file(&File::open(&path)?)?;
    let mut cached = cached_media(&root, name, &id)?;
    assert_eq!(cached.media.lyrics_bytes, None);
    assert!(!cached.media.lyrics_unknown);
    assert_eq!(inspect_edit(&root, name)?.tags.lyrics, None);
    let mut legacy = serde_json::to_value(cached.media.cache.take())?;
    legacy.as_object_mut().unwrap().remove("lyric_version");
    legacy["present"] = serde_json::json!(["lyrics"]);
    cached.media.cache = serde_json::from_value(legacy)?;
    cached.media.lyrics_bytes = Some(123);
    assert_eq!(
        discovery::read_cached(&root, name, &id, Some(&cached))?
            .0
            .lyrics_bytes,
        None
    );
    let inspected = inspect_selected(&root, name, &id, &options, Some(&cached))?.0;
    assert_eq!(inspected.pending(&options), options.fields);
    let Plan::Write(intent) = plan_selected(&root, name, &inspected, &incoming(), &options, None)?
    else {
        anyhow::bail!("empty tracks should permit fill")
    };
    let result = done(&root, &checkpoint(&root, &checkpoint(&root, &intent)?)?)?;
    assert_eq!(result.updated_fields, [TagField::Lyrics]);
    assert_eq!(result.media.unwrap().lyrics_bytes, Some(8));
    assert_eq!(
        inspect_edit(&root, name)?.tags.lyrics.as_deref(),
        Some("Provider")
    );
    Ok(())
}

fn raw_uslt(path: &Path, bodies: &[&[u8]]) -> Result<Vec<u8>> {
    let mut id3 = b"ID3\x04\0\0\0\0\0\0".to_vec();
    for body in bodies {
        id3.extend_from_slice(b"USLT\0\0\0");
        id3.push(body.len().try_into()?);
        id3.extend_from_slice(&[0, 0]);
        id3.extend_from_slice(body);
    }
    assert!(id3.len() - 10 < 128);
    id3[9] = (id3.len() - 10).try_into()?;
    let data = if path.extension().is_some_and(|ext| ext == "wav") {
        write_wav(path)?;
        let mut wav = disk::read(path)?;
        wav.extend_from_slice(b"id3 ");
        wav.extend_from_slice(&(id3.len() as u32).to_le_bytes());
        wav.extend_from_slice(&id3);
        if !wav.len().is_multiple_of(2) {
            wav.push(0);
        }
        let size = wav.len() as u32 - 8;
        wav[4..8].copy_from_slice(&size.to_le_bytes());
        wav
    } else {
        id3.extend_from_slice(&fixture("audio.mp3").0);
        id3
    };
    disk::write(path, &data)?;
    Ok(data)
}

#[test]
fn duplicate_empty_uslt_requires_an_actual_lyric_fill() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let options = lyrics_only();
    let frames: &[&[u8]] = &[b"\x03eng\0[ti:Song]", b"\x03eng\0[00:00.00]"];
    for name in ["test.wav", "test.mp3"] {
        let path = root.join(name);
        let before = raw_uslt(&path, frames)?;
        let scanned = read(&root, name)?;
        assert_eq!(scanned.lyrics_bytes, None);
        assert!(!scanned.lyrics_unknown);
        let inspected = inspect_current(&root, name, &options)?;
        assert_eq!(inspected.pending(&options), [TagField::Lyrics]);
        for lyrics in [None, Some("[00:00.00]".into())] {
            let retitle = TagValues {
                title: Some("Retitled".into()),
                lyrics,
                ..Default::default()
            };
            assert!(plan(&root, name, &inspected.identity, &retitle, false).is_err());
        }
        assert_eq!(disk::read(&path)?, before);
        let Plan::Write(intent) =
            plan_selected(&root, name, &inspected, &incoming(), &options, None)?
        else {
            anyhow::bail!("expected both empty USLT frames to permit fill")
        };
        let staged = checkpoint(&root, &checkpoint(&root, &intent)?)?;
        assert_eq!(disk::read(&path)?, before);
        let result = done(&root, &staged)?;
        assert_eq!(result.status, ItemStatus::Updated);
        assert_eq!(result.updated_fields, [TagField::Lyrics]);
        let media = result.media.unwrap();
        assert_eq!(media.lyrics_bytes, Some(8));
        assert!(!media.lyrics_unknown);
        assert_eq!(
            inspect_edit(&root, name)?.tags.lyrics.as_deref(),
            Some("Provider")
        );
        let tagged = parse(&File::open(&path)?, name)?;
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(
            tag.get_strings(ItemKey::UnsyncLyrics).collect::<Vec<_>>(),
            ["Provider"]
        );
        assert_eq!(sync_lyrics(tag), Some(vec![(1000, "Provider".into())]));
        assert!(
            inspect_current(&root, name, &options)?
                .pending(&options)
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn duplicate_uslt_with_valid_or_unknown_peer_never_uses_the_empty_exception() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "protected.wav";
    let path = root.join(name);
    for extra in [b"\x03fra\0Original".as_slice(), b"\x02eng\0\0\0 \x01"] {
        let before = raw_uslt(
            &path,
            &[b"\x03eng\0[ti:Song]", b"\x03eng\0[00:00.00]", extra],
        )?;
        let inspected = inspect_current(&root, name, &lyrics_only())?;
        assert!(inspected.pending(&lyrics_only()).is_empty());
        assert!(plan(&root, name, &inspected.identity, &incoming(), true).is_err());
        let editor = inspect_edit(&root, name)?;
        let patch = TagPatch {
            set: EditableTags {
                lyrics: Some("Manual".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(plan_edit(&root, name, &editor.revision, &patch).is_err());
        assert_eq!(disk::read(&path)?, before);
    }
    Ok(())
}

#[test]
fn duplicate_uslt_and_odd_utf16_protect_whole_tag_on_mp3_and_wav() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let duplicate: &[&[u8]] = &[b"\x03eng\0ORIGINAL", b"\x03eng\0[00:00.00]"];
    let odd: &[&[u8]] = &[b"\x02eng\0\0\0 \x01"];
    let odd_bom: &[&[u8]] = &[b"\x01eng\xff\xfe\0\0\xff\xfe \0\x01"];
    let described: &[&[u8]] = &[b"\x03engvoice\0ORIGINAL", b"\x03engvoice\0[ti:Song]"];
    let options = lyrics_only();
    for name in ["test.wav", "test.mp3"] {
        for (frames, expected) in [
            (duplicate, Some("ORIGINAL")),
            (described, Some("ORIGINAL")),
            (odd, None),
            (odd_bom, None),
        ] {
            let path = root.join(name);
            let before = raw_uslt(&path, frames)?;
            let size = expected.map(|text| text.len() as u64);
            assert_eq!(read(&root, name)?.lyrics_bytes, size);
            let inspected = inspect_current(&root, name, &options)?;
            assert_eq!(inspected.media.lyrics_bytes, size);
            assert_eq!(inspected.media.lyrics_unknown, expected.is_none());
            assert!(inspected.pending(&options).is_empty());
            let cached = cached_media(&root, name, &inspected.identity)?;
            assert!(
                inspect_selected(&root, name, &inspected.identity, &options, Some(&cached))?
                    .0
                    .pending(&options)
                    .is_empty()
            );
            let editor = inspect_edit(&root, name)?;
            assert_eq!(editor.tags.lyrics.as_deref(), expected);
            assert_eq!(editor.lyrics_bytes, size);
            assert!(matches!(
                plan(&root, name, &inspected.identity, &incoming(), false)?,
                Plan::Done(_)
            ));
            let retitle = TagValues {
                title: Some("Retitled".into()),
                ..Default::default()
            };
            assert!(plan(&root, name, &inspected.identity, &retitle, false).is_err());
            let patch = TagPatch {
                set: EditableTags {
                    title: retitle.title,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(plan_edit(&root, name, &editor.revision, &patch).is_err());
            assert_eq!(disk::read(&path)?, before);
        }
    }
    Ok(())
}

#[test]
fn legacy_ready_stage_cannot_publish_a_lossy_rewrite() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "track.wav";
    let path = root.join(name);
    write_wav(&path)?;
    let mut intent = ready(&root, name, &incoming(), false)?;
    let original = raw_uslt(&path, &[b"\x03eng\0ORIGINAL", b"\x03eng\0[00:00.00]"])?;
    let source = File::open(&path)?;
    intent.source = FileIdentity::from_file(&source)?;
    intent.change_time = change_time(&source)?;
    let mut saved = serde_json::to_value(intent)?;
    saved["phase"]["Ready"]
        .as_object_mut()
        .unwrap()
        .remove("lyrics_checked");
    let legacy = serde_json::from_value(saved)?;
    let result = done(&root, &legacy)?;
    assert_eq!(result.status, ItemStatus::Failed);
    assert_eq!(disk::read(&path)?, original);
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    Ok(())
}

#[test]
fn suitable_bytes_filter_each_title_and_ms_timeline_without_scoring_mirrors_twice() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "track.wav";
    let path = root.join(name);
    write_wav(&path)?;
    let mut native = Id3v2Tag::default();
    native.insert(plain(*b"eng", "Original"));
    native.insert(plain(*b"fra", "[ti:Elsewhere]\nBonjour"));
    native.insert(timed(*b"eng", "Original")?);
    for (lang, ms, text) in [(*b"jpn", 5500, "Late"), (*b"zho", 400, "中文")] {
        let frame = SynchronizedTextFrame::new(
            TextEncoding::UTF8,
            lang,
            TimestampFormat::MS,
            SyncTextContentType::Lyrics,
            None,
            vec![(ms, text.to_owned())],
        );
        native.insert(Frame::Binary(BinaryFrame::new(
            sync_id(),
            frame.as_bytes(WriteOptions::default())?,
        )));
    }
    native.save_to_path(&path, WriteOptions::default())?;
    let parsed = parse(&File::open(&path)?, name)?;
    let embedded = EmbeddedLyrics::read(&parsed);
    let track = LyricTrack {
        title: Some("Original"),
        duration_ms: Some(1000),
    };
    assert_eq!(embedded.suitable_bytes(track), "Original中文".len() as u64);
    assert_eq!(
        embedded.suitable_bytes(LyricTrack {
            duration_ms: Some(6000),
            ..track
        }),
        "Original中文Late".len() as u64
    );
    assert_eq!(
        embedded.suitable_bytes(LyricTrack::default()),
        embedded.bytes()
    );
    Ok(())
}

#[test]
fn unterminated_uslt_descriptions_cannot_lose_text_to_fill() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "audio.mp3";
    let path = root.join(name);
    for body in [
        b"\x03engNo separator".as_slice(),
        b"\x03eng",
        b"\x03eng\0\xff",
        b"\x03\x01\x02\x03\0",
    ] {
        let original = raw_uslt(&path, &[body])?;
        let id = FileIdentity::from_file(&File::open(&path)?)?;
        let plan = plan(&root, name, &id, &incoming(), false);
        assert!(!matches!(plan, Ok(Plan::Write(_))), "{body:?}");
        assert_eq!(disk::read(&path)?, original);
    }
    Ok(())
}

#[test]
fn malformed_or_undecodable_frames_never_authorize_fill() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "malformed.wav";
    let path = root.join(name);
    for frame in [
        Frame::Binary(BinaryFrame::new(sync_id(), vec![255, 0])),
        Frame::Binary(BinaryFrame::new(
            sync_id(),
            b"\x03eng\x02\x01no terminator".to_vec(),
        )),
        plain(*b"eng", "\u{fffd}"),
        plain(*b"eng", "[00:99.00]"),
    ] {
        write_wav(&path)?;
        let mut native = Id3v2Tag::default();
        native.insert(frame);
        native.save_to_path(&path, WriteOptions::default())?;
        let original = disk::read(&path)?;
        let options = lyrics_only();
        let inspected = inspect_current(&root, name, &options)?;
        assert_eq!(inspected.media.lyrics_bytes, None);
        assert!(inspected.media.lyrics_unknown);
        assert!(inspected.pending(&options).is_empty());
        assert!(matches!(
            plan(&root, name, &inspected.identity, &incoming(), false)?,
            Plan::Done(_)
        ));
        assert_eq!(disk::read(&path)?, original);
    }
    Ok(())
}

#[test]
fn flac_empty_comments_are_fillable_but_valid_alternate_words_survive() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "audio.flac";
    let path = root.join(name);
    let (original, frames) = fixture(name);
    disk::write(&path, original)?;
    let mut native = read_vorbis(&File::open(&path)?, FileType::Flac)?;
    native.push("LYRICS".into(), "[ti:Title]".into());
    native.push("UNSYNCEDLYRICS".into(), "[00:01.12]".into());
    native.save_to_path(&path, WriteOptions::default())?;
    assert_eq!(read(&root, name)?.lyrics_bytes, None);
    let options = lyrics_only();
    assert_eq!(
        inspect_current(&root, name, &options)?.pending(&options),
        options.fields
    );
    let intent = ready(&root, name, &incoming(), false)?;
    assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
    assert_eq!(inspect_edit(&root, name)?.tags.lyrics, incoming().lyrics);
    native.push("UNSYNCEDLYRICS".into(), "Words".into());
    native.save_to_path(&path, WriteOptions::default())?;
    assert_eq!(
        inspect_edit(&root, name)?.tags.lyrics.as_deref(),
        Some("Words")
    );
    assert_eq!(read(&root, name)?.lyrics_bytes, Some(5));
    assert!(
        inspect_current(&root, name, &options)?
            .pending(&options)
            .is_empty()
    );
    let edit = ready(
        &root,
        name,
        &TagValues {
            title: Some("Revised".into()),
            ..incoming()
        },
        false,
    )?;
    assert_eq!(done(&root, &edit)?.media.unwrap().lyrics_bytes, Some(5));
    let after = read_vorbis(&File::open(&path)?, FileType::Flac)?;
    assert!(
        after
            .items()
            .any(|(key, text)| key == "UNSYNCEDLYRICS" && text == "Words")
    );
    assert!(disk::read(&path)?.ends_with(&frames));
    Ok(())
}

#[test]
fn multilingual_sidecars_recheck_before_exchange_and_do_not_inflate_counts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "简单爱.flac";
    let path = root.join(name);
    let (original, _) = fixture("audio.flac");
    disk::write(&path, &original)?;
    disk::write(root.join("简单爱.lrc"), "[ti:简单爱]\n[00:12.00]")?;
    disk::write(root.join("简单爱 (Live).zh.lrc"), "Other")?;
    let subtitles = root.join("简单爱.en.srt");
    disk::write(&subtitles, "")?;
    let options = lyrics_only();
    let inspected = inspect_current(&root, name, &options)?;
    assert_eq!(inspected.media.lyrics_bytes, None);
    assert!(!inspected.media.lyrics_unknown);
    assert_eq!(inspected.pending(&options), options.fields);
    let Plan::Write(intent) = plan_selected(&root, name, &inspected, &incoming(), &options, None)?
    else {
        anyhow::bail!("expected lyric fill")
    };
    let staged = checkpoint(&root, &checkpoint(&root, &intent)?)?;
    let guard = File::open(&subtitles)?;
    fs::flock(&guard, FlockOperation::NonBlockingLockExclusive)?;
    assert_eq!(
        advance(&root, &staged)
            .unwrap_err()
            .downcast_ref::<TagBusy>(),
        Some(&TagBusy::Locked)
    );
    fs::flock(&guard, FlockOperation::Unlock)?;
    let english = "1\n00:00:00,000 --> 00:00:01,000\nWords\n";
    disk::write(&subtitles, english)?;
    let retry = checkpoint(&root, &staged)?;
    assert_eq!(
        advance(&root, &retry)
            .unwrap_err()
            .downcast_ref::<TagBusy>(),
        Some(&TagBusy::Changed)
    );
    let chinese = "纯音乐，请欣赏";
    disk::write(root.join("简单爱.繁体.lrc"), chinese)?;
    assert_eq!(
        read(&root, name)?.lyrics_bytes,
        Some((english.len() + chinese.len()) as u64)
    );
    assert!(
        inspect_current(&root, name, &options)?
            .pending(&options)
            .is_empty()
    );
    assert_eq!(disk::read(&path)?, original);
    disk::write(&subtitles, [0xff, 0xfe, 0x91])?;
    disk::remove_file(root.join("简单爱.繁体.lrc"))?;
    let inspected = inspect_current(&root, name, &options)?;
    assert_eq!(inspected.media.lyrics_bytes, None);
    assert!(inspected.media.lyrics_unknown);
    assert!(inspected.pending(&options).is_empty());
    disk::write(root.join("简单爱.繁体.lrc"), chinese)?;
    let mixed = read(&root, name)?;
    assert_eq!(mixed.lyrics_bytes, Some(chinese.len() as u64));
    assert!(mixed.lyrics_unknown);
    disk::write(&subtitles, "")?;
    let valid = read(&root, name)?;
    assert_eq!(valid.lyrics_bytes, mixed.lyrics_bytes);
    assert!(!valid.lyrics_unknown);
    Ok(())
}

#[test]
fn unknown_is_independent_of_valid_bytes_in_cache_viewer_and_inspection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "mix.wav";
    let path = root.join(name);
    write_wav(&path)?;
    let mut native = Id3v2Tag::default();
    native.insert(plain(*b"eng", "Words"));
    native.save_to_path(&path, WriteOptions::default())?;
    let subtitle = root.join("mix.zh.lrc");
    disk::write(&subtitle, "[ti:Title]\n[00:00.01]")?;
    let valid = read(&root, name)?;
    assert_eq!(valid.lyrics_bytes, Some(5));
    assert!(!valid.lyrics_unknown);
    let legacy = serde_json::to_value(&valid)?;
    assert!(legacy.get("lyrics_unknown").is_none());
    assert!(!serde_json::from_value::<Media>(legacy)?.lyrics_unknown);

    disk::write(&subtitle, [0xff, 0xfe, 1])?;
    let id = FileIdentity::from_file(&File::open(&path)?)?;
    let cached = cached_media(&root, name, &id)?;
    let options = lyrics_only();
    let cached_read = inspect_selected(&root, name, &id, &options, Some(&cached))?.0;
    assert!(cached_read.hints.is_none());
    for media in [
        cached.media,
        cached_read.media,
        inspect(&root, name)?.2,
        OpenedAudio::open(&root, name)?.details(&root, name)?.0,
    ] {
        assert_eq!(media.lyrics_bytes, Some(5));
        assert!(media.lyrics_unknown);
        assert_eq!(serde_json::to_value(&media)?["lyrics_unknown"], true);
    }
    disk::write(&subtitle, "")?;
    native.insert(Frame::Binary(BinaryFrame::new(sync_id(), vec![0xff, 0])));
    native.save_to_path(&path, WriteOptions::default())?;
    let media = read(&root, name)?;
    assert_eq!(media.lyrics_bytes, Some(5));
    assert!(media.lyrics_unknown);
    Ok(())
}
