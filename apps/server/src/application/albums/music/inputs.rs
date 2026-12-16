use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result, ensure};
use futures_util::{FutureExt, StreamExt, stream};
use tokio::task::spawn_blocking;

use super::{
    Evidence, Input, MusicRun, NamingMember, failures::Issue, groups,
    selection::ranks_above_without_lyrics,
};
use crate::{
    application::{
        Application,
        queue::{self, Deferred},
    },
    domain::{
        admission::normalized_path,
        diagnostics::FileErrorStage,
        duplicates::matching::Candidate,
        inventory::{FileVersion, Publish},
        jobs::{Job, JobItem, JobPhase, TagSelection},
        media::Media,
        organization::{
            LoserDisposition, MusicArchiveOptions, MusicBranch, ReleaseIdentity, UnitStrategy,
            album_root_for, music_releases, normalize, normalized_artist,
        },
    },
    infrastructure::{
        audio::duplicates as audio,
        discovery::{self, AudioStamp},
        filesystem::{
            FileIdentity,
            activity::{self, GuardResult},
        },
    },
};

struct UnreadableInput {
    path: String,
    before: Option<FileVersion>,
    issue: Issue,
    hint: Option<(Route, Media, AudioStamp)>,
    file_id: Option<String>,
}

struct Route {
    branch: Option<MusicBranch>,
    release: Option<ReleaseIdentity>,
    slot: usize,
    album: String,
    registered: bool,
}

pub(super) enum CopySlot<'a> {
    Release(&'a ReleaseIdentity, u32, u32),
    Single(String, String),
}

pub(super) fn copy_slot<'a>(
    branch: MusicBranch,
    media: &Media,
    release: Option<&'a ReleaseIdentity>,
    slot: usize,
) -> Option<CopySlot<'a>> {
    let (Some(release), Some(cache)) = (release, &media.cache) else {
        if branch != MusicBranch::Track
            || media
                .album
                .as_ref()
                .is_some_and(|name| !name.trim().is_empty())
        {
            return None;
        }
        let title = normalize(media.title.as_deref()?);
        let artist = normalized_artist(media.artist.as_deref()?);
        return (!title.is_empty() && !artist.is_empty())
            .then_some(CopySlot::Single(title, artist));
    };
    if !release.usable() {
        return None;
    }
    let track = music_releases(&cache.albums)
        .ok()?
        .into_iter()
        .find(|track| track.slot() == slot)?;
    let disc = track
        .disc()
        .or_else(|| (!track.multi_disc()).then_some(1))?;
    let track = track.track()?;
    (disc > 0 && track > 0).then_some(CopySlot::Release(release, disc, track))
}

impl CopySlot<'_> {
    fn matches(&self, other: Self, branch: MusicBranch) -> bool {
        match (self, other) {
            (Self::Single(title, artist), Self::Single(other_title, other_artist)) => {
                *title == other_title && *artist == other_artist
            }
            (
                Self::Release(release, disc, track),
                Self::Release(other, other_disc, other_track),
            ) => {
                *disc == other_disc
                    && *track == other_track
                    && match branch {
                        MusicBranch::Album => release.same_release(other),
                        MusicBranch::Track => release.key() == other.key(),
                    }
            }
            _ => false,
        }
    }
}

pub(super) fn compares_copies(options: &MusicArchiveOptions, branch: MusicBranch) -> bool {
    options
        .unit_selection(branch)
        .is_some_and(|selection| selection.strategy != UnitStrategy::Independent)
}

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
                .boxed()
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
            loop {
                queue::check_cancelled()?;
                let after = paths.last().map(String::as_str);
                let page = self
                    .store
                    .unfinished_job_input_paths(&job.id, after, 256)
                    .await?;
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
        let ignored = job.automation_ignore();
        paths.retain(|path| !ignored(path));
        let mut inputs = inputs;
        self.resolve_comparison_inputs(job, options, &paths, &mut inputs)
            .boxed()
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
            .all(|branch| !compares_copies(options, branch))
            || !self.store.archive_selections(&job.id).await?.is_empty()
        {
            return Ok(());
        }
        let mut pending = Vec::new();
        for path in paths.iter().filter(|path| !inputs.contains_key(*path)) {
            if self.source_path_owned(job, path).await?
                && !self.store.has_input_item(&job.id, path).await?
                && self.store.file_intent(&job.id, path).await?.is_none()
                && (job.origin.is_none() || !self.store.deferred_file(&job.id, path).await?)
            {
                pending.push(path.clone());
            }
        }
        let start = std::time::Instant::now();
        let timeout = self.queue.file_busy_timeout;
        let mut unreadable = BTreeMap::new();
        let mut timed_out = Vec::new();
        while !pending.is_empty() {
            queue::check_cancelled()?;
            let mut retry = Vec::new();
            for path in pending {
                queue::check_cancelled()?;
                let _permit = self.queue.active_slot().await?;
                let resolved = match self.resolve_job_path(job, &path).await {
                    Ok(Ok(resolved)) => resolved,
                    Ok(Err(issue)) => {
                        let item = crate::application::changed_input_with(path.clone(), issue);
                        self.put_input_item(&job.id, &path, item).await?;
                        continue;
                    }
                    Err(error) if error.is::<Deferred>() => {
                        retry.push(path);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if options.is_disposition_path(&resolved.path)
                    || !self.source_path_owned(job, &resolved.path).await?
                {
                    continue;
                }
                match self
                    .observe_music_input(job, options, &path, resolved.path, resolved.identity)
                    .await
                {
                    Ok(Ok(input)) => {
                        inputs.insert(path, Arc::new(input));
                    }
                    Ok(Err(failure)) => {
                        unreadable.insert(path, failure);
                    }
                    Err(error) if error.is::<Deferred>() => retry.push(path),
                    Err(error) => return Err(error),
                }
            }
            if retry.is_empty() {
                break;
            }
            if !timeout.is_zero() && start.elapsed() >= timeout {
                timed_out = retry;
                break;
            }
            pending = retry;
            let _pause = self.telemetry.pause_progress(&job.id);
            queue::interruptible(tokio::time::sleep(std::time::Duration::from_millis(200))).await?;
        }
        if unreadable.is_empty() && timed_out.is_empty() {
            return Ok(());
        }

        let assignments = groups::group(inputs, &job.directory, options);
        let mut blocked = Vec::new();
        let mut unavailable_audio = BTreeMap::new();
        for (path, input) in inputs.iter() {
            let Some(branch) = input.branch else { continue };
            if !compares_copies(options, branch) {
                continue;
            }
            let slot = copy_slot(
                branch,
                &input.member.media,
                input.release.as_ref(),
                input.member.slot,
            );
            let unify = branch == MusicBranch::Album
                && options
                    .albums
                    .as_ref()
                    .is_some_and(|rule| rule.unify_album_metadata);
            let container = match assignments.get(path) {
                Some(groups::Assignment::Album(edition)) if branch == MusicBranch::Album => edition
                    .container
                    .as_deref()
                    .filter(|dir| *dir != job.directory)
                    .map(normalized_path),
                _ => None,
            };
            let possible = |path: &str| {
                container
                    .as_ref()
                    .is_none_or(|directory| normalized_path(path).starts_with(directory))
            };
            let mut roots = unreadable
                .iter()
                .filter(|(_, root)| {
                    if !possible(&root.path) {
                        return false;
                    }
                    let Some((route, media, _)) = &root.hint else {
                        return slot.is_some() || unify;
                    };
                    if route.branch != Some(branch) {
                        return false;
                    }
                    if unify
                        && input
                            .release
                            .as_ref()
                            .zip(route.release.as_ref())
                            .is_some_and(|(left, right)| left.same_release(right))
                    {
                        return true;
                    }
                    slot.as_ref()
                        .zip(copy_slot(branch, media, route.release.as_ref(), route.slot))
                        .is_some_and(|(slot, other)| slot.matches(other, branch))
                })
                .map(|(name, _)| name.clone())
                .chain(
                    timed_out
                        .iter()
                        .filter(|name| (slot.is_some() || unify) && possible(name))
                        .cloned(),
                )
                .collect::<Vec<_>>();
            let keep_other = options.unit_selection(branch).is_some_and(|rule| {
                rule.strategy == UnitStrategy::Best && rule.disposition == LoserDisposition::Keep
            });
            if keep_other
                && !unify
                && roots
                    .iter()
                    .any(|name| unreadable.get(name).is_some_and(|root| root.hint.is_some()))
            {
                let member = &input.member;
                if let Some(known) = self
                    .archive_audio_evidence(
                        &member.path,
                        (
                            &member.identity,
                            &member.observed.identity,
                            member.observed.changed,
                        ),
                    )
                    .await?
                {
                    let mut still_blocked = Vec::new();
                    for name in roots {
                        if let Some(root) = unreadable.get(&name)
                            && let Some((_, _, stamp)) = &root.hint
                        {
                            let audio = match unavailable_audio.entry(name.clone()) {
                                std::collections::btree_map::Entry::Occupied(entry) => {
                                    entry.into_mut()
                                }
                                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                                    self.archive_audio_evidence(
                                        &root.path,
                                        (
                                            stamp.file_identity(),
                                            &stamp.physical_identity(),
                                            stamp.changed(),
                                        ),
                                    )
                                    .await?,
                                ),
                            };
                            if audio
                                .as_ref()
                                .is_some_and(|other| ranks_above_without_lyrics(&known, other))
                            {
                                continue;
                            }
                        }
                        still_blocked.push(name);
                    }
                    roots = still_blocked;
                }
            }
            if !roots.is_empty() {
                blocked.push((path.clone(), input.clone(), Issue::blocked(roots)));
            }
        }

        // A restart must still see an unresolved root until its dependent
        // results are recorded. Completing the roots first could admit a
        // replacement winner from an incomplete comparison.
        for (path, input, issue) in blocked {
            queue::check_cancelled()?;
            self.put_observed_item(
                &job.id,
                &path,
                input.member.file_id.as_deref(),
                issue.item(input.member.path.clone()),
            )
            .await?;
            inputs.remove(&path);
        }
        for (original, failure) in unreadable {
            queue::check_cancelled()?;
            self.record_archive_read_failure(job, &original, failure)
                .await?;
        }
        for path in timed_out {
            queue::check_cancelled()?;
            let issue = Issue::read(&path, discovery::ScanReadBusy.into())?;
            self.put_input_item(&job.id, &path, issue.item(path.clone()))
                .await?;
        }
        Ok(())
    }

    async fn archive_audio_evidence(
        &self,
        path: &str,
        expected: (&FileIdentity, &str, (i64, i64)),
    ) -> Result<Option<Candidate>> {
        let _slot = self.queue.active_slot().await?;
        let root = self.root.clone();
        let source = path.to_owned();
        let expected = (expected.0.clone(), expected.1.to_owned(), expected.2);
        let read = queue::interruptible(queue::spawn_publication(move || {
            use discovery::{ReadChanged, ScanPath, ScanRoot};
            let scan = ScanRoot::open(&root)?;
            let ScanPath::Audio(before) = scan.exact(&source)? else {
                return Err(ReadChanged.into());
            };
            ensure!(
                before.file_identity() == &expected.0
                    && before.physical_identity() == expected.1
                    && before.changed() == expected.2,
                ReadChanged
            );
            let GuardResult::Ready(guard) = activity::try_guard(&root, &source, Some(&expected.0))?
            else {
                return Err(ReadChanged.into());
            };
            let read = audio::inspect(&root, &source, false)?;
            ensure!(
                read.identity == expected.0
                    && guard.recheck()?
                    && matches!(scan.exact(&source)?, ScanPath::Audio(after) if after == before),
                ReadChanged
            );
            Ok(Candidate {
                file: read.file,
                bytes: read.bytes,
                pcm: read.pcm,
                fingerprint: read.fingerprint,
                modified_nanos: read.modified_nanos,
            })
        }))
        .await??;
        match read {
            Ok(audio) => Ok(Some(audio)),
            Err(error) => {
                Issue::read(path, error)?;
                Ok(None)
            }
        }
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
                    Err(e) if e.is::<Deferred>() => return Ok(None),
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
        match self
            .observe_music_input(job, options, original, path, identity)
            .await?
        {
            Ok(input) => Ok(Some(input)),
            Err(failure) => {
                if report {
                    self.record_archive_read_failure(job, original, failure)
                        .await?;
                }
                Ok(None)
            }
        }
    }

    async fn record_archive_read_failure(
        &self,
        job: &Job,
        original: &str,
        failure: UnreadableInput,
    ) -> Result<()> {
        let item = failure.issue.item(failure.path);
        if failure.hint.is_some() {
            // The sidecar failure leaves the existing audio record usable.
            self.put_observed_item(&job.id, original, failure.file_id.as_deref(), item)
                .await
        } else {
            self.record_unreadable_input(&job.id, original, failure.before, item)
                .await
        }
    }

    async fn observe_music_input(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        original: &str,
        path: String,
        identity: FileIdentity,
    ) -> Result<Result<Input, UnreadableInput>> {
        let root = self.root.clone();
        let key = self.inventory_root_key()?;
        let (before, cached) = self.store.inventory_read(key, &path).await?;
        let source = path.clone();
        let expected = identity.clone();
        let read = queue::spawn_publication(move || {
            use discovery::{ReadChanged, ScanPath, ScanReadBusy, ScanRoot};
            let scan = ScanRoot::open(&root)?;
            let ScanPath::Audio(initial) = scan.exact(&source)? else {
                return Err(ReadChanged.into());
            };
            ensure!(*initial.file_identity() == expected, ReadChanged);
            let observed = scan.read_cached(&source, &initial, cached.as_ref());
            let hint = match &observed {
                Err(error) if !error.is::<ReadChanged>() && !error.is::<ScanReadBusy>() => {
                    match scan.read_audio_tags(&source, &initial) {
                        Ok(media) => Some((media, initial)),
                        Err(error) if error.is::<ReadChanged>() || error.is::<ScanReadBusy>() => {
                            return Err(error);
                        }
                        Err(error) => {
                            Issue::read(&source, error)?;
                            None
                        }
                    }
                }
                _ => None,
            };
            Ok((observed, hint))
        });
        let (observed, hint) = self
            .telemetry
            .track(&job.id, original)
            .stage(crate::application::telemetry::Stage::Read, read)
            .await?
            .unwrap_or_else(|error| (Err(error), None));
        let (media, observed) = match observed {
            Ok(value) => value,
            Err(e) if e.is::<discovery::ReadChanged>() || e.is::<discovery::ScanReadBusy>() => {
                return Err(Deferred::busy_path(&path));
            }
            Err(e) => {
                let issue =
                    Issue::read(&path, e.context(format!("Read music tags from {path:?}")))?;
                let mut file_id = None;
                let hint = if let Some((media, stamp)) = hint {
                    let physical = stamp.physical_identity();
                    file_id = before
                        .as_ref()
                        .filter(|file| file.identity == physical && !physical.ends_with(":-"))
                        .map(|file| file.id.clone());
                    let route = self.describe_music_route(options, &path, &media).await?;
                    Some((route, media, stamp))
                } else {
                    None
                };
                return Ok(Err(UnreadableInput {
                    path,
                    before,
                    issue,
                    hint,
                    file_id,
                }));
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
            .map(Ok)
    }

    pub(super) async fn describe_music_input(
        &self,
        options: &MusicArchiveOptions,
        path: String,
        identity: FileIdentity,
        media: Media,
        observed: discovery::FileObservation,
        file_id: Option<String>,
    ) -> Result<Input> {
        let route = self.describe_music_route(options, &path, &media).await?;
        Ok(Input {
            member: NamingMember {
                path,
                identity,
                observed,
                media,
                file_id,
                slot: route.slot,
            },
            album: route.album,
            branch: route.branch,
            release: route.release,
            peer_source: None,
            registered: route.registered,
        })
    }

    async fn describe_music_route(
        &self,
        options: &MusicArchiveOptions,
        path: &str,
        media: &Media,
    ) -> Result<Route> {
        let tags = &media
            .cache
            .as_ref()
            .context("Music input is missing native tags")?
            .albums;
        let branch = options.branch(media, tags);
        let mut album = album_root_for(path);
        let mut registered = false;
        let mut slot = 0;
        let mut release = None;
        if branch.is_some()
            && let Ok(tracks) = music_releases(tags)
        {
            let mut track = tracks.first();
            if let Some(row) = self.music_registration(path).await?
                && let Some(selected) = tracks.iter().find(|t| t.release().key() == row.release_key)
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
        Ok(Route {
            album,
            branch,
            release,
            registered,
            slot,
        })
    }
}
