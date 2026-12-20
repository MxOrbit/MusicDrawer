use std::path::Path;

use anyhow::{Context, Result};
use lofty::{
    file::{TaggedFile, TaggedFileExt},
    picture::PictureType,
    tag::{Accessor, ItemKey, Tag, TagType},
};
use serde::{Deserialize, Serialize};

use crate::{
    domain::{
        inventory::CachedMedia,
        jobs::{ItemStatus, JobItem},
        media::Media,
        tagging::{SearchHints, TagField, TaggingOptions},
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

use super::{super::media_with_cache, change_time, local, parse_tagged, tags};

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
    let (directory, _) = open_parent(root, path)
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
            .then_some(before.lyrics.is_some());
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
        let cache = media.cache.as_mut().context("missing parsed audio cache")?;
        cache.hints = Some(hints.clone());
        let present = cache.present.clone();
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

pub(super) fn tag_read_error(error: anyhow::Error) -> anyhow::Error {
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
    lyrics: bool,
    selected: &[TagField],
) -> Vec<TagField> {
    selected
        .iter()
        .copied()
        .filter(|field| match field {
            TagField::Genre => local(file, &[ItemKey::Genre]).is_some(),
            TagField::Composer => local(file, &[ItemKey::Composer]).is_some(),
            TagField::Lyricist => local(file, &[ItemKey::Lyricist]).is_some(),
            TagField::Conductor => local(file, &[ItemKey::Conductor]).is_some(),
            TagField::Isrc => local(file, &[ItemKey::Isrc]).is_some(),
            TagField::Publisher => local(file, &[ItemKey::Label, ItemKey::Publisher]).is_some(),
            TagField::Copyright => local(file, &[ItemKey::CopyrightMessage]).is_some(),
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
            TagField::Lyrics => lyrics,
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

pub(super) fn has_sidecar(directory: &PinnedDirectory, name: &str) -> Result<bool> {
    Ok(super::super::preferred_lyrics(directory, name)
        .map_err(tag_read_error)?
        .is_some())
}
