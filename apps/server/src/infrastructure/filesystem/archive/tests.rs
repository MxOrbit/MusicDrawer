use std::{fs, os::unix::fs::symlink};

use super::*;
use crate::infrastructure::filesystem::identity;

const SOURCE: &str = "in/track.FlAc";
const TARGET: &str = "out/artist/loose/track.FlAc";
const SOURCE_LYRICS: &str = "in/track.LrC";
const TARGET_LYRICS: &str = "out/artist/loose/track.lrc";

fn options() -> ArchiveOptions {
    ArchiveOptions {
        destination: "out".into(),
        directory_template: "artist/loose".into(),
        filename_template: None,
        include_album_tracks: false,
        update_cue: true,
    }
}

fn fixture() -> Result<(tempfile::TempDir, std::path::PathBuf)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("in"))?;
    fs::create_dir(root.join("out"))?;
    fs::write(root.join(SOURCE), b"audio")?;
    fs::write(root.join(SOURCE_LYRICS), b"lyrics")?;
    Ok((temp, root))
}

fn prepare_path(root: &Path, path: &str, options: &ArchiveOptions) -> Result<Decision> {
    prepare(
        root,
        path,
        &Media::default(),
        options,
        &identity(root, path)?,
    )
}

fn plan(root: &Path, options: &ArchiveOptions) -> Result<Intent> {
    let Decision::Move(plan) = prepare_path(root, SOURCE, options)? else {
        anyhow::bail!("expected a move");
    };
    Ok(serde_json::from_slice(&serde_json::to_vec(&plan)?)?)
}

fn done(decision: Decision) -> JobItem {
    match decision {
        Decision::Done(item) => item,
        other => panic!("expected terminal outcome, got {other:?}"),
    }
}

#[test]
fn pre_rendered_path_preserves_archive_checks_and_sidecars() -> Result<()> {
    let (_temp, root) = fixture()?;
    let target = "out/new/release/02 - Track.FlAc";
    let expected = identity(&root, SOURCE)?;
    let prepare = |anchor, target| {
        prepare_target(&root, SOURCE, &Media::default(), anchor, target, &expected)
    };
    assert_eq!(
        done(prepare("in", target)?).reason.as_deref(),
        Some("archive_conflict")
    );
    assert_eq!(
        done(prepare("out", "out/new/track.mp3")?).reason.as_deref(),
        Some("invalid_filename")
    );
    let Decision::Move(plan) = prepare("out", target)? else {
        panic!("expected pre-rendered archive move");
    };
    assert_eq!(plan.source_path(), SOURCE);
    assert_eq!(plan.target_path(), target);
    assert_eq!(plan.output_identity(), &expected);
    assert!(!root.join("out/new").exists());

    let plan = serde_json::from_slice(&serde_json::to_vec(&plan)?)?;
    assert_eq!(apply(&root, &plan)?.actual_path, target);
    assert_eq!(fs::read(root.join(target))?, b"audio");
    assert_eq!(
        fs::read(root.join("out/new/release/02 - Track.lrc"))?,
        b"lyrics"
    );
    assert!(!root.join(SOURCE_LYRICS).exists());
    assert_eq!(apply(&root, &plan)?.status, ItemStatus::Updated);
    Ok(())
}

#[test]
fn creates_generated_directories_after_prepare_and_replays_either_partial_pair() -> Result<()> {
    for partial in [None, Some("track.FlAc"), Some("track.lrc")] {
        let (_temp, root) = fixture()?;
        let plan = plan(&root, &options())?;
        let dest = root.join("out/artist/loose");
        assert!(!root.join("out/artist").exists());
        if let Some(name) = partial {
            fs::create_dir_all(&dest)?;
            let source = if name == "track.lrc" {
                "in/track.LrC"
            } else {
                SOURCE
            };
            fs::rename(root.join(source), dest.join(name))?;
        }
        for _ in 0..2 {
            let item = apply(&root, &plan)?;
            assert_eq!(item.status, ItemStatus::Updated);
            assert_eq!(item.path, SOURCE);
            assert_eq!(item.actual_path, TARGET);
            assert_eq!(fs::read(root.join(TARGET))?, b"audio");
            assert_eq!(fs::read(dest.join("track.lrc"))?, b"lyrics");
            assert!(!root.join(SOURCE).exists());
            assert!(!root.join("in/track.LrC").exists());
        }
        assert_eq!(
            done(prepare_path(&root, TARGET, &options())?).status,
            ItemStatus::Unchanged
        );
    }
    Ok(())
}

#[test]
fn refuses_replaced_existing_prefix_and_symlink_in_generated_suffix() -> Result<()> {
    let (_temp, root) = fixture()?;
    let outside = tempfile::tempdir()?;
    fs::create_dir(root.join("out/artist"))?;
    let intent = plan(&root, &options())?;
    fs::rename(root.join("out/artist"), root.join("saved"))?;
    fs::create_dir(root.join("out/artist"))?;
    let blocked = apply(&root, &intent)?;
    assert_eq!(blocked.reason.as_deref(), Some("archive_conflict"));
    assert_eq!(blocked.actual_path, SOURCE);
    assert!(!root.join("out/artist/loose").exists());
    fs::remove_dir(root.join("out/artist"))?;
    fs::rename(root.join("saved"), root.join("out/artist"))?;
    symlink(outside.path(), root.join("out/artist/loose"))?;
    assert_eq!(
        apply(&root, &intent)?.reason.as_deref(),
        Some("archive_conflict")
    );
    assert_eq!(
        done(prepare_path(&root, SOURCE, &options())?)
            .reason
            .as_deref(),
        Some("archive_conflict")
    );
    assert_eq!(outside.path().read_dir()?.count(), 0);
    assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
    Ok(())
}

#[test]
fn rejects_invalid_sources_missing_base_and_tampered_intents() -> Result<()> {
    let (_temp, root) = fixture()?;
    let expected = identity(&root, SOURCE)?;
    let intent = plan(&root, &options())?;
    symlink("track.FlAc", root.join("in/link.flac"))?;
    for path in ["in/link.flac", "in/../in/track.FlAc", "/in/track.FlAc"] {
        let result = done(prepare(
            &root,
            path,
            &Media::default(),
            &options(),
            &expected,
        )?);
        assert!(result.actual_path.is_empty());
        assert_eq!(result.reason.as_deref(), Some("archive_conflict"));
    }
    let missing = ArchiveOptions {
        destination: "missing".into(),
        ..options()
    };
    assert_eq!(
        done(prepare_path(&root, SOURCE, &missing)?)
            .reason
            .as_deref(),
        Some("archive_conflict")
    );
    assert!(!root.join("missing").exists());
    let mut corrupt = serde_json::to_value(&intent)?;
    corrupt["parent"] = "out/../in".into();
    assert!(apply(&root, &serde_json::from_value(corrupt)?).is_err());
    fs::rename(root.join(SOURCE), root.join("in/saved"))?;
    fs::write(root.join(SOURCE), b"replacement")?;
    let result = apply(&root, &intent)?;
    assert!(result.actual_path.is_empty());
    assert_eq!(result.reason.as_deref(), Some("archive_conflict"));
    assert!(!root.join("out/artist").exists());
    assert_eq!(fs::read(root.join(SOURCE))?, b"replacement");
    Ok(())
}

#[test]
fn collisions_before_either_move_report_the_source_audio_path() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = plan(&root, &options())?;
    let dest = root.join("out/artist/loose");
    fs::create_dir_all(&dest)?;
    for name in ["track.FlAc", "track.lrc", "track.lrC"] {
        symlink("missing", dest.join(name))?;
        let planned = done(prepare_path(&root, SOURCE, &options())?);
        let blocked = apply(&root, &intent)?;
        for item in [planned, blocked] {
            assert_eq!(item.status, ItemStatus::Skipped, "{name}");
            assert_eq!(item.reason.as_deref(), Some("destination_exists"), "{name}");
            assert_eq!(item.actual_path, SOURCE, "{name}");
        }
        assert_eq!(fs::read_link(dest.join(name))?, Path::new("missing"));
        assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
        assert_eq!(fs::read(root.join(SOURCE_LYRICS))?, b"lyrics");
        fs::remove_file(dest.join(name))?;
    }
    Ok(())
}

#[test]
fn collisions_after_either_move_report_the_observed_audio_path() -> Result<()> {
    for (audio_moved, collision) in [
        (true, "track.lrc"),
        (true, "track.lrC"),
        (false, "track.FlAc"),
    ] {
        let (_temp, root) = fixture()?;
        let intent = plan(&root, &options())?;
        let dest = root.join("out/artist/loose");
        fs::create_dir_all(&dest)?;
        let (audio, lyrics) = if audio_moved {
            fs::rename(root.join(SOURCE), root.join(TARGET))?;
            (TARGET, SOURCE_LYRICS)
        } else {
            fs::rename(root.join(SOURCE_LYRICS), root.join(TARGET_LYRICS))?;
            (SOURCE, TARGET_LYRICS)
        };
        let collision = dest.join(collision);
        fs::write(&collision, b"existing")?;
        let blocked = apply(&root, &intent)?;
        assert_eq!(blocked.status, ItemStatus::Failed);
        assert_eq!(blocked.reason.as_deref(), Some("archive_incomplete"));
        assert_eq!(blocked.actual_path, audio);
        assert_eq!(fs::read(root.join(audio))?, b"audio");
        assert_eq!(fs::read(root.join(lyrics))?, b"lyrics");
        assert_eq!(fs::read(&collision)?, b"existing");

        fs::remove_file(collision)?;
        let recovered = apply(&root, &intent)?;
        assert_eq!(recovered.status, ItemStatus::Updated);
        assert_eq!(recovered.actual_path, TARGET);
        assert_eq!(fs::read(root.join(TARGET))?, b"audio");
        assert_eq!(fs::read(root.join(TARGET_LYRICS))?, b"lyrics");
        assert!(!root.join(SOURCE).exists());
        assert!(!root.join(SOURCE_LYRICS).exists());
    }
    Ok(())
}

#[test]
fn rechecks_shared_sidecars_in_both_directories() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = plan(&root, &options())?;
    fs::create_dir_all(root.join("out/artist/loose"))?;
    for sibling in ["in/track.m4A", "out/artist/loose/track.Opus"] {
        fs::write(root.join(sibling), b"other")?;
        assert_eq!(
            apply(&root, &intent)?.reason.as_deref(),
            Some("lyrics_conflict")
        );
        assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
        assert_eq!(fs::read(root.join("in/track.LrC"))?, b"lyrics");
        fs::remove_file(root.join(sibling))?;
    }
    fs::write(root.join("in/track.mp3"), b"other")?;
    let shared = plan(&root, &options())?;
    let mut saved = None;
    assert_eq!(
        apply_checkpointed(&root, &shared, None, &mut |next| {
            saved = Some(serde_json::to_vec(next)?);
            Ok(())
        })?
        .actual_path,
        TARGET
    );
    let checkpoint = serde_json::from_slice(&saved.unwrap())?;
    assert_eq!(
        apply_observed(&root, &checkpoint, true, None)?.status,
        ItemStatus::Updated
    );
    assert_eq!(fs::read(root.join("in/track.LrC"))?, b"lyrics");
    assert_eq!(fs::read(root.join(TARGET_LYRICS))?, b"lyrics");
    assert!(!identity(&root, TARGET_LYRICS)?.same_file(&identity(&root, SOURCE_LYRICS)?));
    Ok(())
}

#[test]
fn shared_multilingual_archive_cancellation_preserves_originals_and_verified_stages() -> Result<()>
{
    let (_temp, root) = fixture()?;
    fs::write(root.join("in/track.mp3"), b"other")?;
    fs::write(root.join("in/track.fr.srt"), b"bonjour")?;
    fs::write(root.join("in/track.zh.vtt"), b"hello")?;
    let original = plan(&root, &options())?;
    assert_eq!(original.affected_paths().len(), 8);
    let mut payload = None;
    let error = apply_checkpointed(&root, &original, None, &mut |saved| {
        payload = Some(serde_json::to_vec(saved)?);
        anyhow::bail!("interrupted after checkpoint")
    })
    .unwrap_err();
    assert!(error.is::<merge_audio::CheckpointError>());
    let staged: Intent = serde_json::from_slice(&payload.unwrap())?;
    assert_eq!(staged.movement.lyrics.len(), 3);
    let cancelled = apply_observed(&root, &staged, true, None).unwrap_err();
    assert!(cancelled.is::<super::super::UnpublishedMove>());
    assert!(!root.join("out/artist").exists());
    assert!(root.join(SOURCE).exists());
    for entry in &staged.movement.lyrics {
        assert_eq!(
            identity(&root, &format!("in/{}", entry.source))?,
            entry.identity
        );
    }
    let target = root.join("out/artist/loose");
    fs::create_dir_all(&target)?;
    fs::rename(root.join(SOURCE), root.join(TARGET))?;
    let first = &staged.movement.lyrics[0];
    fs::rename(
        root.join("in").join(&first.source),
        target.join(&first.destination),
    )?;
    assert!(!staged.retire_unpublished(&root)?);
    let partial = apply_observed(&root, &staged, true, None).unwrap_err();
    assert!(partial.is::<merge_audio::Incomplete>());
    assert_eq!(fs::read_dir(&target)?.count(), 2);
    let item = apply_checkpointed(&root, &staged, None, &mut |_| {
        panic!("already checkpointed")
    })?;
    assert_eq!(item.status, ItemStatus::Updated);
    assert_eq!(
        apply_observed(&root, &staged, true, None)?.status,
        ItemStatus::Updated
    );
    for (source, name) in [
        (SOURCE_LYRICS, "track.lrc"),
        ("in/track.fr.srt", "track.fr.srt"),
        ("in/track.zh.vtt", "track.zh.vtt"),
    ] {
        let destination = format!("out/artist/loose/{name}");
        assert_eq!(
            fs::read(root.join(source))?,
            fs::read(root.join(&destination))?
        );
        assert!(!identity(&root, source)?.same_file(&identity(&root, &destination)?));
    }
    assert_eq!(fs::read_dir(root.join("in"))?.count(), 4);
    Ok(())
}

#[test]
fn same_directory_archive_renames_and_replays() -> Result<()> {
    let (_temp, root) = fixture()?;
    let options = ArchiveOptions {
        destination: String::new(),
        directory_template: "in".into(),
        filename_template: Some("new".into()),
        ..options()
    };
    let intent = plan(&root, &options)?;
    for _ in 0..2 {
        assert_eq!(apply(&root, &intent)?.actual_path, "in/new.FlAc");
    }
    assert_eq!(fs::read(root.join("in/new.lrc"))?, b"lyrics");
    Ok(())
}

#[test]
fn skips_a_different_volume_before_creating_directories() -> Result<()> {
    let (_temp, root) = fixture()?;
    // /dev is a separate mount on standard macOS and Linux installations.
    // Preparation only reads it. All test writes stay in the temporary directory.
    let device_dir = open_directory(Path::new("/"), "dev")?;
    let expected = identity(&root, SOURCE)?;
    if device_dir.id().device == expected.device {
        return Ok(());
    }
    let path = root.join(SOURCE);
    let relative = path.strip_prefix("/")?.to_str().unwrap();
    let options = ArchiveOptions {
        destination: "dev".into(),
        ..options()
    };
    let result = done(prepare(
        Path::new("/"),
        relative,
        &Media::default(),
        &options,
        &expected,
    )?);
    assert_eq!(result.reason.as_deref(), Some("cross_device"));
    assert_eq!(result.status, ItemStatus::Skipped);
    assert_eq!(result.actual_path, relative);
    assert_eq!(fs::read(path)?, b"audio");
    assert_eq!(fs::read(root.join("in/track.LrC"))?, b"lyrics");
    Ok(())
}

#[test]
fn absolute_archive_path_must_fit_before_creating_any_folder() -> Result<()> {
    let (_temp, root) = fixture()?;
    let mut bytes = MAX_PATH_BYTES - root.as_os_str().len() / 2 - "out//track.FlAc".len();
    let mut components = Vec::new();
    while bytes > 201 {
        components.push("a".repeat(200));
        bytes -= 201;
    }
    components.push("z".repeat(bytes));
    let options = ArchiveOptions {
        directory_template: components.join("/"),
        ..options()
    };
    assert!(matches!(
        archive_target(SOURCE, &Media::default(), &options),
        ArchiveTarget::Path(_)
    ));
    let result = done(prepare_path(&root, SOURCE, &options)?);
    assert_eq!(result.reason.as_deref(), Some("invalid_filename"));
    assert_eq!(result.actual_path, SOURCE);
    assert_eq!(root.join("out").read_dir()?.count(), 0);
    Ok(())
}
