use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use anyhow::Result;
use futures_util::{FutureExt, StreamExt, stream};
use tokio::sync::mpsc::Sender;

use super::{
    AlbumLookupWait, Application, Assignment, Edition, Input, Job, MusicRun, directory, queue,
};
use crate::{
    application::{
        album_naming::plan_album_lookups, album_planning::normalized, telemetry::now_ms,
    },
    domain::{
        jobs::JobPhase,
        organization::{
            AlbumRule, ArchiveOutput, MetadataPreference, MusicArchiveOptions, MusicBranch,
            UnitStrategy, album_root_for, archive_album, music_releases,
        },
        sources::contains_path,
    },
};

struct PlanningPartition {
    groups: Vec<usize>,
    prefetch_naming: bool,
    online: bool,
}

fn online_rule(job: &Job) -> Option<&AlbumRule> {
    job.archive_music
        .as_ref()
        .and_then(|options| options.albums.as_ref())
        .filter(|rule| rule.lookup_enabled() && !rule.catalogs.is_empty())
}

impl MusicRun {
    pub(super) async fn dispatch_ready_groups(
        &self,
        app: &Application,
        job: &Job,
        paths: &[String],
        drain_deferred: bool,
    ) -> Result<()> {
        let groups = self.selection_groups(job, paths);
        let online_rule = online_rule(job);
        let partitions = self.publication_partitions(job, &groups);
        let mut ready = {
            let state = self.state.lock().unwrap();
            partitions
                .into_iter()
                .map(|partition| {
                    let members = partition.iter().flat_map(|&group| &groups[group]);
                    let has_album = members.clone().any(|path| {
                        matches!(state.assignments.get(path), Some(Assignment::Album(_)))
                    });
                    let has_track = members
                        .filter_map(|path| state.inputs.get(path))
                        .any(|input| input.branch == Some(MusicBranch::Track));
                    let prefetch_naming = online_rule.is_some() && has_album && has_track;
                    let merges_online = online_rule.is_some_and(|rule| {
                        has_album
                            && rule.album_metadata_preference == MetadataPreference::Online
                            && rule.unify_album_metadata
                            && rule.unit_selection.strategy == UnitStrategy::Merge
                            && rule.output != ArchiveOutput::Link
                    });
                    PlanningPartition {
                        groups: partition,
                        prefetch_naming,
                        online: prefetch_naming || merges_online,
                    }
                })
                .collect::<Vec<_>>()
        };
        ready.sort_by_cached_key(|partition| {
            partition
                .groups
                .iter()
                .map(|&group| groups[group].len())
                .sum::<usize>()
        });

        // Do not run the execute retry scan before online decisions are ready.
        // A previously deferred file still needs its partition's selection.
        let drain_with_feed = drain_deferred && !ready.iter().any(|partition| partition.online);
        let mut delayed = Vec::<(PlanningPartition, AlbumLookupWait)>::new();
        let groups = &groups;
        loop {
            let mut postponed = Vec::new();
            let has_delayed = !delayed.is_empty();
            let postponed_result = &mut postponed;
            app.dispatch_path_batch(job, Some(self), drain_with_feed, |sender| {
                async move {
                    *postponed_result = self
                        .feed_ready_groups(app, job, groups, ready, sender)
                        .await?;
                    if !has_delayed && postponed_result.is_empty() {
                        self.selection_planned.store(true, Ordering::Release);
                    }
                    Ok(())
                }
                .boxed()
            })
            .await?;
            delayed.extend(postponed);
            let Some((_, wait)) = delayed.iter().min_by_key(|(_, wait)| wait.at) else {
                break;
            };
            // Both the producer and its admitted file workers have drained.
            let delay = wait.delay();
            if !delay.is_zero() {
                let _pause = app.telemetry.pause_progress(&job.id);
                queue::wait_for_task_slot(tokio::time::sleep(delay)).await?;
            }
            let now = now_ms();
            ready = delayed
                .extract_if(.., |(_, wait)| wait.at <= now)
                .map(|(partition, _)| partition)
                .collect();
        }
        if drain_deferred && !drain_with_feed {
            app.dispatch_paths(job, Some(self), |_| async { Ok(()) })
                .await?;
        }
        Ok(())
    }

    async fn feed_ready_groups(
        &self,
        app: &Application,
        job: &Job,
        groups: &[Vec<String>],
        partitions: Vec<PlanningPartition>,
        sender: Sender<String>,
    ) -> Result<Vec<(PlanningPartition, AlbumLookupWait)>> {
        let online_rule = online_rule(job);
        let (online, local): (Vec<_>, Vec<_>) = partitions
            .into_iter()
            .partition(|partition| partition.online);
        let prepare = |partition: PlanningPartition| async move {
            let result = plan_album_lookups(async {
                let _phase = app
                    .telemetry
                    .active_stage(&job.id, JobPhase::PlanningArchive);
                for &group in &partition.groups {
                    queue::check_cancelled()?;
                    Box::pin(self.prepare_selection_group(app, job, &groups[group])).await?;
                }
                let members = partition
                    .groups
                    .iter()
                    .flat_map(|&group| groups[group].iter().cloned())
                    .collect::<Vec<_>>();
                if partition.prefetch_naming
                    && let Some(rule) = online_rule
                {
                    Box::pin(self.prepare_publication_naming(app, job, &members, rule)).await?;
                }
                Ok::<_, anyhow::Error>(members)
            })
            .await;
            match result {
                Err(error) if error.is::<AlbumLookupWait>() => {
                    let wait = error.downcast::<AlbumLookupWait>()?;
                    Ok(Err((partition, wait)))
                }
                result => result.map(Ok),
            }
        };
        // Provider waits in one partition leave room to prepare disjoint
        // partitions whose evidence can be computed locally.
        let local = stream::iter(local)
            .map(prepare)
            .buffer_unordered(queue::ACTIVE_FILES);
        let online = stream::iter(online)
            .map(prepare)
            .buffer_unordered(queue::ACTIVE_FILES);
        let mut planning = stream::select(local, online);
        let mut delayed = Vec::new();
        while let Some(partition) = queue::interruptible(planning.next()).await? {
            let members = match partition? {
                Ok(members) => members,
                Err(wait) => {
                    delayed.push(wait);
                    continue;
                }
            };
            self.register_publication_partition(&members);
            for path in members {
                queue::check_cancelled()?;
                if queue::interruptible(sender.send(path)).await?.is_err() {
                    return Ok(delayed);
                }
            }
        }
        Ok(delayed)
    }

    async fn prepare_publication_naming(
        &self,
        app: &Application,
        job: &Job,
        paths: &[String],
        rule: &AlbumRule,
    ) -> Result<()> {
        let members = {
            let state = self.state.lock().unwrap();
            paths
                .iter()
                .filter_map(|path| match state.assignments.get(path) {
                    Some(Assignment::Album(edition)) if state.pending.contains(path) => {
                        Some((path, state.inputs.get(path)?.clone(), edition.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut named = BTreeSet::new();
        for (path, input, edition) in members {
            queue::check_cancelled()?;
            if self.selection_issue(path).is_some() {
                continue;
            }
            let _writer = queue::interruptible(edition.writer.lock()).await?;
            let lookup = async {
                if named.insert(edition.members[0].0.clone()) {
                    self.name(app, job, &edition, rule).await?;
                }
                if input.member.slot == 0
                    && rule.secondary_output().is_some()
                    && let Some(cache) = &input.member.media.cache
                    && let Ok(tracks) = music_releases(&cache.albums)
                {
                    for alternate in tracks.iter().skip(1) {
                        Self::name_alternate(app, job, &input.member, alternate.slot(), rule)
                            .await?;
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            if let Err(error) = app
                .telemetry
                .track(&job.id, path)
                .scope(Box::pin(lookup))
                .await
            {
                queue::check_cancelled()?;
                if error.is::<AlbumLookupWait>() {
                    return Err(error);
                }
                // The file executor owns naming errors and deferred retries.
                tracing::debug!(job = %job.id, path, %error, "archive naming needs file execution");
            }
        }
        Ok(())
    }

    pub(super) fn publication_partitions(
        &self,
        job: &Job,
        groups: &[Vec<String>],
    ) -> Vec<Vec<usize>> {
        let options = job.archive_music.as_ref().expect("archive job");
        let mut ranges = BTreeMap::<PathBuf, BTreeMap<Option<u8>, usize>>::new();
        let mut sources = Vec::new();
        let mut shared_sources = BTreeMap::new();
        let album_sidecars = options
            .albums
            .as_ref()
            .is_some_and(|rule| rule.primary_output().sidecars.is_some());
        let track_sidecars = options
            .tracks
            .as_ref()
            .is_some_and(|rule| rule.primary_output().sidecars.is_some());
        let mut editions = BTreeMap::new();
        let mut components = Components((0..groups.len()).collect());
        {
            let state = self.state.lock().unwrap();
            for (group, paths) in groups.iter().enumerate() {
                for path in paths {
                    let input = state.inputs.get(path).map(|input| input.as_ref());
                    let stable_album_artist = match state.assignments.get(path) {
                        Some(Assignment::Album(edition)) => {
                            let first = &edition.members[0].0;
                            let (other, stable) = *editions
                                .entry(first.as_str())
                                .or_insert_with(|| (group, local_artist_is_stable(edition)));
                            components.join(group, other);
                            stable
                        }
                        _ => false,
                    };
                    if (album_sidecars || track_sidecars)
                        && input.is_none_or(|input| input.branch.is_some())
                    {
                        let source = attachment_source(job, path, input);
                        if job.archive_directory_in_scope(&source) {
                            let source = PathBuf::from(normalized(&source));
                            let shared = match input.map(|input| input.branch) {
                                Some(Some(MusicBranch::Album)) => album_sidecars,
                                Some(Some(MusicBranch::Track)) => track_sidecars,
                                _ => true,
                            };
                            if shared {
                                shared_sources.entry(source.clone()).or_insert(group);
                            }
                            sources.push((group, source));
                        }
                    }
                    for (directory, initial) in
                        affected_outputs(options, path, input, stable_album_artist)
                    {
                        let directory = PathBuf::from(normalized(&directory));
                        let by_initial = ranges.entry(directory).or_default();
                        if let Some(other) = by_initial.insert(initial, group) {
                            components.join(group, other);
                        }
                    }
                }
            }
        }
        for (group, source) in sources {
            if let Some(&peer) = shared_sources.get(&source) {
                components.join(group, peer);
            }
        }
        for (directory, peers) in &ranges {
            if let Some(&whole_directory) = peers.get(&None) {
                for &peer in peers.values() {
                    components.join(whole_directory, peer);
                }
            }
            for parent in directory.ancestors().skip(1) {
                if let Some(ancestors) = ranges.get(parent) {
                    for &ancestor in ancestors.values() {
                        for &peer in peers.values() {
                            components.join(ancestor, peer);
                        }
                    }
                }
            }
        }
        let mut partitions = BTreeMap::<usize, Vec<usize>>::new();
        for group in 0..groups.len() {
            partitions
                .entry(components.root(group))
                .or_default()
                .push(group);
        }
        partitions.into_values().collect()
    }
}

fn attachment_source(job: &Job, original: &str, input: Option<&Input>) -> String {
    let path = input.map_or(original, |input| input.member.path.as_str());
    let album = input.map_or_else(|| album_root_for(path), |input| input.album.clone());
    if contains_path(&job.directory, &album) && contains_path(&album, path) {
        album
    } else {
        directory(path).to_owned()
    }
}

// Album naming can consult providers and choose a disambiguated directory.
// Its configured destination bounds every proposed folder and attachment.
// Tracks that can carry shared attachments affect the whole target folder.
// Numbering and lyric suffixes preserve that byte, including when truncated.
fn affected_outputs(
    options: &MusicArchiveOptions,
    original: &str,
    input: Option<&Input>,
    stable_album_artist: bool,
) -> Vec<(String, Option<u8>)> {
    let archive_root =
        |root: Option<&str>, path: &str| (root.unwrap_or_else(|| directory(path)).to_owned(), None);
    let mut result = Vec::new();
    if let Some(rule) = &options.albums
        && input.is_none_or(|input| input.branch == Some(MusicBranch::Album))
    {
        if stable_album_artist
            && let Some(ranges) = input.and_then(|input| artist_directories(rule, input))
        {
            result.extend(ranges);
        } else {
            result.push(archive_root(
                rule.destination.as_deref(),
                input.map_or(original, |input| &input.member.path),
            ));
        }
        if let Some(additional) = &rule.additional_directory {
            result.push((additional.clone(), None));
        }
    }
    if let Some(rule) = &options.tracks
        && input.is_none_or(|input| input.branch == Some(MusicBranch::Track))
    {
        let target = input.and_then(|input| {
            let member = &input.member;
            rule.target(
                &member.path,
                &member.media,
                &member.media.cache.as_ref()?.albums,
            )
            .ok()
        });
        if let Some(target) = target {
            let stem = Path::new(&target.path)
                .file_stem()
                .and_then(|stem| stem.to_str());
            let initial = if rule.primary_output().sidecars.is_some() {
                None
            } else {
                stem.and_then(ascii_initial)
            };
            result.push((directory(&target.path).to_owned(), initial));
        } else if input.is_none() {
            result.push(archive_root(rule.destination.as_deref(), original));
        }
    }
    result
}

fn ascii_initial(name: &str) -> Option<u8> {
    if !name.is_ascii() {
        return None;
    }
    let first = name.bytes().next()?;
    first
        .is_ascii_alphanumeric()
        .then(|| first.to_ascii_lowercase())
}

fn local_artist_is_stable(edition: &Edition) -> bool {
    let tracks = edition
        .members
        .iter()
        .map(|(_, input)| input.member.track())
        .collect::<Result<Vec<_>>>();
    tracks.is_ok_and(|tracks| archive_album(&tracks).is_ok_and(|album| album.artist.is_some()))
}

// Explicit album artists survive online naming. In the artist/album
// templates allocation only disambiguates the last directory component.
fn artist_directories(rule: &AlbumRule, input: &Input) -> Option<Vec<(String, Option<u8>)>> {
    let destination = rule.destination.as_ref()?;
    if rule.custom_directory
        || !matches!(
            rule.directory_template.as_str(),
            "{album_artist}/{album}" | "{album_artist}/{album} ({date})"
        )
    {
        return None;
    }
    let tags = &input.member.media.cache.as_ref()?.albums;
    let tracks = music_releases(tags).ok()?;
    tracks
        .iter()
        .map(|track| {
            let album = archive_album(std::slice::from_ref(track)).ok()?;
            album.artist?;
            let proposed = rule.directory(&album.release).ok()?;
            let relative = Path::new(&proposed).strip_prefix(destination).ok()?;
            let artist = relative.parent()?.to_str()?;
            if artist.is_empty() {
                return None;
            }
            // A release group can select the display spelling of any member.
            // All members contribute their own range to the combined group.
            Some((directory(&proposed).to_owned(), None))
        })
        .collect()
}

struct Components(Vec<usize>);

impl Components {
    fn root(&mut self, mut group: usize) -> usize {
        while self.0[group] != group {
            self.0[group] = self.0[self.0[group]];
            group = self.0[group];
        }
        group
    }

    fn join(&mut self, left: usize, right: usize) {
        let left = self.root(left);
        let right = self.root(right);
        self.0[left.max(right)] = left.min(right);
    }
}
