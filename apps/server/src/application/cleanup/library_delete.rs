mod disk;

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::Application;
use crate::{
    application::{queued, root_key},
    domain::{
        cleanup::{
            CleanupCandidate, CleanupCategory, CleanupMember, CleanupRecord, CleanupStatus,
            CleanupTarget,
        },
        inventory::{FileAvailability, FileVersion},
        jobs::{Job, JobKind},
    },
    infrastructure::discovery::in_scope,
};

#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LibraryDeleteScope {
    Tracks { ids: Vec<String> },
    Album { track_id: String },
}

impl LibraryDeleteScope {
    fn normalize(&mut self) -> Result<()> {
        let valid_id = |id: &str| !id.is_empty() && !id.contains('\0');
        match self {
            Self::Tracks { ids } => {
                ensure!(
                    !ids.is_empty() && ids.iter().all(|id| valid_id(id)),
                    DeleteError::Invalid
                );
                ids.sort_unstable();
                ids.dedup();
            }
            Self::Album { track_id } => ensure!(valid_id(track_id), DeleteError::Invalid),
        }
        Ok(())
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LibraryDeleteConfirmation {
    scope: LibraryDeleteScope,
    confirmation_id: String,
    fingerprint: String,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum LibraryDeleteKind {
    Directory,
    Audio,
    Lyrics,
    Attachment,
    ManagedLink,
    Symlink,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
struct LibraryDeleteEntry {
    path: String,
    kind: LibraryDeleteKind,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct LibraryDeletePreview {
    confirmation_id: String,
    fingerprint: String,
    directory: Option<String>,
    items: Vec<LibraryDeleteEntry>,
    retained: Vec<LibraryDeleteEntry>,
}

#[derive(Debug)]
pub(crate) enum DeleteError {
    Invalid,
    Unavailable,
    Changed,
}

impl std::fmt::Display for DeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "No valid library deletion selection was supplied",
            Self::Unavailable => "The library selection is no longer available",
            Self::Changed => "The library deletion scope changed since preview",
        })
    }
}

impl std::error::Error for DeleteError {}

struct Track {
    file: FileVersion,
    changed: Option<(i64, i64)>,
}

struct DeletionPlan {
    directory: Option<String>,
    directory_manifest: bool,
    tracks: i64,
    entries: BTreeMap<String, disk::Snapshot>,
    retained: BTreeMap<String, LibraryDeleteKind>,
    retained_members: BTreeMap<String, disk::Snapshot>,
}

impl Application {
    pub(crate) async fn preview_library_delete(
        &self,
        mut scope: LibraryDeleteScope,
    ) -> Result<LibraryDeletePreview> {
        scope.normalize()?;
        let key = self.inventory_root_key()?;
        let plan = self.plan_library_delete(&scope, key).await?;
        Ok(LibraryDeletePreview {
            confirmation_id: Uuid::new_v4().to_string(),
            fingerprint: plan.fingerprint(key, &scope)?,
            items: plan
                .entries
                .iter()
                .map(|(path, snapshot)| LibraryDeleteEntry {
                    path: path.clone(),
                    kind: snapshot.kind,
                })
                .collect(),
            retained: plan
                .retained
                .into_iter()
                .map(|(path, kind)| LibraryDeleteEntry { path, kind })
                .collect(),
            directory: plan.directory,
        })
    }

    pub(crate) async fn confirm_library_delete(
        &self,
        mut request: LibraryDeleteConfirmation,
    ) -> Result<Job> {
        request.scope.normalize()?;
        let id = Uuid::parse_str(&request.confirmation_id).map_err(|_| DeleteError::Invalid)?;
        ensure!(
            !id.is_nil() && blake3::Hash::from_hex(&request.fingerprint).is_ok(),
            DeleteError::Invalid
        );
        let id = id.to_string();
        let key = self.inventory_root_key()?;
        let confirmation = digest(&(&request.scope, &request.fingerprint))?;

        if let Some(saved) = self.store.library_delete_confirmation(key, &id).await? {
            ensure!(saved == confirmation, DeleteError::Changed);
            return self
                .store
                .get(&id)
                .await?
                .ok_or_else(|| DeleteError::Unavailable.into());
        }

        let plan = self.plan_library_delete(&request.scope, key).await;
        // Another confirmation can reach the queue while this request
        // rechecks the original disk contents.
        if let Some(saved) = self.store.library_delete_confirmation(key, &id).await? {
            ensure!(saved == confirmation, DeleteError::Changed);
            return self
                .store
                .get(&id)
                .await?
                .ok_or_else(|| DeleteError::Unavailable.into());
        }
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) if error.is::<DeleteError>() => return Err(DeleteError::Changed.into()),
            Err(error) => return Err(error),
        };
        ensure!(
            plan.fingerprint(key, &request.scope)? == request.fingerprint,
            DeleteError::Changed
        );
        let mut job = queued(
            JobKind::LibraryDelete,
            plan.directory.clone().unwrap_or_default(),
        )?;
        job.id = id;
        job.selected_count = Some(plan.tracks);
        let (records, targets, paths) = plan.freeze()?;
        ensure!(
            self.store
                .enqueue_library_delete(&job, key, &confirmation, &records, &targets, &paths)
                .await?,
            DeleteError::Changed
        );
        self.wake.notify_one();
        // Another confirmation with this ID can have reached the queue first.
        self.store
            .get(&job.id)
            .await?
            .ok_or_else(|| DeleteError::Unavailable.into())
    }

    async fn plan_library_delete(
        &self,
        scope: &LibraryDeleteScope,
        key: &str,
    ) -> Result<DeletionPlan> {
        ensure!(root_key(&self.root)? == key, DeleteError::Changed);
        let (records, directory) = match scope {
            LibraryDeleteScope::Tracks { ids } => {
                let records = self.store.inventory_records(key, ids).await?;
                ensure!(records.len() == ids.len(), DeleteError::Unavailable);
                (records, None)
            }
            LibraryDeleteScope::Album { track_id } => {
                let album = self
                    .library_album(track_id)
                    .await?
                    .ok_or(DeleteError::Unavailable)?;
                (album.tracks, Some(album.directory))
            }
        };
        ensure!(!records.is_empty(), DeleteError::Unavailable);
        let mut tracks = BTreeMap::new();
        for record in records {
            ensure!(
                matches!(
                    record.availability,
                    FileAvailability::Available | FileAvailability::Unreadable
                ),
                DeleteError::Unavailable
            );
            let (expected, cached) = self.store.inventory_read(key, &record.path).await?;
            let file = expected
                .filter(|file| file.id == record.id && file.revision == record.revision)
                .ok_or(DeleteError::Changed)?;
            let changed = cached.and_then(|cached| cached.media.cache.map(|cache| cache.changed));
            tracks.insert(record.path, Track { file, changed });
        }

        let protected = self
            .store
            .sources_for_root(key)
            .await?
            .into_iter()
            .map(|source| source.config.directory)
            .collect::<Vec<_>>();
        let root = self.root.clone();
        let binding = key.to_owned();
        let track_count = i64::try_from(tracks.len())?;
        let permit = self.refinement_reads.clone().acquire_owned().await?;
        let captured = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            ensure!(root_key(&root)? == binding, DeleteError::Changed);
            disk::capture(&root, &tracks, directory, &protected)
        })
        .await??;
        let mut links = Vec::new();
        for path in captured.regular_paths() {
            links.extend(self.store.managed_links(key, path).await?);
        }
        let root = self.root.clone();
        let binding = key.to_owned();
        let permit = self.refinement_reads.clone().acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let plan = captured.with_links(&root, links, track_count)?;
            ensure!(root_key(&root)? == binding, DeleteError::Changed);
            Ok(plan)
        })
        .await?
    }
}

impl DeletionPlan {
    fn fingerprint(&self, root: &str, scope: &LibraryDeleteScope) -> Result<String> {
        digest(&(
            root,
            scope,
            &self.directory,
            self.directory_manifest,
            &self.entries,
            &self.retained,
            &self.retained_members,
        ))
    }

    fn freeze(self) -> Result<(Vec<CleanupRecord>, Vec<CleanupTarget>, Vec<String>)> {
        let directory = self
            .directory
            .as_deref()
            .filter(|_| self.directory_manifest);
        let mut candidates = Vec::new();
        let mut members = Vec::new();
        let mut group = None;
        let mut targets = Vec::new();
        let mut paths = Vec::new();
        let group_id = directory.map(crate::domain::cleanup::entry_id);
        for (path, snapshot) in self.retained_members {
            let mut member = snapshot.member(&path);
            member.entry.selectable = false;
            if directory == Some(&path) {
                paths.push(path);
                group = Some(member);
            } else {
                members.push(member);
            }
        }
        for (path, snapshot) in self.entries {
            let kind = snapshot.kind;
            let member = snapshot.member(&path);
            let candidate_id = member.entry.id.clone();
            let target = match directory.filter(|directory| in_scope(directory, &path)) {
                Some(directory) if path != directory => {
                    members.push(member);
                    CleanupTarget {
                        candidate_id: group_id.clone().expect("album group"),
                        member_id: Some(candidate_id),
                    }
                }
                Some(_) => {
                    group = Some(member);
                    CleanupTarget {
                        candidate_id,
                        member_id: None,
                    }
                }
                None => {
                    let categories = if kind == LibraryDeleteKind::Lyrics {
                        vec![CleanupCategory::OrphanLyrics]
                    } else {
                        Vec::new()
                    };
                    candidates.push(record(member, categories, Vec::new())?);
                    CleanupTarget {
                        candidate_id,
                        member_id: None,
                    }
                }
            };
            let order = match kind {
                LibraryDeleteKind::ManagedLink | LibraryDeleteKind::Symlink => 0,
                LibraryDeleteKind::Audio => 1,
                LibraryDeleteKind::Lyrics | LibraryDeleteKind::Attachment => 2,
                LibraryDeleteKind::Directory => 3,
            };
            targets.push((
                order,
                std::cmp::Reverse(path.matches('/').count()),
                path.clone(),
                target,
            ));
            paths.push(path);
        }
        if let Some(group) = group {
            candidates.push(record(group, Vec::new(), members)?);
        }
        targets.sort_unstable_by(|left, right| {
            (&left.0, &left.1, &left.2).cmp(&(&right.0, &right.1, &right.2))
        });
        Ok((
            candidates,
            targets
                .into_iter()
                .map(|(_, _, _, target)| target)
                .collect(),
            paths,
        ))
    }
}

fn record(
    member: CleanupMember,
    categories: Vec<CleanupCategory>,
    members: Vec<CleanupMember>,
) -> Result<CleanupRecord> {
    Ok(CleanupRecord {
        candidate: CleanupCandidate {
            entry: member.entry,
            categories,
            status: CleanupStatus::Pending,
            findings: Vec::new(),
            member_count: i64::try_from(members.len())?,
        },
        stamp: member.stamp,
        members,
    })
}

fn digest(value: &impl Serialize) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(value)?)
        .to_hex()
        .to_string())
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn join(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}
