use std::{collections::BTreeMap, path::Path};

use super::super::album_planning::{ArchiveSource, FolderPlan, normalized};
use super::order::{AlbumOrder, Dependency};
use super::{
    ARCHIVE_CONFLICT, Application, Member, MemberVersion, SavedAlbum, archive_reason, queue,
};
use crate::{
    application::{albums::read_album_media, diagnostics::error_message, queue::Deferred},
    domain::{
        diagnostics::{FileErrorStage, SourceLookup},
        inventory::CachedMedia,
        jobs::{ItemStatus, Job, JobItem},
        media::Media,
        organization::{
            ArchiveAlbumsOptions, ArchiveAlbumsTarget, ArchiveReleaseTrack,
            ArchiveReleaseTrackError, MAX_PATH_BYTES, album_root_for, archive_album,
            archive_albums_target, archive_release_track,
        },
    },
    infrastructure::{
        discovery,
        filesystem::{
            FileIdentity,
            release_archive::{self as fs, Plan},
        },
        storage::AlbumDirectory,
    },
};
use anyhow::Result;

pub(super) enum Preparation {
    Move(Box<SavedAlbum>),
    Merge(Box<MergePlan>),
    Wait(Dependency),
    Done(Vec<JobItem>),
}

/// A merge operates on the verified members and their paths relative to the
/// album, never on the directory as a single rename. Keep disc subdirectories.
pub(super) struct MergePlan {
    folder: FolderPlan,
    inventory: fs::Inventory,
    members: Vec<Member>,
    sources: Vec<SourceLookup>,
}

impl MergePlan {
    pub(super) fn pending_items(self, root: &Path) -> Result<Vec<JobItem>> {
        let notice = self.folder.merge_notice(self.inventory.retained());
        let target = root.join(&self.folder.target);
        let mut items = Vec::with_capacity(self.members.len());
        for member in self.members {
            let relative = Path::new(&member.path).strip_prefix(self.inventory.album_root())?;
            let output = target.join(relative);
            let mut item = skipped(&member.path, "album_merge_required");
            item.media = Some(member.media);
            attach_sources(&mut item, &self.sources);
            item.details.get_or_insert_with(Box::default).album_plan = Some(notice.clone());
            if output.as_os_str().len() > MAX_PATH_BYTES {
                item.reason = Some("invalid_filename".into());
                item = item.with_file_error(
                    FileErrorStage::Plan,
                    error_message(&anyhow::anyhow!(
                        "Destination for {:?} under {:?} exceeds the filesystem path limit",
                        member.path,
                        self.folder.target
                    )),
                );
            }
            items.push(item);
        }
        Ok(items)
    }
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

pub(super) enum Inspection {
    Done(Vec<JobItem>),
    Ready(Box<InspectedAlbum>),
}

pub(super) struct InspectedAlbum {
    inventory: fs::Inventory,
    registration: Option<AlbumDirectory>,
    members: Vec<Member>,
    tracks: Vec<ArchiveReleaseTrack>,
    items: Vec<JobItem>,
    replanned: bool,
}

pub(super) fn inspect(
    root: &Path,
    album: &str,
    selected: &[String],
    claims: &BTreeMap<String, (FileIdentity, Option<CachedMedia>)>,
    registration: Option<AlbumDirectory>,
    previous: Option<&SavedAlbum>,
    reads: &mut Vec<TrackRead>,
) -> Result<Inspection> {
    let skip =
        |reason: &str| Inspection::Done(selected.iter().map(|p| skipped(p, reason)).collect());
    let changed = |detail: String| {
        Inspection::Done(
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
            return Ok(Inspection::Done(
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
        return Ok(Inspection::Done(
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
        return Ok(Inspection::Done(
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
            return Err(Deferred::busy_path(path));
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
                let registered_release = registration.as_ref().map(|row| row.release_key.as_str());
                match archive_release_track(path, &cache.albums, registered_release) {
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
                return Err(Deferred::busy_path(path));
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
        return Ok(Inspection::Done(items));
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
    Ok(Inspection::Ready(Box::new(InspectedAlbum {
        inventory,
        registration,
        members,
        tracks,
        items,
        replanned: previous.is_some(),
    })))
}

pub(super) async fn prepare(
    app: &Application,
    job: &Job,
    inspection: Inspection,
    options: &ArchiveAlbumsOptions,
    order: &AlbumOrder,
) -> Result<Preparation> {
    let InspectedAlbum {
        inventory,
        registration,
        members,
        tracks,
        mut items,
        replanned,
    } = match inspection {
        Inspection::Done(items) => return Ok(Preparation::Done(items)),
        Inspection::Ready(album) => *album,
    };
    let mut sources = Vec::new();
    let mut proof = blake3::Hasher::new();
    for member in &members {
        if let Some(version) = &member.version {
            proof.update(version.physical_identity.as_bytes());
            if version.physical_identity.ends_with(":-") {
                proof.update(version.version.as_bytes());
            }
            proof.update(&[0]);
        }
    }
    let source = ArchiveSource {
        path: inventory.album_root(),
        template: &options.directory_template,
        order,
        registration,
        witness: proof.finalize().to_hex().to_string(),
    };
    let mut release = None;
    let target = match archive_album(&tracks, options) {
        Ok(album) => {
            let mut date = None;
            if options.lookup_enabled() && album.date.is_none() {
                let lookup_start = std::time::Instant::now();
                let result = app
                    .lookup_album_date(
                        job,
                        inventory.album_root(),
                        &album,
                        &members,
                        &options.catalogs,
                    )
                    .await?;
                app.activity.exclude_lookup(
                    &job.id,
                    inventory.album_root(),
                    lookup_start.elapsed(),
                );
                date = result.date;
                sources = result.sources;
                queue::check_cancelled()?;
            }
            let mut confirmed = album.release.with_date(date.as_deref());
            if let Some(prior) = source.confirmed_date(&confirmed)? {
                confirmed = confirmed.with_date(Some(&prior));
            }
            let target = archive_albums_target(&album, options, confirmed.date());
            release = Some(confirmed);
            target
        }
        Err(reason) => reason,
    };
    for item in &mut items {
        attach_sources(item, &sources);
    }
    let proposed = match target {
        ArchiveAlbumsTarget::Directory { path, .. } => path,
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
    let release = release.expect("directory requires an identified album");
    let folder = match app
        .archive_folder(&options.destination, &proposed, &release, source)
        .await
    {
        Ok(plan) => plan,
        Err(error) if error.is::<Dependency>() => {
            let mut edge = error.downcast::<Dependency>()?;
            edge.sources = sources;
            return Ok(Preparation::Wait(edge));
        }
        Err(error) if error.is::<Deferred>() => return Err(error),
        Err(error) => {
            let detail = error_message(&error);
            skip_items(&mut items, "directory_unavailable");
            return Ok(Preparation::Done(
                items
                    .into_iter()
                    .map(|item| item.with_file_error(FileErrorStage::Plan, detail.clone()))
                    .collect(),
            ));
        }
    };
    let target = folder.target.clone();
    if target != inventory.album_root() && (folder.needs_merge() || inventory.needs_merge()) {
        if Path::new(&normalized(&target)).starts_with(normalized(inventory.album_root())) {
            skip_items(&mut items, ARCHIVE_CONFLICT);
            return Ok(Preparation::Done(
                items
                    .into_iter()
                    .map(|item| {
                        item.with_file_error(
                            FileErrorStage::Plan,
                            format!(
                                "The destination {target:?} is inside the source album {:?}",
                                inventory.album_root()
                            ),
                        )
                    })
                    .collect(),
            ));
        }
        return Ok(Preparation::Merge(Box::new(MergePlan {
            folder,
            inventory,
            members,
            sources,
        })));
    }
    let root = app.root.clone();
    let destination = options.destination.clone();
    let (prepared, inventory) = tokio::task::spawn_blocking(move || {
        let report = fs::prepare_observed(&root, &inventory, &destination, &target);
        (report, inventory)
    })
    .await?;
    let prepared = prepared?;
    match prepared.result {
        Plan::Ready(intent) => Ok(Preparation::Move(Box::new(SavedAlbum {
            intent,
            members,
            folder: Some(folder),
            companions: Some(inventory.companions().to_vec()),
            replanned,
            sources,
        }))),
        Plan::Unchanged => {
            for item in &mut items {
                item.status = ItemStatus::Unchanged;
                item.reason = None;
            }
            Ok(Preparation::Done(items))
        }
        Plan::Skipped("destination_exists") => {
            Err(Deferred::new("waiting_for_task", std::time::Duration::from_millis(100)).into())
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

pub(super) fn attach_sources(item: &mut JobItem, sources: &[SourceLookup]) {
    if !sources.is_empty() {
        item.details.get_or_insert_with(Box::default).sources = sources.to_vec();
    }
}
