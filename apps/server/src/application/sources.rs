mod scheduler;
mod watch;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
};

use super::{Application, diagnostics::error_message, queue::check_cancelled, queued, root_key};
use crate::{
    domain::{
        diagnostics::FileErrorStage,
        jobs::{Job, JobItem, JobKind, JobTrigger},
        sources::{
            JobOrigin, Source, SourceAction, SourceRule, SourceRunMode, SourceScope, Trigger,
            contains_path,
        },
    },
    infrastructure::{
        discovery::{self, WalkError},
        filesystem::{self, FileIdentity, FileObservation},
        monitor,
    },
};

const PAGE_SIZE: usize = 256;

fn source_job(source: &Source, action: &SourceAction, trigger: Trigger) -> Result<Job> {
    let mut job = queued(action.kind(), source.config.directory.clone())?;
    match action {
        SourceAction::ArchiveAlbums { archive_albums } => {
            job.archive_albums = Some(archive_albums.clone())
        }
        SourceAction::Scan => (),
        SourceAction::GroupAlbums { group_albums } => job.group_albums = Some(group_albums.clone()),
        SourceAction::Tag { tagging } => job.tagging = tagging.clone(),
        SourceAction::Rename { options } => job.options = options.clone(),
        SourceAction::ArchiveTracks { archive } => job.archive = Some(archive.clone()),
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
        JobKind::FindDuplicates => SourceRunMode::WholeDirectory,
        JobKind::Tag if rule.scope == SourceScope::WholeDirectory => SourceRunMode::WholeDirectory,
        _ => SourceRunMode::Incremental,
    }
}

impl Application {
    pub(crate) async fn sources_changed(&self) {
        let (send, ack) = oneshot::channel();
        if self.reload_sources.send(send).await.is_ok() {
            let _ = ack.await;
        }
    }

    pub(crate) async fn scan_source(&self, source: &Source) -> Result<Job> {
        self.start_source_sweep(source, &SourceAction::Scan, SourceRunMode::Incremental)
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
        let job = source_job(source, action, Trigger::Manual)?;
        if !self.store.start_automation(source, &job, mode).await? {
            return Err(super::SourceChanged.into());
        }
        self.wake.notify_one();
        Ok(job)
    }

    pub(super) async fn source_run_ready(&self, job: &Job) -> Result<bool> {
        if job.origin.is_none() {
            return Ok(true);
        }
        self.store.automation_ready(&job.id).await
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
        Ok(self
            .store
            .sources_for_root(key)
            .await?
            .into_iter()
            .filter(|source| {
                source.id != origin.source_id
                    && source.config.directory != job.directory
                    && contains_path(&job.directory, &source.config.directory)
            })
            .map(|source| source.config.directory)
            .collect())
    }

    pub(super) async fn source_path_owned(&self, job: &Job, path: &str) -> Result<bool> {
        if job.origin.is_none() {
            return Ok(true);
        }
        if !contains_path(&job.directory, path) {
            return Ok(false);
        }
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("source job missing root")?;
        let exclusions = self.source_exclusions(job, &key).await?;
        Ok(!exclusions
            .iter()
            .any(|dir| contains_path(dir, path) || contains_path(path, dir)))
    }

    pub(super) async fn source_expects_tag(&self, job: &Job, path: &str) -> Result<bool> {
        let Some(origin) = &job.origin else {
            return Ok(false);
        };
        let Some(version) = self.store.source_version(&job.id, path).await? else {
            return Ok(false);
        };
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("source job missing root")?;
        self.store
            .source_tag_pending(&key, &origin.source_id, path, &version)
            .await
    }

    /// A newer version is safe for a queued organizer only if the exact
    /// transition from its discovery claim is in a committed write receipt.
    pub(super) async fn source_observation_matches(
        &self,
        job: &Job,
        path: &str,
        version: &str,
    ) -> Result<bool> {
        let Some(expected) = self.store.source_version(&job.id, path).await? else {
            return Ok(false);
        };
        if version == expected {
            return Ok(true);
        }
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .context("source job missing root")?;
        self.store
            .source_transition_matches(&key, path, &expected, version)
            .await
    }

    pub(super) async fn current_claim(
        &self,
        job: &Job,
        path: &str,
    ) -> Result<Option<FileIdentity>> {
        let owned = path.to_owned();
        let root = self.root.clone();
        let observed = spawn_blocking(move || monitor::fingerprint(&root, &owned)).await?;
        let Ok((version, id)) = observed else {
            return Ok(None);
        };
        Ok(self
            .source_observation_matches(job, path, &version)
            .await?
            .then_some(id))
    }

    /// An unfinished Tag input can reread the same file after an in-place edit.
    pub(super) async fn retry_source_tag_observation(
        &self,
        job: &Job,
        original: &str,
        candidate: &str,
        expected: &FileObservation,
    ) -> Result<Option<FileIdentity>> {
        if job.kind != JobKind::Tag || job.origin.is_none() {
            return Ok(None);
        }
        let Some(previous) = self.store.source_version(&job.id, original).await? else {
            return Ok(None);
        };
        let path = candidate.to_owned();
        let root = self.root.clone();
        let observed = spawn_blocking(move || -> Result<_> {
            let (version, id) = monitor::fingerprint(&root, &path)?;
            let observation = filesystem::observe_identity(&root, &path)?;
            ensure!(
                observation.identity == id,
                "tag retry input changed during observation"
            );
            Ok((version, observation))
        })
        .await?;
        let Ok((version, observed)) = observed else {
            return Ok(None);
        };
        if !expected.identity.same_file(&observed.identity)
            || expected
                .birth
                .is_some_and(|birth| observed.birth != Some(birth))
        {
            return Ok(None);
        }
        let updated = self
            .store
            .refresh_source_tag_version(job, original, candidate, &previous, &version)
            .await?;
        Ok(updated.then_some(observed.identity))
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
                Ok(file) => page.push(file),
                Err(error) => self.record_walk_error(job, error).await?,
            }
            if page.len() == PAGE_SIZE {
                self.store.claim_source_page(job, &key, &page).await?;
                page.clear();
            }
        }
        let walked = walker.await.context("joining source discovery")?;
        if !page.is_empty() {
            self.store.claim_source_page(job, &key, &page).await?;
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
                        let observed = match scan.observe(path, &stamp) {
                            Ok(observed) => observed,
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
                        Some((input, observed))
                    })
                    .collect::<Vec<_>>())
            })
            .await?
            .context("observing imported files")?;
            check_cancelled()?;
            self.store
                .claim_imported_source_page(job, key, &verified)
                .await?;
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
                let actions = source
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
                runs.push((source, actions));
            }
            if self.store.publish_scan_entries(job, &key, &runs).await? {
                self.wake.notify_one();
                return Ok(());
            }
        }
    }
}

fn discover_versions(
    root: &Path,
    directory: &str,
    exclusions: &[String],
    mut visit: impl FnMut(Result<(String, String), WalkError>) -> bool,
) -> Result<()> {
    discovery::walk(root, directory, |entry| {
        let path = match &entry {
            Ok(path) => path,
            Err(error) => &error.path,
        };
        if monitor::is_staging_path(path) || exclusions.iter().any(|dir| contains_path(dir, path)) {
            return true;
        }
        visit(entry.and_then(|path| match monitor::version(root, &path) {
            Ok(version) => Ok((path, version)),
            Err(error) => Err(WalkError::new(
                path,
                error.context("read discovered audio version"),
            )),
        }))
    })
}
