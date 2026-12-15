use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result};
use futures_util::{FutureExt, StreamExt, stream};
use tokio::task::spawn_blocking;

use super::{Evidence, Input, MusicRun, NamingMember};
use crate::{
    application::{
        Application,
        albums::read_album_media,
        queue::{self, Deferred},
    },
    domain::{
        diagnostics::FileErrorStage,
        inventory::Publish,
        jobs::{Job, JobItem, JobPhase, TagSelection},
        organization::{
            MusicArchiveOptions, MusicBranch, ReleaseIdentity, UnitStrategy, album_root_for,
            music_releases,
        },
    },
    infrastructure::{discovery, filesystem::FileIdentity},
};

impl Application {
    pub(in crate::application) async fn run_music_archive(&self, job: &Job) -> Result<()> {
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::ComputingScope, Some(0), None);
        let options = job
            .archive_music
            .as_ref()
            .context("Missing archive rules")?;
        if !options.keeps_disposition_outside(&job.directory) {
            let error = anyhow::anyhow!(
                "The folder for other copies overlaps an archive source or destination"
            );
            self.fail_job(
                job,
                "archive_disposition_directory",
                FileErrorStage::Plan,
                &error,
            )
            .await?;
            return Ok(());
        }
        let mut evidence = self
            .store
            .music_evidence(&job.id)
            .await?
            .into_iter()
            .map(|(path, payload)| Ok((path, serde_json::from_str::<Evidence>(&payload)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let capturing = job.selection.is_none() && !self.store.job_inputs_sealed(&job.id).await?;
        let mut paths = Vec::new();
        let mut known = super::scope::Known::default();
        let inputs = if let Some(TagSelection::Paths { paths: selected }) = &job.selection {
            paths.clone_from(selected);
            self.inspect_music_inputs(job, options, &paths, true)
                .await?
        } else if capturing {
            let Some(batch) = self
                .capture_archive_scope(job, options, &mut evidence)
                .await?
            else {
                return Ok(());
            };
            paths = batch.paths;
            known = batch.known;
            batch.inputs
        } else {
            self.telemetry
                .set_progress(&job.id, JobPhase::Enumerating, Some(0), None);
            let discovery = job
                .origin
                .as_ref()
                .is_some_and(|o| o.trigger == crate::domain::sources::Trigger::Discovery);
            loop {
                queue::check_cancelled()?;
                let after = paths.last().map(String::as_str);
                let page = if discovery {
                    self.store
                        .unprocessed_source_paths(&job.id, after, 256)
                        .await?
                } else {
                    self.store
                        .unfinished_job_input_paths(&job.id, after, 256)
                        .await?
                };
                if page.is_empty() {
                    break;
                }
                self.telemetry.advance_progress(&job.id, page.len() as i64);
                paths.extend(page);
            }
            if options.mode == crate::domain::organization::ArchiveMode::Database {
                known = self.known_music_outputs(job, options).await?;
            }
            self.telemetry
                .set_progress(&job.id, JobPhase::ComputingScope, Some(0), None);
            self.inspect_music_inputs(job, options, &paths, true)
                .await?
        };
        let mut inputs = inputs;
        self.resolve_comparison_inputs(job, options, &paths, &mut inputs)
            .await?;
        let mut hints = self.unsettled_releases(job, &paths, &inputs).await?;
        for (path, proof) in &evidence {
            queue::check_cancelled()?;
            if let Some(input) = inputs.get_mut(path) {
                let input = Arc::make_mut(input);
                if let Err(error) = proof.restrict_membership(self, job, input).await {
                    if error.is::<Deferred>() {
                        hints.insert(path.clone(), vec![proof.release.clone()]);
                        inputs.remove(path);
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        let mut run = MusicRun::new(
            inputs,
            &paths,
            job,
            options,
            evidence,
            hints,
            &self.telemetry,
        );
        run.known = known;
        run.save_evidence(self, job).await?;
        if capturing {
            queue::check_cancelled()?;
            self.store.seal_job_inputs(&job.id).await?;
        }
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::PlanningArchive, Some(0), None);
        run.freeze_selections(self, job).boxed().await?;
        queue::check_cancelled()?;
        // A recovered job may still replay deferred paths outside this input
        // batch, including a path whose primary result was already recorded.
        let total = self
            .store
            .earliest_deferred(&job.id)
            .await
            .is_ok_and(|pending| pending.is_none())
            .then(|| run.pending_count());
        self.telemetry
            .set_progress(&job.id, JobPhase::Executing, Some(0), total);
        self.dispatch_paths(job, Some(&run), |sender| async move {
            for path in paths {
                if sender.send(path).await.is_err() {
                    break;
                }
            }
            Ok(())
        })
        .await?;
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Finalizing, None, None);
        self.telemetry.flush_usage(&job.id).await;
        Ok(())
    }

    async fn resolve_comparison_inputs(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        paths: &[String],
        inputs: &mut BTreeMap<String, Arc<Input>>,
    ) -> Result<()> {
        if [MusicBranch::Album, MusicBranch::Track]
            .into_iter()
            .all(|branch| {
                options
                    .unit_selection(branch)
                    .is_none_or(|selection| selection.strategy == UnitStrategy::Independent)
            })
            || !self.store.archive_selections(&job.id).await?.is_empty()
        {
            return Ok(());
        }
        let mut pending = Vec::new();
        for path in paths.iter().filter(|path| !inputs.contains_key(*path)) {
            if !self.store.has_input_item(&job.id, path).await?
                && self.store.file_intent(&job.id, path).await?.is_none()
                && (job.origin.is_none() || !self.store.deferred_file(&job.id, path).await?)
            {
                pending.push(path.clone());
            }
        }
        let start = std::time::Instant::now();
        let timeout = self.queue.file_busy_timeout;
        while !pending.is_empty() {
            queue::check_cancelled()?;
            // Excluded or missing entries can be terminal immediately.
            let mut retry = Vec::new();
            for path in pending {
                match self.resolve_job_path(job, &path).await {
                    Ok(Err(issue)) => {
                        let item = crate::application::changed_input_with(path.clone(), issue);
                        self.put_input_item(&job.id, &path, item).await?;
                    }
                    Err(error) if error.is::<crate::application::sources::AlreadySeen>() => {}
                    Err(error) if !error.is::<Deferred>() => return Err(error),
                    _ => retry.push(path),
                }
            }
            if retry.is_empty() {
                break;
            }
            inputs.extend(
                self.inspect_music_inputs(job, options, &retry, false)
                    .await?,
            );
            pending = Vec::new();
            for path in retry {
                if !inputs.contains_key(&path) && !self.store.has_input_item(&job.id, &path).await?
                {
                    pending.push(path);
                }
            }
            if pending.is_empty() {
                break;
            }
            if !timeout.is_zero() && start.elapsed() >= timeout {
                // There is no release or audio evidence for at least one
                // input. Preserve the matching branch until the user can
                // compare a complete set.
                for (path, input) in inputs.iter() {
                    if input
                        .branch
                        .and_then(|branch| options.unit_selection(branch))
                        .is_some_and(|selection| selection.strategy != UnitStrategy::Independent)
                    {
                        pending.push(path.clone());
                    }
                }
                for path in pending {
                    let item = JobItem::failed(path.clone(), "external_busy").with_file_error(
                        FileErrorStage::Read,
                        "An archive candidate could not be read before the file wait expired"
                            .into(),
                    );
                    self.put_input_item(&job.id, &path, item).await?;
                    inputs.remove(&path);
                }
                break;
            }
            let _pause = self.telemetry.pause_progress(&job.id);
            queue::interruptible(tokio::time::sleep(std::time::Duration::from_millis(200))).await?;
        }
        Ok(())
    }

    // A cooperative writer owns the file. A readable tag can postpone other
    // tracks of the same edition, but can never admit a file or authorize a
    // move. The worker must obtain its own guarded observation after release.
    pub(super) async fn unsettled_releases(
        &self,
        job: &Job,
        paths: &[String],
        inputs: &BTreeMap<String, Arc<Input>>,
    ) -> Result<BTreeMap<String, Vec<ReleaseIdentity>>> {
        let mut hints = BTreeMap::new();
        if !job
            .archive_music
            .as_ref()
            .is_some_and(|o| o.albums.is_some())
        {
            return Ok(hints);
        }
        for path in paths.iter().filter(|path| !inputs.contains_key(*path)) {
            queue::check_cancelled()?;
            if self.store.has_input_item(&job.id, path).await?
                || !self.source_path_owned(job, path).await?
            {
                continue;
            }
            let root = self.root.clone();
            let name = path.clone();
            let _slot = self.queue.active_slot().await?;
            let releases = spawn_blocking(move || {
                crate::infrastructure::audio::read_albums(&root, &name)
                    .map(|(_, _, tags)| crate::domain::organization::release_identities(&tags))
                    .unwrap_or_default()
            })
            .await?;
            hints.insert(path.clone(), releases);
        }
        Ok(hints)
    }

    // Capture release membership before moving any file. A locked or unreadable
    // entry still goes to the normal worker for its own timeout or diagnostic.
    pub(super) async fn inspect_music_inputs(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        paths: &[String],
        report_progress: bool,
    ) -> Result<BTreeMap<String, Arc<Input>>> {
        let mut inputs = BTreeMap::new();
        let mut pending = stream::iter(paths.iter().cloned())
            .map(|original| async move {
                let _permit = self.queue.active_slot().await?;
                if self.store.has_input_item(&job.id, &original).await?
                    || self.store.file_intent(&job.id, &original).await?.is_some()
                    || (job.origin.is_some()
                        && self.store.deferred_file(&job.id, &original).await?)
                    || !self.source_path_owned(job, &original).await?
                {
                    return Ok(None);
                }
                let resolved = match self.resolve_job_path(job, &original).await {
                    Ok(Ok(resolved)) => resolved,
                    Ok(Err(_)) => return Ok(None),
                    Err(e)
                        if e.is::<Deferred>()
                            || e.is::<crate::application::sources::AlreadySeen>() =>
                    {
                        return Ok(None);
                    }
                    Err(e) => return Err(e),
                };
                let result = self
                    .read_music_input(
                        job,
                        options,
                        &original,
                        resolved.path,
                        resolved.identity,
                        false,
                    )
                    .await;
                match result {
                    Ok(Some(input)) => Ok(Some((original, Arc::new(input)))),
                    Ok(None) => Ok(None),
                    Err(e) if e.is::<Deferred>() => Ok(None),
                    Err(e) => Err(e),
                }
            })
            .buffer_unordered(queue::ACTIVE_FILES);
        while let Some(entry) = queue::interruptible(pending.next()).await? {
            if let Some((path, input)) = entry? {
                inputs.insert(path, input);
            }
            if report_progress {
                self.telemetry.advance_progress(&job.id, 1);
            }
        }
        Ok(inputs)
    }

    pub(super) async fn read_music_input(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        original: &str,
        path: String,
        identity: FileIdentity,
        report: bool,
    ) -> Result<Option<Input>> {
        if options.is_disposition_path(&path) {
            if report {
                let mut item = JobItem::failed(path, "archive_disposition_directory");
                item.status = crate::domain::jobs::ItemStatus::Skipped;
                self.put_input_item(&job.id, original, item).await?;
            }
            return Ok(None);
        }
        let root = self.root.clone();
        let key = self.inventory_root_key()?;
        let (before, cached) = self.store.inventory_read(key, &path).await?;
        let source = path.clone();
        let expected = identity.clone();
        let read =
            spawn_blocking(move || read_album_media(&root, &source, &expected, cached.as_ref()));
        let (media, observed) = match self
            .telemetry
            .track(&job.id, original)
            .stage(crate::application::telemetry::Stage::Read, read)
            .await?
        {
            Ok(value) => value,
            Err(e) if e.is::<discovery::ReadChanged>() || e.is::<discovery::ScanReadBusy>() => {
                return Err(Deferred::busy_path(&path));
            }
            Err(e) => {
                if report {
                    let message = crate::application::diagnostics::error_message(
                        &e.context(format!("Read music tags from {path:?}")),
                    );
                    let item = JobItem::failed(path, "read_failed")
                        .with_file_error(FileErrorStage::Read, message);
                    self.record_unreadable_input(&job.id, original, before, item)
                        .await?;
                }
                return Ok(None);
            }
        };
        queue::check_cancelled()?;
        let Publish::Applied { file_id, .. } = self
            .register_file_read(
                &job.id,
                original,
                &path,
                before,
                observed.clone(),
                media.clone(),
            )
            .await?
        else {
            return Err(Deferred::busy_path(&path));
        };
        self.describe_music_input(options, path, identity, media, observed, file_id)
            .await
            .map(Some)
    }

    pub(super) async fn describe_music_input(
        &self,
        options: &MusicArchiveOptions,
        path: String,
        identity: FileIdentity,
        media: crate::domain::media::Media,
        observed: discovery::FileObservation,
        file_id: Option<String>,
    ) -> Result<Input> {
        let tags = &media
            .cache
            .as_ref()
            .context("Music input is missing native tags")?
            .albums;
        let branch = options.branch(&media, tags);
        let mut album = album_root_for(&path);
        let mut registered = false;
        let mut slot = 0;
        let mut release = None;
        if branch.is_some()
            && let Ok(tracks) = music_releases(tags)
        {
            let mut track = tracks.first();
            if let Some(row) = self.music_registration(&path).await?
                && let Some(selected) = tracks
                    .iter()
                    .find(|t| t.release().matches_key(&row.release_key))
            {
                album = row.directory;
                registered = true;
                track = Some(selected);
            }
            if let Some(track) = track {
                slot = track.slot();
                release = Some(track.release().clone());
            }
        }
        Ok(Input {
            member: NamingMember {
                path,
                identity,
                observed,
                media,
                file_id,
                slot,
            },
            album,
            branch,
            release,
            peer_source: None,
            registered,
        })
    }
}
