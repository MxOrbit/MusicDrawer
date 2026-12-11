use std::{fmt, path::Path};

use anyhow::{Result, ensure};
use lofty::file::FileType;
use serde::Serialize;
use tokio::task::spawn_blocking;
use utoipa::ToSchema;

use super::{Application, root_key};
use crate::{
    domain::{media::Media, refinement::RevisionChanged, tagging::Artwork},
    infrastructure::audio::viewer::OpenedAudio,
};

#[derive(Serialize, ToSchema)]
pub(crate) struct ViewerFile {
    pub(crate) file_id: String,
    /// Path relative to the configured music root.
    pub(crate) path: String,
    /// Opaque version of this file, passed to the audio and cover endpoints.
    pub(crate) revision: String,
    pub(crate) media: Media,
    /// Audio container or format identified from the file.
    pub(crate) format: String,
    pub(crate) size: u64,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) bitrate_kbps: Option<u32>,
    pub(crate) sample_rate: Option<u32>,
    pub(crate) bit_depth: Option<u8>,
    pub(crate) channels: Option<u8>,
}

#[derive(Debug)]
pub(crate) enum ViewerError {
    Invalid,
    Unavailable,
    CoverNotFound,
    Changed,
}

impl fmt::Display for ViewerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid viewer query",
            Self::Unavailable => "audio file unavailable",
            Self::CoverNotFound => "no supported embedded cover",
            Self::Changed => "audio file changed since inspection",
        })
    }
}

impl std::error::Error for ViewerError {}

impl Application {
    async fn read_viewer<T: Send + 'static>(
        &self,
        file_id: String,
        revision: Option<String>,
        read: impl FnOnce(OpenedAudio, &Path, String) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        ensure!(
            uuid::Uuid::parse_str(&file_id).is_ok()
                && revision
                    .as_ref()
                    .is_none_or(|value| blake3::Hash::from_hex(value).is_ok()),
            ViewerError::Invalid
        );
        let key = self.inventory_root_key()?.to_owned();
        let (file, expected) = self
            .store
            .inventory_target(&key, &file_id)
            .await?
            .ok_or(ViewerError::Unavailable)?;
        let permit = self.refinement_reads.clone().acquire_owned().await?;
        let root = self.root.clone();
        spawn_blocking(move || {
            let _permit = permit;
            ensure!(root_key(&root)? == key, RevisionChanged);
            let path = file.path;
            let audio = OpenedAudio::open(&root, &path)?;
            audio.verify_inventory(&root, &path, &expected)?;
            ensure!(
                revision
                    .as_ref()
                    .is_none_or(|value| value == &audio.revision),
                RevisionChanged
            );
            read(audio, &root, path)
        })
        .await?
        .map_err(|error| {
            if error.is::<RevisionChanged>() {
                ViewerError::Changed.into()
            } else {
                tracing::debug!(%error, "could not read current audio file");
                ViewerError::Unavailable.into()
            }
        })
    }

    pub(crate) async fn viewer_file(&self, file_id: String) -> Result<ViewerFile> {
        let id = file_id.clone();
        self.read_viewer(file_id, None, move |audio, root, path| {
            let (media, kind, properties) = audio.details(root, &path)?;
            let format = match kind {
                FileType::Mpeg => "MP3",
                FileType::Mp4 => "M4A",
                FileType::Flac => "FLAC",
                FileType::Wav => "WAV",
                FileType::Vorbis => "Ogg Vorbis",
                FileType::Opus => "Ogg Opus",
                FileType::Speex => "Ogg Speex",
                _ => anyhow::bail!("unsupported audio container"),
            };
            Ok(ViewerFile {
                file_id: id,
                path,
                revision: audio.revision,
                size: audio.size,
                media,
                format: format.into(),
                duration_ms: u64::try_from(properties.duration().as_millis())
                    .ok()
                    .filter(|&value| value > 0),
                bitrate_kbps: properties.audio_bitrate().filter(|&value| value > 0),
                sample_rate: properties.sample_rate().filter(|&value| value > 0),
                bit_depth: properties.bit_depth().filter(|&value| value > 0),
                channels: properties.channels().filter(|&value| value > 0),
            })
        })
        .await
    }

    pub(crate) async fn viewer_cover(&self, file_id: String, revision: String) -> Result<Artwork> {
        self.read_viewer(file_id, Some(revision), |audio, root, path| {
            audio.cover(root, &path)
        })
        .await?
        .ok_or_else(|| ViewerError::CoverNotFound.into())
    }

    pub(crate) async fn viewer_audio(
        &self,
        file_id: String,
        revision: String,
    ) -> Result<(OpenedAudio, &'static str)> {
        self.read_viewer(file_id, Some(revision), |audio, root, path| {
            let mime = audio.mime(root, &path)?;
            Ok((audio, mime))
        })
        .await
    }
}
