use super::*;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CopyState {
    original: String,
    parent: Directory,
    input: Stamp,
    stage: Option<Directory>,
    receipt: Option<AttachmentResult>,
}

impl CopyState {
    pub(super) fn new(intent: &Intent) -> Self {
        Self {
            original: intent.source.clone(),
            parent: intent.source_parent.clone(),
            input: intent.input.clone(),
            stage: None,
            receipt: None,
        }
    }

    pub(super) fn advance(
        &self,
        music: &MusicRoot<'_>,
        intent: &Intent,
        record: &mut Record<'_>,
    ) -> Result<Step> {
        let Some(stage) = &self.stage else {
            let (parent, _) = split_path(&intent.target).context("Invalid copy target")?;
            if parent != intent.target_parent.path {
                return operation::advance(music, intent, record);
            }
            return self.stage(music, intent, record);
        };
        ensure!(
            intent.source_parent.path == stage.path
                && split_path(&intent.source).is_some_and(|(parent, _)| parent == stage.path)
                && self.original != intent.source,
            "Invalid attachment copy checkpoint"
        );
        if let Some(result) = &self.receipt {
            stage.remove_empty(music, record)?;
            return Ok(Step::Done(result.clone()));
        }
        let _source = if intent
            .operation
            .as_ref()
            .is_none_or(Operation::before_staging)
        {
            let directory = self.parent.open(music)?;
            let (_, name) = split_path(&self.original).context("Invalid copy source")?;
            let original = Checked::open(music, &directory, name)?;
            ensure!(
                original.proof.stamp == self.input,
                "Copy source changed before publication"
            );
            Some(original)
        } else {
            None
        };
        let mut result = match operation::advance(music, intent, record)? {
            Step::Checkpoint(next) => return Ok(Step::Checkpoint(next)),
            Step::Done(result) => result,
        };
        result.source.clone_from(&self.original);
        let message = match result.action {
            AttachmentAction::KeptTarget => "Kept the preferred destination attachment",
            AttachmentAction::Deduplicated => "Verified an identical attachment at the destination",
            AttachmentAction::ReplacedTarget => "Replaced the destination with a verified copy",
            _ => {
                result.action = AttachmentAction::Updated;
                "Copied the shared album attachment"
            }
        };
        result.message = Some(format!(
            "{message}. The original was retained at the source."
        ));
        let mut next = Box::new(intent.clone());
        next.copy.as_mut().context("Missing copy state")?.receipt = Some(result);
        Ok(Step::Checkpoint(next))
    }

    fn stage(
        &self,
        music: &MusicRoot<'_>,
        intent: &Intent,
        record: &mut Record<'_>,
    ) -> Result<Step> {
        ensure!(
            self.original == intent.source && intent.operation.is_none(),
            "Invalid attachment copy source"
        );
        let (parent, name) = split_path(&intent.source).context("Invalid attachment source")?;
        ensure!(parent == intent.source_parent.path, "Copy parent changed");
        let source = intent.source_parent.open(music)?;
        let target = intent.target_parent.open(music)?;
        ensure!(source.id() != target.id(), "Copy destination equals source");
        lock_move_directory(&source)?;
        lock_move_directory(&target)?;
        let input = Checked::open(music, &source, name)?;
        ensure!(input.proof.stamp == intent.input, "Copy source changed");
        let folder = format!(".musicdrawer-attachment-{}.tmp", Uuid::new_v4().simple());
        let path = relative_path(&intent.target_parent.path, &folder);
        let staged = relative_path(&path, name);
        ensure!(
            music.fits(&staged, 0),
            "Attachment copy stage path too long"
        );
        let changes = Changes::capture(music, &[&intent.target_parent.path, &path, &staged])?;
        intent.target_parent.open(music)?;
        fs::mkdirat(&target, folder.as_str(), Mode::from_raw_mode(0o700))?;
        let directory = music.directory(&path)?;
        lock_move_directory(&directory)?;
        let saved = Directory::capture(&path, &directory)?;
        let empty = Checked::allocate(music, &directory, name)?;
        let allocation = empty.proof.clone();
        drop(empty);
        let copied = input.fill_backup(music, &directory, name, &allocation)?;
        fs::fsync(&directory)?;
        fs::fsync(&target)?;
        intent.source_parent.open(music)?;
        intent.target_parent.open(music)?;
        saved.open(music)?;
        input.verify(music, &source, name)?;
        copied.verify(music, &directory, name)?;
        changes.record(music, record)?;
        let mut next = Box::new(intent.clone());
        next.source = staged;
        next.source_parent = saved.clone();
        next.input = copied.proof.stamp;
        next.copy.as_mut().context("Missing copy state")?.stage = Some(saved);
        Ok(Step::Checkpoint(next))
    }
}
