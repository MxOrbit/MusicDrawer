use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;

use super::*;
use crate::infrastructure::filesystem::identity;

const SOURCE: &str = "Primary/01 - Song.WAV";
const LYRIC_SOURCE: &str = "Primary/01 - Song.LrC";
const TARGET: &str = "Library/Alternate/Disc 2/08 - Song.wav";
const LYRIC_TARGET: &str = "Library/Alternate/Disc 2/08 - Song.lrc";
const TARGET_DIR: &str = "Library/Alternate/Disc 2";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    expected: FileIdentity,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("Primary"))?;
        fs::create_dir(root.join("Library"))?;
        let data: Vec<_> = (0..134_327u32).map(|i| (i % 251) as u8).collect();
        fs::write(root.join(SOURCE), data)?;
        fs::write(root.join(LYRIC_SOURCE), b"[00:01.00]test lyric")?;
        let expected = identity(&root, SOURCE)?;
        Ok(Self {
            _temp: temp,
            root,
            expected,
        })
    }

    fn copy(&self) -> Result<Outcome> {
        self.copy_to("Library", TARGET)
    }

    fn copy_to(&self, anchor: &str, target: &str) -> Result<Outcome> {
        ensure_recorded(
            &self.root,
            SOURCE,
            &self.expected,
            anchor,
            target,
            None,
            context(None, &mut |_| Ok(())),
        )
    }

    fn recorded(&self, receipt: ProofContext<'_>) -> Result<Outcome> {
        ensure_recorded(
            &self.root,
            SOURCE,
            &self.expected,
            "Library",
            TARGET,
            None,
            receipt,
        )
    }

    fn copy_with(
        &self,
        receipt: ProofContext<'_>,
        publish: impl Fn(&PinnedDirectory, &str, &PinnedDirectory, &str) -> rustix::io::Result<()>,
    ) -> Result<Outcome> {
        ensure_with(
            &self.root,
            SOURCE,
            &self.expected,
            "Library",
            TARGET,
            (None, receipt),
            publish,
        )
    }

    fn reconcile(&self, proof: &CopyProof) -> Result<Outcome> {
        reconcile(&self.root, SOURCE, &self.expected, "Library", TARGET, proof)
    }
}

fn context<'a>(
    previous: Option<&'a CopyProof>,
    save: &'a mut dyn FnMut(&CopyProof) -> Result<()>,
) -> ProofContext<'a> {
    ProofContext {
        previous,
        preexisting_audio: None,
        save,
    }
}

fn verified(outcome: Outcome, changed: bool) -> FileIdentity {
    match outcome {
        Outcome::Verified {
            identity,
            changed: actual,
        } => {
            assert_eq!(actual, changed);
            identity
        }
        other => panic!("expected verified copy, got {other:#?}"),
    }
}

fn conflict(outcome: Outcome) -> anyhow::Error {
    match outcome {
        Outcome::Conflict(detail) => detail,
        other => panic!("expected conflict, got {other:?}"),
    }
}

fn rename(
    from: &PinnedDirectory,
    slot: &str,
    target: &PinnedDirectory,
    name: &str,
) -> rustix::io::Result<()> {
    rustix::fs::renameat_with(from, slot, target, name, RenameFlags::NOREPLACE)
}

#[test]
fn copies_bytes_and_exclusive_lyrics_with_independent_inodes_and_replays() -> Result<()> {
    let f = Fixture::new()?;
    fs::set_permissions(f.root.join(SOURCE), fs::Permissions::from_mode(0o444))?;
    let mut proof = None;
    let result = verified(
        f.recorded(context(None, &mut |saved| {
            assert!(!f.root.join(TARGET).exists());
            assert!(!f.root.join(LYRIC_TARGET).exists());
            proof = Some(serde_json::from_slice(&serde_json::to_vec(saved)?)?);
            Ok(())
        }))?,
        true,
    );
    assert_eq!(result, identity(&f.root, TARGET)?);
    assert!(!result.same_file(&f.expected));
    for (from, to) in [(SOURCE, TARGET), (LYRIC_SOURCE, LYRIC_TARGET)] {
        assert_eq!(fs::read(f.root.join(from))?, fs::read(f.root.join(to))?);
        let target = fs::metadata(f.root.join(to))?;
        assert_ne!(fs::metadata(f.root.join(from))?.ino(), target.ino());
        assert_eq!(target.nlink(), 1);
    }
    assert_eq!(fs::metadata(f.root.join(TARGET))?.mode() & 0o222, 0);
    let proof = proof.context("saved copy publication proof")?;
    assert_eq!(
        result,
        verified(
            f.recorded(context(Some(&proof), &mut |_| {
                panic!("complete proof should replay without another publication")
            }))?,
            false
        )
    );
    assert_eq!(result, verified(f.reconcile(&proof)?, false));
    assert_eq!(fs::read_dir(f.root.join(TARGET_DIR))?.count(), 2);
    Ok(())
}

#[test]
fn replays_interruption_between_publications_and_preserves_opaque_stage() -> Result<()> {
    let f = Fixture::new()?;
    let mut proof = None;
    let error = f
        .copy_with(
            context(None, &mut |saved| {
                proof = Some(saved.clone());
                Ok(())
            }),
            |from, slot, target, name| {
                if slot == "lyrics" {
                    assert!(f.root.join(TARGET).is_file());
                    assert!(!f.root.join(LYRIC_TARGET).exists());
                    return Err(Errno::IO);
                }
                assert!(!f.root.join(TARGET).exists());
                assert_eq!(
                    stat(from, slot).unwrap().unwrap().st_size,
                    f.expected.size as i64
                );
                rename(from, slot, target, name)
            },
        )
        .unwrap_err();
    assert_eq!(error.downcast_ref::<Errno>(), Some(&Errno::IO));
    let first = identity(&f.root, TARGET)?;
    let old_stage = f.root.join(TARGET_DIR).join(".musicdrawer-copy-opaque");
    fs::create_dir(&old_stage)?;
    fs::write(old_stage.join("lyrics"), b"untouched")?;
    let proof = proof.context("proof saved before publishing audio")?;
    let mut resumed = None;
    assert_eq!(
        first,
        verified(
            f.recorded(context(Some(&proof), &mut |saved| {
                assert_eq!(saved.audio, proof.audio);
                assert!(!f.root.join(LYRIC_TARGET).exists());
                resumed = Some(saved.clone());
                Ok(())
            }))?,
            true
        )
    );
    let resumed = resumed.context("proof for the newly staged lyric")?;
    assert_eq!(first, verified(f.reconcile(&resumed)?, false));
    assert_eq!(
        fs::read(f.root.join(LYRIC_TARGET))?,
        fs::read(f.root.join(LYRIC_SOURCE))?
    );
    assert_eq!(fs::read(old_stage.join("lyrics"))?, b"untouched");
    Ok(())
}

#[test]
fn terminal_recovery_acknowledges_only_visible_copies() -> Result<()> {
    let f = Fixture::new()?;
    let mut proof = None;
    f.copy_with(
        context(None, &mut |saved| {
            proof = Some(saved.clone());
            Ok(())
        }),
        |from, slot, target, name| {
            if slot == "lyrics" {
                return Err(Errno::IO);
            }
            rename(from, slot, target, name)
        },
    )
    .unwrap_err();
    let proof = proof.context("proof before publication")?;
    let recover = || f.reconcile(&proof);
    let audio = identity(&f.root, TARGET)?;
    assert!(matches!(recover()?, Outcome::Incomplete { identity, .. } if identity == audio));
    assert!(!f.root.join(LYRIC_TARGET).exists());
    assert_eq!(fs::read_dir(f.root.join(TARGET_DIR))?.count(), 1);

    fs::rename(f.root.join("Library/Alternate"), f.root.join("Detached"))?;
    assert!(matches!(recover()?, Outcome::Unpublished));
    assert!(!f.root.join("Library/Alternate").exists());
    Ok(())
}

#[test]
fn checkpoint_failure_stops_publication_and_recovery_refuses_same_byte_foreign_audio() -> Result<()>
{
    let f = Fixture::new()?;
    let mut proof = None;
    let error = f
        .recorded(context(None, &mut |saved| {
            assert!(!f.root.join(TARGET).exists());
            assert!(!f.root.join(LYRIC_TARGET).exists());
            proof = Some(saved.clone());
            anyhow::bail!("copy receipt unavailable");
        }))
        .unwrap_err();
    assert!(format!("{error:#}").contains("copy receipt unavailable"));
    assert_eq!(fs::read_dir(f.root.join(TARGET_DIR))?.count(), 0);

    let proof = proof.context("unpublished staged file proof")?;
    fs::copy(f.root.join(SOURCE), f.root.join(TARGET))?;
    let existing = File::open(f.root.join(TARGET))?;
    let identity = FileIdentity::from_file(&existing)?;
    let physical = discovery::physical_identity(&existing, &identity)?;
    conflict(f.reconcile(&proof)?);
    conflict(f.recorded(ProofContext {
        previous: Some(&proof),
        preexisting_audio: Some(&physical),
        save: &mut |_| panic!("cannot replace a prior proof with a foreign occupant"),
    })?);
    assert_eq!(
        fs::read(f.root.join(TARGET))?,
        fs::read(f.root.join(SOURCE))?
    );
    assert_eq!(
        fs::metadata(f.root.join(TARGET))?.ino(),
        existing.metadata()?.ino()
    );
    assert!(!f.root.join(LYRIC_TARGET).exists());
    Ok(())
}

#[test]
fn rejects_a_replacement_lyric_even_with_identical_bytes() -> Result<()> {
    let f = Fixture::new()?;
    let mut proof = None;
    let identity = verified(
        f.recorded(context(None, &mut |saved| {
            proof = Some(saved.clone());
            Ok(())
        }))?,
        true,
    );
    let proof = proof.context("published pair proof")?;
    let original_lyric = f.root.join("old-lyric");
    fs::rename(f.root.join(LYRIC_TARGET), &original_lyric)?;
    fs::copy(&original_lyric, f.root.join(LYRIC_TARGET))?;
    let replacement = fs::metadata(f.root.join(LYRIC_TARGET))?.ino();
    assert_ne!(replacement, fs::metadata(&original_lyric)?.ino());
    assert!(matches!(
        f.reconcile(&proof)?,
        Outcome::Incomplete { identity: audio, .. } if audio == identity
    ));
    conflict(f.recorded(context(Some(&proof), &mut |_| {
        panic!("unexpected lyric cannot update the saved proof")
    }))?);
    assert_eq!(fs::metadata(f.root.join(LYRIC_TARGET))?.ino(), replacement);
    assert_eq!(
        fs::read(f.root.join(LYRIC_TARGET))?,
        fs::read(original_lyric)?
    );
    Ok(())
}

#[test]
fn reuses_same_bytes_and_rejects_different_bytes_and_hardlinks() -> Result<()> {
    let f = Fixture::new()?;
    fs::create_dir_all(f.root.join(TARGET_DIR))?;
    fs::write(f.root.join(TARGET), vec![0; f.expected.size as usize])?;
    conflict(f.copy()?);
    assert_eq!(
        fs::read(f.root.join(TARGET))?,
        vec![0; f.expected.size as usize]
    );
    assert!(!f.root.join(LYRIC_TARGET).exists());
    fs::remove_file(f.root.join(TARGET))?;
    fs::hard_link(f.root.join(SOURCE), f.root.join(TARGET))?;
    conflict(f.copy()?);
    assert_eq!(fs::metadata(f.root.join(SOURCE))?.nlink(), 2);
    fs::remove_file(f.root.join(TARGET))?;
    fs::copy(f.root.join(SOURCE), f.root.join("unrelated.wav"))?;
    fs::hard_link(f.root.join("unrelated.wav"), f.root.join(TARGET))?;
    conflict(f.copy()?);
    assert_eq!(fs::metadata(f.root.join(TARGET))?.nlink(), 2);
    fs::remove_file(f.root.join(TARGET))?;
    fs::copy(f.root.join(SOURCE), f.root.join(TARGET))?;
    fs::write(f.root.join(LYRIC_TARGET), b"foreign lyric")?;
    conflict(f.copy()?);
    assert_eq!(fs::read(f.root.join(LYRIC_TARGET))?, b"foreign lyric");
    fs::remove_file(f.root.join(LYRIC_TARGET))?;
    let existing = identity(&f.root, TARGET)?;
    conflict(f.copy()?);
    let audio = File::open(f.root.join(TARGET))?;
    let physical = discovery::physical_identity(&audio, &existing)?;
    let mut supplied = None;
    assert_eq!(
        existing,
        verified(
            f.recorded(ProofContext {
                previous: None,
                preexisting_audio: Some(&physical),
                save: &mut |proof| {
                    supplied = Some(proof.clone());
                    Ok(())
                },
            })?,
            true
        )
    );
    assert_eq!(
        existing,
        verified(
            f.reconcile(&supplied.context("inventory audio and staged lyric proof")?)?,
            false
        )
    );
    Ok(())
}

#[test]
fn rejects_unrooted_and_symlink_paths() -> Result<()> {
    let f = Fixture::new()?;
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("08 - Song.wav"), b"outside")?;
    symlink(outside.path(), f.root.join("Library/Alternate"))?;
    for (anchor, target) in [
        ("Library", TARGET),
        ("Library/Alternate", TARGET),
        ("Library/Safe", "Library/Safety/Tune.wav"),
        ("Library", "Library/../escaped.wav"),
        ("Library", "/Library/escaped.wav"),
        ("../Library", TARGET),
    ] {
        conflict(f.copy_to(anchor, target)?);
    }
    assert_eq!(fs::read(outside.path().join("08 - Song.wav"))?, b"outside");
    assert_eq!(fs::read_dir(outside.path())?.count(), 1);
    assert!(!f.root.join("escaped.wav").exists());

    fs::remove_file(f.root.join("Library/Alternate"))?;
    fs::create_dir_all(f.root.join(TARGET_DIR))?;
    symlink(f.root.join(SOURCE), f.root.join(TARGET))?;
    conflict(f.copy()?);
    assert!(
        fs::symlink_metadata(f.root.join(TARGET))?
            .file_type()
            .is_symlink()
    );
    fs::remove_file(f.root.join(TARGET))?;
    symlink(f.root.join(LYRIC_SOURCE), f.root.join(LYRIC_TARGET))?;
    conflict(f.copy()?);
    assert!(!f.root.join(TARGET).exists());
    Ok(())
}

#[test]
fn rejects_a_replaced_root_before_creating_directories() -> Result<()> {
    let f = Fixture::new()?;
    let old = f.root.join("original-root");
    let root = f.root.join("active-root");
    fs::create_dir_all(root.join("Primary"))?;
    fs::create_dir(root.join("Library"))?;
    let source = open_directory(&root, "Primary")?;
    fs::rename(&root, old)?;
    fs::create_dir_all(root.join("Library"))?;
    let outcome = open_target(&root, "Library", ["Alien"].into_iter(), &source, None);
    assert!(matches!(outcome, Err(error) if error.is::<CopyConflict>()));
    assert!(!root.join("Library/Alien").exists());
    Ok(())
}

#[test]
fn rejects_same_stem_audio_and_leaves_shared_source_lyrics() -> Result<()> {
    let f = Fixture::new()?;
    fs::create_dir_all(f.root.join(TARGET_DIR))?;
    let sibling = f.root.join(TARGET).with_extension("mP3");
    fs::write(&sibling, b"other audio")?;
    conflict(f.copy()?);
    assert!(!f.root.join(TARGET).exists());
    assert!(!f.root.join(LYRIC_TARGET).exists());
    fs::remove_file(sibling)?;
    fs::write(f.root.join(SOURCE).with_extension("flac"), b"other audio")?;
    verified(f.copy()?, true);
    assert!(!f.root.join(LYRIC_TARGET).exists());
    assert!(f.root.join(LYRIC_SOURCE).is_file());
    fs::write(f.root.join(LYRIC_TARGET), b"unrelated lyrics")?;
    conflict(f.copy()?);
    assert_eq!(fs::read(f.root.join(LYRIC_TARGET))?, b"unrelated lyrics");
    Ok(())
}

#[test]
fn rejects_symlink_and_hardlinked_exclusive_source_lyrics() -> Result<()> {
    let f = Fixture::new()?;
    let other = f.root.join("unrelated");
    fs::rename(f.root.join(LYRIC_SOURCE), &other)?;
    symlink(&other, f.root.join(LYRIC_SOURCE))?;
    conflict(f.copy()?);
    fs::remove_file(f.root.join(LYRIC_SOURCE))?;
    fs::hard_link(&other, f.root.join(LYRIC_SOURCE))?;
    conflict(f.copy()?);
    assert!(!f.root.join("Library/Alternate").exists());
    assert_eq!(fs::read(other)?, b"[00:01.00]test lyric");
    Ok(())
}

#[test]
fn evidence_includes_verified_files_and_created_ancestors_only() -> Result<()> {
    let f = Fixture::new()?;
    let mut evidence = WriteEvidence::copy(&f.root, TARGET)?;
    let mut proof = None;
    let output = ensure_recorded(
        &f.root,
        SOURCE,
        &f.expected,
        "Library",
        TARGET,
        Some(&mut evidence),
        context(None, &mut |saved| {
            proof = Some(saved.clone());
            Ok(())
        }),
    )?;
    verified(output, true);
    let mut created: Vec<_> = evidence
        .confirmed(&f.root, None)?
        .into_iter()
        .filter_map(|change| change.before.is_none().then_some(change.path))
        .collect();
    created.sort();
    let mut expected = ["Library/Alternate", TARGET_DIR, TARGET, LYRIC_TARGET].map(PathBuf::from);
    expected.sort();
    assert_eq!(created, expected);

    let mut replay = WriteEvidence::copy(&f.root, TARGET)?;
    verified(
        ensure_recorded(
            &f.root,
            SOURCE,
            &f.expected,
            "Library",
            TARGET,
            Some(&mut replay),
            context(proof.as_ref(), &mut |_| Ok(())),
        )?,
        false,
    );
    assert!(replay.confirmed(&f.root, None)?.is_empty());
    Ok(())
}

#[test]
fn denied_directory_creation_returns_errno_and_does_not_publish() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let f = Fixture::new()?;
    fs::set_permissions(f.root.join("Library"), fs::Permissions::from_mode(0o555))?;
    let result = f.copy();
    fs::set_permissions(f.root.join("Library"), fs::Permissions::from_mode(0o755))?;
    assert_eq!(
        result.unwrap_err().downcast_ref::<Errno>(),
        Some(&Errno::ACCESS)
    );
    assert_eq!(fs::read_dir(f.root.join("Library"))?.count(), 0);
    Ok(())
}

#[test]
fn preserves_file_racing_no_replace_and_foreign_stage_entries() -> Result<()> {
    let f = Fixture::new()?;
    let outcome = f.copy_with(
        context(None, &mut |_| Ok(())),
        |from, slot, target, name| {
            fs::write(f.root.join(TARGET), b"foreign audio").unwrap();
            let fd = rustix::fs::openat(
                from,
                "unrelated",
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
                Mode::RUSR,
            )?;
            use std::io::Write;
            File::from(fd).write_all(b"foreign stage file").unwrap();
            rename(from, slot, target, name)
        },
    )?;
    assert_eq!(
        conflict(outcome).downcast_ref::<Errno>(),
        Some(&Errno::EXIST)
    );
    assert_eq!(fs::read(f.root.join(TARGET))?, b"foreign audio");
    assert!(!f.root.join(LYRIC_TARGET).exists());
    let stage = fs::read_dir(f.root.join(TARGET_DIR))?
        .find_map(|entry| {
            let entry = entry.unwrap();
            entry.file_type().unwrap().is_dir().then(|| entry.path())
        })
        .context("expected preserved stage")?;
    assert_eq!(fs::read(stage.join("unrelated"))?, b"foreign stage file");
    assert_eq!(fs::read_dir(stage)?.count(), 1);
    Ok(())
}

#[test]
fn respects_file_locks_and_refuses_replaced_source() -> Result<()> {
    let f = Fixture::new()?;
    let file = File::open(f.root.join(SOURCE))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    assert!(f.copy().unwrap_err().is::<MoveBusy>());
    assert!(!f.root.join("Library/Alternate").exists());
    rustix::fs::flock(&file, rustix::fs::FlockOperation::Unlock)?;
    fs::rename(f.root.join(SOURCE), f.root.join("Primary/original.wav"))?;
    fs::copy(f.root.join("Primary/original.wav"), f.root.join(SOURCE))?;
    conflict(f.copy()?);
    assert!(!f.root.join(TARGET).exists());
    Ok(())
}
