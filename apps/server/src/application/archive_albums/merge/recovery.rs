use std::{
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use tokio::task::spawn_blocking;

use super::{
    ARCHIVE_CONFLICT, Application, AttachmentAction, AttachmentResult, Checkpoint, FileErrorStage,
    ItemStatus, Job, Journal, KIND, MoveBusy, Work, attachments, error_message, member_failure,
    merge_audio, queue, skipped,
};
use crate::{
    application::companions::CompanionOptions,
    domain::{
        inventory::{InventoryObservation, ObservationChange},
        organization::ArchiveAlbumsOptions,
    },
    infrastructure::discovery,
};

impl Application {
    pub(super) async fn fail_unstarted_merge(
        &self,
        job: &Job,
        checkpoint: &Checkpoint,
        journal: &Journal,
        error: anyhow::Error,
    ) -> Result<()> {
        for member in &checkpoint.members {
            let mut item = member_failure(
                &member.path,
                FileErrorStage::Verify,
                anyhow::anyhow!("{error:#}"),
            );
            item.path = checkpoint.original(&member.path).to_owned();
            checkpoint.annotate(&mut item, false, false);
            self.store.put_item(&job.id, &item).await?;
        }
        self.store
            .finish_archive_group(&job.id, &journal.source)
            .await?;
        journal.remove().await
    }

    pub(super) async fn retire_superseded_merge(
        &self,
        job: &Job,
        album: &str,
        checkpoint: &Checkpoint,
    ) -> Result<()> {
        for member in &checkpoint.members {
            let original = checkpoint.original(&member.path);
            if !self.store.has_final_archive_item(&job.id, original).await? {
                let mut item = skipped(original, ARCHIVE_CONFLICT).with_file_error(
                    FileErrorStage::Verify,
                    format!("The recovery record for {album:?} changed after this merge stopped"),
                );
                item.actual_path.clear();
                checkpoint.annotate(&mut item, false, false);
                self.store.put_item(&job.id, &item).await?;
            }
        }
        self.store.finish_archive_group(&job.id, album).await
    }

    pub(in crate::application::archive_albums) async fn timeout_merge(
        &self,
        job: &Job,
        album: &str,
        checkpoint: &Checkpoint,
    ) -> Result<bool> {
        let Some(mut journal) = Journal::load(self, album, checkpoint).await? else {
            self.retire_superseded_merge(job, album, checkpoint).await?;
            return Ok(true);
        };
        let mut pending = Vec::new();
        for member in &checkpoint.members {
            let original = checkpoint.original(&member.path);
            if self.store.has_final_archive_item(&job.id, original).await? {
                continue;
            }
            let track = &journal.work.audio[&member.path];
            if track.output.is_some() || track.incomplete_in.is_some() {
                return Ok(false);
            }
            pending.push(member);
        }
        let mut retired = false;
        for member in &pending {
            let track = journal
                .work
                .audio
                .get_mut(&member.path)
                .context("Missing merge track")?;
            if let Some(intent) = track.intent.take() {
                let root = self.root.clone();
                match spawn_blocking(move || intent.retire_unpublished(&root)).await? {
                    Ok(true) => retired = true,
                    Ok(false) => return Ok(false),
                    Err(error) if error.is::<MoveBusy>() => return Ok(false),
                    Err(error) => return Err(error),
                }
            }
        }
        if retired {
            journal.save().await?;
        }
        for member in pending {
            let original = checkpoint.original(&member.path);
            let mut item = skipped(original, "file_busy_timeout");
            item.actual_path.clone_from(&member.path);
            checkpoint.annotate(&mut item, false, false);
            self.store.put_item(&job.id, &item).await?;
        }
        for member in &checkpoint.members {
            let original = checkpoint.original(&member.path);
            self.telemetry.track(&job.id, original).finish().await?;
        }
        let detail = failed_attachment(
            &journal,
            "Timed out waiting for an album member or attachment to become available".into(),
        );
        self.record_merge_details(job, checkpoint, &[detail], journal.work.moved() > 0)
            .await?;
        self.store.finish_archive_group(&job.id, album).await?;
        if journal.work.moved() == 0 {
            journal.remove().await?;
        }
        Ok(true)
    }

    async fn record_merge_details(
        &self,
        job: &Job,
        checkpoint: &Checkpoint,
        results: &[AttachmentResult],
        partial: bool,
    ) -> Result<()> {
        if !partial && results.is_empty() {
            return Ok(());
        }
        for member in &checkpoint.members {
            self.store
                .add_job_attachments(&job.id, checkpoint.original(&member.path), results, partial)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn finish_merge(
        &self,
        job: &Job,
        checkpoint: &Checkpoint,
        journal: Journal,
    ) -> Result<()> {
        let moved = journal.work.moved();
        let all_moved = moved == journal.work.audio.len();
        let pending_pair = journal
            .work
            .audio
            .values()
            .any(|track| track.incomplete_in.as_deref() == Some(&job.id));
        let (journal, results) = if all_moved && !pending_pair {
            self.run_companions(job, journal).await?
        } else {
            (journal, Vec::new())
        };
        let partial = moved > 0
            && (!journal.work.finished
                || results.iter().any(|r| r.action == AttachmentAction::Failed));
        self.record_merge_details(job, checkpoint, &results, partial)
            .await?;
        self.store
            .finish_archive_group(&job.id, &journal.source)
            .await?;
        if journal.work.finished || moved == 0 {
            journal.remove().await?;
        }
        Ok(())
    }

    /// No filesystem effect is inferred from the name of a later file. Every
    /// retry verifies the pinned parents and all actual output identities.
    async fn run_companions(
        &self,
        job: &Job,
        mut journal: Journal,
    ) -> Result<(Journal, Vec<AttachmentResult>)> {
        let options = job
            .archive_albums
            .clone()
            .context("Missing album options")?;
        let mut failure = None;
        while !journal.work.finished {
            queue::check_cancelled()?;
            let _guard = self.mutation.lock().await;
            queue::check_cancelled()?;
            if !self.source_path_owned(job, &journal.source).await? {
                failure = Some(failed_attachment(
                    &journal,
                    "The source is now owned by another folder rule".into(),
                ));
                break;
            }
            if let Err(error) = self
                .check_archive_handover(&journal.source, &journal.target, Some(&journal.work.token))
                .await
            {
                failure = Some(failed_attachment(&journal, error_message(&error)));
                break;
            }
            if journal.work.companions.pending_retarget().is_some() {
                journal.work.companions.retarget(self, false).await?;
                journal.save().await?;
                continue;
            }
            if journal.work.cleanup_ready {
                self.protect_directories(job, &mut journal.work.cleanup)
                    .await?;
            }
            let pair = journal.work.audio.values().find_map(|entry| {
                entry
                    .intent
                    .as_ref()
                    .map(|intent| (intent.target_path(), entry.identity.clone()))
            });
            let app = self.clone();
            let settings = options.clone();
            let (returned, step) = queue::spawn_publication(move || {
                let result = journal.advance_companions(&app, &settings);
                (journal, result)
            })
            .await?;
            journal = returned;
            if step.is_err() {
                queue::check_cancelled()?;
            }
            match step {
                Ok(more) => {
                    if let Some((path, identity)) = pair {
                        let key = self.inventory_root_key()?;
                        let expected = self.store.inventory_path(key, &path).await?;
                        let root = self.root.clone();
                        let target = path.clone();
                        let (media, observed) = spawn_blocking(move || {
                            discovery::read_cached(&root, &target, &identity, None)
                        })
                        .await??;
                        let observation = InventoryObservation {
                            path,
                            expected,
                            change: ObservationChange::Read {
                                identity: observed.identity,
                                version: observed.version,
                                media,
                            },
                        };
                        self.store
                            .record_album_output(key, &observation, true)
                            .await?;
                    }
                    journal.save().await?;
                    if !more {
                        break;
                    }
                }
                Err(error) if error.is::<MoveBusy>() => {
                    return Err(queue::Deferred::busy_path(
                        journal
                            .work
                            .companions
                            .current_path()
                            .unwrap_or(&journal.source),
                    ));
                }
                Err(error) => {
                    failure = Some(failed_attachment(&journal, error_message(&error)));
                    break;
                }
            }
        }
        let mut results = journal.work.companions.results();
        results.extend(failure);
        Ok((journal, results))
    }

    /// Directory jobs may have no audio inputs left. Their remaining work is
    /// scoped by the actual root, source subtree and selected destination rule.
    pub(in crate::application::archive_albums) async fn retry_album_companions(
        &self,
        job: &Job,
    ) -> Result<()> {
        if job.selection.is_some() {
            return Ok(());
        }
        let options = job
            .archive_albums
            .as_ref()
            .context("Missing album options")?;
        let root = self.inventory_root_key()?;
        let mut pending = Vec::new();
        let mut cursor: Option<(String, String)> = None;
        while let Some((source, target, payload)) = self
            .store
            .next_album_work(
                root,
                KIND,
                cursor.as_ref().map(|(s, t)| (s.as_str(), t.as_str())),
            )
            .await?
        {
            queue::check_cancelled()?;
            cursor = Some((source.clone(), target.clone()));
            if !Path::new(&source).starts_with(&job.directory)
                || !Path::new(&target).starts_with(&options.destination)
                || !self.source_path_owned(job, &source).await?
            {
                continue;
            }
            let work: Work = serde_json::from_str(&payload)?;
            if work.finished && work.retry_job.as_deref() != Some(&job.id) {
                self.store
                    .finish_album_work(root, KIND, &source, &target, &payload)
                    .await?;
                continue;
            }
            if work.owner != job.id
                && work.anchor == options.destination
                && work.template == options.directory_template
                && work.moved() == work.audio.len()
            {
                pending.push(Retry {
                    source,
                    target,
                    token: work.token,
                    waiting: None,
                });
            }
        }
        // Park only the key and the continuous blocker, not every album's
        // potentially large CUE or manifest. Other albums can still progress.
        while !pending.is_empty() {
            let mut blocked = Vec::new();
            for mut retry in pending {
                queue::check_cancelled()?;
                if self.retry_companion_folder(job, &mut retry).await? {
                    blocked.push(retry);
                }
            }
            pending = blocked;
            if !pending.is_empty() {
                queue::interruptible(tokio::time::sleep(Duration::from_secs(1))).await?;
            }
        }
        Ok(())
    }

    async fn retry_companion_folder(&self, job: &Job, retry: &mut Retry) -> Result<bool> {
        let source = &retry.source;
        let target = &retry.target;
        let _lease = self
            .queue
            .wait_reserve(&job.id, source, &[source, target])
            .await?;
        let _slot = self.queue.active_slot().await?;
        let root = self.inventory_root_key()?;
        let Some(payload) = self.store.album_work(root, KIND, source, target).await? else {
            return Ok(false);
        };
        let mut work: Work = serde_json::from_str(&payload)?;
        ensure!(
            work.token == retry.token,
            "The pending album changed during retry"
        );
        if work.retry_job.as_deref() != Some(&job.id) {
            work.companions.retry();
            work.retry_job = Some(job.id.clone());
        }
        let journal = Journal::new(self, source, target, work, Some(payload))?;
        let track = self.telemetry.track(&job.id, source);
        let mut row = skipped(source, "album_attachments_recovered");
        match self.run_companions(job, journal).await {
            Ok((journal, results)) => {
                if journal.work.finished {
                    row.status = ItemStatus::Updated;
                    row.actual_path.clone_from(target);
                } else {
                    row.status = ItemStatus::Failed;
                    row.reason = Some("album_attachment_failed".to_owned());
                }
                row.details.get_or_insert_with(Box::default).attachments = results;
                self.store.put_album_recovery(&job.id, &row).await?;
                if journal.work.finished {
                    journal.remove().await?;
                }
            }
            Err(error) if error.is::<queue::Deferred>() => {
                let payload = self
                    .store
                    .album_work(root, KIND, source, target)
                    .await?
                    .context("Missing attachment checkpoint")?;
                let work: Work = serde_json::from_str(&payload)?;
                let path = work.companions.current_path().unwrap_or(source);
                let (busy, start) = retry
                    .waiting
                    .get_or_insert_with(|| (path.to_owned(), Instant::now()));
                if busy != path {
                    *busy = path.to_owned();
                    *start = Instant::now();
                }
                if self.queue.file_busy_timeout.is_zero()
                    || start.elapsed() < self.queue.file_busy_timeout
                {
                    track.begin_file_wait().await?;
                    return Ok(true);
                }
                row.reason = Some("file_busy_timeout".into());
                row.details
                    .get_or_insert_with(Box::default)
                    .attachments
                    .push(AttachmentResult {
                        source: path.to_owned(),
                        target: target.clone(),
                        action: AttachmentAction::Retained,
                        message: Some(
                            "Timed out waiting for the attachment to become available".into(),
                        ),
                    });
                self.store.put_album_recovery(&job.id, &row).await?;
            }
            Err(error) => return Err(error),
        }
        track.end_file_wait().await?;
        Ok(false)
    }
}

struct Retry {
    source: String,
    target: String,
    token: String,
    waiting: Option<(String, Instant)>,
}

fn failed_attachment(journal: &Journal, message: String) -> AttachmentResult {
    AttachmentResult {
        source: journal.source.clone(),
        target: journal.target.clone(),
        action: AttachmentAction::Failed,
        message: Some(message),
    }
}

impl Journal {
    fn advance_companions(
        &mut self,
        app: &Application,
        settings: &ArchiveAlbumsOptions,
    ) -> Result<bool> {
        let root = &app.root;
        if self.work.cleanup_ready {
            self.work
                .destination
                .as_ref()
                .context("Missing merge destination proof")?
                .verify(root)?;
            self.work.verify_outputs(root)?;
            attachments::cleanup(root, &self.work.cleanup, &mut |path, before, after| {
                app.activity.record_entry(path, before, after)
            })?;
            self.work.finished = true;
            return Ok(false);
        }
        self.work.verify_directories(root)?;
        ensure!(
            self.work.destination.is_some(),
            "Unverified album destination {:?}",
            self.target
        );
        let paths = self.work.verify_outputs(root)?;
        ensure!(
            !attachments::audio_remains(root, &self.source)?,
            "New audio arrived in {:?}; its common attachments stayed in place",
            self.source
        );
        for track in self.work.audio.values_mut() {
            if let Some(intent) = &track.intent {
                // The audio has moved but a paired lyric may still be at source.
                let item = merge_audio::apply(root, intent, None, &mut |_| {
                    anyhow::bail!("Missing lyric publication proof")
                })?;
                ensure!(
                    item.status == ItemStatus::Updated && item.actual_path == intent.target_path(),
                    "Could not complete paired lyrics for {:?}",
                    item.actual_path
                );
                track.intent = None;
                track.incomplete_in = None;
                return Ok(true);
            }
        }
        let options = CompanionOptions {
            source: &self.source,
            target: &self.target,
            paths: &paths,
            policy: settings.attachment_policy,
            update_cue: settings.update_cue,
        };
        if self
            .work
            .companions
            .advance(root, &app.activity, &options)?
        {
            return Ok(true);
        }
        self.work.cleanup_ready = self.work.companions.complete();
        Ok(self.work.cleanup_ready)
    }
}
