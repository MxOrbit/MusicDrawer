mod scheduler;
mod watch;

use std::{path::Path, thread, time::Duration};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{self, AtFlags, Dir, FileType},
    io::Errno,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
};

use super::{
    Application,
    diagnostics::error_message,
    queue::{Deferred, check_cancelled},
    queued, root_key,
};
use crate::{
    domain::{
        diagnostics::FileErrorStage,
        jobs::{Job, JobItem, JobKind, JobTrigger},
        organization::{
            ArchiveAlbumsOptions, ArchiveMode, GroupAlbumsOptions, MusicArchiveOptions,
        },
        sources::{
            JobOrigin, Source, SourceAction, SourceRule, SourceRunMode, SourceScope, Trigger,
            contains_path,
        },
    },
    infrastructure::{
        discovery::{self, ReadChanged, WalkError},
        filesystem::{self, FileObservation},
        monitor,
    },
};

const PAGE_SIZE: usize = 256;

/// Resolve directory components against the rooted entries. The final item
/// may be a file or a missing path from a scan or an in-flight move.
fn source_path_spelling(root: &Path, path: &str) -> Result<String> {
    if path.is_empty() {
        return Ok(String::new());
    }
    ensure!(
        path.split('/').all(discovery::valid_segment),
        "invalid source path"
    );
    let mut directory = filesystem::open_directory(root, "")?;
    let mut spelling = String::new();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let stat = match fs::statat(&directory, part, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => stat,
            Ok(_) | Err(Errno::NOENT) => {
                spelling.push_str(part);
                for part in parts {
                    spelling.push('/');
                    spelling.push_str(part);
                }
                return Ok(spelling);
            }
            Err(error) => return Err(error).context("inspect source directory"),
        };
        // A case-insensitive lookup can open a valid directory under an
        // alternate spelling. Readdir and the opened identity decide which
        // entry owns the name, including on case-sensitive volumes.
        let flags = AtFlags::SYMLINK_NOFOLLOW;
        let mut actual = None;
        for entry in Dir::read_from(&directory)? {
            let entry = entry?;
            let bytes = entry.file_name().to_bytes();
            if matches!(bytes, b"." | b"..") {
                continue;
            }
            if matches!(entry.file_type(), FileType::Directory | FileType::Unknown)
                && let Ok(found) = fs::statat(&directory, entry.file_name(), flags)
                && found.st_dev == stat.st_dev
                && found.st_ino == stat.st_ino
            {
                actual = Some(entry.file_name().to_str()?.to_owned());
                if bytes == part.as_bytes() {
                    break;
                }
            }
        }
        let name = actual.context("source directory spelling changed during lookup")?;
        spelling.push_str(&name);
        if parts.peek().is_some() {
            spelling.push('/');
            directory = filesystem::open_directory(root, spelling.trim_end_matches('/'))?;
            let pinned = fs::fstat(&directory)?;
            ensure!(
                pinned.st_dev == stat.st_dev && pinned.st_ino == stat.st_ino,
                "source directory changed during lookup"
            );
        }
    }
    Ok(spelling)
}

#[derive(Debug)]
pub(super) struct AlreadySeen;

impl std::fmt::Display for AlreadySeen {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the settled version was already processed")
    }
}

impl std::error::Error for AlreadySeen {}

enum DiscoveredInput {
    Ready(String, String, FileObservation),
    Changing(String, FileObservation),
}

fn source_job(source: &Source, action: &SourceAction, trigger: Trigger) -> Result<Job> {
    let mut job = queued(action.kind(), source.config.directory.clone())?;
    match action {
        SourceAction::ArchiveAlbums { archive_albums } => {
            job.archive_albums = Some(archive_albums.clone())
        }
        SourceAction::Scan {} => (),
        SourceAction::GroupAlbums { group_albums } => job.group_albums = Some(group_albums.clone()),
        SourceAction::Tag { tagging } => job.tagging = tagging.clone(),
        SourceAction::ArchiveMusic { archive_music } => {
            let mut options = archive_music.as_ref().clone();
            if trigger == Trigger::Discovery {
                options.mode = ArchiveMode::Database;
                options.include_target_extras = false;
            }
            job.archive_music = Some(options);
        }
        SourceAction::FindDuplicates { duplicates } => job.duplicates = Some(duplicates.clone()),
    }
    job.trigger = match trigger {
        Trigger::Manual => JobTrigger::Manual,
        Trigger::Watch => JobTrigger::Watch,
        Trigger::Schedule | Trigger::Discovery => JobTrigger::Automatic,
    };
    job.origin = Some(JobOrigin {
        source_id: source.id.clone(),
        trigger,
        batch_id: None,
    });
    Ok(job)
}

fn rule_mode(rule: &SourceRule) -> SourceRunMode {
    match rule.action.kind() {
        JobKind::ArchiveMusic | JobKind::FindDuplicates => SourceRunMode::WholeDirectory,
        JobKind::Tag if rule.scope == SourceScope::WholeDirectory => SourceRunMode::WholeDirectory,
        _ => SourceRunMode::Incremental,
    }
}

impl Application {
    pub(crate) async fn normalize_directory_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a mut String>,
    ) -> Result<()> {
        let paths: Vec<_> = paths.into_iter().collect();
        let requested: Vec<_> = paths.iter().map(|path| (**path).clone()).collect();
        let root = self.root.clone();
        let verified = spawn_blocking(move || {
            requested
                .into_iter()
                .map(|path| {
                    let original = filesystem::open_directory(&root, &path).ok()?;
                    let spelling = source_path_spelling(&root, &path).ok()?;
                    let resolved = filesystem::open_directory(&root, &spelling).ok()?;
                    (original.ancestors == resolved.ancestors).then_some(spelling)
                })
                .collect::<Vec<_>>()
        })
        .await?;
        for (path, spelling) in paths.into_iter().zip(verified) {
            if let Some(spelling) = spelling {
                *path = spelling;
            }
        }
        Ok(())
    }

    pub(crate) async fn normalize_archive_paths(
        &self,
        directory: Option<&mut String>,
        group: Option<&mut GroupAlbumsOptions>,
        archive: Option<&mut ArchiveAlbumsOptions>,
        music: Option<&mut MusicArchiveOptions>,
    ) -> Result<()> {
        let mut paths: Vec<_> = directory.into_iter().collect();
        if let Some(group) = group {
            paths.push(&mut group.destination);
            paths.extend(group.additional_directory.iter_mut());
        }
        if let Some(archive) = archive {
            paths.push(&mut archive.destination);
        }
        if let Some(music) = music {
            if let Some(albums) = &mut music.albums {
                paths.extend(albums.destination.iter_mut());
                paths.extend(albums.additional_directory.iter_mut());
            }
            if let Some(tracks) = &mut music.tracks {
                paths.extend(tracks.destination.iter_mut());
            }
        }
        self.normalize_directory_paths(paths).await
    }

    pub(crate) async fn create_source(&self, source: &mut Source) -> Result<bool> {
        let _writer = self.mutation.lock().await;
        let existing = self.store.sources_for_root(&source.root_key).await?;
        let root = self.root.clone();
        let requested = source.config.directory.clone();
        let canonical = spawn_blocking(move || -> Result<Option<String>> {
            let directory = source_path_spelling(&root, &requested)?;
            filesystem::open_directory(&root, &directory)?;
            for existing in existing {
                if directory == source_path_spelling(&root, &existing.config.directory)? {
                    return Ok(None);
                }
            }
            Ok(Some(directory))
        })
        .await??;
        let Some(directory) = canonical else {
            return Ok(false);
        };
        source.config.directory = directory;
        for rule in &mut source.config.actions {
            if let SourceAction::ArchiveMusic { archive_music } = &mut rule.action {
                archive_music.normalize_scope(&source.config.directory, false);
            }
        }
        self.store.create_folder_automation(source).await
    }

    pub(crate) async fn sources_changed(&self) {
        let (send, ack) = oneshot::channel();
        if self.reload_sources.send(send).await.is_ok() {
            let _ = ack.await;
        }
    }

    pub(crate) async fn scan_source(&self, source: &Source) -> Result<Job> {
        self.start_source_sweep(source, &SourceAction::Scan {}, SourceRunMode::Incremental)
            .await
    }

    pub(crate) async fn run_source_rule(&self, source: &Source, rule: &SourceRule) -> Result<Job> {
        let mode = match rule.action.kind() {
            JobKind::Scan | JobKind::Tag => rule_mode(rule),
            _ => SourceRunMode::WholeDirectory,
        };
        self.start_source_sweep(source, &rule.action, mode).await
    }

    pub(crate) async fn backfill_source(&self, source: &Source, rule: &SourceRule) -> Result<Job> {
        self.start_source_sweep(source, &rule.action, SourceRunMode::Imported)
            .await
    }

    async fn start_source_sweep(
        &self,
        source: &Source,
        action: &SourceAction,
        mode: SourceRunMode,
    ) -> Result<Job> {
        ensure!(
            root_key(&self.root)? == source.root_key,
            "music root changed"
        );
        let mut job = source_job(source, action, Trigger::Manual)?;
        self.normalize_archive_paths(
            Some(&mut job.directory),
            job.group_albums.as_mut(),
            job.archive_albums.as_mut(),
            job.archive_music.as_mut(),
        )
        .await?;
        if let Some(options) = &mut job.archive_music {
            options.normalize_scope(&job.directory, false);
        }
        if !self.store.start_automation(source, &job, mode).await? {
            return Err(super::SourceChanged.into());
        }
        self.wake.notify_one();
        Ok(job)
    }

    pub(super) async fn source_grace_seconds(&self, job: &Job, path: &str) -> Result<Option<u64>> {
        if job.origin.is_some()
            && let Some(seconds) = self.store.automation_grace(&job.id).await?
        {
            return Ok(Some(seconds));
        }
        let sources = self.store.sources_for_root(&root_key(&self.root)?).await?;
        Ok(crate::domain::sources::closest_source(&sources, path)
            .map(|source| u64::from(source.config.grace_seconds)))
    }

    pub(super) async fn source_exclusions(&self, job: &Job, key: &str) -> Result<Vec<String>> {
        let Some(origin) = &job.origin else {
            return Ok(Vec::new());
        };
        let sources = self.store.sources_for_root(key).await?;
        let root = self.root.clone();
        let directory = job.directory.clone();
        let owner = origin.source_id.clone();
        spawn_blocking(move || {
            let directory = source_path_spelling(&root, &directory)?;
            let mut exclusions = Vec::new();
            for source in sources.into_iter().filter(|s| s.id != owner) {
                let path = source_path_spelling(&root, &source.config.directory)?;
                if contains_path(&directory, &path) {
                    exclusions.push(path);
                }
            }
            Ok(exclusions)
        })
        .await?
    }

    pub(super) async fn source_path_owned(&self, job: &Job, path: &str) -> Result<bool> {
        let (allowed, within_source) = self.source_path_scope(job, path).await?;
        Ok(allowed && (within_source || self.store.frozen_file(&job.id, path).await?.is_some()))
    }

    /// Check a candidate before the archive runner freezes it. Target roots
    /// come from the saved rules, and other folder automations keep ownership
    /// of their inputs even when an archive destination overlaps them.
    pub(super) async fn source_archive_candidate_allowed(
        &self,
        job: &Job,
        path: &str,
    ) -> Result<bool> {
        Ok(self.source_path_scope(job, path).await?.0)
    }

    async fn source_path_scope(&self, job: &Job, path: &str) -> Result<(bool, bool)> {
        let Some(origin) = &job.origin else {
            return Ok((true, true));
        };
        let sources = self
            .store
            .sources_for_root(self.inventory_root_key()?)
            .await?;
        let destinations: Vec<String> = job
            .archive_music
            .iter()
            .filter(|_| job.selection.is_none() && origin.trigger != Trigger::Discovery)
            .flat_map(|options| options.destinations().map(str::to_owned))
            .collect();
        let root = self.root.clone();
        let directory = job.directory.clone();
        let path = path.to_owned();
        let owner = origin.source_id.clone();
        spawn_blocking(move || {
            let directory = source_path_spelling(&root, &directory)?;
            let path = source_path_spelling(&root, &path)?;
            let within_source = contains_path(&directory, &path);
            if !within_source {
                let mut in_target = false;
                for target in destinations {
                    let target = source_path_spelling(&root, &target)?;
                    if contains_path(&target, &path) {
                        in_target = true;
                        break;
                    }
                }
                if !in_target {
                    return Ok((false, false));
                }
            }
            for source in sources.into_iter().filter(|s| s.id != owner) {
                let other = source_path_spelling(&root, &source.config.directory)?;
                if within_source && !contains_path(&directory, &other) {
                    continue;
                }
                if contains_path(&other, &path) || contains_path(&path, &other) {
                    return Ok((false, within_source));
                }
            }
            Ok((true, within_source))
        })
        .await?
    }

    /// Verify an ordinary source claim against the file the caller just opened.
    pub(super) async fn verify_source_claim(
        &self,
        job: &Job,
        path: &str,
        version: &str,
        observed: &FileObservation,
    ) -> Result<Option<bool>> {
        let Some(claim) = self.store.source_claim(&job.id, path).await? else {
            return Ok(None);
        };
        if claim.imported {
            return Ok(Some(false));
        }
        if claim.version.is_empty() {
            let matches = claim.observation.is_some_and(|saved| {
                if let Some(birth) = saved.birth {
                    observed.birth == Some(birth) && saved.identity.same_file(&observed.identity)
                } else {
                    observed.identity == saved.identity
                }
            });
            if !matches {
                return Ok(Some(false));
            }
            check_cancelled()?;
            if !self
                .store
                .settle_source_claim(job, &claim.root_key, path, version)
                .await?
            {
                if job.kind == JobKind::ArchiveAlbums {
                    return Ok(None);
                }
                return Err(AlreadySeen.into());
            }
            return Ok(Some(true));
        }
        if version == claim.version {
            let saved = match claim.observation {
                Some(saved) => Some(saved),
                None => {
                    self.store
                        .bind_file_observation(&job.id, path, observed)
                        .await?
                }
            };
            return Ok(Some(saved.is_some_and(|saved| {
                saved.identity.same_file(&observed.identity)
                    && saved
                        .birth
                        .is_none_or(|birth| observed.birth == Some(birth))
            })));
        }
        let same_file = claim.observation.is_some_and(|saved| {
            saved.birth.is_some()
                && saved.birth == observed.birth
                && saved.identity.same_file(&observed.identity)
        });
        if same_file
            && self
                .store
                .refresh_source_version(job, &claim.root_key, path, &claim.version, version)
                .await?
        {
            return Ok(Some(true));
        }
        Ok(Some(
            self.store
                .source_transition_matches(&claim.root_key, path, &claim.version, version)
                .await?,
        ))
    }

    // Capture bounded pages before any writes. A sealed run never claims new
    // inputs after a restart, while work already recorded can be resumed.
    pub(super) async fn capture_source_versions(&self, job: &Job) -> Result<Result<()>> {
        if self.store.automation_sealed(&job.id).await? {
            return Ok(Ok(()));
        }
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("source job missing root")?;
        if self.store.is_imported_run(&job.id).await? {
            return Box::pin(self.capture_imported_versions(job, &key)).await;
        }
        let root = self.root.clone();
        let directory = job.directory.clone();
        let exclusions = self.source_exclusions(job, &key).await?;
        let (tx, mut rx) = mpsc::channel(PAGE_SIZE);
        let walker = spawn_blocking(move || {
            discover_versions(&root, &directory, &exclusions, |entry| {
                tx.blocking_send(entry).is_ok()
            })
        });
        let mut page = Vec::with_capacity(PAGE_SIZE);
        while let Some(entry) = rx.recv().await {
            check_cancelled()?;
            match entry {
                Ok(DiscoveredInput::Ready(path, version, file)) => page.push((path, version, file)),
                Ok(DiscoveredInput::Changing(path, file)) => {
                    if self
                        .store
                        .claim_changing_source(job, &key, &path, &file)
                        .await?
                        && !matches!(job.kind, JobKind::ArchiveAlbums | JobKind::FindDuplicates)
                    {
                        self.defer_external(job, &path, &Deferred::busy_path(&path), None)
                            .await?;
                    }
                }
                Err(error) => self.record_walk_error(job, error).await?,
            }
            if page.len() == PAGE_SIZE {
                self.store
                    .claim_observed_source_page(job, &key, &page)
                    .await?;
                page.clear();
            }
        }
        let walked = walker.await.context("joining source discovery")?;
        if !page.is_empty() {
            self.store
                .claim_observed_source_page(job, &key, &page)
                .await?;
        }
        if walked.is_ok() {
            self.store.seal_automation(&job.id).await?;
        }
        Ok(walked)
    }

    pub(super) async fn record_walk_error(&self, job: &Job, error: WalkError) -> Result<()> {
        let WalkError { path, detail } = error;
        if !self.store.has_input_item(&job.id, &path).await? {
            let item = JobItem::failed(path.clone(), "discovery_failed")
                .with_file_error(FileErrorStage::Discover, detail.clone());
            self.store.put_item(&job.id, &item).await?;
            tracing::warn!(job = %job.id, ?path, stage = "discover", %detail, "could not discover job input");
        }
        Ok(())
    }

    async fn capture_imported_versions(&self, job: &Job, key: &str) -> Result<Result<()>> {
        let root = self.root.clone();
        let directory = job.directory.clone();
        if let Err(error) = spawn_blocking(move || {
            discovery::resolve_directory(&root, &directory)
                .context("open imported source directory")
        })
        .await?
        {
            return Ok(Err(error));
        }
        let exclusions = self.source_exclusions(job, key).await?;
        let mut after = String::new();
        loop {
            check_cancelled()?;
            let mut page = self
                .store
                .imported_source_page(key, &job.directory, &after, PAGE_SIZE as u32)
                .await?;
            let Some(last) = page.last() else {
                break;
            };
            after.clone_from(&last.path);
            page.retain(|input| {
                !monitor::is_staging_path(&input.path)
                    && !exclusions.iter().any(|dir| contains_path(dir, &input.path))
            });
            if page.is_empty() {
                continue;
            }
            let root = self.root.clone();
            let verified = spawn_blocking(move || -> Result<_> {
                let scan = discovery::ScanRoot::open(&root)?;
                Ok(page
                    .into_iter()
                    .filter_map(|input| {
                        let path = &input.path;
                        let stamp = match scan.exact(path) {
                            Ok(discovery::ScanPath::Audio(stamp)) => stamp,
                            Ok(_) => return None,
                            Err(error) => {
                                tracing::debug!(?path, stage = "discover", detail = %error_message(&error), "could not inspect imported source file");
                                return None;
                            }
                        };
                        if stamp.physical_identity() != input.file.identity {
                            return None;
                        }
                        let observed = match retry_source_observation(|| scan.observe(path, &stamp)) {
                            Ok(observed) => observed,
                            Err(error) if source_read_busy(&error) => return Some((input, None)),
                            Err(error) => {
                                tracing::debug!(?path, stage = "verify", detail = %error_message(&error), "could not verify imported source file");
                                return None;
                            }
                        };
                        if observed.identity.ends_with(":-")
                            && observed.version != input.file.version
                        {
                            return None;
                        }
                        Some((input, Some(observed)))
                    })
                    .collect::<Vec<_>>())
            })
            .await?
            .context("observing imported files")?;
            check_cancelled()?;
            self.store
                .claim_imported_source_page(job, key, &verified)
                .await?;
            for (input, observation) in verified {
                if observation.is_none()
                    && self
                        .store
                        .source_version(&job.id, &input.path)
                        .await?
                        .as_deref()
                        == Some("")
                {
                    self.defer_external(job, &input.path, &Deferred::busy_path(&input.path), None)
                        .await?;
                }
            }
        }
        check_cancelled()?;
        self.store.seal_automation(&job.id).await?;
        Ok(Ok(()))
    }

    pub(super) async fn run_source_directory(&self, job: &Job) -> Result<()> {
        if let Err(error) = self.capture_source_versions(job).await? {
            let error = error.context(format!("discover source directory {:?}", job.directory));
            return self
                .fail_job(
                    job,
                    "directory_unavailable",
                    FileErrorStage::Discover,
                    &error,
                )
                .await;
        }
        self.process_paths(job, |paths| async move {
            let mut after = None;
            loop {
                check_cancelled()?;
                let page = self
                    .store
                    .unprocessed_source_paths(&job.id, after.as_deref(), PAGE_SIZE as u32)
                    .await?;
                if page.is_empty() {
                    break;
                }
                after = page.last().cloned();
                for path in page {
                    if paths.send(path).await.is_err() {
                        return Ok(());
                    }
                }
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn watch_scan_paths(&self, job: &Job) -> Result<Option<Vec<String>>> {
        if job.trigger == JobTrigger::Watch {
            return self.store.watch_batch_paths(&job.id).await.map(Some);
        }
        Ok(None)
    }

    /// Successful library reads are the only observations that count as
    /// imports. A one-off library scan can discover files even before a folder
    /// ever acquires an automation configuration.
    pub(super) async fn finish_scan_discovery(&self, job: &Job) -> Result<()> {
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("scan missing root")?;
        loop {
            check_cancelled()?;
            let mut runs = Vec::new();
            for source in self.store.sources_for_root(&key).await? {
                let mut actions = source
                    .config
                    .actions
                    .iter()
                    .filter(|rule| {
                        rule.enabled && rule.on_discovery && rule.action.supports_discovery()
                    })
                    .map(|rule| {
                        let mut child = source_job(&source, &rule.action, Trigger::Discovery)?;
                        if job.trigger == JobTrigger::Watch {
                            child.trigger = JobTrigger::Watch;
                            child.origin.as_mut().expect("discovery origin").batch_id =
                                Some(job.id.clone());
                        }
                        Ok(child)
                    })
                    .collect::<Result<Vec<_>>>()?;
                actions.sort_by_key(|child| child.kind != JobKind::Tag);
                runs.push((source, actions));
            }
            if self.store.publish_scan_entries(job, &key, &runs).await? {
                self.wake.notify_one();
                return Ok(());
            }
        }
    }
}

pub(super) fn observe_source_file(root: &Path, path: &str) -> Result<(String, FileObservation)> {
    let observed = filesystem::observe_identity(root, path)?;
    let version = source_version(root, path, &observed)?;
    Ok((version, observed))
}

fn source_version(root: &Path, path: &str, observed: &FileObservation) -> Result<String> {
    retry_source_observation(|| {
        let (version, identity) = monitor::fingerprint(root, path)?;
        ensure!(observed.identity == identity, ReadChanged);
        Ok(version)
    })
}

pub(super) fn source_read_busy(error: &anyhow::Error) -> bool {
    error.is::<ReadChanged>() || error.is::<discovery::ScanReadBusy>()
}

pub(super) fn retry_source_observation<T>(mut read: impl FnMut() -> Result<T>) -> Result<T> {
    let mut delays = [5, 10, 20].into_iter();
    loop {
        match read() {
            Err(error) if error.is::<ReadChanged>() => {
                let Some(delay) = delays.next() else {
                    return Err(error
                        .context("audio or lyrics kept changing after three observation retries"));
                };
                thread::sleep(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
}

fn discover_versions(
    root: &Path,
    directory: &str,
    exclusions: &[String],
    mut visit: impl FnMut(Result<DiscoveredInput, WalkError>) -> bool,
) -> Result<()> {
    discovery::walk(root, directory, |entry| {
        let path = match &entry {
            Ok(path) => path,
            Err(error) => &error.path,
        };
        if monitor::is_staging_path(path) || exclusions.iter().any(|dir| contains_path(dir, path)) {
            return true;
        }
        visit(entry.and_then(|path| {
            let observed = filesystem::observe_identity(root, &path).map_err(|error| {
                WalkError::new(path.clone(), error.context("open discovered audio"))
            })?;
            match source_version(root, &path, &observed) {
                Ok(version) => Ok(DiscoveredInput::Ready(path, version, observed)),
                Err(error) if source_read_busy(&error) => {
                    Ok(DiscoveredInput::Changing(path, observed))
                }
                Err(error) => Err(WalkError::new(
                    path,
                    error.context("read discovered audio version"),
                )),
            }
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::jobs::JobStatus,
        infrastructure::{providers::Providers, storage::Store},
    };

    #[test]
    fn source_observation_only_retries_observed_changes_with_a_bound() {
        let mut attempts = 0;
        let version = retry_source_observation(|| {
            attempts += 1;
            ensure!(attempts >= 3, ReadChanged);
            Ok("current")
        })
        .unwrap();
        assert_eq!((version, attempts), ("current", 3));

        attempts = 0;
        let error = retry_source_observation::<()>(|| {
            attempts += 1;
            Err(ReadChanged.into())
        })
        .unwrap_err();
        assert_eq!(attempts, 4);
        assert!(
            error.is::<ReadChanged>() && error.to_string().contains("three observation retries")
        );

        attempts = 0;
        let error = retry_source_observation::<()>(|| {
            attempts += 1;
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(error.is::<std::io::Error>());
    }

    #[tokio::test]
    async fn music_automation_recovers_only_its_frozen_inputs_and_respects_nested_sources()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let key = root_key(&root)?;
        let incoming = "Inbox/CD2.wav";
        let peer = "Albums/Record/CD1.wav";
        let unrelated = "Albums/Other.wav";
        std::fs::create_dir_all(root.join("Inbox"))?;
        std::fs::create_dir_all(root.join("Albums/Record"))?;
        for path in [incoming, peer, unrelated] {
            std::fs::write(root.join(path), path)?;
        }
        let url = format!("sqlite://{}", root.join("test.db").display());
        let store = Store::connect(&url).await?;
        let action: SourceAction = serde_json::from_value(serde_json::json!({
            "kind":"archive_music", "archive_music":{"albums":{"destination":"Albums"}}
        }))?;
        let source = Source {
            id: "source".into(),
            root_key: key.clone(),
            revision: 1,
            config: crate::domain::sources::SourceConfig {
                directory: "Inbox".into(),
                actions: vec![SourceRule {
                    action: action.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        assert!(store.create_folder_automation(&source).await?);
        let job = source_job(&source, &action, Trigger::Schedule)?;
        assert!(
            store
                .start_automation(&source, &job, SourceRunMode::Incremental)
                .await?
        );
        let scan = discovery::ScanRoot::open(&root)?;
        let frozen =
            |path: &str| super::super::relocation::freeze_manual_input(&scan, path.into()).unwrap();
        store
            .freeze_manual_inputs(&job.id, &key, &[frozen(incoming), frozen(peer)])
            .await?;
        store.seal_job_inputs(&job.id).await?;
        store
            .freeze_manual_inputs(&job.id, &key, &[frozen(unrelated)])
            .await?;
        store
            .set_status(&job.id, JobStatus::Cancelled, None)
            .await?;
        drop(store);
        let store = Store::connect(&url).await?;
        assert!(store.snapshot(&job.id).await?.unwrap().can_resume);
        assert_eq!(
            store.unfinished_job_input_paths(&job.id, None, 1).await?,
            [peer]
        );
        assert_eq!(
            store
                .unfinished_job_input_paths(&job.id, Some(peer), 5)
                .await?,
            [incoming]
        );
        for path in [incoming, peer, unrelated] {
            assert!(store.source_version(&job.id, path).await?.is_none());
        }
        let app = Application::start(root.clone(), store.clone(), Providers::new()?);
        assert!(app.source_path_owned(&job, peer).await?);
        assert!(
            app.source_archive_candidate_allowed(&job, unrelated)
                .await?
        );
        assert!(!app.source_path_owned(&job, unrelated).await?);
        assert!(app.resolve_job_path(&job, peer).await?.is_ok());
        std::fs::rename(root.join(unrelated), root.join(peer))?;
        assert!(app.resolve_job_path(&job, peer).await?.is_err());
        let mut neighbor = source;
        neighbor.id = "other".into();
        neighbor.config.directory = "Albums/Record".into();
        assert!(store.create_folder_automation(&neighbor).await?);
        assert!(!app.source_path_owned(&job, peer).await?);
        assert!(!app.source_archive_candidate_allowed(&job, peer).await?);
        assert!(!app.source_archive_candidate_allowed(&job, "Albums").await?);
        Ok(())
    }

    #[tokio::test]
    async fn exact_source_claim_pins_the_first_verified_object() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "track.wav";
        std::fs::write(root.join(path), b"original")?;
        let (version, observed) = observe_source_file(&root, path)?;
        let store = Store::connect("sqlite::memory:").await?;
        let source = Source {
            id: "source".into(),
            root_key: root_key(&root)?,
            revision: 1,
            config: Default::default(),
        };
        assert!(store.create_folder_automation(&source).await?);
        let job = source_job(
            &source,
            &SourceAction::Tag {
                tagging: Default::default(),
            },
            Trigger::Manual,
        )?;
        assert!(
            store
                .start_automation(&source, &job, SourceRunMode::WholeDirectory)
                .await?
        );
        store
            .claim_source_page(&job, &source.root_key, &[(path.into(), version.clone())])
            .await?;
        // Keep the worker from taking the fixture while testing claim verification directly.
        store
            .set_status(&job.id, JobStatus::Completed, None)
            .await?;
        let app = Application::start(root.clone(), store.clone(), Providers::new()?);
        assert!(store.bound_file_identity(&job.id, path).await?.is_none());
        assert_eq!(
            app.verify_source_claim(&job, path, &version, &observed)
                .await?,
            Some(true)
        );
        assert_eq!(
            store.bound_file_identity(&job.id, path).await?,
            Some(observed.identity)
        );

        std::fs::write(root.join("replacement.wav"), b"different file")?;
        std::fs::rename(root.join("replacement.wav"), root.join(path))?;
        let (current, replacement) = observe_source_file(&root, path)?;
        assert_eq!(
            app.verify_source_claim(&job, path, &current, &replacement)
                .await?,
            Some(false)
        );
        Ok(())
    }
}
