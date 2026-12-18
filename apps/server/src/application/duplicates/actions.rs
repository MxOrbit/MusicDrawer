use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use task_engine::Verification;
use tokio::{sync::oneshot, task::spawn_blocking};

use super::DuplicateError;
use crate::{
    application::{
        Application,
        diagnostics::error_message,
        now_millis,
        queue::{Deferred, check_shutdown, spawn_publication},
        root_key,
    },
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

const LOCK_RECHECK: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct DuplicateRemovalUncertain(String);

impl std::fmt::Display for DuplicateRemovalUncertain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DuplicateRemovalUncertain {}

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
    aliases: Vec<AliasWork>,
    completion: Option<Completion>,
    review: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Completion {
    state: DuplicateState,
    diagnostic: Option<FileError>,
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
        if !self.store.keep_duplicate_group(&job.id, &group).await? {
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
        self.spawn_background(async move {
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

    pub(in crate::application) fn answer_deletion(
        &self,
        operation: &str,
        result: Result<DuplicateGroup>,
    ) {
        if let Some(reply) = self.queue.delete_replies.lock().unwrap().remove(operation) {
            let _ = reply.send(result);
        }
    }

    pub(crate) async fn cancel_deletion(&self, operation: &str) -> Result<bool> {
        let cancelled = self.store.cancel_deletion(operation).await?;
        if cancelled {
            if let Some(stop) = self.queue.cancellations.lock().unwrap().get(operation) {
                let _ = stop.send(true);
            }
            self.activity.forget_job(operation);
            self.answer_deletion(operation, Err(DuplicateError::Cancelled.into()));
            self.wake.notify_one();
        }
        Ok(cancelled)
    }

    pub(in crate::application) async fn committed_duplicate_request(
        &self,
        operation: &str,
    ) -> Result<Option<DuplicateGroup>> {
        self.store.committed_duplicate_result(operation).await
    }

    pub(in crate::application) async fn verify_duplicate_request(
        &self,
        operation: &str,
    ) -> Result<Verification> {
        let Some(request) = self.store.duplicate_request(operation).await? else {
            return Ok(Verification::Uncertain(
                "The duplicate deletion request or its receipt is missing".into(),
            ));
        };
        if request.checkpoint.is_none() {
            return Ok(match (request.started, request.group.state) {
                (true, DuplicateState::Resolved | DuplicateState::Conflict) => {
                    Verification::Applied
                }
                (false, DuplicateState::Open | DuplicateState::Kept) => Verification::Unchanged,
                (true, DuplicateState::Open) if request.group.deletion_timed_out => {
                    Verification::Unchanged
                }
                _ => {
                    Verification::Uncertain("The duplicate deletion receipt is inconsistent".into())
                }
            });
        }
        Ok(
            match replay_duplicate_removal(
                &request.group,
                request.started,
                request
                    .checkpoint
                    .as_deref()
                    .expect("checked saved checkpoint"),
                &request.root,
                &self.root,
            ) {
                // The journal records each authorization before the filesystem
                // transition, so retry can verify and reconcile that transition.
                Ok(_) => Verification::Unchanged,
                Err(error) => Verification::Uncertain(error_message(&error)),
            },
        )
    }

    pub(in crate::application) async fn run_duplicate_request(
        &self,
        operation: &str,
    ) -> Result<DuplicateGroup> {
        check_shutdown()?;
        let (names, started) = self
            .store
            .deletion_paths(operation)
            .await?
            .ok_or(DuplicateError::Cancelled)?;
        let scope: Vec<_> = names.iter().map(String::as_str).collect();
        let _lease = self.queue.reserve(operation, operation, &scope)?;
        let _slot = self.queue.try_active_slot()?;
        let _guard = self
            .mutation
            .try_lock()
            .map_err(|_| Deferred::new("waiting_for_task", LOCK_RECHECK))?;
        let result = self
            .attempt_duplicate_removal(operation, &names, started)
            .await;
        match result {
            Err(error) if error.is::<activity::MoveBusy>() => {
                let blocked = locked_operands(&error);
                let delay = self.duplicate_lock_delay(operation, &blocked).await?;
                self.wait_for_duplicate_lock(operation, delay, &error).await
            }
            result => result,
        }
    }

    async fn attempt_duplicate_removal(
        &self,
        operation: &str,
        names: &[String],
        started: bool,
    ) -> Result<DuplicateGroup> {
        if !started {
            let root = self.root.clone();
            let paths = names.to_vec();
            let busy = spawn_blocking(move || {
                paths
                    .iter()
                    .filter(|path| is_music(path.as_ref()))
                    .filter_map(|path| activity::snapshot(&root, Scope::Track(path)).ok())
                    .filter(|snapshot| snapshot.unavailable())
                    .flat_map(|snapshot| snapshot.blockers())
                    .collect::<BTreeSet<_>>()
            })
            .await?;
            if !busy.is_empty() {
                return Err(
                    anyhow::Error::new(activity::MoveBusy).context(disk::LockedOperands(busy))
                );
            }
            self.preflight_reserved_aliases(&root_key(&self.root)?, names)
                .await?;
        }
        let request = self
            .store
            .duplicate_request(operation)
            .await?
            .ok_or(DuplicateError::Cancelled)?;
        let mut group = request.group;
        if let Some(payload) = request.checkpoint {
            let removal = replay_duplicate_removal(
                &group,
                request.started,
                &payload,
                &request.root,
                &self.root,
            )?;
            return self
                .apply_duplicate_removal(&request.job, group, removal, operation)
                .await;
        }
        if request.started {
            return match group.state {
                DuplicateState::Resolved | DuplicateState::Conflict => {
                    self.store
                        .hydrate_duplicate_group(&request.root, &mut group)
                        .await?;
                    Ok(group)
                }
                DuplicateState::Open if group.deletion_timed_out => {
                    Err(DuplicateError::BusyTimeout.into())
                }
                _ => Err(DuplicateRemovalUncertain(
                    "The duplicate deletion receipt is inconsistent".into(),
                )
                .into()),
            };
        }
        let job = self
            .store
            .snapshot(&request.job)
            .await?
            .ok_or(DuplicateError::NotFound)?;
        self.delete_confirmed(
            &job,
            &group.id,
            serde_json::from_str(&request.request)?,
            operation,
            names,
        )
        .await
    }

    async fn duplicate_lock_delay(
        &self,
        operation: &str,
        blocked: &BTreeSet<PathBuf>,
    ) -> Result<Option<Duration>> {
        ensure!(
            !blocked.is_empty(),
            "could not identify the locked duplicate deletion operands"
        );
        let now = now_millis()?;
        let started = self
            .store
            .observe_duplicate_wait(operation, blocked, now)
            .await?
            .ok_or(DuplicateError::Cancelled)?;
        self.activity
            .busy_for(operation, operation, blocked, Instant::now());
        let limit = self.queue.file_busy_timeout;
        if limit.is_zero() {
            return Ok(Some(LOCK_RECHECK));
        }
        let elapsed = Duration::from_millis(now.saturating_sub(started).max(0) as u64);
        Ok(limit
            .checked_sub(elapsed)
            .filter(|remaining| !remaining.is_zero())
            .map(|remaining| remaining.min(LOCK_RECHECK)))
    }

    async fn wait_for_duplicate_lock(
        &self,
        operation: &str,
        delay: Option<Duration>,
        error: &anyhow::Error,
    ) -> Result<DuplicateGroup> {
        let request = self
            .store
            .duplicate_request(operation)
            .await?
            .ok_or(DuplicateError::Cancelled)?;
        if let Some(payload) = request.checkpoint {
            let removal = replay_duplicate_removal(
                &request.group,
                request.started,
                &payload,
                &request.root,
                &self.root,
            )?;
            let root = self.root.clone();
            let intent = removal.intent.clone();
            let unpublished = removal.completion.is_none()
                && spawn_blocking(move || intent.unpublished(&root)).await??;
            if unpublished {
                self.clear_unpublished_duplicate_action(operation, Some(&payload), delay.is_none())
                    .await?;
                let root = self.root.clone();
                if let Err(error) =
                    spawn_blocking(move || removal.intent.discard_reservation(&root)).await?
                {
                    tracing::warn!(operation, %error, "could not remove unused deletion workspace");
                }
            } else if delay.is_none() {
                return self
                    .record_uncertain_duplicate_removal(
                        operation,
                        &request.job,
                        request.group,
                        removal,
                        format!(
                            "Timed out with an unresolved deletion checkpoint. {}",
                            error_message(error)
                        ),
                    )
                    .await;
            }
        } else if delay.is_none() {
            self.clear_unpublished_duplicate_action(operation, None, true)
                .await?;
        }
        match delay {
            Some(delay) => Err(Deferred::new("file_busy", delay).into()),
            None => Err(DuplicateError::BusyTimeout.into()),
        }
    }

    async fn clear_unpublished_duplicate_action(
        &self,
        operation: &str,
        checkpoint: Option<&str>,
        timed_out: bool,
    ) -> Result<()> {
        if !self
            .store
            .clear_unpublished_duplicate_action(operation, checkpoint, timed_out)
            .await?
        {
            return Err(self.inactive_duplicate_request(operation).await?);
        }
        Ok(())
    }

    async fn inactive_duplicate_request(&self, operation: &str) -> Result<anyhow::Error> {
        Ok(if self.store.deletion_paths(operation).await?.is_some() {
            DuplicateError::Conflict.into()
        } else {
            DuplicateError::Cancelled.into()
        })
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
        let intent = spawn_publication(move || {
            check_shutdown()?;
            let intent = disk::prepare(&root, &selection.selected, &selection.kept, &disk_token)
                .context("recheck confirmed duplicate deletion")?
                .ok_or(DuplicateError::Conflict)?;
            aliases::preflight(&root, &proofs)?;
            Ok::<_, anyhow::Error>(intent)
        })
        .await??;
        let removal = Removal {
            intent,
            audio: preview.audio,
            files,
            aliases,
            completion: None,
            review: None,
        };
        group.state = DuplicateState::Deleting;
        group.deletion_timed_out = false;
        if !self
            .store
            .begin_duplicate_deletion(
                operation,
                &job.id,
                &group,
                &serde_json::to_string(&removal)?,
            )
            .await?
        {
            return Err(self.inactive_duplicate_request(operation).await?);
        }
        self.wake.notify_one();
        self.apply_duplicate_removal(&job.id, group, removal, operation)
            .await
    }

    async fn apply_duplicate_removal(
        &self,
        job: &str,
        mut group: DuplicateGroup,
        mut removal: Removal,
        operation: &str,
    ) -> Result<DuplicateGroup> {
        let key = self
            .store
            .root_key(job)
            .await?
            .context("missing duplicate scan root")?;
        ensure!(root_key(&self.root)? == key, "duplicate scan root changed");
        let mut check_content = true;
        let mut restoring_locked_keeper = false;
        let proofs = std::sync::Arc::new(removal_proofs(&removal.aliases)?);
        while removal.completion.is_none() {
            check_shutdown()?;
            ensure!(root_key(&self.root)? == key, "duplicate scan root changed");
            let root = self.root.clone();
            let intent = removal.intent;
            let proofs = proofs.clone();
            let (old, step) = spawn_publication(self.activity.recording(move || {
                let step = (|| {
                    check_shutdown()?;
                    if !proofs.is_empty() && intent.unpublished(&root)? {
                        aliases::preflight(&root, &proofs)?;
                    }
                    disk::advance_group(&root, &intent, check_content)
                })();
                (intent, step)
            }))
            .await?;
            removal.intent = old;
            let step = match step {
                Ok(step) => step,
                Err(error) if error.is::<activity::MoveBusy>() => {
                    let locked = disk::LockedOperands(locked_operands(&error));
                    let delay = self.duplicate_lock_delay(operation, &locked.0).await?;
                    if delay.is_none()
                        && !restoring_locked_keeper
                        && removal.intent.stop_for_locked_keeper(&locked)
                    {
                        self.store
                            .save_duplicate_action(
                                operation,
                                job,
                                &group.id,
                                &serde_json::to_string(&removal)?,
                                None,
                                &[],
                            )
                            .await?;
                        restoring_locked_keeper = true;
                        continue;
                    }
                    return self.wait_for_duplicate_lock(operation, delay, &error).await;
                }
                Err(error) if error.is::<crate::application::queue::Stopping>() => {
                    return Err(error);
                }
                Err(error) => return Err(deletion_error(removal.intent.current_path(), error)),
            };
            match step {
                Step::Checkpoint(next) => {
                    let previous_count = group.deleted.len();
                    let clear_diagnostic = group.diagnostic.take().is_some();
                    ensure!(
                        next.deleted_audio().starts_with(&group.deleted),
                        "duplicate removal checkpoint lost confirmed effects"
                    );
                    let progress = group.deleted != next.deleted_audio();
                    if progress {
                        group.deleted = next.deleted_audio().to_vec();
                    }
                    removal.intent = *next;
                    self.store
                        .save_duplicate_action(
                            operation,
                            job,
                            &group.id,
                            &serde_json::to_string(&removal)?,
                            (progress || clear_diagnostic)
                                .then(|| (&group, &group.deleted[previous_count..])),
                            &removal.files,
                        )
                        .await?;
                    if progress {
                        self.activity.reset_busy(operation, operation);
                    }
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
                        .record_uncertain_duplicate_removal(operation, job, group, removal, reason)
                        .await;
                }
            }
            if removal.completion.is_some() {
                self.store
                    .save_duplicate_action(
                        operation,
                        job,
                        &group.id,
                        &serde_json::to_string(&removal)?,
                        None,
                        &[],
                    )
                    .await?;
            }
        }
        self.apply_duplicate_aliases(&key, operation, job, &group.id, &mut removal)
            .await?;
        let completion = removal
            .completion
            .as_ref()
            .expect("physical removal completed");
        group.state = completion.state;
        group.diagnostic.clone_from(&completion.diagnostic);
        group.deleted = removal.intent.deleted_audio().to_vec();
        self.store
            .finish_duplicate_action(operation, job, &group, &removal.files)
            .await
            .map_err(|error| {
                deletion_error(
                    removal.intent.current_path(),
                    error.context("commit duplicate deletion result"),
                )
            })?;
        self.store.hydrate_duplicate_group(&key, &mut group).await?;
        Ok(group)
    }

    async fn record_uncertain_duplicate_removal(
        &self,
        operation: &str,
        job: &str,
        mut group: DuplicateGroup,
        mut removal: Removal,
        reason: String,
    ) -> Result<DuplicateGroup> {
        let alias = removal.completion.as_ref().and(removal.aliases.last());
        let path = alias
            .map(AliasWork::path)
            .or_else(|| removal.intent.current_path());
        let diagnostic = deletion_diagnostic(path, anyhow::anyhow!(reason));
        let staging_path =
            alias.map_or_else(|| removal.intent.staging_path(), AliasWork::staging_path);
        tracing::warn!(%job, group=%group.id, ?staging_path, message=%diagnostic.message, "duplicate deletion requires review");
        removal.review = Some(diagnostic.message.clone());
        group.diagnostic = Some(diagnostic.clone());
        self.store
            .save_duplicate_action(
                operation,
                job,
                &group.id,
                &serde_json::to_string(&removal)?,
                Some((&group, &[])),
                &[],
            )
            .await?;
        Err(DuplicateRemovalUncertain(diagnostic.message).into())
    }
}

fn replay_duplicate_removal(
    group: &DuplicateGroup,
    started: bool,
    checkpoint: &str,
    expected_root: &str,
    root: &Path,
) -> Result<Removal> {
    let removal: Removal = serde_json::from_str(checkpoint)
        .context("Could not read the duplicate deletion checkpoint")?;
    ensure!(
        started
            && group.state == DuplicateState::Deleting
            && group.deleted == removal.intent.deleted_audio(),
        "The duplicate deletion checkpoint disagrees with its published result"
    );
    ensure!(
        root_key(root)? == expected_root,
        "The duplicate scan root changed"
    );
    if let Some(reason) = removal.review {
        return Err(DuplicateRemovalUncertain(reason).into());
    }
    Ok(removal)
}

fn locked_operands(error: &anyhow::Error) -> BTreeSet<PathBuf> {
    match error.downcast_ref::<disk::LockedOperands>() {
        Some(locked) => locked.0.clone(),
        None => activity::busy_path(error)
            .map(PathBuf::from)
            .into_iter()
            .collect(),
    }
}

fn deletion_diagnostic(path: Option<&str>, error: anyhow::Error) -> FileError {
    FileError {
        stage: FileErrorStage::Delete,
        message: error_message(&deletion_error(path, error)),
    }
}

fn deletion_error(path: Option<&str>, error: anyhow::Error) -> anyhow::Error {
    error.context(path.map_or_else(
        || "delete duplicate entries".into(),
        |path| format!("delete duplicate entry {path:?}"),
    ))
}
