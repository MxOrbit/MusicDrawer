use super::{
    Application, Operation,
    diagnostics::error_message,
    library_scan::{LYRICS_UNVERIFIED, add_lyrics_diagnostics, lyrics_file_errors},
    queue::{
        Deferred, Stopping, check_cancelled, check_shutdown, interruptible, is_retryable_file_read,
        spawn_publication,
    },
    root_key,
    tagging_match::MatchInput,
    telemetry::Stage,
};
use crate::{
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails, LookupError, LookupOutcome, SourceLookup},
        inventory::{InventoryObservation, ObservationChange, Publish},
        jobs::{ItemStatus, Job, JobItem, JobKind},
        matching::{Contributions, TrackTable},
        refinement::{Catalog, CatalogAccessError},
        source_cache::{AssetKeys, Confidence, release_date},
        tagging::{
            AMBIGUOUS_MATCH, INSUFFICIENT_EVIDENCE, MatchCriteria, MatchMode, NO_MATCH, TagField,
            TagValues, TrackChoices, text,
        },
    },
    infrastructure::{
        audio::{
            duplicates::lookup_fingerprint,
            tagging::{self, Inspection, Plan},
        },
        discovery,
        filesystem::{self, FileIdentity, activity::WriteEvidence},
        providers::{ProviderCooldown, ProviderRequestError, TagLookup},
    },
};
use anyhow::{Context, Result};
use tokio::task::spawn_blocking;

pub(super) use super::albums::RetargetState;
pub(super) use tagging::TagBusy;

// take_fields records exactly which provider values entered the write. This
// survives staging, when the intent drops the values themselves.
fn touches_locked_fields(intent: &tagging::TagIntent, locked: &[TagField]) -> bool {
    if locked.is_empty() {
        return false;
    }
    let mut fields = intent
        .details
        .iter()
        .flat_map(|details| &details.sources)
        .flat_map(|source| &source.fields)
        .peekable();
    // A checkpoint without field provenance cannot prove a disjoint write.
    fields.peek().is_none() || fields.any(|field| locked.contains(field))
}

impl Application {
    pub(super) async fn apply_tag<'a>(
        &'a self,
        job: &Job,
        path: String,
        mut intent: tagging::TagIntent,
        writer: tokio::sync::MutexGuard<'a, ()>,
    ) -> Result<()> {
        check_shutdown()?;
        let track = self.telemetry.track(&job.id, &path);
        let root = self.root.clone();
        let source = intent.source_path().to_owned();
        let original_identity = intent.source_identity().clone();
        let physical_path = source.clone();
        let key = root_key(&root)?;
        let published_only = job.status.is_terminal();
        let concurrent_staging = job.kind == JobKind::Refine && !published_only;
        let mut writer = Some(writer);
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
                spawn_blocking(
                    move || match discovery::observe_file(&root, &source, &identity) {
                        Err(error)
                            if error.is::<discovery::ReadChanged>()
                                || filesystem::denied_path(&error)
                                || filesystem::identity(&root, &source)
                                    .is_ok_and(|now| now != identity) =>
                        {
                            Err(TagBusy::Changed.into())
                        }
                        result => result,
                    },
                )
                .await
                .context("join tag input verification")
                .flatten();
            let observed = match observed {
                Ok(observed) => observed,
                Err(error) if error.is::<TagBusy>() => return Err(error),
                Err(error) => {
                    let message = error_message(
                        &error.context(format!("verify tag input {physical_path:?}")),
                    );
                    let mut item = intent.failure("tag_failed", FileErrorStage::Read, message);
                    item.path = path;
                    if job.kind == JobKind::Refine {
                        super::refinement::finalize_release_refinement(&mut item);
                    }
                    return self
                        .complete_tag_item(
                            job,
                            &physical_path,
                            &item,
                            expected.as_ref().map(|f| f.id.as_str()),
                        )
                        .await;
                }
            };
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
        // apply holds the mutation guard, including when resuming a saved
        // intent. A lookup may have started before the user changed the locks.
        let locked = if job.kind == JobKind::Tag && !published_only {
            let file = expected.as_ref().context("missing tag input receipt")?;
            self.store.locked_fields(&key, &file.id).await?
        } else {
            Vec::new()
        };
        let replan = touches_locked_fields(&intent, &locked);
        let mut evidence = track
            .stage(Stage::Write, async {
                spawn_blocking(move || WriteEvidence::replacement(&root, &source).ok())
                    .await
                    .context("joining tag activity capture")
            })
            .await?;
        loop {
            check_shutdown()?;
            let ready = intent.output_identity().is_some();
            if ready {
                if concurrent_staging {
                    check_cancelled()?;
                    self.check_pending_retargets(&[physical_path.as_str()])
                        .await?;
                }
                self.store
                    .mark_file_inventory_scope(&job.id, &path, &physical_path, &physical_path)
                    .await?;
            }
            let root = self.root.clone();
            let activity = self.activity.clone();
            // The saved reservation owns this private stage. Keep the path
            // lease and file guards while copying, then serialize publication.
            if concurrent_staging && intent.is_writing_private_stage() {
                check_cancelled()?;
                drop(writer.take());
            }
            let outcome = track
                .stage(Stage::Write, async {
                    spawn_publication(self.activity.recording(move || {
                        check_shutdown()?;
                        let step = if replan && !ready {
                            None
                        } else if published_only || replan {
                            // Ready may already have been exchanged before a crash.
                            // Settle that publication, but never install a stale stage.
                            match tagging::reconcile(&root, &intent) {
                                Err(error) if replan && error.is::<tagging::UnpublishedTag>() => {
                                    None
                                }
                                result => Some(result?),
                            }
                        } else {
                            Some(tagging::advance(&root, &intent)?)
                        };
                        let replacement = match (&step, intent.output_identity()) {
                            (Some(tagging::Step::Done(item)), Some(id))
                                if item.status == ItemStatus::Updated =>
                            {
                                if let Some(evidence) = evidence.take() {
                                    activity.record_replacement(&root, evidence, id);
                                }
                                let replacement =
                                    filesystem::observe_identity(&root, &item.actual_path)
                                        .context(
                                            "identify tagged audio before inventory publication",
                                        )?;
                                if &replacement.identity != id {
                                    anyhow::bail!(
                                        "tag output changed before inventory publication"
                                    );
                                }
                                let (media, observation) =
                                    discovery::read_cached(&root, &item.actual_path, id, None)
                                        .context(
                                            "read tagged audio before inventory publication",
                                        )?;
                                Some((replacement, observation, media))
                            }
                            _ => None,
                        };
                        anyhow::Ok((step, replacement, evidence, intent))
                    }))
                    .await
                    .context("joining tag write")
                    .and_then(|r| r)
                })
                .await;
            if writer.is_none() {
                // Even on shutdown, record the outcome of the staging write
                // before allowing any attempt to publish it.
                writer = Some(self.mutation.lock().await);
            }
            match outcome {
                Ok((None, _, _, stale)) => {
                    let root = self.root.clone();
                    if let Some(cleanup) =
                        spawn_blocking(move || stale.timeout_cleanup(&root)).await??
                    {
                        self.store
                            .save_intent(&job.id, &path, &serde_json::to_string(&cleanup)?)
                            .await?;
                        let root = self.root.clone();
                        spawn_publication(move || cleanup.discard_unpublished(&root)).await??;
                    }
                    self.store.clear_intent(&job.id, &path).await?;
                    return Err(Deferred::new(
                        "waiting_for_task",
                        std::time::Duration::from_millis(100),
                    )
                    .into());
                }
                Ok((Some(tagging::Step::Checkpoint(next)), _, before, _)) => {
                    self.store
                        .save_intent(&job.id, &path, &serde_json::to_string(&next)?)
                        .await?;
                    intent = next;
                    evidence = before;
                }
                Ok((Some(tagging::Step::Done(mut item)), replacement, _, receipt)) => {
                    item.path = path;
                    if job.kind == JobKind::Refine {
                        super::refinement::finalize_release_refinement(&mut item);
                    }
                    if let Some((replacement, observed, mut media)) = replacement {
                        let pending = self
                            .retarget_managed_links(
                                &physical_path,
                                &physical_path,
                                &original_identity,
                                &replacement.identity,
                                published_only,
                                None,
                            )
                            .await
                            .map_err(|error| {
                                tag_reconciliation(FileErrorStage::Link, &physical_path, error)
                            })?;
                        anyhow::ensure!(pending.is_none(), "tag exchange changed the link path");
                        if job.kind == JobKind::Tag
                            && job.tagging.fields.contains(&TagField::Lyrics)
                            && !locked.contains(&TagField::Lyrics)
                        {
                            add_lyrics_diagnostics(
                                &mut item,
                                lyrics_file_errors(&physical_path, &media),
                            );
                        }
                        // Automatic tagging writes the matched edition date to the format's
                        // common date tag. Only the verified output of that write has this
                        // provenance. A fresh read of an external file cannot assume it.
                        if job.kind == JobKind::Tag
                            && item.updated_fields.contains(&TagField::Date)
                            && item.details.as_ref().is_some_and(|details| {
                                details.sources.iter().any(|source| {
                                    source.fields.contains(&TagField::Date)
                                        && matches!(
                                            source.confidence,
                                            Some(Confidence::Strict | Confidence::Manual)
                                        )
                                })
                            })
                            && let Some(cache) = &mut media.cache
                            && cache.albums.albums.len() == 1
                            && let Some(dates) = &mut cache.albums.release_dates
                            && dates.is_empty()
                            && let Some(date) = &media.date
                        {
                            dates.push(date.clone());
                        }
                        let file_id = &expected.as_ref().context("missing tag input receipt")?.id;
                        let previous =
                            if job.kind == JobKind::Tag && !receipt.source_links.is_empty() {
                                let (version, cached) =
                                    self.store.inventory_read(&key, &physical_path).await?;
                                cached.filter(|_| version == expected)
                            } else {
                                None
                            };
                        let before = previous.as_ref().map_or(&media, |entry| &entry.media);
                        let links = self
                            .confirmed_links(file_id, &media, &receipt.source_links, before)
                            .await?;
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
                                &links,
                            )
                            .await;
                        saved.map_err(|error| {
                            tag_reconciliation(
                                FileErrorStage::Verify,
                                &physical_path,
                                error.context("commit verified tag output to inventory"),
                            )
                        })?;
                        if !receipt.assets.is_empty() {
                            self.providers
                                .record_assets(
                                    file_id.clone(),
                                    physical_path,
                                    replacement.identity,
                                    receipt.assets,
                                    item.updated_fields,
                                )
                                .await;
                        }
                        return Ok(());
                    }
                    return self
                        .complete_tag_item(
                            job,
                            &physical_path,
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
                Err(error) if error.is::<TagBusy>() => return Err(error),
                Err(error) => {
                    let stage = if ready {
                        FileErrorStage::Verify
                    } else {
                        FileErrorStage::Write
                    };
                    return Err(tag_reconciliation(stage, &physical_path, error));
                }
            }
        }
    }

    async fn complete_tag_item(
        &self,
        job: &Job,
        path: &str,
        item: &JobItem,
        id: Option<&str>,
    ) -> Result<()> {
        self.store
            .complete_inventory_item(&job.id, item, id)
            .await
            .map_err(|error| {
                tag_reconciliation(
                    FileErrorStage::Write,
                    path,
                    error.context("commit tag outcome"),
                )
            })?;
        log_tag_file_errors(job, path, item);
        Ok(())
    }

    pub(super) async fn tag(
        &self,
        job: &Job,
        original: String,
        path: String,
        expected: &FileIdentity,
    ) -> Result<()> {
        let track = self.telemetry.track(&job.id, &original);
        let mut details = Box::new(JobFileDetails {
            sources: job
                .tagging
                .catalogs
                .iter()
                .map(|&catalog| SourceLookup {
                    catalog,
                    confidence: None,
                    outcome: LookupOutcome::NotQueried,
                    fields: Vec::new(),
                    field_providers: Default::default(),
                    reason: None,
                    errors: Vec::new(),
                    usage: Default::default(),
                })
                .collect(),
            ..Default::default()
        });
        let root = self.root.clone();
        let source = path.clone();
        let options = job.tagging.clone();
        let (expected_version, cached) =
            self.store.inventory_read(&root_key(&root)?, &path).await?;
        let identity = expected.clone();
        let inspected = track
            .stage(Stage::Read, async {
                spawn_blocking(move || {
                    tagging::inspect_selected(&root, &source, &identity, &options, cached.as_ref())
                })
                .await
                .context("joining tag inspection")
                .and_then(|result| result)
            })
            .await;
        let (inspected, observed) = match inspected {
            Ok(file) => file,
            Err(error) if error.is::<TagBusy>() => return Err(error),
            Err(error) if is_retryable_file_read(&error) => {
                return Err(error.context(format!("inspect audio tags for {path:?}")));
            }
            Err(error) => {
                let message =
                    error_message(&error.context(format!("inspect audio tags for {path:?}")));
                let mut item = JobItem::failed(path.clone(), "read_failed");
                item.details = Some(details);
                let item = item.with_file_error(FileErrorStage::Read, message);
                self.record_unreadable_input(&job.id, &original, expected_version, item.clone())
                    .await?;
                log_tag_file_errors(job, &path, &item);
                return Ok(());
            }
        };
        let observed_identity = observed.identity.clone();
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

        let stable_id = file_id
            .as_deref()
            .context("verified track has no inventory ID")?;
        let locked = self
            .store
            .locked_fields(self.inventory_root_key()?, stable_id)
            .await?;
        let mut options = job.tagging.clone();
        options.fields.retain(|field| !locked.contains(field));
        let lyrics_unverified =
            options.fields.contains(&TagField::Lyrics) && inspected.media.lyrics_unknown;
        if lyrics_unverified {
            details
                .file_errors
                .extend(lyrics_file_errors(&path, &inspected.media));
        }
        let mut pending = inspected.pending(&options);
        if lyrics_unverified && !options.overwrite {
            pending.retain(|field| *field != TagField::Lyrics);
        }
        if pending.is_empty() {
            let reason = if lyrics_unverified {
                LYRICS_UNVERIFIED
            } else {
                "tags_already_complete"
            };
            for source in &mut details.sources {
                source.reason = Some(reason.into());
            }
            let mut item = inspected.item(
                path,
                ItemStatus::Unchanged,
                lyrics_unverified.then_some(reason),
                &options,
            );
            item.details = Some(details);
            return self
                .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                .await;
        }
        let hints = inspected
            .hints
            .clone()
            .context("missing search hints for incomplete tags")?
            .with_filename(&path);
        track.end_file_wait().await?;
        self.queue.begin_tag_lookup(&job.id, &original);
        let lookup_start = std::time::Instant::now();
        let mut values = TagValues::default();
        let mut contributions = Contributions::default();
        let mut matches = Vec::new();
        let mut assets = AssetKeys::default();
        let mut accepted = false;
        let mut source_errors = Vec::new();
        let mut asset_errors = Vec::new();
        let mut reason = INSUFFICIENT_EVIDENCE;
        for diagnostic in &mut details.sources {
            if pending.is_empty() {
                diagnostic.reason = Some("fields_filled_by_previous_sources".into());
                continue;
            }
            if contributions.locked() {
                diagnostic.reason = Some("relaxed_release_locked".into());
                continue;
            }
            let source = diagnostic.catalog;
            // The current filesystem hints establish each match independently.
            // Never substitute another provider's proposed tags as match evidence.
            if source != Catalog::Musicbrainz
                && pending
                    .iter()
                    .all(|field| matches!(field, TagField::RecordingId | TagField::ReleaseId))
            {
                diagnostic.reason = Some("musicbrainz_fields_only".into());
                continue;
            }
            // Keep the provider response machinery out of the per-file scheduler future.
            let input = MatchInput {
                catalog: source,
                media: &inspected.media,
                hints: &hints,
                mode: options.match_mode,
            };
            let lookup = self.lookup_for_file(
                (&job.id, &path, stable_id),
                &inspected,
                &input,
                &pending,
                &contributions,
            );
            let (result, usage) = interruptible(
                track.scope(Box::pin(
                    self.providers
                        .tag_lookup_scope(options.prefer_cache, Box::pin(lookup)),
                )),
            )
            .await?;
            diagnostic.usage = usage;
            match result {
                Ok(Ok(incoming)) => {
                    let matched = incoming
                        .matched
                        .context("provider returned an unidentified track")?;
                    diagnostic.confidence = Some(matched.confidence);
                    diagnostic.fields = match contributions.take_fields(
                        matched.confidence,
                        incoming.values,
                        incoming.table,
                        &mut values,
                        &mut pending,
                    ) {
                        Ok(fields) => fields,
                        Err(rejected) => {
                            diagnostic.outcome = LookupOutcome::NoMatch;
                            diagnostic.reason = Some(rejected.into());
                            continue;
                        }
                    };
                    accepted = true;
                    diagnostic.field_providers = incoming.field_providers;
                    diagnostic.field_providers.retain(|name, _| {
                        diagnostic.fields.iter().any(|field| field.as_str() == name)
                    });
                    if diagnostic.fields.contains(&TagField::Artwork) {
                        assets.artwork = incoming.assets.artwork;
                    }
                    if diagnostic.fields.contains(&TagField::Lyrics) {
                        assets.lyrics = incoming.assets.lyrics;
                    }
                    matches.push(matched);
                    let mut asset_failure = None;
                    for (field, error) in incoming.asset_errors {
                        let (detail, reason) =
                            lookup_failure(job, &path, source, Some(field), &error);
                        diagnostic.errors.push(detail);
                        asset_errors.push((field, reason, error));
                        asset_failure.get_or_insert(reason);
                    }
                    if !diagnostic.fields.is_empty() {
                        diagnostic.outcome = LookupOutcome::Found;
                    } else if let Some(reason) = asset_failure {
                        diagnostic.outcome = LookupOutcome::Failed;
                        diagnostic.reason = Some(reason.into());
                    } else {
                        diagnostic.outcome = LookupOutcome::NoData;
                        diagnostic.reason = Some("tag_no_data".into());
                    }
                }
                Ok(Err(rejected)) => {
                    if rejected == "strict_match_required" {
                        diagnostic.confidence = Some(Confidence::Relaxed);
                    }
                    if rejected != "catalog_unavailable" {
                        diagnostic.outcome = LookupOutcome::NoMatch;
                    }
                    diagnostic.reason = Some(rejected.into());
                    if reason == INSUFFICIENT_EVIDENCE || rejected == AMBIGUOUS_MATCH {
                        reason = rejected;
                    }
                }
                Err(error) => {
                    let (detail, reason) = if error.is::<ProviderCooldown>() {
                        (
                            LookupError {
                                field: None,
                                message: error_message(&error),
                            },
                            "provider_failed",
                        )
                    } else {
                        lookup_failure(job, &path, source, None, &error)
                    };
                    diagnostic.outcome = LookupOutcome::Failed;
                    diagnostic.reason = Some(reason.into());
                    diagnostic.errors.push(detail);
                    source_errors.push((source, reason, error));
                }
            }
        }
        self.activity
            .exclude_lookup(&job.id, &original, lookup_start.elapsed());
        check_cancelled()?;
        // The track may have been deleted or replaced during provider I/O.
        // Serialize the check with deletion through intent and publication.
        let _lease = self
            .queue
            .reserve(&job.id, &original, &[&original, &path])?;
        let current = self
            .store
            .inventory_path(self.inventory_root_key()?, &path)
            .await?;
        if !current.is_some_and(|file| file.id == stable_id && file.identity == observed_identity) {
            return self
                .store
                .put_item(&job.id, &super::changed_input(original))
                .await;
        }
        let unresolved = source_errors
            .into_iter()
            .filter(|(catalog, _, _)| pending.iter().any(|&field| supports_field(*catalog, field)))
            .map(|(catalog, reason, error)| (reason, error.context(format!("{catalog:?} lookup"))))
            .chain(
                asset_errors
                    .into_iter()
                    .filter(|(field, _, _)| pending.contains(field))
                    .map(|(_, reason, error)| (reason, error)),
            );
        let mut error_reason = None;
        let mut provider_ready_at = None::<i64>;
        for (reason, error) in unresolved {
            error_reason.get_or_insert(reason);
            if let Some(cooldown) = error.downcast_ref::<ProviderCooldown>() {
                provider_ready_at =
                    Some(provider_ready_at.map_or(cooldown.at, |at| at.min(cooldown.at)));
                continue;
            }
            if error.is::<ProviderRequestError>()
                && self
                    .file_retry_available(job, "execute", &original, &error)
                    .await?
            {
                return Err(error);
            }
        }
        if let Some(at) = provider_ready_at {
            let delay = at.saturating_sub(super::telemetry::now_ms()).max(0) as u64;
            return Err(Deferred::new(
                "provider_unavailable",
                std::time::Duration::from_millis(delay),
            )
            .into());
        }
        if !accepted {
            let (status, reason) = error_reason.map_or((ItemStatus::Skipped, reason), |reason| {
                (ItemStatus::Failed, reason)
            });
            let mut item = inspected.item(path, status, Some(reason), &options);
            item.details = Some(details);
            return self
                .put_observed_item(&job.id, &original, file_id.as_deref(), item)
                .await;
        }

        check_cancelled()?;
        let source = path.clone();
        let root = self.root.clone();
        let inspected_media = inspected.media.clone();
        let planned = track
            .stage(Stage::Read, async {
                spawn_blocking(move || {
                    tagging::plan_selected(
                        &root,
                        &source,
                        &inspected,
                        &values,
                        &options,
                        Some(&assets),
                    )
                })
                .await
                .context("joining tag planning")
                .and_then(|result| result)
            })
            .await;
        match planned {
            Ok(Plan::Done(mut item)) => {
                if let Some(existing) = &mut item.details {
                    details.file_errors.append(&mut existing.file_errors);
                }
                item.details = Some(details);
                if item.status == ItemStatus::Unchanged {
                    if let Some(reason) = error_reason {
                        item.status = ItemStatus::Failed;
                        item.reason = Some(reason.into());
                    } else if !item.missing.is_empty() {
                        item.status = ItemStatus::Skipped;
                        item.reason = Some("tag_no_data".into());
                    }
                }
                if lyrics_unverified {
                    item.reason.get_or_insert_with(|| LYRICS_UNVERIFIED.into());
                }
                self.put_observed_item(&job.id, &original, file_id.as_deref(), item.clone())
                    .await?;
                if item.status == ItemStatus::Unchanged
                    || item.reason.as_deref() == Some("tag_no_data")
                {
                    self.remember_links(stable_id, &observed_identity, &inspected_media, &matches)
                        .await;
                }
                log_tag_file_errors(job, &path, &item);
                Ok(())
            }
            Ok(Plan::Write(mut intent)) => {
                check_cancelled()?;
                intent.details = Some(details);
                intent.source_links = matches;
                self.store
                    .save_intent(&job.id, &original, &serde_json::to_string(&intent)?)
                    .await?;
                self.apply(job, original, Operation::Tag(Box::new(intent)))
                    .await
            }
            Err(error) if error.is::<TagBusy>() => Err(error),
            Err(error) if is_retryable_file_read(&error) => {
                Err(error.context(format!("plan tag write for {path:?}")))
            }
            Err(error) => {
                let reason = "tag_failed";
                let message = error_message(&error.context(format!("plan tag write for {path:?}")));
                let mut item = JobItem::failed(path.clone(), reason);
                item.details = Some(details);
                let item = item.with_file_error(FileErrorStage::Plan, message);
                self.put_observed_item(&job.id, &original, file_id.as_deref(), item.clone())
                    .await?;
                log_tag_file_errors(job, &path, &item);
                Ok(())
            }
        }
    }

    async fn lookup_for_file(
        &self,
        (job_id, path, file_id): (&str, &str, &str),
        inspected: &Inspection,
        request: &MatchInput<'_>,
        fields: &[TagField],
        prior: &Contributions,
    ) -> Result<Result<TagLookup, &'static str>> {
        let source = request.catalog;
        if !self.catalogs().contains(&source) {
            return Ok(Err("catalog_unavailable"));
        }
        let mode = request.mode;
        let media = request.media;
        let links = self.source_links(file_id, source).await?;
        let mut hints = request.hints.clone();
        if source == Catalog::Musicbrainz {
            for id in [&mut hints.release_id, &mut hints.recording_id] {
                *id = id
                    .as_deref()
                    .and_then(|raw| uuid::Uuid::parse_str(raw.trim()).ok())
                    .filter(|id| !id.is_nil())
                    .map(|id| id.to_string());
            }
            for link in &links {
                if link.slot == 0 {
                    hints.release_id = None;
                    if link.matched.confidence == Confidence::Manual
                        || hints.recording_id != link.matched.track_id
                        || !link.trusted_track(media, MatchMode::Strict)
                    {
                        hints.recording_id = None;
                    }
                    continue;
                }
                // Automatically written identifiers are not independent proof
                // after an edit or when switching from relaxed to strict.
                if hints.recording_id.is_some()
                    && hints.recording_id == link.matched.track_id
                    && !link.trusted_track(media, MatchMode::Strict)
                {
                    hints.recording_id = None;
                }
                if hints.release_id.as_ref() == Some(&link.matched.album_id)
                    && (!link.album_current(media)
                        || link.matched.confidence == Confidence::Relaxed)
                {
                    hints.release_id = None;
                }
            }
        }
        let input = MatchInput {
            hints: &hints,
            ..*request
        };
        let (lead, shared) = if source == Catalog::Musicbrainz {
            self.album_lookups
                .join(
                    job_id,
                    media,
                    hints.release_id.is_some() || !links.is_empty(),
                )
                .await
        } else {
            (None, None)
        };
        match Box::pin(self.associated_track(&input, &links, shared)).await? {
            Ok(candidate) => {
                return Ok(Box::pin(self.providers.enrich_track(
                    candidate,
                    fields,
                    hints.duration_ms,
                    prior,
                    |id| {
                        if let Some(lead) = &lead {
                            lead.confirm(id.to_owned());
                        }
                    },
                ))
                .await);
            }
            Err(AMBIGUOUS_MATCH) => return Ok(Err(AMBIGUOUS_MATCH)),
            Err(_) => {}
        }
        if source != Catalog::Musicbrainz {
            return Box::pin(self.lookup_catalog_track(&input, fields, prior)).await;
        }
        let criteria = MatchCriteria::new(&hints, mode)
            .map(|criteria| criteria.with_edition(media, release_date(media)));
        let original = Box::pin(
            self.providers
                .lookup_recording(criteria, fields, prior, |id| {
                    if let Some(lead) = &lead {
                        lead.confirm(id);
                    }
                }),
        )
        .await?;
        drop(lead);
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
        let Some(recording) = service
            .lookup(&fingerprint, duration)
            .await
            .context("AcoustID recording lookup failed")?
        else {
            return Ok(original);
        };
        hints.recording_id = Some(recording.to_string());
        hints.duration_ms.get_or_insert(u64::from(duration) * 1000);
        let criteria = MatchCriteria::new(&hints, mode)
            .map(|criteria| criteria.with_edition(media, release_date(media)));
        Box::pin(
            self.providers
                .lookup_recording(criteria, fields, prior, |_| {}),
        )
        .await
    }

    async fn lookup_catalog_track(
        &self,
        input: &MatchInput<'_>,
        fields: &[TagField],
        prior: &Contributions,
    ) -> Result<Result<TagLookup, &'static str>> {
        let source = input.catalog;
        let hints = input.hints;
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
        let mode = input.mode;
        let editions: Vec<_> = releases
            .into_iter()
            .filter(|r| album.is_none_or(|album| mode.same_text(album, &r.title)))
            .collect();
        // Manual search can show partial pages; automatic writes need a complete,
        // bounded set of plausible releases to establish a unique position.
        if editions.len() > 8 {
            return Ok(Err(AMBIGUOUS_MATCH));
        }
        let mut choices = TrackChoices::new();
        for edition in editions {
            let Some((detail, ids)) = self
                .providers
                .release_detail_with_ids(source, &edition.id)
                .await?
            else {
                return Ok(Err(AMBIGUOUS_MATCH));
            };
            let table = TrackTable::from_tracks(&detail.tracks);
            if album.is_some_and(|album| !mode.same_text(album, &detail.release.title))
                || input
                    .consider(&mut choices, &edition.id, (detail, table), ids, None, false)
                    .is_err()
            {
                return Ok(Err(AMBIGUOUS_MATCH));
            }
        }
        let candidate = match choices.finish() {
            Ok(candidate) => candidate,
            Err(reason) => return Ok(Err(reason)),
        };
        Ok(Box::pin(self.providers.enrich_track(
            candidate,
            fields,
            hints.duration_ms,
            prior,
            |_| {},
        ))
        .await)
    }
}

fn supports_field(catalog: Catalog, field: TagField) -> bool {
    match field {
        TagField::RecordingId | TagField::ReleaseId => catalog == Catalog::Musicbrainz,
        TagField::Artwork => catalog != Catalog::Discogs,
        _ => true,
    }
}

fn tag_reconciliation(stage: FileErrorStage, path: &str, error: anyhow::Error) -> anyhow::Error {
    if error.is::<Stopping>() || error.is::<filesystem::PublicationUnverified>() {
        return error;
    }
    let detail = error_message(&error.context(format!("reconcile tag write for {path:?}")));
    Deferred::reconciliation(stage, detail).into()
}

fn log_tag_file_errors(job: &Job, path: &str, item: &JobItem) {
    if let Some(details) = &item.details {
        for error in &details.file_errors {
            tracing::warn!(job=%job.id, kind=?job.kind, %path, original=%item.path, stage=?error.stage, reason=?item.reason, error=%error.message, "tag operation diagnostic");
        }
    }
}

pub(super) fn lookup_failure(
    job: &Job,
    path: &str,
    catalog: Catalog,
    field: Option<TagField>,
    error: &anyhow::Error,
) -> (LookupError, &'static str) {
    let reason = error
        .downcast_ref::<CatalogAccessError>()
        .map_or("provider_failed", |error| error.code());
    let message = error_message(error);
    tracing::warn!(job=%job.id, %path, ?catalog, ?field, %reason, error=%message, "metadata lookup failed");
    (LookupError { field, message }, reason)
}
