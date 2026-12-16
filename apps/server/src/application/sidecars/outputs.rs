use super::*;
use crate::infrastructure::{
    filesystem::{attachments::output, links},
    storage::{ArchiveOutputRecord, ManagedLink},
};

mod publication;

const CONFIRMED: &str = "/confirmed/";

fn output_key(branch: MusicBranch, directory: &str) -> String {
    format!("/outputs/{branch:?}/{directory}")
}

// A different job can pick up unfinished work only with the same authority.
fn permits_output(job: &Job, policy: OutputPolicy, anchor: &str) -> bool {
    let Some(options) = &job.archive_music else {
        return false;
    };
    match policy.sidecars {
        Some(MusicBranch::Album) => options.albums.as_ref().is_some_and(|rule| {
            rule.destination.as_deref() == Some(anchor) && rule.primary_output() == policy
        }),
        Some(MusicBranch::Track) => options.tracks.as_ref().is_some_and(|rule| {
            rule.destination.as_deref() == Some(anchor) && rule.primary_output() == policy
        }),
        None => false,
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Output {
    rule: OutputPolicy,
    members: Vec<Member>,
    pending: Option<Pending>,
}

impl Output {
    pub(super) fn clear_pending(&mut self) {
        self.pending = None;
    }

    pub(super) fn for_contribution(rule: OutputPolicy) -> Self {
        Self {
            rule,
            members: Vec::new(),
            pending: None,
        }
    }

    pub(super) async fn mark_finished(&self, app: &Application, job: &str) -> Result<()> {
        for member in &self.members {
            app.store
                .save_job_sidecar_checkpoint(
                    job,
                    &format!("{CONFIRMED}{}", member.target),
                    None,
                    FINISHED,
                )
                .await?;
        }
        Ok(())
    }

    pub(super) fn linked(&self) -> bool {
        self.rule.mode == ArchiveOutput::Link
    }

    fn verify(&self, root: &Path) -> Result<()> {
        for member in &self.members {
            member.verify(root)?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Member {
    pub(super) original: String,
    pub(super) source: String,
    pub(super) target: String,
    pub(super) identity: FileIdentity,
    changed: (i64, i64),
    link: Option<links::Receipt>,
}

impl Member {
    pub(super) fn capture(
        root: &Path,
        original: String,
        source: String,
        target: String,
        expected: FileIdentity,
        link: Option<links::Receipt>,
    ) -> Result<Self> {
        let physical = if link.is_some() { &source } else { &target };
        let changed = attachments::file_change_time(root, physical, &expected)?;
        let member = Self {
            original,
            source,
            target,
            identity: expected,
            changed,
            link,
        };
        member.verify(root)?;
        Ok(member)
    }

    pub(super) fn verify(&self, root: &Path) -> Result<()> {
        let path = if let Some(receipt) = &self.link {
            ensure!(
                receipt.link_path() == self.target
                    && links::verify(root, receipt, &self.source, &self.identity)?,
                "Published music link changed at {:?}",
                self.target
            );
            &self.source
        } else {
            &self.target
        };
        ensure!(
            attachments::file_change_time(root, path, &self.identity)? == self.changed,
            "Published music changed at {path:?}"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Confirmation {
    directory: String,
    policy: OutputPolicy,
    anchor: String,
    member: Member,
    folder: Option<FolderPlan>,
    destination: attachments::Directory,
}

#[derive(Serialize, Deserialize)]
enum Pending {
    Planned(String),
    Copy {
        proposed: String,
        stage: Box<output::Staged>,
    },
    Link {
        proposed: String,
        target: String,
        intent: Box<links::Intent>,
    },
}

impl Application {
    pub(in crate::application) async fn capture_output_sidecars(
        &self,
        job: &Job,
        source: &str,
        identity: &FileIdentity,
        destination: &AlbumDestination,
    ) -> Result<()> {
        let Some(branch) = destination.policy.sidecars else {
            return Ok(());
        };
        let target = &destination.path;
        let anchor = &destination.anchor;
        let folder_plan = destination.folder_plan();
        let directory = self.sidecar_directory(job, source).await?;
        let folder = folder_plan.map_or_else(|| parent(target), |plan| plan.target.as_str());
        if !self
            .source_archive_directory_allowed(job, &directory)
            .await?
            || job.output_ignored(target)
        {
            return Ok(());
        }
        ensure!(
            contains_path(anchor, folder) && contains_path(folder, target),
            "Output outside selected rule"
        );
        let protected =
            Box::pin(self.finish_before_reuse(job, &directory, folder, parent(target))).await?;
        let key = output_key(branch, &directory);
        if self.store.has_job_sidecars(&job.id, &key).await? {
            return Ok(());
        }
        let mut layout = self.capture_source_layout(job, &directory).await?;
        let root = self.root.clone();
        let track = source.to_owned();
        let expected = identity.clone();
        let frozen = job.clone();
        let captured_directory = directory.clone();
        let mut snapshot = spawn_blocking(move || {
            let directory = captured_directory;
            layout.discs = layout.discover(&root, &directory)?;
            let mut snapshot = capture(
                &root,
                &directory,
                &layout.discs,
                &track,
                Some((&directory, AttachmentPolicy::KeepAll)),
                &frozen,
                &protected,
            )?;
            if !snapshot.files.is_empty() {
                ensure!(
                    snapshot
                        .audio
                        .iter()
                        .any(|(path, file)| path == &track && file == &expected),
                    "Source changed while capturing shared files at {track:?}"
                );
                snapshot.capture_music(&frozen, &root, &directory, layout, None)?;
            }
            snapshot.cleanup = None;
            anyhow::Ok(snapshot)
        })
        .await??;
        if job.selection.is_some()
            && let Some(music) = &mut snapshot.music
        {
            let selected = self
                .store
                .selected_archive_paths(&job.id, self.inventory_root_key()?)
                .await?;
            music.selected = Some(
                selected
                    .into_values()
                    .filter(|path| contains_path(&directory, path) && !job.automation_ignores(path))
                    .collect(),
            );
        }
        self.store
            .save_job_sidecars(&job.id, &key, &serde_json::to_string(&snapshot)?)
            .await?;
        Ok(())
    }

    pub(in crate::application) async fn confirm_output_sidecars(
        &self,
        job: &Job,
        original: &str,
        source: &str,
        expected: &FileIdentity,
        destination: &AlbumDestination,
    ) -> Result<()> {
        let policy = destination.policy;
        let Some(branch) = policy.sidecars else {
            return Ok(());
        };
        let target = &destination.path;
        let anchor = &destination.anchor;
        let folder_plan = destination.folder_plan();
        let directory = self.sidecar_directory(job, source).await?;
        let folder = folder_plan.map_or_else(|| parent(target), |plan| plan.target.as_str());
        let ordinary = folder != directory
            && self
                .store
                .has_job_sidecars(&job.id, &output_key(branch, &directory))
                .await?;
        let contribution = branch == MusicBranch::Album
            && folder_plan.is_some()
            && self.expects_album_contribution(job, original).await?;
        if !ordinary && !contribution {
            return Ok(());
        }
        ensure!(
            contains_path(anchor, folder) && contains_path(folder, target),
            "Unapproved output directory"
        );
        let link = if policy.mode == ArchiveOutput::Link {
            let Some(receipt) = self
                .store
                .managed_link(self.inventory_root_key()?, target)
                .await?
                .and_then(|row| row.proven_receipt())
            else {
                return Ok(());
            };
            Some(receipt)
        } else {
            None
        };
        let key = format!("{CONFIRMED}{target}");
        let root = self.root.clone();
        let folder = folder.to_owned();
        let original = original.to_owned();
        let source = source.to_owned();
        let target = target.to_owned();
        let expected = expected.clone();
        let plan = folder_plan.cloned();
        let anchor = anchor.clone();
        let receipt = spawn_blocking(move || {
            let member = Member::capture(&root, original, source, target, expected, link)?;
            anyhow::Ok(Confirmation {
                directory,
                policy,
                anchor,
                member,
                folder: plan,
                destination: attachments::Directory::capture_at(&root, &folder)?,
            })
        })
        .await??;
        if ordinary {
            self.store
                .save_job_sidecars(&job.id, &key, &serde_json::to_string(&receipt)?)
                .await?;
        }
        if contribution && let Some(folder) = receipt.folder {
            self.save_album_contribution_output(
                job,
                receipt.member,
                folder,
                receipt.destination,
                policy,
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn finish_output_sidecars(
        &self,
        job: &Job,
        moves: &BTreeMap<String, BTreeMap<String, Movement>>,
    ) -> Result<()> {
        let mut groups = BTreeMap::<_, Vec<Confirmation>>::new();
        let mut after = CONFIRMED.to_owned();
        while let Some((key, payload, state)) =
            self.store.next_job_sidecars(&job.id, Some(&after)).await?
        {
            check_cancelled()?;
            if !key.starts_with(CONFIRMED) {
                break;
            }
            after = key;
            if state.as_deref() == Some(FINISHED) {
                continue;
            }
            let receipt: Confirmation = serde_json::from_str(&payload)?;
            let group = (
                receipt.directory.clone(),
                receipt.destination.path().to_owned(),
            );
            groups.entry(group).or_default().push(receipt);
        }
        let root_key = self.inventory_root_key()?;
        let mut cursor = None;
        let mut active = FuturesUnordered::new();
        while let Some((source, target, payload)) = self
            .store
            .next_album_work(
                root_key,
                OUTPUTS,
                cursor
                    .as_ref()
                    .map(|(source, target): &(String, String)| (source.as_str(), target.as_str())),
            )
            .await?
        {
            check_cancelled()?;
            let key = (source, target);
            groups.remove(&key);
            let mut work: Work = serde_json::from_str(&payload)?;
            ensure!(
                (&work.source, &work.target) == (&key.0, &key.1),
                "Output work changed"
            );
            cursor = Some(key);
            if work.job != job.id {
                let rule = work.output.as_ref().context("Missing output policy")?.rule;
                if job.selection.is_some()
                    || !contains_path(&job.directory, &work.source)
                    || !self
                        .source_archive_directory_allowed(job, &work.source)
                        .await?
                    || !permits_output(job, rule, &work.anchor)
                    || update_cue(job) != work.update_cue
                {
                    continue;
                }
                for file in &mut work.files {
                    file.work.retry();
                }
            }
            active.push(self.process_track_sidecars(job, work, Some(payload)));
        }
        for ((directory, target), members) in groups {
            check_cancelled()?;
            let rule = members[0].policy;
            let anchor = &members[0].anchor;
            let branch = rule.sidecars.context("Missing attachment owner")?;
            ensure!(
                contains_path(anchor, &target),
                "Unapproved output directory"
            );
            let Some((payload, _)) = self
                .store
                .job_sidecars(&job.id, &output_key(branch, &directory))
                .await?
            else {
                continue;
            };
            let snapshot: Snapshot = serde_json::from_str(&payload)?;
            if snapshot.files.is_empty() && snapshot.notices.is_empty() {
                continue;
            }
            let departures = moves.get(&directory);
            let work = self
                .plan_output_sidecars(job, directory, target, members, snapshot, departures)
                .await?;
            if work.files.is_empty() {
                self.report_output_notices(job, &work).await?;
                continue;
            }
            let saved = self.save_track_sidecars(job, &work, None).await?;
            active.push(self.process_track_sidecars(job, work, Some(saved)));
        }
        while let Some(result) = active.next().await {
            result?;
        }
        Ok(())
    }

    async fn plan_output_sidecars(
        &self,
        job: &Job,
        directory: String,
        target: String,
        members: Vec<Confirmation>,
        mut snapshot: Snapshot,
        departures: Option<&BTreeMap<String, Movement>>,
    ) -> Result<Work> {
        let rule = members[0].policy;
        let anchor = &members[0].anchor;
        let excluded_audio = snapshot.separate_excluded_audio(job);
        let mut work = Work {
            job: job.id.clone(),
            owners: members
                .iter()
                .map(|receipt| receipt.member.original.clone())
                .collect(),
            source: directory,
            target,
            anchor: anchor.to_owned(),
            policy: AttachmentPolicy::KeepAll,
            update_cue: update_cue(job),
            paths: members
                .iter()
                .map(|receipt| (receipt.member.source.clone(), receipt.member.target.clone()))
                .collect(),
            proofs: snapshot.audio,
            excluded_audio,
            files: snapshot.files,
            notices: snapshot.notices,
            cleanup: None,
            source_directory: snapshot.source_directory,
            target_directory: Some(members[0].destination.clone()),
            music: None,
            sheet_scope: None,
            output: None,
            contribution: None,
        };
        // A physical move in this source folder belongs to the other rule.
        // It still makes shared attachments ambiguous if it preceded capture.
        if let Some(departures) = departures {
            work.proofs.retain(|(path, identity)| {
                work.paths.contains_key(path)
                    || departures
                        .get(path)
                        .is_none_or(|movement| movement.identity != *identity)
            });
        }
        if let Some(mut inputs) = snapshot.music {
            inputs.folder = members[0].folder.clone().map(Box::new);
            let root = self.root.clone();
            let mixed = departures.is_some();
            work = spawn_blocking(move || {
                work.plan_protected(&root, inputs, rule, members, mixed);
                work
            })
            .await?;
        }
        Ok(work)
    }

    pub(super) async fn finish_ready_output_sidecars(
        &self,
        job: &Job,
        originals: &[String],
    ) -> Result<()> {
        let Some(options) = &job.archive_music else {
            return Ok(());
        };
        if options
            .albums
            .as_ref()
            .is_none_or(|rule| rule.output == ArchiveOutput::Move)
            && options
                .tracks
                .as_ref()
                .is_none_or(|rule| rule.output == ArchiveOutput::Move)
        {
            return Ok(());
        }
        let may_move = options
            .albums
            .as_ref()
            .is_some_and(|rule| rule.output == ArchiveOutput::Move)
            || options
                .tracks
                .as_ref()
                .is_some_and(|rule| rule.output == ArchiveOutput::Move);
        let mut groups = BTreeMap::<String, BTreeMap<String, Vec<Confirmation>>>::new();
        for original in originals {
            check_cancelled()?;
            for receipt in self.completed_sidecar_outputs(job, original).await? {
                groups
                    .entry(receipt.directory.clone())
                    .or_default()
                    .entry(receipt.destination.path().to_owned())
                    .or_default()
                    .push(receipt);
            }
        }
        let active = FuturesUnordered::new();
        for (directory, targets) in groups {
            active.push(Box::pin(async move {
                // Alternate outputs from the same source share its reservation.
                for (target, members) in targets {
                    if let Some((work, saved)) = Box::pin(self.prepare_ready_output_sidecars(
                        job,
                        directory.clone(),
                        target,
                        members,
                        may_move,
                    ))
                    .await?
                    {
                        Box::pin(self.process_track_sidecars(job, work, Some(saved))).await?;
                    }
                }
                Ok::<(), anyhow::Error>(())
            }));
        }
        active
            .fold(Ok(()), |result, next| std::future::ready(result.and(next)))
            .await
    }

    async fn completed_sidecar_outputs(
        &self,
        job: &Job,
        original: &str,
    ) -> Result<Vec<Confirmation>> {
        let mut receipts = Vec::new();
        for target in self
            .store
            .completed_sidecar_output_paths(&job.id, original)
            .await?
        {
            let key = format!("{CONFIRMED}{target}");
            let Some((payload, None)) = self.store.job_sidecars(&job.id, &key).await? else {
                continue;
            };
            let receipt: Confirmation = serde_json::from_str(&payload)?;
            if receipt.member.original == original && receipt.member.target == target {
                receipts.push(receipt);
            }
        }
        Ok(receipts)
    }

    async fn prepare_ready_output_sidecars(
        &self,
        job: &Job,
        directory: String,
        target: String,
        mut members: Vec<Confirmation>,
        may_move: bool,
    ) -> Result<Option<(Work, String)>> {
        let _guard = self.mutation.lock().await;
        check_cancelled()?;
        let rule = members[0].policy;
        let anchor = members[0].anchor.clone();
        let branch = rule.sidecars.context("Missing attachment owner")?;
        if !permits_output(job, rule, &anchor)
            || !contains_path(&anchor, &target)
            || job.output_ignored(&target)
            || !self
                .source_archive_directory_allowed(job, &directory)
                .await?
            || self
                .store
                .album_work(self.inventory_root_key()?, OUTPUTS, &directory, &target)
                .await?
                .is_some()
        {
            return Ok(None);
        }
        let Some((payload, _)) = self
            .store
            .job_sidecars(&job.id, &output_key(branch, &directory))
            .await?
        else {
            return Ok(None);
        };
        let snapshot: Snapshot = serde_json::from_str(&payload)?;
        if snapshot.music.is_none() || snapshot.files.is_empty() {
            return Ok(None);
        }
        // Close the original source set. A preceding attempt can already
        // have confirmed some members that are absent from this partition.
        let mut confirmed = members
            .iter()
            .map(|receipt| receipt.member.source.clone())
            .collect::<BTreeSet<_>>();
        for (path, _) in &snapshot.audio {
            if snapshot.requested(path) && !confirmed.contains(path) {
                let Some(receipt) = self
                    .completed_sidecar_outputs(job, path)
                    .await?
                    .into_iter()
                    .find(|receipt| {
                        receipt.member.source == *path
                            && receipt.directory == directory
                            && receipt.destination.path() == target
                    })
                else {
                    return Ok(None);
                };
                confirmed.insert(receipt.member.source.clone());
                members.push(receipt);
            }
        }
        if members.iter().any(|receipt| {
            receipt.directory != directory
                || receipt.policy != rule
                || receipt.anchor != anchor
                || receipt.destination.path() != target
                || !snapshot.requested(&receipt.member.source)
        }) || snapshot
            .audio
            .iter()
            .any(|(path, _)| snapshot.requested(path) && !confirmed.contains(path))
        {
            return Ok(None);
        }
        let mut departures = BTreeMap::new();
        if may_move {
            // A source may already have departed before this output captured
            // its snapshot. Its move still makes the shared files ambiguous.
            let Some(moves) = self
                .store
                .settled_sidecar_departures(&job.id, &directory)
                .await?
            else {
                return Ok(None);
            };
            for movement in moves {
                if self.captured_directory(job, &movement.source).await? == directory {
                    departures.insert(
                        movement.source,
                        Movement {
                            original: movement.original,
                            target: movement.target,
                            identity: movement.identity,
                        },
                    );
                }
            }
        }
        let departures = (!departures.is_empty()).then_some(&departures);
        let work = self
            .plan_output_sidecars(job, directory, target, members, snapshot, departures)
            .await?;
        if work.files.is_empty() {
            return Ok(None);
        }
        let saved = self.save_track_sidecars(job, &work, None).await?;
        Ok(Some((work, saved)))
    }

    async fn report_output_notices(&self, job: &Job, work: &Work) -> Result<()> {
        for owner in &work.owners {
            self.store
                .add_job_attachments(&job.id, owner, &work.notices, false)
                .await?;
        }
        Ok(())
    }
}

impl Work {
    fn plan_protected(
        &mut self,
        root: &Path,
        mut inputs: music::Inputs,
        rule: OutputPolicy,
        members: Vec<Confirmation>,
        mixed: bool,
    ) {
        let album = !mixed && music::same_album(root, &self.proofs).unwrap_or(false);
        let complete = self.proofs.iter().all(|(path, _)| {
            self.paths.contains_key(path)
                || inputs
                    .selected
                    .as_ref()
                    .is_some_and(|paths| !paths.contains(path))
        });
        let captured = self.proofs.iter().all(|(path, expected)| {
            attachments::file_change_time(root, path, expected)
                .is_ok_and(|time| inputs.captured.get(path) == Some(&time))
        }) && members.iter().all(|receipt| {
            receipt.destination.verify(root).is_ok()
                && receipt.member.verify(root).is_ok()
                && inputs.captured.contains_key(&receipt.member.source)
                && receipt.policy == rule
                && receipt.anchor == self.anchor
        });
        self.files.retain(|file| {
            let reason = if !captured {
                Some("The original album or its published audio changed before attachment processing")
            } else if album && !complete {
                Some("Some requested album members have no verified output in this folder")
            } else if attachments::ordinary(&file.path) && !album {
                Some("Shared attachment has no unambiguous source album")
            } else if !attachments::ordinary(&file.path)
                && file.work.cue_references().is_some_and(|paths| !paths.iter().any(|path| self.paths.contains_key(path))) {
                Some("The CUE has no confirmed audio in this output folder")
            } else {
                None
            };
            if let Some(message) = reason {
                self.notices.push(retained(&file.path, message));
            }
            reason.is_none()
        });
        inputs.album = album;
        let subset = self.proofs.len() != self.paths.len();
        for (path, _) in &self.proofs {
            if inputs
                .selected
                .as_ref()
                .is_some_and(|paths| !paths.contains(path))
            {
                self.paths
                    .entry(path.clone())
                    .or_insert_with(|| path.clone());
            }
        }
        self.plan_music(root, inputs, subset);
        for file in &mut self.files {
            if !attachments::ordinary(&file.path) {
                let destination = music::disc_route(&file.path, &self.source, &self.paths)
                    .map_or(&self.target[..], |(_, target)| target);
                file.destination = Some(destination.to_owned());
            }
        }
        self.output = Some(Output {
            rule,
            members: members.into_iter().map(|receipt| receipt.member).collect(),
            pending: None,
        });
    }
}
