use std::{
    fs::{self, File},
    os::unix::fs::symlink,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use lofty::{
    TextEncoding,
    config::WriteOptions,
    id3::v2::{BinaryFrame, Frame, FrameId, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame},
    tag::TagExt,
};
use rustix::fs::{FlockOperation, flock};

use crate::{
    domain::{jobs::ItemStatus, tagging::TagValues},
    infrastructure::audio::{
        tagging::{self, Plan, Step},
        tests::write_wav,
    },
};

use super::*;

fn identity(path: &Path) -> Result<FileIdentity> {
    FileIdentity::from_file(&File::open(path)?)
}

fn version(root: &Path, path: &str, id: &str) -> Result<FileVersion> {
    let seen = discovery::observe_file(root, path, &identity(&root.join(path))?)?;
    Ok(FileVersion {
        id: id.to_owned(),
        revision: 1,
        identity: seen.identity,
        version: seen.version,
    })
}

fn tag(root: &Path, path: &str, values: TagValues) -> Result<FileIdentity> {
    let current = identity(&root.join(path))?;
    let Plan::Write(mut intent) = tagging::plan(root, path, &current, &values, true)? else {
        anyhow::bail!("expected provider tag write");
    };
    loop {
        match tagging::advance(root, &intent)? {
            Step::Checkpoint(next) => intent = next,
            Step::Done(item) => {
                assert_eq!(item.status, ItemStatus::Updated, "{item:?}");
                return intent
                    .output_identity()
                    .cloned()
                    .context("missing publication identity");
            }
        }
    }
}

fn png() -> Result<Artwork> {
    Ok(Artwork {
        mime: "image/png".into(),
        data: STANDARD.decode(concat!(
            "iVBORw0KGgoAAAANSUhEUgAAABIAAAAaCAIAAAA1/5ttAAAACXBIWXMAAAABAAAAAQBPJcTW",
            "AAAAHElEQVR4nGP8w0AOYCFL16i2UW2j2ka1jWojAAChfgFiXdbFvAAAAABJRU5ErkJggg=="
        ))?,
    })
}

fn jpeg() -> Result<Artwork> {
    Ok(Artwork {
        mime: "image/jpeg".into(),
        data: STANDARD.decode(concat!(
            "/9j/4AAQSkZJRgABAgAAAQABAAD//gAQTGF2YzYzLjI0LjEwMAD/2wBDAAgEBAQEBAUFBQUF",
            "BQYGBgYGBgYGBgYGBgYHBwcICAgHBwcGBgcHCAgICAkJCQgICAgJCQoKCgwMCwsODg4RERT/",
            "xABNAAEBAAAAAAAAAAAAAAAAAAAABgEBAQEAAAAAAAAAAAAAAAAAAAYHEAEAAAAAAAAAAAAA",
            "AAAAAAAAEQEAAAAAAAAAAAAAAAAAAAAA/8AAEQgAFgAUAwEiAAIRAAMRAP/aAAwDAQACEQMR",
            "AD8AiwEm38AAAAAB/9k=",
        ))?,
    })
}

#[test]
fn published_cover_and_plain_lyrics_follow_the_id_through_title_edit_and_move() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "track.wav";
    let bytes = png()?;
    let lyrics = "Première ligne\n第二行";
    write_wav(&root.join(path))?;
    let before = identity(&root.join(path))?;
    let expected_lyrics = ExpectedAsset::Lyrics(lyrics);
    assert!(capture_embedded(&root, path, "track-1", &before, expected_lyrics)?.is_none());
    let published = tag(
        &root,
        path,
        TagValues {
            lyrics: Some(lyrics.into()),
            artwork: Some(bytes.clone()),
            ..Default::default()
        },
    )?;
    assert!(capture_embedded(&root, path, "track-1", &before, expected_lyrics)?.is_none());
    assert!(
        capture_embedded(
            &root,
            path,
            "track-1",
            &published,
            ExpectedAsset::Lyrics("another lyric")
        )?
        .is_none()
    );
    let mut foreign_cover = bytes.clone();
    foreign_cover.data.push(0);
    assert!(
        capture_embedded(
            &root,
            path,
            "track-1",
            &published,
            ExpectedAsset::Artwork(&foreign_cover)
        )?
        .is_none()
    );
    let cover = capture_embedded(
        &root,
        path,
        "track-1",
        &published,
        ExpectedAsset::Artwork(&bytes),
    )?
    .context("published cover")?;
    let words = capture_embedded(&root, path, "track-1", &published, expected_lyrics)?
        .context("published plain lyrics")?;
    assert_eq!(words.kind, EmbeddedKind::PlainLyrics);
    let encoded = serde_json::to_string(&words)?;
    assert!(!encoded.contains("Première ligne"));
    let words: EmbeddedReference = serde_json::from_str(&encoded)?;
    assert_eq!(words.file_id, "track-1");

    fs::create_dir(root.join("album"))?;
    let moved = "album/moved.wav";
    fs::rename(root.join(path), root.join(moved))?;
    assert!(read_embedded(&root, path, &version(&root, moved, "track-1")?, &cover)?.is_none());
    let moved_version = version(&root, moved, "track-1")?;
    assert_eq!(
        read_embedded(&root, moved, &moved_version, &cover)?,
        Some(Asset::Artwork(bytes.clone()))
    );
    tag(
        &root,
        moved,
        TagValues {
            title: Some("New title".into()),
            ..Default::default()
        },
    )?;
    assert!(read_embedded(&root, moved, &moved_version, &cover)?.is_none());
    let edited = version(&root, moved, "track-1")?;
    assert_eq!(
        read_embedded(&root, moved, &edited, &words)?,
        Some(Asset::Lyrics(lyrics.into()))
    );
    assert_eq!(
        read_embedded(&root, moved, &edited, &cover)?,
        Some(Asset::Artwork(bytes.clone()))
    );
    assert!(read_embedded(&root, moved, &version(&root, moved, "track-2")?, &cover)?.is_none());

    tag(
        &root,
        moved,
        TagValues {
            lyrics: Some("Edited text".into()),
            ..Default::default()
        },
    )?;
    let edited = version(&root, moved, "track-1")?;
    assert!(read_embedded(&root, moved, &edited, &words)?.is_none());
    assert_eq!(
        read_embedded(&root, moved, &edited, &cover)?,
        Some(Asset::Artwork(bytes))
    );
    fs::copy(root.join(moved), root.join("replacement.wav"))?;
    fs::rename(root.join("replacement.wav"), root.join(moved))?;
    assert!(read_embedded(&root, moved, &edited, &cover)?.is_none());
    Ok(())
}

#[test]
fn provider_lrc_round_trips_through_id3_sylt_with_millisecond_precision() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "timed.wav";
    let disk = root.join(path);
    write_wav(&disk)?;
    let lyrics = "[00:09][00:01.25] 跨语言\r\n[01:02.003] Last line\r\n";
    let published = tag(
        &root,
        path,
        TagValues {
            lyrics: Some(lyrics.into()),
            ..Default::default()
        },
    )?;
    let reference = capture_embedded(
        &root,
        path,
        "timed-1",
        &published,
        ExpectedAsset::Lyrics(lyrics),
    )?
    .context("published synchronized lyrics")?;
    let actual = "[00:01.250]跨语言\n[00:09.000]跨语言\n[01:02.003]Last line";
    assert_eq!(reference.kind, EmbeddedKind::SynchronizedLyrics);
    assert_eq!(
        read_embedded(&root, path, &version(&root, path, "timed-1")?, &reference)?,
        Some(Asset::Lyrics(actual.into()))
    );
    let mut id3 = Id3v2Tag::default();
    let frame = SynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"und",
        TimestampFormat::MPEG,
        SyncTextContentType::Lyrics,
        None,
        timed_lyrics(actual).context("canonical LRC")?,
    );
    id3.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("SYLT".into()),
        frame.as_bytes(WriteOptions::default())?,
    )));
    id3.save_to_path(&disk, WriteOptions::default())?;
    assert!(read_embedded(&root, path, &version(&root, path, "timed-1")?, &reference)?.is_none());
    Ok(())
}

#[test]
fn embedded_lyrics_match_the_verified_track_among_empty_and_foreign_peers() -> Result<()> {
    use lofty::id3::v2::UnsynchronizedTextFrame;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "mixed.wav";
    let disk = root.join(path);
    write_wav(&disk)?;
    let mut native = Id3v2Tag::default();
    for (language, text) in [
        (*b"jpn", "[ti:Title][00:00.00]"),
        (*b"zho", "原文"),
        (*b"eng", "Words"),
    ] {
        native.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            language,
            "",
            text,
        )));
        let timed = SynchronizedTextFrame::new(
            TextEncoding::UTF8,
            language,
            TimestampFormat::MS,
            SyncTextContentType::Lyrics,
            None,
            vec![(120, text.into())],
        );
        native.insert(Frame::Binary(BinaryFrame::new(
            FrameId::Valid("SYLT".into()),
            timed.as_bytes(WriteOptions::default())?,
        )));
    }
    native.save_to_path(&disk, WriteOptions::default())?;
    let output = identity(&disk)?;
    assert!(
        capture_embedded(
            &root,
            path,
            "id",
            &output,
            ExpectedAsset::Lyrics("[ti:Title][00:00.00]")
        )?
        .is_none()
    );
    let mut references = Vec::new();
    for text in ["Words", "[00:00.120]Words"] {
        let reference = capture_embedded(&root, path, "id", &output, ExpectedAsset::Lyrics(text))?
            .context("verified lyrics among peers")?;
        assert_eq!(
            read_embedded(&root, path, &version(&root, path, "id")?, &reference)?,
            Some(Asset::Lyrics(text.into()))
        );
        references.push(reference);
    }
    native.retain(|frame| match frame {
        Frame::UnsynchronizedText(value) => value.language != *b"eng",
        Frame::Binary(value) => value.data.get(1..4) != Some(b"eng"),
        _ => true,
    });
    native.save_to_path(&disk, WriteOptions::default())?;
    for reference in references {
        assert!(read_embedded(&root, path, &version(&root, path, "id")?, &reference)?.is_none());
    }
    Ok(())
}

#[test]
fn only_decodable_provider_png_and_jpeg_can_be_captured() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "record.wav";
    let other = "different.wav";
    write_wav(&root.join(path))?;
    write_wav(&root.join(other))?;
    for artwork in [png()?, jpeg()?] {
        let output = tag(
            &root,
            path,
            TagValues {
                artwork: Some(artwork.clone()),
                ..Default::default()
            },
        )?;
        let reference = capture_embedded(
            &root,
            path,
            "track",
            &output,
            ExpectedAsset::Artwork(&artwork),
        )?
        .context("decoded published artwork")?;
        let broken = Artwork {
            data: artwork.data[..artwork.data.len() - 2].to_vec(),
            mime: artwork.mime.clone(),
        };
        let output = tag(
            &root,
            other,
            TagValues {
                artwork: Some(broken.clone()),
                ..Default::default()
            },
        )?;
        assert!(
            capture_embedded(
                &root,
                other,
                "different-track",
                &output,
                ExpectedAsset::Artwork(&broken)
            )?
            .is_none()
        );
        assert_eq!(
            read_embedded(&root, path, &version(&root, path, "track")?, &reference)?,
            Some(Asset::Artwork(artwork))
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires existing ffmpeg with FLAC and AAC encoders"]
fn vorbis_and_mp4_keep_lrc_text_and_cover_bytes_without_id3_conversion() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let wav = root.join("fixture.wav");
    write_wav(&wav)?;
    let cover = png()?;
    let lyrics = "[00:03.27]A line\n[00:01.022]Another line";
    for (path, encoder) in [("track.flac", "flac"), ("track.m4a", "aac")] {
        let converted = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&wav)
            .args(["-c:a", encoder])
            .arg(root.join(path))
            .output()?;
        assert!(
            converted.status.success(),
            "{}",
            String::from_utf8_lossy(&converted.stderr)
        );
        let published = tag(
            &root,
            path,
            TagValues {
                artwork: Some(cover.clone()),
                lyrics: Some(lyrics.into()),
                ..Default::default()
            },
        )?;
        let current = version(&root, path, path)?;
        let expected = ExpectedAsset::Lyrics(lyrics);
        let reference = capture_embedded(&root, path, path, &published, expected)?
            .context("plain LRC publication")?;
        assert_eq!(reference.kind, EmbeddedKind::PlainLyrics);
        assert_eq!(
            read_embedded(&root, path, &current, &reference)?,
            Some(Asset::Lyrics(lyrics.into()))
        );
        let expected = ExpectedAsset::Artwork(&cover);
        let reference = capture_embedded(&root, path, path, &published, expected)?
            .context("cover publication")?;
        assert_eq!(
            read_embedded(&root, path, &current, &reference)?,
            Some(Asset::Artwork(cover.clone()))
        );
    }
    Ok(())
}

#[test]
fn external_lyrics_verify_encoding_resource_bytes_and_physical_replacement() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let name = "track.lrc";
    let path = root.join(name);
    let lyrics = "[00:01.00]歌詞\n[00:02.00]End";
    let original = lyrics.replace('\n', "\r\n");
    let mut utf16 = vec![0xfe, 0xff];
    utf16.extend(original.encode_utf16().flat_map(u16::to_be_bytes));
    fs::write(&path, &utf16)?;
    let reference = capture_external(
        &root,
        name,
        &identity(&path)?,
        ExpectedAsset::Lyrics(lyrics),
    )?
    .context("published external lyrics")?;
    let encoded = serde_json::to_string(&reference)?;
    assert!(!encoded.contains("歌詞"));
    let reference: ExternalReference = serde_json::from_str(&encoded)?;
    assert_eq!(
        read_external(&root, &reference)?,
        Some(Asset::Lyrics(lyrics.into()))
    );
    let modified = File::options().write(true).open(&path)?;
    let time = modified.metadata()?.modified()?;
    let mut edited = vec![0xfe, 0xff];
    edited.extend(
        original
            .replace("End", "New")
            .encode_utf16()
            .flat_map(u16::to_be_bytes),
    );
    fs::write(&path, edited)?;
    modified.set_times(fs::FileTimes::new().set_modified(time))?;
    assert!(read_external(&root, &reference)?.is_none());
    fs::write(root.join("replacement.lrc"), utf16)?;
    fs::rename(root.join("replacement.lrc"), &path)?;
    assert!(read_external(&root, &reference)?.is_none());
    fs::remove_file(&path)?;
    assert!(read_external(&root, &reference)?.is_none());
    Ok(())
}

#[test]
fn external_cover_refuses_symlinks_and_traversal_but_lock_is_retryable() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let folder = root.join("album");
    fs::create_dir(&folder)?;
    let name = "album/cover.png";
    let path = root.join(name);
    let cover = png()?;
    fs::write(&path, &cover.data)?;
    let reference = capture_external(
        &root,
        name,
        &identity(&path)?,
        ExpectedAsset::Artwork(&cover),
    )?
    .context("published external cover")?;
    let lock = File::open(&path)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    assert!(
        read_external(&root, &reference)
            .unwrap_err()
            .is::<ScanReadBusy>()
    );
    flock(&lock, FlockOperation::Unlock)?;
    assert_eq!(
        read_external(&root, &reference)?,
        Some(Asset::Artwork(cover))
    );

    fs::rename(&path, folder.join("original.png"))?;
    symlink("original.png", &path)?;
    assert!(read_external(&root, &reference)?.is_none());
    fs::remove_file(&path)?;
    fs::rename(folder.join("original.png"), &path)?;
    fs::rename(&folder, root.join("foreign"))?;
    symlink("foreign", &folder)?;
    assert!(read_external(&root, &reference)?.is_none());
    let mut invalid = reference;
    invalid.path = "foreign/../foreign/cover.png".into();
    assert!(read_external(&root, &invalid)?.is_none());
    Ok(())
}

#[test]
fn guarded_read_rejects_an_ancestor_replaced_during_read() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let album = root.join("Album");
    fs::create_dir(&album)?;
    let lyrics = "Rooted lyrics";
    fs::write(album.join("song.lrc"), lyrics)?;
    let result = guarded(&root, "Album/song.lrc", None, |file| {
        fs::rename(&album, root.join("Original"))?;
        fs::create_dir(&album)?;
        // The same inode is visible under a new, unverified parent.
        fs::hard_link(root.join("Original/song.lrc"), album.join("song.lrc"))?;
        external_asset(file, ExternalKind::Lyrics, "Album/song.lrc")
    });
    assert!(result.unwrap_err().is::<ReadChanged>());
    Ok(())
}
