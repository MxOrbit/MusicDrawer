use super::*;
use std::path::PathBuf;

fn blocked(directory: &str, detail: impl std::fmt::Display) -> anyhow::Error {
    DestinationPending(format!(
        "Cannot reuse {directory:?} before its previous album's attachments have been secured: {detail}"
    )).into()
}

#[derive(Deserialize)]
struct ArchivedAlbum {
    companions: CompanionWork,
}

#[derive(Deserialize)]
struct JournalOwner {
    token: Option<String>,
    job: Option<String>,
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
        "archive_albums" => {
            let work: ArchivedAlbum = serde_json::from_str(payload)?;
            return Ok(work
                .companions
                .pending_paths()
                .map(normalized_path)
                .collect());
        }
        _ => anyhow::bail!("Unknown pending album operation {kind:?}"),
    };
    Ok(files
        .iter()
        .flat_map(|file| file.work.pending_paths())
        .map(normalized_path)
        .collect())
}

impl Application {
    pub(in crate::application) async fn check_archive_handover(
        &self,
        source: &str,
        target: &str,
        token: Option<&str>,
    ) -> Result<()> {
        self.check_pending_claims(source, target, "archive_albums", token)
            .await
    }

    pub(super) async fn check_pending_claims(
        &self,
        source: &str,
        target: &str,
        current_kind: &str,
        current_id: Option<&str>,
    ) -> Result<()> {
        let rows = self
            .store
            .overlapping_album_work(self.inventory_root_key()?, &[source, target])
            .await?;
        let from = normalized_path(source);
        let to = normalized_path(target);
        let mut found = false;
        for (kind, owner, destination, saved) in rows {
            if kind == current_kind && owner == source && destination == target {
                let prior: JournalOwner =
                    serde_json::from_str(&saved).map_err(|error| blocked(target, error))?;
                let recorded = if kind == GROUP {
                    prior.job
                } else {
                    prior.token
                };
                if current_id.is_some() && recorded.as_deref() == current_id {
                    found = true;
                    continue;
                }
                return Err(blocked(target, "the active archive checkpoint changed"));
            }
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
        if current_id.is_some() && !found {
            return Err(blocked(target, "missing active archive checkpoint"));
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
            INPUTS if target == options.destination => {
                let inputs: GroupInputs = serde_json::from_str(saved)?;
                let (work, payload) = self
                    .promote_displaced(job, directory, target, inputs, saved)
                    .await?;
                self.finish_displaced(job, work, payload).await?;
            }
            GROUP => {
                let work: Work = serde_json::from_str(saved)?;
                if work.source != directory
                    || work.target != *target
                    || work.anchor != options.destination
                    || !contains_path(options.destination, target)
                    || !accepts_group(job, work.music.is_some())
                {
                    return Err(blocked(
                        directory,
                        "pending album work outside the authorized destination",
                    ));
                }
                self.finish_displaced(job, work, saved.clone()).await?;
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
    ) -> Result<(Work, String)> {
        if !accepts_group(job, inputs.snapshot.music.is_some())
            || (inputs.owner != job.id
                && (job.selection.is_some() || !contains_path(&job.directory, directory)))
            || !self.source_path_owned(job, directory).await?
        {
            return Err(blocked(
                directory,
                "pending source outside the authorized scope",
            ));
        }
        let root = self.root.clone();
        let (inputs, observed) = spawn_blocking(move || {
            let observed = inputs.observe(&root);
            (inputs, observed)
        })
        .await?;
        let mut observed = observed.map_err(|error| blocked(directory, error_message(&error)))?;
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
            || observed.iter().any(|(path, moved)| {
                inputs
                    .planned
                    .get(path)
                    .and_then(|plan| plan.album.as_deref())
                    .unwrap_or_else(|| parent(&moved.target))
                    != target
            })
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
        let target = target.to_owned();
        let mut work = self
            .plan_track_sidecars(
                job,
                directory.to_owned(),
                target.clone(),
                observed,
                inputs.snapshot,
            )
            .await?;
        if owners.is_empty() {
            work.job = inputs.owner;
        } else {
            work.owners = owners;
        }
        if let Some(cleanup) = &mut work.cleanup {
            cleanup.protect(&[directory.to_owned()]);
            self.protect_directories(job, cleanup).await?;
        }
        let payload = serde_json::to_string(&work)?;
        ensure!(
            self.store
                .promote_group_inputs(
                    self.inventory_root_key()?,
                    directory,
                    anchor,
                    saved,
                    &target,
                    &payload,
                )
                .await?,
            "Concurrent album handover at {directory:?}"
        );
        Ok((work, payload))
    }

    async fn finish_displaced(&self, job: &Job, mut work: Work, mut saved: String) -> Result<()> {
        if !self.source_path_owned(job, &work.source).await?
            || work.job != job.id
                && (job.selection.is_some() || !contains_path(&job.directory, &work.source))
        {
            return Err(blocked(
                &work.source,
                "recovery outside the authorized scope",
            ));
        }
        if work.job != job.id {
            work.retry_group(job, group_options(job).context("Missing album options")?);
        }
        if let Some(cleanup) = &mut work.cleanup {
            cleanup.protect(std::slice::from_ref(&work.source));
            self.protect_directories(job, cleanup).await?;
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
