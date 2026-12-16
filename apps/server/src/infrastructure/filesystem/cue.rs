//! Rooted CUE discovery, lexical FILE rewriting and checkpointed publication.
mod files;
mod publish;
mod text;

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::application::diagnostics::error_message;
use crate::domain::diagnostics::{AttachmentAction, AttachmentResult};

use super::{DirectoryId, FileIdentity, open_directory, open_parent, relative_path, split_path};
use files::{FileProof, cue_names, free_target, read_cue, valid_cue_path};
use publish::Prepared;

pub(crate) use files::resolve_parent;
pub(crate) use publish::{advance, reconsider};
pub(crate) use text::{AudioSheet, inspect_audio};

/// Discover direct regular CUE siblings of the supplied music paths.
pub(crate) fn discover(root: &Path, tracks: &[String]) -> Result<Vec<String>> {
    let parents = tracks
        .iter()
        .map(|path| {
            split_path(path)
                .map(|(parent, _)| parent)
                .context("Invalid music path")
        })
        .collect::<Result<BTreeSet<_>>>()?;
    let mut cues = Vec::new();
    for parent in parents {
        cues.extend(discover_directory(root, parent)?);
    }
    Ok(cues)
}

pub(crate) fn discover_directory(root: &Path, parent: &str) -> Result<Vec<String>> {
    let dir =
        open_directory(root, parent).with_context(|| format!("Open CUE directory {parent:?}"))?;
    let names = cue_names(&dir).with_context(|| format!("Discover CUE files in {parent:?}"))?;
    ensure!(
        open_directory(root, parent)?.ancestors == dir.ancestors,
        "CUE directory changed during discovery {parent:?}"
    );
    Ok(names
        .into_iter()
        .map(|name| relative_path(parent, &name))
        .collect())
}

/// The original CUE bytes and exact identity, captured before moving audio.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Captured {
    source: Source,
    bytes: Vec<u8>,
}

impl Captured {
    pub(crate) fn path(&self) -> &str {
        &self.source.path
    }

    pub(crate) fn identity(&self) -> &FileIdentity {
        self.source.proof.identity()
    }

    /// Interpret relative references lexically. No referenced path is opened.
    pub(crate) fn references(&self) -> Result<Vec<String>> {
        let (parent, _) = split_path(self.path()).context("Invalid captured CUE path")?;
        text::references(&self.bytes, parent)
    }

    /// A second, malformed directive does not erase an independently resolved FILE.
    pub(crate) fn audio_dependencies(&self) -> Vec<String> {
        self.references().unwrap_or_else(|_| {
            let parent = split_path(self.path()).map_or("", |(parent, _)| parent);
            text::inspect_audio(&self.bytes, parent).map_or_else(Vec::new, |sheet| sheet.references)
        })
    }

    pub(crate) fn protected_content(
        &self,
        root: &Path,
        target_parent: &str,
        paths: &BTreeMap<String, String>,
        update: bool,
    ) -> Result<Option<Vec<u8>>> {
        let (dir, name) = open_parent(root, self.path())?;
        ensure!(
            dir.ancestors == self.source.ancestors
                && self.source.proof.matches_content(&self.bytes)
                && files::open_exact(&dir, name, &self.source.proof, false)?.is_some(),
            "Original CUE changed after capture at {:?}",
            self.path()
        );
        if !update {
            return Ok(None);
        }
        let (parent, _) = split_path(self.path()).context("Invalid captured CUE path")?;
        let bytes = text::rewrite(&self.bytes, parent, target_parent, paths)?;
        ensure!(
            bytes.len() <= files::MAX_BYTES,
            "Rewritten CUE exceeds size limit"
        );
        Ok((bytes != self.bytes).then_some(bytes))
    }
}

pub(crate) fn capture(root: &Path, path: &str) -> Result<Captured> {
    ensure!(valid_cue_path(root, path), "Invalid CUE path {path:?}");
    let (dir, name) = open_parent(root, path)?;
    let (opened, bytes) = read_cue(&dir, name).with_context(|| format!("Read CUE {path:?}"))?;
    ensure!(
        open_parent(root, path)?.0.ancestors == dir.ancestors && opened.still_named(&dir, name)?,
        "CUE replaced during capture {path:?}"
    );
    Ok(Captured {
        source: Source {
            path: path.into(),
            ancestors: dir.ancestors.clone(),
            proof: opened.proof,
        },
        bytes,
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Source {
    path: String,
    ancestors: Vec<DirectoryId>,
    proof: FileProof,
}

/// Persist before advance. Always persist the new intent returned by a checkpoint.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Intent {
    source: Source,
    target: String,
    target_ancestors: Vec<DirectoryId>,
    update: bool,
    phase: Phase,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum Phase {
    Planned(Vec<u8>),
    Ready(Prepared),
    Published(Prepared),
    Retired(Prepared),
    Discarding { previous: Prepared, next: Selection },
    Retain(Option<String>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum Selection {
    Output(Vec<u8>),
    Retain(Option<String>),
}

impl Selection {
    fn into_phase(self) -> Phase {
        match self {
            Self::Output(bytes) => Phase::Planned(bytes),
            Self::Retain(message) => Phase::Retain(message),
        }
    }
}

impl Intent {
    pub(crate) fn source_path(&self) -> &str {
        &self.source.path
    }

    pub(crate) fn target_path(&self) -> &str {
        &self.target
    }

    fn in_place(&self) -> bool {
        self.source_path() == self.target_path()
    }

    fn checkpoint(&self, phase: Phase) -> Step {
        Step::Checkpoint(Box::new(self.with_phase(phase)))
    }

    fn with_phase(&self, phase: Phase) -> Self {
        Self {
            source: self.source.clone(),
            target: self.target.clone(),
            target_ancestors: self.target_ancestors.clone(),
            update: self.update,
            phase,
        }
    }

    fn result(&self) -> AttachmentResult {
        let action = if self.in_place() {
            AttachmentAction::Updated
        } else if split_path(self.source_path()).map(|(_, name)| name)
            != split_path(self.target_path()).map(|(_, name)| name)
        {
            AttachmentAction::Renamed
        } else {
            AttachmentAction::Moved
        };
        result(self.source_path(), self.target_path(), action, None)
    }

    fn retain(&self, message: &str) -> Step {
        Step::Done(retained(self.source_path(), Some(message.into())))
    }

    fn pending(&self, message: impl Into<String>) -> Step {
        Step::Pending(result(
            self.source_path(),
            self.target_path(),
            AttachmentAction::Failed,
            Some(message.into()),
        ))
    }
}

pub(crate) enum Preparation {
    Ready(Box<Intent>),
    Done(AttachmentResult),
}

pub(crate) enum Step {
    Checkpoint(Box<Intent>),
    Done(AttachmentResult),
    /// Preserve the saved intent. Publication or cleanup remains unproved.
    Pending(AttachmentResult),
}

/// Resolve the name that a moved sheet would use without creating its folder.
pub(crate) fn preview_target(root: &Path, source: &str, parent: &str) -> Result<String> {
    let (source_parent, name) = split_path(source).context("Invalid captured CUE path")?;
    if source_parent == parent {
        return Ok(source.to_owned());
    }
    match open_directory(root, parent) {
        Ok(directory) => free_target(root, &directory, parent, name),
        Err(error)
            if error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) =>
        {
            Ok(relative_path(parent, name))
        }
        Err(error) => Err(error),
    }
}

/// Plan for the actual destination after the target parent exists. Every FILE
/// must have an independently confirmed mapping, including stationary peers.
pub(crate) fn prepare(
    root: &Path,
    captured: &Captured,
    target_parent: &str,
    paths: &BTreeMap<String, String>,
    update: bool,
) -> Result<Preparation> {
    let (source_parent, name) = split_path(captured.path()).context("Invalid captured CUE path")?;
    ensure!(
        valid_cue_path(root, captured.path()),
        "Invalid captured CUE path"
    );
    ensure!(
        captured.bytes.len() <= files::MAX_BYTES
            && captured.source.proof.matches_content(&captured.bytes),
        "Captured CUE bytes do not match their proof"
    );
    let (source_dir, _) = open_parent(root, captured.path())?;
    if source_dir.ancestors != captured.source.ancestors
        || files::open_exact(&source_dir, name, &captured.source.proof, false)?.is_none()
    {
        return Ok(Preparation::Done(retained(
            captured.path(),
            Some("Original CUE changed after capture".into()),
        )));
    }
    let (target_parent, target_dir) = files::existing_parent(root, target_parent)
        .with_context(|| format!("Open CUE destination {target_parent:?}"))?;
    let in_place = target_dir.ancestors == source_dir.ancestors;
    let target_parent = if in_place {
        source_parent
    } else {
        &target_parent
    };
    let selection = select_output(&captured.bytes, source_parent, target_parent, paths, update)?;
    let bytes = match selection {
        Selection::Output(bytes) => bytes,
        Selection::Retain(message) => {
            return Ok(Preparation::Done(retained(captured.path(), message)));
        }
    };
    let target = if in_place {
        captured.path().into()
    } else {
        free_target(root, &target_dir, target_parent, name)?
    };
    Ok(Preparation::Ready(Box::new(Intent {
        source: captured.source.clone(),
        target,
        target_ancestors: target_dir.ancestors,
        update,
        phase: Phase::Planned(bytes),
    })))
}

fn select_output(
    original: &[u8],
    source_parent: &str,
    target_parent: &str,
    paths: &BTreeMap<String, String>,
    update: bool,
) -> Result<Selection> {
    let bytes = if update {
        match text::rewrite(original, source_parent, target_parent, paths) {
            Ok(bytes) => bytes,
            Err(error) => return Ok(Selection::Retain(Some(error_message(&error)))),
        }
    } else {
        original.to_vec()
    };
    if source_parent == target_parent && bytes == original {
        return Ok(Selection::Retain(None));
    }
    ensure!(
        bytes.len() <= files::MAX_BYTES,
        "Rewritten CUE exceeds size limit"
    );
    Ok(Selection::Output(bytes))
}

fn retained(source: &str, message: Option<String>) -> AttachmentResult {
    result(source, source, AttachmentAction::Retained, message)
}

fn result(
    source: &str,
    target: &str,
    action: AttachmentAction,
    message: Option<String>,
) -> AttachmentResult {
    AttachmentResult {
        source: source.into(),
        target: target.into(),
        action,
        message,
    }
}
