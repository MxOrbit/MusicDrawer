use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use rustix::fs::{OFlags, Stat};

use super::*;
use crate::domain::quality::{AttachmentQuality, AttachmentQualityReason};
use crate::infrastructure::discovery::physical_identity;
use crate::infrastructure::filesystem::activity::{FileReader, guard_for_removal};
use crate::infrastructure::filesystem::image_quality;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Stamp {
    file: FileIdentity,
    changed: (i64, i64),
}

impl Stamp {
    #[allow(clippy::unnecessary_cast)]
    fn read(entry: &Stat) -> Result<Self> {
        ensure!(entry.st_nlink == 1, "Attachment has multiple links");
        Ok(Self {
            file: FileIdentity::of(entry).context("Expected a regular attachment")?,
            changed: (entry.st_ctime as i64, entry.st_ctime_nsec as i64),
        })
    }

    pub(super) fn matches(&self, expected: &FileIdentity) -> bool {
        &self.file == expected
    }

    pub(super) fn at(
        music: &MusicRoot<'_>,
        directory: &PinnedDirectory,
        name: &str,
    ) -> Result<Option<Self>> {
        let Some(entry) = stat(directory, name)? else {
            return Ok(None);
        };
        music.volume.check_entry(directory, name, &entry)?;
        Ok(Some(Self::read(&entry)?))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Proof {
    pub stamp: Stamp,
    identity: String,
    digest: [u8; 32],
}

impl Proof {
    pub(super) fn identity(&self) -> &FileIdentity {
        &self.stamp.file
    }

    pub(super) fn matches_bytes(&self, bytes: &[u8]) -> bool {
        self.digest == *blake3::hash(bytes).as_bytes()
    }

    pub(super) fn has_birth(&self) -> bool {
        !self.identity.ends_with(":-")
    }

    pub(super) fn same_bytes(&self, other: &Self) -> bool {
        self.digest == other.digest && self.stamp.file.size == other.stamp.file.size
    }

    pub(super) fn same_object(&self, other: &Self) -> bool {
        self.stamp.file == other.stamp.file
            && self.identity == other.identity
            && self.same_bytes(other)
    }
}

pub(super) struct Checked {
    pub proof: Proof,
    reader: FileReader,
}

impl Checked {
    pub(super) fn reader_file(&self) -> &File {
        self.reader.file()
    }

    pub(super) fn open(
        music: &MusicRoot<'_>,
        directory: &PinnedDirectory,
        name: &str,
    ) -> Result<Self> {
        let stamp = Stamp::at(music, directory, name)?
            .with_context(|| format!("Missing attachment {name:?}"))?;
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = File::from(
            fs::openat(directory, name, flags, Mode::empty())
                .with_context(|| format!("Open attachment {name:?}"))?,
        );
        let reader = guard_for_removal(file)?;
        let identity = physical_identity(reader.file(), &stamp.file)?;
        let mut hasher = blake3::Hasher::new();
        hasher
            .update_reader(reader.file())
            .with_context(|| format!("Hash attachment {name:?}"))?;
        ensure!(
            hasher.count() == stamp.file.size,
            "Incomplete attachment {name:?}"
        );
        let checked = Self {
            proof: Proof {
                stamp,
                identity,
                digest: *hasher.finalize().as_bytes(),
            },
            reader,
        };
        checked.verify(music, directory, name)?;
        Ok(checked)
    }

    pub(super) fn verify(
        &self,
        music: &MusicRoot<'_>,
        directory: &PinnedDirectory,
        name: &str,
    ) -> Result<()> {
        ensure!(
            Stamp::read(&fs::fstat(self.reader.file())?)? == self.proof.stamp
                && Stamp::at(music, directory, name)?.as_ref() == Some(&self.proof.stamp),
            "Attachment changed while checking {name:?}"
        );
        Ok(())
    }

    pub(super) fn allocate(
        music: &MusicRoot<'_>,
        stage: &PinnedDirectory,
        name: &str,
    ) -> Result<Self> {
        let flags =
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let output = fs::openat(stage, name, flags, Mode::from_raw_mode(0o600))?;
        fs::fsync(&output)?;
        let empty = Self::open(music, stage, name)?;
        ensure!(
            Stamp::read(&fs::fstat(&output)?)? == empty.proof.stamp
                && empty.proof.stamp.file.size == 0,
            "New attachment backup changed during allocation"
        );
        Ok(empty)
    }

    pub(super) fn fill_backup(
        &self,
        music: &MusicRoot<'_>,
        stage: &PinnedDirectory,
        name: &str,
        allocated: &Proof,
    ) -> Result<Self> {
        let current = Self::open(music, stage, name)?;
        ensure!(
            current.proof == *allocated
                || (allocated.has_birth() && current.proof.identity == allocated.identity),
            "Attachment backup inode changed since allocation"
        );
        let written = current.proof.stamp.file.size;
        let size = self.proof.stamp.file.size;
        let mut source = self.reader_file();
        source.rewind()?;
        ensure!(written <= size, "Unexpected data in attachment backup");
        if written == size {
            ensure!(
                current.proof.same_bytes(&self.proof),
                "Attachment backup content changed"
            );
            current.reader_file().sync_all()?;
            current.verify(music, stage, name)?;
            return Ok(current);
        }
        if written != 0 {
            let mut prefix = blake3::Hasher::new();
            prefix.update_reader(source.take(written))?;
            ensure!(
                prefix.count() == written && prefix.finalize().as_bytes() == &current.proof.digest,
                "Attachment backup prefix changed"
            );
        }
        let flags =
            OFlags::APPEND | OFlags::WRONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut output = File::from(fs::openat(stage, name, flags, Mode::empty())?);
        current.verify(music, stage, name)?;
        ensure!(
            Stamp::read(&fs::fstat(&output)?)? == current.proof.stamp,
            "Attachment backup changed before writing"
        );
        source.seek(SeekFrom::Start(written))?;
        let remaining = size - written;
        ensure!(
            std::io::copy(&mut source.take(remaining), &mut output)? == remaining,
            "Incomplete attachment backup"
        );
        output.sync_all()?;
        let backup = Self::open(music, stage, name)?;
        ensure!(
            Stamp::read(&fs::fstat(&output)?)? == backup.proof.stamp
                && backup.proof.same_bytes(&self.proof),
            "Attachment backup differs from verified winner"
        );
        Ok(backup)
    }

    fn quality(&self, extension: &str) -> Result<AttachmentQuality> {
        let size = self.proof.stamp.file.size;
        if matches!(extension, "pdf" | "nfo" | "log" | "txt") {
            return Ok(AttachmentQuality::Document { bytes: size });
        }
        ensure!(
            size <= image_quality::MAX_INPUT as u64,
            "Image exceeds the decoding budget"
        );
        let mut file = self.reader.file();
        file.rewind()?;
        let mut bytes = Vec::with_capacity(size as usize);
        file.take(size + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == size && blake3::hash(&bytes).as_bytes() == &self.proof.digest,
            "Image changed during comparison"
        );
        let pixels = image_quality::pixels(&bytes, extension)?;
        Ok(AttachmentQuality::Image {
            pixels,
            bytes: size,
        })
    }
}

pub(super) fn compare(
    source: &Checked,
    target: &Checked,
    extension: &str,
    policy: AttachmentPolicy,
) -> (AttachmentAction, String) {
    if source.proof.same_bytes(&target.proof) {
        return (
            AttachmentAction::Deduplicated,
            "Identical BLAKE3 digests and sizes; removed source duplicate".into(),
        );
    }
    if policy == AttachmentPolicy::KeepAll {
        return (
            AttachmentAction::Renamed,
            "Different contents; kept both attachments".into(),
        );
    }
    let (source, target) = match (source.quality(extension), target.quality(extension)) {
        (Ok(source), Ok(target)) => (source, target),
        (Err(error), _) | (_, Err(error)) => {
            return (
                AttachmentAction::Renamed,
                format!(
                    "Kept both attachments because image quality could not be verified: {error:#}"
                ),
            );
        }
    };
    let Some((order, reason)) = source.compare(target) else {
        return (
            AttachmentAction::Renamed,
            "Kept both attachments because neither image could be decoded".into(),
        );
    };
    let reason = match reason {
        AttachmentQualityReason::NonEmpty => "non-empty file",
        AttachmentQualityReason::Decodable => "decodable image",
        AttachmentQualityReason::Pixels => "higher pixel count",
        AttachmentQualityReason::Size => "larger file",
        AttachmentQualityReason::Equal => "equal quality",
    };
    if order.is_gt() {
        (
            AttachmentAction::ReplacedTarget,
            format!("Replaced target and permanently removed its prior contents: {reason}"),
        )
    } else {
        (
            AttachmentAction::KeptTarget,
            format!("Kept target and permanently removed source: {reason}"),
        )
    }
}
