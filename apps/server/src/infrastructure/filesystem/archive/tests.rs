use std::{fs, os::unix::fs::symlink};

use super::*;
use crate::infrastructure::filesystem::{
    identity,
    merge_audio::{Intent, Plan},
    tests::{apply_exclusive, done},
};

const SOURCE: &str = "in/track.FlAc";
const TARGET: &str = "out/artist/loose/track.FlAc";
const SOURCE_LYRICS: &str = "in/track.LrC";
const TARGET_LYRICS: &str = "out/artist/loose/track.lrc";

fn fixture() -> Result<(tempfile::TempDir, std::path::PathBuf)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("in"))?;
    fs::create_dir(root.join("out"))?;
    fs::write(root.join(SOURCE), b"audio")?;
    fs::write(root.join(SOURCE_LYRICS), b"lyrics")?;
    Ok((temp, root))
}

fn prepare_path(root: &Path, path: &str) -> Result<Plan> {
    merge_audio::prepare(
        root,
        path,
        &Media::default(),
        "out",
        TARGET,
        &identity(root, path)?,
    )
}

fn plan(root: &Path) -> Result<Intent> {
    let Plan::Ready(plan) = prepare_path(root, SOURCE)? else {
        anyhow::bail!("expected a move");
    };
    Ok(serde_json::from_slice(&serde_json::to_vec(&plan)?)?)
}

#[test]
fn pre_rendered_path_preserves_archive_checks_and_sidecars() -> Result<()> {
    let (_temp, root) = fixture()?;
    let target = "out/new/release/02 - Track.FlAc";
    let expected = identity(&root, SOURCE)?;
    let prepare = |anchor, target| {
        merge_audio::prepare(&root, SOURCE, &Media::default(), anchor, target, &expected)
    };
    assert_eq!(
        done(prepare("in", target)?).reason.as_deref(),
        Some("archive_conflict")
    );
    assert_eq!(
        done(prepare("out", "out/new/track.mp3")?).reason.as_deref(),
        Some("invalid_filename")
    );
    let Plan::Ready(plan) = prepare("out", target)? else {
        panic!("expected pre-rendered archive move");
    };
    assert_eq!(plan.source_path(), SOURCE);
    assert_eq!(plan.target_path(), target);
    assert_eq!(plan.output_identity(), &expected);
    assert!(!root.join("out/new").exists());

    let plan = serde_json::from_slice(&serde_json::to_vec(&plan)?)?;
    assert_eq!(apply_exclusive(&root, &plan)?.actual_path, target);
    assert_eq!(fs::read(root.join(target))?, b"audio");
    assert_eq!(
        fs::read(root.join("out/new/release/02 - Track.lrc"))?,
        b"lyrics"
    );
    assert!(!root.join(SOURCE_LYRICS).exists());
    assert_eq!(apply_exclusive(&root, &plan)?.status, ItemStatus::Updated);
    Ok(())
}

#[test]
fn creates_generated_directories_after_prepare_and_replays_either_partial_pair() -> Result<()> {
    for partial in [None, Some("track.FlAc"), Some("track.lrc")] {
        let (_temp, root) = fixture()?;
        let plan = plan(&root)?;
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
            let item = apply_exclusive(&root, &plan)?;
            assert_eq!(item.status, ItemStatus::Updated);
            assert_eq!(item.path, SOURCE);
            assert_eq!(item.actual_path, TARGET);
            assert_eq!(fs::read(root.join(TARGET))?, b"audio");
            assert_eq!(fs::read(dest.join("track.lrc"))?, b"lyrics");
            assert!(!root.join(SOURCE).exists());
            assert!(!root.join("in/track.LrC").exists());
        }
        assert_eq!(
            done(prepare_path(&root, TARGET)?).status,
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
    let intent = plan(&root)?;
    fs::rename(root.join("out/artist"), root.join("saved"))?;
    fs::create_dir(root.join("out/artist"))?;
    let blocked = apply_exclusive(&root, &intent)?;
    assert_eq!(blocked.reason.as_deref(), Some("archive_conflict"));
    assert_eq!(blocked.actual_path, SOURCE);
    assert!(!root.join("out/artist/loose").exists());
    fs::remove_dir(root.join("out/artist"))?;
    fs::rename(root.join("saved"), root.join("out/artist"))?;
    symlink(outside.path(), root.join("out/artist/loose"))?;
    assert_eq!(
        apply_exclusive(&root, &intent)?.reason.as_deref(),
        Some("archive_conflict")
    );
    assert_eq!(
        done(prepare_path(&root, SOURCE)?).reason.as_deref(),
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
    let intent = plan(&root)?;
    symlink("track.FlAc", root.join("in/link.flac"))?;
    for path in ["in/link.flac", "in/../in/track.FlAc", "/in/track.FlAc"] {
        let result = done(merge_audio::prepare(
            &root,
            path,
            &Media::default(),
            "out",
            TARGET,
            &expected,
        )?);
        assert!(result.actual_path.is_empty());
        assert_eq!(result.reason.as_deref(), Some("archive_conflict"));
    }
    assert_eq!(
        done(merge_audio::prepare(
            &root,
            SOURCE,
            &Media::default(),
            "missing",
            "missing/track.FlAc",
            &expected
        )?)
        .reason
        .as_deref(),
        Some("archive_conflict")
    );
    assert!(!root.join("missing").exists());
    let mut corrupt = serde_json::to_value(&intent)?;
    corrupt["parent"] = "out/../in".into();
    assert!(apply_exclusive(&root, &serde_json::from_value(corrupt)?).is_err());
    fs::rename(root.join(SOURCE), root.join("in/saved"))?;
    fs::write(root.join(SOURCE), b"replacement")?;
    let result = apply_exclusive(&root, &intent)?;
    assert!(result.actual_path.is_empty());
    assert_eq!(result.reason.as_deref(), Some("archive_conflict"));
    assert!(!root.join("out/artist").exists());
    assert_eq!(fs::read(root.join(SOURCE))?, b"replacement");
    Ok(())
}

#[test]
fn collisions_before_either_move_report_the_source_audio_path() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = plan(&root)?;
    let dest = root.join("out/artist/loose");
    fs::create_dir_all(&dest)?;
    for name in ["track.FlAc", "track.lrc", "track.lrC"] {
        symlink("missing", dest.join(name))?;
        let replanned = plan(&root)?;
        assert_eq!(replanned.target_path(), "out/artist/loose/track (2).FlAc");
        assert_eq!(
            replanned.lyric_target().as_deref(),
            Some("out/artist/loose/track (2).lrc")
        );
        let blocked = apply_exclusive(&root, &intent)?;
        assert_eq!(blocked.status, ItemStatus::Skipped, "{name}");
        assert_eq!(
            blocked.reason.as_deref(),
            Some("destination_exists"),
            "{name}"
        );
        assert_eq!(blocked.actual_path, SOURCE, "{name}");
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
        let intent = plan(&root)?;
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
        let blocked = apply_exclusive(&root, &intent)
            .unwrap_err()
            .downcast::<merge_audio::Incomplete>()?
            .item;
        assert_eq!(blocked.status, ItemStatus::Failed);
        assert_eq!(blocked.reason.as_deref(), Some("archive_incomplete"));
        assert_eq!(blocked.actual_path, audio);
        assert_eq!(fs::read(root.join(audio))?, b"audio");
        assert_eq!(fs::read(root.join(lyrics))?, b"lyrics");
        assert_eq!(fs::read(&collision)?, b"existing");

        fs::remove_file(collision)?;
        let recovered = apply_exclusive(&root, &intent)?;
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
    let intent = plan(&root)?;
    fs::create_dir_all(root.join("out/artist/loose"))?;
    for (sibling, reason) in [
        ("in/track.m4A", "lyrics_conflict"),
        ("out/artist/loose/track.Opus", "destination_exists"),
    ] {
        fs::write(root.join(sibling), b"other")?;
        assert_eq!(
            apply_exclusive(&root, &intent)?.reason.as_deref(),
            Some(reason)
        );
        assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
        assert_eq!(fs::read(root.join("in/track.LrC"))?, b"lyrics");
        fs::remove_file(root.join(sibling))?;
    }
    fs::write(root.join("in/track.mp3"), b"other")?;
    let shared = plan(&root)?;
    let mut saved = None;
    assert_eq!(
        merge_audio::apply(&root, &shared, None, &mut |next| {
            saved = Some(serde_json::to_vec(next)?);
            Ok(())
        })?
        .actual_path,
        TARGET
    );
    let checkpoint = serde_json::from_slice(&saved.unwrap())?;
    assert_eq!(
        merge_audio::reconcile(&root, &checkpoint, None)?.status,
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
    let original = plan(&root)?;
    assert_eq!(original.affected_paths().len(), 8);
    let mut payload = None;
    let error = merge_audio::apply(&root, &original, None, &mut |saved| {
        payload = Some(serde_json::to_vec(saved)?);
        anyhow::bail!("interrupted after checkpoint")
    })
    .unwrap_err();
    assert!(error.is::<merge_audio::CheckpointError>());
    let staged: Intent = serde_json::from_slice(&payload.unwrap())?;
    assert_eq!(staged.0.movement.lyrics.len(), 3);
    let cancelled = merge_audio::reconcile(&root, &staged, None).unwrap_err();
    assert!(cancelled.is::<super::super::UnpublishedMove>());
    assert!(!root.join("out/artist").exists());
    assert!(root.join(SOURCE).exists());
    for entry in &staged.0.movement.lyrics {
        assert_eq!(
            identity(&root, &format!("in/{}", entry.source))?,
            entry.identity
        );
    }
    let target = root.join("out/artist/loose");
    fs::create_dir_all(&target)?;
    fs::rename(root.join(SOURCE), root.join(TARGET))?;
    let first = &staged.0.movement.lyrics[0];
    fs::rename(
        root.join("in").join(&first.source),
        target.join(&first.destination),
    )?;
    assert!(!staged.retire_unpublished(&root)?);
    let partial = merge_audio::reconcile(&root, &staged, None).unwrap_err();
    assert!(partial.is::<merge_audio::Incomplete>());
    assert_eq!(fs::read_dir(&target)?.count(), 2);
    let item = merge_audio::apply(&root, &staged, None, &mut |_| {
        panic!("already checkpointed")
    })?;
    assert_eq!(item.status, ItemStatus::Updated);
    assert_eq!(
        merge_audio::reconcile(&root, &staged, None)?.status,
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
    let Plan::Ready(intent) = merge_audio::prepare(
        &root,
        SOURCE,
        &Media::default(),
        "",
        "in/new.FlAc",
        &identity(&root, SOURCE)?,
    )?
    else {
        anyhow::bail!("expected an in-place move");
    };
    for _ in 0..2 {
        assert_eq!(apply_exclusive(&root, &intent)?.actual_path, "in/new.FlAc");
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
    let result = done(merge_audio::prepare(
        Path::new("/"),
        relative,
        &Media::default(),
        "dev",
        "dev/artist/loose/track.FlAc",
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
    let proposed = format!("out/{}/track.FlAc", components.join("/"));
    let result = done(merge_audio::prepare(
        &root,
        SOURCE,
        &Media::default(),
        "out",
        &proposed,
        &identity(&root, SOURCE)?,
    )?);
    assert_eq!(result.reason.as_deref(), Some("invalid_filename"));
    assert_eq!(result.actual_path, SOURCE);
    assert_eq!(root.join("out").read_dir()?.count(), 0);
    Ok(())
}
