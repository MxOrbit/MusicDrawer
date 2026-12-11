use std::path::Path;

use anyhow::Result;
use tokio::task::spawn_blocking;

use crate::{
    domain::{
        inventory::{FileVersion, InventoryObservation, ObservationChange, Publish},
        jobs::{Job, JobItem, JobKind},
        media::Media,
    },
    infrastructure::{
        audio, discovery,
        filesystem::{self, FileIdentity, FileObservation},
        monitor,
        storage::Store,
    },
};

use super::{Application, Operation, root_key};

const MAX_MOVE_HOPS: usize = 64;

#[derive(Debug)]
pub(super) struct ResolvedInput {
    pub path: String,
    pub identity: FileIdentity,
}

enum InputLocation {
    Resolved(ResolvedInput),
    Changed(String, FileObservation),
    Unknown,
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
        let (verified, observation) = if !item.actual_path.is_empty() {
            let prior = if moved {
                self.store.inventory_path(&key, source).await?
            } else {
                None
            };
            let destination = self.store.inventory_path(&key, &item.actual_path).await?;
            let root = self.root.clone();
            let target = item.actual_path.clone();
            let identity = expected.clone();
            let read = spawn_blocking(move || {
                let read = verified_read(&root, &target, &identity, || audio::read(&root, &target));
                let verified = read.is_ok()
                    || filesystem::identity(&root, &target).ok().as_ref() == Some(&identity);
                (verified, read)
            })
            .await?;
            let media_and_observation = match read.1 {
                Ok(value) => Some(value),
                Err(error) if moved && read.0 => {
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
            (read.0, observation)
        } else {
            (false, None)
        };
        let mut unverified;
        let item = if moved && !verified {
            unverified = item.clone();
            unverified.actual_path.clear();
            if !retain_intent {
                unverified.status = crate::domain::jobs::ItemStatus::Failed;
                unverified.reason = Some("source_file_changed".into());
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

    /// Resolve a frozen file ID to its current verified path, or follow
    /// physical receipts for inputs captured by directory and automation runs.
    pub(super) async fn resolve_job_path(
        &self,
        job: &Job,
        original_path: &str,
        retry: bool,
    ) -> Result<Option<ResolvedInput>> {
        let key = root_key(&self.root)?;
        if self
            .store
            .root_key(&job.id)
            .await?
            .is_some_and(|saved| saved != key)
        {
            return Ok(None);
        }
        let imported = job.origin.is_some() && self.store.is_imported_run(&job.id).await?;
        if let Some(input) = self
            .store
            .job_inventory_input(&job.id, original_path)
            .await?
        {
            let Some(current) = self.store.inventory_input(&key, &input.file.id).await? else {
                return Ok(None);
            };
            if imported && !self.source_path_owned(job, &current.path).await? {
                return Ok(None);
            }
            let root = self.root.clone();
            return spawn_blocking(move || {
                use discovery::ScanPath;
                let scan = discovery::ScanRoot::open(&root).ok()?;
                let ScanPath::Audio(stamp) = scan.exact(&current.path).ok()? else {
                    return None;
                };
                if stamp.physical_identity() != current.file.identity {
                    return None;
                }
                let identity = filesystem::identity(&root, &current.path).ok()?;
                let observed = discovery::observe_file(&root, &current.path, &identity).ok()?;
                if observed.identity != current.file.identity
                    || (observed.identity.ends_with(":-")
                        && (observed.version != current.file.version
                            || (imported
                                && observed.identity == input.file.identity
                                && observed.version != input.file.version)))
                {
                    return None;
                }
                Some(ResolvedInput {
                    path: current.path,
                    identity,
                })
            })
            .await
            .map_err(Into::into);
        }
        if imported {
            return Ok(None);
        }
        let (candidate, expected) =
            match resolve_input(&self.store, &self.root, &key, job, original_path).await? {
                InputLocation::Resolved(input) => return Ok(Some(input)),
                InputLocation::Changed(candidate, expected) => (candidate, expected),
                InputLocation::Unknown => return Ok(None),
            };
        if job.origin.is_some() && candidate == original_path {
            let root = self.root.clone();
            let path = candidate.clone();
            if let Ok((version, identity)) =
                spawn_blocking(move || monitor::fingerprint(&root, &path)).await?
                && self
                    .source_observation_matches(job, original_path, &version)
                    .await?
            {
                return Ok(Some(ResolvedInput {
                    path: candidate,
                    identity,
                }));
            }
        }
        if retry && job.kind == JobKind::Tag && expected.birth.is_some() {
            let identity = if job.origin.is_some() {
                self.retry_source_tag_observation(job, original_path, &candidate, &expected)
                    .await?
            } else {
                let root = self.root.clone();
                let path = candidate.clone();
                spawn_blocking(move || {
                    filesystem::observe_identity(&root, &path)
                        .ok()
                        .filter(|observed| {
                            expected.birth == observed.birth
                                && expected.identity.inode_key() == observed.identity.inode_key()
                        })
                        .map(|observed| observed.identity)
                })
                .await?
            };
            return Ok(identity.map(|identity| ResolvedInput {
                path: candidate,
                identity,
            }));
        }
        Ok(None)
    }
}

async fn resolve_input(
    store: &Store,
    root: &Path,
    root_key: &str,
    job: &Job,
    original_path: &str,
) -> Result<InputLocation> {
    let mut expected = match store.bound_file_observation(&job.id, original_path).await? {
        Some(Some(expected)) => expected,
        Some(None) => return Ok(InputLocation::Unknown),
        None => {
            let Some(observed) = capture_input(store, root, root_key, job, original_path).await?
            else {
                return Ok(InputLocation::Unknown);
            };
            observed
        }
    };
    let mut path = original_path.to_owned();
    let mut visited = Vec::new();
    for _ in 0..=MAX_MOVE_HOPS {
        let edge = (path.clone(), expected.identity.clone());
        if visited.contains(&edge) {
            break;
        }
        visited.push(edge);
        let candidate_root = root.to_owned();
        let candidate_path = path.clone();
        let observed = spawn_blocking(move || {
            filesystem::observe_identity(&candidate_root, &candidate_path).ok()
        })
        .await?;
        if let Some(observed) = observed
            && observed.identity == expected.identity
            && expected
                .birth
                .is_none_or(|birth| observed.birth == Some(birth))
        {
            return Ok(InputLocation::Resolved(ResolvedInput {
                path,
                identity: observed.identity,
            }));
        }
        let Some((next, replacement)) = store
            .file_transition(root_key, &path, &expected.identity)
            .await?
        else {
            return Ok(InputLocation::Changed(path, expected));
        };
        if let Some(replacement) = replacement {
            expected = replacement;
        }
        path = next;
    }
    Ok(InputLocation::Unknown)
}

async fn capture_input(
    store: &Store,
    root: &Path,
    root_key: &str,
    job: &Job,
    path: &str,
) -> Result<Option<FileObservation>> {
    let claim = if job.origin.is_some() {
        let Some(version) = store.source_version(&job.id, path).await? else {
            return Ok(None);
        };
        Some(version)
    } else {
        None
    };
    let owned_root = root.to_owned();
    let owned_path = path.to_owned();
    let has_claim = claim.is_some();
    let observed = spawn_blocking(move || {
        let observed = filesystem::observe_identity(&owned_root, &owned_path).ok()?;
        let version = if has_claim {
            let (current, identity) = monitor::fingerprint(&owned_root, &owned_path).ok()?;
            if identity != observed.identity {
                return None;
            }
            Some(current)
        } else {
            None
        };
        Some((observed, version))
    })
    .await?;
    if let Some((observed, current)) = observed {
        match (&claim, current) {
            (None, _) => return store.bind_file_observation(&job.id, path, &observed).await,
            (Some(expected), Some(current))
                if current == *expected
                    || store
                        .source_transition_matches(root_key, path, expected, &current)
                        .await? =>
            {
                return store.bind_file_observation(&job.id, path, &observed).await;
            }
            _ => {}
        }
    }
    let Some(version) = claim else {
        return Ok(None);
    };
    let Some(identity) = store
        .moved_identity_for_version(root_key, path, &version)
        .await?
    else {
        return Ok(None);
    };
    let receipt = FileObservation {
        identity,
        birth: None,
    };
    store.bind_file_observation(&job.id, path, &receipt).await
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::domain::jobs::ItemStatus;

    use super::{super::queued, *};

    fn updated(original: &str, actual: &str) -> JobItem {
        let mut item = JobItem::failed(original.into(), "unused");
        item.status = ItemStatus::Updated;
        item.reason = None;
        item.actual_path = actual.into();
        item
    }

    #[tokio::test]
    async fn follows_moves_and_verified_replacement_after_reopen() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = &scratch.path().canonicalize()?.join("music");
        fs::create_dir(root)?;
        let url = format!("sqlite://{}", scratch.path().join("jobs.db").display());
        let key = root_key(root)?;
        let store = Store::connect(&url).await?;
        let first = "first.wav";
        let second = "second.wav";
        let last = "last.wav";
        let missing = "missing.wav";
        fs::write(root.join(first), b"original audio")?;
        let old = filesystem::observe_identity(root, first)?;
        let consumer = queued(JobKind::Rename, String::new())?;
        store.create_scoped(&consumer, &key).await?;
        store
            .freeze_file_inputs(
                &consumer.id,
                &[(first.into(), Some(old.clone())), (missing.into(), None)],
            )
            .await?;
        store.seal_job_inputs(&consumer.id).await?;
        let writer = queued(JobKind::Rename, String::new())?;
        store.create_scoped(&writer, &key).await?;
        fs::rename(root.join(first), root.join(second))?;
        store
            .complete_inventory_move(
                &writer.id,
                &updated(first, second),
                (first, &old.identity),
                None,
                None,
                false,
            )
            .await?;

        fs::write(root.join("edited.wav"), b"tag replacement")?;
        fs::rename(root.join("edited.wav"), root.join(second))?;
        let replacement = filesystem::observe_identity(root, second)?;
        assert_ne!(replacement.identity, old.identity);
        store
            .complete_intent_observed_replacement(
                &writer.id,
                &updated(first, second),
                None,
                second,
                &old.identity,
                &replacement,
            )
            .await?;
        fs::rename(root.join(second), root.join(last))?;
        store
            .save_intent(&writer.id, first, "finish logical input")
            .await?;
        store
            .save_intent(&writer.id, second, "separate input")
            .await?;
        store
            .complete_inventory_move(
                &writer.id,
                &updated(first, last),
                (second, &replacement.identity),
                None,
                None,
                false,
            )
            .await?;
        assert_eq!(store.file_intent(&writer.id, first).await?, None);
        assert_eq!(
            store.file_intent(&writer.id, second).await?.as_deref(),
            Some("separate input")
        );
        assert_eq!(
            store.items(&writer.id, 0, 2, None).await?,
            [updated(first, last)]
        );

        fs::write(root.join(first), b"foreign first")?;
        fs::write(root.join(missing), b"arrived after submission")?;
        let reopened = Store::connect(&url).await?;
        match resolve_input(&reopened, root, &key, &consumer, first).await? {
            InputLocation::Resolved(input) => {
                assert_eq!(input.path, last);
                assert_eq!(input.identity, replacement.identity);
            }
            _ => panic!("expected the verified chain to reach the replacement"),
        }
        assert!(matches!(
            resolve_input(&reopened, root, &key, &consumer, missing).await?,
            InputLocation::Unknown
        ));
        fs::rename(root.join(last), root.join("detached.wav"))?;
        fs::write(root.join(last), b"foreign last")?;
        assert!(
            matches!(resolve_input(&reopened, root, &key, &consumer, first).await?, InputLocation::Changed(path, _) if path == last)
        );
        assert_eq!(fs::read(root.join(first))?, b"foreign first");
        Ok(())
    }

    #[tokio::test]
    async fn discovered_path_binds_on_first_observation() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let key = root_key(&root)?;
        let store = Store::connect("sqlite::memory:").await?;
        let job = queued(JobKind::Tag, String::new())?;
        let path = "track.wav";
        store.create_scoped(&job, &key).await?;
        fs::write(root.join(path), b"audio")?;
        assert!(matches!(
            resolve_input(&store, &root, &key, &job, path).await?,
            InputLocation::Resolved(_)
        ));
        fs::rename(root.join(path), root.join("original.wav"))?;
        fs::write(root.join(path), b"unrelated")?;
        assert!(matches!(
            resolve_input(&store, &root, &key, &job, path).await?,
            InputLocation::Changed(..)
        ));
        Ok(())
    }
}
