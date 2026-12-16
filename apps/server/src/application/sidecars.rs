mod contributions;
mod handover;
mod music;
mod outputs;

pub(in crate::application) use contributions::ContributionPeer;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{
    Application,
    activity::Activity,
    album_planning::FolderPlan,
    albums::{AssemblyReplacement, AudioReceipt},
    companions::{CompanionOptions, CompanionWork},
    diagnostics::error_message,
    queue::{Deferred, check_cancelled, interruptible, spawn_publication},
};
use crate::{
    domain::{
        admission::normalized_path,
        diagnostics::{AttachmentAction, AttachmentResult, JobFileDetails},
        jobs::{ItemStatus, Job, JobItem, JobKind, TagSelection},
        organization::{ArchiveOutput, AttachmentPolicy, OutputConflict, album_root_for},
        rules::RuleConfig,
        sources::{StepTask, contains_path},
    },
    infrastructure::{
        discovery::{ScanPath, ScanRoot},
        filesystem::{self, FileIdentity, activity::MoveBusy, attachments, cue},
    },
};

const GROUP: &str = "music_companions";
const INPUTS: &str = "group_inputs";
const SHEETS: &str = "music_cue";
const OUTPUTS: &str = "music_outputs";
const FINISHED: &str = "null";

#[derive(Debug)]
pub(super) struct DestinationPending(pub String);

impl std::fmt::Display for DestinationPending {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str(&self.0)
    }
}

impl std::error::Error for DestinationPending {}

#[derive(Default, Serialize, Deserialize)]
struct Snapshot {
    audio: Vec<(String, FileIdentity)>,
    #[serde(default)]
    pinned_target: Option<String>,
    files: Vec<Companion>,
    notices: Vec<AttachmentResult>,
    cleanup: Option<attachments::Cleanup>,
    source_directory: Option<attachments::Directory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    music: Option<music::Inputs>,
}

#[derive(Serialize, Deserialize)]
struct Companion {
    path: String,
    work: CompanionWork,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_disc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    preserves_source: bool,
}

impl Companion {
    fn preserve_source(&mut self) {
        self.preserves_source = true;
        self.work.preserve_sources();
    }
}

fn companion_locations<'a>(
    path: &'a str,
    source_disc: Option<&'a str>,
    destination: Option<&'a str>,
    source: &'a str,
    target: &'a str,
) -> (&'a str, &'a str) {
    let from = if attachments::ordinary(path) {
        source_disc.unwrap_or(source)
    } else {
        parent(path)
    };
    let to = destination.unwrap_or(if source == target { from } else { target });
    (from, to)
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
    // Stationary audio can share the album directory without contributing
    // release evidence or granting permission to change its attachments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    excluded_audio: Vec<(String, FileIdentity)>,
    files: Vec<Companion>,
    notices: Vec<AttachmentResult>,
    cleanup: Option<attachments::Cleanup>,
    source_directory: Option<attachments::Directory>,
    target_directory: Option<attachments::Directory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    music: Option<music::Evidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sheet_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<outputs::Output>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contribution: Option<contributions::Evidence>,
}

struct Movement {
    original: String,
    target: String,
    identity: FileIdentity,
}

#[derive(Clone, Copy)]
struct GroupOptions<'a> {
    destination: &'a str,
    attachment_policy: AttachmentPolicy,
}

fn group_options(job: &Job) -> Option<GroupOptions<'_>> {
    let options = job.archive_music.as_ref()?;
    if let Some(albums) = &options.albums {
        return (albums.output == ArchiveOutput::Move).then_some(GroupOptions {
            destination: albums.destination.as_deref()?,
            attachment_policy: albums.attachment_policy,
        });
    }
    let tracks = options
        .tracks
        .as_ref()
        .filter(|rule| rule.include_album_tracks && rule.output == ArchiveOutput::Move)?;
    Some(GroupOptions {
        destination: tracks.destination.as_deref()?,
        attachment_policy: AttachmentPolicy::KeepAll,
    })
}

fn accepts_group(job: &Job, unified: bool) -> bool {
    if unified {
        return job.kind == JobKind::ArchiveMusic;
    }
    job.selection.is_none()
        && job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
            .is_some_and(|rule| rule.destination.is_some())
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacement: Option<AudioReceipt>,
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
                    if plan.replacement.is_none()
                        && stamp.file_identity() == &plan.identity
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
            let verified = match &plan.replacement {
                Some(replacement) => replacement.matches_stamp(&stamp),
                None => {
                    stamp.file_identity() == &plan.identity
                        && stamp.physical_identity() == plan.physical
                }
            };
            ensure!(verified, "Group output changed at {:?}", plan.target);
            moved.insert(
                path.clone(),
                Movement {
                    original: path.clone(),
                    target: plan.target.clone(),
                    identity: stamp.file_identity().clone(),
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
        album: Option<&str>,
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
        ensure!(
            self.planned
                .get(path)
                .is_none_or(|output| output.replacement.is_none()),
            "Group source reappeared at {path:?}"
        );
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
                album: album.map(str::to_owned),
                replacement: None,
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
    discs: &[String],
    track: &str,
    group: Option<(&str, AttachmentPolicy)>,
    job: &Job,
    protected: &BTreeSet<PathBuf>,
) -> Result<Snapshot> {
    let inventories = if discs.is_empty() {
        vec![attachments::inventory(root, directory)?]
    } else {
        attachments::album_inventories(root, directory, discs)?
    };
    let ignored = job.automation_ignore();
    let audio: Vec<_> = inventories
        .iter()
        .flat_map(|inventory| inventory.audio().iter().cloned())
        .collect();
    let mut notices = Vec::new();
    let files: Vec<_> = inventories
        .iter()
        .flat_map(|inventory| inventory.companions())
        .filter(|(path, _)| !ignored(path))
        .filter(|(path, _)| {
            group.is_some() && attachments::ordinary(path)
                || Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
        })
        .filter(|(path, _)| {
            if !protected.contains(&normalized_path(path)) {
                return true;
            }
            if attachments::ordinary(path) {
                notices.push(retained(
                    path,
                    "This attachment belongs to an unfinished archive",
                ));
            }
            false
        })
        .map(|entry| {
            let mut work = CompanionWork::capture(root, std::slice::from_ref(entry));
            if let Some((target, policy)) = group
                && target != directory
                && attachments::ordinary(&entry.0)
            {
                work.pin_targets(root, directory, target, policy);
                if let Ok(relative) = Path::new(&entry.0).strip_prefix(directory)
                    && protected.contains(&normalized_path(
                        &Path::new(target).join(relative).to_string_lossy(),
                    ))
                {
                    work.preserve_occupants();
                }
            }
            Companion {
                path: entry.0.clone(),
                work,
                source_disc: None,
                destination: None,
                preserves_source: false,
            }
        })
        .collect();
    if files.is_empty()
        && notices.is_empty()
        && (group.is_none()
            || directory == job.directory
                && audio.iter().all(|(path, _)| parent(path) == directory))
    {
        return Ok(Snapshot::default());
    }
    ensure!(
        audio.iter().any(|(path, _)| path == track),
        "Audio source {track:?} could not be verified in the album inventory"
    );
    Ok(Snapshot {
        audio,
        pinned_target: group.map(|(target, _)| target.to_owned()),
        files,
        notices,
        cleanup: group
            .is_some()
            .then(|| {
                inventories
                    .iter()
                    .map(|inventory| attachments::cleanup_plan(root, inventory))
                    .collect::<Result<Vec<_>>>()
                    .map(attachments::Cleanup::combine)
            })
            .transpose()?,
        source_directory: Some(attachments::Directory::capture_at(root, directory)?),
        music: None,
    })
}

fn update_cue(job: &Job) -> bool {
    job.archive_music
        .as_ref()
        .is_some_and(|options| options.update_cue)
}

fn processes_sidecars(job: &Job) -> bool {
    job.kind == JobKind::ArchiveMusic
}

fn shared_destination<'a>(
    job: &Job,
    source: &'a str,
    snapshot: &Snapshot,
    moves: &'a BTreeMap<String, Movement>,
) -> &'a str {
    if job.kind == JobKind::ArchiveMusic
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
    fn retry_group(&mut self, job: &Job, options: GroupOptions<'_>) {
        if self.policy != AttachmentPolicy::KeepAll {
            self.policy = options.attachment_policy;
        }
        self.update_cue = update_cue(job);
        for file in &mut self.files {
            file.work.retry();
        }
    }

    fn journal(&self) -> (&'static str, &str) {
        if self.output.is_some() {
            return (OUTPUTS, &self.target);
        }
        match self.sheet_scope.as_deref() {
            Some(scope) => (SHEETS, scope),
            None => (GROUP, &self.target),
        }
    }

    fn complete(&self) -> bool {
        self.files.iter().all(|file| file.work.complete()) && self.cleanup.is_none()
    }

    fn next_path(&self) -> Option<&str> {
        self.files.iter().find_map(|file| file.work.current_path())
    }

    fn advance(
        &mut self,
        job: &Job,
        root: &Path,
        activity: &Activity,
        guard: Option<attachments::TargetGuard>,
    ) -> Result<bool> {
        if let Some(target) = &self.target_directory {
            target.verify(root)?;
        }
        if let Some(contribution) = &self.contribution {
            contribution.verify_winners(root, &self.target)?;
        }
        let processing = self.next_path().is_some();
        if let Some(music) = &mut self.music {
            music.verify(root, &self.proofs, processing)?;
        } else {
            for (path, expected) in &self.proofs {
                ensure!(
                    filesystem::identity(root, path)? == *expected,
                    "Audio changed at {path:?}"
                );
            }
        }
        if let Some(guard) = &guard {
            guard.verify(root)?;
            self.check_target_members(root)?;
        }
        if let Some(file) = self
            .files
            .iter_mut()
            .find(|file| file.work.current_path().is_some())
        {
            if let Some(source) = &self.source_directory {
                source.verify(root)?;
            }
            if self.source != self.target && self.music.is_none() {
                ensure!(
                    !attachments::audio_remains(root, &self.source)?,
                    "Other music remains in {:?}",
                    self.source
                );
            }
            let (source, target) = companion_locations(
                &file.path,
                file.source_disc.as_deref(),
                file.destination.as_deref(),
                &self.source,
                &self.target,
            );
            let options = CompanionOptions {
                source,
                target,
                paths: &self.paths,
                policy: self.policy,
                update_cue: self.update_cue,
                job,
            };
            file.work.guard_target(guard);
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

impl Snapshot {
    fn separate_excluded_audio(&mut self, job: &Job) -> Vec<(String, FileIdentity)> {
        let ignored = job.automation_ignore();
        self.audio
            .extract_if(.., |(path, _)| ignored(path))
            .collect()
    }
}

impl Application {
    pub(super) async fn capture_track_sidecars(
        &self,
        job: &Job,
        source: &str,
        target: &str,
        group_identity: Option<&FileIdentity>,
        album_plan: Option<&FolderPlan>,
    ) -> Result<()> {
        if !processes_sidecars(job) {
            return Ok(());
        }
        let album_root = album_plan.map(|plan| plan.target.as_str());
        let directory = self.sidecar_directory(job, source).await?;
        if !self
            .source_archive_directory_allowed(job, &directory)
            .await?
            || job.output_ignored(target)
        {
            return Ok(());
        }
        let options = group_options(job).filter(|options| {
            job.archive_music.is_none()
                || album_root.is_some()
                || job
                    .archive_music
                    .as_ref()
                    .is_some_and(|music| music.albums.is_none())
                || (options.destination == parent(target)
                    && job
                        .archive_music
                        .as_ref()
                        .and_then(|music| music.albums.as_ref())
                        .is_some_and(|album| album.directory_template.is_empty()))
        });
        let folder = album_root.unwrap_or_else(|| parent(target));
        if let Some(options) = options {
            ensure!(
                contains_path(options.destination, folder) && contains_path(folder, target),
                "Album path outside the approved destination"
            );
        }
        let protected = if job.kind == JobKind::ArchiveMusic {
            Box::pin(self.finish_before_reuse(job, &directory, folder, parent(target))).await?
        } else {
            BTreeSet::new()
        };
        let protect_occupants = job.kind == JobKind::ArchiveMusic
            && directory != folder
            && self.store.has_job_sidecars(&job.id, folder).await?;
        if let Some(options) = options
            && let Some(identity) = group_identity
        {
            let root = self.inventory_root_key()?;
            if let Some(saved) = self
                .store
                .album_work(root, INPUTS, &directory, options.destination)
                .await?
            {
                let mut inputs: GroupInputs = serde_json::from_str(&saved)?;
                if !accepts_group(job, inputs.snapshot.music.is_some()) {
                    return Ok(());
                }
                let mut replace = false;
                if inputs.owner != job.id {
                    if job.selection.is_some() || !contains_path(&job.directory, &directory) {
                        return Ok(());
                    }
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
                    if job.origin.is_none()
                        && let Some(music) = &mut inputs.snapshot.music
                    {
                        music.selected = None;
                    }
                }
                if replace {
                    ensure!(
                        self.store
                            .finish_album_work(
                                root,
                                INPUTS,
                                &directory,
                                options.destination,
                                &saved
                            )
                            .await?,
                        "Unpublished group plan changed for {directory:?}"
                    );
                } else {
                    return self
                        .save_group_input(
                            job,
                            inputs,
                            Some(&saved),
                            source,
                            (target, album_root),
                            identity,
                        )
                        .await;
                }
            }
        }
        if self.store.has_job_sidecars(&job.id, &directory).await? {
            return Ok(());
        }
        let pending = options.is_some()
            && self
                .store
                .album_work(self.inventory_root_key()?, GROUP, &directory, folder)
                .await?
                .is_some();
        let mut snapshot = if !pending {
            let mut layout = self.capture_source_layout(job, &directory).await?;
            let root = self.root.clone();
            let source = source.to_owned();
            let directory = directory.clone();
            let job = job.clone();
            let target = folder.to_owned();
            let policy = options.map(|options| options.attachment_policy);
            let unified = job.archive_music.is_some();
            let folder_plan = album_plan.cloned();
            spawn_blocking(move || {
                let group = policy.map(|policy| (target.as_str(), policy));
                let captured = layout
                    .discover(&root, &directory)
                    .and_then(|discs| {
                        layout.discs = discs;
                        capture(
                            &root,
                            &directory,
                            &layout.discs,
                            &source,
                            group,
                            &job,
                            &protected,
                        )
                    })
                    .and_then(|mut snapshot| {
                        if unified {
                            snapshot.capture_music(&job, &root, &directory, layout, folder_plan)?;
                            if protect_occupants {
                                for companion in &mut snapshot.files {
                                    companion.work.preserve_occupants();
                                }
                            }
                        }
                        Ok(snapshot)
                    });
                captured.unwrap_or_else(|error| {
                    let mut snapshot = Snapshot::default();
                    snapshot
                        .notices
                        .push(retained(&directory, &error_message(&error)));
                    if let Ok(paths) = cue::discover(&root, &[source]) {
                        for path in paths {
                            if job.automation_ignores(&path)
                                || protected.contains(&normalized_path(&path))
                            {
                                continue;
                            }
                            if let Ok(identity) = filesystem::identity(&root, &path) {
                                let work =
                                    CompanionWork::capture(&root, &[(path.clone(), identity)]);
                                snapshot.files.push(Companion {
                                    path,
                                    work,
                                    source_disc: None,
                                    destination: None,
                                    preserves_source: false,
                                });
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
        if job.selection.is_some()
            && let Some(music) = &mut snapshot.music
            && !snapshot.audio.is_empty()
        {
            let selected = self
                .store
                .selected_archive_paths(&job.id, self.inventory_root_key()?)
                .await?;
            music.selected = Some(
                selected
                    .into_values()
                    .filter(|file| contains_path(&directory, file) && !job.automation_ignores(file))
                    .collect(),
            );
        }
        let payload = serde_json::to_string(&snapshot)?;
        if let Some(identity) = group_identity
            && snapshot.pinned_target.is_some()
            && (snapshot.music.is_none() || snapshot.pinned_target.as_deref() != Some(&directory))
            && (!snapshot.files.is_empty() || snapshot.cleanup.is_some())
            && (snapshot.music.is_some()
                || job
                    .selection
                    .as_ref()
                    .is_none_or(|TagSelection::Paths { paths }| {
                        snapshot.audio.iter().all(|(path, _)| paths.contains(path))
                    }))
        {
            let inputs = GroupInputs {
                owner: job.id.clone(),
                snapshot,
                planned: BTreeMap::new(),
                destination: None,
            };
            self.save_group_input(job, inputs, None, source, (target, album_root), identity)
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
        (target, album): (&str, Option<&str>),
        identity: &FileIdentity,
    ) -> Result<()> {
        let directory = inputs
            .snapshot
            .source_directory
            .as_ref()
            .context("Missing source directory for an album input")?
            .path()
            .to_owned();
        let anchor = group_options(job)
            .context("Missing group options")?
            .destination;
        let root = self.root.clone();
        let source = path.to_owned();
        let target = target.to_owned();
        let album = album.map(str::to_owned);
        let identity = identity.clone();
        let payload = spawn_blocking(move || {
            if inputs.plan(&root, &source, &target, album.as_deref(), &identity)? {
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

    pub(super) async fn checkpoint_group_output(
        &self,
        job: &Job,
        path: &str,
        output: &str,
        replacement: Option<&AssemblyReplacement>,
    ) -> Result<()> {
        let root = self.inventory_root_key()?;
        let Some(options) = group_options(job) else {
            return Ok(());
        };
        let source = self.sidecar_directory(job, path).await?;
        let anchor = options.destination;
        let Some(saved) = self.store.album_work(root, INPUTS, &source, anchor).await? else {
            return Ok(());
        };
        let mut inputs: GroupInputs = serde_json::from_str(&saved)?;
        let Some(target) = inputs.snapshot.pinned_target.clone() else {
            return Ok(());
        };
        let Some(plan) = inputs
            .planned
            .get_mut(path)
            .filter(|plan| plan.target == output && contains_path(&target, output))
        else {
            return Ok(());
        };
        let needs_replacement = if let Some(replacement) = replacement {
            // Bind the verified assembly receipt to the original move plan.
            ensure!(
                replacement.original == plan.identity
                    && replacement.source.identity == plan.physical,
                "Assembly source differs from the group plan at {path:?}"
            );
            let receipt = replacement.audio_at(output)?;
            if let Some(saved) = &plan.replacement {
                ensure!(saved == receipt, "Group output proof changed at {output:?}");
                false
            } else {
                plan.replacement = Some(receipt.clone());
                true
            }
        } else {
            false
        };
        if inputs.destination.is_none() {
            let music = self.root.clone();
            inputs.destination = Some(
                spawn_blocking(move || attachments::Directory::capture_at(&music, &target))
                    .await??,
            );
        } else if !needs_replacement {
            return Ok(());
        }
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
            "Group inputs changed before confirming the output at {output:?}"
        );
        Ok(())
    }

    async fn recover_group_inputs(
        &self,
        job: &Job,
        folders: &BTreeMap<String, BTreeMap<String, Movement>>,
        recovering: &mut BTreeSet<String>,
    ) -> Result<()> {
        let options = group_options(job).context("Missing group options")?;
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
            if !accepts_group(job, inputs.snapshot.music.is_some())
                || (inputs.owner != job.id
                    && (job.selection.is_some()
                        || (job.origin.is_some() && inputs.snapshot.is_subset())
                        || !contains_path(&job.directory, &source)))
                || !self.source_archive_directory_allowed(job, &source).await?
                || inputs
                    .snapshot
                    .pinned_target
                    .as_ref()
                    .is_some_and(|target| job.output_ignored(target))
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
                        self.store.put_album_recovery(&job.id, &item).await?;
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
                || observed.iter().any(|(path, movement)| {
                    inputs
                        .planned
                        .get(path)
                        .and_then(|plan| plan.album.as_deref())
                        .unwrap_or_else(|| parent(&movement.target))
                        != target
                })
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
                } else if !observed.contains_key(path) && inputs.snapshot.requested(path) {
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
                self.protect_directories(job, &source, cleanup).await?;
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
        let mut captured = BTreeMap::new();
        for (original, source, target, identity) in self.store.job_file_moves(&job.id).await? {
            let directory = match captured.entry(parent(&source).to_owned()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    check_cancelled()?;
                    entry.insert(self.captured_directory(job, &source).await?)
                }
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            };
            folders.entry(directory.clone()).or_default().insert(
                source,
                Movement {
                    original,
                    target,
                    identity,
                },
            );
        }
        if job.archive_music.is_some() {
            Box::pin(self.finish_output_sidecars(job, &folders)).await?;
        }
        let mut active = FuturesUnordered::new();
        let mut recovering = BTreeSet::new();
        if let Some(scope) = music::sheet_scope(job)? {
            let mut after = None;
            while let Some((source, key, payload)) = self
                .store
                .next_album_work(
                    self.inventory_root_key()?,
                    SHEETS,
                    after
                        .as_ref()
                        .map(|(source, key): &(String, String)| (source.as_str(), key.as_str())),
                )
                .await?
            {
                check_cancelled()?;
                after = Some((source.clone(), key.clone()));
                if key != scope && !key.starts_with(&format!("{scope}/")) {
                    continue;
                }
                let mut work: Work = serde_json::from_str(&payload)?;
                ensure!(
                    work.source == source
                        && work.target == source
                        && work.sheet_scope.as_ref() == Some(&key)
                        && (key == scope || key == format!("{scope}/{}", work.job)),
                    "CUE recovery scope changed"
                );
                if work.job != job.id {
                    if job.selection.is_some()
                        || !contains_path(&job.directory, &source)
                        || !self.source_path_owned(job, &source).await?
                    {
                        continue;
                    }
                    work.update_cue = update_cue(job);
                    for file in &mut work.files {
                        file.work.retry();
                    }
                } else {
                    recovering.insert(source);
                }
                active.push(self.process_track_sidecars(job, work, Some(payload)));
            }
        }
        if let Some(options) = group_options(job) {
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
                if !accepts_group(job, work.music.is_some()) {
                    continue;
                }
                if work.job != job.id {
                    if job.selection.is_some()
                        || work.anchor != options.destination
                        || !contains_path(&job.directory, &source)
                        || !contains_path(options.destination, &target)
                        || !self.source_path_owned(job, &source).await?
                    {
                        continue;
                    }
                    work.retry_group(job, options);
                }
                recovering.insert(source.clone());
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
            let mut target = if snapshot.music.is_some() {
                snapshot.music_destination(&directory, &moves)
            } else {
                shared_destination(job, &directory, &snapshot, &moves).to_owned()
            };
            if target != directory && snapshot.music.is_none() {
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
                self.protect_directories(job, &work.source, cleanup).await?;
            }
            let previous = if work.independent(job) || work.music.is_some() {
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
        result?;
        self.finish_album_contributions(job).await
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
        let subset = snapshot.is_subset();
        let excluded_audio = snapshot.separate_excluded_audio(job);
        let mut paths = BTreeMap::new();
        let mut proofs = Vec::new();
        for (path, movement) in &moves {
            paths.insert(path.clone(), movement.target.clone());
            proofs.push((movement.target.clone(), movement.identity.clone()));
        }
        if snapshot.music.is_some()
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
        if source == target || subset {
            snapshot.cleanup = None;
            for (path, identity) in &snapshot.audio {
                if !moves.contains_key(path) {
                    paths.insert(path.clone(), path.clone());
                    proofs.push((path.clone(), identity.clone()));
                }
            }
        }
        if source == target {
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
        let options = group_options(job);
        let sheet_scope = if source == target && !snapshot.files.is_empty() {
            music::sheet_scope(job)?.map(|scope| format!("{scope}/{}", job.id))
        } else {
            None
        };
        let mut work = Work {
            job: job.id.clone(),
            owners,
            source,
            target,
            anchor: options.map_or_else(String::new, |options| options.destination.to_owned()),
            policy: options.map_or(AttachmentPolicy::Best, |options| options.attachment_policy),
            update_cue: update_cue(job),
            paths,
            proofs,
            excluded_audio,
            files: snapshot.files,
            notices: snapshot.notices,
            cleanup: snapshot.cleanup,
            source_directory: snapshot.source_directory,
            target_directory,
            music: None,
            sheet_scope,
            output: None,
            contribution: None,
        };
        if let Some(inputs) = snapshot.music {
            let root = self.root.clone();
            work = spawn_blocking(move || {
                work.plan_music(&root, inputs, subset);
                work
            })
            .await?;
        }
        Ok(work)
    }

    async fn save_track_sidecars(
        &self,
        job: &Job,
        work: &Work,
        previous: Option<&str>,
    ) -> Result<String> {
        let payload = serde_json::to_string(work)?;
        let saved = if work.independent(job) {
            let (kind, key) = work.journal();
            self.store
                .save_album_work(
                    self.inventory_root_key()?,
                    kind,
                    &work.source,
                    key,
                    previous,
                    &payload,
                )
                .await?
        } else {
            self.store
                .save_job_sidecar_checkpoint(&job.id, &work.checkpoint_key(), previous, &payload)
                .await?
        };
        ensure!(saved, "Sidecar checkpoint changed for {:?}", work.source);
        Ok(payload)
    }

    pub(super) async fn protect_directories(
        &self,
        job: &Job,
        directory: &str,
        plan: &mut attachments::Cleanup,
    ) -> Result<()> {
        let mut protected = Vec::new();
        if job.kind == JobKind::ArchiveMusic {
            protected.push(job.directory.clone());
        }
        if let Some(options) = &job.archive_music {
            protected.extend(options.target_directories().map(str::to_owned));
        }
        let sources = self
            .store
            .sources_for_root(self.inventory_root_key()?)
            .await?;
        let mut rules = BTreeMap::new();
        for source in sources {
            protected.push(source.config.directory);
            for plan in source.config.plans {
                for step in plan.steps {
                    let config = match step.task {
                        StepTask::Inline { config } => config,
                        StepTask::Rule {
                            rule_id,
                            task_kind: JobKind::ArchiveMusic,
                        } => {
                            if !rules.contains_key(&rule_id) {
                                let rule = self
                                    .store
                                    .task_rule(&rule_id)
                                    .await?
                                    .map(|rule| rule.config);
                                rules.insert(rule_id.clone(), rule);
                            }
                            let Some(config) = rules[&rule_id].as_ref() else {
                                continue;
                            };
                            config.clone()
                        }
                        _ => continue,
                    };
                    if let RuleConfig::ArchiveMusic { archive_music } = config {
                        let options =
                            crate::domain::organization::MusicArchiveOptions::from(*archive_music);
                        protected.extend(options.target_directories().map(str::to_owned));
                    }
                }
            }
        }
        if super::albums::has_automation_exclusions(job) {
            let root = self.root.clone();
            let directory = directory.to_owned();
            let ignored = job.automation_directory_ignore();
            if job.event_scope().is_some() {
                protected.push(directory.clone());
            }
            protected.extend(
                spawn_blocking(move || {
                    let mut excluded = Vec::new();
                    for _ in walkdir::WalkDir::new(root.join(directory))
                        .follow_root_links(false)
                        .into_iter()
                        .filter_entry(|entry| {
                            if entry.file_type().is_dir()
                                && let Ok(path) = entry.path().strip_prefix(root.as_path())
                                && let Some(path) = path.to_str()
                                && ignored(path)
                            {
                                excluded.push(path.to_owned());
                                return false;
                            }
                            entry.file_type().is_dir()
                        })
                    {}
                    excluded
                })
                .await?,
            );
        }
        plan.protect(&protected);
        Ok(())
    }

    async fn advance_sidecars(&self, job: &Job, mut work: Work) -> Result<(Work, Result<bool>)> {
        if !job.archive_directory_in_scope(&work.source) || job.output_ignored(&work.target) {
            let error = anyhow::anyhow!("Attachment folder is excluded from this automation");
            return Ok((work, Err(error)));
        }
        if let Some(file) = work
            .files
            .iter_mut()
            .find(|file| file.work.current_path().is_some())
            && !self
                .source_archive_candidate_allowed(job, &file.path)
                .await?
        {
            file.work.finish_output(retained(
                &file.path,
                "Attachment excluded from this automation",
            ));
            if let Some(output) = &mut work.output {
                output.clear_pending();
            }
            return Ok((work, Ok(true)));
        }
        if let Some(file) = work
            .files
            .iter_mut()
            .find(|file| file.work.pending_retarget().is_some())
        {
            let result = file.work.retarget(self, job).await.map(|()| true);
            return Ok((work, result));
        }
        if work.output.is_none()
            && let Some(file) = work
                .files
                .iter_mut()
                .find(|file| file.work.current_path().is_some())
            && !file.preserves_source
        {
            let (source, target) = companion_locations(
                &file.path,
                file.source_disc.as_deref(),
                file.destination.as_deref(),
                &work.source,
                &work.target,
            );
            if source != target
                && let Some(detail) = self
                    .protected_link_dependency(job, vec![&file.path])
                    .await?
            {
                if work.job != job.id {
                    // A journal from a previous run can own staged data. Keep
                    // it available to a future run with the required scope.
                    return Ok((work, Err(anyhow::anyhow!(detail))));
                }
                file.work.finish_output(retained(&file.path, &detail));
                return Ok((work, Ok(true)));
            }
        }
        if work.music.is_none()
            && work.source != work.target
            && work.independent(job)
            && let Err(error) = self
                .check_pending_claims(&work.source, &work.target, GROUP, Some(&work.job))
                .await
        {
            return Ok((work, Err(error)));
        }
        if work.contribution.is_some()
            && let Err(error) = self
                .check_pending_claims(&work.source, &work.target, GROUP, None)
                .await
        {
            return Ok((work, Err(error)));
        }
        let guard = match self.guard_album_target(job, &work).await {
            Ok(guard) => guard,
            Err(error)
                if error.is::<Deferred>()
                    || error.is::<crate::infrastructure::discovery::ScanReadBusy>() =>
            {
                let busy = MoveBusy::at(&work.target);
                return Ok((work, Err(busy)));
            }
            Err(error) => return Ok((work, Err(error))),
        };
        check_cancelled()?;
        if work.output.is_some() {
            return self
                .advance_output(job, work, guard.context("Missing album output guard")?)
                .await;
        }
        let activity = self.activity.clone();
        let root = self.root.clone();
        let job = job.clone();
        Ok(spawn_publication(self.activity.recording(move || {
            let step = work.advance(&job, &root, &activity, guard);
            (work, step)
        }))
        .await?)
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
            if !self
                .source_archive_directory_allowed(job, &work.source)
                .await?
            {
                failure = Some(retained(&work.source, "Folder automation scope changed"));
                break;
            }
            if work.next_path().is_none()
                && let Some(cleanup) = &mut work.cleanup
            {
                self.protect_directories(job, &work.source, cleanup).await?;
            }
            let path = work.next_path().unwrap_or(&work.source).to_owned();
            let (returned, step) = self.advance_sidecars(job, work).await?;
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
            check_cancelled()?;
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
            let mut entries = file.work.results();
            if work.music.is_some() && !work.update_cue && !attachments::ordinary(&file.path) {
                for entry in &mut entries {
                    let warning = "CUE reference updates are disabled. Original FILE paths may no longer resolve.";
                    entry.message = Some(match entry.message.take() {
                        Some(message) => format!("{message} {warning}"),
                        None => warning.to_owned(),
                    });
                }
            }
            results.extend(entries);
        }
        results.extend(failure);
        let partial = job.kind == JobKind::ArchiveMusic && !work.complete();
        let independent = work.independent(job);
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
            self.store.put_album_recovery(&job.id, &item).await?;
        }
        let checkpoint = work.checkpoint_key();
        if (work.output.is_none() || work.contribution.is_some())
            && (work.job == job.id || work.complete())
            && self
                .store
                .job_sidecars(&work.job, &checkpoint)
                .await?
                .is_some_and(|(_, state)| state.as_deref() != Some(FINISHED))
        {
            let previous = if independent { None } else { saved };
            ensure!(
                self.store
                    .save_job_sidecar_checkpoint(&work.job, &checkpoint, previous, FINISHED)
                    .await?,
                "Concurrent sidecar completion"
            );
        }
        if independent && work.complete() {
            if let Some(output) = &work.output {
                output.mark_finished(self, &work.job).await?;
            }
            let (kind, key) = work.journal();
            self.store
                .finish_album_work(
                    self.inventory_root_key()?,
                    kind,
                    &work.source,
                    key,
                    saved.context("missing attachment checkpoint")?,
                )
                .await?;
        }
        Ok(())
    }
}
