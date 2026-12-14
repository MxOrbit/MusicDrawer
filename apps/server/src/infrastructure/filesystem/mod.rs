pub mod activity;
pub mod album_copy;
pub mod archive;
pub(crate) mod attachments;
pub(crate) mod cue;
mod directory;
pub mod duplicate_delete;
pub(crate) mod image_quality;
pub mod links;
mod lyrics;
pub(crate) mod merge_audio;
pub mod release_archive;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fd::AsFd;
use rustix::fs::{self, FileType, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::application::diagnostics::error_message;
use crate::domain::diagnostics::FileErrorStage;
use crate::domain::jobs::{ItemStatus, JobItem, RenameOptions};
use crate::domain::media::Media;
use crate::domain::organization::{RenameName, rename_name};
use crate::infrastructure::audio::is_music;

pub(crate) use directory::{DirectoryId, PinnedDirectory, open_directory, open_parent};
use directory::{split_path, stat, valid_name};
pub(crate) use lyrics::LRC_EXTENSIONS;
use lyrics::Sidecars;

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // Move payloads also carry media. Keep the public result by value.
pub enum Decision<T = Intent> {
    Done(JobItem),
    Move(T),
}

impl<T> Decision<T> {
    pub fn map_move<U>(self, f: impl FnOnce(T) -> U) -> Decision<U> {
        match self {
            Self::Done(item) => Decision::Done(item),
            Self::Move(intent) => Decision::Move(f(intent)),
        }
    }
}

/// Durable intent. Persist it before calling `apply`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    path: String,
    ancestors: Vec<DirectoryId>,
    audio: FileMove,
    lyrics: Option<FileMove>,
    #[serde(default)]
    leaves_shared_lyrics: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge: Option<merge_audio::Settings>,
    media: Media,
}

impl Intent {
    pub fn source_path(&self) -> &str {
        &self.path
    }

    pub fn target_path(&self) -> String {
        let parent = self.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        relative_path(parent, &self.audio.destination)
    }

    /// Paths actually moved by this operation, including any paired lyric.
    pub(crate) fn affected_paths(&self, destination_parent: &str) -> Vec<String> {
        let source_parent = self.path.rsplit_once('/').map_or("", |(p, _)| p);
        let mut paths = vec![
            self.path.clone(),
            relative_path(destination_parent, &self.audio.destination),
        ];
        if let Some(lyric) = &self.lyrics {
            paths.push(relative_path(source_parent, &lyric.source));
            paths.push(relative_path(destination_parent, &lyric.destination));
        }
        paths
    }

    pub(crate) fn output_identity(&self) -> &FileIdentity {
        &self.audio.identity
    }

    /// Observe an unpublished move and report whether its input needs replanning.
    pub(crate) fn activity(&self, root: &Path) -> Result<(activity::WriteEvidence, bool)> {
        let (parent, _) = split_path(&self.path).context("invalid rename source")?;
        self.activity_at(root, parent)
    }

    fn activity_at(
        &self,
        root: &Path,
        target_parent: &str,
    ) -> Result<(activity::WriteEvidence, bool)> {
        let (source_parent, _) = split_path(&self.path).context("invalid move source")?;
        let directory = reopen(root, source_parent, &self.ancestors)?
            .context("move source directory changed")?;
        let mut stale = false;
        let paths = std::iter::once(&self.audio)
            .chain(&self.lyrics)
            .map(|entry| {
                let observed = stat(&directory, &entry.source)?
                    .as_ref()
                    .and_then(FileIdentity::of)
                    .context("move source file unavailable")?;
                ensure!(
                    entry.identity.same_file(&observed),
                    "move source file replaced"
                );
                stale |= entry.identity != observed;
                Ok((
                    relative_path(source_parent, &entry.source),
                    relative_path(target_parent, &entry.destination),
                ))
            })
            .collect::<Result<_>>()?;
        Ok((activity::WriteEvidence::track_move(root, paths)?, stale))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileMove {
    source: String,
    destination: String,
    identity: FileIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    device: u64,
    inode: u64,
    pub(super) size: u64,
    modified_seconds: i64,
    modified_nanos: u32,
    #[cfg(target_vendor = "apple")]
    created: (i64, i64),
}

impl FileIdentity {
    pub(crate) fn inode_key(&self) -> (u64, u64) {
        (self.device, self.inode)
    }

    pub(crate) fn same_file(&self, other: &Self) -> bool {
        #[cfg(target_vendor = "apple")]
        if self.created != other.created {
            return false;
        }
        self.inode_key() == other.inode_key()
    }

    /// Capture the identity of the open audio file that supplied the tags.
    pub fn from_file(file: &impl AsFd) -> Result<Self> {
        Self::of(&fs::fstat(file)?).context("expected a regular music file")
    }

    fn matches(&self, directory: &PinnedDirectory, name: &str) -> Result<bool> {
        Ok(stat(directory, name)?.as_ref().and_then(Self::of).as_ref() == Some(self))
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
    pub(super) fn of(stat: &Stat) -> Option<Self> {
        (FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile).then_some(Self {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            size: stat.st_size as u64,
            modified_seconds: stat.st_mtime as i64,
            modified_nanos: stat.st_mtime_nsec as u32,
            #[cfg(target_vendor = "apple")]
            created: (stat.st_birthtime, stat.st_birthtime_nsec),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Ready,
    Moved,
    Occupied,
    Conflict,
}

struct Observation {
    position: Position,
    source_matches: bool,
    destination_matches: bool,
}

impl FileMove {
    fn observe(
        &self,
        directory: &PinnedDirectory,
        source_parent: &str,
        target: &PinnedDirectory,
        target_parent: &str,
    ) -> Result<Observation> {
        let source = stat(directory, &self.source).with_context(|| {
            format!(
                "Inspect move source {:?}",
                relative_path(source_parent, &self.source)
            )
        })?;
        let destination = stat(target, &self.destination).with_context(|| {
            format!(
                "Inspect move destination {:?}",
                relative_path(target_parent, &self.destination)
            )
        })?;
        let source_matches =
            source.as_ref().and_then(FileIdentity::of).as_ref() == Some(&self.identity);
        let destination_matches =
            destination.as_ref().and_then(FileIdentity::of).as_ref() == Some(&self.identity);
        let position = match (source_matches, destination_matches) {
            (true, false) if destination.is_none() => Position::Ready,
            (true, false) => Position::Occupied,
            (false, true) if source.is_none() => Position::Moved,
            _ => Position::Conflict,
        };
        Ok(Observation {
            position,
            source_matches,
            destination_matches,
        })
    }
}

fn item(
    path: &str,
    actual_path: &str,
    status: ItemStatus,
    reason: Option<&str>,
    media: &Media,
) -> JobItem {
    JobItem {
        path: path.into(),
        actual_path: actual_path.into(),
        status,
        reason: reason.map(str::to_owned),
        missing: Vec::new(),
        updated_fields: Vec::new(),
        links: Vec::new(),
        media: Some(media.clone()),
        details: None,
    }
}

pub(crate) fn denied_path(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<Errno>(),
        Some(&Errno::NOENT | &Errno::NOTDIR | &Errno::LOOP)
    )
}

pub(crate) fn is_symlink_entry(root: &Path, path: &str) -> bool {
    let Ok((parent, name)) = open_parent(root, path) else {
        return false;
    };
    stat(&parent, name)
        .ok()
        .flatten()
        .is_some_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::Symlink)
}

pub fn identity(root: &Path, path: &str) -> Result<FileIdentity> {
    let (directory, name) = open_parent(root, path)?;
    stat(&directory, name)?
        .as_ref()
        .and_then(FileIdentity::of)
        .context("expected a regular music file")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileObservation {
    pub identity: FileIdentity,
    pub birth: Option<std::time::SystemTime>,
}

pub fn observe_identity(root: &Path, path: &str) -> Result<FileObservation> {
    let (parent, name) = open_parent(root, path)?;
    let file = crate::infrastructure::audio::open_regular_file(&parent, name)?;
    Ok(FileObservation {
        identity: FileIdentity::from_file(&file)?,
        birth: file.metadata()?.created().ok(),
    })
}

pub fn prepare(
    root: &Path,
    path: &str,
    media: &Media,
    options: &RenameOptions,
) -> Result<Decision> {
    prepare_rename(root, path, media, options, None)
}

pub fn prepare_checked(
    root: &Path,
    path: &str,
    media: &Media,
    options: &RenameOptions,
    expected: &FileIdentity,
) -> Result<Decision> {
    prepare_rename(root, path, media, options, Some(expected))
}

fn prepare_rename(
    root: &Path,
    path: &str,
    media: &Media,
    options: &RenameOptions,
    expected: Option<&FileIdentity>,
) -> Result<Decision> {
    let done = |status, reason| Ok(Decision::Done(item(path, path, status, reason, media)));
    let failed = |reason, error: anyhow::Error| {
        Ok(Decision::Done(
            item(path, "", ItemStatus::Failed, Some(reason), media)
                .with_file_error(FileErrorStage::Plan, error_message(&error)),
        ))
    };
    if split_path(path).is_none() {
        return failed(
            "invalid_path",
            anyhow::anyhow!("Invalid relative rename source {path:?}"),
        );
    }
    let (directory, source) = match open_parent(root, path) {
        Ok(opened) => opened,
        Err(error) => {
            let denied = denied_path(&error);
            let error = error.context(format!("Open parent of rename source {path:?}"));
            return if denied {
                failed("invalid_path", error)
            } else {
                Err(error)
            };
        }
    };
    let Some(source_stat) =
        stat(&directory, source).with_context(|| format!("Inspect rename source {path:?}"))?
    else {
        return failed(
            "source_missing",
            anyhow::anyhow!("Rename source {path:?} is missing"),
        );
    };
    let Some(identity) = FileIdentity::of(&source_stat) else {
        let reason = match FileType::from_raw_mode(source_stat.st_mode) {
            FileType::Symlink => "symlink",
            _ => "not_regular_file",
        };
        return failed(
            reason,
            anyhow::anyhow!("Rename source {path:?} is not a regular file"),
        );
    };
    if let Some(expected) = expected
        && *expected != identity
    {
        if expected.same_file(&identity) {
            return Err(crate::infrastructure::discovery::ReadChanged.into());
        }
        return failed(
            "rename_conflict",
            anyhow::anyhow!("Rename source {path:?} changed after inspection"),
        );
    }
    if !is_music(Path::new(source)) {
        return done(ItemStatus::Skipped, Some("invalid_filename"));
    }
    let destination = match rename_name(source, media, options) {
        RenameName::Filename(destination) if destination == source => {
            return done(ItemStatus::Unchanged, None);
        }
        RenameName::Filename(destination) => destination,
        RenameName::Missing(missing) => {
            let mut result = item(path, path, ItemStatus::Skipped, Some("missing_tags"), media);
            result.missing = missing;
            return Ok(Decision::Done(result));
        }
        RenameName::InvalidTemplate => return done(ItemStatus::Failed, Some("invalid_template")),
        RenameName::InvalidFilename => return done(ItemStatus::Skipped, Some("invalid_filename")),
    };
    plan_move(
        path,
        media,
        &directory,
        Some(&directory),
        path.rsplit_once('/').map_or("", |(parent, _)| parent),
        FileMove {
            source: source.into(),
            destination,
            identity,
        },
    )
}

fn plan_move(
    path: &str,
    media: &Media,
    directory: &PinnedDirectory,
    target: Option<&PinnedDirectory>,
    target_parent: &str,
    audio: FileMove,
) -> Result<Decision> {
    let skip = |reason, error: anyhow::Error| {
        Ok(Decision::Done(
            item(path, path, ItemStatus::Skipped, Some(reason), media)
                .with_file_error(FileErrorStage::Plan, error_message(&error)),
        ))
    };
    let source = &audio.source;
    let destination = &audio.destination;
    let source_parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let target_path = relative_path(target_parent, destination);
    if let Some(target) = target
        && stat(target, destination)
            .with_context(|| format!("Inspect audio destination {target_path:?}"))?
            .is_some()
    {
        return skip(
            "destination_exists",
            anyhow::anyhow!("Audio destination {target_path:?} already exists"),
        );
    }

    let sidecars = Sidecars::inspect(directory, source, target, destination)
        .with_context(|| format!("Inspect lyric sidecars for {path:?} and {target_path:?}"))?;
    if !sidecars.destination_lyrics.is_empty() {
        let paths = sidecar_paths(target_parent, &sidecars.destination_lyrics);
        return skip(
            "destination_exists",
            anyhow::anyhow!("Lyric destination already exists: {paths:?}"),
        );
    }

    let lyrics = match sidecars.source_lyrics.as_slice() {
        [] => None,
        [lyric] => {
            let lyric_path = relative_path(source_parent, lyric);
            let Some(lyric_identity) = stat(directory, lyric)
                .with_context(|| format!("Inspect lyric source {lyric_path:?}"))?
                .as_ref()
                .and_then(FileIdentity::of)
            else {
                return skip(
                    "lyrics_conflict",
                    anyhow::anyhow!(
                        "Lyric source {lyric_path:?} is missing or is not a regular file"
                    ),
                );
            };
            if sidecars.source_shared {
                None
            } else if sidecars.destination_shared || lyric_identity == audio.identity {
                let error = if sidecars.destination_shared {
                    anyhow::anyhow!(
                        "Moving lyric {lyric_path:?} would share it with another track at the destination of {target_path:?}"
                    )
                } else {
                    anyhow::anyhow!("Lyric source {lyric_path:?} refers to the audio file {path:?}")
                };
                return skip("lyrics_conflict", error);
            } else {
                let lyric_destination = Path::new(destination)
                    .with_extension("lrc")
                    .into_os_string()
                    .into_string()
                    .expect("lyric destination was built from UTF-8 names");
                Some(FileMove {
                    source: lyric.clone(),
                    destination: lyric_destination,
                    identity: lyric_identity,
                })
            }
        }
        _ => {
            let paths = sidecar_paths(source_parent, &sidecars.source_lyrics);
            return skip(
                "lyrics_conflict",
                anyhow::anyhow!("Multiple lyric sidecars match {path:?}: {paths:?}"),
            );
        }
    };

    Ok(Decision::Move(Intent {
        path: path.into(),
        ancestors: directory.ancestors.clone(),
        audio,
        lyrics,
        leaves_shared_lyrics: sidecars.source_shared,
        merge: None,
        media: media.clone(),
    }))
}

/// Replay a persisted intent. An empty `actual_path` means the audio's location
/// could not be verified. Keep the intent on an I/O error so it can be retried.
pub fn apply(root: &Path, intent: &Intent) -> Result<JobItem> {
    apply_rename(root, intent, false)
}

#[derive(Debug)]
pub(crate) struct UnpublishedMove;

impl std::fmt::Display for UnpublishedMove {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("file move has not been published")
    }
}

impl std::error::Error for UnpublishedMove {}

pub(crate) fn reconcile(root: &Path, intent: &Intent) -> Result<JobItem> {
    apply_rename(root, intent, true)
}

fn apply_rename(root: &Path, intent: &Intent, published_only: bool) -> Result<JobItem> {
    let (parent, _) = split_path(&intent.path).context("invalid rename intent path")?;
    validate_move(intent, true)?;
    let directory = match reopen_observed(root, parent, &intent.ancestors)? {
        Ok(directory) => directory,
        Err(error) => {
            return Ok(item(
                &intent.path,
                "",
                ItemStatus::Failed,
                Some("rename_conflict"),
                &intent.media,
            )
            .with_file_error(FileErrorStage::Verify, error_message(&error)));
        }
    };
    apply_move(
        root,
        intent,
        &directory,
        parent,
        &directory,
        RENAME,
        published_only,
    )
}

fn validate_move(intent: &Intent, same_directory: bool) -> Result<()> {
    let (_, source) = split_path(&intent.path).context("invalid source path")?;
    ensure!(
        source == intent.audio.source && valid_move(&intent.audio, false, same_directory, false),
        "invalid audio move"
    );
    if let Some(lyric) = &intent.lyrics {
        ensure!(
            valid_move(
                lyric,
                true,
                same_directory,
                intent
                    .merge
                    .as_ref()
                    .is_some_and(merge_audio::Settings::has_shared_lyrics),
            ) && lyric.identity != intent.audio.identity
                && intent.merge.as_ref().map_or_else(
                    || lyrics::same_stem(&lyric.source, source),
                    |merge| merge.valid_lyric_source(source, &lyric.source),
                )
                && lyrics::same_stem(&lyric.destination, &intent.audio.destination),
            "invalid lyric move"
        );
    }
    Ok(())
}

fn reopen(root: &Path, parent: &str, ancestors: &[DirectoryId]) -> Result<Option<PinnedDirectory>> {
    Ok(reopen_observed(root, parent, ancestors)?.ok())
}

// The inner error is an observed conflict. An outer error could not establish
// either state and must leave a persisted move available for reconciliation.
fn reopen_observed(
    root: &Path,
    parent: &str,
    ancestors: &[DirectoryId],
) -> Result<Result<PinnedDirectory>> {
    let name = if parent.is_empty() { "." } else { parent };
    match open_directory(root, parent) {
        Ok(dir) if dir.ancestors == ancestors => Ok(Ok(dir)),
        Ok(_) => Ok(Err(anyhow::anyhow!(
            "Directory {name:?} was replaced after planning"
        ))),
        Err(error) => {
            let denied = denied_path(&error);
            let error = error.context(format!("Reopen move directory {name:?}"));
            if denied { Ok(Err(error)) } else { Err(error) }
        }
    }
}

#[derive(Clone, Copy)]
struct Reasons {
    conflict: &'static str,
    incomplete: &'static str,
    failed: &'static str,
}

const RENAME: Reasons = Reasons {
    conflict: "rename_conflict",
    incomplete: "rename_incomplete",
    failed: "rename_failed",
};

fn relative_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn sidecar_paths(parent: &str, names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|name| relative_path(parent, name))
        .collect()
}

fn directory_path(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

fn apply_move(
    root: &Path,
    intent: &Intent,
    directory: &PinnedDirectory,
    parent: &str,
    target: &PinnedDirectory,
    reasons: Reasons,
    published_only: bool,
) -> Result<JobItem> {
    let (source_parent, _) = split_path(&intent.path).context("invalid source path")?;
    let dest_path = relative_path(parent, &intent.audio.destination);
    let same_dir = directory.id() == target.id();
    validate_move(intent, same_dir)?;
    // Order by filesystem identity so even opposite moves through directory aliases agree.
    let (first, second) = if directory.id() <= target.id() {
        ((directory, source_parent), (target, parent))
    } else {
        ((target, parent), (directory, source_parent))
    };
    lock_move_path(first.0, first.1)?;
    if !same_dir {
        lock_move_path(second.0, second.1)?;
    }
    let sync = || -> Result<()> {
        sync_move_directory(target, parent)?;
        if !same_dir {
            sync_move_directory(directory, source_parent)?;
        }
        Ok(())
    };
    let directory_conflict = || -> Result<Option<JobItem>> {
        let source = reopen_observed(root, source_parent, &directory.ancestors)?;
        let destination = reopen_observed(root, parent, &target.ancestors)?;
        if source.is_ok() && destination.is_ok() {
            return Ok(None);
        }
        let source_matches = source.is_ok()
            && intent
                .audio
                .identity
                .matches(directory, &intent.audio.source)
                .with_context(|| format!("Verify audio at source {:?}", intent.path))?;
        let dest_matches = destination.is_ok()
            && intent
                .audio
                .identity
                .matches(target, &intent.audio.destination)
                .with_context(|| format!("Verify audio at destination {dest_path:?}"))?;
        let actual = if source_matches {
            &intent.path
        } else if dest_matches {
            &dest_path
        } else {
            ""
        };
        let reason = if dest_matches {
            reasons.incomplete
        } else {
            reasons.conflict
        };
        let mut result = item(
            &intent.path,
            actual,
            ItemStatus::Failed,
            Some(reason),
            &intent.media,
        );
        for error in [source.err(), destination.err()].into_iter().flatten() {
            result = result.with_file_error(FileErrorStage::Verify, error_message(&error));
        }
        Ok(Some(result))
    };

    let mut operation_error: Option<(Errno, anyhow::Error)> = None;
    let mut input_guards = Vec::new();
    for step in 0..=2 {
        if let Some(conflict) = directory_conflict()? {
            return Ok(with_rename_errno(conflict, operation_error.as_ref()));
        }
        let mut audio = intent
            .audio
            .observe(directory, source_parent, target, parent)?;
        if published_only && audio.source_matches && !audio.destination_matches {
            return Err(UnpublishedMove.into());
        }
        let mut lyrics = intent
            .lyrics
            .as_ref()
            .map(|plan| plan.observe(directory, source_parent, target, parent))
            .transpose()?;
        if intent.merge.is_some() {
            for observed in std::iter::once(&mut audio).chain(&mut lyrics) {
                // Publishing this inode completes this half of the operation.
                // A later import at the original name remains untouched.
                if observed.destination_matches && !observed.source_matches {
                    observed.position = Position::Moved;
                }
            }
        }
        let lyric_position = lyrics
            .as_ref()
            .map_or(Position::Moved, |observation| observation.position);
        let all_at_source = audio.source_matches
            && !audio.destination_matches
            && lyrics.as_ref().is_none_or(|observation| {
                observation.source_matches && !observation.destination_matches
            });
        let actual_path = match (audio.source_matches, audio.destination_matches) {
            (true, false) => intent.path.clone(),
            (false, true) => dest_path.clone(),
            _ => String::new(),
        };
        let result =
            |status, reason| item(&intent.path, &actual_path, status, reason, &intent.media);
        let blocked = |reason, detail: anyhow::Error| {
            let item = if all_at_source {
                result(ItemStatus::Skipped, Some(reason))
            } else {
                result(ItemStatus::Failed, Some(reasons.incomplete))
            };
            item.with_file_error(FileErrorStage::Verify, error_message(&detail))
        };

        if audio.position == Position::Conflict || lyric_position == Position::Conflict {
            let reason = if audio.destination_matches
                || lyrics
                    .as_ref()
                    .is_some_and(|value| value.destination_matches)
            {
                reasons.incomplete
            } else {
                reasons.conflict
            };
            let mut item = result(ItemStatus::Failed, Some(reason));
            if audio.position == Position::Conflict {
                item = item.with_file_error(
                    FileErrorStage::Verify,
                    error_message(&verification_conflict(
                        "Audio",
                        &intent.audio,
                        &audio,
                        source_parent,
                        parent,
                    )),
                );
            }
            if let Some((lyric, observation)) = intent.lyrics.as_ref().zip(lyrics.as_ref())
                && lyric_position == Position::Conflict
            {
                item = item.with_file_error(
                    FileErrorStage::Verify,
                    error_message(&verification_conflict(
                        "Lyric",
                        lyric,
                        observation,
                        source_parent,
                        parent,
                    )),
                );
            }
            return Ok(with_rename_errno(item, operation_error.as_ref()));
        }
        if audio.position == Position::Occupied || lyric_position == Position::Occupied {
            let mut item = if audio.position == Position::Occupied {
                blocked(
                    "destination_exists",
                    anyhow::anyhow!("Audio destination {dest_path:?} already exists"),
                )
            } else {
                let lyric = intent
                    .lyrics
                    .as_ref()
                    .expect("observed occupied lyric destination");
                let path = relative_path(parent, &lyric.destination);
                blocked(
                    "destination_exists",
                    anyhow::anyhow!("Lyric destination {path:?} already exists"),
                )
            };
            if audio.position == Position::Occupied
                && lyric_position == Position::Occupied
                && let Some(lyric) = &intent.lyrics
            {
                let path = relative_path(parent, &lyric.destination);
                item = item.with_file_error(
                    FileErrorStage::Verify,
                    error_message(&anyhow::anyhow!(
                        "Lyric destination {path:?} already exists"
                    )),
                );
            }
            return Ok(with_rename_errno(item, operation_error.as_ref()));
        }
        if let Some(merge) = &intent.merge
            && (published_only
                || (audio.position == Position::Moved && lyric_position == Position::Moved))
        {
            if let Err(error) = merge.verify_parent(root, parent)? {
                return Ok(blocked("destination_exists", error));
            }
            if let Some((reason, error)) = merge.verify_entries(
                directory,
                target,
                intent,
                audio.position == Position::Moved,
                lyric_position == Position::Moved,
            )? {
                return Ok(blocked(
                    reason,
                    error.context(format!("Verify merge destination {dest_path:?}")),
                ));
            }
        }
        if audio.position == Position::Moved && lyric_position == Position::Moved {
            if !published_only || intent.merge.is_none() {
                sync()?;
            }
            let mut moved = result(ItemStatus::Updated, None);
            // The source snapshot includes a shared LRC that stayed behind.
            // Read the moved track to report its remaining embedded lyrics.
            if intent.leaves_shared_lyrics {
                moved.media = crate::infrastructure::audio::read_with_identity(root, &dest_path)
                    .ok()
                    .filter(|(_, id)| *id == intent.audio.identity)
                    .map(|(media, _)| media);
            }
            return Ok(moved);
        }
        if published_only && intent.merge.is_some() {
            let pending = intent
                .lyrics
                .as_ref()
                .map(|lyric| relative_path(parent, &lyric.destination));
            return Ok(
                result(ItemStatus::Failed, Some(reasons.incomplete)).with_file_error(
                    FileErrorStage::Verify,
                    format!("Merge to {dest_path:?} still needs to publish lyric {pending:?}"),
                ),
            );
        }
        if let Some((errno, error)) = &operation_error {
            let (status, reason) = if !all_at_source {
                (ItemStatus::Failed, reasons.incomplete)
            } else if *errno == Errno::XDEV {
                (ItemStatus::Skipped, "cross_device")
            } else if *errno == Errno::EXIST {
                (ItemStatus::Skipped, "destination_exists")
            } else {
                (ItemStatus::Failed, reasons.failed)
            };
            return Ok(result(status, Some(reason))
                .with_file_error(FileErrorStage::Move, error_message(error)));
        }

        if step == 2 {
            return Ok(result(ItemStatus::Failed, Some(reasons.incomplete)).with_file_error(
                FileErrorStage::Verify,
                error_message(&anyhow::anyhow!("Move from {:?} to {dest_path:?} remained incomplete after rechecking the audio and lyric entries", intent.path)),
            ));
        }

        if intent.merge.is_none() {
            let sidecars = Sidecars::inspect(
                directory,
                &intent.audio.source,
                Some(target),
                &intent.audio.destination,
            )
            .with_context(|| {
                format!(
                    "Verify lyric sidecars for {:?} and {dest_path:?}",
                    intent.path
                )
            })?;
            // Other LRC extension spellings can occupy the destination on case-sensitive filesystems.
            if !sidecars.destination_lyrics.is_empty()
                && (intent.lyrics.is_none() || lyric_position == Position::Ready)
            {
                let paths = sidecar_paths(parent, &sidecars.destination_lyrics);
                return Ok(blocked(
                    "destination_exists",
                    anyhow::anyhow!("Lyric destination already exists: {paths:?}"),
                ));
            }
            if let Some(plan) = &intent.lyrics {
                if lyric_position == Position::Ready
                    && (sidecars.source_shared
                        || sidecars.destination_shared
                        || sidecars.source_lyrics.as_slice() != [plan.source.as_str()])
                {
                    let source = relative_path(source_parent, &plan.source);
                    let destination = relative_path(parent, &plan.destination);
                    let detail = if sidecars.source_shared || sidecars.destination_shared {
                        anyhow::anyhow!(
                            "Lyric move from {source:?} to {destination:?} now shares a stem with another audio file"
                        )
                    } else {
                        let paths = sidecar_paths(source_parent, &sidecars.source_lyrics);
                        anyhow::anyhow!(
                            "Expected only lyric {source:?} before moving it to {destination:?}, found {paths:?}"
                        )
                    };
                    return Ok(blocked("lyrics_conflict", detail));
                }
                if lyric_position == Position::Moved
                    && (!sidecars.source_lyrics.is_empty()
                        || sidecars.destination_lyrics.len() != 1
                        || lyrics::has_other_audio(target, &intent.audio.destination)
                            .with_context(|| {
                                format!("Verify shared lyrics at audio destination {dest_path:?}")
                            })?
                        || lyrics::has_other_audio(directory, &intent.audio.source).with_context(
                            || format!("Verify shared lyrics at audio source {:?}", intent.path),
                        )?)
                {
                    let source = relative_path(source_parent, &plan.source);
                    let destination = relative_path(parent, &plan.destination);
                    return Ok(blocked(
                        "lyrics_conflict",
                        anyhow::anyhow!(
                            "Lyric entries or same-stem audio changed while reconciling {source:?} and {destination:?}"
                        ),
                    ));
                }
            } else if !sidecars.source_lyrics.is_empty() && !sidecars.source_shared {
                let paths = sidecar_paths(source_parent, &sidecars.source_lyrics);
                return Ok(blocked(
                    "lyrics_conflict",
                    anyhow::anyhow!("Unplanned lyric entries for {:?}: {paths:?}", intent.path),
                ));
            }
        }

        let plan = if audio.position == Position::Ready {
            &intent.audio
        } else {
            intent.lyrics.as_ref().expect("only the lyrics remain")
        };
        let source_path = relative_path(source_parent, &plan.source);
        let destination_path = relative_path(parent, &plan.destination);
        let kind = if audio.position == Position::Ready {
            "audio"
        } else {
            "lyric"
        };

        // Reopen the path to catch replaced ancestors since this directory was pinned.
        if let Some(conflict) = directory_conflict()? {
            return Ok(conflict);
        }
        if plan
            .observe(directory, source_parent, target, parent)?
            .position
            != Position::Ready
        {
            // Reconcile again after a concurrent change to the entries.
            continue;
        }
        if all_at_source && input_guards.is_empty() {
            for file in std::iter::once(&intent.audio).chain(&intent.lyrics) {
                let path = relative_path(source_parent, &file.source);
                match activity::try_guard(root, &path, Some(&file.identity))
                    .with_context(|| format!("Lock move input {path:?}"))?
                {
                    activity::GuardResult::Ready(guard) => input_guards.push(guard),
                    activity::GuardResult::Busy => return Err(activity::MoveBusy::at(&path)),
                    activity::GuardResult::Changed => {
                        return Ok(result(ItemStatus::Failed, Some(reasons.conflict))
                            .with_file_error(
                                FileErrorStage::Verify,
                                error_message(&anyhow::anyhow!(
                                    "Move input {path:?} changed before locking"
                                )),
                            ));
                    }
                }
            }
        }
        if let Some(guard) = input_guards.get(usize::from(audio.position == Position::Moved))
            && !guard
                .recheck()
                .with_context(|| format!("Verify locked {kind} source {source_path:?}"))?
        {
            return Ok(blocked(
                reasons.conflict,
                anyhow::anyhow!(
                    "Locked {kind} source {source_path:?} changed before moving to {destination_path:?}"
                ),
            ));
        }
        if let Some(conflict) = directory_conflict()? {
            return Ok(conflict);
        }

        let late_guard = if intent.merge.is_some() && input_guards.is_empty() {
            match activity::try_guard(root, &source_path, Some(&plan.identity))? {
                activity::GuardResult::Ready(guard) => Some(guard),
                activity::GuardResult::Busy if audio.position == Position::Moved => {
                    return Ok(blocked(
                        reasons.conflict,
                        anyhow::anyhow!(
                            "Lyric source {source_path:?} is locked after publishing audio"
                        ),
                    ));
                }
                activity::GuardResult::Busy => return Err(activity::MoveBusy::at(&source_path)),
                activity::GuardResult::Changed => {
                    return Ok(blocked(
                        reasons.conflict,
                        anyhow::anyhow!("Merge input {source_path:?} changed before locking"),
                    ));
                }
            }
        } else {
            None
        };
        let _original_lyric_guard = if let Some(merge) = &intent.merge {
            let original_lyric = if audio.position == Position::Ready {
                match merge.guard_shared(root, source_parent)? {
                    Ok(guard) => guard,
                    Err(error) => return Ok(blocked("lyrics_conflict", error)),
                }
            } else {
                None
            };
            if let Err(error) = merge.verify_parent(root, parent)? {
                return Ok(blocked("destination_exists", error));
            }
            if let Some((reason, error)) = merge.verify_entries(
                directory,
                target,
                intent,
                audio.position == Position::Moved,
                lyric_position == Position::Moved,
            )? {
                return Ok(blocked(
                    reason,
                    error.context(format!("Verify merge destination {dest_path:?}")),
                ));
            }
            if let Some(guard) = original_lyric.as_ref()
                && !guard.recheck()?
            {
                return Ok(blocked(
                    "lyrics_conflict",
                    anyhow::anyhow!("Shared lyric changed before moving {source_path:?}"),
                ));
            }
            if let Some(guard) = late_guard
                .as_ref()
                .or_else(|| input_guards.get(usize::from(audio.position == Position::Moved)))
                && !guard.recheck()?
            {
                return Ok(blocked(
                    reasons.conflict,
                    anyhow::anyhow!(
                        "Merge input {source_path:?} changed during destination verification"
                    ),
                ));
            }
            if let Some(conflict) = directory_conflict()? {
                return Ok(conflict);
            }
            original_lyric
        } else {
            None
        };
        operation_error = rename_move(
            directory,
            plan,
            target,
            &source_path,
            &destination_path,
            kind,
        );
        if operation_error.is_none() {
            sync()?;
        }
    }
    unreachable!("the last loop iteration reports a terminal outcome")
}

fn rename_move(
    directory: &PinnedDirectory,
    plan: &FileMove,
    target: &PinnedDirectory,
    source_path: &str,
    destination_path: &str,
    kind: &str,
) -> Option<(Errno, anyhow::Error)> {
    fs::renameat_with(
        directory,
        plan.source.as_str(),
        target,
        plan.destination.as_str(),
        RenameFlags::NOREPLACE,
    )
    .err()
    .map(|errno| {
        let error = anyhow::Error::from(errno).context(format!(
            "Move {kind} {source_path:?} to {destination_path:?}"
        ));
        (errno, error)
    })
}

fn with_rename_errno(item: JobItem, error: Option<&(Errno, anyhow::Error)>) -> JobItem {
    match error {
        Some((_, error)) => item.with_file_error(FileErrorStage::Move, error_message(error)),
        None => item,
    }
}

fn verification_conflict(
    kind: &str,
    entry: &FileMove,
    observation: &Observation,
    source_parent: &str,
    parent: &str,
) -> anyhow::Error {
    let source = relative_path(source_parent, &entry.source);
    let target = relative_path(parent, &entry.destination);
    let state = match (observation.source_matches, observation.destination_matches) {
        (true, true) => "the planned file was observed at both paths",
        (true, false) => "the planned file is still at the source",
        (false, true) => {
            "the planned file is at the destination, but the source is no longer empty"
        }
        (false, false) => "neither path has the planned file",
    };
    anyhow::anyhow!(
        "{kind} move from {source:?} to {target:?} conflicts with current entries ({state})"
    )
}

fn lock_move_path(directory: &PinnedDirectory, path: &str) -> Result<()> {
    activity::lock_move_directory_at(directory, path)
        .with_context(|| format!("Lock move directory {:?}", directory_path(path)))
}

fn sync_move_directory(directory: &PinnedDirectory, path: &str) -> Result<()> {
    fs::fsync(directory).with_context(|| format!("Sync move directory {:?}", directory_path(path)))
}

fn valid_move(plan: &FileMove, lyrics: bool, same_directory: bool, staged: bool) -> bool {
    let source = Path::new(&plan.source);
    let destination = Path::new(&plan.destination);
    valid_name(&plan.source)
        && valid_name(&plan.destination)
        && (!same_directory || plan.source != plan.destination)
        && if lyrics {
            (staged
                || source
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("lrc")))
                && destination
                    .extension()
                    .is_some_and(|extension| extension == "lrc")
        } else {
            source.extension() == destination.extension()
                && is_music(source)
                && is_music(destination)
        }
}

#[cfg(test)]
mod tests;
