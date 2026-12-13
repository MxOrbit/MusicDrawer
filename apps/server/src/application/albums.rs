mod copies;
mod links;

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use unicode_normalization::UnicodeNormalization;

use super::{
    Application, Operation, diagnostics::error_message, output_version, queue::Deferred, root_key,
};
use crate::{
    domain::{
        diagnostics::FileErrorStage,
        inventory::{CachedMedia, Publish},
        jobs::{ItemStatus, Job, JobItem, JobKind},
        media::Media,
        organization::{
            AlbumPlacement, GroupAlbumsTarget, MAX_COMPONENT_BYTES, ReleaseMode,
            group_album_targets,
        },
    },
    infrastructure::{
        discovery,
        filesystem::{self, Decision, FileIdentity, activity::MoveBusy, archive},
    },
};

pub(super) use links::LinkWork;

#[derive(Serialize, Deserialize)]
struct AlbumDestination {
    path: String,
    anchor: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct GroupPlan {
    physical: GroupFile,
    identity: FileIdentity,
    #[serde(alias = "links")]
    others: Vec<AlbumDestination>,
}

impl GroupPlan {
    pub(super) fn unpublished_source(&self, root: &Path) -> Option<String> {
        match &self.physical {
            GroupFile::Move(intent) => intent
                .activity(root)
                .ok()
                .map(|_| intent.source_path().to_owned()),
            GroupFile::InPlace(_) => None,
        }
    }

    pub(super) fn affected_paths(&self) -> Vec<String> {
        let mut paths = match &self.physical {
            GroupFile::Move(intent) => intent.affected_paths(),
            GroupFile::InPlace(item) => vec![item.actual_path.clone()],
        };
        paths.extend(self.others.iter().map(|request| request.path.clone()));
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
    others: Vec<AlbumDestination>,
}

enum AlbumPath {
    Available(String),
    Occupied(String),
    Unavailable(anyhow::Error),
}

pub(super) fn read_album_media(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    cached: Option<&CachedMedia>,
) -> Result<(Media, discovery::FileObservation)> {
    let (media, observed) = discovery::read_cached(root, path, expected, cached)?;
    ensure!(
        media.cache.is_some(),
        "Album metadata is unavailable for {path:?}"
    );
    Ok((media, observed))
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
        let (before, cached) = self.store.inventory_read(&key, &path).await?;
        let input = expected.clone();
        let inspected = self
            .telemetry
            .track(&job.id, &original)
            .stage(
                super::telemetry::Stage::Read,
                spawn_blocking(move || read_album_media(&root, &source, &input, cached.as_ref())),
            )
            .await?;
        let (media, observed) = match inspected {
            Ok(snapshot) => snapshot,
            Err(error)
                if error.is::<discovery::ReadChanged>()
                    || error.is::<discovery::ScanReadBusy>() =>
            {
                return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
            }
            Err(error) => {
                let error = error.context(format!("Read album tags from {path:?}"));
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
        let identity = expected;
        let file_id = match self
            .register_file_read(&job.id, &original, &path, before, observed, media.clone())
            .await?
        {
            Publish::Applied { file_id, .. } => file_id,
            Publish::Stale => return Err(Deferred::new("file_busy", Duration::from_secs(1)).into()),
        };
        let result = |status, reason: Option<&str>, missing| JobItem {
            path: original.clone(),
            actual_path: path.clone(),
            media: Some(media.clone()),
            status,
            reason: reason.map(str::to_owned),
            missing,
            updated_fields: Vec::new(),
            links: Vec::new(),
            details: None,
        };
        let skipped = |reason, missing| result(ItemStatus::Skipped, Some(reason), missing);
        let tags = &media
            .cache
            .as_ref()
            .expect("verified album metadata")
            .albums;
        let (primary, placements) = match group_album_targets(&path, &media, tags, options) {
            GroupAlbumsTarget::Targets { primary, others } => (primary, others),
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
        let primary = match self.album_path(&key, &options.destination, primary).await? {
            AlbumPath::Available(path) => path,
            outcome => {
                let item = group_placement_failure(
                    job,
                    &path,
                    skipped("destination_exists", vec![]),
                    outcome,
                );
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
        };
        let copying = options.release_mode == ReleaseMode::Copy;
        let mut requests: Vec<AlbumDestination> = Vec::new();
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
            let destination = match self.album_path(&key, anchor, placement).await? {
                AlbumPath::Available(path) => path,
                outcome => {
                    let reason = if copying {
                        "album_copy_conflict"
                    } else {
                        "album_link_conflict"
                    };
                    let item =
                        group_placement_failure(job, &path, skipped(reason, vec![]), outcome);
                    return self
                        .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                        .await;
                }
            };
            // A whole-library rerun also sees the independent copies. They
            // retain the original tags, including the first release.
            if copying && destination == path {
                let item = result(ItemStatus::Unchanged, None, vec![]);
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
            if explicit && self.same_album_folder(&primary, &destination).await? {
                continue;
            }
            if destination != primary && !requests.iter().any(|r| r.path == destination) {
                requests.push(AlbumDestination {
                    anchor: anchor.clone(),
                    path: destination,
                });
            }
        }

        let source = path.clone();
        let root = self.root.clone();
        let anchor = options.destination.clone();
        let expected = identity.clone();
        let target = primary.clone();
        let decision = spawn_blocking(move || {
            archive::prepare_target(&root, &source, &media, &anchor, &target, &expected)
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
                log_physical_details(job, &item, &path, Some(&primary));
                return self
                    .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await;
            }
            Err(error) if error.is::<discovery::ReadChanged>() => {
                return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
            }
            Err(error) => {
                let error = error.context(format!(
                    "Plan primary album move from {path:?} to {primary:?}"
                ));
                let detail = error_message(&error);
                tracing::warn!(job=%job.id, source=%path, target=%primary, stage="plan", %detail, "could not prepare primary album move");
                return self
                    .put_observed_item(
                        &job.id,
                        &original,
                        file_id.as_deref(),
                        JobItem::failed(path, "group_failed")
                            .with_file_error(FileErrorStage::Plan, detail),
                    )
                    .await;
            }
        };
        let operation = Operation::Group(Box::new(GroupPlan {
            physical,
            identity,
            others: requests,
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
                let path = path.to_str()?;
                match filesystem::open_directory(&root, path) {
                    Ok(mut dir) => dir.ancestors.pop(),
                    Err(error) => {
                        if !filesystem::denied_path(&error) {
                            let detail = error_message(&error.context(format!("Compare album folder identity for {path:?}")));
                            tracing::warn!(%path, stage="plan", %detail, "could not compare album folders");
                        }
                        None
                    }
                }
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
    ) -> Result<AlbumPath> {
        let Some(key) = placement.release_key else {
            return Ok(AlbumPath::Available(placement.path));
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
            return Ok(AlbumPath::Available(format!("{folder}/{name}")));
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
                    return Ok(AlbumPath::Unavailable(
                        error.context(format!("Inspect candidate album folder {candidate:?}")),
                    ));
                }
                Ok(false) => {}
            }
            let normalized: String = candidate.nfkc().flat_map(char::to_lowercase).collect();
            if let Some(chosen) = self
                .store
                .album_directory(root, destination, &key, &candidate, &normalized)
                .await?
            {
                return Ok(AlbumPath::Available(format!("{chosen}/{name}")));
            }
        }
        Ok(AlbumPath::Occupied(proposed.to_owned()))
    }

    pub(super) async fn follow_archived_track(
        &self,
        job: &Job,
        item: JobItem,
        source_path: String,
        identity: FileIdentity,
        version: Option<String>,
    ) -> Result<()> {
        self.follow_move(
            job,
            MovedFile {
                item,
                identity,
                others: vec![],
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
                    others: vec![],
                },
                Operation::Archive(intent) => MovedFile {
                    item: archive::apply_observed(
                        &root,
                        &intent,
                        published_only,
                        evidence.as_mut().map(|(evidence, _)| evidence),
                    )?,
                    identity: intent.output_identity().clone(),
                    others: vec![],
                },
                Operation::Group(group) => {
                    let item = match group.physical {
                        GroupFile::InPlace(item) => {
                            anyhow::ensure!(!published_only, "album track has not been moved");
                            anyhow::ensure!(
                                filesystem::identity(&root, &item.actual_path)? == group.identity,
                                "album track changed before processing other releases"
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
                        others: group.others,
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
                if let Some(target) = &target_path {
                    let detail = error_message(&error.context(format!(
                        "Reconcile file move from {source_path:?} to {target:?}"
                    )));
                    tracing::debug!(job=%job.id, %path, source=%source_path, %target, stage="move", %detail, "file move awaiting filesystem reconciliation");
                    return Err(Deferred::reconciliation(FileErrorStage::Move, detail).into());
                }
                let reason = match job.kind {
                    JobKind::ArchiveTracks => "archive_unverified",
                    JobKind::GroupAlbums => "group_unverified",
                    _ => "rename_unverified",
                };
                let detail = error_message(&error.context(format!(
                    "Verify track {source_path:?} before processing other releases"
                )));
                tracing::warn!(job=%job.id, %path, source=%source_path, stage="verify", %detail, "could not verify primary album track");
                let mut item =
                    JobItem::failed(path, reason).with_file_error(FileErrorStage::Verify, detail);
                item.actual_path.clear();
                return self
                    .store
                    .complete_inventory_item(&job.id, &item, None)
                    .await;
            }
        };
        moved.item.path = path;
        log_physical_details(job, &moved.item, &source_path, target_path.as_deref());
        if job
            .group_albums
            .as_ref()
            .is_some_and(|options| options.release_mode == ReleaseMode::Copy)
        {
            let copies = std::mem::take(&mut moved.others);
            if !published_only
                && matches!(
                    moved.item.status,
                    ItemStatus::Updated | ItemStatus::Unchanged
                )
            {
                self.copy_releases(job, &mut moved.item, &moved.identity, copies)
                    .await?;
            }
        }
        let actual = moved.item.actual_path.clone();
        let status = moved.item.status;
        let source = source_path.clone();
        match self.follow_move(job, moved, source_path, version).await {
            Ok(()) => Ok(()),
            Err(error) if error.is::<Deferred>() => Err(error),
            Err(error) if let Some(target) = target_path => {
                let context = if actual == target && status == ItemStatus::Updated {
                    format!("Record completed physical move from {source:?} to {target:?}")
                } else {
                    format!(
                        "Record observed outcome of physical move from {source:?} to {target:?}"
                    )
                };
                let detail = error_message(&error.context(context));
                tracing::debug!(job=%job.id, %source, %target, actual=%actual, stage="verify", %detail, "file move awaiting inventory reconciliation");
                Err(Deferred::reconciliation(FileErrorStage::Verify, detail).into())
            }
            Err(error) => Err(error),
        }
    }
}

fn group_placement_failure(
    job: &Job,
    source: &str,
    mut item: JobItem,
    outcome: AlbumPath,
) -> JobItem {
    let error = match outcome {
        AlbumPath::Occupied(folder) => anyhow::anyhow!(
            "No unoccupied album folder could be reserved for the proposed folder {folder:?}"
        ),
        AlbumPath::Unavailable(error) => {
            item.reason = Some("directory_unavailable".into());
            error
        }
        AlbumPath::Available(_) => {
            unreachable!("an available album path is not a planning failure")
        }
    };
    let detail = error_message(&error);
    tracing::warn!(job=%job.id, %source, stage="plan", %detail, "could not choose album folder");
    item.with_file_error(FileErrorStage::Plan, detail)
}

fn log_physical_details(job: &Job, item: &JobItem, source: &str, target: Option<&str>) {
    if let Some(details) = &item.details {
        for error in &details.file_errors {
            tracing::warn!(job=%job.id, path=%item.path, %source, ?target, actual=%item.actual_path,
                reason=?item.reason, stage=?error.stage, detail=%error.message, "file move outcome");
        }
    }
}
