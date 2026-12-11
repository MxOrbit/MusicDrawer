mod capture;
mod plan;

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use unicode_normalization::UnicodeNormalization;

use super::{Application, Operation, now_millis, queue, root_key};
use crate::{
    domain::{
        inventory::Publish,
        jobs::{ItemStatus, Job, JobItem, JobStatus},
        media::Media,
    },
    infrastructure::{
        filesystem::{
            self, FileIdentity,
            activity::MoveBusy,
            release_archive::{self as fs, Outcome},
        },
        monitor,
    },
};
use plan::{Preparation, skipped};

#[derive(Serialize, Deserialize)]
struct SavedAlbum {
    intent: fs::Intent,
    members: Vec<Member>,
    release_key: String,
}

#[derive(Serialize, Deserialize)]
struct Member {
    path: String,
    identity: FileIdentity,
    media: Media,
}

impl Member {
    // Only attach a new path and retarget its aliases when the original audio
    // is still present there. A directory-level result alone cannot prove it.
    fn observe(
        self,
        root: &Path,
        actual_path: String,
        status: ItemStatus,
        reason: Option<&str>,
    ) -> (JobItem, FileIdentity, Option<String>) {
        let moved = actual_path != self.path;
        let mut item = JobItem {
            path: self.path,
            actual_path,
            status,
            reason: reason.map(str::to_owned),
            media: Some(self.media),
            details: None,
            updated_fields: Vec::new(),
            links: Vec::new(),
            missing: Vec::new(),
        };
        let version = if moved {
            monitor::fingerprint(root, &item.actual_path)
                .ok()
                .filter(|(_, id)| id == &self.identity)
                .map(|(v, _)| v)
        } else {
            None
        };
        // A companion can be unreadable or change during fingerprinting.
        // The audio's identity still establishes its location independently.
        if version.is_none()
            && filesystem::identity(root, &item.actual_path).ok().as_ref() != Some(&self.identity)
        {
            item.actual_path.clear();
            item.status = ItemStatus::Failed;
            item.reason = Some("album_archive_conflict".into());
        }
        (item, self.identity, version)
    }
}

fn normalized(path: &str) -> String {
    path.nfkc().flat_map(char::to_lowercase).collect()
}

impl Application {
    pub(super) async fn run_album_archive(&self, job: &Job) -> Result<()> {
        if !self.store.archive_inputs_sealed(&job.id).await?
            && let Err(error) = self.capture_album_inputs(job).await?
        {
            tracing::warn!(job=%job.id,%error,"could not enumerate album archive inputs");
            return self
                .store
                .set_status(&job.id, JobStatus::Failed, Some("directory_unavailable"))
                .await;
        }
        let mut after = None;
        while let Some(album) = self
            .store
            .next_archive_group(&job.id, after.as_deref())
            .await?
        {
            queue::check_cancelled()?;
            if !self.store.deferred_file(&job.id, &album).await? {
                self.work_album_group(job, &album).await?;
            }
            after = Some(album);
        }
        while let Some(due) = self.store.earliest_deferred(&job.id).await? {
            let delay = due.saturating_sub(now_millis()?).max(0) as u64;
            queue::interruptible(tokio::time::sleep(std::time::Duration::from_millis(delay)))
                .await?;
            for album in self
                .store
                .next_deferred(&job.id, None, now_millis()?, 128)
                .await?
            {
                self.work_album_group(job, &album).await?;
            }
        }
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    async fn work_album_group(&self, job: &Job, album: &str) -> Result<()> {
        let paths = self.store.archive_group_paths(&job.id, album).await?;
        for path in &paths {
            let track = self.telemetry.track(&job.id, path);
            track.start().await?;
            track.end_file_wait().await?;
        }
        let track = self.telemetry.track(&job.id, album);
        let result = async {
            let _lease = self.queue.reserve(&job.id, album, &[album])?;
            let mut payload = self.store.archive_group_intent(&job.id, album).await?;
            if payload.is_none() {
                if !album.is_empty()
                    && Path::new(album).starts_with(&job.directory)
                    && job.origin.is_some()
                {
                    let _writer = self.mutation.lock().await;
                    self.check_commit_grace(job, album, true).await?;
                }
                track
                    .stage(
                        super::telemetry::Stage::Read,
                        self.plan_album_group(job, album),
                    )
                    .await?;
                payload = self.store.archive_group_intent(&job.id, album).await?;
            }
            if let Some(payload) = payload {
                track
                    .stage(
                        super::telemetry::Stage::Write,
                        self.apply_album_group(job, album, &payload),
                    )
                    .await?;
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(error) = result {
            if error.is::<queue::Deferred>() {
                let wait = error.downcast_ref::<queue::Deferred>().expect("deferred");
                if wait.reason == "file_busy" {
                    for path in &paths {
                        self.telemetry
                            .track(&job.id, path)
                            .begin_file_wait()
                            .await?;
                    }
                }
                return self
                    .store
                    .defer_file(
                        &job.id,
                        album,
                        wait.reason,
                        i64::try_from(wait.delay.as_millis())?.max(100),
                    )
                    .await;
            }
            return Err(error);
        }
        for path in &paths {
            self.telemetry.track(&job.id, path).finish().await?;
        }
        self.activity.forget_path(&job.id, album, true);
        self.store.clear_deferred(&job.id, album).await?;
        Ok(())
    }

    pub(super) async fn recover_album_intents(&self, job: &Job) -> Result<()> {
        let mut cursor = None;
        while let Some(album) = self
            .store
            .next_archive_group(&job.id, cursor.as_deref())
            .await?
        {
            if let Some(payload) = self.store.archive_group_intent(&job.id, &album).await?
                && let Err(err) = self.apply_album_group(job, &album, &payload).await
                && !err.is::<queue::Deferred>()
            {
                tracing::warn!(job=%job.id,%album,%err,"saved album operation awaiting reconciliation");
            }
            cursor = Some(album);
        }
        Ok(())
    }

    async fn plan_album_group(&self, job: &Job, album: &str) -> Result<()> {
        let options = job
            .archive_albums
            .clone()
            .context("missing album archive options")?;
        let paths = self.store.archive_group_paths(&job.id, album).await?;
        let skip =
            |reason: &str| Preparation::Done(paths.iter().map(|p| skipped(p, reason)).collect());
        let mut claims = BTreeMap::new();
        let mut before = BTreeMap::new();
        let key = root_key(&self.root)?;
        let mut changed = false;
        for path in &paths {
            if let Some(input) = self.resolve_job_path(job, path).await?
                && input.path == *path
            {
                claims.insert(path.clone(), input.identity);
                before.insert(path.clone(), self.store.inventory_path(&key, path).await?);
            } else {
                changed = true;
            }
        }
        let mut reads = Vec::new();
        let prepared = if album.is_empty() {
            skip("album_archive_unsafe")
        } else if !Path::new(album).starts_with(&job.directory)
            || !self.source_path_owned(job, album).await?
        {
            skip("album_partial_selection")
        } else if changed {
            skip("source_changed")
        } else {
            let root = self.root.clone();
            let folder = album.to_owned();
            let selected = paths.clone();
            let options = options.clone();
            let (planned, observed) = spawn_blocking(move || {
                let mut observed = Vec::new();
                let result =
                    plan::plan(&root, &folder, &selected, &claims, &options, &mut observed);
                (result, observed)
            })
            .await?;
            reads = observed;
            match planned {
                Ok(plan) => plan,
                Err(error) => {
                    tracing::warn!(job=%job.id,%album,%error,"album archive inspection failed");
                    Preparation::Done(
                        paths
                            .iter()
                            .cloned()
                            .map(|p| JobItem::failed(p, "album_archive_failed"))
                            .collect(),
                    )
                }
            }
        };
        let mut file_ids = BTreeMap::new();
        for (path, media, observed) in reads {
            match self
                .register_file_read(
                    &job.id,
                    &path,
                    &path,
                    before.remove(&path).flatten(),
                    observed,
                    media,
                )
                .await?
            {
                Publish::Applied { file_id, .. } => {
                    file_ids.insert(path, file_id);
                }
                Publish::Stale => {
                    return Err(queue::Deferred::new("file_busy", Duration::from_secs(1)).into());
                }
            }
        }
        let items = match prepared {
            Preparation::Done(items) => items,
            Preparation::Move(saved) => {
                let target = saved.intent.target_path();
                if self
                    .store
                    .can_relocate_album_directory(
                        &root_key(&self.root)?,
                        album,
                        &options.destination,
                        &saved.release_key,
                        target,
                        &normalized(target),
                    )
                    .await?
                {
                    return self
                        .store
                        .save_archive_group_intent(&job.id, album, &serde_json::to_string(&saved)?)
                        .await;
                }
                saved
                    .members
                    .iter()
                    .map(|m| {
                        let mut item = skipped(&m.path, "destination_exists");
                        item.media = Some(m.media.clone());
                        item
                    })
                    .collect()
            }
        };
        for item in items {
            let id = file_ids.get(&item.path).and_then(Option::as_deref);
            self.store.put_file_item(&job.id, id, &item).await?;
        }
        self.store.finish_archive_group(&job.id, album).await
    }

    async fn apply_album_group(&self, job: &Job, album: &str, payload: &str) -> Result<()> {
        let saved: SavedAlbum = serde_json::from_str(payload)?;
        ensure!(
            album == saved.intent.source_path(),
            "archive source checkpoint mismatch"
        );
        let _lease = self
            .queue
            .reserve(&job.id, album, &[album, saved.intent.target_path()])?;
        let _guard = self.mutation.lock().await;
        let key = root_key(&self.root)?;
        ensure!(
            self.store.root_key(&job.id).await?.as_ref() == Some(&key),
            "archive music root changed"
        );
        let root = self.root.clone();
        let activity = self.activity.clone();
        let target = saved.intent.target_path().to_owned();
        let intent = saved.intent;
        let (intent, mut evidence) = spawn_blocking(move || {
            let evidence = intent.activity(&root).ok();
            (intent, evidence)
        })
        .await
        .context("joining album activity observation")?;
        if !job.status.is_terminal()
            && evidence.is_some()
            && let Err(error) = self.check_commit_grace(job, album, true).await
        {
            if error.is::<queue::Deferred>() {
                self.store
                    .clear_unpublished_album_intent(&job.id, album, payload)
                    .await?;
            }
            return Err(error);
        }
        let published_only = job.status.is_terminal();
        let confirmed_unpublished = evidence.is_some();
        self.store
            .mark_archive_inventory_scope(&job.id, album, album, &target)
            .await?;
        let root = self.root.clone();
        let outcome = spawn_blocking(move || {
            let outcome = fs::apply_observed(&root, &intent, published_only, evidence.as_mut())?;
            if outcome == Outcome::Moved
                && let Some(evidence) = evidence
            {
                activity.record_own(&root, evidence);
            }
            Ok::<_, anyhow::Error>(outcome)
        })
        .await?;
        let (moved, status, reason) = match outcome {
            Ok(Outcome::Moved) => (true, ItemStatus::Updated, None),
            Ok(Outcome::AtTarget(reason)) => (true, ItemStatus::Failed, Some(reason)),
            Ok(Outcome::AtSource(reason)) => (false, ItemStatus::Skipped, Some(reason)),
            Ok(Outcome::Conflict) => (false, ItemStatus::Failed, Some("album_archive_conflict")),
            Err(error) if error.is::<filesystem::UnpublishedMove>() => {
                return self
                    .store
                    .clear_archive_inventory_scope(&job.id, album)
                    .await;
            }
            Err(error) if error.is::<MoveBusy>() => {
                if confirmed_unpublished {
                    self.store
                        .clear_archive_inventory_scope(&job.id, album)
                        .await?;
                }
                return Err(queue::Deferred::new("file_busy", Duration::from_secs(1)).into());
            }
            Err(error) => {
                tracing::warn!(job=%job.id,%album,%error,"album archive awaiting reconciliation");
                for member in saved.members {
                    if !self
                        .store
                        .has_final_archive_item(&job.id, &member.path)
                        .await?
                    {
                        let mut item = JobItem::failed(member.path, "album_archive_pending");
                        item.actual_path.clear();
                        item.media = Some(member.media);
                        self.store.put_item(&job.id, &item).await?;
                    }
                }
                return Ok(());
            }
        };
        let options = job
            .archive_albums
            .as_ref()
            .context("missing album archive options")?;
        let registry_conflict = moved
            && !self
                .store
                .relocate_album_directory(
                    &key,
                    album,
                    &options.destination,
                    &saved.release_key,
                    &target,
                    &normalized(&target),
                )
                .await?;
        for member in saved.members {
            if self
                .store
                .has_final_archive_item(&job.id, &member.path)
                .await?
            {
                continue;
            }
            if job.status.is_terminal()
                && let Some(payload) = self.store.file_intent(&job.id, &member.path).await?
            {
                // A previous repair may already have published a new alias.
                // Its saved receipt must be reconciled before rebuilding any link work.
                let Operation::Links { album_links } = Operation::restore(job.kind, &payload)?
                else {
                    anyhow::bail!("invalid link checkpoint for archived track");
                };
                self.apply_links(&job.id, *album_links).await?;
                continue;
            }
            let root = self.root.clone();
            let relative = Path::new(&member.path).strip_prefix(album)?;
            let actual = if moved {
                Path::new(&target)
                    .join(relative)
                    .to_str()
                    .context("invalid archive member path")?
                    .to_owned()
            } else {
                member.path.clone()
            };
            let (status, reason) = if registry_conflict {
                (ItemStatus::Failed, Some("album_archive_conflict"))
            } else {
                (status, reason)
            };
            let (item, id, version) =
                spawn_blocking(move || member.observe(&root, actual, status, reason)).await?;
            self.follow_archived_track(job, item, id, version).await?;
        }
        self.store.finish_archive_group(&job.id, album).await
    }

    pub(super) async fn repair_archived_albums(&self) -> Result<()> {
        let key = root_key(&self.root)?;
        let mut after: Option<(String, String)> = None;
        while let Some((id, album, payload)) = self
            .store
            .next_archive_repair(&key, after.as_ref().map(|(j, p)| (j.as_str(), p.as_str())))
            .await?
        {
            if let Some(job) = self.store.snapshot(&id).await?
                && let Err(error) = self.apply_album_group(&job, &album, &payload).await
            {
                tracing::warn!(job=%id,%album,%error,"could not repair archived album");
            }
            after = Some((id, album));
        }
        Ok(())
    }
}
