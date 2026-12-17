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
        discovery,
        filesystem::{self, FileIdentity},
    },
};

use super::{
    Application, Operation, albums::AssemblyReplacement, diagnostics::error_message, queue,
    root_key,
};

#[derive(Debug)]
pub(super) struct ResolvedInput {
    pub path: String,
    pub identity: FileIdentity,
}

pub(super) fn freeze_manual_input(
    scan: &discovery::ScanRoot,
    path: String,
) -> Result<(String, String, Option<String>), discovery::WalkError> {
    let evidence = (|| {
        let discovery::ScanPath::Audio(stamp) = scan.exact(&path)? else {
            return Err(discovery::ReadChanged.into());
        };
        let identity = stamp.physical_identity();
        let version = identity
            .ends_with(":-")
            .then(|| serde_json::to_string(stamp.file_identity()))
            .transpose()?;
        anyhow::Ok((identity, version))
    })();
    match evidence {
        Ok((identity, version)) => Ok((path, identity, version)),
        Err(error) => Err(discovery::WalkError::new(path, error)),
    }
}

/// A read must describe the same audio and sidecar versions on both sides of
/// the parse. The inventory CAS separately fences concurrent database updates.
pub(super) fn verified_read<T>(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    read: impl FnOnce(&discovery::FileObservation) -> Result<T>,
) -> Result<(T, discovery::FileObservation)> {
    let before = discovery::observe_file(root, path, expected)?;
    let read = read(&before);
    let after = discovery::observe_file(root, path, expected)?;
    ensure!(before == after, discovery::ReadChanged);
    Ok((read?, after))
}

impl Application {
    pub(super) async fn reconcile_terminal_file_intent(
        &self,
        id: &str,
        path: String,
        payload: &str,
    ) -> Result<()> {
        queue::check_shutdown()?;
        let Some(job) = self
            .store
            .snapshot(id)
            .await?
            .filter(|job| job.status.is_terminal())
        else {
            return Ok(());
        };
        if self.store.file_intent(id, &path).await?.as_deref() != Some(payload) {
            return Ok(());
        }
        let operation = Operation::restore(job.kind, payload)?;
        if let Operation::Links { album_links } = operation {
            return self
                .repair_link_intent(&job, &path, payload, *album_links)
                .await;
        }
        queue::check_shutdown()?;
        self.apply(&job, path, operation).await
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

    pub(super) async fn observe_archive_replacement(
        &self,
        job: &str,
        item: &JobItem,
        source: &str,
        replacement: &AssemblyReplacement,
    ) -> Result<(filesystem::FileObservation, InventoryObservation)> {
        let key = self.inventory_root_key()?;
        let bound = self.store.job_inventory_input(job, &item.path).await?;
        let belongs_to_input =
            |row: &FileVersion| bound.as_ref().is_none_or(|input| input.file.id == row.id);
        let destination = self.store.inventory_path(key, &item.actual_path).await?;
        let moved = source != item.actual_path;
        let prior = if moved {
            self.store.inventory_path(key, source).await?
        } else {
            destination.clone()
        };
        let root = self.root.clone();
        let target = item.actual_path.clone();
        let proof = replacement.clone();
        let (output, media, observed) =
            spawn_blocking(move || proof.observe(&root, &target)).await??;
        let discovery::FileObservation {
            identity, version, ..
        } = observed;
        let change = if destination
            .as_ref()
            .is_some_and(|row| row.identity == identity && belongs_to_input(row))
        {
            // The archive mapping or a retained link repair already published the exchange.
            ObservationChange::Read {
                identity,
                version,
                media,
            }
        } else {
            let before = &replacement.source;
            let prior = prior
                .filter(|row| {
                    belongs_to_input(row)
                        && row.identity == before.identity
                        && (!before.identity.ends_with(":-") || row.version == before.version)
                })
                .context("The inventory no longer identifies the original archive input")?;
            if moved {
                ObservationChange::MoveAndWrite {
                    source: source.to_owned(),
                    prior,
                    identity,
                    version,
                    media,
                }
            } else {
                ObservationChange::Write {
                    identity,
                    version,
                    media,
                }
            }
        };
        Ok((
            output,
            InventoryObservation {
                path: item.actual_path.clone(),
                expected: destination,
                change,
            },
        ))
    }

    pub(super) async fn complete_moved_input(
        &self,
        job: &str,
        item: &JobItem,
        source: &str,
        (expected, replacement): (&FileIdentity, Option<&AssemblyReplacement>),
        version: Option<&str>,
        retain_intent: bool,
    ) -> Result<()> {
        if let Some(replacement) = replacement {
            let (output, observation) = self
                .observe_archive_replacement(job, item, source, replacement)
                .await?;
            return self
                .store
                .complete_inventory_assembly(
                    job,
                    item,
                    (source, &replacement.original, &output),
                    &observation,
                    retain_intent,
                    None,
                )
                .await;
        }
        let moved = !item.actual_path.is_empty() && item.actual_path != source;
        let key = root_key(&self.root)?;
        let (verified, observation, verification_error) = if !item.actual_path.is_empty() {
            let (prior, source_cache) = if moved {
                self.store.inventory_read(&key, source).await?
            } else {
                (None, None)
            };
            let (destination, destination_cache) =
                self.store.inventory_read(&key, &item.actual_path).await?;
            let cached = source_cache.or(destination_cache);
            let root = self.root.clone();
            let target = item.actual_path.clone();
            let identity = expected.clone();
            let (read, verification_error) = spawn_blocking(move || {
                let read = discovery::read_cached(&root, &target, &identity, cached.as_ref());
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
        if self.store.root_key(&job.id).await?.as_deref() != Some(key.as_str()) {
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
            if job.origin.is_some() && !self.source_path_owned(job, &current.path).await? {
                return Ok(Err(verification_issue(
                    "The file moved outside this folder automation's scope",
                )));
            }
            let pending_import = imported
                && self
                    .store
                    .source_version(&job.id, original_path)
                    .await?
                    .as_deref()
                    == Some("");
            let root = self.root.clone();
            let resolved = spawn_blocking(move || {
                let mut settled = None;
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
                    // A birth-backed identity still names the selected file after
                    // a tag or lyric edit. Its current version is read by the job.
                    let version_required = current.file.identity.ends_with(":-");
                    if version_required || pending_import {
                        let observed = scan.observe(&current.path, &stamp)?;
                        if version_required {
                            ensure!(
                                observed.version == current.file.version
                                    && (!imported
                                        || observed.identity != input.file.identity
                                        || observed.version == input.file.version),
                                "The recorded file or its lyrics changed since it was observed"
                            );
                        }
                        if pending_import {
                            settled = Some(observed.version);
                        }
                    }
                    Ok::<_, anyhow::Error>(stamp.file_identity().clone())
                })()
                .with_context(|| format!("Verify selected file {:?}", current.path))?;
                anyhow::Ok((
                    ResolvedInput {
                        path: current.path,
                        identity,
                    },
                    settled,
                ))
            })
            .await?;
            return match resolved {
                Ok((input, settled)) => {
                    if let Some(version) = settled {
                        super::queue::check_cancelled()?;
                        self.store
                            .settle_source_claim(job, &key, original_path, &version)
                            .await?;
                    }
                    Ok(Ok(input))
                }
                Err(error)
                    if job.kind != JobKind::ArchiveMusic
                        && error.is::<discovery::ReadChanged>() =>
                {
                    Err(error)
                }
                Err(error) if super::sources::source_read_busy(&error) => {
                    Err(super::queue::Deferred::busy_path(original_path))
                }
                Err(error) => Ok(Err(verification_issue(error_message(&error)))),
            };
        }
        if imported {
            return Ok(Err(verification_issue(
                "This imported file has no saved library identity",
            )));
        }
        let path = original_path.to_owned();
        let frozen = if job.origin.is_none() || job.kind == JobKind::ArchiveMusic {
            self.store.frozen_file(&job.id, &path).await?
        } else {
            None
        };
        if job.origin.is_none() || frozen.is_some() {
            let Some((identity, version)) = frozen else {
                return Ok(Err(verification_issue(
                    "This file has no saved identity from the original directory scan",
                )));
            };
            let root = self.root.clone();
            let resolved = spawn_blocking(move || -> Result<ResolvedInput> {
                let scan = discovery::ScanRoot::open(&root)?;
                let discovery::ScanPath::Audio(stamp) = scan.exact(&path)? else {
                    anyhow::bail!("No regular audio file is present at the original path");
                };
                ensure!(
                    stamp.physical_identity() == identity,
                    "A different file is present at this path"
                );
                if identity.ends_with(":-") {
                    let actual = serde_json::to_string(stamp.file_identity())?;
                    ensure!(
                        version.as_deref() == Some(actual.as_str()),
                        "The file changed since the original directory scan"
                    );
                }
                Ok(ResolvedInput {
                    path,
                    identity: stamp.file_identity().clone(),
                })
            })
            .await?;
            return match resolved {
                Err(error)
                    if job.kind != JobKind::ArchiveMusic
                        && error.is::<discovery::ReadChanged>() =>
                {
                    Err(error)
                }
                Err(error) if super::sources::source_read_busy(&error) => {
                    Err(super::queue::Deferred::busy_path(original_path))
                }
                other => Ok(other.map_err(|error| verification_issue(error_message(&error)))),
            };
        }
        let root = self.root.clone();
        let owned_path = path.clone();
        let observed =
            spawn_blocking(move || super::sources::observe_source_file(&root, &owned_path)).await?;
        let (version, observed) = match observed {
            Ok(value) => value,
            Err(error)
                if job.kind != JobKind::ArchiveMusic && error.is::<discovery::ReadChanged>() =>
            {
                return Err(error);
            }
            Err(error) if super::sources::source_read_busy(&error) => {
                return Err(super::queue::Deferred::busy_path(original_path));
            }
            Err(error) => return Ok(Err(verification_issue(error_message(&error)))),
        };
        let claimed = self
            .verify_source_claim(job, &path, &version, &observed)
            .await?
            .unwrap_or_default();
        if !claimed {
            return Ok(Err(verification_issue(
                "The file could not be verified against this folder automation's original input",
            )));
        }
        Ok(Ok(ResolvedInput {
            path,
            identity: observed.identity,
        }))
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
        let scan = discovery::ScanRoot::open(&root)?;
        let input = freeze_manual_input(&scan, original.into()).unwrap();
        store
            .freeze_manual_inputs(&consumer.id, &key, &[input])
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
        let mut writer = queued(JobKind::ArchiveMusic, String::new())?;
        writer.archive_music = Some(serde_json::from_value(serde_json::json!({
            "tracks":{"filename_template":"{title}"}
        }))?);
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
        assert!(
            store
                .cancel_confirmed(&consumer.id, &Default::default())
                .await?
                .is_some()
        );

        fs::write(root.join(original), b"unrelated file")?;
        let app = Application::start(root, store, Providers::new()?);
        let resolved = app.resolve_job_path(&consumer, original).await?.unwrap();
        assert_eq!(resolved.path, current);
        assert_eq!(resolved.identity, expected);
        Ok(())
    }
}
