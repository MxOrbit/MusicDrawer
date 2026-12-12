use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::DuplicateError;
use crate::{
    application::{Application, diagnostics::error_message, root_key},
    domain::{
        diagnostics::{FileError, FileErrorStage},
        duplicates::{DuplicateGroup, DuplicatePreview, DuplicateState},
        inventory::InventoryInput,
        jobs::Job,
    },
    infrastructure::{
        filesystem::duplicate_delete::{self as disk, Evidence, Intent, Step},
        storage::ManagedLink,
    },
};

#[derive(Serialize, Deserialize)]
struct Removal {
    intent: Intent,
    audio: Vec<String>,
    files: Vec<InventoryInput>,
    links: Vec<ManagedLink>,
}

struct DeletionPlan {
    group: DuplicateGroup,
    selection: Selection,
    preview: DuplicatePreview,
    disk_token: String,
    files: Vec<InventoryInput>,
    links: Vec<ManagedLink>,
}

struct Selection {
    selected: Vec<Evidence>,
    kept: Vec<Evidence>,
}

impl Selection {
    fn from_scan(group: &DuplicateGroup, snapshots: &str, paths: &[String]) -> Result<Self> {
        let chosen: BTreeSet<_> = paths.iter().map(String::as_str).collect();
        if chosen.is_empty() || chosen.len() != paths.len() || chosen.len() >= group.files.len() {
            return Err(DuplicateError::InvalidSelection.into());
        }
        // Similarity is not transitive: every deleted copy needs a verified
        // direct match to at least one copy that will survive this choice.
        let mut supported = BTreeSet::new();
        for pair in &group.pairs {
            let left = chosen.contains(pair.left.as_str());
            let right = chosen.contains(pair.right.as_str());
            if left != right {
                supported.insert(if left {
                    pair.left.as_str()
                } else {
                    pair.right.as_str()
                });
            }
        }
        if chosen != supported {
            return Err(DuplicateError::InvalidSelection.into());
        }
        let files: Vec<Evidence> = serde_json::from_str(snapshots)?;
        ensure!(
            files.len() == group.files.len()
                && files
                    .iter()
                    .zip(&group.files)
                    .all(|(ev, f)| ev.path() == f.path),
            "invalid duplicate scan evidence"
        );
        let (selected, kept) = files.into_iter().partition(|f| chosen.contains(f.path()));
        Ok(Self { selected, kept })
    }
}

impl Application {
    async fn open_duplicate_group(
        &self,
        job: &Job,
        id: &str,
    ) -> Result<(String, DuplicateGroup, String)> {
        let key = self.check_duplicate_job(job).await?;
        let (group, evidence) = self
            .store
            .duplicate_group(&job.id, id)
            .await?
            .ok_or(DuplicateError::NotFound)?;
        if group.state != DuplicateState::Open {
            return Err(DuplicateError::Conflict.into());
        }
        Ok((key, group, evidence))
    }

    async fn deletion_plan(&self, job: &Job, id: &str, paths: &[String]) -> Result<DeletionPlan> {
        let (key, group, evidence) = self.open_duplicate_group(job, id).await?;
        let selection = Selection::from_scan(&group, &evidence, paths)?;
        let mut files = Vec::new();
        for file in &group.files {
            if let Some(id) = &file.file_id {
                let current = self
                    .store
                    .inventory_input(&key, id)
                    .await?
                    .filter(|current| current.path == file.path)
                    .ok_or(DuplicateError::Conflict)?;
                if paths.contains(&file.path) {
                    files.push(current);
                }
            }
        }
        let root = self.root.clone();
        let (selection, mut preview) = spawn_blocking(move || -> Result<_> {
            let preview = disk::preview(&root, &selection.selected, &selection.kept)
                .context("prepare duplicate deletion preview")?
                .ok_or(DuplicateError::Conflict)?;
            Ok((selection, preview))
        })
        .await??;
        let mut links = Vec::new();
        for path in &preview.audio {
            links.extend(self.store.managed_links(&key, path).await?);
        }
        links.sort_by(|a, b| a.link_path.cmp(&b.link_path));
        preview.affected_links = links.iter().map(|link| link.link_path.clone()).collect();
        let binding = serde_json::to_vec(&(&key, &job.id, id, &preview.token, &files, &links))?;
        let public = blake3::hash(&binding).to_hex().to_string();
        let disk_token = std::mem::replace(&mut preview.token, public);
        Ok(DeletionPlan {
            group,
            selection,
            preview,
            disk_token,
            files,
            links,
        })
    }

    pub(crate) async fn preview_duplicates(
        &self,
        job: &Job,
        id: &str,
        paths: Vec<String>,
    ) -> Result<DuplicatePreview> {
        let _guard = self.mutation.lock().await;
        Ok(self.deletion_plan(job, id, &paths).await?.preview)
    }

    pub(crate) async fn keep_duplicates(&self, job: &Job, id: &str) -> Result<DuplicateGroup> {
        let _guard = self.mutation.lock().await;
        let (_, mut group, _) = self.open_duplicate_group(job, id).await?;
        group.state = DuplicateState::Kept;
        if !self
            .store
            .begin_duplicate_action(&job.id, id, &group, None)
            .await?
        {
            return Err(DuplicateError::Conflict.into());
        }
        Ok(group)
    }

    pub(crate) async fn delete_duplicates(
        &self,
        job: &Job,
        id: &str,
        paths: Vec<String>,
        token: String,
    ) -> Result<DuplicateGroup> {
        let app = self.clone();
        let job = job.clone();
        let id = id.to_owned();
        // An HTTP disconnect must not release the mutation guard while a
        // blocking filesystem step is still running.
        tokio::spawn(async move {
            let (_, candidates, _) = app.open_duplicate_group(&job, &id).await?;
            let names: Vec<_> = candidates
                .files
                .iter()
                .flat_map(|file| {
                    let lyric = std::path::Path::new(&file.path).with_extension("lrc");
                    [file.path.clone(), lyric.to_string_lossy().into_owned()]
                })
                .collect();
            let scope: Vec<_> = names.iter().map(String::as_str).collect();
            let _lease = app.queue.wait_reserve(&job.id, &id, &scope).await?;
            let _guard = app.mutation.lock().await;
            let DeletionPlan {
                mut group,
                selection,
                preview,
                disk_token,
                files,
                links,
            } = app.deletion_plan(&job, &id, &paths).await?;
            if token != preview.token {
                return Err(DuplicateError::Conflict.into());
            }
            let root = app.root.clone();
            let intent = spawn_blocking(move || {
                disk::prepare(&root, &selection.selected, &selection.kept, &disk_token)
                    .context("recheck confirmed duplicate deletion")
            })
            .await??
            .ok_or(DuplicateError::Conflict)?;
            let removal = Removal {
                intent,
                audio: preview.audio,
                files,
                links,
            };
            group.state = DuplicateState::Deleting;
            if !app
                .store
                .begin_duplicate_action(
                    &job.id,
                    &id,
                    &group,
                    Some(&serde_json::to_string(&removal)?),
                )
                .await?
            {
                return Err(DuplicateError::Conflict.into());
            }
            app.wake.notify_one();
            app.apply_duplicate_removal(&job.id, group, removal).await
        })
        .await?
    }

    async fn apply_duplicate_removal(
        &self,
        job: &str,
        mut group: DuplicateGroup,
        mut removal: Removal,
    ) -> Result<DuplicateGroup> {
        let key = self
            .store
            .root_key(job)
            .await?
            .context("missing duplicate scan root")?;
        let mut check_content = true;
        let previous_diagnostic = loop {
            ensure!(root_key(&self.root)? == key, "duplicate scan root changed");
            let root = self.root.clone();
            let intent = removal.intent;
            let (old, step) = spawn_blocking(move || {
                let step = disk::advance(&root, &intent, check_content);
                (intent, step)
            })
            .await?;
            removal.intent = old;
            let step = match step {
                Ok(step) => step,
                Err(error) => {
                    return self
                        .record_pending_duplicate_removal(job, group, &removal, error)
                        .await;
                }
            };
            match step {
                Step::Checkpoint(next) => {
                    let previous_count = group.deleted.len();
                    let clear_diagnostic = group.diagnostic.take().is_some();
                    let progress = group.deleted != next.deleted_audio();
                    if progress {
                        group.deleted = next.deleted_audio().to_vec();
                    }
                    removal.intent = *next;
                    self.store
                        .save_duplicate_action_observed(
                            job,
                            &group.id,
                            &serde_json::to_string(&removal)?,
                            (progress || clear_diagnostic)
                                .then(|| (&group, &group.deleted[previous_count..])),
                            (&removal.files, &removal.links),
                        )
                        .await?;
                    check_content = false;
                }
                Step::Done => {
                    group.state = DuplicateState::Resolved;
                    group.deleted.clone_from(&removal.audio);
                    break group.diagnostic.take();
                }
                Step::Conflict(reason) => {
                    group.state = DuplicateState::Conflict;
                    group.deleted = removal.intent.deleted_audio().to_vec();
                    let previous = group.diagnostic.take();
                    group.diagnostic = reason.map(|reason| {
                        deletion_diagnostic(&removal.intent, anyhow::anyhow!(reason))
                    });
                    if let Some(diagnostic) = &group.diagnostic {
                        tracing::warn!(%job, group=%group.id, message=%diagnostic.message, "duplicate deletion stopped");
                    }
                    break previous;
                }
                Step::Pending(reason) => {
                    return self
                        .record_pending_duplicate_removal(
                            job,
                            group,
                            &removal,
                            anyhow::anyhow!(reason),
                        )
                        .await;
                }
            }
        };
        if let Err(error) = self
            .store
            .finish_duplicate_action_observed(job, &group, &removal.files, &removal.links)
            .await
        {
            let error = error.context("commit duplicate deletion result");
            group.state = DuplicateState::Deleting;
            group.diagnostic = previous_diagnostic;
            if let Err(save_error) = self
                .record_pending_duplicate_removal(
                    job,
                    group,
                    &removal,
                    anyhow::anyhow!(error_message(&error)),
                )
                .await
            {
                tracing::warn!(%job, message=%error_message(&save_error), "could not store pending duplicate deletion diagnostic");
            }
            return Err(error);
        }
        self.store
            .hydrate_duplicate_group(Some(&key), &mut group)
            .await?;
        Ok(group)
    }

    async fn record_pending_duplicate_removal(
        &self,
        job: &str,
        mut group: DuplicateGroup,
        removal: &Removal,
        error: anyhow::Error,
    ) -> Result<DuplicateGroup> {
        let diagnostic = deletion_diagnostic(&removal.intent, error);
        group.deleted = removal.intent.deleted_audio().to_vec();
        if group.diagnostic.as_ref() != Some(&diagnostic) {
            tracing::warn!(%job, group=%group.id, staging_path=?removal.intent.staging_path(), message=%diagnostic.message, "duplicate deletion pending");
            group.diagnostic = Some(diagnostic);
            self.store
                .save_duplicate_action_observed(
                    job,
                    &group.id,
                    &serde_json::to_string(removal)?,
                    Some((&group, &[])),
                    (&removal.files, &removal.links),
                )
                .await?;
        }
        Ok(group)
    }

    pub(in crate::application) async fn repair_duplicate_actions(&self) -> Result<bool> {
        let mut pending = false;
        let key = root_key(&self.root)?;
        let mut cursor: Option<(String, String)> = None;
        loop {
            // Read the checkpoint under the same guard used by confirmation.
            // A concurrent request may finish or replace it before we acquire the guard.
            let _guard = self.mutation.lock().await;
            let Some((job, id, payload)) = self
                .store
                .next_duplicate_action(&key, cursor.as_ref().map(|(j, g)| (j.as_str(), g.as_str())))
                .await?
            else {
                break;
            };
            let repair: Result<DuplicateGroup> = async {
                let (group, _) = self
                    .store
                    .duplicate_group(&job, &id)
                    .await?
                    .context("missing duplicate group")?;
                self.apply_duplicate_removal(&job, group, serde_json::from_str(&payload)?)
                    .await
            }
            .await;
            match repair {
                Ok(group) => pending |= group.state == DuplicateState::Deleting,
                Err(error) => {
                    pending = true;
                    tracing::warn!(%job, group=%id, message=%error_message(&error), "could not resume duplicate deletion");
                }
            }
            cursor = Some((job, id));
        }
        Ok(pending)
    }
}

fn deletion_diagnostic(intent: &Intent, error: anyhow::Error) -> FileError {
    let error = match intent.current_path() {
        Some(path) => error.context(format!("delete duplicate entry {path:?}")),
        None => error.context("delete duplicate entries"),
    };
    FileError {
        stage: FileErrorStage::Delete,
        message: error_message(&error),
    }
}
