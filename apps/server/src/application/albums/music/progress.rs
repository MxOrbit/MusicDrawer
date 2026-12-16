use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{Application, Job, queue, strict};
use crate::application::{
    album_naming::NamingMember,
    albums::{AssemblyReplacement, GroupSource, PublishedPrimary, mapping_error},
};
use crate::{
    domain::{
        diagnostics::FileErrorStage,
        inventory::{FileVersion, InventoryInput, InventoryObservation, ObservationChange},
        jobs::{ItemStatus, JobItem},
        organization::{ArchiveMode, MusicArchiveOptions, album_root_for},
    },
    infrastructure::{
        discovery::{self, ScanPath, ScanRoot},
        filesystem::{FileIdentity, links},
        storage::{ArchiveScopeTarget, ManagedLink},
    },
};

// A trigger can change the discovery method without changing what the rule
// produces. A reordered step or another trigger for the same step shares
// progress. Different steps and plans can use the same effective rule.
pub(super) fn scope_key(job: &Job, options: &MusicArchiveOptions) -> Result<String> {
    let mut rule = options.clone();
    rule.mode = ArchiveMode::Scan;
    rule.include_target_extras = false;
    let owner = job.origin.as_ref().map(|origin| {
        (
            origin.source_id.as_str(),
            origin.plan_id.as_str(),
            origin.step_id.as_deref(),
        )
    });
    let config = serde_json::to_vec(&(owner, &job.directory, rule))?;
    Ok(blake3::hash(&config).to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            jobs::JobKind,
            sources::{JobOrigin, Trigger},
        },
    };

    #[test]
    fn archive_progress_uses_stable_plan_step_identity() -> Result<()> {
        let mut job = queued(JobKind::ArchiveMusic, "Inbox".into())?;
        let options: MusicArchiveOptions = serde_json::from_value(serde_json::json!({
            "mode":"database", "tracks":{"destination":"Singles"}
        }))?;
        let standalone = scope_key(&job, &options)?;
        let origin = JobOrigin {
            source_id: "source".into(),
            plan_id: "plan".into(),
            step_id: Some("archive".into()),
            ..Default::default()
        };
        job.origin = Some(origin.clone());
        let stable = scope_key(&job, &options)?;
        assert_ne!(stable, standalone);

        for changed in [
            JobOrigin {
                source_id: "different-source".into(),
                ..origin.clone()
            },
            JobOrigin {
                plan_id: "different-plan".into(),
                ..origin.clone()
            },
            JobOrigin {
                step_id: Some("different-step".into()),
                ..origin.clone()
            },
        ] {
            job.origin = Some(changed);
            assert_ne!(scope_key(&job, &options)?, stable);
        }

        job.origin = Some(JobOrigin {
            trigger: Trigger::Schedule,
            trigger_id: "weekly".into(),
            ..origin
        });
        let mut scanned = options;
        scanned.mode = ArchiveMode::Scan;
        scanned.include_target_extras = true;
        assert_eq!(scope_key(&job, &scanned)?, stable);
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Endpoint {
    changed: (i64, i64),
    companions: String,
}

#[derive(Serialize, Deserialize)]
struct Proof {
    source: Endpoint,
    destination: Option<Endpoint>,
    album: bool,
}

pub(super) fn recording_changed(
    row: &ArchiveScopeTarget,
    observed: &discovery::FileObservation,
) -> Result<bool> {
    if row.slot != "primary"
        || row.input.path != row.target_path
        || row.target_file.as_ref() != Some(&row.input.file)
    {
        return Ok(false);
    }
    let proof: Proof = serde_json::from_str(&row.proof)?;
    Ok(row.input.file.version != observed.version || proof.source.changed != observed.changed)
}

impl Application {
    pub(super) async fn music_mappings(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
    ) -> Result<Vec<ArchiveScopeTarget>> {
        let key = scope_key(job, options)?;
        let ignored = job.automation_ignore();
        let output_ignored = job.output_ignore();
        let mut result = Vec::<ArchiveScopeTarget>::new();
        let mut cursor: Option<(String, String)> = None;
        loop {
            queue::check_cancelled()?;
            let after = cursor
                .as_ref()
                .map(|(id, slot)| (id.as_str(), slot.as_str()));
            let page = self
                .store
                .archive_scope_target_page(self.inventory_root_key()?, &key, after, 256)
                .await?;
            let Some(last) = page.last() else {
                break;
            };
            cursor = Some((last.input.file.id.clone(), last.slot.clone()));
            result.extend(
                page.into_iter()
                    .filter(|row| !ignored(&row.input.path) && !output_ignored(&row.target_path)),
            );
        }
        Ok(result)
    }

    async fn endpoint(
        &self,
        input: &InventoryInput,
        album: bool,
        ignored: impl Fn(&str) -> bool + Send + 'static,
    ) -> Result<Endpoint> {
        let root = self.root.clone();
        let file = input.clone();
        spawn_blocking(move || {
            let scan = ScanRoot::open(&root)?;
            let ScanPath::Audio(stamp) = scan.exact(&file.path)? else {
                return Err(discovery::ReadChanged.into());
            };
            let actual = scan.observe(&file.path, &stamp)?;
            anyhow::ensure!(
                actual.identity == file.file.identity && actual.version == file.file.version,
                discovery::ReadChanged
            );
            let folder = album.then(|| album_root_for(&file.path));
            let companions =
                strict::stamp_in_scope(&root, &file.path, folder.as_deref(), &ignored)?;
            anyhow::ensure!(
                actual == scan.observe(&file.path, &stamp)?,
                discovery::ReadChanged
            );
            Ok(Endpoint {
                changed: actual.changed,
                companions,
            })
        })
        .await?
    }

    pub(super) async fn mapping_is_current(
        &self,
        job: &Job,
        row: &ArchiveScopeTarget,
    ) -> Result<bool> {
        let proof: Proof = serde_json::from_str(&row.proof)?;
        let paired = row.slot == "paired";
        let filter = || {
            let ignored = job.output_ignore();
            move |path: &str| paired && ignored(path)
        };
        if !matches!(self.endpoint(&row.input,proof.album,filter()).await, Ok(stamp) if stamp == proof.source)
        {
            return Ok(false);
        }
        if row.input.path == row.target_path {
            return Ok(true);
        }
        if let Some(file) = &row.target_file {
            let target = InventoryInput {
                file: file.clone(),
                path: row.target_path.clone(),
            };
            return Ok(
                matches!(self.endpoint(&target, proof.album, filter()).await, Ok(stamp) if Some(&stamp) == proof.destination.as_ref()),
            );
        }
        let Some(link) = self
            .store
            .managed_link(self.inventory_root_key()?, &row.target_path)
            .await?
        else {
            return Ok(false);
        };
        if link.target_path != row.input.path {
            return Ok(false);
        }
        let root = self.root.clone();
        let receipt: links::Receipt = serde_json::from_str(&link.receipt)?;
        spawn_blocking(move || {
            Ok(links::owns_alias(&root, &receipt)? && links::owns_target(&root, &receipt)?)
        })
        .await?
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn persist_mapping(
        &self,
        job: &Job,
        key: &str,
        input: &InventoryInput,
        slot: String,
        target: &str,
        link: bool,
        album: bool,
    ) -> Result<bool> {
        let root = self.inventory_root_key()?;
        let source = self.endpoint(input, album, job.output_ignore()).await?;
        let mut destination = None;
        let target_file = if link {
            None
        } else if target == input.path {
            Some(input.file.clone())
        } else {
            let Some(file) = self.store.inventory_path(root, target).await? else {
                return Ok(false);
            };
            destination = Some(
                self.endpoint(
                    &InventoryInput {
                        file: file.clone(),
                        path: target.to_owned(),
                    },
                    album,
                    job.output_ignore(),
                )
                .await?,
            );
            Some(file)
        };
        let record = ArchiveScopeTarget {
            input: input.clone(),
            slot,
            target_path: target.to_owned(),
            target_file,
            proof: serde_json::to_string(&Proof {
                source,
                destination,
                album,
            })?,
        };
        if link && !self.mapping_is_current(job, &record).await? {
            return Ok(false);
        }
        self.store
            .save_archive_scope_target(root, key, &record)
            .await
    }
}

impl Application {
    async fn mapping_input(
        &self,
        job: &Job,
        original: &str,
        path: &str,
        frozen: &GroupSource,
    ) -> Result<Option<InventoryInput>> {
        let root = self.inventory_root_key()?;
        let Some(bound) = self.store.job_inventory_input(&job.id, original).await? else {
            return Ok(None);
        };
        Ok(self
            .store
            .inventory_input(root, &bound.file.id)
            .await?
            .filter(|input| {
                input.path == path
                    && input.file.identity == frozen.identity
                    && input.file.version == frozen.version
            }))
    }

    pub(in crate::application::albums) async fn complete_music_in_place(
        &self,
        job: &Job,
        item: &JobItem,
        input: &NamingMember,
    ) -> Result<()> {
        if item.status == ItemStatus::Unchanged && job.selection.is_none() {
            self.record_music_output(
                job,
                &item.path,
                &input.path,
                &GroupSource::from_observation(&input.observed),
                "primary".into(),
                &input.path,
                None,
            )
            .await
            .map_err(|error| mapping_error(FileErrorStage::Verify, &input.path, error))?;
        }
        self.put_observed_item(&job.id, &item.path, input.file_id.as_deref(), item.clone())
            .await
    }

    /// Save a verified Copy or Link while the adapter's durable intent still
    /// exists. The copy observation or managed-link receipt identifies the
    /// output. The source must still be the originally observed stable input.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::application::albums) async fn record_music_output(
        &self,
        job: &Job,
        original: &str,
        source: &str,
        frozen: &GroupSource,
        slot: String,
        target: &str,
        copy: Option<(&PublishedPrimary, FileVersion)>,
    ) -> Result<()> {
        let Some(options) = job
            .archive_music
            .as_ref()
            .filter(|_| job.selection.is_none())
        else {
            return Ok(());
        };
        let Some(input) = self.mapping_input(job, original, source, frozen).await? else {
            return Ok(());
        };
        let Some(source_proof) = self.endpoint_for_publication(&input).await? else {
            return Ok(());
        };
        if source_proof.changed != frozen.changed {
            return Ok(());
        }
        let root = self.inventory_root_key()?;
        let mut destination = None;
        let target_file = if let Some((copy, file)) = copy {
            if file.identity != copy.identity || file.version != copy.version {
                return Ok(());
            }
            let output = InventoryInput {
                path: target.to_owned(),
                file: file.clone(),
            };
            if self.endpoint_for_publication(&output).await?.as_ref()
                != Some(&Endpoint {
                    changed: copy.changed,
                    companions: copy.companions.clone(),
                })
            {
                return Ok(());
            }
            destination = Some(Endpoint {
                changed: copy.changed,
                companions: copy.companions.clone(),
            });
            Some(file)
        } else if source == target {
            Some(input.file.clone())
        } else {
            None
        };
        let record = ArchiveScopeTarget {
            input,
            slot,
            target_path: target.to_owned(),
            target_file,
            proof: serde_json::to_string(&Proof {
                source: source_proof,
                destination,
                album: false,
            })?,
        };
        if record.target_file.is_none() && !self.mapping_is_current(job, &record).await? {
            return Ok(());
        }
        self.store
            .save_archive_scope_target(root, &scope_key(job, options)?, &record)
            .await?;
        Ok(())
    }

    async fn endpoint_for_publication(&self, input: &InventoryInput) -> Result<Option<Endpoint>> {
        match self.endpoint(input, false, |_| false).await {
            Ok(endpoint) => Ok(Some(endpoint)),
            Err(error) if error.is::<discovery::ReadChanged>() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(in crate::application::albums) async fn record_music_lyric_link(
        &self,
        job: &Job,
        original: &str,
        audio: &str,
        frozen: &GroupSource,
        link: &ManagedLink,
    ) -> Result<()> {
        let Some(options) = job
            .archive_music
            .as_ref()
            .filter(|_| job.selection.is_none())
        else {
            return Ok(());
        };
        let Some(input) = self.mapping_input(job, original, audio, frozen).await? else {
            return Ok(());
        };
        if !self
            .endpoint_for_publication(&input)
            .await?
            .is_some_and(|proof| proof.changed == frozen.changed)
        {
            return Ok(());
        }
        self.store
            .save_archive_scope_companion(
                self.inventory_root_key()?,
                &scope_key(job, options)?,
                &input,
                link,
            )
            .await?;
        Ok(())
    }
}

impl PublishedPrimary {
    pub(in crate::application::albums) fn observe(
        root: &Path,
        path: &str,
        expected: &FileIdentity,
    ) -> Result<Self> {
        let observed = discovery::observe_file(root, path, expected)?;
        let companions = strict::stamp(root, path, None)?;
        anyhow::ensure!(
            observed == discovery::observe_file(root, path, expected)?,
            discovery::ReadChanged
        );
        Ok(Self {
            identity: observed.identity,
            version: observed.version,
            changed: observed.changed,
            companions,
        })
    }

    pub(in crate::application::albums) fn matches(
        &self,
        observed: &discovery::FileObservation,
    ) -> bool {
        self.identity == observed.identity
            && self.version == observed.version
            && self.changed == observed.changed
    }
}

impl Application {
    pub(in crate::application::albums) async fn record_music_primary(
        &self,
        job: &Job,
        item: &JobItem,
        source: &str,
        (identity, replacement): (&FileIdentity, Option<&AssemblyReplacement>),
        frozen: &GroupSource,
        receipt: &PublishedPrimary,
    ) -> Result<()> {
        self.record_album_naming_publication(job, item, source, frozen, receipt)
            .await?;
        let Some(options) = job
            .archive_music
            .as_ref()
            .filter(|_| job.selection.is_none())
        else {
            return Ok(());
        };
        if !matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged)
            || self.store.has_input_item(&job.id, &item.path).await?
        {
            return Ok(());
        }
        let proof = serde_json::to_string(&Proof {
            source: Endpoint {
                changed: receipt.changed,
                companions: receipt.companions.clone(),
            },
            destination: None,
            album: false,
        })?;
        if let Some(replacement) = replacement {
            let (output, observation) = self
                .observe_archive_replacement(&job.id, item, source, replacement)
                .await?;
            let (file, identity, version) = match &observation.change {
                ObservationChange::MoveAndWrite {
                    prior,
                    identity,
                    version,
                    ..
                } => (Some(prior), identity, version),
                ObservationChange::Write {
                    identity, version, ..
                }
                | ObservationChange::Read {
                    identity, version, ..
                } => (observation.expected.as_ref(), identity, version),
                _ => unreachable!("archive replacement observation"),
            };
            anyhow::ensure!(
                identity == &receipt.identity && version == &receipt.version,
                discovery::ReadChanged
            );
            let file = file.ok_or(discovery::ReadChanged)?;
            return self
                .store
                .complete_inventory_assembly(
                    &job.id,
                    item,
                    (source, &replacement.original, &output),
                    &observation,
                    true,
                    Some((&scope_key(job, options)?, &file.id, &proof)),
                )
                .await;
        }
        if item.actual_path == source {
            return self
                .record_music_output(
                    job,
                    &item.path,
                    source,
                    frozen,
                    "primary".into(),
                    source,
                    None,
                )
                .await;
        }
        let root_key = self.inventory_root_key()?;
        let Some(input) = self.mapping_input(job, &item.path, source, frozen).await? else {
            return Ok(());
        };
        let target = &item.actual_path;
        let (expected, _) = self.store.inventory_read(root_key, target).await?;
        let (_, cached) = self.store.inventory_read(root_key, source).await?;
        let root = self.root.clone();
        let path = target.clone();
        let physical = identity.clone();
        let current = spawn_blocking(move || {
            discovery::read_cached(&root, &path, &physical, cached.as_ref())
        })
        .await?;
        let (media, observed) = match current {
            Ok(read) => read,
            Err(error) if error.is::<discovery::ReadChanged>() => return Ok(()),
            Err(error) => return Err(error),
        };
        if !receipt.matches(&observed) || receipt.identity != frozen.identity {
            return Ok(());
        }
        let observation = InventoryObservation {
            path: target.clone(),
            expected,
            change: ObservationChange::Move {
                source: source.to_owned(),
                prior: input.file.clone(),
                identity: receipt.identity.clone(),
                version: receipt.version.clone(),
                media,
            },
        };
        self.store
            .complete_archive_scope_move(
                &job.id,
                item,
                (source, identity),
                &observation,
                (&scope_key(job, options)?, &input.file.id, &proof),
            )
            .await
    }
}
