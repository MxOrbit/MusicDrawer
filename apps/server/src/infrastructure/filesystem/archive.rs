use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, Mode};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::{
    DirectoryId, FileIdentity, FileMove, Reasons, activity, apply_move, denied_path,
    directory_path, item, lock_move_path, merge_audio, open_directory, open_parent, plan_move,
    relative_path, reopen, reopen_observed, split_path, stat, sync_move_directory, validate_move,
};
use crate::application::diagnostics::error_message;
use crate::domain::diagnostics::FileErrorStage;
use crate::domain::jobs::{ItemStatus, JobItem};
use crate::domain::media::Media;
use crate::domain::organization::{ArchiveOptions, ArchiveTarget, MAX_PATH_BYTES, archive_target};
use crate::infrastructure::audio::is_music;

const ARCHIVE: Reasons = Reasons {
    conflict: "archive_conflict",
    incomplete: "archive_incomplete",
    failed: "archive_failed",
};

pub type Decision = super::Decision<Intent>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    pub(super) movement: super::Intent,
    /// Deepest existing destination directory at prepare time.
    anchor: String,
    ancestors: Vec<DirectoryId>,
    pub(super) parent: String,
}

impl Intent {
    pub(super) fn from_rename(movement: &super::Intent) -> Result<Self> {
        let (parent, _) = split_path(&movement.path).context("invalid rename source")?;
        Ok(Self {
            movement: movement.clone(),
            anchor: parent.into(),
            ancestors: movement.ancestors.clone(),
            parent: parent.into(),
        })
    }

    pub fn source_path(&self) -> &str {
        self.movement.source_path()
    }

    pub fn target_path(&self) -> String {
        relative_path(&self.parent, &self.movement.audio.destination)
    }

    pub(crate) fn affected_paths(&self) -> Vec<String> {
        self.movement.affected_paths(&self.parent)
    }

    pub(crate) fn lyric_moves(&self) -> Vec<(String, String, FileIdentity)> {
        self.movement.lyric_moves(&self.parent)
    }

    pub(crate) fn output_identity(&self) -> &FileIdentity {
        self.movement.output_identity()
    }

    pub(crate) fn activity(&self, root: &Path) -> Result<(activity::WriteEvidence, bool)> {
        self.movement.activity_at(root, &self.parent)
    }

    pub(crate) fn retire_unpublished(&self, root: &Path) -> Result<bool> {
        if self.movement.merge.is_none() {
            return Ok(self.activity(root).is_ok());
        }
        merge_audio::Intent(self.clone()).retire_unpublished(root)
    }

    /// Verify that the entire pair remains unpublished, even when a foreign
    /// entry has arrived at its planned destination.
    pub(crate) fn still_at_source(&self, root: &Path) -> Result<bool> {
        let plan = &self.movement;
        let (parent, _) = split_path(&plan.path).context("invalid archive source")?;
        validate_move(plan, parent == self.parent)?;
        let Some(source) = reopen(root, parent, &plan.ancestors)? else {
            return Ok(false);
        };
        let target = match open_directory(root, &self.parent) {
            Ok(dir) => Some(dir),
            Err(error) if denied_path(&error) => None,
            Err(error) => return Err(error),
        };
        for entry in std::iter::once(&plan.audio).chain(&plan.lyrics) {
            if !entry.identity.matches(&source, &entry.source)? {
                return Ok(false);
            }
            if let Some(target) = &target
                && stat(target, &entry.destination)?
                    .as_ref()
                    .and_then(FileIdentity::of)
                    .is_some_and(|identity| entry.identity.same_file(&identity))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn audio_published(&self, root: &Path) -> Result<bool> {
        let target_path = self.target_path();
        let (target, name) = match open_parent(root, &target_path) {
            Ok(parent) => parent,
            Err(error) if denied_path(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(entry) = stat(&target, name)? else {
            return Ok(false);
        };
        let movement = &self.movement;
        if !target.ancestors.starts_with(&self.ancestors)
            || FileIdentity::of(&entry).as_ref() != Some(&movement.audio.identity)
        {
            return Ok(false);
        }
        let (parent, name) = split_path(&movement.path).context("invalid archive source")?;
        Ok(match reopen(root, parent, &movement.ancestors)? {
            Some(source) => !movement.audio.identity.matches(&source, name)?,
            None => entry.st_nlink == 1,
        })
    }
}

pub(super) fn suffix<'a>(anchor: &str, parent: &'a str) -> Result<impl Iterator<Item = &'a str>> {
    ensure!(
        parent.is_empty() || split_path(parent).is_some(),
        "invalid archive parent"
    );
    let relative = if anchor == parent {
        ""
    } else if anchor.is_empty() {
        parent
    } else {
        parent
            .strip_prefix(anchor)
            .and_then(|rest| rest.strip_prefix('/'))
            .context("archive parent outside its anchor")?
    };
    Ok(relative.split('/').filter(|part| !part.is_empty()))
}

fn paths_fit(root: &Path, parent: &str, movement: &super::Intent) -> bool {
    let dir = root.join(parent);
    let fits = |name: &str| dir.join(name).as_os_str().len() <= MAX_PATH_BYTES;
    std::iter::once(&movement.audio)
        .chain(&movement.lyrics)
        .all(|file| fits(&file.destination))
        && movement.merge.as_ref().is_none_or(|merge| {
            merge
                .shared_paths()
                .all(|(_, destination)| fits(destination))
        })
}

/// Computes the move and pins existing directory identities. Only apply creates directories.
pub fn prepare(
    root: &Path,
    path: &str,
    media: &Media,
    options: &ArchiveOptions,
    expected: &FileIdentity,
) -> Result<Decision> {
    prepare_move(
        root,
        path,
        media,
        &options.destination,
        expected,
        Purpose::Move,
        || archive_target(path, media, options),
    )
}

/// Plans a physical audio and lyric move to a pre-rendered root-relative path.
pub fn prepare_target(
    root: &Path,
    path: &str,
    media: &Media,
    destination_anchor: &str,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<Decision> {
    prepare_move(
        root,
        path,
        media,
        destination_anchor,
        expected,
        Purpose::Move,
        || ArchiveTarget::Path(target_path.to_owned()),
    )
}

pub(super) fn prepare_merge(
    root: &Path,
    path: &str,
    media: &Media,
    destination_anchor: &str,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<Decision> {
    prepare_move(
        root,
        path,
        media,
        destination_anchor,
        expected,
        Purpose::Merge,
        || ArchiveTarget::Path(target_path.to_owned()),
    )
}

enum Purpose {
    Move,
    Merge,
    Output,
}

/// Choose the same free audio and lyric stem as a move, without imposing
/// a shared device on a copy or link. Never apply the resulting move.
pub(crate) fn output_path(
    root: &Path,
    path: &str,
    media: &Media,
    anchor: &str,
    proposed: &str,
    expected: &FileIdentity,
) -> Result<Result<(String, bool), JobItem>> {
    Ok(
        match prepare_move(root, path, media, anchor, expected, Purpose::Output, || {
            ArchiveTarget::Path(proposed.to_owned())
        })? {
            Decision::Move(intent) => {
                let intent = merge_audio::Intent(intent);
                Ok((intent.target_path(), intent.renamed()))
            }
            Decision::Done(item) => Err(item),
        },
    )
}

fn prepare_move(
    root: &Path,
    path: &str,
    media: &Media,
    destination_anchor: &str,
    expected: &FileIdentity,
    purpose: Purpose,
    target: impl FnOnce() -> ArchiveTarget,
) -> Result<Decision> {
    let merge = !matches!(purpose, Purpose::Move);
    let done = |actual: &str, status, reason| {
        Ok(Decision::Done(item(path, actual, status, reason, media)))
    };
    let conflict = |actual, error: anyhow::Error| {
        Ok(Decision::Done(
            item(
                path,
                actual,
                ItemStatus::Failed,
                Some(ARCHIVE.conflict),
                media,
            )
            .with_file_error(FileErrorStage::Plan, error_message(&error)),
        ))
    };
    if split_path(path).is_none() {
        return conflict(
            "",
            anyhow::anyhow!("Invalid relative archive source {path:?}"),
        );
    }
    let (directory, source) = match open_parent(root, path) {
        Ok(parent) => parent,
        Err(error) => {
            let denied = denied_path(&error);
            let error = error.context(format!("Open parent of archive source {path:?}"));
            return if denied {
                conflict("", error)
            } else {
                Err(error)
            };
        }
    };
    let source_stat =
        stat(&directory, source).with_context(|| format!("Verify archive source {path:?}"))?;
    let current = source_stat.as_ref().and_then(FileIdentity::of);
    if current.as_ref() != Some(expected) {
        if current
            .as_ref()
            .is_some_and(|identity| expected.same_file(identity))
        {
            return Err(crate::infrastructure::discovery::ReadChanged.into());
        }
        return conflict(
            "",
            anyhow::anyhow!("Archive source {path:?} is missing or changed after inspection"),
        );
    }
    if !is_music(Path::new(source)) {
        return done(path, ItemStatus::Skipped, Some("invalid_filename"));
    }
    let target_path = match target() {
        ArchiveTarget::Path(path) => path,
        ArchiveTarget::Missing(missing) => {
            let mut result = item(path, path, ItemStatus::Skipped, Some("missing_tags"), media);
            result.missing = missing;
            return Ok(Decision::Done(result));
        }
        ArchiveTarget::Skipped(reason) => return done(path, ItemStatus::Skipped, Some(reason)),
    };
    let Some((parent, name)) = split_path(&target_path) else {
        return done(path, ItemStatus::Skipped, Some("invalid_filename"));
    };
    if !is_music(Path::new(name))
        || Path::new(name).extension() != Path::new(source).extension()
        || target_path.split('/').any(|part| part.len() > 255)
        || root.join(&target_path).as_os_str().len() > MAX_PATH_BYTES
    {
        return done(path, ItemStatus::Skipped, Some("invalid_filename"));
    }
    let parts = match suffix(destination_anchor, parent) {
        Ok(parts) => parts,
        Err(error) => {
            return conflict(
                path,
                error.context(format!(
                    "Resolve archive destination {target_path:?} under {:?}",
                    directory_path(destination_anchor)
                )),
            );
        }
    };
    let mut anchor = destination_anchor.to_owned();
    let mut dest = match open_directory(root, &anchor) {
        Ok(dir) => dir,
        Err(error) => {
            let denied = denied_path(&error);
            let error = error.context(format!(
                "Open archive destination directory {:?}",
                directory_path(&anchor)
            ));
            return if denied {
                conflict(path, error)
            } else {
                Err(error)
            };
        }
    };
    let mut parent_parts = parts;
    let mut resolved_parent = anchor.clone();
    while let Some(component) = parent_parts.next() {
        let actual = if merge {
            match merge_audio::component(&dest, &anchor, component)? {
                Ok(name) => name,
                Err(error) => return conflict(path, error),
            }
        } else {
            component.to_owned()
        };
        let next = relative_path(&anchor, &actual);
        resolved_parent = next.clone();
        match dest.descend(OsStr::new(&actual)) {
            Ok(()) => anchor = next,
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
                for part in parent_parts {
                    resolved_parent = relative_path(&resolved_parent, part);
                }
                break;
            }
            Err(error) => {
                let denied = denied_path(&error);
                let error = error.context(format!("Open archive destination directory {next:?}"));
                return if denied {
                    conflict(path, error)
                } else {
                    Err(error)
                };
            }
        }
    }
    let parent = resolved_parent.as_str();
    let target = (anchor == parent).then_some(&dest);
    if target.is_some_and(|dir| dir.id() == directory.id()) && name == source {
        return done(path, ItemStatus::Unchanged, None);
    }
    if !matches!(purpose, Purpose::Output)
        && (dest.id().device != expected.device || directory.id().device != expected.device)
    {
        return done(path, ItemStatus::Skipped, Some("cross_device"));
    }
    let audio = FileMove {
        source: source.into(),
        destination: name.into(),
        identity: expected.clone(),
        changed: if merge {
            None
        } else {
            source_stat.as_ref().map(merge_audio::ctime)
        },
    };
    let decision = if merge {
        let max_name = MAX_PATH_BYTES.saturating_sub(root.join(parent).as_os_str().len() + 1);
        merge_audio::plan_move(
            path,
            media,
            &directory,
            target,
            audio,
            max_name,
            destination_anchor,
        )?
    } else {
        plan_move(path, media, &directory, target, parent, audio)?
    };
    if let super::Decision::Move(plan) = &decision
        && !matches!(purpose, Purpose::Output)
        && plan
            .lyrics
            .iter()
            .any(|lyric| lyric.identity.device != expected.device)
    {
        return done(path, ItemStatus::Skipped, Some("cross_device"));
    }
    if let super::Decision::Move(plan) = &decision
        && !paths_fit(root, parent, plan)
    {
        return done(path, ItemStatus::Skipped, Some("invalid_filename"));
    }
    Ok(decision.map_move(|movement| Intent {
        movement,
        parent: parent.to_owned(),
        anchor,
        ancestors: dest.ancestors,
    }))
}

/// Reconciles the whole set before each rename, including after a partial move.
pub fn apply(root: &Path, intent: &Intent) -> Result<JobItem> {
    ensure!(
        intent.movement.merge.is_none(),
        "Shared lyrics require a durable checkpoint"
    );
    apply_observed(root, intent, false, None)
}

pub(crate) fn apply_checkpointed(
    root: &Path,
    intent: &Intent,
    evidence: Option<&mut activity::WriteEvidence>,
    save: &mut dyn FnMut(&Intent) -> Result<()>,
) -> Result<JobItem> {
    if intent.movement.merge.is_none() {
        return super::pending_move(apply_observed(root, intent, false, evidence)?);
    }
    merge_audio::apply(
        root,
        &merge_audio::Intent(intent.clone()),
        evidence,
        &mut |next| save(&next.0),
    )
}

pub(crate) fn apply_observed(
    root: &Path,
    intent: &Intent,
    published_only: bool,
    evidence: Option<&mut activity::WriteEvidence>,
) -> Result<JobItem> {
    let outcome = apply_entries(root, intent, published_only, evidence)?;
    if published_only {
        super::pending_move(outcome)
    } else {
        Ok(outcome)
    }
}

fn apply_entries(
    root: &Path,
    intent: &Intent,
    published_only: bool,
    mut evidence: Option<&mut activity::WriteEvidence>,
) -> Result<JobItem> {
    let plan = &intent.movement;
    let (source_parent, _) = split_path(&plan.path).context("invalid archive source")?;
    validate_move(plan, source_parent == intent.parent)?;
    let source = reopen_observed(root, source_parent, &plan.ancestors)?;
    if !published_only
        && plan.audio.changed.is_some()
        && let Ok(directory) = &source
        && stat(directory, &plan.audio.source)?
            .as_ref()
            .is_some_and(|entry| plan.audio.changed_in_place(entry))
        && intent.activity(root).is_ok()
    {
        return Err(crate::infrastructure::discovery::ReadChanged.into());
    }
    let at_source = match &source {
        Ok(dir) => plan
            .audio
            .identity
            .matches(dir, &plan.audio.source)
            .with_context(|| format!("Verify archive source {:?}", plan.path))?,
        Err(_) => false,
    };
    let actual = if at_source { &plan.path } else { "" };
    let done = |status, reason| item(&plan.path, actual, status, Some(reason), &plan.media);
    let conflict = |error: anyhow::Error| {
        done(ItemStatus::Failed, ARCHIVE.conflict)
            .with_file_error(FileErrorStage::Verify, error_message(&error))
    };
    if !paths_fit(root, &intent.parent, plan) {
        return Ok(done(ItemStatus::Skipped, "invalid_filename"));
    }
    let mut anchor = intent.anchor.clone();
    let mut target = match reopen_observed(root, &anchor, &intent.ancestors)? {
        Ok(target) => target,
        Err(error) => return Ok(conflict(error)),
    };
    let source_for_mkdir = source
        .as_ref()
        .ok()
        .filter(|_| at_source && !published_only);
    if anchor != intent.parent
        && let Some(source) = source_for_mkdir
    {
        lock_move_path(source, source_parent)?;
    }
    for part in suffix(&intent.anchor, &intent.parent)? {
        if target.id().device != plan.audio.identity.device {
            return Ok(done(ItemStatus::Skipped, "cross_device"));
        }
        if let Err(error) = reopen_observed(root, &anchor, &target.ancestors)? {
            return Ok(conflict(error));
        }
        if plan.merge.is_some() {
            match merge_audio::component(&target, &anchor, part)? {
                Ok(actual) if actual == part => (),
                Ok(actual) => {
                    return Ok(done(ItemStatus::Skipped, "destination_exists").with_file_error(
                        FileErrorStage::Verify,
                        format!("Archive directory {part:?} now matches on-disk entry {actual:?} in {anchor:?}"),
                    ));
                }
                Err(error) => {
                    return Ok(done(ItemStatus::Skipped, "destination_exists")
                        .with_file_error(FileErrorStage::Verify, error_message(&error)));
                }
            }
        }
        let next = relative_path(&anchor, part);
        // Also sync a recovered mkdir whose parent may not have reached disk.
        let created = if let Some(source) = source_for_mkdir {
            if target.id() != source.id() {
                lock_move_path(&target, &anchor)?;
            }
            let before = evidence.as_ref().and_then(|_| fs::fstat(&target).ok());
            match fs::mkdirat(&target, part, Mode::from_raw_mode(0o777)) {
                Ok(()) => before.and_then(|before| {
                    stat(&target, part)
                        .ok()
                        .flatten()
                        .map(|entry| (before, entry))
                }),
                Err(Errno::EXIST) => None,
                Err(errno) => {
                    let error = anyhow::Error::from(errno)
                        .context(format!("Create archive destination directory {next:?}"));
                    return Ok(done(ItemStatus::Failed, ARCHIVE.failed)
                        .with_file_error(FileErrorStage::Move, error_message(&error)));
                }
            }
        } else {
            None
        };
        if !published_only {
            sync_move_directory(&target, &anchor)?;
        }
        match target.descend(OsStr::new(part)) {
            Ok(()) => {
                if let Some((before, entry)) = created
                    && let Some(evidence) = &mut evidence
                    && fs::FileType::from_raw_mode(entry.st_mode) == fs::FileType::Directory
                    && fs::fstat(&target).is_ok_and(|current| {
                        current.st_dev == entry.st_dev && current.st_ino == entry.st_ino
                    })
                {
                    evidence.created_directory(next.clone(), &anchor, &before, &entry);
                }
                anchor = next;
            }
            Err(error) if published_only && at_source && denied_path(&error) => {
                return Err(super::UnpublishedMove.into());
            }
            Err(error) if denied_path(&error) => {
                return Ok(conflict(
                    error.context(format!("Open archive destination directory {next:?}")),
                ));
            }
            Err(error) => {
                return Err(error.context(format!("Open archive destination directory {next:?}")));
            }
        }
    }
    let source = match source {
        Ok(source) => source,
        Err(error) => {
            let dest_path = relative_path(&intent.parent, &plan.audio.destination);
            if plan
                .audio
                .identity
                .matches(&target, &plan.audio.destination)
                .with_context(|| format!("Verify audio at archive destination {dest_path:?}"))?
            {
                let target_error = match &plan.merge {
                    Some(merge) => {
                        match merge.verify_without_source(root, &intent.parent, &target, plan)? {
                            Ok(()) => {
                                return Ok(item(
                                    &plan.path,
                                    &dest_path,
                                    ItemStatus::Updated,
                                    None,
                                    &plan.media,
                                ));
                            }
                            Err(error) => Some(error),
                        }
                    }
                    None => None,
                };
                let error = error.context(format!(
                    "Audio is at {dest_path:?}; archive source directory could not be reopened"
                ));
                let mut pending = item(
                    &plan.path,
                    &dest_path,
                    ItemStatus::Failed,
                    Some(ARCHIVE.incomplete),
                    &plan.media,
                )
                .with_file_error(FileErrorStage::Verify, error_message(&error));
                if let Some(error) = target_error {
                    pending =
                        pending.with_file_error(FileErrorStage::Verify, error_message(&error));
                }
                return Ok(pending);
            }
            return Ok(conflict(error));
        }
    };
    if target.id().device != plan.audio.identity.device {
        return Ok(done(ItemStatus::Skipped, "cross_device"));
    }
    apply_move(
        root,
        plan,
        &source,
        &intent.parent,
        &target,
        ARCHIVE,
        published_only,
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn replan_proves_a_foreign_target_without_discarding_a_published_sidecar() -> Result<()> {
    use std::fs;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("source"))?;
    fs::create_dir(root.join("destination"))?;
    fs::write(root.join("source/audio.wav"), b"audio")?;
    fs::write(root.join("source/audio.lrc"), b"lyrics")?;
    let expected = super::identity(&root, "source/audio.wav")?;
    let Decision::Move(intent) = prepare_target(
        &root,
        "source/audio.wav",
        &Media::default(),
        "destination",
        "destination/album/audio.wav",
        &expected,
    )?
    else {
        anyhow::bail!("expected unpublished audio and LRC");
    };
    fs::create_dir(root.join("destination/album"))?;
    fs::write(root.join("destination/album/audio.wav"), b"foreign audio")?;
    assert!(intent.still_at_source(&root)?);
    assert!(intent.activity(&root).is_err());
    let source_lyric = root.join("source/audio.lrc");
    let target_lyric = root.join("destination/album/audio.lrc");
    fs::hard_link(&source_lyric, &target_lyric)?;
    assert!(!intent.still_at_source(&root)?);
    fs::remove_file(&source_lyric)?;
    fs::write(&source_lyric, b"new lyrics")?;
    assert!(!intent.still_at_source(&root)?);
    assert_eq!(fs::read(target_lyric)?, b"lyrics");
    Ok(())
}
