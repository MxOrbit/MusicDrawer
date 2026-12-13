use std::fs::{self as stdfs, FileTimes};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

use super::*;

struct Library {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Library {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        stdfs::create_dir(root.join("Copies"))?;
        stdfs::write(root.join("Keep.wav"), b"1234")?;
        stdfs::write(root.join("Copies/Song.flac"), b"1234")?;
        Ok(Self { _temp: temp, root })
    }

    fn evidence(&self, path: &str) -> Result<Evidence> {
        let expected = super::super::identity(&self.root, path)?;
        let digest = blake3::hash(&stdfs::read(self.root.join(path))?)
            .to_hex()
            .to_string();
        capture(&self.root, path, &expected, &digest)?.context("capture")
    }

    fn keeper(&self) -> Result<Evidence> {
        self.evidence("Keep.wav")
    }

    fn chosen(&self) -> Result<Evidence> {
        self.evidence("Copies/Song.flac")
    }

    fn intent(&self, selected: &[Evidence], keepers: &[Evidence]) -> Result<Intent> {
        let preview = preview(&self.root, selected, keepers)?.context("preview")?;
        prepare(&self.root, selected, keepers, &preview.token)?.context("prepare")
    }

    fn standard_intent(&self) -> Result<Intent> {
        self.intent(&[self.chosen()?], &[self.keeper()?])
    }

    fn advance(&self, intent: &Intent, verify_content: bool) -> Result<Intent> {
        checkpoint(advance(&self.root, intent, verify_content)?)
    }

    fn finish(&self, mut intent: Intent) -> Result<(Step, Intent)> {
        for first in std::iter::once(true).chain(std::iter::repeat_n(false, 30)) {
            match advance(&self.root, &intent, first)? {
                Step::Checkpoint(next) => intent = round_trip(&next)?,
                step => return Ok((step, intent)),
            }
        }
        anyhow::bail!("deletion did not converge");
    }
}

fn round_trip(intent: &Intent) -> Result<Intent> {
    Ok(serde_json::from_slice(&serde_json::to_vec(intent)?)?)
}

fn checkpoint(step: Step) -> Result<Intent> {
    match step {
        Step::Checkpoint(next) => round_trip(&next),
        other => anyhow::bail!("expected checkpoint, got {other:?}"),
    }
}

#[test]
fn preview_and_delete_exclusive_lyrics_once_alongside_attachments() -> Result<()> {
    let library = Library::new()?;
    for suffix in ["mP3", "LrC", "jpg", "nfo", "txt"] {
        stdfs::write(library.root.join(format!("Copies/Song.{suffix}")), b"1234")?;
    }
    let first = library.chosen()?;
    let second = library.evidence("Copies/Song.mP3")?;
    let keepers = [library.keeper()?];
    let reverse = [second.clone(), first.clone()];
    let selected = [first, second];
    let before = preview(&library.root, &selected, &keepers)?.context("preview")?;
    let reversed = preview(&library.root, &reverse, &keepers)?.context("reverse preview")?;
    assert_eq!(before.token, reversed.token);
    assert_eq!(before.audio, ["Copies/Song.flac", "Copies/Song.mP3"]);
    assert_eq!(before.lyrics, ["Copies/Song.LrC"]);
    let (step, intent) = library.finish(library.intent(&selected, &keepers)?)?;
    assert!(matches!(step, Step::Done));
    assert_eq!(intent.deleted_audio(), before.audio);
    for path in before.audio.iter().chain(&before.lyrics) {
        assert!(!library.root.join(path).exists(), "{path}");
    }
    for path in [
        "Keep.wav",
        "Copies/Song.jpg",
        "Copies/Song.nfo",
        "Copies/Song.txt",
    ] {
        assert_eq!(stdfs::read(library.root.join(path))?, b"1234");
    }
    assert_eq!(stdfs::read_dir(library.root.join("Copies"))?.count(), 3);
    Ok(())
}

#[test]
fn unselected_audio_and_audio_symlinks_protect_shared_lyrics() -> Result<()> {
    for symlink_owner in [false, true] {
        let library = Library::new()?;
        stdfs::write(library.root.join("Copies/Song.LRC"), b"lyric")?;
        let owner = library.root.join("Copies/song.AAC");
        if symlink_owner {
            symlink("../Keep.wav", &owner)?;
        } else {
            stdfs::write(&owner, b"other audio")?;
        }
        let selected = &[library.chosen()?];
        let keepers = &[library.keeper()?];
        let preview = preview(&library.root, selected, keepers)?.context("preview")?;
        assert!(preview.lyrics.is_empty());
        let (step, _) = library.finish(library.intent(selected, keepers)?)?;
        assert!(matches!(step, Step::Done));
        assert_eq!(stdfs::read(library.root.join("Copies/Song.LRC"))?, b"lyric");
        assert!(owner.exists());
    }
    Ok(())
}

#[test]
fn unsafe_lyric_evidence_does_not_hide_valid_audio_at_scan() -> Result<()> {
    let library = Library::new()?;
    let lyric = library.root.join("Copies/Song.LRC");
    symlink("../Keep.wav", &lyric)?;
    let selected = [library.chosen()?];
    let kept = [library.keeper()?];
    assert_eq!(selected[0].lyrics, Lyrics::Unsafe);
    assert!(preview(&library.root, &selected, &kept)?.is_none());
    stdfs::write(library.root.join("Copies/Song.mp3"), b"another")?;
    let result = preview(&library.root, &selected, &kept)?.context("shared unsafe lyric")?;
    assert!(result.lyrics.is_empty());
    assert_eq!(stdfs::read_link(lyric)?, Path::new("../Keep.wav"));
    Ok(())
}

#[test]
fn selection_and_keepers_cannot_alias_one_inode() -> Result<()> {
    let library = Library::new()?;
    let path = "Copies/Song.flac";
    stdfs::hard_link(library.root.join(path), library.root.join("HardLink.wav"))?;
    let selected = [library.chosen()?];
    let alias = library.evidence("HardLink.wav")?;
    assert!(preview(&library.root, &selected, &[alias])?.is_none());
    let alternate_spelling = "copies/SONG.FLAC";
    if library.root.join(alternate_spelling).is_file() {
        let alias = library.evidence(alternate_spelling)?;
        assert!(preview(&library.root, &selected, &[alias])?.is_none());
    }
    assert!(preview(&library.root, &selected, &selected)?.is_none());
    Ok(())
}

#[test]
fn stale_lyric_at_preview_and_after_confirmation_is_untouched() -> Result<()> {
    let library = Library::new()?;
    let lyric = library.root.join("Copies/Song.LRC");
    stdfs::write(&lyric, b"old lyric")?;
    let selected = [library.chosen()?];
    let kept = [library.keeper()?];
    let old_preview = preview(&library.root, &selected, &kept)?.context("preview")?;
    let intent = library.intent(&selected, &kept)?;
    stdfs::rename(&lyric, library.root.join("Saved.LRC"))?;
    stdfs::write(&lyric, b"replacement")?;
    assert!(preview(&library.root, &selected, &kept)?.is_none());
    assert!(prepare(&library.root, &selected, &kept, &old_preview.token)?.is_none());
    assert!(matches!(
        advance(&library.root, &intent, true)?,
        Step::Conflict(_)
    ));
    assert_eq!(stdfs::read(lyric)?, b"replacement");
    assert_eq!(stdfs::read(library.root.join("Copies/Song.flac"))?, b"1234");
    Ok(())
}

#[test]
fn scan_hash_rejects_in_place_edits_with_same_size_and_mtime() -> Result<()> {
    for edited in ["Keep.wav", "Copies/Song.flac"] {
        let library = Library::new()?;
        let path = library.root.join(edited);
        let before = super::super::identity(&library.root, edited)?;
        let old_digest = blake3::hash(b"1234").to_hex().to_string();
        let mtime = stdfs::metadata(&path)?.modified()?;
        stdfs::write(&path, b"9876")?;
        File::options()
            .write(true)
            .open(&path)?
            .set_times(FileTimes::new().set_modified(mtime))?;
        // The scanner can have observed the old bytes just before evidence
        // capture, even though its coarse FileIdentity still matches.
        let edited_evidence =
            capture(&library.root, edited, &before, &old_digest)?.context("same size and mtime")?;
        let selected = if edited == "Keep.wav" {
            library.chosen()?
        } else {
            edited_evidence.clone()
        };
        let keeper = if edited == "Keep.wav" {
            edited_evidence
        } else {
            library.keeper()?
        };
        let intent = library.intent(&[selected], &[keeper])?;
        assert!(matches!(
            advance(&library.root, &intent, true)?,
            Step::Conflict(_)
        ));
        assert!(library.root.join("Copies/Song.flac").exists());
        assert!(library.root.join("Keep.wav").exists());
    }
    Ok(())
}

#[test]
fn rotating_locks_report_the_actual_operands_at_each_saved_step() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};
    let library = Library::new()?;
    let selected = "Copies/Song.flac";
    let kept = "Keep.wav";
    let original = File::open(library.root.join(selected))?;
    let keeper = File::open(library.root.join(kept))?;
    let reserved = library.advance(&library.standard_intent()?, true)?;
    let blockers = |step: &Intent| -> Result<BTreeSet<PathBuf>> {
        let error = advance(&library.root, step, true).unwrap_err();
        Ok(error.downcast::<LockedOperands>()?.0)
    };
    let rotate = |step: &Intent| -> Result<()> {
        flock(&original, FlockOperation::NonBlockingLockExclusive)?;
        assert_eq!(blockers(step)?, BTreeSet::from([selected.into()]));
        flock(&keeper, FlockOperation::NonBlockingLockExclusive)?;
        assert_eq!(
            blockers(step)?,
            BTreeSet::from([selected.into(), kept.into()])
        );
        flock(&original, FlockOperation::Unlock)?;
        assert_eq!(blockers(step)?, BTreeSet::from([kept.into()]));
        flock(&keeper, FlockOperation::Unlock)?;
        Ok(())
    };
    rotate(&reserved)?;
    let staged = library.advance(&reserved, false)?;
    rotate(&round_trip(&staged)?)?;
    assert!(matches!(library.finish(staged)?.0, Step::Done));
    Ok(())
}

#[test]
fn locks_taken_after_confirmation_block_both_stage_and_unlink_on_replay() -> Result<()> {
    use super::super::activity::MoveBusy;
    use rustix::fs::{FlockOperation, flock};
    use std::os::unix::fs::MetadataExt;

    let library = Library::new()?;
    let selected = library.root.join("Copies/Song.flac");
    let original = File::open(&selected)?;
    let keeper = File::open(library.root.join("Keep.wav"))?;
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    for file in [&original, &keeper] {
        flock(file, FlockOperation::NonBlockingLockExclusive)?;
        assert!(
            advance(&library.root, &reserved, false)
                .unwrap_err()
                .is::<MoveBusy>()
        );
        assert!(reserved.unpublished(&library.root)?);
        assert!(selected.is_file());
        flock(file, FlockOperation::Unlock)?;
    }
    let staged = library.advance(&reserved, true)?;
    assert!(!reserved.unpublished(&library.root)?);
    let slot = library.root.join(staged.staging_path().unwrap()).join(SLOT);
    for file in [&original, &keeper] {
        flock(file, FlockOperation::NonBlockingLockExclusive)?;
        assert!(
            advance(&library.root, &round_trip(&staged)?, true)
                .unwrap_err()
                .is::<MoveBusy>()
        );
        assert_eq!(original.metadata()?.nlink(), 1);
        assert_eq!(stdfs::read(&slot)?, b"1234");
        flock(file, FlockOperation::Unlock)?;
    }
    assert!(matches!(library.finish(staged)?.0, Step::Done));
    assert_eq!(original.metadata()?.nlink(), 0);
    Ok(())
}

#[test]
fn restart_after_staging_unlink_and_completion_ack_loss() -> Result<()> {
    let library = Library::new()?;
    let original = library.root.join("Copies/Song.flac");
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    let staged = library.advance(&reserved, false)?;
    assert!(!original.exists());
    let staged = if intent.entries[0].stamp.born.is_some() {
        // The process died before saving that the stage rename had happened.
        library.advance(&reserved, true)?
    } else {
        staged
    };
    let removed = library.advance(&staged, false)?;
    assert_eq!(removed.deleted_audio(), ["Copies/Song.flac"]);
    // Replay the exact Staged JSON against the already unlinked workspace.
    let recovered = library.advance(&staged, true)?;
    assert_eq!(removed.deleted_audio(), recovered.deleted_audio());
    // A new import at the old path may arrive before the final DB ack.
    stdfs::write(&original, b"new import")?;
    assert!(matches!(
        advance(&library.root, &recovered, true)?,
        Step::Done
    ));
    assert!(matches!(
        advance(&library.root, &recovered, true)?,
        Step::Done
    ));
    assert_eq!(stdfs::read(original)?, b"new import");
    assert_eq!(stdfs::read(library.root.join("Keep.wav"))?, b"1234");
    Ok(())
}

#[test]
fn late_foreign_replacement_raced_into_stage_is_restored_without_unlink() -> Result<()> {
    let library = Library::new()?;
    let original = library.root.join("Copies/Song.flac");
    let saved = library.root.join("Other.flac");
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    let stopped = checkpoint(advance_with(
        &library.root,
        &reserved,
        false,
        |dir, name, stage| {
            stdfs::rename(&original, &saved).unwrap();
            symlink("../Keep.wav", &original).unwrap();
            fs::renameat_with(dir, name, stage, SLOT, RenameFlags::NOREPLACE)
        },
    )?)?;
    assert!(matches!(
        advance(&library.root, &stopped, true)?,
        Step::Conflict(_)
    ));
    assert_eq!(stdfs::read_link(original)?, Path::new("../Keep.wav"));
    assert_eq!(stdfs::read(saved)?, b"1234");
    assert_eq!(stdfs::read_dir(library.root.join("Copies"))?.count(), 1);
    Ok(())
}

#[test]
fn two_occupants_at_restore_are_preserved_as_pending() -> Result<()> {
    let library = Library::new()?;
    let original = library.root.join("Copies/Song.flac");
    let saved = library.root.join("Original.flac");
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    let step = advance_with(&library.root, &reserved, false, |dir, name, stage| {
        stdfs::rename(&original, &saved).unwrap();
        stdfs::write(&original, b"first import").unwrap();
        fs::renameat_with(dir, name, stage, SLOT, RenameFlags::NOREPLACE)?;
        stdfs::write(&original, b"second import").unwrap();
        Ok(())
    })?;
    assert!(matches!(step, Step::Pending(reason) if reason.contains("original path")));
    assert!(matches!(
        advance(&library.root, &reserved, true)?,
        Step::Pending(_)
    ));
    let stage = library.root.join(reserved.staging_path().context("stage")?);
    assert_eq!(stdfs::read(stage.join(SLOT))?, b"first import");
    assert_eq!(stdfs::read(original)?, b"second import");
    assert_eq!(stdfs::read(saved)?, b"1234");
    Ok(())
}

#[test]
fn disappearing_keeper_after_staging_restores_selected_audio() -> Result<()> {
    let library = Library::new()?;
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    let staged = library.advance(&reserved, false)?;
    let original = library.root.join("Copies/Song.flac");
    assert!(!original.exists());
    stdfs::rename(
        library.root.join("Keep.wav"),
        library.root.join("NewKeep.wav"),
    )?;
    let (step, intent) = library.finish(staged)?;
    assert!(matches!(step, Step::Conflict(Some(reason)) if reason.contains("Keep.wav")));
    assert!(intent.deleted_audio().is_empty());
    assert_eq!(stdfs::read(original)?, b"1234");
    Ok(())
}

#[test]
fn recovery_reports_restored_entry_when_stopped_checkpoint_was_lost() -> Result<()> {
    let library = Library::new()?;
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    let staged = library.advance(&reserved, false)?;
    let path = "Copies/Song.flac";
    let workspace = library.root.join(staged.staging_path().context("stage")?);
    stdfs::rename(
        library.root.join("Keep.wav"),
        library.root.join("NewKeep.wav"),
    )?;

    // Run the real rollback and simulate a crash before persisting Stopped.
    let lost = library.advance(&staged, false)?;
    assert!(matches!(lost.phase, Phase::Stopped { .. }));
    assert_eq!(stdfs::read(library.root.join(path))?, b"1234");
    assert!(!workspace.join(SLOT).exists());

    let (step, finished) = library.finish(staged)?;
    let Step::Conflict(Some(diagnostic)) = step else {
        anyhow::bail!("expected the observed recovery conflict, got {step:?}");
    };
    assert!(diagnostic.contains(path), "{diagnostic}");
    assert!(diagnostic.contains("staging slot empty"), "{diagnostic}");
    assert!(!diagnostic.contains("Keep.wav"), "{diagnostic}");
    assert!(finished.deleted_audio().is_empty());
    assert_eq!(stdfs::read(library.root.join(path))?, b"1234");
    assert_eq!(stdfs::read(library.root.join("NewKeep.wav"))?, b"1234");
    assert!(!workspace.exists());
    Ok(())
}

#[test]
fn replacement_after_unlink_without_ack_remains_pending() -> Result<()> {
    let library = Library::new()?;
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    let staged = library.advance(&reserved, false)?;
    let _removed = library.advance(&staged, false)?;
    let original = library.root.join("Copies/Song.flac");
    stdfs::write(&original, b"new import")?;
    assert!(matches!(
        advance(&library.root, &staged, true)?,
        Step::Pending(_)
    ));
    assert_eq!(stdfs::read(original)?, b"new import");
    Ok(())
}

#[test]
fn new_audio_owner_after_lyric_staging_restores_lyrics() -> Result<()> {
    let library = Library::new()?;
    let lyric = library.root.join("Copies/Song.LRC");
    stdfs::write(&lyric, b"lyrics")?;
    let mut intent = library.standard_intent()?;
    for _ in 0..6 {
        intent = library.advance(&intent, false)?;
    }
    assert!(matches!(intent.phase, Phase::Staged { .. }));
    assert!(!lyric.exists());
    stdfs::write(library.root.join("Copies/Song.m4a"), b"new owner")?;
    let (step, intent) = library.finish(intent)?;
    assert!(matches!(step, Step::Conflict(_)));
    assert_eq!(intent.deleted_audio(), ["Copies/Song.flac"]);
    assert_eq!(stdfs::read(lyric)?, b"lyrics");
    Ok(())
}

#[test]
fn denied_pre_mutation_rename_finishes_without_removal() -> Result<()> {
    for error in [Errno::ACCESS, Errno::PERM, Errno::ROFS] {
        let library = Library::new()?;
        let reserved = library.advance(&library.standard_intent()?, true)?;
        let stopped = checkpoint(advance_with(&library.root, &reserved, false, |_, _, _| {
            Err(error)
        })?)?;
        assert!(matches!(
            advance(&library.root, &stopped, true)?,
            Step::Conflict(Some(reason)) if reason.contains(&error.to_string())
        ));
        assert_eq!(stdfs::read(library.root.join("Copies/Song.flac"))?, b"1234");
        assert_eq!(stdfs::read_dir(library.root.join("Copies"))?.count(), 1);
    }
    Ok(())
}

#[test]
fn read_only_parent_rejects_new_stage() -> Result<()> {
    if rustix::process::geteuid().as_raw() == 0 {
        return Ok(());
    }
    let library = Library::new()?;
    let intent = library.standard_intent()?;
    let parent = library.root.join("Copies");
    let old = stdfs::metadata(&parent)?.permissions();
    stdfs::set_permissions(&parent, stdfs::Permissions::from_mode(0o555))?;
    let step = advance(&library.root, &intent, true);
    stdfs::set_permissions(&parent, old)?;
    assert!(matches!(step?, Step::Conflict(_)));
    assert_eq!(stdfs::read(parent.join("Song.flac"))?, b"1234");
    Ok(())
}

#[test]
fn swapped_parent_ancestry_is_never_followed() -> Result<()> {
    let library = Library::new()?;
    let intent = library.standard_intent()?;
    let reserved = library.advance(&intent, true)?;
    let parent = library.root.join("Copies");
    let saved = library.root.join("Old-Copies");
    stdfs::rename(&parent, &saved)?;
    symlink(&saved, &parent)?;
    assert!(matches!(
        advance(&library.root, &intent, true)?,
        Step::Conflict(_)
    ));
    assert!(matches!(
        advance(&library.root, &reserved, true)?,
        Step::Pending(_)
    ));
    assert_eq!(stdfs::read(saved.join("Song.flac"))?, b"1234");
    Ok(())
}
