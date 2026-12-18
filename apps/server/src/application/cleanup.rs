mod execute;
pub(crate) mod library_delete;
mod operations;
mod recovery;
mod scan;

pub(crate) use operations::{add_cleanup_recovery_scope, add_cleanup_target_scope};
pub(crate) use recovery::add_publication_recovery_scope;

use std::{io::Read, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::fs::{self, AtFlags};
use tokio::{sync::mpsc, task::spawn_blocking};

use super::{Application, queue, root_key};
use crate::{
    domain::{
        cleanup::{CleanupMember, CleanupPreview, CleanupPreviewKind},
        diagnostics::FileErrorStage,
        jobs::{Job, JobPhase, JobStatus},
        lyrics,
        music_unit::is_lyric,
        sources::FileScope,
    },
    infrastructure::filesystem::{
        activity::{GuardResult, try_guard},
        cleanup::stamp,
        image_quality, open_parent,
    },
};

const RESULT_BATCH: usize = 64;
const LYRICS_PREVIEW_BYTES: u64 = 1024 * 1024;
const COVER_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum PreviewError {
    Unavailable,
    Changed,
}

impl std::fmt::Display for PreviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "cleanup preview unavailable",
            Self::Changed => "cleanup item changed since scanning",
        })
    }
}
impl std::error::Error for PreviewError {}

fn cleanup_ignore(job: &Job, root: Arc<std::path::PathBuf>) -> scan::IgnorePath {
    let ignored = job.automation_ignore();
    let unit = job.event_scope() == Some(FileScope::Unit);
    Arc::new(move |path| {
        if ignored(path) {
            return true;
        }
        if !unit || !is_lyric(path) {
            return false;
        }
        // A literal language-suffixed track can own the lyric instead. A
        // shared lyric must also be protected from a partial selection.
        let Ok((directory, name)) = open_parent(&root, path) else {
            return true;
        };
        let prefix = &path[..path.len() - name.len()];
        crate::infrastructure::filesystem::lyrics::owners(&directory, name).map_or(true, |owners| {
            owners
                .iter()
                .any(|owner| ignored(&format!("{prefix}{owner}")))
        })
    })
}

impl Application {
    pub(super) async fn run_cleanup_scan(&self, job: &Job) -> Result<()> {
        queue::check_cancelled()?;
        let options = job
            .cleanup_scan
            .clone()
            .context("missing cleanup scan options")?;
        if !options.auto_clean.is_empty()
            && self
                .store
                .cleanup_operation(&job.id, &job.id)
                .await?
                .is_some()
        {
            return self.run_automatic_cleanup(job).await;
        }
        self.telemetry
            .set_progress(&job.id, JobPhase::Enumerating, Some(0), None);
        let key = self.inventory_root_key()?;
        if root_key(&self.root).ok().as_deref() != Some(key)
            || self.store.root_key(&job.id).await?.as_deref() != Some(key)
        {
            let error = anyhow::anyhow!(
                "The music root points to a different directory than when this job was queued"
            );
            return self
                .fail_job(job, "music_root_changed", FileErrorStage::Discover, &error)
                .await;
        }
        let auto_clean = options.auto_clean.clone();
        let mut protected_dirs: Vec<_> = self
            .store
            .sources_for_root(key)
            .await?
            .into_iter()
            .map(|source| source.config.directory)
            .collect();
        protected_dirs.push(String::new());
        protected_dirs.push(job.directory.clone());
        let protections = self.recovery_scopes(&job.id).await?;
        self.report_protected_paths(&job.id, &job.directory, &protections)
            .await?;
        let mut recovery = recovery::RecoveryEvidence::load(self, &job.directory).await?;
        recovery.protect_recovery_paths(&protections);
        queue::check_cancelled()?;
        self.store.clear_cleanup_records(&job.id).await?;

        let input = scan::ScanInput {
            root: self.root.as_ref().clone(),
            directory: job.directory.clone(),
            options,
            protected_dirs,
            ignores: cleanup_ignore(job, self.root.clone()),
            event_directories: job.event_scope().map(|scope| {
                let ignored: scan::IgnorePath = Arc::new(job.automation_directory_ignore());
                (scope, ignored)
            }),
            #[cfg(test)]
            busy_timeout: self.queue.file_busy_timeout,
            active_files: Some(self.queue.active_files.clone()),
            live_activity: Some((self.activity.clone(), job.id.clone())),
            progress: Some((self.telemetry.clone(), job.id.clone())),
            recovery,
        };
        let (send, mut receive) = mpsc::channel(RESULT_BATCH);
        let writer = send.clone();
        let writer_check = send.clone();
        let discovery = scan::discover(
            self,
            job,
            input,
            writer,
            move |record| {
                send.blocking_send(record)
                    .context("save cleanup scan results")
            },
            move || {
                queue::check_cancelled()?;
                ensure!(
                    !writer_check.is_closed(),
                    "cleanup scan result writer stopped"
                );
                Ok(())
            },
        );
        let save = async {
            let mut batch = Vec::with_capacity(RESULT_BATCH);
            while receive.recv_many(&mut batch, RESULT_BATCH).await != 0 {
                if let Err(error) = self.store.save_cleanup_records(&job.id, &batch).await {
                    receive.close();
                    return Err(error);
                }
                batch.clear();
            }
            Ok(())
        };
        let (scanned, saved) = tokio::join!(discovery, save);
        self.activity.forget_job(&job.id);
        saved?;
        queue::check_cancelled()?;
        if let Err(error) = scanned {
            if error.is::<sqlx::Error>() || error.is::<tokio::task::JoinError>() {
                return Err(error);
            }
            return self
                .fail_job(job, "cleanup_scan_failed", FileErrorStage::Discover, &error)
                .await;
        }
        if !auto_clean.is_empty() {
            self.telemetry
                .set_progress(&job.id, JobPhase::ComputingScope, None, None);
            if self
                .store
                .begin_cleanup_automatic(&job.id, &auto_clean)
                .await?
            {
                return self.run_automatic_cleanup(job).await;
            }
            queue::check_cancelled()?;
        }
        self.telemetry
            .set_progress(&job.id, JobPhase::Finalizing, None, None);
        self.store
            .set_status(&job.id, JobStatus::Completed, None)
            .await
    }

    pub(crate) async fn cleanup_preview(
        &self,
        job: &Job,
        candidate: &str,
        member: Option<&str>,
    ) -> Result<CleanupPreview> {
        let record = self
            .store
            .cleanup_entry(&job.id, candidate, member)
            .await?
            .ok_or(PreviewError::Unavailable)?;
        let key = self
            .store
            .root_key(&job.id)
            .await?
            .ok_or(PreviewError::Unavailable)?;
        ensure!(self.inventory_root_key()? == key, PreviewError::Changed);
        ensure!(
            Path::new(&record.entry.path).starts_with(Path::new(&job.directory)),
            PreviewError::Unavailable
        );
        let root = self.root.clone();
        let permit = self.refinement_reads.clone().acquire_owned().await?;
        spawn_blocking(move || {
            let _permit = permit;
            ensure!(
                root_key(&root).ok().as_deref() == Some(key.as_str()),
                PreviewError::Changed
            );
            let preview = preview(&root, record);
            ensure!(
                root_key(&root).ok().as_deref() == Some(key.as_str()),
                PreviewError::Changed
            );
            preview.map_err(|error| {
                if error.is::<PreviewError>() {
                    error
                } else {
                    tracing::debug!(%error, "could not read cleanup preview");
                    PreviewError::Unavailable.into()
                }
            })
        })
        .await?
    }
}

fn verify_visible_stamp(root: &Path, path: &str, expected: &str) -> Result<()> {
    let (parent, name) = open_parent(root, path).map_err(|error| {
        if error
            .downcast_ref::<rustix::io::Errno>()
            .is_some_and(|errno| {
                matches!(
                    *errno,
                    rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP
                )
            })
        {
            PreviewError::Changed.into()
        } else {
            error
        }
    })?;
    let proof = scan::ScanProof::decode(expected).ok_or(PreviewError::Changed)?;
    ensure!(proof.parents == parent.ancestors, PreviewError::Changed);
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            ensure!(stamp(&stat) == proof.version.exact, PreviewError::Changed);
            Ok(())
        }
        Err(rustix::io::Errno::NOENT) => Err(PreviewError::Changed.into()),
        Err(error) => Err(error.into()),
    }
}

fn preview(root: &Path, record: CleanupMember) -> Result<CleanupPreview> {
    let kind = record.entry.preview.ok_or(PreviewError::Unavailable)?;
    let expected = record.stamp.ok_or(PreviewError::Unavailable)?;
    let path = &record.entry.path;
    verify_visible_stamp(root, path, &expected)?;
    if kind == CleanupPreviewKind::Symlink {
        let snapshot = record.entry.link.ok_or(PreviewError::Unavailable)?;
        let (link, finding) = recovery::inspect_link(root, path, snapshot.managed)?;
        ensure!(
            link.raw_target == snapshot.raw_target,
            PreviewError::Changed
        );
        verify_visible_stamp(root, path, &expected)?;
        return Ok(CleanupPreview::Symlink { link, finding });
    }

    let guard = match try_guard(root, path, None)? {
        GuardResult::Ready(guard) => guard,
        GuardResult::Busy => return Err(PreviewError::Unavailable.into()),
        GuardResult::Changed => return Err(PreviewError::Changed.into()),
    };
    ensure!(
        stamp(&fs::fstat(guard.file())?) == scan::exact_stamp(&expected),
        PreviewError::Changed
    );
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    let result = match kind {
        CleanupPreviewKind::Lyrics => {
            let mut bytes = Vec::new();
            guard
                .file()
                .take(LYRICS_PREVIEW_BYTES + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= LYRICS_PREVIEW_BYTES,
                PreviewError::Unavailable
            );
            lyrics::preview_text(&bytes, extension)
                .map(|text| CleanupPreview::Lyrics { text })
                .map_err(|_| PreviewError::Unavailable.into())
        }
        CleanupPreviewKind::Cover => {
            let mut bytes = Vec::new();
            guard
                .file()
                .take(COVER_PREVIEW_BYTES + 1)
                .read_to_end(&mut bytes)?;
            cover_preview(bytes, extension)
        }
        CleanupPreviewKind::EmbeddedLyrics => Ok(CleanupPreview::EmbeddedLyrics),
        CleanupPreviewKind::Symlink => unreachable!("symlink previews use link metadata"),
    };
    ensure!(guard.recheck()?, PreviewError::Changed);
    verify_visible_stamp(root, path, &expected)?;
    result
}

fn cover_preview(bytes: Vec<u8>, extension: &str) -> Result<CleanupPreview> {
    ensure!(
        image_quality::pixels(&bytes, extension)?.is_some(),
        PreviewError::Unavailable
    );
    let format = image::guess_format(&bytes)?;
    let (mime, bytes) = if format == image::ImageFormat::Tiff {
        let image = image::load_from_memory_with_format(&bytes, format)?.thumbnail(1024, 1024);
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png)?;
        ("image/png", png.into_inner())
    } else {
        (format.to_mime_type(), bytes)
    };
    Ok(CleanupPreview::Cover {
        mime: mime.into(),
        data: STANDARD.encode(bytes),
    })
}
