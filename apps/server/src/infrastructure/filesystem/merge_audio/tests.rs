use std::{fs, os::unix::fs::symlink, path::PathBuf};

use super::*;
use crate::infrastructure::filesystem::{UnpublishedMove, identity};

const SOURCE: &str = "in/Track.FLAC";
const LYRIC: &str = "in/TRACK.LrC";

fn fixture() -> Result<(tempfile::TempDir, PathBuf)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("in"))?;
    fs::create_dir_all(root.join("out/Release/CD 2"))?;
    fs::write(root.join(SOURCE), b"audio")?;
    fs::write(root.join(LYRIC), b"lyrics")?;
    Ok((temp, root))
}

fn prepare_path(root: &Path, source: &str, target: &str) -> Result<Plan> {
    prepare(
        root,
        source,
        &Media::default(),
        "out",
        target,
        &identity(root, source)?,
    )
}

fn plan(root: &Path, target: &str) -> Result<Intent> {
    match prepare_path(root, SOURCE, target)? {
        Plan::Ready(intent) => Ok(serde_json::from_slice(&serde_json::to_vec(&intent)?)?),
        Plan::Done(item) => anyhow::bail!("expected move, got {item:?}"),
    }
}

#[test]
fn final_merge_guard_rejects_changed_audio_but_reconciles_the_published_pair() -> Result<()> {
    let (_temp, root) = fixture()?;
    let mut intent = plan(&root, "out/Release/Track.FLAC")?;
    intent.require_source_stamp((-1, 0));
    let result = apply(&root, &intent, None, &mut |_| unreachable!())?;
    assert_eq!(result.reason.as_deref(), Some("album_archive_conflict"));
    assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    assert!(!root.join(intent.target_path()).exists());
    let current =
        crate::infrastructure::discovery::observe_file(&root, SOURCE, intent.output_identity())?;
    intent.require_source_stamp(current.changed);
    assert_eq!(
        apply(&root, &intent, None, &mut |_| unreachable!())?.status,
        ItemStatus::Updated
    );
    intent.require_source_stamp((-1, 0));
    assert_eq!(reconcile(&root, &intent, None)?.status, ItemStatus::Updated);
    Ok(())
}

#[test]
fn move_publishes_one_identical_lyric_and_preserves_the_other_name() -> Result<()> {
    use std::io::{ErrorKind, Write};

    for shared in [false, true] {
        let (_temp, root) = fixture()?;
        let canonical = "in/Track.lrc";
        let mut file = match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(root.join(canonical))
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                eprintln!("fixture requires a case-sensitive filesystem");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        file.write_all(b"lyrics")?;
        drop(file);
        if shared {
            fs::write(root.join("in/Track.wav"), b"other audio")?;
        }
        let target = "out/Release/Track.FLAC";
        let target_lyric = "out/Release/Track.lrc";
        let intent = plan(&root, target)?;
        assert_eq!(intent.0.movement.merge.aliases.len(), 2);
        let mut saved = None;
        let result = apply(&root, &intent, None, &mut |intent| {
            saved = Some(serde_json::from_slice(&serde_json::to_vec(intent)?)?);
            Ok(())
        })?;
        assert_eq!(result.status, ItemStatus::Updated);
        assert_eq!(fs::read(root.join(target))?, b"audio");
        assert_eq!(fs::read(root.join(target_lyric))?, b"lyrics");
        assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
        assert_eq!(root.join(canonical).exists(), shared);
        let replay = saved.as_ref().unwrap_or(&intent);
        assert_eq!(reconcile(&root, replay, None)?.status, ItemStatus::Updated);
    }
    Ok(())
}

#[test]
fn literal_lyric_aliases_follow_a_renamed_audio_through_replay() -> Result<()> {
    use std::io::{ErrorKind, Write};

    let (_temp, root) = fixture()?;
    let source = "in/Track.en.FLAC";
    let target = "out/Release/Renamed.FLAC";
    fs::write(root.join(source), b"literal audio")?;
    fs::write(root.join("in/Track.en.lrc"), b"literal lyric")?;
    let mut alias = match fs::File::options()
        .write(true)
        .create_new(true)
        .open(root.join("in/TRACK.EN.lrc"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            eprintln!("fixture requires a case-sensitive filesystem");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    alias.write_all(b"literal lyric")?;
    drop(alias);
    let (inputs, _) = super::super::lyrics::archive::observe(&root, source)?;
    assert_eq!(inputs.len(), 1);
    let proof = inputs[0].source_proof();
    let Plan::Ready(intent) = prepare_path(&root, source, target)? else {
        anyhow::bail!("expected the literal owner to move");
    };
    let intent: Intent = serde_json::from_slice(&serde_json::to_vec(&intent)?)?;
    let moves = intent.lyric_moves();
    assert_eq!(moves.len(), 2);
    assert_eq!(moves[0].1, "out/Release/Renamed.lrc");
    assert_ne!(moves[0].1, moves[1].1);

    // Recover a persisted move after the audio and the first lyric landed.
    fs::rename(root.join(source), root.join(target))?;
    fs::rename(root.join(&moves[0].0), root.join(&moves[0].1))?;
    assert!(matches!(reconcile(&root, &intent, None), Err(error) if error.is::<Incomplete>()));
    assert_eq!(
        apply(&root, &intent, None, &mut |_| unreachable!())?.status,
        ItemStatus::Updated
    );
    for (old, new, expected) in &moves {
        assert!(!root.join(old).exists());
        assert_eq!(identity(&root, new)?, *expected);
        assert_eq!(fs::read(root.join(new))?, b"literal lyric");
    }
    let directory = open_directory(&root, "in")?;
    assert_eq!(
        super::super::lyrics::lyric_names(&directory, "Track.FLAC")?,
        ["TRACK.LrC"]
    );
    proof.verify(&root, target, true)?;

    let replacement = root.join("out/Release/replacement");
    fs::write(&replacement, b"literal lyric")?;
    fs::rename(replacement, root.join(&moves[1].1))?;
    let error = proof.verify(&root, target, true).unwrap_err();
    assert!(
        error.is::<crate::infrastructure::discovery::ReadChanged>(),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn preserves_identical_audio_and_selects_one_free_stem_for_the_pair() -> Result<()> {
    let (_temp, root) = fixture()?;
    fs::write(root.join("out/Release/Track.FLAC"), b"audio")?;
    fs::write(root.join("out/Release/TRACK.LRC"), b"first lyric")?;
    fs::write(root.join("out/Release/TRACK (2).LrC"), b"second lyric")?;
    fs::write(root.join("out/Release/track (3).mp3"), b"other extension")?;
    let intent = plan(&root, "out/release/track.FLAC")?;
    assert!(intent.renamed());
    assert_eq!(intent.target_path(), "out/Release/track (4).FLAC");
    assert_eq!(
        intent.lyric_target().as_deref(),
        Some("out/Release/track (4).lrc")
    );
    let original = intent.output_identity().clone();
    assert!(intent.still_at_source(&root)?);
    let (mut evidence, stale) = intent.activity(&root)?;
    assert!(!stale);
    assert_eq!(
        apply(&root, &intent, Some(&mut evidence), &mut |_| panic!(
            "exclusive lyric should move without a stage"
        ))?
        .status,
        ItemStatus::Updated
    );
    assert!(!evidence.confirmed(&root, None)?.is_empty());
    assert_eq!(identity(&root, &intent.target_path())?, original);
    assert_eq!(fs::read(root.join("out/Release/track (4).lrc"))?, b"lyrics");
    assert_eq!(fs::read(root.join("out/Release/Track.FLAC"))?, b"audio");
    assert_eq!(
        fs::read(root.join("out/Release/TRACK.LRC"))?,
        b"first lyric"
    );
    assert_eq!(
        fs::read(root.join("out/Release/TRACK (2).LrC"))?,
        b"second lyric"
    );
    assert_eq!(
        fs::read(root.join("out/Release/track (3).mp3"))?,
        b"other extension"
    );
    assert_eq!(reconcile(&root, &intent, None)?.status, ItemStatus::Updated);

    // Lower candidates are now vacant. The track stays at its recorded name.
    fs::remove_file(root.join("out/Release/Track.FLAC"))?;
    fs::remove_file(root.join("out/Release/TRACK.LRC"))?;
    fs::remove_file(root.join("out/Release/TRACK (2).LrC"))?;
    fs::remove_file(root.join("out/Release/track (3).mp3"))?;
    let Plan::Done(item) = prepare_path(&root, &intent.target_path(), "out/release/track.FLAC")?
    else {
        panic!("allocated self candidate must be unchanged");
    };
    assert_eq!(item.status, ItemStatus::Unchanged);
    assert_eq!(item.actual_path, intent.target_path());
    assert_eq!(identity(&root, &intent.target_path())?, original);
    Ok(())
}

#[test]
fn multilingual_merge_allocates_one_stem_and_respects_literal_audio_owners() -> Result<()> {
    let (_temp, root) = fixture()?;
    fs::write(root.join("in/Track.zh.srt"), b"subtitle")?;
    fs::write(root.join("in/Track.en.ass"), b"literal track")?;
    fs::write(root.join("in/Track.en.wav"), b"literal")?;
    fs::write(root.join("out/Release/Track.fr.VTT"), b"occupied")?;
    fs::write(root.join("out/Release/Track (2).zh.m4a"), b"claimed")?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    assert_eq!(intent.target_path(), "out/Release/Track (3).FLAC");
    assert_eq!(intent.affected_paths().len(), 6);
    let lyric_id = identity(&root, "in/Track.zh.srt")?;
    assert_eq!(
        apply(&root, &intent, None, &mut |_| unreachable!())?.status,
        ItemStatus::Updated
    );
    assert_eq!(identity(&root, "out/Release/Track (3).zh.srt")?, lyric_id);
    assert_eq!(fs::read(root.join("out/Release/Track (3).lrc"))?, b"lyrics");
    assert_eq!(
        fs::read(root.join("out/Release/Track.fr.VTT"))?,
        b"occupied"
    );
    assert_eq!(fs::read(root.join("in/Track.en.ass"))?, b"literal track");
    assert_eq!(reconcile(&root, &intent, None)?.status, ItemStatus::Updated);
    Ok(())
}

#[test]
fn shared_lyric_set_rejects_replaced_stage_and_retires_only_proven_private_entries() -> Result<()> {
    let (_temp, root) = fixture()?;
    fs::write(root.join("in/Track.MP3"), b"peer")?;
    fs::write(root.join("in/Track.繁体.lrc"), b"one")?;
    fs::write(root.join("in/Track.ja.ass"), b"two")?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    let mut stored = None;
    let error = apply(&root, &intent, None, &mut |next| {
        stored = Some(serde_json::to_vec(next)?);
        anyhow::bail!("lost DB acknowledgment")
    })
    .unwrap_err();
    assert!(error.is::<CheckpointError>());
    let saved: Intent = serde_json::from_slice(&stored.unwrap())?;
    assert_eq!(saved.settings().proof.len(), 3);
    let stage = |index: usize| root.join("in").join(&saved.settings().shared[index].stage);
    fs::rename(stage(2), root.join("in/old"))?;
    fs::write(stage(2), b"foreign")?;
    assert!(!saved.retire_unpublished(&root)?);
    assert_eq!(fs::read(stage(2))?, b"foreign");
    assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
    fs::remove_file(stage(2))?;
    assert!(saved.retire_unpublished(&root)?);
    assert!(saved.retire_unpublished(&root)?);
    assert!(!stage(0).exists() && !stage(1).exists());
    assert!(root.join("in/old").exists());
    assert_eq!(fs::read(root.join("in/Track.繁体.lrc"))?, b"one");
    assert_eq!(fs::read(root.join("in/Track.ja.ass"))?, b"two");
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    Ok(())
}

#[test]
fn late_normalized_lrc_or_audio_occupancy_never_moves_the_source() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = plan(&root, "out/release/cd 2/Track.FLAC")?;
    assert_eq!(intent.target_path(), "out/Release/CD 2/Track.FLAC");
    let occupied = root.join("out/Release/CD 2/TRACK.MP3");
    symlink("../../private", &occupied)?;
    let outcome = apply(&root, &intent, None, &mut |_| Ok(()))?;
    assert_eq!(outcome.reason.as_deref(), Some("destination_exists"));
    assert!(intent.still_at_source(&root)?);
    assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    assert!(occupied.symlink_metadata()?.file_type().is_symlink());
    assert!(!root.join(intent.target_path()).exists());
    Ok(())
}

#[test]
fn nested_case_directory_appearing_after_plan_is_not_duplicated() -> Result<()> {
    let (_temp, root) = fixture()?;
    let target = "out/release/CD 3/Track.FLAC";
    let intent = plan(&root, target)?;
    fs::create_dir(root.join("out/Release/cd 3"))?;
    let row = apply(&root, &intent, None, &mut |_| Ok(()))?;
    assert!(matches!(
        row.reason.as_deref(),
        Some("archive_conflict" | "destination_exists")
    ));
    assert!(intent.still_at_source(&root)?);
    let intent = plan(&root, target)?;
    assert_eq!(intent.target_path(), "out/Release/cd 3/Track.FLAC");
    assert_eq!(
        apply(&root, &intent, None, &mut |_| Ok(()))?.status,
        ItemStatus::Updated
    );
    Ok(())
}

#[test]
fn shared_lyric_gets_an_independent_checkpointed_inode() -> Result<()> {
    let (_temp, root) = fixture()?;
    fs::write(root.join("in/track.mp3"), b"other")?;
    fs::write(root.join("out/Release/Track.FLAC"), b"older")?;
    let original = identity(&root, LYRIC)?;
    let intent = plan(&root, "out/release/Track.FLAC")?;
    assert_eq!(
        intent.affected_paths(),
        [
            SOURCE,
            "out/Release/Track (2).FLAC",
            LYRIC,
            "out/Release/Track (2).lrc"
        ]
    );
    let mut saved = None;
    let (mut evidence, _) = intent.activity(&root)?;
    let row = apply(&root, &intent, Some(&mut evidence), &mut |checkpoint| {
        assert!(!root.join(intent.target_path()).exists());
        assert!(!root.join(intent.lyric_target().unwrap()).exists());
        saved = Some(serde_json::to_vec(checkpoint)?);
        Ok(())
    })?;
    assert_eq!(row.status, ItemStatus::Updated);
    let saved: Intent = serde_json::from_slice(&saved.context("expected checkpoint")?)?;
    assert_eq!(reconcile(&root, &saved, None)?.status, ItemStatus::Updated);
    let target = saved.lyric_target().unwrap();
    assert_eq!(fs::read(root.join(&target))?, b"lyrics");
    assert!(!identity(&root, &target)?.same_file(&original));
    assert_eq!(identity(&root, LYRIC)?, original);
    assert_eq!(fs::read(root.join("in/track.mp3"))?, b"other");
    let confirmed = evidence.confirmed(&root, None)?;
    assert!(
        confirmed
            .iter()
            .any(|event| event.path == Path::new(&target))
    );
    assert!(!confirmed.iter().any(|event| event.path == Path::new(LYRIC)));
    assert_eq!(fs::read_dir(root.join("in"))?.count(), 2);

    // The remaining track now owns the original sidecar exclusively.
    let Plan::Ready(other) = prepare_path(&root, "in/track.mp3", "out/release/Track.mp3")? else {
        panic!("expected to move the remaining track and its original sidecar");
    };
    assert_eq!(other.target_path(), "out/Release/Track (3).mp3");
    assert_eq!(
        apply(&root, &other, None, &mut |_| panic!(
            "the lyric is now exclusive"
        ))?
        .status,
        ItemStatus::Updated
    );
    assert_eq!(identity(&root, &other.lyric_target().unwrap())?, original);
    assert!(!root.join(LYRIC).exists());
    Ok(())
}

#[test]
fn published_only_does_not_finish_a_partial_pair_and_active_replay_does() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    assert!(
        reconcile(&root, &intent, None)
            .unwrap_err()
            .is::<UnpublishedMove>()
    );
    fs::rename(root.join(SOURCE), root.join(intent.target_path()))?;
    let lyric = intent.lyric_target().unwrap();
    let error = reconcile(&root, &intent, None).unwrap_err();
    let pending = error
        .downcast_ref::<Incomplete>()
        .context("expected pending pair")?;
    assert_eq!(pending.item.actual_path, intent.target_path());
    assert!(error.to_string().contains(&lyric));
    assert!(!root.join(&lyric).exists());
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    fs::write(root.join(SOURCE), b"fresh unrelated import")?;
    assert_eq!(
        apply(&root, &intent, None, &mut |_| Ok(()))?.status,
        ItemStatus::Updated
    );
    assert_eq!(fs::read(root.join(SOURCE))?, b"fresh unrelated import");
    assert_eq!(fs::read(root.join(&lyric))?, b"lyrics");
    assert_eq!(reconcile(&root, &intent, None)?.status, ItemStatus::Updated);
    Ok(())
}

#[test]
fn acknowledges_exact_published_pair_after_the_source_directory_is_removed() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    assert_eq!(
        apply(&root, &intent, None, &mut |_| Ok(()))?.status,
        ItemStatus::Updated
    );
    fs::remove_dir(root.join("in"))?;
    assert_eq!(reconcile(&root, &intent, None)?.status, ItemStatus::Updated);
    let lyric = root.join(intent.lyric_target().unwrap());
    fs::rename(&lyric, root.join("out/foreign"))?;
    fs::write(&lyric, b"lyrics")?;
    let error = reconcile(&root, &intent, None).unwrap_err();
    assert!(error.is::<Incomplete>());
    assert!(error.to_string().contains(&intent.lyric_target().unwrap()));
    assert_eq!(fs::read(&lyric)?, b"lyrics");
    assert_eq!(fs::read(root.join("out/foreign"))?, b"lyrics");
    Ok(())
}

#[test]
fn partial_pair_exposes_the_filesystem_error_and_keeps_its_lyric_pending() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    fs::rename(root.join(SOURCE), root.join(intent.target_path()))?;
    let directory = open_directory(&root, "in")?;
    super::super::lock_move_path(&directory, "in")?;
    let error = apply(&root, &intent, None, &mut |_| Ok(())).unwrap_err();
    let pending = error.downcast::<Incomplete>()?;
    assert_eq!(pending.item.actual_path, intent.target_path());
    let details = pending
        .item
        .details
        .context("expected filesystem diagnosis")?;
    assert!(details.file_errors.iter().any(|entry| {
        entry.stage == FileErrorStage::Move && entry.message.contains("Lock move directory")
    }));
    assert!(root.join(LYRIC).exists());
    assert!(!root.join(intent.lyric_target().unwrap()).exists());
    rustix::fs::flock(&directory, rustix::fs::FlockOperation::Unlock)?;
    assert_eq!(
        apply(&root, &intent, None, &mut |_| Ok(()))?.status,
        ItemStatus::Updated
    );
    Ok(())
}

#[test]
fn missing_proof_never_trusts_a_stage_or_identical_foreign_output() -> Result<()> {
    let (_temp, root) = fixture()?;
    fs::write(root.join("in/track.mp3"), b"other")?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    let stage = &intent.settings().shared[0].stage;
    fs::write(root.join("in").join(stage), b"foreign")?;
    let mut saved = None;
    let error = apply(&root, &intent, None, &mut |checkpoint| {
        saved = Some(checkpoint.clone());
        anyhow::bail!("injected checkpoint write interruption")
    })
    .unwrap_err();
    assert!(error.is::<CheckpointError>());
    assert!(format!("{error:#}").contains("injected checkpoint write interruption"));
    assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    assert!(!root.join(intent.target_path()).exists());
    assert!(!root.join(intent.lyric_target().unwrap()).exists());
    assert_eq!(fs::read(root.join("in").join(stage))?, b"foreign");
    let saved = saved.context("expected checkpoint")?;
    assert!(!saved.still_at_source(&root)?);
    assert!(saved.unpublished(&root)?);
    assert!(
        reconcile(&root, &saved, None)
            .unwrap_err()
            .is::<UnpublishedMove>()
    );
    let lyric = saved.lyric_target().unwrap();
    fs::write(root.join(&lyric), b"lyrics")?;
    let row = apply(&root, &saved, None, &mut |_| {
        panic!("resume must use saved stage")
    })?;
    assert_eq!(row.reason.as_deref(), Some("destination_exists"));
    assert!(saved.still_at_source(&root)?);
    assert_eq!(fs::read(root.join(&lyric))?, b"lyrics");
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
    Ok(())
}

#[test]
fn shared_lyric_locks_keep_the_blocker_and_retirement_rejects_a_replaced_stage() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    let (_temp, root) = fixture()?;
    fs::write(root.join("in/track.mp3"), b"other")?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    let lyrics = fs::File::open(root.join(LYRIC))?;
    flock(&lyrics, FlockOperation::NonBlockingLockExclusive)?;
    let error = apply(&root, &intent, None, &mut |_| panic!("locked lyric")).unwrap_err();
    assert!(error.is::<activity::MoveBusy>());
    assert_eq!(activity::busy_path(&error), Some(LYRIC));
    flock(&lyrics, FlockOperation::Unlock)?;

    let target = open_directory(&root, "out/Release")?;
    super::super::lock_move_path(&target, "out/Release")?;
    let mut saved = None;
    let error = apply(&root, &intent, None, &mut |next| {
        saved = Some(next.clone());
        Ok(())
    })
    .unwrap_err();
    assert!(error.is::<activity::MoveBusy>());
    assert_eq!(activity::busy_path(&error), Some("out/Release"));
    flock(&target, FlockOperation::Unlock)?;
    let saved = saved.context("expected checkpoint")?;
    flock(&lyrics, FlockOperation::NonBlockingLockExclusive)?;
    let error = apply(&root, &saved, None, &mut |_| panic!("already staged")).unwrap_err();
    assert!(error.is::<activity::MoveBusy>());
    assert_eq!(activity::busy_path(&error), Some(LYRIC));
    flock(&lyrics, FlockOperation::Unlock)?;

    let stage = root.join("in").join(&saved.settings().shared[0].stage);
    fs::rename(&stage, root.join("in/previous"))?;
    fs::write(&stage, b"lyrics")?;
    assert!(!saved.retire_unpublished(&root)?);
    assert_eq!(fs::read(stage)?, b"lyrics");
    assert_eq!(fs::read(root.join("in/previous"))?, b"lyrics");
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    assert_eq!(fs::read(root.join(SOURCE))?, b"audio");
    Ok(())
}

#[test]
fn shared_copy_replays_only_the_checkpointed_inode_after_audio_publication() -> Result<()> {
    let (_temp, root) = fixture()?;
    fs::write(root.join("in/track.mp3"), b"other")?;
    let intent = plan(&root, "out/Release/Track.FLAC")?;
    let mut saved = None;
    assert!(
        apply(&root, &intent, None, &mut |checkpoint| {
            saved = Some(checkpoint.clone());
            anyhow::bail!("stop after staging")
        })
        .is_err()
    );
    let saved = saved.context("expected checkpoint")?;
    let stage = relative_path("in", &saved.settings().shared[0].stage);
    let staged = identity(&root, &stage)?;
    assert!(saved.unpublished(&root)?);
    fs::rename(root.join(SOURCE), root.join(saved.target_path()))?;
    assert!(!saved.unpublished(&root)?);
    assert!(!saved.retire_unpublished(&root)?);
    assert!(saved.retire_stage(&root).is_err());
    let lyric = saved.lyric_target().unwrap();
    fs::write(root.join(&lyric), b"foreign lyric")?;
    let error = reconcile(&root, &saved, None).unwrap_err();
    let pending = error.downcast::<Incomplete>()?;
    assert_eq!(pending.item.actual_path, saved.target_path());
    assert_eq!(identity(&root, &stage)?, staged);
    assert_eq!(fs::read(root.join(&lyric))?, b"foreign lyric");
    fs::remove_file(root.join(&lyric))?;
    let (mut evidence, stale) = saved.activity(&root)?;
    assert!(!stale);
    let result = apply(&root, &saved, Some(&mut evidence), &mut |_| {
        panic!("must reuse saved proof")
    })?;
    assert_eq!(result.status, ItemStatus::Updated);
    assert_eq!(identity(&root, &lyric)?, staged);
    assert_eq!(fs::read(root.join(LYRIC))?, b"lyrics");
    assert!(!root.join(stage).exists());
    assert!(
        evidence
            .confirmed(&root, None)?
            .iter()
            .any(|event| event.path == Path::new(&lyric))
    );
    Ok(())
}

#[test]
fn normalizing_audio_and_lyric_names_never_follows_an_unknown_symlink() -> Result<()> {
    let (_temp, root) = fixture()?;
    fs::remove_file(root.join(LYRIC))?;
    fs::write(root.join("untouched"), b"foreign")?;
    symlink("../untouched", root.join(LYRIC))?;
    let Plan::Done(row) = prepare_path(&root, SOURCE, "out/Release/Track.FLAC")? else {
        panic!("a normalized symlink sidecar cannot be prepared");
    };
    assert_eq!(row.reason.as_deref(), Some("lyrics_conflict"));
    assert_eq!(fs::read(root.join("untouched"))?, b"foreign");
    assert!(
        root.join(LYRIC)
            .symlink_metadata()?
            .file_type()
            .is_symlink()
    );
    Ok(())
}

#[test]
fn numbered_filename_compacts_only_at_a_utf8_boundary() {
    let proposed = format!("{}.FLAC", "界".repeat(83));
    let candidate = numbered(&proposed, 21, 255).unwrap();
    assert!(candidate.len() <= 255);
    assert!(candidate.ends_with(" (21).FLAC"));
    assert!(names::is_candidate(&candidate, &proposed, 255));
}
