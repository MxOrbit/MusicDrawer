use std::{fmt, future::Future, time::Duration};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{Application, Job, Member, queue};
use crate::{
    application::{
        tagging::lookup_failure,
        telemetry::{RateWait, now_ms},
    },
    domain::{diagnostics::SourceUsage, refinement::Catalog, tagging::TagField},
    infrastructure::{
        providers::{AlbumMatch, AlbumQuery, ProviderCooldown, ProviderRequestError},
        storage::ArchiveCheckpoint,
    },
};

const STAGE: &str = "archive_album_lookup";

tokio::task_local! { static PLANNING: (); }

pub(in crate::application) async fn plan_album_lookups<F: Future>(plan: F) -> F::Output {
    PLANNING.scope((), plan).await
}

pub(in crate::application) struct AlbumLookupWait {
    pub at: i64,
    // The provider's live wait must stay attached to its actual album member.
    _cooldown: Option<RateWait>,
}

impl fmt::Debug for AlbumLookupWait {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_tuple("AlbumLookupWait").field(&self.at).finish()
    }
}

impl fmt::Display for AlbumLookupWait {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "Archive album lookup is waiting until {}", self.at)
    }
}

impl std::error::Error for AlbumLookupWait {}

impl AlbumLookupWait {
    fn retry(at: i64) -> Self {
        Self {
            at,
            _cooldown: None,
        }
    }

    pub fn delay(&self) -> Duration {
        Duration::from_millis(self.at.saturating_sub(now_ms()).max(0) as u64)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum LookupVerdict {
    Matched(AlbumMatch),
    Rejected(String),
    Failed { reason: String, message: String },
}

#[derive(Default, Serialize, Deserialize)]
struct LookupProgress {
    usage: SourceUsage,
    verdict: Option<LookupVerdict>,
}

impl LookupProgress {
    fn add_usage(&mut self, usage: SourceUsage) {
        self.usage.network_requests += usage.network_requests;
        self.usage.cache_hits += usage.cache_hits;
        self.usage.shared_requests += usage.shared_requests;
        self.usage.associations += usage.associations;
    }

    async fn save(&self, app: &Application, job: &Job, key: &str) -> Result<()> {
        let payload = serde_json::to_string(self)?;
        app.store
            .save_archive_checkpoint_page(
                &job.id,
                STAGE,
                &[ArchiveCheckpoint {
                    key: key.to_owned(),
                    version: blake3::hash(payload.as_bytes()).to_hex().to_string(),
                    payload,
                }],
            )
            .await
    }
}

pub(super) struct SourceQuery<'a> {
    pub version: &'a str,
    pub members: &'a [Member],
    pub path: &'a str,
    pub pending_field: Option<TagField>,
    pub catalog: Catalog,
    pub prefer_cache: bool,
    pub album: AlbumQuery<'a>,
}

impl Application {
    pub(super) async fn lookup_album_source(
        &self,
        job: &Job,
        query: SourceQuery<'_>,
    ) -> Result<(LookupVerdict, SourceUsage)> {
        let key = format!("{}/{:?}", query.version, query.catalog);
        let mut progress: LookupProgress = self
            .store
            .archive_checkpoint(&job.id, STAGE, &key)
            .await?
            .map(|row| serde_json::from_str(&row.payload))
            .transpose()?
            .unwrap_or_default();
        let retry = self.store.file_retry_at(&job.id, STAGE, &key).await?;
        if let Some(verdict) = progress.verdict {
            if retry.is_some() {
                self.clear_file_retry(job, STAGE, &key).await?;
            }
            return Ok((verdict, progress.usage));
        }
        if let Some(at) = retry {
            if at > now_ms() {
                return Err(AlbumLookupWait::retry(at).into());
            }
            if let Some(path) = Member::changed_source(self, query.members).await? {
                return Err(queue::Deferred::busy_path(&path));
            }
        }
        let exhausted = |message| LookupVerdict::Failed {
            reason: "retry_exhausted".into(),
            message: format!("Album lookup retry budget exhausted · {message}"),
        };
        let verdict = if let Some(failure) = self.file_retry_failure(job, STAGE, &key).await? {
            exhausted(failure.detail)
        } else {
            let lookup = self.providers.archive_lookup_scope(
                query.prefer_cache,
                PLANNING.try_with(|_| ()).is_ok(),
                Box::pin(self.providers.album_info(query.catalog, query.album)),
            );
            let (response, usage) = queue::interruptible(Box::pin(lookup)).await?;
            progress.add_usage(usage);
            match response {
                Ok(Ok(matched)) => LookupVerdict::Matched(matched),
                Ok(Err(reason)) => LookupVerdict::Rejected(reason.into()),
                Err(error) if error.is::<ProviderCooldown>() => {
                    let cooldown = error.downcast::<ProviderCooldown>()?;
                    progress.save(self, job, &key).await?;
                    return Err(AlbumLookupWait {
                        at: cooldown.at,
                        _cooldown: Some(cooldown.wait),
                    }
                    .into());
                }
                Err(error) => {
                    let (detail, reason) =
                        lookup_failure(job, query.path, query.catalog, query.pending_field, &error);
                    if error.is::<ProviderRequestError>() {
                        // Save the work already done before publishing the next wake time.
                        progress.save(self, job, &key).await?;
                        if let Some(at) = self
                            .file_retry_for_input(job, STAGE, &key, &error, query.version)
                            .await?
                        {
                            return Err(AlbumLookupWait::retry(at).into());
                        }
                        queue::check_cancelled()?;
                        exhausted(detail.message)
                    } else {
                        LookupVerdict::Failed {
                            reason: reason.into(),
                            message: detail.message,
                        }
                    }
                }
            }
        };
        queue::check_cancelled()?;
        progress.verdict = Some(verdict);
        progress.save(self, job, &key).await?;
        self.clear_file_retry(job, STAGE, &key).await?;
        Ok((
            progress
                .verdict
                .context("missing saved album lookup result")?,
            progress.usage,
        ))
    }
}
