use super::*;

impl Application {
    /// Called after a publication partition releases its audio workers and
    /// settles their file intents. The original sidecar evidence must also
    /// close before a source directory can enter attachment work.
    pub(in crate::application) async fn finish_ready_archive_sidecars(
        &self,
        job: &Job,
        originals: &[String],
    ) -> Result<()> {
        check_cancelled()?;
        if let Some(options) = group_options(job) {
            let moves = self
                .store
                .completed_sidecar_moves(&job.id, originals)
                .await?;
            let mut directories = BTreeSet::new();
            let mut captured = BTreeMap::new();
            for movement in moves {
                let directory = match captured.entry(parent(&movement.source).to_owned()) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.captured_directory(job, &movement.source).await?)
                    }
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                };
                directories.insert(directory.clone());
            }
            let active = FuturesUnordered::new();
            for directory in directories {
                let anchor = &options.destination;
                active.push(Box::pin(async move {
                    if let Some((work, payload)) =
                        Box::pin(self.promote_ready_move_sidecars(job, &directory, anchor)).await?
                    {
                        Box::pin(self.process_track_sidecars(job, work, Some(payload))).await?;
                    }
                    Ok::<(), anyhow::Error>(())
                }));
            }
            active
                .fold(Ok(()), |result, next| std::future::ready(result.and(next)))
                .await?;
        }
        Box::pin(self.finish_ready_output_sidecars(job, originals)).await?;
        Box::pin(self.finish_ready_album_contributions(job, originals)).await
    }

    async fn promote_ready_move_sidecars(
        &self,
        job: &Job,
        source: &str,
        anchor: &str,
    ) -> Result<Option<(Work, String)>> {
        let _guard = self.mutation.lock().await;
        check_cancelled()?;
        let root_key = self.inventory_root_key()?;
        let Some(saved) = self
            .store
            .album_work(root_key, INPUTS, source, anchor)
            .await?
        else {
            return Ok(None);
        };
        let inputs: GroupInputs = serde_json::from_str(&saved)?;
        let Some(target) = inputs.snapshot.pinned_target.as_deref() else {
            return Ok(None);
        };
        if inputs.owner != job.id
            || inputs.snapshot.music.is_none()
            || source == target
            || job.output_ignored(target)
            || !self.source_archive_directory_allowed(job, source).await?
        {
            return Ok(None);
        }
        let mut receipts = BTreeMap::new();
        for (path, identity) in &inputs.snapshot.audio {
            if !inputs.snapshot.requested(path) {
                continue;
            }
            let Some(plan) = inputs.planned.get(path) else {
                return Ok(None);
            };
            let Some(receipt) = self
                .store
                .completed_sidecar_move_from_source(&job.id, root_key, path, identity)
                .await?
            else {
                return Ok(None);
            };
            if receipt.target != plan.target {
                return Ok(None);
            }
            receipts.insert(receipt.source.clone(), receipt);
        }
        if receipts.is_empty() {
            return Ok(None);
        }
        let root = self.root.clone();
        let (inputs, observed) = spawn_blocking(move || {
            let observed = inputs.observe(&root);
            (inputs, observed)
        })
        .await?;
        let Ok(mut observed) = observed else {
            // The end-of-job recovery still owns diagnostics for stale plans.
            return Ok(None);
        };
        let target = inputs
            .snapshot
            .pinned_target
            .as_deref()
            .expect("verified target");
        if observed.len() != receipts.len() || !inputs.matches_target(target, &observed) {
            return Ok(None);
        }
        let mut owners = Vec::with_capacity(receipts.len());
        for (path, receipt) in receipts {
            let Some(movement) = observed.get_mut(&path) else {
                return Ok(None);
            };
            if movement.target != receipt.target || movement.identity != receipt.identity {
                return Ok(None);
            }
            movement.original.clone_from(&receipt.original);
            owners.push(receipt.original);
        }
        self.promote_observed_group(job, source, anchor, &saved, inputs, observed, owners)
            .await
            .map(Some)
    }
}
