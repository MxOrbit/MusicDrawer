use std::{collections::BTreeSet, path::Path, time::Duration};

use super::{PAGE_SIZE, QUIET_TIME, discover_versions, source_job};
use crate::{
    application::{Application, root_key},
    domain::sources::{Source, SourceAction, Trigger, contains_path},
    infrastructure::{
        discovery,
        filesystem::{DirectoryId, open_directory},
        monitor::{self, Monitor},
    },
};
use anyhow::{Result, ensure};
use tokio::{
    sync::mpsc,
    task::{JoinHandle, spawn_blocking},
};

impl Application {
    pub(super) async fn start_watching(
        &self,
        source: Source,
        reconcile: bool,
    ) -> Result<JoinHandle<()>> {
        let root = self.root.clone();
        let directory = source.config.directory.clone();
        let id = source.id.clone();
        let expected_root = source.root_key.clone();
        let (registration, mut events, ancestors) = spawn_blocking(move || {
            ensure!(root_key(&root)? == expected_root, "music root changed");
            let before = open_directory(&root, &directory)?.ancestors;
            let (mut monitor, events) = Monitor::new()?;
            monitor.register(&id, &root, &directory)?;
            ensure!(
                open_directory(&root, &directory)?.ancestors == before,
                "source folder changed"
            );
            anyhow::Ok((monitor, events, before))
        })
        .await??;
        let app = self.clone();
        Ok(tokio::spawn(async move {
            let _registration = registration;
            let result: Result<()> = async {
                let mut retries = BTreeSet::new();
                if reconcile {
                    retries.insert(source.config.directory.clone());
                }
                loop {
                    // Merge newly arrived events with files still being copied.
                    // One growing file must not delay other imports.
                    tokio::select! {
                        hints = events.recv() => {
                            let Some(hints) = hints else { anyhow::bail!("watch channel closed"); };
                            retries.extend(hints.into_iter().filter(|hint| hint.source_id == source.id)
                                .map(|hint| hint.path.unwrap_or_else(||source.config.directory.clone())));
                        }
                        _ = tokio::time::sleep(Duration::from_millis(300)), if !retries.is_empty() => {}
                    }
                    retries = app.process_events(&source, &ancestors, retries).await?;
                }
            }.await;
            if let Err(error) = result {
                tracing::warn!(source=%source.id,%error,"source watch interrupted; will reattach");
            }
        }))
    }

    async fn check_attachment(&self, source: &Source, expected: &[DirectoryId]) -> Result<()> {
        let root = self.root.clone();
        let directory = source.config.directory.clone();
        let current = spawn_blocking(move || open_directory(&root, &directory)).await??;
        ensure!(current.ancestors == expected, "source folder replaced");
        Ok(())
    }

    async fn process_events(
        &self,
        source: &Source,
        ancestors: &[DirectoryId],
        paths: BTreeSet<String>,
    ) -> Result<BTreeSet<String>> {
        self.check_attachment(source, ancestors).await?;
        let root = self.root.clone();
        let directory = source.config.directory.clone();
        let exclusions = self
            .store
            .sources_for_root(&source.root_key)
            .await?
            .into_iter()
            .filter(|other| {
                other.id != source.id
                    && other.config.directory != directory
                    && contains_path(&directory, &other.config.directory)
            })
            .map(|other| other.config.directory)
            .collect::<Vec<_>>();
        let (tx, mut rx) = mpsc::channel(PAGE_SIZE);
        let walker = spawn_blocking(move || {
            let mut subtrees = BTreeSet::new();
            for path in paths {
                let relative = Path::new(&path);
                if !relative.starts_with(&directory)
                    || relative.ancestors().any(|p| subtrees.contains(p))
                    || exclusions.iter().any(|dir| contains_path(dir, &path))
                {
                    continue;
                }
                if let Ok(version) = monitor::version(&root, &path) {
                    if tx.blocking_send((path, version)).is_err() {
                        break;
                    }
                } else if discovery::resolve_directory(&root, &path).is_ok() {
                    discover_versions(&root, &path, &exclusions, |entry| match entry {
                        Ok(candidate) => tx.blocking_send(candidate).is_ok(),
                        Err(path) => {
                            tracing::debug!(%path, "unreadable watch entry");
                            true
                        }
                    })?;
                    subtrees.insert(relative.to_owned());
                }
            }
            anyhow::Ok(())
        });
        let mut retry = BTreeSet::new();
        let mut page = Vec::with_capacity(PAGE_SIZE);
        while let Some(candidate) = rx.recv().await {
            page.push(candidate);
            if page.len() == PAGE_SIZE {
                retry.extend(
                    self.enqueue_stable(source, ancestors, std::mem::take(&mut page))
                        .await?,
                );
            }
        }
        walker.await??;
        if !page.is_empty() {
            retry.extend(self.enqueue_stable(source, ancestors, page).await?);
        }
        if retry.len() > PAGE_SIZE {
            retry = BTreeSet::from([source.config.directory.clone()]);
        }
        Ok(retry)
    }

    async fn enqueue_stable(
        &self,
        source: &Source,
        ancestors: &[DirectoryId],
        candidates: Vec<(String, String)>,
    ) -> Result<Vec<String>> {
        // If a copy is still growing, retain its new observation and allow a
        // fresh quiet period. Other stable files in the batch can start first.
        tokio::time::sleep(QUIET_TIME).await;
        self.check_attachment(source, ancestors).await?;
        let _guard = self.mutation.lock().await;
        let root = self.root.clone();
        let (stable, changing) = spawn_blocking(move || {
            let mut stable = Vec::new();
            let mut changing = Vec::new();
            for (path, previous) in candidates {
                if let Ok(current) = monitor::version(&root, &path) {
                    if current == previous {
                        stable.push((path, current));
                    } else {
                        changing.push(path);
                    }
                }
            }
            (stable, changing)
        })
        .await?;
        if !stable.is_empty() {
            self.submit_watch_batch(&source.id, &stable).await?;
        }
        Ok(changing)
    }

    async fn submit_watch_batch(&self, id: &str, stable: &[(String, String)]) -> Result<()> {
        let mut current = self.store.source(id).await?;
        while let Some(source) = current.filter(|source| source.config.watch_enabled()) {
            let job = source_job(&source, &SourceAction::Scan, Trigger::Watch)?;
            if self.store.enqueue_watch_scan(&source, &job, stable).await? {
                self.wake.notify_one();
                break;
            }
            // An edit between the read and submission invalidates the revision.
            // Retry with the current folder settings if watching remains enabled.
            current = self
                .store
                .source(id)
                .await?
                .filter(|new| new.revision != source.revision);
        }
        Ok(())
    }
}
