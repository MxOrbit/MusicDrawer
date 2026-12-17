use std::{fmt, path::Path};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use super::{
    Decision, FileIdentity, FileMove, Observation, PinnedDirectory, Position, activity, archive,
    item, open_directory, open_parent, relative_path, reopen, split_path, stat,
};
use crate::application::diagnostics::error_message;
use crate::domain::diagnostics::FileErrorStage;
use crate::domain::jobs::{ItemStatus, JobItem};
use crate::domain::media::Media;
use crate::domain::organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};

mod names;
mod shared;

use names::{Names, numbered};

pub(crate) fn same_output_name(path: &str, proposed: &str) -> bool {
    let Some((parent, name)) = split_path(path) else {
        return false;
    };
    let Some((folder, base)) = split_path(proposed) else {
        return false;
    };
    normalized(parent) == normalized(folder)
        && names::is_candidate(
            name,
            base,
            name.len().max(base.len()).min(MAX_COMPONENT_BYTES),
        )
}

/// An existing audio alias can only be reused when its whole lyric stem
/// is free or already points to the corresponding files at the source.
pub(crate) fn compatible_link_lyrics(root: &Path, source: &str, alias: &str) -> Result<bool> {
    let (target_dir, name) = open_parent(root, alias)?;
    let (from, audio) = split_path(source).context("invalid link source")?;
    let to = split_path(alias).context("invalid link path")?.0;
    let names = Names::read(&target_dir)?;
    if names.other_audio(name, name).is_some() {
        return Ok(false);
    }
    let mut existing = names.lyrics(name);
    for lyric in super::lyrics::representatives(root, source, &|_| false)? {
        let Some(target) = super::lyrics::for_target(&lyric, audio, name) else {
            return Ok(false);
        };
        if names.shadows(name, &target) {
            return Ok(false);
        }
        if let Some(index) = existing.iter().position(|entry| *entry == target) {
            if !super::links::points_to(
                root,
                &relative_path(to, &target),
                &relative_path(from, &lyric),
            )? {
                return Ok(false);
            }
            existing.swap_remove(index);
        } else if names.normalized_entry(&target) || stat(&target_dir, &target)?.is_some() {
            return Ok(false);
        }
    }
    Ok(existing.is_empty())
}

/// Recover the audio name encoded by a lyric registered for this proposal.
pub(crate) fn link_gap_candidate(
    source: &str,
    proposed: &str,
    available: &str,
    receipt: &super::links::Receipt,
) -> Option<(usize, String)> {
    use crate::domain::music_unit::stem;

    let (from, audio) = split_path(source)?;
    let (lyric_from, lyric) = split_path(receipt.target_path())?;
    let (folder, name) = split_path(proposed)?;
    let (resolved, _) = split_path(available)?;
    let (to, alias) = split_path(receipt.link_path())?;
    if from != lyric_from || to != resolved {
        return None;
    }
    let mapped = super::lyrics::for_target(lyric, audio, name)?;
    let suffix = mapped.strip_prefix(stem(name))?;
    let base = alias.strip_suffix(suffix)?;
    let (_, extension) = name.rsplit_once('.')?;
    let candidate = format!("{base}.{extension}");
    if !same_output_name(&relative_path(folder, &candidate), proposed) {
        return None;
    }
    let ordinal = if normalized(&candidate) == normalized(name) {
        1
    } else {
        base.rsplit_once(" (")?.1.strip_suffix(')')?.parse().ok()?
    };
    Some((ordinal, relative_path(to, &candidate)))
}

/// A missing audio alias can reuse a stem only when every present lyric
/// belongs to this track and the exact audio name and stem are vacant.
pub(crate) fn owned_link_gap(
    root: &Path,
    source: &str,
    expected: &FileIdentity,
    alias: &str,
    receipts: &[super::links::Receipt],
) -> Result<bool> {
    let (from, audio) = split_path(source).context("invalid link source")?;
    let (to, name) = split_path(alias).context("invalid link path")?;
    if name.len() > MAX_COMPONENT_BYTES || root.join(alias).as_os_str().len() > MAX_PATH_BYTES {
        return Ok(false);
    }
    let source_dir = open_directory(root, from)?;
    let target = match open_directory(root, to) {
        Ok(dir) => dir,
        Err(error)
            if error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let same_source = || -> Result<bool> {
        Ok(stat(&source_dir, audio)?
            .as_ref()
            .and_then(FileIdentity::of)
            .as_ref()
            == Some(expected))
    };
    if !same_source()? {
        return Err(crate::infrastructure::discovery::ReadChanged.into());
    }
    // A lyric shared by multiple source tracks cannot identify the missing alias.
    if super::lyrics::has_other_audio(&source_dir, audio)? {
        return Ok(false);
    }
    let stamp = || -> Result<activity::EntryStamp> {
        Ok(activity::EntryStamp::of(&rustix::fs::fstat(&target)?))
    };
    let before = stamp()?;
    let names = Names::read(&target)?;
    let present = names.lyrics(name);
    if present.is_empty()
        || names.other_audio(name, "").is_some()
        || names.normalized_entry(name)
        || stat(&target, name)?.is_some()
    {
        return Ok(false);
    }
    let movement = FileMove {
        source: audio.into(),
        destination: name.into(),
        identity: expected.clone(),
        changed: None,
    };
    let lyrics = Names::read(&source_dir)?.lyrics(audio);
    let (selected, _) = super::lyrics::select(root, source, &source_dir, &|_| false)?;
    let Ok(lyrics) =
        super::capture_lyrics(source, &source_dir, &movement, &lyrics, (&selected, false))?
    else {
        return Ok(false);
    };
    let mut owned = 0;
    for lyric in lyrics {
        if names.shadows(name, &lyric.destination) {
            return Ok(false);
        }
        if !present.contains(&lyric.destination) {
            if names.normalized_entry(&lyric.destination)
                || stat(&target, &lyric.destination)?.is_some()
            {
                return Ok(false);
            }
            continue;
        }
        let destination = relative_path(to, &lyric.destination);
        let source = relative_path(from, &lyric.source);
        let Some(receipt) = receipts.iter().find(|receipt| {
            receipt.link_path() == destination
                && receipt.target_path() == source
                && receipt.target_identity().same_file(&lyric.identity)
        }) else {
            return Ok(false);
        };
        if !super::links::owns_alias(root, receipt)? || !super::links::owns_target(root, receipt)? {
            return Ok(false);
        }
        owned += 1;
    }
    Ok(owned == present.len()
        && stamp()? == before
        && same_source()?
        && reopen(root, from, &source_dir.ancestors)?.is_some()
        && reopen(root, to, &target.ancestors)?.is_some())
}

/// Intervening numbered names rejected by an actual collision plan. A name
/// occupied by a queued move can become available before we publish.
pub(crate) fn earlier_names<'a>(
    proposed: &'a str,
    chosen: &'a str,
) -> impl Iterator<Item = String> + 'a {
    let path = std::path::Path::new(chosen);
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let index = crate::domain::music_unit::stem(name)
        .rsplit_once(" (")
        .and_then(|(_, n)| n.strip_suffix(')'))
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_default();
    let base = proposed.rsplit('/').next().unwrap_or_default();
    (2..index).filter_map(move |i| {
        let candidate = numbered(base, i, name.len())?;
        Some(parent.join(candidate).to_str()?.to_owned())
    })
}
pub(super) use names::{component, normalized};
pub(super) use shared::ctime;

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
#[serde(try_from = "archive::Intent")]
pub(crate) struct Intent(pub(super) archive::Intent);

impl TryFrom<archive::Intent> for Intent {
    type Error = anyhow::Error;

    fn try_from(plan: archive::Intent) -> Result<Self> {
        let (parent, _) = split_path(plan.source_path()).context("invalid merge source")?;
        super::validate_move(&plan.movement, parent == plan.parent)?;
        Ok(Self(plan))
    }
}

impl Intent {
    pub(crate) fn require_source_stamp(&mut self, changed: (i64, i64)) {
        self.0.movement.merge.source_stamp = Some(changed);
    }

    pub(crate) fn source_path(&self) -> &str {
        self.0.source_path()
    }

    pub(crate) fn target_path(&self) -> String {
        self.0.target_path()
    }

    pub(crate) fn lyric_moves(&self) -> Vec<(String, String, FileIdentity)> {
        self.0.lyric_moves()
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
        if movement.lyrics.is_empty() {
            return primary;
        }
        let (parent, _) = split_path(self.source_path()).context("invalid merge source")?;
        let Some(source) = reopen(root, parent, &movement.ancestors)? else {
            return primary;
        };
        let target_path = self.target_path();
        let (target, audio) = open_parent(root, &target_path)?;
        if !self.output_identity().matches(&target, audio)? {
            return primary;
        }
        let mut paths = Vec::new();
        for lyric in &movement.lyrics {
            match lyric
                .observe(&source, parent, &target, &self.0.parent)?
                .position
            {
                Position::Ready => paths.push((
                    relative_path(parent, &lyric.source),
                    relative_path(&self.0.parent, &lyric.destination),
                )),
                Position::Moved => (),
                _ => return primary,
            }
        }
        if paths.is_empty() {
            return primary;
        }
        Ok((activity::WriteEvidence::track_move(root, paths)?, false))
    }

    /// A private lyric copy may already be durable while both names are
    /// unpublished. It still needs an edition check before the audio can move.
    pub(crate) fn unpublished(&self, root: &Path) -> Result<bool> {
        self.check_source(root, true)
    }

    /// Keep the checkpoint until the verified private copy is gone. A
    /// replacement at either public name must never be removed here.
    pub(crate) fn retire_stage(&self, root: &Path) -> Result<()> {
        if !self.settings().proof.is_empty() {
            ensure!(
                self.retire_unpublished(root)?,
                "Could not retire the shared lyric stage"
            );
        }
        Ok(())
    }

    pub(crate) fn retire_unpublished(&self, root: &Path) -> Result<bool> {
        if self.0.activity(root).is_ok_and(|(_, stale)| stale) {
            let mut current = self.clone();
            let audio = &mut current.0.movement.audio;
            let observed = super::identity(root, self.source_path())?;
            if !audio.identity.same_file(&observed) {
                return Ok(false);
            }
            audio.identity = observed;
            return current.retire_checked(root);
        }
        self.retire_checked(root)
    }

    fn retire_checked(&self, root: &Path) -> Result<bool> {
        if !self.settings().proof.is_empty() && self.unpublished(root)? {
            shared::discard(root, self)?;
        }
        self.still_at_source(root)
    }

    pub(crate) fn still_at_source(&self, root: &Path) -> Result<bool> {
        self.check_source(root, false)
    }

    fn check_source(&self, root: &Path, allow_stage: bool) -> Result<bool> {
        let settings = self.settings();
        if !settings.proof.is_empty() {
            let (parent, _) = split_path(self.source_path()).context("invalid merge source")?;
            super::validate_move(&self.0.movement, parent == self.0.parent)?;
            let Some(dir) = reopen(root, parent, &self.0.movement.ancestors)? else {
                return Ok(false);
            };
            for (shared, proof) in settings.shared.iter().zip(&settings.proof) {
                if stat(&dir, &shared.stage)?.is_some()
                    && (!allow_stage || !proof.matches(&dir, &shared.stage, false)?)
                {
                    return Ok(false);
                }
                let target = relative_path(&self.0.parent, &shared.destination);
                match open_parent(root, &target) {
                    Ok((dir, name))
                        if stat(&dir, name)?
                            .as_ref()
                            .and_then(FileIdentity::of)
                            .is_some_and(|entry| proof.identity.same_file(&entry)) =>
                    {
                        return Ok(false);
                    }
                    Ok(_) => (),
                    Err(err) if super::denied_path(&err) => (),
                    Err(err) => return Err(err),
                }
            }
        }
        self.0.still_at_source(root)
    }

    pub(crate) fn affected_paths(&self) -> Vec<String> {
        self.0.affected_paths()
    }

    pub(crate) fn recovery_stages(&self) -> impl Iterator<Item = String> + '_ {
        self.settings()
            .shared
            .iter()
            .filter(|entry| entry.valid_stage_name())
            .map(|entry| relative_path(&self.0.parent, &entry.stage))
    }

    pub(crate) fn renamed(&self) -> bool {
        self.settings().renamed
    }

    #[cfg(test)]
    pub(crate) fn lyric_target(&self) -> Option<String> {
        self.settings()
            .shared
            .first()
            .map(|shared| &shared.destination)
            .or_else(|| {
                self.0
                    .movement
                    .lyrics
                    .first()
                    .map(|lyric| &lyric.destination)
            })
            .map(|lyric| relative_path(&self.0.parent, lyric))
    }

    fn settings(&self) -> &Settings {
        &self.0.movement.merge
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
    shared: Vec<shared::SharedLyrics>,
    proof: Vec<shared::StageProof>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    aliases: Vec<super::lyrics::AliasProof>,
}

impl Settings {
    pub(super) fn new(
        anchor: &str,
        renamed: bool,
        originals: Vec<FileMove>,
        aliases: Vec<super::lyrics::AliasProof>,
    ) -> Self {
        Self {
            source_stamp: None,
            destination_anchor: anchor.to_owned(),
            renamed,
            shared: originals
                .into_iter()
                .map(shared::SharedLyrics::new)
                .collect(),
            proof: Vec::new(),
            aliases,
        }
    }

    pub(super) fn retained_alias_names<'a>(
        &'a self,
        plan: &'a super::Intent,
    ) -> impl Iterator<Item = &'a String> {
        self.aliases.iter().filter_map(|alias| {
            let selected = if self.has_shared_lyrics() {
                self.shared.iter().any(|shared| shared.name == alias.name)
            } else {
                plan.lyrics.iter().any(|lyric| lyric.source == alias.name)
            };
            (!selected).then_some(&alias.name)
        })
    }

    pub(super) fn verified_literal_alias(&self, audio: &str, lyric: &FileMove) -> bool {
        !self.has_shared_lyrics()
            && super::lyrics::literal_bare_lyric(audio, &lyric.source)
            && self
                .aliases
                .iter()
                .any(|alias| alias.name == lyric.source && alias.identity == lyric.identity)
    }

    pub(super) fn guard_aliases(
        &self,
        root: &Path,
        target_parent: &str,
        plan: &super::Intent,
        observations: &[Observation],
        complete: bool,
    ) -> Result<Vec<activity::FileGuard>> {
        let (source_parent, _) = split_path(&plan.path).context("invalid move source")?;
        let mut guards = Vec::new();
        for alias in &self.aliases {
            let moved = (!self.has_shared_lyrics())
                .then(|| {
                    plan.lyrics.iter().enumerate().find(|(index, lyric)| {
                        lyric.source == alias.name
                            && (complete || observations[*index].position == Position::Moved)
                    })
                })
                .flatten();
            let path = if let Some((_, lyric)) = moved {
                relative_path(target_parent, &lyric.destination)
            } else if complete {
                // Current source aliases are independent after publication.
                continue;
            } else {
                relative_path(source_parent, &alias.name)
            };
            guards.push(
                alias
                    .verify(root, &path, moved.is_some())
                    .with_context(|| format!("Verify archive lyric {path:?}"))?,
            );
        }
        Ok(guards)
    }

    pub(super) fn original(&self, index: usize) -> Option<&str> {
        self.shared.get(index).map(|shared| shared.name.as_str())
    }

    pub(super) fn shared_paths(&self) -> impl Iterator<Item = (&str, &str)> {
        self.shared
            .iter()
            .map(|shared| (shared.name.as_str(), shared.destination.as_str()))
    }

    pub(super) fn validate(&self, plan: &super::Intent) -> Result<()> {
        ensure!(
            self.proof.is_empty() || self.shared.len() == self.proof.len(),
            "incomplete lyric staging proof"
        );
        if self.has_shared_lyrics() {
            ensure!(
                self.proof.len() == plan.lyrics.len(),
                "missing shared lyric movement"
            );
        }
        let mut stages = std::collections::HashSet::new();
        let mut targets = std::collections::HashSet::new();
        for alias in &self.aliases {
            ensure!(
                super::valid_name(&alias.name)
                    && super::lyrics::matches(&plan.audio.source, &alias.name)
                    && !alias.identity.same_file(&plan.audio.identity),
                "invalid archive lyric alias"
            );
        }
        for (index, shared) in self.shared.iter().enumerate() {
            ensure!(
                shared.valid_stage_name()
                    && stages.insert(&shared.stage)
                    && targets.insert(normalized(&shared.destination))
                    && !shared.identity.same_file(&plan.audio.identity)
                    && shared.changed.is_some()
                    && super::valid_lyric_target(
                        &shared.name,
                        &plan.audio.source,
                        &plan.audio.destination,
                        &shared.destination
                    ),
                "invalid shared lyric plan"
            );
            if let Some(proof) = self.proof.get(index) {
                let entry = &plan.lyrics[index];
                ensure!(
                    entry.source == shared.stage
                        && entry.destination == shared.destination
                        && entry.identity == proof.identity,
                    "invalid shared lyric checkpoint"
                );
            }
        }
        Ok(())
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

    pub(super) fn has_shared_lyrics(&self) -> bool {
        !self.shared.is_empty()
    }

    pub(super) fn guard_shared(
        &self,
        root: &Path,
        source_parent: &str,
    ) -> Result<Result<Vec<activity::FileGuard>>> {
        let mut guards = Vec::with_capacity(self.shared.len());
        for shared in &self.shared {
            let path = relative_path(source_parent, &shared.name);
            match activity::try_guard(root, &path, Some(&shared.identity))? {
                activity::GuardResult::Ready(guard) if shared.unchanged(&guard)? => {
                    guards.push(guard)
                }
                activity::GuardResult::Busy => return Err(activity::MoveBusy::at(&path)),
                _ => {
                    return Ok(Err(anyhow!(
                        "Shared lyric {path:?} changed before publication"
                    )));
                }
            }
        }
        Ok(Ok(guards))
    }

    pub(super) fn verify_entries(
        &self,
        source: &PinnedDirectory,
        target: &PinnedDirectory,
        plan: &super::Intent,
        audio_moved: bool,
        lyrics: &[Observation],
    ) -> Result<Option<(&'static str, anyhow::Error)>> {
        if let Some(conflict) = self.verify_target(target, plan, audio_moved, Some(lyrics))? {
            return Ok(Some(conflict));
        }
        for ((shared, proof), entry) in self.shared.iter().zip(&self.proof).zip(lyrics) {
            if entry.position == Position::Ready && !proof.matches(source, &shared.stage, false)? {
                return Ok(Some((
                    "lyrics_conflict",
                    anyhow!(
                        "Staged lyric for {:?} no longer matches its checkpoint",
                        shared.destination
                    ),
                )));
            }
        }
        self.verify_source(source, plan, audio_moved, lyrics)
    }

    pub(super) fn verify_target(
        &self,
        target: &PinnedDirectory,
        plan: &super::Intent,
        audio_moved: bool,
        observations: Option<&[Observation]>,
    ) -> Result<Option<(&'static str, anyhow::Error)>> {
        let audio = &plan.audio;
        if self.has_shared_lyrics() && self.proof.is_empty() {
            return Ok(Some((
                "lyrics_conflict",
                anyhow!("Missing shared lyric checkpoint for {:?}", plan.path),
            )));
        }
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
        let mut expected = plan
            .lyrics
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                observations.is_none_or(|entries| entries[*index].position == Position::Moved)
            })
            .map(|(_, lyric)| &lyric.destination)
            .collect::<Vec<_>>();
        for (index, lyric) in plan.lyrics.iter().enumerate() {
            if target_names.shadows(&audio.destination, &lyric.destination) {
                return Ok(Some((
                    "destination_exists",
                    anyhow!(
                        "Lyric {:?} belongs to another audio entry",
                        lyric.destination
                    ),
                )));
            }
            if observations.is_none_or(|entries| entries[index].position == Position::Moved) {
                if let Some(proof) = self.proof.get(index)
                    && !proof.matches(target, &lyric.destination, true)?
                {
                    return Ok(Some((
                        "lyrics_conflict",
                        anyhow!(
                            "Shared lyric copy {:?} no longer matches its checkpoint",
                            lyric.destination
                        ),
                    )));
                }
            } else if target_names.normalized_entry_outside(&lyric.destination, &expected) {
                return Ok(Some((
                    "destination_exists",
                    anyhow!("Lyric destination {:?} is occupied", lyric.destination),
                )));
            }
        }
        expected.sort_unstable();
        if !target_lyrics.iter().eq(expected) {
            return Ok(Some((
                "destination_exists",
                anyhow!(
                    "Lyric entries {target_lyrics:?} conflict with {:?}",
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
        super::lyrics::select(
            root,
            &relative_path(parent, &plan.audio.destination),
            target,
            &|_| false,
        )?;
        if let Some((_, error)) = self.verify_target(target, plan, true, None)? {
            return Ok(Err(error));
        }
        self.guard_aliases(root, parent, plan, &[], true)?;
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
        lyrics: &[Observation],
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
        let mut expected = if self.has_shared_lyrics() {
            if audio_moved {
                return Ok(None);
            }
            self.shared
                .iter()
                .map(|shared| &shared.name)
                .collect::<Vec<_>>()
        } else {
            let remaining = plan
                .lyrics
                .iter()
                .zip(lyrics)
                .filter(|(_, entry)| entry.position == Position::Ready)
                .map(|(lyric, _)| &lyric.source)
                .collect::<Vec<_>>();
            if !remaining.is_empty() && super::lyrics::has_other_audio(source, &audio.source)? {
                return Ok(Some((
                    "lyrics_conflict",
                    anyhow!("Another audio entry now shares source lyrics {remaining:?}"),
                )));
            }
            remaining
        };
        expected.extend(self.retained_alias_names(plan));
        expected.sort_unstable();
        if !observed.iter().eq(expected) {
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
            false,
        )? {
            Decision::Move(intent) => Plan::Ready(Box::new(Intent(intent))),
            Decision::Done(item) => Plan::Done(item),
        },
    )
}

pub(crate) fn prepare_displacement(
    root: &Path,
    path: &str,
    media: &Media,
    expected: &FileIdentity,
) -> Result<Plan> {
    let (parent, _) = split_path(path).context("invalid archive loser path")?;
    Ok(
        match archive::prepare_merge(root, path, media, parent, path, expected, true)? {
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
    let intent = if intent.settings().has_shared_lyrics() && intent.settings().proof.is_empty() {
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
        Err(error) if error.is::<super::PublicationUnverified>() => return Err(error),
        Err(error) if intent.0.audio_published(root).unwrap_or(false) => {
            crate::application::queue::check_cancelled()?;
            return Err(incomplete_error(intent, FileErrorStage::Move, &error));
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
        if !error.is::<super::UnpublishedMove>()
            && !error.is::<super::PublicationUnverified>()
            && intent.0.audio_published(root).unwrap_or(false)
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
    let mut item = item(
        intent.source_path(),
        &intent.target_path(),
        ItemStatus::Failed,
        Some("archive_incomplete"),
        &intent.0.movement.media,
    )
    .with_file_error(stage, error_message(error));
    if let Some(conflict) = error.downcast_ref::<super::lyrics::Conflict>() {
        item.details
            .as_mut()
            .expect("file error details")
            .archive_conflicting_paths
            .clone_from(&conflict.paths);
    }
    Incomplete { item }.into()
}

fn completed_or_pending(item: JobItem) -> Result<JobItem> {
    if item.reason.as_deref() == Some("archive_incomplete") {
        return Err(Incomplete { item }.into());
    }
    Ok(item)
}

fn render_lyric_targets(source: &str, target: &str, entries: &mut [FileMove]) -> Option<()> {
    use crate::domain::music_unit::{lyric_suffix, stem};
    use std::collections::HashSet;

    let mut normalized_names = HashSet::new();
    let mut used = HashSet::new();
    for entry in entries {
        let standard = super::lyrics::for_target(&entry.source, source, target)?;
        let name = if normalized_names.insert(normalized(&standard)) {
            standard
        } else {
            // A verified repeat keeps its original spelling where it still
            // belongs to the new stem. Renaming the stem can consume those
            // spellings, so try the original extension and then case variants.
            let suffix = lyric_suffix(source, &entry.source)?;
            let available = |name: &str| {
                !used.contains(name)
                    && super::valid_lyric_variant(&entry.source, source, target, name)
            };
            let with_suffix = format!("{}{suffix}", stem(target));
            [entry.source.clone(), with_suffix]
                .into_iter()
                .chain((1..=used.len()).map_while(|index| ascii_case_variant(&standard, index)))
                .find(|name| available(name))?
        };
        used.insert(name.clone());
        entry.destination = name;
    }
    Some(())
}

fn ascii_case_variant(name: &str, mut bits: usize) -> Option<String> {
    let mut spelling = name.as_bytes().to_vec();
    for byte in spelling
        .iter_mut()
        .filter(|byte| byte.is_ascii_alphabetic())
    {
        if bits & 1 != 0 {
            *byte ^= 0x20;
        }
        bits >>= 1;
        if bits == 0 {
            return String::from_utf8(spelling).ok();
        }
    }
    None
}

pub(super) fn plan_move(
    (root, path): (&Path, &str),
    media: &Media,
    source: &PinnedDirectory,
    target: Option<&PinnedDirectory>,
    mut audio: FileMove,
    max_name: usize,
    (destination_anchor, displace): (&str, bool),
) -> Result<Decision<super::Intent>> {
    let done = |status, reason, error: Option<anyhow::Error>| {
        let mut row = item(path, path, status, reason, media);
        if let Some(error) = error {
            row = row.with_file_error(FileErrorStage::Plan, error_message(&error));
        }
        Ok(Decision::Done(row))
    };
    let same_directory = target.is_some_and(|target| source.id() == target.id());
    let source_names = Names::read(source)?;
    let names = source_names.lyrics(&audio.source);
    let (selected, aliases) = super::lyrics::select(root, path, source, &|_| false)?;
    ensure!(
        Names::read(source)?.lyrics(&audio.source) == names,
        crate::infrastructure::discovery::ReadChanged
    );
    let shared = !names.is_empty() && super::lyrics::has_other_audio(source, &audio.source)?;
    let mut lyrics =
        match super::capture_lyrics(path, source, &audio, &names, (&selected, !shared))? {
            Ok(entries) => entries,
            Err(error) => return done(ItemStatus::Skipped, Some("lyrics_conflict"), Some(error)),
        };
    if render_lyric_targets(&audio.source, &audio.destination, &mut lyrics).is_none() {
        return done(
            ItemStatus::Skipped,
            Some("invalid_filename"),
            Some(anyhow!(
                "No distinct lyric spellings for {:?}",
                audio.destination
            )),
        );
    }
    let extra = lyrics
        .iter()
        .map(|entry| {
            entry
                .destination
                .len()
                .saturating_sub(audio.destination.len())
        })
        .max()
        .unwrap_or_default();
    let max_name = max_name.min(MAX_COMPONENT_BYTES).saturating_sub(extra);
    if !displace
        && same_directory
        && names::is_candidate(&audio.source, &audio.destination, max_name)
    {
        return done(ItemStatus::Unchanged, None, None);
    }

    let target_names = target.map(Names::read).transpose()?;
    let proposed = &audio.destination;
    let mut renamed = false;
    if let Some((target, names)) = target.zip(target_names.as_ref()) {
        let first = if displace { 2 } else { 1 };
        let mut index = first;
        loop {
            let Some(candidate) = numbered(proposed, index, max_name) else {
                return done(ItemStatus::Skipped, Some("invalid_filename"), None);
            };
            if render_lyric_targets(&audio.source, &candidate, &mut lyrics).is_none() {
                return done(
                    ItemStatus::Skipped,
                    Some("invalid_filename"),
                    Some(anyhow!("No distinct lyric spellings for {candidate:?}")),
                );
            }
            let mut available = true;
            for lyric in &lyrics {
                if same_directory && super::lyrics::matches(&candidate, &lyric.source)
                    || names.shadows(&candidate, &lyric.destination)
                    || names.normalized_entry(&lyric.destination)
                    || stat(target, &lyric.destination)?.is_some()
                {
                    available = false;
                    break;
                }
            }
            if names
                .other_audio(&candidate, if same_directory { &audio.source } else { "" })
                .is_none()
                && names.lyrics(&candidate).is_empty()
                && !names.normalized_entry(&candidate)
                && stat(target, &candidate)?.is_none()
                && available
            {
                renamed = index > 1;
                audio.destination = candidate;
                break;
            }
            // Each rejected normalized stem must be held by an entry. Native
            // equivalences can be broader, so retain a bounded search.
            if index > names.len().max(first) {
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

    let originals = if shared {
        std::mem::take(&mut lyrics)
    } else {
        Vec::new()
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
        merge: Settings::new(destination_anchor, renamed, originals, aliases),
        media: media.clone(),
    }))
}

#[cfg(test)]
mod tests;
