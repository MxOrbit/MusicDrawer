use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    Application,
    activity::Activity,
    companions::{CompanionOptions, CompanionWork},
    diagnostics::error_message,
    queue::{check_cancelled, interruptible},
};
use crate::{
    domain::{
        admission::normalized_path,
        diagnostics::{AttachmentAction, AttachmentResult, JobFileDetails},
        jobs::{ItemStatus, Job, JobItem, JobKind, TagSelection},
        organization::{AttachmentPolicy, album_root_for},
        sources::{SourceAction, contains_path},
    },
    infrastructure::{
        discovery::{ScanPath, ScanRoot},
        filesystem::{self, FileIdentity, activity::MoveBusy, attachments, cue},
    },
};

const GROUP: &str = "group_albums";
const INPUTS: &str = "group_inputs";
const FINISHED: &str = "null";

#[derive(Default, Serialize, Deserialize)]
struct Snapshot {
    audio: Vec<(String, FileIdentity)>,
    #[serde(default)]
    pinned_target: Option<String>,
    files: Vec<Companion>,
    notices: Vec<AttachmentResult>,
    cleanup: Option<attachments::Cleanup>,
    source_directory: Option<attachments::Directory>,
}

#[derive(Serialize, Deserialize)]
struct Companion {
    path: String,
    work: CompanionWork,
}

#[derive(Serialize, Deserialize)]
struct Work {
    job: String,
    owners: Vec<String>,
    source: String,
    target: String,
    anchor: String,
    policy: AttachmentPolicy,
    update_cue: bool,
    paths: BTreeMap<String, String>,
    proofs: Vec<(String, FileIdentity)>,
    files: Vec<Companion>,
    notices: Vec<AttachmentResult>,
    cleanup: Option<attachments::Cleanup>,
    source_directory: Option<attachments::Directory>,
    target_directory: Option<attachments::Directory>,
}

struct Movement {
    original: String,
    target: String,
    identity: FileIdentity,
}

#[derive(Serialize, Deserialize)]
struct GroupInputs {
    owner: String,
    snapshot: Snapshot,
    planned: BTreeMap<String, PlannedOutput>,
    destination: Option<attachments::Directory>,
}

#[derive(Serialize, Deserialize)]
struct PlannedOutput {
    target: String,
    physical: String,
    identity: FileIdentity,
}

impl GroupInputs {
    fn observe(&self, root: &Path) -> Result<BTreeMap<String, Movement>> {
        self.snapshot
            .source_directory
            .as_ref()
            .context("Missing original group directory")?
            .verify(root)?;
        let scan = ScanRoot::open(root)?;
        let mut moved = BTreeMap::new();
        for (path, plan) in &self.planned {
            match scan.exact(path)? {
                ScanPath::Audio(stamp)
                    if stamp.file_identity() == &plan.identity
                        && stamp.physical_identity() == plan.physical =>
                {
                    continue;
                }
                ScanPath::Missing(_) => {}
                _ => anyhow::bail!("Group source changed at {path:?}"),
            }
            let ScanPath::Audio(stamp) = scan.exact(&plan.target)? else {
                anyhow::bail!("Missing planned group output {:?}", plan.target);
            };
            ensure!(
                stamp.file_identity() == &plan.identity
                    && stamp.physical_identity() == plan.physical,
                "Group output changed at {:?}",
                plan.target
            );
            moved.insert(
                path.clone(),
                Movement {
                    original: path.clone(),
                    target: plan.target.clone(),
                    identity: plan.identity.clone(),
                },
            );
        }
        if !moved.is_empty()
            && let Some(destination) = &self.destination
        {
            destination.verify(root)?;
        }
        scan.recheck()?;
        Ok(moved)
    }

    fn plan(
        &mut self,
        root: &Path,
        path: &str,
        target: &str,
        expected: &FileIdentity,
    ) -> Result<bool> {
        let Some((_, identity)) = self
            .snapshot
            .audio
            .iter()
            .find(|(source, _)| source == path)
        else {
            return Ok(false);
        };
        if identity != expected {
            return Ok(false);
        }
        let scan = ScanRoot::open(root)?;
        let ScanPath::Audio(input) = scan.probe(path)? else {
            return Ok(false);
        };
        if input.file_identity() != identity {
            return Ok(false);
        }
        if let Some(folder) = self.snapshot.pinned_target.as_deref()
            && self.destination.is_none()
        {
            self.destination = match attachments::Directory::capture_at(root, folder) {
                Ok(directory) => Some(directory),
                Err(error)
                    if error.downcast_ref::<rustix::io::Errno>()
                        == Some(&rustix::io::Errno::NOENT) =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
        }
        self.planned.insert(
            path.to_owned(),
            PlannedOutput {
                target: target.to_owned(),
                physical: input.physical_identity(),
                identity: identity.clone(),
            },
        );
        Ok(true)
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn directory_for(job: &Job, path: &str) -> String {
    let album = album_root_for(path);
    if contains_path(&job.directory, &album) {
        album
    } else {
        parent(path).to_owned()
    }
}

fn retained(path: &str, message: &str) -> AttachmentResult {
    AttachmentResult {
        source: path.into(),
        target: path.into(),
        action: AttachmentAction::Retained,
        message: Some(message.into()),
    }
}

fn capture(
    root: &Path,
    directory: &str,
    track: &str,
    group: Option<(&str, AttachmentPolicy)>,
    job_directory: &str,
) -> Result<Snapshot> {
    let inventory = attachments::inventory(root, directory)?;
    let files: Vec<_> = inventory
        .companions()
        .iter()
        .filter(|(path, _)| {
            group.is_some() && attachments::ordinary(path)
                || Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
        })
        .map(|entry| {
            let mut work = CompanionWork::capture(root, std::slice::from_ref(entry));
            if let Some((target, policy)) = group
                && target != directory
                && attachments::ordinary(&entry.0)
            {
                work.pin_targets(root, directory, target, policy);
            }
            Companion {
                path: entry.0.clone(),
                work,
            }
        })
        .collect();
    if files.is_empty()
        && (group.is_none()
            || directory == job_directory
                && inventory
                    .audio()
                    .iter()
                    .all(|(path, _)| parent(path) == directory))
    {
        return Ok(Snapshot::default());
    }
    ensure!(
        inventory.audio().iter().any(|(path, _)| path == track),
        "Audio source {track:?} could not be verified in the album inventory"
    );
    Ok(Snapshot {
        audio: inventory.audio().to_vec(),
        pinned_target: group.map(|(target, _)| target.to_owned()),
        files,
        notices: vec![],
        cleanup: group
            .is_some()
            .then(|| attachments::cleanup_plan(root, &inventory))
            .transpose()?,
        source_directory: Some(attachments::Directory::capture_at(root, directory)?),
    })
}

fn update_cue(job: &Job) -> bool {
    match job.kind {
        JobKind::Rename => job.options.update_cue,
        JobKind::ArchiveTracks => job
            .archive
            .as_ref()
            .is_some_and(|options| options.update_cue),
        JobKind::GroupAlbums => job
            .group_albums
            .as_ref()
            .is_some_and(|options| options.update_cue),
        _ => false,
    }
}

fn processes_sidecars(job: &Job) -> bool {
    matches!(job.kind, JobKind::ArchiveTracks | JobKind::GroupAlbums)
        || (job.kind == JobKind::Rename && job.options.update_cue)
}

fn shared_destination<'a>(
    job: &Job,
    source: &'a str,
    snapshot: &Snapshot,
    moves: &'a BTreeMap<String, Movement>,
) -> &'a str {
    if matches!(job.kind, JobKind::GroupAlbums | JobKind::ArchiveTracks)
        && !snapshot.audio.is_empty()
        && moves.len() == snapshot.audio.len()
        && let Some(first) = moves.values().next()
    {
        let folder = parent(&first.target);
        if snapshot.audio.iter().all(|(path, expected)| {
            moves.get(path).is_some_and(|movement| {
                movement.identity == *expected && parent(&movement.target) == folder
            })
        }) {
            return folder;
        }
    }
    source
}

impl Work {
    fn complete(&self) -> bool {
        self.files.iter().all(|file| file.work.complete()) && self.cleanup.is_none()
    }

    fn next_path(&self) -> Option<&str> {
        self.files.iter().find_map(|file| file.work.current_path())
    }

    fn advance(&mut self, root: &Path, activity: &Activity) -> Result<bool> {
        for (path, expected) in &self.proofs {
            ensure!(
                filesystem::identity(root, path)? == *expected,
                "Audio changed at {path:?}"
            );
        }
        if let Some(target) = &self.target_directory {
            target.verify(root)?;
        }
        if let Some(file) = self
            .files
            .iter_mut()
            .find(|file| file.work.current_path().is_some())
        {
            if let Some(source) = &self.source_directory {
                source.verify(root)?;
            }
            if self.source != self.target {
                ensure!(
                    !attachments::audio_remains(root, &self.source)?,
                    "Other music remains in {:?}",
                    self.source
                );
            }
            let source = if attachments::ordinary(&file.path) {
                self.source.as_str()
            } else {
                parent(&file.path)
            };
            let options = CompanionOptions {
                source,
                target: if self.source == self.target {
                    source
                } else {
                    &self.target
                },
                paths: &self.paths,
                policy: self.policy,
                update_cue: self.update_cue,
            };
            return file.work.advance(root, activity, &options);
        }
        if let Some(cleanup) = &self.cleanup
            && self.files.iter().all(|file| file.work.complete())
        {
            attachments::cleanup(root, cleanup, &mut |path, before, after| {
                activity.record_entry(path, before, after);
            })?;
            self.cleanup = None;
        }
        Ok(false)
    }
}

impl Application {
    pub(super) async fn capture_track_sidecars(
        &self,
        job: &Job,
        source: &str,
        target: &str,
        group_identity: Option<&FileIdentity>,
    ) -> Result<()> {
        if !processes_sidecars(job) {
            return Ok(());
        }
        let directory = directory_for(job, source);
        if let Some(options) = &job.group_albums
            && let Some(identity) = group_identity
        {
            let root = self.inventory_root_key()?;
            if let Some(saved) = self
                .store
                .album_work(root, INPUTS, &directory, &options.destination)
                .await?
            {
                let mut inputs: GroupInputs = serde_json::from_str(&saved)?;
                let mut replace = false;
                if inputs.owner != job.id {
                    let root = self.root.clone();
                    let (returned, observation) = spawn_blocking(move || {
                        let observed = inputs.observe(&root);
                        (inputs, observed)
                    })
                    .await?;
                    inputs = returned;
                    match observation {
                        Ok(verified) => replace = verified.is_empty(),
                        Err(_) => return Ok(()),
                    }
                }
                if replace {
                    ensure!(
                        self.store
                            .finish_album_work(
                                root,
                                INPUTS,
                                &directory,
                                &options.destination,
                                &saved
                            )
                            .await?,
                        "Unpublished group plan changed for {directory:?}"
                    );
                } else {
                    return self
                        .save_group_input(job, inputs, Some(&saved), source, target, identity)
                        .await;
                }
            }
        }
        if self.store.has_job_sidecars(&job.id, &directory).await? {
            return Ok(());
        }
        let pending = job.kind == JobKind::GroupAlbums
            && self
                .store
                .album_work(
                    self.inventory_root_key()?,
                    GROUP,
                    &directory,
                    parent(target),
                )
                .await?
                .is_some();
        let snapshot = if !pending && self.source_path_owned(job, &directory).await? {
            let root = self.root.clone();
            let source = source.to_owned();
            let folder = directory.clone();
            let job_directory = job.directory.clone();
            let target = parent(target).to_owned();
            let policy = job
                .group_albums
                .as_ref()
                .map(|options| options.attachment_policy);
            spawn_blocking(move || {
                let group = policy.map(|policy| (target.as_str(), policy));
                capture(&root, &folder, &source, group, &job_directory).unwrap_or_else(|error| {
                    let mut snapshot = Snapshot::default();
                    snapshot
                        .notices
                        .push(retained(&folder, &error_message(&error)));
                    if let Ok(paths) = cue::discover(&root, &[source]) {
                        for path in paths {
                            if let Ok(identity) = filesystem::identity(&root, &path) {
                                let work =
                                    CompanionWork::capture(&root, &[(path.clone(), identity)]);
                                snapshot.files.push(Companion { path, work });
                            }
                        }
                    }
                    snapshot
                })
            })
            .await?
        } else {
            Snapshot::default()
        };
        let payload = serde_json::to_string(&snapshot)?;
        if let Some(identity) = group_identity
            && snapshot.pinned_target.is_some()
            && (!snapshot.files.is_empty() || snapshot.cleanup.is_some())
            && job
                .selection
                .as_ref()
                .is_none_or(|TagSelection::Paths { paths }| {
                    snapshot.audio.iter().all(|(path, _)| paths.contains(path))
                })
        {
            let inputs = GroupInputs {
                owner: job.id.clone(),
                snapshot,
                planned: BTreeMap::new(),
                destination: None,
            };
            self.save_group_input(job, inputs, None, source, target, identity)
                .await?;
        }
        self.store
            .save_job_sidecars(&job.id, &directory, &payload)
            .await?;
        Ok(())
    }

    async fn save_group_input(
        &self,
        job: &Job,
        mut inputs: GroupInputs,
        previous: Option<&str>,
        path: &str,
        target: &str,
        identity: &FileIdentity,
    ) -> Result<()> {
        let directory = directory_for(job, path);
        let anchor = &job
            .group_albums
            .as_ref()
            .context("Missing group options")?
            .destination;
        let root = self.root.clone();
        let source = path.to_owned();
        let target = target.to_owned();
        let identity = identity.clone();
        let payload = spawn_blocking(move || {
            if inputs.plan(&root, &source, &target, &identity)? {
                return anyhow::Ok(Some(serde_json::to_string(&inputs)?));
            }
            Ok(None)
        })
        .await??;
        if let Some(payload) = payload {
            ensure!(
                self.store
                    .save_album_work(
                        self.inventory_root_key()?,
                        INPUTS,
                        &directory,
                        anchor,
                        previous,
                        &payload
                    )
                    .await?,
                "Concurrent group planning for {directory:?}"
            );
        }
        Ok(())
    }

    pub(super) async fn pin_group_output(&self, job: &Job, path: &str, output: &str) -> Result<()> {
        let root = self.inventory_root_key()?;
        let source = directory_for(job, path);
        let anchor = &job
            .group_albums
            .as_ref()
            .context("Missing group options")?
            .destination;
        let Some(saved) = self.store.album_work(root, INPUTS, &source, anchor).await? else {
            return Ok(());
        };
        let mut inputs: GroupInputs = serde_json::from_str(&saved)?;
        if inputs.destination.is_some()
            || inputs.snapshot.pinned_target.as_deref() != Some(parent(output))
            || inputs
                .planned
                .get(path)
                .is_none_or(|plan| plan.target != output)
        {
            return Ok(());
        }
        let music = self.root.clone();
        let target = parent(output).to_owned();
        inputs.destination = Some(
            spawn_blocking(move || attachments::Directory::capture_at(&music, &target)).await??,
        );
        ensure!(
            self.store
                .save_album_work(
                    root,
                    INPUTS,
                    &source,
                    anchor,
                    Some(&saved),
                    &serde_json::to_string(&inputs)?
                )
                .await?,
            "Group inputs changed before confirming the destination directory"
        );
        Ok(())
    }

    async fn recover_group_inputs(
        &self,
        job: &Job,
        folders: &BTreeMap<String, BTreeMap<String, Movement>>,
        recovering: &mut BTreeSet<String>,
    ) -> Result<()> {
        let options = job.group_albums.as_ref().context("Missing group options")?;
        let key = self.inventory_root_key()?;
        let mut cursor: Option<(String, String)> = None;
        while let Some((source, anchor, saved)) = self
            .store
            .next_album_work(
                key,
                INPUTS,
                cursor
                    .as_ref()
                    .map(|(source, anchor)| (source.as_str(), anchor.as_str())),
            )
            .await?
        {
            check_cancelled()?;
            cursor = Some((source.clone(), anchor.clone()));
            if anchor != options.destination {
                continue;
            }
            let inputs: GroupInputs = serde_json::from_str(&saved)?;
            if (inputs.owner != job.id
                && (job.selection.is_some() || !contains_path(&job.directory, &source)))
                || !self.source_path_owned(job, &source).await?
            {
                continue;
            }
            let _guard = self.mutation.lock().await;
            check_cancelled()?;
            let target = inputs
                .snapshot
                .pinned_target
                .clone()
                .context("Missing planned group folder")?;
            let root = self.root.clone();
            let (inputs, observed) = spawn_blocking(move || {
                let observed = inputs.observe(&root);
                (inputs, observed)
            })
            .await?;
            let mut observed = match observed {
                Ok(observed) => observed,
                Err(error) => {
                    recovering.insert(source.clone());
                    let detail = error_message(&error.context(format!("Verify original group inputs at {source:?} before moving attachments to {target:?}")));
                    let issue = retained(&source, &detail);
                    if let Some(moves) = folders.get(&source) {
                        for movement in moves.values() {
                            self.store
                                .add_job_attachments(
                                    &job.id,
                                    &movement.original,
                                    std::slice::from_ref(&issue),
                                    true,
                                )
                                .await?;
                        }
                    } else {
                        let mut item = JobItem::failed(source.clone(), "album_attachment_failed");
                        item.details = Some(Box::new(JobFileDetails {
                            partial_album: true,
                            attachments: vec![issue],
                            ..Default::default()
                        }));
                        self.store.put_item(&job.id, &item).await?;
                    }
                    continue;
                }
            };
            if observed.is_empty() {
                self.store
                    .finish_album_work(key, INPUTS, &source, &anchor, &saved)
                    .await?;
                continue;
            }
            let current = folders.get(&source);
            if source == target
                || observed
                    .values()
                    .any(|movement| parent(&movement.target) != target)
                || current.is_some_and(|moves| {
                    moves.iter().any(|(path, moved)| {
                        observed.get(path).is_none_or(|plan| {
                            plan.target != moved.target || plan.identity != moved.identity
                        })
                    })
                })
            {
                if inputs.owner == job.id {
                    self.store
                        .finish_album_work(key, INPUTS, &source, &anchor, &saved)
                        .await?;
                } else {
                    recovering.insert(source.clone());
                }
                continue;
            }
            let mut owners = Vec::new();
            let mut pending = 0;
            for (path, _) in &inputs.snapshot.audio {
                if let Some(receipt) = current.and_then(|moves| moves.get(path)) {
                    owners.push(receipt.original.clone());
                    if let Some(movement) = observed.get_mut(path) {
                        movement.original.clone_from(&receipt.original);
                    }
                } else if !observed.contains_key(path) {
                    pending += 1;
                    if self.store.has_input_item(&job.id, path).await? {
                        owners.push(path.clone());
                    }
                }
            }
            if pending != 0 {
                recovering.insert(source.clone());
                if !owners.is_empty() {
                    let message = format!(
                        "Waiting for {pending} remaining album tracks before moving shared attachments"
                    );
                    let notices: Vec<_> = inputs
                        .snapshot
                        .files
                        .iter()
                        .map(|file| retained(&file.path, &message))
                        .collect();
                    for owner in owners {
                        self.store
                            .add_job_attachments(&job.id, &owner, &notices, true)
                            .await?;
                    }
                }
                continue;
            }
            let mut work = self
                .plan_track_sidecars(
                    job,
                    source.clone(),
                    target.clone(),
                    observed,
                    inputs.snapshot,
                )
                .await?;
            if owners.is_empty() {
                work.job = inputs.owner;
            } else {
                work.owners = owners;
            }
            if let Some(cleanup) = &mut work.cleanup {
                self.protect_directories(job, cleanup).await?;
            }
            ensure!(
                self.store
                    .promote_group_inputs(
                        key,
                        &source,
                        &anchor,
                        &saved,
                        &target,
                        &serde_json::to_string(&work)?
                    )
                    .await?,
                "Concurrent group promotion for {source:?}"
            );
            recovering.insert(source);
        }
        Ok(())
    }

    pub(super) async fn finish_track_sidecars(&self, job: &Job) -> Result<()> {
        if !processes_sidecars(job) {
            return Ok(());
        }
        check_cancelled()?;
        let mut folders = BTreeMap::<String, BTreeMap<String, Movement>>::new();
        for (original, source, target, identity) in self.store.job_file_moves(&job.id).await? {
            folders
                .entry(directory_for(job, &source))
                .or_default()
                .insert(
                    source,
                    Movement {
                        original,
                        target,
                        identity,
                    },
                );
        }
        let mut active = FuturesUnordered::new();
        let mut recovering = BTreeSet::new();
        if let Some(options) = &job.group_albums {
            self.recover_group_inputs(job, &folders, &mut recovering)
                .await?;
            let mut after = None;
            while let Some((source, target, payload)) = self
                .store
                .next_album_work(
                    self.inventory_root_key()?,
                    GROUP,
                    after.as_ref().map(|(source, target): &(String, String)| {
                        (source.as_str(), target.as_str())
                    }),
                )
                .await?
            {
                check_cancelled()?;
                after = Some((source.clone(), target.clone()));
                let mut work: Work = serde_json::from_str(&payload)?;
                ensure!(
                    work.source == source && work.target == target,
                    "Group attachment paths changed"
                );
                recovering.insert(source.clone());
                if work.job != job.id {
                    if job.selection.is_some()
                        || work.anchor != options.destination
                        || !contains_path(&job.directory, &source)
                        || !contains_path(&options.destination, &target)
                        || !self.source_path_owned(job, &source).await?
                    {
                        continue;
                    }
                    work.policy = options.attachment_policy;
                    work.update_cue = options.update_cue;
                    for file in &mut work.files {
                        file.work.retry();
                    }
                }
                active.push(self.process_track_sidecars(job, work, Some(payload)));
            }
        }
        for (directory, moves) in folders {
            check_cancelled()?;
            if recovering.contains(&directory) {
                continue;
            }
            let Some((snapshot, saved)) = self.store.job_sidecars(&job.id, &directory).await?
            else {
                continue;
            };
            if saved.as_deref() == Some(FINISHED) {
                continue;
            }
            if let Some(payload) = saved {
                active.push(self.process_track_sidecars(
                    job,
                    serde_json::from_str(&payload)?,
                    Some(payload),
                ));
                continue;
            }
            let snapshot: Snapshot = serde_json::from_str(&snapshot)?;
            if snapshot.files.is_empty()
                && snapshot.cleanup.is_none()
                && snapshot.notices.is_empty()
            {
                continue;
            }
            let mut target = shared_destination(job, &directory, &snapshot, &moves).to_owned();
            if target != directory {
                let root = self.root.clone();
                let source = directory.clone();
                if spawn_blocking(move || attachments::audio_remains(&root, &source))
                    .await?
                    .unwrap_or(true)
                {
                    target.clone_from(&directory);
                }
            }
            if snapshot
                .pinned_target
                .as_ref()
                .is_some_and(|pinned| pinned != &target)
            {
                target.clone_from(&directory);
            }
            let mut work = self
                .plan_track_sidecars(job, directory, target, moves, snapshot)
                .await?;
            if let Some(cleanup) = &mut work.cleanup {
                self.protect_directories(job, cleanup).await?;
            }
            let previous = if job.kind == JobKind::GroupAlbums && work.source != work.target {
                Some(self.save_track_sidecars(job, &work, None).await?)
            } else {
                None
            };
            active.push(self.process_track_sidecars(job, work, previous));
        }
        let mut result = Ok(());
        while let Some(next) = active.next().await {
            result = result.and(next);
        }
        result
    }

    async fn plan_track_sidecars(
        &self,
        job: &Job,
        source: String,
        target: String,
        moves: BTreeMap<String, Movement>,
        mut snapshot: Snapshot,
    ) -> Result<Work> {
        let owners = moves
            .values()
            .map(|movement| movement.original.clone())
            .collect();
        let mut paths = BTreeMap::new();
        let mut proofs = Vec::new();
        for (path, movement) in &moves {
            paths.insert(path.clone(), movement.target.clone());
            proofs.push((movement.target.clone(), movement.identity.clone()));
        }
        if job.kind == JobKind::GroupAlbums
            && source != target
            && normalized_path(&source).starts_with(normalized_path(&target))
        {
            let source_key = normalized_path(&source);
            snapshot.files.retain(|file| {
                let relative = Path::new(&file.path).strip_prefix(&source);
                let overlaps = attachments::ordinary(&file.path)
                    && relative.is_ok_and(|relative| {
                        normalized_path(&Path::new(&target).join(relative).to_string_lossy())
                            .starts_with(&source_key)
                    });
                if overlaps {
                    snapshot.notices.push(retained(
                        &file.path,
                        "The attachment destination overlaps its source folder",
                    ));
                }
                !overlaps
            });
        }
        if source == target {
            snapshot.cleanup = None;
            snapshot.files.retain(|file| {
                if attachments::ordinary(&file.path) {
                    snapshot.notices.push(retained(
                        &file.path,
                        "The source tracks did not all move to one album folder",
                    ));
                    false
                } else {
                    true
                }
            });
            for (path, identity) in snapshot.audio {
                if !moves.contains_key(&path) {
                    paths.insert(path.clone(), path.clone());
                    proofs.push((path, identity));
                }
            }
        }
        let target_directory = if source != target {
            let root = self.root.clone();
            let folder = target.clone();
            Some(
                spawn_blocking(move || attachments::Directory::capture_at(&root, &folder))
                    .await??,
            )
        } else {
            None
        };
        let options = job.group_albums.as_ref();
        Ok(Work {
            job: job.id.clone(),
            owners,
            source,
            target,
            anchor: options.map_or_else(String::new, |options| options.destination.clone()),
            policy: options.map_or(AttachmentPolicy::Best, |options| options.attachment_policy),
            update_cue: update_cue(job),
            paths,
            proofs,
            files: snapshot.files,
            notices: snapshot.notices,
            cleanup: snapshot.cleanup,
            source_directory: snapshot.source_directory,
            target_directory,
        })
    }

    async fn save_track_sidecars(
        &self,
        job: &Job,
        work: &Work,
        previous: Option<&str>,
    ) -> Result<String> {
        let payload = serde_json::to_string(work)?;
        let saved = if job.kind == JobKind::GroupAlbums && work.source != work.target {
            self.store
                .save_album_work(
                    self.inventory_root_key()?,
                    GROUP,
                    &work.source,
                    &work.target,
                    previous,
                    &payload,
                )
                .await?
        } else {
            self.store
                .save_job_sidecar_checkpoint(&job.id, &work.source, previous, &payload)
                .await?
        };
        ensure!(saved, "Sidecar checkpoint changed for {:?}", work.source);
        Ok(payload)
    }

    pub(super) async fn protect_directories(
        &self,
        job: &Job,
        plan: &mut attachments::Cleanup,
    ) -> Result<()> {
        let mut protected = Vec::new();
        if job.kind == JobKind::GroupAlbums {
            protected.push(job.directory.clone());
        }
        if let Some(options) = &job.archive_albums {
            protected.push(options.destination.clone());
        }
        if let Some(options) = &job.group_albums {
            protected.push(options.destination.clone());
            protected.extend(options.additional_directory.clone());
        }
        for source in self
            .store
            .sources_for_root(self.inventory_root_key()?)
            .await?
        {
            protected.push(source.config.directory);
            for rule in source.config.actions {
                match rule.action {
                    SourceAction::GroupAlbums { group_albums } => {
                        protected.push(group_albums.destination);
                        protected.extend(group_albums.additional_directory);
                    }
                    SourceAction::ArchiveAlbums { archive_albums } => {
                        protected.push(archive_albums.destination)
                    }
                    SourceAction::ArchiveTracks { archive } => protected.push(archive.destination),
                    _ => {}
                }
            }
        }
        plan.protect(&protected);
        Ok(())
    }

    async fn process_track_sidecars(
        &self,
        job: &Job,
        mut work: Work,
        mut saved: Option<String>,
    ) -> Result<()> {
        let mut waiting = None;
        let mut failure = None;
        while !work.complete() {
            check_cancelled()?;
            let lease = self
                .queue
                .wait_reserve(&job.id, &work.source, &[&work.source, &work.target])
                .await?;
            let slot = self.queue.active_slot().await?;
            let guard = self.mutation.lock().await;
            check_cancelled()?;
            if !self.source_path_owned(job, &work.source).await? {
                failure = Some(retained(&work.source, "Folder automation scope changed"));
                break;
            }
            if work.next_path().is_none()
                && let Some(cleanup) = &mut work.cleanup
            {
                self.protect_directories(job, cleanup).await?;
            }
            let path = work.next_path().unwrap_or(&work.source).to_owned();
            let activity = self.activity.clone();
            let root = self.root.clone();
            let (returned, step) = spawn_blocking(move || {
                let step = work.advance(&root, &activity);
                (work, step)
            })
            .await?;
            work = returned;
            drop(guard);
            drop(slot);
            drop(lease);
            match step {
                Err(error) if error.is::<MoveBusy>() => {
                    let start = waiting.get_or_insert_with(Instant::now);
                    let timeout = self.queue.file_busy_timeout;
                    if timeout.is_zero() || start.elapsed() < timeout {
                        self.telemetry
                            .track(&job.id, &path)
                            .begin_file_wait()
                            .await?;
                        interruptible(tokio::time::sleep(Duration::from_millis(250))).await?;
                        continue;
                    }
                    failure = Some(retained(
                        &path,
                        &format!(
                            "Timed out waiting for attachment: {}",
                            error_message(&error)
                        ),
                    ));
                }
                Err(error) => failure = Some(retained(&path, &error_message(&error))),
                Ok(_) => {
                    saved = Some(
                        self.save_track_sidecars(job, &work, saved.as_deref())
                            .await?,
                    )
                }
            }
            if waiting.take().is_some() {
                self.telemetry.track(&job.id, &path).end_file_wait().await?;
            }
            if failure.is_some()
                || work.next_path().is_none() && !work.files.iter().all(|file| file.work.complete())
            {
                break;
            }
        }
        self.report_sidecars(job, work, saved.as_deref(), failure)
            .await
    }

    async fn report_sidecars(
        &self,
        job: &Job,
        work: Work,
        saved: Option<&str>,
        failure: Option<AttachmentResult>,
    ) -> Result<()> {
        let mut results = work.notices.clone();
        for file in &work.files {
            results.extend(file.work.results());
        }
        results.extend(failure);
        let partial = job.kind == JobKind::GroupAlbums && !work.complete();
        let independent = job.kind == JobKind::GroupAlbums && work.source != work.target;
        if work.job == job.id {
            if !results.is_empty() {
                for owner in &work.owners {
                    self.store
                        .add_job_attachments(&job.id, owner, &results, partial)
                        .await?;
                }
            }
        } else {
            let mut item = JobItem::failed(work.source.clone(), "album_attachment_failed");
            item.actual_path = work.target.clone();
            if !partial {
                item.status = ItemStatus::Updated;
                item.reason = Some("album_attachments_recovered".into());
            }
            item.details = Some(Box::new(JobFileDetails {
                partial_album: partial,
                attachments: results,
                ..Default::default()
            }));
            self.store.put_item(&job.id, &item).await?;
        }
        if (work.job == job.id || work.complete())
            && self
                .store
                .job_sidecars(&work.job, &work.source)
                .await?
                .is_some_and(|(_, state)| state.as_deref() != Some(FINISHED))
        {
            let previous = if independent { None } else { saved };
            ensure!(
                self.store
                    .save_job_sidecar_checkpoint(&work.job, &work.source, previous, FINISHED)
                    .await?,
                "Concurrent sidecar completion"
            );
        }
        if independent && work.complete() {
            self.store
                .finish_album_work(
                    self.inventory_root_key()?,
                    GROUP,
                    &work.source,
                    &work.target,
                    saved.context("missing attachment checkpoint")?,
                )
                .await?;
        }
        Ok(())
    }
}
