mod scheduler;
mod watch;

use std::{path::Path, thread, time::Duration};

use anyhow::{Context, Result, ensure};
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
        SourceAction::Scan => (),
        SourceAction::GroupAlbums { group_albums } => job.group_albums = Some(group_albums.clone()),
        SourceAction::Tag { tagging } => job.tagging = tagging.clone(),
        SourceAction::Rename { options } => job.options = options.clone(),
        SourceAction::ArchiveTracks { archive } => job.archive = Some(archive.clone()),
        SourceAction::ArchiveMusic { archive_music } => {
            job.archive_music = Some(archive_music.as_ref().clone())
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
            return Ok(self.source_music_peer_allowed(job, path).await?
                && self.store.frozen_file(&job.id, path).await?.is_some());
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

    pub(super) async fn source_music_peer_allowed(&self, job: &Job, path: &str) -> Result<bool> {
        if job.origin.is_none() {
            return Ok(true);
        }
        if job.kind != JobKind::ArchiveMusic || job.selection.is_some() {
            return Ok(false);
        }
        let target = job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
            .filter(|rule| {
                rule.merge_albums && rule.output == crate::domain::organization::ArchiveOutput::Move
            })
            .and_then(|rule| rule.destination.as_deref());
        if !target.is_some_and(|directory| contains_path(directory, path)) {
            return Ok(false);
        }
        let sources = self
            .store
            .sources_for_root(self.inventory_root_key()?)
            .await?;
        Ok(crate::domain::sources::closest_source(&sources, path).is_none())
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
            if job.kind == JobKind::ArchiveMusic
                && let Some((identity, version)) = self.store.frozen_file(&job.id, path).await?
            {
                let root = self.root.clone();
                let path = path.to_owned();
                let expected = observed.identity.clone();
                let verified = spawn_blocking(move || -> Result<bool> {
                    let scan = discovery::ScanRoot::open(&root)?;
                    let discovery::ScanPath::Audio(stamp) = scan.exact(&path)? else {
                        return Ok(false);
                    };
                    Ok(stamp.file_identity() == &expected
                        && stamp.physical_identity() == identity
                        && (!identity.ends_with(":-")
                            || version.as_deref()
                                == Some(serde_json::to_string(&expected)?.as_str())))
                })
                .await??;
                return Ok(Some(verified));
            }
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
    async fn music_automation_recovers_only_its_claims_and_guarded_album_peers() -> Result<()> {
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
        let (version, _) = observe_source_file(&root, incoming)?;
        store
            .claim_source_page(&job, &key, &[(incoming.into(), version)])
            .await?;
        store.seal_automation(&job.id).await?;
        assert!(store.automation_sealed(&job.id).await?);
        assert!(!store.job_inputs_sealed(&job.id).await?);
        let scan = discovery::ScanRoot::open(&root)?;
        let frozen = super::super::relocation::freeze_manual_input(&scan, peer.into()).unwrap();
        store.freeze_manual_inputs(&job.id, &key, &[frozen]).await?;
        assert_eq!(
            store.unprocessed_source_paths(&job.id, None, 5).await?,
            [incoming]
        );
        store.seal_job_inputs(&job.id).await?;
        let other = super::super::relocation::freeze_manual_input(&scan, unrelated.into()).unwrap();
        store.freeze_manual_inputs(&job.id, &key, &[other]).await?;
        store
            .set_status(&job.id, JobStatus::Cancelled, None)
            .await?;
        drop(store);
        let store = Store::connect(&url).await?;
        assert!(store.snapshot(&job.id).await?.unwrap().can_resume);
        assert_eq!(
            store.unprocessed_source_paths(&job.id, None, 1).await?,
            [peer]
        );
        assert_eq!(
            store
                .unprocessed_source_paths(&job.id, Some(peer), 5)
                .await?,
            [incoming]
        );
        assert!(store.source_version(&job.id, peer).await?.is_none());
        let app = Application::start(root.clone(), store.clone(), Providers::new()?);
        assert!(app.source_path_owned(&job, peer).await?);
        assert!(!app.source_path_owned(&job, unrelated).await?);
        assert!(app.resolve_job_path(&job, peer).await?.is_ok());
        std::fs::rename(root.join(unrelated), root.join(peer))?;
        assert!(app.resolve_job_path(&job, peer).await?.is_err());
        let mut neighbor = source;
        neighbor.id = "other".into();
        neighbor.config.directory = "Albums/Record".into();
        assert!(store.create_folder_automation(&neighbor).await?);
        assert!(!app.source_path_owned(&job, peer).await?);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_exact_claim_pins_the_first_verified_object() -> Result<()> {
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
            &SourceAction::Rename {
                options: Default::default(),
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
