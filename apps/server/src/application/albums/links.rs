mod retarget;

pub(in crate::application) use retarget::RetargetState;

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    AlbumDestination, AssemblyReplacement, Deferred, FolderPlan, MovedFile, error_message,
    planning::annotate_secondary,
};
use crate::{
    application::{Application, queue, root_key},
    domain::{
        diagnostics::{AttachmentAction, AttachmentResult, FileErrorStage},
        jobs::{ItemStatus, Job, JobItem, JobKind},
    },
    infrastructure::{
        filesystem::{
            self, FileIdentity,
            activity::{MoveBusy, entry_stamp},
            links::{self, Intent, Preparation, Receipt, Step, Target},
        },
        storage::ManagedLink,
    },
};

#[derive(Clone, Serialize, Deserialize)]
struct LyricLink {
    source: String,
    target: String,
    identity: FileIdentity,
}

#[derive(Clone, Serialize, Deserialize)]
struct LinkTask {
    path: String,
    anchor: Option<String>,
    previous: Option<ManagedLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaced: Option<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<AlbumDestination>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lyric: Option<LyricLink>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    companions: Vec<LinkTask>,
}

impl LinkTask {
    fn existing(row: ManagedLink, lyric: Option<LyricLink>, replaced: Option<Target>) -> Self {
        Self {
            path: row.link_path.clone(),
            anchor: None,
            previous: Some(row),
            replaced,
            destination: None,
            lyric,
            companions: Vec::new(),
        }
    }

    fn affected_paths(&self) -> impl Iterator<Item = String> + '_ {
        std::iter::once(self.path.clone())
            .chain(self.companions.iter().map(|task| task.path.clone()))
    }
}

#[derive(Serialize, Deserialize)]
pub(in crate::application) struct LinkWork {
    item: JobItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_path: Option<String>,
    root_key: String,
    identity: FileIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacement: Option<AssemblyReplacement>,
    output_version: Option<String>,
    remaining: Vec<LinkTask>,
    current: Option<Intent>,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    album_folders: Vec<FolderPlan>,
    #[serde(default)]
    link_output: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope_source: Option<super::GroupSource>,
}

impl LinkWork {
    pub(in crate::application) fn can_replan_output(&self) -> bool {
        self.link_output
            && self.item.links.is_empty()
            && self
                .current
                .as_ref()
                .is_none_or(|intent| !intent.may_have_published())
            && self
                .remaining
                .iter()
                .all(|task| task.anchor.is_some() && task.lyric.is_none())
    }

    pub(in crate::application) fn affected_paths(&self) -> Vec<String> {
        let mut paths = vec![self.source_path().to_owned(), self.item.actual_path.clone()];
        paths.extend(self.remaining.iter().flat_map(LinkTask::affected_paths));
        paths
    }

    pub(in crate::application) fn recovery_stage(&self) -> Option<String> {
        let slot = self.current.as_ref()?.staging_path();
        Some(slot.rsplit_once('/')?.0.to_owned())
    }

    fn source_path(&self) -> &str {
        self.source_path.as_deref().unwrap_or(&self.item.path)
    }
}

enum Progress {
    Advance(Intent),
    Verified(Receipt, bool),
    SameTarget,
    Unpublished,
    Disowned(anyhow::Error),
    Conflict(anyhow::Error),
    Pending(String, anyhow::Error),
    Unsupported(anyhow::Error),
}

fn prepare(
    root: &Path,
    task: &LinkTask,
    source: &str,
    target: &str,
    identity: &FileIdentity,
) -> Result<Progress> {
    let prepared = match &task.previous {
        // An explicit new output request can fill a vacant name. A later
        // maintenance pass must never re-create an alias the user removed.
        Some(_) if task.anchor.is_some() && entry_stamp(root, &task.path)?.is_none() => {
            links::prepare_create(
                root,
                &task.path,
                task.anchor.as_deref().context("missing link anchor")?,
                target,
                identity,
            )?
        }
        Some(row) => {
            if row.target_path != source && row.target_path != target {
                return Ok(Progress::Conflict(anyhow::anyhow!(
                    "Link {:?} is registered for a different track {:?}",
                    task.path,
                    row.target_path
                )));
            }
            let Some(receipt) = row
                .proven_receipt()
                .filter(|receipt| receipt.link_path() == task.path)
            else {
                return Ok(Progress::Conflict(anyhow::anyhow!(
                    "Receipt paths do not match the registration for link {:?}",
                    task.path
                )));
            };
            let owns_target = if let Some(before) = &task.replaced
                && row.target_path == source
            {
                links::owns_replaced_target(&receipt, before)?
            } else if row.target_path == target {
                links::owns_target(root, &receipt)?
            } else {
                links::owns_relocated_target(root, &receipt, target, identity)?
            };
            if !owns_target || !links::owns_alias(root, &receipt)? {
                return Ok(Progress::Disowned(anyhow::anyhow!(
                    "Managed link {:?} no longer identifies its registered audio or attachment",
                    task.path
                )));
            }
            links::prepare_retarget(root, &receipt, target, identity)?
        }
        None => {
            if filesystem::identity(root, target).is_ok_and(|actual| actual == *identity)
                && links::points_to(root, &task.path, target)?
            {
                return Ok(Progress::SameTarget);
            }
            links::prepare_create(
                root,
                &task.path,
                task.anchor.as_deref().context("missing link anchor")?,
                target,
                identity,
            )?
        }
    };
    Ok(match prepared {
        Preparation::Ready(intent) => Progress::Advance(intent),
        Preparation::Unchanged(receipt) => Progress::Verified(receipt, false),
        Preparation::Conflict(error) => Progress::Conflict(error),
    })
}

impl Application {
    pub(in crate::application) async fn check_pending_retargets(
        &self,
        paths: &[&str],
    ) -> Result<()> {
        for (alias, (_, target)) in self.pending_retargets(self.inventory_root_key()?).await? {
            if paths
                .iter()
                .any(|path| crate::domain::sources::contains_path(path, &target))
            {
                return Err(Deferred::busy_path(&alias));
            }
        }
        Ok(())
    }

    // The old target can be absent while a proven retarget is awaiting
    // permissions. A scan in that window must not retire its ownership proof.
    pub(in crate::application) async fn pending_retargets(
        &self,
        root: &str,
    ) -> Result<BTreeMap<String, (ManagedLink, String)>> {
        let mut pending = BTreeMap::new();
        let mut after: Option<(String, String)> = None;
        while let Some((id, path, payload)) = self
            .store
            .next_link_repair(
                root,
                after
                    .as_ref()
                    .map(|(id, path)| (id.as_str(), path.as_str())),
            )
            .await?
        {
            #[derive(Deserialize)]
            struct Saved {
                album_links: LinkWork,
            }
            let saved: Saved = serde_json::from_str(&payload)?;
            for task in saved.album_links.remaining {
                if let Some(row) = task.previous {
                    let destination = task.lyric.map_or_else(
                        || saved.album_links.item.actual_path.clone(),
                        |lyric| lyric.target,
                    );
                    pending.insert(row.link_path.clone(), (row, destination));
                }
            }
            after = Some((id, path));
        }
        Ok(pending)
    }

    // A filesystem can report an error after publishing a symlink but before
    // we can record its receipt. Retry those files on startup and when work
    // wakes the executor. Each checkpoint gets one turn per pass.
    pub(in crate::application) async fn repair_album_links(&self) -> Result<()> {
        #[derive(Deserialize)]
        struct Saved {
            album_links: LinkWork,
        }
        let key = root_key(&self.root)?;
        let mut after: Option<(String, String)> = None;
        while let Some((id, path, payload)) = self
            .store
            .next_link_repair(
                &key,
                after
                    .as_ref()
                    .map(|(id, path)| (id.as_str(), path.as_str())),
            )
            .await?
        {
            let result: Result<()> = async {
                let saved: Saved = serde_json::from_str(&payload)?;
                anyhow::ensure!(
                    saved.album_links.item.path == path,
                    "link checkpoint path changed"
                );
                let _guard = self.mutation.lock().await;
                if self.store.file_intent(&id, &path).await?.as_deref() != Some(&payload) {
                    // Another admitted writer already advanced this repair.
                    return Ok(());
                }
                let Some(job) = self.store.snapshot(&id).await? else {
                    return Ok(());
                };
                if job.status.is_terminal() {
                    self.apply_links(&job, saved.album_links).await?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let detail = error_message(&error);
                tracing::debug!(job=%id,%path,stage="link",%detail,"could not resume pending album link");
            }
            after = Some((id, path));
        }
        Ok(())
    }

    pub(super) async fn follow_move(
        &self,
        job: &Job,
        moved: MovedFile,
        source_path: String,
        version: Option<String>,
        primary: Option<&FolderPlan>,
    ) -> Result<()> {
        let MovedFile {
            item,
            identity,
            others,
            link_output,
            source: scope_source,
            lyric_moves,
            replacement,
            mut replaced_targets,
        } = moved;
        let album_folders = primary
            .into_iter()
            .chain(others.iter().filter_map(AlbumDestination::folder_plan))
            .cloned()
            .collect();
        let mut tasks = BTreeMap::new();
        let root = self
            .store
            .root_key(&job.id)
            .await?
            .unwrap_or(root_key(&self.root)?);
        let replaced_audio = replaced_targets.remove(&item.actual_path);
        if !item.actual_path.is_empty()
            && (source_path != item.actual_path || replaced_audio.is_some())
        {
            for row in self.store.managed_links(&root, &source_path).await? {
                tasks.insert(
                    row.link_path.clone(),
                    LinkTask::existing(row, None, replaced_audio.clone()),
                );
            }
        }
        for (source, target, identity) in lyric_moves {
            let replaced = replaced_targets.remove(&target);
            if source == target && replaced.is_none() {
                continue;
            }
            let lyric = LyricLink {
                source,
                target,
                identity,
            };
            for row in self.store.managed_links(&root, &lyric.source).await? {
                tasks.insert(
                    row.link_path.clone(),
                    LinkTask::existing(row, Some(lyric.clone()), replaced.clone()),
                );
            }
        }
        if matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged) {
            let lyrics = if job.kind == JobKind::ArchiveMusic && !others.is_empty() {
                let music_root = self.root.clone();
                let track = item.actual_path.clone();
                let expected = identity.clone();
                spawn_blocking(move || matching_lyrics(&music_root, &track, &expected)).await??
            } else {
                Vec::new()
            };
            for request in others {
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    tasks.entry(request.path.clone())
                {
                    let previous = self.store.managed_link(&root, &request.path).await?;
                    let companions = self
                        .lyric_link_tasks(&root, &request, &item.actual_path, &lyrics)
                        .await?;
                    entry.insert(LinkTask {
                        path: request.path.clone(),
                        anchor: Some(request.anchor.clone()),
                        previous,
                        replaced: None,
                        destination: Some(request),
                        lyric: None,
                        companions,
                    });
                }
            }
        }
        if tasks.is_empty() {
            return self
                .complete_moved_input(
                    &job.id,
                    &item,
                    &source_path,
                    (&identity, replacement.as_ref()),
                    version.as_deref(),
                    false,
                )
                .await;
        }
        // Persist the observed physical move and its dependent links before touching any alias.
        let mut remaining: Vec<_> = tasks.into_values().rev().collect();
        // Complete maintenance of earlier aliases before new destinations.
        remaining.sort_by_key(|task| task.anchor.is_none());
        let work = LinkWork {
            source_path: (source_path != item.path).then_some(source_path),
            root_key: root,
            item,
            identity,
            replacement,
            output_version: version,
            remaining,
            current: None,
            error: None,
            album_folders,
            link_output,
            scope_source,
        };
        self.checkpoint_links(&job.id, &work)
            .await
            .with_context(|| {
                format!(
                    "Record physical result at {:?} before changing managed links",
                    work.item.actual_path
                )
            })?;
        self.apply_links(job, work).boxed().await
    }

    async fn checkpoint_links(&self, job: &str, work: &LinkWork) -> Result<()> {
        #[derive(Serialize)]
        struct Checkpoint<'a> {
            album_links: &'a LinkWork,
        }
        let payload = serde_json::to_string(&Checkpoint { album_links: work })?;
        self.store
            .save_intent(job, &work.item.path, &payload)
            .await
            .with_context(|| {
                format!(
                    "Save managed link checkpoint for {:?}",
                    work.item.actual_path
                )
            })
    }

    pub(in crate::application) async fn apply_links(
        &self,
        job: &Job,
        work: LinkWork,
    ) -> Result<()> {
        anyhow::ensure!(
            root_key(&self.root)? == work.root_key,
            "music root changed during link operation"
        );
        let path = work.item.path.clone();
        let target = work.item.actual_path.clone();
        let paths = work.affected_paths();
        let scope: Vec<_> = paths.iter().map(String::as_str).collect();
        let _lease = self.queue.reserve(&job.id, &path, &scope)?;
        self.continue_links(job, work).await.or_else(|error| {
            if !job.status.is_terminal() {
                queue::check_cancelled()?;
            }
            if error.is::<Deferred>() {
                return Err(error);
            }
            if error.is::<MoveBusy>() {
                return Err(Deferred::busy_path(&path));
            }
            let detail = error_message(&error.context(format!(
                "Reconcile managed links for audio at {target:?}"
            )));
            tracing::debug!(job=%job.id, %path, %target, stage="link", %detail, "managed links awaiting reconciliation");
            Err(Deferred::reconciliation(FileErrorStage::Link, detail).into())
        })
    }

    async fn continue_links(&self, job: &Job, mut work: LinkWork) -> Result<()> {
        let published_only = job.status.is_terminal();
        while let Some(task) = work.remaining.last().cloned() {
            if !published_only {
                queue::check_cancelled()?;
            }
            let (source, target, identity) = match &task.lyric {
                Some(lyric) => (&*lyric.source, &*lyric.target, &lyric.identity),
                None => (work.source_path(), &*work.item.actual_path, &work.identity),
            };
            let source = source.to_owned();
            let target = target.to_owned();
            let link = &task.path;
            // Preserve the original move receipt for the inventory. Only
            // refresh the destination used by this alias, after proving it
            // is the same physical file across the in-place edit.
            let mut identity = identity.clone();
            if published_only
                && task.anchor.is_none()
                && task.replaced.is_none()
                && let Some(receipt) = task.previous.as_ref().and_then(ManagedLink::proven_receipt)
            {
                let root = self.root.clone();
                let path = target.clone();
                let expected = identity.clone();
                let refreshed = spawn_blocking(move || {
                    if entry_stamp(&root, &path)?.is_none() {
                        return Ok(None);
                    }
                    let current = filesystem::identity(&root, &path)?;
                    if current != expected
                        && current.same_file(&expected)
                        && links::owns_relocated_target(&root, &receipt, &path, &current)?
                    {
                        return anyhow::Ok(Some(current));
                    }
                    Ok(None)
                })
                .await??;
                if let Some(current) = refreshed {
                    if let Some(intent) = work.current.as_mut() {
                        intent.refresh_target(&current)?;
                    }
                    identity = current;
                }
            }
            let reconcile_only = published_only && task.anchor.is_some();
            let next = if let Some(intent) = &work.current {
                self.advance_link(intent.clone(), link, reconcile_only, published_only)
                    .await
            } else if reconcile_only {
                Ok(Progress::Unpublished)
            } else {
                let checked = if task.previous.is_none()
                    && let Some(destination) = &task.destination
                {
                    destination.check_unstarted(self, &work.album_folders).await
                } else {
                    Ok(())
                };
                match checked {
                    Err(error) if error.is::<Deferred>() => return Err(error),
                    Err(error) => Ok(Progress::Conflict(error)),
                    Ok(()) => {
                        let root = self.root.clone();
                        let task = task.clone();
                        let target = target.clone();
                        spawn_blocking(move || prepare(&root, &task, &source, &target, &identity))
                            .await?
                    }
                }
            };
            let next = match next {
                Err(error) if task.anchor.is_none() && !error.is::<MoveBusy>() => {
                    // The physical move already committed. Reporting this
                    // failure must retain the exact alias and its old target.
                    if !published_only {
                        queue::check_cancelled()?;
                    }
                    let message = link_detail(&work, link, error);
                    return self.pending_link(job, &work, message).await;
                }
                other => other,
            };
            let mut companions = Vec::new();
            let failure = match next {
                Ok(Progress::Advance(intent)) => {
                    work.current = Some(intent);
                    self.checkpoint_links(&job.id, &work).await?;
                    continue;
                }
                Ok(Progress::Unpublished) => {
                    return self.pause_links(job, &work).await;
                }
                Ok(Progress::SameTarget) => None,
                Ok(Progress::Verified(receipt, changed)) => {
                    let row = ManagedLink::from_receipt(&receipt)?;
                    if row.link_path != *link || row.target_path != target {
                        Some((
                            "album_link_conflict",
                            anyhow::anyhow!(
                                "Verified receipt points from {:?} to {:?}; expected {link:?} to {target:?}",
                                row.link_path,
                                row.target_path
                            ),
                            true,
                        ))
                    } else if self
                        .store
                        .save_managed_link(&work.root_key, &row, task.previous.as_ref())
                        .await
                        .with_context(|| format!("Record verified link {link:?} to {target:?}"))?
                    {
                        if changed && work.item.status == ItemStatus::Unchanged {
                            work.item.status = ItemStatus::Updated;
                        }
                        if let Some(lyric) = &task.lyric {
                            // New lyric outputs have a destination anchor.
                            // Maintenance tasks only update an existing alias.
                            if task.anchor.is_some()
                                && let Some(frozen) = &work.scope_source
                            {
                                self.record_music_lyric_link(
                                    job,
                                    &work.item.path,
                                    &work.item.actual_path,
                                    frozen,
                                    &row,
                                )
                                .await
                                .map_err(|error| {
                                    super::mapping_error(FileErrorStage::Link, link, error)
                                })?;
                            }
                            report_lyric(
                                &mut work.item,
                                lyric,
                                link,
                                AttachmentAction::Linked,
                                None,
                            );
                        } else {
                            if let Some(destination) = &task.destination {
                                if let Some(frozen) = &work.scope_source {
                                    let proposed =
                                        destination.proposed_output.as_deref().unwrap_or(link);
                                    self.record_music_output(
                                        job,
                                        &work.item.path,
                                        &target,
                                        frozen,
                                        format!(
                                            "link-{}",
                                            blake3::hash(proposed.as_bytes()).to_hex()
                                        ),
                                        link,
                                        None,
                                    )
                                    .await
                                    .map_err(|error| {
                                        super::mapping_error(FileErrorStage::Link, link, error)
                                    })?;
                                }
                                destination.confirm_link_folder(self, &receipt).await?;
                                let folder = destination.folder_plan();
                                if let Some(folder) = folder {
                                    let source = work.source_path().to_owned();
                                    annotate_secondary(folder, &mut work.item, &source);
                                }
                                if work.link_output
                                    && (destination.album_rule || job.archive_music.as_ref()
                                        .and_then(|options| options.tracks.as_ref())
                                        .is_some_and(|rule| rule.output == crate::domain::organization::ArchiveOutput::Link))
                                {
                                    self.confirm_output_sidecars(
                                        job,
                                        &work.item.path,
                                        &target,
                                        link,
                                        receipt.target_identity(),
                                        folder,
                                        destination.album_rule,
                                    ).boxed().await?;
                                }
                            }
                            work.item.links.push(link.clone());
                            companions = task.companions.clone();
                        }
                        None
                    } else {
                        Some((
                            "album_link_conflict",
                            anyhow::anyhow!(
                                "Managed link registration for {link:?} changed before saving its verified receipt"
                            ),
                            true,
                        ))
                    }
                }
                Ok(Progress::Pending(staging, error)) => {
                    let detail = link_detail(
                        &work,
                        link,
                        error.context(format!(
                            "Reconcile pending link using staged path {staging:?}"
                        )),
                    );
                    if work.link_output || job.kind == JobKind::ArchiveMusic {
                        return Err(Deferred::reconciliation(FileErrorStage::Link, detail).into());
                    }
                    return self.pending_link(job, &work, detail).await;
                }
                Ok(Progress::Unsupported(error)) => Some(("album_link_unsupported", error, true)),
                Ok(Progress::Disowned(error)) => {
                    if let Some(row) = &task.previous {
                        self.store.forget_managed_link(&work.root_key, row).await?;
                    }
                    Some(("album_link_conflict", error, false))
                }
                Ok(Progress::Conflict(error)) => {
                    if let Some(row) = &task.previous {
                        self.disown_changed_alias(&work.root_key, row).await?;
                    }
                    Some(("album_link_conflict", error, false))
                }
                Err(error) if error.is::<MoveBusy>() => return Err(Deferred::busy_path(link)),
                Err(error) => {
                    if !published_only {
                        queue::check_cancelled()?;
                    }
                    Some(("album_link_failed", error, true))
                }
            };
            if let Some((reason, error, replace_reason)) = failure {
                if replace_reason || work.error.is_none() {
                    work.error = Some(reason.into());
                }
                let detail = link_detail(&work, link, error);
                tracing::warn!(job=%job.id, %link, %target, stage="link", %reason, %detail, "album link could not be reconciled");
                if let Some(lyric) = &task.lyric {
                    report_lyric(
                        &mut work.item,
                        lyric,
                        link,
                        AttachmentAction::Skipped,
                        Some(detail.clone()),
                    );
                }
                work.item = work.item.with_file_error(FileErrorStage::Link, detail);
            }
            work.current = None;
            work.remaining.pop();
            work.remaining.extend(companions.into_iter().rev());
            self.checkpoint_links(&job.id, &work).await?;
        }
        if let Some(reason) = work.error.take()
            && matches!(
                work.item.status,
                ItemStatus::Updated | ItemStatus::Unchanged
            )
        {
            work.item.status =
                if work.item.status == ItemStatus::Unchanged && reason == "album_link_conflict" {
                    ItemStatus::Skipped
                } else {
                    ItemStatus::Failed
                };
            work.item.reason = Some(reason);
        }
        // An earlier pending result has diagnostics of its own. The retained
        // checkpoint only carries independently verified failures.
        if work.item.details.is_none() {
            work.item.details = Some(Box::default());
        }
        if published_only && self.store.has_input_item(&job.id, &work.item.path).await? {
            // The pending result already committed the physical move. Its
            // old identity must not overwrite a more recent observation.
            return self.store.complete_intent(&job.id, &work.item).await;
        }
        self.complete_moved_input(
            &job.id,
            &work.item,
            work.source_path(),
            (&work.identity, work.replacement.as_ref()),
            work.output_version.as_deref(),
            false,
        )
        .await
    }

    async fn advance_link(
        &self,
        intent: Intent,
        path: &str,
        reconcile_only: bool,
        terminal: bool,
    ) -> Result<Progress> {
        let root = self.root.clone();
        let path = path.to_owned();
        let activity = self.activity.clone();
        queue::spawn_publication(move || {
            if !terminal {
                queue::check_cancelled()?;
            }
            let before = entry_stamp(&root, &path).ok();
            let staging = intent.staging_path();
            let step = if reconcile_only {
                links::reconcile(&root, &intent)
            } else {
                links::advance(&root, &intent).map(Some)
            };
            Ok(match step {
                Ok(Some(Step::Checkpoint(intent))) => Progress::Advance(intent),
                Ok(Some(Step::Done(receipt))) => {
                    if let (Some(before), Ok(after)) = (before, entry_stamp(&root, &path))
                        && before != after
                        && links::owns_alias(&root, &receipt)?
                    {
                        activity.record_entry(&path, before, after);
                    }
                    Progress::Verified(receipt, true)
                }
                Ok(Some(Step::Conflict(error))) => Progress::Conflict(error),
                Ok(Some(Step::Pending(error))) => Progress::Pending(staging, error),
                Ok(Some(Step::Unsupported(error))) => Progress::Unsupported(error),
                Ok(None) => Progress::Unpublished,
                Err(error) if !error.is::<MoveBusy>() && intent.may_have_published() => {
                    Progress::Pending(staging, error)
                }
                Err(error) => return Err(error),
            })
        })
        .await?
    }

    async fn pending_link(&self, job: &Job, work: &LinkWork, detail: String) -> Result<()> {
        if job.status.is_terminal() && self.store.has_input_item(&job.id, &work.item.path).await? {
            return Ok(());
        }
        let mut item = work
            .item
            .clone()
            .with_file_error(FileErrorStage::Link, detail);
        item.status = ItemStatus::Failed;
        item.reason = Some("album_link_pending".into());
        self.complete_moved_input(
            &job.id,
            &item,
            work.source_path(),
            (&work.identity, work.replacement.as_ref()),
            work.output_version.as_deref(),
            true,
        )
        .await
    }

    async fn pause_links(&self, job: &Job, work: &LinkWork) -> Result<()> {
        if work.source_path() != work.item.actual_path
            || work.replacement.is_some()
            || !work.item.links.is_empty()
            || work.item.details.as_ref().is_some_and(|details| {
                details
                    .attachments
                    .iter()
                    .any(|attachment| attachment.action == AttachmentAction::Linked)
            })
        {
            self.complete_moved_input(
                &job.id,
                &work.item,
                work.source_path(),
                (&work.identity, work.replacement.as_ref()),
                work.output_version.as_deref(),
                true,
            )
            .await?;
        }
        self.store
            .clear_file_inventory_scope(&job.id, &work.item.path)
            .await
    }

    async fn disown_changed_alias(&self, root_key: &str, row: &ManagedLink) -> Result<()> {
        let root = self.root.clone();
        let receipt = serde_json::from_str::<Receipt>(&row.receipt)?;
        if !spawn_blocking(move || links::owns_alias(&root, &receipt)).await?? {
            self.store.forget_managed_link(root_key, row).await?;
        }
        Ok(())
    }

    async fn lyric_link_tasks(
        &self,
        root: &str,
        request: &AlbumDestination,
        audio: &str,
        lyrics: &[LyricLink],
    ) -> Result<Vec<LinkTask>> {
        let (_, name) = parts(audio);
        let (target, target_name) = parts(&request.path);
        let mut tasks = Vec::new();
        for lyric in lyrics {
            let (_, lyric_name) = parts(&lyric.source);
            let Some(name) = links::lyric_target(lyric_name, name, target_name) else {
                continue;
            };
            let path = joined(target, &name);
            let previous = self.store.managed_link(root, &path).await?;
            tasks.push(LinkTask {
                path,
                anchor: Some(request.anchor.clone()),
                previous,
                replaced: None,
                destination: None,
                lyric: Some(lyric.clone()),
                companions: vec![],
            });
        }
        Ok(tasks)
    }
}

fn report_lyric(
    item: &mut JobItem,
    lyric: &LyricLink,
    alias: &str,
    action: AttachmentAction,
    message: Option<String>,
) {
    item.details
        .get_or_insert_with(Box::default)
        .attachments
        .push(AttachmentResult {
            source: lyric.source.clone(),
            target: alias.to_owned(),
            action,
            message,
        });
}

fn parts(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn joined(parent: &str, filename: &str) -> String {
    if parent.is_empty() {
        filename.to_owned()
    } else {
        format!("{parent}/{filename}")
    }
}

pub(super) fn capture_assembly_targets(
    root: &Path,
    moved: &mut MovedFile,
    in_place: bool,
) -> Result<BTreeMap<String, Target>> {
    let audio = &moved.item.actual_path;
    if in_place {
        moved.lyric_moves = matching_lyrics(root, audio, &moved.identity)?
            .into_iter()
            .map(|lyric| (lyric.source, lyric.target, lyric.identity))
            .collect();
    }
    let mut before = BTreeMap::new();
    before.insert(
        audio.clone(),
        links::observe_target(root, audio, &moved.identity)?,
    );
    for (_, target, identity) in &moved.lyric_moves {
        before.insert(
            target.clone(),
            links::observe_target(root, target, identity)?,
        );
    }
    Ok(before)
}

fn matching_lyrics(root: &Path, audio: &str, expected: &FileIdentity) -> Result<Vec<LyricLink>> {
    let (parent, name) = parts(audio);
    let (directory, _) = filesystem::open_parent(root, audio)?;
    anyhow::ensure!(
        filesystem::identity(root, audio)? == *expected,
        "Link source changed"
    );
    let mut lyrics = Vec::new();
    for lyric in filesystem::lyrics::lyric_names(&directory, name)? {
        let source = joined(parent, &lyric);
        // Do not turn a lyric alias (or a nonregular entry) into a link chain.
        let entry = rustix::fs::statat(
            &directory,
            lyric.as_str(),
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        );
        match entry {
            Ok(entry)
                if rustix::fs::FileType::from_raw_mode(entry.st_mode)
                    == rustix::fs::FileType::RegularFile =>
            {
                let identity = filesystem::identity(root, &source)?;
                lyrics.push(LyricLink {
                    target: source.clone(),
                    source,
                    identity,
                });
            }
            Ok(_) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => {
                return Err(error).with_context(|| format!("Verify linked lyric {source:?}"));
            }
        }
    }
    anyhow::ensure!(
        filesystem::identity(root, audio)? == *expected,
        "Link source changed"
    );
    Ok(lyrics)
}

fn link_detail(work: &LinkWork, link: &str, error: anyhow::Error) -> String {
    let source = work.source_path();
    let target = &work.item.actual_path;
    let mut context = if source != target && work.item.status == ItemStatus::Updated {
        format!("Update album link {link:?} after moving audio from {source:?} to {target:?}")
    } else {
        format!("Update album link {link:?} for audio at {target:?}")
    };
    if !work.item.links.is_empty() {
        context.push_str(&format!(" ({} verified links)", work.item.links.len()));
    }
    error_message(&error.context(context))
}
