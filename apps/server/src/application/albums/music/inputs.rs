use std::{collections::BTreeMap, path::Path, sync::Arc};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use tokio::task::spawn_blocking;

use super::{Evidence, Input, MusicRun, NamingMember};
use crate::{
    application::{
        Application,
        albums::read_album_media,
        queue::{self, Deferred},
        relocation::freeze_manual_input,
    },
    domain::{
        diagnostics::FileErrorStage,
        inventory::Publish,
        jobs::{Job, JobItem, TagSelection},
        organization::{
            MusicArchiveOptions, MusicBranch, ReleaseIdentity, album_root_for, music_releases,
        },
    },
    infrastructure::{discovery, filesystem::FileIdentity},
};

impl Application {
    pub(in crate::application) async fn run_music_archive(&self, job: &Job) -> Result<()> {
        let options = job
            .archive_music
            .as_ref()
            .context("Missing archive rules")?;
        let mut paths = Vec::new();
        let mut capturing = false;
        if let Some(TagSelection::Paths { paths: selected }) = &job.selection {
            paths.clone_from(selected);
        } else if job.origin.is_some() {
            if let Err(error) = self.capture_source_versions(job).await? {
                return self
                    .fail_job(
                        job,
                        "directory_unavailable",
                        FileErrorStage::Discover,
                        &error,
                    )
                    .await;
            }
            capturing = !self.store.job_inputs_sealed(&job.id).await?;
            loop {
                queue::check_cancelled()?;
                let page = self
                    .store
                    .unprocessed_source_paths(&job.id, paths.last().map(String::as_str), 256)
                    .await?;
                if page.is_empty() {
                    break;
                }
                paths.extend(page);
            }
        } else if self.store.job_inputs_sealed(&job.id).await? {
            loop {
                queue::check_cancelled()?;
                let page = self
                    .store
                    .unfinished_job_input_paths(&job.id, paths.last().map(String::as_str), 256)
                    .await?;
                if page.is_empty() {
                    break;
                }
                paths.extend(page);
            }
        } else {
            capturing = true;
            if !self
                .capture_directory_inputs(job, &mut |path| paths.push(path.to_owned()))
                .await?
            {
                return Ok(());
            }
        }
        let mut inputs = self.inspect_music_inputs(job, options, &paths).await?;
        let mut evidence = self
            .store
            .music_evidence(&job.id)
            .await?
            .into_iter()
            .map(|(path, payload)| Ok((path, serde_json::from_str::<Evidence>(&payload)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let mut hints = self.unsettled_releases(job, &paths, &inputs).await?;
        if capturing {
            let source_count = paths.len();
            self.include_album_peers(job, options, &mut paths, &mut inputs, &mut evidence, &hints)
                .await?;
            hints.extend(
                self.unsettled_releases(job, &paths[source_count..], &inputs)
                    .await?,
            );
        }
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
        let run = MusicRun::new(inputs, &paths, job, options, evidence, hints);
        run.save_evidence(self, job).await?;
        if capturing {
            queue::check_cancelled()?;
            self.store.seal_job_inputs(&job.id).await?;
        }
        self.dispatch_paths(job, Some(&run), |sender| async move {
            for path in paths {
                if sender.send(path).await.is_err() {
                    break;
                }
            }
            Ok(())
        })
        .await?;
        self.telemetry.flush_usage(&job.id).await;
        Ok(())
    }

    // A cooperative writer owns the file. A readable tag can postpone other
    // tracks of the same edition, but can never admit a file or authorize a
    // move. The worker must obtain its own guarded observation after release.
    async fn unsettled_releases(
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
    async fn inspect_music_inputs(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        paths: &[String],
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
        if branch == Some(MusicBranch::Album)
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
        Ok(Some(Input {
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
        }))
    }

    // A later disc can turn a previously flat destination into a multi-disc
    // album. Only directory requests can enroll verified same-edition peers.
    async fn include_album_peers(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        paths: &mut Vec<String>,
        inputs: &mut BTreeMap<String, Arc<Input>>,
        evidence: &mut BTreeMap<String, Evidence>,
        hints: &BTreeMap<String, Vec<ReleaseIdentity>>,
    ) -> Result<()> {
        let Some(rule) = options.albums.as_ref().filter(|rule| {
            rule.merge_albums && rule.output == crate::domain::organization::ArchiveOutput::Move
        }) else {
            return Ok(());
        };
        let Some(target) = &rule.destination else {
            return Ok(());
        };
        if Path::new(target).starts_with(&job.directory) {
            return Ok(());
        }
        let mut by_title = BTreeMap::<String, Vec<ReleaseIdentity>>::new();
        let mut by_id = BTreeMap::new();
        let releases = inputs.values().filter_map(|input| input.release.as_ref());
        for release in releases.chain(hints.values().filter_map(|values| values.first())) {
            if release.usable() {
                let key = release.key();
                if key.starts_with("mb:") {
                    by_id.insert(key, release.clone());
                }
                let candidates = by_title.entry(release.normalized_title()).or_default();
                if !candidates.contains(release) {
                    candidates.push(release.clone());
                }
            }
        }
        if by_title.is_empty() {
            return Ok(());
        }
        let root = self.root.clone();
        let directory = target.clone();
        let source = job.directory.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let walk = spawn_blocking(move || {
            let scan = discovery::ScanRoot::open(&root)?;
            discovery::walk(&root, &directory, |entry| {
                let Ok(path) = entry else { return true };
                if Path::new(&path).starts_with(&source) {
                    return true;
                }
                let Ok(frozen) = freeze_manual_input(&scan, path) else {
                    return true;
                };
                tx.blocking_send(frozen).is_ok()
            })
        });
        let key = self.inventory_root_key()?;
        let mut peers = Vec::new();
        while let Some(frozen) = queue::interruptible(rx.recv()).await? {
            let (path, identity, _) = &frozen;
            let root = self.root.clone();
            let name = path.clone();
            let (_, cached) = self.store.inventory_read(key, path).await?;
            let _permit = self.queue.active_slot().await?;
            let read = spawn_blocking(move || {
                let scan = discovery::ScanRoot::open(&root)?;
                let discovery::ScanPath::Audio(stamp) = scan.exact(&name)? else {
                    return Err(discovery::ReadChanged.into());
                };
                match scan.read_cached(&name, &stamp, cached.as_ref()) {
                    Err(error) if error.is::<discovery::ScanReadBusy>() => {
                        let (media, file) =
                            crate::infrastructure::audio::read_with_identity(&root, &name)?;
                        anyhow::ensure!(stamp.file_identity() == &file, discovery::ReadChanged);
                        Ok((media, stamp.physical_identity()))
                    }
                    other => other.map(|(media, observation)| (media, observation.identity)),
                }
            })
            .await?;
            let Ok((media, observed)) = read else {
                continue;
            };
            if &observed != identity {
                continue;
            }
            let Some(cache) = media.cache.as_ref() else {
                continue;
            };
            let Ok(tracks) = music_releases(&cache.albums) else {
                continue;
            };
            let registered = self.music_registration(path).await?;
            let selected = registered
                .as_ref()
                .and_then(|row| {
                    tracks
                        .iter()
                        .find(|t| t.release().matches_key(&row.release_key))
                })
                .or_else(|| tracks.first());
            let Some(release) = selected.map(|track| track.release()).filter(|r| r.usable()) else {
                continue;
            };
            let matches = by_title
                .get(&release.normalized_title())
                .into_iter()
                .flatten()
                .filter(|other| release.same_release(other))
                .collect::<Vec<_>>();
            let exact = by_id.contains_key(&release.key());
            if !exact
                && (matches.is_empty()
                    || !ReleaseIdentity::compatible_set(matches.iter().copied().chain([release])))
            {
                continue;
            }
            if !self.source_music_peer_allowed(job, path).await? {
                continue;
            }
            evidence.insert(
                path.clone(),
                Evidence {
                    release: release.clone(),
                    source: by_id
                        .get(&release.key())
                        .or_else(|| {
                            matches
                                .iter()
                                .copied()
                                .find(|source| source.key().starts_with("mb:"))
                                .or_else(|| matches.first().copied())
                        })
                        .context("Missing source for destination member")?
                        .clone(),
                },
            );
            peers.push(frozen);
        }
        walk.await??;
        for page in peers.chunks(128) {
            queue::check_cancelled()?;
            self.store.freeze_manual_inputs(&job.id, key, page).await?;
        }
        let extra: Vec<_> = peers.into_iter().map(|(path, ..)| path).collect();
        inputs.extend(self.inspect_music_inputs(job, options, &extra).await?);
        paths.extend(extra);
        Ok(())
    }
}
