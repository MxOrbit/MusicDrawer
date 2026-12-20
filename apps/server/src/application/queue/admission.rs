use super::{Application, JobStatus, Result, WorkWaitReason, WorkWaiting};
use crate::{
    domain::admission::{QueueBlocker, QueueNode, QueueStep, Scope},
    domain::jobs::JobKind,
    infrastructure::{monitor::is_staging_path, storage::AdmissionEntry},
};
use std::collections::HashMap;

#[derive(Debug)]
pub(in crate::application) struct RecoveryConflict {
    pub(in crate::application) owner: String,
    source: String,
    pub(in crate::application) path: String,
}

impl std::fmt::Display for RecoveryConflict {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "Unresolved file changes at {:?} from task {}",
            self.path, self.owner
        )
    }
}

impl std::error::Error for RecoveryConflict {}

fn visible_recovery_conflict(scope: &Scope, prior: &Scope) -> Option<(String, String)> {
    let first = scope.recovery_conflict(prior)?;
    if !is_staging_path(&first.1) {
        return Some(first);
    }
    prior
        .file_paths()
        .filter(|path| !is_staging_path(path))
        .find_map(|path| {
            let mut visible = Scope::cleanup_targets();
            visible.add_cleanup_path(path, true);
            scope.recovery_conflict(&visible)
        })
        .or(Some(first))
}

struct RecoveryClaim<'a> {
    root: &'a str,
    owner: &'a str,
    task: &'a str,
    scope: Scope,
}

fn recovery_claims(entries: &[AdmissionEntry]) -> Vec<RecoveryClaim<'_>> {
    let mut claims = Vec::new();
    for entry in entries {
        let owner = entry
            .deletion
            .as_deref()
            .or(entry.cleanup_operation.as_deref())
            .unwrap_or(&entry.job.id);
        if entry.job.kind == JobKind::Workflow {
            claims.extend(
                entry
                    .steps
                    .iter()
                    .filter(|step| step.needs_review)
                    .map(|step| RecoveryClaim {
                        root: &entry.root_key,
                        owner,
                        task: &step.id,
                        scope: step.scope.clone(),
                    }),
            );
        } else if entry.job.status.is_terminal() {
            claims.push(RecoveryClaim {
                root: &entry.root_key,
                owner,
                task: owner,
                scope: entry.scope(),
            });
        }
    }
    claims
}

impl Application {
    /// Resolve the scope of the claimed step. Terminal work contributes file
    /// protection, never an execution prerequisite.
    pub(in crate::application) async fn recovery_scopes(
        &self,
        id: &str,
    ) -> Result<Vec<(RecoveryConflict, Scope)>> {
        let entries = self.store.admission_queue().await?;
        let Some((root, scope)) = entries.iter().find_map(|entry| {
            if let Some(step) = entry.steps.iter().find(|step| step.id == id) {
                return Some((&entry.root_key, step.scope.clone()));
            }
            let owner = entry
                .deletion
                .as_ref()
                .or(entry.cleanup_operation.as_ref())
                .unwrap_or(&entry.job.id);
            (owner == id).then(|| (&entry.root_key, entry.scope()))
        }) else {
            return Ok(Vec::new());
        };
        Ok(recovery_claims(&entries)
            .into_iter()
            .filter(|claim| claim.root == root && claim.task != id)
            .filter_map(|claim| {
                let (_, path) = visible_recovery_conflict(&scope, &claim.scope)?;
                let conflict = RecoveryConflict {
                    owner: claim.owner.to_owned(),
                    source: claim.task.to_owned(),
                    path,
                };
                Some((conflict, claim.scope))
            })
            .collect())
    }

    pub(in crate::application) async fn legacy_workflow_recovery_step(
        &self,
        root: &str,
        run: &str,
        path: &str,
    ) -> Result<Option<String>> {
        let entries = self.store.admission_queue().await?;
        let mut scope = Scope::cleanup_targets();
        scope.add_cleanup_path(path, true);
        let mut steps = recovery_claims(&entries).into_iter().filter(|claim| {
            claim.root == root
                && claim.owner == run
                && claim.task != run
                && scope.recovery_conflict(&claim.scope).is_some()
        });
        let step = steps.next().filter(|_| steps.next().is_none());
        Ok(step.map(|claim| claim.task.to_owned()))
    }

    pub(in crate::application) async fn report_protected_paths(
        &self,
        job_id: &str,
        directory: &str,
        recovery: &[(RecoveryConflict, Scope)],
    ) -> Result<()> {
        use crate::{domain::diagnostics::FileErrorStage, domain::jobs::JobItem};
        let directory = crate::domain::admission::normalized_path(directory);
        let mut items = std::collections::BTreeMap::<_, JobItem>::new();
        for (conflict, scope) in recovery {
            for path in scope.file_paths() {
                let normalized = crate::domain::admission::normalized_path(path);
                if !is_staging_path(path)
                    && (normalized.starts_with(&directory) || directory.starts_with(&normalized))
                {
                    use crate::domain::diagnostics::FileError;
                    let issue = RecoveryConflict {
                        owner: conflict.owner.clone(),
                        source: conflict.source.clone(),
                        path: path.to_owned(),
                    };
                    let item = items.entry(path).or_insert_with(|| {
                        JobItem::failed(path.to_owned(), "recovery_unavailable")
                    });
                    let details = item.details.get_or_insert_with(Box::default);
                    if !details.recovery_sources.contains(&issue.source) {
                        details.file_errors.push(FileError {
                            stage: FileErrorStage::Verify,
                            message: issue.to_string(),
                        });
                        details.recovery_sources.push(issue.source);
                    }
                }
            }
        }
        for item in items.values() {
            self.store.put_item(job_id, item).await?;
        }
        Ok(())
    }

    pub(in crate::application) async fn check_recovery_conflict(&self, id: &str) -> Result<()> {
        if let Some((conflict, _)) = self.recovery_scopes(id).await?.into_iter().next() {
            return Err(conflict.into());
        }
        Ok(())
    }

    /// There is a single dispatcher per application. Every comparison includes
    /// earlier queued tasks, even ones that have not collected their inputs yet.
    pub(super) async fn admission_plan(&self) -> Result<Vec<QueueNode>> {
        let entries = self.store.admission_queue().await?;
        Ok(plan(entries))
    }

    pub(crate) async fn queue_snapshot(&self) -> Result<Vec<QueueNode>> {
        let mut nodes = self.admission_plan().await?;
        let mut running = HashMap::new();
        for node in &mut nodes {
            if node.deletion {
                node.file_waiting = self.activity.deletion_wait_count(&node.id);
                if let Some(wait) = self.queue.other_job_wait(&node.id) {
                    node.work_waiting.push(wait);
                }
                continue;
            }
            let id = match node.active_step_id.as_deref() {
                Some(id) => id,
                None if node.kind == JobKind::Workflow => continue,
                None => &node.id,
            };
            let status = node.active_step_status.unwrap_or(node.status);
            let kind = node.step.as_ref().map_or(node.kind, |step| step.kind);
            node.stages = self.stages(id, kind, status, node.processed, None).await?;
            if status != JobStatus::Running {
                continue;
            }
            if matches!(kind, JobKind::CleanupScan | JobKind::LibraryDelete) {
                node.file_waiting = self.activity.observed_wait_count(id);
            }
            if node.cleanup_operation {
                continue;
            }
            node.provider_waiting = self.telemetry.provider_waits(id);
            if let Some(wait) = self.queue.other_job_wait(id) {
                node.work_waiting.push(wait);
            }
            running.insert(id.to_owned(), node);
        }
        if !running.is_empty() {
            for (id, reason, count) in self.store.queue_waits().await? {
                let Some(node) = running.get_mut(&id) else {
                    continue;
                };
                let reason = match reason.as_str() {
                    "file_busy" => {
                        node.file_waiting = count;
                        continue;
                    }
                    "write_grace" => WorkWaitReason::WriteGrace,
                    "reconciling" => WorkWaitReason::Reconciling,
                    _ => continue,
                };
                node.work_waiting.push(WorkWaiting {
                    reason,
                    count,
                    paths: Vec::new(),
                });
            }
        }
        for node in &mut nodes {
            if let Some(status) = self
                .projected_run_status(&node.id, node.active_step_id.as_deref(), &node.stages)
                .await?
            {
                node.run_status = status;
            }
            if node.status.is_terminal() {
                node.run_status.reminders.needs_review =
                    node.run_status.reminders.needs_review.max(1);
            }
        }
        Ok(nodes)
    }
}

fn plan(entries: Vec<AdmissionEntry>) -> Vec<QueueNode> {
    let mut nodes = Vec::with_capacity(entries.len());
    let recovery = recovery_claims(&entries);
    let mut predecessors = Vec::<(_, String, JobKind, Vec<Scope>)>::with_capacity(entries.len());
    for entry in &entries {
        let active_step = entry.steps.first();
        let step = active_step.map(|step| QueueStep {
            ordinal: step.ordinal,
            total: step.total,
            kind: step.kind,
        });
        let active_step_id = active_step.map(|step| step.id.clone());
        let active_step_status = active_step.map(|step| step.status);
        let processed = active_step.map_or_else(|| entry.job.processed(), |step| step.processed);
        let scopes = if entry.job.kind == JobKind::Workflow {
            entry
                .steps
                .iter()
                .filter(|step| !step.status.is_terminal())
                .map(|step| step.scope.clone())
                .collect()
        } else {
            vec![entry.scope()]
        };
        let job = &entry.job;
        let deletion = entry.deletion.is_some();
        let cleanup_operation = entry.cleanup_operation.is_some();
        let id = entry
            .deletion
            .clone()
            .or_else(|| entry.cleanup_operation.clone())
            .unwrap_or_else(|| job.id.clone());
        let mut blockers = Vec::new();
        if job.status == JobStatus::Queued {
            for (other_root, other_id, earlier_kind, earlier) in &predecessors {
                // Library deletion coordinates with standalone taggers at the
                // target, including while a directory job is still running.
                if job.kind == JobKind::LibraryDelete && *earlier_kind == JobKind::Tag {
                    continue;
                }
                if *other_root != entry.root_key {
                    continue;
                }
                if let Some((path, blocking_path)) = scope_conflict(&scopes, earlier) {
                    blockers.push(QueueBlocker {
                        id: other_id.clone(),
                        path,
                        blocking_path,
                    });
                }
            }
        }
        let mut recovery_conflicts = Vec::new();
        if !job.status.is_terminal() {
            for claim in &recovery {
                if claim.root != entry.root_key {
                    continue;
                }
                if let Some((path, blocking_path)) = scopes
                    .iter()
                    .find_map(|scope| visible_recovery_conflict(scope, &claim.scope))
                {
                    recovery_conflicts.push(QueueBlocker {
                        id: claim.owner.to_owned(),
                        path,
                        blocking_path,
                    });
                }
            }
            predecessors.push((entry.root_key.as_str(), id.clone(), job.kind, scopes));
        }
        let listener = job
            .origin
            .as_ref()
            .filter(|origin| origin.trigger.is_listener());
        nodes.push(QueueNode {
            position: entry.position,
            id,
            job_id: job.id.clone(),
            listener_source_id: listener.map(|origin| origin.source_id.clone()),
            listener_directory: listener.map(|_| job.directory.clone()),
            kind: job.kind,
            run_status: job.status.into(),
            status: job.status,
            stages: Vec::new(),
            step,
            active_step_id,
            active_step_status,
            processed,
            deletion,
            cleanup_operation,
            blockers,
            recovery_conflicts,
            provider_waiting: Vec::new(),
            file_waiting: 0,
            work_waiting: Vec::new(),
        });
    }
    nodes
}

fn scope_conflict(current: &[Scope], earlier: &[Scope]) -> Option<(String, String)> {
    current
        .iter()
        .find_map(|scope| earlier.iter().find_map(|previous| scope.conflict(previous)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            inventory::{InventoryObservation, ObservationChange},
            jobs::{Job, JobKind, JobPhase, TagSelection, WorkflowStep},
            media::Media,
            sources::FileScope,
        },
        infrastructure::{
            providers::Providers,
            storage::{AlbumDirectory, ManagedLink, Store},
        },
    };

    #[tokio::test]
    async fn terminal_file_intents_protect_only_their_operands() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "music";
        let mut old = queued(JobKind::ArchiveMusic, String::new())?;
        old.archive_music = Some(crate::domain::organization::MusicArchiveOptions::default());
        store.create_scoped(&old, root).await?;
        store
            .save_intent(&old.id, "Source/track.flac", "{}")
            .await?;
        store
            .mark_file_inventory_scope(
                &old.id,
                "Source/track.flac",
                "Source/track.flac",
                "Target/track.flac",
            )
            .await?;
        store.set_status(&old.id, JobStatus::Failed, None).await?;
        for directory in ["Source", "Target", "Unrelated"] {
            store
                .create_scoped(&queued(JobKind::Tag, directory.into())?, root)
                .await?;
        }

        let entries = store.admission_queue().await?;
        let queue = plan(entries);
        assert_eq!(queue.len(), 4);
        assert!(queue.iter().all(|node| node.blockers.is_empty()));
        for node in &queue[1..3] {
            assert_eq!(node.recovery_conflicts[0].id, old.id);
        }
        assert_eq!(
            queue[1].recovery_conflicts[0].blocking_path,
            "Source/track.flac"
        );
        assert_eq!(
            queue[2].recovery_conflicts[0].blocking_path,
            "Target/track.flac"
        );
        assert!(queue[3].recovery_conflicts.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn event_scope_pending_scan_claims_only_direct_files_and_their_aliases() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let job = |kind| -> Result<Job> {
            Ok(queued(kind, "Inbox".into())?.with_file_event(FileScope::Folder, &["Inbox/A"]))
        };
        let run = job(JobKind::Workflow)?;
        let mut tag = job(JobKind::Tag)?;
        tag.selection = Some(TagSelection::Paths { paths: Vec::new() });
        let steps = [
            WorkflowStep {
                key: "scan".into(),
                job: job(JobKind::Scan)?,
                files: None,
            },
            WorkflowStep {
                key: "tag".into(),
                job: tag,
                files: None,
            },
        ];
        store.create_workflow(&run, "root", &steps).await?;
        for (target, alias) in [("Inbox/A/a.wav", "A"), ("Inbox/A/Sub/b.wav", "B")] {
            assert!(
                store
                    .save_managed_link(
                        "root",
                        &ManagedLink {
                            target_path: target.into(),
                            link_path: format!("Aliases/{alias}/song.wav"),
                            receipt: "receipt".into(),
                        },
                        None
                    )
                    .await?
            );
        }
        for directory in [
            "Inbox/A",
            "Inbox/A/Sub",
            "Inbox/AB",
            "Aliases/A",
            "Aliases/B",
        ] {
            store
                .create_scoped(&queued(JobKind::Scan, directory.into())?, "root")
                .await?;
        }
        let nodes = plan(store.admission_queue().await?);
        assert_eq!(nodes[0].listener_source_id.as_deref(), Some("library"));
        assert_eq!(nodes[1].blockers[0].id, run.id);
        assert_eq!(nodes[4].blockers[0].id, run.id);
        for index in [2, 3, 5] {
            assert!(nodes[index].blockers.is_empty(), "{index}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn workflow_keeps_fifo_claims_until_its_last_use_of_each_scope() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "music";
        let older_inbox = queued(JobKind::Tag, "Inbox".into())?;
        let older_library = queued(JobKind::Tag, "Library".into())?;
        store.create_scoped(&older_inbox, root).await?;
        store.create_scoped(&older_library, root).await?;

        let run = queued(JobKind::Workflow, String::new())?;
        let mut archive = queued(JobKind::ArchiveMusic, "Inbox".into())?;
        archive.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"destination":"Library"}}"#,
        )?);
        let mut cleanup = queued(JobKind::CleanupScan, "Inbox".into())?;
        cleanup.cleanup_scan = Some(serde_json::from_str(
            r#"{"auto_clean":["system_clutter"]}"#,
        )?);
        let steps = [
            WorkflowStep {
                key: "scan".into(),
                job: queued(JobKind::Scan, "ReadOnly".into())?,
                files: None,
            },
            WorkflowStep {
                key: "tag".into(),
                job: queued(JobKind::Tag, "Inbox".into())?,
                files: None,
            },
            WorkflowStep {
                key: "archive".into(),
                job: archive,
                files: None,
            },
            WorkflowStep {
                key: "cleanup".into(),
                job: cleanup,
                files: None,
            },
        ];
        store.create_workflow(&run, root, &steps).await?;
        for directory in ["Library", "ReadOnly", "Unrelated", "Inbox"] {
            store
                .create_scoped(&queued(JobKind::Scan, directory.into())?, root)
                .await?;
        }

        let nodes = plan(store.admission_queue().await?);
        assert_eq!(nodes.len(), 7);
        assert_eq!(nodes[2].id, run.id);
        assert_eq!(nodes[2].active_step_id.as_ref(), Some(&steps[0].job.id));
        assert_eq!(nodes[2].blockers.len(), 2);
        assert_eq!(nodes[2].blockers[0].id, older_inbox.id);
        assert_eq!(nodes[2].blockers[1].id, older_library.id);
        assert_eq!(nodes[3].blockers.len(), 2);
        assert_eq!(nodes[3].blockers[0].id, older_library.id);
        assert_eq!(nodes[3].blockers[1].id, run.id);
        assert_eq!(nodes[3].blockers[1].blocking_path, "Library");
        assert!(nodes[4].blockers.is_empty());
        assert!(nodes[5].blockers.is_empty());

        store
            .set_status(&older_inbox.id, JobStatus::Cancelled, None)
            .await?;
        store
            .set_status(&older_library.id, JobStatus::Completed, None)
            .await?;
        assert!(store.claim_dispatch(&run.id, nodes[2].position).await?);
        for (step, status) in steps.iter().zip([JobStatus::Cancelled, JobStatus::Failed]) {
            let claimed = store.claim_workflow_step(&run.id).await?.unwrap();
            assert_eq!(claimed.id, step.job.id);
            store.set_status(&claimed.id, status, None).await?;
        }
        let archive = store.claim_workflow_step(&run.id).await?.unwrap();
        assert_eq!(archive.id, steps[2].job.id);
        let nodes = plan(store.admission_queue().await?);
        assert_eq!(nodes[0].active_step_status, Some(JobStatus::Running));
        assert_eq!(nodes[0].step.as_ref().unwrap().ordinal, 3);
        assert_eq!(nodes[1].blockers[0].id, run.id);

        store
            .set_status(&archive.id, JobStatus::Completed, None)
            .await?;
        let nodes = plan(store.admission_queue().await?);
        let current = nodes[0].step.as_ref().unwrap();
        assert_eq!(
            (current.ordinal, current.total, current.kind),
            (4, 4, JobKind::CleanupScan)
        );
        assert_eq!(nodes[0].status, JobStatus::Running);
        assert_eq!(nodes[0].active_step_status, Some(JobStatus::Queued));
        assert_eq!(nodes[0].active_step_id.as_ref(), Some(&steps[3].job.id));
        assert!(nodes[1].blockers.is_empty());
        assert_eq!(nodes[4].blockers[0].id, run.id);

        let cleanup = store.claim_workflow_step(&run.id).await?.unwrap();
        assert_eq!(cleanup.id, steps[3].job.id);
        store
            .set_status(&cleanup.id, JobStatus::Interrupted, None)
            .await?;
        let nodes = plan(store.admission_queue().await?);
        assert_eq!(nodes[0].active_step_status, Some(JobStatus::Interrupted));
        assert!(nodes[4].blockers.is_empty());
        assert!(nodes[4].recovery_conflicts.is_empty());
        store
            .set_status(&run.id, JobStatus::Interrupted, None)
            .await?;
        assert!(plan(store.admission_queue().await?)[3].blockers.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn workflow_snapshot_uses_the_running_child_for_progress_and_waits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut app = Application::start(
            root.path().to_owned(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        );
        app.queue.wait_ready().await;
        app.store = Store::connect("sqlite::memory:").await?;
        let run = queued(JobKind::Workflow, String::new())?;
        let steps = [
            WorkflowStep {
                key: "first".into(),
                job: queued(JobKind::Tag, "Inbox".into())?,
                files: None,
            },
            WorkflowStep {
                key: "second".into(),
                job: queued(JobKind::Scan, "Inbox".into())?,
                files: None,
            },
        ];
        app.store.create_workflow(&run, "music", &steps).await?;
        let position = app.store.admission_queue().await?[0].position;
        assert!(app.store.claim_dispatch(&run.id, position).await?);
        let child = app.store.claim_workflow_step(&run.id).await?.unwrap();
        app.telemetry
            .set_progress(&run.id, JobPhase::Finalizing, None, None);
        app.telemetry
            .set_progress(&child.id, JobPhase::Enumerating, Some(16), None);
        app.store
            .begin_file_wait(&child.id, "Inbox/a.flac", 1)
            .await?;
        app.store
            .begin_file_wait(&child.id, "Inbox/b.flac", 1)
            .await?;
        app.store
            .begin_file_wait(&run.id, "Inbox/c.flac", 1)
            .await?;

        let nodes = app.queue_snapshot().await?;
        assert_eq!(nodes.len(), 1);
        let node = &nodes[0];
        assert_eq!(node.id, run.id);
        assert_eq!(node.active_step_id.as_ref(), Some(&child.id));
        let progress = &node.stages[0];
        assert_eq!(
            (progress.phase, progress.completed, progress.total),
            (JobPhase::Enumerating, Some(16), None)
        );
        assert_eq!(node.file_waiting, 2);
        let json = serde_json::to_value(node)?;
        assert_eq!(
            json["step"],
            serde_json::json!({"ordinal": 1, "total": 2, "kind": "tag"})
        );
        assert!(json.get("active_step_id").is_none());
        assert!(json.get("active_step_status").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn selected_moves_reserve_registered_disc_sheets_after_relocation() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "music";
        let album = AlbumDirectory {
            destination: "Albums".into(),
            directory: "Albums/Box".into(),
            normalized_path: "albums/box".into(),
            release_key: "release".into(),
            normalized_title: Some("box".into()),
            revision: "verified".into(),
            evidence: Some(r#"{"discs":["Part1","Set/Part2"]}"#.into()),
        };
        assert!(store.confirm_album_directory(root, &album, &[]).await?);
        let selected = |path: &str| -> Result<Job> {
            let mut job = queued(JobKind::ArchiveMusic, String::new())?;
            job.archive_music = Some(serde_json::from_str(
                r#"{"albums":{"filename_template":"{title}"}}"#,
            )?);
            job.selection = Some(TagSelection::Paths {
                paths: vec![path.to_owned()],
            });
            Ok(job)
        };
        let first = selected("Albums/Box/Part1/a.wav")?;
        let moved = "Albums/Box/Set/Part2/b.wav";
        let original = "Inbox/b.wav";
        let second = selected(original)?;
        store.create_scoped(&first, root).await?;
        store
            .observe_file(
                root,
                &InventoryObservation {
                    path: original.into(),
                    expected: None,
                    change: ObservationChange::Read {
                        identity: "physical".into(),
                        version: "v1".into(),
                        media: Media::default(),
                    },
                },
            )
            .await?;
        let prior = store.inventory_path(root, original).await?.unwrap();
        store
            .create_inventory_job(&second, root, std::slice::from_ref(&prior.id))
            .await?;
        store
            .observe_file(
                root,
                &InventoryObservation {
                    path: moved.into(),
                    expected: None,
                    change: ObservationChange::Move {
                        source: original.into(),
                        prior,
                        identity: "physical".into(),
                        version: "v2".into(),
                        media: Media::default(),
                    },
                },
            )
            .await?;
        assert!(
            store
                .save_managed_link(
                    root,
                    &ManagedLink {
                        target_path: moved.into(),
                        link_path: "Links/b.wav".into(),
                        receipt: "receipt".into(),
                    },
                    None
                )
                .await?
        );
        store
            .create_scoped(&selected("Albums/Boxed/Part1/c.wav")?, root)
            .await?;
        store
            .create_scoped(&queued(JobKind::Scan, "Links".into())?, root)
            .await?;
        let queue = plan(store.admission_queue().await?);
        assert!(queue[0].blockers.is_empty());
        assert_eq!(queue[1].blockers.len(), 1);
        assert_eq!(queue[1].blockers[0].id, first.id);
        assert_eq!(queue[1].blockers[0].path, "Albums/Box");
        assert!(queue[2].blockers.is_empty());
        assert_eq!(queue[3].blockers.len(), 1);
        assert_eq!(queue[3].blockers[0].id, second.id);
        assert!(
            store
                .save_job_sidecars(&first.id, &album.directory, "{}")
                .await?
        );
        assert!(store.release_album_directory(root, &album).await?);
        let queue = plan(store.admission_queue().await?);
        assert_eq!(queue[1].blockers[0].id, first.id);
        Ok(())
    }

    #[tokio::test]
    async fn active_tag_and_bulk_refinement_reserve_audio_aliases_but_single_edit_does_not()
    -> Result<()> {
        for (kind, single_edit) in [
            (JobKind::Tag, false),
            (JobKind::Refine, false),
            (JobKind::Refine, true),
        ] {
            let store = Store::connect("sqlite::memory:").await?;
            let root = "music";
            let path = "Albums/Box/song.wav";
            let version = store
                .observe_file(
                    root,
                    &InventoryObservation {
                        path: path.into(),
                        expected: None,
                        change: ObservationChange::Read {
                            identity: "physical".into(),
                            version: "v1".into(),
                            media: Media::default(),
                        },
                    },
                )
                .await?;
            assert!(matches!(
                version,
                crate::domain::inventory::Publish::Applied { .. }
            ));
            let current = store.inventory_path(root, path).await?.unwrap();
            let input = store.inventory_input(root, &current.id).await?.unwrap();
            for (target, link) in [
                (path, "AudioAliases/song.wav"),
                ("Albums/Box/song.zh.lrc", "LyricAliases/song.zh.lrc"),
                ("Albums/Box/peer.wav", "UnselectedAliases/peer.wav"),
            ] {
                assert!(
                    store
                        .save_managed_link(
                            root,
                            &ManagedLink {
                                target_path: target.into(),
                                link_path: link.into(),
                                receipt: "receipt".into(),
                            },
                            None
                        )
                        .await?
                );
            }
            let writer = queued(kind, String::new())?;
            if kind == JobKind::Refine {
                store
                    .save_refinement_confirmation("preview", root, "{}", 500, 100)
                    .await?;
                assert_eq!(
                    store
                        .accept_refinement(
                            "preview",
                            root,
                            &writer,
                            &[(input, "{}".into())],
                            "{}",
                            100,
                            single_edit,
                            None,
                        )
                        .await?,
                    Some(writer.id.clone())
                );
            } else {
                store
                    .create_inventory_job(&writer, root, std::slice::from_ref(&current.id))
                    .await?;
            }
            store
                .set_status(&writer.id, JobStatus::Running, None)
                .await?;
            for directory in ["AudioAliases", "LyricAliases", "UnselectedAliases"] {
                store
                    .create_scoped(&queued(JobKind::Scan, directory.into())?, root)
                    .await?;
            }
            let queue = plan(store.admission_queue().await?);
            if single_edit {
                assert!(queue[1].blockers.is_empty());
            } else {
                assert_eq!(queue[1].blockers.len(), 1);
                assert_eq!(queue[1].blockers[0].id, writer.id);
                assert_eq!(queue[1].blockers[0].blocking_path, "AudioAliases/song.wav");
            }
            assert!(queue[2].blockers.is_empty());
            assert!(queue[3].blockers.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn selected_album_move_reserves_lyric_variants_and_shared_companions_only() -> Result<()>
    {
        for output in ["move", "copy", "link"] {
            let store = Store::connect("sqlite::memory:").await?;
            let root = "music";
            let mut archive = queued(JobKind::ArchiveMusic, "Inbox".into())?;
            archive.archive_music = Some(serde_json::from_value(serde_json::json!({
                "albums":{"destination":"Library", "output":output},
            }))?);
            archive.selection = Some(TagSelection::Paths {
                paths: vec!["Inbox/Box/CD1/song.wav".into()],
            });
            for (target, link) in [
                ("Inbox/Box/CD1/song.zh-Hant.lrc", "Lyrics/song.zh-Hant.lrc"),
                ("Inbox/Box/CD1/song.en.SRT", "Lyrics/song.en.SRT"),
                (
                    "Inbox/Box/CD1/song.Live.lrc",
                    "DifferentLyrics/song.Live.lrc",
                ),
                ("Inbox/Box/Disc 2/box.cue", "Sheets/box.cue"),
                ("Inbox/Box/Artwork/cover.jpg", "Covers/cover.jpg"),
                ("Inbox/Box/CD1/other.wav", "OtherAudio/other.wav"),
                ("Inbox/Boxed/cover.jpg", "OtherAlbum/cover.jpg"),
            ] {
                assert!(
                    store
                        .save_managed_link(
                            root,
                            &ManagedLink {
                                target_path: target.into(),
                                link_path: link.into(),
                                receipt: "receipt".into(),
                            },
                            None
                        )
                        .await?
                );
            }
            store.create_scoped(&archive, root).await?;
            store
                .set_status(&archive.id, JobStatus::Running, None)
                .await?;
            for directory in [
                "Lyrics",
                "Sheets",
                "Covers",
                "DifferentLyrics",
                "OtherAudio",
                "OtherAlbum",
            ] {
                store
                    .create_scoped(&queued(JobKind::Scan, directory.into())?, root)
                    .await?;
            }
            let entries = store.admission_queue().await?;
            if output == "move" {
                assert_eq!(
                    entries[0].extra_paths,
                    [
                        "Covers/cover.jpg",
                        "Lyrics/song.en.SRT",
                        "Lyrics/song.zh-Hant.lrc",
                        "Sheets/box.cue"
                    ]
                );
            } else {
                assert!(entries[0].extra_paths.is_empty());
            }
            let queue = plan(entries);
            for (index, node) in queue.iter().enumerate().skip(1) {
                if output == "move" && index <= 3 {
                    assert_eq!(node.blockers.len(), 1);
                    assert_eq!(node.blockers[0].id, archive.id);
                } else {
                    assert!(node.blockers.is_empty());
                }
            }
        }
        Ok(())
    }
}
