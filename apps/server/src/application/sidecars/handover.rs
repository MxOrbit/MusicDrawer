use super::*;
use std::path::PathBuf;

fn blocked(directory: &str, detail: impl std::fmt::Display) -> anyhow::Error {
    DestinationPending(format!(
        "Cannot reuse {directory:?} before its previous album's attachments have been secured: {detail}"
    )).into()
}

fn covers(directory: &Path, path: &Path) -> bool {
    if directory.as_os_str().is_empty() {
        path.parent() == Some(directory)
    } else {
        path.starts_with(directory)
    }
}

fn claims(kind: &str, payload: &str) -> Result<BTreeSet<PathBuf>> {
    let files = match kind {
        SHEETS | GROUP | OUTPUTS => serde_json::from_str::<Work>(payload)?.files,
        "managed_link_retarget" => return Ok(BTreeSet::new()),
        INPUTS => serde_json::from_str::<GroupInputs>(payload)?.snapshot.files,
        _ => anyhow::bail!("Unknown pending album operation {kind:?}"),
    };
    Ok(files
        .iter()
        .flat_map(|file| file.work.pending_paths())
        .map(normalized_path)
        .collect())
}

impl Application {
    pub(super) async fn check_pending_claims(&self, source: &str, target: &str) -> Result<()> {
        let rows = self
            .store
            .overlapping_album_work(self.inventory_root_key()?, &[source, target])
            .await?;
        let from = normalized_path(source);
        let to = normalized_path(target);
        for (kind, owner, _, saved) in rows {
            let paths = claims(&kind, &saved).map_err(|error| blocked(target, error))?;
            if let Some(path) = paths
                .iter()
                .find(|path| covers(&from, path) || covers(&to, path))
            {
                return Err(blocked(
                    target,
                    format!("attachment {path:?} is reserved by {kind} from {owner:?}"),
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn finish_before_reuse(
        &self,
        job: &Job,
        incoming: &str,
        directory: &str,
        member_directory: &str,
    ) -> Result<BTreeSet<PathBuf>> {
        let key = self.inventory_root_key()?;
        let rows = self
            .store
            .overlapping_album_work(key, &[incoming, directory])
            .await?;
        let destination = normalized_path(directory);
        let member = normalized_path(member_directory);
        let mut protected = BTreeSet::new();
        let mut pending = Vec::new();
        for (kind, source, target, saved) in rows {
            if kind == "managed_link_retarget" {
                continue;
            }
            if directory != incoming && source == directory && !directory.is_empty() {
                pending.push((kind, target, saved));
                continue;
            }
            if source == incoming
                && kind == INPUTS
                && serde_json::from_str::<GroupInputs>(&saved)?.owner == job.id
            {
                continue;
            }
            let paths = claims(&kind, &saved).map_err(|error| blocked(directory, error))?;
            if directory != incoming
                && let Some(path) = paths.iter().find(|path| {
                    covers(&destination, path) || path.parent() == Some(member.as_path())
                })
            {
                return Err(blocked(
                    directory,
                    format!("attachment {path:?} is reserved by {source:?}"),
                ));
            }
            protected.extend(paths);
        }
        if pending.is_empty() {
            return Ok(protected);
        }
        let Some(options) = group_options(job) else {
            return Err(blocked(
                directory,
                "pending album work outside the current rule",
            ));
        };
        let [(kind, target, saved)] = pending.as_slice() else {
            return Err(blocked(
                directory,
                "multiple unfinished companion operations",
            ));
        };
        match kind.as_str() {
            INPUTS if target == &options.destination => {
                let inputs: GroupInputs = serde_json::from_str(saved)?;
                if let Some((work, payload)) = self
                    .promote_displaced(job, directory, target, inputs, saved)
                    .await?
                {
                    self.finish_displaced(job, work, payload, &options).await?;
                }
            }
            GROUP => {
                let work: Work = serde_json::from_str(saved)?;
                if work.source != directory
                    || work.target != *target
                    || work.anchor != options.destination
                    || !contains_path(&options.destination, target)
                    || work.music.is_none()
                {
                    return Err(blocked(
                        directory,
                        "pending album work outside the authorized destination",
                    ));
                }
                self.finish_displaced(job, work, saved.clone(), &options)
                    .await?;
            }
            _ => {
                return Err(blocked(
                    directory,
                    "pending work belongs to another destination or operation",
                ));
            }
        }
        Ok(protected)
    }

    async fn promote_displaced(
        &self,
        job: &Job,
        directory: &str,
        anchor: &str,
        inputs: GroupInputs,
        saved: &str,
    ) -> Result<Option<(Work, String)>> {
        if inputs.snapshot.music.is_none()
            || (inputs.owner != job.id
                && (job.selection.is_some() || !contains_path(&job.directory, directory)))
            || !self
                .source_archive_directory_allowed(job, directory)
                .await?
        {
            return Err(blocked(
                directory,
                "pending source outside the authorized scope",
            ));
        }
        let root = self.root.clone();
        let (mut inputs, observed) = spawn_blocking(move || {
            let observed = inputs.observe(&root);
            (inputs, observed)
        })
        .await?;
        let mut observed = match observed {
            Ok(observed) => observed,
            Err(error) => {
                if self
                    .retire_relocated_inputs(job, directory, anchor, saved, &inputs)
                    .await?
                {
                    return Ok(None);
                }
                return Err(blocked(directory, error_message(&error)));
            }
        };
        let target = inputs
            .snapshot
            .pinned_target
            .as_deref()
            .context("Missing displaced album target")?;
        if observed.is_empty()
            || !contains_path(anchor, target)
            || inputs
                .snapshot
                .audio
                .iter()
                .any(|(path, _)| inputs.snapshot.requested(path) && !observed.contains_key(path))
            || !inputs.matches_target(target, &observed)
        {
            return Err(blocked(
                directory,
                "the previous album has unfinished or divergent outputs",
            ));
        }
        let mut owners = Vec::new();
        for (original, source, output, identity) in self.store.job_file_moves(&job.id).await? {
            if let Some(movement) = observed.get_mut(&source) {
                if movement.target != output || movement.identity != identity {
                    return Err(blocked(directory, "a move receipt no longer matches"));
                }
                movement.original.clone_from(&original);
                owners.push(original);
            }
        }
        if inputs.owner == job.id && owners.len() != observed.len() {
            return Err(blocked(directory, "missing a verified audio move receipt"));
        }
        // Pin the directory for its incoming album before the durable handover.
        if let Some(cleanup) = &mut inputs.snapshot.cleanup {
            cleanup.protect(&[directory.to_owned()]);
        }
        self.promote_observed_group(job, directory, anchor, saved, inputs, observed, owners)
            .await
            .map(Some)
    }

    async fn finish_displaced(
        &self,
        job: &Job,
        mut work: Work,
        mut saved: String,
        options: &GroupOptions,
    ) -> Result<()> {
        if !self
            .source_archive_directory_allowed(job, &work.source)
            .await?
            || work.job != job.id
                && (job.selection.is_some() || !contains_path(&job.directory, &work.source))
        {
            return Err(blocked(
                &work.source,
                "recovery outside the authorized scope",
            ));
        }
        if work.job != job.id {
            work.retry_group(job, options);
        }
        if let Some(cleanup) = &mut work.cleanup {
            cleanup.protect(std::slice::from_ref(&work.source));
            self.protect_directories(job, &work.source, cleanup).await?;
        }
        while !work.complete() {
            check_cancelled()?;
            if work.next_path().is_none() && work.files.iter().any(|file| !file.work.complete()) {
                return Err(blocked(
                    &work.source,
                    "a companion is still pending recovery",
                ));
            }
            let path = work.next_path().unwrap_or(&work.source).to_owned();
            let (returned, step) = self.advance_sidecars(job, work).await?;
            work = returned;
            match step {
                Err(error) if error.is::<MoveBusy>() => {
                    return Err(Deferred::busy_path(
                        filesystem::activity::busy_path(&error).unwrap_or(&path),
                    ));
                }
                Err(error) => return Err(blocked(&work.source, error_message(&error))),
                Ok(_) => saved = self.save_track_sidecars(job, &work, Some(&saved)).await?,
            }
        }
        self.report_sidecars(job, work, Some(&saved), None).await
    }
}
