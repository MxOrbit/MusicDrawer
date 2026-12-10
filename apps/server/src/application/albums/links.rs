use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::MovedFile;
use crate::{
    application::{Application, root_key},
    domain::jobs::{ItemStatus, Job, JobItem},
    infrastructure::{
        filesystem::{
            FileIdentity,
            links::{self, Intent, Preparation, Receipt, Step},
        },
        storage::ManagedLink,
    },
};

#[derive(Serialize, Deserialize)]
pub(super) struct LinkRequest {
    pub path: String,
    pub anchor: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct LinkTask {
    path: String,
    anchor: Option<String>,
    previous: Option<ManagedLink>,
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
    Conflict,
    Pending(String),
    Unsupported,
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
                return Ok(Progress::Conflict);
            }
            let receipt: Receipt = serde_json::from_str(&row.receipt)?;
            if receipt.link_path() != task.path || receipt.target_path() != row.target_path {
                return Ok(Progress::Conflict);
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
        Preparation::Conflict => Progress::Conflict,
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
                tracing::warn!(job=%id,%path,%error,"could not resume pending album link");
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
    ) -> Result<()> {
        let MovedFile {
            item,
            identity,
            links,
        } = moved;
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
                    },
                );
            }
        }
        if matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged) {
            for request in links {
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    tasks.entry(request.path.clone())
                {
                    let previous = self.store.managed_link(&root, &request.path).await?;
                    entry.insert(LinkTask {
                        path: request.path,
                        anchor: Some(request.anchor),
                        previous,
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
        };
        self.checkpoint_links(&job.id, &work).await?;
        self.apply_links(&job.id, work).await
    }

    async fn checkpoint_links(&self, job: &str, work: &LinkWork) -> Result<()> {
        #[derive(Serialize)]
        struct Checkpoint<'a> {
            album_links: &'a LinkWork,
        }
        let payload = serde_json::to_string(&Checkpoint { album_links: work })?;
        self.store.save_intent(job, &work.item.path, &payload).await
    }

    pub(in crate::application) async fn apply_links(
        &self,
        job: &str,
        mut work: LinkWork,
    ) -> Result<()> {
        anyhow::ensure!(
            root_key(&self.root)? == work.root_key,
            "music root changed during link operation"
        );
        while let Some(task) = work.remaining.last() {
            let root = self.root.clone();
            let next = if let Some(intent) = work.current.take() {
                spawn_blocking(move || {
                    // An I/O error can arrive after rename (for example during fsync).
                    // Replay the same recorded step and observe the entries again.
                    let step = links::advance(&root, &intent).or_else(|error| {
                        tracing::warn!(%error, "retrying album link checkpoint");
                        links::advance(&root, &intent)
                    });
                    let step = match step {
                        Ok(step) => step,
                        Err(error) if intent.may_have_published() => {
                            tracing::warn!(%error, "album link publication is uncertain");
                            return Ok(Progress::Pending(intent.staging_path()));
                        }
                        Err(error) => return Err(error),
                    };
                    Ok(match step {
                        Step::Checkpoint(intent) => Progress::Advance(intent),
                        Step::Done(receipt) => Progress::Verified(receipt, true),
                        Step::Conflict => Progress::Conflict,
                        Step::Pending => Progress::Pending(intent.staging_path()),
                        Step::Unsupported => Progress::Unsupported,
                    })
                })
                .await?
            } else {
                let task = task.clone();
                let source = work.source_path().to_owned();
                let target = work.item.actual_path.clone();
                let identity = work.identity.clone();
                spawn_blocking(move || prepare(&root, &task, &source, &target, &identity)).await?
            };
            match next {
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
                    if row.link_path == task.path
                        && row.target_path == work.item.actual_path
                        && self
                            .store
                            .save_managed_link(&work.root_key, &row, task.previous.as_ref())
                            .await?
                    {
                        work.item.links.push(task.path.clone());
                        if changed && work.item.status == ItemStatus::Unchanged {
                            work.item.status = ItemStatus::Updated;
                        }
                    } else {
                        work.error = Some("album_link_conflict".into());
                    }
                }
                Ok(Progress::Pending(staging)) => {
                    // The last durable link checkpoint still identifies both sides
                    // of the exchange. Leave it intact while other files continue.
                    tracing::warn!(%job,link=%task.path,%staging,"album link recovery pending");
                    work.item.status = ItemStatus::Failed;
                    work.item.reason = Some("album_link_pending".into());
                    return self
                        .complete_moved_input(
                            job,
                            &work.item,
                            work.source_path(),
                            &work.identity,
                            work.output_version.as_deref(),
                            true,
                        )
                        .await;
                }
                Ok(Progress::Unsupported) => {
                    work.error = Some("album_link_unsupported".into());
                }
                Ok(Progress::Conflict) => {
                    work.error
                        .get_or_insert_with(|| "album_link_conflict".into());
                }
                Err(error) => {
                    tracing::warn!(job=%job, link=%task.path, %error, "album link could not be reconciled");
                    work.error = Some("album_link_failed".into());
                }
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
