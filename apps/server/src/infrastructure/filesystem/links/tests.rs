use std::{fs as stdfs, os::unix::fs::symlink, path::PathBuf};

use super::*;
use crate::infrastructure::filesystem::identity;

const TRACK: &str = "music/original.flac";
const MOVED: &str = "music/new.flac";
const LINK: &str = "albums/Artist/Compilation/01.flac";
const PARENT: &str = "albums/Artist/Compilation";

fn fixture() -> Result<(tempfile::TempDir, PathBuf)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    stdfs::create_dir(root.join("music"))?;
    stdfs::create_dir(root.join("albums"))?;
    stdfs::write(root.join(TRACK), b"original audio")?;
    Ok((temp, root))
}

fn roundtrip<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> Result<T> {
    Ok(serde_json::from_slice(&serde_json::to_vec(value)?)?)
}

fn prepared(prep: Preparation) -> Intent {
    match prep {
        Preparation::Ready(intent) => intent,
        outcome => panic!("expected ready intent, got {outcome:?}"),
    }
}

fn next(step: Step) -> Intent {
    match step {
        Step::Checkpoint(intent) => intent,
        outcome => panic!("expected checkpoint, got {outcome:?}"),
    }
}

fn done(step: Step) -> Receipt {
    match step {
        Step::Done(receipt) => receipt,
        outcome => panic!("expected receipt, got {outcome:?}"),
    }
}

fn create(root: &Path) -> Result<Intent> {
    Ok(prepared(prepare_create(
        root,
        LINK,
        "albums",
        TRACK,
        &identity(root, TRACK)?,
    )?))
}

fn stage(root: &Path, mut intent: Intent) -> Result<Intent> {
    for _ in 0..10 {
        if matches!(intent.phase, Phase::Ready { .. }) {
            return Ok(intent);
        }
        intent = next(advance(root, &roundtrip(&intent)?)?);
    }
    anyhow::bail!("link did not finish staging")
}

fn temp(intent: &Intent) -> String {
    format!(".musicdrawer-link-{}", intent.token)
}

#[test]
fn creates_nested_relative_link_and_replays_publication_with_stable_receipt() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = create(&root)?;
    assert!(!root.join("albums/Artist").exists());
    // Lose the checkpoint immediately after mkdir, then recover.
    let created_dir = next(advance(&root, &intent)?);
    assert_eq!(created_dir.prefix, next(advance(&root, &intent)?).prefix);
    let staged = stage(&root, created_dir)?;
    assert!(!root.join(LINK).is_file());

    // Simulate loss of process after promotion and before cleaning the stage.
    let (parent, name) = open_parent(&root, LINK)?;
    let stage_dir = open_directory(&root, &relative_path(PARENT, &temp(&staged)))?;
    fs::renameat_with(&stage_dir, SLOT, &parent, name, RenameFlags::NOREPLACE)?;

    let receipt = done(advance(&root, &roundtrip(&staged)?)?);
    assert_eq!(receipt, done(advance(&root, &staged)?));
    assert_eq!(receipt, roundtrip(&receipt)?);
    assert_eq!(receipt.link_path(), LINK);
    assert_eq!(receipt.target_path(), TRACK);
    assert_eq!(
        stdfs::read_link(root.join(LINK))?,
        Path::new("../../../music/original.flac")
    );
    assert_eq!(stdfs::read(root.join(LINK))?, b"original audio");
    assert!(verify(&root, &receipt, TRACK, &identity(&root, TRACK)?)?);
    assert!(!root.join(PARENT).join(temp(&staged)).exists());
    assert!(matches!(
        prepare_create(&root, LINK, "albums", TRACK, receipt.target_identity())?,
        Preparation::Conflict(_)
    ));
    Ok(())
}

#[test]
fn retargets_after_move_replays_exchange_and_refreshes_same_path_identity() -> Result<()> {
    let (_temp, root) = fixture()?;
    let old = done(advance(&root, &stage(&root, create(&root)?)?)?);
    let initial = identity(&root, TRACK)?;
    stdfs::rename(root.join(TRACK), root.join(MOVED))?;
    let retarget = prepared(prepare_retarget(&root, &old, MOVED, &initial)?);
    let staged = stage(&root, retarget)?;
    let (parent, name) = open_parent(&root, LINK)?;
    let stage_dir = open_directory(&root, &relative_path(PARENT, &temp(&staged)))?;
    // Simulate loss of process after exchange. The old symlink is in the stage.
    fs::renameat_with(&stage_dir, SLOT, &parent, name, RenameFlags::EXCHANGE)?;
    let receipt = done(advance(&root, &roundtrip(&staged)?)?);
    assert_eq!(receipt, done(advance(&root, &staged)?));
    assert_ne!(old, receipt);
    assert!(!verify(&root, &old, TRACK, &initial)?);
    assert!(verify(&root, &receipt, MOVED, &initial)?);
    assert_eq!(stdfs::read(root.join(LINK))?, b"original audio");

    // Tagging replaces the physical inode without modifying the symlink.
    stdfs::write(root.join("music/staged.flac"), b"tagged audio")?;
    stdfs::rename(root.join("music/staged.flac"), root.join(MOVED))?;
    let updated = identity(&root, MOVED)?;
    assert!(!verify(&root, &receipt, MOVED, &initial)?);
    let Preparation::Unchanged(refreshed) = prepare_retarget(&root, &receipt, MOVED, &updated)?
    else {
        panic!("expected refreshed ownership receipt");
    };
    assert_eq!(refreshed.link, receipt.link);
    assert_eq!(refreshed.target_identity(), &updated);
    assert!(verify(&root, &refreshed, MOVED, &updated)?);
    assert_eq!(stdfs::read(root.join(LINK))?, b"tagged audio");
    Ok(())
}

#[test]
fn target_ownership_accepts_in_place_edits_and_rejects_replaced_entries_and_ancestry() -> Result<()>
{
    let (_temp, root) = fixture()?;
    let receipt = done(advance(&root, &stage(&root, create(&root)?)?)?);
    let receipt = roundtrip(&receipt)?;
    assert!(owns_target(&root, &receipt)?);
    stdfs::write(root.join(TRACK), b"longer bytes on the original inode")?;
    assert!(owns_alias(&root, &receipt)?);
    assert!(!verify(&root, &receipt, TRACK, receipt.target_identity())?);
    if cfg!(target_vendor = "apple") || receipt.target.born.is_some() {
        assert!(owns_target(&root, &receipt)?);
    } else {
        assert!(owns_target(&root, &receipt).is_err());
    }

    stdfs::rename(root.join(TRACK), root.join(MOVED))?;
    assert!(!owns_target(&root, &receipt)?);
    let moved = identity(&root, MOVED)?;
    if cfg!(target_vendor = "apple") || receipt.target.born.is_some() {
        assert!(owns_relocated_target(&root, &receipt, MOVED, &moved)?);
    } else {
        assert!(owns_relocated_target(&root, &receipt, MOVED, &moved).is_err());
    }
    assert!(!owns_relocated_target(
        &root,
        &receipt,
        MOVED,
        receipt.target_identity()
    )?);
    stdfs::write(root.join(TRACK), b"foreign bytes")?;
    assert!(!owns_target(&root, &receipt)?);
    assert!(!owns_relocated_target(
        &root,
        &receipt,
        TRACK,
        &identity(&root, TRACK)?
    )?);
    stdfs::remove_file(root.join(TRACK))?;
    symlink("new.flac", root.join(TRACK))?;
    assert!(!owns_target(&root, &receipt)?);
    assert!(!owns_relocated_target(&root, &receipt, TRACK, &moved)?);

    stdfs::remove_file(root.join(TRACK))?;
    stdfs::rename(root.join("music"), root.join("former"))?;
    stdfs::create_dir(root.join("music"))?;
    stdfs::rename(root.join("former/new.flac"), root.join(TRACK))?;
    assert!(!owns_target(&root, &receipt)?);
    assert!(owns_alias(&root, &receipt)?);
    Ok(())
}

#[test]
fn preflight_rejects_recreated_symlink_with_the_same_contents() -> Result<()> {
    let (_temp, root) = fixture()?;
    let old = done(advance(&root, &stage(&root, create(&root)?)?)?);
    stdfs::write(root.join(MOVED), b"replacement")?;
    let new = identity(&root, MOVED)?;
    let ready = stage(&root, prepared(prepare_retarget(&root, &old, MOVED, &new)?))?;

    stdfs::remove_file(root.join(LINK))?;
    symlink(&old.link.relative, root.join(LINK))?;
    assert!(!verify(&root, &old, TRACK, old.target_identity())?);
    assert!(matches!(
        prepare_retarget(&root, &old, MOVED, &new)?,
        Preparation::Conflict(_)
    ));
    assert!(matches!(advance(&root, &ready)?, Step::Conflict(_)));
    assert!(!root.join(PARENT).join(temp(&ready)).exists());
    assert_eq!(stdfs::read(root.join(LINK))?, b"original audio");
    Ok(())
}

#[test]
fn exchange_recovery_restores_foreign_occupant_even_when_new_target_is_gone() -> Result<()> {
    let (_temp, root) = fixture()?;
    let old = done(advance(&root, &stage(&root, create(&root)?)?)?);
    stdfs::write(root.join(MOVED), b"replacement")?;
    let new = identity(&root, MOVED)?;
    let staged = stage(&root, prepared(prepare_retarget(&root, &old, MOVED, &new)?))?;
    let (parent, name) = open_parent(&root, LINK)?;
    let stage_dir = open_directory(&root, &relative_path(PARENT, &temp(&staged)))?;

    // A writer replaces the verified link between the final check and exchange.
    stdfs::remove_file(root.join(LINK))?;
    stdfs::write(root.join(LINK), b"foreign audio")?;
    fs::renameat_with(&stage_dir, SLOT, &parent, name, RenameFlags::EXCHANGE)?;
    stdfs::remove_file(root.join(MOVED))?;
    assert!(matches!(
        advance(&root, &roundtrip(&staged)?)?,
        Step::Conflict(_)
    ));
    assert_eq!(stdfs::read(root.join(LINK))?, b"foreign audio");
    assert!(!root.join(PARENT).join(temp(&staged)).exists());
    assert!(matches!(advance(&root, &staged)?, Step::Conflict(_)));
    Ok(())
}

#[test]
fn pins_existing_and_checkpointed_ancestors_and_rejects_link_targets() -> Result<()> {
    let (_temp, root) = fixture()?;
    let intent = create(&root)?;
    let dir = next(advance(&root, &intent)?);
    stdfs::rename(root.join("albums/Artist"), root.join("albums/Old"))?;
    stdfs::create_dir(root.join("albums/Artist"))?;
    assert!(matches!(advance(&root, &dir)?, Step::Conflict(_)));

    stdfs::rename(root.join("albums"), root.join("elsewhere"))?;
    symlink(root.join("elsewhere"), root.join("albums"))?;
    assert!(matches!(advance(&root, &intent)?, Step::Conflict(_)));
    assert!(!root.join("elsewhere/Artist/Compilation").exists());

    symlink("original.flac", root.join(MOVED))?;
    assert!(matches!(
        prepare_create(&root, "link.flac", "", MOVED, &identity(&root, TRACK)?)?,
        Preparation::Conflict(_)
    ));
    assert!(matches!(
        prepare_create(
            &root,
            "other/escaped.flac",
            "music",
            TRACK,
            &identity(&root, TRACK)?
        )?,
        Preparation::Conflict(_)
    ));
    Ok(())
}

#[test]
fn leaves_uncheckpointed_stage_and_never_replaces_occupied_destination() -> Result<()> {
    let (_temp, root) = fixture()?;
    stdfs::create_dir_all(root.join(PARENT))?;
    let intent = create(&root)?;
    let abandoned = next(advance(&root, &intent)?);
    let retry = next(advance(&root, &intent)?);
    assert_ne!(abandoned.token, retry.token);
    assert!(root.join(PARENT).join(temp(&abandoned)).exists());
    let staged = stage(&root, retry)?;
    symlink("foreign.flac", root.join(LINK))?;
    assert!(matches!(advance(&root, &staged)?, Step::Conflict(_)));
    assert_eq!(
        stdfs::read_link(root.join(LINK))?,
        Path::new("foreign.flac")
    );
    Ok(())
}

#[test]
fn keeps_displaced_link_pending_when_public_alias_or_target_changes() -> Result<()> {
    for changed in [LINK, MOVED] {
        let (_temp, root) = fixture()?;
        let old = done(advance(&root, &stage(&root, create(&root)?)?)?);
        stdfs::write(root.join(MOVED), b"new target audio")?;
        let new = identity(&root, MOVED)?;
        let intent = prepared(prepare_retarget(&root, &old, MOVED, &new)?);
        assert!(!intent.may_have_published());
        let ready = roundtrip(&stage(&root, intent)?)?;
        assert!(ready.may_have_published());
        let slot = ready.staging_path();
        assert_eq!(
            slot,
            relative_path(&relative_path(PARENT, &temp(&ready)), SLOT)
        );

        let (parent, name) = open_parent(&root, LINK)?;
        let (workspace, slot_name) = open_parent(&root, &slot)?;
        fs::renameat_with(&workspace, slot_name, &parent, name, RenameFlags::EXCHANGE)?;

        let backup = root.join("held");
        stdfs::rename(root.join(changed), &backup)?;
        stdfs::write(root.join(changed), b"foreign data")?;
        for _ in 0..2 {
            assert!(matches!(advance(&root, &ready)?, Step::Pending(_)));
            assert_eq!(stdfs::read(root.join(changed))?, b"foreign data");
            assert_eq!(
                stdfs::read_link(root.join(&slot))?,
                Path::new(&old.link.relative)
            );
        }

        stdfs::rename(&backup, root.join(changed))?;
        let recovered = done(advance(&root, &ready)?);
        assert!(verify(&root, &recovered, MOVED, &new)?);
        assert!(stdfs::symlink_metadata(root.join(&slot)).is_err());
    }
    Ok(())
}

#[test]
fn unsupported_promotion_cleans_only_its_own_staged_symlink() -> Result<()> {
    for (retarget, error) in [
        (false, Errno::NOSYS),
        (true, Errno::OPNOTSUPP),
        (true, Errno::NOTSUP),
    ] {
        let (_temp, root) = fixture()?;
        let (ready, prior) = if retarget {
            let receipt = done(advance(&root, &stage(&root, create(&root)?)?)?);
            stdfs::write(root.join(MOVED), b"new target audio")?;
            let intent = prepared(prepare_retarget(
                &root,
                &receipt,
                MOVED,
                &identity(&root, MOVED)?,
            )?);
            (stage(&root, intent)?, Some(receipt))
        } else {
            (stage(&root, create(&root)?)?, None)
        };
        let slot = root.join(ready.staging_path());
        let stage_dir = slot.parent().context("expected staging directory")?;
        stdfs::write(stage_dir.join("unrelated"), b"unrelated data")?;

        let result = advance_with(&root, &ready, false, |_, _, dir, name, flags| {
            if retarget {
                assert_eq!(flags, RenameFlags::EXCHANGE);
            } else {
                assert_eq!(flags, RenameFlags::NOREPLACE);
                // A foreign link arrives after the final observation.
                fs::symlinkat("foreign.flac", dir, name)?;
            }
            Err(error)
        })?;
        let Step::Unsupported(detail) = result else {
            panic!("expected unsupported promotion, got {result:?}");
        };
        assert_eq!(detail.downcast_ref::<Errno>(), Some(&error));
        assert!(format!("{detail:#}").contains(LINK));
        assert!(stdfs::symlink_metadata(&slot).is_err());
        assert_eq!(stdfs::read(stage_dir.join("unrelated"))?, b"unrelated data");
        if let Some(prior) = prior {
            assert!(verify(&root, &prior, TRACK, prior.target_identity())?);
        } else {
            assert_eq!(
                stdfs::read_link(root.join(LINK))?,
                Path::new("foreign.flac")
            );
        }
    }
    Ok(())
}

#[test]
fn permission_error_leaves_ready_checkpoint_replayable() -> Result<()> {
    let (_temp, root) = fixture()?;
    let ready = stage(&root, create(&root)?)?;
    let result = advance_with(&root, &ready, false, |_, _, _, _, _| Err(Errno::ACCESS));
    assert_eq!(
        result.unwrap_err().downcast_ref::<Errno>(),
        Some(&Errno::ACCESS)
    );
    assert!(ready.may_have_published());
    assert!(stdfs::read_link(root.join(ready.staging_path())).is_ok());
    assert!(!root.join(LINK).exists());
    let receipt = done(advance(&root, &ready)?);
    assert!(verify(&root, &receipt, TRACK, receipt.target_identity())?);
    Ok(())
}

#[test]
fn unsupported_rollback_preserves_displaced_foreign_file_until_retry() -> Result<()> {
    let (_temp, root) = fixture()?;
    let old = done(advance(&root, &stage(&root, create(&root)?)?)?);
    stdfs::write(root.join(MOVED), b"new target audio")?;
    let intent = prepared(prepare_retarget(
        &root,
        &old,
        MOVED,
        &identity(&root, MOVED)?,
    )?);
    let ready = stage(&root, intent)?;
    let slot = ready.staging_path();
    let (dir, name) = open_parent(&root, LINK)?;
    let (workspace, slot_name) = open_parent(&root, &slot)?;

    stdfs::remove_file(root.join(LINK))?;
    stdfs::write(root.join(LINK), b"foreign audio")?;
    fs::renameat_with(&workspace, slot_name, &dir, name, RenameFlags::EXCHANGE)?;
    assert!(matches!(
        advance_with(&root, &ready, false, |_, _, _, _, flags| {
            assert_eq!(flags, RenameFlags::EXCHANGE);
            Err(Errno::OPNOTSUPP)
        })?,
        Step::Pending(_)
    ));
    assert_eq!(stdfs::read(root.join(&slot))?, b"foreign audio");
    assert_eq!(stdfs::read(root.join(LINK))?, b"new target audio");

    assert!(matches!(advance(&root, &ready)?, Step::Conflict(_)));
    assert_eq!(stdfs::read(root.join(LINK))?, b"foreign audio");
    assert!(stdfs::symlink_metadata(root.join(&slot)).is_err());
    Ok(())
}

#[test]
fn reconcile_ignores_unpublished_work_and_recovers_a_direct_companion_link() -> Result<()> {
    let (_temp, root) = fixture()?;
    let target = "music/original.en.srt";
    let alias = "albums/Nested/01.en.SRT";
    stdfs::write(root.join(target), b"subtitles")?;
    let expected = identity(&root, target)?;
    let planned = prepared(prepare_create(&root, alias, "albums", target, &expected)?);
    assert!(reconcile(&root, &planned)?.is_none());
    assert!(!root.join("albums/Nested").exists());
    let ready = stage(&root, planned)?;
    assert!(reconcile(&root, &ready)?.is_none());
    assert!(stdfs::symlink_metadata(root.join(alias)).is_err());

    let staged = ready.staging_path();
    let (workspace, slot) = open_parent(&root, &staged)?;
    let (dir, name) = open_parent(&root, alias)?;
    fs::renameat_with(&workspace, slot, &dir, name, RenameFlags::NOREPLACE)?;
    let receipt = done(reconcile(&root, &roundtrip(&ready)?)?.context("Expected replay step")?);
    assert!(verify(&root, &receipt, target, &expected)?);
    assert!(points_to(&root, alias, target)?);

    let user = "albums/Nested/user.srt";
    symlink("../.././music/original.en.srt", root.join(user))?;
    assert!(points_to(&root, user, target)?);
    assert!(!owns_alias(
        &root,
        &Receipt {
            link_path: user.into(),
            ..receipt
        }
    )?);
    assert!(!points_to(&root, user, alias)?);
    Ok(())
}

fn removal_checkpoint(step: RemovalStep) -> Removal {
    match step {
        RemovalStep::Checkpoint(next) => next,
        other => panic!("expected removal checkpoint, got {other:?}"),
    }
}

#[test]
fn removal_replays_quarantine_and_never_unlinks_a_user_alias() -> Result<()> {
    let (_temp, root) = fixture()?;
    let receipt = done(advance(&root, &stage(&root, create(&root)?)?)?);
    let user = root.join(PARENT).join("manual.flac");
    symlink(&receipt.link.relative, &user)?;
    stdfs::remove_file(root.join(TRACK))?;
    assert!(owns_alias(&root, &receipt)?);
    assert!(!owns_target(&root, &receipt)?);
    let prepared = prepare_remove(&receipt);
    let reserved = removal_checkpoint(advance_remove(&root, &roundtrip(&prepared)?)?);
    assert!(owns_alias(&root, &receipt)?);
    let staged = reserved.staging_path();
    if receipt.link.inode.born.is_some() {
        // This replay can verify the rename without a live pin when birth time is known.
        let (workspace, slot) = open_parent(&root, &staged)?;
        let (dir, name) = open_parent(&root, LINK)?;
        fs::renameat_with(&dir, name, &workspace, slot, RenameFlags::NOREPLACE)?;
    }
    let quarantined = removal_checkpoint(advance_remove(&root, &roundtrip(&reserved)?)?);
    assert!(matches!(
        advance_remove(&root, &quarantined)?,
        RemovalStep::Removed
    ));
    assert!(matches!(
        advance_remove(&root, &roundtrip(&quarantined)?)?,
        RemovalStep::Removed
    ));
    assert!(matches!(
        advance_remove(&root, &prepared)?,
        RemovalStep::Missing
    ));
    assert!(stdfs::symlink_metadata(root.join(LINK)).is_err());
    assert!(stdfs::symlink_metadata(root.join(staged)).is_err());
    assert_eq!(stdfs::read_link(user)?, Path::new(&receipt.link.relative));
    Ok(())
}

#[test]
fn removal_preserves_changed_aliases_and_restores_a_displaced_foreign_entry() -> Result<()> {
    for displaced in [false, true] {
        let (_temp, root) = fixture()?;
        let receipt = done(advance(&root, &stage(&root, create(&root)?)?)?);
        stdfs::remove_file(root.join(TRACK))?;
        let reserved = removal_checkpoint(advance_remove(&root, &prepare_remove(&receipt))?);
        stdfs::rename(root.join(LINK), root.join("kept"))?;
        stdfs::write(root.join(LINK), b"foreign")?;
        let staged = reserved.staging_path();
        if displaced {
            // A foreign entry was caught between a final observation and the move.
            let (workspace, slot) = open_parent(&root, &staged)?;
            let (dir, name) = open_parent(&root, LINK)?;
            fs::renameat_with(&dir, name, &workspace, slot, RenameFlags::NOREPLACE)?;
        }
        assert!(matches!(
            advance_remove(&root, &roundtrip(&reserved)?)?,
            RemovalStep::Changed
        ));
        assert_eq!(stdfs::read(root.join(LINK))?, b"foreign");
        assert!(stdfs::symlink_metadata(root.join(staged)).is_err());
        assert_eq!(
            stdfs::read_link(root.join("kept"))?,
            Path::new(&receipt.link.relative)
        );
    }
    Ok(())
}
