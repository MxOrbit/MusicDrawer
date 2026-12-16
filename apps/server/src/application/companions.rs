//! Each transition is saved by the owning operation before the next filesystem step.
use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Application, activity::Activity, diagnostics::error_message, tagging::RetargetState};
use crate::{
    domain::{
        diagnostics::{AttachmentAction, AttachmentResult},
        jobs::Job,
        organization::AttachmentPolicy,
    },
    infrastructure::filesystem::{
        FileIdentity,
        activity::{MoveBusy, publishing},
        attachments, cue,
    },
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct CompanionWork(Vec<Entry>);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct CompanionMove {
    pub source: String,
    pub target: String,
    pub original: FileIdentity,
    pub current: FileIdentity,
    pub checkpoint: Option<RetargetState>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    path: String,
    expected: FileIdentity,
    input: Option<attachments::Input>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cue_changed: Option<(i64, i64)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    preserve_source: bool,
    step: Step,
    result: Option<AttachmentResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retarget: Option<Box<CompanionMove>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Step {
    Input,
    UnverifiedTarget,
    Cue(Box<cue::Captured>),
    PublishCue(Box<cue::Intent>),
    Ordinary(Box<attachments::Intent>),
    Done,
}

pub(super) struct CompanionOptions<'a> {
    pub source: &'a str,
    pub target: &'a str,
    pub paths: &'a BTreeMap<String, String>,
    pub policy: AttachmentPolicy,
    pub update_cue: bool,
    pub job: &'a Job,
}

impl CompanionWork {
    pub fn capture(root: &Path, files: &[(String, FileIdentity)]) -> Self {
        Self(
            files
                .iter()
                .filter_map(|(path, identity)| {
                    let mut entry = Entry {
                        path: path.clone(),
                        expected: identity.clone(),
                        input: None,
                        cue_changed: None,
                        preserve_source: false,
                        step: Step::Input,
                        result: None,
                        retarget: None,
                    };
                    if is_cue(path) {
                        if let Err(error) = entry.capture_cue(root)
                            && !error.is::<MoveBusy>()
                        {
                            entry.failure(path, error);
                        }
                    } else if !attachments::ordinary(path) {
                        return None;
                    } else {
                        match attachments::Input::capture(root, path, identity) {
                            Ok(input) => entry.input = Some(input),
                            Err(error) => entry.failure(path, error),
                        }
                    }
                    Some(entry)
                })
                .collect(),
        )
    }

    pub fn current_path(&self) -> Option<&str> {
        self.0
            .iter()
            .find(|entry| entry.result.is_none() || entry.retarget.is_some())
            .map(|entry| entry.path.as_str())
    }

    pub fn cue_references(&self) -> Option<Vec<String>> {
        match &self.0.first()?.step {
            Step::Cue(captured) => captured.references().ok(),
            _ => None,
        }
    }

    pub fn expected(&self) -> &FileIdentity {
        &self.0[0].expected
    }

    pub fn protected_content(
        &mut self,
        root: &Path,
        target: &str,
        paths: &BTreeMap<String, String>,
        update: bool,
    ) -> Result<Option<Vec<u8>>> {
        let entry = self.0.first_mut().context("Missing companion input")?;
        if is_cue(&entry.path) {
            if matches!(entry.step, Step::Input) {
                entry.capture_cue(root)?;
            }
            let Step::Cue(sheet) = &entry.step else {
                anyhow::bail!("Missing original CUE evidence");
            };
            sheet.protected_content(root, target, paths, update)
        } else {
            entry
                .input
                .as_ref()
                .context("Missing original attachment proof")?
                .verify_readable(root, &entry.path)?;
            Ok(None)
        }
    }

    pub fn finish_output(&mut self, result: AttachmentResult) {
        let entry = &mut self.0[0];
        entry.step = Step::Done;
        entry.result = Some(result);
    }

    pub fn pending_retarget(&self) -> Option<&CompanionMove> {
        self.0.iter().find_map(|entry| entry.retarget.as_deref())
    }

    pub async fn retarget(&mut self, app: &Application, job: &Job) -> Result<()> {
        let Some(entry) = self.0.iter_mut().find(|entry| entry.retarget.is_some()) else {
            return Ok(());
        };
        let moved = entry.retarget.as_mut().context("Missing attachment move")?;
        let next = app
            .retarget_managed_links_in_scope(
                &moved.source,
                &moved.target,
                &moved.original,
                &moved.current,
                false,
                moved.checkpoint.as_ref(),
                job.output_ignore(),
            )
            .await?;
        if next.is_some() {
            moved.checkpoint = next;
        } else {
            entry.retarget = None;
        }
        Ok(())
    }

    pub fn pending_paths(&self) -> impl Iterator<Item = &str> {
        self.0.iter().filter_map(|entry| {
            (!matches!(entry.step, Step::Done) || entry.retarget.is_some())
                .then_some(entry.path.as_str())
        })
    }

    pub fn preserve_sources(&mut self) {
        for entry in &mut self.0 {
            if let Step::Ordinary(intent) = &mut entry.step {
                intent.preserve_source();
            }
            entry.preserve_source = true;
        }
    }

    pub fn preserve_occupants(&mut self) {
        for entry in &mut self.0 {
            if let Step::Ordinary(intent) = &mut entry.step {
                intent.preserve_occupant();
            }
        }
    }

    pub fn guard_target(&mut self, guard: Option<attachments::TargetGuard>) {
        if let Some(entry) = self.0.iter_mut().find(|entry| entry.result.is_none())
            && let Step::Ordinary(intent) = &mut entry.step
        {
            intent.guard_target(guard);
        }
    }

    pub fn redirect_disc(&mut self) {
        for entry in &mut self.0 {
            if matches!(entry.step, Step::Ordinary(_) | Step::UnverifiedTarget) {
                entry.step = Step::UnverifiedTarget;
                entry.result = None;
            }
        }
    }

    /// Capture existing destination occupants before the first track moves.
    /// A file introduced while some tracks are still pending must never become
    /// a deletion candidate solely because it now has the expected name.
    pub fn pin_targets(
        &mut self,
        root: &Path,
        source: &str,
        target: &str,
        policy: AttachmentPolicy,
    ) {
        for entry in &mut self.0 {
            let Some(input) = &entry.input else { continue };
            if entry.result.is_some() || !matches!(entry.step, Step::Input) {
                continue;
            }
            let prepared = input.verify(root, &entry.path).and_then(|()| {
                attachments::prepare(root, source, target, &entry.path, &entry.expected, policy)
            });
            match prepared {
                Ok(intent) => entry.step = Step::Ordinary(Box::new(intent)),
                Err(error) => {
                    entry.step = Step::UnverifiedTarget;
                    entry.failure(target, error);
                }
            }
        }
    }

    pub fn results(&self) -> Vec<AttachmentResult> {
        self.0
            .iter()
            .filter_map(|entry| entry.result.clone())
            .collect()
    }

    pub fn complete(&self) -> bool {
        self.0
            .iter()
            .all(|entry| matches!(entry.step, Step::Done) && entry.retarget.is_none())
    }

    pub fn retry(&mut self) {
        for entry in &mut self.0 {
            if !matches!(entry.step, Step::Done) {
                entry.result = None;
            }
        }
    }

    pub fn advance(
        &mut self,
        root: &Path,
        activity: &Activity,
        options: &CompanionOptions<'_>,
    ) -> Result<bool> {
        let Some(entry) = self.0.iter_mut().find(|entry| entry.result.is_none()) else {
            return Ok(false);
        };
        if let Err(error) = entry.advance(root, activity, options) {
            if error.is::<MoveBusy>() {
                return Err(error.context(format!("Attachment is busy: {:?}", entry.path)));
            }
            entry.failure(options.target, error);
        }
        Ok(true)
    }
}

fn is_cue(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
}

impl Entry {
    fn capture_cue(&mut self, root: &Path) -> Result<()> {
        let changed = attachments::file_change_time(root, &self.path, &self.expected)?;
        ensure!(
            self.cue_changed.is_none_or(|saved| saved == changed),
            "CUE changed while waiting: {:?}",
            self.path
        );
        self.cue_changed = Some(changed);
        let captured = cue::capture(root, &self.path)?;
        ensure!(
            captured.identity() == &self.expected
                && attachments::file_change_time(root, &self.path, &self.expected)? == changed,
            "CUE file changed after discovery: {:?}",
            self.path
        );
        self.step = Step::Cue(Box::new(captured));
        Ok(())
    }

    fn failure(&mut self, fallback: &str, error: anyhow::Error) {
        let target = match &self.step {
            Step::PublishCue(intent) => intent.target_path(),
            Step::Ordinary(intent) => intent.target_path(),
            _ => fallback,
        };
        let error = error.context(format!("Process attachment {:?} for {target:?}", self.path));
        self.result = Some(AttachmentResult {
            source: self.path.clone(),
            target: target.to_owned(),
            action: AttachmentAction::Failed,
            message: Some(error_message(&error)),
        });
    }

    fn advance(
        &mut self,
        root: &Path,
        activity: &Activity,
        options: &CompanionOptions<'_>,
    ) -> Result<()> {
        let target = match &self.step {
            Step::Ordinary(intent) => Some(intent.target_path().to_owned()),
            Step::PublishCue(intent) => Some(intent.target_path().to_owned()),
            Step::Input | Step::UnverifiedTarget | Step::Cue(_) => {
                let relative = Path::new(&self.path).strip_prefix(options.source)?;
                Some(
                    Path::new(options.target)
                        .join(relative)
                        .to_string_lossy()
                        .into_owned(),
                )
            }
            Step::Done => None,
        };
        if let Some(target) = target
            && (options.job.automation_ignores(&self.path) || options.job.output_ignored(&target))
        {
            self.step = Step::Done;
            self.result = Some(AttachmentResult {
                source: self.path.clone(),
                target,
                action: AttachmentAction::Retained,
                message: Some("Attachment excluded from this automation".into()),
            });
            return Ok(());
        }
        let mut record = |path: &str, before, after| activity.record_entry(path, before, after);
        if let Step::Ordinary(intent) = &mut self.step
            && intent.respect_policy(options.policy)?
        {
            return Ok(());
        }
        let result = match &self.step {
            Step::Input if is_cue(&self.path) => return self.capture_cue(root),
            Step::Input | Step::UnverifiedTarget => {
                self.input
                    .as_ref()
                    .context("Original attachment could not be verified")?
                    .verify(root, &self.path)?;
                let mut intent = attachments::prepare(
                    root,
                    options.source,
                    options.target,
                    &self.path,
                    &self.expected,
                    options.policy,
                )?;
                if matches!(self.step, Step::UnverifiedTarget) {
                    intent.preserve_occupant();
                }
                if self.preserve_source {
                    intent.preserve_source();
                }
                self.step = Step::Ordinary(Box::new(intent));
                return Ok(());
            }
            Step::Ordinary(intent) => match attachments::advance(root, intent, &mut record)? {
                attachments::Step::Checkpoint(next) => {
                    self.step = Step::Ordinary(next);
                    return Ok(());
                }
                attachments::Step::Done(result) => result,
            },
            Step::Cue(captured) => {
                let relative = Path::new(&self.path)
                    .strip_prefix(options.source)?
                    .parent()
                    .and_then(Path::to_str)
                    .context("Invalid relative CUE path")?;
                let target = cue::resolve_parent(root, options.target, relative, &mut record)?;
                match cue::prepare(root, captured, &target, options.paths, options.update_cue)? {
                    cue::Preparation::Ready(next) => {
                        self.step = Step::PublishCue(next);
                        return Ok(());
                    }
                    cue::Preparation::Done(result) => result,
                }
            }
            Step::PublishCue(intent) => {
                if let Some(revised) =
                    cue::reconsider(root, intent, options.paths, options.update_cue)?
                {
                    self.step = Step::PublishCue(revised);
                    return Ok(());
                }
                let _source = publishing(intent.source_path());
                let _target = publishing(intent.target_path());
                let before = intent.activity(root).ok();
                let step = cue::advance(root, intent, false);
                if let Some(before) = before
                    && let Ok(changes) = before.confirmed(root, intent)
                {
                    for change in changes {
                        record(&change.path, change.before, change.after);
                    }
                }
                match step? {
                    cue::Step::Checkpoint(next) => {
                        self.step = Step::PublishCue(next);
                        return Ok(());
                    }
                    cue::Step::Pending(result) => {
                        self.result = Some(result);
                        return Ok(());
                    }
                    cue::Step::Done(result) => result,
                }
            }
            Step::Done => return Ok(()),
        };
        let current = match &self.step {
            Step::PublishCue(intent) => intent.published_identity(),
            Step::Ordinary(intent) if !self.preserve_source => intent.published_identity(),
            _ => None,
        };
        if let Some(current) = current
            && result.action != AttachmentAction::Retained
        {
            self.retarget = Some(Box::new(CompanionMove {
                source: self.path.clone(),
                target: result.target.clone(),
                original: self.expected.clone(),
                current: current.clone(),
                checkpoint: None,
            }));
        }
        self.step = Step::Done;
        self.result = Some(result);
        Ok(())
    }
}
