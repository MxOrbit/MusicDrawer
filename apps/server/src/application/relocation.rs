use std::path::Path;

use anyhow::Result;
use tokio::task::spawn_blocking;

use crate::{
    domain::jobs::{Job, JobItem, JobKind, TagSelection},
    infrastructure::{
        filesystem::{self, FileIdentity, FileObservation},
        monitor,
        storage::Store,
    },
};

use super::{Application, root_key};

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

impl Application {
    pub(super) async fn put_input_item(
        &self,
        job: &str,
        original: &str,
        mut item: JobItem,
    ) -> Result<()> {
        item.path = original.to_owned();
        self.store.put_item(job, &item).await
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
        let verified = if moved {
            let root = self.root.clone();
            let target = item.actual_path.clone();
            spawn_blocking(move || filesystem::identity(&root, &target).ok())
                .await?
                .as_ref()
                == Some(expected)
        } else {
            false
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
            (true, true) => {
                self.store
                    .put_item_observed_move_from_retaining_intent(
                        job, item, version, source, expected,
                    )
                    .await
            }
            (true, false) => {
                self.store
                    .complete_intent_observed_move_from(job, item, version, source, expected)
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

    /// Publish the explicit selection and its identities together so dispatch
    /// cannot claim it between job creation and input capture.
    pub(super) async fn create_job_with_input_bindings(&self, job: &Job, key: &str) -> Result<()> {
        let Some(TagSelection::Paths { paths }) = &job.selection else {
            return self.store.create_scoped(job, key).await;
        };
        let _guard = self.mutation.lock().await;
        let root = self.root.clone();
        let paths = paths.clone();
        let inputs = spawn_blocking(move || {
            paths
                .into_iter()
                .map(|path| {
                    let observation = filesystem::observe_identity(&root, &path).ok();
                    (path, observation)
                })
                .collect::<Vec<_>>()
        })
        .await?;
        self.store
            .create_scoped_with_file_identities(job, key, &inputs)
            .await
    }

    /// Resolve or bind the first observation of an original job path. Take the
    /// resolved path's reservation and revalidate its identity before any I/O
    /// that depends on this resolution.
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
        let mut consumer = queued(JobKind::Rename, String::new())?;
        consumer.selection = Some(TagSelection::Paths {
            paths: vec![first.into(), missing.into()],
        });
        store
            .create_scoped_with_file_identities(
                &consumer,
                &key,
                &[(first.into(), Some(old.clone())), (missing.into(), None)],
            )
            .await?;
        let writer = queued(JobKind::Rename, String::new())?;
        store.create_scoped(&writer, &key).await?;
        fs::rename(root.join(first), root.join(second))?;
        store
            .complete_intent_observed_move_from(
                &writer.id,
                &updated(first, second),
                None,
                first,
                &old.identity,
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
            .complete_intent_observed_move_from(
                &writer.id,
                &updated(first, last),
                None,
                second,
                &replacement.identity,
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
