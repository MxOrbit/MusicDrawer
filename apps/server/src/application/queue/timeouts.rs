use std::{
    collections::BTreeSet,
    fmt,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;

use super::{Application, Deferred, Job, Operation, check_cancelled, now_millis};
use crate::{
    application::diagnostics::error_message,
    domain::{
        diagnostics::FileErrorStage,
        jobs::{ItemStatus, JobItem, JobKind},
    },
    infrastructure::audio::tagging::TagIntent,
};

#[derive(Debug)]
pub(super) struct Blockers {
    pub paths: BTreeSet<PathBuf>,
    pub elapsed: Duration,
}

impl fmt::Display for Blockers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("external filesystem activity")
    }
}

impl Deferred {
    pub(in crate::application) fn busy_path(path: &str) -> anyhow::Error {
        anyhow::Error::new(Self::new("file_busy", Duration::from_secs(1))).context(Blockers {
            paths: BTreeSet::from([path.into()]),
            elapsed: Duration::ZERO,
        })
    }
}

fn timed_out_item(path: &str) -> JobItem {
    JobItem {
        path: path.to_owned(),
        actual_path: path.to_owned(),
        status: ItemStatus::Skipped,
        reason: Some("file_busy_timeout".into()),
        missing: vec![],
        updated_fields: vec![],
        links: vec![],
        media: None,
        details: None,
    }
}

impl Application {
    pub(in crate::application) async fn defer_external(
        &self,
        job: &Job,
        input: &str,
        error: &anyhow::Error,
        album_members: Option<&[String]>,
    ) -> Result<()> {
        let limit = self.queue.file_busy_timeout;
        let wait = error.downcast_ref::<Deferred>();
        let delay = wait.map_or(Duration::from_secs(1), |wait| wait.delay);
        let mut deadline = None;
        if !limit.is_zero() {
            if album_members.is_none()
                && let Some(since) = self.store.busy_started_at(&job.id, input).await?
            {
                let elapsed = now_millis()?.saturating_sub(since).max(0) as u64;
                self.activity
                    .restore_busy(&job.id, input, Duration::from_millis(elapsed));
            }
            let fallback = Blockers {
                paths: BTreeSet::from([PathBuf::from(input)]),
                elapsed: Duration::ZERO,
            };
            let blockers = error.downcast_ref::<Blockers>().unwrap_or(&fallback);
            let elapsed = self
                .activity
                .busy_for(&job.id, input, &blockers.paths, Instant::now())
                .max(blockers.elapsed);
            let remaining = limit.saturating_sub(elapsed);
            if remaining.is_zero() {
                check_cancelled()?;
                let skipped = match album_members {
                    Some(members) => self.skip_busy_album(job, input, members).await?,
                    None => self.skip_busy_file(job, input).await?,
                };
                if skipped {
                    self.activity
                        .forget_path(&job.id, input, album_members.is_some());
                    return Ok(());
                }
                self.activity.reset_busy(&job.id, input);
            } else {
                let millis = i64::try_from(remaining.as_millis()).unwrap_or(i64::MAX);
                deadline = Some(now_millis()?.saturating_add(millis.max(1)));
            }
        }
        if let Some(members) = album_members {
            let mut remaining = false;
            for path in members {
                let track = self.telemetry.track(&job.id, path);
                if self.store.has_final_archive_item(&job.id, path).await? {
                    track.finish().await?;
                } else {
                    remaining = true;
                    track.begin_file_wait().await?;
                }
            }
            if !remaining {
                // Only the common attachments are blocked. Keep the album
                // visible without re-opening the completed tracks' timers.
                self.telemetry
                    .track(&job.id, input)
                    .begin_file_wait()
                    .await?;
            }
        } else {
            self.telemetry
                .track(&job.id, input)
                .begin_file_wait()
                .await?;
        }
        self.store
            .defer_busy(
                &job.id,
                input,
                i64::try_from(delay.as_millis())?.max(1),
                deadline,
            )
            .await
    }

    async fn skip_busy_file(&self, job: &Job, input: &str) -> Result<bool> {
        let _writer = self.mutation.lock().await;
        check_cancelled()?;
        let mut item = timed_out_item(input);
        let mut cleanup = None;
        let mut group = None;
        if let Some(payload) = self.store.file_intent(&job.id, input).await? {
            let mut operation = Operation::restore(job.kind, &payload)?;
            if job.kind == JobKind::Tag
                && let Operation::Tag(intent) = &mut operation
            {
                item.details = intent.details.take();
            }
            if self.retire_unstarted_output(job, input, &operation).await? {
                // No output was published. The job input still carries the
                // original stable file binding for the timeout result.
            } else if let Operation::Group(plan) = operation {
                item.actual_path = plan.source_path().to_owned();
                group = Some(plan);
            } else {
                let root = self.root.clone();
                let unpublished =
                    tokio::task::spawn_blocking(move || unpublished_input(&root, operation))
                        .await?;
                let Some((source, staged)) = unpublished else {
                    return Ok(false);
                };
                cleanup = staged;
                item.actual_path = source;
            }
        } else if let Some(original) = self.store.job_inventory_input(&job.id, input).await?
            && let Some(current) = self
                .store
                .inventory_input(self.inventory_root_key()?, &original.file.id)
                .await?
        {
            item.actual_path = current.path;
        }
        if self
            .store
            .inventory_path_pending(self.inventory_root_key()?, &item.actual_path)
            .await?
        {
            return Ok(false);
        }
        if let Some(plan) = group {
            let root = self.root.clone();
            let retired =
                tokio::task::spawn_blocking(move || plan.retire_unpublished(&root)).await?;
            if !matches!(retired, Ok(true)) {
                return Ok(false);
            }
        }
        if job.kind == JobKind::Refine {
            self.annotate_refinement_timeout(job, input, &mut item)
                .await?;
        }
        self.store.complete_intent(&job.id, &item).await?;
        if let Some(staged) = cleanup {
            let root = self.root.clone();
            if let Err(error) =
                tokio::task::spawn_blocking(move || staged.discard_unpublished(&root)).await?
            {
                let detail = error_message(&error);
                tracing::warn!(job=%job.id, path=%input, %detail, "could not clean up timed-out tag staging file");
                item = item.with_file_error(FileErrorStage::Write, detail);
                self.store.put_item(&job.id, &item).await?;
            }
        }
        self.telemetry.track(&job.id, input).finish().await?;
        Ok(true)
    }
}

fn unpublished_input(
    root: &std::path::Path,
    operation: Operation,
) -> Option<(String, Option<TagIntent>)> {
    let source = match operation {
        Operation::Tag(intent) => {
            let cleanup = intent.timeout_cleanup(root).ok()?;
            return Some((intent.source_path().to_owned(), cleanup));
        }
        Operation::Rename(intent) => {
            intent.retire_unpublished(root).ok()?.then_some(())?;
            intent.source_path().to_owned()
        }
        Operation::Archive(intent) => {
            intent.retire_unpublished(root).ok()?.then_some(())?;
            intent.source_path().to_owned()
        }
        Operation::Group(_) | Operation::Links { .. } => return None,
    };
    Some((source, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::{activity::Activity, queued, root_key},
        domain::jobs::{JobKind, JobStatus},
        infrastructure::{audio, filesystem, providers::Providers, storage::Store},
    };
    use std::fs;

    #[test]
    fn polling_preserves_the_first_observation_and_rotating_locks_do_not_inherit_it() {
        let activity = Activity::default();
        let start = Instant::now();
        let elapsed = |seconds: u64, paths: &[&str]| {
            activity.busy_for(
                "job",
                "album",
                &paths.iter().map(PathBuf::from).collect(),
                start + Duration::from_secs(seconds),
            )
        };
        assert_eq!(elapsed(0, &["a"]), Duration::ZERO);
        assert_eq!(elapsed(1700, &["a", "b"]), Duration::from_secs(1700));
        assert_eq!(elapsed(1800, &["a", "b"]), Duration::from_secs(1800));
        assert_eq!(elapsed(1801, &["b"]), Duration::from_secs(101));
        activity.reset_busy("job", "album");
        assert_eq!(elapsed(1810, &["b"]), Duration::ZERO);
        activity.forget_job("job");
        assert_eq!(elapsed(1900, &["b"]), Duration::ZERO);
    }

    #[tokio::test]
    async fn resumed_input_keeps_its_original_wait_at_the_default_limit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let key = root_key(&root)?;
        let path = "locked.wav";
        fs::write(root.join(path), b"busy")?;
        let writer = fs::File::open(root.join(path))?;
        rustix::fs::flock(
            &writer,
            rustix::fs::FlockOperation::NonBlockingLockExclusive,
        )?;
        let job = queued(JobKind::Tag, String::new())?;
        let database = format!("sqlite://{}", root.join("jobs.db").display());
        let store = Store::connect(&database).await?;
        store.create_scoped(&job, &key).await?;
        let scan = crate::infrastructure::discovery::ScanRoot::open(&root)?;
        let input = crate::application::relocation::freeze_manual_input(&scan, path.into())
            .map_err(|error| anyhow::anyhow!(error.detail))?;
        store.freeze_manual_inputs(&job.id, &key, &[input]).await?;
        store.seal_job_inputs(&job.id).await?;
        store.set_status(&job.id, JobStatus::Running, None).await?;
        store
            .begin_file_wait(&job.id, path, now_millis()? - 1_800_000)
            .await?;
        store
            .defer_busy(&job.id, path, 1_000, Some(now_millis()? - 1))
            .await?;
        drop(store);
        let store = Store::connect(&database).await?;
        let app = Application::start(root, store.clone(), Providers::new()?);
        app.queue.wait_ready().await;
        tokio::time::timeout(Duration::from_secs(4), async {
            while !store.snapshot(&job.id).await?.unwrap().status.is_terminal() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        let skipped = store
            .items(&job.id, 0, 1, Some("file_busy_timeout"))
            .await?;
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, path);
        assert!(store.busy_started_at(&job.id, path).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_published_audio_with_unmoved_lyrics_keeps_its_replay_checkpoint() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let key = root_key(&root)?;
        let path = "before.wav";
        fs::write(
            root.join(path),
            b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        )?;
        fs::write(root.join("before.lrc"), b"paired lyrics")?;
        fs::write(root.join("before.zh.lrc"), b"translated lyrics")?;
        let mut job = queued(JobKind::Rename, String::new())?;
        job.options.loose_template = "{title}".into();
        let (mut media, identity) = audio::read_with_identity(&root, path)?;
        media.title = Some("after".into());
        let filesystem::Decision::Move(intent) =
            filesystem::prepare_checked(&root, path, &media, &job.options, &identity)?
        else {
            anyhow::bail!("expected a planned rename");
        };
        let store = Store::connect("sqlite::memory:").await?;
        let mut app = Application::start_with_file_busy_timeout(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
            Duration::from_secs(1),
        );
        app.queue.wait_ready().await;
        app.store = store.clone();
        app.telemetry = crate::application::telemetry::Telemetry::new(store.clone());
        store.create_scoped(&job, &key).await?;
        store.set_status(&job.id, JobStatus::Running, None).await?;
        let payload = serde_json::to_string(&intent)?;
        store.save_intent(&job.id, path, &payload).await?;
        fs::rename(root.join(path), root.join("after.wav"))?;
        app.activity.busy_for(
            &job.id,
            path,
            &BTreeSet::from([PathBuf::from(path)]),
            Instant::now() - Duration::from_secs(2),
        );
        app.defer_error(&job, path, &Deferred::busy_path(path))
            .await?;
        assert_eq!(store.file_intent(&job.id, path).await?, Some(payload));
        assert!(store.items(&job.id, 0, 10, None).await?.is_empty());
        store
            .mark_file_inventory_scope(&job.id, path, path, "after.wav")
            .await?;
        // Cancelling a run with another saved plan can only finish the
        // already-published pair. The unrelated plan remains resumable.
        let pending = "next.wav";
        fs::copy(root.join("after.wav"), root.join(pending))?;
        let (mut media, identity) = audio::read_with_identity(&root, pending)?;
        media.title = Some("later".into());
        let filesystem::Decision::Move(plan) =
            filesystem::prepare_checked(&root, pending, &media, &job.options, &identity)?
        else {
            anyhow::bail!("expected another planned rename");
        };
        store
            .save_intent(&job.id, pending, &serde_json::to_string(&plan)?)
            .await?;
        assert!(store.request_cancel(&job.id).await?);
        app.finish_cancelled(&job).await?;
        assert!(root.join(pending).is_file());
        assert!(!root.join("later.wav").exists());
        assert!(store.file_intent(&job.id, pending).await?.is_some());
        assert_eq!(
            store.snapshot(&job.id).await?.unwrap().status,
            JobStatus::Cancelled
        );
        assert_eq!(fs::read(root.join("after.lrc"))?, b"paired lyrics");
        assert_eq!(fs::read(root.join("after.zh.lrc"))?, b"translated lyrics");
        assert_eq!(store.snapshot(&job.id).await?.unwrap().updated, 1);
        assert!(store.file_intent(&job.id, path).await?.is_none());
        Ok(())
    }
}
