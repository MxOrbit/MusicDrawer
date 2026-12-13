use std::{fmt, path::Path};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use super::{
    Decision, FileIdentity, FileMove, PinnedDirectory, activity, archive, item, open_directory,
    open_parent, relative_path, reopen, split_path, stat,
};
use crate::application::diagnostics::error_message;
use crate::domain::diagnostics::FileErrorStage;
use crate::domain::jobs::{ItemStatus, JobItem};
use crate::domain::media::Media;
use crate::domain::organization::MAX_COMPONENT_BYTES;

mod names;
mod shared;

pub(super) use names::component;
use names::{Names, numbered};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)] // JobItem is the existing terminal value.
pub(crate) enum Plan {
    Ready(Box<Intent>),
    Done(JobItem),
}

#[derive(Debug)]
pub(crate) struct Incomplete {
    pub item: JobItem,
}

impl fmt::Display for Incomplete {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            output,
            "Audio at {:?} has an incomplete paired move",
            self.item.actual_path
        )?;
        if let Some(details) = &self.item.details {
            for error in &details.file_errors {
                write!(output, ". {}", error.message)?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for Incomplete {}

#[derive(Debug)]
pub(crate) struct CheckpointError(anyhow::Error);

impl fmt::Display for CheckpointError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("Save shared lyric publication checkpoint")
    }
}

impl std::error::Error for CheckpointError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Intent(archive::Intent);

impl Intent {
    pub(crate) fn require_source_stamp(&mut self, changed: (i64, i64)) {
        self.0
            .movement
            .merge
            .as_mut()
            .expect("merge settings")
            .source_stamp = Some(changed);
    }

    pub(crate) fn source_path(&self) -> &str {
        self.0.source_path()
    }

    pub(crate) fn target_path(&self) -> String {
        self.0.target_path()
    }

    pub(crate) fn output_identity(&self) -> &FileIdentity {
        self.0.output_identity()
    }

    pub(crate) fn activity(&self, root: &Path) -> Result<(activity::WriteEvidence, bool)> {
        let primary = self.0.activity(root);
        if primary.is_ok() {
            return primary;
        }
        let movement = &self.0.movement;
        let Some(lyric) = &movement.lyrics else {
            return primary;
        };
        let (parent, _) = split_path(self.source_path()).context("invalid merge source")?;
        let Some(source) = reopen(root, parent, &movement.ancestors)? else {
            return primary;
        };
        let target_path = self.target_path();
        let (target, audio) = open_parent(root, &target_path)?;
        if !self.output_identity().matches(&target, audio)?
            || !lyric.identity.matches(&source, &lyric.source)?
        {
            return primary;
        }
        // An interrupted merge may only need to publish the verified lyric.
        let paths = vec![(
            relative_path(parent, &lyric.source),
            relative_path(&self.0.parent, &lyric.destination),
        )];
        Ok((activity::WriteEvidence::track_move(root, paths)?, false))
    }

    /// A private lyric copy may already be durable while both names are
    /// unpublished. It still needs an edition check before the audio can move.
    pub(crate) fn unpublished(&self, root: &Path) -> Result<bool> {
        if self.settings().proof.is_some() && self.0.still_at_source(root)? {
            return Ok(true);
        }
        self.still_at_source(root)
    }

    /// Keep the checkpoint until the verified private copy is gone. A
    /// replacement at either public name must never be removed here.
    pub(crate) fn retire_stage(&self, root: &Path) -> Result<()> {
        if self.settings().proof.is_some() {
            ensure!(self.unpublished(root)?, "Shared lyric publication changed");
            shared::discard(root, self)?;
            ensure!(
                self.still_at_source(root)?,
                "Could not retire the shared lyric stage"
            );
        }
        Ok(())
    }

    pub(crate) fn still_at_source(&self, root: &Path) -> Result<bool> {
        if let Some((shared, proof)) = self
            .settings()
            .shared
            .as_ref()
            .zip(self.settings().proof.as_ref())
        {
            ensure!(
                shared.valid_stage_name(),
                "invalid shared lyric staging name"
            );
            let (parent, _) = split_path(self.source_path()).context("invalid merge source")?;
            let Some(dir) = reopen(root, parent, &self.0.movement.ancestors)? else {
                return Ok(false);
            };
            if stat(&dir, &shared.stage)?.is_some() {
                return Ok(false); // Apply must replay or retire the stage first.
            }
            let target = relative_path(&self.0.parent, &shared.destination);
            match open_parent(root, &target) {
                Ok((dir, name)) if proof.matches(&dir, name, true)? => return Ok(false),
                Ok(_) => (),
                Err(err) if super::denied_path(&err) => (),
                Err(err) => return Err(err),
            }
            let mut plan = self.0.clone();
            plan.movement.lyrics = None;
            return plan.still_at_source(root);
        }
        self.0.still_at_source(root)
    }

    pub(crate) fn affected_paths(&self) -> Vec<String> {
        let mut paths = self.0.affected_paths();
        if let Some(shared) = self.settings().shared.as_ref() {
            let parent = self.source_path().rsplit_once('/').map_or("", |(p, _)| p);
            paths.truncate(2); // The private stage path isn't a library member.
            paths.push(relative_path(parent, &shared.name));
            paths.push(relative_path(&self.0.parent, &shared.destination));
        }
        paths
    }

    pub(crate) fn renamed(&self) -> bool {
        self.settings().renamed
    }

    #[cfg(test)]
    pub(crate) fn lyric_target(&self) -> Option<String> {
        self.settings()
            .shared
            .as_ref()
            .map(|shared| &shared.destination)
            .or_else(|| {
                self.0
                    .movement
                    .lyrics
                    .as_ref()
                    .map(|lyric| &lyric.destination)
            })
            .map(|lyric| relative_path(&self.0.parent, lyric))
    }

    fn settings(&self) -> &Settings {
        self.0
            .movement
            .merge
            .as_ref()
            .expect("merge planner adds its settings")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Settings {
    // The archive checkpoint supplies this before each attempt. It belongs
    // to the original audio, never to its already-published destination.
    #[serde(skip)]
    source_stamp: Option<(i64, i64)>,
    destination_anchor: String,
    renamed: bool,
    shared: Option<shared::SharedLyrics>,
    proof: Option<shared::StageProof>,
}

impl Settings {
    pub(super) fn valid_lyric_source(&self, source: &str, lyric: &str) -> bool {
        match &self.shared {
            Some(shared) => {
                shared.valid_stage_name()
                    && shared.stage == lyric
                    && self.proof.is_some()
                    && names::same_stem(&shared.name, source)
            }
            None => names::same_stem(lyric, source),
        }
    }

    /// The ancestry already pins the inodes. Also verify normalized names so a
    /// newly arrived case variant isn't silently treated as a second branch.
    pub(super) fn verify_parent(&self, root: &Path, parent: &str) -> Result<Result<()>> {
        let mut dir = open_directory(root, &self.destination_anchor)?;
        let mut current = self.destination_anchor.clone();
        for part in archive::suffix(&self.destination_anchor, parent)? {
            match component(&dir, &current, part)? {
                Ok(actual) if actual == part => (),
                Ok(actual) => {
                    return Ok(Err(anyhow!(
                        "Merge directory {part:?} now matches {actual:?} in {current:?}"
                    )));
                }
                Err(error) => return Ok(Err(error)),
            }
            dir.descend(part.as_ref())?;
            current = relative_path(&current, part);
        }
        Ok(Ok(()))
    }

    pub(super) fn verify_stage(
        &self,
        source: &PinnedDirectory,
        target: &PinnedDirectory,
        published: bool,
    ) -> Result<bool> {
        if let Some((shared, proof)) = self.shared.as_ref().zip(self.proof.as_ref()) {
            let (parent, name) = if published {
                (target, &shared.destination)
            } else {
                (source, &shared.stage)
            };
            return proof.matches(parent, name, published);
        }
        Ok(self.shared.is_none())
    }

    pub(super) fn has_shared_lyrics(&self) -> bool {
        self.shared.is_some()
    }

    pub(super) fn guard_shared(
        &self,
        root: &Path,
        source_parent: &str,
    ) -> Result<Result<Option<activity::FileGuard>>> {
        let Some(shared) = &self.shared else {
            return Ok(Ok(None));
        };
        let path = relative_path(source_parent, &shared.name);
        match activity::try_guard(root, &path, Some(&shared.identity))? {
            activity::GuardResult::Ready(guard) => Ok(Ok(Some(guard))),
            activity::GuardResult::Busy => Err(activity::MoveBusy.into()),
            activity::GuardResult::Changed => {
                Ok(Err(anyhow!("Shared lyric {path:?} changed after staging")))
            }
        }
    }

    pub(super) fn verify_entries(
        &self,
        source: &PinnedDirectory,
        target: &PinnedDirectory,
        plan: &super::Intent,
        audio_moved: bool,
        lyric_moved: bool,
    ) -> Result<Option<(&'static str, anyhow::Error)>> {
        if let Some(conflict) = self.verify_target(target, plan, audio_moved, lyric_moved)? {
            return Ok(Some(conflict));
        }
        if self.has_shared_lyrics() && !lyric_moved && !self.verify_stage(source, target, false)? {
            return Ok(Some((
                "lyrics_conflict",
                anyhow!(
                    "Staged lyric for {:?} no longer matches its checkpoint",
                    plan.audio.destination
                ),
            )));
        }
        if audio_moved && lyric_moved {
            return Ok(None);
        }
        self.verify_source(source, plan, audio_moved, lyric_moved)
    }

    pub(super) fn verify_target(
        &self,
        target: &PinnedDirectory,
        plan: &super::Intent,
        audio_moved: bool,
        lyric_moved: bool,
    ) -> Result<Option<(&'static str, anyhow::Error)>> {
        let audio = &plan.audio;
        let target_names = Names::read(target)?;
        if let Some(name) = target_names.other_audio(
            &audio.destination,
            if audio_moved { &audio.destination } else { "" },
        ) {
            return Ok(Some((
                "destination_exists",
                anyhow!(
                    "Audio entry {name:?} occupies the stem for {:?}",
                    audio.destination
                ),
            )));
        }
        let target_lyrics = target_names.lyrics(&audio.destination);
        let expected_lyric = plan
            .lyrics
            .as_ref()
            .filter(|_| lyric_moved)
            .map(|lyric| vec![lyric.destination.as_str()])
            .unwrap_or_default();
        if target_lyrics != expected_lyric
            || (expected_lyric.is_empty()
                && stat(target, &names::lrc_name(&audio.destination))?.is_some())
        {
            return Ok(Some((
                "destination_exists",
                anyhow!(
                    "Lyric entries {target_lyrics:?} conflict with {:?}",
                    audio.destination
                ),
            )));
        }
        if self.has_shared_lyrics() && lyric_moved && !self.verify_stage(target, target, true)? {
            return Ok(Some((
                "lyrics_conflict",
                anyhow!(
                    "Shared lyric copy for {:?} no longer matches its checkpoint",
                    audio.destination
                ),
            )));
        }
        Ok(None)
    }

    pub(super) fn verify_without_source(
        &self,
        root: &Path,
        parent: &str,
        target: &PinnedDirectory,
        plan: &super::Intent,
    ) -> Result<Result<()>> {
        if let Err(error) = self.verify_parent(root, parent)? {
            return Ok(Err(error));
        }
        if let Err(error) = super::reopen_observed(root, parent, &target.ancestors)? {
            return Ok(Err(error));
        }
        if let Some((_, error)) = self.verify_target(target, plan, true, true)? {
            return Ok(Err(error));
        }
        for entry in std::iter::once(&plan.audio).chain(&plan.lyrics) {
            // With no access to the old pathname, a remaining hard link could
            // be a second name for an entry that never moved.
            let proved = stat(target, &entry.destination)?.is_some_and(|observed| {
                observed.st_nlink == 1
                    && FileIdentity::of(&observed).as_ref() == Some(&entry.identity)
            });
            if !proved {
                return Ok(Err(anyhow!(
                    "Cannot verify published merge entry {:?} against its saved identity",
                    relative_path(parent, &entry.destination),
                )));
            }
        }
        Ok(Ok(()))
    }

    fn verify_source(
        &self,
        source: &PinnedDirectory,
        plan: &super::Intent,
        audio_moved: bool,
        lyric_moved: bool,
    ) -> Result<Option<(&'static str, anyhow::Error)>> {
        let audio = &plan.audio;
        if !audio_moved
            && let Some(expected) = self.source_stamp
            && stat(source, &audio.source)?.as_ref().map(shared::ctime) != Some(expected)
        {
            return Ok(Some((
                "album_archive_conflict",
                anyhow!("Audio tags at {:?} changed after album matching", plan.path),
            )));
        }
        let source_names = Names::read(source)?;
        let observed = source_names.lyrics(&audio.source);
        let expected = match (&self.shared, &plan.lyrics, lyric_moved) {
            (Some(shared), _, _) if !audio_moved => Some(shared.name.as_str()),
            (None, Some(lyric), false) => {
                if let Some(other) = source_names.source_peer(source, &audio.source)? {
                    return Ok(Some((
                        "lyrics_conflict",
                        anyhow!(
                            "Audio entry {other:?} now shares source lyric {:?}",
                            lyric.source
                        ),
                    )));
                }
                Some(lyric.source.as_str())
            }
            (Some(_), _, _) => return Ok(None),
            _ => None,
        };
        if observed != expected.into_iter().collect::<Vec<_>>() {
            return Ok(Some((
                "lyrics_conflict",
                anyhow!(
                    "Source lyric entries {observed:?} for {:?} changed since planning",
                    plan.path
                ),
            )));
        }
        Ok(None)
    }
}

pub(crate) fn prepare(
    root: &Path,
    path: &str,
    media: &Media,
    destination_anchor: &str,
    proposed_target: &str,
    expected: &FileIdentity,
) -> Result<Plan> {
    Ok(
        match archive::prepare_merge(
            root,
            path,
            media,
            destination_anchor,
            proposed_target,
            expected,
        )? {
            Decision::Move(intent) => Plan::Ready(Box::new(Intent(intent))),
            Decision::Done(item) => Plan::Done(item),
        },
    )
}

/// Allocate the shared-lyric copy, if any, and durably checkpoint its identity
/// before archive can publish either the audio or the staged lyric.
pub(crate) fn apply(
    root: &Path,
    intent: &Intent,
    mut evidence: Option<&mut activity::WriteEvidence>,
    save: &mut dyn FnMut(&Intent) -> Result<()>,
) -> Result<JobItem> {
    let mut staged;
    let intent = if intent.settings().shared.is_some() && intent.settings().proof.is_none() {
        staged = intent.clone();
        if let Some(failure) = shared::stage(root, &mut staged, save)? {
            return Ok(failure);
        }
        if let Some(evidence) = &mut evidence
            && let Ok((observed, false)) = staged.activity(root)
        {
            **evidence = observed;
        }
        &staged
    } else {
        intent
    };
    let result = match archive::apply_observed(root, &intent.0, false, evidence) {
        Err(error) if intent.0.audio_published(root).unwrap_or(false) => {
            return Err(incomplete_error(intent, FileErrorStage::Move, &error));
        }
        Err(error) if error.is::<activity::MoveBusy>() && intent.settings().proof.is_some() => {
            // The caller's initial observation predates the callback. A busy
            // result must not make it discard the newly durable stage.
            return Err(anyhow!(
                "Shared lyric checkpoint for {:?} is awaiting a filesystem lock: {error:#}",
                intent.target_path()
            ));
        }
        result => result?,
    };
    if result.actual_path == intent.source_path()
        && result.status != ItemStatus::Updated
        && result.reason.as_deref() != Some("archive_incomplete")
    {
        // Retire a failed, wholly unpublished private copy. Keep the original
        // shared lyric, and keep the intent if the cleanup itself is uncertain.
        shared::discard(root, intent)?;
    }
    completed_or_pending(result)
}

/// Read-only acknowledgment of a completed pair. A partial pair retains its
/// checkpoint for an active retry, which can complete the missing rename.
pub(crate) fn reconcile(
    root: &Path,
    intent: &Intent,
    evidence: Option<&mut activity::WriteEvidence>,
) -> Result<JobItem> {
    let observed = archive::apply_observed(root, &intent.0, true, evidence).map_err(|error| {
        if !error.is::<super::UnpublishedMove>() && intent.0.audio_published(root).unwrap_or(false)
        {
            incomplete_error(intent, FileErrorStage::Verify, &error)
        } else {
            error
        }
    })?;
    completed_or_pending(observed)
}

fn incomplete_error(
    intent: &Intent,
    stage: FileErrorStage,
    error: &anyhow::Error,
) -> anyhow::Error {
    Incomplete {
        item: item(
            intent.source_path(),
            &intent.target_path(),
            ItemStatus::Failed,
            Some("archive_incomplete"),
            &intent.0.movement.media,
        )
        .with_file_error(stage, error_message(error)),
    }
    .into()
}

fn completed_or_pending(item: JobItem) -> Result<JobItem> {
    if item.reason.as_deref() == Some("archive_incomplete") {
        return Err(Incomplete { item }.into());
    }
    Ok(item)
}

pub(super) fn plan_move(
    path: &str,
    media: &Media,
    source: &PinnedDirectory,
    target: Option<&PinnedDirectory>,
    mut audio: FileMove,
    max_name: usize,
    destination_anchor: &str,
) -> Result<Decision> {
    let done = |status, reason, error: Option<anyhow::Error>| {
        let mut row = item(path, path, status, reason, media);
        if let Some(error) = error {
            row = row.with_file_error(FileErrorStage::Plan, error_message(&error));
        }
        Ok(Decision::Done(row))
    };
    let max_name = max_name.min(MAX_COMPONENT_BYTES);
    let same_directory = target.is_some_and(|target| source.id() == target.id());
    if same_directory && names::is_candidate(&audio.source, &audio.destination, max_name) {
        return done(ItemStatus::Unchanged, None, None);
    }

    let source_names = Names::read(source)?;
    let lyrics = source_names.lyrics(&audio.source);
    let (lyric, shared) = match lyrics.as_slice() {
        [] => (None, false),
        [name] => {
            let Some(identity) = stat(source, name)?.as_ref().and_then(FileIdentity::of) else {
                return done(
                    ItemStatus::Skipped,
                    Some("lyrics_conflict"),
                    Some(anyhow!(
                        "Lyric entry {name:?} for {path:?} is unavailable or not a regular file"
                    )),
                );
            };
            if identity.same_file(&audio.identity) {
                return done(
                    ItemStatus::Skipped,
                    Some("lyrics_conflict"),
                    Some(anyhow!("Lyric entry {name:?} refers to audio {path:?}")),
                );
            }
            let shared = source_names.source_peer(source, &audio.source)?.is_some();
            (Some((name.to_string(), identity)), shared)
        }
        _ => {
            return done(
                ItemStatus::Skipped,
                Some("lyrics_conflict"),
                Some(anyhow!("Multiple lyric entries match {path:?}: {lyrics:?}")),
            );
        }
    };

    let target_names = target.map(Names::read).transpose()?;
    let proposed = &audio.destination;
    let mut renamed = false;
    if let Some((target, names)) = target.zip(target_names.as_ref()) {
        let mut index = 1;
        loop {
            let Some(candidate) = numbered(proposed, index, max_name) else {
                return done(ItemStatus::Skipped, Some("invalid_filename"), None);
            };
            let lrc = names::lrc_name(&candidate);
            if names
                .other_audio(&candidate, if same_directory { &audio.source } else { "" })
                .is_none()
                && names.lyrics(&candidate).is_empty()
                && !names.normalized_entry(&candidate)
                && stat(target, &candidate)?.is_none()
                && stat(target, &lrc)?.is_none()
            {
                renamed = index > 1;
                audio.destination = candidate;
                break;
            }
            // Each rejected normalized stem must be held by an entry. Native
            // equivalences can be broader, so retain a bounded search.
            if index > names.len().max(1) {
                return done(
                    ItemStatus::Skipped,
                    Some("destination_exists"),
                    Some(anyhow!("No available numeric name for {proposed:?}")),
                );
            }
            index += 1;
        }
    } else if numbered(proposed, 1, max_name).is_none() {
        return done(ItemStatus::Skipped, Some("invalid_filename"), None);
    }

    let lyric_destination = names::lrc_name(&audio.destination);
    let (lyrics, shared) = match lyric {
        Some((name, identity)) if shared => (
            None,
            Some(shared::SharedLyrics {
                name,
                identity,
                destination: lyric_destination,
                stage: shared::stage_name(),
            }),
        ),
        Some((source, identity)) => (
            Some(FileMove {
                source,
                destination: lyric_destination,
                identity,
            }),
            None,
        ),
        None => (None, None),
    };
    ensure!(
        audio.destination.len() <= max_name,
        "merge destination exceeds the name limit"
    );
    Ok(Decision::Move(super::Intent {
        path: path.to_owned(),
        ancestors: source.ancestors.clone(),
        audio,
        lyrics,
        merge: Some(Settings {
            source_stamp: None,
            destination_anchor: destination_anchor.to_owned(),
            renamed,
            shared,
            proof: None,
        }),
        leaves_shared_lyrics: false,
        media: media.clone(),
    }))
}

#[cfg(test)]
mod tests;
