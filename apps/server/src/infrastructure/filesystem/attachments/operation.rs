use anyhow::bail;
use uuid::Uuid;

use super::*;
use crate::domain::organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};

const SLOT: &str = "attachment";
const BACKUP: &str = "winner";
const RECOVERY: &str = "recovery";
const PREFIX: &str = ".musicdrawer-attachment-";

pub(crate) fn is_rescue_workspace_name(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .is_some_and(|token| Uuid::parse_str(token).is_ok())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Operation {
    source: Proof,
    target: Option<Proof>,
    action: AttachmentAction,
    message: Option<String>,
    stage: Option<Directory>,
    reservation: Option<[u8; 16]>,
    backup: Option<Proof>,
    phase: Phase,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
enum Phase {
    Ready,
    Allocated,
    Protected,
    Staged,
    Removed,
    Retired,
}

impl Operation {
    pub(super) fn output_identity(&self) -> &FileIdentity {
        self.target.as_ref().unwrap_or(&self.source).identity()
    }

    pub(super) fn discards_different_content(&self) -> bool {
        matches!(
            self.action,
            AttachmentAction::KeptTarget | AttachmentAction::ReplacedTarget
        ) && !matches!(self.phase, Phase::Removed | Phase::Retired)
    }

    pub(super) fn before_staging(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }

    fn receipt(&self, intent: &Intent) -> Step {
        Step::Done(AttachmentResult {
            source: intent.source.clone(),
            target: intent.target.clone(),
            action: self.action,
            message: self.message.clone(),
        })
    }

    fn checkpoint(self, intent: &Intent) -> Step {
        let mut next = Box::new(intent.clone());
        next.operation = Some(self);
        Step::Checkpoint(next)
    }
}

pub(super) fn advance(
    music: &MusicRoot<'_>,
    intent: &Intent,
    record: &mut Record<'_>,
) -> Result<Step> {
    let result = advance_inner(music, intent, record);
    if let Some(stage) = intent
        .operation
        .as_ref()
        .and_then(|operation| operation.stage.as_ref())
    {
        result.with_context(|| {
            format!(
                "Check private attachment backups {:?} and {:?}",
                relative_path(&stage.path, BACKUP),
                relative_path(&stage.path, RECOVERY)
            )
        })
    } else {
        result
    }
}

fn advance_inner(music: &MusicRoot<'_>, intent: &Intent, record: &mut Record<'_>) -> Result<Step> {
    ensure!(
        valid_path(&intent.source)
            && valid_path(&intent.target)
            && ordinary(&intent.source)
            && ordinary(&intent.target)
            && extension(&intent.source) == extension(&intent.target)
            && music.fits(&intent.target, 0),
        "Invalid attachment checkpoint"
    );
    let (source_parent, source_name) = split_path(&intent.source).context("Invalid source")?;
    let (target_parent, target_name) = split_path(&intent.target).context("Invalid target")?;
    ensure!(
        source_parent == intent.source_parent.path,
        "Source parent mismatch"
    );
    let source = intent.source_parent.open(music)?;
    let target = intent.target_parent.open(music)?;
    lock_move_directory(&source)?;
    if target.id() != source.id() {
        lock_move_directory(&target)?;
    }
    if target_parent != intent.target_parent.path {
        ensure!(intent.operation.is_none(), "Incomplete target ancestry");
        return descend(music, intent, &source, &target, record);
    }
    ensure!(
        source.id() != target.id(),
        "Source and target are the same directory"
    );
    let pair = Pair {
        music,
        intent,
        source,
        source_name,
        target,
        target_name,
    };
    pair.verify_parents()?;
    let Some(operation) = &intent.operation else {
        return pair.decide();
    };
    match operation.phase {
        Phase::Ready if operation.target.is_none() => pair.publish(operation, record),
        Phase::Ready => pair.reserve(operation, record),
        Phase::Allocated => pair.copy_winner(operation, record),
        Phase::Protected => pair.stage(operation, record),
        Phase::Staged => pair.remove(operation, record),
        Phase::Removed => pair.retire(operation, record),
        Phase::Retired => pair.finish(operation, record),
    }
}

fn descend(
    music: &MusicRoot<'_>,
    intent: &Intent,
    source: &PinnedDirectory,
    target: &PinnedDirectory,
    record: &mut Record<'_>,
) -> Result<Step> {
    let parent = &intent.target_parent.path;
    let mut parts = suffix(parent, &intent.target)?;
    let name = parts.next().context("Missing attachment directory")?;
    let source_name = split_path(&intent.source).context("Invalid source")?.1;
    ensure!(
        Stamp::at(music, source, source_name)?.as_ref() == Some(&intent.input),
        "Source changed"
    );
    intent.source_parent.open(music)?;
    intent.target_parent.open(music)?;
    let mut changes = None;
    let (actual, entry) = match lookup_attachment(target, parent, name)? {
        Some(found) => found,
        None => {
            let path = relative_path(parent, name);
            changes = Some(Changes::capture(music, &[parent, &path])?);
            fs::mkdirat(target, name, Mode::from_raw_mode(0o777))
                .with_context(|| format!("Create attachment directory {path:?}"))?;
            fs::fsync(target)?;
            (
                name.to_owned(),
                stat(target, name)?.context("New directory disappeared")?,
            )
        }
    };
    let mut child = target.duplicate()?;
    music.volume.descend(&mut child, &actual, &entry)?;
    let path = relative_path(parent, &actual);
    let mut next = Box::new(intent.clone());
    next.target_parent = Directory::capture(&path, &child)?;
    next.target_parent.open(music)?;
    if let Some(changes) = changes {
        changes.record(music, record)?;
    }
    next.target = parts.fold(path, |path, part| relative_path(&path, part));
    Ok(Step::Checkpoint(next))
}

struct Pair<'a> {
    music: &'a MusicRoot<'a>,
    intent: &'a Intent,
    source: PinnedDirectory,
    source_name: &'a str,
    target: PinnedDirectory,
    target_name: &'a str,
}

impl Pair<'_> {
    fn verify_parents(&self) -> Result<()> {
        self.intent.check_target(self.music)?;
        self.intent.source_parent.open(self.music)?;
        self.intent.target_parent.open(self.music)?;
        let parent = &self.intent.target_parent;
        let (observed, actual) = destination_parent(self.music, &parent.path)?;
        ensure!(
            actual == parent.path && observed.identity == parent.identity,
            "Normalized target directory changed: {:?}",
            parent.path
        );
        Ok(())
    }

    fn source_file(&self) -> Result<Checked> {
        Checked::open(self.music, &self.source, self.source_name)
            .with_context(|| format!("Read source attachment {:?}", self.intent.source))
    }

    fn target_file(&self) -> Result<Checked> {
        ensure!(
            self.lookup(self.target_name)?.as_deref() == Some(self.target_name),
            "Attachment target changed spelling or disappeared"
        );
        Checked::open(self.music, &self.target, self.target_name)
            .with_context(|| format!("Read target attachment {:?}", self.intent.target))
    }

    fn lookup(&self, name: &str) -> Result<Option<String>> {
        Ok(
            lookup_attachment(&self.target, &self.intent.target_parent.path, name)?
                .map(|(actual, _)| actual),
        )
    }

    fn numbered(&self) -> Result<String> {
        let (stem, ext) = self
            .source_name
            .rsplit_once('.')
            .context("Missing attachment extension")?;
        let parent = self.music.path.join(&self.intent.target_parent.path);
        let limit =
            MAX_COMPONENT_BYTES.min(MAX_PATH_BYTES.saturating_sub(parent.as_os_str().len() + 1));
        for number in 2..=10_000 {
            let ending = format!(" ({number}).{ext}");
            let end = stem.floor_char_boundary(limit.saturating_sub(ending.len()));
            ensure!(
                end > 0,
                "Numbered attachment path too long: {:?}",
                self.intent.target
            );
            let name = format!("{}{ending}", &stem[..end]);
            if self.lookup(&name)?.is_none() {
                return Ok(name);
            }
        }
        bail!("No vacant numbered attachment path")
    }

    fn decide(&self) -> Result<Step> {
        let source = self.source_file()?;
        ensure!(
            source.proof.stamp == self.intent.input,
            "Source changed after attachment capture"
        );
        let mut next = Box::new(self.intent.clone());
        let mut operation = Operation {
            source: source.proof.clone(),
            target: None,
            action: AttachmentAction::Moved,
            message: None,
            phase: Phase::Ready,
            stage: None,
            reservation: None,
            backup: None,
        };
        if let Some(actual) = self.lookup(self.target_name)? {
            if let Some(expected) = &self.intent.occupant {
                ensure!(
                    ordinary(&actual) && extension(&actual) == extension(self.source_name),
                    "Occupied target is not a supported attachment: {actual:?}"
                );
                let target = Checked::open(self.music, &self.target, &actual)
                    .with_context(|| format!("Read competing attachment {actual:?}"))?;
                ensure!(
                    target.proof.stamp == *expected,
                    "Attachment target changed after capture"
                );
                let (action, reason) =
                    proof::compare(&source, &target, &extension(&actual), self.intent.policy);
                target.verify(self.music, &self.target, &actual)?;
                operation.action = action;
                operation.message = Some(reason);
                if action != AttachmentAction::Renamed {
                    operation.reservation = Some(Uuid::new_v4().into_bytes());
                    operation.target = Some(target.proof);
                    next.target = relative_path(&self.intent.target_parent.path, &actual);
                }
            } else {
                operation.action = AttachmentAction::Renamed;
                operation.message = Some(format!("Preserved existing unverified entry {actual:?}"));
            }
            if operation.action == AttachmentAction::Renamed {
                next.target = relative_path(&self.intent.target_parent.path, &self.numbered()?);
            }
        }
        source.verify(self.music, &self.source, self.source_name)?;
        next.operation = Some(operation);
        Ok(Step::Checkpoint(next))
    }

    fn changes(&self) -> Result<Changes> {
        Changes::capture(
            self.music,
            &[
                &self.intent.source,
                &self.intent.source_parent.path,
                &self.intent.target,
                &self.intent.target_parent.path,
            ],
        )
    }

    fn sync(&self) -> Result<()> {
        fs::fsync(&self.target).context("Sync attachment destination")?;
        fs::fsync(&self.source).context("Sync attachment source")?;
        Ok(())
    }

    fn publish(&self, operation: &Operation, record: &mut Record<'_>) -> Result<Step> {
        if self.lookup(self.target_name)?.is_some() {
            let target = self.target_file()?;
            ensure!(
                target.proof.same_object(&operation.source),
                "Attachment destination occupied by a different file"
            );
            self.sync()?;
            return Ok(operation.receipt(self.intent));
        }
        let source = self.source_file()?;
        ensure!(
            source.proof == operation.source,
            "Attachment source changed before move"
        );
        let changes = self.changes()?;
        self.verify_parents()?;
        ensure!(
            self.lookup(self.target_name)?.is_none(),
            "Attachment target now occupied"
        );
        source.verify(self.music, &self.source, self.source_name)?;
        fs::renameat_with(
            &self.source,
            self.source_name,
            &self.target,
            self.target_name,
            RenameFlags::NOREPLACE,
        )
        .context("Move attachment without overwriting an existing entry")?;
        self.sync()?;
        self.verify_parents()?;
        ensure!(
            self.target_file()?.proof.same_object(&source.proof),
            "Published attachment differs from source"
        );
        if stat(&self.source, self.source_name)?.is_none() {
            changes.record(self.music, record)?;
        }
        Ok(operation.receipt(self.intent))
    }

    fn reserve(&self, operation: &Operation, record: &mut Record<'_>) -> Result<Step> {
        let source = self.source_file()?;
        let target = self.target_file()?;
        ensure!(
            source.proof == operation.source && Some(&target.proof) == operation.target.as_ref(),
            "Attachment inputs changed before reserving workspace"
        );
        let mut next = operation.clone();
        next.phase = Phase::Allocated;
        self.allocate(&mut next, record)?;
        source.verify(self.music, &self.source, self.source_name)?;
        target.verify(self.music, &self.target, self.target_name)?;
        Ok(next.checkpoint(self.intent))
    }

    fn allocate(&self, next: &mut Operation, record: &mut Record<'_>) -> Result<()> {
        let nonce = next.reservation.context("Missing attachment reservation")?;
        let key = blake3::derive_key("musicdrawer attachment workspace", &nonce);
        let prefix = format!("{PREFIX}{}-", &blake3::hash(&nonce).to_hex()[..16]);
        let parent = &self.intent.target_parent.path;
        let mut entries = directory_names(&self.target)?
            .into_iter()
            .filter(|entry| entry.as_encoded_bytes().starts_with(prefix.as_bytes()));
        let existing = entries.next();
        ensure!(
            entries.next().is_none(),
            "Ambiguous attachment recovery directories for {prefix:?}"
        );
        let name = if let Some(entry) = &existing {
            entry
                .to_str()
                .context("Invalid attachment recovery name")?
                .to_owned()
        } else {
            format!("{PREFIX}{}.tmp", Uuid::new_v4().simple())
        };
        let path = relative_path(parent, &name);
        ensure!(
            self.music.fits(&path, SLOT.len() + 1)
                && self
                    .music
                    .fits(&relative_path(parent, &prefix), 32 + SLOT.len() + 1),
            "Attachment workspace path too long: {path:?}"
        );
        let changes = Changes::capture(self.music, &[parent])?;
        self.verify_parents()?;
        if existing.is_none() {
            fs::mkdirat(&self.target, name.as_str(), Mode::from_raw_mode(0o700))
                .with_context(|| format!("Reserve private attachment workspace {path:?}"))?;
        }
        let saved = Directory::capture(&path, &self.music.directory(&path)?)?;
        next.stage = Some(saved.clone());
        let stage = self.workspace(next)?;
        let backup = if existing.is_some() {
            Checked::open(self.music, &stage, BACKUP)
        } else {
            Checked::allocate(self.music, &stage, BACKUP)
        }
        .with_context(|| format!("Verify winner backup in {path:?}"))?;
        let evidence = serde_json::to_vec(&(&saved.identity, &backup.proof))?;
        let signature = blake3::keyed_hash(&key, &evidence);
        let sealed = format!("{prefix}{}", &signature.to_hex()[..32]);
        let destination = relative_path(parent, &sealed);
        ensure!(
            existing.is_none() || name == sealed,
            "Refusing unverified winner backup in {path:?}"
        );
        fs::fsync(&stage)?;
        if existing.is_none() {
            self.verify_parents()?;
            saved.open(self.music)?;
            backup.verify(self.music, &stage, BACKUP)?;
            fs::renameat_with(
                &self.target,
                name.as_str(),
                &self.target,
                sealed.as_str(),
                RenameFlags::NOREPLACE,
            )
            .with_context(|| format!("Seal attachment workspace {path:?}"))?;
        }
        fs::fsync(&self.target)?;
        let sealed_stage = Directory {
            path: destination,
            ..saved
        };
        sealed_stage.open(self.music)?;
        backup.verify(self.music, &stage, BACKUP)?;
        changes.record(self.music, record)?;
        if existing.is_none() {
            for path in [
                &sealed_stage.path,
                &relative_path(&sealed_stage.path, BACKUP),
            ] {
                record(path, None, entry_stamp(self.music.path, path)?);
            }
        }
        next.stage = Some(sealed_stage);
        next.backup = Some(backup.proof);
        next.reservation = None;
        Ok(())
    }

    fn copy_winner(&self, operation: &Operation, record: &mut Record<'_>) -> Result<Step> {
        let saved = operation
            .stage
            .as_ref()
            .context("Missing attachment stage")?;
        let stage = self.workspace(operation)?;
        let incoming = operation.action == AttachmentAction::ReplacedTarget;
        let winner = if incoming {
            let source = self.source_file()?;
            ensure!(
                source.proof == operation.source,
                "Incoming attachment changed before backup"
            );
            source
        } else {
            self.winner(operation)?
        };
        let path = relative_path(&saved.path, BACKUP);
        let changes = Changes::capture(self.music, &[&path])?;
        let allocation = operation
            .backup
            .as_ref()
            .context("Missing attachment backup allocation")?;
        let backup = winner.fill_backup(self.music, &stage, BACKUP, allocation)?;
        fs::fsync(&stage)?;
        saved.open(self.music)?;
        self.verify_parents()?;
        if incoming {
            winner.verify(self.music, &self.source, self.source_name)?;
        } else {
            self.verify_winner(&winner)?;
        }
        backup.verify(self.music, &stage, BACKUP)?;
        changes.record(self.music, record)?;
        let mut next = operation.clone();
        next.backup = Some(backup.proof);
        next.phase = Phase::Protected;
        Ok(next.checkpoint(self.intent))
    }

    fn workspace(&self, operation: &Operation) -> Result<PinnedDirectory> {
        let saved = operation
            .stage
            .as_ref()
            .context("Missing attachment workspace proof")?;
        let (parent, name) = split_path(&saved.path).context("Invalid workspace path")?;
        ensure!(
            parent == self.intent.target_parent.path && name.starts_with(PREFIX),
            "Unexpected attachment workspace path"
        );
        let stage = saved.open(self.music)?;
        Self::private(&stage, &saved.path)?;
        lock_move_directory(&stage)?;
        Ok(stage)
    }

    fn private(stage: &PinnedDirectory, path: &str) -> Result<()> {
        let entry = fs::fstat(stage)?;
        ensure!(
            entry.st_uid == rustix::process::geteuid().as_raw() && entry.st_mode & 0o777 == 0o700,
            "Attachment workspace is no longer private: {path:?}"
        );
        Ok(())
    }

    fn stage(&self, operation: &Operation, record: &mut Record<'_>) -> Result<Step> {
        let saved = operation
            .stage
            .as_ref()
            .context("Missing attachment stage")?;
        let stage = self.workspace(operation)?;
        let existing = operation
            .target
            .as_ref()
            .context("Missing attachment collision proof")?;
        let replace = operation.action == AttachmentAction::ReplacedTarget;
        let (winner, loser) = if replace {
            (&operation.source, existing)
        } else {
            (existing, &operation.source)
        };
        self.backup(operation, &stage, winner)?;
        let slot = relative_path(&saved.path, SLOT);
        let mut changes = None;
        if stat(&stage, SLOT)?.is_none() {
            let source = self.source_file()?;
            let target = self.target_file()?;
            let before = Changes::capture(
                self.music,
                &[
                    &self.intent.source,
                    &self.intent.source_parent.path,
                    &self.intent.target,
                    &self.intent.target_parent.path,
                    &slot,
                    &saved.path,
                ],
            )?;
            self.verify_parents()?;
            saved.open(self.music)?;
            if replace && source.proof == operation.source && target.proof == *existing {
                fs::fsync(source.reader_file())
                    .context("Sync incoming attachment before exchange")?;
                self.verify_parents()?;
                source.verify(self.music, &self.source, self.source_name)?;
                target.verify(self.music, &self.target, self.target_name)?;
                fs::renameat_with(
                    &self.source,
                    self.source_name,
                    &self.target,
                    self.target_name,
                    RenameFlags::EXCHANGE,
                )
                .context("Exchange attachment winner with the previous target")?;
                self.sync()?;
            } else if !replace {
                ensure!(
                    source.proof == *loser && target.proof == *winner,
                    "Attachment changed before staging"
                );
            }
            let published = self.target_file()?;
            let discarded = self.source_file()?;
            ensure!(
                published.proof.same_object(winner) && discarded.proof.same_object(loser),
                "Attachment pair no longer matches the recorded winner and loser"
            );
            self.verify_parents()?;
            saved.open(self.music)?;
            published.verify(self.music, &self.target, self.target_name)?;
            discarded.verify(self.music, &self.source, self.source_name)?;
            fs::renameat_with(
                &self.source,
                self.source_name,
                &stage,
                SLOT,
                RenameFlags::NOREPLACE,
            )
            .with_context(|| format!("Stage losing attachment at {slot:?}"))?;
            changes = Some(before);
        }
        fs::fsync(&stage)?;
        self.sync()?;
        let published = self.target_file()?;
        let staged = Checked::open(self.music, &stage, SLOT)
            .with_context(|| format!("Check staged attachment {slot:?}"))?;
        ensure!(
            published.proof.same_object(winner) && staged.proof.same_object(loser),
            "Preserving unverified attachment at {slot:?}: winner or staged file changed"
        );
        self.verify_parents()?;
        saved.open(self.music)?;
        if let Some(changes) = changes
            && stat(&self.source, self.source_name)?.is_none()
        {
            changes.record(self.music, record)?;
        }
        let mut next = operation.clone();
        next.source = staged.proof;
        next.target = Some(published.proof);
        next.phase = Phase::Staged;
        Ok(next.checkpoint(self.intent))
    }

    fn winner(&self, operation: &Operation) -> Result<Checked> {
        let target = self.target_file()?;
        ensure!(
            Some(&target.proof) == operation.target.as_ref(),
            "Retained attachment changed at {:?}",
            self.intent.target
        );
        Ok(target)
    }

    fn backup(
        &self,
        operation: &Operation,
        stage: &PinnedDirectory,
        winner: &Proof,
    ) -> Result<Checked> {
        let backup = Checked::open(self.music, stage, BACKUP)?;
        ensure!(
            Some(&backup.proof) == operation.backup.as_ref() && backup.proof.same_bytes(winner),
            "Refusing changed attachment backup"
        );
        Ok(backup)
    }

    fn verify_winner(&self, target: &Checked) -> Result<()> {
        self.verify_parents()?;
        ensure!(
            self.lookup(self.target_name)?.as_deref() == Some(self.target_name),
            "Winner path changed at {:?}",
            self.intent.target
        );
        target.verify(self.music, &self.target, self.target_name)
    }

    fn remove(&self, operation: &Operation, record: &mut Record<'_>) -> Result<Step> {
        let saved = operation
            .stage
            .as_ref()
            .context("Missing attachment stage")?;
        let stage = self.workspace(operation)?;
        let slot = relative_path(&saved.path, SLOT);
        let target = self.winner(operation)?;
        let backup = self.backup(operation, &stage, &target.proof)?;
        ensure!(
            directory_names(&stage)?
                .iter()
                .all(|entry| entry == BACKUP || entry == SLOT),
            "Unexpected occupant in attachment workspace"
        );
        if stat(&stage, SLOT)?.is_some() {
            let staged = Checked::open(self.music, &stage, SLOT)
                .with_context(|| format!("Read staged attachment {slot:?} before deletion"))?;
            ensure!(
                staged.proof == operation.source,
                "Refusing to delete changed staged file {slot:?}"
            );
            let changes = Changes::capture(self.music, &[&slot, &saved.path])?;
            fs::fsync(target.reader_file()).context("Sync retained attachment before deletion")?;
            fs::fsync(&self.target)?;
            saved.open(self.music)?;
            self.verify_winner(&target)?;
            #[cfg(test)]
            super::tests::before_loser_removal();
            backup.verify(self.music, &stage, BACKUP)?;
            staged.verify(self.music, &stage, SLOT)?;
            self.intent.check_target(self.music)?;
            fs::unlinkat(&stage, SLOT, AtFlags::empty())
                .with_context(|| format!("Remove verified losing attachment {slot:?}"))?;
            ensure!(
                stat(&stage, SLOT)?.is_none(),
                "Unexpected entry at {slot:?} after removal"
            );
            changes.record(self.music, record)?;
        }
        fs::fsync(&stage)?;
        saved.open(self.music)?;
        backup.verify(self.music, &stage, BACKUP)?;
        self.verify_winner(&target)
            .context("Winner lost after removal; private backup retained")?;
        let mut next = operation.clone();
        next.phase = Phase::Removed;
        Ok(next.checkpoint(self.intent))
    }

    fn retire(&self, operation: &Operation, record: &mut Record<'_>) -> Result<Step> {
        let saved = operation
            .stage
            .as_ref()
            .context("Missing attachment stage")?;
        let target = self.winner(operation)?;
        let stage = self.workspace(operation)?;
        let from = relative_path(&saved.path, BACKUP);
        let path = relative_path(&saved.path, RECOVERY);
        let changes = Changes::capture(self.music, &[&from, &path, &saved.path])?;
        let original = if stat(&stage, BACKUP)?.is_some() {
            let backup = self.backup(operation, &stage, &target.proof)?;
            ensure!(
                directory_names(&stage)? == [BACKUP],
                "Unexpected occupant alongside winner backup"
            );
            saved.open(self.music)?;
            self.verify_winner(&target)?;
            backup.verify(self.music, &stage, BACKUP)?;
            fs::renameat_with(&stage, BACKUP, &stage, RECOVERY, RenameFlags::NOREPLACE)
                .with_context(|| format!("Move winner backup to {path:?}"))?;
            Some(backup)
        } else {
            None
        };
        fs::fsync(&stage)?;
        saved.open(self.music)?;
        ensure!(
            directory_names(&stage)? == [RECOVERY],
            "Expected only the recovery file at {path:?}"
        );
        let recovery = Checked::open(self.music, &stage, RECOVERY)?;
        let expected = operation
            .backup
            .as_ref()
            .context("Missing winner backup proof")?;
        ensure!(
            recovery.proof.same_object(expected)
                && recovery.proof.same_bytes(&target.proof)
                && (original.is_some() || expected.has_birth() || &recovery.proof == expected),
            "Recovery file differs from the verified backup at {path:?}"
        );
        changes.record(self.music, record)?;
        recovery.verify(self.music, &stage, RECOVERY)?;
        self.verify_winner(&target)?;
        let mut next = operation.clone();
        next.backup = Some(recovery.proof);
        next.phase = Phase::Retired;
        Ok(next.checkpoint(self.intent))
    }

    fn cleanup_recovery(
        &self,
        operation: &Operation,
        saved: &Directory,
        stage: &PinnedDirectory,
        record: &mut Record<'_>,
    ) -> Result<()> {
        let path = relative_path(&saved.path, RECOVERY);
        ensure!(
            directory_names(stage)? == [RECOVERY],
            "Unexpected occupant alongside {path:?}"
        );
        let target = self.winner(operation)?;
        let backup = Checked::open(self.music, stage, RECOVERY)?;
        ensure!(
            Some(&backup.proof) == operation.backup.as_ref()
                && backup.proof.same_bytes(&target.proof),
            "Refusing changed recovery file at {path:?}"
        );
        let changes = Changes::capture(self.music, &[&path, &saved.path])?;
        saved.open(self.music)?;
        self.verify_winner(&target)?;
        #[cfg(test)]
        super::tests::before_backup_removal();
        backup.verify(self.music, stage, RECOVERY)?;
        let result = (|| -> Result<()> {
            self.intent.check_target(self.music)?;
            fs::unlinkat(stage, RECOVERY, AtFlags::empty())
                .with_context(|| format!("Remove committed recovery file {path:?}"))?;
            fs::fsync(stage)?;
            #[cfg(test)]
            super::tests::after_backup_removal();
            saved.open(self.music)?;
            ensure!(
                directory_names(stage)?.is_empty(),
                "Unexpected occupant after backup removal"
            );
            changes.record(self.music, record)?;
            self.verify_winner(&target)
        })();
        if let Err(error) = result {
            if backup.verify(self.music, stage, RECOVERY).is_ok() {
                return Err(error.context(format!("Winner backup retained at {path:?}")));
            }
            let restored = self
                .restore_backup(saved, stage, &backup)
                .with_context(|| {
                    format!("Could not restore private winner backup after {error:#}")
                })?;
            return Err(error.context(format!(
                "Winner could not be confirmed during cleanup; recovered backup at {restored:?}"
            )));
        }
        Ok(())
    }

    fn restore_backup(
        &self,
        saved: &Directory,
        stage: &PinnedDirectory,
        backup: &Checked,
    ) -> Result<String> {
        if saved.open(self.music).is_ok() && Self::private(stage, &saved.path).is_ok() {
            return self.write_rescue(saved, stage, backup);
        }
        let parent = &self.intent.target_parent;
        parent.open(self.music)?;
        let name = format!("{PREFIX}{}", Uuid::new_v4().simple());
        let path = relative_path(&parent.path, &name);
        fs::mkdirat(&self.target, name.as_str(), Mode::from_raw_mode(0o700))
            .with_context(|| format!("Create replacement recovery workspace {path:?}"))?;
        let recovery = self.music.directory(&path)?;
        Self::private(&recovery, &path)?;
        lock_move_directory(&recovery)?;
        let saved = Directory::capture(&path, &recovery)?;
        let restored = self.write_rescue(&saved, &recovery, backup)?;
        fs::fsync(&self.target)
            .with_context(|| format!("Sync recovery directory for {restored:?}"))?;
        Ok(restored)
    }

    fn write_rescue(
        &self,
        saved: &Directory,
        stage: &PinnedDirectory,
        backup: &Checked,
    ) -> Result<String> {
        saved.open(self.music)?;
        let mut name = RECOVERY.to_owned();
        for _ in 0..8 {
            let path = relative_path(&saved.path, &name);
            let empty = match Checked::allocate(self.music, stage, &name) {
                Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::EXIST) => {
                    name = format!("r-{}", &Uuid::new_v4().simple().to_string()[..8]);
                    continue;
                }
                result => result.with_context(|| format!("Reserve rescue backup {path:?}"))?,
            };
            let restored = backup
                .fill_backup(self.music, stage, &name, &empty.proof)
                .with_context(|| format!("Recreate winner backup at {path:?}"))?;
            fs::fsync(stage).with_context(|| format!("Sync recreated winner backup {path:?}"))?;
            saved.open(self.music)?;
            restored.verify(self.music, stage, &name)?;
            return Ok(path);
        }
        bail!("Unable to reserve a recovery file inside {:?}", saved.path)
    }

    fn finish(&self, operation: &Operation, record: &mut Record<'_>) -> Result<Step> {
        let saved = operation
            .stage
            .as_ref()
            .context("Missing attachment stage")?;
        let (_, name) = split_path(&saved.path).context("Invalid attachment stage")?;
        if stat(&self.target, name)?.is_some() {
            let stage = self.workspace(operation)?;
            if stat(&stage, RECOVERY)?.is_some() {
                self.cleanup_recovery(operation, saved, &stage, record)?;
            }
            let changes =
                Changes::capture(self.music, &[&self.intent.target_parent.path, &saved.path])?;
            ensure!(
                directory_names(&stage)?.is_empty(),
                "Unexpected entries in attachment workspace {:?}",
                saved.path
            );
            self.verify_parents()?;
            saved.open(self.music)?;
            fs::unlinkat(&self.target, name, AtFlags::REMOVEDIR)
                .with_context(|| format!("Remove empty attachment workspace {:?}", saved.path))?;
            if stat(&self.target, name)?.is_none() {
                changes.record(self.music, record)?;
            }
        }
        fs::fsync(&self.target)?;
        Ok(operation.receipt(self.intent))
    }
}
