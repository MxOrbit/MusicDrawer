use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
};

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
        organization::{
            AlbumRule, DiscMode, ReleaseIdentity, album_candidate, album_root_for, music_releases,
            release_identities,
        },
    },
    infrastructure::{
        discovery,
        filesystem::{
            FileIdentity, links, open_directory,
            release_archive::{self as fs, Destination},
        },
        storage::{AlbumDirectory, ArchiveOutputRecord},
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_identity: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    discs: BTreeSet<String>,
    #[serde(default)]
    verified_multi_disc: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    disc_templates: Vec<String>,
}

pub(super) fn disc_templates(rule: &AlbumRule) -> Vec<String> {
    if rule.disc_mode != DiscMode::Custom {
        return Vec::new();
    }
    rule.disc_template
        .iter()
        .chain(&rule.fallback_disc)
        .cloned()
        .collect()
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct MusicFolder {
    pub source: String,
    pub container: Option<String>,
    pub disc: Option<String>,
    #[serde(default)]
    pub templates: Vec<String>,
    #[serde(default)]
    pub verified_multi_disc: bool,
    #[serde(default)]
    pub link_template: Option<LinkFolderTemplate>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct LinkFolderTemplate {
    directory: String,
    custom: bool,
    fallback: Option<String>,
}

impl LinkFolderTemplate {
    pub fn from_rule(rule: &AlbumRule) -> Option<Self> {
        (rule.output == crate::domain::organization::ArchiveOutput::Link).then(|| Self {
            directory: rule.directory_template.clone(),
            custom: rule.custom_directory,
            fallback: rule.fallback_directory.clone(),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct LinkFolderProof {
    link_folder: LinkFolderEvidence,
}

#[derive(Serialize, Deserialize)]
struct LinkFolderEvidence {
    directory: String,
    source_identity: String,
    #[serde(default)]
    container_identity: Option<String>,
    template: LinkFolderTemplate,
    release: ReleaseIdentity,
    attempt: usize,
}

fn evidence(row: &AlbumDirectory) -> Result<Option<NamingEvidence>> {
    row.evidence
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .context("Read registered album evidence")
}

fn includes_member(row: &AlbumDirectory, path: &str) -> Result<bool> {
    let Some((parent, _)) = path.rsplit_once('/') else {
        return Ok(false);
    };
    if row.directory == parent || album_root_for(path) == row.directory {
        return Ok(true);
    }
    let Some(disc) = parent
        .strip_prefix(&row.directory)
        .and_then(|suffix| suffix.strip_prefix('/'))
    else {
        return Ok(false);
    };
    Ok(evidence(row)?.is_some_and(|prior| prior.discs.contains(disc)))
}

/// The CAS inputs travel with the same durable intent as the physical move.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct FolderPlan {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_directory: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    disc_templates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    container_identity: Option<String>,
    proposed: String,
    source: Option<String>,
    adjustment: Option<AlbumCause>,
    existing: Option<AlbumCause>,
    pub output: AlbumDirectory,
    previous: Vec<AlbumDirectory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registry_warning: Option<String>,
}

impl FolderPlan {
    /// A link-only directory has no physical album registration. Its live
    /// members still have to match the planned edition.
    pub(in crate::application) fn for_link_validation(&self) -> Self {
        let mut plan = self.clone();
        plan.container_identity = None;
        plan
    }

    pub fn disc_templates(&self) -> &[String] {
        &self.disc_templates
    }

    pub fn same_target(&self, other: &Self) -> bool {
        self.target == other.target
            && self.member_directory == other.member_directory
            && self.container_identity == other.container_identity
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
    music: Option<&'a MusicFolder>,
}

impl FolderRequest<'_> {
    fn source(&self) -> Option<&str> {
        self.archive
            .as_ref()
            .map(|source| source.path)
            .or_else(|| self.music.map(|music| music.source.as_str()))
    }

    fn container(&self) -> Option<&str> {
        self.music.and_then(|music| music.container.as_deref())
    }

    fn disc(&self) -> Option<&str> {
        self.music.and_then(|music| music.disc.as_deref())
    }

    fn templates(&self) -> &[String] {
        self.music.map_or(&[], |music| music.templates.as_slice())
    }

    fn reserves(&self, path: &str) -> bool {
        let key = normalized(path);
        self.reserved
            .iter()
            .any(|plan| plan.output.normalized_path == key)
    }

    fn primary_container(&self) -> Result<Option<String>> {
        let Some(primary) = self.reserved.first().filter(|_| self.container().is_some()) else {
            return Ok(None);
        };
        Ok(evidence(&primary.output)?
            .and_then(|prior| prior.original_container.or(prior.container)))
    }

    fn same_container(&self, directory: &str, prior: &NamingEvidence) -> Result<bool> {
        if prior.container.as_deref() == self.container()
            || (self.container().is_some()
                && (prior.original_container.as_deref() == self.container()
                    || (self.source() == Some(directory)
                        && prior.target_identity.as_deref() == self.container())))
        {
            return Ok(true);
        }
        let Some(primary) = self.primary_container()? else {
            return Ok(false);
        };
        Ok(prior
            .original_container
            .as_ref()
            .or(prior.container.as_ref())
            == Some(&primary))
    }

    async fn accepts(&self, app: &Application, folder: &ObservedFolder) -> Result<bool> {
        let Some(container) = self.container() else {
            return Ok(true);
        };
        if self.source() == Some(folder.path.as_str())
            || folder.existing != Some(AlbumCause::SameRelease)
        {
            return Ok(true);
        }
        if !folder.physical {
            // A link-only output has no album row. Its verified audio links
            // attest to the physical source set or to the planned primary.
            let mut checked = BTreeSet::new();
            for (alias, target) in &folder.aliases {
                if let Some(primary) = self.reserved.first()
                    && includes_member(&primary.output, target)?
                {
                    continue;
                }
                let album = album_root_for(target);
                if checked.contains(&album) {
                    continue;
                }
                if app.directory_identity(&album).await? == container {
                    checked.insert(album);
                    continue;
                }
                // Tracks in mixed subfolders are grouped under the input
                // root. The physical parent alone cannot recover that group.
                if let Some(record) = app
                    .store
                    .archive_output(app.inventory_root_key()?, alias)
                    .await?
                    && Path::new(target).starts_with(&record.source)
                    && let Ok(LinkFolderProof { link_folder: proof }) =
                        serde_json::from_str(&record.proof)
                    && proof.directory == folder.path
                    && proof.container_identity.as_deref() == Some(container)
                    && proof.release.same_release(self.release)
                    && app.directory_identity(&record.source).await? == proof.source_identity
                {
                    continue;
                }
                // A registered source can have a custom disc layout.
                let Some(source) = app.music_registration(target).await? else {
                    return Ok(false);
                };
                if app.directory_identity(&source.directory).await? != container {
                    return Ok(false);
                }
            }
            return Ok(!folder.aliases.is_empty());
        }
        let previous = folder
            .registration
            .as_ref()
            .map(evidence)
            .transpose()?
            .flatten();
        match previous {
            Some(prior) => self.same_container(&folder.path, &prior),
            None => Ok(false),
        }
    }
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
    physical: bool,
    disc: Option<String>,
    aliases: Vec<(String, String)>,
    multi_disc: bool,
    observed_discs: BTreeSet<String>,
}

enum Candidate {
    Usable(Box<ObservedFolder>),
    Taken(AlbumCause),
}

impl Application {
    async fn directory_identity(&self, path: &str) -> Result<String> {
        let root = self.root.clone();
        let path = path.to_owned();
        spawn_blocking(move || {
            let directory = open_directory(&root, &path)?;
            let file = std::fs::File::from(directory.as_fd().try_clone_to_owned()?);
            let metadata = file.metadata()?;
            let birth = metadata.created().ok();
            let ancestry = birth.is_none().then_some(&directory.ancestors);
            let encoded = serde_json::to_vec(&(metadata.dev(), metadata.ino(), birth, ancestry))?;
            Ok(format!("dir:{}", blake3::hash(&encoded)))
        })
        .await?
    }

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
            music: None,
        })
        .await
    }

    pub(super) async fn music_folder(
        &self,
        destination: &str,
        proposed: &str,
        release: &ReleaseIdentity,
        music: &MusicFolder,
        reserved: &[FolderPlan],
    ) -> Result<FolderPlan> {
        let mut music = music.clone();
        if let Some(container) = &music.container {
            music.container = Some(self.directory_identity(container).await?);
        }
        self.choose_folder(FolderRequest {
            destination,
            proposed,
            release,
            reserved,
            archive: None,
            music: Some(&music),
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
            music: None,
        })
        .await
    }

    pub(super) async fn music_registration(&self, path: &str) -> Result<Option<AlbumDirectory>> {
        self.album_registration_for_path(self.inventory_root_key()?, path)
            .await
    }

    pub(super) async fn album_registration_for_path(
        &self,
        root: &str,
        path: &str,
    ) -> Result<Option<AlbumDirectory>> {
        let ancestors = path
            .match_indices('/')
            .map(|(index, _)| normalized(&path[..index]))
            .collect::<Vec<_>>();
        for row in self.store.album_ancestors(root, &ancestors).await? {
            if includes_member(&row, path)? && self.current_album_directory(&row).await? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    async fn current_album_directory(&self, row: &AlbumDirectory) -> Result<bool> {
        let Some(expected) = evidence(row)?.and_then(|prior| prior.target_identity) else {
            return Ok(true);
        };
        match self.directory_identity(&row.directory).await {
            Ok(found) => Ok(found == expected),
            Err(error)
                if error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn music_prior(
        &self,
        path: &str,
        release: &ReleaseIdentity,
    ) -> Result<Option<ReleaseIdentity>> {
        let Some(row) = self.music_registration(path).await? else {
            return Ok(None);
        };
        let Some(old) = evidence(&row)? else {
            return Ok(None);
        };
        if !release.same_release(&old.release) {
            return Ok(None);
        }
        let candidate = self
            .observe_folder(&row.destination, &row.directory, release, None, &[])
            .await?;
        Ok(match candidate {
            Candidate::Usable(folder) if folder.registration.as_ref() == Some(&row) => {
                Some(old.release)
            }
            _ => None,
        })
    }

    async fn album_registrations(
        &self,
        destination: &str,
        release: &ReleaseIdentity,
        container: Option<&str>,
    ) -> Result<Vec<AlbumDirectory>> {
        let root = self.inventory_root_key()?;
        let exact = self
            .store
            .album_by_container(root, destination, &release.key(), container)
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
        Ok(candidates)
    }

    /// A member without a release ID must agree with both its incoming
    /// sponsor and the actual album it would leave behind.
    pub(super) async fn music_peer_eligible(
        &self,
        job: &crate::domain::jobs::Job,
        folder: &str,
        source: &ReleaseIdentity,
    ) -> Result<bool> {
        let Some(rule) = job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
        else {
            return Ok(false);
        };
        let Some(destination) = &rule.destination else {
            return Ok(false);
        };
        if folder == destination || !std::path::Path::new(folder).starts_with(destination) {
            return Ok(false);
        }
        match self
            .observe_folder(destination, folder, source, None, &disc_templates(rule))
            .await
        {
            Ok(Candidate::Usable(found)) => Ok(found.physical),
            Ok(Candidate::Taken(_)) => Ok(false),
            Err(error) if error.is::<UnreadableAudio>() => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn music_multi_disc(
        &self,
        destination: &str,
        release: &ReleaseIdentity,
        container: Option<&str>,
        rule: &AlbumRule,
    ) -> Result<bool> {
        let templates = disc_templates(rule);
        let identity = match container {
            Some(path) => Some(self.directory_identity(path).await?),
            None => None,
        };
        let candidates = self
            .album_registrations(destination, release, identity.as_deref())
            .await?;
        for row in candidates {
            let prior = evidence(&row)?;
            if prior
                .as_ref()
                .is_some_and(|prior| !release.same_release(&prior.release))
            {
                continue;
            }
            if let Some(identity) = &identity
                && !prior.as_ref().is_some_and(|prior| {
                    prior.container.as_ref() == Some(identity)
                        || prior.original_container.as_ref() == Some(identity)
                        || prior.target_identity.as_ref() == Some(identity)
                })
            {
                continue;
            }
            if let Candidate::Usable(folder) = self
                .observe_folder(destination, &row.directory, release, None, &templates)
                .await?
                && folder.registration.as_ref() == Some(&row)
                && (folder.multi_disc
                    || prior.is_some_and(|old| {
                        old.verified_multi_disc && old.release.key() == release.key()
                    }))
            {
                return Ok(true);
            }
        }
        if let Ok(proposed) = rule.directory(release)
            && proposed != destination
            && (container.is_none() || container == Some(proposed.as_str()))
            && let Candidate::Usable(folder) = self
                .observe_folder(destination, &proposed, release, None, &templates)
                .await?
        {
            return Ok(folder.multi_disc);
        }
        Ok(false)
    }

    async fn registered_folder(
        &self,
        request: &FolderRequest<'_>,
        suffix: &str,
    ) -> Result<Option<(ObservedFolder, usize)>> {
        if let Some(found) = self.linked_folder(request, suffix).await? {
            return Ok(Some(found));
        }
        let destination = request.destination;
        let release = request.release;
        let candidates = self
            .album_registrations(destination, release, request.container())
            .await?;
        for row in candidates {
            if request
                .reserved
                .iter()
                .any(|p| p.output.normalized_path == row.normalized_path)
            {
                continue;
            }
            let old = evidence(&row)?;
            if old
                .as_ref()
                .is_some_and(|prior| !release.same_release(&prior.release))
            {
                continue;
            }
            if request.music.is_none()
                && old.as_ref().is_some_and(|prior| prior.container.is_some())
            {
                continue;
            }
            let mut attempt = 0;
            if request.music.is_some() {
                let Some(prior) = old else {
                    continue;
                };
                if prior.attempt == 0
                    || prior.proposed != request.proposed
                    || !request.same_container(&row.directory, &prior)?
                    || !album_candidate(suffix, &prior.release, prior.attempt).is_some_and(|name| {
                        normalized(&Path::new(destination).join(name).to_string_lossy())
                            == row.normalized_path
                    })
                {
                    continue;
                }
                attempt = prior.attempt;
            }
            let observed = self
                .observe_folder(
                    destination,
                    &row.directory,
                    release,
                    request.disc(),
                    request.templates(),
                )
                .await?;
            if let Candidate::Usable(folder) = observed
                && folder.registration.as_ref() == Some(&row)
                && folder.existing == Some(AlbumCause::SameRelease)
            {
                return Ok(Some((*folder, attempt)));
            }
        }
        Ok(None)
    }

    async fn linked_folder(
        &self,
        request: &FolderRequest<'_>,
        suffix: &str,
    ) -> Result<Option<(ObservedFolder, usize)>> {
        let Some(music) = request.music else {
            return Ok(None);
        };
        let Some(template) = &music.link_template else {
            return Ok(None);
        };
        let root = self.inventory_root_key()?;
        let records = self
            .store
            .archive_outputs(root, &music.source, request.proposed)
            .await?;
        if records.is_empty() {
            return Ok(None);
        }
        let source_identity = self.directory_identity(&music.source).await?;
        let mut candidates = BTreeMap::<_, BTreeSet<_>>::new();
        for record in records {
            let Ok(LinkFolderProof { link_folder: proof }) = serde_json::from_str(&record.proof)
            else {
                continue;
            };
            if proof.template != *template
                || proof.source_identity != source_identity
                || !proof.release.same_release(request.release)
                || request.reserves(&proof.directory)
                || !album_candidate(suffix, &proof.release, proof.attempt).is_some_and(|name| {
                    normalized(&Path::new(request.destination).join(name).to_string_lossy())
                        == normalized(&proof.directory)
                })
            {
                continue;
            }
            candidates
                .entry((proof.attempt, proof.directory))
                .or_default()
                .insert(record.target);
        }
        for ((attempt, path), links) in candidates {
            let Candidate::Usable(folder) = self
                .observe_folder(
                    request.destination,
                    &path,
                    request.release,
                    request.disc(),
                    request.templates(),
                )
                .await?
            else {
                continue;
            };
            if folder.aliases.iter().any(|(alias, target)| {
                links.contains(alias) && Path::new(target).starts_with(&music.source)
            }) && request.accepts(self, &folder).await?
            {
                return Ok(Some((*folder, attempt)));
            }
        }
        Ok(None)
    }

    pub(super) async fn record_link_folder(
        &self,
        plan: &FolderPlan,
        music: &MusicFolder,
        receipt: &links::Receipt,
    ) -> Result<()> {
        let Some(template) = &music.link_template else {
            return Ok(());
        };
        ensure!(
            Path::new(receipt.link_path()).starts_with(&plan.target)
                && Path::new(receipt.target_path()).starts_with(&music.source),
            "Verified album link lies outside its planned source or destination"
        );
        let naming = evidence(&plan.output)?.context("Missing album link naming evidence")?;
        let record = ArchiveOutputRecord {
            source: music.source.clone(),
            proposed: plan.proposed.clone(),
            target: receipt.link_path().to_owned(),
            proof: serde_json::to_string(&LinkFolderProof {
                link_folder: LinkFolderEvidence {
                    directory: plan.target.clone(),
                    source_identity: self.directory_identity(&music.source).await?,
                    container_identity: plan.container_identity.clone(),
                    template: template.clone(),
                    release: naming.release,
                    attempt: naming.attempt,
                },
            })?,
        };
        let root = self.inventory_root_key()?;
        let previous = self.store.archive_output(root, &record.target).await?;
        ensure!(
            previous.as_ref() == Some(&record)
                || self
                    .store
                    .save_archive_output(root, &record, previous.as_ref())
                    .await?,
            "Album link naming evidence changed before confirmation"
        );
        Ok(())
    }

    pub(crate) async fn verify_link_folder_output(
        &self,
        record: &ArchiveOutputRecord,
    ) -> Result<bool> {
        let LinkFolderProof { link_folder: proof } = serde_json::from_str(&record.proof)?;
        let key = self.inventory_root_key()?;
        let Some(receipt) = self
            .store
            .managed_link(key, &record.target)
            .await?
            .and_then(|link| link.proven_receipt())
        else {
            return Ok(false);
        };
        if !Path::new(receipt.link_path()).starts_with(&proof.directory)
            || !Path::new(receipt.target_path()).starts_with(&record.source)
        {
            return Ok(false);
        }
        let root = self.root.clone();
        if !spawn_blocking(move || {
            anyhow::Ok(links::owns_alias(&root, &receipt)? && links::owns_target(&root, &receipt)?)
        })
        .await??
        {
            return Ok(false);
        }
        Ok(self.directory_identity(&record.source).await? == proof.source_identity)
    }

    async fn resolve_candidate(
        &self,
        request: &FolderRequest<'_>,
    ) -> Result<(ObservedFolder, usize, Option<AlbumCause>)> {
        let mut first_conflict = None;
        let destination = request.destination;
        let proposed = request.proposed;
        let release = request.release;
        let archive = request.archive.as_ref();
        let suffix = Path::new(proposed)
            .strip_prefix(destination)?
            .to_str()
            .context("Invalid album path")?;
        if archive.is_none()
            && let Some((folder, attempt)) = self.registered_folder(request, suffix).await?
        {
            return Ok((folder, attempt, None));
        }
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
                    physical: false,
                    disc: None,
                    aliases: Vec::new(),
                    multi_disc: false,
                    observed_discs: BTreeSet::new(),
                };
            }
            if let Some(archive) = archive
                && let Some(wait) = archive.order.dependency(archive.path, proposed, &candidate)
            {
                return Err(wait.into());
            }
            let occupied = if request.reserves(&candidate) {
                AlbumCause::DifferentRelease
            } else {
                match self
                    .observe_folder(
                        destination,
                        &candidate,
                        release,
                        request.disc(),
                        request.templates(),
                    )
                    .await?
                {
                    Candidate::Usable(folder) if request.accepts(self, &folder).await? => {
                        break *folder;
                    }
                    Candidate::Usable(_) => AlbumCause::Occupied,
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
        let container = request.container().map(str::to_owned);
        let primary_container = request.primary_container()?;
        let source = request.source().map(str::to_owned);
        let FolderRequest {
            destination,
            release,
            proposed,
            archive,
            music,
            ..
        } = request;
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
        if (archive.is_some() || music.is_some())
            && let Some(row) = self
                .store
                .album_by_container(root, destination, &release.key(), container.as_deref())
                .await?
            && !previous.contains(&row)
            && (music.is_some() || source.as_deref() != Some(folder.path.as_str()))
        {
            match self
                .observe_folder(destination, &row.directory, release, None, &[])
                .await
            {
                Ok(Candidate::Usable(checked)) if checked.registration.as_ref() == Some(&row) => {
                    previous.push(row);
                }
                Ok(_) => {
                    if self
                        .store
                        .album_by_container(root, destination, &release.key(), container.as_deref())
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
            original_container: primary_container
                .filter(|origin| Some(origin) != container.as_ref()),
            container: container.clone(),
            target_identity: None,
            discs: BTreeSet::new(),
            disc_templates: music
                .map(|music| music.templates.clone())
                .unwrap_or_default(),
            verified_multi_disc: music.is_some_and(|music| music.verified_multi_disc),
        };
        if let Some(row) = &folder.registration
            && let Some(old) = evidence(row)?
        {
            if archive.is_none() && music.is_none() {
                naming = old;
            } else {
                if naming.container.is_some() && naming.original_container.is_none() {
                    naming.original_container = old
                        .original_container
                        .or(old.container)
                        .filter(|origin| Some(origin) != naming.container.as_ref());
                }
                if old.release.key() == release.key() {
                    naming.verified_multi_disc |= old.verified_multi_disc;
                }
                naming.discs = old.discs;
            }
        }
        naming.discs.extend(folder.observed_discs);
        if let Some(disc) = &folder.disc {
            naming.discs.insert(disc.clone());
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
            disc_templates: naming.disc_templates,
            container_identity: container,
            member_directory: music.map(|_| match folder.disc {
                Some(disc) => format!("{}/{disc}", folder.path),
                None => folder.path.clone(),
            }),
            target: folder.path,
            proposed: proposed.into(),
            source,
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
        let mut output = plan.output.clone();
        if let Some(member) = plan.member_directory.as_deref() {
            let mut naming =
                evidence(&plan.output)?.context("Missing album registration evidence")?;
            if naming.container.is_some() || naming.verified_multi_disc {
                naming.target_identity = Some(self.directory_identity(&plan.target).await?);
            }
            let disc = member
                .strip_prefix(&plan.target)
                .and_then(|path| path.strip_prefix('/'));
            let checked = self
                .observe_folder(
                    &plan.output.destination,
                    &plan.target,
                    &naming.release,
                    disc,
                    plan.disc_templates(),
                )
                .await?;
            if !matches!(checked, Candidate::Usable(folder) if folder.physical && folder.path == plan.target && folder.disc.as_deref() == disc)
            {
                return Ok(());
            }
            if let Some(expected) = &naming.target_identity {
                ensure!(
                    self.directory_identity(&plan.target).await? == *expected,
                    "Album directory changed during confirmation"
                );
                output.evidence = Some(serde_json::to_string(&naming)?);
            }
        }
        let root = self.inventory_root_key()?;
        if !self
            .store
            .confirm_album_directory(root, &output, &plan.previous)
            .await?
        {
            // A newer acknowledged write has already superseded this plan.
            // Its association must survive a late replay of the older move.
            tracing::debug!(target=%plan.target, "album mapping changed while acknowledging an earlier move");
        } else if plan.member_directory.is_some()
            && let Some(source) = plan.source.as_deref()
            && !source.is_empty()
            && source != plan.target
            && let Some(previous) = self.store.album_by_path(root, &normalized(source)).await?
            && previous.directory == source
            && previous.release_key == plan.output.release_key
        {
            let naming = evidence(&plan.output)?.context("Missing album registration evidence")?;
            if let Err(error) = self
                .observe_folder(&previous.destination, source, &naming.release, None, &[])
                .await
            {
                tracing::warn!(%source, %error, "Could not verify the previous album directory");
            }
        }
        Ok(())
    }

    /// A previous successful member fixes the destination for the rest of
    /// this merge. Recheck disk contents even if the registration is unchanged.
    pub(super) async fn merge_target_valid(&self, plan: &FolderPlan) -> Result<bool> {
        let naming = evidence(&plan.output)?.context("Missing release evidence for merge")?;
        let candidate = self
            .observe_folder(
                &plan.output.destination,
                &plan.target,
                &naming.release,
                None,
                plan.disc_templates(),
            )
            .await?;
        let Candidate::Usable(folder) = candidate else {
            return Ok(false);
        };
        if folder.path != plan.target {
            return Ok(false);
        }
        let Some(container) = &plan.container_identity else {
            return Ok(true);
        };
        let Some(row) = &folder.registration else {
            return Ok(false);
        };
        Ok(evidence(row)?.is_some_and(|current| {
            current.container.as_ref() == Some(container)
                || current.original_container.as_ref() == Some(container)
        }))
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
        disc: Option<&str>,
        templates: &[String],
    ) -> Result<Candidate> {
        let root = self.inventory_root_key()?;
        let registration = self
            .store
            .album_by_path(root, &normalized(proposed))
            .await?;
        let prior = registration.as_ref().map(evidence).transpose()?.flatten();
        let mut actual_disc = disc.map(str::to_owned);
        let mut observed_discs = BTreeSet::new();
        let mut files = vec![];
        let mut aliases = Vec::new();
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
            Destination::Directory(mut dir) => {
                let mut discs = prior
                    .as_ref()
                    .map(|old| old.discs.clone())
                    .unwrap_or_default();
                let mut patterns = templates.to_vec();
                if let Some(old) = &prior {
                    patterns.extend(old.disc_templates.iter().cloned());
                }
                if !patterns.is_empty() {
                    patterns.sort_unstable();
                    patterns.dedup();
                    let root = self.root.clone();
                    let album = dir.path.clone();
                    let found =
                        spawn_blocking(move || fs::disc_directories(&root, &album, &patterns))
                            .await?;
                    let found = match found {
                        Err(error) if fs::inventory_rejection(&error) == fs::CHANGED => {
                            return Err(Deferred::busy_path(&dir.path));
                        }
                        result => result?,
                    };
                    discs.extend(found);
                }
                if let Some(disc) = disc {
                    discs.insert(disc.to_owned());
                }
                for child in discs {
                    let path = format!("{}/{child}", dir.path);
                    let standard = album_root_for(&format!("{path}/track")) == dir.path;
                    if standard && disc != Some(child.as_str()) {
                        continue;
                    }
                    let actual = match self.probe_album(destination, &path).await? {
                        Destination::Directory(child) => {
                            if album_root_for(&format!("{}/track", child.path)) != dir.path {
                                if !child.audio.is_empty() || !child.symlinks.is_empty() {
                                    let relative = child
                                        .path
                                        .strip_prefix(&dir.path)
                                        .and_then(|path| path.strip_prefix('/'))
                                        .context("Album root changed during disc inspection")?;
                                    observed_discs.insert(relative.to_owned());
                                }
                                dir.audio.extend(child.audio);
                                dir.symlinks.extend(child.symlinks);
                            }
                            child.path
                        }
                        Destination::Missing(path) => path,
                        Destination::Occupied(_) | Destination::Ambiguous(_) => {
                            return Ok(Candidate::Taken(AlbumCause::Occupied));
                        }
                    };
                    if disc == Some(child.as_str()) {
                        actual_disc = Some(
                            actual
                                .strip_prefix(&dir.path)
                                .and_then(|suffix| suffix.strip_prefix('/'))
                                .context("Disc directory changed during album inspection")?
                                .to_owned(),
                        );
                    }
                }
                let physical = dir.audio.len();
                files = dir.audio;
                for path in dir.symlinks {
                    if !crate::infrastructure::audio::is_music(Path::new(&path)) {
                        continue;
                    }
                    let Some(link) = self.store.managed_link(root, &path).await? else {
                        continue;
                    };
                    let receipt: links::Receipt = serde_json::from_str(&link.receipt)?;
                    let root = self.root.clone();
                    let verified = spawn_blocking(move || {
                        if receipt.link_path() == link.link_path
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
                        aliases.push((path, target.clone()));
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
        let (audio, multi_disc) = self.folder_releases(&files, physical, release).await?;
        let mut valid = None;
        let mut known = None;
        if let Some(row) = registration {
            let old = prior;
            if physical > 0 && !self.current_album_directory(&row).await? {
                self.store.release_album_directory(root, &row).await?;
            } else if audio[..physical].iter().flatten().any(|member| {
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
        Ok(Candidate::Usable(Box::new(ObservedFolder {
            path,
            existing,
            registration: valid,
            physical: physical > 0,
            disc: actual_disc,
            multi_disc,
            observed_discs,
            aliases,
        })))
    }

    async fn folder_releases(
        &self,
        files: &[(String, FileIdentity)],
        physical: usize,
        release: &ReleaseIdentity,
    ) -> Result<(Vec<Vec<ReleaseIdentity>>, bool)> {
        let mut releases = Vec::with_capacity(files.len());
        let mut multi_disc = false;
        for chunk in files.chunks(128) {
            let paths: Vec<_> = chunk.iter().map(|(path, _)| path.as_str()).collect();
            let cache = self
                .store
                .album_media_cache(self.inventory_root_key()?, &paths)
                .await?;
            let root = self.root.clone();
            let page = chunk.to_vec();
            let inspect_disc = physical.saturating_sub(releases.len());
            let release = release.clone();
            let observed = spawn_blocking(move || {
                let mut multi_disc = false;
                let identities = page
                    .into_iter()
                    .enumerate()
                    .map(|(index, (path, identity))| {
                        match read_album_media(&root, &path, &identity, cache.get(&path)) {
                            Ok((media, _)) => {
                                let tags = &media.cache.context("Missing album tags")?.albums;
                                if !multi_disc
                                    && index < inspect_disc
                                    && tags
                                        .discs
                                        .iter()
                                        .chain(&tags.disc_totals)
                                        .flatten()
                                        .any(|disc| *disc > 1)
                                    && let Ok(tracks) = music_releases(tags)
                                {
                                    multi_disc = tracks.iter().any(|track| {
                                        track.multi_disc() && track.release().same_release(&release)
                                    });
                                }
                                Ok(release_identities(tags))
                            }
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
                    .collect::<Result<Vec<_>>>()?;
                anyhow::Ok((identities, multi_disc))
            })
            .await??;
            releases.extend(observed.0);
            multi_disc |= observed.1;
        }
        Ok((releases, multi_disc))
    }
}
