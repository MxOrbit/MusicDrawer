use std::path::Path;

use anyhow::{Context, Result, ensure};
use tokio::task::spawn_blocking;

use crate::{
    domain::{
        diagnostics::{FileError, FileErrorStage},
        inventory::{FileVersion, InventoryObservation, ObservationChange, Publish},
        jobs::{Job, JobItem, JobKind},
        media::Media,
    },
    infrastructure::{
        audio, discovery,
        filesystem::{self, FileIdentity},
        monitor,
    },
};

use super::{Application, Operation, diagnostics::error_message, root_key};

#[derive(Debug)]
pub(super) struct ResolvedInput {
    pub path: String,
    pub identity: FileIdentity,
}

/// A read must describe the same audio and sidecar versions on both sides of
/// the parse. The inventory CAS separately fences concurrent database updates.
pub(super) fn verified_read<T>(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    read: impl FnOnce() -> Result<T>,
) -> Result<(T, discovery::FileObservation)> {
    let before = discovery::observe_file(root, path, expected)?;
    let read = read()?;
    let after = discovery::observe_file(root, path, expected)?;
    anyhow::ensure!(
        before.identity == after.identity && before.version == after.version,
        "file or sidecar changed during read"
    );
    Ok((read, after))
}

impl Application {
    pub(super) async fn reconcile_terminal_file_intent(
        &self,
        job: &Job,
        path: String,
        payload: &str,
    ) -> Result<()> {
        anyhow::ensure!(job.status.is_terminal(), "expected a terminal file repair");
        let operation = Operation::restore(job.kind, payload)?;
        self.apply(job, path, operation).await
    }
    pub(super) async fn register_file_read(
        &self,
        job_id: &str,
        original: &str,
        path: &str,
        expected: Option<FileVersion>,
        observed: discovery::FileObservation,
        media: Media,
    ) -> Result<Publish> {
        let _writer = self.mutation.lock().await;
        let key = root_key(&self.root)?;
        if self.store.inventory_path_pending(&key, path).await? {
            return Ok(Publish::Stale);
        }
        let root = self.root.clone();
        let name = path.to_owned();
        let verified = spawn_blocking(move || {
            let scan = discovery::ScanRoot::open(&root)?;
            let discovery::ScanPath::Audio(stamp) = scan.exact(&name)? else {
                anyhow::bail!("read path is no longer an audio file");
            };
            scan.observe(&name, &stamp)
        })
        .await?;
        if verified.as_ref().ok() != Some(&observed) {
            return Ok(Publish::Stale);
        }
        self.store
            .observe_job_file(
                &key,
                job_id,
                original,
                &InventoryObservation {
                    path: path.to_owned(),
                    expected,
                    change: ObservationChange::Read {
                        identity: observed.identity,
                        version: observed.version,
                        media,
                    },
                },
            )
            .await
    }

    pub(super) async fn record_unreadable_input(
        &self,
        job: &str,
        original: &str,
        before: Option<FileVersion>,
        item: JobItem,
    ) -> Result<()> {
        let mut file_id = None;
        if let Some(before) = before {
            let _writer = self.mutation.lock().await;
            let key = root_key(&self.root)?;
            if self
                .store
                .inventory_path_pending(&key, &item.actual_path)
                .await?
            {
                return self.put_observed_item(job, original, None, item).await;
            }
            let root = self.root.clone();
            let path = item.actual_path.clone();
            let observed = spawn_blocking(move || -> Result<_> {
                let scan = discovery::ScanRoot::open(&root)?;
                Ok(match scan.exact(&path)? {
                    discovery::ScanPath::Audio(stamp) => Some(stamp.physical_identity()),
                    _ => None,
                })
            })
            .await?
            .ok()
            .flatten();
            if observed.as_ref() == Some(&before.identity)
                && let Publish::Applied { file_id: id, .. } = self
                    .store
                    .observe_file(
                        &key,
                        &InventoryObservation {
                            path: item.actual_path.clone(),
                            expected: Some(before),
                            change: ObservationChange::Unreadable { identity: observed },
                        },
                    )
                    .await?
            {
                file_id = id;
            }
        }
        self.put_observed_item(job, original, file_id.as_deref(), item)
            .await
    }

    pub(super) async fn put_input_item(
        &self,
        job: &str,
        original: &str,
        item: JobItem,
    ) -> Result<()> {
        self.put_observed_item(job, original, None, item).await
    }

    pub(super) async fn put_observed_item(
        &self,
        job: &str,
        original: &str,
        file_id: Option<&str>,
        mut item: JobItem,
    ) -> Result<()> {
        item.path = original.to_owned();
        self.store.put_file_item(job, file_id, &item).await
    }

    pub(super) async fn complete_moved_input(
        &self,
        job: &str,
        item: &JobItem,
        source: &str,
        expected: &FileIdentity,
        version: Option<&str>,
        retain_intent: bool,
    ) -> Result<()> {
        let moved = !item.actual_path.is_empty() && item.actual_path != source;
        let key = root_key(&self.root)?;
        let (verified, observation, verification_error) = if !item.actual_path.is_empty() {
            let prior = if moved {
                self.store.inventory_path(&key, source).await?
            } else {
                None
            };
            let destination = self.store.inventory_path(&key, &item.actual_path).await?;
            let root = self.root.clone();
            let target = item.actual_path.clone();
            let identity = expected.clone();
            let (read, verification_error) = spawn_blocking(move || {
                let read = verified_read(&root, &target, &identity, || audio::read(&root, &target));
                let verification_error = if read.is_ok() {
                    None
                } else {
                    filesystem::identity(&root, &target)
                        .and_then(|actual| {
                            ensure!(
                                actual == identity,
                                "The destination no longer identifies the moved file"
                            );
                            Ok(())
                        })
                        .with_context(|| format!("Verify move at {target:?}"))
                        .err()
                };
                (read, verification_error)
            })
            .await?;
            let verified = verification_error.is_none();
            let media_and_observation = match read {
                Ok(value) => Some(value),
                Err(error) if moved && verified => {
                    return Err(error.context("read verified move output"));
                }
                Err(_) => None,
            };
            let observation = media_and_observation.and_then(|(media, observed)| {
                let change =
                    if let Some(prior) = prior.filter(|row| row.identity == observed.identity) {
                        ObservationChange::Move {
                            source: source.to_owned(),
                            prior,
                            identity: observed.identity,
                            version: observed.version,
                            media,
                        }
                    } else if destination
                        .as_ref()
                        .is_some_and(|row| row.identity == observed.identity)
                    {
                        // A retained link intent may already have published this move.
                        ObservationChange::Read {
                            identity: observed.identity,
                            version: observed.version,
                            media,
                        }
                    } else {
                        return None;
                    };
                Some(InventoryObservation {
                    path: item.actual_path.clone(),
                    expected: destination,
                    change,
                })
            });
            (verified, observation, verification_error)
        } else {
            (false, None, None)
        };
        let mut unverified;
        let item = if moved && !verified {
            unverified = item.clone();
            unverified.actual_path.clear();
            if !retain_intent {
                unverified.status = crate::domain::jobs::ItemStatus::Failed;
                unverified.reason = Some("source_file_changed".into());
            }
            if let Some(error) = verification_error {
                let detail = error_message(&error);
                tracing::warn!(%job, path=%item.path, target=%item.actual_path, stage="verify", %detail, "could not verify the moved file");
                unverified = unverified.with_file_error(FileErrorStage::Verify, detail);
            }
            &unverified
        } else {
            item
        };
        match (verified, retain_intent) {
            (true, _) => {
                self.store
                    .complete_inventory_move(
                        job,
                        item,
                        (source, expected),
                        version,
                        observation.as_ref(),
                        retain_intent,
                    )
                    .await
            }
            (false, true) => {
                self.store
                    .put_item_observed_retaining_intent(job, item, version.filter(|_| !moved))
                    .await
            }
            (false, false) => {
                self.store
                    .complete_intent_observed(job, item, version.filter(|_| !moved))
                    .await
            }
        }
    }

    /// Resolve the saved target when this file is ready to run.
    pub(super) async fn resolve_job_path(
        &self,
        job: &Job,
        original_path: &str,
    ) -> Result<Result<ResolvedInput, FileError>> {
        let key = root_key(&self.root)?;
        if self
            .store
            .root_key(&job.id)
            .await?
            .is_some_and(|saved| saved != key)
        {
            return Ok(Err(verification_issue("The job's music root changed")));
        }
        let imported = job.origin.is_some() && self.store.is_imported_run(&job.id).await?;
        if let Some(input) = self
            .store
            .job_inventory_input(&job.id, original_path)
            .await?
        {
            let Some(current) = self.store.inventory_input(&key, &input.file.id).await? else {
                return Ok(Err(verification_issue(
                    "The original file is no longer active in the music library",
                )));
            };
            if imported && !self.source_path_owned(job, &current.path).await? {
                return Ok(Err(verification_issue(
                    "The file moved outside this folder automation's scope",
                )));
            }
            let root = self.root.clone();
            let resolved = spawn_blocking(move || {
                let identity = (|| {
                    use discovery::ScanPath;
                    let scan = discovery::ScanRoot::open(&root)?;
                    let ScanPath::Audio(stamp) = scan.exact(&current.path)? else {
                        anyhow::bail!("No regular audio file is present at the recorded path");
                    };
                    ensure!(
                        stamp.physical_identity() == current.file.identity,
                        "A different file is present at this path"
                    );
                    let identity = filesystem::identity(&root, &current.path)?;
                    let observed = discovery::observe_file(&root, &current.path, &identity)?;
                    ensure!(
                        observed.identity == current.file.identity,
                        "The audio file changed while it was being verified"
                    );
                    if observed.identity.ends_with(":-") {
                        ensure!(
                            observed.version == current.file.version
                                && (!imported
                                    || observed.identity != input.file.identity
                                    || observed.version == input.file.version),
                            "The recorded file or its lyrics changed since it was observed"
                        );
                    }
                    Ok::<_, anyhow::Error>(identity)
                })()
                .with_context(|| format!("Verify selected file {:?}", current.path))?;
                Ok(ResolvedInput {
                    path: current.path,
                    identity,
                })
            })
            .await?;
            return Ok(resolved.map_err(|error| verification_issue(error_message(&error))));
        }
        if imported {
            return Ok(Err(verification_issue(
                "This imported file has no saved library identity",
            )));
        }
        let path = original_path.to_owned();
        let has_claim =
            job.origin.is_some() && self.store.source_version(&job.id, &path).await?.is_some();
        if !has_claim {
            if job.origin.is_some() && job.kind != JobKind::ArchiveAlbums {
                return Ok(Err(verification_issue(
                    "This file was not recorded for the folder automation",
                )));
            }
            let root = self.root.clone();
            let resolved = spawn_blocking(move || {
                filesystem::identity(&root, &path).map(|identity| ResolvedInput { path, identity })
            })
            .await?;
            return Ok(resolved.map_err(|error| verification_issue(error_message(&error))));
        }
        let root = self.root.clone();
        let owned_path = path.clone();
        let observed = spawn_blocking(move || {
            let observed = filesystem::observe_identity(&root, &owned_path)?;
            let (version, identity) = monitor::fingerprint(&root, &owned_path)?;
            ensure!(
                observed.identity == identity,
                "Audio changed while verifying the file and its lyrics"
            );
            Ok::<_, anyhow::Error>((observed, version))
        })
        .await?;
        let (observed, version) = match observed {
            Ok(value) => value,
            Err(error) => return Ok(Err(verification_issue(error_message(&error)))),
        };
        if self
            .source_observation_matches(job, &path, &version)
            .await?
        {
            let saved = self
                .store
                .bind_file_observation(&job.id, &path, &observed)
                .await?;
            return Ok(saved
                .filter(|saved| {
                    saved.identity.same_file(&observed.identity)
                        && saved
                            .birth
                            .is_none_or(|birth| observed.birth == Some(birth))
                })
                .map(|_| ResolvedInput {
                    path,
                    identity: observed.identity,
                })
                .ok_or_else(|| {
                    verification_issue("A different file now occupies this watched path")
                }));
        }
        if let Some(Some(saved)) = self.store.bound_file_observation(&job.id, &path).await?
            && saved.birth.is_some()
        {
            let identity = self
                .retry_source_tag_observation(job, &path, &path, &saved)
                .await?;
            if let Some(identity) = identity {
                return Ok(Ok(ResolvedInput { path, identity }));
            }
        }
        Ok(Err(verification_issue(
            "The file or its lyrics changed after the folder automation found it",
        )))
    }
}

fn verification_issue(message: impl Into<String>) -> FileError {
    FileError {
        stage: FileErrorStage::Verify,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        domain::jobs::{ItemStatus, JobStatus},
        infrastructure::{providers::Providers, storage::Store},
    };

    use super::{super::queued, *};

    #[tokio::test]
    async fn a_pending_path_follows_the_inventory_after_move_history_expires() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let key = root_key(&root)?;
        let store = Store::connect("sqlite::memory:").await?;
        let original = "original.wav";
        let current = "current.wav";
        fs::write(root.join(original), b"original audio")?;

        let consumer = queued(JobKind::Tag, String::new())?;
        store.create_scoped(&consumer, &key).await?;
        store
            .freeze_file_inputs(&consumer.id, &key, &[(original.into(), None)])
            .await?;
        store.seal_job_inputs(&consumer.id).await?;

        let expected = filesystem::identity(&root, original)?;
        let observed = discovery::observe_file(&root, original, &expected)?;
        store
            .observe_file(
                &key,
                &InventoryObservation {
                    path: original.into(),
                    expected: None,
                    change: ObservationChange::Read {
                        identity: observed.identity,
                        version: observed.version,
                        media: Media::default(),
                    },
                },
            )
            .await?;
        let prior = store.inventory_path(&key, original).await?.unwrap();
        let writer = queued(JobKind::Rename, String::new())?;
        store.create_scoped(&writer, &key).await?;
        fs::rename(root.join(original), root.join(current))?;
        let moved = discovery::observe_file(&root, current, &expected)?;
        store
            .complete_inventory_move(
                &writer.id,
                &JobItem {
                    actual_path: current.into(),
                    status: ItemStatus::Updated,
                    reason: None,
                    ..JobItem::failed(original.into(), "unused")
                },
                (original, &expected),
                Some(&moved.version),
                Some(&InventoryObservation {
                    path: current.into(),
                    expected: None,
                    change: ObservationChange::Move {
                        source: original.into(),
                        prior,
                        identity: moved.identity,
                        version: moved.version.clone(),
                        media: Media::default(),
                    },
                }),
                false,
            )
            .await?;
        store
            .set_status(&writer.id, JobStatus::Completed, None)
            .await?;
        assert_eq!(store.prune_job_history(i64::MAX, 1).await?, 1);
        assert!(store.snapshot(&writer.id).await?.is_none());
        assert!(store.request_cancel(&consumer.id).await?);

        fs::write(root.join(original), b"unrelated file")?;
        let app = Application::start(root, store, Providers::new()?);
        let resolved = app.resolve_job_path(&consumer, original).await?.unwrap();
        assert_eq!(resolved.path, current);
        assert_eq!(resolved.identity, expected);
        Ok(())
    }
}
