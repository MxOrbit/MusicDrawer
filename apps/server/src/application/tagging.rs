use super::{Application, Operation};
use crate::{
    domain::jobs::{ItemStatus, Job, JobItem, TagSelection},
    infrastructure::audio::tagging::{self, Plan},
};
use anyhow::{Context, Result};
use tokio::task::spawn_blocking;

impl Application {
    pub(super) async fn run_selection(&self, job: &Job, selection: &TagSelection) -> Result<()> {
        match selection {
            TagSelection::Paths { paths } => {
                for path in paths {
                    self.process_new(job, path.clone()).await?;
                }
            }
            TagSelection::MissingTags { job_id } => {
                // The source job is terminal. Its paged results form a stable selection
                // even when the browser closes before this job gets to the queue head.
                let mut offset = 0;
                loop {
                    let page = self
                        .store
                        .items(job_id, offset, 256, Some("missing_tags"))
                        .await?;
                    if page.is_empty() {
                        break;
                    }
                    offset += u32::try_from(page.len())?;
                    for item in page {
                        self.process_new(job, item.actual_path).await?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn tag(&self, job: &Job, path: String) -> Result<()> {
        let root = self.root.clone();
        let source = path.clone();
        let inspected = spawn_blocking(move || tagging::inspect(&root, &source))
            .await
            .context("joining tag inspection")
            .and_then(|result| result);
        let (hints, identity, media) = match inspected {
            Ok(file) => file,
            Err(error) => return self.tag_failure(job, path, "read_failed", error).await,
        };

        let hints = hints.with_filename(&path);
        let values = match self.providers.lookup(&hints, job.tagging.match_mode).await {
            Ok(Ok(values)) => values,
            Ok(Err(reason)) => {
                let item = JobItem {
                    actual_path: path.clone(),
                    path,
                    status: ItemStatus::Skipped,
                    reason: Some(reason.into()),
                    missing: Vec::new(),
                    media: Some(media),
                };
                return self.store.put_item(&job.id, &item).await;
            }
            Err(error) => {
                tracing::warn!(job = %job.id, %path, %error, "metadata lookup failed");
                let mut item = JobItem::failed(path, "provider_failed");
                item.media = Some(media);
                return self.store.put_item(&job.id, &item).await;
            }
        };

        let source = path.clone();
        let root = self.root.clone();
        let overwrite = job.tagging.overwrite;
        let planned =
            spawn_blocking(move || tagging::plan(&root, &source, &identity, &values, overwrite))
                .await
                .context("joining tag planning")
                .and_then(|result| result);
        match planned {
            Ok(Plan::Done(item)) => self.store.put_item(&job.id, &item).await,
            Ok(Plan::Write(intent)) => {
                self.store
                    .save_intent(&job.id, &path, &serde_json::to_string(&intent)?)
                    .await?;
                self.apply(job, path, Operation::Tag(intent)).await
            }
            Err(error) => self.tag_failure(job, path, "tag_failed", error).await,
        }
    }

    async fn tag_failure(
        &self,
        job: &Job,
        path: String,
        reason: &str,
        error: anyhow::Error,
    ) -> Result<()> {
        tracing::warn!(job = %job.id, %path, %reason, %error, "metadata processing failed");
        self.store
            .put_item(&job.id, &JobItem::failed(path, reason))
            .await
    }
}
