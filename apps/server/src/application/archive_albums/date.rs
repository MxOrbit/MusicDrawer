use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::sync::Mutex;

use super::{Application, Member, queue};
use crate::{
    application::tagging::lookup_failure,
    domain::{
        diagnostics::{LookupOutcome, SourceLookup},
        jobs::Job,
        organization::ArchiveAlbum,
        refinement::Catalog,
        tagging::TagField,
    },
};

const CACHE_CAPACITY: usize = 1024;
const CACHE_TTL: Duration = Duration::from_secs(3600);

#[derive(Default)]
pub(in crate::application) struct ReleaseDateCache {
    entries: Mutex<HashMap<blake3::Hash, (Instant, String)>>,
}

impl ReleaseDateCache {
    async fn get(&self, key: &blake3::Hash) -> Option<String> {
        self.entries
            .lock()
            .await
            .get(key)
            .filter(|(saved, _)| saved.elapsed() < CACHE_TTL)
            .map(|(_, date)| date.clone())
    }

    async fn insert(&self, key: blake3::Hash, date: String) {
        let mut entries = self.entries.lock().await;
        if entries.len() >= CACHE_CAPACITY
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (saved, _))| *saved)
                .map(|(key, _)| *key)
        {
            entries.remove(&oldest);
        }
        entries.insert(key, (Instant::now(), date));
    }
}

#[derive(Default)]
pub(super) struct DateLookup {
    pub date: Option<String>,
    pub sources: Vec<SourceLookup>,
}

impl Application {
    pub(super) async fn lookup_album_date(
        &self,
        job: &Job,
        folder: &str,
        album: &ArchiveAlbum<'_>,
        members: &[Member],
        catalogs: &[Catalog],
    ) -> Result<DateLookup> {
        let tracks: Vec<_> = members.iter().map(|member| member.media.clone()).collect();
        let track = self.telemetry.track(&job.id, folder);
        let mut result = DateLookup::default();
        for &catalog in catalogs {
            queue::check_cancelled()?;
            // Include all matching evidence. An edited track list or a different
            // edition must never inherit another folder's date by title alone.
            let key = blake3::hash(&serde_json::to_vec(&(
                catalog,
                album.release_id.map(|id| id.into_bytes()),
                album.title,
                album.artist,
                &tracks,
            ))?);
            let response = if let Some(date) = self.release_dates.get(&key).await {
                Ok(Some(date))
            } else {
                let query = self.providers.album_release_date(
                    catalog,
                    album.release_id,
                    album.title,
                    album.artist,
                    &tracks,
                );
                let response = queue::interruptible(track.scope(Box::pin(query))).await?;
                if let Ok(Some(date)) = &response {
                    self.release_dates.insert(key, date.clone()).await;
                }
                response
            };
            let mut source = SourceLookup {
                catalog,
                outcome: LookupOutcome::NoData,
                fields: Vec::new(),
                errors: Vec::new(),
                reason: None,
            };
            match response {
                Ok(Some(date)) => {
                    result.date = Some(date);
                    source.outcome = LookupOutcome::Found;
                    source.fields.push(TagField::Date);
                }
                Ok(None) => {}
                Err(error) => {
                    let (detail, reason) =
                        lookup_failure(job, folder, catalog, Some(TagField::Date), &error);
                    source.outcome = LookupOutcome::Failed;
                    source.reason = Some(reason.into());
                    source.errors.push(detail);
                }
            }
            result.sources.push(source);
            if result.date.is_some() {
                break;
            }
        }
        Ok(result)
    }
}
