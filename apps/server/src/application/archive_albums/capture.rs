use anyhow::{Context, Result};
use tokio::{sync::mpsc, task::spawn_blocking};

use crate::{
    application::Application,
    domain::{
        jobs::{Job, JobItem, TagSelection},
        organization::album_root_for,
    },
    infrastructure::discovery,
};

const PAGE: usize = 256;

impl Application {
    async fn stage_album_paths(&self, job: &Job, paths: &[String]) -> Result<()> {
        let groups = paths
            .iter()
            .map(|path| (album_root_for(path), path.clone()))
            .collect::<Vec<_>>();
        self.store.add_archive_inputs(&job.id, &groups).await
    }

    // Finish discovery before moving the first folder. Restarts replay partial
    // pages until the input set is sealed, then use only the durable snapshot.
    pub(super) async fn capture_album_inputs(&self, job: &Job) -> Result<Result<()>> {
        match &job.selection {
            Some(TagSelection::Paths { paths }) => {
                for page in paths.chunks(PAGE) {
                    let mut included = Vec::new();
                    for path in page {
                        if self.source_path_owned(job, path).await? {
                            included.push(path.clone());
                        }
                    }
                    self.stage_album_paths(job, &included).await?;
                }
            }
            Some(TagSelection::MissingTags { .. }) => {
                anyhow::bail!("invalid album archive selection")
            }
            None if job.origin.is_some() => {
                if let Err(error) = self.capture_source_versions(job).await? {
                    return Ok(Err(error));
                }
                let mut after = None;
                loop {
                    let paths = self
                        .store
                        .unprocessed_source_paths(&job.id, after.as_deref(), PAGE as u32)
                        .await?;
                    if paths.is_empty() {
                        break;
                    }
                    self.stage_album_paths(job, &paths).await?;
                    after = paths.last().cloned();
                }
            }
            None => {
                let (tx, mut rx) = mpsc::channel(PAGE);
                let root = self.root.clone();
                let directory = job.directory.clone();
                let walker = spawn_blocking(move || {
                    discovery::walk(&root, &directory, |entry| tx.blocking_send(entry).is_ok())
                });
                let mut page = Vec::with_capacity(PAGE);
                while let Some(entry) = rx.recv().await {
                    match entry {
                        Ok(path) => page.push(path),
                        Err(path) => {
                            self.store
                                .put_item(&job.id, &JobItem::failed(path, "discovery_failed"))
                                .await?
                        }
                    }
                    if page.len() == PAGE {
                        self.stage_album_paths(job, &page).await?;
                        page.clear();
                    }
                }
                if let Err(error) = walker.await.context("joining album discovery")? {
                    return Ok(Err(error));
                }
                if !page.is_empty() {
                    self.stage_album_paths(job, &page).await?;
                }
            }
        }
        self.store.seal_archive_inputs(&job.id).await?;
        Ok(Ok(()))
    }
}
