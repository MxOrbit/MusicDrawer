use super::*;

fn prepare(root: &Path, path: &str) -> Result<Stage> {
    let (parent, name) = open_parent(root, path)?;
    let stat = read_entry(&parent, name)?.expect("test operand");
    Stage::prepare(
        root,
        path,
        CleanupEntryKind::File,
        &stat,
        false,
        &parent.ancestors,
    )
}

fn advance(stage: &Stage, root: &Path, cancel_only: bool) -> Result<Step> {
    stage.step(root, cancel_only, |_, _| Ok(()), |_, _, _| Ok(()))
}

#[test]
fn cancellation_restores_staged_deletion_and_can_reconcile_again() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    std::fs::write(root.join("candidate"), "original")?;
    let prepared = prepare(&root, "candidate")?;
    let Step::Moved(moved) = advance(&prepared, &root, false)? else {
        panic!("expected reversible staging");
    };
    assert!(!root.join("candidate").exists());
    assert!(matches!(advance(&moved, &root, true)?, Step::Restored));
    assert_eq!(std::fs::read(root.join("candidate"))?, b"original");
    assert!(matches!(advance(&moved, &root, true)?, Step::Restored));
    Ok(())
}

#[test]
fn missing_workspace_without_unlink_authorization_is_unknown() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    std::fs::write(root.join("candidate"), "original")?;
    let prepared = prepare(&root, "candidate")?;
    let Step::Moved(moved) = advance(&prepared, &root, false)? else {
        panic!("expected reversible staging");
    };
    let workspace = root.join(moved.workspace_path());
    std::fs::remove_file(workspace.join(SLOT))?;
    std::fs::remove_dir(workspace)?;
    let attempted = advance(&moved, &root, true);
    assert!(matches!(attempted, Err(error) if error.is::<CleanupEvidenceConflict>()));
    Ok(())
}

#[test]
fn replay_after_unlink_preserves_new_public_occupant() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    std::fs::write(root.join("candidate"), "original")?;
    let prepared = prepare(&root, "candidate")?;
    let Step::Moved(moved) = advance(&prepared, &root, false)? else {
        panic!("expected reversible staging");
    };
    let Step::Moved(authorized) = advance(&moved, &root, false)? else {
        panic!("expected durable unlink authorization");
    };
    let Step::Finished(effect) = advance(&authorized, &root, false)? else {
        panic!("expected verified removal");
    };
    std::fs::write(root.join("candidate"), "new occupant")?;
    let Step::Finished(recovered) = advance(&authorized, &root, true)? else {
        panic!("expected existing effect");
    };
    assert_eq!(effect.freed, recovered.freed);
    assert_eq!(std::fs::read(root.join("candidate"))?, b"new occupant");
    Ok(())
}

#[test]
fn allocated_blocks_are_reported_only_when_the_last_hardlink_is_removed() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let first = root.join("first");
    let last = root.join("last");
    std::fs::write(&first, vec![1u8; 32768])?;
    std::fs::hard_link(&first, &last)?;
    let blocks = i64::try_from(std::fs::metadata(&first)?.blocks())? * 512;
    for (path, expected) in [("first", 0), ("last", blocks)] {
        let prepared = prepare(&root, path)?;
        let Step::Moved(moved) = advance(&prepared, &root, false)? else {
            panic!("expected reversible staging");
        };
        let Step::Moved(authorized) = advance(&moved, &root, false)? else {
            panic!("expected durable unlink authorization");
        };
        let Step::Finished(effect) = advance(&authorized, &root, false)? else {
            panic!("expected verified removal");
        };
        assert_eq!(effect.freed, Some(expected));
    }
    Ok(())
}
