use super::{stage::DirectorySyncs, *};
use crate::application::cleanup::scan::{IgnorePath, ScanProof};
use crate::domain::cleanup::CleanupCategory;

struct DirectoryWork {
    ordinal: i64,
    path: String,
    plan: Plan,
    journal: Journal,
}

struct Checks {
    root: Arc<PathBuf>,
    key: String,
    protected: Vec<PathBuf>,
    evidence: RecoveryEvidence,
    ignores: IgnorePath,
}

impl Checks {
    fn validation<'a>(
        &'a self,
        workspace: Option<&'a str>,
        staged: Option<&'a str>,
    ) -> Validation<'a> {
        Validation {
            root: &self.root,
            evidence: &self.evidence,
            protected_dirs: &self.protected,
            ignores: &self.ignores,
            effects: &[],
            workspace,
            staged,
            check_locks: false,
            now: now_ms(),
        }
    }

    fn recheck_root(&self) -> Result<()> {
        ensure!(
            root_key(&self.root)? == self.key,
            "cleanup music root changed"
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Move,
    Authorize,
    Unlink,
}

pub(in crate::application::cleanup) fn empty_directory_batch_candidate(
    target: &CleanupWork,
    now: i64,
    grace_ms: i64,
) -> bool {
    target.checkpoint.is_none()
        && target.target.member_id.is_none()
        && target.members.is_empty()
        && target.candidate.member_count == 0
        && target.candidate.categories == [CleanupCategory::EmptyDirectory]
        && target.entry.entry.kind == CleanupEntryKind::Directory
        && !target.entry.entry.path.contains('/')
        && target
            .entry
            .stamp
            .as_deref()
            .and_then(ScanProof::decode)
            .is_some_and(|proof| now.saturating_sub(proof.version.changed_at) >= grace_ms)
}

impl Application {
    /// Each target keeps its own ordinary cleanup journal and staging entry.
    /// Only the waits for directory sync and database commit are shared.
    pub(in crate::application::cleanup) async fn execute_empty_directory_batch(
        &self,
        job: &Job,
        targets: Vec<CleanupWork>,
    ) -> Result<bool> {
        let operation = &job.id;
        let expected = self.inventory_root_key()?;
        if self.store.root_key(operation).await?.as_deref() != Some(expected) {
            return Ok(false);
        }
        let mut work = Vec::with_capacity(targets.len());
        for target in targets {
            queue::check_cancelled()?;
            let ordinal = target.ordinal;
            let path = target.entry.entry.path.clone();
            let plan = match Plan::build(
                "",
                target,
                job,
                CleanupTrigger::Automatic,
                self.cleanup_grace_ms,
                false,
            ) {
                Ok(plan) if plan.plain_root_empty_directory() => plan,
                _ => return Ok(false),
            };
            if self
                .store
                .cleanup_target_retry_failure(operation, operation, ordinal)
                .await?
                .is_some()
            {
                return Ok(false);
            }
            work.push(DirectoryWork {
                ordinal,
                path,
                plan,
                journal: Journal {
                    planned: 1,
                    ..Journal::default()
                },
            });
        }

        let _permit = self.queue.active_slot().await?;
        let Some(checks) = self.batch_checks(job, &work).await? else {
            return Ok(false);
        };
        let (prepared, mut work, syncs) = queue::spawn_publication(move || {
            let mut syncs = DirectorySyncs::default();
            let result = prepare(&checks, &mut work, &mut syncs);
            (result, work, syncs)
        })
        .await?;
        if let Err(error) = prepared {
            self.discard_unrecorded_directory_stages(work).await?;
            return resume_individually(error);
        }
        if let Err(error) = syncs.flush().await {
            self.discard_unrecorded_directory_stages(work).await?;
            return Err(error);
        }
        if let Err(error) = self.save_empty_directory_journals(operation, &work).await {
            if error.is::<UnrecordedCheckpoint>() {
                self.discard_unrecorded_directory_stages(work).await?;
                queue::check_cancelled()?;
            }
            return Err(error);
        }

        for phase in [Phase::Move, Phase::Authorize, Phase::Unlink] {
            let Some(checks) = self.batch_checks(job, &work).await? else {
                return Ok(false);
            };
            let (advanced, items, syncs) =
                queue::spawn_publication(self.activity.recording(move || {
                    let mut syncs = DirectorySyncs::default();
                    let result = advance(&checks, &mut work, phase, &mut syncs);
                    (result, work, syncs)
                }))
                .await?;
            work = items;
            syncs.flush().await?;
            match advanced {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(error) => return resume_individually(error),
            }
            if matches!(phase, Phase::Authorize) {
                self.save_empty_directory_journals(operation, &work).await?;
            }
        }

        let root = self.root.clone();
        let (retired, work, syncs) = queue::spawn_publication(move || {
            let mut syncs = DirectorySyncs::default();
            let retired = work.iter().try_for_each(|item| {
                item.journal
                    .active
                    .as_ref()
                    .expect("completed batch stage")
                    .retire_after_batch_unlink(&root, &mut syncs)
            });
            (retired, work, syncs)
        })
        .await?;
        syncs.flush().await?;
        if let Err(error) = retired {
            return resume_individually(error);
        }
        let results: Vec<_> = work
            .iter()
            .map(|item| {
                (
                    item.ordinal,
                    result(operation, CleanupTrigger::Automatic, &item.journal, None),
                )
            })
            .collect();
        let receipts: Vec<_> = results
            .iter()
            .map(|(ordinal, result)| (*ordinal, result, false))
            .collect();
        self.store
            .record_cleanup_results(operation, operation, &receipts)
            .await?;
        Ok(true)
    }

    async fn discard_unrecorded_directory_stages(&self, work: Vec<DirectoryWork>) -> Result<()> {
        let root = self.root.clone();
        queue::spawn_publication(move || {
            for item in work {
                if let Some(stage) = item.journal.active
                    && let Err(error) = stage.retire_restored_directory(&root)
                {
                    tracing::warn!(path = %item.path, %error, "could not retire an unrecorded cleanup workspace");
                }
            }
        }).await?;
        Ok(())
    }

    async fn batch_checks(&self, job: &Job, work: &[DirectoryWork]) -> Result<Option<Checks>> {
        let key = self.inventory_root_key()?;
        let paths: Vec<_> = work.iter().map(|item| item.path.as_str()).collect();
        if self.store.has_cleanup_link_operands(key, &paths).await? {
            return Ok(None);
        }
        let protected = self
            .store
            .sources_for_root(key)
            .await?
            .into_iter()
            .map(|source| normalized_path(&source.config.directory))
            .chain([PathBuf::new()])
            .collect();
        Ok(Some(Checks {
            root: self.root.clone(),
            key: key.to_owned(),
            protected,
            evidence: RecoveryEvidence::for_root_empty_directories(self, &paths, &job.id).await?,
            ignores: super::super::cleanup_ignore(job, self.root.clone()),
        }))
    }

    async fn save_empty_directory_journals(
        &self,
        operation: &str,
        work: &[DirectoryWork],
    ) -> Result<()> {
        let entries = work
            .iter()
            .map(|item| Ok((item.ordinal, serde_json::to_string(&item.journal)?)))
            .collect::<Result<Vec<_>>>()?;
        let payloads: Vec<_> = entries
            .iter()
            .map(|(ordinal, payload)| (*ordinal, payload.as_str()))
            .collect();
        if let Err(error) = self
            .store
            .checkpoint_cleanup_targets(operation, &payloads)
            .await
        {
            // Resolve a lost commit acknowledgement before beginning a disk phase.
            let mut saved = 0;
            let mut exact = true;
            for &(ordinal, payload) in &payloads {
                match self
                    .store
                    .cleanup_target_checkpoint(operation, ordinal)
                    .await?
                {
                    Some(checkpoint) => {
                        saved += 1;
                        exact &= checkpoint == payload;
                    }
                    None => exact = false,
                }
            }
            if saved == 0 {
                return Err(error.context(UnrecordedCheckpoint));
            }
            if !exact {
                return Err(error);
            }
        }
        Ok(())
    }
}

fn prepare(checks: &Checks, work: &mut [DirectoryWork], syncs: &mut DirectorySyncs) -> Result<()> {
    checks.recheck_root()?;
    for item in &*work {
        item.plan.validate(checks.validation(None, None))?;
    }
    for item in work {
        queue::check_cancelled()?;
        let root = &checks.root;
        let (parent, name) = open_parent(root, &item.path)?;
        let stat = read_entry(&parent, name)?
            .ok_or_else(|| Rejected::new(CleanupReason::Missing, &item.path))?;
        let proof = &item.plan.get(&item.path).proof;
        ensure!(
            proof.version.exact == crate::infrastructure::filesystem::cleanup::stamp(&stat),
            Rejected::new(CleanupReason::Changed, &item.path),
        );
        item.journal.active = Some(Box::new(Stage::prepare_with_sync(
            root,
            &item.path,
            CleanupEntryKind::Directory,
            &stat,
            false,
            &proof.parents,
            Some(syncs),
        )?));
    }
    Ok(())
}

fn advance(
    checks: &Checks,
    work: &mut [DirectoryWork],
    phase: Phase,
    syncs: &mut DirectorySyncs,
) -> Result<bool> {
    checks.recheck_root()?;
    for item in work {
        queue::check_cancelled()?;
        let stage = item.journal.active.as_ref().expect("prepared batch stage");
        let workspace = stage.workspace_path();
        let step = stage.step_with_sync(
            &checks.root,
            false,
            |_, _| {
                item.plan
                    .validate(checks.validation(Some(&workspace), None))
            },
            |_, _, _| {
                item.plan
                    .protect_scope(&item.path, true, &checks.protected, &checks.evidence)?;
                item.plan
                    .validate(checks.validation(Some(&workspace), Some(&item.path)))
            },
            Some(syncs),
        )?;
        match (phase, step) {
            (Phase::Move | Phase::Authorize, Step::Moved(stage)) => {
                item.journal.active = Some(stage);
            }
            (Phase::Unlink, Step::Finished(effect)) => {
                item.journal.effects.push(effect);
                item.journal.applied = 1;
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn resume_individually(error: anyhow::Error) -> Result<bool> {
    if queue::is_cancellation(&error) || error.is::<queue::Stopping>() {
        return Err(error);
    }
    tracing::debug!(%error, "Rechecking the automatic cleanup batch in target order");
    Ok(false)
}
