use super::*;

impl Application {
    /// A later archive may already have moved the outputs again. Only retire
    /// the old journal. Never apply its cleanup plan to the new locations.
    pub(super) async fn retire_relocated_inputs(
        &self,
        job: &Job,
        source: &str,
        anchor: &str,
        saved: &str,
        inputs: &GroupInputs,
    ) -> Result<bool> {
        let Some(directory) = inputs.retirable_directory(job, source, anchor) else {
            return Ok(false);
        };
        if inputs.planned.len() != inputs.snapshot.audio.len() {
            return Ok(false);
        }
        let key = self.inventory_root_key()?;
        let mut outputs = Vec::new();
        let mut relocated = false;
        for plan in inputs.planned.values() {
            check_cancelled()?;
            let current = self
                .store
                .archived_location(key, &plan.physical, &plan.target)
                .await?
                .unwrap_or_else(|| plan.target.clone());
            if !contains_path(anchor, &current) {
                return Ok(false);
            }
            relocated |= current != plan.target;
            outputs.push((
                plan.target.clone(),
                current,
                plan.physical.clone(),
                plan.identity.clone(),
            ));
        }
        if !relocated {
            return Ok(false);
        }

        let root = self.root.clone();
        let directory = directory.clone();
        let verified = spawn_blocking(move || -> Result<bool> {
            let scan = ScanRoot::open(&root)?;
            for (planned, current, physical, identity) in outputs {
                if planned != current && !matches!(scan.exact(&planned)?, ScanPath::Missing(_)) {
                    return Ok(false);
                }
                let ScanPath::Audio(stamp) = scan.exact(&current)? else {
                    return Ok(false);
                };
                if stamp.file_identity() != &identity || stamp.physical_identity() != physical {
                    return Ok(false);
                }
            }
            scan.recheck()?;
            directory.is_empty(&root)
        })
        .await?;
        // Preserve the original per-album diagnostic if verification fails.
        if !matches!(verified, Ok(true)) {
            return Ok(false);
        }
        ensure!(
            self.store
                .finish_album_work(key, INPUTS, source, anchor, saved)
                .await?,
            "Album checkpoint changed during recovery at {source:?}"
        );
        Ok(true)
    }
}

impl GroupInputs {
    fn retirable_directory(
        &self,
        job: &Job,
        source: &str,
        anchor: &str,
    ) -> Option<&attachments::Directory> {
        let snapshot = &self.snapshot;
        let directory = snapshot.source_directory.as_ref()?;
        if self.owner == job.id
            || job.selection.is_some()
            || source.is_empty()
            || directory.path() != source
            || snapshot.music.is_none()
            || !snapshot.files.is_empty()
            || !snapshot.notices.is_empty()
            || snapshot.is_subset()
            || snapshot.audio.is_empty()
            || self.planned.is_empty()
        {
            return None;
        }
        let mut matched = 0;
        for (path, identity) in &snapshot.audio {
            if !contains_path(source, path) {
                return None;
            }
            if let Some(plan) = self.planned.get(path) {
                if plan.replacement.is_some()
                    || plan.identity != *identity
                    || !contains_path(anchor, &plan.target)
                {
                    return None;
                }
                matched += 1;
            }
        }
        (matched == self.planned.len()).then_some(directory)
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchiveReview {
    source: String,
    tracks: Vec<String>,
    revision: String,
}

impl Application {
    /// Re-read the exact journal and verify the original folder under the
    /// mutation lock on both preview and confirmation. No file is modified.
    pub(crate) async fn review_archive(
        &self,
        job: &Job,
        row: &str,
        confirmation: Option<&ArchiveReview>,
    ) -> Result<Option<ArchiveReview>> {
        let Some(options) = group_options(job) else {
            return Ok(None);
        };
        let _guard = self.mutation.lock().await;
        let key = self.inventory_root_key()?;
        let anchor = &options.destination;
        let Some(source) = self.store.failed_album_source(key, &job.id, row).await? else {
            return Ok(None);
        };
        if !contains_path(&job.directory, &source)
            || !self.source_archive_directory_allowed(job, &source).await?
        {
            return Ok(None);
        }
        let Some(saved) = self.store.album_work(key, INPUTS, &source, anchor).await? else {
            return Ok(None);
        };
        let inputs: GroupInputs = serde_json::from_str(&saved)?;
        let Some(directory) = inputs.retirable_directory(job, &source, anchor).cloned() else {
            return Ok(None);
        };
        if let Some(owner) = self.store.snapshot(&inputs.owner).await?
            && (!owner.status.is_terminal() || owner.created_at > job.created_at)
        {
            return Ok(None);
        }
        let review = ArchiveReview {
            source,
            tracks: inputs
                .snapshot
                .audio
                .iter()
                .map(|(path, _)| {
                    inputs
                        .planned
                        .get(path)
                        .map_or(path, |plan| &plan.target)
                        .clone()
                })
                .collect(),
            revision: blake3::hash(saved.as_bytes()).to_hex().to_string(),
        };
        if confirmation.is_some_and(|expected| expected != &review) {
            return Ok(None);
        }
        let root = self.root.clone();
        let empty = spawn_blocking(move || directory.is_empty(&root)).await?;
        if !matches!(empty, Ok(true)) {
            return Ok(None);
        }
        if confirmation.is_some()
            && !self
                .store
                .finish_album_work(key, INPUTS, &review.source, anchor, &saved)
                .await?
        {
            return Ok(None);
        }
        Ok(Some(review))
    }
}
