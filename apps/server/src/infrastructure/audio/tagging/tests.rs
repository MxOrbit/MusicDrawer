use super::super::tests::write_wav;
use super::*;
use crate::domain::{inventory::CachedMedia, tagging::Artwork};
use crate::infrastructure::discovery;
use crate::infrastructure::filesystem::publication::tests::on_rename;
use rustix::fs::{FlockOperation, RenameFlags};
use std::fs as disk;
use std::os::unix::fs::PermissionsExt;

fn planned(root: &Path, path: &str, values: &TagValues, overwrite: bool) -> Result<TagIntent> {
    let (_, id, _) = inspect(root, path)?;
    let Plan::Write(intent) = plan(root, path, &id, values, overwrite)? else {
        anyhow::bail!("expected write")
    };
    Ok(intent)
}

fn checkpoint(root: &Path, intent: &TagIntent) -> Result<TagIntent> {
    let Step::Checkpoint(next) = advance(root, intent)? else {
        anyhow::bail!("expected checkpoint")
    };
    Ok(serde_json::from_slice(&serde_json::to_vec(&next)?)?)
}

fn done(root: &Path, intent: &TagIntent) -> Result<JobItem> {
    let Step::Done(item) = advance(root, intent)? else {
        anyhow::bail!("expected completion")
    };
    Ok(item)
}

fn ready(root: &Path, name: &str, values: &TagValues, overwrite: bool) -> Result<TagIntent> {
    let plan = planned(root, name, values, overwrite)?;
    checkpoint(root, &checkpoint(root, &plan)?)
}

#[test]
fn selected_tag_timeout_discards_only_the_unpublished_stage() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let name = "edit.wav";
    let path = root.join(name);
    write_wav(&path)?;
    let before = disk::read(&path)?;
    let values = TagValues {
        title: Some("Edit".into()),
        ..Default::default()
    };
    let selected = || {
        let options = TaggingOptions {
            fields: vec![TagField::Title],
            overwrite: true,
            ..Default::default()
        };
        let inspection = inspect_current(&root, name, &options)?;
        let Plan::Write(intent) = plan_selected(&root, name, &inspection, &values, &options, None)?
        else {
            anyhow::bail!("expected selected write")
        };
        checkpoint(&root, &checkpoint(&root, &intent)?)
    };
    let intent = selected()?;
    let parent = File::open(&root)?;
    fs::flock(&parent, FlockOperation::NonBlockingLockExclusive)?;
    assert_eq!(
        advance(&root, &intent)
            .unwrap_err()
            .downcast_ref::<TagBusy>(),
        Some(&TagBusy::Locked)
    );
    fs::flock(&parent, FlockOperation::Unlock)?;
    let writer = File::open(&path)?;
    fs::flock(&writer, FlockOperation::NonBlockingLockExclusive)?;
    assert_eq!(
        advance(&root, &intent)
            .unwrap_err()
            .downcast_ref::<TagBusy>(),
        Some(&TagBusy::Locked)
    );
    intent
        .timeout_cleanup(&root)?
        .unwrap()
        .discard_unpublished(&root)?;
    assert_eq!(disk::read(&path)?, before);
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    fs::flock(&writer, FlockOperation::Unlock)?;
    let intent = selected()?;
    let stage = format!(".musicdrawer-{}.tmp", intent.token);
    fs::renameat_with(
        &parent,
        stage.as_str(),
        &parent,
        name,
        RenameFlags::EXCHANGE,
    )?;
    assert!(intent.timeout_cleanup(&root).is_err());
    assert_eq!(disk::read(root.join(stage))?, before);
    assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    Ok(())
}

#[test]
fn wav_fill_sidecar_and_restart_after_exchange() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("record.wav");
    write_wav(&path)?;
    let mut id3 = Id3v2Tag::default();
    id3.set_title("My title".into());
    id3.insert_user_text("Custom credit".into(), "Saved".into());
    id3.save_to_path(&path, WriteOptions::default())?;
    disk::set_permissions(&path, disk::Permissions::from_mode(0o640))?;
    disk::write(root.join("record.LrC"), "local lyrics")?;
    let values = TagValues {
        title: Some("Online".into()),
        artist: Some("Artist".into()),
        track: Some(3),
        lyrics: Some("provider lyrics".into()),
        ..Default::default()
    };
    let intent = ready(&root, "record.wav", &values, false)?;
    let (parent, name) = open_parent(&root, "record.wav")?;
    let temp_name = format!(".musicdrawer-{}.tmp", intent.token);
    fs::renameat_with(
        &parent,
        temp_name.as_str(),
        &parent,
        name,
        RenameFlags::EXCHANGE,
    )?;
    let item = done(&root, &intent)?;
    assert_eq!(item.status, ItemStatus::Updated);
    let media = item.media.unwrap();
    assert_eq!(media.title.as_deref(), Some("My title"));
    assert_eq!(media.artist.as_deref(), Some("Artist"));
    assert_eq!(media.lyrics_bytes, Some(12));
    assert_eq!(media.track, Some(3));
    assert_eq!(disk::metadata(&path)?.mode() & 0o777, 0o640);
    assert!(!root.join(temp_name).exists());
    assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
    let tagged = parse(&File::open(&path)?, "record.wav")?;
    assert_eq!(
        Id3v2Tag::from(tagged.primary_tag().unwrap().clone()).get_user_text("Custom credit"),
        Some("Saved")
    );
    let overwrite = ready(
        &root,
        "record.wav",
        &TagValues {
            title: Some("Online".into()),
            ..Default::default()
        },
        true,
    )?;
    let item = done(&root, &overwrite)?;
    assert_eq!(item.media.unwrap().artist.as_deref(), Some("Artist"));
    Ok(())
}

fn bytes(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

// FFmpeg-generated mono 8 kHz silence. Keep actual encoded frames in the
// tests so cargo test needs neither a decoder executable nor a network fetch.
pub(super) fn fixture(name: &str) -> (Vec<u8>, Vec<u8>) {
    if name == "audio.flac" {
        let mut file = bytes(
            "664c6143000000220280028000000000051501f400f000000000000000000000000000000000000000008400000e0600000066666d70656700000000",
        );
        let frames = bytes("fff8740800027fc5000000cbf2");
        file.extend(&frames);
        return (file, frames);
    }
    let mut frames = Vec::new();
    for reservoir in [0, 59, 118, 177] {
        let mut frame = [0x55; 72];
        frame[..13]
            .copy_from_slice(&[0xff, 0xe3, 0x18, 0xc4, reservoir, 0, 0, 3, 0x48, 0, 0, 0, 0]);
        if reservoir == 0 {
            frame[13..20].copy_from_slice(b"LAME4.0");
        }
        frames.extend(frame);
    }
    (frames.clone(), frames)
}

#[test]
fn an_invalid_id3v1_year_does_not_hide_an_invalid_id3v2_frame() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let (frames, _) = fixture("audio.mp3");
    let mut footer = [0; 128];
    footer[..3].copy_from_slice(b"TAG");
    // ID3v2.4 title frame with an invalid encoding byte.
    let mut data = b"ID3\x04\0\0\0\0\0\x0cTIT2\0\0\0\x02\0\0\xffx".to_vec();
    data.extend(frames);
    data.extend(footer);
    disk::write(file.path(), data)?;
    let result = parse(file.as_file(), "audio.mp3");
    let Err(error) = result else {
        panic!("the malformed ID3v2 frame must still fail strict parsing");
    };
    assert!(error.to_string().contains("invalid encoding"), "{error:#}");
    Ok(())
}

#[test]
fn encoded_frames_survive_tagging_and_all_fields_roundtrip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let png = bytes(
        "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d4944415408d763f8cfc0f01f00050001ff89993d1d0000000049454e44ae426082",
    );
    let values = TagValues {
        title: Some("曲".into()),
        artist: Some("Artist".into()),
        album: Some("Album".into()),
        album_artist: Some("Various".into()),
        date: Some("2025-10-31".into()),
        disc: Some(2),
        track: Some(4),
        recording_id: Some("b25d133c-c925-44af-9b91-2f29816bdcc6".into()),
        release_id: Some("d184e526-6621-43c0-87db-c5fd8df18c40".into()),
        artwork: Some(Artwork {
            mime: "image/png".into(),
            data: png,
        }),
        lyrics: Some("[00:01.25]First\n[00:04.00]Second".into()),
    };
    for name in ["audio.mp3", "audio.flac"] {
        let (file, frames) = fixture(name);
        let path = root.join(name);
        disk::write(&path, file)?;
        let intent =
            ready(&root, name, &values, false).with_context(|| format!("staging {name}"))?;
        assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
        assert!(
            disk::read(&path)?
                .windows(frames.len())
                .any(|w| w == frames)
        );
        let (hints, id, media) = inspect(&root, name)?;
        assert_eq!(hints.recording_id, values.recording_id);
        assert_eq!(hints.release_id, values.release_id);
        assert!(media.has_cover && media.lyrics_bytes.is_some_and(|n| n > 0));
        let options = TaggingOptions::default();
        let automatic = inspect_current(&root, name, &options)?;
        assert!(automatic.pending(&options).is_empty());
        assert_eq!(automatic.hints, Some(hints));
        let Plan::Done(item) = plan(&root, name, &id, &values, true)? else {
            panic!("non-idempotent {name}")
        };
        assert_eq!(item.status, ItemStatus::Unchanged);
    }
    Ok(())
}

#[test]
fn sync_only_media_counts_utf8_without_counting_a_plain_copy_twice() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("timed.wav");
    write_wav(&path)?;
    let mut id3 = Id3v2Tag::default();
    let timed = SynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"und",
        TimestampFormat::MS,
        SyncTextContentType::Lyrics,
        None,
        vec![(10, "歌词".into()), (500, "line".into())],
    );
    id3.insert(Frame::Binary(BinaryFrame::new(
        sync_id(),
        timed.as_bytes(WriteOptions::default())?,
    )));
    id3.save_to_path(&path, WriteOptions::default())?;
    assert_eq!(inspect(&root, "timed.wav")?.2.lyrics_bytes, Some(11));
    let id = FileIdentity::from_file(&File::open(&path)?)?;
    let cached = cached_media(&root, "timed.wav", &id)?;
    assert_eq!(
        cached.media.cache.as_ref().unwrap().present,
        [TagField::Lyrics]
    );
    let intent = ready(
        &root,
        "timed.wav",
        &TagValues {
            lyrics: Some("[00:01.00]歌词\n[00:02.00]line".into()),
            ..Default::default()
        },
        true,
    )?;
    assert_eq!(done(&root, &intent)?.media.unwrap().lyrics_bytes, Some(11));
    Ok(())
}

#[test]
fn interrupted_reservation_restarts_and_preserves_unregistered_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    write_wav(&root.join("song.wav"))?;
    let initial = planned(
        &root,
        "song.wav",
        &TagValues {
            artist: Some("new".into()),
            ..Default::default()
        },
        false,
    )?;
    let orphan = root.join(format!(".musicdrawer-{}.tmp", initial.token));
    let _uncommitted = checkpoint(&root, &initial)?;
    disk::write(&orphan, b"foreign data")?;
    let next = checkpoint(&root, &initial)?;
    assert_ne!(next.token, initial.token);
    let reserved = checkpoint(&root, &next)?;
    // A crash halfway through copying leaves a registered but partial inode.
    disk::write(
        root.join(format!(".musicdrawer-{}.tmp", next.token)),
        b"partial",
    )?;
    assert_eq!(
        done(&root, &checkpoint(&root, &reserved)?)?.status,
        ItemStatus::Updated
    );
    assert_eq!(disk::read(orphan)?, b"foreign data");
    Ok(())
}

#[test]
fn conflicting_source_staging_entry_and_hardlinks_are_preserved() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    let values = TagValues {
        album: Some("Album".into()),
        ..Default::default()
    };
    let intent = ready(&root, "song.wav", &values, false)?;
    disk::rename(&path, root.join("original"))?;
    disk::write(&path, b"unrelated")?;
    assert_eq!(
        done(&root, &intent)?.reason.as_deref(),
        Some("tag_conflict")
    );
    assert_eq!(disk::read(&path)?, b"unrelated");
    disk::rename(root.join("original"), &path)?;
    let reserved = checkpoint(&root, &planned(&root, "song.wav", &values, false)?)?;
    let temp = root.join(format!(".musicdrawer-{}.tmp", reserved.token));
    disk::rename(&temp, root.join("reserved"))?;
    disk::write(&temp, b"another file")?;
    let failed = done(&root, &reserved)?;
    assert_eq!(failed.reason.as_deref(), Some("tag_conflict"));
    let details = failed.details.context("missing safe conflict details")?;
    assert_eq!(details.file_errors.len(), 1);
    assert_eq!(details.file_errors[0].stage, FileErrorStage::Verify);
    assert!(
        details.file_errors[0]
            .message
            .contains("Reserved tag staging entry was replaced")
    );
    assert_eq!(disk::read(&temp)?, b"another file");
    disk::hard_link(&path, root.join("link"))?;
    let (_, id, _) = inspect(&root, "song.wav")?;
    let Plan::Done(item) = plan(&root, "song.wav", &id, &values, false)? else {
        panic!("hard linked")
    };
    assert_eq!(item.reason.as_deref(), Some("tag_hard_link"));
    Ok(())
}

#[test]
fn published_checkpoint_with_foreign_staging_entry_stays_pending() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    let values = TagValues {
        artist: Some("Artist".into()),
        ..Default::default()
    };
    let intent = ready(&root, "song.wav", &values, false)?;
    assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
    let published = disk::read(&path)?;
    let temp = root.join(format!(".musicdrawer-{}.tmp", intent.token));
    disk::write(&temp, b"foreign data")?;
    for replay in [advance, reconcile] {
        let error = replay(&root, &intent).expect_err("must not acknowledge an uncertain exchange");
        assert!(error_message(&error).contains("staging entry is not the displaced source"));
    }
    assert_eq!(disk::read(&path)?, published);
    assert_eq!(disk::read(&temp)?, b"foreign data");
    disk::remove_file(&temp)?;
    assert!(
        matches!(reconcile(&root, &intent)?, Step::Done(item) if item.status == ItemStatus::Updated)
    );
    Ok(())
}

#[test]
fn unsupported_exchange_and_stage_errors_return_original_and_release_intent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    let original = disk::read(&path)?;
    let values = TagValues {
        artist: Some("artist".into()),
        ..Default::default()
    };
    let intent = ready(&root, "song.wav", &values, false)?;
    on_rename(|| Err(Errno::OPNOTSUPP));
    let Step::Done(item) = advance(&root, &intent)? else {
        panic!("terminal item")
    };
    assert_eq!(item.reason.as_deref(), Some("tag_fs_unsupported"));
    assert_eq!(item.actual_path, "song.wav");
    let media = item.media.context("missing original metadata")?;
    assert_eq!(media.cache.as_ref().unwrap().present, []);
    assert_eq!(
        Media {
            cache: None,
            ..media
        },
        Media::default()
    );
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    let fail = TagValues {
        date: Some("bad date!".into()),
        ..Default::default()
    };
    let reserved = checkpoint(&root, &planned(&root, "song.wav", &fail, false)?)?;
    let item = done(&root, &reserved)?;
    assert_eq!(item.reason.as_deref(), Some("tag_failed"));
    assert_eq!(disk::read(&path)?, original);
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    Ok(())
}

fn inspect_current(root: &Path, path: &str, options: &TaggingOptions) -> Result<Inspection> {
    let identity = crate::infrastructure::filesystem::identity(root, path)?;
    Ok(inspect_selected(root, path, &identity, options, None)?.0)
}

fn cached_media(root: &Path, path: &str, identity: &FileIdentity) -> Result<CachedMedia> {
    let (media, observed) = discovery::read_cached(root, path, identity, None)?;
    Ok(CachedMedia {
        identity: observed.identity,
        version: observed.version,
        media,
    })
}

#[test]
fn selected_lyrics_require_body_in_the_audio_or_adjacent_lrc() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    write_wav(&root.join("song.wav"))?;
    let options = TaggingOptions {
        fields: vec![TagField::Lyrics, TagField::Artwork],
        ..Default::default()
    };
    for lyrics in ["", "[ar:Artist]\n[00:00.00]\n[00:01.23][00:05.67]  "] {
        disk::write(root.join("song.lRc"), lyrics)?;
        let song = inspect_current(&root, "song.wav", &options)?;
        assert_eq!(song.pending(&options), options.fields);
    }
    disk::write(root.join("song.lRc"), "[00:02.34] Local words\n")?;
    let song = inspect_current(&root, "song.wav", &options)?;
    assert_eq!(song.pending(&options), [TagField::Artwork]);
    let options = TaggingOptions {
        overwrite: true,
        ..options
    };
    let song = inspect_current(&root, "song.wav", &options)?;
    assert_eq!(song.pending(&options), options.fields);
    Ok(())
}

#[test]
fn complete_cached_selection_still_checks_lyrics_and_overwrite() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    let mut tag = Id3v2Tag::default();
    tag.set_title("Local title".into());
    tag.save_to_path(&path, WriteOptions::default())?;
    let lrc = root.join("song.lrc");
    disk::write(&lrc, "[00:02.34] Local words\n")?;
    let id = FileIdentity::from_file(&File::open(&path)?)?;
    let cached = cached_media(&root, "song.wav", &id)?;
    assert_eq!(
        cached.media.cache.as_ref().unwrap().present,
        [TagField::Title]
    );

    let mut options = TaggingOptions {
        fields: vec![TagField::Title, TagField::Lyrics],
        ..Default::default()
    };
    let read = |options: &_| inspect_selected(&root, "song.wav", &id, options, Some(&cached));
    let (complete, _) = read(&options)?;
    assert!(complete.hints.is_none());
    assert!(complete.pending(&options).is_empty());

    options.overwrite = true;
    let (overwrite, _) = read(&options)?;
    assert_eq!(
        overwrite.hints.unwrap().title.as_deref(),
        Some("Local title")
    );
    options.overwrite = false;

    disk::write(&lrc, "[ar:Artist]\n[00:02.34]  \n")?;
    let (incomplete, _) = read(&options)?;
    assert_eq!(incomplete.pending(&options), [TagField::Lyrics]);
    assert_eq!(
        incomplete.hints.unwrap().title.as_deref(),
        Some("Local title")
    );
    let blank = cached_media(&root, "song.wav", &id)?;
    assert_eq!(blank.media.lyrics_bytes, None);
    let (incomplete, _) = inspect_selected(&root, "song.wav", &id, &options, Some(&blank))?;
    assert_eq!(incomplete.pending(&options), [TagField::Lyrics]);
    assert!(incomplete.hints.is_some());
    // A later request for the same missing fields can reuse the full inspection,
    // including properties that the lightweight library scan did not read.
    let mut inspected = CachedMedia {
        media: incomplete.media,
        ..blank
    };
    let hints = inspected
        .media
        .cache
        .as_mut()
        .unwrap()
        .hints
        .as_mut()
        .unwrap();
    hints.duration_ms = Some(12_345);
    let (reused, _) = inspect_selected(&root, "song.wav", &id, &options, Some(&inspected))?;
    assert_eq!(reused.pending(&options), [TagField::Lyrics]);
    assert_eq!(reused.hints.unwrap().duration_ms, Some(12_345));
    Ok(())
}

#[test]
fn cached_selection_rechecks_locks_identity_and_ctime() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    let mut tag = Id3v2Tag::default();
    tag.set_title("Original".into());
    tag.save_to_path(&path, WriteOptions::default())?;
    let file = File::open(&path)?;
    let id = FileIdentity::from_file(&file)?;
    let cached = cached_media(&root, "song.wav", &id)?;
    let options = TaggingOptions {
        fields: vec![TagField::Title],
        ..Default::default()
    };
    let read = || inspect_selected(&root, "song.wav", &id, &options, Some(&cached));

    fs::flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    assert!(
        matches!(read(), Err(error) if error.downcast_ref::<TagBusy>() == Some(&TagBusy::Locked))
    );
    fs::flock(&file, FlockOperation::Unlock)?;

    let old_modified = file.metadata()?.modified()?;
    let old_time = change_time(&file)?;
    tag.set_title("External".into());
    tag.save_to_path(&path, WriteOptions::default())?;
    file.set_modified(old_modified)?;
    assert_eq!(FileIdentity::from_file(&file)?, id);
    assert_ne!(change_time(&file)?, old_time);
    let (fresh, observed) = read()?;
    assert_eq!(observed.version, cached.version);
    assert_eq!(fresh.hints.unwrap().title.as_deref(), Some("External"));

    disk::rename(&path, root.join("moved.wav"))?;
    write_wav(&path)?;
    assert!(
        matches!(read(), Err(error) if error.downcast_ref::<TagBusy>() == Some(&TagBusy::Changed))
    );
    Ok(())
}

#[test]
fn unreadable_audio_with_cached_tags_reports_permission_error() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    let mut tag = Id3v2Tag::default();
    tag.set_title("Local title".into());
    tag.save_to_path(&path, WriteOptions::default())?;
    let id = FileIdentity::from_file(&File::open(&path)?)?;
    let cached = cached_media(&root, "song.wav", &id)?;
    let options = TaggingOptions {
        fields: vec![TagField::Title],
        ..Default::default()
    };
    disk::set_permissions(&path, disk::Permissions::from_mode(0o000))?;
    let result = inspect_selected(&root, "song.wav", &id, &options, Some(&cached));
    assert!(matches!(result, Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::ACCESS)));
    Ok(())
}

#[test]
fn locked_write_replays_and_changed_source_discards_only_the_unpublished_stage() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    let options = TaggingOptions {
        fields: vec![TagField::Artist, TagField::Lyrics],
        ..Default::default()
    };
    let values = TagValues {
        artist: Some("From provider".into()),
        ..Default::default()
    };
    let song = inspect_current(&root, "song.wav", &options)?;
    let Plan::Write(intent) = plan_selected(&root, "song.wav", &song, &values, &options, None)?
    else {
        panic!("expected write intent");
    };
    let reserved = checkpoint(&root, &intent)?;
    let ready = checkpoint(&root, &reserved)?;
    let lock = File::open(&path)?;
    fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let error = advance(&root, &ready).unwrap_err();
    assert_eq!(error.downcast_ref::<TagBusy>(), Some(&TagBusy::Locked));
    fs::flock(&lock, FlockOperation::Unlock)?;
    disk::write(root.join("song.lrc"), "[00:02] Newly provided lyrics")?;
    let retry = checkpoint(&root, &ready)?;
    let retry = serde_json::from_str(&serde_json::to_string(&retry)?)?;
    for _ in 0..2 {
        let error = advance(&root, &retry).unwrap_err();
        assert_eq!(error.downcast_ref::<TagBusy>(), Some(&TagBusy::Changed));
    }
    assert_eq!(disk::read_dir(&root)?.count(), 2);
    assert!(inspect(&root, "song.wav")?.0.artist.is_none());
    let song = inspect_current(&root, "song.wav", &options)?;
    let Plan::Write(fresh) = plan_selected(&root, "song.wav", &song, &values, &options, None)?
    else {
        panic!("expected write intent");
    };
    let ready = checkpoint(&root, &checkpoint(&root, &fresh)?)?;
    let item = done(&root, &ready)?;
    assert_eq!(item.updated_fields, [TagField::Artist]);
    assert!(item.missing.is_empty());
    assert_eq!(
        disk::read_to_string(root.join("song.lrc"))?,
        "[00:02] Newly provided lyrics"
    );
    Ok(())
}

#[test]
fn readonly_and_extended_attributes_survive_replacement_policy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = root.join("song.wav");
    write_wav(&path)?;
    disk::set_permissions(&path, disk::Permissions::from_mode(0o444))?;
    let values = TagValues {
        title: Some("New".into()),
        ..Default::default()
    };
    let (_, id, _) = inspect(&root, "song.wav")?;
    let Plan::Done(item) = plan(&root, "song.wav", &id, &values, false)? else {
        panic!("read-only")
    };
    assert_eq!(item.reason.as_deref(), Some("tag_read_only"));
    assert!(item.details.is_none());
    disk::set_permissions(&path, disk::Permissions::from_mode(0o640))?;
    let custom = b"private annotation";
    let attr = "user.musicdrawer-test";
    let supported = match fs::fsetxattr(File::open(&path)?, attr, custom, fs::XattrFlags::empty()) {
        Ok(()) => true,
        Err(Errno::NOTSUP) => false,
        Err(e) => return Err(e.into()),
    };
    let intent = ready(&root, "song.wav", &values, false)?;
    assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
    if supported {
        let mut actual = [0; 18];
        assert_eq!(
            fs::fgetxattr(File::open(&path)?, attr, &mut actual[..])?,
            custom.len()
        );
        assert_eq!(&actual, custom);
    }
    Ok(())
}

#[test]
fn completed_stage_retries_if_ready_checkpoint_was_lost() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    write_wav(&root.join("song.wav"))?;
    let reserved = checkpoint(
        &root,
        &planned(
            &root,
            "song.wav",
            &TagValues {
                artist: Some("Artist".into()),
                ..Default::default()
            },
            false,
        )?,
    )?;
    let _not_committed = checkpoint(&root, &reserved)?;
    let mut next = checkpoint(&root, &reserved)?;
    loop {
        match advance(&root, &next)? {
            Step::Done(item) => {
                assert_eq!(item.status, ItemStatus::Updated);
                break;
            }
            Step::Checkpoint(intent) => next = intent,
        }
    }
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    Ok(())
}

mod lyrics;
mod mp4;
mod refinement;

#[test]
fn tag_replay_preserves_a_new_hard_link_on_either_exchanged_file() -> Result<()> {
    for protect_output in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let name = "song.wav";
        let path = root.join(name);
        write_wav(&path)?;
        let original = disk::read(&path)?;
        let intent = ready(
            &root,
            name,
            &TagValues {
                title: Some("Edit".into()),
                ..Default::default()
            },
            true,
        )?;
        let slot = intent.recovery_stage()?;
        let stage = root.join(&slot);
        let edited = disk::read(&stage)?;
        let parent = File::open(&root)?;
        fs::renameat_with(&parent, slot.as_str(), &parent, name, RenameFlags::EXCHANGE)?;
        disk::hard_link(
            if protect_output { &path } else { &stage },
            root.join("alias"),
        )?;
        assert!(reconcile(&root, &intent).is_err());
        assert!(advance(&root, &intent).is_err());
        assert_eq!(disk::read(&path)?, edited);
        assert_eq!(disk::read(&stage)?, original);
    }
    Ok(())
}
