use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{self, AtFlags, RenameFlags},
    io::Errno,
};
use serde::{Deserialize, Serialize};

use crate::infrastructure::discovery::ReadChanged;

use super::super::{
    FileIdentity, PinnedDirectory,
    activity::{EntryStamp, entry_stamp, lock_move_directory},
    publication::{
        FileProof, MAX_BYTES, Outcome, Placement, Target, open_exact, read_text, write_stage,
    },
    reopen_observed, split_path, stat, sync_move_directory,
};
use super::{
    Intent, Phase, Selection, Step,
    files::{ORIGINAL, OUTPUT, StageProof, free_target, occupied, valid_cue_path},
    retained, select_output,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Prepared {
    stage: StageProof,
    output: FileProof,
    displaced: Option<FileProof>,
}

struct Parents<'a> {
    root: &'a Path,
    from: PinnedDirectory,
    to: PinnedDirectory,
    from_path: &'a str,
    to_path: &'a str,
    source: &'a str,
    target: &'a str,
}

impl<'a> Parents<'a> {
    fn open(root: &'a Path, intent: &'a Intent) -> Result<Result<Self>> {
        let (from_path, source) = split_path(intent.source_path()).context("Invalid CUE source")?;
        let (to_path, target) =
            split_path(intent.target_path()).context("Invalid CUE destination")?;
        let from = reopen_observed(root, from_path, &intent.source.ancestors)?;
        let to = reopen_observed(root, to_path, &intent.target_ancestors)?;
        Ok(from.and_then(|from| {
            Ok(Self {
                root,
                from,
                to: to?,
                from_path,
                to_path,
                source,
                target,
            })
        }))
    }

    fn lock(&self) -> Result<()> {
        lock_move_directory(&self.from)?;
        if self.to.id() != self.from.id() {
            lock_move_directory(&self.to)?;
        }
        Ok(())
    }

    fn attached(&self) -> Result<bool> {
        Ok(
            reopen_observed(self.root, self.from_path, &self.from.ancestors)?.is_ok()
                && reopen_observed(self.root, self.to_path, &self.to.ancestors)?.is_ok(),
        )
    }

    fn sync_source(&self) -> Result<()> {
        sync_move_directory(&self.from, self.from_path)
    }
}

/// Re-evaluate an unpublished CUE with the current job's setting. Persist a
/// returned intent before calling advance. This step never modifies the disk.
pub(crate) fn reconsider(
    root: &Path,
    intent: &Intent,
    paths: &BTreeMap<String, String>,
    update: bool,
) -> Result<Option<Box<Intent>>> {
    if intent.update == update || matches!(intent.phase, Phase::Published(_) | Phase::Retired(_)) {
        return Ok(None);
    }
    validate_paths(root, intent)?;
    let dirs = Parents::open(root, intent)??;
    dirs.lock()?;
    let previous = match &intent.phase {
        Phase::Ready(proof) => {
            if open_exact(&dirs.to, dirs.target, &proof.output, true)?.is_some() {
                return Ok(None);
            }
            let stage = proof
                .stage
                .open(&dirs.from)?
                .context("Missing CUE stage while changing the update setting")?;
            let output = open_exact(&stage, OUTPUT, &proof.output, false)?;
            ensure!(
                output.is_some()
                    && stat(&stage, ORIGINAL)?.is_none()
                    && !previous_at_target(&dirs, proof)?
                    && proof.stage.still_attached(&dirs.from)?,
                "Cannot prove staged CUE {:?} is unpublished",
                proof.stage.name
            );
            Some(proof)
        }
        Phase::Discarding { previous, .. } => Some(previous),
        _ => None,
    };
    let (source, bytes) = read_text(&dirs.from, dirs.source)?;
    ensure!(
        source.proof == intent.source.proof,
        "Original CUE changed before applying the new update setting"
    );
    let selection = select_output(&bytes, dirs.from_path, dirs.to_path, paths, update)?;
    ensure!(
        dirs.attached()? && source.still_named(&dirs.from, dirs.source)?,
        "Original CUE or its directories changed while applying the new update setting"
    );

    let phase = match (&intent.phase, selection, previous) {
        (Phase::Ready(proof), Selection::Output(bytes), _)
            if proof.output.matches_content(&bytes) =>
        {
            Phase::Ready(proof.clone())
        }
        (_, next, Some(previous)) => Phase::Discarding {
            previous: previous.clone(),
            next,
        },
        (_, next, None) => next.into_phase(),
    };
    let mut replacement = intent.with_phase(phase);
    replacement.update = update;
    Ok(Some(Box::new(replacement)))
}

fn previous_at_target(dirs: &Parents<'_>, proof: &Prepared) -> Result<bool> {
    Ok(stat(&dirs.to, dirs.target)?
        .as_ref()
        .and_then(FileIdentity::of)
        .is_some_and(|target| target.inode_key() == proof.output.identity().inode_key()))
}

fn validate_paths(root: &Path, intent: &Intent) -> Result<()> {
    ensure!(
        valid_cue_path(root, intent.source_path()) && valid_cue_path(root, intent.target_path()),
        "Invalid paths in CUE intent"
    );
    Ok(())
}

/// Perform one durable phase. A published-only replay may finish cleanup of a
/// previously verified publication, but never creates or replaces a public CUE.
pub(crate) fn advance(root: &Path, intent: &Intent, published_only: bool) -> Result<Step> {
    validate_paths(root, intent)?;
    if matches!(
        intent.phase,
        Phase::Planned(_) | Phase::Discarding { .. } | Phase::Retain(_)
    ) && published_only
    {
        return Ok(intent.pending("CUE output was not staged or published"));
    }
    let dirs = match Parents::open(root, intent)? {
        Ok(dirs) => dirs,
        Err(error) if matches!(intent.phase, Phase::Planned(_)) => {
            return Ok(intent.retain(&format!("{error:#}")));
        }
        Err(error) => return Ok(intent.pending(format!("{error:#}"))),
    };
    dirs.lock()?;
    if !dirs.attached()? {
        return Ok(intent.pending("A CUE directory changed before locking"));
    }
    match &intent.phase {
        Phase::Planned(bytes) => stage_output(intent, &dirs, bytes),
        Phase::Ready(proof) => publish(intent, &dirs, proof, published_only),
        Phase::Published(proof) => retire_original(intent, &dirs, proof),
        Phase::Retired(proof) => cleanup(intent, &dirs, proof),
        Phase::Discarding { previous, next } => discard_previous(intent, &dirs, previous, next),
        Phase::Retain(message) => Ok(Step::Done(retained(intent.source_path(), message.clone()))),
    }
}

fn discard_previous(
    intent: &Intent,
    dirs: &Parents<'_>,
    proof: &Prepared,
    next: &Selection,
) -> Result<Step> {
    let Some(original) = open_exact(&dirs.from, dirs.source, &intent.source.proof, false)? else {
        return Ok(intent.pending("Original CUE changed before discarding prior staged output"));
    };
    if previous_at_target(dirs, proof)? {
        return Ok(intent.pending("Prior CUE output appeared at the saved destination"));
    }
    if let Some(stage) = proof.stage.open(&dirs.from)? {
        if stat(&stage, ORIGINAL)?.is_some() {
            return Ok(intent.pending(format!(
                "Prior CUE stage {:?} contains a possible original",
                proof.stage.name
            )));
        }
        if let Some(output) = open_exact(&stage, OUTPUT, &proof.output, false)? {
            ensure!(
                dirs.attached()?
                    && proof.stage.still_attached(&dirs.from)?
                    && original.still_named(&dirs.from, dirs.source)?
                    && output.still_named(&stage, OUTPUT)?,
                "Prior CUE stage or original changed before cleanup"
            );
            fs::unlinkat(&stage, OUTPUT, AtFlags::empty()).context("Remove prior staged CUE")?;
        } else if stat(&stage, OUTPUT)?.is_some() {
            return Ok(intent.pending(format!(
                "Prior CUE output in stage {:?} changed",
                proof.stage.name
            )));
        }
        fs::fsync(&stage).context("Sync discarded CUE stage")?;
        ensure!(
            dirs.attached()? && proof.stage.still_attached(&dirs.from)?,
            "Prior CUE stage moved during cleanup"
        );
        match fs::unlinkat(&dirs.from, proof.stage.name.as_str(), AtFlags::REMOVEDIR) {
            Ok(()) => {}
            Err(Errno::NOTEMPTY | Errno::EXIST) => {
                return Ok(intent.pending(format!(
                    "Prior CUE stage {:?} contains additional entries; retained",
                    proof.stage.name
                )));
            }
            Err(error) => return Err(error).context("Remove empty prior CUE stage"),
        }
    }
    dirs.sync_source()?;
    ensure!(
        dirs.attached()?
            && original.still_named(&dirs.from, dirs.source)?
            && !previous_at_target(dirs, proof)?,
        "Original CUE or destination changed during prior stage cleanup"
    );
    Ok(intent.checkpoint(next.clone().into_phase()))
}

fn stage_output(intent: &Intent, dirs: &Parents<'_>, bytes: &[u8]) -> Result<Step> {
    ensure!(bytes.len() <= MAX_BYTES, "CUE output exceeds size limit");
    let Some(source) = open_exact(&dirs.from, dirs.source, &intent.source.proof, false)? else {
        return Ok(intent.retain("Original CUE changed after capture"));
    };
    let (stage, directory) = StageProof::create(&dirs.from)?;
    let output = match write_stage(&directory, OUTPUT, bytes, Some(&intent.source.proof)) {
        Ok(output) => output,
        Err(error) => {
            let _ = stage.discard_unpublished(&dirs.from, None);
            return Err(error).context("Write staged CUE");
        }
    };
    let durable = || -> Result<()> {
        dirs.sync_source()?;
        ensure!(
            stage.still_attached(&dirs.from)?
                && source.still_named(&dirs.from, dirs.source)?
                && dirs.attached()?,
            "Original CUE or staging directory changed before checkpoint"
        );
        Ok(())
    };
    if let Err(error) = durable() {
        let _ = stage.discard_unpublished(&dirs.from, Some(&output));
        return Err(error);
    }
    Ok(intent.checkpoint(Phase::Ready(Prepared {
        stage,
        output,
        displaced: None,
    })))
}

fn publish(
    intent: &Intent,
    dirs: &Parents<'_>,
    proof: &Prepared,
    published_only: bool,
) -> Result<Step> {
    let Some(stage) = proof.stage.open(&dirs.from)? else {
        return Ok(intent.pending(format!("Saved CUE stage {:?} is missing", proof.stage.name)));
    };
    let placement = Placement {
        directory: &dirs.to,
        target: dirs.target,
        stage: &stage,
        slot: OUTPUT,
    };
    let target = if intent.in_place() {
        Target::Replace(&intent.source.proof)
    } else {
        Target::Vacant
    };
    let mut source = None;
    let authorize = || {
        if !intent.in_place() {
            source = open_exact(&dirs.from, dirs.source, &intent.source.proof, false)?;
            let original = source.as_ref().ok_or(ReadChanged)?;
            if occupied(&dirs.to, dirs.target)? {
                return Err(Errno::EXIST.into());
            }
            ensure!(original.still_named(&dirs.from, dirs.source)?, ReadChanged);
        }
        Ok(())
    };
    let result = placement.publish(
        &proof.output,
        target,
        published_only,
        authorize,
        || proof.validate_stage(dirs),
        None,
    );
    let outcome = match result {
        Err(error)
            if !intent.in_place()
                && matches!(
                    error.downcast_ref::<Errno>(),
                    Some(&Errno::EXIST | &Errno::NOTEMPTY)
                ) =>
        {
            return choose_suffix(intent, dirs);
        }
        Err(error) if error.is::<ReadChanged>() => {
            return Ok(intent.pending("CUE input or output changed during publication"));
        }
        other => other.with_context(|| format!("Publish CUE {:?}", intent.target_path()))?,
    };
    Ok(match outcome {
        Outcome::Published { output, displaced } => {
            if !intent.in_place() {
                if stat(&stage, ORIGINAL)?.is_some() {
                    return Ok(intent.pending("Cannot verify the published CUE stage"));
                }
                dirs.sync_source()?;
            }
            intent.checkpoint(Phase::Published(Prepared {
                stage: proof.stage.clone(),
                output: output.proof,
                displaced: displaced.map(|file| file.proof),
            }))
        }
        Outcome::Unpublished => intent.pending("No verified CUE output was published"),
        Outcome::SourceChanged => intent.pending("Original CUE changed before publication"),
        Outcome::StageChanged => intent.pending("Cannot verify staged CUE output"),
        Outcome::Restored(_) => {
            intent.pending("Original CUE changed during exchange and was restored")
        }
        Outcome::Pending(reason) | Outcome::Unverified(reason) => intent.pending(format!(
            "{reason}; retained CUE stage {:?}",
            proof.stage.name
        )),
    })
}

impl Prepared {
    fn validate_stage(&self, dirs: &Parents<'_>) -> Result<()> {
        ensure!(
            dirs.attached()? && self.stage.still_attached(&dirs.from)?,
            "CUE directory or stage changed"
        );
        Ok(())
    }
}

fn choose_suffix(intent: &Intent, dirs: &Parents<'_>) -> Result<Step> {
    let target = free_target(dirs.root, &dirs.to, dirs.to_path, dirs.source)?;
    if target == intent.target {
        // A racing occupant disappeared. Retrying the same step is safe.
        return Ok(intent.pending("CUE destination changed during publication"));
    }
    Ok(Step::Checkpoint(Box::new(Intent {
        target,
        ..intent.clone()
    })))
}

fn retire_original(intent: &Intent, dirs: &Parents<'_>, proof: &Prepared) -> Result<Step> {
    let Some(output) = open_exact(&dirs.to, dirs.target, &proof.output, false)? else {
        return Ok(intent.pending("Published CUE changed; original CUE retained"));
    };
    let Some(stage) = proof.stage.open(&dirs.from)? else {
        return Ok(intent.pending(format!("Saved CUE stage {:?} is missing", proof.stage.name)));
    };
    let slot = if intent.in_place() { OUTPUT } else { ORIGINAL };
    let original = if intent.in_place() {
        let expected = proof
            .displaced
            .as_ref()
            .context("Missing displaced CUE proof")?;
        let Some(original) = open_exact(&stage, slot, expected, false)? else {
            return Ok(intent.pending(format!(
                "Original CUE in stage {:?} changed",
                proof.stage.name
            )));
        };
        original
    } else if stat(&stage, slot)?.is_some() {
        if !intent.source.proof.has_birth_time() {
            return Ok(intent.pending(
                "Cannot prove an unacknowledged CUE retirement without a file birth time",
            ));
        }
        let Some(original) = open_exact(&stage, slot, &intent.source.proof, true)? else {
            return Ok(intent.pending(format!(
                "Original CUE in stage {:?} cannot be verified",
                proof.stage.name
            )));
        };
        original
    } else {
        let Some(original) = open_exact(&dirs.from, dirs.source, &intent.source.proof, false)?
        else {
            return Ok(
                intent.pending("Original CUE changed before removal; published CUE retained")
            );
        };
        if !dirs.attached()?
            || !proof.stage.still_attached(&dirs.from)?
            || !output.still_named(&dirs.to, dirs.target)?
            || !original.still_named(&dirs.from, dirs.source)?
        {
            return Ok(intent.pending("CUE placement or identity changed before removal"));
        }
        fs::renameat_with(
            &dirs.from,
            dirs.source,
            &stage,
            slot,
            RenameFlags::NOREPLACE,
        )
        .context("Quarantine original CUE after verified publication")?;
        let Some(original) = open_exact(&stage, slot, &intent.source.proof, true)? else {
            if dirs.attached()? && proof.stage.still_attached(&dirs.from)? {
                match fs::renameat_with(
                    &stage,
                    slot,
                    &dirs.from,
                    dirs.source,
                    RenameFlags::NOREPLACE,
                ) {
                    Ok(()) => {
                        fs::fsync(&stage)?;
                        dirs.sync_source()?;
                    }
                    Err(Errno::EXIST | Errno::NOTEMPTY) => {}
                    Err(error) => {
                        return Err(error).context("Restore CUE entry after racing replacement");
                    }
                }
            }
            return Ok(intent.pending(format!(
                "Original CUE changed during removal; check stage {:?}",
                proof.stage.name
            )));
        };
        original
    };
    if !dirs.attached()?
        || !proof.stage.still_attached(&dirs.from)?
        || !output.still_named(&dirs.to, dirs.target)?
        || !original.still_named(&stage, slot)?
    {
        return Ok(intent.pending(format!(
            "Published CUE changed; original CUE retained in stage {:?}",
            proof.stage.name
        )));
    }
    fs::fsync(&stage).context("Sync retired original CUE")?;
    dirs.sync_source()?;
    Ok(intent.checkpoint(Phase::Retired(Prepared {
        displaced: Some(original.proof),
        ..proof.clone()
    })))
}

fn cleanup(intent: &Intent, dirs: &Parents<'_>, proof: &Prepared) -> Result<Step> {
    let Some(output) = open_exact(&dirs.to, dirs.target, &proof.output, false)? else {
        return Ok(intent.pending(format!(
            "Published CUE changed; any remaining original retained in stage {:?}",
            proof.stage.name
        )));
    };
    if let Some(stage) = proof.stage.open(&dirs.from)? {
        let slot = if intent.in_place() { OUTPUT } else { ORIGINAL };
        let expected = proof
            .displaced
            .as_ref()
            .context("Missing retired CUE proof")?;
        let placement = Placement {
            directory: &dirs.to,
            target: dirs.target,
            stage: &stage,
            slot,
        };
        if !placement.cleanup(&output, expected, || proof.validate_stage(dirs))? {
            return Ok(intent.pending(format!(
                "CUE output or retired original changed in stage {:?}",
                proof.stage.name
            )));
        }
        match fs::unlinkat(&dirs.from, proof.stage.name.as_str(), AtFlags::REMOVEDIR) {
            Ok(()) => {}
            Err(Errno::NOTEMPTY | Errno::EXIST) => {
                return Ok(intent.pending(format!(
                    "CUE stage {:?} contains additional entries; retained",
                    proof.stage.name
                )));
            }
            Err(error) => return Err(error).context("Remove empty CUE stage"),
        }
        dirs.sync_source()?;
    }
    ensure!(
        dirs.attached()? && output.still_named(&dirs.to, dirs.target)?,
        "CUE output changed during cleanup"
    );
    Ok(Step::Done(intent.result()))
}

pub(crate) struct ActivityChange {
    pub(crate) path: String,
    pub(crate) before: Option<EntryStamp>,
    pub(crate) after: Option<EntryStamp>,
}

/// Capture around each advance, so the target publication and source retirement
/// can be attributed independently, including after an interrupted operation.
pub(crate) struct ActivityEvidence {
    source: Option<EntryStamp>,
    target: Option<EntryStamp>,
    source_parent: Option<EntryStamp>,
    target_parent: Option<EntryStamp>,
    had_stage: bool,
}

impl Intent {
    pub(crate) fn published_identity(&self) -> Option<&FileIdentity> {
        match &self.phase {
            Phase::Retired(proof) => Some(proof.output.identity()),
            _ => None,
        }
    }

    pub(crate) fn activity(&self, root: &Path) -> Result<ActivityEvidence> {
        let dirs = Parents::open(root, self)??;
        let source = entry_stamp(root, self.source_path())?;
        let verified_source = stat(&dirs.from, dirs.source)?
            .is_some_and(|stat| self.source.proof.matches_stat(&stat, false));
        let had_stage = match &self.phase {
            Phase::Retired(proof)
            | Phase::Discarding {
                previous: proof, ..
            } => proof.stage.still_attached(&dirs.from)?,
            _ => false,
        };
        ensure!(
            dirs.attached()?,
            "CUE directory changed during activity capture"
        );
        Ok(ActivityEvidence {
            source: if verified_source { source } else { None },
            target: entry_stamp(root, self.target_path())?,
            source_parent: entry_stamp(root, dirs.from_path)?,
            target_parent: entry_stamp(root, dirs.to_path)?,
            had_stage,
        })
    }
}

impl ActivityEvidence {
    pub(crate) fn confirmed(self, root: &Path, intent: &Intent) -> Result<Vec<ActivityChange>> {
        if let Phase::Discarding { previous, .. } = &intent.phase {
            let mut changes = Vec::new();
            let dirs = Parents::open(root, intent)??;
            if self.had_stage
                && !previous.stage.still_attached(&dirs.from)?
                && let Some(source) =
                    open_exact(&dirs.from, dirs.source, &intent.source.proof, false)?
            {
                record(root, &mut changes, dirs.from_path, self.source_parent)?;
                if !dirs.attached()? || !source.still_named(&dirs.from, dirs.source)? {
                    changes.clear();
                }
            }
            return Ok(changes);
        }
        let (Phase::Ready(proof) | Phase::Published(proof) | Phase::Retired(proof)) = &intent.phase
        else {
            return Ok(Vec::new());
        };
        let dirs = Parents::open(root, intent)??;
        let renamed = matches!(intent.phase, Phase::Ready(_));
        let Some(output) = open_exact(&dirs.to, dirs.target, &proof.output, renamed)? else {
            return Ok(Vec::new());
        };
        let mut changes = Vec::new();
        if matches!(intent.phase, Phase::Ready(_))
            && ((!intent.in_place() && self.target.is_none())
                || (intent.in_place() && self.source.is_some()))
        {
            record(root, &mut changes, intent.target_path(), self.target)?;
            record(root, &mut changes, dirs.to_path, self.target_parent)?;
        }
        if matches!(intent.phase, Phase::Published(_))
            && !intent.in_place()
            && self.source.is_some()
            && stat(&dirs.from, dirs.source)?.is_none()
            && let Some(stage) = proof.stage.open(&dirs.from)?
            && open_exact(&stage, ORIGINAL, &intent.source.proof, true)?.is_some()
        {
            record(root, &mut changes, intent.source_path(), self.source)?;
            record(root, &mut changes, dirs.from_path, self.source_parent)?;
        } else if matches!(intent.phase, Phase::Retired(_))
            && self.had_stage
            && !proof.stage.still_attached(&dirs.from)?
        {
            record(root, &mut changes, dirs.from_path, self.source_parent)?;
        }
        if !dirs.attached()? || !output.still_named(&dirs.to, dirs.target)? {
            changes.clear();
        }
        Ok(changes)
    }
}

fn record(
    root: &Path,
    changes: &mut Vec<ActivityChange>,
    path: &str,
    before: Option<EntryStamp>,
) -> Result<()> {
    let after = entry_stamp(root, path)?;
    if before != after {
        changes.push(ActivityChange {
            path: path.into(),
            before,
            after,
        });
    }
    Ok(())
}
