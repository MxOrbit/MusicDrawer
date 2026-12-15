use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::{sync::oneshot, task::spawn_blocking};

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
        audio::is_music,
        filesystem::{
            activity::{self, Scope},
            duplicate_delete::{self as disk, Evidence, Intent, Step},
            links,
        },
        storage::ManagedLink,
    },
};

mod aliases;

use aliases::{AliasWork, removal_proofs};

#[derive(Serialize, Deserialize)]
struct DeleteRequest {
    paths: Vec<String>,
    token: String,
}

#[derive(Serialize, Deserialize)]
struct Removal {
    intent: Intent,
    audio: Vec<String>,
    files: Vec<InventoryInput>,
    // Old actions only recorded registry rows and never authorized unlinking aliases.
    #[serde(default)]
    aliases: Vec<AliasWork>,
    #[serde(default)]
    completion: Option<Completion>,
}

#[derive(Serialize, Deserialize)]
struct Completion {
    state: DuplicateState,
    diagnostic: Option<FileError>,
}

impl Removal {
    fn recover(payload: &str, evidence: &str) -> Result<Self> {
        let mut removal: Self = serde_json::from_str(payload)?;
        removal.intent.restore_keeper_evidence(evidence);
        Ok(removal)
    }
}

struct DeletionPlan {
    group: DuplicateGroup,
    selection: Selection,
    preview: DuplicatePreview,
    disk_token: String,
    files: Vec<InventoryInput>,
    aliases: Vec<AliasWork>,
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
        let members: BTreeSet<_> = group.files.iter().map(|file| file.path.as_str()).collect();
        if !chosen.is_subset(&members) {
            return Err(DuplicateError::InvalidSelection.into());
        }
        let mut supported = BTreeSet::new();
        for pair in &group.pairs {
            let left = chosen.contains(pair.left.as_str());
            let right = chosen.contains(pair.right.as_str());
            if left != right
                && members.contains(pair.left.as_str())
                && members.contains(pair.right.as_str())
            {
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
        let aliases = self.deletion_aliases(&key, &selection, &preview).await?;
        let verified: Vec<&ManagedLink> = aliases.iter().filter_map(AliasWork::verified).collect();
        preview.affected_links = verified.iter().map(|row| row.link_path.clone()).collect();
        let binding = serde_json::to_vec(&(&key, &job.id, id, &preview.token, &files, verified))?;
        let public = blake3::hash(&binding).to_hex().to_string();
        let disk_token = std::mem::replace(&mut preview.token, public);
        Ok(DeletionPlan {
            group,
            selection,
            preview,
            disk_token,
            files,
            aliases,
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
        group.deletion_timed_out = false;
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
        let root = root_key(&self.root)?;
        let plan = {
            let _guard = self.mutation.lock().await;
            self.deletion_plan(job, id, &paths).await?
        };
        ensure!(token == plan.preview.token, DuplicateError::Conflict);
        let mut operands = plan
            .selection
            .selected
            .iter()
            .chain(&plan.selection.kept)
            .flat_map(Evidence::paths)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        operands.extend(plan.preview.affected_links);
        operands.sort_unstable();
        operands.dedup();
        let request = serde_json::to_string(&DeleteRequest { paths, token })?;
        let operation = uuid::Uuid::new_v4().to_string();
        let (sender, reply) = oneshot::channel();
        let app = self.clone();
        let job = job.id.clone();
        let group = id.to_owned();
        // The dispatcher owns the confirmation even if the client disconnects.
        tokio::spawn(async move {
            app.queue
                .delete_replies
                .lock()
                .unwrap()
                .insert(operation.clone(), sender);
            match app
                .store
                .enqueue_deletion(&operation, &root, &job, &group, &operands, &request)
                .await
            {
                Ok(true) => app.wake.notify_one(),
                Ok(false) => app.answer_deletion(&operation, Err(DuplicateError::Conflict.into())),
                Err(error) => app.answer_deletion(&operation, Err(error)),
            }
        });
        reply.await.context("duplicate deletion worker stopped")?
    }

    fn answer_deletion(&self, operation: &str, result: Result<DuplicateGroup>) {
        if let Some(reply) = self.queue.delete_replies.lock().unwrap().remove(operation) {
            let _ = reply.send(result);
        }
    }

    pub(crate) async fn cancel_deletion(&self, operation: &str) -> Result<bool> {
        let cancelled = self.store.cancel_deletion(operation).await?;
        if cancelled {
            self.answer_deletion(operation, Err(DuplicateError::Cancelled.into()));
            self.wake.notify_one();
        }
        Ok(cancelled)
    }

    pub(in crate::application) async fn run_duplicate_request(&self, operation: &str) {
        let result = self.execute_deletion(operation).await;
        self.activity.forget_job(operation);
        if matches!(
            result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<DuplicateError>()),
            Some(DuplicateError::Cancelled | DuplicateError::BusyTimeout)
        ) {
            // These transitions already removed the queue row atomically.
            self.answer_deletion(operation, result);
            return;
        }
        let released = self.store.release_deletion(operation).await;
        self.answer_deletion(operation, result);
        if let Err(error) = &released {
            tracing::warn!(operation, %error, "could not release duplicate queue entry");
        }
        // An unacknowledged mutation retains its place until the repair pass
        // verifies the last checkpoint. It consumes no file or write permit.
        if !matches!(released, Ok(true)) {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    async fn execute_deletion(&self, operation: &str) -> Result<DuplicateGroup> {
        loop {
            let error = match self.claim_and_delete(operation).await {
                Err(error) if error.is::<activity::MoveBusy>() => error,
                result => return result,
            };
            // Another process can take a lock after preview, even between
            // staging and unlink. Let go of the writer and re-open the saved
            // checkpoint on the next turn, including after a process restart.
            let locked = error
                .downcast_ref::<disk::LockedOperands>()
                .context("missing busy deletion operands")?;
            let elapsed = self
                .activity
                .busy_for(operation, operation, &locked.0, Instant::now());
            let limit = self.queue.file_busy_timeout;
            let expired = !limit.is_zero() && elapsed >= limit;
            let Some(payload) = self.store.deletion_checkpoint(operation).await? else {
                if expired {
                    ensure!(
                        self.store.timeout_deletion(operation, None).await?,
                        DuplicateError::Cancelled
                    );
                    return Err(DuplicateError::BusyTimeout.into());
                }
                // A lock may arrive between the admission probe and the
                // final preview. A queue row alone grants no file ownership.
                self.store.requeue_deletion(operation, None).await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            };
            let saved: Removal = serde_json::from_str(&payload)?;
            let root = self.root.clone();
            let intent = saved.intent;
            let (unpublished, intent) =
                spawn_blocking(move || (intent.unpublished(&root), intent)).await?;
            if unpublished? {
                let reset = if expired {
                    self.store
                        .timeout_deletion(operation, Some(&payload))
                        .await?
                } else {
                    self.store
                        .requeue_deletion(operation, Some(&payload))
                        .await?
                };
                if reset {
                    let root = self.root.clone();
                    if let Err(error) =
                        spawn_blocking(move || intent.discard_reservation(&root)).await?
                    {
                        tracing::warn!(operation, %error, "could not remove unused deletion workspace");
                    }
                    if expired {
                        return Err(DuplicateError::BusyTimeout.into());
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn claim_and_delete(&self, operation: &str) -> Result<DuplicateGroup> {
        // The scan itself is historical. Wait on the selected files and
        // keepers under the new operation ID, with its own cancellation point.
        let (names, started) = self
            .store
            .deletion_paths(operation)
            .await?
            .ok_or(DuplicateError::Cancelled)?;
        if !started {
            let root = self.root.clone();
            let paths = names.clone();
            let busy = spawn_blocking(move || {
                let mut busy = BTreeSet::new();
                for path in &paths {
                    // Missing or changed operands are handled by the original
                    // preview validation below, never accepted by this probe.
                    if is_music(path.as_ref())
                        && let Ok(snapshot) = activity::snapshot(&root, Scope::Track(path))
                        && snapshot.unavailable()
                    {
                        busy.extend(snapshot.blockers());
                    }
                }
                busy
            })
            .await?;
            if !busy.is_empty() {
                return Err(
                    anyhow::Error::new(activity::MoveBusy).context(disk::LockedOperands(busy))
                );
            }
        }
        let scope: Vec<_> = names.iter().map(String::as_str).collect();
        let _lease = self
            .queue
            .wait_reserve(operation, operation, &scope)
            .await?;
        let _slot = self.queue.active_slot().await?;
        let _guard = self.mutation.lock().await;
        if !started {
            self.preflight_reserved_aliases(&root_key(&self.root)?, &names)
                .await?;
        }
        let (job_id, group_id, serialized) = self
            .store
            .claim_deletion(operation)
            .await?
            .ok_or(DuplicateError::Cancelled)?;
        let job = self
            .store
            .snapshot(&job_id)
            .await?
            .ok_or(DuplicateError::NotFound)?;
        if let Some(payload) = self.store.deletion_checkpoint(operation).await? {
            let (group, evidence) = self
                .store
                .duplicate_group(&job_id, &group_id)
                .await?
                .ok_or(DuplicateError::NotFound)?;
            return self
                .apply_duplicate_removal(
                    &job_id,
                    group,
                    Removal::recover(&payload, &evidence)?,
                    Some(operation),
                )
                .await;
        }
        self.delete_confirmed(
            &job,
            &group_id,
            serde_json::from_str(&serialized)?,
            operation,
            &names,
        )
        .await
    }

    async fn delete_confirmed(
        &self,
        job: &Job,
        id: &str,
        request: DeleteRequest,
        operation: &str,
        reserved: &[String],
    ) -> Result<DuplicateGroup> {
        let DeleteRequest { paths, token } = request;
        let DeletionPlan {
            mut group,
            selection,
            preview,
            disk_token,
            files,
            aliases,
        } = self.deletion_plan(job, id, &paths).await?;
        ensure!(
            token == preview.token
                && preview
                    .affected_links
                    .iter()
                    .all(|path| reserved.contains(path)),
            DuplicateError::Conflict
        );
        let root = self.root.clone();
        let proofs = removal_proofs(&aliases)?;
        let intent = spawn_blocking(move || {
            let intent = disk::prepare(&root, &selection.selected, &selection.kept, &disk_token)
                .context("recheck confirmed duplicate deletion")?
                .ok_or(DuplicateError::Conflict)?;
            aliases::preflight(&root, &proofs)?;
            Ok::<_, anyhow::Error>(intent)
        })
        .await??;
        self.activity.reset_busy(operation, operation);
        let removal = Removal {
            intent,
            audio: preview.audio,
            files,
            aliases,
            completion: None,
        };
        group.state = DuplicateState::Deleting;
        group.deletion_timed_out = false;
        if !self
            .store
            .begin_duplicate_action(&job.id, id, &group, Some(&serde_json::to_string(&removal)?))
            .await?
        {
            return Err(DuplicateError::Conflict.into());
        }
        self.wake.notify_one();
        self.apply_duplicate_removal(&job.id, group, removal, Some(operation))
            .await
    }

    async fn apply_duplicate_removal(
        &self,
        job: &str,
        mut group: DuplicateGroup,
        mut removal: Removal,
        operation: Option<&str>,
    ) -> Result<DuplicateGroup> {
        let key = self
            .store
            .root_key(job)
            .await?
            .context("missing duplicate scan root")?;
        let mut check_content = true;
        let proofs = std::sync::Arc::new(removal_proofs(&removal.aliases)?);
        while removal.completion.is_none() {
            ensure!(root_key(&self.root)? == key, "duplicate scan root changed");
            let root = self.root.clone();
            let intent = removal.intent;
            let proofs = proofs.clone();
            let (old, step) = spawn_blocking(move || {
                let step = (|| {
                    if !proofs.is_empty() && intent.unpublished(&root)? {
                        aliases::preflight(&root, &proofs)?;
                    }
                    disk::advance(&root, &intent, check_content)
                })();
                (intent, step)
            })
            .await?;
            removal.intent = old;
            let step = match step {
                Ok(step) => step,
                Err(error) if error.is::<activity::MoveBusy>() => {
                    let limit = self.queue.file_busy_timeout;
                    let timer = operation.unwrap_or(job);
                    let input = operation.unwrap_or(&group.id);
                    if !limit.is_zero()
                        && let Some(locked) = error.downcast_ref::<disk::LockedOperands>()
                        && self
                            .activity
                            .busy_for(timer, input, &locked.0, Instant::now())
                            >= limit
                        && removal
                            .intent
                            .stop_for_locked_keeper(locked, operation.is_some())
                    {
                        continue;
                    }
                    return Err(error);
                }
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
                            &removal.files,
                        )
                        .await?;
                    check_content = false;
                }
                Step::Done => {
                    ensure!(
                        removal.intent.deleted_audio() == removal.audio,
                        "incomplete duplicate deletion"
                    );
                    removal.completion = Some(Completion {
                        state: DuplicateState::Resolved,
                        diagnostic: None,
                    });
                }
                Step::Conflict(reason) => {
                    let diagnostic = reason.map(|reason| {
                        deletion_diagnostic(removal.intent.current_path(), anyhow::anyhow!(reason))
                    });
                    if let Some(diagnostic) = &diagnostic {
                        tracing::warn!(%job, group=%group.id, message=%diagnostic.message, "duplicate deletion stopped");
                    }
                    removal.completion = Some(Completion {
                        state: DuplicateState::Conflict,
                        diagnostic,
                    });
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
            if removal.completion.is_some() && !removal.aliases.is_empty() {
                self.store
                    .save_duplicate_action_observed(
                        job,
                        &group.id,
                        &serde_json::to_string(&removal)?,
                        None,
                        &[],
                    )
                    .await?;
            }
        }
        if let Err(error) = self
            .apply_duplicate_aliases(&key, job, &group.id, &mut removal)
            .await
        {
            return self
                .record_pending_duplicate_removal(job, group, &removal, error)
                .await;
        }
        let previous_diagnostic = group.diagnostic.take();
        let completion = removal
            .completion
            .as_ref()
            .expect("physical removal completed");
        group.state = completion.state;
        group.diagnostic.clone_from(&completion.diagnostic);
        group.deleted = removal.intent.deleted_audio().to_vec();
        if let Err(error) = self
            .store
            .finish_duplicate_action_observed(job, &group, &removal.files)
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
        let alias = removal.completion.as_ref().and(removal.aliases.last());
        let path = alias
            .map(AliasWork::path)
            .or_else(|| removal.intent.current_path());
        let diagnostic = deletion_diagnostic(path, error);
        group.deleted = removal.intent.deleted_audio().to_vec();
        if group.diagnostic.as_ref() != Some(&diagnostic) {
            let staging_path =
                alias.map_or_else(|| removal.intent.staging_path(), AliasWork::staging_path);
            tracing::warn!(%job, group=%group.id, ?staging_path, message=%diagnostic.message, "duplicate deletion pending");
            group.diagnostic = Some(diagnostic);
            self.store
                .save_duplicate_action_observed(
                    job,
                    &group.id,
                    &serde_json::to_string(removal)?,
                    Some((&group, &[])),
                    &removal.files,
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
                let (group, evidence) = self
                    .store
                    .duplicate_group(&job, &id)
                    .await?
                    .context("missing duplicate group")?;
                self.apply_duplicate_removal(
                    &job,
                    group,
                    Removal::recover(&payload, &evidence)?,
                    None,
                )
                .await
            }
            .await;
            match repair {
                Ok(group) => {
                    self.activity.reset_busy(&job, &id);
                    pending |= group.state == DuplicateState::Deleting;
                }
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

fn deletion_diagnostic(path: Option<&str>, error: anyhow::Error) -> FileError {
    let error = error.context(path.map_or_else(
        || "delete duplicate entries".into(),
        |path| format!("delete duplicate entry {path:?}"),
    ));
    FileError {
        stage: FileErrorStage::Delete,
        message: error_message(&error),
    }
}
