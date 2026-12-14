use std::time::Duration;

use anyhow::{Context, Result};
use tokio::task::spawn_blocking;

use super::{
    AlbumDestination, Application, Deferred, FileIdentity, FolderPlan, error_message,
    planning::annotate_secondary,
};
use crate::{
    application::queue::check_cancelled,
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

impl Application {
    /// A plan names possible destinations. Only a durable staging proof
    /// establishes that this input actually started publishing a copy.
    pub(super) async fn copy_releases(
        &self,
        job: &Job,
        item: &mut JobItem,
        identity: &FileIdentity,
        original_source: &str,
        destinations: Vec<AlbumDestination>,
        folders: &[FolderPlan],
    ) -> Result<()> {
        let key = self.inventory_root_key()?;
        let published_only = job.status.is_terminal();
        let mut failure = None;
        for destination in destinations {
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
            let proof = self
                .store
                .copy_proof(&job.id, &item.path, &target)
                .await?
                .as_deref()
                .map(serde_json::from_str::<CopyProof>)
                .transpose()?;
            if published_only && proof.is_none() {
                continue;
            }
            if proof.is_none() && self.store.inventory_path_pending(key, &path).await? {
                return Err(Deferred::new("waiting_for_task", Duration::from_secs(1)).into());
            }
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
            let preexisting = if proof.is_none()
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
            let store = self.store.clone();
            let job_id = job.id.clone();
            let input_path = item.path.clone();
            let outcome = match planned {
                Err(error) if error.is::<Deferred>() => return Err(error),
                Err(error) => Ok(Err(error)),
                Ok(()) => {
                    spawn_blocking(move || {
                        let mut evidence = if published_only {
                            None
                        } else {
                            WriteEvidence::copy(&root, &target).ok()
                        };
                        let mut saved = proof.clone();
                        let mut ensure_copy = |evidence: Option<&mut WriteEvidence>| {
                            let previous = saved.clone();
                            let mut persist = |proof: &CopyProof| {
                                let payload = serde_json::to_string(proof)?;
                                // This callback runs on the blocking worker while the
                                // staged descriptors are pinned, before promotion.
                                tokio::runtime::Handle::current().block_on(
                                    store.save_copy_proof(&job_id, &input_path, &target, &payload),
                                )?;
                                saved = Some(proof.clone());
                                Ok(())
                            };
                            album_copy::ensure_recorded(
                                &root,
                                &source,
                                &input,
                                &anchor,
                                &target,
                                evidence,
                                ProofContext {
                                    previous: previous.as_ref(),
                                    preexisting_audio: preexisting.as_deref(),
                                    save: &mut persist,
                                },
                            )
                        };
                        let mut outcome = if published_only {
                            album_copy::reconcile(
                                &root,
                                &source,
                                &input,
                                &anchor,
                                &target,
                                proof.as_ref().expect("terminal copy has staging evidence"),
                            )
                        } else {
                            ensure_copy(evidence.as_mut())
                        };
                        // A directory sync or lyric publication can fail after audio
                        // is visible. Reconcile that partial pair before reporting it.
                        let published = evidence.as_ref().is_some_and(WriteEvidence::has_copies);
                        if published && outcome.is_err() {
                            outcome = ensure_copy(evidence.as_mut());
                        }
                        if published && let Some(evidence) = evidence {
                            activity.record_own(&root, evidence);
                        }
                        let (identity, changed, incomplete) = match outcome? {
                            Outcome::Unpublished => return Ok(Ok(None)),
                            Outcome::Conflict(error) => return Ok(Err(error)),
                            Outcome::Verified { identity, changed } => {
                                (identity, changed || published, None)
                            }
                            Outcome::Incomplete { identity, error } => {
                                (identity, false, Some(error))
                            }
                        };
                        let (media, observed) =
                            discovery::read_cached(&root, &target, &identity, cache.as_ref())?;
                        let observation = InventoryObservation {
                            path: target,
                            expected,
                            change: ObservationChange::Read {
                                identity: observed.identity,
                                version: observed.version,
                                media,
                            },
                        };
                        anyhow::Ok(Ok(Some((changed, observation, incomplete))))
                    })
                    .await?
                }
            };
            let (reason, error) = match outcome {
                Ok(Ok(None)) => continue,
                Ok(Ok(Some((changed, observation, incomplete)))) => {
                    self.store
                        .record_album_output(key, &observation, changed || published_only)
                        .await
                        .with_context(|| format!("Record verified album copy {path:?}"))
                        .map_err(|error| {
                            Deferred::reconciliation(FileErrorStage::Copy, error_message(&error))
                        })?;
                    if changed || published_only {
                        item.status = ItemStatus::Updated;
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
                    item.details
                        .get_or_insert_with(Box::default)
                        .copies
                        .push(path.clone());
                    match incomplete {
                        Some(error) => ("album_copy_failed", error),
                        None => continue,
                    }
                }
                Ok(Err(error)) => ("album_copy_conflict", error),
                Err(error) if published_only => {
                    let detail = error_message(
                        &error.context(format!("Verify the published album copy at {path:?}")),
                    );
                    return Err(Deferred::reconciliation(FileErrorStage::Copy, detail).into());
                }
                Err(error) if error.is::<MoveBusy>() || error.is::<discovery::ScanReadBusy>() => {
                    return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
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
            if failure.is_none() || reason == "album_copy_failed" {
                failure = Some(reason);
            }
        }
        if let Some(reason) = failure {
            item.status = if item.status == ItemStatus::Unchanged && reason == "album_copy_conflict"
            {
                ItemStatus::Skipped
            } else {
                ItemStatus::Failed
            };
            item.reason = Some(reason.into());
        }
        Ok(())
    }
}
