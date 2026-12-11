use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, Mode};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::{
    DirectoryId, FileIdentity, FileMove, Reasons, activity, apply_move, denied_path, item,
    open_directory, open_parent, plan_move, relative_path, reopen, split_path, stat, validate_move,
};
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

#[derive(Debug, Serialize, Deserialize)]
pub struct Intent {
    movement: super::Intent,
    /// Deepest existing destination directory at prepare time.
    anchor: String,
    ancestors: Vec<DirectoryId>,
    parent: String,
}

impl Intent {
    pub fn source_path(&self) -> &str {
        self.movement.source_path()
    }

    pub fn target_path(&self) -> String {
        relative_path(&self.parent, &self.movement.audio.destination)
    }

    pub(crate) fn affected_paths(&self) -> Vec<String> {
        self.movement.affected_paths(&self.parent)
    }

    pub(crate) fn output_identity(&self) -> &FileIdentity {
        self.movement.output_identity()
    }

    pub(crate) fn activity(&self, root: &Path) -> Result<(activity::WriteEvidence, bool)> {
        self.movement.activity_at(root, &self.parent)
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
    std::iter::once(&movement.audio)
        .chain(&movement.lyrics)
        .all(|file| dir.join(&file.destination).as_os_str().len() <= MAX_PATH_BYTES)
}

/// Computes the move and pins existing directory identities. Only apply creates directories.
pub fn prepare(
    root: &Path,
    path: &str,
    media: &Media,
    options: &ArchiveOptions,
    expected: &FileIdentity,
) -> Result<Decision> {
    prepare_move(root, path, media, &options.destination, expected, || {
        archive_target(path, media, options)
    })
}

/// Plans a physical audio/LRC move to a pre-rendered root-relative path.
pub fn prepare_target(
    root: &Path,
    path: &str,
    media: &Media,
    destination_anchor: &str,
    target_path: &str,
    expected: &FileIdentity,
) -> Result<Decision> {
    prepare_move(root, path, media, destination_anchor, expected, || {
        ArchiveTarget::Path(target_path.to_owned())
    })
}

fn prepare_move(
    root: &Path,
    path: &str,
    media: &Media,
    destination_anchor: &str,
    expected: &FileIdentity,
    target: impl FnOnce() -> ArchiveTarget,
) -> Result<Decision> {
    let done = |actual: &str, status, reason| {
        Ok(Decision::Done(item(path, actual, status, reason, media)))
    };
    if split_path(path).is_none() {
        return done("", ItemStatus::Failed, Some(ARCHIVE.conflict));
    }
    let (directory, source) = match open_parent(root, path) {
        Ok(parent) => parent,
        Err(error) if denied_path(&error) => {
            return done("", ItemStatus::Failed, Some(ARCHIVE.conflict));
        }
        Err(error) => return Err(error),
    };
    if !expected.matches(&directory, source)? {
        return done("", ItemStatus::Failed, Some(ARCHIVE.conflict));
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
    let Ok(parts) = suffix(destination_anchor, parent) else {
        return done(path, ItemStatus::Failed, Some(ARCHIVE.conflict));
    };
    let mut anchor = destination_anchor.to_owned();
    let mut dest = match open_directory(root, &anchor) {
        Ok(dir) => dir,
        Err(error) if denied_path(&error) => {
            return done(path, ItemStatus::Failed, Some(ARCHIVE.conflict));
        }
        Err(error) => return Err(error),
    };
    for component in parts {
        match dest.descend(OsStr::new(component)) {
            Ok(()) => anchor = relative_path(&anchor, component),
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => break,
            Err(error) if denied_path(&error) => {
                return done(path, ItemStatus::Failed, Some(ARCHIVE.conflict));
            }
            Err(error) => return Err(error),
        }
    }
    let target = (anchor == parent).then_some(&dest);
    if target.is_some_and(|dir| dir.id() == directory.id()) && name == source {
        return done(path, ItemStatus::Unchanged, None);
    }
    if dest.id().device != expected.device || directory.id().device != expected.device {
        return done(path, ItemStatus::Skipped, Some("cross_device"));
    }
    let audio = FileMove {
        source: source.into(),
        destination: name.into(),
        identity: expected.clone(),
    };
    let decision = plan_move(path, media, &directory, target, audio)?;
    if let super::Decision::Move(plan) = &decision
        && plan
            .lyrics
            .as_ref()
            .is_some_and(|lyric| lyric.identity.device != expected.device)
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

/// Reconciles both entries before each rename, including after either half of a pair has moved.
pub fn apply(root: &Path, intent: &Intent) -> Result<JobItem> {
    apply_observed(root, intent, false, None)
}

pub(crate) fn apply_observed(
    root: &Path,
    intent: &Intent,
    published_only: bool,
    mut evidence: Option<&mut activity::WriteEvidence>,
) -> Result<JobItem> {
    let plan = &intent.movement;
    let (source_parent, _) = split_path(&plan.path).context("invalid archive source")?;
    validate_move(plan, source_parent == intent.parent)?;
    let source = reopen(root, source_parent, &plan.ancestors)?;
    let at_source = match &source {
        Some(dir) => plan.audio.identity.matches(dir, &plan.audio.source)?,
        None => false,
    };
    let actual = if at_source { &plan.path } else { "" };
    let done = |status, reason| item(&plan.path, actual, status, Some(reason), &plan.media);
    if !paths_fit(root, &intent.parent, plan) {
        return Ok(done(ItemStatus::Skipped, "invalid_filename"));
    }
    let mut anchor = intent.anchor.clone();
    let Some(mut target) = reopen(root, &anchor, &intent.ancestors)? else {
        return Ok(done(ItemStatus::Failed, ARCHIVE.conflict));
    };
    let source_for_mkdir = source.as_ref().filter(|_| at_source && !published_only);
    if anchor != intent.parent
        && let Some(source) = source_for_mkdir
    {
        activity::lock_move_directory(source)?;
    }
    for part in suffix(&intent.anchor, &intent.parent)? {
        if target.id().device != plan.audio.identity.device {
            return Ok(done(ItemStatus::Skipped, "cross_device"));
        }
        if reopen(root, &anchor, &target.ancestors)?.is_none() {
            return Ok(done(ItemStatus::Failed, ARCHIVE.conflict));
        }
        // Also sync a recovered mkdir whose parent may not have reached disk.
        let created = if let Some(source) = source_for_mkdir {
            if target.id() != source.id() {
                activity::lock_move_directory(&target)?;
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
                Err(_) => return Ok(done(ItemStatus::Failed, ARCHIVE.failed)),
            }
        } else {
            None
        };
        fs::fsync(&target)?;
        match target.descend(OsStr::new(part)) {
            Ok(()) => {
                let next = relative_path(&anchor, part);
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
                return Ok(done(ItemStatus::Failed, ARCHIVE.conflict));
            }
            Err(error) => return Err(error),
        }
    }
    let Some(source) = source else {
        let dest_path = relative_path(&intent.parent, &plan.audio.destination);
        if plan
            .audio
            .identity
            .matches(&target, &plan.audio.destination)?
        {
            return Ok(item(
                &plan.path,
                &dest_path,
                ItemStatus::Failed,
                Some(ARCHIVE.incomplete),
                &plan.media,
            ));
        }
        return Ok(done(ItemStatus::Failed, ARCHIVE.conflict));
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
