mod activity;
mod album_naming;
mod album_planning;
mod albums;
pub(crate) mod cleanup;
mod companions;
pub(crate) mod diagnostics;
mod duplicates;
pub(crate) use duplicates::DuplicateError;
pub(crate) mod library_album;
mod library_scan;
pub(crate) use library_scan::FileScanError;
mod preferences;
pub(crate) use preferences::MusicRootChanged;
mod refinement;
pub(crate) use refinement::RefinementError;
pub(crate) mod listeners;
pub(crate) mod queue;
mod relocation;
mod run_status;
mod shutdown;
mod sidecars;
mod source_links;
mod sources;
mod stages;
mod tagging;
mod tagging_match;
pub mod telemetry;
pub(crate) mod viewer;
mod workflows;

use crate::{
    domain::{
        diagnostics::{FileError, FileErrorStage},
        jobs::{ItemStatus, Job, JobItem, JobKind, JobPhase, JobStatus, JobTrigger, TagSelection},
        tagging::TaggingOptions,
    },
    infrastructure::{audio, discovery, filesystem, monitor, providers::Providers, storage::Store},
};
use anyhow::{Context, Result};
use futures_util::FutureExt;
use std::{
    future::Future,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, Notify, Semaphore, mpsc, oneshot},
    task::spawn_blocking,
};
use uuid::Uuid;

#[derive(Debug)]
pub(crate) struct SourceChanged;

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source changed before submission")
    }
}
impl std::error::Error for SourceChanged {}

#[derive(Clone)]
pub struct Application {
    pub(crate) root: Arc<PathBuf>,
    pub(crate) store: Store,
    inventory_root: Option<Arc<str>>,
    wake: Arc<Notify>,
    queue: queue::Queue,
    activity: activity::Activity,
    pub(crate) telemetry: telemetry::Telemetry,
    providers: Arc<Providers>,
    album_lookups: tagging_match::AlbumLookups,
    refinement_reads: Arc<Semaphore>,
    cleanup_grace_ms: i64,
    reload_sources: mpsc::Sender<oneshot::Sender<()>>,
    reload_listeners: mpsc::Sender<oneshot::Sender<()>>,
    mutation: Arc<Mutex<()>>,
    shutdown: Arc<shutdown::Shutdown>,
}

impl Application {
    pub fn start(root: PathBuf, store: Store, providers: Providers) -> Self {
        Self::start_with_file_busy_timeout(root, store, providers, Duration::from_secs(30 * 60))
    }

    pub fn start_with_file_busy_timeout(
        root: PathBuf,
        store: Store,
        providers: Providers,
        file_busy_timeout: Duration,
    ) -> Self {
        Self::start_with_timeouts(root, store, providers, file_busy_timeout, 86_400_000)
    }

    pub fn start_with_timeouts(
        root: PathBuf,
        store: Store,
        mut providers: Providers,
        file_busy_timeout: Duration,
        cleanup_grace_ms: i64,
    ) -> Self {
        providers.use_cooldown_store(store.clone());
        providers.use_cache(store.clone(), root.clone());
        let (reload_sources, reload) = mpsc::channel(8);
        let (reload_listeners, listeners) = mpsc::channel(8);
        let app = Self {
            inventory_root: root_key(&root).ok().map(Arc::from),
            root: Arc::new(root),
            telemetry: telemetry::Telemetry::new(store.clone()),
            store,
            activity: activity::Activity::default(),
            queue: queue::Queue::new(file_busy_timeout),
            wake: Arc::new(Notify::new()),
            providers: Arc::new(providers),
            album_lookups: Default::default(),
            refinement_reads: Arc::new(Semaphore::new(4)),
            cleanup_grace_ms: cleanup_grace_ms.max(0),
            reload_sources,
            reload_listeners,
            mutation: Arc::new(Mutex::new(())),
            shutdown: Default::default(),
        };
        app.spawn_background(app.clone().work().boxed());
        app.spawn_background(app.clone().monitor_sources(reload));
        app.spawn_background(app.clone().monitor_file_events(listeners).boxed());
        app
    }

    pub async fn shutdown(&self) {
        self.shutdown.drain().await;
        self.queue.delete_replies.lock().unwrap().clear();
    }

    pub async fn stopping(&self) {
        self.shutdown.wait().await;
    }

    fn spawn_background(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.shutdown.spawn(task);
    }

    pub(crate) fn inventory_root_key(&self) -> Result<&str> {
        self.inventory_root
            .as_deref()
            .context("music root was unavailable at startup")
    }

    pub(crate) async fn submit_manual(
        &self,
        job: Job,
        ids: Option<&[String]>,
        retry_source: Option<&str>,
        remember_configuration: bool,
    ) -> Result<Job> {
        let root = self.verified_inventory_root().await?;
        match ids {
            Some(ids) => {
                let memory = if remember_configuration && retry_source.is_none() {
                    self.manual_selection_memory(root, &job.directory, ids)
                        .await?
                } else {
                    None
                };
                self.store
                    .create_selected_job(&job, root, ids, retry_source, memory)
                    .await?
            }
            None => {
                self.store
                    .create_scoped_with_preferences(&job, root, remember_configuration)
                    .await?
            }
        }
        self.wake.notify_one();
        Ok(job)
    }

    async fn run(&self, job: &Job) -> Result<()> {
        queue::check_cancelled()?;
        let mut resolved;
        let job = if job.origin.is_some() {
            resolved = job.clone();
            let origin = resolved.origin.as_mut().expect("automation job");
            self.normalize_directory_paths(
                std::iter::once(&mut resolved.directory).chain(&mut origin.excluded_directories),
            )
            .await?;
            self.verify_event_inputs(&mut resolved).await?;
            &resolved
        } else {
            job
        };
        tracing::info!(job = %job.id, kind = ?job.kind, "processing job");
        if job.kind == JobKind::CleanupScan {
            return self.run_cleanup_scan(job).boxed().await;
        }
        if job.kind == JobKind::LibraryDelete {
            return self.run_library_delete(job).boxed().await;
        }
        let expected = self.store.root_key(&job.id).await?.context("missing job")?;
        let checked = root_key(&self.root).and_then(|actual| {
            anyhow::ensure!(
                actual == expected,
                "The music root points to a different directory than when this job was queued"
            );
            Ok(())
        });
        if let Err(error) = checked {
            return self
                .fail_job(job, "music_root_changed", FileErrorStage::Discover, &error)
                .await;
        }
        if job.kind == JobKind::Scan {
            return self.run_scan(job).boxed().await;
        }
        if let Err(error) = self.check_recovery_conflict(&job.id).await {
            if error.is::<queue::RecoveryConflict>() {
                return self
                    .fail_job(job, "recovery_conflict", FileErrorStage::Verify, &error)
                    .await;
            }
            return Err(error);
        }
        if job.kind != JobKind::FindDuplicates {
            // A previous writer may have moved the file but lost access to
            // the directory containing its aliases. Repair before taking any
            // new leases on those files, including for a single-file edit.
            self.repair_album_links().boxed().await?;
        }
        self.recover_file_intents(job).boxed().await?;
        if self
            .store
            .snapshot(&job.id)
            .await?
            .is_some_and(|row| row.status.is_terminal())
        {
            return Ok(());
        }
        queue::check_cancelled()?;
        if job.kind == JobKind::FindDuplicates {
            return self.find_duplicates(job).boxed().await;
        }
        if job.kind == JobKind::ArchiveMusic {
            self.run_music_archive(job).boxed().await?;
        } else if job.kind == JobKind::Refine {
            self.run_refinement(job).boxed().await?;
        } else if job.origin.is_some() && job.selection.is_none() {
            self.run_source_directory(job).boxed().await?;
        } else if let Some(selection) = &job.selection {
            self.run_selection(job, selection).boxed().await?;
        } else {
            self.run_directory(job).boxed().await?;
        }
        if self
            .store
            .snapshot(&job.id)
            .await?
            .is_some_and(|j| j.status.is_terminal())
        {
            return Ok(());
        }
        if job.kind == JobKind::ArchiveMusic {
            self.finish_track_sidecars(job).boxed().await?;
        }
        // Readers can see the terminal state before the dispatcher saves the stages.
        self.telemetry.finish_progress(&job.id);
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    async fn run_scan(&self, job: &Job) -> Result<()> {
        queue::check_cancelled()?;
        self.run_library_scan(job, None).boxed().await?;
        queue::check_cancelled()?;
        if self
            .store
            .snapshot(&job.id)
            .await?
            .is_some_and(|row| row.status == JobStatus::Running)
        {
            self.telemetry
                .set_progress(&job.id, JobPhase::Finalizing, None, None);
            self.publish_scan(job).boxed().await?;
        }
        Ok(())
    }

    async fn fail_job(
        &self,
        job: &Job,
        reason: &str,
        stage: FileErrorStage,
        error: &anyhow::Error,
    ) -> Result<()> {
        let message = diagnostics::error_message(error);
        tracing::warn!(job=%job.id, kind=?job.kind, path=%job.directory, ?stage, %reason, detail=%message, "job stopped");
        self.store
            .fail_job(&job.id, reason, &FileError { stage, message })
            .await
    }

    async fn recover_file_intents(&self, job: &Job) -> Result<()> {
        let mut after = None;
        while let Some((path, payload)) = self.store.next_intent(&job.id, after.as_deref()).await? {
            queue::check_cancelled()?;
            after = Some(path.clone());
            if self.store.file_repair_needs_review(&job.id, &path).await? {
                continue;
            }
            if job.kind != JobKind::ArchiveMusic && self.store.deferred_file(&job.id, &path).await?
            {
                continue;
            }
            let operation = Operation::restore(job.kind, &payload);
            let operation = match operation {
                Ok(operation) => operation,
                Err(error) => {
                    let error = anyhow::Error::from(error)
                        .context(format!("Read saved operation for {path:?}"));
                    return self
                        .store
                        .interrupt_job(
                            &job.id,
                            "invalid_intent",
                            &FileError {
                                stage: FileErrorStage::Verify,
                                message: diagnostics::error_message(&error),
                            },
                        )
                        .await;
                }
            };
            let replay = match self.replan_music_input(job, &path, &operation).await {
                Ok(true) => continue,
                Ok(false) => self.apply(job, path.clone(), operation).await,
                Err(error) => Err(error),
            };
            if let Err(error) = replay {
                self.handle_file_error(job, &path, error).await?;
            }
        }
        Ok(())
    }

    async fn run_selection(&self, job: &Job, selection: &TagSelection) -> Result<()> {
        let TagSelection::Paths { paths: selected } = selection;
        self.telemetry
            .set_progress(&job.id, JobPhase::Executing, None, job.selected_count);
        self.process_paths(job, |paths| async move {
            for path in selected {
                if paths.send(path.clone()).await.is_err() {
                    break;
                }
            }
            Ok(())
        })
        .await
    }

    async fn run_directory(&self, job: &Job) -> Result<()> {
        if !self.store.job_inputs_sealed(&job.id).await?
            && !self.freeze_directory_inputs(job).boxed().await?
        {
            return Ok(());
        }
        let total = self.store.frozen_input_count(&job.id).await?;
        self.telemetry
            .set_progress(&job.id, JobPhase::Executing, None, Some(total));
        self.process_paths(job, |paths| async move {
            let mut after = None;
            loop {
                queue::check_cancelled()?;
                let page = self
                    .store
                    .unfinished_job_input_paths(&job.id, after.as_deref(), 256)
                    .await?;
                let Some(last) = page.last() else { break };
                after = Some(last.clone());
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

    async fn freeze_directory_inputs(&self, job: &Job) -> Result<bool> {
        self.telemetry
            .set_progress(&job.id, JobPhase::ComputingScope, Some(0), None);
        if !self.capture_directory_inputs(job, &mut |_| {}).await? {
            return Ok(false);
        }
        self.store.seal_job_inputs(&job.id).await?;
        Ok(true)
    }

    async fn capture_directory_inputs(
        &self,
        job: &Job,
        collect: &mut (dyn FnMut(&str) + Send),
    ) -> Result<bool> {
        let (tx, mut rx) = mpsc::channel(48);
        let key = root_key(&self.root)?;
        let root = self.root.clone();
        let directory = job.directory.clone();
        let walk = spawn_blocking(move || {
            let scan = discovery::ScanRoot::open(&root)?;
            discovery::walk(&root, &directory, |entry| {
                let entry = entry.and_then(|path| relocation::freeze_manual_input(&scan, path));
                tx.blocking_send(entry).is_ok()
            })
        });
        let mut page = Vec::with_capacity(128);
        while let Some(entry) = queue::interruptible(rx.recv()).await? {
            match entry {
                Ok(input) => {
                    collect(&input.0);
                    page.push(input);
                }
                Err(error) => self.record_walk_error(job, error).await?,
            }
            if page.len() == page.capacity() {
                self.store
                    .freeze_manual_inputs(&job.id, &key, &page)
                    .await?;
                self.telemetry.advance_progress(&job.id, page.len() as i64);
                page.clear();
            }
        }
        if let Err(error) = walk.await.context("joining directory walk").and_then(|r| r) {
            self.fail_job(
                job,
                "directory_unavailable",
                FileErrorStage::Discover,
                &error,
            )
            .await?;
            return Ok(false);
        }
        if !page.is_empty() {
            self.store
                .freeze_manual_inputs(&job.id, &key, &page)
                .await?;
            self.telemetry.advance_progress(&job.id, page.len() as i64);
        }
        queue::check_cancelled()?;
        Ok(true)
    }

    async fn process_new(
        &self,
        job: &Job,
        original: String,
        resolved: relocation::ResolvedInput,
        archive_run: Option<&albums::music::MusicRun>,
    ) -> Result<()> {
        let relocation::ResolvedInput { path, identity } = resolved;
        match job.kind {
            JobKind::Refine => anyhow::bail!("expected refinement executor"),
            JobKind::FindDuplicates => anyhow::bail!("expected duplicate scan executor"),
            JobKind::CleanupScan | JobKind::LibraryDelete => {
                anyhow::bail!("expected cleanup executor")
            }
            JobKind::ArchiveMusic => {
                archive_run
                    .context("music archive scope missing")?
                    .process(self, job, original, path, identity)
                    .boxed()
                    .await
            }
            JobKind::Tag => self.tag(job, original, path, &identity).boxed().await,
            JobKind::Scan => anyhow::bail!("library scan requires verified directory coverage"),
            JobKind::Workflow => anyhow::bail!("workflows cannot process files directly"),
        }
    }

    async fn apply(&self, job: &Job, path: String, operation: Operation) -> Result<()> {
        queue::check_shutdown()?;
        let paths = match &operation {
            Operation::Group(plan) => plan.affected_paths(),
            Operation::Links { album_links } => album_links.affected_paths(),
            Operation::Tag(intent) => vec![intent.source_path().to_owned()],
        };
        let scope: Vec<_> = paths.iter().map(String::as_str).collect();
        let _lease = self.queue.reserve(&job.id, &path, &scope)?;
        let _guard = if job.status.is_terminal() {
            self.mutation.lock().await
        } else {
            queue::interruptible(self.mutation.lock()).await?
        };
        if !job.status.is_terminal() {
            queue::check_cancelled()?;
            if !matches!(&operation, Operation::Links { .. }) {
                self.check_pending_retargets(&scope).await?;
            }
        }
        let track = self.telemetry.track(&job.id, &path);
        match operation {
            Operation::Tag(intent) => {
                if job.origin.is_some() && self.store.unbound_imported_claim(&job.id, &path).await?
                {
                    let unresolved = || {
                        changed_input_with(
                            path.clone(),
                            FileError {
                                stage: FileErrorStage::Verify,
                                message: "The saved tag operation has no verified identity for this imported file".into(),
                            },
                        )
                    };
                    if intent.is_unstarted() {
                        return self.store.complete_intent(&job.id, &unresolved()).await;
                    }
                    let mut recovery = job.clone();
                    recovery.status = JobStatus::Interrupted;
                    self.apply_tag(&recovery, path.clone(), *intent, _guard)
                        .boxed()
                        .await?;
                    if !job.status.is_terminal()
                        && !self.store.has_input_item(&job.id, &path).await?
                    {
                        self.store.put_item(&job.id, &unresolved()).await?;
                    }
                    return Ok(());
                }
                self.apply_tag(job, path, *intent, _guard).boxed().await
            }
            Operation::Links { album_links } => {
                track
                    .stage(
                        telemetry::Stage::Write,
                        self.apply_links(job, *album_links).boxed(),
                    )
                    .await
            }
            physical => {
                track
                    .stage(
                        telemetry::Stage::Write,
                        self.apply_physical(job, path, physical).boxed(),
                    )
                    .await
            }
        }
    }
}

// Each kind already has its own durable payload format.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Operation {
    Links { album_links: Box<albums::LinkWork> },
    Group(Box<albums::GroupPlan>),
    Tag(Box<audio::tagging::TagIntent>),
}

impl Operation {
    fn restore(kind: JobKind, payload: &str) -> serde_json::Result<Self> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Stored<T> {
            Links { album_links: Box<albums::LinkWork> },
            Physical(T),
        }
        fn decode<T: serde::de::DeserializeOwned>(
            payload: &str,
            physical: impl FnOnce(T) -> Operation,
        ) -> serde_json::Result<Operation> {
            Ok(match serde_json::from_str(payload)? {
                Stored::Links { album_links } => Operation::Links { album_links },
                Stored::Physical(intent) => physical(intent),
            })
        }
        match kind {
            JobKind::Scan
            | JobKind::CleanupScan
            | JobKind::LibraryDelete
            | JobKind::FindDuplicates
            | JobKind::Workflow => Err(serde::de::Error::custom("scans have no file intents")),
            JobKind::ArchiveMusic => decode(payload, Self::Group),
            JobKind::Tag | JobKind::Refine => serde_json::from_str(payload).map(Self::Tag),
        }
    }
}

fn now_millis() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

pub(crate) fn queued(kind: JobKind, directory: String) -> Result<Job> {
    Ok(Job {
        id: Uuid::new_v4().to_string(),
        kind,
        directory,
        tagging: TaggingOptions::default(),
        duplicates: None,
        archive_music: None,
        cleanup_scan: None,
        selected_count: None,
        selection: None,
        origin: None,
        trigger: JobTrigger::Manual,
        can_resume: false,
        recovery: None,
        stages: Vec::new(),
        revision: 0,
        created_at: now_millis()?,
        run_status: JobStatus::Queued.into(),
        status: JobStatus::Queued,
        reason: None,
        failure: None,
        updated: 0,
        unchanged: 0,
        skipped: 0,
        failed: 0,
        missing_tags: 0,
    })
}

fn output_version(
    root: &Path,
    item: &JobItem,
    expected: &filesystem::FileIdentity,
) -> Option<String> {
    if item.actual_path.is_empty()
        || (item.status != ItemStatus::Updated && item.actual_path == item.path)
    {
        return None;
    }
    monitor::fingerprint(root, &item.actual_path)
        .ok()
        .filter(|(_, actual)| actual == expected)
        .map(|(version, _)| version)
}

fn changed_input(path: String) -> JobItem {
    JobItem {
        path,
        actual_path: String::new(),
        status: ItemStatus::Skipped,
        reason: Some("source_file_changed".into()),
        missing: Vec::new(),
        updated_fields: Vec::new(),
        links: Vec::new(),
        media: None,
        details: None,
    }
}

fn changed_input_with(path: String, error: FileError) -> JobItem {
    changed_input(path).with_file_error(error.stage, error.message)
}

pub(crate) fn root_key(root: &Path) -> Result<String> {
    let metadata = std::fs::symlink_metadata(root)?;
    anyhow::ensure!(metadata.is_dir(), "music root unavailable");
    Ok(format!(
        "{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        root.display()
    ))
}
