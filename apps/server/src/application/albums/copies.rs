use std::time::Duration;

use anyhow::{Context, Result};
use tokio::task::spawn_blocking;

use super::{AlbumDestination, Application, Deferred, FileIdentity, error_message};
use crate::{
    domain::{
        diagnostics::{FileError, FileErrorStage},
        inventory::{InventoryObservation, ObservationChange},
        jobs::{ItemStatus, Job, JobItem},
    },
    infrastructure::{
        discovery,
        filesystem::{
            activity::{MoveBusy, WriteEvidence},
            album_copy::{self, Outcome},
        },
    },
};

impl Application {
    /// The saved group plan includes every destination. A replay verifies
    /// existing copies by content before continuing with any missing files.
    pub(super) async fn copy_releases(
        &self,
        job: &Job,
        item: &mut JobItem,
        identity: &FileIdentity,
        destinations: Vec<AlbumDestination>,
    ) -> Result<()> {
        let key = self.inventory_root_key()?;
        let mut failure = None;
        for destination in destinations {
            let path = destination.path;
            let source = item.actual_path.clone();
            let root = self.root.clone();
            let activity = self.activity.clone();
            let input = identity.clone();
            let target = path.clone();
            if self.store.inventory_path_pending(key, &path).await? {
                return Err(Deferred::new("waiting_for_task", Duration::from_secs(1)).into());
            }
            let (expected, cache) = self.store.inventory_read(key, &path).await?;
            let outcome = spawn_blocking(move || {
                let mut evidence = WriteEvidence::copy(&root, &target).ok();
                let ensure_copy = |evidence: Option<&mut WriteEvidence>| {
                    album_copy::ensure(
                        &root,
                        &source,
                        &input,
                        &destination.anchor,
                        &target,
                        evidence,
                    )
                };
                let mut outcome = ensure_copy(evidence.as_mut());
                // A directory sync or lyric publication can fail after audio
                // is visible. Reconcile that partial pair before reporting it.
                let published = evidence.as_ref().is_some_and(WriteEvidence::has_copies);
                if published && outcome.is_err() {
                    outcome = ensure_copy(evidence.as_mut());
                }
                if published && let Some(evidence) = evidence {
                    activity.record_own(&root, evidence);
                }
                let (identity, changed) = match outcome? {
                    Outcome::Conflict(error) => return Ok(Err(error)),
                    Outcome::Verified { identity, changed } => (identity, changed || published),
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
                anyhow::Ok(Ok((changed, observation)))
            })
            .await?;
            let (reason, error) = match outcome {
                Ok(Ok((changed, observation))) => {
                    self.store
                        .record_album_copy(key, &observation, changed)
                        .await
                        .with_context(|| format!("Record verified album copy {path:?}"))
                        .map_err(|error| {
                            Deferred::reconciliation(FileErrorStage::Copy, error_message(&error))
                        })?;
                    if changed {
                        item.status = ItemStatus::Updated;
                    }
                    item.details
                        .get_or_insert_with(Box::default)
                        .copies
                        .push(path);
                    continue;
                }
                Ok(Err(error)) => ("album_copy_conflict", error),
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
