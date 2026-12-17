use std::collections::BTreeMap;

use super::{
    AlbumDestination, Application, ArchiveOutput, Deferred, FileErrorStage, FileIdentity,
    GroupFile, GroupPlan, GroupSource, ItemStatus, Job, JobItem, Operation, Placement, archive,
    error_message, merge_audio, move_busy, planning::replan,
};
use crate::{
    application::{album_naming::NamingMember, queue, telemetry::Stage},
    domain::organization::OutputConflict,
    infrastructure::{
        discovery,
        filesystem::{self, activity::MoveBusy, album_copy, links},
        storage::ArchiveOutputRecord,
    },
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

#[derive(Serialize, Deserialize)]
pub(super) struct CopyReceipt {
    source: FileIdentity,
    physical_id: String,
    pub(super) copy: album_copy::CopyProof,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) assembly: Option<super::music::content::Receipt>,
}

pub(super) enum OutputPath {
    Planned(String, bool),
    Verified(String),
    InPlace,
    Rejected(Box<JobItem>),
}

impl Application {
    /// Only a staged publication needs its original name on retry. A lock
    /// before staging can outlive another writer's claim on that name.
    pub(in crate::application) async fn retire_unstarted_output(
        &self,
        job: &Job,
        path: &str,
        operation: &Operation,
    ) -> Result<bool> {
        match operation {
            Operation::Links { album_links } if album_links.can_replan_output() => {}
            Operation::Group(group) if group.primary.is_none() => {
                for target in &group.others {
                    if self
                        .store
                        .copy_proof(&job.id, path, &target.path)
                        .await?
                        .is_some()
                    {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
        self.store.clear_intent(&job.id, path).await?;
        Ok(true)
    }

    pub(super) async fn existing_copy(&self, record: &ArchiveOutputRecord) -> Result<bool> {
        let saved: CopyReceipt = serde_json::from_str(&record.proof)?;
        let root = self.root.clone();
        let source = record.source.clone();
        let target = record.target.clone();
        spawn_blocking(move || {
            let scan = discovery::ScanRoot::open(&root)?;
            if !matches!(scan.exact(&source)?, discovery::ScanPath::Audio(stamp) if
                stamp.physical_identity() == saved.physical_id && stamp.file_identity() == &saved.source) {
                return Ok(false);
            }
            if let Some(receipt) = &saved.assembly {
                return Ok(receipt.verify(&root).is_ok());
            }
            album_copy::matches_output(&root, &source, &saved.source, &target, &saved.copy)
        }).await?
    }

    pub(super) async fn record_independent_copy(
        &self,
        source: &str,
        identity: &FileIdentity,
        destination: &AlbumDestination,
        mut copy: album_copy::CopyProof,
        assembly: Option<super::music::content::Receipt>,
    ) -> Result<()> {
        let key = self.inventory_root_key()?;
        let target = &destination.path;
        let proposed = destination
            .proposed_output
            .as_deref()
            .context("Missing copy proposal")?;
        let previous = self.store.archive_output(key, target).await?;
        let root = self.root.clone();
        let path = source.to_owned();
        let input = identity.clone();
        let (physical_id, copy) = spawn_blocking(move || {
            let scan = discovery::ScanRoot::open(&root)?;
            let physical_id = match scan.exact(&path)? {
                discovery::ScanPath::Audio(stamp) if stamp.file_identity() == &input => {
                    Some(stamp.physical_identity())
                }
                _ => None,
            };
            copy.stages.retain(|stage| stage.attached(&root));
            Ok::<_, anyhow::Error>((physical_id, copy))
        })
        .await??;
        let Some(physical_id) = physical_id else {
            return Ok(());
        };
        let mut proof = CopyReceipt {
            source: identity.clone(),
            physical_id,
            copy,
            assembly,
        };
        proof.copy.seal_verified();
        let record = ArchiveOutputRecord {
            source: source.to_owned(),
            proposed: proposed.to_owned(),
            target: target.clone(),
            proof: serde_json::to_string(&proof)?,
        };
        ensure!(
            self.store
                .save_archive_output(key, &record, previous.as_ref())
                .await?,
            "Output registration changed for {target:?}"
        );
        Ok(())
    }

    /// Scan only the bounded registration table. Permission errors and busy
    /// files defer cleanup, and an exact CAS protects concurrent publications.
    pub(in crate::application) async fn prune_archive_outputs(
        &self,
        cutoff_seconds: i64,
    ) -> Result<()> {
        let key = self.inventory_root_key()?;
        let mut cursor: Option<(String, String, String)> = None;
        while !self.shutdown.requested() {
            let after = cursor
                .as_ref()
                .map(|(scope, id, slot)| (scope.as_str(), id.as_str(), slot.as_str()));
            cursor = self
                .store
                .prune_archive_scope_targets(key, cutoff_seconds, after, 128)
                .await?;
            if cursor.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let mut after = None;
        loop {
            let page = self
                .store
                .archive_output_page(key, after.as_deref(), 128)
                .await?;
            if page.is_empty() {
                return Ok(());
            }
            for record in page {
                after = Some(record.target.clone());
                match self.output_still_present(&record).await {
                    Ok(false) => {
                        self.store.forget_archive_output(key, &record).await?;
                    }
                    Ok(true) => {}
                    Err(error) => {
                        tracing::debug!(path=%record.target, %error, "deferred archive receipt cleanup");
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }

    async fn output_still_present(&self, record: &ArchiveOutputRecord) -> Result<bool> {
        let value: serde_json::Value = serde_json::from_str(&record.proof)?;
        if value.get("link_folder").is_some() {
            return self.verify_link_folder_output(record).await;
        }
        if value.get("companion").is_some() {
            return self.verify_companion_output(record).await;
        }
        // A full byte comparison is only needed when reusing a copy.
        let receipt: CopyReceipt = serde_json::from_value(value)?;
        let root = self.root.clone();
        let source = record.source.clone();
        let target = record.target.clone();
        spawn_blocking(move || {
            let scan = discovery::ScanRoot::open(&root)?;
            let valid = |path: &str, physical_id: &str| -> Result<bool> {
                Ok(
                    matches!(scan.exact(path)?, discovery::ScanPath::Audio(stamp)
                    if stamp.physical_identity() == physical_id),
                )
            };
            let source_current = valid(&source, &receipt.physical_id)?;
            if let Some(assembled) = &receipt.assembly {
                return Ok(source_current && assembled.verify(&root).is_ok());
            }
            Ok(source_current && valid(&target, &receipt.copy.audio.physical_identity)?)
        })
        .await?
    }

    pub(super) async fn output_path(
        &self,
        job: &Job,
        member: &NamingMember,
        destination: &AlbumDestination,
    ) -> Result<OutputPath> {
        let output = destination.policy.mode;
        let key = self.inventory_root_key()?;
        let source = &member.path;
        let proposed = &destination.path;
        if job.output_ignored(proposed) {
            return Ok(OutputPath::Rejected(Box::new(
                super::excluded_archive_path(source, proposed),
            )));
        }
        if source == proposed {
            return Ok(OutputPath::InPlace);
        }
        let mut paired_conflict = false;
        match output {
            ArchiveOutput::Copy => {
                for record in self.store.archive_outputs(key, source, proposed).await? {
                    if job.output_ignored(&record.target) {
                        continue;
                    }
                    if self.existing_copy(&record).await? {
                        return Ok(OutputPath::Verified(record.target));
                    }
                    self.store.forget_archive_output(key, &record).await?;
                }
            }
            ArchiveOutput::Link => {
                for row in self.store.managed_links(key, source).await? {
                    if job.output_ignored(&row.link_path)
                        || !merge_audio::same_output_name(&row.link_path, proposed)
                    {
                        continue;
                    }
                    let Some(receipt) = row.proven_receipt() else {
                        continue;
                    };
                    let root = self.root.clone();
                    let identity = member.identity.clone();
                    let pair = spawn_blocking(move || {
                        if !receipt.target_identity().same_file(&identity)
                            || !links::owns_alias(&root, &receipt)?
                            || !links::owns_target(&root, &receipt)?
                        {
                            return anyhow::Ok(None);
                        }
                        Ok(Some(merge_audio::compatible_link_lyrics(
                            &root,
                            receipt.target_path(),
                            receipt.link_path(),
                        )?))
                    })
                    .await??;
                    match pair {
                        Some(true) => return Ok(OutputPath::Verified(row.link_path)),
                        Some(false) if row.link_path == *proposed => paired_conflict = true,
                        _ => {}
                    }
                }
            }
            ArchiveOutput::Move => unreachable!("moves use the physical planner"),
        }
        let root = self.root.clone();
        let input = member.clone();
        let target = destination.clone();
        let link = output == ArchiveOutput::Link && !paired_conflict;
        let planned = spawn_blocking(move || -> Result<OutputPath> {
            if link && links::points_to(&root, &target.path, &input.path)? {
                // Same target, but no receipt. Keep the user's alias unmanaged.
                return Ok(OutputPath::InPlace);
            }
            Ok(
                match archive::output_path(
                    &root,
                    &input.path,
                    &input.media,
                    &target.anchor,
                    &target.path,
                    &input.identity,
                )? {
                    Ok((path, renamed)) => OutputPath::Planned(path, renamed),
                    Err(row) if row.status == ItemStatus::Unchanged => OutputPath::InPlace,
                    Err(row) => OutputPath::Rejected(Box::new(row)),
                },
            )
        })
        .await??;
        if let OutputPath::Planned(path, _) = &planned
            && job.output_ignored(path)
        {
            return Ok(OutputPath::Rejected(Box::new(
                super::excluded_archive_path(source, path),
            )));
        }
        if output == ArchiveOutput::Link
            && let OutputPath::Planned(available, _) = &planned
            && let Some(path) = self.link_gap(job, key, member, proposed, available).await?
        {
            return Ok(OutputPath::Verified(path));
        }
        Ok(planned)
    }

    async fn link_gap(
        &self,
        job: &Job,
        key: &str,
        member: &NamingMember,
        proposed: &str,
        available: &str,
    ) -> Result<Option<String>> {
        let root = self.root.clone();
        let source = member.path.clone();
        let lyrics = spawn_blocking(move || {
            let (dir, audio) = filesystem::open_parent(&root, &source)?;
            let prefix = &source[..source.len() - audio.len()];
            Ok::<_, anyhow::Error>(
                filesystem::lyrics::lyric_names(&dir, audio)?
                    .into_iter()
                    .map(|name| format!("{prefix}{name}"))
                    .collect::<Vec<_>>(),
            )
        })
        .await??;
        let mut candidates = BTreeMap::<_, Vec<_>>::new();
        for lyric in lyrics {
            if job.output_ignored(&lyric) {
                continue;
            }
            for row in self.store.managed_links(key, &lyric).await? {
                if !job.output_ignored(&row.link_path)
                    && let Some(receipt) = row.proven_receipt()
                    && let Some(candidate) =
                        merge_audio::link_gap_candidate(&member.path, proposed, available, &receipt)
                    && !job.output_ignored(&candidate.1)
                {
                    candidates.entry(candidate).or_default().push(receipt);
                }
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let root = self.root.clone();
        let source = member.path.clone();
        let identity = member.identity.clone();
        spawn_blocking(move || {
            for ((_, candidate), receipts) in candidates {
                if merge_audio::owned_link_gap(&root, &source, &identity, &candidate, &receipts)? {
                    return Ok(Some(candidate));
                }
            }
            Ok(None)
        })
        .await?
    }

    pub(super) fn place_outputs(
        &self,
        job: &Job,
        original: String,
        input: NamingMember,
        placement: Placement,
    ) -> impl Future<Output = Result<()>> {
        Box::pin(self.publish_outputs(job, original, input, placement))
    }

    async fn publish_outputs(
        &self,
        job: &Job,
        original: String,
        input: NamingMember,
        placement: Placement,
    ) -> Result<()> {
        let report = placement.music;
        let mut item = JobItem {
            path: original.clone(),
            actual_path: input.path.clone(),
            status: ItemStatus::Unchanged,
            media: Some(input.media.clone()),
            reason: None,
            missing: vec![],
            updated_fields: vec![],
            links: vec![],
            details: None,
        };
        let mut outputs = Vec::new();
        let mut vacant = Vec::new();
        let mut verified_links = Vec::new();
        let mut skipped = false;
        let mut already_placed = false;
        for mut request in std::iter::once(placement.primary).chain(placement.others) {
            queue::check_cancelled()?;
            let (path, renamed) = match self.output_path(job, &input, &request).await {
                Ok(OutputPath::Planned(path, renamed)) => (path, renamed),
                Ok(OutputPath::Verified(path)) => {
                    if request.policy.mode == ArchiveOutput::Link {
                        verified_links.push((request.clone(), path.clone()));
                    }
                    request.proposed_output = Some(std::mem::replace(&mut request.path, path));
                    outputs.push(request);
                    continue;
                }
                Ok(OutputPath::InPlace) => {
                    already_placed |= request.path == input.path;
                    continue;
                }
                Ok(OutputPath::Rejected(mut row)) => {
                    report.annotate(&mut row);
                    return self
                        .put_observed_item(&job.id, &original, input.file_id.as_deref(), *row)
                        .await;
                }
                Err(error) if error.is::<MoveBusy>() => return Err(move_busy(&error)),
                Err(error)
                    if error.is::<discovery::ReadChanged>()
                        || error.is::<discovery::ScanReadBusy>() =>
                {
                    return Err(Deferred::busy_path(&input.path));
                }
                Err(error) if error.is::<crate::infrastructure::filesystem::lyrics::Conflict>() => {
                    let mut item =
                        super::music::failures::Issue::read(&input.path, error)?.item(input.path);
                    report.annotate(&mut item);
                    return self
                        .put_observed_item(&job.id, &original, input.file_id.as_deref(), item)
                        .await;
                }
                Err(error) => {
                    let detail = error_message(&error.context(format!(
                        "Plan output from {:?} to {:?}",
                        input.path, request.path
                    )));
                    let failed = JobItem::failed(input.path, "archive_failed")
                        .with_file_error(FileErrorStage::Plan, detail);
                    return self
                        .put_observed_item(&job.id, &original, input.file_id.as_deref(), failed)
                        .await;
                }
            };
            if renamed {
                if let Some(validation) = &placement.validation {
                    for candidate in merge_audio::earlier_names(&request.path, &path) {
                        validation.wait_for_file(self, job, &candidate).await?;
                    }
                }
                if request.policy.conflict == OutputConflict::Skip {
                    skipped = true;
                    continue;
                }
                item.details.get_or_insert_with(Box::default).collision_kept = true;
            }
            vacant.push((request.anchor.clone(), request.path.clone(), path.clone()));
            request.proposed_output = Some(std::mem::replace(&mut request.path, path));
            outputs.push(request);
        }
        if skipped {
            item.reason = Some("destination_exists".into());
        }
        if outputs.is_empty() {
            if skipped {
                item.status = ItemStatus::Skipped;
            }
            report.annotate(&mut item);
            if already_placed && item.status == ItemStatus::Unchanged {
                let _guard = self.mutation.lock().await;
                queue::check_cancelled()?;
                return self.complete_music_in_place(job, &item, &input).await;
            }
            return self
                .put_observed_item(&job.id, &original, input.file_id.as_deref(), item)
                .await;
        }
        let link_input = (!verified_links.is_empty()).then(|| input.clone());
        let group = GroupPlan {
            physical: GroupFile::InPlace(Box::new(item)),
            identity: input.identity,
            source: GroupSource::from_observation(&input.observed),
            primary: None,
            publication: None,
            assembly: None,
            alternate_links: Default::default(),
            checked: false,
            others: outputs,
            music: report,
            validation: placement.validation,
        };
        let paths = group.affected_paths();
        let scope: Vec<_> = paths.iter().map(String::as_str).collect();
        let _lease = self.queue.reserve(&job.id, &original, &scope)?;
        let _guard = self.mutation.lock().await;
        queue::check_cancelled()?;
        // Another worker in the same job can take a free name between
        // proposal and admission. Recompute while the old input is untouched.
        for request in &group.others {
            if self
                .store
                .inventory_path_pending(self.inventory_root_key()?, &request.path)
                .await?
            {
                return Err(replan().into());
            }
        }
        if let Some(input) = link_input {
            for (request, target) in verified_links {
                if !matches!(self.output_path(job, &input, &request).await,
                    Ok(OutputPath::Verified(current)) if current == target)
                {
                    return Err(replan().into());
                }
            }
        }
        if !vacant.is_empty() {
            let root = self.root.clone();
            let source = input.path;
            let identity = group.identity.clone();
            let still_free = spawn_blocking(move || {
                for (anchor, proposed, target) in vacant {
                    if !matches!(archive::output_path(&root, &source, &input.media, &anchor, &proposed, &identity),
                        Ok(Ok((current, _))) if current == target) {
                        return false;
                    }
                }
                true
            }).await?;
            if !still_free {
                return Err(replan().into());
            }
        }
        let operation = Operation::Group(Box::new(group));
        self.store
            .save_intent(&job.id, &original, &serde_json::to_string(&operation)?)
            .await?;
        self.telemetry
            .track(&job.id, &original)
            .stage(Stage::Write, self.apply_physical(job, original, operation))
            .await
    }
}
