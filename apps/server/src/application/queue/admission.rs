use super::{Application, Job, JobStatus, Result, WorkWaitReason, WorkWaiting};
use crate::{
    domain::admission::{QueueBlocker, QueueNode, Scope},
    infrastructure::storage::AdmissionEntry,
};
use std::collections::HashMap;

impl Application {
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
            } else if node.status == JobStatus::Running {
                node.provider_waiting = self.telemetry.provider_waits(&node.id);
                if let Some(wait) = self.queue.other_job_wait(&node.id) {
                    node.work_waiting.push(wait);
                }
                running.insert(node.id.clone(), node);
            }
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
        Ok(nodes)
    }

    pub(super) async fn claim_job(&self, id: &str, position: i64) -> Result<Option<Job>> {
        // A Watch collection can reopen, and a user can cancel and resume
        // between the snapshot and this transition. Freeze before loading.
        if !self.store.claim_dispatch(id, position).await? {
            return Ok(None);
        }
        self.store.get(id).await
    }
}

fn plan(entries: Vec<AdmissionEntry>) -> Vec<QueueNode> {
    let mut nodes = Vec::with_capacity(entries.len());
    let mut predecessors = Vec::with_capacity(entries.len());
    for entry in entries {
        let job = entry.job;
        let deletion = entry.deletion.is_some();
        let id = entry.deletion.unwrap_or_else(|| job.id.clone());
        let scope = if deletion {
            Scope::deletion(entry.paths.as_deref().expect("deletion paths"))
        } else {
            Scope::for_job(&job, entry.single_edit, entry.paths.as_deref())
                .with_extra_paths(&entry.extra_paths)
                .with_companion_folders(&entry.companion_folders)
        };
        let mut blockers = Vec::new();
        if job.status != JobStatus::Running {
            for (other_root, other_id, other_dir, earlier) in &predecessors {
                if other_root != &entry.root_key {
                    continue;
                }
                let overlap = scope.conflict(earlier).or_else(|| {
                    // A persisted prerequisite can only point backwards. A
                    // resumed predecessor has a new position at the tail.
                    (entry.wait_for.as_ref() == Some(other_id))
                        .then(|| (job.directory.clone(), String::clone(other_dir)))
                });
                if let Some((path, blocking_path)) = overlap {
                    blockers.push(QueueBlocker {
                        id: other_id.clone(),
                        path,
                        blocking_path,
                    });
                }
            }
        }
        predecessors.push((entry.root_key, id.clone(), job.directory, scope));
        nodes.push(QueueNode {
            position: entry.position,
            id,
            job_id: job.id,
            kind: job.kind,
            status: job.status,
            deletion,
            blockers,
            provider_waiting: Vec::new(),
            file_waiting: 0,
            work_waiting: Vec::new(),
        });
    }
    nodes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            inventory::{InventoryObservation, ObservationChange},
            jobs::{JobKind, TagSelection},
            media::Media,
        },
        infrastructure::storage::{AlbumDirectory, ManagedLink, Store},
    };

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
}
