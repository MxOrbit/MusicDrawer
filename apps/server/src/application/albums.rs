mod links;

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use unicode_normalization::UnicodeNormalization;

use super::{
    Application, Operation, changed_input, diagnostics::error_message, output_version,
    queue::Deferred, relocation::verified_read, root_key,
};
use crate::{
    domain::{
        diagnostics::FileErrorStage,
        inventory::Publish,
        jobs::{ItemStatus, Job, JobItem, JobKind},
        organization::{
            AlbumPlacement, GroupAlbumsTarget, MAX_COMPONENT_BYTES, group_album_targets,
        },
    },
    infrastructure::{
        audio,
        filesystem::{self, Decision, FileIdentity, activity::MoveBusy, archive},
    },
};

use links::LinkRequest;
pub(super) use links::LinkWork;

#[derive(Serialize, Deserialize)]
pub(super) struct GroupPlan {
    physical: GroupFile,
    identity: FileIdentity,
    links: Vec<LinkRequest>,
}

impl GroupPlan {
    pub(super) fn affected_paths(&self) -> Vec<String> {
        let mut paths = match &self.physical {
            GroupFile::Move(intent) => intent.affected_paths(),
            GroupFile::InPlace(item) => vec![item.actual_path.clone()],
        };
        paths.extend(self.links.iter().map(|request| request.path.clone()));
        paths
    }
}

#[derive(Serialize, Deserialize)]
enum GroupFile {
    Move(Box<archive::Intent>),
    InPlace(Box<JobItem>),
}

struct MovedFile {
    item: JobItem,
    identity: FileIdentity,
    links: Vec<LinkRequest>,
}

impl Application {
    pub(super) async fn group_albums(
        &self,
        job: &Job,
        original: String,
        path: String,
        expected: FileIdentity,
    ) -> Result<()> {
        let options = job
            .group_albums
            .as_ref()
            .context("missing album grouping options")?;
        let root = self.root.clone();
        let source = path.clone();
        let key = root_key(&root)?;
        let before = self.store.inventory_path(&key, &path).await?;
        let input = expected.clone();
        let inspected = self
            .telemetry
            .track(&job.id, &original)
            .stage(
                super::telemetry::Stage::Read,
                spawn_blocking(move || {
                    verified_read(&root, &source, &input, || {
                        audio::read_albums(&root, &source)
                    })
                }),
            )
            .await?;
        let ((media, identity, tags), observed) = match inspected {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let detail = error_message(&error);
                tracing::warn!(job = %job.id, %path, stage = "read", %detail, "could not read album tags");
                return self
                    .record_unreadable_input(
                        &job.id,
                        &original,
                        before,
                        JobItem::failed(path, "read_failed")
                            .with_file_error(FileErrorStage::Read, detail),
                    )
                    .await;
            }
        };
        if expected != identity {
            return self.store.put_item(&job.id, &changed_input(original)).await;
        }
        let file_id = match self
            .register_file_read(&job.id, &original, &path, before, observed, media.clone())
            .await?
        {
            Publish::Applied { file_id, .. } => file_id,
            Publish::Stale => return Err(Deferred::new("file_busy", Duration::from_secs(1)).into()),
        };
        let skipped = |reason: &str, missing| JobItem {
            path: original.clone(),
            actual_path: path.clone(),
            media: Some(media.clone()),
            status: ItemStatus::Skipped,
            reason: Some(reason.to_owned()),
            missing,
            updated_fields: Vec::new(),
            links: Vec::new(),
            details: None,
        };
        let (primary, placements) = match group_album_targets(&path, &media, &tags, options) {
            GroupAlbumsTarget::Targets { primary, links } => (primary, links),
            GroupAlbumsTarget::Missing(fields) => {
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        skipped("missing_tags", fields),
                    )
                    .await;
            }
            GroupAlbumsTarget::Skipped(reason) => {
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        skipped(reason, vec![]),
                    )
                    .await;
            }
        };
        let Some(primary) = self.album_path(&key, &options.destination, primary).await? else {
            return self
                .put_observed_item(
                    &job.id,
                    &original,
                    file_id.as_deref(),
                    skipped("destination_exists", vec![]),
                )
                .await;
        };
        let mut requests = Vec::new();
        for placement in placements {
            let explicit = placement.release_key.is_none();
            let anchor = if !explicit {
                &options.destination
            } else {
                options
                    .additional_directory
                    .as_ref()
                    .context("missing additional folder")?
            };
            let Some(alias) = self.album_path(&key, anchor, placement).await? else {
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        skipped("album_link_conflict", vec![]),
                    )
                    .await;
            };
            if explicit && self.same_album_folder(&primary, &alias).await? {
                continue;
            }
            if alias != primary && !requests.iter().any(|r: &LinkRequest| r.path == alias) {
                requests.push(LinkRequest {
                    anchor: anchor.clone(),
                    path: alias,
                });
            }
        }

        let source = path.clone();
        let root = self.root.clone();
        let anchor = options.destination.clone();
        let expected = identity.clone();
        let decision = spawn_blocking(move || {
            archive::prepare_target(&root, &source, &media, &anchor, &primary, &expected)
        })
        .await?;
        let physical = match decision {
            Ok(Decision::Move(intent)) => GroupFile::Move(Box::new(intent)),
            Ok(Decision::Done(item))
                if item.status == ItemStatus::Unchanged && !requests.is_empty() =>
            {
                GroupFile::InPlace(Box::new(item))
            }
            Ok(Decision::Done(item)) => {
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
            Err(error) => {
                tracing::warn!(%path, %error, "could not prepare album move");
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        JobItem::failed(path, "group_failed"),
                    )
                    .await;
            }
        };
        let operation = Operation::Group(Box::new(GroupPlan {
            physical,
            identity,
            links: requests,
        }));
        self.store
            .save_intent(&job.id, &original, &serde_json::to_string(&operation)?)
            .await?;
        self.apply(job, original, operation).await
    }

    async fn same_album_folder(&self, primary: &str, alias: &str) -> Result<bool> {
        let parent = |path: &str| Path::new(path).parent().map(Path::to_path_buf);
        let (Some(primary), Some(alias)) = (parent(primary), parent(alias)) else {
            return Ok(false);
        };
        if primary == alias {
            return Ok(true);
        }
        let root = self.root.clone();
        Ok(spawn_blocking(move || {
            let identity = |path: &Path| {
                filesystem::open_directory(&root, path.to_str()?)
                    .ok()?
                    .ancestors
                    .pop()
            };
            identity(&primary).is_some_and(|id| Some(id) == identity(&alias))
        })
        .await?)
    }

    // A release keeps its first folder even if subsequent tracks spell its name differently.
    // Unmanaged folders and other releases can occupy the readable name.
    async fn album_path(
        &self,
        root: &str,
        destination: &str,
        placement: AlbumPlacement,
    ) -> Result<Option<String>> {
        let Some(key) = placement.release_key else {
            return Ok(Some(placement.path));
        };
        let (proposed, name) = placement
            .path
            .rsplit_once('/')
            .context("missing release folder")?;
        if let Some(folder) = self
            .store
            .existing_album_directory(root, destination, &key)
            .await?
        {
            return Ok(Some(format!("{folder}/{name}")));
        }
        let hash = blake3::hash(key.as_bytes()).to_hex();
        let (parent, folder) = proposed.rsplit_once('/').unwrap_or(("", proposed));
        // The domain generates one release folder directly below the selected destination.
        anyhow::ensure!(parent == destination, "invalid album folder");
        for suffix in ["", &format!(" [{}]", &hash[..12]), &format!(" [{hash}]")] {
            let stem = &folder[..folder.floor_char_boundary(MAX_COMPONENT_BYTES - suffix.len())];
            let leaf = format!("{stem}{suffix}");
            let candidate = if parent.is_empty() {
                leaf
            } else {
                format!("{parent}/{leaf}")
            };
            let base = self.root.clone();
            let path = candidate.clone();
            match spawn_blocking(move || filesystem::entry_exists(&base, &path)).await? {
                Ok(true) => continue,
                Err(error) => {
                    tracing::warn!(%candidate,%error,"album folder unavailable");
                    return Ok(None);
                }
                Ok(false) => {}
            }
            let normalized: String = candidate.nfkc().flat_map(char::to_lowercase).collect();
            if let Some(chosen) = self
                .store
                .album_directory(root, destination, &key, &candidate, &normalized)
                .await?
            {
                return Ok(Some(format!("{chosen}/{name}")));
            }
        }
        Ok(None)
    }

    pub(super) async fn follow_archived_track(
        &self,
        job: &Job,
        item: JobItem,
        identity: FileIdentity,
        version: Option<String>,
    ) -> Result<()> {
        let source_path = item.path.clone();
        self.follow_move(
            job,
            MovedFile {
                item,
                identity,
                links: vec![],
            },
            source_path,
            version,
        )
        .await
    }

    pub(super) async fn apply_physical(
        &self,
        job: &Job,
        path: String,
        operation: Operation,
    ) -> Result<()> {
        let source_path = match &operation {
            Operation::Rename(intent) => intent.source_path(),
            Operation::Archive(intent) => intent.source_path(),
            Operation::Group(group) => match &group.physical {
                GroupFile::Move(intent) => intent.source_path(),
                GroupFile::InPlace(item) => &item.actual_path,
            },
            _ => anyhow::bail!("expected a file move"),
        }
        .to_owned();
        let target_path = match &operation {
            Operation::Rename(intent) => Some(intent.target_path()),
            Operation::Archive(intent) => Some(intent.target_path()),
            Operation::Group(group) => match &group.physical {
                GroupFile::Move(intent) => Some(intent.target_path()),
                GroupFile::InPlace(_) => None,
            },
            _ => None,
        };
        let root = self.root.clone();
        let (operation, mut evidence) = spawn_blocking(move || {
            let evidence = match &operation {
                Operation::Rename(intent) => intent.activity(&root).ok(),
                Operation::Archive(intent) => intent.activity(&root).ok(),
                Operation::Group(group) => match &group.physical {
                    GroupFile::Move(intent) => intent.activity(&root).ok(),
                    GroupFile::InPlace(_) => None,
                },
                _ => None,
            };
            (operation, evidence)
        })
        .await
        .context("joining move activity observation")?;
        let published_only = job.status.is_terminal();
        if !published_only && let Some((_, stale)) = &evidence {
            let ready = match self.check_commit_grace(job, &source_path, false).await {
                Ok(()) if *stale => Err(Deferred::new("file_busy", Duration::from_secs(1)).into()),
                result => result,
            };
            if let Err(error) = ready {
                if error.is::<Deferred>() {
                    self.store.clear_intent(&job.id, &path).await?;
                }
                return Err(error);
            }
        }
        let confirmed_unpublished = evidence.is_some();
        if let Some(target) = &target_path {
            self.store
                .mark_file_inventory_scope(&job.id, &path, &source_path, target)
                .await?;
        }
        let root = self.root.clone();
        let activity = self.activity.clone();
        let observed = spawn_blocking(move || {
            let moved = match operation {
                Operation::Rename(intent) => MovedFile {
                    item: if published_only {
                        filesystem::reconcile(&root, &intent)?
                    } else {
                        filesystem::apply(&root, &intent)?
                    },
                    identity: intent.output_identity().clone(),
                    links: vec![],
                },
                Operation::Archive(intent) => MovedFile {
                    item: archive::apply_observed(
                        &root,
                        &intent,
                        published_only,
                        evidence.as_mut().map(|(evidence, _)| evidence),
                    )?,
                    identity: intent.output_identity().clone(),
                    links: vec![],
                },
                Operation::Group(group) => {
                    let item = match group.physical {
                        GroupFile::InPlace(item) => {
                            anyhow::ensure!(!published_only, "album track has not been moved");
                            anyhow::ensure!(
                                filesystem::identity(&root, &item.actual_path)? == group.identity,
                                "album track changed before linking"
                            );
                            *item
                        }
                        GroupFile::Move(intent) => archive::apply_observed(
                            &root,
                            &intent,
                            published_only,
                            evidence.as_mut().map(|(evidence, _)| evidence),
                        )?,
                    };
                    MovedFile {
                        item,
                        identity: group.identity,
                        links: group.links,
                    }
                }
                _ => anyhow::bail!("expected a file move"),
            };
            let version = output_version(&root, &moved.item, &moved.identity);
            if moved.item.status == ItemStatus::Updated
                && version.is_some()
                && let Some((evidence, _)) = evidence
            {
                activity.record_own(&root, evidence);
            }
            anyhow::Ok((moved, version))
        })
        .await
        .context("joining file move")
        .and_then(|r| r);
        let (mut moved, version) = match observed {
            Ok(result) => result,
            Err(error) if error.is::<filesystem::UnpublishedMove>() => {
                return self.store.clear_file_inventory_scope(&job.id, &path).await;
            }
            Err(error) if error.is::<MoveBusy>() => {
                if confirmed_unpublished {
                    self.store
                        .clear_file_inventory_scope(&job.id, &path)
                        .await?;
                }
                return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
            }
            Err(error) => {
                tracing::warn!(job=%job.id,%path,%error,"could not reconcile file move");
                if target_path.is_some() {
                    return Err(Deferred::new("waiting_for_task", Duration::from_secs(1)).into());
                }
                let reason = match job.kind {
                    JobKind::ArchiveTracks => "archive_unverified",
                    JobKind::GroupAlbums => "group_unverified",
                    _ => "rename_unverified",
                };
                let mut item = JobItem::failed(path, reason);
                item.actual_path.clear();
                return self
                    .store
                    .complete_inventory_item(&job.id, &item, None)
                    .await;
            }
        };
        moved.item.path = path;
        match self.follow_move(job, moved, source_path, version).await {
            Ok(()) => Ok(()),
            Err(error) if target_path.is_some() => {
                tracing::warn!(job=%job.id,%error,"file move awaiting inventory reconciliation");
                Err(Deferred::new("waiting_for_task", Duration::from_secs(1)).into())
            }
            Err(error) => Err(error),
        }
    }
}
