use super::{Application, Operation, changed_input};
use crate::{
    domain::jobs::{ItemStatus, Job, JobItem},
    infrastructure::audio::tagging::{self, Plan},
    infrastructure::filesystem::FileIdentity,
};
use anyhow::{Context, Result};
use tokio::task::spawn_blocking;

impl Application {
    pub(super) async fn apply_tag(
        &self,
        job: &Job,
        path: String,
        mut intent: tagging::TagIntent,
    ) -> Result<()> {
        loop {
            let root = self.root.clone();
            let outcome = spawn_blocking(move || {
                let step = tagging::advance(&root, &intent)?;
                let version = match (&step, intent.output_identity()) {
                    (tagging::Step::Done(item), Some(id)) => super::output_version(&root, item, id),
                    _ => None,
                };
                anyhow::Ok((step, version))
            })
            .await
            .context("joining tag write")
            .and_then(|r| r);
            match outcome {
                Ok((tagging::Step::Checkpoint(next), _)) => {
                    self.store
                        .save_intent(&job.id, &path, &serde_json::to_string(&next)?)
                        .await?;
                    intent = next;
                }
                Ok((tagging::Step::Done(item), version)) => {
                    return self
                        .store
                        .complete_intent_observed(&job.id, &item, version.as_deref())
                        .await;
                }
                Err(error) => {
                    tracing::warn!(job=%job.id, %path, %error, "could not reconcile tag write");
                    let mut item = JobItem::failed(path, "tag_unverified");
                    item.actual_path.clear();
                    return self.store.put_item(&job.id, &item).await;
                }
            }
        }
    }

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
                    links: Vec::new(),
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
