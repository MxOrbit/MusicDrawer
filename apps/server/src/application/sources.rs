mod events;
mod feedback;
mod plans;
mod scheduler;
mod windows;

use std::{future::Future, path::Path};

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
    root_key,
};
use crate::{
    domain::{
        diagnostics::FileErrorStage,
        jobs::{Job, JobItem, JobPhase},
        organization::MusicArchiveOptions,
        sources::{Source, contains_path},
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

impl Application {
    /// Race cancel-safe preparation and waits against shutdown. Once admitted,
    /// submissions are awaited through the storage transaction.
    pub(super) async fn while_automation_running<T>(
        &self,
        future: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::select! {
            biased;
            _ = self.shutdown.wait() => None,
            output = future => Some(output),
        }
    }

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
        music: Option<&mut MusicArchiveOptions>,
    ) -> Result<()> {
        let mut paths: Vec<_> = directory.into_iter().collect();
        if let Some(music) = music {
            if let Some(albums) = &mut music.albums {
                paths.extend(albums.destination.iter_mut());
                paths.extend(albums.additional_directory.iter_mut());
                paths.extend(albums.unit_selection.directory.iter_mut());
            }
            if let Some(tracks) = &mut music.tracks {
                paths.extend(tracks.destination.iter_mut());
                paths.extend(tracks.unit_selection.directory.iter_mut());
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
        self.store.create_folder_automation(source).await
    }

    pub(crate) async fn sources_changed(&self) {
        let _ = self
            .while_automation_running(async {
                for reload in [&self.reload_listeners, &self.reload_sources] {
                    let (send, ack) = oneshot::channel();
                    if reload.send(send).await.is_ok() {
                        let _ = ack.await;
                    }
                }
            })
            .await;
    }

    pub(super) async fn source_grace_seconds(&self, job: &Job, path: &str) -> Result<Option<u64>> {
        if let Some(origin) = &job.origin {
            return Ok(Some(u64::from(origin.grace_seconds)));
        }
        let sources = self.store.sources_for_root(&root_key(&self.root)?).await?;
        Ok(crate::domain::sources::closest_source(&sources, path)
            .map(|source| u64::from(source.config.grace_seconds)))
    }

    pub(super) async fn source_path_owned(&self, job: &Job, path: &str) -> Result<bool> {
        let (allowed, within_source) = self.source_path_scope(job, path, false).await?;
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
        Ok(self.source_path_scope(job, path, false).await?.0)
    }

    pub(super) async fn source_archive_directory_allowed(
        &self,
        job: &Job,
        directory: &str,
    ) -> Result<bool> {
        Ok(self.source_path_scope(job, directory, true).await?.0)
    }

    async fn source_path_scope(
        &self,
        job: &Job,
        path: &str,
        directory_input: bool,
    ) -> Result<(bool, bool)> {
        let Some(origin) = &job.origin else {
            return Ok((true, true));
        };
        let allowed = |path: &str| {
            if directory_input {
                job.archive_directory_in_scope(path)
            } else {
                !job.automation_ignores(path)
            }
        };
        if !allowed(path) {
            return Ok((false, false));
        }
        let destinations: Vec<String> = job
            .archive_music
            .iter()
            .filter(|_| job.selection.is_none() && job.event_scope().is_none())
            .flat_map(|options| options.destinations().map(str::to_owned))
            .collect();
        let root = self.root.clone();
        let directory = job.directory.clone();
        let requested = path.to_owned();
        let event = job.event_scope().is_some();
        let exclusions = origin.excluded_directories.clone();
        spawn_blocking(move || {
            let directory = source_path_spelling(&root, &directory)?;
            let path = source_path_spelling(&root, &requested)?;
            if event && requested != path {
                return Ok((false, false));
            }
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
            for other in exclusions {
                let other = source_path_spelling(&root, &other)?;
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
        let scope = job.clone();
        let (tx, mut rx) = mpsc::channel(PAGE_SIZE);
        let walker = spawn_blocking(move || {
            discover_versions(&root, &scope, |entry| tx.blocking_send(entry).is_ok())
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
                    {
                        self.defer_external(job, &path, &Deferred::busy_path(&path))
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
        let ignored = job.automation_ignore();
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
            page.retain(|input| !monitor::is_staging_path(&input.path) && !ignored(&input.path));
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
                    self.defer_external(job, &input.path, &Deferred::busy_path(&input.path))
                        .await?;
                }
            }
        }
        check_cancelled()?;
        self.store.seal_automation(&job.id).await?;
        Ok(Ok(()))
    }

    pub(super) async fn run_source_directory(&self, job: &Job) -> Result<()> {
        self.telemetry
            .set_progress(&job.id, JobPhase::ComputingScope, None, None);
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
        self.telemetry
            .set_progress(&job.id, JobPhase::Executing, None, job.selected_count);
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
}

pub(super) fn observe_source_file(root: &Path, path: &str) -> Result<(String, FileObservation)> {
    let observed = filesystem::observe_identity(root, path)?;
    let version = source_version(root, path, &observed)?;
    Ok((version, observed))
}

fn source_version(root: &Path, path: &str, observed: &FileObservation) -> Result<String> {
    let (version, identity) = monitor::fingerprint(root, path)?;
    ensure!(observed.identity == identity, ReadChanged);
    Ok(version)
}

pub(super) fn source_read_busy(error: &anyhow::Error) -> bool {
    error.is::<ReadChanged>() || error.is::<discovery::ScanReadBusy>()
}

fn discover_versions(
    root: &Path,
    job: &Job,
    mut visit: impl FnMut(Result<DiscoveredInput, WalkError>) -> bool,
) -> Result<()> {
    discovery::walk_scoped(
        root,
        &job.directory,
        job.automation_walk_ignore(),
        |entry| {
            let path = match &entry {
                Ok(path) => path,
                Err(error) => &error.path,
            };
            if monitor::is_staging_path(path) {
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
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_releases_unready_monitors_and_a_pending_reload() -> Result<()> {
        use std::time::Duration;

        use futures_util::FutureExt;

        use crate::{
            application::queue::Queue,
            infrastructure::{providers::Providers, storage::Store},
        };

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let mut app = Application::start(
            root,
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        );
        app.queue = Queue::new(Duration::from_secs(1));
        let (send_timers, timer_requests) = mpsc::channel(1);
        let (_send_files, file_requests) = mpsc::channel(1);
        let (request, queued_ack) = oneshot::channel();
        send_timers.send(request).await?;
        let timers = app.clone().monitor_sources(timer_requests);
        let files = app.clone().monitor_file_events(file_requests);

        let (reload_listeners, mut requests) = mpsc::channel(1);
        let caller = Application {
            reload_listeners,
            ..app.clone()
        };
        let reload = caller.sources_changed();
        tokio::pin!(timers, files, reload);
        assert!(timers.as_mut().now_or_never().is_none());
        assert!(files.as_mut().now_or_never().is_none());
        assert!(reload.as_mut().now_or_never().is_none());
        let held_ack = requests.try_recv()?;

        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(app.shutdown(), timers, files, reload);
            assert!(queued_ack.await.is_err());
            assert!(held_ack.is_closed());
        })
        .await?;
        Ok(())
    }

    #[test]
    fn event_scope_tag_discovery_uses_only_frozen_inputs() -> Result<()> {
        use crate::{
            application::queued,
            domain::{jobs::JobKind, sources::FileScope},
        };
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::create_dir_all(root.join("Inbox/A/sub"))?;
        std::fs::create_dir_all(root.join("Inbox/AB"))?;
        for path in [
            "A/a.wav",
            "A/b.wav",
            "A/sub/c.wav",
            "A/ignored.wav",
            "AB/a.wav",
            "A/go.done",
        ] {
            std::fs::write(root.join("Inbox").join(path), b"fixture")?;
        }
        let run = |scope, paths: &[&str]| -> Result<Vec<_>> {
            let mut job = queued(JobKind::Tag, "Inbox".into())?.with_file_event(scope, paths);
            job.origin
                .as_mut()
                .unwrap()
                .ignore
                .push("ignored.wav".into());
            let mut found = Vec::new();
            discover_versions(&root, &job, |entry| {
                match entry.unwrap() {
                    DiscoveredInput::Ready(path, ..) | DiscoveredInput::Changing(path, _) => {
                        found.push(path)
                    }
                }
                true
            })?;
            Ok(found)
        };
        assert!(run(FileScope::Unit, &[])?.is_empty());
        assert!(
            run(
                FileScope::Unit,
                &["Inbox/A/gone.wav", "Inbox/A/go.done", "Other/a.wav"]
            )?
            .is_empty()
        );
        assert_eq!(run(FileScope::Unit, &["Inbox/A/a.wav"])?, ["Inbox/A/a.wav"]);
        assert_eq!(
            run(FileScope::Folder, &["Inbox/A"])?,
            ["Inbox/A/a.wav", "Inbox/A/b.wav"]
        );
        assert_eq!(
            run(FileScope::Tree, &["Inbox/A/sub", "Inbox/A"])?,
            ["Inbox/A/a.wav", "Inbox/A/b.wav", "Inbox/A/sub/c.wav"]
        );
        assert_eq!(run(FileScope::Source, &[])?.len(), 4);
        Ok(())
    }
}
