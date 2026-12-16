use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{Result, ensure};
use futures_util::FutureExt;

use super::{
    Application, Input, Job, JobItem, MusicRun, checkpoints, directory, failures::Issue, queue,
    selection::Selections,
};
use crate::{
    domain::{
        admission::normalized_path,
        diagnostics::FileErrorStage,
        organization::{ArchiveOutput, MusicArchiveOptions, MusicBranch},
    },
    infrastructure::{audio, discovery, storage::ArchiveCheckpoint},
};

const STAGE: &str = "unresolved_input";
type Inputs = BTreeMap<String, Arc<Input>>;

pub(super) struct WaitingObservation {
    version: String,
    pub(super) members: Vec<String>,
}

impl Application {
    pub(super) async fn unresolved_comparisons(
        &self,
        job: &Job,
        paths: &[String],
        inputs: &Inputs,
        selections: &Selections,
    ) -> Result<Vec<String>> {
        let mut unresolved = Vec::new();
        for path in paths
            .iter()
            .filter(|path| !inputs.contains_key(*path) && !selections.protects_path(path))
        {
            queue::check_cancelled()?;
            if self.source_path_owned(job, path).await?
                && !self.store.has_input_item(&job.id, path).await?
                && self.store.file_intent(&job.id, path).await?.is_none()
                && (job.origin.is_none() || !self.store.deferred_file(&job.id, path).await?)
            {
                unresolved.push(path.clone());
            }
        }
        Ok(unresolved)
    }

    pub(super) async fn saved_wait_versions(
        &self,
        job: &Job,
    ) -> Result<BTreeMap<String, WaitingObservation>> {
        let mut versions = BTreeMap::new();
        let mut after = None;
        loop {
            queue::check_cancelled()?;
            let page = self
                .store
                .archive_checkpoint_page(&job.id, STAGE, after.as_deref(), checkpoints::PAGE as i64)
                .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.key.clone());
            for row in page {
                versions.insert(
                    row.key,
                    WaitingObservation {
                        version: row.version,
                        members: serde_json::from_str(&row.payload)?,
                    },
                );
            }
        }
        Ok(versions)
    }

    pub(super) async fn wait_version_current(
        &self,
        job: &Job,
        original: &str,
        input: &Input,
        expected: &WaitingObservation,
    ) -> Result<bool> {
        let root = self.root.clone();
        let observed = input.clone();
        let ignored = job.output_ignore();
        let current = queue::interruptible(queue::spawn_publication(move || {
            checkpoints::input_version(&root, &observed, &ignored)
        }))
        .await??;
        if current.as_deref().ok() == Some(expected.version.as_str()) {
            return Ok(true);
        }
        self.block_waiting_peers(job, original, expected).await?;
        let item = JobItem::failed(input.member.path.clone(), "archive_selection_changed")
            .with_file_error(
                FileErrorStage::Verify,
                "A waiting candidate changed after other archive groups became ready".into(),
            );
        self.put_observed_item(&job.id, original, input.member.file_id.as_deref(), item)
            .await?;
        Ok(false)
    }

    pub(super) async fn block_waiting_peers(
        &self,
        job: &Job,
        original: &str,
        expected: &WaitingObservation,
    ) -> Result<()> {
        for peer in expected
            .members
            .iter()
            .filter(|peer| peer.as_str() != original)
        {
            if !self.store.has_input_item(&job.id, peer).await? {
                let issue = Issue::blocked(vec![original.to_owned()]);
                self.put_input_item(&job.id, peer, issue.item(peer.to_owned()))
                    .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn early_archive_groups(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        paths: &[String],
        inputs: &Inputs,
        selections: &Selections,
    ) -> Result<Vec<String>> {
        if [MusicBranch::Album, MusicBranch::Track]
            .into_iter()
            .all(|branch| !super::inputs::compares_copies(options, branch))
        {
            return Ok(Vec::new());
        }
        let source = normalized_path(&job.directory);
        let separate = |destination: Option<&str>| {
            destination.is_some_and(|destination| {
                let destination = normalized_path(destination);
                !destination.starts_with(&source) && !source.starts_with(&destination)
            })
        };
        if options.albums.as_ref().is_some_and(|rule| {
            !separate(rule.destination.as_deref())
                || rule
                    .additional_directory
                    .as_deref()
                    .is_some_and(|dir| !separate(Some(dir)))
                || rule.output == ArchiveOutput::Move
                    && rule.unit_selection.move_directory().is_some()
        }) || options.tracks.as_ref().is_some_and(|rule| {
            !separate(rule.destination.as_deref())
                || rule.output == ArchiveOutput::Move
                    && rule.unit_selection.move_directory().is_some()
        }) {
            return Ok(Vec::new());
        }
        let unresolved = self
            .unresolved_comparisons(job, paths, inputs, selections)
            .await?;
        if unresolved.is_empty()
            || !self
                .store
                .archive_selection_anchors(&job.id)
                .await?
                .is_empty()
        {
            return Ok(Vec::new());
        }
        let mut preview = inputs.clone();
        let mut versions = BTreeMap::new();
        for original in &unresolved {
            let Some((input, version)) = self
                .probe_waiting_route(job, options, original)
                .boxed()
                .await?
            else {
                return Ok(Vec::new());
            };
            if input.branch == Some(MusicBranch::Track)
                && !options.tracks.as_ref().is_some_and(|rule| {
                    input.member.media.cache.as_ref().is_some_and(|cache| {
                        rule.target(&input.member.path, &input.member.media, &cache.albums)
                            .is_ok()
                    })
                })
            {
                return Ok(Vec::new());
            }
            preview.insert(original.clone(), Arc::new(input));
            versions.insert(original.clone(), version);
        }
        if preview
            .values()
            .any(|input| !normalized_path(&input.member.path).starts_with(&source))
        {
            return Ok(Vec::new());
        }
        let source_directories = preview
            .iter()
            .map(|(original, input)| {
                (
                    original.clone(),
                    normalized_path(directory(&input.member.path)),
                )
            })
            .collect::<BTreeMap<_, _>>();
        // This run only describes dependency ranges. Its unguarded observations
        // never reach a selection, inventory write or file operation.
        let ordered = preview.keys().cloned().collect::<Vec<_>>();
        let preview = MusicRun::new(
            preview,
            &ordered,
            job,
            options,
            BTreeMap::new(),
            BTreeMap::new(),
            &self.telemetry,
        );
        let groups = preview.selection_groups(job, &ordered);
        let partitions = preview.publication_partitions(job, &groups);
        let waiting = unresolved
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        let mut affected = BTreeSet::new();
        let mut occupied = BTreeSet::new();
        for (index, group) in partitions.iter().enumerate() {
            if group
                .iter()
                .any(|&i| groups[i].iter().any(|path| waiting.contains(path.as_str())))
            {
                affected.insert(index);
                occupied.extend(
                    group
                        .iter()
                        .flat_map(|&i| &groups[i])
                        .filter_map(|path| source_directories.get(path).cloned()),
                );
            }
        }
        // Moving an audio file can change the ownership of another basename's
        // lyrics in the same directory. Keep these paths with the waiting group.
        loop {
            let count = affected.len();
            for (index, group) in partitions.iter().enumerate() {
                if !affected.contains(&index)
                    && group.iter().flat_map(|&i| &groups[i]).any(|path| {
                        source_directories
                            .get(path)
                            .is_some_and(|parent| occupied.contains(parent))
                    })
                {
                    affected.insert(index);
                    occupied.extend(
                        group
                            .iter()
                            .flat_map(|&i| &groups[i])
                            .filter_map(|path| source_directories.get(path).cloned()),
                    );
                }
            }
            if count == affected.len() {
                break;
            }
        }
        let early = partitions
            .iter()
            .enumerate()
            .filter(|(index, _)| !affected.contains(index))
            .flat_map(|(_, group)| group.iter().flat_map(|&i| groups[i].iter().cloned()))
            .collect::<Vec<_>>();
        if !early.is_empty() {
            // These routes justified publishing other groups. Preserve the
            // same boundary across a crash before the held input is read.
            let mut rows = Vec::new();
            for group in &groups {
                for key in group {
                    if let Some(version) = versions.remove(key) {
                        rows.push(ArchiveCheckpoint {
                            key: key.clone(),
                            version,
                            payload: serde_json::to_string(group)?,
                        });
                    }
                }
            }
            self.store
                .save_archive_checkpoint_page(&job.id, STAGE, &rows)
                .await?;
        }
        Ok(early)
    }

    async fn probe_waiting_route(
        &self,
        job: &Job,
        options: &MusicArchiveOptions,
        original: &str,
    ) -> Result<Option<(Input, String)>> {
        let resolved = match self.resolve_job_path(job, original).await {
            Ok(Ok(resolved)) => resolved,
            Ok(Err(_)) => return Ok(None),
            Err(error) if error.is::<queue::Deferred>() => return Ok(None),
            Err(error) => return Err(error),
        };
        let root = self.root.clone();
        let path = resolved.path.clone();
        let expected = resolved.identity.clone();
        let ignored = job.output_ignore();
        let read = queue::interruptible(queue::spawn_publication(move || {
            let before = checkpoints::version(&root, &path, &expected, &ignored)?;
            let (media, identity) = audio::read_with_identity(&root, &path)?;
            let observed = discovery::observe_file(&root, &path, &expected)?;
            let after = checkpoints::version(&root, &path, &expected, &ignored)?;
            ensure!(
                before == after && identity == expected,
                discovery::ReadChanged
            );
            anyhow::Ok((media, observed, before))
        }))
        .await??;
        let Ok((media, observed, version)) = read else {
            return Ok(None);
        };
        let input = self
            .describe_music_input(
                options,
                resolved.path,
                resolved.identity,
                media,
                observed,
                None,
            )
            .await?;
        Ok(Some((input, version)))
    }
}
