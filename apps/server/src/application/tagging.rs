use super::{Application, Operation, changed_input};
use crate::{
    domain::jobs::{ItemStatus, Job, JobItem},
    infrastructure::audio::tagging::{self, Plan},
    infrastructure::filesystem::FileIdentity,
};
use anyhow::{Context, Result};
use tokio::task::spawn_blocking;

impl Application {
    pub(super) async fn tag(
        &self,
        job: &Job,
        path: String,
        expected: Option<&FileIdentity>,
    ) -> Result<()> {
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
        if expected.is_some_and(|id| *id != identity) {
            return self.store.put_item(&job.id, &changed_input(path)).await;
        }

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
