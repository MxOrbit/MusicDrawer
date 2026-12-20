use super::*;
use crate::domain::refinement::{EditField, EditableTags, RevisionChanged, TagPatch};
use crate::infrastructure::discovery::physical_identity;
use lofty::id3::v2::{ExtendedTextFrame, TextInformationFrame, UniqueFileIdentifierFrame};
use lofty::mp4::{Atom, AtomData, AtomIdent, Mp4File};
use lofty::ogg::VorbisComments;

mod artwork;

fn edit(root: &Path, path: &str, patch: TagPatch) -> Result<JobItem> {
    let snapshot = inspect_edit(root, path)?;
    let Plan::Write(intent) = plan_edit(root, path, &snapshot.revision, &patch)? else {
        anyhow::bail!("expected manual tag write");
    };
    let reserved = checkpoint(root, &intent)?;
    let ready = checkpoint(root, &reserved)?;
    assert!(ready.patch.is_none());
    done(root, &ready)
}

fn file_identity(path: &Path) -> Result<String> {
    let file = File::open(path)?;
    physical_identity(&file, &FileIdentity::from_file(&file)?)
}

#[test]
fn music_credits_roundtrip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    for path in ["audio.mp3", "audio.flac"] {
        disk::write(root.join(path), fixture(path).0)?;
        check_credits(&root, path)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires existing ffmpeg with an AAC encoder"]
fn mp4_music_credits_roundtrip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    write_m4a(&root.join("credits.m4a"))?;
    check_credits(&root, "credits.m4a")
}

fn check_credits(root: &Path, path: &str) -> Result<()> {
    let set = EditableTags {
        genre: Some("Jazz".into()),
        composer: Some("Composer".into()),
        conductor: Some("Conductor".into()),
        lyricist: Some("Lyricist".into()),
        isrc: Some("USABC2600001".into()),
        publisher: Some("Publisher".into()),
        copyright: Some("© 2026".into()),
        ..Default::default()
    };
    let fields = EditField::ALL
        .into_iter()
        .filter(|field| field.supplied_by(&set))
        .collect::<Vec<_>>();
    let patch = TagPatch {
        set: set.clone(),
        ..Default::default()
    };
    let identity = file_identity(&root.join(path))?;
    let review = inspect_edit_precondition(root, path, &identity, None, Some(&patch))?
        .context("credit preview")?;
    let Plan::Write(intent) =
        plan_inventory_edit(root, path, &identity, &review.signature, &patch)?
    else {
        anyhow::bail!("expected credit write");
    };
    let ready = checkpoint(root, &checkpoint(root, &intent)?)?;
    let result = done(root, &ready)?;
    assert_eq!(result.updated_fields.len(), fields.len(), "{result:?}");
    assert_eq!(
        inspect_edit(root, path)?
            .tags
            .select(|field| fields.contains(&field)),
        set
    );
    edit(
        root,
        path,
        TagPatch {
            clear: fields.clone(),
            ..Default::default()
        },
    )?;
    assert_eq!(
        inspect_edit(root, path)?
            .tags
            .select(|field| fields.contains(&field)),
        EditableTags::default()
    );
    Ok(())
}

#[test]
fn mp3_edit_ignores_invalid_legacy_year_and_preserves_the_footer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.mp3";
    let disk_path = root.join(path);
    let (mut data, _) = fixture(path);
    let mut footer = [0; 128];
    footer[..3].copy_from_slice(b"TAG");
    footer[93..97].copy_from_slice(b"2\xff 7");
    footer[97..108].copy_from_slice(b"Old comment");
    data.extend(footer);
    disk::write(&disk_path, &data)?;

    let mut tag = Id3v2Tag::new();
    tag.set_title("Original title".into());
    tag.insert_user_text("Custom credit".into(), "Preserved".into());
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    assert_eq!(inspect_edit(&root, path)?.tags.date, None);

    let patch = TagPatch {
        set: EditableTags {
            date: Some("2025-10-31".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(edit(&root, path, patch)?.status, ItemStatus::Updated);
    let after = inspect_edit(&root, path)?;
    assert_eq!(after.tags.title.as_deref(), Some("Original title"));
    assert_eq!(after.tags.date.as_deref(), Some("2025-10-31"));
    let native = read_id3(&File::open(&disk_path)?, FileType::Mpeg)?;
    assert_eq!(native.get_user_text("Custom credit"), Some("Preserved"));
    assert!(disk::read(disk_path)?.ends_with(&data));
    Ok(())
}

#[test]
fn wav_edit_preserves_omitted_native_frames_and_sidecar_then_clears_lyrics_and_ids() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "song.wav";
    let disk_path = root.join(path);
    write_wav(&disk_path)?;
    let sidecar = root.join("song.lrc");
    disk::write(&sidecar, b"[00:00.40]Sidecar data")?;
    let mut id3 = Id3v2Tag::new();
    id3.set_title("Old".into());
    id3.set_artist("First\0Second".into());
    id3.set_track(3);
    id3.set_track_total(10);
    id3.insert_user_text("Foreign text".into(), "custom".into());
    id3.insert_user_text(
        "MusicBrainz Album Id".into(),
        "b25d133c-c925-44af-9b91-2f29816bdcc6".into(),
    );
    id3.insert(Frame::UserText(ExtendedTextFrame::new(
        TextEncoding::UTF8,
        "MUSICBRAINZ_ALBUMID",
        "alias",
    )));
    id3.insert(Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
        "http://musicbrainz.org",
        b"d184e526-6621-43c0-87db-c5fd8df18c40".to_vec(),
    )));
    id3.insert(Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
        "other-owner",
        b"foreign-id".to_vec(),
    )));
    let timed = SynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"und",
        TimestampFormat::MS,
        SyncTextContentType::Lyrics,
        None,
        vec![(1250, "Line".into()), (2800, "Two".into())],
    );
    id3.insert(Frame::Binary(BinaryFrame::new(
        sync_id(),
        timed.as_bytes(WriteOptions::default())?,
    )));
    id3.save_to_path(&disk_path, WriteOptions::default())?;

    let snapshot = inspect_edit(&root, path)?;
    assert_eq!(
        snapshot.tags.lyrics.as_deref(),
        Some("[00:01.250]Line\n[00:02.800]Two")
    );
    assert_eq!(snapshot.lyrics_bytes, Some(8));
    let patch = TagPatch {
        set: EditableTags {
            title: Some("New".into()),
            date: Some("2025-10-31".into()),
            ..Default::default()
        },
        clear: vec![EditField::Track],
        ..Default::default()
    };
    assert_eq!(edit(&root, path, patch)?.status, ItemStatus::Updated);
    let native = read_id3(&File::open(&disk_path)?, FileType::Wav)?;
    assert_eq!(
        native.get_text(&FrameId::Valid("TPE1".into())),
        Some("First\0Second")
    );
    assert_eq!(native.get_user_text("Foreign text"), Some("custom"));
    assert_eq!(native.track_total(), Some(10));
    let after = inspect_edit(&root, path)?;
    assert_ne!(after.revision, snapshot.revision);
    assert_eq!(after.tags.title.as_deref(), Some("New"));
    assert_eq!(after.tags.date.as_deref(), Some("2025-10-31"));
    assert_eq!(after.tags.track, None);
    assert_eq!(after.tags.lyrics, snapshot.tags.lyrics);
    assert_eq!(after.tags.recording_id, snapshot.tags.recording_id);
    assert_eq!(after.tags.release_id, snapshot.tags.release_id);

    let patch = TagPatch {
        clear: vec![
            EditField::Lyrics,
            EditField::Date,
            EditField::RecordingId,
            EditField::ReleaseId,
        ],
        ..Default::default()
    };
    assert_eq!(
        edit(&root, path, patch.clone())?.status,
        ItemStatus::Updated
    );
    let cleared = inspect_edit(&root, path)?;
    assert_eq!(cleared.tags.lyrics, None);
    assert_eq!(cleared.lyrics_bytes, None);
    assert_eq!(cleared.tags.date, None);
    assert_eq!(cleared.tags.recording_id, None);
    assert_eq!(cleared.tags.release_id, None);
    let native = read_id3(&File::open(&disk_path)?, FileType::Wav)?;
    assert_eq!(native.get_user_text("MUSICBRAINZ_ALBUMID"), None);
    assert!(native.get(&sync_id()).is_none());
    assert!((&native).into_iter().any(|frame| matches!(
        frame,
        Frame::UniqueFileIdentifier(ufid) if ufid.owner == "other-owner" && ufid.identifier.as_ref() == b"foreign-id"
    )));
    assert!(
        matches!(plan_edit(&root, path, &cleared.revision, &patch)?, Plan::Done(item) if item.status == ItemStatus::Unchanged)
    );
    assert_eq!(disk::read(sidecar)?, b"[00:00.40]Sidecar data");
    Ok(())
}

#[test]
fn flac_clears_aliases_and_preserves_repeated_comments_and_frames() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.flac";
    let (mut file, frames) = fixture(path);
    let vendor_start = file
        .windows(6)
        .position(|bytes| bytes == b"ffmpeg")
        .context("fixture vendor")?;
    file[vendor_start..vendor_start + 6].copy_from_slice(b"custom");
    let disk_path = root.join(path);
    disk::write(&disk_path, file)?;
    let mut tag = VorbisComments::new();
    tag.set_vendor("custom".into());
    for (key, value) in [
        ("aRTIST", "One"),
        ("ARTIST", "Two"),
        ("My extension", "One"),
        ("My extension", "Two"),
        ("DaTe", "2024-03-19"),
        ("YEAR", "2023"),
        ("RELEASEDATE", "2022-09-10"),
        ("ORIGINALDATE", "1989-01-01"),
        ("UNSYNCEDLYRICS", "Original lyrics"),
        ("LYRICS", "Another lyric"),
        ("TRACKNUMBER", "4/11"),
    ] {
        tag.push(key.into(), value.into());
    }
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let patch = TagPatch {
        set: EditableTags {
            lyrics: Some("[00:01.25]Manual\n[00:02.00]Text".into()),
            track: Some(8),
            ..Default::default()
        },
        clear: vec![EditField::Date],
        ..Default::default()
    };
    assert_eq!(
        edit(&root, path, patch.clone())?.status,
        ItemStatus::Updated
    );
    let snapshot = inspect_edit(&root, path)?;
    assert_eq!(snapshot.tags.date, None);
    assert_eq!(snapshot.tags.lyrics, patch.set.lyrics);
    assert_eq!(snapshot.tags.track, Some(8));
    let native = read_vorbis(&File::open(&disk_path)?, FileType::Flac)?;
    assert_eq!(native.vendor(), "custom");
    assert_eq!(native.get_all("ARTIST").collect::<Vec<_>>(), ["One", "Two"]);
    assert_eq!(
        native.get_all("My extension").collect::<Vec<_>>(),
        ["One", "Two"]
    );
    assert_eq!(native.get("ORIGINALDATE"), Some("1989-01-01"));
    assert_eq!(native.get("TRACKTOTAL"), Some("11"));
    assert_eq!(native.get("UNSYNCEDLYRICS"), None);
    assert!(
        disk::read(disk_path)?
            .windows(frames.len())
            .any(|w| w == frames)
    );
    Ok(())
}

#[test]
fn flac_alias_change_conflicts_with_the_reviewed_field() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.flac";
    let disk_path = root.join(path);
    disk::write(&disk_path, fixture(path).0)?;
    let mut tag = VorbisComments::new();
    tag.push("ALBUMARTIST".into(), "Displayed artist".into());
    tag.push("ALBUM_ARTIST".into(), "Original alias".into());
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let identity = file_identity(&disk_path)?;
    let patch = TagPatch {
        set: EditableTags {
            album_artist: Some("Reviewed artist".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let reviewed = inspect_edit_precondition(&root, path, &identity, None, Some(&patch))?
        .context("expected a reviewed edit")?;

    tag.insert("ALBUM_ARTIST".into(), "Outside alias edit".into());
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    assert_eq!(file_identity(&disk_path)?, identity);
    assert_eq!(
        inspect_edit(&root, path)?.tags.album_artist.as_deref(),
        Some("Displayed artist")
    );
    let edited_elsewhere = disk::read(&disk_path)?;

    let error =
        plan_inventory_edit(&root, path, &identity, &reviewed.signature, &patch).unwrap_err();
    assert!(error.is::<RevisionChanged>(), "{error:#}");
    assert_eq!(disk::read(&disk_path)?, edited_elsewhere);
    Ok(())
}

#[test]
fn flac_preview_counts_removed_alias_values_once_per_field() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.flac";
    let disk_path = root.join(path);
    disk::write(&disk_path, fixture(path).0)?;
    let identity = file_identity(&disk_path)?;
    let patch = TagPatch {
        set: EditableTags {
            album_artist: Some("Reviewed artist".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let check_review = |comments: &[(&str, &str)], replaced: Option<EditField>| -> Result<()> {
        let mut tag = VorbisComments::new();
        for &(key, value) in comments {
            tag.push(key.into(), value.into());
        }
        tag.save_to_path(&disk_path, WriteOptions::default())?;
        let review = inspect_edit_precondition(&root, path, &identity, None, Some(&patch))?
            .context("expected a reviewed edit")?;
        assert_eq!(review.replaced, replaced.as_slice(), "{comments:?}");
        Ok(())
    };
    check_review(&[], None)?;
    check_review(&[("ALBUMARTIST", "Reviewed artist")], None)?;
    check_review(&[("ALBUM_ARTIST", "Reviewed artist")], None)?;
    check_review(
        &[
            ("ALBUMARTIST", "Reviewed artist"),
            ("ALBUM_ARTIST", "Other artist"),
            ("ALBUM_ARTIST", "Another artist"),
        ],
        Some(EditField::AlbumArtist),
    )?;

    assert_eq!(edit(&root, path, patch)?.status, ItemStatus::Updated);
    let written = read_vorbis(&File::open(&disk_path)?, FileType::Flac)?;
    assert_eq!(written.get("ALBUMARTIST"), Some("Reviewed artist"));
    assert!(written.get("ALBUM_ARTIST").is_none());
    Ok(())
}

#[test]
fn id3_track_edit_preserves_a_changed_total_and_unselected_title() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "song.wav";
    let disk_path = root.join(path);
    write_wav(&disk_path)?;
    let mut tag = Id3v2Tag::new();
    tag.set_title("First title".into());
    tag.set_track(3);
    tag.set_track_total(12);
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let identity = file_identity(&disk_path)?;
    let patch = TagPatch {
        set: EditableTags {
            track: Some(7),
            ..Default::default()
        },
        ..Default::default()
    };
    let reviewed = inspect_edit_precondition(&root, path, &identity, None, Some(&patch))?
        .context("expected a reviewed edit")?;

    tag.set_title("Outside title edit".into());
    tag.set_track_total(19);
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    assert_eq!(file_identity(&disk_path)?, identity);
    let Plan::Write(intent) =
        plan_inventory_edit(&root, path, &identity, &reviewed.signature, &patch)?
    else {
        anyhow::bail!("expected a track write");
    };
    let ready = checkpoint(&root, &checkpoint(&root, &intent)?)?;
    assert_eq!(done(&root, &ready)?.status, ItemStatus::Updated);
    let written = read_id3(&File::open(&disk_path)?, FileType::Wav)?;
    assert_eq!(written.track(), Some(7));
    assert_eq!(written.track_total(), Some(19));
    assert_eq!(written.title().as_deref(), Some("Outside title edit"));
    Ok(())
}

pub(super) fn write_m4a(disk_path: &Path) -> Result<()> {
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=0.2",
            "-c:a",
            "aac",
        ])
        .arg(disk_path)
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "requires existing ffmpeg with an AAC encoder"]
fn mp4_keeps_repeated_data_and_totals_when_editing_another_field() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.m4a";
    let disk_path = root.join(path);
    write_m4a(&disk_path)?;
    let mut file = File::open(&disk_path)?;
    let mut tag = Mp4File::read_from(&mut file, ParseOptions::new())?
        .remove_ilst()
        .unwrap_or_default();
    tag.set_album("Original album".into());
    tag.set_track(5);
    tag.set_track_total(12);
    tag.insert(Atom::new(
        AtomIdent::Fourcc(*b"\xa9ART"),
        AtomData::UTF8("One".into()),
    ));
    tag.insert(Atom::new(
        AtomIdent::Fourcc(*b"\xa9ART"),
        AtomData::UTF8("Two".into()),
    ));
    let lyric_key = AtomIdent::Fourcc(*b"\xa9lyr");
    for text in ["[ti:Title]", "Words"] {
        tag.insert(Atom::new(lyric_key.clone(), AtomData::UTF8(text.into())));
    }
    let custom = AtomIdent::Freeform {
        mean: "test.custom".into(),
        name: "name".into(),
    };
    tag.insert(Atom::new(custom.clone(), AtomData::UTF8("Keep".into())));
    tag.save_to_path(&disk_path, WriteOptions::default())?;

    let automatic = inspect_current(&root, path, &TaggingOptions::default())?;
    assert_eq!(automatic.hints, Some(inspect(&root, path)?.0));
    assert_eq!(automatic.media.lyrics_bytes, Some(5));
    assert_eq!(
        inspect_edit(&root, path)?.tags.lyrics.as_deref(),
        Some("Words")
    );
    assert_eq!(
        automatic.media.cache.unwrap().albums.track_artists,
        ["One", "Two"]
    );

    let patch = TagPatch {
        set: EditableTags {
            album: Some("Edited".into()),
            recording_id: Some("d184e526-6621-43c0-87db-c5fd8df18c40".into()),
            ..Default::default()
        },
        clear: vec![EditField::Track],
        ..Default::default()
    };
    let identity = file_identity(&disk_path)?;
    let reviewed = inspect_edit_precondition(&root, path, &identity, None, Some(&patch))?
        .context("expected a reviewed edit")?;
    tag.set_track_total(19);
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    assert_eq!(file_identity(&disk_path)?, identity);
    let Plan::Write(intent) =
        plan_inventory_edit(&root, path, &identity, &reviewed.signature, &patch)?
    else {
        anyhow::bail!("expected an MP4 tag write");
    };
    let ready = checkpoint(&root, &checkpoint(&root, &intent)?)?;
    assert_eq!(done(&root, &ready)?.status, ItemStatus::Updated);
    let snapshot = inspect_edit(&root, path)?;
    assert_eq!(snapshot.tags.track, None);
    assert_eq!(snapshot.tags.album.as_deref(), Some("Edited"));
    let mut file = File::open(&disk_path)?;
    let native = Mp4File::read_from(&mut file, ParseOptions::new())?
        .remove_ilst()
        .context("missing edited MP4 tag")?;
    assert_eq!(native.track_total(), Some(19));
    assert_eq!(native.get(&lyric_key), tag.get(&lyric_key));
    let artist = native
        .get(&AtomIdent::Fourcc(*b"\xa9ART"))
        .context("missing artists")?;
    assert_eq!(
        artist.data().collect::<Vec<_>>(),
        [&AtomData::UTF8("One".into()), &AtomData::UTF8("Two".into()),]
    );
    assert_eq!(
        native.get(&custom).and_then(|atom| atom.data().next()),
        Some(&AtomData::UTF8("Keep".into()))
    );
    let input = TagValues {
        title: Some("Retitled".into()),
        lyrics: Some("Provider".into()),
        ..Default::default()
    };
    let intent = super::ready(&root, path, &input, false)?;
    assert_eq!(done(&root, &intent)?.media.unwrap().lyrics_bytes, Some(5));
    let native = manual::read_mp4(&File::open(&disk_path)?)?;
    assert_eq!(native.get(&lyric_key), tag.get(&lyric_key));
    Ok(())
}

#[test]
fn rejects_clear_if_legacy_tag_would_reintroduce_field() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.mp3";
    let disk_path = root.join(path);
    disk::write(&disk_path, fixture(path).0)?;
    let mut legacy = Tag::new(TagType::Id3v1);
    legacy.set_title("Legacy".into());
    legacy.insert_text(ItemKey::Year, "2001".into());
    legacy.save_to_path(&disk_path, WriteOptions::default())?;
    let mut primary = Id3v2Tag::new();
    primary.set_title("Current".into());
    primary.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TPE2".into()),
        TextEncoding::UTF8,
        "Primary artist",
    )));
    primary.save_to_path(&disk_path, WriteOptions::default())?;
    let before = disk::read(&disk_path)?;
    let snapshot = inspect_edit(&root, path)?;
    let patch = TagPatch {
        clear: vec![EditField::Title],
        ..Default::default()
    };
    let error = plan_edit(&root, path, &snapshot.revision, &patch).unwrap_err();
    assert!(error_message(&error).contains("secondary tag for Title"));
    assert_eq!(disk::read(disk_path)?, before);
    Ok(())
}

#[test]
fn revision_binds_path_ancestor_and_content_and_rejects_disappearance() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let original = root.join("original");
    disk::create_dir(&original)?;
    let path = "original/record.wav";
    write_wav(&root.join(path))?;
    let snapshot = inspect_edit(&root, path)?;
    assert_eq!(snapshot.revision.len(), 64);
    assert_eq!(inspect_edit(&root, path)?.revision, snapshot.revision);
    disk::hard_link(root.join(path), original.join("alias.wav"))?;
    let snapshot = inspect_edit(&root, path)?;
    let patch = TagPatch {
        set: EditableTags {
            title: Some("Manual".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(
        plan_edit(&root, "original/alias.wav", &snapshot.revision, &patch)
            .unwrap_err()
            .is::<RevisionChanged>()
    );
    disk::rename(&original, root.join("retired"))?;
    disk::create_dir(&original)?;
    disk::rename(root.join("retired/record.wav"), root.join(path))?;
    assert!(
        read_cover(&root, path, &snapshot.revision)
            .unwrap_err()
            .is::<RevisionChanged>()
    );
    let snapshot = inspect_edit(&root, path)?;
    let mut file = disk::OpenOptions::new().write(true).open(root.join(path))?;
    use std::io::Write;
    file.seek(std::io::SeekFrom::End(-1))?;
    file.write_all(&[1])?;
    assert!(
        plan_edit(&root, path, &snapshot.revision, &patch)
            .unwrap_err()
            .is::<RevisionChanged>()
    );
    disk::remove_file(root.join(path))?;
    assert!(
        read_cover(&root, path, &snapshot.revision)
            .unwrap_err()
            .is::<RevisionChanged>()
    );
    Ok(())
}

#[test]
fn cover_filters_format_and_size_and_prefers_front() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "song.wav";
    let disk_path = root.join(path);
    write_wav(&disk_path)?;
    let mut tag = Id3v2Tag::new();
    let mut oversized = vec![0; COVER_BYTES + 1];
    oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    for (data, mime, kind) in [
        (oversized, MimeType::Png, PictureType::Other),
        (b"<svg/>".to_vec(), MimeType::Jpeg, PictureType::CoverFront),
    ] {
        tag.insert_picture(
            Picture::unchecked(data)
                .mime_type(mime)
                .pic_type(kind)
                .build(),
        );
    }
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let snapshot = inspect_edit(&root, path)?;
    assert!(!snapshot.has_cover);
    assert!(read_cover(&root, path, &snapshot.revision)?.is_none());

    let jpeg = bytes(concat!(
        "ffd8ffe000104a46494600010200000100010000fffe00104c61766336332e32342e31303000ffdb0043000804040404040505050505050606060606060606060606060607070708080807070706060707080808080909090808080809090a0a0a0c0c0b0b0e0e0e111114",
        "ffc4004b00010100000000000000000000000000000008010100000000000000000000000000000000100100000000000000000000000000000000110100000000000000000000000000000000ffc00011080010001003012200021100031100ffda000c03010002110311003f009fc007ffd9",
    ));
    tag.insert_picture(
        Picture::unchecked(jpeg.clone())
            .mime_type(MimeType::Jpeg)
            .pic_type(PictureType::CoverBack)
            .build(),
    );
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let jpeg_snapshot = inspect_edit(&root, path)?;
    assert!(jpeg_snapshot.has_cover);
    assert!(jpeg_snapshot.has_front_cover && jpeg_snapshot.front_cover_unavailable);
    assert!(read_cover(&root, path, &jpeg_snapshot.revision)?.is_none());
    tag.remove_picture_type(PictureType::CoverFront);
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let fallback = inspect_edit(&root, path)?;
    assert!(!fallback.has_front_cover && fallback.has_cover);
    let cover = read_cover(&root, path, &fallback.revision)?.context("missing JPEG cover")?;
    assert_eq!(cover.mime, "image/jpeg");
    assert_eq!(cover.data, jpeg);

    let png = bytes(
        "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d4944415408d763f8cfc0f01f00050001ff89993d1d0000000049454e44ae426082",
    );
    tag.insert_picture(
        Picture::unchecked(png.clone())
            .mime_type(MimeType::Png)
            .pic_type(PictureType::CoverFront)
            .build(),
    );
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    assert!(
        read_cover(&root, path, &snapshot.revision)
            .unwrap_err()
            .is::<RevisionChanged>()
    );
    let newer = inspect_edit(&root, path)?;
    assert!(newer.has_cover);
    let cover = read_cover(&root, path, &newer.revision)?.context("missing cover")?;
    assert_eq!(cover.mime, "image/png");
    assert_eq!(cover.data, png);
    Ok(())
}

#[test]
fn edited_source_is_preserved_after_a_ready_checkpoint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "song.wav";
    let disk_path = root.join(path);
    write_wav(&disk_path)?;
    let snapshot = inspect_edit(&root, path)?;
    let patch = TagPatch {
        set: EditableTags {
            title: Some("New".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let Plan::Write(planned) = plan_edit(&root, path, &snapshot.revision, &patch)? else {
        anyhow::bail!("expected manual tag edit intent");
    };
    let ready = checkpoint(&root, &checkpoint(&root, &planned)?)?;
    let mut outside = Id3v2Tag::new();
    outside.set_title("External edit".into());
    outside.save_to_path(&disk_path, WriteOptions::default())?;
    let bytes = disk::read(&disk_path)?;
    assert_eq!(done(&root, &ready)?.reason.as_deref(), Some("tag_conflict"));
    assert_eq!(disk::read(&disk_path)?, bytes);
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    Ok(())
}
