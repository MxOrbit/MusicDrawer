use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

use super::super::{
    FileIdentity, activity::MoveBusy, cue, identity, lyrics::archive as lyrics, open_parent,
};
use crate::domain::diagnostics::AttachmentAction;

const AUDIO: &str = "track.wav";
const CUE: &str = "disc.cue";
const LYRIC: &str = "track.lrc";

#[derive(Serialize, Deserialize)]
enum Work {
    Cue(Box<cue::Intent>),
    Lyric(Box<lyrics::WriteLyric>),
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    path: &'static str,
    original: FileIdentity,
    audio: FileIdentity,
    work: Work,
}

impl Fixture {
    fn new(path: &'static str) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::write(root.join(AUDIO), b"audio")?;
        let work = if path == CUE {
            fs::write(root.join(path), b"FILE old.wav WAVE\r\n")?;
            let input = cue::capture(&root, path)?;
            let paths = BTreeMap::from([("old.wav".into(), AUDIO.into())]);
            let cue::Preparation::Ready(intent) = cue::prepare(&root, &input, "", &paths, true)?
            else {
                bail!("expected an in-place CUE rewrite");
            };
            Work::Cue(intent)
        } else {
            fs::write(root.join(path), b"old lyric")?;
            fs::write(root.join("other.wav"), b"other audio")?;
            fs::write(root.join("other.lrc"), b"new lyric")?;
            let (old, _) = lyrics::observe(&root, AUDIO)?;
            let (new, _) = lyrics::observe(&root, "other.wav")?;
            Work::Lyric(Box::new(lyrics::WriteLyric::prepare(
                &root,
                AUDIO,
                ".lrc",
                &new[0],
                Some(&old[0]),
                None,
            )?))
        };
        Ok(Self {
            _temp: temp,
            original: identity(&root, path)?,
            audio: identity(&root, AUDIO)?,
            root,
            path,
            work,
        })
    }

    fn stage(&self) -> Result<PathBuf> {
        let stage = fs::read_dir(&self.root)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .context("missing stage")?;
        Ok(if stage.is_dir() {
            stage.join("output")
        } else {
            stage
        })
    }

    // Go through both real adapters and round-trip each saved intent, including
    // the last pre-cleanup checkpoint used after a lost completion response.
    fn advance(&mut self, published_only: bool) -> Result<bool> {
        let mut work: Work = serde_json::from_slice(&serde_json::to_vec(&self.work)?)?;
        match &mut work {
            Work::Cue(intent) => match cue::advance(&self.root, intent, published_only)? {
                cue::Step::Pending(item) => {
                    assert_eq!(item.action, AttachmentAction::Failed);
                    bail!("pending CUE: {:?}", item.message);
                }
                cue::Step::Checkpoint(next) => *intent = next,
                cue::Step::Done(item) => {
                    assert_eq!(item.action, AttachmentAction::Updated);
                    assert_eq!(item.source, self.path);
                    assert_eq!(item.target, self.path);
                    assert_eq!(
                        intent.published_identity(),
                        Some(&identity(&self.root, self.path)?)
                    );
                    return Ok(true);
                }
            },
            Work::Lyric(write) => {
                let parent = open_parent(&self.root, AUDIO)?.0;
                if write.advance(
                    &self.root,
                    AUDIO,
                    &self.audio,
                    &parent.ancestors,
                    published_only,
                    &|| {
                        assert!(!published_only, "replay requested a fresh authorization");
                        Ok(())
                    },
                )? {
                    let receipt = write.receipt()?;
                    assert!(receipt.changed);
                    receipt.verify(&self.root, AUDIO)?;
                    assert_eq!(
                        receipt.replacement(AUDIO, self.path, &self.original),
                        Some(&identity(&self.root, self.path)?)
                    );
                    return Ok(true);
                }
            }
        }
        self.work = work;
        Ok(false)
    }
}

fn replace_with_copy(path: &Path) -> Result<FileIdentity> {
    let other = path.with_extension("external");
    fs::copy(path, &other)?;
    fs::rename(other, path)?;
    FileIdentity::from_file(&fs::File::open(path)?)
}

#[test]
fn interrupted_staging_lost_exchange_and_completion_acknowledgments() -> Result<()> {
    for path in [CUE, LYRIC] {
        let mut fixture = Fixture::new(path)?;
        let target = fixture.root.join(path);
        let original = fs::read(&target)?;
        assert!(fixture.advance(true).is_err());
        assert!(!fixture.advance(false)?);
        let stage = fixture.stage()?;
        let ready = serde_json::to_vec(&fixture.work)?;
        let expected = if path == CUE {
            "FILE track.wav WAVE\r\n"
        } else {
            "new lyric"
        };
        assert_eq!(fs::read(&stage)?, expected.as_bytes());
        let staged = FileIdentity::from_file(&fs::File::open(&stage)?)?;
        assert!(fixture.advance(true).is_err());
        assert_eq!(identity(&fixture.root, path)?, fixture.original);
        assert!(!fixture.advance(false)?);
        assert_eq!(fs::read(&stage)?, original);
        assert_eq!(
            FileIdentity::from_file(&fs::File::open(&stage)?)?,
            fixture.original
        );
        fixture.work = serde_json::from_slice(&ready)?;
        assert!(!fixture.advance(true)?);
        if path == CUE {
            assert!(!fixture.advance(true)?);
        }
        for _ in 0..2 {
            assert!(fixture.advance(true)?);
            assert_eq!(fs::read(&target)?, expected.as_bytes());
            assert_eq!(identity(&fixture.root, path)?, staged);
            assert!(fixture.stage().is_err());
        }
    }
    Ok(())
}

#[test]
fn same_bytes_at_a_different_inode_never_authorize_publish_or_cleanup() -> Result<()> {
    for path in [CUE, LYRIC] {
        for published in [false, true] {
            for replace_stage in [false, true] {
                let mut fixture = Fixture::new(path)?;
                assert!(!fixture.advance(false)?);
                let ready = serde_json::to_vec(&fixture.work)?;
                if published {
                    assert!(!fixture.advance(false)?);
                    fixture.work = serde_json::from_slice(&ready)?;
                }
                let target = fixture.root.join(path);
                let stage = fixture.stage()?;
                replace_with_copy(if replace_stage { &stage } else { &target })?;
                let snapshot = || -> Result<_> {
                    Ok((
                        FileIdentity::from_file(&fs::File::open(&target)?)?,
                        fs::read(&target)?,
                        FileIdentity::from_file(&fs::File::open(&stage)?)?,
                        fs::read(&stage)?,
                    ))
                };
                let pair = snapshot()?;
                for published_only in [true, false] {
                    assert!(fixture.advance(published_only).is_err());
                    assert_eq!(snapshot()?, pair);
                }
            }
        }
    }
    Ok(())
}

#[test]
fn writer_locks_and_new_hard_links_protect_both_sides() -> Result<()> {
    for path in [CUE, LYRIC] {
        for published in [false, true] {
            for protect_stage in [false, true] {
                let mut fixture = Fixture::new(path)?;
                assert!(!fixture.advance(false)?);
                if published {
                    assert!(!fixture.advance(false)?);
                }
                let target = fixture.root.join(path);
                let stage = fixture.stage()?;
                let protected = if protect_stage { &stage } else { &target };
                let lock = fs::File::open(protected)?;
                flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
                assert!(fixture.advance(published).unwrap_err().is::<MoveBusy>());
                drop(lock);
                let alias = fixture.root.join("alias");
                fs::hard_link(protected, &alias)?;
                assert!(fixture.advance(published).is_err());
                assert_eq!(fs::read(&alias)?, fs::read(protected)?);
                assert!(stage.exists() && target.exists());
            }
        }
    }
    Ok(())
}

// Inject the race on the advancing thread, between the last stat and the
// actual filesystem operation. The rollback always runs the real syscall.
type Interceptor = Box<dyn FnOnce() -> rustix::io::Result<()>>;
thread_local! {
    static ON_RENAME: std::cell::Cell<Option<Interceptor>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn on_rename(action: impl FnOnce() -> rustix::io::Result<()> + 'static) {
    ON_RENAME.set(Some(Box::new(action)));
}

pub(super) fn before_rename() -> rustix::io::Result<()> {
    ON_RENAME.take().map_or(Ok(()), |action| action())
}

#[test]
fn exchange_restores_the_racing_occupant_and_never_reports_publication() -> Result<()> {
    for path in [CUE, LYRIC] {
        let mut fixture = Fixture::new(path)?;
        assert!(!fixture.advance(false)?);
        let target = fixture.root.join(path);
        let stage = fixture.stage()?;
        let bytes = fs::read(&stage)?;
        let foreign = fixture.root.join("racing");
        fs::write(&foreign, b"incoming")?;
        let incoming = identity(&fixture.root, "racing")?;
        on_rename(move || {
            fs::rename(foreign, target).unwrap();
            Ok(())
        });
        assert!(fixture.advance(false).is_err());
        assert!(fixture.advance(true).is_err());
        assert_eq!(identity(&fixture.root, path)?, incoming);
        assert_eq!(fs::read(fixture.root.join(path))?, b"incoming");
        assert_eq!(fs::read(stage)?, bytes);
    }
    Ok(())
}

#[tokio::test]
async fn lyric_authorization_cannot_publish_a_swapped_stage_or_claim_its_events() -> Result<()> {
    use super::super::activity::Publications;
    let mut fixture = Fixture::new(LYRIC)?;
    assert!(!fixture.advance(false)?);
    let stage = fixture.stage()?;
    let parent = open_parent(&fixture.root, AUDIO)?.0;
    let Work::Lyric(write) = &mut fixture.work else {
        unreachable!()
    };
    let publications = Publications::default();
    let result = publications.scope(|| {
        write.advance(
            &fixture.root,
            AUDIO,
            &fixture.audio,
            &parent.ancestors,
            false,
            &|| {
                replace_with_copy(&stage)?;
                Ok(())
            },
        )
    });
    assert!(result.unwrap_err().is::<super::ReadChanged>());
    assert!(write.receipt().is_err());
    assert_eq!(identity(&fixture.root, LYRIC)?, fixture.original);
    assert_eq!(fs::read(&stage)?, b"new lyric");
    assert!(
        publications
            .receipt(LYRIC, i64::MAX, tokio::time::Instant::now())
            .await
            .is_none()
    );
    Ok(())
}

#[test]
fn a_lost_exchange_without_birth_evidence_keeps_both_files_pending() -> Result<()> {
    use super::{Outcome, Placement, Target, read_text};
    let mut fixture = Fixture::new(LYRIC)?;
    assert!(!fixture.advance(false)?);
    let path = fixture.stage()?;
    let slot = path.file_name().unwrap().to_str().unwrap();
    let (directory, _) = open_parent(&fixture.root, LYRIC)?;
    let mut prior = read_text(&directory, LYRIC)?.0.proof;
    let staged = read_text(&directory, slot)?.0.proof;
    assert!(!fixture.advance(false)?);
    let (device, inode) = prior.identity.inode_key();
    prior.physical = format!("{device}:{inode}:-");
    let pair = Placement {
        directory: &directory,
        target: LYRIC,
        stage: &directory,
        slot,
    };
    let result = pair.publish(
        &staged,
        Target::Replace(&prior),
        true,
        || panic!("new publication"),
        || Ok(()),
        None,
    )?;
    assert!(matches!(result, Outcome::Pending(reason) if reason.contains("birth")));
    assert_eq!(fs::read(path)?, b"old lyric");
    assert_eq!(fs::read(fixture.root.join(LYRIC))?, b"new lyric");
    Ok(())
}
