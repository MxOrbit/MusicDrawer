use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use anyhow::Result;
use tokio::task::spawn_blocking;

use super::{Application, Evidence, Input, ItemStatus, Job, JobItem, progress, queue, strict};
use crate::{
    application::relocation::freeze_manual_input,
    domain::{
        diagnostics::FileErrorStage,
        jobs::JobPhase,
        organization::{
            ArchiveMode, ArchiveOutput, MusicArchiveOptions, MusicBranch, ReleaseIdentity,
            UnitStrategy,
        },
    },
    infrastructure::{
        discovery::{self, ScanPath, ScanRoot},
        storage::ArchiveScopeTarget,
    },
};

type Inputs = BTreeMap<String, Arc<Input>>;
type Frozen = (String, String, Option<String>);

#[derive(Default)]
pub(super) struct Known {
    pub(super) targets: BTreeMap<String, String>,
}

pub(super) struct Batch {
    pub(super) paths: Vec<String>,
    pub(super) inputs: Inputs,
    pub(super) known: Known,
}

fn inside(path: &str, directory: &str) -> bool {
    Path::new(path).starts_with(directory)
}

// The most specific root owns an entry. An exact tie is an in-place source,
// so a song is never compared with itself to remove it from the work list.
fn is_source(job: &Job, options: &MusicArchiveOptions, path: &str) -> bool {
    inside(path, &job.directory)
        && !options
            .destinations()
            .any(|d| d != job.directory && inside(d, &job.directory) && inside(path, d))
}

fn covers_target(options: &MusicArchiveOptions, input: &Input) -> bool {
    let root = match input.branch {
        Some(MusicBranch::Album) => options
            .albums
            .as_ref()
            .and_then(|r| r.destination.as_deref()),
        Some(MusicBranch::Track) => options
            .tracks
            .as_ref()
            .and_then(|r| r.destination.as_deref()),
        None => None,
    };
    root.is_some_and(|root| inside(&input.member.path, root))
}

// Content equality identifies a candidate, not the intended destination.
// The normal planner still owns unresolved online names, secondary slots and
// any collision for which we lack a verified output receipt.
fn at_requested_destination(
    input: &Input,
    target: &Input,
    options: &MusicArchiveOptions,
    members: &Inputs,
) -> bool {
    let source = &input.member;
    let Some(tags) = source.media.cache.as_ref().map(|cache| &cache.albums) else {
        return false;
    };
    let expected = match input.branch {
        Some(MusicBranch::Track) => {
            let Some(rule) = &options.tracks else {
                return false;
            };
            rule.target(&source.path, &source.media, tags)
        }
        Some(MusicBranch::Album) => {
            let (Some(rule), Some(release)) = (&options.albums, &input.release) else {
                return false;
            };
            let Ok(tracks) = crate::domain::organization::music_releases(tags) else {
                return false;
            };
            if tracks.len() > 1
                && rule.release_mode != crate::domain::organization::ReleaseMode::First
            {
                return false;
            }
            let Some(track) = tracks.iter().find(|track| track.slot() == source.slot) else {
                return false;
            };
            let Ok(directory) = rule.directory(release) else {
                return false;
            };
            let multiple = members.values().any(|other| {
                other
                    .release
                    .as_ref()
                    .is_some_and(|r| r.same_release(release))
                    && other.member.media.disc.is_some_and(|disc| disc > 1)
            });
            rule.target(
                &source.path,
                &source.media,
                track,
                release,
                &directory,
                multiple,
            )
        }
        None => return false,
    };
    expected.is_ok_and(|result| result.path == target.member.path)
}

impl Known {
    fn collect(rows: &[ArchiveScopeTarget]) -> Self {
        let mut targets = BTreeMap::new();
        for row in rows {
            if let Some(target) = &row.target_file {
                targets.insert(row.target_path.clone(), target.identity.clone());
            }
        }
        Self { targets }
    }
}

impl Application {
    pub(super) async fn known_music_outputs(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
    ) -> Result<Known> {
        Ok(Known::collect(&self.music_mappings(job, options).await?))
    }

    pub(super) async fn capture_archive_scope(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        evidence: &mut BTreeMap<String, Evidence>,
    ) -> Result<Option<Batch>> {
        let rows = self.music_mappings(job, options).await?;
        let mut known = Known::collect(&rows);
        let mut sources = Vec::new();
        let mut targets = Vec::new();
        let entries = if options.mode == ArchiveMode::Database {
            self.archive_database_changes(job, options, &rows).await?
        } else {
            let Some(entries) = self.archive_walk(job, options).await? else {
                return Ok(None);
            };
            entries
        };
        self.telemetry
            .set_progress(&job.id, JobPhase::ComputingScope, Some(0), None);
        for entry in entries {
            queue::check_cancelled()?;
            if options.is_disposition_path(&entry.0)
                || !self.source_archive_candidate_allowed(job, &entry.0).await?
            {
                self.telemetry.advance_progress(&job.id, 1);
                continue;
            }
            if is_source(job, options, &entry.0) {
                known.targets.insert(entry.0.clone(), entry.1.clone());
                sources.push(entry);
            } else {
                targets.push(entry);
            }
        }
        let (mut paths, mut inputs) = self
            .freeze_music_batch(job, options, &sources, true)
            .await?;
        if options.mode == ArchiveMode::Scan {
            let mut mapped = BTreeMap::<String, Vec<_>>::new();
            for row in &rows {
                if row.input.path != row.target_path && inputs.contains_key(&row.input.path) {
                    mapped.entry(row.input.path.clone()).or_default().push(row);
                }
            }
            let mut completed = BTreeSet::new();
            for (path, records) in mapped {
                let input = &inputs[&path];
                if input.branch != Some(MusicBranch::Track)
                    || !options.tracks.as_ref().is_some_and(|rule| {
                        rule.output == ArchiveOutput::Copy
                            && rule.unit_selection.strategy == UnitStrategy::Independent
                    })
                {
                    continue;
                }
                let mut verified = true;
                for row in records {
                    if input.member.file_id.as_ref() != Some(&row.input.file.id)
                        || !self.mapping_is_current(job, row).await?
                    {
                        verified = false;
                        break;
                    }
                }
                if verified {
                    let mut item = JobItem::failed(path.clone(), "archive_already_mapped");
                    item.status = ItemStatus::Unchanged;
                    item.actual_path = path.clone();
                    self.put_observed_item(&job.id, &path, input.member.file_id.as_deref(), item)
                        .await?;
                    inputs.remove(&path);
                    completed.insert(path);
                }
            }
            paths.retain(|path| !completed.contains(path));
        }
        if !targets.is_empty() {
            let (candidates, target_complete) =
                self.read_target_candidates(job, options, &targets).await?;
            let mut selected = BTreeSet::new();
            if options.mode == ArchiveMode::Scan {
                let hints = self.unsettled_releases(job, &paths, &inputs).await?;
                super::peers::enroll(
                    options,
                    &inputs,
                    &candidates,
                    &hints,
                    &mut selected,
                    evidence,
                );
                // A verified output remains within scope after an in-place edit.
                // A newly occupied path never inherits that permission.
                for row in &rows {
                    let Some(target) = candidates.get(&row.target_path) else {
                        continue;
                    };
                    let Some(previous) = &row.target_file else {
                        continue;
                    };
                    if previous.identity != target.member.observed.identity
                        || previous.identity.ends_with(":-")
                            && previous.version != target.member.observed.version
                    {
                        continue;
                    }
                    if progress::recording_changed(row, &target.member.observed)? {
                        selected.insert(row.target_path.clone());
                        evidence.remove(&row.target_path);
                    }
                }
                // A locked or otherwise unreadable member may be a second
                // identical candidate. Keep the regular output path available,
                // but only infer new relationships from complete observations.
                if target_complete && paths.len() == inputs.len() {
                    let before: BTreeSet<_> = inputs.keys().cloned().collect();
                    self.select_scanned_targets(
                        job,
                        options,
                        &mut inputs,
                        &candidates,
                        &mut selected,
                        evidence,
                    )
                    .await?;
                    paths.retain(|path| !before.contains(path) || inputs.contains_key(path));
                }
            }
            if options.mode != ArchiveMode::Scan || options.include_target_extras {
                selected.extend(candidates.keys().cloned());
            }
            targets.retain(|entry| selected.contains(&entry.0));
            let (extra, extra_inputs) = self
                .freeze_music_batch(job, options, &targets, false)
                .await?;
            paths.extend(extra);
            inputs.extend(extra_inputs);
        }
        Ok(Some(Batch {
            paths,
            inputs,
            known,
        }))
    }

    async fn freeze_music_batch(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        entries: &[Frozen],
        report_progress: bool,
    ) -> Result<(Vec<String>, Inputs)> {
        let root = self.inventory_root_key()?;
        for page in entries.chunks(128) {
            queue::check_cancelled()?;
            self.store.freeze_manual_inputs(&job.id, root, page).await?;
        }
        let paths: Vec<_> = entries.iter().map(|entry| entry.0.clone()).collect();
        let inputs = self
            .inspect_music_inputs(job, options, &paths, report_progress)
            .await?;
        Ok((paths, inputs))
    }

    async fn archive_walk(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
    ) -> Result<Option<Vec<Frozen>>> {
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Enumerating, Some(0), None);
        let mut directories = vec![job.directory.clone()];
        if job.event_scope().is_none() {
            directories.extend(options.destinations().map(str::to_owned));
        }
        directories.sort_by_key(String::len);
        let mut roots = Vec::<String>::new();
        for dir in directories {
            if !roots.iter().any(|r| inside(&dir, r)) {
                roots.push(dir);
            }
        }
        let root = self.root.clone();
        let ignored = job.automation_walk_ignore();
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let walk = spawn_blocking(move || {
            let scan = ScanRoot::open(&root)?;
            for directory in roots {
                if tx.is_closed() {
                    break;
                }
                discovery::walk_scoped(&root, &directory, &ignored, |entry| {
                    tx.blocking_send(entry.and_then(|path| freeze_manual_input(&scan, path)))
                        .is_ok()
                })?;
            }
            anyhow::Ok(())
        });
        let mut entries = Vec::new();
        while let Some(entry) = queue::interruptible(rx.recv()).await? {
            match entry {
                Ok(entry) => {
                    entries.push(entry);
                    self.telemetry.advance_progress(&job.id, 1);
                }
                Err(error)
                    if self
                        .source_archive_candidate_allowed(job, &error.path)
                        .await? =>
                {
                    self.record_walk_error(job, error).await?
                }
                Err(_) => {}
            }
        }
        if let Err(error) = walk.await? {
            self.fail_job(
                job,
                "directory_unavailable",
                FileErrorStage::Discover,
                &error,
            )
            .await?;
            return Ok(None);
        }
        Ok(Some(entries))
    }

    async fn archive_database_changes(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        rows: &[ArchiveScopeTarget],
    ) -> Result<Vec<Frozen>> {
        queue::check_cancelled()?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Enumerating, Some(0), None);
        let root = self.inventory_root_key()?;
        let scope = progress::scope_key(job, options)?;
        let ignored = job.automation_ignore();
        let mut candidates = BTreeMap::new();
        let mut after = None;
        loop {
            queue::check_cancelled()?;
            let page = self
                .store
                .archive_scope_changes(root, &scope, &job.directory, after.as_deref(), 256)
                .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            let before = candidates.len();
            for input in page {
                if !ignored(&input.path)
                    && (is_source(job, options, &input.path)
                        || rows.iter().any(|r| r.target_path == input.path))
                {
                    candidates.insert(input.path.clone(), input.file);
                }
            }
            self.telemetry
                .advance_progress(&job.id, (candidates.len() - before) as i64);
        }
        let mut entries = Vec::new();
        let scan = ScanRoot::open(&self.root)?;
        for (path, expected) in candidates {
            queue::check_cancelled()?;
            if !self.source_archive_candidate_allowed(job, &path).await? {
                continue;
            }
            match freeze_manual_input(&scan, path.clone()) {
                Ok(frozen)
                    if frozen.1 == expected.identity
                        && (!frozen.1.ends_with(":-")
                            || matches!(scan.exact(&path)?,ScanPath::Audio(stamp) if scan.observe(&path,&stamp).is_ok_and(|seen|seen.version==expected.version))) =>
                {
                    entries.push(frozen)
                }
                Ok(_) => {
                    let item=JobItem::failed(path.clone(),"source_file_changed").with_file_error(FileErrorStage::Verify,format!("The library record for {path:?} now points to a different file. Scan it again."));
                    self.put_observed_item(&job.id, &path, Some(&expected.id), item)
                        .await?;
                }
                Err(error) => self.record_walk_error(job, error).await?,
            }
        }
        Ok(entries)
    }

    // Reading a target for comparison does not enroll it in this job. Only
    // admitted files acquire a frozen input and a current inventory record.
    async fn read_target_candidates(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        targets: &[Frozen],
    ) -> Result<(Inputs, bool)> {
        let mut complete = true;
        let mut inputs = Inputs::new();
        for (path, identity, _) in targets {
            queue::check_cancelled()?;
            let root = self.root.clone();
            let source = path.clone();
            let (_, cached) = self
                .store
                .inventory_read(self.inventory_root_key()?, path)
                .await?;
            let _permit = self.queue.active_slot().await?;
            let read = spawn_blocking(move || {
                let scan = ScanRoot::open(&root)?;
                let ScanPath::Audio(stamp) = scan.exact(&source)? else {
                    return Err(discovery::ReadChanged.into());
                };
                let (media, observed) = match scan.read_cached(&source, &stamp, cached.as_ref()) {
                    Err(error) if error.is::<discovery::ScanReadBusy>() => {
                        let (media, identity) =
                            crate::infrastructure::audio::read_with_identity(&root, &source)?;
                        anyhow::ensure!(&identity == stamp.file_identity(), discovery::ReadChanged);
                        (media, scan.observe(&source, &stamp)?)
                    }
                    result => result?,
                };
                anyhow::Ok((media, observed, stamp.file_identity().clone()))
            })
            .await?;
            self.telemetry.advance_progress(&job.id, 1);
            let Ok((media, observed, actual)) = read else {
                complete = false;
                if options.mode == ArchiveMode::Full || options.include_target_extras {
                    let error = read.unwrap_err();
                    let item = JobItem::failed(path.clone(), "read_failed").with_file_error(
                        FileErrorStage::Read,
                        crate::application::diagnostics::error_message(&error),
                    );
                    self.put_input_item(&job.id, path, item).await?;
                }
                continue;
            };
            if observed.identity != *identity {
                complete = false;
                continue;
            }
            let input = self
                .describe_music_input(options, path.clone(), actual, media, observed, None)
                .await?;
            let reorganize = options.mode == ArchiveMode::Full || options.include_target_extras;
            if (reorganize && input.branch.is_some()) || covers_target(options, &input) {
                inputs.insert(path.clone(), Arc::new(input));
            }
        }
        Ok((inputs, complete))
    }

    async fn select_scanned_targets(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        inputs: &mut Inputs,
        targets: &Inputs,
        selected: &mut BTreeSet<String>,
        evidence: &mut BTreeMap<String, Evidence>,
    ) -> Result<()> {
        let sources = inputs.clone();
        // Target extras can be routed to the other rule. Only music already
        // in its own destination is evidence of an existing output.
        let candidates = targets
            .iter()
            .filter(|(_, v)| covers_target(options, v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let root = self.root.clone();
        let merge = options.albums.as_ref().is_some_and(|a| a.merge_albums);
        let ignored = job.automation_ignore();
        let comparison = {
            let _permit = self.queue.active_slot().await?;
            queue::interruptible(spawn_blocking(move || {
                strict::compare_in_scope(&root, &sources, &candidates, merge, &ignored)
            }))
            .await???
        };
        let key = progress::scope_key(job, options)?;
        for (source, target) in &comparison.pairs {
            let Some(input) = inputs.get(source) else {
                continue;
            };
            if input
                .branch
                .and_then(|branch| options.unit_selection(branch))
                .is_some_and(|rule| rule.strategy != UnitStrategy::Independent)
            {
                // Keep the source cohort together until a winner is known.
                // Placement reuses a verified output for that winner.
                continue;
            }
            if options
                .albums
                .as_ref()
                .is_some_and(|r| r.output == ArchiveOutput::Link)
                && input.branch == Some(MusicBranch::Album)
                || options
                    .tracks
                    .as_ref()
                    .is_some_and(|r| r.output == ArchiveOutput::Link)
                    && input.branch == Some(MusicBranch::Track)
            {
                continue;
            }
            let actual = &targets[target];
            if !at_requested_destination(input, actual, options, inputs) {
                continue;
            }
            let root = self.root.clone();
            let left = input.clone();
            let right = actual.clone();
            let ignored = job.automation_ignore();
            let stamps = spawn_blocking(move || {
                [left, right].map(|v| {
                    strict::stamp_in_scope(
                        &root,
                        &v.member.path,
                        v.release.as_ref().map(|_| v.album.as_str()),
                        &ignored,
                    )
                })
            })
            .await?;
            if !matches!(&stamps[0],Ok(value) if Some(value)==comparison.stamps.get(source))
                || !matches!(&stamps[1],Ok(value) if Some(value)==comparison.stamps.get(target))
            {
                continue;
            }
            if !self.confirm_pair(job, options, &key, input, actual).await? {
                continue;
            }
            selected.remove(target);
            evidence.remove(target);
            inputs.remove(source);
        }
        if !options.include_target_extras {
            for (target, reason) in comparison.issues {
                if selected.contains(&target) || comparison.peers.contains_key(&target) {
                    continue;
                }
                // Unrelated songs in the destination are outside the run. Only
                // diagnose a plausible counterpart for a current source.
                let candidate = &targets[&target];
                if candidate.branch == Some(MusicBranch::Album) && !merge {
                    continue;
                }
                if !inputs.values().any(|i| {
                    i.member.media.title.is_some()
                        && i.member.media.title == candidate.member.media.title
                        && i.member.media.artist == candidate.member.media.artist
                }) {
                    continue;
                }
                let mut item = JobItem::failed(target.clone(), reason);
                item.status = ItemStatus::Unchanged;
                item.actual_path = target.clone();
                let file = self
                    .store
                    .inventory_path(self.inventory_root_key()?, &target)
                    .await?;
                self.put_observed_item(
                    &job.id,
                    &target,
                    file.as_ref().map(|f| f.id.as_str()),
                    item,
                )
                .await?;
            }
        }
        if !options
            .albums
            .as_ref()
            .is_some_and(|rule| rule.merge_albums && rule.output == ArchiveOutput::Move)
        {
            return Ok(());
        }
        for (target, source) in comparison.peers {
            let Some(release) = targets[&target].release.as_ref() else {
                continue;
            };
            let Some(incoming) = inputs.get(&source).and_then(|input| input.release.as_ref())
            else {
                continue;
            };
            if ReleaseIdentity::compatible_set([release, incoming]) {
                selected.insert(target.clone());
                evidence.insert(
                    target,
                    Evidence {
                        release: release.clone(),
                        source: incoming.clone(),
                    },
                );
            }
        }
        Ok(())
    }

    async fn confirm_pair(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        key: &str,
        input: &Input,
        target: &Input,
    ) -> Result<bool> {
        let Some(id) = input.member.file_id.as_ref() else {
            return Ok(false);
        };
        let path = &input.member.path;
        let other = &target.member;
        if !self
            .source_archive_candidate_allowed(job, &other.path)
            .await?
        {
            return Ok(false);
        }

        let root = self.inventory_root_key()?;
        let Some(source) = self.store.inventory_input(root, id).await? else {
            return Ok(false);
        };
        if source.path != *path || source.file.version != input.member.observed.version {
            return Ok(false);
        }
        let Some(verified) = self
            .read_music_input(
                job,
                options,
                &other.path,
                other.path.clone(),
                other.identity.clone(),
                false,
            )
            .await?
        else {
            return Ok(false);
        };
        if verified.member.observed != other.observed {
            return Ok(false);
        }
        if !self
            .persist_mapping(
                job,
                key,
                &source,
                "paired".into(),
                &other.path,
                false,
                input.branch == Some(MusicBranch::Album),
            )
            .await?
        {
            return Ok(false);
        }
        let mut item = JobItem::failed(path.clone(), "archive_already_mapped");
        item.status = ItemStatus::Unchanged;
        item.actual_path = path.clone();
        self.put_observed_item(&job.id, path, Some(id), item)
            .await?;
        Ok(true)
    }
}
