use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
};

use rustix::fs::{FlockOperation, flock};
use tempfile::TempDir;

use super::{files::OUTPUT, *};
use crate::infrastructure::filesystem::activity::MoveBusy;

fn root() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

fn put(root: &Path, path: &str, bytes: &[u8]) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn mapping(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(from, to)| (from.into(), to.into()))
        .collect()
}

fn plan(
    root: &Path,
    source: &str,
    target_parent: &str,
    paths: &BTreeMap<String, String>,
    update: bool,
) -> Box<Intent> {
    let capture = capture(root, source).unwrap();
    let Preparation::Ready(intent) = prepare(root, &capture, target_parent, paths, update).unwrap()
    else {
        panic!("expected a CUE plan");
    };
    intent
}

fn checkpoint(step: Step) -> Box<Intent> {
    let Step::Checkpoint(intent) = step else {
        panic!("expected a checkpoint");
    };
    serde_json::from_slice(&serde_json::to_vec(&intent).unwrap()).unwrap()
}

fn done(step: Step) -> AttachmentResult {
    let Step::Done(result) = step else {
        panic!("expected a completed CUE");
    };
    result
}

fn finish(root: &Path, mut intent: Box<Intent>, published_only: bool) -> AttachmentResult {
    for _ in 0..8 {
        match advance(root, &intent, published_only).unwrap() {
            Step::Checkpoint(next) => intent = next,
            Step::Done(result) => return result,
            Step::Pending(result) => panic!("unexpected pending CUE {result:?}"),
        }
    }
    panic!("CUE did not finish")
}

#[test]
fn discovery_is_adjacent_sorted_and_never_follows_symlinks() {
    let (_dir, root) = root();
    put(&root, "A/z.CUE", b"z");
    put(&root, "A/a.cue", b"a");
    put(&root, "A/hidden/c.cue", b"hidden");
    put(&root, "B/b.cue", b"b");
    symlink(root.join("B/b.cue"), root.join("A/c.cue")).unwrap();
    symlink(root.join("B"), root.join("link")).unwrap();
    assert_eq!(
        discover(
            &root,
            &["B/song.wav".into(), "A/1.wav".into(), "A/2.wav".into()]
        )
        .unwrap(),
        ["A/a.cue", "A/z.CUE", "B/b.cue"],
    );
    assert!(discover_directory(&root, "link").is_err());
    assert!(capture(&root, "A/c.cue").is_err());
    assert!(capture(&root, "../B/b.cue").is_err());
}

#[test]
fn multi_file_rewrite_preserves_bom_crlf_spacing_and_backslashes() {
    let (_dir, root) = root();
    let original = b"\xef\xbb\xbfREM COMMENT outside the references\r\n\tFiLe\t\"CD 1\\Original Name.wav\"  WAVE\r\n  TRACK 01 AUDIO\r\nFILE ../Old/CD2/a.wav WAVE\r\n    INDEX 01 00:00:00";
    put(&root, "Old/discs.CUE", original);
    fs::create_dir(root.join("New")).unwrap();
    let captured = capture(&root, "Old/discs.CUE").unwrap();
    assert_eq!(
        captured.identity(),
        &super::super::identity(&root, "Old/discs.CUE").unwrap()
    );
    assert_eq!(
        captured.references().unwrap(),
        ["Old/CD 1/Original Name.wav", "Old/CD2/a.wav"]
    );
    // No audio files or CUE-referenced directories exist in the fixture.
    let paths = mapping(&[
        ("Old/CD 1/Original Name.wav", "New/Disc One/New (2).wav"),
        ("Old/CD2/a.wav", "Another/Disc Two/b.wav"),
    ]);
    let intent = plan(&root, "Old/discs.CUE", "New", &paths, true);
    let result = finish(&root, intent, false);
    assert_eq!(result.action, AttachmentAction::Moved);
    assert!(!root.join("Old/discs.CUE").exists());
    assert_eq!(
        fs::read(root.join("New/discs.CUE")).unwrap(),
        b"\xef\xbb\xbfREM COMMENT outside the references\r\n\tFiLe\t\"Disc One\\New (2).wav\"  WAVE\r\n  TRACK 01 AUDIO\r\nFILE \"../Another/Disc Two/b.wav\" WAVE\r\n    INDEX 01 00:00:00"
    );
}

#[test]
fn unchanged_relative_relationship_keeps_original_bytes() {
    let (_dir, root) = root();
    let raw = b"\xef\xbb\xbfFILE \"./CD1\\song.wav\" WAVE\r\n\tREM exact bytes\n";
    put(&root, "A/album.cue", raw);
    fs::create_dir(root.join("B")).unwrap();
    let paths = mapping(&[("A/CD1/song.wav", "B/CD1/song.wav")]);
    let result = finish(&root, plan(&root, "A/album.cue", "B", &paths, true), false);
    assert_eq!(result.action, AttachmentAction::Moved);
    assert_eq!(fs::read(root.join("B/album.cue")).unwrap(), raw);
    assert!(!root.join("A/album.cue").exists());
}

fn utf16(text: &str, little_endian: bool) -> Vec<u8> {
    let (bom, bytes) = if little_endian {
        ([0xff, 0xfe], u16::to_le_bytes as fn(u16) -> [u8; 2])
    } else {
        ([0xfe, 0xff], u16::to_be_bytes as fn(u16) -> [u8; 2])
    };
    bom.into_iter()
        .chain(text.encode_utf16().flat_map(bytes))
        .collect()
}

#[test]
fn utf16_boms_and_legacy_encoding_use_exact_mapping() {
    for little_endian in [true, false] {
        let raw = utf16(
            "TITLE \"专辑\"\r\nFILE \"原名.wav\" WAVE\r\n",
            little_endian,
        );
        assert_eq!(
            text::rewrite(&raw, "A", "B", &mapping(&[("A/原名.wav", "B/曲名.wav")])).unwrap(),
            utf16(
                "TITLE \"专辑\"\r\nFILE \"曲名.wav\" WAVE\r\n",
                little_endian
            )
        );
    }
    assert_eq!(
        text::rewrite(
            b"TITLE \"Caf\xe9\"\r\nFILE \"caf\xe9.wav\" WAVE\r\n",
            "A",
            "B",
            &mapping(&[("A/café.wav", "B/hôtel.wav")])
        )
        .unwrap(),
        b"TITLE \"Caf\xe9\"\r\nFILE \"h\xf4tel.wav\" WAVE\r\n"
    );
}

#[test]
fn audio_inspection_retains_safe_references_when_another_file_is_unsafe() {
    for bad_reference in ["/elsewhere/outside.wav", "../../outside.wav"] {
        let sheet = format!(
            "FILE \"gone.wav\" WAVE\r\n  TRACK 01 AUDIO\r\n\
             FILE \"{bad_reference}\" WAVE\r\n  TRACK 02 AUDIO\r\n\
             FILE \"gone again.wav\" WAVE\r\n  TRACK 03 AUDIO\r\n"
        );
        let inspected = inspect_audio(sheet.as_bytes(), "album").unwrap();
        assert_eq!(
            inspected.references,
            ["album/gone.wav", "album/gone again.wav"]
        );
        assert_eq!(
            inspected.issue.as_deref(),
            Some("CUE FILE on line 3 has an unsafe or invalid reference"),
        );
        assert!(text::references(sheet.as_bytes(), "album").is_err());
    }
}

#[test]
fn audio_inspection_keeps_ambiguous_references_and_malformed_files_for_review() {
    let legacy = b"FILE \"\xa4\x40.wav\" WAVE\n  TRACK 01 AUDIO\n";
    let inspected = inspect_audio(legacy, "album").unwrap();
    assert_eq!(
        inspected.issue.as_deref(),
        Some("Ambiguous CUE encoding or FILE references")
    );
    assert!(inspected.references.is_empty());

    let malformed = b"FILE \"gone.wav\" WAVE\n  TRACK 01 AUDIO\nFILE \"no closing quote\n";
    let inspected = inspect_audio(malformed, "album").unwrap();
    assert_eq!(inspected.references, ["album/gone.wav"]);
    assert_eq!(
        inspected.issue.as_deref(),
        Some("CUE FILE on line 3 cannot be parsed")
    );
    assert!(inspect_audio(b"TRACK 01 AUDIO\n", "album").is_none());
}

#[test]
fn malformed_unsafe_or_unmapped_references_leave_whole_cue() {
    let (_dir, root) = root();
    fs::create_dir(root.join("B")).unwrap();
    for (bytes, expected) in [
        ("FILE \"../../outside.wav\" WAVE\n", "escapes"),
        ("FILE \"C:\\a.wav\" WAVE\n", "Unsafe"),
        ("FILE \"\\\\remote\\a.wav\" WAVE\n", "Unsafe"),
        ("FILE via-link/../a.wav WAVE\n", "Ambiguous"),
        ("FILE \"a.wav WAVE\n", "Malformed"),
        (
            "FILE a.wav WAVE\nFILE b.wav WAVE\n",
            "No confirmed final path",
        ),
        ("REM no references\r\n", "no FILE"),
    ] {
        put(&root, "A/song.cue", bytes.as_bytes());
        let capture = capture(&root, "A/song.cue").unwrap();
        let Preparation::Done(result) = prepare(
            &root,
            &capture,
            "B",
            &mapping(&[("A/a.wav", "B/renamed.wav")]),
            true,
        )
        .unwrap() else {
            panic!("unsafe CUE planned");
        };
        assert_eq!(result.action, AttachmentAction::Retained);
        assert_eq!(result.target, "A/song.cue");
        assert!(
            result.message.as_ref().unwrap().contains(expected),
            "{bytes:?}: {result:?}"
        );
        assert_eq!(fs::read(root.join("A/song.cue")).unwrap(), bytes.as_bytes());
        assert!(fs::read_dir(root.join("B")).unwrap().next().is_none());
    }
}

#[test]
fn disabled_update_always_keeps_both_cues_even_if_identical_or_invalid() {
    let (_dir, root) = root();
    let raw = b"\xff\0CUE not parseable";
    put(&root, "A/sheet.CUE", raw);
    put(&root, "B/sheet.CUE", raw);
    let target_ino = fs::metadata(root.join("B/sheet.CUE")).unwrap().ino();
    put(&root, "B/sheet (2).cue", b"second");
    let intent = plan(&root, "A/sheet.CUE", "B", &BTreeMap::new(), false);
    assert_eq!(intent.target_path(), "B/sheet (3).CUE");
    let result = finish(&root, intent, false);
    assert_eq!(result.action, AttachmentAction::Renamed);
    assert_eq!(fs::read(root.join("B/sheet (3).CUE")).unwrap(), raw);
    assert_eq!(fs::read(root.join("B/sheet.CUE")).unwrap(), raw);
    assert_eq!(
        fs::metadata(root.join("B/sheet.CUE")).unwrap().ino(),
        target_ino
    );
    assert_eq!(fs::read(root.join("B/sheet (2).cue")).unwrap(), b"second");
}

#[test]
fn late_target_occupant_replans_without_removing_old_source_or_foreign() {
    let (_dir, root) = root();
    let raw = b"FILE a.wav WAVE\n";
    put(&root, "A/sheet.cue", raw);
    fs::create_dir(root.join("B")).unwrap();
    let original = plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false);
    let ready = checkpoint(advance(&root, &original, false).unwrap());
    put(&root, "B/sheet.cue", raw);
    let foreign = fs::metadata(root.join("B/sheet.cue")).unwrap().ino();
    let retargeted = checkpoint(advance(&root, &ready, false).unwrap());
    assert_eq!(retargeted.target_path(), "B/sheet (2).cue");
    assert!(root.join("A/sheet.cue").exists());
    assert!(!root.join(retargeted.target_path()).exists());
    assert_eq!(
        finish(&root, retargeted, false).action,
        AttachmentAction::Renamed
    );
    assert_eq!(
        fs::metadata(root.join("B/sheet.cue")).unwrap().ino(),
        foreign
    );
    assert_eq!(fs::read(root.join("B/sheet (2).cue")).unwrap(), raw);
}

#[test]
fn in_place_checkpoint_recovers_exchange_and_lost_cleanup_ack() {
    let (_dir, root) = root();
    let original = b"FILE a.wav WAVE\r\nREM keep\r\n";
    put(&root, "A/sheet.cue", original);
    let planned = plan(
        &root,
        "A/sheet.cue",
        "A",
        &mapping(&[("A/a.wav", "A/renamed title.wav")]),
        true,
    );
    assert!(matches!(
        advance(&root, &planned, true).unwrap(),
        Step::Pending(_)
    ));
    let ready = checkpoint(advance(&root, &planned, false).unwrap());
    assert!(matches!(
        advance(&root, &ready, true).unwrap(),
        Step::Pending(_)
    ));
    assert_eq!(fs::read(root.join("A/sheet.cue")).unwrap(), original);
    let activity = ready.activity(&root).unwrap();
    let _lost = checkpoint(advance(&root, &ready, false).unwrap());
    let changes = activity.confirmed(&root, &ready).unwrap();
    assert!(changes.iter().any(|change| change.path == "A/sheet.cue"
        && change.before.is_some()
        && change.after.is_some()
        && change.before != change.after));
    let updated = b"FILE \"renamed title.wav\" WAVE\r\nREM keep\r\n";
    assert_eq!(fs::read(root.join("A/sheet.cue")).unwrap(), updated);
    let output_inode = fs::metadata(root.join("A/sheet.cue")).unwrap().ino();
    let published = checkpoint(advance(&root, &ready, true).unwrap());
    let retired = checkpoint(advance(&root, &published, true).unwrap());
    for replay in 0..2 {
        assert_eq!(
            done(advance(&root, &retired, true).unwrap()).action,
            AttachmentAction::Updated,
            "{replay}"
        );
        assert_eq!(
            fs::metadata(root.join("A/sheet.cue")).unwrap().ino(),
            output_inode
        );
        assert_eq!(fs::read_dir(root.join("A")).unwrap().count(), 1);
    }
}

#[test]
fn moved_checkpoint_replays_publication_retirement_and_preserves_reimport() {
    let (_dir, root) = root();
    let original = b"FILE a.wav WAVE\n";
    put(&root, "A/sheet.cue", original);
    fs::create_dir(root.join("B")).unwrap();
    let ready = checkpoint(
        advance(
            &root,
            &plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false),
            false,
        )
        .unwrap(),
    );
    let _lost_published = checkpoint(advance(&root, &ready, false).unwrap());
    let published = checkpoint(advance(&root, &ready, true).unwrap());
    assert!(root.join("A/sheet.cue").exists());
    let output_inode = fs::metadata(root.join("B/sheet.cue")).unwrap().ino();
    let activity = published.activity(&root).unwrap();
    let _lost_retirement = checkpoint(advance(&root, &published, false).unwrap());
    let changes = activity.confirmed(&root, &published).unwrap();
    assert!(changes.iter().any(|change| change.path == "A/sheet.cue"
        && change.before.is_some()
        && change.after.is_none()));
    put(&root, "A/sheet.cue", b"new import");
    let retired = checkpoint(advance(&root, &published, true).unwrap());
    assert_eq!(finish(&root, retired, true).action, AttachmentAction::Moved);
    assert_eq!(fs::read(root.join("A/sheet.cue")).unwrap(), b"new import");
    assert_eq!(fs::read(root.join("B/sheet.cue")).unwrap(), original);
    assert_eq!(
        fs::metadata(root.join("B/sheet.cue")).unwrap().ino(),
        output_inode
    );
    assert_eq!(fs::read_dir(root.join("A")).unwrap().count(), 1);
}

#[test]
fn replaced_published_destination_prevents_original_removal() {
    let (_dir, root) = root();
    put(&root, "A/sheet.cue", b"FILE a.wav WAVE\n");
    fs::create_dir(root.join("B")).unwrap();
    let ready = checkpoint(
        advance(
            &root,
            &plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false),
            false,
        )
        .unwrap(),
    );
    let published = checkpoint(advance(&root, &ready, false).unwrap());
    fs::remove_file(root.join("B/sheet.cue")).unwrap();
    put(&root, "B/sheet.cue", b"FILE a.wav WAVE\n");
    assert!(matches!(
        advance(&root, &published, true).unwrap(),
        Step::Pending(_)
    ));
    assert!(root.join("A/sheet.cue").exists());
}

#[test]
fn changed_capture_and_file_locks_are_checked_before_publication() {
    let (_dir, root) = root();
    put(&root, "A/sheet.cue", b"FILE a.wav WAVE\n");
    fs::create_dir(root.join("B")).unwrap();
    let captured = capture(&root, "A/sheet.cue").unwrap();
    fs::rename(root.join("A/sheet.cue"), root.join("A/saved.cue")).unwrap();
    put(&root, "A/sheet.cue", b"FILE a.wav WAVE\n");
    let Preparation::Done(retained) =
        prepare(&root, &captured, "B", &BTreeMap::new(), false).unwrap()
    else {
        panic!("foreign file was accepted");
    };
    assert_eq!(retained.action, AttachmentAction::Retained);
    let intent = plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false);
    let locked = File::open(root.join("A/sheet.cue")).unwrap();
    flock(&locked, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert!(
        advance(&root, &intent, false)
            .err()
            .unwrap()
            .is::<MoveBusy>()
    );
    assert!(!root.join("B/sheet.cue").exists());
    flock(&locked, FlockOperation::Unlock).unwrap();
    let ready = checkpoint(advance(&root, &intent, false).unwrap());
    put(&root, "A/sheet.cue", b"FILE b.wav WAVE\n");
    assert!(matches!(
        advance(&root, &ready, false).unwrap(),
        Step::Pending(_)
    ));
    assert!(!root.join("B/sheet.cue").exists());
}

#[test]
fn replaced_stage_and_ancestor_are_refused() {
    let (_dir, root) = root();
    put(&root, "A/sheet.cue", b"FILE a.wav WAVE\n");
    fs::create_dir(root.join("B")).unwrap();
    let ready = checkpoint(
        advance(
            &root,
            &plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false),
            false,
        )
        .unwrap(),
    );
    let stage = fs::read_dir(root.join("A"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    fs::rename(&stage, stage.with_extension("old")).unwrap();
    put(
        &root,
        stage
            .strip_prefix(&root)
            .unwrap()
            .join(OUTPUT)
            .to_str()
            .unwrap(),
        b"foreign",
    );
    assert!(advance(&root, &ready, false).is_err());
    assert_eq!(fs::read(stage.join(OUTPUT)).unwrap(), b"foreign");
    fs::rename(root.join("B"), root.join("old B")).unwrap();
    symlink(root.join("old B"), root.join("B")).unwrap();
    assert!(matches!(
        advance(&root, &ready, false).unwrap(),
        Step::Pending(_)
    ));
    assert!(!root.join("old B/sheet.cue").exists());
    assert!(root.join("A/sheet.cue").exists());
}

#[test]
fn resolves_nested_cue_directories_with_actual_spelling_and_activity() {
    let (_dir, root) = root();
    put(&root, "Source/sheet.cue", b"FILE a.wav WAVE\n");
    fs::create_dir_all(root.join("Album/Disc 1")).unwrap();
    let mut changes = Vec::new();
    let actual = resolve_parent(
        &root,
        "album",
        "disc 1/Scans/Cue",
        &mut |path, before, after| {
            changes.push((path.to_owned(), before, after));
        },
    )
    .unwrap();
    assert_eq!(actual, "Album/Disc 1/Scans/Cue");
    assert_eq!(changes.len(), 4);
    assert!(
        changes
            .iter()
            .any(|(path, before, after)| path == &actual && before.is_none() && after.is_some())
    );
    let intent = plan(
        &root,
        "Source/sheet.cue",
        "album/disc 1/scans/cue",
        &BTreeMap::new(),
        false,
    );
    assert_eq!(intent.target_path(), "Album/Disc 1/Scans/Cue/sheet.cue");
    assert_eq!(finish(&root, intent, false).action, AttachmentAction::Moved);

    symlink(root.join("Album/Disc 1"), root.join("Album/bad")).unwrap();
    assert!(resolve_parent(&root, "Album", "bad/Child", &mut |_, _, _| {}).is_err());
    assert!(resolve_parent(&root, "Album", "../escape", &mut |_, _, _| {}).is_err());
    assert!(!root.join("Album/Disc 1/Child").exists());
}

#[test]
fn lost_staging_checkpoint_leaves_opaque_stage_unclaimed() {
    let (_dir, root) = root();
    let raw = b"FILE a.wav WAVE\n";
    put(&root, "A/sheet.cue", raw);
    fs::create_dir(root.join("B")).unwrap();
    let planned = plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false);
    let _lost_stage = checkpoint(advance(&root, &planned, false).unwrap());
    let stage = fs::read_dir(root.join("A"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    assert!(crate::infrastructure::monitor::is_staging_path(
        stage.strip_prefix(&root).unwrap().to_str().unwrap()
    ));
    assert!(matches!(
        advance(&root, &planned, true).unwrap(),
        Step::Pending(_)
    ));
    assert!(!root.join("B/sheet.cue").exists());
    assert_eq!(
        finish(&root, planned, false).action,
        AttachmentAction::Moved
    );
    assert_eq!(fs::read(stage.join(OUTPUT)).unwrap(), raw);
    assert_eq!(fs::read(root.join("B/sheet.cue")).unwrap(), raw);
    assert_eq!(fs::read_dir(root.join("B")).unwrap().count(), 1);
}

#[test]
fn published_receipt_rejects_an_in_place_edit_even_with_same_bytes_and_mtime() {
    let (_dir, root) = root();
    let raw = b"FILE a.wav WAVE\n";
    put(&root, "A/sheet.cue", raw);
    fs::create_dir(root.join("B")).unwrap();
    let ready = checkpoint(
        advance(
            &root,
            &plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false),
            false,
        )
        .unwrap(),
    );
    let published = checkpoint(advance(&root, &ready, false).unwrap());
    let target = root.join("B/sheet.cue");
    let before = fs::metadata(&target).unwrap();
    // Move ctime while restoring the previous bytes and mtime.
    fs::write(&target, raw).unwrap();
    File::open(&target)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    assert_eq!(fs::metadata(&target).unwrap().ino(), before.ino());
    assert!(matches!(
        advance(&root, &published, true).unwrap(),
        Step::Pending(_)
    ));
    assert_eq!(fs::read(root.join("A/sheet.cue")).unwrap(), raw);
}

#[test]
fn disabling_after_staging_recovers_cleanup_and_publishes_original_bytes() {
    let (_dir, root) = root();
    let original = b"\xef\xbb\xbfFILE a.wav WAVE\r\nREM keep\r\n";
    put(&root, "A/sheet.cue", original);
    put(&root, "B/sheet.cue", b"existing sheet");
    let paths = mapping(&[("A/a.wav", "B/a (2).wav")]);
    let planned = plan(&root, "A/sheet.cue", "B", &paths, true);
    let ready = checkpoint(advance(&root, &planned, false).unwrap());
    let stage = fs::read_dir(root.join("A"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    assert_eq!(
        fs::read(stage.join(OUTPUT)).unwrap(),
        b"\xef\xbb\xbfFILE \"a (2).wav\" WAVE\r\nREM keep\r\n"
    );
    let locked = File::open(root.join("A/sheet.cue")).unwrap();
    flock(&locked, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert!(reconsider(&root, &ready, &paths, true).unwrap().is_none());
    assert!(
        reconsider(&root, &ready, &paths, false)
            .err()
            .unwrap()
            .is::<MoveBusy>()
    );
    flock(&locked, FlockOperation::Unlock).unwrap();
    let replacement = checkpoint(Step::Checkpoint(
        reconsider(&root, &ready, &paths, false).unwrap().unwrap(),
    ));
    assert_eq!(replacement.target_path(), "B/sheet (2).cue");
    assert!(stage.join(OUTPUT).exists());
    assert!(!root.join(replacement.target_path()).exists());
    assert!(matches!(
        advance(&root, &replacement, true).unwrap(),
        Step::Pending(_)
    ));
    assert!(stage.join(OUTPUT).exists());

    let evidence = replacement.activity(&root).unwrap();
    let _lost = checkpoint(advance(&root, &replacement, false).unwrap());
    let changes = evidence.confirmed(&root, &replacement).unwrap();
    assert!(changes.iter().any(|change| change.path == "A"));
    assert!(!stage.exists());
    assert_eq!(fs::read(root.join("A/sheet.cue")).unwrap(), original);
    let recovered = checkpoint(advance(&root, &replacement, false).unwrap());
    assert!(
        reconsider(&root, &recovered, &paths, false)
            .unwrap()
            .is_none()
    );

    put(&root, "B/sheet (2).cue", b"arrived during recovery");
    let result = finish(&root, recovered, false);
    assert_eq!(result.action, AttachmentAction::Renamed);
    assert_eq!(result.target, "B/sheet (3).cue");
    assert_eq!(fs::read(root.join("B/sheet (3).cue")).unwrap(), original);
    assert_eq!(
        fs::read(root.join("B/sheet.cue")).unwrap(),
        b"existing sheet"
    );
    assert_eq!(
        fs::read(root.join("B/sheet (2).cue")).unwrap(),
        b"arrived during recovery"
    );
}

#[test]
fn enabling_before_staging_uses_current_confirmed_mapping() {
    let (_dir, root) = root();
    put(&root, "A/sheet.cue", b"FILE a.wav WAVE\n");
    fs::create_dir(root.join("B")).unwrap();
    let planned = plan(&root, "A/sheet.cue", "B", &BTreeMap::new(), false);
    let paths = mapping(&[("A/a.wav", "B/One.wav")]);
    let replacement = checkpoint(Step::Checkpoint(
        reconsider(&root, &planned, &paths, true).unwrap().unwrap(),
    ));
    assert_eq!(replacement.target_path(), planned.target_path());
    assert!(fs::read_dir(root.join("B")).unwrap().next().is_none());
    let result = finish(&root, replacement, false);
    assert_eq!(result.action, AttachmentAction::Moved);
    assert_eq!(
        fs::read(root.join("B/sheet.cue")).unwrap(),
        b"FILE One.wav WAVE\n"
    );
}

#[test]
fn disabling_unpublished_in_place_recovers_after_only_staged_file_was_removed() {
    let (_dir, root) = root();
    let original = b"FILE a.wav WAVE\n";
    put(&root, "A/sheet.cue", original);
    let source = root.join("A/sheet.cue");
    let source_inode = fs::metadata(&source).unwrap().ino();
    let paths = mapping(&[("A/a.wav", "A/One.wav")]);
    let planned = plan(&root, "A/sheet.cue", "A", &paths, true);
    let ready = checkpoint(advance(&root, &planned, false).unwrap());
    let replacement = checkpoint(Step::Checkpoint(
        reconsider(&root, &ready, &paths, false).unwrap().unwrap(),
    ));
    let stage = fs::read_dir(root.join("A"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    fs::remove_file(stage.join(OUTPUT)).unwrap();
    let result = finish(&root, replacement, false);
    assert_eq!(result.action, AttachmentAction::Retained);
    assert!(!stage.exists());
    assert_eq!(fs::read(&source).unwrap(), original);
    assert_eq!(fs::metadata(&source).unwrap().ino(), source_inode);
}

#[test]
fn changed_setting_preserves_publication_even_if_publish_checkpoint_was_lost() {
    for target in ["A", "B"] {
        let (_dir, root) = root();
        put(&root, "A/sheet.cue", b"FILE a.wav WAVE\n");
        fs::create_dir(root.join("B")).unwrap();
        let paths = mapping(&[("A/a.wav", &format!("{target}/One.wav"))]);
        let planned = plan(&root, "A/sheet.cue", target, &paths, true);
        let ready = checkpoint(advance(&root, &planned, false).unwrap());
        let published = checkpoint(advance(&root, &ready, false).unwrap());
        let output = root.join(published.target_path());
        let inode = fs::metadata(&output).unwrap().ino();
        assert!(
            reconsider(&root, &published, &paths, false)
                .unwrap()
                .is_none()
        );
        assert!(reconsider(&root, &ready, &paths, false).unwrap().is_none());
        let result = finish(&root, ready, true);
        assert_eq!(result.target, published.target_path());
        assert_eq!(fs::read(&output).unwrap(), b"FILE One.wav WAVE\n");
        assert_eq!(fs::metadata(&output).unwrap().ino(), inode);
    }
}

#[test]
fn reconsideration_and_stage_cleanup_refuse_replaced_files() {
    let (_dir, root) = root();
    let original = b"FILE a.wav WAVE\n";
    put(&root, "A/sheet.cue", original);
    fs::create_dir(root.join("B")).unwrap();
    let paths = mapping(&[("A/a.wav", "B/One.wav")]);
    let planned = plan(&root, "A/sheet.cue", "B", &paths, true);
    let ready = checkpoint(advance(&root, &planned, false).unwrap());
    let replacement = checkpoint(Step::Checkpoint(
        reconsider(&root, &ready, &paths, false).unwrap().unwrap(),
    ));
    let stage = fs::read_dir(root.join("A"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    fs::rename(stage.join(OUTPUT), stage.join("other")).unwrap();
    fs::write(stage.join(OUTPUT), b"foreign").unwrap();
    assert!(reconsider(&root, &ready, &paths, false).is_err());
    assert!(matches!(
        advance(&root, &replacement, false).unwrap(),
        Step::Pending(_)
    ));
    assert_eq!(fs::read(stage.join(OUTPUT)).unwrap(), b"foreign");
    assert_eq!(fs::read(root.join("A/sheet.cue")).unwrap(), original);
    assert!(!root.join("B/sheet.cue").exists());

    fs::rename(root.join("A/sheet.cue"), root.join("A/moved.cue")).unwrap();
    put(&root, "A/sheet.cue", original);
    assert!(reconsider(&root, &planned, &paths, false).is_err());
    assert!(!root.join("B/sheet.cue").exists());
}
