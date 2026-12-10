use super::{Application, Operation, changed_input};
use crate::{
    domain::{
        jobs::{ItemStatus, Job, JobItem},
        refinement::{Catalog, CatalogAccessError},
        tagging::{
            AMBIGUOUS_MATCH, INSUFFICIENT_EVIDENCE, NO_MATCH, SearchHints, TagValues,
            TaggingOptions, text,
        },
    },
    infrastructure::audio::{
        duplicates::lookup_fingerprint,
        tagging::{self, Plan},
    },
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
        let values = match self
            .lookup_for_file(&path, &identity, hints, media.disc, &job.tagging)
            .await
        {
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
                let reason = error
                    .downcast_ref::<CatalogAccessError>()
                    .map_or("provider_failed", |error| error.code());
                let mut item = JobItem::failed(path, reason);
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

    async fn lookup_for_file(
        &self,
        path: &str,
        identity: &FileIdentity,
        mut hints: SearchHints,
        disc: Option<u32>,
        options: &TaggingOptions,
    ) -> Result<Result<TagValues, &'static str>> {
        let mode = options.match_mode;
        let source = options.catalog.unwrap_or(Catalog::Musicbrainz);
        if source != Catalog::Musicbrainz {
            return self
                .lookup_catalog_track(source, &hints, disc, options)
                .await;
        }
        let original = self.providers.lookup(&hints, mode).await?;
        let Some(service) = &self.providers.acoustid else {
            return Ok(original);
        };
        // A fingerprint identifies a recording. It cannot choose between releases
        // or replace an explicit recording identifier supplied by the user.
        if hints.recording_id.is_some()
            || !matches!(original, Err(INSUFFICIENT_EVIDENCE | NO_MATCH))
        {
            return Ok(original);
        }
        let root = self.root.clone();
        let file = path.to_owned();
        let expected = identity.clone();
        let result = spawn_blocking(move || lookup_fingerprint(&root, &file, &expected)).await?;
        let (fingerprint, duration) = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!(%path, %error, "could not fingerprint file for metadata lookup");
                return Ok(original);
            }
        };
        let Some(recording) = service.lookup(&fingerprint, duration).await? else {
            return Ok(original);
        };
        hints.recording_id = Some(recording.to_string());
        hints.duration_ms.get_or_insert(u64::from(duration) * 1000);
        self.providers.lookup(&hints, mode).await
    }

    async fn lookup_catalog_track(
        &self,
        source: Catalog,
        hints: &SearchHints,
        disc: Option<u32>,
        options: &TaggingOptions,
    ) -> Result<Result<TagValues, &'static str>> {
        if !self.catalogs().contains(&source) {
            return Ok(Err("catalog_unavailable"));
        }
        let (Some(title), Some(artist)) = (
            hints.title.as_deref().and_then(text),
            hints.artist.as_deref().and_then(text),
        ) else {
            return Ok(Err(INSUFFICIENT_EVIDENCE));
        };
        let album = hints.album.as_deref().and_then(text);
        let releases = match album {
            Some(album) => self.providers.complete_album_search(source, album).await?,
            None => {
                self.providers
                    .complete_track_search(source, title, artist)
                    .await?
            }
        };
        let Some(releases) = releases else {
            return Ok(Err(AMBIGUOUS_MATCH));
        };
        let mode = options.match_mode;
        let editions: Vec<_> = releases
            .into_iter()
            .filter(|r| album.is_none_or(|album| mode.same_text(album, &r.title)))
            .collect();
        // Manual search can show partial pages; automatic writes need a complete,
        // bounded set of plausible releases to establish a unique position.
        if editions.len() > 8 {
            return Ok(Err(AMBIGUOUS_MATCH));
        }
        let mut matched = None;
        for edition in editions {
            let Some(detail) = self.providers.release_detail(source, &edition.id).await? else {
                return Ok(Err(AMBIGUOUS_MATCH));
            };
            if detail.release.id != edition.id
                || detail.release.source != source
                || album.is_some_and(|album| !mode.same_text(album, &detail.release.title))
            {
                return Ok(Err(AMBIGUOUS_MATCH));
            }
            for track in detail.tracks {
                if !mode.matches_catalog_track(&track, title, artist, disc, hints.track) {
                    continue;
                }
                if matched.replace((edition.id.clone(), track)).is_some() {
                    return Ok(Err(AMBIGUOUS_MATCH));
                }
            }
        }
        let Some((id, track)) = matched else {
            return Ok(Err(NO_MATCH));
        };
        let (native_lyrics, artwork) = tokio::join!(
            self.providers.catalog_lyrics(source, &id, &track),
            self.providers.catalog_artwork(source, &id),
        );
        let mut tags = TagValues {
            title: track.title,
            artist: track.artist,
            album: track.album,
            album_artist: track.album_artist,
            date: track.date,
            track: track.track,
            disc: track.disc,
            ..Default::default()
        };
        match native_lyrics {
            Ok(lyrics) => tags.lyrics = lyrics,
            Err(error) => tracing::debug!(%error, "optional catalog lyrics lookup failed"),
        }
        if tags.lyrics.is_none() {
            match self.providers.lyrics(&tags, hints.duration_ms).await {
                Ok(lyrics) => tags.lyrics = lyrics,
                Err(error) => tracing::debug!(%error, "optional LRCLIB lookup failed"),
            }
        }
        match artwork {
            Ok(artwork) => tags.artwork = artwork,
            Err(error) => tracing::debug!(%error, "optional catalog artwork lookup failed"),
        }
        Ok(Ok(tags))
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
