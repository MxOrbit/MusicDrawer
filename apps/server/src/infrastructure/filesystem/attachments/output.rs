use std::{fs::File, io::Write};

use rustix::fs::OFlags;
use uuid::Uuid;

use super::*;
use crate::domain::organization::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct CopyProof {
    from: Directory,
    to: Directory,
    input: Proof,
    output: Proof,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Staged {
    proof: CopyProof,
    name: String,
    target: String,
}

fn parts(path: &str) -> Result<(&str, &str)> {
    ensure!(
        valid_path(path) && (ordinary(path) || extension(path) == "cue"),
        "Invalid album attachment path {path:?}"
    );
    split_path(path).context("Invalid attachment filename")
}

pub(crate) fn available(root: &Path, proposed: &str, keep_both: bool) -> Result<Option<String>> {
    let (parent, name) = parts(proposed)?;
    let music = MusicRoot::open(root)?;
    let directory = music.directory(parent)?;
    let vacant =
        |name: &str| -> Result<bool> { Ok(lookup_attachment(&directory, parent, name)?.is_none()) };
    if music.fits(proposed, 0) && vacant(name)? {
        return Ok(Some(proposed.to_owned()));
    }
    if !keep_both {
        return Ok(None);
    }
    let (stem, ext) = name.rsplit_once('.').context("Missing extension")?;
    let limit = MAX_COMPONENT_BYTES
        .min(MAX_PATH_BYTES.saturating_sub(root.join(parent).as_os_str().len() + 1));
    for index in 2..=10_000 {
        let suffix = format!(" ({index}).{ext}");
        let end = stem.floor_char_boundary(limit.saturating_sub(suffix.len()));
        ensure!(end > 0, "No room for an attachment suffix");
        let candidate = format!("{}{suffix}", &stem[..end]);
        if vacant(&candidate)? {
            return Ok(Some(relative_path(parent, &candidate)));
        }
    }
    anyhow::bail!("No free destination for {proposed:?}")
}

impl CopyProof {
    pub(crate) fn verify(&self, root: &Path, source: &str, target: &str) -> Result<bool> {
        let (from, input) = parts(source)?;
        let (to, output) = parts(target)?;
        if self.from.path != from || self.to.path != to || extension(source) != extension(target) {
            return Ok(false);
        }
        let music = MusicRoot::open(root)?;
        for (saved, name, proof) in [
            (&self.from, input, &self.input),
            (&self.to, output, &self.output),
        ] {
            let directory = match saved.open(&music) {
                Ok(dir) => dir,
                Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            };
            let Some(entry) = stat(&directory, name)? else {
                return Ok(false);
            };
            if FileIdentity::of(&entry).is_none()
                || entry.st_nlink != 1
                || Stamp::at(&music, &directory, name)?.as_ref() != Some(&proof.stamp)
                || Checked::open(&music, &directory, name)?.proof != *proof
            {
                return Ok(false);
            }
            saved.open(&music)?;
        }
        Ok(true)
    }

    pub(crate) fn matches(&self, rewritten: Option<&[u8]>) -> bool {
        match rewritten {
            None => self.output.same_bytes(&self.input),
            Some(bytes) => self.output.matches_bytes(bytes),
        }
    }
}

pub(crate) fn stage(
    root: &Path,
    source: &str,
    expected: &FileIdentity,
    target: &str,
    rewritten: Option<&[u8]>,
    record: &mut Record<'_>,
) -> Result<Staged> {
    let music = MusicRoot::open(root)?;
    let (from, source_name) = parts(source)?;
    let (to, target_name) = parts(target)?;
    ensure!(
        extension(source) == extension(target)
            && (rewritten.is_none() || extension(source) == "cue"),
        "Unexpected attachment format"
    );
    let original = music.directory(from)?;
    let destination = music.directory(to)?;
    lock_move_directory(&destination)?;
    let input = Checked::open(&music, &original, source_name)?;
    ensure!(
        input.proof.stamp.matches(expected),
        "Source changed before staging"
    );
    ensure!(
        lookup_attachment(&destination, to, target_name)?.is_none(),
        "Attachment destination became occupied"
    );
    let name = format!(".musicdrawer-attachment-{}.tmp", Uuid::new_v4().simple());
    let path = relative_path(to, &name);
    ensure!(music.fits(&path, 0), "Attachment stage path too long");
    let changes = Changes::capture(&music, &[to, &path])?;
    let from = Directory::capture(from, &original)?;
    let to = Directory::capture(to, &destination)?;
    let output = if let Some(bytes) = rewritten {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let mut file = File::from(fs::openat(
            &destination,
            name.as_str(),
            flags,
            Mode::from_raw_mode(0o600),
        )?);
        file.write_all(bytes)?;
        file.sync_all()?;
        let output = Checked::open(&music, &destination, &name)?;
        ensure!(
            output.proof.stamp.matches(&FileIdentity::from_file(&file)?)
                && output.proof.matches_bytes(bytes),
            "Staged CUE changed"
        );
        output
    } else {
        let empty = Checked::allocate(&music, &destination, &name)?.proof;
        input.fill_backup(&music, &destination, &name, &empty)?
    };
    fs::fsync(&destination)?;
    from.open(&music)?;
    to.open(&music)?;
    input.verify(&music, &original, source_name)?;
    output.verify(&music, &destination, &name)?;
    changes.record(&music, record)?;
    Ok(Staged {
        name,
        target: target.to_owned(),
        proof: CopyProof {
            from,
            to,
            input: input.proof,
            output: output.proof,
        },
    })
}

impl Staged {
    pub(crate) fn matches(&self, rewritten: Option<&[u8]>) -> bool {
        self.proof.matches(rewritten)
    }

    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    pub(crate) fn publish(
        &self,
        root: &Path,
        source: &str,
        guard: &TargetGuard,
        record: &mut Record<'_>,
    ) -> Result<CopyProof> {
        let music = MusicRoot::open(root)?;
        let (from, source_name) = parts(source)?;
        let (to, target) = parts(&self.target)?;
        ensure!(
            from == self.proof.from.path
                && to == self.proof.to.path
                && self.name.starts_with(".musicdrawer-attachment-")
                && self.name.ends_with(".tmp")
                && !self.name.contains('/'),
            "Attachment checkpoint paths changed"
        );
        let source = self.proof.from.open(&music)?;
        let destination = self.proof.to.open(&music)?;
        lock_move_directory(&destination)?;
        let input = Checked::open(&music, &source, source_name)?;
        ensure!(
            input.proof == self.proof.input,
            "Source changed after staging"
        );
        let staged = relative_path(to, &self.name);
        let changes = Changes::capture(&music, &[to, &self.target, &staged])?;
        let published = if stat(&destination, &self.name)?.is_some() {
            let file = Checked::open(&music, &destination, &self.name)?;
            ensure!(file.proof == self.proof.output, "Staged attachment changed");
            guard.verify(root)?;
            self.proof.from.open(&music)?;
            self.proof.to.open(&music)?;
            input.verify(&music, &source, source_name)?;
            file.verify(&music, &destination, &self.name)?;
            ensure!(
                lookup_attachment(&destination, to, target)?.is_none(),
                "Attachment destination became occupied"
            );
            fs::renameat_with(
                &destination,
                self.name.as_str(),
                &destination,
                target,
                RenameFlags::NOREPLACE,
            )?;
            true
        } else {
            false
        };
        fs::fsync(&destination)?;
        self.proof.to.open(&music)?;
        let output = Checked::open(&music, &destination, target)?;
        ensure!(
            output.proof.same_object(&self.proof.output)
                && (published || output.proof.has_birth() || output.proof == self.proof.output),
            "Published attachment identity cannot be verified"
        );
        if published {
            changes.record(&music, record)?;
        }
        Ok(CopyProof {
            output: output.proof,
            ..self.proof.clone()
        })
    }
}
