use std::{collections::BTreeMap, path::Path};

use super::{Member, SavedAlbum};
use crate::{
    application::{diagnostics::error_message, relocation::verified_read},
    domain::{
        diagnostics::FileErrorStage,
        jobs::{ItemStatus, JobItem},
        media::Media,
        organization::{
            ArchiveAlbumsOptions, ArchiveAlbumsTarget, ArchiveReleaseTrackError, album_root_for,
            archive_albums_target, archive_release_track,
        },
    },
    infrastructure::{
        audio, discovery,
        filesystem::{
            FileIdentity,
            release_archive::{self as fs, Plan},
        },
    },
};
use anyhow::Result;

pub(super) enum Preparation {
    Move(Box<SavedAlbum>),
    Done(Vec<JobItem>),
}

pub(super) type TrackRead = (String, Media, discovery::FileObservation);

pub(super) fn skipped(path: &str, reason: &str) -> JobItem {
    JobItem {
        path: path.into(),
        actual_path: path.into(),
        status: ItemStatus::Skipped,
        reason: Some(reason.into()),
        media: None,
        details: None,
        missing: vec![],
        updated_fields: Vec::new(),
        links: vec![],
    }
}

fn skip_items(items: &mut [JobItem], reason: &str) {
    for item in items {
        item.reason = Some(reason.into());
    }
}

pub(super) fn plan(
    root: &Path,
    album: &str,
    selected: &[String],
    claims: &BTreeMap<String, FileIdentity>,
    options: &ArchiveAlbumsOptions,
    reads: &mut Vec<TrackRead>,
) -> Result<Preparation> {
    let skip =
        |reason: &str| Preparation::Done(selected.iter().map(|p| skipped(p, reason)).collect());
    let inventory = match fs::inventory_observed(root, album) {
        Ok(inventory) => inventory,
        Err(error) => {
            let reason = fs::inventory_rejection(&error);
            let detail = error_message(&error);
            return Ok(Preparation::Done(
                selected
                    .iter()
                    .map(|path| {
                        skipped(path, reason)
                            .with_file_error(FileErrorStage::Discover, detail.clone())
                    })
                    .collect(),
            ));
        }
    };
    let audio: BTreeMap<_, _> = inventory
        .audio()
        .iter()
        .map(|(p, id)| (p.as_str(), id))
        .collect();
    if claims.len() != selected.len()
        || claims
            .iter()
            .any(|(p, id)| audio.get(p.as_str()).copied() != Some(id))
    {
        return Ok(Preparation::Done(
            selected
                .iter()
                .map(|path| {
                    let item = skipped(path, "source_changed");
                    match (audio.get(path.as_str()), claims.get(path)) {
                        (Some(observed), Some(expected)) if *observed == expected => item,
                        (None, _) => item.with_file_error(
                            FileErrorStage::Verify,
                            error_message(&anyhow::anyhow!(
                                "Album member {path:?} was absent from the inventory of {album:?}"
                            )),
                        ),
                        _ => item.with_file_error(
                            FileErrorStage::Verify,
                            error_message(&anyhow::anyhow!(
                                "Album member {path:?} does not match its captured identity"
                            )),
                        ),
                    }
                })
                .collect(),
        ));
    }
    if let Some(path) = audio.keys().find(|p| album_root_for(p) != album) {
        let error = anyhow::anyhow!("Audio {path:?} belongs to a nested album inside {album:?}");
        let detail = error_message(&error);
        return Ok(Preparation::Done(
            selected
                .iter()
                .map(|path| {
                    skipped(path, "album_archive_unsafe")
                        .with_file_error(FileErrorStage::Discover, detail.clone())
                })
                .collect(),
        ));
    }
    if audio.len() != selected.len() {
        return Ok(skip("album_partial_selection"));
    }
    let mut tracks = vec![];
    let mut members = vec![];
    let mut items = vec![];
    for (path, expected) in audio {
        let mut item = skipped(path, "album_incomplete_metadata");
        match verified_read(root, path, expected, || audio::read_albums(root, path)) {
            Ok(((media, id, tags), observed)) if &id == expected => {
                match archive_release_track(path, &media, &tags) {
                    Ok(track) => tracks.push(track),
                    Err(ArchiveReleaseTrackError::Missing(fields)) => {
                        item.reason = Some("missing_tags".into());
                        item.missing = fields;
                    }
                    Err(ArchiveReleaseTrackError::Skipped(reason)) => {
                        item.reason = Some(reason.into())
                    }
                }
                item.media = Some(media.clone());
                reads.push((path.to_owned(), media.clone(), observed));
                members.push(Member {
                    path: path.into(),
                    media,
                    identity: id,
                });
            }
            Ok(_) => {
                item.actual_path.clear();
                item.reason = Some("source_changed".into());
                let detail = error_message(&anyhow::anyhow!(
                    "Album member {path:?} changed identity while its tags were read"
                ));
                item = item.with_file_error(FileErrorStage::Verify, detail);
            }
            Err(error) => {
                let error = error.context(format!("Read album member {path:?}"));
                let detail = error_message(&error);
                item.status = ItemStatus::Failed;
                item.reason = Some("read_failed".into());
                item = item.with_file_error(FileErrorStage::Read, detail);
            }
        }
        items.push(item);
    }
    if tracks.len() != items.len() || tracks.is_empty() {
        return Ok(Preparation::Done(items));
    }
    let target = match archive_albums_target(&tracks, options) {
        ArchiveAlbumsTarget::Directory(target) => target,
        ArchiveAlbumsTarget::Skipped(reason) => {
            skip_items(&mut items, reason);
            return Ok(Preparation::Done(items));
        }
        ArchiveAlbumsTarget::Missing(fields) => {
            for (item, missing) in items.iter_mut().zip(fields) {
                if !missing.is_empty() {
                    item.reason = Some("missing_tags".into());
                    item.missing = missing;
                }
            }
            return Ok(Preparation::Done(items));
        }
    };
    let prepared = fs::prepare_observed(root, &inventory, &options.destination, &target)?;
    match prepared.result {
        Plan::Ready(intent) => Ok(Preparation::Move(Box::new(SavedAlbum {
            intent,
            members,
            release_key: tracks.remove(0).release_key,
        }))),
        Plan::Unchanged => {
            for item in &mut items {
                item.status = ItemStatus::Unchanged;
                item.reason = None;
            }
            Ok(Preparation::Done(items))
        }
        Plan::Skipped(reason) => {
            skip_items(&mut items, reason);
            if let Some((stage, error)) = prepared.diagnostic {
                let detail = error_message(&error);
                items = items
                    .into_iter()
                    .map(|item| item.with_file_error(stage, detail.clone()))
                    .collect();
            }
            Ok(Preparation::Done(items))
        }
    }
}
