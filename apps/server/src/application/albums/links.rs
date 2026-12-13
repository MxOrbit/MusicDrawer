use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    AlbumDestination, Deferred, FolderPlan, MovedFile, error_message, planning::annotate_secondary,
};
use crate::{
    application::{Application, root_key},
    domain::{
        diagnostics::FileErrorStage,
        jobs::{ItemStatus, Job, JobItem},
    },
    infrastructure::{
        filesystem::{
            FileIdentity,
            activity::MoveBusy,
            links::{self, Intent, Preparation, Receipt, Step},
        },
        storage::ManagedLink,
    },
};

#[derive(Clone, Serialize, Deserialize)]
struct LinkTask {
    path: String,
    anchor: Option<String>,
    previous: Option<ManagedLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<AlbumDestination>,
}

#[derive(Serialize, Deserialize)]
pub(in crate::application) struct LinkWork {
    item: JobItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_path: Option<String>,
    root_key: String,
    identity: FileIdentity,
    output_version: Option<String>,
    remaining: Vec<LinkTask>,
    current: Option<Intent>,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    album_folders: Vec<FolderPlan>,
}

impl LinkWork {
    pub(in crate::application) fn affected_paths(&self) -> Vec<String> {
        let mut paths = vec![self.source_path().to_owned(), self.item.actual_path.clone()];
        paths.extend(self.remaining.iter().map(|task| task.path.clone()));
        paths
    }

    fn source_path(&self) -> &str {
        self.source_path.as_deref().unwrap_or(&self.item.path)
    }
}

enum Progress {
    Advance(Intent),
    Verified(Receipt, bool),
    Conflict(anyhow::Error),
    Pending(String, anyhow::Error),
    Unsupported(anyhow::Error),
}

fn prepare(
    root: &Path,
    task: &LinkTask,
    source: &str,
    target: &str,
    identity: &FileIdentity,
) -> Result<Progress> {
    let prepared = match &task.previous {
        Some(row) => {
            if row.target_path != source && row.target_path != target {
                return Ok(Progress::Conflict(anyhow::anyhow!(
                    "Link {:?} is registered for a different track {:?}",
                    task.path,
                    row.target_path
                )));
            }
            let receipt: Receipt = serde_json::from_str(&row.receipt)?;
            if receipt.link_path() != task.path || receipt.target_path() != row.target_path {
                return Ok(Progress::Conflict(anyhow::anyhow!(
                    "Receipt paths do not match the registration for link {:?}",
                    task.path
                )));
            }
            links::prepare_retarget(root, &receipt, target, identity)?
        }
        None => links::prepare_create(
            root,
            &task.path,
            task.anchor.as_deref().context("missing link anchor")?,
            target,
            identity,
        )?,
    };
    Ok(match prepared {
        Preparation::Ready(intent) => Progress::Advance(intent),
        Preparation::Unchanged(receipt) => Progress::Verified(receipt, false),
        Preparation::Conflict(error) => Progress::Conflict(error),
    })
}

impl Application {
    // A filesystem can report an error after publishing a symlink but before
    // we can record its receipt. Retry those files on startup and when work
    // wakes the executor. Each checkpoint gets one turn per pass.
    pub(in crate::application) async fn repair_album_links(&self) -> Result<()> {
        #[derive(Deserialize)]
        struct Saved {
            album_links: LinkWork,
        }
        let key = root_key(&self.root)?;
        let mut after: Option<(String, String)> = None;
        while let Some((id, path, payload)) = self
            .store
            .next_link_repair(
                &key,
                after
                    .as_ref()
                    .map(|(id, path)| (id.as_str(), path.as_str())),
            )
            .await?
        {
            let result: Result<()> = async {
                let saved: Saved = serde_json::from_str(&payload)?;
                anyhow::ensure!(
                    saved.album_links.item.path == path,
                    "link checkpoint path changed"
                );
                let _guard = self.mutation.lock().await;
                self.apply_links(&id, saved.album_links).await
            }
            .await;
            if let Err(error) = result {
                let detail = error_message(&error);
                tracing::debug!(job=%id,%path,stage="link",%detail,"could not resume pending album link");
            }
            after = Some((id, path));
        }
        Ok(())
    }

    pub(super) async fn follow_move(
        &self,
        job: &Job,
        moved: MovedFile,
        source_path: String,
        version: Option<String>,
        primary: Option<&FolderPlan>,
    ) -> Result<()> {
        let MovedFile {
            item,
            identity,
            others,
        } = moved;
        let album_folders = primary
            .into_iter()
            .chain(others.iter().filter_map(AlbumDestination::folder_plan))
            .cloned()
            .collect();
        let mut tasks = BTreeMap::new();
        let root = self
            .store
            .root_key(&job.id)
            .await?
            .unwrap_or(root_key(&self.root)?);
        if !item.actual_path.is_empty() && source_path != item.actual_path {
            for row in self.store.managed_links(&root, &source_path).await? {
                tasks.insert(
                    row.link_path.clone(),
                    LinkTask {
                        path: row.link_path.clone(),
                        previous: Some(row),
                        anchor: None,
                        destination: None,
                    },
                );
            }
        }
        if matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged) {
            for request in others {
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    tasks.entry(request.path.clone())
                {
                    let previous = self.store.managed_link(&root, &request.path).await?;
                    entry.insert(LinkTask {
                        path: request.path.clone(),
                        anchor: Some(request.anchor.clone()),
                        previous,
                        destination: Some(request),
                    });
                }
            }
        }
        if tasks.is_empty() {
            return self
                .complete_moved_input(
                    &job.id,
                    &item,
                    &source_path,
                    &identity,
                    version.as_deref(),
                    false,
                )
                .await;
        }
        // Persist the observed physical move and its dependent links before touching any alias.
        let work = LinkWork {
            source_path: (source_path != item.path).then_some(source_path),
            root_key: root,
            item,
            identity,
            output_version: version,
            remaining: tasks.into_values().rev().collect(),
            current: None,
            error: None,
            album_folders,
        };
        self.checkpoint_links(&job.id, &work)
            .await
            .with_context(|| {
                format!(
                    "Record physical result at {:?} before changing managed links",
                    work.item.actual_path
                )
            })?;
        self.apply_links(&job.id, work).await
    }

    async fn checkpoint_links(&self, job: &str, work: &LinkWork) -> Result<()> {
        #[derive(Serialize)]
        struct Checkpoint<'a> {
            album_links: &'a LinkWork,
        }
        let payload = serde_json::to_string(&Checkpoint { album_links: work })?;
        self.store
            .save_intent(job, &work.item.path, &payload)
            .await
            .with_context(|| {
                format!(
                    "Save managed link checkpoint for {:?}",
                    work.item.actual_path
                )
            })
    }

    pub(in crate::application) async fn apply_links(
        &self,
        job: &str,
        work: LinkWork,
    ) -> Result<()> {
        anyhow::ensure!(
            root_key(&self.root)? == work.root_key,
            "music root changed during link operation"
        );
        let path = work.item.path.clone();
        let target = work.item.actual_path.clone();
        self.continue_links(job, work).await.map_err(|error| {
            if error.is::<Deferred>() {
                return error;
            }
            let detail = error_message(&error.context(format!(
                "Reconcile managed links for audio at {target:?}"
            )));
            tracing::debug!(%job, %path, %target, stage="link", %detail, "managed links awaiting reconciliation");
            Deferred::reconciliation(FileErrorStage::Link, detail).into()
        })
    }

    async fn continue_links(&self, job: &str, mut work: LinkWork) -> Result<()> {
        while let Some(task) = work.remaining.last() {
            let link = task.path.clone();
            let target = work.item.actual_path.clone();
            let root = self.root.clone();
            let next = if let Some(intent) = work.current.take() {
                let job = job.to_owned();
                let link = link.clone();
                let target = target.clone();
                spawn_blocking(move || {
                    // An I/O error can arrive after rename (for example during fsync).
                    // Replay the same recorded step and observe the entries again.
                    let staging = intent.staging_path();
                    let step = links::advance(&root, &intent).or_else(|error| {
                        if error.is::<MoveBusy>() {
                            return Err(error);
                        }
                        let detail = error_message(&error);
                        tracing::debug!(%job, %link, %target, %staging, stage="link", %detail, "retrying album link checkpoint");
                        links::advance(&root, &intent)
                    });
                    let step = match step {
                        Ok(step) => step,
                        Err(error) if error.is::<MoveBusy>() => return Err(error),
                        Err(error) if intent.may_have_published() => {
                            return Ok(Progress::Pending(staging, error));
                        }
                        Err(error) => return Err(error),
                    };
                    Ok(match step {
                        Step::Checkpoint(intent) => Progress::Advance(intent),
                        Step::Done(receipt) => Progress::Verified(receipt, true),
                        Step::Conflict(error) => Progress::Conflict(error),
                        Step::Pending(error) => Progress::Pending(staging, error),
                        Step::Unsupported(error) => Progress::Unsupported(error),
                    })
                })
                .await?
            } else {
                let checked = if task.previous.is_none()
                    && let Some(destination) = &task.destination
                {
                    destination.check_unstarted(self, &work.album_folders).await
                } else {
                    Ok(())
                };
                match checked {
                    Err(error) if error.is::<Deferred>() => return Err(error),
                    Err(error) => Ok(Progress::Conflict(error)),
                    Ok(()) => {
                        let task = task.clone();
                        let source = work.source_path().to_owned();
                        let target = work.item.actual_path.clone();
                        let identity = work.identity.clone();
                        spawn_blocking(move || prepare(&root, &task, &source, &target, &identity))
                            .await?
                    }
                }
            };
            let failure = match next {
                Ok(Progress::Advance(intent)) => {
                    work.current = Some(intent);
                    self.checkpoint_links(job, &work).await?;
                    continue;
                }
                Ok(Progress::Verified(receipt, changed)) => {
                    let row = ManagedLink {
                        link_path: receipt.link_path().to_owned(),
                        target_path: receipt.target_path().to_owned(),
                        receipt: serde_json::to_string(&receipt)?,
                    };
                    if row.link_path != link || row.target_path != target {
                        Some((
                            "album_link_conflict",
                            anyhow::anyhow!(
                                "Verified receipt points from {:?} to {:?}; expected {link:?} to {target:?}",
                                row.link_path,
                                row.target_path
                            ),
                            true,
                        ))
                    } else if self
                        .store
                        .save_managed_link(&work.root_key, &row, task.previous.as_ref())
                        .await
                        .with_context(|| format!("Record verified link {link:?} to {target:?}"))?
                    {
                        work.item.links.push(task.path.clone());
                        if changed && work.item.status == ItemStatus::Unchanged {
                            work.item.status = ItemStatus::Updated;
                        }
                        if let Some(folder) = task
                            .destination
                            .as_ref()
                            .and_then(AlbumDestination::folder_plan)
                        {
                            let source = work.source_path().to_owned();
                            annotate_secondary(folder, &mut work.item, &source);
                        }
                        None
                    } else {
                        Some((
                            "album_link_conflict",
                            anyhow::anyhow!(
                                "Managed link registration for {link:?} changed before saving its verified receipt"
                            ),
                            true,
                        ))
                    }
                }
                Ok(Progress::Pending(staging, error)) => {
                    // The last durable link checkpoint still identifies both sides
                    // of the exchange. Leave it intact while other files continue.
                    let detail = link_detail(
                        &work,
                        &link,
                        error.context(format!(
                            "Reconcile pending link using staged path {staging:?}"
                        )),
                    );
                    if matches!(
                        self.store.has_input_item(job, &work.item.path).await,
                        Ok(false)
                    ) {
                        tracing::warn!(%job, %link, %target, %staging, stage="link", %detail, "album link recovery pending");
                    } else {
                        tracing::debug!(%job, %link, %target, %staging, stage="link", %detail, "album link recovery still pending");
                    }
                    let mut item = work
                        .item
                        .clone()
                        .with_file_error(FileErrorStage::Link, detail);
                    item.status = ItemStatus::Failed;
                    item.reason = Some("album_link_pending".into());
                    return self
                        .complete_moved_input(
                            job,
                            &item,
                            work.source_path(),
                            &work.identity,
                            work.output_version.as_deref(),
                            true,
                        )
                        .await;
                }
                Ok(Progress::Unsupported(error)) => Some(("album_link_unsupported", error, true)),
                Ok(Progress::Conflict(error)) => Some(("album_link_conflict", error, false)),
                // The associated audio is already at the destination. Keep
                // the exact link checkpoint for a later non-blocking attempt.
                Err(error) if error.is::<MoveBusy>() => return Err(error),
                Err(error) => Some(("album_link_failed", error, true)),
            };
            if let Some((reason, error, replace_reason)) = failure {
                if replace_reason || work.error.is_none() {
                    work.error = Some(reason.into());
                }
                let detail = link_detail(&work, &link, error);
                tracing::warn!(%job, %link, %target, stage="link", %reason, %detail, "album link could not be reconciled");
                work.item = work.item.with_file_error(FileErrorStage::Link, detail);
            }
            work.remaining.pop();
            self.checkpoint_links(job, &work).await?;
        }
        if let Some(reason) = work.error.take()
            && matches!(
                work.item.status,
                ItemStatus::Updated | ItemStatus::Unchanged
            )
        {
            work.item.status =
                if work.item.status == ItemStatus::Unchanged && reason == "album_link_conflict" {
                    ItemStatus::Skipped
                } else {
                    ItemStatus::Failed
                };
            work.item.reason = Some(reason);
        }
        // An earlier pending result has diagnostics of its own. The retained
        // checkpoint only carries independently verified failures.
        if work.item.details.is_none() {
            work.item.details = Some(Box::default());
        }
        self.complete_moved_input(
            job,
            &work.item,
            work.source_path(),
            &work.identity,
            work.output_version.as_deref(),
            false,
        )
        .await
    }
}

fn link_detail(work: &LinkWork, link: &str, error: anyhow::Error) -> String {
    let source = work.source_path();
    let target = &work.item.actual_path;
    let mut context = if source != target && work.item.status == ItemStatus::Updated {
        format!("Update album link {link:?} after moving audio from {source:?} to {target:?}")
    } else {
        format!("Update album link {link:?} for audio at {target:?}")
    };
    if !work.item.links.is_empty() {
        context.push_str(&format!(" ({} verified links)", work.item.links.len()));
    }
    error_message(&error.context(context))
}
