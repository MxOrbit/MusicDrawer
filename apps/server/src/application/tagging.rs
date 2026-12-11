use std::time::Duration;

use super::{
    Application, Operation,
    queue::{Deferred, check_cancelled, interruptible},
    relocation::verified_read,
    root_key,
    telemetry::Stage,
};
use crate::{
    domain::{
        inventory::{InventoryObservation, ObservationChange, Publish},
        jobs::{ItemStatus, Job, JobItem},
        refinement::{Catalog, CatalogAccessError},
        tagging::{
            AMBIGUOUS_MATCH, INSUFFICIENT_EVIDENCE, NO_MATCH, SearchHints, TagField, TagValues,
            TaggingOptions, lyrics_have_body, text,
        },
    },
    infrastructure::{
        audio::{
            self,
            duplicates::lookup_fingerprint,
            tagging::{self, Inspection, Plan},
        },
        discovery,
        filesystem::{self, FileIdentity, activity::WriteEvidence},
    },
};
use anyhow::{Context, Result};
use tokio::task::spawn_blocking;

pub(super) use tagging::TagBusy;

impl Application {
    pub(super) async fn apply_tag(
        &self,
        job: &Job,
        path: String,
        mut intent: tagging::TagIntent,
    ) -> Result<()> {
        let track = self.telemetry.track(&job.id, &path);
        let root = self.root.clone();
        let source = intent.source_path().to_owned();
        let original_identity = intent.source_identity().clone();
        let physical_path = source.clone();
        let key = root_key(&root)?;
        let published_only = job.status.is_terminal();
        if published_only && intent.output_identity().is_none() {
            return self.store.clear_file_inventory_scope(&job.id, &path).await;
        }
        if intent.is_unstarted() {
            let expected = self.store.inventory_path(&key, &source).await?;
            if let Some(prior) = &intent.inventory
                && expected.as_ref() != Some(prior)
            {
                return Err(TagBusy::Changed.into());
            }
            let root = root.clone();
            let source = source.clone();
            let identity = original_identity.clone();
            let observed =
                spawn_blocking(move || discovery::observe_file(&root, &source, &identity))
                    .await?
                    .map_err(|_| TagBusy::Changed)?;
            let Some(expected) = expected.filter(|entry| entry.identity == observed.identity)
            else {
                return Err(TagBusy::Changed.into());
            };
            if intent.inventory.is_none() {
                intent.inventory = Some(expected);
                self.store
                    .save_intent(&job.id, &path, &serde_json::to_string(&intent)?)
                    .await?;
            }
        }
        let expected = intent.inventory.clone();
        let mut evidence = track
            .stage(Stage::Write, async {
                spawn_blocking(move || WriteEvidence::replacement(&root, &source).ok())
                    .await
                    .context("joining tag activity capture")
            })
            .await?;
        loop {
            let ready = intent.output_identity().is_some();
            if ready {
                self.store
                    .mark_file_inventory_scope(&job.id, &path, &physical_path, &physical_path)
                    .await?;
            }
            let root = self.root.clone();
            let activity = self.activity.clone();
            let outcome = track
                .stage(Stage::Write, async {
                    spawn_blocking(move || {
                        let step = if published_only {
                            tagging::reconcile(&root, &intent)?
                        } else {
                            tagging::advance(&root, &intent)?
                        };
                        let replacement = match (&step, intent.output_identity()) {
                            (tagging::Step::Done(item), Some(id))
                                if item.status == ItemStatus::Updated =>
                            {
                                if let Some(evidence) = evidence.take() {
                                    activity.record_replacement(&root, evidence, id);
                                }
                                let replacement =
                                    filesystem::observe_identity(&root, &item.actual_path)?;
                                if &replacement.identity != id {
                                    anyhow::bail!(
                                        "tag output changed before inventory publication"
                                    );
                                }
                                let (media, observation) =
                                    verified_read(&root, &item.actual_path, id, || {
                                        audio::read(&root, &item.actual_path)
                                    })?;
                                Some((replacement, observation, media))
                            }
                            _ => None,
                        };
                        anyhow::Ok((step, replacement, evidence))
                    })
                    .await
                    .context("joining tag write")
                    .and_then(|r| r)
                })
                .await;
            match outcome {
                Ok((tagging::Step::Checkpoint(next), _, before)) => {
                    self.store
                        .save_intent(&job.id, &path, &serde_json::to_string(&next)?)
                        .await?;
                    intent = next;
                    evidence = before;
                }
                Ok((tagging::Step::Done(mut item), replacement, _)) => {
                    item.path = path;
                    if let Some((replacement, observed, media)) = replacement {
                        let observation = InventoryObservation {
                            path: physical_path.clone(),
                            expected: expected.clone(),
                            change: ObservationChange::Write {
                                identity: observed.identity,
                                version: observed.version,
                                media,
                            },
                        };
                        let saved = self
                            .store
                            .complete_inventory_replacement(
                                &job.id,
                                &item,
                                &physical_path,
                                &original_identity,
                                &replacement,
                                &observation,
                            )
                            .await;
                        if let Err(error) = saved {
                            tracing::warn!(job=%job.id,%physical_path,%error,"tag output awaiting inventory reconciliation");
                            return Err(
                                Deferred::new("waiting_for_task", Duration::from_secs(1)).into()
                            );
                        }
                        return Ok(());
                    }
                    return self
                        .store
                        .complete_inventory_item(
                            &job.id,
                            &item,
                            expected.as_ref().map(|f| f.id.as_str()),
                        )
                        .await;
                }
                Err(error) if error.is::<tagging::UnpublishedTag>() => {
                    return self.store.clear_file_inventory_scope(&job.id, &path).await;
                }
                Err(error)
                    if ready
                        && matches!(error.downcast_ref::<TagBusy>(), Some(TagBusy::Locked)) =>
                {
                    let root = self.root.clone();
                    let path_on_disk = physical_path.clone();
                    let original = original_identity.clone();
                    let unpublished = spawn_blocking(move || {
                        filesystem::identity(&root, &path_on_disk).ok() == Some(original)
                    })
                    .await?;
                    if unpublished {
                        self.store
                            .clear_file_inventory_scope(&job.id, &path)
                            .await?;
                    }
                    return Err(error);
                }
                Err(error) if ready && !error.is::<TagBusy>() => {
                    tracing::warn!(job=%job.id,%physical_path,%error,"tag write awaiting reconciliation");
                    return Err(Deferred::new("waiting_for_task", Duration::from_secs(1)).into());
                }
                Err(error) => return Err(error.context("reconciling tag write")),
            }
        }
    }

    pub(super) async fn tag(
        &self,
        job: &Job,
        original: String,
        path: String,
        expected: &FileIdentity,
    ) -> Result<()> {
        let track = self.telemetry.track(&job.id, &original);
        let root = self.root.clone();
        let source = path.clone();
        let options = job.tagging.clone();
        let expected_version = self.store.inventory_path(&root_key(&root)?, &path).await?;
        let identity = expected.clone();
        let inspected = track
            .stage(Stage::Read, async {
                spawn_blocking(move || {
                    verified_read(&root, &source, &identity, || {
                        tagging::inspect_selected(&root, &source, &options)
                    })
                })
                .await
                .context("joining tag inspection")
                .and_then(|result| result)
            })
            .await;
        let (inspected, observed) = match inspected {
            Ok(file) => file,
            Err(error) if error.is::<TagBusy>() => return Err(error),
            Err(error) => {
                tracing::warn!(job=%job.id, %path, %error, "could not read tags");
                return self
                    .record_unreadable_input(
                        &job.id,
                        &original,
                        expected_version,
                        JobItem::failed(path, "read_failed"),
                    )
                    .await;
            }
        };
        if *expected != inspected.identity {
            return Err(TagBusy::Changed.into());
        }
        let file_id = match self
            .register_file_read(
                &job.id,
                &original,
                &path,
                expected_version,
                observed,
                inspected.media.clone(),
            )
            .await?
        {
            Publish::Applied { file_id, .. } => file_id,
            Publish::Stale => return Err(TagBusy::Changed.into()),
        };

        let options = &job.tagging;
        let mut pending = inspected.pending(options);
        if pending.is_empty() {
            let item = inspected.item(path, ItemStatus::Unchanged, None, options);
            return self
                .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                .await;
        }
        let hints = inspected.hints.clone().with_filename(&path);
        let mut values = TagValues::default();
        let mut accepted = false;
        let mut error_reason = None;
        let mut reason = INSUFFICIENT_EVIDENCE;
        for &source in &options.catalogs {
            // The current filesystem hints establish each match independently.
            // Never substitute another provider's proposed tags as match evidence.
            if source != Catalog::Musicbrainz
                && pending
                    .iter()
                    .all(|field| matches!(field, TagField::RecordingId | TagField::ReleaseId))
            {
                continue;
            }
            // Keep the provider response machinery out of the per-file scheduler future.
            let lookup = track.scope(Box::pin(
                self.lookup_for_file(&path, &inspected, &hints, source, options, &pending),
            ));
            match interruptible(lookup).await? {
                Ok(Ok(incoming)) => {
                    accepted = true;
                    values.fill(incoming, &mut pending);
                    if pending.is_empty() {
                        break;
                    }
                }
                Ok(Err(rejected)) => {
                    if reason == INSUFFICIENT_EVIDENCE || rejected == AMBIGUOUS_MATCH {
                        reason = rejected;
                    }
                }
                Err(error) => {
                    tracing::warn!(job = %job.id, %path, ?source, %error, "metadata lookup failed");
                    error_reason.get_or_insert_with(|| {
                        error
                            .downcast_ref::<CatalogAccessError>()
                            .map_or("provider_failed", |error| error.code())
                    });
                }
            }
        }
        if !accepted {
            let (status, reason) = error_reason.map_or((ItemStatus::Skipped, reason), |reason| {
                (ItemStatus::Failed, reason)
            });
            let item = inspected.item(path, status, Some(reason), options);
            return self
                .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                .await;
        }

        check_cancelled()?;
        let source = path.clone();
        let root = self.root.clone();
        let options = options.clone();
        let planned = track
            .stage(Stage::Read, async {
                spawn_blocking(move || {
                    tagging::plan_selected(&root, &source, &inspected, &values, &options)
                })
                .await
                .context("joining tag planning")
                .and_then(|result| result)
            })
            .await;
        match planned {
            Ok(Plan::Done(item)) => {
                self.put_observed_item(&job.id, &original, file_id.as_deref(), item)
                    .await
            }
            Ok(Plan::Write(intent)) => {
                check_cancelled()?;
                self.store
                    .save_intent(&job.id, &original, &serde_json::to_string(&intent)?)
                    .await?;
                self.apply(job, original, Operation::Tag(intent)).await
            }
            Err(error) if error.is::<TagBusy>() => Err(error),
            Err(error) => {
                self.tag_failure(job, &original, path, "tag_failed", error)
                    .await
            }
        }
    }

    async fn lookup_for_file(
        &self,
        path: &str,
        inspected: &Inspection,
        hints: &SearchHints,
        source: Catalog,
        options: &TaggingOptions,
        fields: &[TagField],
    ) -> Result<Result<TagValues, &'static str>> {
        let mode = options.match_mode;
        if source != Catalog::Musicbrainz {
            return self
                .lookup_catalog_track(source, hints, inspected.media.disc, options, fields)
                .await;
        }
        let original = self.providers.lookup_fields(hints, mode, fields).await?;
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
        let expected = inspected.identity.clone();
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
        let mut hints = hints.clone();
        hints.recording_id = Some(recording.to_string());
        hints.duration_ms.get_or_insert(u64::from(duration) * 1000);
        self.providers.lookup_fields(&hints, mode, fields).await
    }

    async fn lookup_catalog_track(
        &self,
        source: Catalog,
        hints: &SearchHints,
        disc: Option<u32>,
        options: &TaggingOptions,
        fields: &[TagField],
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
            async {
                if fields.contains(&TagField::Lyrics) {
                    self.providers.catalog_lyrics(source, &id, &track).await
                } else {
                    Ok(None)
                }
            },
            async {
                if fields.contains(&TagField::Artwork) {
                    self.providers.catalog_artwork(source, &id).await
                } else {
                    Ok(None)
                }
            },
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
            Ok(lyrics) => tags.lyrics = lyrics.filter(|value| lyrics_have_body(value)),
            Err(error) => tracing::debug!(%error, "optional catalog lyrics lookup failed"),
        }
        if fields.contains(&TagField::Lyrics) && tags.lyrics.is_none() {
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
        original: &str,
        path: String,
        reason: &str,
        error: anyhow::Error,
    ) -> Result<()> {
        tracing::warn!(job = %job.id, %path, %reason, %error, "metadata processing failed");
        self.put_input_item(&job.id, original, JobItem::failed(path, reason))
            .await
    }
}
