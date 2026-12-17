use std::{
    cell::Cell,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    time::Duration,
};

use lofty::{
    TextEncoding,
    config::WriteOptions,
    id3::v2::{Frame, Id3v2Tag, UnsynchronizedTextFrame},
    tag::TagExt,
};
use rustix::fs::{FlockOperation, flock};

use super::*;
use crate::domain::cleanup::entry_id;

fn input(root: &Path, categories: &[CleanupCategory]) -> ScanInput {
    ScanInput {
        root: root.to_owned(),
        directory: String::new(),
        options: CleanupOptions {
            categories: categories.to_vec(),
            ..CleanupOptions::default()
        },
        protected_dirs: Vec::new(),
        ignores: Arc::new(|_| false),
        event_directories: None,
        busy_timeout: Duration::from_millis(1),
        active_files: None,
        live_activity: None,
        progress: None,
        recovery: RecoveryEvidence::default(),
    }
}

fn collect(input: ScanInput) -> Result<Vec<CleanupRecord>> {
    let mut records = Vec::new();
    scan(
        input,
        |record| {
            records.push(record);
            Ok(())
        },
        || Ok(()),
    )?;
    Ok(records)
}

fn find<'a>(records: &'a [CleanupRecord], path: &str) -> &'a CleanupRecord {
    records
        .iter()
        .find(|record| record.candidate.entry.path == path)
        .unwrap_or_else(|| panic!("missing {path:?} in {records:?}"))
}

#[test]
fn event_scope_cleanup_protects_ancestors_other_owners_and_unselected_lyrics() -> Result<()> {
    use crate::{application::queued, domain::jobs::JobKind};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("A/Sub"))?;
    for path in [
        "A/song.lrc",
        "A/song.zh.lrc",
        "A/song.en.lrc",
        "A/other.lrc",
        "A/Sub/song.lrc",
    ] {
        fs::write(root.join(path), b"")?;
    }
    fs::write(root.join("A/song.en.wav"), [])?;
    let run = |scope, paths: &[&str]| -> Result<Vec<_>> {
        let job = queued(JobKind::CleanupScan, String::new())?.with_file_event(scope, paths);
        let mut scan = input(&root, &[OrphanLyrics, EmptySidecarLyrics, EmptyDirectory]);
        scan.ignores = super::super::cleanup_ignore(&job, Arc::new(root.clone()));
        scan.event_directories = Some((scope, Arc::new(job.automation_directory_ignore())));
        let mut results: Vec<_> = collect(scan)?
            .into_iter()
            .map(|row| row.candidate.entry.path)
            .collect();
        results.sort();
        Ok(results)
    };
    assert!(run(FileScope::Unit, &[])?.is_empty());
    assert_eq!(
        run(FileScope::Unit, &["A/song.wav"])?,
        ["A/song.lrc", "A/song.zh.lrc"]
    );
    assert_eq!(
        run(FileScope::Folder, &["A"])?,
        [
            "A/other.lrc",
            "A/song.en.lrc",
            "A/song.lrc",
            "A/song.zh.lrc"
        ]
    );
    assert_eq!(run(FileScope::Tree, &["A"])?.len(), 5);
    Ok(())
}

#[test]
fn sidecars_share_owners_and_keep_per_file_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(
        root.join("简单爱.FLAC"),
        b"music presence is established by the audio name",
    )?;
    for lyric in ["简单爱.en.lrc", "简单爱.繁体.lrc"] {
        fs::write(root.join(lyric), b"[ti:Title]\n[00:12.00]")?;
    }
    let empty = "简单爱 (Live).lrc";
    fs::write(root.join(empty), b"\xef\xbb\xbf  ")?;
    let invalid = "unknown.lrc";
    fs::write(root.join(invalid), b"\xff\xfe\x61")?;
    fs::write(root.join("简单爱.zh.lrc"), "纯音乐，请欣赏")?;
    let records = collect(input(&root, &[OrphanLyrics, EmptySidecarLyrics]))?;
    assert_eq!(records.len(), 4);
    let both = find(&records, empty);
    assert_eq!(both.candidate.entry.id, entry_id(empty));
    assert_eq!(
        both.candidate.categories,
        [OrphanLyrics, EmptySidecarLyrics]
    );
    assert_eq!(both.candidate.status, Pending);
    for lyric in ["简单爱.en.lrc", "简单爱.繁体.lrc"] {
        assert_eq!(
            find(&records, lyric).candidate.categories,
            [EmptySidecarLyrics]
        );
    }
    let unreadable = find(&records, invalid);
    assert_eq!(unreadable.candidate.categories, [OrphanLyrics]);
    assert_eq!(unreadable.candidate.status, ScanIssue);
    assert_eq!(unreadable.candidate.findings[0].kind, LyricUnreadable);
    assert_eq!(fs::read(root.join(invalid))?, b"\xff\xfe\x61");
    assert_eq!(fs::read(root.join(empty))?, b"\xef\xbb\xbf  ");
    Ok(())
}

#[test]
fn embedded_scan_counts_each_empty_frame_and_preserves_used_or_invalid_tags() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let song = root.join("mixed.wav");
    let untagged = root.join("no-lyrics.wav");
    let invalid = root.join("invalid.wav");
    let mut wave =
        b"RIFF\xc4\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
        data\xa0\0\0\0"
            .to_vec();
    wave.extend([0; 160]);
    for path in [&song, &untagged, &invalid] {
        fs::write(path, &wave)?;
    }

    let mut tag = Id3v2Tag::new();
    for (language, text) in [
        (*b"eng", "Words to retain"),
        (*b"jpn", "[ti:Title]\n[00:12.00]"),
        (*b"zho", ""),
    ] {
        tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            language,
            "",
            text,
        )));
    }
    tag.save_to_path(&song, WriteOptions::default())?;
    let mut tag = Id3v2Tag::new();
    tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"eng",
        "",
        "\u{fffd}",
    )));
    tag.save_to_path(&invalid, WriteOptions::default())?;
    let original = fs::read(&song)?;
    assert_eq!(
        crate::infrastructure::audio::embedded_lyric_evidence(
            &fs::File::open(&song)?,
            "mixed.wav"
        )?,
        (2, false),
    );

    let records = collect(input(&root, &[EmptyEmbeddedLyrics]))?;
    assert_eq!(records.len(), 2);
    let mixed = find(&records, "mixed.wav");
    assert_eq!(mixed.candidate.categories, [EmptyEmbeddedLyrics]);
    assert_eq!(mixed.candidate.status, Pending);
    let unknown = find(&records, "invalid.wav");
    assert!(unknown.candidate.categories.is_empty());
    assert_eq!(unknown.candidate.findings[0].kind, LyricUnreadable);
    assert_eq!(unknown.candidate.status, ScanIssue);
    assert_eq!(fs::read(&song)?, original);
    Ok(())
}

#[test]
fn residual_subtrees_collapse_with_unknowns_and_remain_protected_when_disabled() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("weak/empty"))?;
    fs::write(root.join("weak/cover.jpg"), b"image")?;
    fs::write(root.join("weak/song.lrc"), b"")?;
    fs::write(root.join("weak/.DS_Store"), b"clutter")?;
    fs::create_dir_all(root.join("unknown/Booklet"))?;
    fs::write(
        root.join("unknown/Album.cue"),
        b"FILE \"gone.flac\" WAVE\n  TRACK 01 AUDIO\n",
    )?;
    fs::write(root.join("unknown/Booklet/01.pdf"), b"booklet")?;
    fs::write(root.join("unknown/receipt.txt"), b"proof of purchase")?;
    fs::write(root.join("unknown/.DS_Store"), b"clutter")?;
    fs::create_dir(root.join("strong"))?;
    fs::write(
        root.join("strong/rip.log"),
        b"Exact Audio Copy V1.6\nEAC extraction logfile from 1. May 2020\n",
    )?;
    fs::write(root.join("strong/front.jpg"), b"cover")?;
    fs::create_dir(root.join("false-positive"))?;
    fs::write(
        root.join("false-positive/not-a-rip.log"),
        b"an unrelated general application log",
    )?;
    fs::write(root.join("false-positive/not-a-sheet.cue"), b"incorrect")?;

    let records = collect(input(&root, &CleanupCategory::ALL))?;
    assert_eq!(records.len(), 3);
    let weak = find(&records, "weak");
    assert_eq!(weak.candidate.status, NeedsConfirmation);
    assert_eq!(weak.candidate.member_count, 4);
    assert!(
        weak.candidate
            .findings
            .iter()
            .any(|finding| finding.kind == WeakAlbumEvidence)
    );
    let unknown = find(&records, "unknown");
    assert_eq!(unknown.candidate.status, NeedsConfirmation);
    assert!(unknown.candidate.findings.iter().any(|finding| {
        finding.kind == UnknownAlbumContents && finding.path == "unknown/receipt.txt"
    }));
    assert!(
        unknown
            .members
            .iter()
            .any(|member| member.entry.path == "unknown/receipt.txt")
    );
    assert_eq!(find(&records, "strong").candidate.status, Pending);

    let records = collect(input(
        &root,
        &[
            SystemClutter,
            OrphanLyrics,
            EmptySidecarLyrics,
            EmptyDirectory,
        ],
    ))?;
    assert!(records.is_empty(), "{records:?}");
    Ok(())
}

#[test]
fn only_physical_empty_subtrees_qualify_and_merge_with_album_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("empty/child"))?;
    fs::create_dir_all(root.join("album/Scans"))?;
    fs::create_dir_all(root.join("protected/source/in"))?;
    fs::create_dir_all(root.join("contains-clutter"))?;
    fs::write(root.join("contains-clutter/Thumbs.db"), b"")?;

    let mut job = input(
        &root,
        &[EmptyDirectory, OrphanAlbumAttachments, SystemClutter],
    );
    job.protected_dirs.push("protected/source".into());
    let records = collect(job)?;
    let paths: Vec<_> = records
        .iter()
        .map(|record| record.candidate.entry.path.as_str())
        .collect();
    assert_eq!(
        paths,
        [
            "album",
            "contains-clutter/Thumbs.db",
            "empty",
            "protected/source/in"
        ]
    );
    assert_eq!(find(&records, "empty").members[0].entry.path, "empty/child");
    let album = find(&records, "album");
    assert_eq!(
        album.candidate.categories,
        [EmptyDirectory, OrphanAlbumAttachments]
    );
    assert_eq!(album.candidate.member_count, 1);
    assert_eq!(album.candidate.status, NeedsConfirmation);
    Ok(())
}

#[test]
fn unsafe_audio_cues_protect_their_album_and_data_discs_stay_out() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let audio_cues = [
        (
            "mixed",
            "FILE \"gone.wav\" WAVE\n  TRACK 01 AUDIO\n\
             FILE \"/external/track.wav\" WAVE\n  TRACK 02 AUDIO\n",
        ),
        (
            "absolute",
            "FILE \"D:\\music\\track.wav\" WAVE\n  TRACK 01 AUDIO\n",
        ),
        (
            "traversal",
            "FILE \"../../track.wav\" WAVE\n  TRACK 01 AUDIO\n",
        ),
    ];
    for (album, cue) in audio_cues {
        let directory = root.join(album);
        fs::create_dir_all(directory.join("empty"))?;
        fs::write(directory.join("album.cue"), cue)?;
        fs::write(directory.join(".DS_Store"), b"clutter")?;
        fs::write(directory.join("gone.lrc"), b"[00:01.00]Lyrics\n")?;
    }
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/disc.cue"),
        b"FILE \"/external/data.bin\" BINARY\n  TRACK 01 MODE1/2352\n",
    )?;
    fs::write(root.join("data/.DS_Store"), b"clutter")?;

    let records = collect(input(&root, &CleanupCategory::ALL))?;
    assert_eq!(records.len(), audio_cues.len() + 1, "{records:?}");
    for (album, _) in audio_cues {
        let record = find(&records, album);
        assert_eq!(record.candidate.status, NeedsConfirmation);
        assert_eq!(record.candidate.categories, [OrphanAlbumAttachments]);
        let cue_path = format!("{album}/album.cue");
        assert!(record.candidate.findings.iter().any(|finding| {
            finding.kind == UnknownAlbumContents
                && finding.path == cue_path
                && finding
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("unsafe or invalid reference"))
        }));
        assert_eq!(record.members.len(), 4);
        for name in [".DS_Store", "album.cue", "empty", "gone.lrc"] {
            let member_path = format!("{album}/{name}");
            assert!(
                record
                    .members
                    .iter()
                    .any(|member| member.entry.path == member_path)
            );
        }
    }
    assert_eq!(
        find(&records, "data/.DS_Store").candidate.categories,
        [SystemClutter],
    );

    let records = collect(input(&root, &[EmptyDirectory, OrphanLyrics, SystemClutter]))?;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].candidate.entry.path, "data/.DS_Store");
    Ok(())
}

#[test]
fn second_disc_and_live_audio_alias_keep_album_attachments_associated() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("root");
    fs::create_dir_all(root.join("discs/CD2"))?;
    fs::create_dir_all(root.join("discs/Scans"))?;
    fs::write(root.join("discs/CD2/music.flac"), b"music")?;
    fs::write(root.join("discs/cover.jpg"), b"cover")?;
    fs::write(root.join("discs/Scans/image.png"), b"image")?;
    fs::create_dir(root.join("aliases"))?;
    fs::create_dir(base.join("outside"))?;
    fs::write(base.join("outside/live.flac"), b"linked audio")?;
    fs::write(base.join("outside/.DS_Store"), b"no traversal")?;
    symlink("../../outside/live.flac", root.join("aliases/live.flac"))?;
    symlink("../../outside", root.join("aliases/dir"))?;
    fs::write(root.join("aliases/cover.png"), b"cover")?;
    fs::write(root.join("aliases/.DS_Store"), b"candidate")?;
    fs::write(root.join("aliases/live.zh.lrc"), b"owned lyrics")?;
    symlink("missing-track", root.join("aliases/dangling.wav"))?;
    fs::write(root.join("aliases/dangling.en.lrc"), b"[00:01.00]Lyrics\n")?;

    let records = collect(input(
        &root,
        &[
            OrphanAlbumAttachments,
            OrphanLyrics,
            InvalidSymlink,
            SystemClutter,
        ],
    ))?;
    assert_eq!(records.len(), 3, "{records:?}");
    assert_eq!(
        find(&records, "aliases/.DS_Store").candidate.categories,
        [SystemClutter]
    );
    let invalid = find(&records, "aliases/dangling.wav");
    assert_eq!(invalid.candidate.categories, [InvalidSymlink]);
    assert_eq!(invalid.candidate.findings[0].kind, TargetMissing);
    let orphan = find(&records, "aliases/dangling.en.lrc");
    assert_eq!(orphan.candidate.categories, [OrphanLyrics]);
    assert_eq!(orphan.candidate.status, Pending);
    assert_eq!(fs::read(base.join("outside/live.flac"))?, b"linked audio");
    Ok(())
}

#[test]
fn directory_audio_aliases_leave_lyrics_and_album_attachments_orphaned() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("owners/actual-directory.wav"))?;
    fs::create_dir(root.join("target"))?;
    fs::create_dir(root.join("album"))?;
    fs::write(root.join("target/raw-file"), b"file")?;
    symlink("../target/raw-file", root.join("owners/原版.zh.wav"))?;
    symlink("../target", root.join("owners/alias.wav"))?;
    symlink("../target", root.join("album/Dir.wav"))?;
    for lyric in ["原版.zh.lrc", "alias.en.lrc", "actual-directory.lrc"] {
        fs::write(root.join("owners").join(lyric), b"[00:01.00]Lyrics\n")?;
    }
    fs::write(
        root.join("album/album.cue"),
        b"FILE \"gone.wav\" WAVE\n  TRACK 01 AUDIO\n",
    )?;

    let records = collect(input(
        &root,
        &[InvalidSymlink, OrphanAlbumAttachments, OrphanLyrics],
    ))?;
    assert_eq!(records.len(), 3, "{records:?}");
    for path in ["owners/alias.en.lrc", "owners/actual-directory.lrc"] {
        assert_eq!(find(&records, path).candidate.categories, [OrphanLyrics]);
    }
    let album = find(&records, "album");
    assert_eq!(album.candidate.categories, [OrphanAlbumAttachments]);
    assert_eq!(album.candidate.status, NeedsConfirmation);
    assert!(
        album
            .members
            .iter()
            .any(|member| member.entry.path == "album/Dir.wav")
    );
    Ok(())
}

#[test]
fn inaccessible_audio_aliases_protect_matching_lyrics_and_album_coverage() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("library");
    let private = base.join("private");
    fs::create_dir_all(root.join("owners"))?;
    fs::create_dir(root.join("album"))?;
    fs::create_dir(&private)?;
    fs::write(private.join("audio"), b"private audio")?;
    for directory in ["album", "owners"] {
        symlink(
            "../../private/audio",
            root.join(directory).join("Hidden.wav"),
        )?;
    }
    for lyric in ["Hidden.en.lrc", "other.lrc"] {
        fs::write(root.join("owners").join(lyric), b"[00:01.00]Lyrics\n")?;
    }
    fs::write(
        root.join("album/album.cue"),
        b"FILE \"gone.wav\" WAVE\n  TRACK 01 AUDIO\n",
    )?;
    fs::write(root.join("album/.DS_Store"), b"clutter")?;

    let permissions = fs::metadata(&private)?.permissions();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o0))?;
    let records = collect(input(&root, &CleanupCategory::ALL));
    fs::set_permissions(&private, permissions)?;
    let records = records?;
    assert_eq!(records.len(), 3, "{records:?}");
    let alias = find(&records, "owners/Hidden.wav");
    assert_eq!(alias.candidate.status, ScanIssue);
    assert_eq!(alias.candidate.findings[0].kind, LinkUnverifiable);
    assert_eq!(
        find(&records, "owners/other.lrc").candidate.categories,
        [OrphanLyrics]
    );
    let album = find(&records, "album");
    assert_eq!(album.candidate.status, ScanIssue);
    assert!(
        album.candidate.findings.iter().any(|finding| {
            finding.kind == LinkUnverifiable && finding.path == "album/Hidden.wav"
        })
    );
    assert_eq!(fs::read(private.join("audio"))?, b"private audio");
    Ok(())
}

#[test]
fn selected_layout_paths_cannot_establish_orphan_albums_outside_their_scope() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let album = root.join("Inbox/Album");
    for name in ["CD1", "CD2", "Scans"] {
        fs::create_dir_all(album.join(name))?;
    }
    fs::write(album.join("CD2/track.flac"), b"music")?;
    fs::write(album.join("Scans/cover.jpg"), b"artwork")?;
    fs::write(album.join("Scans/.DS_Store"), b"clutter")?;
    fs::write(
        album.join("CD1/disc.cue"),
        b"FILE \"song.flac\" WAVE\n  TRACK 01 AUDIO\n",
    )?;
    for scope in ["Scans", "CD1"] {
        let mut job = input(
            &root,
            &[OrphanAlbumAttachments, EmptyDirectory, SystemClutter],
        );
        job.directory = format!("Inbox/Album/{scope}");
        let records = collect(job)?;
        if scope == "Scans" {
            assert_eq!(records.len(), 1);
            assert_eq!(
                records[0].candidate.entry.path,
                "Inbox/Album/Scans/.DS_Store"
            );
            assert_eq!(records[0].candidate.categories, [SystemClutter]);
        } else {
            assert!(records.is_empty(), "{records:?}");
        }
    }
    Ok(())
}

#[test]
fn ordinary_child_keeps_album_protection_for_each_selected_category() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let album = "Top/Chosen";
    let scope = "Top/Chosen/ordinary";
    fs::create_dir_all(root.join(scope).join("empty"))?;
    fs::create_dir_all(root.join(album).join("Scans"))?;
    fs::write(
        root.join(album).join("disc.cue"),
        b"FILE \"missing.wav\" WAVE\n  TRACK 01 AUDIO\n",
    )?;
    fs::write(root.join(album).join("Scans/image.png"), b"cover")?;
    fs::write(root.join(album).join("other.dat"), b"unknown")?;
    fs::write(root.join(scope).join(".DS_Store"), b"clutter")?;
    fs::write(root.join(scope).join("stale.lrc"), b"[00:01.00]\n")?;
    fs::create_dir_all(root.join("Top/Outer/Denied"))?;
    fs::create_dir_all(root.join("Top/Outer/Ordinary"))?;
    fs::write(root.join("Top/Outer/Ordinary/safe.lrc"), b"independent")?;

    let wide = collect(input(&root, &CleanupCategory::ALL))?;
    let whole_album = find(&wide, album);
    assert_eq!(whole_album.candidate.status, NeedsConfirmation);
    assert!(whole_album.candidate.entry.selectable);
    assert_eq!(whole_album.candidate.member_count, 8);

    for categories in [
        CleanupCategory::ALL.as_slice(),
        &[SystemClutter],
        &[OrphanLyrics],
        &[EmptySidecarLyrics],
        &[EmptyDirectory],
    ] {
        let mut job = input(&root, categories);
        job.directory = scope.into();
        let records = collect(job)?;
        assert_eq!(records.len(), 1, "{records:?}");
        let record = find(&records, scope);
        assert_eq!(record.candidate.status, NeedsConfirmation);
        assert!(!record.candidate.entry.selectable);
        assert_eq!(
            record
                .candidate
                .categories
                .contains(&OrphanAlbumAttachments),
            categories.contains(&OrphanAlbumAttachments)
        );
        assert_eq!(record.candidate.member_count, 3);
        assert_eq!(
            record.candidate.entry.bytes,
            Some((b"clutter".len() + b"[00:01.00]\n".len()) as i64)
        );
        let mut paths: Vec<_> = record
            .members
            .iter()
            .map(|member| {
                assert!(member.entry.selectable);
                assert!(member.stamp.is_some());
                member.entry.path.as_str()
            })
            .collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                "Top/Chosen/ordinary/.DS_Store",
                "Top/Chosen/ordinary/empty",
                "Top/Chosen/ordinary/stale.lrc",
            ]
        );
        assert!(
            record
                .candidate
                .findings
                .contains(&ancestors::protection_finding(album))
        );
        assert!(record.candidate.findings.iter().all(|finding| {
            in_scope(scope, &finding.path)
                || (finding.kind == ProtectedDirectory && finding.path == album)
        }));
    }

    let mut job = input(&root, &[OrphanLyrics]);
    job.directory = "Top/Outer/Ordinary".into();
    job.ignores = Arc::new(|path| in_scope("Top/Outer/Denied", path));
    let ordinary = collect(job)?;
    assert_eq!(ordinary.len(), 1);
    assert_eq!(
        find(&ordinary, "Top/Outer/Ordinary/safe.lrc")
            .candidate
            .status,
        Pending
    );
    Ok(())
}

#[test]
fn selected_and_configured_roots_can_be_inspected_as_nonselectable_groups() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let album = root.join("Inbox/Album");
    fs::create_dir_all(album.join("Wrapper/Source"))?;
    fs::create_dir(album.join("Scans"))?;
    fs::write(album.join("cover.jpg"), b"cover")?;
    fs::write(album.join("Wrapper/Source/source.lrc"), b"[00:01.00]\n")?;
    symlink("missing", root.join("replaced-source"))?;
    fs::write(
        album.join("album.cue"),
        b"FILE \"song.flac\" WAVE\n  TRACK 01 AUDIO\n",
    )?;
    for selected in [true, false] {
        let mut job = input(&root, &[OrphanAlbumAttachments, InvalidSymlink]);
        job.protected_dirs.push("inbox/album/wrapper/source".into());
        if selected {
            job.directory = "Inbox/Album".into();
        } else {
            job.protected_dirs.push("replaced-source".into());
        }
        let records = collect(job)?;
        assert_eq!(records.len(), 1, "{records:?}");
        let record = find(&records, "Inbox/Album");
        assert_eq!(record.candidate.status, NeedsConfirmation);
        assert!(!record.candidate.entry.selectable);
        assert_eq!(record.candidate.member_count, 6);
        assert!(
            record
                .candidate
                .findings
                .contains(&ancestors::protection_finding("Inbox/Album"))
        );
        assert!(
            !record
                .candidate
                .findings
                .iter()
                .any(|finding| finding.kind == IncompleteCoverage)
        );
        for member in &record.members {
            assert!(member.stamp.is_some());
            assert_eq!(
                member.entry.selectable,
                !matches!(
                    member.entry.path.as_str(),
                    "Inbox/Album/Wrapper" | "Inbox/Album/Wrapper/Source"
                ),
                "{member:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn unavailable_ancestor_context_keeps_only_verified_members_for_review() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Album/ordinary"))?;
    fs::create_dir(root.join("Album/hidden"))?;
    fs::write(root.join("Album/cover.jpg"), b"cover")?;
    fs::write(root.join("Album/hidden/private.dat"), b"hidden")?;
    fs::write(root.join("Album/ordinary/.DS_Store"), b"clutter")?;

    let mut job = input(&root, &[SystemClutter]);
    job.directory = "Album/ordinary".into();
    job.ignores = Arc::new(|path| in_scope("Album/hidden", path));
    let records = collect(job)?;
    assert_eq!(records.len(), 1);
    let record = find(&records, "Album/ordinary");
    assert_eq!(record.candidate.status, NeedsConfirmation);
    assert!(!record.candidate.entry.selectable);
    assert!(record.candidate.categories.is_empty());
    assert_eq!(record.candidate.findings.len(), 1);
    assert_eq!(record.candidate.findings[0].kind, ProtectedDirectory);
    assert_eq!(record.candidate.findings[0].path, "Album");
    assert_eq!(record.members.len(), 1);
    assert_eq!(record.members[0].entry.path, "Album/ordinary/.DS_Store");
    assert!(record.members[0].entry.selectable);
    Ok(())
}

#[test]
fn private_and_ignored_scopes_protect_groups_and_their_ancestors() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("album/hidden/child"))?;
    fs::write(root.join("album/cover.jpg"), b"cover")?;
    fs::write(root.join("album/.DS_Store"), b"clutter")?;
    fs::create_dir(root.join(".musicdrawer-looks-empty.tmp"))?;
    fs::create_dir_all(
        root.join(".musicdrawer-copy-00000000-0000-4000-8000-000000000000/album/Scans"),
    )?;
    fs::write(
        root.join(".musicdrawer-copy-00000000-0000-4000-8000-000000000000/album/cover.jpg"),
        b"content",
    )?;
    fs::create_dir_all(root.join("other/.musicdrawer-cue-foreign.tmp"))?;

    let mut job = input(&root, &[EmptyDirectory, SystemClutter]);
    job.ignores = Arc::new(|path| in_scope("album/hidden", path));
    let records = collect(job)?;
    assert_eq!(records.len(), 1, "{records:?}");
    let issue = find(&records, "album");
    assert_eq!(issue.candidate.status, ScanIssue);
    assert!(issue.candidate.categories.is_empty());
    assert!(
        issue.candidate.findings.iter().any(|finding| {
            finding.kind == IncompleteCoverage && finding.path == "album/hidden"
        })
    );
    Ok(())
}

#[test]
fn suffixless_attachment_rescue_directories_are_protected() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let populated = "rescue/.musicdrawer-attachment-00000000000040008000000000000001";
    let empty = "rescue/.musicdrawer-attachment-00000000000040008000000000000002";
    let selected = format!("{populated}/album");
    fs::create_dir_all(root.join(&selected))?;
    fs::create_dir_all(root.join(empty))?;
    fs::write(root.join(&selected).join("cover.jpg"), b"retained cover")?;
    fs::write(root.join(&selected).join(".DS_Store"), b"rescue contents")?;

    let records = collect(input(&root, &CleanupCategory::ALL))?;
    assert!(records.is_empty(), "{records:?}");
    let mut job = input(&root, &CleanupCategory::ALL);
    job.directory = selected;
    let records = collect(job)?;
    assert!(records.is_empty(), "{records:?}");
    Ok(())
}

#[test]
fn changed_directory_entries_report_coverage_and_keep_verified_siblings() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("a"))?;
    fs::create_dir(root.join("b"))?;
    fs::create_dir(root.join("c"))?;
    let mut records = Vec::new();
    scan(
        input(&root, &[EmptyDirectory]),
        |record| {
            if record.candidate.entry.path == "a" {
                fs::remove_dir(root.join("b"))?;
                symlink("a", root.join("b"))?;
            }
            records.push(record);
            Ok(())
        },
        || Ok(()),
    )?;
    assert_eq!(find(&records, "a").candidate.status, Pending);
    assert_eq!(find(&records, "b").candidate.status, ScanIssue);
    assert_eq!(find(&records, "c").candidate.status, Pending);
    assert_eq!(find(&records, "").candidate.status, ScanIssue);
    assert!(find(&records, "b").stamp.is_none());
    Ok(())
}

#[test]
fn busy_files_allow_independent_work_and_never_prove_empty() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("a"))?;
    fs::create_dir(root.join("b"))?;
    fs::write(root.join("a/busy.lrc"), b"")?;
    let file = fs::File::open(root.join("a/busy.lrc"))?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    let options = [EmptySidecarLyrics, EmptyDirectory];
    let activity = Activity::default();
    let job_id = "cleanup";
    let mut job = input(&root, &options);
    job.live_activity = Some((activity.clone(), job_id.into()));
    let mut records = Vec::new();
    scan(
        job,
        |record| {
            if record.candidate.entry.path == "b" {
                assert_eq!(activity.observed_wait_count(job_id), 1);
            }
            records.push(record);
            Ok(())
        },
        || Ok(()),
    )?;
    assert_eq!(activity.observed_wait_count(job_id), 0);
    assert_eq!(records[0].candidate.entry.path, "b");
    let busy = find(&records, "a/busy.lrc");
    assert!(busy.candidate.categories.is_empty());
    assert_eq!(busy.candidate.status, ScanIssue);
    assert_eq!(busy.candidate.findings[0].kind, Busy);
    assert_eq!(busy.candidate.findings[0].detail, None);
    assert_eq!(records.len(), 2);

    let mut file = Some(file);
    let mut records = Vec::new();
    let mut job = input(&root, &options);
    job.live_activity = Some((activity.clone(), job_id.into()));
    scan(
        job,
        |record| {
            if record.candidate.entry.path == "b" {
                assert_eq!(activity.observed_wait_count(job_id), 1);
                drop(file.take());
            }
            records.push(record);
            Ok(())
        },
        || Ok(()),
    )?;
    assert_eq!(activity.observed_wait_count(job_id), 0);
    assert_eq!(records[0].candidate.entry.path, "b");
    assert_eq!(
        find(&records, "a/busy.lrc").candidate.categories,
        [EmptySidecarLyrics]
    );
    Ok(())
}

#[test]
fn busy_ancestor_audio_sheet_does_not_report_a_wait_outside_selection() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("album/chosen"))?;
    fs::write(
        root.join("album/album.cue"),
        b"FILE \"gone.wav\" WAVE\n  TRACK 01 AUDIO\n",
    )?;
    fs::write(root.join("album/chosen/.DS_Store"), b"clutter")?;
    let sheet = fs::File::open(root.join("album/album.cue"))?;
    flock(&sheet, FlockOperation::NonBlockingLockExclusive)?;

    let activity = Activity::default();
    let job_id = "scoped-cleanup";
    let mut job = input(&root, &[SystemClutter]);
    job.directory = "album/chosen".into();
    job.live_activity = Some((activity.clone(), job_id.into()));
    let mut records = Vec::new();
    scan(
        job,
        |record| {
            records.push(record);
            Ok(())
        },
        || {
            assert_eq!(activity.observed_wait_count(job_id), 0);
            Ok(())
        },
    )?;
    let record = find(&records, "album/chosen");
    assert_eq!(record.candidate.status, NeedsConfirmation);
    assert_eq!(record.candidate.findings[0].kind, ProtectedDirectory);
    Ok(())
}

#[test]
fn cancellation_retains_delivered_results_and_checks_before_a_group_is_emitted() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("a"))?;
    fs::create_dir_all(root.join("z/empty"))?;
    fs::write(root.join("z/cover.jpg"), b"cover")?;
    fs::write(root.join("z/.DS_Store"), b"clutter")?;
    let cancel = Cell::new(false);
    let mut retained = Vec::new();
    let result = scan(
        input(&root, &CleanupCategory::ALL),
        |record| {
            retained.push(record);
            cancel.set(true);
            Ok(())
        },
        || {
            ensure!(!cancel.get(), "test cancellation");
            Ok(())
        },
    );
    assert_eq!(result.unwrap_err().to_string(), "test cancellation");
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].candidate.entry.path, "a");
    Ok(())
}

#[test]
fn automatic_empty_ancestors_require_every_exact_child_to_be_authorized() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    for folder in ["ready/child", "mixed", "weak", "configured"] {
        fs::create_dir_all(root.join(folder))?;
        fs::write(root.join(folder).join(".DS_Store"), b"clutter")?;
    }
    fs::write(root.join("mixed/receipt.txt"), b"keep")?;
    fs::write(root.join("weak/cover.jpg"), b"cover")?;

    let mut job = input(
        &root,
        &[EmptyDirectory, SystemClutter, OrphanAlbumAttachments],
    );
    job.options.auto_clean = vec![EmptyDirectory, SystemClutter];
    job.protected_dirs.push("configured".into());
    let records = collect(job)?;
    for (directory, child) in [
        ("ready", "ready/child"),
        ("ready/child", "ready/child/.DS_Store"),
    ] {
        let dir = find(&records, directory);
        let expected = find(&records, child);
        let proof = super::ScanProof::decode(dir.stamp.as_deref().expect("directory proof"))
            .expect("encoded scan proof");
        assert_eq!(dir.candidate.categories, [EmptyDirectory]);
        assert_eq!(dir.candidate.member_count, 0);
        assert_eq!(proof.dependencies.len(), 1);
        assert_eq!(proof.dependencies[0].path, child);
        assert_eq!(
            proof.dependencies[0].stamp,
            super::exact_stamp(expected.stamp.as_deref().expect("child proof"))
        );
    }
    assert!(
        !records
            .iter()
            .any(|record| record.candidate.entry.path == "mixed"
                || record.candidate.entry.path == "configured")
    );
    assert_eq!(find(&records, "weak").candidate.status, NeedsConfirmation);
    Ok(())
}

#[test]
fn live_album_probe_detects_a_newly_protected_ancestor() -> Result<()> {
    use crate::{application::queued, domain::jobs::JobKind};

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("album/ordinary"))?;
    fs::write(root.join("album/ordinary/.DS_Store"), b"clutter")?;
    let evidence = RecoveryEvidence::default();
    let path = "album/ordinary/.DS_Store";
    let job =
        queued(JobKind::CleanupScan, "album".into())?.with_file_event(FileScope::Tree, &["album"]);
    let inspect = || {
        protected_album_now(
            &root,
            &AlbumScope {
                directory: job.directory.clone(),
                event_directories: Some((
                    FileScope::Tree,
                    Arc::new(job.automation_directory_ignore()),
                )),
                confirmed: None,
            },
            path,
            &evidence,
            super::super::cleanup_ignore(&job, Arc::new(root.clone())),
            None,
        )
    };
    assert_eq!(inspect()?, None);
    fs::write(root.join("album/cover.jpg"), b"cover")?;
    assert_eq!(inspect()?, Some("album".into()));
    fs::write(root.join("album/single.flac"), b"audio entry")?;
    assert_eq!(inspect()?, None);
    Ok(())
}
