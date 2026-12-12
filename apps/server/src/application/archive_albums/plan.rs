use std::{collections::BTreeMap, path::Path, time::Duration};

use super::{ARCHIVE_CONFLICT, Member, MemberVersion, SavedAlbum, archive_reason};
use crate::{
    application::{albums::read_album_media, diagnostics::error_message, queue::Deferred},
    domain::{
        diagnostics::FileErrorStage,
        inventory::CachedMedia,
        jobs::{ItemStatus, JobItem},
        media::Media,
        organization::{
            ArchiveAlbumsOptions, ArchiveAlbumsTarget, ArchiveReleaseTrackError, album_root_for,
            archive_albums_target, archive_release_track,
        },
    },
    infrastructure::{
        discovery,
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

fn same_companions(before: &[(String, FileIdentity)], after: &[(String, FileIdentity)]) -> bool {
    before.len() == after.len()
        && before
            .iter()
            .zip(after)
            .all(|((path, old), (current, new))| {
                path == current
                    && (old == new
                        || (old.same_file(new)
                            && Path::new(path)
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))))
            })
}

pub(super) fn plan(
    root: &Path,
    album: &str,
    selected: &[String],
    claims: &BTreeMap<String, (FileIdentity, Option<CachedMedia>)>,
    options: &ArchiveAlbumsOptions,
    previous: Option<&SavedAlbum>,
    reads: &mut Vec<TrackRead>,
) -> Result<Preparation> {
    let skip =
        |reason: &str| Preparation::Done(selected.iter().map(|p| skipped(p, reason)).collect());
    let changed = |detail: String| {
        Preparation::Done(
            selected
                .iter()
                .map(|path| {
                    skipped(path, ARCHIVE_CONFLICT)
                        .with_file_error(FileErrorStage::Verify, detail.clone())
                })
                .collect(),
        )
    };
    if let Some(previous) = previous
        && let Err(error) = previous.intent.activity(root)
    {
        return Ok(changed(error_message(
            &error.context("Recheck original album before replanning"),
        )));
    }
    let inventory = match fs::inventory_observed(root, album) {
        Ok(inventory) => inventory,
        Err(error) => {
            let reason = archive_reason(fs::inventory_rejection(&error));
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
        || claims.iter().any(|(p, (id, _))| {
            !audio
                .get(p.as_str())
                .is_some_and(|found| id.same_file(found))
        })
    {
        return Ok(Preparation::Done(
            selected
                .iter()
                .map(|path| {
                    let item = skipped(path, ARCHIVE_CONFLICT);
                    match (audio.get(path.as_str()), claims.get(path)) {
                        (Some(observed), Some((expected, _))) if expected.same_file(observed) => {
                            item
                        }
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
    if let Some(previous) = previous
        && (!previous
            .companions
            .as_deref()
            .is_some_and(|before| same_companions(before, inventory.companions()))
            || previous.members.len() != audio.len()
            || previous
                .members
                .iter()
                .zip(&audio)
                .any(|(old, (path, id))| old.path != *path || !old.identity.same_file(id)))
    {
        return Ok(changed(
            "The album's members or companion files changed after planning".into(),
        ));
    }
    let mut tracks = vec![];
    let mut members = vec![];
    let mut items = vec![];
    for (index, (path, expected)) in audio.into_iter().enumerate() {
        let mut item = skipped(path, "album_incomplete_metadata");
        let (claimed, cached) = &claims[path];
        if claimed != expected {
            return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
        }
        match read_album_media(root, path, expected, cached.as_ref()) {
            Ok((media, observed)) => {
                let cache = media.cache.as_ref().expect("verified album metadata");
                if let Some(previous) = previous
                    && !previous.members[index].version.as_ref().is_some_and(|old| {
                        !old.physical_identity.ends_with(":-")
                            && old.physical_identity == observed.identity
                    })
                {
                    reads.clear();
                    return Ok(changed(format!(
                        "Original album member {path:?} could not be verified for replanning"
                    )));
                }
                match archive_release_track(path, &media, &cache.albums) {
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
                let version = MemberVersion {
                    physical_identity: observed.identity.clone(),
                    version: observed.version.clone(),
                    changed: cache.changed,
                };
                reads.push((path.to_owned(), media.clone(), observed));
                members.push(Member {
                    path: path.into(),
                    version: Some(version),
                    media,
                    identity: expected.clone(),
                });
            }
            Err(error)
                if error.is::<discovery::ReadChanged>()
                    || error.is::<discovery::ScanReadBusy>() =>
            {
                return Err(Deferred::new("file_busy", Duration::from_secs(1)).into());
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
    if let Some(previous) = previous
        && previous
            .members
            .iter()
            .zip(&members)
            .all(|(old, new)| old.version == new.version)
    {
        return Ok(changed(
            "Album tree changed without a verified audio version change".into(),
        ));
    }
    let (target, release_key) = match archive_albums_target(&tracks, options) {
        ArchiveAlbumsTarget::Directory { path, release_key } => (path, release_key),
        ArchiveAlbumsTarget::DateConflict {
            first: (first, date),
            other: (other, other_date),
        } => {
            let detail = error_message(&anyhow::anyhow!(
                "Conflicting release dates: {date:?} in {:?} and {other_date:?} in {:?}",
                items[first].path,
                items[other].path,
            ));
            skip_items(&mut items, "album_date_conflict");
            return Ok(Preparation::Done(
                items
                    .into_iter()
                    .map(|item| item.with_file_error(FileErrorStage::Plan, detail.clone()))
                    .collect(),
            ));
        }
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
            release_key,
            companions: Some(inventory.companions().to_vec()),
            replanned: previous.is_some(),
        }))),
        Plan::Unchanged => {
            for item in &mut items {
                item.status = ItemStatus::Unchanged;
                item.reason = None;
            }
            Ok(Preparation::Done(items))
        }
        Plan::Skipped(reason) => {
            skip_items(&mut items, archive_reason(reason));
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
