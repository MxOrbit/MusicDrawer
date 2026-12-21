use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::{
    application::{Operation, diagnostics::error_message, queue, queued, telemetry::Stage},
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails, LookupOutcome, SourceLookup},
        inventory::{FileAvailability, FileVersion, InventoryInput},
        jobs::{ItemStatus, Job, JobItem, JobKind},
        lyrics::search::{LyricCandidate, LyricSearch},
        media::Media,
        refinement::{
            Catalog, EditField, RefinementFieldCount, RefinementPreview, RefinementRequest,
            ReleaseScope, RevisionChanged, TagPatch,
        },
        source_cache::{Confidence, MatchedSource},
        tagging::TagField,
    },
    infrastructure::{audio::tagging, storage::RefinementMemory},
};

use super::{
    Application, RefinementError, finalize_release_refinement, root_key, valid_id, valid_revision,
};

const CONFIRMATION_TTL_MS: i64 = 30 * 60 * 1_000;

#[derive(Debug)]
struct Candidate {
    id: String,
    patch: Option<TagPatch>,
    source_link: Option<MatchedSource>,
}

#[derive(Serialize, Deserialize)]
struct SavedEdit {
    patch: Option<TagPatch>,
    // Automatic lookups pin the entire file revision. Reviewed patches use
    // the native signature of the fields selected in the preview.
    expected: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lyrics_search: Option<LyricSearch>,
    #[serde(default)]
    direct_edit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_link: Option<MatchedSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_catalog: Option<Catalog>,
}

enum Change {
    Reviewed(Box<TagPatch>),
    Lyrics(LyricSearch, Vec<LyricCandidate>),
}

impl SavedEdit {
    fn release_source(&self) -> Option<SourceLookup> {
        let link = self.source_link.as_ref();
        let catalog = self
            .release_catalog
            .or_else(|| link.map(|link| link.catalog))?;
        let patch = self.patch.as_ref()?;
        let fields = EditField::ALL
            .into_iter()
            .filter(|&field| field.supplied_by(&patch.set))
            .map(TagField::from)
            .collect();
        Some(SourceLookup {
            catalog,
            confidence: link.map(|link| link.confidence),
            outcome: LookupOutcome::Found,
            fields,
            field_providers: Default::default(),
            reason: None,
            errors: Vec::new(),
            // The editor confirmed this release before the job existed.
            usage: Default::default(),
        })
    }
}

fn attach_release_source(item: &mut JobItem, source: Option<SourceLookup>) {
    if let Some(source) = source {
        item.details
            .get_or_insert_with(Box::default)
            .sources
            .push(source);
        finalize_release_refinement(item);
    }
}

#[derive(Serialize, Deserialize)]
struct Target {
    input: InventoryInput,
    edit: SavedEdit,
}

struct PreviewPlan {
    candidates: Vec<Candidate>,
    common_patch: Option<Arc<TagPatch>>,
    revision: Option<String>,
    release: Option<ReleaseSelection>,
}

#[derive(Serialize, Deserialize)]
struct ReleaseSelection {
    catalog: Catalog,
    prefer_cache: bool,
}

#[derive(Serialize, Deserialize)]
struct Confirmation {
    single_edit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release: Option<ReleaseSelection>,
    common_patch: Option<TagPatch>,
    targets: Vec<Target>,
}

fn touches_locked(patch: &TagPatch, locked: &[TagField]) -> bool {
    EditField::ALL
        .into_iter()
        .any(|field| patch.touches(field) && locked.contains(&field.into()))
}

fn valid_ids(ids: &[String]) -> bool {
    let unique: HashSet<_> = ids.iter().collect();
    !ids.is_empty() && unique.len() == ids.len() && ids.iter().all(|id| valid_id(id))
}

impl Application {
    async fn refinement_candidates(&self, request: RefinementRequest) -> Result<PreviewPlan> {
        match request {
            RefinementRequest::BulkPatch { file_ids, patch } => {
                ensure!(
                    valid_ids(&file_ids)
                        && patch.cover.is_none()
                        && patch.lyric_edits.is_empty()
                        && patch.valid(),
                    RefinementError::Invalid
                );
                Ok(PreviewPlan {
                    candidates: file_ids
                        .into_iter()
                        .map(|id| Candidate {
                            id,
                            patch: None,
                            source_link: None,
                        })
                        .collect(),
                    common_patch: Some(Arc::new(patch)),
                    revision: None,
                    release: None,
                })
            }
            RefinementRequest::SingleFile {
                file_id,
                revision,
                patch,
            } => {
                ensure!(
                    valid_id(&file_id) && valid_revision(&revision) && patch.valid(),
                    RefinementError::Invalid
                );
                if let Some(artwork) = patch.cover_artwork()? {
                    let permit = self.refinement_reads.clone().acquire_owned().await?;
                    let valid = spawn_blocking(move || {
                        let _permit = permit;
                        crate::infrastructure::filesystem::image_quality::pixels(
                            &artwork.data,
                            &artwork.mime,
                        )
                        .is_ok_and(|pixels| pixels.is_some())
                    })
                    .await?;
                    ensure!(valid, RefinementError::Invalid);
                }
                Ok(PreviewPlan {
                    candidates: vec![Candidate {
                        id: file_id,
                        patch: None,
                        source_link: None,
                    }],
                    common_patch: Some(Arc::new(patch)),
                    revision: Some(revision),
                    release: None,
                })
            }
            RefinementRequest::Release {
                file_ids,
                release,
                matches,
                scope,
                fields,
                prefer_cache,
            } => {
                let field_count = fields.len();
                let fields: HashSet<_> = fields.into_iter().collect();
                ensure!(
                    valid_ids(&file_ids)
                        && valid_revision(&release.revision)
                        && !fields.is_empty()
                        && fields.len() == field_count,
                    RefinementError::Invalid
                );
                let match_count = matches.len();
                let matches: HashMap<_, _> = matches
                    .into_iter()
                    .map(|mapping| (mapping.file_id, mapping.track_index))
                    .collect();
                let selected: HashSet<_> = file_ids.iter().map(String::as_str).collect();
                ensure!(
                    matches.len() == match_count
                        && matches.keys().all(|id| selected.contains(id.as_str())),
                    RefinementError::Invalid
                );
                let detail = self
                    .release_detail(release.source, &release.id, prefer_cache)
                    .await?;
                ensure!(
                    detail.revision == release.revision,
                    RefinementError::ReleaseChanged
                );
                ensure!(
                    matches.values().all(|&index| index < detail.tracks.len()),
                    RefinementError::Invalid
                );
                Ok(PreviewPlan {
                    candidates: file_ids
                        .into_iter()
                        .map(|id| {
                            let track = matches.get(&id).copied();
                            let patch = if track.is_some() || scope == ReleaseScope::All {
                                let patch = detail.patch(track, &fields);
                                patch.valid().then_some(patch)
                            } else {
                                None
                            };
                            Candidate {
                                id,
                                patch,
                                source_link: track.map(|index| {
                                    let mut matched = MatchedSource::from_track(
                                        detail.release.source,
                                        &detail.release.id,
                                        &detail.tracks[index],
                                        Confidence::Manual,
                                    );
                                    if let Some(id) = &detail.track_ids[index] {
                                        matched.track_id = Some(id.clone());
                                    }
                                    matched
                                }),
                            }
                        })
                        .collect(),
                    common_patch: None,
                    revision: None,
                    release: Some(ReleaseSelection {
                        catalog: detail.release.source,
                        prefer_cache,
                    }),
                })
            }
        }
    }

    pub(crate) async fn preview_refinement(
        &self,
        request: RefinementRequest,
    ) -> Result<RefinementPreview> {
        let key = root_key(&self.root)?;
        let single_edit = matches!(&request, RefinementRequest::SingleFile { .. });
        let PreviewPlan {
            candidates,
            common_patch,
            revision,
            release,
        } = self.refinement_candidates(request).await?;
        let mut preview = RefinementPreview {
            confirmation_id: None,
            selected_count: candidates.len(),
            target_count: 0,
            matched_count: 0,
            unavailable_file_ids: Vec::new(),
            field_counts: Vec::new(),
            cover_changed: false,
            cover_replaced: false,
        };
        let observed = stream::iter(candidates)
            .map(|candidate| {
                self.inspect_refinement_candidate(&key, candidate, &revision, &common_patch)
            })
            .buffered(4);
        tokio::pin!(observed);
        let mut counts = HashMap::<EditField, (usize, usize)>::new();
        let mut paths = HashSet::new();
        let mut targets = Vec::new();
        while let Some((candidate, observation)) = observed.next().await {
            let observation = match observation {
                Ok(observation) => observation,
                Err(error)
                    if revision.is_none()
                        && matches!(
                            error.downcast_ref::<RefinementError>(),
                            Some(RefinementError::FileUnavailable | RefinementError::Changed)
                        ) =>
                {
                    preview.unavailable_file_ids.push(candidate.id);
                    continue;
                }
                Err(error) => return Err(error),
            };
            if candidate.source_link.is_some() {
                preview.matched_count += 1;
            }
            if let Some((input, expected)) = observation {
                preview.cover_changed |= expected.cover_changed;
                preview.cover_replaced |= expected.cover_replaced;
                let patch = candidate
                    .patch
                    .as_ref()
                    .or(common_patch.as_deref())
                    .context("missing reviewed fields for candidate")?;
                ensure!(paths.insert(input.path.clone()), RefinementError::Changed);
                for field in EditField::ALL
                    .into_iter()
                    .filter(|&field| patch.touches(field))
                {
                    let (count, replaced_count) = counts.entry(field).or_default();
                    *count += 1;
                    *replaced_count += usize::from(expected.replaced.contains(&field));
                }
                targets.push(Target {
                    input,
                    edit: SavedEdit {
                        patch: candidate.patch,
                        lyrics_search: None,
                        expected: expected.signature,
                        direct_edit: single_edit,
                        source_link: candidate.source_link,
                        release_catalog: None,
                    },
                });
            }
        }
        preview.target_count = targets.len();
        preview.field_counts = EditField::ALL
            .into_iter()
            .filter_map(|field| {
                counts
                    .get(&field)
                    .map(|&(count, replaced_count)| RefinementFieldCount {
                        field,
                        count,
                        replaced_count,
                    })
            })
            .collect();
        if !targets.is_empty() {
            let payload = Confirmation {
                single_edit,
                release,
                common_patch: common_patch.as_deref().cloned(),
                targets,
            };
            preview.confirmation_id = Some(self.save_confirmation(&key, payload).await?);
        }
        Ok(preview)
    }

    async fn save_confirmation(&self, key: &str, payload: Confirmation) -> Result<String> {
        let confirmation = Uuid::new_v4().to_string();
        let now = jiff::Timestamp::now().as_millisecond();
        self.store
            .save_refinement_confirmation(
                &confirmation,
                key,
                &serde_json::to_string(&payload)?,
                now + CONFIRMATION_TTL_MS,
                now,
            )
            .await?;
        Ok(confirmation)
    }

    pub(crate) async fn submit_lyrics(
        &self,
        file_id: &str,
        revision: String,
        search: LyricSearch,
    ) -> Result<Job> {
        ensure!(
            valid_id(file_id)
                && valid_revision(&revision)
                && search.artist.is_some()
                && search.valid(),
            RefinementError::Invalid
        );
        let key = self.inventory_root_key()?;
        let input = self
            .store
            .inventory_input(key, file_id)
            .await?
            .ok_or(RefinementError::FileUnavailable)?;
        ensure!(
            !self
                .store
                .locked_fields(key, file_id)
                .await?
                .contains(&TagField::Lyrics),
            RefinementError::LyricsLocked
        );
        let identity = input.file.identity.clone();
        let expected = revision.clone();
        self.read_refinement(
            input.path.clone(),
            "verify lyric target",
            move |root, path| {
                tagging::inspect_edit_precondition(root, path, &identity, Some(&expected), None)
            },
        )
        .await?;
        let edit = SavedEdit {
            expected: revision,
            lyrics_search: Some(search),
            direct_edit: false,
            patch: None,
            source_link: None,
            release_catalog: None,
        };
        let payload = Confirmation {
            single_edit: true,
            release: None,
            common_patch: None,
            targets: vec![Target { input, edit }],
        };
        let confirmation = self.save_confirmation(key, payload).await?;
        self.submit_refinement(&confirmation, false).await
    }

    async fn inspect_refinement_candidate(
        &self,
        key: &str,
        mut candidate: Candidate,
        revision: &Option<String>,
        common_patch: &Option<Arc<TagPatch>>,
    ) -> (
        Candidate,
        Result<Option<(InventoryInput, tagging::EditPrecondition)>>,
    ) {
        let inspected = async {
            let input = self
                .store
                .inventory_input(key, &candidate.id)
                .await?
                .ok_or(RefinementError::FileUnavailable)?;
            if revision.is_none() {
                let locked = self.store.locked_fields(key, &candidate.id).await?;
                if let Some(original) = candidate.patch.as_ref().or(common_patch.as_deref())
                    && touches_locked(original, &locked)
                {
                    let mut filtered = original.clone();
                    filtered.set = original.set.select(|field| !locked.contains(&field.into()));
                    filtered
                        .clear
                        .retain(|field| !locked.contains(&(*field).into()));
                    if !filtered.valid() {
                        return Ok(None);
                    }
                    candidate.patch = Some(filtered);
                }
            }
            let patch = candidate.patch.clone();
            let common_patch = common_patch.clone();
            let revision = revision.clone();
            self.read_refinement(input.path.clone(), "preview tag edit", move |root, path| {
                let expected = tagging::inspect_edit_precondition(
                    root,
                    path,
                    &input.file.identity,
                    revision.as_deref(),
                    patch.as_ref().or(common_patch.as_deref()),
                )?;
                Ok(expected.map(|expected| (input, expected)))
            })
            .await
        }
        .await;
        (candidate, inspected)
    }

    pub(crate) async fn submit_refinement(
        &self,
        confirmation: &str,
        remember_configuration: bool,
    ) -> Result<Job> {
        ensure!(
            Uuid::parse_str(confirmation).is_ok(),
            RefinementError::Invalid
        );
        let root = root_key(&self.root)?;
        let now = jiff::Timestamp::now().as_millisecond();
        let (accepted, payload) = self
            .store
            .refinement_confirmation(confirmation, &root, now)
            .await?
            .ok_or(RefinementError::ConfirmationUnavailable)?;
        let id = match accepted {
            Some(id) => id,
            None => {
                let Confirmation {
                    single_edit,
                    release,
                    common_patch,
                    targets,
                } = serde_json::from_str(&payload)?;
                let inputs = targets
                    .into_iter()
                    .map(|mut target| {
                        target.edit.release_catalog =
                            release.as_ref().map(|release| release.catalog);
                        Ok((target.input, serde_json::to_string(&target.edit)?))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let mut job = queued(JobKind::Refine, String::new())?;
                let memory = if let Some(release) = release {
                    job.tagging.catalogs = vec![release.catalog];
                    job.tagging.prefer_cache = release.prefer_cache;
                    if remember_configuration {
                        let ids = inputs
                            .iter()
                            .map(|(input, _)| input.file.id.clone())
                            .collect::<Vec<_>>();
                        let current = self.store.active_selection(&root, &ids).await?;
                        let (inputs, live) = self.live_preference_paths(&root, current).await?;
                        if live.is_empty() {
                            None
                        } else {
                            let directory = self.configuration_parent(&live).await?;
                            Some(RefinementMemory {
                                inputs,
                                directory,
                                prefer_cache: release.prefer_cache,
                            })
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                self.store
                    .accept_refinement(
                        confirmation,
                        &root,
                        &job,
                        &inputs,
                        &serde_json::to_string(&common_patch)?,
                        now,
                        single_edit,
                        memory,
                    )
                    .await?
                    .ok_or(RefinementError::ConfirmationUnavailable)?
            }
        };
        self.wake.notify_one();
        self.store
            .snapshot(&id)
            .await?
            .ok_or_else(|| RefinementError::ConfirmationUnavailable.into())
    }

    pub(in crate::application) async fn run_refinement(&self, job: &Job) -> Result<()> {
        self.telemetry.set_progress(
            &job.id,
            crate::domain::jobs::JobPhase::Executing,
            None,
            job.selected_count,
        );
        self.process_paths(job, |sender| async move {
            let mut after = None;
            loop {
                queue::check_cancelled()?;
                let page = self
                    .store
                    .refinement_paths(&job.id, after.as_deref())
                    .await?;
                if page.is_empty() {
                    return Ok(());
                }
                after = page.last().cloned();
                for path in page {
                    if sender.send(path).await.is_err() {
                        return Ok(());
                    }
                }
            }
        })
        .await
    }

    pub(in crate::application) async fn refine(
        &self,
        job: &Job,
        path: String,
        lease: queue::Lease,
    ) -> Result<()> {
        let (file_id, payload, common_patch) =
            self.store
                .refinement_input(&job.id, &path)
                .await?
                .with_context(|| format!("no saved tag edit for {path:?}"))?;
        let edit: SavedEdit = serde_json::from_str(&payload)
            .with_context(|| format!("decode saved tag edit for {path:?}"))?;
        let source = edit.release_source();
        let root_key = root_key(&self.root)?;
        let Some(input) = self.store.inventory_input(&root_key, &file_id).await? else {
            let record = self.store.inventory_file(&root_key, &file_id).await?;
            let cause = match record.as_ref().map(|file| file.availability) {
                Some(FileAvailability::Replaced) => {
                    "the reviewed audio was replaced by another file"
                }
                Some(FileAvailability::Removed) => "the reviewed audio was removed",
                Some(FileAvailability::Unreadable) => {
                    "the reviewed audio is marked unreadable in the library"
                }
                _ => "the reviewed file is no longer active in the library",
            };
            return self
                .fail_refinement_item(
                    job,
                    &path,
                    record.as_ref().map_or(path.as_str(), |file| &file.path),
                    ("refinement_changed", FileErrorStage::Verify),
                    anyhow::anyhow!(cause),
                    source,
                )
                .await;
        };
        // A network wait must not block sibling edits or changes to field locks.
        let (_original, change) = if let Some(search) = edit.lyrics_search {
            drop(lease);
            let lookup = self
                .providers
                .lookup_scope(true, self.providers.search_lyrics(&search));
            let track = self.telemetry.track(&job.id, &path);
            let (result, _) = queue::interruptible(track.scope(Box::pin(lookup))).await?;
            match result {
                Ok(candidates) => (
                    self.queue.wait_reserve(&job.id, &path, &[&path]).await?,
                    Change::Lyrics(search, candidates),
                ),
                Err(error) => {
                    return self
                        .fail_refinement_item(
                            job,
                            &path,
                            &input.path,
                            ("lyrics_lookup_failed", FileErrorStage::Read),
                            error.context("search LRCLIB for matching lyrics"),
                            None,
                        )
                        .await;
                }
            }
        } else {
            let patch = match edit.patch {
                Some(patch) => patch,
                None => serde_json::from_str::<Option<TagPatch>>(&common_patch)
                    .with_context(|| format!("decode shared tag edit for {path:?}"))?
                    .with_context(|| format!("no shared tag edit for {path:?}"))?,
            };
            (lease, Change::Reviewed(Box::new(patch)))
        };
        let _lease = self.queue.reserve(&job.id, &path, &[&input.path])?;
        // Tag staging and publication take an exclusive flock on the parent.
        // Let sibling edits queue here before their read or write can hit it.
        let _directory = self.queue.lock_refinement_directory(&input.path).await?;
        let expected = edit.expected;
        let source_link = edit.source_link;
        // A newly locked field invalidates the reviewed patch and its native signature.
        let locked = if edit.direct_edit {
            Vec::new()
        } else {
            self.store.locked_fields(&root_key, &file_id).await?
        };
        let blocked = match &change {
            Change::Reviewed(patch) => touches_locked(patch, &locked),
            Change::Lyrics(..) => locked.contains(&TagField::Lyrics),
        };
        if blocked {
            return self
                .fail_refinement_item(
                    job,
                    &path,
                    &input.path,
                    ("refinement_changed", FileErrorStage::Verify),
                    anyhow::anyhow!("a reviewed field was locked after preview"),
                    source,
                )
                .await;
        }
        let root = self.root.clone();
        let inventory = input.file.clone();
        let current_path = input.path.clone();
        let plan = self
            .telemetry
            .track(&job.id, &path)
            .stage(
                Stage::Read,
                spawn_blocking(move || match change {
                    Change::Lyrics(search, candidates) => tagging::plan_inventory_lyrics(
                        &root,
                        &input.path,
                        &input.file.identity,
                        &expected,
                        &search,
                        candidates,
                    ),
                    Change::Reviewed(patch) => tagging::plan_inventory_edit(
                        &root,
                        &input.path,
                        &input.file.identity,
                        &expected,
                        &patch,
                    ),
                }),
            )
            .await
            .context("join manual tag planning")
            .flatten();
        queue::check_cancelled()?;
        match plan {
            Ok(tagging::Plan::Write(mut intent)) => {
                intent.inventory = Some(inventory);
                intent.source_links.extend(source_link);
                intent.details = source.map(|source| {
                    Box::new(JobFileDetails {
                        sources: vec![source],
                        ..Default::default()
                    })
                });
                self.store
                    .save_intent(&job.id, &path, &serde_json::to_string(&intent)?)
                    .await
                    .with_context(|| format!("save manual tag write for {current_path:?}"))?;
                self.apply(job, path, Operation::Tag(Box::new(intent)))
                    .await
                    .with_context(|| format!("apply manual tag write for {current_path:?}"))
            }
            Ok(tagging::Plan::Done(mut item)) => {
                attach_release_source(&mut item, source);
                if let (ItemStatus::Unchanged, Some(media), Some(link)) =
                    (item.status, &item.media, &source_link)
                {
                    self.remember_manual_source(&inventory, media, link).await;
                }
                self.put_input_item(&job.id, &path, item).await
            }
            Err(error) if error.is::<tagging::TagBusy>() => Err(error),
            Err(error)
                if !error.is::<RevisionChanged>() && queue::is_retryable_file_read(&error) =>
            {
                Err(error.context(format!("prepare manual tag edit for {current_path:?}")))
            }
            Err(error) => {
                let failure = if error.is::<RevisionChanged>() {
                    let stage = if error.is::<tagging::RefinementRead>() {
                        FileErrorStage::Verify
                    } else {
                        FileErrorStage::Plan
                    };
                    ("refinement_changed", stage)
                } else if error.is::<tagging::RefinementRead>() {
                    ("tag_failed", FileErrorStage::Read)
                } else {
                    ("tag_failed", FileErrorStage::Plan)
                };
                self.fail_refinement_item(job, &path, &current_path, failure, error, source)
                    .await
            }
        }
    }

    async fn remember_manual_source(
        &self,
        expected: &FileVersion,
        media: &Media,
        matched: &MatchedSource,
    ) {
        // The verified local tags can be newer than the inventory's metadata.
        // Stamp the local observation and guard publication with the full
        // inventory version captured before the native edit check.
        let save = async {
            let root = self.inventory_root_key()?;
            let links = self
                .confirmed_links(&expected.id, media, std::slice::from_ref(matched), media)
                .await?;
            for link in links {
                self.store.save_source_link(root, expected, &link).await?;
            }
            anyhow::Ok(())
        };
        if let Err(error) = save.await {
            tracing::warn!(
                %error,
                file_id = %expected.id,
                "could not save manually confirmed provider match"
            );
        }
    }

    pub(in crate::application) async fn annotate_refinement_timeout(
        &self,
        job: &Job,
        original: &str,
        item: &mut JobItem,
    ) -> Result<()> {
        if let Some((_, payload, _)) = self.store.refinement_input(&job.id, original).await? {
            let edit: SavedEdit = serde_json::from_str(&payload)
                .with_context(|| format!("decode saved tag edit for {original:?}"))?;
            attach_release_source(item, edit.release_source());
        }
        Ok(())
    }

    async fn fail_refinement_item(
        &self,
        job: &Job,
        original: &str,
        path: &str,
        (reason, stage): (&str, FileErrorStage),
        error: anyhow::Error,
        source: Option<SourceLookup>,
    ) -> Result<()> {
        let detail = error_message(&error.context(format!("prepare manual tag edit for {path:?}")));
        let mut item =
            JobItem::failed(original.into(), reason).with_file_error(stage, detail.clone());
        attach_release_source(&mut item, source);
        item.actual_path.clear();
        self.store.put_item(&job.id, &item).await?;
        tracing::warn!(job=%job.id, %original, %path, ?stage, %reason, error=%detail, "manual tag edit failed");
        Ok(())
    }
}
