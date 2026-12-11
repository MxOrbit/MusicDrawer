use std::{fs::File, io::BufReader, os::unix::fs::FileExt, path::Path};

use anyhow::{Context, Result, ensure};
use lofty::{file::FileType, probe::Probe};

use crate::{
    domain::{inventory::FileVersion, media::Media, refinement::RevisionChanged, tagging::Artwork},
    infrastructure::{
        discovery,
        filesystem::{FileIdentity, PinnedDirectory, open_parent},
    },
};

use super::{lrc_bytes, media_snapshot, open_regular_file, supported_types, tagging};

pub(crate) struct OpenedAudio {
    parent: PinnedDirectory,
    file: File,
    identity: FileIdentity,
    changed: (i64, i64),
    pub(crate) size: u64,
    pub(crate) revision: String,
}

impl OpenedAudio {
    pub(crate) fn open(root: &Path, path: &str) -> Result<Self> {
        let (parent, name) = open_parent(root, path)?;
        let file = open_regular_file(&parent, name)?;
        let identity = FileIdentity::from_file(&file)?;
        let changed = tagging::change_time(&file)?;
        let size = file.metadata()?.len();
        let stamp = serde_json::to_vec(&(path, &parent.ancestors, &identity, changed))?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"musicdrawer-viewer-v1\0");
        hasher.update(&stamp);
        let revision = hasher.finalize().to_hex().to_string();
        let audio = Self {
            parent,
            file,
            identity,
            changed,
            size,
            revision,
        };
        audio.check()?;
        Ok(audio)
    }

    pub(crate) fn verify_inventory(
        &self,
        root: &Path,
        path: &str,
        expected: &FileVersion,
    ) -> Result<()> {
        let physical = discovery::physical_identity(&self.file, &self.identity)?;
        ensure!(physical == expected.identity, RevisionChanged);
        // A recycled inode on a filesystem without birth time can only be
        // ruled out while the recorded version still agrees.
        if physical.ends_with(":-") {
            let seen = discovery::observe_file(root, path, &self.identity)?;
            ensure!(
                seen.identity == physical && seen.version == expected.version,
                RevisionChanged
            );
        }
        self.check()
    }

    pub(crate) fn details(
        &self,
        root: &Path,
        path: &str,
    ) -> Result<(Media, FileType, lofty::properties::FileProperties)> {
        use lofty::file::{AudioFile, TaggedFileExt};

        let tags = tagging::parse(&self.file, path)?;
        let name = path.rsplit('/').next().unwrap_or(path);
        let mut media = media_snapshot(&tags, lrc_bytes(&self.parent, name)?);
        media.has_cover = tagging::supported_cover(&tags).is_some();
        self.check_path(root, path)?;
        Ok((media, tags.file_type(), tags.properties().to_owned()))
    }

    pub(crate) fn cover(&self, root: &Path, path: &str) -> Result<Option<Artwork>> {
        let tags = tagging::parse(&self.file, path)?;
        self.check_path(root, path)?;
        Ok(
            tagging::supported_cover(&tags).map(|(mime, bytes)| Artwork {
                mime: mime.to_owned(),
                data: bytes.to_vec(),
            }),
        )
    }

    pub(crate) fn mime(&self, root: &Path, path: &str) -> Result<&'static str> {
        let kind = Probe::new(BufReader::new(&self.file))
            .guess_file_type()?
            .file_type()
            .filter(|kind| supported_types(Path::new(path)).contains(kind))
            .context("unexpected audio container")?;
        let mime = match kind {
            FileType::Mpeg => "audio/mpeg",
            FileType::Mp4 => "audio/mp4",
            FileType::Flac => "audio/flac",
            FileType::Wav => "audio/wav",
            FileType::Vorbis | FileType::Opus | FileType::Speex => "audio/ogg",
            _ => anyhow::bail!("unsupported audio container"),
        };
        self.check_path(root, path)?;
        Ok(mime)
    }

    pub(crate) fn read_at(&self, offset: u64, length: usize) -> Result<Vec<u8>> {
        self.check()?;
        let mut bytes = vec![0; length];
        self.file.read_exact_at(&mut bytes, offset)?;
        self.check()?;
        Ok(bytes)
    }

    fn check(&self) -> Result<()> {
        ensure!(
            self.identity == FileIdentity::from_file(&self.file)?
                && self.changed == tagging::change_time(&self.file)?
                && self.size == self.file.metadata()?.len(),
            RevisionChanged
        );
        Ok(())
    }

    fn check_path(&self, root: &Path, path: &str) -> Result<()> {
        self.check()?;
        let current = Self::open(root, path).map_err(|_| RevisionChanged)?;
        ensure!(self.revision == current.revision, RevisionChanged);
        Ok(())
    }
}
