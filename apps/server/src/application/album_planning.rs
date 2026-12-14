use std::{fmt, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::{
    Application, albums::read_album_media, archive_albums::order::AlbumOrder,
    diagnostics::error_message, queue::Deferred,
};
use crate::{
    domain::{
        diagnostics::{AlbumAction, AlbumCause, AlbumPlan, FileError, FileErrorStage},
        jobs::{ItemStatus, JobItem},
        organization::{ReleaseIdentity, album_candidate, release_identities},
    },
    infrastructure::{
        discovery,
        filesystem::{
            FileIdentity, links,
            release_archive::{self as fs, Destination},
        },
        storage::AlbumDirectory,
    },
};

pub(super) fn normalized(path: &str) -> String {
    path.nfkc().flat_map(char::to_lowercase).collect()
}

#[derive(Debug)]
pub(super) struct UnreadableAudio;

impl fmt::Display for UnreadableAudio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cannot verify the release of existing audio")
    }
}

impl std::error::Error for UnreadableAudio {}

/// Evidence attached to a confirmed directory, never inferred from its name.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NamingEvidence {
    release: ReleaseIdentity,
    proposed: String,
    attempt: usize,
    witness: Option<String>,
    #[serde(default)]
    template: Option<String>,
}

fn evidence(row: &AlbumDirectory) -> Result<Option<NamingEvidence>> {
    row.evidence
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .context("Read registered album evidence")
}

/// The CAS inputs travel with the same durable intent as the physical move.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct FolderPlan {
    pub target: String,
    proposed: String,
    source: Option<String>,
    adjustment: Option<AlbumCause>,
    existing: Option<AlbumCause>,
    output: AlbumDirectory,
    previous: Vec<AlbumDirectory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registry_warning: Option<String>,
}

impl FolderPlan {
    pub fn same_target(&self, other: &Self) -> bool {
        self.target == other.target
    }

    pub fn needs_merge(&self) -> bool {
        self.existing.is_some() && self.source.as_ref() != Some(&self.target)
    }

    pub fn merge_notice(&self, retained: &[String]) -> AlbumPlan {
        AlbumPlan {
            source: self.source.clone().expect("archive has a source"),
            proposed: self.proposed.clone(),
            target: self.target.clone(),
            action: AlbumAction::Merge,
            cause: self
                .adjustment
                .or(self.existing)
                .unwrap_or(AlbumCause::RetainedEntries),
            retained: retained.to_vec(),
        }
    }

    pub fn annotate(&self, item: &mut JobItem) {
        self.annotate_output(item, None);
    }

    pub fn annotate_output(&self, item: &mut JobItem, physical_source: Option<&str>) {
        if item.status != ItemStatus::Updated {
            return;
        }
        if let Some(message) = &self.registry_warning {
            item.details
                .get_or_insert_with(Box::default)
                .file_errors
                .push(FileError {
                    stage: FileErrorStage::Plan,
                    message: message.clone(),
                });
        }
        let (action, cause, reason) = if let Some(cause) = self.adjustment {
            (AlbumAction::Disambiguate, cause, "album_disambiguated")
        } else if self.existing == Some(AlbumCause::SameRelease) {
            (AlbumAction::Join, AlbumCause::SameRelease, "album_joined")
        } else {
            return;
        };
        item.reason.get_or_insert_with(|| reason.to_owned());
        let plan = AlbumPlan {
            source: self.source.clone().unwrap_or_else(|| {
                physical_source
                    .unwrap_or(&item.path)
                    .rsplit_once('/')
                    .map_or("", |(parent, _)| parent)
                    .to_owned()
            }),
            proposed: self.proposed.clone(),
            target: self.target.clone(),
            action,
            cause,
            retained: Vec::new(),
        };
        let details = item.details.get_or_insert_with(Box::default);
        if let Some(first) = &details.album_plan {
            if *first != plan && !details.other_album_plans.contains(&plan) {
                details.other_album_plans.push(plan);
            }
        } else {
            details.album_plan = Some(plan);
        }
    }
}

struct FolderRequest<'a> {
    destination: &'a str,
    proposed: &'a str,
    release: &'a ReleaseIdentity,
    reserved: &'a [FolderPlan],
    archive: Option<ArchiveSource<'a>>,
}

pub(super) struct ArchiveSource<'a> {
    pub path: &'a str,
    pub template: &'a str,
    pub order: &'a AlbumOrder,
    pub registration: Option<AlbumDirectory>,
    pub witness: String,
}

impl ArchiveSource<'_> {
    pub fn confirmed_naming(&self, release: &ReleaseIdentity) -> Result<Option<ReleaseIdentity>> {
        let Some(prior) = self
            .registration
            .as_ref()
            .map(evidence)
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        let witnessed = prior.witness.as_ref() == Some(&self.witness);
        let same_id = release.key().starts_with("mb:") && release.key() == prior.release.key();
        if (same_id || witnessed) && release.same_release(&prior.release) {
            return Ok(Some(prior.release));
        }
        Ok(None)
    }
}

struct ObservedFolder {
    path: String,
    existing: Option<AlbumCause>,
    registration: Option<AlbumDirectory>,
}

enum Candidate {
    Usable(ObservedFolder),
    Taken(AlbumCause),
}

impl Application {
    pub(super) async fn group_folder(
        &self,
        destination: &str,
        proposed: &str,
        release: &ReleaseIdentity,
        reserved: &[FolderPlan],
    ) -> Result<FolderPlan> {
        self.choose_folder(FolderRequest {
            destination,
            proposed,
            release,
            reserved,
            archive: None,
        })
        .await
    }

    pub(super) async fn archive_folder(
        &self,
        destination: &str,
        proposed: &str,
        release: &ReleaseIdentity,
        source: ArchiveSource<'_>,
    ) -> Result<FolderPlan> {
        self.choose_folder(FolderRequest {
            destination,
            proposed,
            release,
            reserved: &[],
            archive: Some(source),
        })
        .await
    }

    async fn registered_folder(
        &self,
        request: &FolderRequest<'_>,
    ) -> Result<Option<ObservedFolder>> {
        let root = self.inventory_root_key()?;
        let release = request.release;
        let destination = request.destination;
        let exact = self
            .store
            .album_by_key(root, destination, &release.key())
            .await?;
        // A partial date or a newly embedded MBID can change the lookup key.
        let mut candidates = self
            .store
            .album_candidates(root, destination, &release.normalized_title())
            .await?;
        if let Some(row) = exact {
            candidates.retain(|other| other != &row);
            candidates.insert(0, row);
        }
        for row in candidates {
            if request
                .reserved
                .iter()
                .any(|p| p.output.normalized_path == row.normalized_path)
            {
                continue;
            }
            if let Some(old) = evidence(&row)?
                && !release.same_release(&old.release)
            {
                continue;
            }
            let observed = self
                .observe_folder(destination, &row.directory, release)
                .await?;
            if let Candidate::Usable(folder) = observed
                && folder.registration.as_ref() == Some(&row)
                && folder.existing == Some(AlbumCause::SameRelease)
            {
                return Ok(Some(folder));
            }
        }
        Ok(None)
    }

    async fn resolve_candidate(
        &self,
        request: &FolderRequest<'_>,
    ) -> Result<(ObservedFolder, usize, Option<AlbumCause>)> {
        if request.archive.is_none()
            && let Some(folder) = self.registered_folder(request).await?
        {
            return Ok((folder, 0, None));
        }
        let mut first_conflict = None;
        let destination = request.destination;
        let proposed = request.proposed;
        let release = request.release;
        let archive = request.archive.as_ref();
        let suffix = Path::new(proposed)
            .strip_prefix(destination)?
            .to_str()
            .context("Invalid album path")?;
        let source = archive.map(|source| source.path);
        let prior = archive
            .and_then(|source| source.registration.as_ref())
            .map(evidence)
            .transpose()?
            .flatten();
        // A vacated lower number is not a reason to rename a settled album.
        // The stored proposal applies only to the exact same template and
        // destination, and must still render the current on-disk path.
        let mut attempt = match (archive, prior) {
            (Some(source), Some(previous))
                if previous.proposed == proposed
                    && previous.template.as_deref() == Some(source.template)
                    && previous.attempt > 0
                    && source.registration.as_ref().is_some_and(|row| {
                        row.destination == destination && row.directory == source.path
                    })
                    && release.same_release(&previous.release)
                    && album_candidate(suffix, release, previous.attempt).is_some_and(|name| {
                        Path::new(destination).join(name) == Path::new(source.path)
                    }) =>
            {
                previous.attempt
            }
            _ => 0,
        };
        let folder = loop {
            let name = album_candidate(suffix, release, attempt)
                .context("Album directory name is too long")?;
            let candidate = if destination.is_empty() {
                name
            } else {
                format!("{destination}/{name}")
            };
            if source == Some(candidate.as_str()) {
                break ObservedFolder {
                    path: candidate,
                    existing: None,
                    registration: None,
                };
            }
            if let Some(archive) = archive
                && let Some(wait) = archive.order.dependency(archive.path, proposed, &candidate)
            {
                return Err(wait.into());
            }
            let occupied = if request
                .reserved
                .iter()
                .any(|p| p.output.normalized_path == normalized(&candidate))
            {
                AlbumCause::DifferentRelease
            } else {
                match self
                    .observe_folder(destination, &candidate, release)
                    .await?
                {
                    Candidate::Usable(folder) => break folder,
                    Candidate::Taken(cause) => cause,
                }
            };
            first_conflict.get_or_insert(occupied);
            attempt += 1;
        };
        Ok((folder, attempt, first_conflict))
    }

    async fn choose_folder(&self, request: FolderRequest<'_>) -> Result<FolderPlan> {
        let (folder, attempt, adjustment) = self.resolve_candidate(&request).await?;
        let FolderRequest {
            destination,
            release,
            proposed,
            archive,
            ..
        } = request;
        let source = archive.as_ref().map(|source| source.path);
        let root = self.inventory_root_key()?;
        let mut previous = Vec::new();
        if let Some(row) = archive
            .as_ref()
            .and_then(|source| source.registration.as_ref())
        {
            previous.push(row.clone());
        }
        if let Some(row) = &folder.registration {
            previous.push(row.clone());
        }
        let mut registry_warning = None;
        // Check the old registration independently of the template target.
        // A successful move or merge can supersede it if verified. If it
        // cannot be verified, preserve it and report the reason.
        if archive.is_some()
            && let Some(row) = self
                .store
                .album_by_key(root, destination, &release.key())
                .await?
            && !previous.contains(&row)
            && source != Some(folder.path.as_str())
        {
            match self
                .observe_folder(destination, &row.directory, release)
                .await
            {
                Ok(Candidate::Usable(checked)) if checked.registration.as_ref() == Some(&row) => {
                    previous.push(row);
                }
                Ok(_) => {
                    if self
                        .store
                        .album_by_key(root, destination, &release.key())
                        .await?
                        .is_some()
                    {
                        registry_warning = Some(format!(
                            "Kept the registration for {:?} because its release could not be verified",
                            row.directory
                        ));
                    }
                }
                Err(error) => {
                    registry_warning = Some(error_message(&error.context(format!(
                        "Kept the registration for {:?} because its contents could not be verified",
                        row.directory
                    ))));
                }
            }
        }
        let mut naming = NamingEvidence {
            release: release.clone(),
            proposed: proposed.to_owned(),
            attempt,
            witness: archive.as_ref().map(|source| source.witness.clone()),
            template: archive.as_ref().map(|source| source.template.to_owned()),
        };
        if archive.is_none()
            && let Some(row) = &folder.registration
            && let Some(old) = evidence(row)?
        {
            naming = old;
        }
        let output = AlbumDirectory {
            destination: destination.into(),
            release_key: naming.release.key(),
            normalized_path: normalized(&folder.path),
            directory: folder.path.clone(),
            normalized_title: Some(naming.release.normalized_title()),
            revision: Uuid::new_v4().to_string(),
            evidence: Some(serde_json::to_string(&naming)?),
        };
        Ok(FolderPlan {
            target: folder.path,
            proposed: proposed.into(),
            source: source.map(str::to_owned),
            adjustment,
            existing: folder.existing,
            output,
            previous,
            registry_warning,
        })
    }

    pub(super) async fn confirm_folder(&self, plan: &FolderPlan) -> Result<()> {
        if plan.registry_warning.is_some() {
            return Ok(());
        }
        let root = self.inventory_root_key()?;
        if !self
            .store
            .confirm_album_directory(root, &plan.output, &plan.previous)
            .await?
        {
            // A newer acknowledged write has already superseded this plan.
            // Its association must survive a late replay of the older move.
            tracing::debug!(target=%plan.target, "album mapping changed while acknowledging an earlier move");
        }
        Ok(())
    }

    /// A previous successful member fixes the destination for the rest of
    /// this merge. Recheck disk contents even if the registration is unchanged.
    pub(super) async fn merge_target_valid(&self, plan: &FolderPlan) -> Result<bool> {
        let naming = evidence(&plan.output)?.context("Missing release evidence for merge")?;
        let candidate = self
            .observe_folder(&plan.output.destination, &plan.target, &naming.release)
            .await?;
        Ok(matches!(candidate, Candidate::Usable(folder) if folder.path == plan.target))
    }

    async fn probe_album(&self, destination: &str, proposed: &str) -> Result<Destination> {
        let root = self.root.clone();
        let anchor = destination.to_owned();
        let path = proposed.to_owned();
        let probe = spawn_blocking(move || fs::probe_destination(&root, &anchor, &path)).await?;
        match probe {
            Err(error) if fs::inventory_rejection(&error) == fs::CHANGED => {
                Err(Deferred::busy_path(proposed))
            }
            result => result.with_context(|| format!("Inspect album destination {proposed:?}")),
        }
    }

    async fn observe_folder(
        &self,
        destination: &str,
        proposed: &str,
        release: &ReleaseIdentity,
    ) -> Result<Candidate> {
        let root = self.inventory_root_key()?;
        let registration = self
            .store
            .album_by_path(root, &normalized(proposed))
            .await?;
        let mut files = vec![];
        let (path, existing, physical) = match self.probe_album(destination, proposed).await? {
            Destination::Missing(path) => (path, None, 0),
            Destination::Occupied(path) => {
                ensure!(
                    normalized(&path) == normalized(proposed),
                    "A non-directory blocks the album path at {path:?}"
                );
                return Ok(Candidate::Taken(AlbumCause::Occupied));
            }
            Destination::Ambiguous(paths) => {
                ensure!(
                    paths
                        .iter()
                        .all(|path| normalized(path) == normalized(proposed)),
                    "Ambiguous destination parent: {paths:?}"
                );
                return Ok(Candidate::Taken(AlbumCause::Occupied));
            }
            Destination::Directory(dir) => {
                let physical = dir.audio.len();
                files = dir.audio;
                for path in dir.symlinks {
                    let Some(link) = self.store.managed_link(root, &path).await? else {
                        continue;
                    };
                    let receipt: links::Receipt = serde_json::from_str(&link.receipt)?;
                    let root = self.root.clone();
                    let verified = spawn_blocking(move || {
                        if receipt.link_path() == path
                            && links::verify(
                                &root,
                                &receipt,
                                &link.target_path,
                                receipt.target_identity(),
                            )?
                        {
                            return Ok(Some((link.target_path, receipt.target_identity().clone())));
                        }
                        anyhow::Ok(None)
                    })
                    .await??;
                    if let Some((target, identity)) = verified {
                        files.push((target, identity));
                    }
                }
                let cause = if !files.is_empty() {
                    AlbumCause::SameRelease
                } else if dir.is_empty {
                    AlbumCause::ExistingFolder
                } else {
                    AlbumCause::RetainedEntries
                };
                (dir.path, Some(cause), physical)
            }
        };
        let audio = self.folder_releases(&files).await?;
        let mut valid = None;
        let mut known = None;
        if let Some(row) = registration {
            let old = evidence(&row)?;
            if audio[..physical].iter().flatten().any(|member| {
                member.matches_key(&row.release_key)
                    || old
                        .as_ref()
                        .is_some_and(|old| old.release.same_release(member))
            }) {
                known = old;
                valid = Some(row);
            } else if audio[..physical]
                .iter()
                .all(|releases| !releases.is_empty())
            {
                self.store.release_album_directory(root, &row).await?;
            }
        }
        if !audio.is_empty() {
            let mut members = vec![release];
            if let Some(old) = &known {
                members.push(&old.release);
            }
            for releases in &audio {
                let Some(member) = releases.iter().find(|member| member.same_release(release))
                else {
                    return Ok(Candidate::Taken(AlbumCause::DifferentRelease));
                };
                members.push(member);
            }
            if !ReleaseIdentity::compatible_set(members) {
                return Ok(Candidate::Taken(AlbumCause::DifferentRelease));
            }
        }
        Ok(Candidate::Usable(ObservedFolder {
            path,
            existing,
            registration: valid,
        }))
    }

    async fn folder_releases(
        &self,
        files: &[(String, FileIdentity)],
    ) -> Result<Vec<Vec<ReleaseIdentity>>> {
        let mut releases = Vec::with_capacity(files.len());
        for chunk in files.chunks(128) {
            let paths: Vec<_> = chunk.iter().map(|(path, _)| path.as_str()).collect();
            let cache = self
                .store
                .album_media_cache(self.inventory_root_key()?, &paths)
                .await?;
            let root = self.root.clone();
            let page = chunk.to_vec();
            let observed = spawn_blocking(move || {
                page.into_iter()
                    .map(|(path, identity)| {
                        match read_album_media(&root, &path, &identity, cache.get(&path)) {
                            Ok((media, _)) => Ok(release_identities(
                                &media.cache.context("Missing album tags")?.albums,
                            )),
                            Err(error)
                                if error.is::<discovery::ScanReadBusy>()
                                    || error.is::<discovery::ReadChanged>() =>
                            {
                                Err(Deferred::busy_path(&path))
                            }
                            Err(error) => Err(error
                                .context(format!("Read destination audio {path:?}"))
                                .context(UnreadableAudio)),
                        }
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await??;
            releases.extend(observed);
        }
        Ok(releases)
    }
}
