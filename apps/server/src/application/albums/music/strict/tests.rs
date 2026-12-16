use std::{fs, os::unix::fs::symlink};

use rustix::fs::{FlockOperation, flock};
use tempfile::TempDir;

use super::*;
use crate::{
    application::album_naming::NamingMember,
    domain::{
        media::{Media, MediaCache},
        organization::AlbumTags,
    },
    infrastructure::{discovery, filesystem},
};

const RELEASE: &str = "30520f52-730a-48b6-aea7-003c219d4d12";
const DELUXE: &str = "663b8811-aa83-4a63-8642-54807030a620";

fn input(root: &Path, path: &str, album: Option<(&str, &str, u32, u32)>) -> Result<Arc<Input>> {
    let album = album.map(|(directory, id, disc, track)| {
        (
            directory,
            AlbumTags {
                albums: vec!["Album".to_owned()],
                release_ids: vec![id.to_owned()],
                album_artists: vec!["Artist".to_owned()],
                discs: vec![Some(disc)],
                tracks: vec![Some(track)],
                ..AlbumTags::default()
            },
        )
    });
    input_with_tags(root, path, album)
}

fn input_with_tags(
    root: &Path,
    path: &str,
    album: Option<(&str, AlbumTags)>,
) -> Result<Arc<Input>> {
    let identity = filesystem::identity(root, path)?;
    let observed = discovery::observe_file(root, path, &identity)?;
    let mut media = Media::default();
    let (branch, album_path, release) = if let Some((name, tags)) = album {
        let release = music_releases(&tags)
            .expect("fixture album")
            .remove(0)
            .release()
            .clone();
        media.cache = Some(Box::new(MediaCache::new(
            tags,
            observed.changed,
            Vec::new(),
            "wav",
            None,
        )));
        (MusicBranch::Album, name, Some(release))
    } else {
        (MusicBranch::Track, "", None)
    };
    Ok(Arc::new(Input {
        member: NamingMember {
            path: path.into(),
            identity,
            observed,
            media,
            file_id: None,
            slot: 0,
        },
        branch: Some(branch),
        release,
        peer_source: None,
        album: album_path.into(),
        registered: false,
    }))
}

#[test]
fn disjoint_tagged_discs_do_not_require_track_numbers_or_release_ids() -> Result<()> {
    let (_temp, root) = fixture()?;
    let source_path = "In/CD2/second.wav";
    let target_path = "Out/first.wav";
    write(&root, source_path, b"disc two")?;
    write(&root, target_path, b"disc one")?;
    let tags = |title: &str, id: Option<&str>, disc| AlbumTags {
        albums: vec![title.to_owned()],
        release_ids: id.into_iter().map(str::to_owned).collect(),
        album_artists: vec!["Artist".to_owned()],
        discs: vec![disc],
        ..AlbumTags::default()
    };
    for (source, target, expected) in [
        (
            tags("Album", None, Some(2)),
            tags("Album", None, Some(1)),
            true,
        ),
        (
            tags("翻訳", Some(RELEASE), Some(2)),
            tags("Original", Some(RELEASE), Some(1)),
            true,
        ),
        (
            tags("翻訳", Some(RELEASE), Some(2)),
            tags("Original", Some(DELUXE), Some(1)),
            false,
        ),
        (
            tags("Album", None, Some(1)),
            tags("Album", None, Some(1)),
            false,
        ),
        (
            tags("Album", None, None),
            tags("Album", None, Some(1)),
            false,
        ),
    ] {
        let sources = BTreeMap::from([(
            source_path.to_owned(),
            input_with_tags(&root, source_path, Some(("In", source)))?,
        )]);
        let targets = BTreeMap::from([(
            target_path.to_owned(),
            input_with_tags(&root, target_path, Some(("Out", target)))?,
        )]);
        let comparison = compare(&root, &sources, &targets, true)?;
        assert!(comparison.pairs.is_empty());
        assert!(comparison.stamps.is_empty());
        assert_eq!(
            comparison.peers.get(target_path).map(String::as_str),
            expected.then_some(source_path)
        );
    }
    Ok(())
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> Result<()> {
    let path = root.join(path);
    fs::create_dir_all(path.parent().expect("fixture parent"))?;
    fs::write(path, bytes)?;
    Ok(())
}

fn fixture() -> Result<(TempDir, std::path::PathBuf)> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().canonicalize()?;
    Ok((temp, path))
}

fn case_alias(root: &Path, path: &str, bytes: &[u8]) -> Result<bool> {
    use std::io::{ErrorKind, Write};

    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(path))
    {
        Ok(mut file) => {
            file.write_all(bytes)?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            eprintln!("fixture requires a case-sensitive filesystem");
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[test]
fn identical_lyric_aliases_share_a_key_and_bind_each_physical_name() -> Result<()> {
    let (_temp, root) = fixture()?;
    let source = "In/Song.wav";
    let target = "Out/Copy.wav";
    for (audio, lyric) in [(source, "In/Song.lrc"), (target, "Out/Copy.lrc")] {
        write(&root, audio, b"audio")?;
        write(&root, lyric, b"words")?;
    }
    if !case_alias(&root, "In/Song.LRC", b"words")? {
        return Ok(());
    }
    let (_, source_unit) = Unit::read(&root, &*input(&root, source, None)?, &|_| false)?;
    let (_, target_unit) = Unit::read(&root, &*input(&root, target, None)?, &|_| false)?;
    let source_unit = source_unit?;
    assert_eq!(source_unit.key, target_unit?.key);
    assert_eq!(
        source_unit.stamp(source, None)?,
        stamp_in_scope(&root, source, None, &|_| false)?
    );
    let initial = stamp(&root, source, None)?;
    fs::remove_file(root.join("In/Song.LRC"))?;
    assert_ne!(initial, stamp(&root, source, None)?);
    let error = source_unit.verify(&root, source, &|_| false).unwrap_err();
    assert!(error.is::<discovery::ReadChanged>(), "{error:#}");
    Ok(())
}

#[test]
fn lyric_conflict_reports_each_group_and_keeps_the_audio_digest() -> Result<()> {
    let (_temp, root) = fixture()?;
    let source = "In/Song.wav";
    write(&root, source, b"audio")?;
    write(&root, "In/Song.lrc", b"one")?;
    if !case_alias(&root, "In/Song.LRC", b"two")? {
        return Ok(());
    }
    write(&root, "In/SONG.LrC", b"one")?;
    write(&root, "In/Song.en.srt", b"three")?;
    write(&root, "In/Song.EN.SRT", b"four")?;
    write(&root, "In/Song.zh.srt", b"other language")?;
    let expected = [
        "In/SONG.LrC",
        "In/Song.EN.SRT",
        "In/Song.LRC",
        "In/Song.en.srt",
        "In/Song.lrc",
    ];

    let (audio, unit) = Unit::read(&root, &*input(&root, source, None)?, &|_| false)?;
    assert_eq!(audio, *blake3::hash(b"audio").as_bytes());
    let check = |error: anyhow::Error| {
        assert_eq!(
            error
                .downcast::<filesystem::lyrics::Conflict>()
                .unwrap()
                .paths,
            expected
        );
    };
    check(unit.err().expect("conflicting sides"));
    check(stamp(&root, source, None).unwrap_err());
    check(verify_lyrics(&root, source, &|_| false).unwrap_err());
    verify_lyrics(&root, source, &|path| {
        matches!(path, "In/Song.LRC" | "In/Song.EN.SRT")
    })?;
    Ok(())
}

#[test]
fn literal_language_stem_and_shared_lyrics_use_existing_ownership() -> Result<()> {
    let (_temp, root) = fixture()?;
    write(&root, "In/Song.wav", b"first track")?;
    write(&root, "In/Song.flac", b"second track")?;
    write(&root, "In/Song.en.lrc", b"first lyric")?;
    if !case_alias(&root, "In/Song.EN.LRC", b"second lyric")? {
        return Ok(());
    }
    for audio in ["In/Song.wav", "In/Song.flac"] {
        assert!(
            verify_lyrics(&root, audio, &|_| false)
                .unwrap_err()
                .is::<filesystem::lyrics::Conflict>()
        );
    }
    let literal = "In/Song.en.wav";
    write(&root, literal, b"literal language stem")?;
    for audio in ["In/Song.wav", "In/Song.flac"] {
        verify_lyrics(&root, audio, &|_| false)?;
    }
    let error = verify_lyrics(&root, literal, &|_| false).unwrap_err();
    assert_eq!(
        error.downcast::<filesystem::lyrics::Conflict>()?.paths,
        ["In/Song.EN.LRC", "In/Song.en.lrc"]
    );
    Ok(())
}

#[test]
fn changed_lyric_during_evidence_read_is_transient() -> Result<()> {
    let (_temp, root) = fixture()?;
    let source = "In/Song.wav";
    let lyric = "In/Song.lrc";
    write(&root, source, b"audio")?;
    write(&root, lyric, b"words")?;
    write(&root, "In/replacement", b"other")?;
    let inspected = std::cell::Cell::new(false);
    let error = verify_lyrics(&root, source, &|path| {
        if path == lyric && inspected.replace(true) {
            fs::rename(root.join("In/replacement"), root.join(lyric)).unwrap();
        }
        false
    })
    .unwrap_err();
    assert!(error.is::<discovery::ReadChanged>(), "{error:#}");
    Ok(())
}

#[test]
fn an_initial_lyric_symlink_fails_and_a_later_replacement_invalidates_evidence() -> Result<()> {
    let (_temp, root) = fixture()?;
    let source = "In/Song.wav";
    let lyric = "In/Song.lrc";
    write(&root, source, b"audio")?;
    write(&root, lyric, b"words")?;
    write(&root, "In/notes.txt", b"unowned words")?;
    let (_, unit) = Unit::read(&root, &*input(&root, source, None)?, &|_| false)?;
    let unit = unit?;

    fs::remove_file(root.join(lyric))?;
    symlink("notes.txt", root.join(lyric))?;
    let error = unit.verify(&root, source, &|_| false).unwrap_err();
    assert!(error.is::<discovery::ReadChanged>(), "{error:#}");
    let error = verify_lyrics(&root, source, &|_| false).unwrap_err();
    assert_eq!(
        error.downcast_ref::<rustix::io::Errno>(),
        Some(&rustix::io::Errno::LOOP)
    );
    assert!(fs::symlink_metadata(root.join(lyric))?.is_symlink());
    assert_eq!(fs::read(root.join("In/notes.txt"))?, b"unowned words");
    Ok(())
}

fn loose(root: &Path, paths: &[&str]) -> Result<Inputs> {
    paths
        .iter()
        .map(|&path| Ok((path.to_owned(), input(root, path, None)?)))
        .collect()
}

#[test]
fn strict_track_uses_full_bytes_and_language_format_multiset() -> Result<()> {
    let (_temp, root) = fixture()?;
    write(
        &root,
        "In/original.wav",
        b"audio followed by private tags and embedded data",
    )?;
    write(
        &root,
        "Out/renamed.wav",
        b"audio followed by private tags and embedded data",
    )?;
    for (base, stem) in [("In", "original"), ("Out", "renamed")] {
        write(
            &root,
            &format!("{base}/{stem}.zh.lrc"),
            b"[00:01.00] lyrics",
        )?;
        write(&root, &format!("{base}/{stem}.en.srt"), b"subtitle")?;
    }
    let sources = loose(&root, &["In/original.wav"])?;
    let matched = compare(&root, &sources, &loose(&root, &["Out/renamed.wav"])?, true)?;
    assert_eq!(matched.pairs["In/original.wav"], "Out/renamed.wav");

    write(&root, "Out/renamed.en.srt", b"changed!")?;
    let different = compare(&root, &sources, &loose(&root, &["Out/renamed.wav"])?, true)?;
    assert!(different.pairs.is_empty());
    assert_eq!(different.issues["Out/renamed.wav"], DIFFERENT);

    write(&root, "Out/renamed.en.srt", b"subtitle")?;
    write(
        &root,
        "Out/renamed.wav",
        b"audio followed by private tags and DIFFERENT data",
    )?;
    let different = compare(&root, &sources, &loose(&root, &["Out/renamed.wav"])?, true)?;
    assert!(different.pairs.is_empty());
    assert_eq!(different.issues["Out/renamed.wav"], DIFFERENT);
    Ok(())
}

#[test]
fn equal_copies_do_not_match_themselves_or_choose_an_arbitrary_duplicate() -> Result<()> {
    let (_temp, root) = fixture()?;
    for path in ["In/first.wav", "In/second.wav", "Out/copy.wav"] {
        write(&root, path, b"same")?;
    }
    let one = loose(&root, &["In/first.wav"])?;
    let same = compare(&root, &one, &one, true)?;
    assert!(same.pairs.is_empty());
    fs::hard_link(root.join("In/first.wav"), root.join("Out/hard.wav"))?;
    let one = loose(&root, &["In/first.wav"])?;
    assert!(
        compare(&root, &one, &loose(&root, &["Out/hard.wav"])?, true)?
            .pairs
            .is_empty()
    );
    let copies = compare(
        &root,
        &loose(&root, &["In/first.wav", "In/second.wav"])?,
        &loose(&root, &["Out/copy.wav"])?,
        true,
    )?;
    assert!(copies.pairs.is_empty());
    assert_eq!(copies.issues["Out/copy.wav"], AMBIGUOUS);
    Ok(())
}

#[test]
fn locked_target_cannot_make_its_twin_unique() -> Result<()> {
    let (_temp, root) = fixture()?;
    let source = "Inbox/raw.wav";
    let left = "Out/left.wav";
    let right = "Out/right.wav";
    for path in [source, left, right] {
        write(&root, path, b"same audio")?;
        write(&root, &path.replace(".wav", ".zh.lrc"), b"same lyric")?;
    }
    let sources = loose(&root, &[source])?;
    let targets = loose(&root, &[left, right])?;
    for path in [left, "Out/right.zh.lrc"] {
        let lock = fs::File::open(root.join(path))?;
        flock(&lock, FlockOperation::LockExclusive)?;
        let busy = compare(&root, &sources, &targets, true)?;
        flock(&lock, FlockOperation::Unlock)?;
        assert!(busy.pairs.is_empty(), "{busy:?}");
        assert!(busy.stamps.is_empty());
        assert_eq!(busy.issues[left], UNVERIFIED);
        assert_eq!(busy.issues[right], UNVERIFIED);

        let released = compare(&root, &sources, &targets, true)?;
        assert!(released.pairs.is_empty());
        assert_eq!(released.issues[left], AMBIGUOUS);
        assert_eq!(released.issues[right], AMBIGUOUS);
    }
    write(&root, "Out/left.zh.lrc", b"other lyric")?;
    let resolved = compare(&root, &sources, &loose(&root, &[left, right])?, true)?;
    assert_eq!(resolved.pairs[source], right);
    assert_eq!(resolved.issues[left], DIFFERENT);
    Ok(())
}

fn tracks(root: &Path, directory: &str, release: &str, count: u32) -> Result<Inputs> {
    (1..=count)
        .map(|track| {
            let (disc, position) = if track < 9 {
                (1, track)
            } else {
                (2, track - 8)
            };
            let path = format!("{directory}/CD {disc}/track-{track}.wav");
            write(root, &path, &track.to_le_bytes())?;
            let observed = input(root, &path, Some((directory, release, disc, position)))?;
            Ok((path, observed))
        })
        .collect()
}

#[test]
fn locked_album_competitor_blocks_only_its_edition() -> Result<()> {
    let (_temp, root) = fixture()?;
    let mut sources = tracks(&root, "In", RELEASE, 1)?;
    sources.extend(tracks(&root, "Other", DELUXE, 1)?);
    let mut targets = tracks(&root, "Left", RELEASE, 1)?;
    targets.extend(tracks(&root, "Right", RELEASE, 1)?);
    targets.extend(tracks(&root, "OtherOut", DELUXE, 1)?);
    for dir in ["In", "Left", "Right"] {
        write(&root, &format!("{dir}/cover.jpg"), b"shared art")?;
    }
    let left = "Left/CD 1/track-1.wav";
    let right = "Right/CD 1/track-1.wav";
    for path in [left, "Right/cover.jpg"] {
        let lock = fs::File::open(root.join(path))?;
        flock(&lock, FlockOperation::LockExclusive)?;
        let busy = compare(&root, &sources, &targets, true)?;
        flock(&lock, FlockOperation::Unlock)?;
        assert_eq!(busy.pairs.len(), 1, "{busy:?}");
        assert_eq!(
            busy.pairs["Other/CD 1/track-1.wav"],
            "OtherOut/CD 1/track-1.wav"
        );
        assert!(busy.peers.is_empty());
        assert_eq!(busy.stamps.len(), 2);
        assert_eq!(busy.issues[left], UNVERIFIED);
        assert_eq!(busy.issues[right], UNVERIFIED);
    }
    let released = compare(&root, &sources, &targets, true)?;
    assert_eq!(released.issues[left], AMBIGUOUS);
    assert_eq!(released.issues[right], AMBIGUOUS);
    Ok(())
}

#[test]
fn verifies_eight_common_tracks_and_admits_same_edition_disc_arrivals() -> Result<()> {
    let (_temp, root) = fixture()?;
    let sources = tracks(&root, "In", RELEASE, 8)?;
    let targets = tracks(&root, "Out", RELEASE, 10)?;
    for album in ["In", "Out"] {
        write(
            &root,
            &format!("{album}/Scans/book.pdf"),
            b"exact public attachment",
        )?;
    }
    let common = compare(&root, &sources, &targets, true)?;
    assert_eq!(common.pairs.len(), 8);
    assert_eq!(common.peers.len(), 2);
    assert!(common.peers.contains_key("Out/CD 2/track-10.wav"));
    assert!(common.issues.is_empty());
    for (source, target) in &common.pairs {
        assert_eq!(common.stamps[source], stamp(&root, source, Some("In"))?);
        assert_eq!(common.stamps[target], stamp(&root, target, Some("Out"))?);
    }
    let independent = compare(&root, &sources, &targets, false)?;
    assert_eq!(independent.pairs.len(), 8);
    assert!(independent.peers.is_empty());
    let reverse = compare(&root, &targets, &sources, true)?;
    assert_eq!(reverse.pairs.len(), 8);
    assert!(reverse.peers.is_empty());

    write(&root, "Out/Scans/book.pdf", b"different public attachment")?;
    let different = compare(&root, &sources, &targets, true)?;
    assert!(different.pairs.is_empty());
    assert!(different.peers.is_empty());
    assert_eq!(different.issues["Out/CD 1/track-1.wav"], DIFFERENT);

    write(&root, "Out/Scans/book.pdf", b"exact public attachment")?;
    let deluxe = tracks(&root, "Out", DELUXE, 10)?;
    let different = compare(&root, &sources, &deluxe, true)?;
    assert!(different.pairs.is_empty());
    assert!(different.peers.is_empty());
    assert_eq!(different.issues["Out/CD 1/track-1.wav"], DIFFERENT);
    Ok(())
}

#[test]
fn disjoint_discs_require_a_confirmed_release_and_available_members() -> Result<()> {
    let (_temp, root) = fixture()?;
    let sources = tracks(&root, "In", RELEASE, 10)?;
    let targets = tracks(&root, "Out", RELEASE, 8)?;
    fs::remove_dir_all(root.join("In/CD 1"))?;
    let mut sources: Inputs = sources
        .into_iter()
        .filter(|(path, _)| path.starts_with("In/CD 2/"))
        .collect();
    let aligned = compare(&root, &sources, &targets, true)?;
    assert!(aligned.pairs.is_empty());
    assert_eq!(aligned.peers.len(), 8);
    assert!(
        aligned
            .peers
            .values()
            .all(|source| source.starts_with("In/CD 2/"))
    );
    assert!(compare(&root, &sources, &targets, false)?.peers.is_empty());

    let locked = "In/CD 2/track-10.wav";
    let lock = fs::File::open(root.join(locked))?;
    flock(&lock, FlockOperation::LockExclusive)?;
    for omit_unread in [false, true] {
        if omit_unread {
            sources.remove(locked);
        }
        let busy = compare(&root, &sources, &targets, true)?;
        assert!(busy.pairs.is_empty());
        assert!(busy.peers.is_empty());
        assert!(busy.issues.values().all(|issue| *issue == UNVERIFIED));
    }
    flock(&lock, FlockOperation::Unlock)?;
    sources.insert(
        locked.into(),
        input(&root, locked, Some(("In", RELEASE, 2, 2)))?,
    );
    assert_eq!(compare(&root, &sources, &targets, true)?.peers.len(), 8);
    Ok(())
}

#[test]
fn stamps_change_with_attachments_and_refuse_locked_or_symlink_inputs() -> Result<()> {
    let (_temp, root) = fixture()?;
    write(&root, "In/song.wav", b"audio")?;
    write(&root, "Out/copy.wav", b"audio")?;
    write(&root, "In/cover.jpg", b"photo")?;
    write(&root, "In/song.en.lrc", b"lyric")?;
    write(&root, "Out/copy.en.lrc", b"lyric")?;
    let initial = stamp(&root, "In/song.wav", Some("In"))?;
    write(&root, "In/cover.jpg", b"other")?;
    let changed = stamp(&root, "In/song.wav", Some("In"))?;
    assert_ne!(initial, changed);
    fs::rename(root.join("In/song.en.lrc"), root.join("In/song.zh.lrc"))?;
    assert_ne!(changed, stamp(&root, "In/song.wav", Some("In"))?);
    fs::rename(root.join("In/song.zh.lrc"), root.join("In/song.en.lrc"))?;
    let sources = loose(&root, &["In/song.wav"])?;
    let targets = loose(&root, &["Out/copy.wav"])?;
    let lock = fs::File::open(root.join("In/song.en.lrc"))?;
    flock(&lock, FlockOperation::LockExclusive)?;
    assert!(stamp(&root, "In/song.wav", None).is_err());
    let busy = compare(&root, &sources, &targets, true)?;
    assert!(busy.pairs.is_empty());
    assert_eq!(busy.issues["Out/copy.wav"], UNVERIFIED);
    flock(&lock, FlockOperation::Unlock)?;
    fs::remove_file(root.join("Out/copy.en.lrc"))?;
    symlink("../In/song.en.lrc", root.join("Out/copy.en.lrc"))?;
    let unknown = compare(&root, &sources, &targets, true)?;
    assert_eq!(unknown.issues["Out/copy.wav"], UNVERIFIED);
    Ok(())
}
