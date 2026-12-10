mod links;

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use unicode_normalization::UnicodeNormalization;

use super::{Application, Operation, changed_input, output_version, root_key};
use crate::{
    domain::{
        jobs::{ItemStatus, Job, JobItem, JobKind},
        organization::{
            AlbumPlacement, GroupAlbumsTarget, MAX_COMPONENT_BYTES, group_album_targets,
        },
    },
    infrastructure::{
        audio,
        filesystem::{self, Decision, FileIdentity, archive},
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
        path: String,
        expected: Option<FileIdentity>,
    ) -> Result<()> {
        let options = job
            .group_albums
            .as_ref()
            .context("missing album grouping options")?;
        let root = self.root.clone();
        let source = path.clone();
        let inspected = spawn_blocking(move || audio::read_albums(&root, &source)).await?;
        let (media, identity, tags) = match inspected {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%path, %error, "could not read album tags");
                return self
                    .store
                    .put_item(&job.id, &JobItem::failed(path, "read_failed"))
                    .await;
            }
        };
        if expected.is_some_and(|expected| expected != identity) {
            return self.store.put_item(&job.id, &changed_input(path)).await;
        }
        let skipped = |reason: &str, missing| JobItem {
            path: path.clone(),
            actual_path: path.clone(),
            media: Some(media.clone()),
            status: ItemStatus::Skipped,
            reason: Some(reason.to_owned()),
            missing,
            links: Vec::new(),
        };
        let (primary, placements) = match group_album_targets(&path, &media, &tags, options) {
            GroupAlbumsTarget::Targets { primary, links } => (primary, links),
            GroupAlbumsTarget::Missing(fields) => {
                return self
                    .store
                    .put_item(&job.id, &skipped("missing_tags", fields))
                    .await;
            }
            GroupAlbumsTarget::Skipped(reason) => {
                return self.store.put_item(&job.id, &skipped(reason, vec![])).await;
            }
        };
        let key = root_key(&self.root)?;
        let Some(primary) = self.album_path(&key, &options.destination, primary).await? else {
            return self
                .store
                .put_item(&job.id, &skipped("destination_exists", vec![]))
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
                    .store
                    .put_item(&job.id, &skipped("album_link_conflict", vec![]))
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
            Ok(Decision::Done(item)) => return self.store.put_item(&job.id, &item).await,
            Err(error) => {
                tracing::warn!(%path, %error, "could not prepare album move");
                return self
                    .store
                    .put_item(&job.id, &JobItem::failed(path, "group_failed"))
                    .await;
            }
        };
        let operation = Operation::Group(Box::new(GroupPlan {
            physical,
            identity,
            links: requests,
        }));
        self.store
            .save_intent(&job.id, &path, &serde_json::to_string(&operation)?)
            .await?;
        self.apply(job, path, operation).await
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
        self.follow_move(
            job,
            MovedFile {
                item,
                identity,
                links: vec![],
            },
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
        let root = self.root.clone();
        let observed = spawn_blocking(move || {
            let moved = match operation {
                Operation::Rename(intent) => MovedFile {
                    item: filesystem::apply(&root, &intent)?,
                    identity: intent.output_identity().clone(),
                    links: vec![],
                },
                Operation::Archive(intent) => MovedFile {
                    item: archive::apply(&root, &intent)?,
                    identity: intent.output_identity().clone(),
                    links: vec![],
                },
                Operation::Group(group) => {
                    let item = match group.physical {
                        GroupFile::InPlace(item) => {
                            anyhow::ensure!(
                                filesystem::identity(&root, &item.actual_path)? == group.identity,
                                "album track changed before linking"
                            );
                            *item
                        }
                        GroupFile::Move(intent) => archive::apply(&root, &intent)?,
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
            anyhow::Ok((moved, version))
        })
        .await
        .context("joining file move")
        .and_then(|r| r);
        let (moved, version) = match observed {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(job=%job.id,%path,%error,"could not reconcile file move");
                let reason = match job.kind {
                    JobKind::ArchiveTracks => "archive_unverified",
                    JobKind::GroupAlbums => "group_unverified",
                    _ => "rename_unverified",
                };
                let mut item = JobItem::failed(path, reason);
                item.actual_path.clear();
                return self.store.put_item(&job.id, &item).await;
            }
        };
        self.follow_move(job, moved, version).await
    }
}
