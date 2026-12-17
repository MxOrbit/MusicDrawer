use std::collections::BTreeMap;

use task_engine::{Clock, SystemClock};

use super::*;
use crate::infrastructure::discovery::{ReadChanged, ScanReadBusy};

pub(super) const STAGE: &str = "cleanup_discovery";

pub(super) type ReadReport = (PendingFile, FileOutcome);

#[derive(Default)]
pub(super) enum Reports {
    #[default]
    Disabled,
    Stream(mpsc::UnboundedSender<ReadReport>),
    #[cfg(test)]
    Fixture(Vec<ReadReport>),
}

impl Reports {
    pub(super) fn send(&mut self, report: ReadReport) -> Result<()> {
        match self {
            Self::Disabled => anyhow::bail!("cleanup scan has no file report receiver"),
            Self::Stream(sender) => sender
                .send(report)
                .map_err(|_| anyhow::anyhow!("cleanup file report receiver stopped")),
            #[cfg(test)]
            Self::Fixture(reports) => {
                reports.push(report);
                Ok(())
            }
        }
    }
}

#[derive(Default)]
pub(super) struct PendingScan {
    pub(super) reports: Reports,
    pub(super) directories: HashMap<String, DirectoryState>,
}

pub(super) struct PendingFile {
    pub(super) observed: Observation,
    pub(super) parent: Observation,
    pub(super) layout: Layout,
    pub(super) orphan_lyric: bool,
    pub(super) inspect_album: bool,
    pub(super) artifact: bool,
}

impl PendingFile {
    fn input_version(&self) -> Result<String> {
        Ok(serde_json::to_string(&(
            &self.observed.path,
            self.observed.proof(),
            &self.parent.path,
            self.parent.proof(),
        ))?)
    }
}

pub(super) fn should_wait(outcome: &FileOutcome) -> bool {
    outcome.needs_slot || outcome.error.is_some()
}

#[derive(Default)]
pub(super) struct ReadyFiles {
    ready: BTreeMap<(i64, String), PendingFile>,
    settled: Vec<ReadReport>,
}

pub(super) async fn schedule(
    app: &Application,
    job: &Job,
    mut reports: mpsc::UnboundedReceiver<ReadReport>,
    mut saved_waits: HashMap<String, i64>,
) -> Result<ReadyFiles> {
    let mut files = ReadyFiles::default();
    while let Some((file, outcome)) = queue::interruptible(reports.recv()).await? {
        let path = &file.observed.path;
        let at = match saved_waits.remove(path) {
            Some(at) => {
                let saved = app.file_retry_input(job, STAGE, path).await?;
                if saved.as_deref() != Some(file.input_version()?.as_str()) {
                    let outcome = FileOutcome::failed(
                        &file.observed,
                        "Could not verify the saved cleanup file and its parent".into(),
                    );
                    files.settled.push((file, outcome));
                    continue;
                }
                Some(at)
            }
            None => wake_at(app, job, &file, &outcome).await?,
        };
        if let Some(at) = at {
            files.ready.insert((at, path.clone()), file);
        } else {
            files.settled.push((file, outcome));
        }
    }
    Ok(files)
}

pub(super) async fn resolve<Emit, Cancel>(
    app: &Application,
    job: &Job,
    mut scanner: Scanner<Emit, Cancel>,
    writer: &mpsc::Sender<CleanupRecord>,
    files: ReadyFiles,
) -> Result<()>
where
    Emit: FnMut(CleanupRecord) -> Result<()> + Send + 'static,
    Cancel: Fn() -> Result<()> + Send + 'static,
{
    let ReadyFiles { mut ready, settled } = files;
    for (file, outcome) in settled {
        scanner = settle(scanner, file, outcome).await?;
    }
    while let Some(((at, path), file)) = ready.pop_first() {
        let delay = at.saturating_sub(SystemClock.now()).max(0) as u64;
        if delay != 0 {
            wait(
                writer,
                tokio::time::sleep(std::time::Duration::from_millis(delay)),
            )
            .await?;
        }
        (scanner.check_cancelled)()?;
        if let Some(failure) = app.file_retry_failure(job, STAGE, &path).await? {
            let outcome = FileOutcome::failed(&file.observed, failure.detail);
            scanner = settle(scanner, file, outcome).await?;
            // Keep the terminal budget until the scan is committed. A reopen
            // after a database failure must still see the exhausted attempt.
            continue;
        }
        let slot = wait(writer, app.queue.active_slot()).await??;
        let (next, file, outcome) = queue::spawn_publication(move || {
            let _slot = slot;
            let outcome = scanner.attempt_file(&file)?;
            Ok::<_, anyhow::Error>((scanner, file, outcome))
        })
        .await??;
        scanner = next;
        if let Some(at) = wake_at(app, job, &file, &outcome).await? {
            ready.insert((at, path), file);
        } else {
            // Retain the binding through the commit that ends discovery or
            // freezes automation. A crash before that commit can reopen it.
            scanner = settle(scanner, file, outcome).await?;
        }
    }
    ensure!(
        scanner.pending.directories.is_empty(),
        "cleanup discovery has unsettled directory observations"
    );
    (scanner.check_cancelled)()
}

pub(super) async fn wait<T>(
    writer: &mpsc::Sender<CleanupRecord>,
    ready: impl Future<Output = T>,
) -> Result<T> {
    queue::interruptible(async {
        tokio::select! {
            _ = writer.closed() => Err(anyhow::anyhow!("cleanup scan result writer stopped")),
            value = ready => Ok(value),
        }
    })
    .await?
}

async fn wake_at(
    app: &Application,
    job: &Job,
    file: &PendingFile,
    outcome: &FileOutcome,
) -> Result<Option<i64>> {
    if outcome.needs_slot {
        return Ok(Some(SystemClock.now()));
    }
    let busy = anyhow::Error::new(ScanReadBusy);
    let error = if outcome.busy {
        Some(&busy)
    } else {
        outcome.error.as_ref()
    };
    let Some(error) = error.filter(|error| !error.is::<ReadChanged>()) else {
        return Ok(None);
    };
    app.file_retry_for_input(
        job,
        STAGE,
        &file.observed.path,
        error,
        &file.input_version()?,
    )
    .await
}

async fn settle<Emit, Cancel>(
    mut scanner: Scanner<Emit, Cancel>,
    file: PendingFile,
    outcome: FileOutcome,
) -> Result<Scanner<Emit, Cancel>>
where
    Emit: FnMut(CleanupRecord) -> Result<()> + Send + 'static,
    Cancel: Fn() -> Result<()> + Send + 'static,
{
    queue::spawn_publication(move || {
        scanner.settle_file(file, outcome)?;
        Ok(scanner)
    })
    .await?
}

impl<Emit, Cancel> Scanner<Emit, Cancel>
where
    Emit: FnMut(CleanupRecord) -> Result<()>,
    Cancel: Fn() -> Result<()>,
{
    pub(super) fn note_busy(&self, path: &str) {
        if let Some((activity, job_id)) = &self.input.live_activity {
            activity.note_file_busy(job_id, path, Instant::now());
        }
    }

    pub(super) fn attempt_file(&mut self, file: &PendingFile) -> Result<FileOutcome> {
        (self.check_cancelled)()?;
        let observed = &file.observed;
        let directory = match self.bound_file(file) {
            Ok(directory) => directory,
            Err(error) => return Ok(FileOutcome::unverified(observed, error)),
        };
        self.claimed_read = true;
        let result = self.file(
            &directory,
            observed,
            file.layout,
            file.orphan_lyric,
            file.inspect_album,
            file.artifact,
        );
        self.claimed_read = false;
        let mut outcome = result?;
        if let Err(error) = self.bound_file(file) {
            outcome = FileOutcome::unverified(observed, error);
        }
        if outcome.busy {
            self.note_busy(&observed.path);
        }
        Ok(outcome)
    }

    fn bound_file(&self, file: &PendingFile) -> Result<PinnedDirectory> {
        let directory = self.bound_directory(&file.parent.path)?;
        file.parent.verify_directory(&directory)?;
        file.observed.verify_named(&directory)?;
        ensure!(
            self.entry_access(&file.observed.path, false) == Some(file.artifact),
            changed(&file.observed.path)
        );
        Ok(directory)
    }

    pub(super) fn settle_file(&mut self, file: PendingFile, outcome: FileOutcome) -> Result<()> {
        (self.check_cancelled)()?;
        if let Some((activity, job_id)) = &self.input.live_activity {
            activity.reset_busy(job_id, &file.observed.path);
        }
        let mut path = file.parent.path;
        let mut state = self
            .pending
            .directories
            .remove(&path)
            .context("pending cleanup directory")?;
        state.add_file(outcome);
        loop {
            state.waiting -= 1;
            let layout = state.layout;
            let bound = self.bound_directory(&path).and_then(|current| {
                state.observed.verify_directory(&current)?;
                Ok(current)
            });
            let result = match bound {
                Ok(directory) => {
                    if state.waiting != 0 {
                        if !state.hold {
                            self.publish_files(&directory, &mut state)?;
                        }
                        self.pending.directories.insert(path, state);
                        return Ok(());
                    }
                    // Verify the listing after every dependency has settled.
                    self.verify_listing(&directory, &mut state)?;
                    self.finish_directory(&directory, state)?
                }
                Err(error) => {
                    if state.waiting != 0 {
                        self.pending.directories.insert(path, state);
                        return Ok(());
                    }
                    self.unreadable(&state.observed, error, state.retain)?
                }
            };
            if path == self.input.directory {
                return Ok(());
            }
            let parent = parent_path(&path);
            let Some(mut next) = self.pending.directories.remove(parent) else {
                anyhow::bail!("missing cleanup directory dependency for {path:?}");
            };
            next.add_child(layout, result);
            path = parent.to_owned();
            state = next;
        }
    }
}
