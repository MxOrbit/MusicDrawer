mod journal;
mod recovery;

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    ARCHIVE_CONFLICT, Application, FileErrorStage, FolderPlan, ItemStatus, Job, JobItem, Member,
    Operation, SourceLookup, error_message, plan, queue, skipped,
};
use crate::{
    domain::diagnostics::{AttachmentAction, AttachmentResult},
    infrastructure::{
        discovery::{ReadChanged, ScanRoot},
        filesystem::{
            UnpublishedMove,
            activity::{MoveBusy, busy_path},
            attachments, merge_audio,
        },
    },
};
use journal::{Journal, KIND, Work};

/// Only the user-visible inputs and planning evidence belong to job history.
/// The token binds this job to a particular generation of the recovery journal.
#[derive(Serialize, Deserialize)]
pub(super) struct Checkpoint {
    job: String,
    token: String,
    merge: FolderPlan,
    members: Vec<Member>,
    original_paths: BTreeMap<String, String>,
    retained: Vec<String>,
    sources: Vec<SourceLookup>,
}

impl Checkpoint {
    pub(super) fn decode(payload: &str) -> Result<Option<Self>> {
        #[derive(Deserialize)]
        struct Header {
            merge: Option<serde::de::IgnoredAny>,
        }
        let header: Header = serde_json::from_str(payload)?;
        Ok(header
            .merge
            .map(|_| serde_json::from_str(payload))
            .transpose()?)
    }

    fn original<'a>(&'a self, path: &'a str) -> &'a str {
        self.original_paths.get(path).map_or(path, String::as_str)
    }

    fn annotate(&self, item: &mut JobItem, collision: bool, published: bool) {
        plan::attach_sources(item, &self.sources);
        let notice = self.merge.merge_notice(&self.retained);
        let details = item.details.get_or_insert_with(Box::default);
        details.album_plan = Some(notice);
        details.merged = published;
        details.collision_kept = collision && published;
        self.merge.annotate(item);
        if published {
            item.reason.get_or_insert_with(|| "album_merged".into());
        }
    }
}

impl Application {
    pub(super) async fn prepare_merge(
        &self,
        job: &Job,
        plan: plan::MergePlan,
        original_paths: BTreeMap<String, String>,
    ) -> Result<Result<()>> {
        let options = job
            .archive_albums
            .clone()
            .context("Missing album options")?;
        let source = plan.inventory.album_root().to_owned();
        let target = plan.folder.target.clone();
        let mut checkpoint = Checkpoint {
            job: job.id.clone(),
            token: String::new(),
            merge: plan.folder,
            members: plan.members,
            retained: plan.inventory.retained().to_vec(),
            original_paths,
            sources: plan.sources,
        };
        let previous = self
            .store
            .album_work(self.inventory_root_key()?, KIND, &source, &target)
            .await?;
        let prior = match previous
            .as_deref()
            .map(serde_json::from_str::<Work>)
            .transpose()
        {
            Ok(prior) => prior,
            Err(error) => {
                return Ok(Err(anyhow::Error::new(error).context(format!(
                    "Cannot verify the saved merge from {source:?} to {target:?}"
                ))));
            }
        };
        if let Err(error) = self
            .check_archive_handover(
                &source,
                &target,
                prior.as_ref().map(|work| work.token.as_str()),
            )
            .await
        {
            return Ok(Err(error));
        }
        let root = self.root.clone();
        let prepared = spawn_blocking(move || {
            let work =
                if let Some(mut work) = prior.filter(|work| !work.finished && work.has_effects()) {
                    work.resume(&root, &checkpoint)?;
                    work
                } else {
                    Work::capture(&root, &plan.inventory, &checkpoint, &options)?
                };
            checkpoint.token.clone_from(&work.token);
            anyhow::Ok((checkpoint, work))
        })
        .await?;
        let (checkpoint, work) = match prepared {
            Ok(planned) => planned,
            Err(error) if error.is::<MoveBusy>() => {
                return Err(queue::Deferred::busy_path(
                    busy_path(&error).unwrap_or(&source),
                ));
            }
            Err(error) => {
                return Ok(Err(error.context(format!(
                    "Prepare album merge from {source:?} to {target:?}"
                ))));
            }
        };
        queue::check_cancelled()?;
        let mut journal = Journal::new(self, &source, &target, work, previous)?;
        journal.save().await?;
        self.store
            .save_archive_group_intent(&job.id, &source, &serde_json::to_string(&checkpoint)?)
            .await?;
        Ok(Ok(()))
    }

    pub(super) async fn apply_merge(
        &self,
        job: &Job,
        album: &str,
        checkpoint: Checkpoint,
        payload: &str,
    ) -> Result<()> {
        let target = &checkpoint.merge.target;
        ensure!(
            checkpoint.job == job.id && checkpoint.merge.merge_notice(&[]).source == album,
            "Mismatched album merge checkpoint"
        );
        let _lease = self.queue.reserve(&job.id, album, &[album, target])?;
        let Some(mut journal) = Journal::load(self, album, &checkpoint).await? else {
            // A later run may already have picked up a cancelled job's remainder.
            return self.retire_superseded_merge(job, album, &checkpoint).await;
        };
        let repair = job.status.is_terminal();
        if !repair {
            let _guard = self.mutation.lock().await;
            queue::check_cancelled()?;
            if journal.work.wholly_unpublished(&self.root)? {
                self.check_pending_retargets(&[album]).await?;
                self.check_commit_grace(job, album, true).await?;
                let root = self.root.clone();
                let source = album.to_owned();
                let current =
                    spawn_blocking(move || super::fs::inventory_observed(&root, &source)).await?;
                let same_members = current.as_ref().is_ok_and(|inventory| {
                    inventory
                        .audio()
                        .iter()
                        .map(|(path, _)| path)
                        .eq(journal.work.audio.keys())
                });
                let changed = if same_members {
                    Member::changed_source(self, &checkpoint.members).await?
                } else {
                    Some(album.to_owned())
                };
                if let Some(path) = changed {
                    journal.retire_stages(&self.root).await?;
                    self.store
                        .clear_unpublished_album_intent(&job.id, album, payload)
                        .await?;
                    journal.remove().await?;
                    return Err(queue::Deferred::busy_path(&path));
                }
                let verified = self.merge_target_valid(&checkpoint.merge).await;
                if matches!(verified, Ok(false)) {
                    journal.retire_stages(&self.root).await?;
                    self.store
                        .clear_unpublished_album_intent(&job.id, album, payload)
                        .await?;
                    journal.remove().await?;
                    return Err(queue::Deferred::new(
                        "waiting_for_task",
                        std::time::Duration::from_millis(100),
                    )
                    .into());
                }
                if let Err(error) = verified {
                    if error.is::<queue::Deferred>() {
                        return Err(error);
                    }
                    journal.retire_stages(&self.root).await?;
                    return self
                        .fail_unstarted_merge(job, &checkpoint, &journal, error)
                        .await;
                }
            }
        }
        for member in &checkpoint.members {
            let original = checkpoint.original(&member.path);
            if self.store.has_final_archive_item(&job.id, original).await? {
                continue;
            }
            if !repair {
                queue::check_cancelled()?;
            }
            let _guard = self.mutation.lock().await;
            if !repair {
                queue::check_cancelled()?;
            }
            if let Some(payload) = self.store.file_intent(&job.id, original).await? {
                let Operation::Links { album_links } = Operation::restore(job.kind, &payload)?
                else {
                    anyhow::bail!("Invalid link checkpoint for merged member {original:?}");
                };
                self.apply_links(job, *album_links).await?;
                continue;
            }
            if repair && journal.work.audio[&member.path].intent.is_none() {
                continue;
            }
            let ready = if repair {
                true
            } else {
                match self
                    .can_merge_member(job, &checkpoint, &journal, member)
                    .await
                {
                    Ok(()) => true,
                    Err(error) if error.is::<queue::Deferred>() => return Err(error),
                    Err(error) => {
                        if let Some(intent) = &journal.work.audio[&member.path].intent {
                            retire_stage(intent, &self.root)?;
                        }
                        let item = member_failure(&member.path, FileErrorStage::Verify, error);
                        self.acknowledge_member(job, &checkpoint, &mut journal, member, item)
                            .await?;
                        false
                    }
                }
            };
            if !ready {
                continue;
            }
            self.store
                .mark_archive_inventory_scope(&job.id, album, album, target)
                .await?;
            let app = self.clone();
            let track = member.clone();
            let (returned, outcome) = queue::spawn_publication(move || {
                let result = journal.move_member(&app, &track, repair);
                (journal, result)
            })
            .await?;
            journal = returned;
            if !repair && outcome.is_err() {
                queue::check_cancelled()?;
            }
            let item = match outcome {
                Ok(item) => item,
                Err(error) if error.is::<queue::Deferred>() => return Err(error),
                Err(error) if error.is::<merge_audio::CheckpointError>() => {
                    return Err(queue::Deferred::reconciliation(
                        FileErrorStage::Write,
                        error_message(&error),
                    )
                    .into());
                }
                Err(error) if error.is::<UnpublishedMove>() && repair => continue,
                Err(error) if error.is::<MoveBusy>() || error.is::<ReadChanged>() => {
                    return Err(queue::Deferred::busy_path(
                        busy_path(&error).unwrap_or(&member.path),
                    ));
                }
                Err(error) if error.is::<merge_audio::Incomplete>() => {
                    error.downcast::<merge_audio::Incomplete>()?.item
                }
                Err(error) => {
                    if let Some(intent) = &journal.work.audio[&member.path].intent
                        && !intent.still_at_source(&self.root).unwrap_or(false)
                    {
                        return Err(queue::Deferred::reconciliation(
                            FileErrorStage::Move,
                            error_message(&error),
                        )
                        .into());
                    }
                    member_failure(&member.path, FileErrorStage::Move, error)
                }
            };
            self.acknowledge_member(job, &checkpoint, &mut journal, member, item)
                .await?;
        }
        if repair {
            // Do not start another track or any public attachment in a cancelled run.
            self.store
                .clear_archive_inventory_scope(&job.id, album)
                .await?;
            return Ok(());
        }
        self.finish_merge(job, &checkpoint, journal).await
    }

    async fn can_merge_member(
        &self,
        job: &Job,
        checkpoint: &Checkpoint,
        journal: &Journal,
        member: &Member,
    ) -> Result<()> {
        ensure!(
            self.source_path_owned(job, &journal.source).await?,
            "The source is now owned by another folder rule"
        );
        let entry = &journal.work.audio[&member.path];
        if let Some(intent) = &entry.intent
            && !intent.unpublished(&self.root)?
        {
            // A previously started pair must be reconciled using its own proof.
            return Ok(());
        }
        self.check_archive_handover(&journal.source, &journal.target, Some(&journal.work.token))
            .await?;
        journal.work.verify_directories(&self.root)?;
        entry.verify(&ScanRoot::open(&self.root)?, &member.path)?;
        ensure!(
            self.merge_target_valid(&checkpoint.merge).await?,
            "Release at {:?} changed before merging {:?}",
            journal.target,
            member.path
        );
        Ok(())
    }

    async fn acknowledge_member(
        &self,
        job: &Job,
        checkpoint: &Checkpoint,
        journal: &mut Journal,
        member: &Member,
        mut item: JobItem,
    ) -> Result<()> {
        let track = journal
            .work
            .audio
            .get_mut(&member.path)
            .context("Missing merge track")?;
        let moved = track
            .intent
            .as_ref()
            .is_some_and(|intent| item.actual_path == intent.target_path());
        let collision = track.intent.as_ref().is_some_and(|intent| intent.renamed());
        let lyric_moves = track
            .intent
            .as_ref()
            .map(|intent| intent.lyric_moves())
            .unwrap_or_default();
        let incomplete = item.reason.as_deref() == Some("archive_incomplete");
        track.incomplete_in = incomplete.then(|| job.id.clone());
        let mut version = None;
        if moved {
            track.verify(&ScanRoot::open(&self.root)?, &item.actual_path)?;
            if journal.work.destination.is_none() {
                journal.work.destination = Some(attachments::Directory::capture_at(
                    &self.root,
                    &journal.target,
                )?);
            }
            track.output = Some(item.actual_path.clone());
            journal.save().await?;
            self.confirm_folder(&checkpoint.merge).await?;
            version = super::super::output_version(&self.root, &item, &member.identity);
        }
        item.path = checkpoint.original(&member.path).to_owned();
        checkpoint.annotate(&mut item, collision, moved);
        if moved {
            self.follow_archived_track(
                job,
                item,
                member.path.clone(),
                member.identity.clone(),
                version,
                lyric_moves,
            )
            .await?;
        } else {
            self.store.put_item(&job.id, &item).await?;
        }
        if !incomplete {
            journal
                .work
                .audio
                .get_mut(&member.path)
                .expect("journal member")
                .intent = None;
            journal.save().await?;
        }
        Ok(())
    }
}

fn member_failure(path: &str, stage: FileErrorStage, error: anyhow::Error) -> JobItem {
    let error = error.context(format!("Merge album member {path:?}"));
    JobItem::failed(path.to_owned(), "album_archive_failed")
        .with_file_error(stage, error_message(&error))
}

fn retire_stage(intent: &merge_audio::Intent, root: &Path) -> Result<()> {
    intent.retire_stage(root).map_err(|error| {
        queue::Deferred::reconciliation(FileErrorStage::Verify, error_message(&error)).into()
    })
}

impl Journal {
    async fn retire_stages(&mut self, root: &Path) -> Result<()> {
        if !self.work.has_effects() {
            return Ok(());
        }
        for track in self.work.audio.values_mut() {
            if let Some(intent) = track.intent.take() {
                retire_stage(&intent, root)?;
            }
        }
        self.save().await
    }

    fn move_member(&mut self, app: &Application, member: &Member, repair: bool) -> Result<JobItem> {
        let path = &member.path;
        let root = &app.root;
        let runtime = tokio::runtime::Handle::current();
        let relative = Path::new(path).strip_prefix(&self.source)?;
        let proposed = Path::new(&self.target).join(relative);
        let proposed = proposed.to_str().context("Invalid album member path")?;
        let mut intent = if let Some(intent) = self.work.audio[path].intent.as_deref() {
            intent.clone()
        } else {
            ensure!(!repair, "Cannot start a new move during reconciliation");
            let intent = match merge_audio::prepare(
                root,
                path,
                &member.media,
                &self.work.anchor,
                proposed,
                &member.identity,
            )? {
                merge_audio::Plan::Ready(intent) => intent,
                merge_audio::Plan::Done(item) => return Ok(item),
            };
            self.work
                .audio
                .get_mut(path)
                .expect("journal member")
                .intent = Some(intent.clone());
            runtime.block_on(self.save()).map_err(|error| {
                queue::Deferred::reconciliation(FileErrorStage::Write, error_message(&error))
            })?;
            *intent
        };
        if let Some(version) = &member.version {
            intent.require_source_stamp(version.changed);
        }
        let mut evidence = intent.activity(root).ok().map(|(evidence, _)| evidence);
        let outcome = if repair {
            merge_audio::reconcile(root, &intent, evidence.as_mut())
        } else {
            merge_audio::apply(root, &intent, evidence.as_mut(), &mut |next| {
                self.work
                    .audio
                    .get_mut(path)
                    .expect("journal member")
                    .intent = Some(Box::new(next.clone()));
                runtime.block_on(self.save())
            })
        }?;
        if outcome.status == ItemStatus::Updated
            && let Some(evidence) = evidence
        {
            app.activity.record_own(root, evidence);
        }
        // The stage callback can replace the saved receipt during apply.
        // Use that receipt when checking both public names before replanning.
        if !repair
            && outcome.reason.as_deref() == Some("destination_exists")
            && let Some(current) = &self.work.audio[path].intent
            && current.still_at_source(root)?
        {
            self.work
                .audio
                .get_mut(path)
                .expect("journal member")
                .intent = None;
            runtime.block_on(self.save()).map_err(|error| {
                queue::Deferred::reconciliation(FileErrorStage::Write, error_message(&error))
            })?;
            // Re-enter under the mutation gate to check the release of any new occupant.
            return Err(ReadChanged.into());
        }
        Ok(outcome)
    }
}
