use super::*;
use crate::infrastructure::filesystem::activity::entry_stamp;

#[derive(Serialize, Deserialize)]
struct Receipt {
    companion: Proof,
}

#[derive(Serialize, Deserialize)]
enum Proof {
    Copy(Box<output::CopyProof>),
    Link(Box<links::Receipt>),
}

impl Proof {
    fn verify(&self, root: &Path, source: &str, target: &str) -> Result<bool> {
        match self {
            Proof::Copy(copy) => copy.verify(root, source, target),
            Proof::Link(receipt) => Ok(receipt.link_path() == target
                && links::verify(root, receipt, source, receipt.target_identity())?),
        }
    }
}

enum Transition {
    Checkpoint(Pending),
    Done(AttachmentResult),
    Published {
        proposed: String,
        target: String,
        proof: Proof,
    },
}

impl Application {
    pub(crate) async fn verify_companion_output(
        &self,
        record: &ArchiveOutputRecord,
    ) -> Result<bool> {
        let receipt: Receipt = serde_json::from_str(&record.proof)?;
        let root = self.root.clone();
        let source = record.source.clone();
        let target = record.target.clone();
        spawn_blocking(move || receipt.companion.verify(&root, &source, &target)).await?
    }

    pub(in crate::application::sidecars) async fn advance_output(
        &self,
        job: &Job,
        work: Work,
        guard: attachments::TargetGuard,
    ) -> Result<(Work, Result<bool>)> {
        let source = work
            .next_path()
            .context("Missing pending attachment")?
            .to_owned();
        let output = work.output.as_ref().context("Missing protected output")?;
        let key = self.inventory_root_key()?;
        let prior = if let Some(Pending::Planned(proposed)) = &output.pending {
            self.store.archive_outputs(key, &source, proposed).await?
        } else {
            Vec::new()
        };
        let activity = self.activity.clone();
        let root = self.root.clone();
        let ignored = job.output_ignore();
        let (mut work, result) = spawn_publication(self.activity.recording(move || {
            let mut work = work;
            let step = crate::application::queue::check_shutdown()
                .and_then(|()| work.advance_protected(&root, &activity, guard, prior, ignored));
            (work, step)
        }))
        .await?;
        let step = match result {
            Ok(step) => step,
            Err(error) => return Ok((work, Err(error))),
        };
        let result = match step {
            Transition::Checkpoint(next) => {
                work.output
                    .as_mut()
                    .context("Missing protected output")?
                    .pending = Some(next);
                return Ok((work, Ok(true)));
            }
            Transition::Done(result) => result,
            Transition::Published {
                proposed,
                target,
                proof,
            } => {
                let (action, message) = if let Proof::Link(receipt) = &proof {
                    let row = ManagedLink {
                        target_path: source.clone(),
                        link_path: target.clone(),
                        receipt: serde_json::to_string(receipt)?,
                    };
                    let previous = self.store.managed_link(key, &target).await?;
                    ensure!(
                        self.store
                            .save_managed_link(key, &row, previous.as_ref())
                            .await?,
                        "Attachment link registration changed"
                    );
                    (AttachmentAction::Linked, None)
                } else {
                    let message = if work.output.as_ref().is_some_and(Output::linked) {
                        "Copied the CUE with updated FILE references. The original was retained."
                    } else {
                        "Copied the attachment. The original was retained."
                    };
                    (AttachmentAction::Updated, Some(message.into()))
                };
                let row = ArchiveOutputRecord {
                    source: source.clone(),
                    proposed,
                    target: target.clone(),
                    proof: serde_json::to_string(&Receipt { companion: proof })?,
                };
                let previous = self.store.archive_output(key, &target).await?;
                ensure!(
                    self.store
                        .save_archive_output(key, &row, previous.as_ref())
                        .await?,
                    "Output receipt changed before confirmation"
                );
                AttachmentResult {
                    source,
                    target,
                    action,
                    message,
                }
            }
        };
        work.output
            .as_mut()
            .context("Missing protected output")?
            .pending = None;
        let file = work
            .files
            .iter_mut()
            .find(|file| file.work.current_path().is_some())
            .context("Missing protected attachment")?;
        file.work.finish_output(result);
        Ok((work, Ok(true)))
    }
}

impl Work {
    fn advance_protected(
        &mut self,
        root: &Path,
        activity: &Activity,
        guard: attachments::TargetGuard,
        prior: Vec<ArchiveOutputRecord>,
        ignored: impl Fn(&str) -> bool,
    ) -> Result<Transition> {
        let output = self.output.as_ref().context("Missing output mode")?;
        output.verify(root)?;
        if let Some(contribution) = &self.contribution {
            contribution.verify_winners(root, &self.target)?;
        }
        self.target_directory
            .as_ref()
            .context("Missing output directory")?
            .verify(root)?;
        self.source_directory
            .as_ref()
            .context("Missing original directory")?
            .verify(root)?;
        self.music
            .as_ref()
            .context("Missing audio evidence")?
            .verify(root, &self.proofs, true)?;
        self.check_target_members(root)?;
        guard.verify(root)?;
        let file = self
            .files
            .iter_mut()
            .find(|file| file.work.current_path().is_some())
            .context("Missing current attachment")?;
        let source = &file.path;
        let mut record = |path: &str, before, after| activity.record_entry(path, before, after);
        let Some(pending) = &output.pending else {
            let directory = if attachments::ordinary(source) {
                file.source_disc.as_deref().unwrap_or(&self.source)
            } else {
                parent(source)
            };
            let relative = Path::new(source).strip_prefix(directory)?;
            let suffix = relative
                .parent()
                .and_then(Path::to_str)
                .context("Invalid attachment directory")?;
            let name = relative
                .file_name()
                .and_then(|name| name.to_str())
                .context("Invalid filename")?;
            let anchor = file.destination.as_deref().unwrap_or(&self.target);
            ensure!(
                contains_path(&self.target, anchor),
                "Attachment outside the confirmed output"
            );
            let proposed = Path::new(anchor).join(relative);
            if ignored(&proposed.to_string_lossy()) {
                return Ok(Transition::Done(retained(
                    source,
                    "Attachment destination excluded from this automation",
                )));
            }
            let folder = cue::resolve_parent(root, anchor, suffix, &mut record)?;
            let proposed = Path::new(&folder).join(name).to_string_lossy().into_owned();
            return Ok(Transition::Checkpoint(Pending::Planned(proposed)));
        };
        check_cancelled()?;
        let proposed = match pending {
            Pending::Planned(proposed) => proposed,
            Pending::Copy { proposed, stage } => {
                if ignored(stage.target()) {
                    return Ok(Transition::Done(retained(
                        source,
                        "Attachment destination excluded from this automation",
                    )));
                }
                let rewritten = file.work.protected_content(
                    root,
                    parent(stage.target()),
                    &self.paths,
                    self.update_cue,
                )?;
                ensure!(
                    stage.matches(rewritten.as_deref()),
                    "Staged attachment content changed"
                );
                let proof = stage.publish(root, source, &guard, &mut record)?;
                return Ok(Transition::Published {
                    proposed: proposed.clone(),
                    target: stage.target().to_owned(),
                    proof: Proof::Copy(Box::new(proof)),
                });
            }
            Pending::Link {
                proposed,
                target,
                intent,
            } => {
                if ignored(target) {
                    return Ok(Transition::Done(retained(
                        source,
                        "Attachment destination excluded from this automation",
                    )));
                }
                ensure!(
                    file.work
                        .protected_content(root, parent(target), &self.paths, self.update_cue)?
                        .is_none(),
                    "A rewritten CUE cannot be published as a link"
                );
                guard.verify(root)?;
                let before = entry_stamp(root, target)?;
                let folder = parent(target);
                let parent_before = entry_stamp(root, folder)?;
                let step = links::advance(root, intent)?;
                return match step {
                    links::Step::Checkpoint(next) => Ok(Transition::Checkpoint(Pending::Link {
                        proposed: proposed.clone(),
                        target: target.clone(),
                        intent: Box::new(next),
                    })),
                    links::Step::Done(receipt) => {
                        ensure!(
                            receipt.link_path() == target
                                && links::verify(root, &receipt, source, file.work.expected())?,
                            "Published attachment link changed before verification"
                        );
                        if before.is_none() {
                            record(target, before, entry_stamp(root, target)?);
                            record(folder, parent_before, entry_stamp(root, folder)?);
                        }
                        Ok(Transition::Published {
                            proposed: proposed.clone(),
                            target: target.clone(),
                            proof: Proof::Link(Box::new(receipt)),
                        })
                    }
                    links::Step::Conflict(error)
                    | links::Step::Unsupported(error)
                    | links::Step::Pending(error) => Err(error),
                };
            }
        };
        let skipped = |target: &str, message: &str| {
            Transition::Done(AttachmentResult {
                source: source.clone(),
                target: target.to_owned(),
                action: AttachmentAction::Skipped,
                message: Some(message.into()),
            })
        };
        if normalized_path(source) == normalized_path(proposed) {
            return Ok(skipped(
                proposed,
                "The original attachment is already in place",
            ));
        }
        let rewritten =
            match file
                .work
                .protected_content(root, parent(proposed), &self.paths, self.update_cue)
            {
                Err(error) if !attachments::ordinary(source) && !error.is::<MoveBusy>() => {
                    return Ok(Transition::Done(retained(source, &error_message(&error))));
                }
                result => result?,
            };
        let link = output.linked() && rewritten.is_none();
        for row in prior {
            if ignored(&row.target) {
                continue;
            }
            let Ok(receipt) = serde_json::from_str::<Receipt>(&row.proof) else {
                continue;
            };
            let matches = match &receipt.companion {
                Proof::Copy(copy) => !link && copy.matches(rewritten.as_deref()),
                Proof::Link(_) => link,
            };
            if matches && receipt.companion.verify(root, source, &row.target)? {
                return Ok(skipped(
                    &row.target,
                    "Previously confirmed attachment is already in place",
                ));
            }
        }
        if ignored(proposed) {
            return Ok(Transition::Done(retained(
                source,
                "Attachment destination excluded from this automation",
            )));
        }
        if link && links::points_to(root, proposed, source)? {
            return Ok(skipped(
                proposed,
                "The existing link already points to this attachment",
            ));
        }
        let keep_both = output.rule.conflict == OutputConflict::KeepBoth;
        let Some(target) = output::available(root, proposed, keep_both)? else {
            return Ok(skipped(proposed, "The attachment destination is occupied"));
        };
        if ignored(&target) {
            return Ok(Transition::Done(retained(
                source,
                "Attachment destination excluded from this automation",
            )));
        }
        guard.verify(root)?;
        let next = if link {
            match links::prepare_create(
                root,
                &target,
                parent(&target),
                source,
                file.work.expected(),
            )? {
                links::Preparation::Ready(intent) => Pending::Link {
                    proposed: proposed.clone(),
                    target,
                    intent: Box::new(intent),
                },
                links::Preparation::Conflict(error) => return Err(error),
                links::Preparation::Unchanged(_) => {
                    return Ok(skipped(&target, "Existing attachment link"));
                }
            }
        } else {
            let stage = output::stage(
                root,
                source,
                file.work.expected(),
                &target,
                rewritten.as_deref(),
                &mut record,
            )?;
            Pending::Copy {
                proposed: proposed.clone(),
                stage: Box::new(stage),
            }
        };
        Ok(Transition::Checkpoint(next))
    }
}
