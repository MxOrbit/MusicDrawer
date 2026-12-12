use std::{io::Read, path::Path};

use anyhow::{Context, Result, anyhow};
use lofty::{
    file::{TaggedFile, TaggedFileExt},
    picture::PictureType,
    tag::{Accessor, ItemKey, Tag, TagType},
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::{
    domain::{
        inventory::CachedMedia,
        jobs::{ItemStatus, JobItem},
        media::Media,
        tagging::{SearchHints, TagField, TaggingOptions, lyrics_have_body},
    },
    infrastructure::{
        discovery::{self, FileObservation, ReadChanged, ScanReadBusy},
        filesystem::{
            DirectoryId, FileIdentity, PinnedDirectory,
            activity::{self, GuardResult},
            denied_path, open_parent,
        },
    },
};

use super::{
    super::media_with_cache, change_time, local, open_regular_file, parse_tagged, sync_lyrics, tags,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TagBusy {
    Locked,
    Changed,
}

impl std::fmt::Display for TagBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Locked => "music file is locked",
            Self::Changed => "music file changed before tagging",
        })
    }
}

impl std::error::Error for TagBusy {}

pub(crate) struct Inspection {
    pub hints: Option<SearchHints>,
    pub identity: FileIdentity,
    pub media: Media,
    pub(super) time: (i64, i64),
    pub(super) ancestors: Vec<DirectoryId>,
    pub(super) present: Vec<TagField>,
    pub(super) sidecar: Option<bool>,
}

pub(crate) fn inspect(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    options: &TaggingOptions,
    cached: Option<&CachedMedia>,
) -> Result<(Inspection, FileObservation)> {
    let guard = match activity::try_guard(root, path, Some(expected))? {
        GuardResult::Ready(guard) => guard,
        GuardResult::Busy => return Err(TagBusy::Locked.into()),
        GuardResult::Changed => return Err(TagBusy::Changed.into()),
    };
    let (directory, name) = open_parent(root, path)
        .map_err(tag_read_error)
        .context("open parent directory for tag inspection")?;
    let file = guard.file();
    let time = change_time(file)?;
    let before = discovery::observe_file(root, path, expected).map_err(tag_read_error)?;
    if before.changed != time {
        return Err(TagBusy::Changed.into());
    }
    let inspected = (|| -> Result<_> {
        let sidecar = options
            .fields
            .contains(&TagField::Lyrics)
            .then(|| has_sidecar(&directory, name))
            .transpose()?;
        if let Some(cached) = cached
            && cached.matches(&before, path)
            && let Some(cache) = &cached.media.cache
        {
            let complete = !options.overwrite
                && options.fields.iter().all(|field| {
                    cache.present.contains(field)
                        || *field == TagField::Lyrics && sidecar == Some(true)
                });
            if complete || cache.hints.is_some() {
                return Ok((
                    cache.hints.clone(),
                    cached.media.clone(),
                    cache.present.clone(),
                    sidecar,
                ));
            }
        }

        let (tagged, album_tags) = parse_tagged(file, path, true)?;
        let mut media = media_with_cache(&tagged, album_tags, time, path, before.lyrics.clone());
        let hints = super::search_hints(&tagged);
        if let Some(cache) = &mut media.cache {
            cache.hints = Some(hints.clone());
        }
        let present = media.cache.as_ref().map_or_else(
            || super::embedded_fields(&tagged),
            |cache| cache.present.clone(),
        );
        Ok((Some(hints), media, present, sidecar))
    })();
    let after = discovery::observe_file(root, path, expected).map_err(tag_read_error)?;
    if before != after
        || !guard.recheck()?
        || directory.ancestors != open_parent(root, path).map_err(tag_read_error)?.0.ancestors
    {
        return Err(TagBusy::Changed.into());
    }
    let (hints, media, mut present, sidecar) = inspected.context("inspect embedded audio tags")?;
    if sidecar == Some(true) && !present.contains(&TagField::Lyrics) {
        present.push(TagField::Lyrics);
    }
    Ok((
        Inspection {
            hints,
            identity: expected.clone(),
            media,
            present,
            sidecar,
            time,
            ancestors: directory.ancestors,
        },
        after,
    ))
}

fn tag_read_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<ReadChanged>() || denied_path(&error) {
        TagBusy::Changed.into()
    } else if error.is::<ScanReadBusy>() {
        TagBusy::Locked.into()
    } else {
        error
    }
}

impl Inspection {
    pub fn pending(&self, options: &TaggingOptions) -> Vec<TagField> {
        options
            .fields
            .iter()
            .copied()
            .filter(|field| options.overwrite || !self.present.contains(field))
            .collect()
    }

    pub fn item(
        self,
        path: String,
        status: ItemStatus,
        reason: Option<&str>,
        options: &TaggingOptions,
    ) -> JobItem {
        let mut item = JobItem::failed(path, reason.unwrap_or_default());
        item.status = status;
        item.reason = reason.map(str::to_owned);
        item.media = Some(self.media);
        Report::new(&options.fields, &self.present).apply(&mut item);
        item
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Report {
    missing: Vec<TagField>,
    updated: Vec<TagField>,
}

impl Report {
    pub fn new(selected: &[TagField], present: &[TagField]) -> Self {
        Self {
            missing: selected
                .iter()
                .copied()
                .filter(|field| !present.contains(field))
                .collect(),
            updated: Vec::new(),
        }
    }

    pub fn apply(&self, item: &mut JobItem) {
        if item.status == ItemStatus::Updated {
            item.updated_fields.clone_from(&self.updated);
        }
        item.missing = self
            .missing
            .iter()
            .filter(|field| !item.updated_fields.contains(field))
            .map(|field| field.as_str().to_owned())
            .collect();
    }

    pub fn apply_updated(&mut self, fields: Vec<TagField>) {
        self.updated = fields;
    }
}

pub(super) fn present_fields(
    file: &TaggedFile,
    sidecar: bool,
    selected: &[TagField],
) -> Vec<TagField> {
    selected
        .iter()
        .copied()
        .filter(|field| match field {
            TagField::Title => local(file, &[ItemKey::TrackTitle]).is_some(),
            TagField::Artist => local(file, &[ItemKey::TrackArtist]).is_some(),
            TagField::Album => local(file, &[ItemKey::AlbumTitle]).is_some(),
            TagField::AlbumArtist => local(file, &[ItemKey::AlbumArtist]).is_some(),
            TagField::Date => local(
                file,
                &[ItemKey::RecordingDate, ItemKey::Year, ItemKey::ReleaseDate],
            )
            .is_some(),
            TagField::RecordingId => local(file, &[ItemKey::MusicBrainzRecordingId]).is_some(),
            TagField::ReleaseId => local(file, &[ItemKey::MusicBrainzReleaseId]).is_some(),
            TagField::Track => tags(file).any(|tag| tag.track().is_some_and(|n| n > 0)),
            TagField::Disc => tags(file).any(|tag| tag.disk().is_some_and(|n| n > 0)),
            TagField::Lyrics => sidecar || has_embedded_lyrics(file),
            TagField::Artwork => front_cover(file).is_some(),
        })
        .collect()
}

pub(super) fn front_cover(file: &TaggedFile) -> Option<&lofty::picture::Picture> {
    tags(file).flat_map(Tag::pictures).find(|pic| {
        !pic.data().is_empty()
            && (pic.pic_type() == PictureType::CoverFront
                || file.primary_tag_type() == TagType::Mp4Ilst)
    })
}

pub(super) fn has_embedded_lyrics(file: &TaggedFile) -> bool {
    tags(file).any(|tag| {
        tag.get_strings(ItemKey::Lyrics)
            .chain(tag.get_strings(ItemKey::UnsyncLyrics))
            .any(lyrics_have_body)
            || sync_lyrics(tag)
                .is_some_and(|lines| lines.iter().any(|(_, line)| lyrics_have_body(line)))
    })
}

pub(super) fn has_sidecar(directory: &PinnedDirectory, name: &str) -> Result<bool> {
    // Keep lookup descriptor-relative and bounded, including files being imported.
    const LIMIT: u64 = 1024 * 1024;
    for extension in crate::infrastructure::filesystem::LRC_EXTENSIONS {
        let sidecar = Path::new(name).with_extension(extension);
        let sidecar = sidecar
            .to_str()
            .ok_or_else(|| anyhow!("invalid sidecar name"))?;
        let file = match open_regular_file(directory, sidecar) {
            Ok(file) => file,
            Err(error)
                if error.downcast_ref::<Errno>().is_some_and(|code| {
                    matches!(*code, Errno::NOENT | Errno::LOOP | Errno::NAMETOOLONG)
                }) =>
            {
                continue;
            }
            Err(error) => {
                // Symlinks and nonregular names cannot supply local lyrics.
                if rustix::fs::statat(directory, sidecar, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
                    .is_ok_and(|stat| {
                        rustix::fs::FileType::from_raw_mode(stat.st_mode)
                            != rustix::fs::FileType::RegularFile
                    })
                {
                    continue;
                }
                return Err(error.context(format!("open lyrics sidecar {sidecar:?}")));
            }
        };
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read lyrics sidecar {sidecar:?}"))?;
        let truncated = bytes.len() as u64 > LIMIT;
        bytes.truncate(LIMIT as usize);
        let lyrics = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
            let little_endian = bytes[0] == 0xff;
            let (units, _) = bytes[2..].as_chunks::<2>();
            let units: Vec<_> = units
                .iter()
                .map(|&pair| {
                    if little_endian {
                        u16::from_le_bytes(pair)
                    } else {
                        u16::from_be_bytes(pair)
                    }
                })
                .collect();
            String::from_utf16_lossy(&units).into()
        } else {
            String::from_utf8_lossy(&bytes)
        };
        let body = if truncated {
            lyrics
                .rsplit_once('\n')
                .map_or("", |(complete, _)| complete)
        } else {
            &lyrics
        };
        if lyrics_have_body(body) {
            return Ok(true);
        }
    }
    Ok(false)
}
