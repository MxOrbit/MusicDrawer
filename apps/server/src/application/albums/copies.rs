use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    AlbumDestination, Application, Deferred, FileIdentity, FolderPlan, GroupSource,
    PublishedPrimary, error_message, mapping_error, move_busy, music::content,
    planning::annotate_secondary,
};
use crate::{
    application::queue::{check_cancelled, spawn_publication},
    domain::{
        diagnostics::{FileError, FileErrorStage},
        inventory::{InventoryObservation, ObservationChange},
        jobs::{ItemStatus, Job, JobItem},
    },
    infrastructure::{
        discovery,
        filesystem::{
            activity::{MoveBusy, WriteEvidence, entry_stamp},
            album_copy::{self, CopyProof, Outcome, ProofContext},
        },
    },
};

#[derive(Serialize, Deserialize)]
struct SavedCopy {
    #[serde(flatten)]
    copy: CopyProof,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication: Option<PublishedPrimary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assembly: Option<content::Work>,
}

pub(super) enum CopyProgress {
    Finished,
    AwaitingResume,
}

impl Application {
    /// A plan names possible destinations. Only a durable staging proof
    /// establishes that this input actually started publishing a copy.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn copy_releases(
        &self,
        job: &Job,
        item: &mut JobItem,
        identity: &FileIdentity,
        original_source: &str,
        scope_source: Option<&GroupSource>,
        destinations: Vec<AlbumDestination>,
        folders: &[FolderPlan],
        content_plan: Option<&content::Plan>,
    ) -> Result<CopyProgress> {
        let mut progress = CopyProgress::Finished;
        let key = self.inventory_root_key()?;
        let published_only = job.status.is_terminal();
        let mut failure = None;
        for (index, destination) in destinations.into_iter().enumerate() {
            if !published_only {
                check_cancelled()?;
            }
            let path = destination.path.clone();
            let anchor = destination.anchor.clone();
            let source = item.actual_path.clone();
            let root = self.root.clone();
            let activity = self.activity.clone();
            let input = identity.clone();
            let target = path.clone();
            let checkpoint = self
                .store
                .copy_proof(&job.id, &item.path, &target)
                .await?
                .as_deref()
                .map(serde_json::from_str::<SavedCopy>)
                .transpose()?;
            let (mut proof, publication, mut assembly) = checkpoint
                .map(|checkpoint| {
                    (
                        Some(checkpoint.copy),
                        checkpoint.publication,
                        checkpoint.assembly,
                    )
                })
                .unwrap_or_default();
            if published_only && proof.is_none() {
                if job.kind == crate::domain::jobs::JobKind::ArchiveMusic {
                    // Keep the remaining release slots available to an explicit
                    // resume, even if another slot was already acknowledged.
                    progress = CopyProgress::AwaitingResume;
                }
                continue;
            }
            if proof.is_none() && self.store.inventory_path_pending(key, &path).await? {
                return Err(Deferred::new("waiting_for_task", Duration::from_secs(1)).into());
            }
            let independent = destination.proposed_output.is_some();
            let capture_mapping =
                job.archive_music.is_some() && job.selection.is_none() && scope_source.is_some();
            let mut existing_assembly = None;
            if proof.is_none()
                && let Some(proposed) = &destination.proposed_output
                && let Some(record) = self.store.archive_output(key, &path).await?
                && record.source == source
                && record.proposed == *proposed
            {
                let receipt: super::outputs::CopyReceipt = serde_json::from_str(&record.proof)?;
                proof = Some(receipt.copy);
                existing_assembly = receipt.assembly;
            }
            let known_copy = proof.clone();
            let planned = async {
                if !published_only && destination.folder_plan().is_some() {
                    let root = root.clone();
                    let path = path.clone();
                    let exists = spawn_blocking(move || entry_stamp(&root, &path)).await??;
                    if exists.is_none() {
                        destination.check_unstarted(self, folders).await?;
                    }
                }
                anyhow::Ok(())
            }
            .await;
            let (expected, cache) = self.store.inventory_read(key, &path).await?;
            let preexisting = if !independent
                && proof.is_none()
                && let Some(file) = &expected
                && self
                    .registered_group_album(key, &path)
                    .await?
                    .is_some_and(|row| destination.matches_registration(&row))
            {
                Some(file.identity.clone())
            } else {
                None
            };
            if !published_only {
                check_cancelled()?;
            }
            let previous = known_copy.clone();
            let store = self.store.clone();
            let job_id = job.id.clone();
            let input_path = item.path.clone();
            let content_plan = content_plan.cloned();
            let filter = job.output_ignore();
            let automated = job.origin.is_some();
            let outcome = match planned {
                Err(error) if error.is::<Deferred>() => return Err(error),
                Err(error) => Ok(Err(error)),
                Ok(()) => {
                    spawn_publication(self.activity.recording(move || {
                        let mut evidence = if published_only {
                            None
                        } else {
                            WriteEvidence::copy(&root, &target).ok()
                        };
                        let mut saved = None;
                        let recover = |proof: &CopyProof| {
                            album_copy::reconcile(&root, &source, &input, &anchor, &target, proof)
                        };
                        let outcome = if assembly.is_some() || existing_assembly.is_some() {
                            Ok(Outcome::Verified {
                                identity: proof
                                    .as_ref()
                                    .expect("assembly has a copy proof")
                                    .audio
                                    .identity
                                    .clone(),
                                changed: false,
                            })
                        } else if published_only {
                            recover(proof.as_ref().expect("terminal copy has staging evidence"))
                        } else {
                            if automated {
                                let (directory, audio) =
                                    crate::infrastructure::filesystem::open_parent(&root, &source)?;
                                let source_parent = Path::new(&source)
                                    .parent()
                                    .context("Missing copy source folder")?;
                                let (target_parent, filename) =
                                    target.rsplit_once('/').unwrap_or(("", &target));
                                if let Some(path) =
                                    [&source, &target].into_iter().find(|path| filter(path))
                                {
                                    return Ok(
                                        Err(super::ExcludedArchivePath(path.clone()).into()),
                                    );
                                }
                                for lyric in crate::infrastructure::filesystem::lyrics::lyric_names(
                                    &directory, audio,
                                )? {
                                    let input = source_parent.join(&lyric);
                                    if filter(&input.to_string_lossy()) {
                                        return Ok(Err(super::ExcludedArchivePath(
                                            input.to_string_lossy().into_owned(),
                                        )
                                        .into()));
                                    }
                                    if let Some(name) =
                                        crate::infrastructure::filesystem::links::lyric_target(
                                            &lyric, audio, filename,
                                        )
                                    {
                                        let output = Path::new(target_parent).join(name);
                                        if filter(&output.to_string_lossy()) {
                                            return Ok(Err(super::ExcludedArchivePath(
                                                output.to_string_lossy().into_owned(),
                                            )
                                            .into()));
                                        }
                                    }
                                }
                            }
                            let mut persist = |proof: &CopyProof| {
                                if let Some(path) = proof
                                    .recovery_lyrics(&target)
                                    .into_iter()
                                    .find(|path| filter(path))
                                {
                                    return Err(super::ExcludedArchivePath(path).into());
                                }
                                let payload = serde_json::to_string(proof)?;
                                // This callback runs on the blocking worker while the
                                // staged descriptors are pinned, before promotion.
                                tokio::runtime::Handle::current()
                                    .block_on(async {
                                        store
                                            .save_copy_proof(
                                                &job_id,
                                                &input_path,
                                                &target,
                                                &payload,
                                            )
                                            .await?;
                                        anyhow::ensure!(
                                            !store.cancel_requested(&job_id).await?,
                                            "Cancellation requested before album copy publication"
                                        );
                                        anyhow::Ok(())
                                    })
                                    .map_err(|error| {
                                        Deferred::reconciliation(
                                            FileErrorStage::Copy,
                                            error_message(&error.context(format!(
                                                "Checkpoint album copy at {target:?}"
                                            ))),
                                        )
                                    })?;
                                saved = Some(proof.clone());
                                Ok(())
                            };
                            album_copy::ensure_recorded(
                                &root,
                                &source,
                                &input,
                                &anchor,
                                &target,
                                evidence.as_mut(),
                                ProofContext {
                                    previous: proof.as_ref(),
                                    preexisting_audio: preexisting.as_deref(),
                                    save: &mut persist,
                                },
                            )
                        };
                        let published = evidence.as_ref().is_some_and(WriteEvidence::has_copies);
                        if published && let Some(evidence) = evidence {
                            activity.record_own(&root, evidence);
                        }
                        let defer = |error: anyhow::Error| {
                            if error.is::<MoveBusy>()
                                || error.is::<discovery::ScanReadBusy>()
                                || error.is::<discovery::ReadChanged>()
                                || error.is::<Deferred>()
                            {
                                return error;
                            }
                            let detail = error_message(
                                &error.context(format!("Reconcile album copy at {target:?}")),
                            );
                            Deferred::reconciliation(FileErrorStage::Copy, detail).into()
                        };
                        let outcome = match outcome {
                            Err(error) if saved.is_some() => return Err(defer(error)),
                            other => other?,
                        };
                        let mut paused = None;
                        let (mut identity, mut changed, incomplete) = match outcome {
                            Outcome::Unpublished => return Ok(Ok(None)),
                            Outcome::Conflict(error) if !published_only => {
                                let Some(proof) = saved.as_ref().or(proof.as_ref()) else {
                                    return Ok(Err(error));
                                };
                                match recover(proof).map_err(defer)? {
                                    Outcome::Verified { identity, .. }
                                    | Outcome::Incomplete { identity, .. } => {
                                        (identity, published, Some(error))
                                    }
                                    _ => return Ok(Err(error)),
                                }
                            }
                            Outcome::Conflict(error) => return Ok(Err(error)),
                            Outcome::Verified { identity, changed } => {
                                (identity, changed || published, None)
                            }
                            Outcome::Incomplete {
                                identity,
                                verified_prefix,
                                error,
                            } => {
                                if let Some(count) = verified_prefix
                                    && let Some(mut previous) = proof
                                {
                                    previous.acknowledged_lyrics = Some(count);
                                    paused = Some(previous);
                                }
                                (identity, false, Some(error))
                            }
                        };
                        let mut assembled = existing_assembly;
                        if let Some(receipt) = &assembled {
                            receipt.verify(&root).map_err(defer)?;
                            identity = receipt.identity.clone();
                        } else if incomplete.is_none()
                            && let Some(plan) = &content_plan
                            && (!published_only || assembly.is_some())
                        {
                            let copy = saved
                                .as_ref()
                                .or(previous.as_ref())
                                .context("missing copy proof for assembly")?;
                            let checkpoint = |work: &content::Work| -> Result<()> {
                                let payload = serde_json::to_string(&SavedCopy {
                                    copy: copy.clone(),
                                    publication: None,
                                    assembly: Some(work.clone()),
                                })?;
                                tokio::runtime::Handle::current().block_on(store.save_copy_proof(
                                    &job_id,
                                    &input_path,
                                    &target,
                                    &payload,
                                ))
                            };
                            let mut work = if let Some(work) = assembly.take() {
                                work
                            } else {
                                let work = plan
                                    .begin_copy(&root, &target, &identity, copy, &filter)
                                    .map_err(defer)?;
                                checkpoint(&work).map_err(defer)?;
                                work
                            };
                            let receipt = work
                                .apply(&root, published_only, &mut |state| checkpoint(state))
                                .map_err(defer)?;
                            receipt.verify(&root).map_err(defer)?;
                            identity = receipt.identity.clone();
                            changed |= receipt.changed;
                            assembled = Some(receipt);
                            assembly = Some(work);
                        }
                        let (media, observed) =
                            discovery::read_cached(&root, &target, &identity, cache.as_ref())
                                .map_err(defer)?;
                        let mapping = if capture_mapping && incomplete.is_none() {
                            let mut publication = publication;
                            if publication.is_none()
                                && let Some(copy) = saved.as_ref().or(previous.as_ref())
                            {
                                match PublishedPrimary::observe(&root, &target, &identity) {
                                    Ok(proof) if proof.matches(&observed) => {
                                        let checkpoint = SavedCopy {
                                            copy: copy.clone(),
                                            publication: Some(proof.clone()),
                                            assembly: assembly.clone(),
                                        };
                                        let payload = serde_json::to_string(&checkpoint)?;
                                        tokio::runtime::Handle::current()
                                            .block_on(store.save_copy_proof(
                                                &job_id,
                                                &input_path,
                                                &target,
                                                &payload,
                                            ))
                                            .map_err(defer)?;
                                        publication = Some(proof);
                                    }
                                    Ok(_) => (),
                                    Err(error) if error.is::<discovery::ReadChanged>() => (),
                                    Err(error) => return Err(defer(error)),
                                }
                            }
                            publication.filter(|proof| proof.matches(&observed))
                        } else {
                            None
                        };
                        let observation = InventoryObservation {
                            path: target,
                            expected,
                            change: ObservationChange::Read {
                                identity: observed.identity,
                                version: observed.version,
                                media,
                            },
                        };
                        anyhow::Ok(Ok(Some((
                            changed,
                            observation,
                            incomplete,
                            paused,
                            mapping,
                            assembled,
                            identity,
                        ))))
                    }))
                    .await?
                }
            };
            if !published_only && outcome.is_err() {
                check_cancelled()?;
            }
            let (reason, error) = match outcome {
                Ok(Ok(None)) => {
                    progress = CopyProgress::AwaitingResume;
                    continue;
                }
                Ok(Ok(Some((
                    changed,
                    observation,
                    incomplete,
                    paused,
                    mapping,
                    assembled,
                    output_identity,
                )))) => {
                    if let Some(proof) = &paused {
                        self.store
                            .save_copy_proof(
                                &job.id,
                                &item.path,
                                &path,
                                &serde_json::to_string(proof)?,
                            )
                            .await?;
                    }
                    let own_version = incomplete.is_none() && (changed || published_only);
                    let output = self
                        .store
                        .record_album_output(key, &observation, own_version)
                        .await
                        .with_context(|| format!("Record verified album copy {path:?}"))
                        .map_err(|error| {
                            Deferred::reconciliation(FileErrorStage::Copy, error_message(&error))
                        })?;
                    if let (Some(frozen), Some(proof)) = (scope_source, mapping.as_ref()) {
                        self.record_music_output(
                            job,
                            &item.path,
                            &item.actual_path,
                            frozen,
                            format!("copy-{index}"),
                            &path,
                            Some((proof, output)),
                        )
                        .await
                        .map_err(|error| mapping_error(FileErrorStage::Copy, &path, error))?;
                    }
                    if changed || published_only {
                        item.status = ItemStatus::Updated;
                    }
                    if assembled.as_ref().is_some_and(|receipt| receipt.changed) {
                        item.details.get_or_insert_with(Box::default).units_combined = true;
                    }
                    if let Some(folder) = destination.folder_plan() {
                        self.confirm_folder(folder).await.map_err(|error| {
                            let detail = error_message(&error.context(format!(
                                "Confirm album directory for verified copy {path:?}"
                            )));
                            Deferred::reconciliation(FileErrorStage::Copy, detail)
                        })?;
                        self.telemetry.grouped_album(&job.id, &folder.target).await;
                        annotate_secondary(folder, item, original_source);
                    }
                    if independent && incomplete.is_none() {
                        let registration = async {
                            let (mut proof, assembly) =
                                match self.store.copy_proof(&job.id, &item.path, &path).await? {
                                    Some(payload) => {
                                        let saved: SavedCopy = serde_json::from_str(&payload)?;
                                        (saved.copy, saved.assembly)
                                    }
                                    None => (
                                        known_copy.context("Missing independent copy proof")?,
                                        None,
                                    ),
                                };
                            if published_only {
                                proof.seal_verified();
                                let checkpoint = SavedCopy {
                                    copy: proof.clone(),
                                    publication: mapping.clone(),
                                    assembly,
                                };
                                self.store
                                    .save_copy_proof(
                                        &job.id,
                                        &item.path,
                                        &path,
                                        &serde_json::to_string(&checkpoint)?,
                                    )
                                    .await?;
                            }
                            self.record_independent_copy(
                                &item.actual_path,
                                identity,
                                &destination,
                                proof,
                                assembled,
                            )
                            .await?;
                            // Confirmation is read-only on disk. A cancelled
                            // job may later resume its shared attachments.
                            if job.archive_music.as_ref().is_some_and(|rules| {
                                rules.albums.as_ref().is_some_and(|rule| {
                                    destination.album_rule
                                        && rule.output == super::ArchiveOutput::Copy
                                }) || rules.tracks.as_ref().is_some_and(|rule| {
                                    !destination.album_rule
                                        && rule.output == super::ArchiveOutput::Copy
                                })
                            }) {
                                self.confirm_output_sidecars(
                                    job,
                                    &item.path,
                                    original_source,
                                    &path,
                                    &output_identity,
                                    destination.folder_plan(),
                                    destination.album_rule,
                                )
                                .await?;
                            }
                            anyhow::Ok(())
                        }
                        .await;
                        registration.map_err(|error| {
                            Deferred::reconciliation(FileErrorStage::Copy, error_message(&error))
                        })?;
                    }
                    item.details
                        .get_or_insert_with(Box::default)
                        .copies
                        .push(path.clone());
                    if paused.is_some() {
                        progress = CopyProgress::AwaitingResume;
                        continue;
                    }
                    match incomplete {
                        Some(error) => ("album_copy_failed", error),
                        None => continue,
                    }
                }
                Ok(Err(error)) | Err(error) if error.is::<super::ExcludedArchivePath>() => {
                    ("automation_ignored", error)
                }
                Ok(Err(error)) => ("album_copy_conflict", error),
                Err(error) if error.is::<Deferred>() => return Err(error),
                Err(error) if published_only => {
                    let detail = error_message(
                        &error.context(format!("Verify the published album copy at {path:?}")),
                    );
                    return Err(Deferred::reconciliation(FileErrorStage::Copy, detail).into());
                }
                Err(error) if error.is::<MoveBusy>() => return Err(move_busy(&error)),
                Err(error)
                    if error.is::<discovery::ReadChanged>()
                        || error.is::<discovery::ScanReadBusy>() =>
                {
                    return Err(Deferred::busy_path(&path));
                }
                Err(error) => ("album_copy_failed", error),
            };
            let detail = error_message(&error.context(format!(
                "Copy album track from {:?} to {path:?}",
                item.actual_path
            )));
            tracing::warn!(job=%job.id, source=%item.actual_path, target=%path, stage="copy", %reason, %detail, "album copy failed");
            item.details
                .get_or_insert_with(Box::default)
                .file_errors
                .push(FileError {
                    stage: FileErrorStage::Copy,
                    message: detail,
                });
            if failure.is_none()
                || reason == "album_copy_failed"
                || failure == Some("automation_ignored")
            {
                failure = Some(reason);
            }
        }
        if let Some(reason) = failure
            && (reason != "automation_ignored" || item.status != ItemStatus::Updated)
        {
            item.status = if matches!(reason, "album_copy_conflict" | "automation_ignored")
                && item.status == ItemStatus::Unchanged
            {
                ItemStatus::Skipped
            } else {
                ItemStatus::Failed
            };
            item.reason = Some(reason.into());
        }
        Ok(progress)
    }
}
