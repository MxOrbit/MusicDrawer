mod retarget;

pub(in crate::application) use retarget::RetargetState;

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    AlbumDestination, AssemblyReplacement, Deferred, FolderPlan, MovedFile, error_message,
    has_automation_exclusions,
};
use crate::{
    application::{Application, queue, root_key},
    domain::{
        diagnostics::{AttachmentAction, AttachmentResult, FileError, FileErrorStage},
        jobs::{ItemStatus, Job, JobItem},
    },
    infrastructure::{
        filesystem::{
            self, FileIdentity, PinnedDirectory,
            activity::{MoveBusy, entry_stamp},
            links::{self, Intent, Preparation, Receipt, Step, Target},
            lyrics::{self, AliasProof},
            merge_audio,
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

pub(super) type AlternateLinks = BTreeMap<String, Vec<ManagedLink>>;

#[derive(Clone, Serialize, Deserialize)]
struct LinkTask {
    path: String,
    anchor: Option<String>,
    previous: Option<ManagedLink>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verified_source_spelling: bool,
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
    fn existing(
        source: &str,
        row: ManagedLink,
        lyric: Option<LyricLink>,
        replaced: Option<Target>,
    ) -> Self {
        Self {
            path: row.link_path.clone(),
            anchor: None,
            verified_source_spelling: row.target_path != source,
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
    link_output: bool,
    scope_source: super::GroupSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    lyric_aliases: Option<Vec<AliasProof>>,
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
            let registered_source = row.target_path == source || task.verified_source_spelling;
            if !registered_source && row.target_path != target {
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
                && registered_source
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
    /// Alternate spellings must be proved while both names still resolve.
    /// The move checkpoint carries these registrations through publication.
    pub(super) async fn capture_alternate_move_links(
        &self,
        job: &Job,
        intent: &merge_audio::Intent,
    ) -> Result<AlternateLinks> {
        let key = self.inventory_root_key()?;
        let ignored = job.output_ignore();
        let lyrics = intent.lyric_moves();
        let sources = std::iter::once((intent.source_path(), intent.output_identity()))
            .chain(
                lyrics
                    .iter()
                    .map(|(source, _, identity)| (source.as_str(), identity)),
            )
            .collect::<Vec<_>>();
        let mut candidates = Vec::new();
        for (source, identity) in sources {
            for row in self.store.managed_links_at_spelling(key, source).await? {
                if row.target_path != source
                    && !ignored(&row.link_path)
                    && let Some(receipt) = row.proven_receipt()
                    && receipt.target_identity().same_file(identity)
                {
                    candidates.push((source.to_owned(), row, receipt));
                }
            }
        }
        if candidates.is_empty() {
            return Ok(BTreeMap::new());
        }
        let root = self.root.clone();
        spawn_blocking(move || {
            let mut aliases = AlternateLinks::new();
            for (source, row, receipt) in candidates {
                if links::owns_target_at_spelling(&root, &receipt, &source)?
                    && links::owns_alias(&root, &receipt)?
                {
                    aliases.entry(source).or_default().push(row);
                }
            }
            Ok(aliases)
        })
        .await?
    }

    /// A frozen automation scope cannot retarget aliases in excluded paths.
    /// Check their receipts while the original targets still exist.
    pub(in crate::application) async fn protected_link_dependency(
        &self,
        job: &Job,
        targets: Vec<&str>,
    ) -> Result<Option<String>> {
        if !has_automation_exclusions(job) {
            return Ok(None);
        }
        let ignored = job.output_ignore();
        let key = self.inventory_root_key()?;
        let mut candidates = Vec::new();
        for target in targets {
            candidates.extend(
                self.store
                    .managed_links_at_spelling(key, target)
                    .await?
                    .into_iter()
                    .filter(|row| ignored(&row.link_path))
                    .filter_map(|row| row.proven_receipt())
                    .map(|receipt| (target.to_owned(), receipt)),
            );
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let root = self.root.clone();
        spawn_blocking(move || {
            for (target, receipt) in candidates {
                if links::owns_target_at_spelling(&root, &receipt, &target)?
                    && links::owns_alias(&root, &receipt)?
                {
                    return Ok(Some(protected_link_detail(&target, receipt.link_path())));
                }
            }
            Ok(None)
        })
        .await?
    }

    pub(super) async fn protected_move_dependency(
        &self,
        job: &Job,
        intent: &merge_audio::Intent,
        album: Option<&str>,
    ) -> Result<Option<FileError>> {
        if !has_automation_exclusions(job) {
            return Ok(None);
        }
        let lyrics = intent.lyric_moves();
        self.protected_audio_dependency(
            job,
            intent.source_path(),
            lyrics
                .iter()
                .map(|(source, _, _)| source.as_str())
                .collect(),
            Some((&intent.target_path(), album)),
        )
        .await
    }

    pub(super) async fn protected_audio_dependency<'a>(
        &self,
        job: &Job,
        source: &'a str,
        lyrics: Vec<&'a str>,
        destination: Option<(&str, Option<&str>)>,
    ) -> Result<Option<FileError>> {
        if let Some(message) = self
            .protected_link_dependency(job, std::iter::once(source).chain(lyrics).collect())
            .await?
        {
            return Ok(Some(FileError {
                stage: FileErrorStage::Link,
                message,
            }));
        }
        self.protected_cue_dependency(job, source, destination)
            .await
    }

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
            let saved: Saved = match serde_json::from_str(&payload) {
                Ok(saved) => saved,
                Err(error) => {
                    // Preserve the registered aliases for the known source
                    // while leaving unrelated paths available to other jobs.
                    tracing::warn!(job=%id, %path, %error, "could not decode pending link repair");
                    if let Some((source, target)) = self.store.link_repair_scope(&id, &path).await?
                    {
                        for row in self.store.managed_links(root, &source).await? {
                            pending.insert(row.link_path.clone(), (row, target.clone()));
                        }
                    }
                    after = Some((id, path));
                    continue;
                }
            };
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

    // Also reconcile links before an admitted writer takes leases on aliases.
    pub(in crate::application) async fn repair_album_links(&self) -> Result<()> {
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
            if let Err(error) = self
                .reconcile_terminal_file_intent(&id, path.clone(), &payload)
                .await
            {
                if error.is::<queue::Stopping>() {
                    return Err(error);
                }
                let detail = error_message(&error);
                tracing::debug!(job=%id,%path,stage="link",%detail,"could not resume pending album link");
            }
            after = Some((id, path));
        }
        Ok(())
    }

    pub(in crate::application) async fn repair_link_intent(
        &self,
        job: &Job,
        path: &str,
        payload: &str,
        work: LinkWork,
    ) -> Result<()> {
        anyhow::ensure!(work.item.path == path, "link checkpoint path changed");
        let _guard = self.mutation.lock().await;
        queue::check_shutdown()?;
        if self.store.file_intent(&job.id, path).await?.as_deref() == Some(payload)
            && self
                .store
                .snapshot(&job.id)
                .await?
                .is_some_and(|job| job.status.is_terminal())
        {
            self.apply_links(job, work).await?;
        }
        Ok(())
    }

    pub(super) fn follow_move(
        &self,
        job: &Job,
        moved: MovedFile,
        source_path: String,
        version: Option<String>,
        primary: Option<&FolderPlan>,
        alternate_links: AlternateLinks,
    ) -> impl Future<Output = Result<()>> {
        Box::pin(self.finish_moved_links(
            job,
            moved,
            source_path,
            version,
            primary,
            alternate_links,
        ))
    }

    async fn finish_moved_links(
        &self,
        job: &Job,
        moved: MovedFile,
        source_path: String,
        version: Option<String>,
        primary: Option<&FolderPlan>,
        mut alternate_links: AlternateLinks,
    ) -> Result<()> {
        let MovedFile {
            mut item,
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
            .context("missing album link job")?;
        let ignored = job.output_ignore();
        let replaced_audio = replaced_targets.remove(&item.actual_path);
        if !item.actual_path.is_empty()
            && (source_path != item.actual_path || replaced_audio.is_some())
        {
            let exact = self.store.managed_links(&root, &source_path).await?;
            let verified = alternate_links.remove(&source_path).into_iter().flatten();
            for row in exact.into_iter().chain(verified) {
                if source_path != item.actual_path && ignored(&row.link_path) {
                    continue;
                }
                tasks.insert(
                    row.link_path.clone(),
                    LinkTask::existing(&source_path, row, None, replaced_audio.clone()),
                );
            }
        }
        for (source, target, identity) in lyric_moves {
            if ignored(&source) || ignored(&target) {
                continue;
            }
            let replaced = replaced_targets.remove(&target);
            if source == target && replaced.is_none() {
                continue;
            }
            let lyric = LyricLink {
                source,
                target,
                identity,
            };
            let exact = self.store.managed_links(&root, &lyric.source).await?;
            let verified = alternate_links.remove(&lyric.source).into_iter().flatten();
            for row in exact.into_iter().chain(verified) {
                if lyric.source != lyric.target && ignored(&row.link_path) {
                    continue;
                }
                tasks.insert(
                    row.link_path.clone(),
                    LinkTask::existing(&lyric.source, row, Some(lyric.clone()), replaced.clone()),
                );
            }
        }
        let mut lyric_aliases = None;
        if matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged) && !others.is_empty()
        {
            let music_root = self.root.clone();
            let track = item.actual_path.clone();
            let expected = identity.clone();
            let observed = queue::spawn_publication(move || {
                let (directory, _) = filesystem::open_parent(&music_root, &track)?;
                let (names, aliases) = lyrics::select(&music_root, &track, &directory, &|_| false)?;
                let lyrics = matching_lyrics(&music_root, &track, &expected, &directory, names)?;
                anyhow::Ok((lyrics, aliases))
            })
            .await?;
            let (lyrics, others) = match observed {
                Ok((lyrics, aliases)) => {
                    lyric_aliases = Some(aliases);
                    (lyrics, others)
                }
                Err(error) if error.is::<lyrics::Conflict>() => {
                    let issue = super::music::failures::Issue::read(&item.actual_path, error)?;
                    let failed = issue.item(item.actual_path.clone());
                    let details = failed.details.expect("lyric conflict details");
                    item.status = ItemStatus::Failed;
                    item.reason = failed.reason;
                    let recorded = item.details.get_or_insert_with(Box::default);
                    recorded.archive_conflicting_paths = details.archive_conflicting_paths;
                    recorded.file_errors.extend(details.file_errors);
                    (Vec::new(), Vec::new())
                }
                Err(error) => return Err(error),
            };
            for request in others {
                if ignored(&request.path) {
                    continue;
                }
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    tasks.entry(request.path.clone())
                {
                    let previous = self.store.managed_link(&root, &request.path).await?;
                    let companions = self
                        .lyric_link_tasks(&root, &request, &item.actual_path, &lyrics, &ignored)
                        .await?;
                    entry.insert(LinkTask {
                        path: request.path.clone(),
                        anchor: Some(request.anchor.clone()),
                        previous,
                        verified_source_spelling: false,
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
            lyric_aliases,
        };
        self.checkpoint_links(&job.id, &work)
            .await
            .with_context(|| {
                format!(
                    "Record physical result at {:?} before changing managed links",
                    work.item.actual_path
                )
            })?;
        self.apply_links(job, work).await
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

    pub(in crate::application) fn apply_links(
        &self,
        job: &Job,
        work: LinkWork,
    ) -> impl Future<Output = Result<()>> {
        Box::pin(self.commit_links(job, work))
    }

    async fn commit_links(&self, job: &Job, work: LinkWork) -> Result<()> {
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
            if error.is::<queue::Stopping>() {
                return Err(error);
            }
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
        let ignored = job.output_ignore();
        while let Some(task) = work.remaining.last().cloned() {
            queue::check_shutdown()?;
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
            // An in-place replacement only refreshes the target evidence in
            // SQL. It can keep the receipt without writing the symlink.
            let refresh_only = task.anchor.is_none()
                && source == target
                && work.current.is_none()
                && task
                    .previous
                    .as_ref()
                    .is_some_and(|row| row.target_path == target);
            if (ignored(link) && !refresh_only) || ignored(&source) || ignored(&target) {
                work.remaining.pop();
                work.current = None;
                self.checkpoint_links(&job.id, &work).await?;
                continue;
            }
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
                let aliases = work
                    .lyric_aliases
                    .as_ref()
                    .filter(|_| task.anchor.is_some())
                    .map(|saved| (work.item.actual_path.clone(), saved.clone()));
                self.advance_link(
                    intent.clone(),
                    link,
                    reconcile_only,
                    published_only,
                    aliases,
                )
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
                Err(error) if error.is::<queue::Stopping>() => return Err(error),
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
                            if task.anchor.is_some() {
                                self.record_music_lyric_link(
                                    job,
                                    &work.item.path,
                                    &work.item.actual_path,
                                    &work.scope_source,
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
                                let proposed = destination
                                    .proposed_output
                                    .as_deref()
                                    .context("Missing planned link name")?;
                                self.record_music_output(
                                    job,
                                    &work.item.path,
                                    &target,
                                    &work.scope_source,
                                    format!("link-{}", blake3::hash(proposed.as_bytes()).to_hex()),
                                    link,
                                    None,
                                )
                                .await
                                .map_err(|error| {
                                    super::mapping_error(FileErrorStage::Link, link, error)
                                })?;
                                destination.confirm_link_folder(self, &receipt).await?;
                                let folder = destination.folder_plan();
                                if let Some(folder) = folder {
                                    folder.annotate(&mut work.item);
                                }
                                self.confirm_output_sidecars(
                                    job,
                                    &work.item.path,
                                    &target,
                                    receipt.target_identity(),
                                    destination,
                                )
                                .boxed()
                                .await?;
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
                    return Err(Deferred::reconciliation(FileErrorStage::Link, detail).into());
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
            if let Some((mut reason, error, replace_reason)) = failure {
                if let Some(conflict) = error.downcast_ref::<lyrics::Conflict>() {
                    work.item
                        .details
                        .get_or_insert_with(Box::default)
                        .archive_conflicting_paths
                        .clone_from(&conflict.paths);
                    reason = "lyrics_conflict";
                }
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
        if published_only
            && self
                .store
                .has_link_repair_outcome(&job.id, &work.item.path)
                .await?
        {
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
        aliases: Option<(String, Vec<AliasProof>)>,
    ) -> Result<Progress> {
        let root = self.root.clone();
        let path = path.to_owned();
        let activity = self.activity.clone();
        queue::spawn_publication(self.activity.recording(move || {
            queue::check_shutdown()?;
            if !terminal {
                queue::check_cancelled()?;
            }
            let before = entry_stamp(&root, &path).ok();
            let staging = intent.staging_path();
            let step = if reconcile_only {
                links::reconcile(&root, &intent)
            } else {
                links::advance_verified(&root, &intent, || {
                    if let Some((audio, saved)) = &aliases {
                        lyrics::verify_aliases(&root, audio, saved)?;
                    }
                    Ok(())
                })
                .map(Some)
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
        }))
        .await?
    }

    async fn pending_link(&self, job: &Job, work: &LinkWork, detail: String) -> Result<()> {
        if job.status.is_terminal()
            && self
                .store
                .has_link_repair_outcome(&job.id, &work.item.path)
                .await?
        {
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
        ignored: impl Fn(&str) -> bool,
    ) -> Result<Vec<LinkTask>> {
        let (_, name) = parts(audio);
        let (target, target_name) = parts(&request.path);
        let mut tasks = Vec::new();
        for lyric in lyrics {
            if ignored(&lyric.source) {
                continue;
            }
            let (_, lyric_name) = parts(&lyric.source);
            let Some(name) = links::lyric_target(lyric_name, name, target_name) else {
                continue;
            };
            let path = joined(target, &name);
            if ignored(&path) {
                continue;
            }
            let previous = self.store.managed_link(root, &path).await?;
            tasks.push(LinkTask {
                path,
                anchor: Some(request.anchor.clone()),
                previous,
                verified_source_spelling: false,
                replaced: None,
                destination: None,
                lyric: Some(lyric.clone()),
                companions: vec![],
            });
        }
        Ok(tasks)
    }
}

fn protected_link_detail(target: &str, link: &str) -> String {
    format!(
        "Kept {target:?} in place because managed link {link:?} is excluded from this folder automation"
    )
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
        let (directory, name) = filesystem::open_parent(root, audio)?;
        let names = lyrics::lyric_names(&directory, name)?;
        moved.lyric_moves = matching_lyrics(root, audio, &moved.identity, &directory, names)?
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

fn matching_lyrics(
    root: &Path,
    audio: &str,
    expected: &FileIdentity,
    directory: &PinnedDirectory,
    names: Vec<String>,
) -> Result<Vec<LyricLink>> {
    let (parent, _) = parts(audio);
    anyhow::ensure!(
        filesystem::identity(root, audio)? == *expected,
        "Link source changed"
    );
    let mut lyrics = Vec::new();
    for lyric in names {
        let source = joined(parent, &lyric);
        // Do not turn a lyric alias (or a nonregular entry) into a link chain.
        let entry = rustix::fs::statat(
            directory,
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
